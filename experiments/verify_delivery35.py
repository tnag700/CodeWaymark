"""Run the isolated Redis Streams / PostgreSQL experiment, then inspect its OTLP export."""
import argparse
from collections import Counter
from contextlib import contextmanager
import hashlib
import json
import multiprocessing
from pathlib import Path
import sys
import time

import psycopg
import redis
from redis.backoff import NoBackoff
from redis.retry import Retry

from delivery_store35 import apply, setup
from delivery_trace35 import replay, span
from postgres35 import Postgres
from redis30 import RedisBroker
from test_delivery_store35 import run_checks


def require(condition, message):
    if not condition:
        raise AssertionError(message)


def compare(side, expected, actual):
    want, got = Counter(expected), Counter(actual)
    require(want == got, f"{side}: missing {want - got}, extra {got - want}")


def remaining(deadline):
    seconds = deadline - time.monotonic()
    if seconds <= 0:
        raise TimeoutError("indeterminate delivery after recovery deadline")
    return seconds


def check_link(source, observed):
    link = {key: source[key] for key in ("traceId", "spanId")}
    require(observed["traceId"] == source["traceId"] and observed.get("links") == [link],
            "delivery did not link to its own publication")


def client(broker):
    return redis.Redis(host="127.0.0.1", port=broker.port, decode_responses=True,
                       socket_timeout=5, socket_connect_timeout=5, retry=Retry(NoBackoff(), 0))


@contextmanager
def sql(pg, deadline, database="postgres"):
    try:
        with pg.connect(database, deadline=deadline) as conn:
            yield conn
        remaining(deadline)
    except (psycopg.errors.QueryCanceled, psycopg.errors.ConnectionTimeout) as exc:
        raise TimeoutError("indeterminate delivery during SQL wait") from exc


def faulty_ack(stream, command, fault, checkpoint):
    connection = stream.connection_pool.get_connection()
    packet = connection.pack_command(*command)
    if fault == "lose_request":
        checkpoint("dropped")
    else:
        # Leave the socket open without ever reading the reply.
        connection.send_packed_command(packet)
        checkpoint("sent")


def consume(pipe, broker, pg, database, replica, claim, deadline):
    """One invocation in a killable replica. Parent can stop it on either side of COMMIT."""
    def checkpoint(stage, *args):
        pipe.send((stage, *args))
        if not pipe.poll(remaining(deadline)) or pipe.recv() != "continue":
            raise TimeoutError("indeterminate delivery at " + stage)

    queue, group = broker.queue_id, broker.group_id
    with client(broker) as stream:
        if claim:
            line = sys._getframe().f_lineno + 1
            entries = stream.xclaim(queue, group, replica, 0, [claim])
        else:
            line = sys._getframe().f_lineno + 1
            [(name, entries)] = stream.xreadgroup(group, replica, {queue: ">"}, count=1)
            require(name == queue, "wrong stream")
        [(entry, fields)] = entries
        pipe.send(("delivery", entry, span(fields["trace"], fields["span"], line=line)))
        event = fields["subscriber"], fields["operation"], int(fields["payload"])
        try:
            with sql(pg, deadline, database) as conn:
                pipe.send(("start", conn.info.backend_pid, event))
                result = apply(conn, *event, before_commit=lambda: checkpoint("open"))
        except TimeoutError:
            pipe.send(("timeout",))
            return
        pipe.send(("result", result))
        if not pipe.poll(remaining(deadline)):
            raise TimeoutError("indeterminate ACK")
        command = pipe.recv()
        if command in ("lose_reply", "lose_request"):
            faulty_ack(stream, ("XACK", queue, group, entry), command, checkpoint)
            return
        require(command == "continue", "unexpected ACK instruction")
        # A conflict is a terminal rejection in this fixture. Never relay its payload.
        require(stream.xack(queue, group, entry) == 1, "ACK did not remove the pending entry")
        pipe.send(("ack",))


class Attempt:
    def __init__(self, process, pipe, deadline):
        self.process, self.pipe, self.deadline = process, pipe, deadline

    def read(self, expected):
        if not self.pipe.poll(remaining(self.deadline)):
            raise TimeoutError("indeterminate delivery waiting for " + expected)
        stage, *data = self.pipe.recv()
        if stage == "timeout":
            raise TimeoutError("indeterminate delivery during replica SQL wait")
        require(stage == expected, f"expected {expected}, got {stage}")
        return data

    def resume(self):
        self.pipe.send("continue")

    def finish(self, *, crash=False):
        if crash:
            require(self.process.is_alive(), "worker exited before crash injection")
            self.process.kill()
        self.process.join(remaining(self.deadline))
        if self.process.is_alive():
            raise TimeoutError("indeterminate worker termination")
        require((self.process.exitcode != 0) == crash, "unexpected worker exit")


class Stand:
    def __init__(self, broker, stream, sender, receiver):
        self.broker, self.stream = broker, stream
        self.sender, self.receiver = sender, receiver
        self.queue, self.group = broker.queue_id, broker.group_id
        self.spans = []
        self.publications = {}
        self.counts = Counter()
        self.recovery = {}
        self.deadline = time.monotonic() + 120

    def publish(self, event):
        subscriber, operation, payload = event
        source = span(line=sys._getframe().f_lineno + 1)
        entry = self.stream.xadd(self.queue, dict(subscriber=subscriber, operation=operation,
                                                payload=payload, trace=source["traceId"],
                                                span=source["spanId"]))
        self.spans.append(source)
        self.publications[entry] = source
        self.counts["published"] += 1
        return entry

    @contextmanager
    def attempt(self, event, replica, *, claim=None, database="postgres"):
        entry = claim or self.publish(event)
        ctx = multiprocessing.get_context("spawn")
        pipe, child = ctx.Pipe()
        worker = ctx.Process(target=consume, args=(child, self.broker, self.sender, database,
                                                  replica, claim, self.deadline))
        worker.start()
        child.close()
        try:
            run = Attempt(worker, pipe, self.deadline)
            actual, observed = run.read("delivery")
            require(actual == entry, "worker took a different entry")
            check_link(self.publications[entry], observed)
            self.spans.append(observed)
            self.counts["deliveries"] += 1
            pid, received = run.read("start")
            require(received == event, "payload changed in transit")
            self.counts["handler_starts"] += 1
            self.pending(entry, replica, 2 if claim else 1)
            yield run, entry, pid
        finally:
            pipe.close()
            if worker.is_alive():
                worker.kill()
                worker.join(5)
            worker.close()

    def pending(self, entry, replica, deliveries):
        rows = self.stream.xpending_range(self.queue, self.group, entry, entry, 1)
        require(len(rows) == 1 and rows[0]["consumer"] == replica
                and rows[0]["times_delivered"] == deliveries, "wrong pending owner or retry count")

    def complete(self, run, outcome, *, lose_reply=False):
        if outcome == "applied":
            run.read("open")
            run.resume()
        self.acknowledge(run, outcome, lose_reply=lose_reply)

    def acknowledge(self, run, outcome, *, lose_reply=False):
        require(run.read("result") == [outcome], "unexpected transaction outcome")
        if lose_reply:
            run.pipe.send("lose_reply")
            run.read("sent")
            while self.stream.xpending(self.queue, self.group)["pending"]:
                remaining(self.deadline)
                time.sleep(.02)
            run.finish(crash=True)
            self.counts["lost_ack_replies"] += 1
            return
        run.resume()
        run.read("ack")
        run.finish()
        self.counts["ack_replies"] += 1

    def deliver(self, event, outcome="applied", **options):
        with self.attempt(event, "B", **options) as (run, _, _):
            self.complete(run, outcome)

    def race(self, event):
        with self.attempt(event, "A") as (one, _, owner):
            one.read("open")
            with self.attempt(event, "B") as (two, _, waiter):
                with sql(self.sender, self.deadline) as observer:
                    while True:
                        blockers = observer.execute("SELECT pg_blocking_pids(%s)", (waiter,)).fetchone()[0]
                        if owner in blockers:
                            break
                        remaining(self.deadline)
                        time.sleep(.02)
                    self.verify([], [])
                one.resume()
                self.acknowledge(one, "applied")
                self.complete(two, "duplicate")

    def forward(self, expected="applied", *, database="postgres", drop_receipt=False):
        # The relay can only see committed outbox rows. Never hold a distributed transaction.
        with sql(self.sender, self.deadline, database) as source:
            rows = source.execute(
                "SELECT id, subscriber, operation, payload FROM outbox WHERE NOT sent ORDER BY id"
            ).fetchall()
            require(len(rows) == 1, "expected exactly one pending outbox row at this checkpoint")
            row_id, *event = rows[0]
            self.counts["relay_attempts"] += 1
            with sql(self.receiver, self.deadline) as target:
                outcome = apply(target, *event, receiver=True)
            require(outcome == expected, "unexpected receiver outcome")
            if not drop_receipt:
                require(source.execute("UPDATE outbox SET sent=true WHERE id=%s AND NOT sent",
                                       (row_id,)).rowcount == 1, "missing relay receipt")

    def verify(self, sent, received, *, unsent=(), split=()):
        sender = Counter()
        for database, events in (("postgres", sent), ("other", split)):
            with sql(self.sender, self.deadline, database) as conn:
                sender.update(check_effects(conn, database, events))
                rows = conn.execute("SELECT subscriber, operation, payload, sent FROM outbox").fetchall()
                expected = [(*event, True) for event in events]
                for event in unsent if database == "postgres" else ():
                    expected.remove((*event, True))
                    expected.append((*event, False))
                compare(database + " outbox", expected, rows)
        with sql(self.receiver, self.deadline) as conn:
            receiver = check_effects(conn, "receiver", received)
        remaining(self.deadline)
        return sender, receiver

    def settled(self):
        [group] = self.stream.xinfo_groups(self.queue)
        require(group["name"] == self.group and group["pending"] == group["lag"] == 0
                and group["consumers"] == 2 and group["entries-read"] == self.counts["published"],
                "incomplete stream")
        remaining(self.deadline)
        return group["pending"]


def check_effects(conn, role, events):
    effects = conn.execute("SELECT subscriber, operation, payload FROM effects").fetchall()
    compare(role, events, effects)
    compare(role + " inbox", set(events), conn.execute(
        "SELECT subscriber, operation, payload FROM inbox"
    ).fetchall())
    require(conn.execute("SELECT count(*) FROM inbox WHERE expires_at <= now()").fetchone()[0] == 0,
            "expired key still present at stable checkpoint")
    return Counter(effects)


def expire(pg, event, deadline, *, receiver=False):
    with sql(pg, deadline) as conn:
        conn.execute("UPDATE inbox SET expires_at=now() - interval '1 second' "
                     "WHERE subscriber=%s AND operation=%s", event[:2])
        expired = conn.execute("SELECT subscriber, operation, payload FROM inbox WHERE expires_at <= now()")
        compare("expired keys", [event], expired.fetchall())
        require(apply(conn, *event, receiver=receiver) == "duplicate", "key lost before retention cleanup")
        deleted = conn.execute("DELETE FROM inbox WHERE expires_at <= now() "
                               "RETURNING subscriber, operation, payload").fetchall()
        compare("deleted keys", [event], deleted)


def seconds(start):
    return round(time.monotonic() - start, 3)


def recover(stand, case, accepted, event, *, start, claim=None, outcome="duplicate"):
    stand.deadline = start + 120
    remaining(stand.deadline)
    if case == "outbox":
        stand.forward("duplicate")
    else:
        stand.deliver(event, outcome, claim=claim)
        stand.forward()
    accepted.append(event)
    effects = stand.verify(accepted, accepted)
    pending = stand.settled()
    stand.recovery[case] = seconds(start)
    return effects, pending


def crash(stand, accepted, case):
    event = ("a", case, 3)
    with stand.attempt(event, "A") as (worker, entry, _):
        worker.read("open")
        if case != "before_commit":
            worker.resume()
            require(worker.read("result") == ["applied"], "crash point missed")
        if case == "lost_ack_request":
            worker.pipe.send("lose_request")
            worker.read("dropped")
            stand.counts["lost_ack_requests"] += 1
        worker.finish(crash=True)
    start = time.monotonic()
    stand.pending(entry, "A", 1)
    if case == "restart":
        with sql(stand.sender, stand.deadline) as conn:
            old = conn.execute("SELECT pg_postmaster_start_time()").fetchone()
        start = time.monotonic()
        stand.sender.restart()
        ready = time.monotonic()
        stand.recovery["sql_ready"] = round(ready - start, 3)
        start = ready
        with sql(stand.sender, stand.deadline) as conn:
            require(old != conn.execute("SELECT pg_postmaster_start_time()").fetchone(),
                    "postmaster did not restart")
    if case == "before_commit":
        stand.verify(accepted, accepted)
        outcome = "applied"
    else:
        stand.verify(accepted + [event], accepted, unsent=[event])
        outcome = "duplicate"
    recover(stand, case, accepted, event, start=start, claim=entry, outcome=outcome)


def protected(stand):
    race = ("a", "race", 1)
    stand.race(race)
    stand.forward()
    stand.verify([race], [race])
    stand.deliver(("a", "race", 99), "conflict")
    with sql(stand.receiver, stand.deadline) as target:
        require(apply(target, "a", "race", 99, receiver=True) == "conflict", "receiver conflict lost")
    stand.verify([race], [race])
    # Same operation for another subscriber must not be suppressed.
    other = ("b", "race", 1)
    stand.deliver(other)
    stand.forward()
    accepted = [race, other]
    stand.verify(accepted, accepted)
    for case in ("before_commit", "after_commit", "lost_ack_request", "restart"):
        crash(stand, accepted, case)

    event = ("a", "lost_ack_reply", 5)
    with stand.attempt(event, "A") as (worker, _, _):
        stand.complete(worker, "applied", lose_reply=True)
    start = time.monotonic()
    stand.settled()
    # The broker processed XACK. Only a new producer submission can repeat this operation.
    recover(stand, "lost_ack_reply", accepted, event, start=start)

    event = ("a", "outbox", 6)
    stand.deliver(event)
    stand.forward(drop_receipt=True)
    start = time.monotonic()
    stand.verify(accepted + [event], accepted + [event], unsent=[event])
    (sender, receiver), pending = recover(stand, "outbox", accepted, event, start=start)
    return accepted, dict(accepted=len(accepted), sender_effects=sender.total(),
                          receiver_effects=receiver.total(), pending=pending, conflicts_per_side=1)


def controls(stand, accepted):
    def counts(event, *args, **kwargs):
        return [rows[event] for rows in stand.verify(*args, **kwargs)]

    stand.deadline = time.monotonic() + 120
    split = ("a", "split", 7)
    stand.deliver(split)
    stand.forward()
    stand.deliver(split, database="other")
    stand.forward("duplicate", database="other")
    known = accepted + [split]
    divided = counts(split, known, known, split=[split])

    expired = ("a", "expiry", 8)
    stand.deliver(expired)
    stand.forward()
    known.append(expired)
    stand.verify(known, known, split=[split])
    expire(stand.sender, expired, stand.deadline)
    stand.deliver(expired)
    stand.forward("duplicate", drop_receipt=True)
    twice = known + [expired]
    first = counts(expired, twice, known, unsent=[expired], split=[split])
    expire(stand.receiver, expired, stand.deadline, receiver=True)
    stand.forward()
    both = counts(expired, twice, twice, split=[split])
    stand.settled()
    return dict(split=divided, sender_key_removed=first, both_keys_removed=both)


def check_lock_timeout(pg):
    with pg.connect("checks") as owner, owner.transaction():
        owner.execute("LOCK TABLE effects IN ACCESS EXCLUSIVE MODE")
        start = time.monotonic()
        try:
            with sql(pg, start + 1, "checks") as reader:
                reader.execute("SELECT count(*) FROM effects")
        except TimeoutError as error:
            require(isinstance(error.__cause__, psycopg.errors.QueryCanceled),
                    "lock test failed before PostgreSQL cancelled the blocked query")
            return seconds(start)
        raise AssertionError("blocked query confirmed a result")


def exercise(postgres, redis_image):
    with Postgres(postgres) as sender, Postgres(postgres) as receiver, RedisBroker(redis_image) as broker:
        with sender.connect() as conn:
            version = conn.execute("SHOW server_version").fetchone()[0]
            conn.execute("CREATE DATABASE other")
            conn.execute("CREATE DATABASE checks")
            setup(conn)
        with sender.connect("checks") as conn:
            run_checks(conn)
        lock_wait = check_lock_timeout(sender)
        with sender.connect("other") as conn:
            setup(conn)
        with receiver.connect() as conn:
            setup(conn, receiver=True)
        with client(broker) as stream:
            stand = Stand(broker, stream, sender, receiver)
            accepted, observed = protected(stand)
            counts = dict(stand.counts)
            require(counts == dict(published=11, deliveries=15, handler_starts=15,
                                   ack_replies=10, lost_ack_requests=1, lost_ack_replies=1, relay_attempts=9),
                    f"unexpected protected counts {counts}")
            negative = controls(stand, accepted)
            return stand.spans, dict(postgres=version, redis=stream.info("server")["redis_version"],
                                    protected=dict(**counts, **observed),
                                    recovery_seconds=stand.recovery, controls=negative,
                                    cancelled_sql_seconds=lock_wait,
                                    including_controls=dict(stand.counts))


def sources():
    paths = ("verify_delivery35.py", "delivery_store35.py", "delivery_trace35.py",
             "postgres35.py", "redis30.py", "test_delivery_store35.py", "catalog30.py")
    return {name: Path(__file__).with_name(name).read_bytes() for name in paths}


def redis_sites(spans, lines):
    sites = Counter()
    for item in spans:
        attrs = {a["key"]: a["value"] for a in item["attributes"]}
        line = int(attrs["code.line.number"]["intValue"])
        calls = [name for name in ("xadd", "xreadgroup", "xclaim") if f".{name}(" in lines[line-1]]
        require(len(calls) == 1 and attrs["code.file.path"]["stringValue"] == "verify_delivery35.py",
                "expected exactly one Redis site at observed coordinates")
        sites[calls[0]] += 1
    return sites


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("postgres", help="Full local postgres:18 SHA256 ID")
    parser.add_argument("redis", help="Full trusted local Redis image SHA256 ID")
    parser.add_argument("--project", type=Path, help="Keep a fresh source and trace copy for a second MCP reader")
    parser.add_argument("--output", type=Path)
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    snapshot = sources()
    start = time.monotonic()
    spans, report = exercise(args.postgres, args.redis)
    require(snapshot == sources(), "experiment sources changed during run")
    sites = redis_sites(spans, snapshot["verify_delivery35.py"].decode().splitlines())
    require(sites == dict(xadd=15, xreadgroup=15, xclaim=4), "unexpected Redis call sites")
    report["mcp"] = replay(binary, spans, snapshot, project=args.project)
    report["mcp"]["sites"] = sites
    require(report["mcp"]["links"] == report["including_controls"]["deliveries"], "missing delivery links")
    report.update(seconds=seconds(start), binary_sha256=hashlib.sha256(binary.read_bytes()).hexdigest())
    print(json.dumps(report))
    if args.output:
        args.output.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")


if __name__ == "__main__":
    main()
