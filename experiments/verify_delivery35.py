"""Run the isolated Redis Streams / PostgreSQL experiment, then inspect its OTLP export."""
import argparse
from collections import Counter
from contextlib import contextmanager
import hashlib
import json
import multiprocessing
from pathlib import Path
import time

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


def client(broker):
    return redis.Redis(host="127.0.0.1", port=broker.port, decode_responses=True,
                       socket_timeout=5, socket_connect_timeout=5, retry=Retry(NoBackoff(), 0))


def consume(pipe, broker, pg, database, replica, claim):
    """One invocation in a killable replica. Parent can stop it on either side of COMMIT."""
    def checkpoint(stage, *args):
        pipe.send((stage, *args))
        if not pipe.poll(120) or pipe.recv() != "continue":
            raise TimeoutError("indeterminate delivery at " + stage)

    queue, group = broker.queue_id, broker.group_id
    with client(broker) as stream:
        if claim:
            entries = stream.xclaim(queue, group, replica, 0, [claim])
        else:
            [(name, entries)] = stream.xreadgroup(group, replica, {queue: ">"}, count=1)
            require(name == queue, "wrong stream")
        [(entry, fields)] = entries
        pipe.send(("delivery", entry, span(fields["trace"], fields["span"])))
        event = fields["subscriber"], fields["operation"], int(fields["payload"])
        with pg.connect(database) as conn:
            pipe.send(("start", conn.info.backend_pid, event))
            result = apply(conn, *event, before_commit=lambda: checkpoint("open"))
        pipe.send(("result", result))
        if not pipe.poll(120):
            raise TimeoutError("indeterminate ACK")
        command = pipe.recv()
        if command == "lose_reply":
            # Issue XACK once. Keep the socket open without ever reading the reply.
            connection = stream.connection_pool.get_connection()
            connection.send_command("XACK", queue, group, entry)
            checkpoint("sent")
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
        self.counts = Counter()
        self.recovery = {}
        self.deadline = time.monotonic() + 120

    def publish(self, event):
        subscriber, operation, payload = event
        source = span()
        entry = self.stream.xadd(self.queue, dict(subscriber=subscriber, operation=operation,
                                                payload=payload, trace=source["traceId"],
                                                span=source["spanId"]))
        self.spans.append(source)
        self.counts["published"] += 1
        return entry

    @contextmanager
    def attempt(self, event, replica, *, claim=None, database="postgres"):
        entry = claim or self.publish(event)
        ctx = multiprocessing.get_context("spawn")
        pipe, child = ctx.Pipe()
        worker = ctx.Process(target=consume, args=(child, self.broker, self.sender, database, replica, claim))
        worker.start()
        child.close()
        try:
            run = Attempt(worker, pipe, self.deadline)
            actual, observed = run.read("delivery")
            require(actual == entry, "worker took a different entry")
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
                with self.sender.connect() as observer:
                    while True:
                        blockers = observer.execute("SELECT pg_blocking_pids(%s)", (waiter,)).fetchone()[0]
                        if owner in blockers:
                            break
                        remaining(self.deadline)
                        time.sleep(.02)
                    self.verify([], [])
                one.resume()
                require(one.read("result") == ["applied"], "race winner did not commit")
                one.resume()
                one.read("ack")
                one.finish()
                self.counts["ack_replies"] += 1
                self.complete(two, "duplicate")

    def forward(self, expected="applied", *, database="postgres", drop_receipt=False):
        # The relay can only see committed outbox rows. Never hold a distributed transaction.
        with self.sender.connect(database) as source:
            [(row_id, *event)] = source.execute(
                "SELECT id, subscriber, operation, payload FROM outbox WHERE NOT sent"
            ).fetchall()
            self.counts["relay_attempts"] += 1
            with self.receiver.connect() as target:
                outcome = apply(target, *event, receiver=True)
            require(outcome == expected, "unexpected receiver outcome")
            if not drop_receipt:
                require(source.execute("UPDATE outbox SET sent=true WHERE id=%s AND NOT sent",
                                       (row_id,)).rowcount == 1, "missing relay receipt")

    def verify(self, sent, received, *, unsent=(), split=()):
        for database, events in (("postgres", sent), ("other", split)):
            with self.sender.connect(database) as conn:
                check_effects(conn, database, events)
                rows = conn.execute("SELECT subscriber, operation, payload, sent FROM outbox").fetchall()
                expected = [(*event, True) for event in events]
                for event in unsent if database == "postgres" else ():
                    expected.remove((*event, True))
                    expected.append((*event, False))
                compare(database + " outbox", expected, rows)
        with self.receiver.connect() as conn:
            check_effects(conn, "receiver", received)
        remaining(self.deadline)

    def settled(self):
        [group] = self.stream.xinfo_groups(self.queue)
        require(group["name"] == self.group and group["pending"] == group["lag"] == 0
                and group["consumers"] == 2 and group["entries-read"] == self.counts["published"],
                "incomplete stream")
        remaining(self.deadline)


def check_effects(conn, role, events):
    compare(role, events, conn.execute("SELECT subscriber, operation, payload FROM effects").fetchall())
    compare(role + " inbox", set(events), conn.execute(
        "SELECT subscriber, operation, payload FROM inbox WHERE expires_at > now()"
    ).fetchall())


def expire(pg, event):
    with pg.connect() as conn:
        with conn.transaction():
            conn.execute("UPDATE inbox SET expires_at=now() - interval '1 second' "
                         "WHERE subscriber=%s AND operation=%s", event[:2])
            deleted = conn.execute("DELETE FROM inbox WHERE expires_at <= now() "
                                   "RETURNING subscriber, operation, payload").fetchall()
            compare("expired keys", [event], deleted)


def seconds(start):
    return round(time.monotonic() - start, 3)


def recover(stand, case, accepted, event, *, claim=None, outcome="duplicate"):
    start = time.monotonic()
    stand.deadline = start + 120
    if case == "outbox":
        stand.forward("duplicate")
    else:
        stand.deliver(event, outcome, claim=claim)
        stand.forward()
    accepted.append(event)
    stand.verify(accepted, accepted)
    stand.settled()
    stand.recovery[case] = seconds(start)


def crash(stand, accepted, case):
    event = ("a", case, 3)
    with stand.attempt(event, "A") as (worker, entry, _):
        worker.read("open")
        if case != "before_commit":
            worker.resume()
            require(worker.read("result") == ["applied"], "crash point missed")
        worker.finish(crash=True)
    stand.pending(entry, "A", 1)
    if case == "restart":
        with stand.sender.connect() as conn:
            old = conn.execute("SELECT pg_postmaster_start_time()").fetchone()
        start = time.monotonic()
        stand.sender.restart()
        stand.recovery["sql_ready"] = seconds(start)
        with stand.sender.connect() as conn:
            require(old != conn.execute("SELECT pg_postmaster_start_time()").fetchone(),
                    "postmaster did not restart")
    if case == "before_commit":
        stand.verify(accepted, accepted)
        outcome = "applied"
    else:
        stand.verify(accepted + [event], accepted, unsent=[event])
        outcome = "duplicate"
    recover(stand, case, accepted, event, claim=entry, outcome=outcome)


def protected(stand):
    race = ("a", "race", 1)
    stand.race(race)
    stand.forward()
    stand.verify([race], [race])
    stand.deliver(("a", "race", 99), "conflict")
    with stand.receiver.connect() as target:
        require(apply(target, "a", "race", 99, receiver=True) == "conflict", "receiver conflict lost")
    stand.verify([race], [race])
    # Same operation for another subscriber must not be suppressed.
    other = ("b", "race", 1)
    stand.deliver(other)
    stand.forward()
    accepted = [race, other]
    stand.verify(accepted, accepted)
    for case in ("before_commit", "after_commit", "restart"):
        crash(stand, accepted, case)

    event = ("a", "lost_ack", 5)
    with stand.attempt(event, "A") as (worker, _, _):
        stand.complete(worker, "applied", lose_reply=True)
    stand.settled()
    # The broker processed XACK. Only a new producer submission can repeat this operation.
    recover(stand, "lost_ack", accepted, event)

    event = ("a", "outbox", 6)
    stand.deliver(event)
    stand.forward(drop_receipt=True)
    stand.verify(accepted + [event], accepted + [event], unsent=[event])
    recover(stand, "outbox", accepted, event)
    return accepted


def controls(stand, accepted):
    stand.deadline = time.monotonic() + 120
    split = ("a", "split", 7)
    stand.deliver(split)
    stand.forward()
    stand.deliver(split, database="other")
    stand.forward("duplicate", database="other")
    known = accepted + [split]
    stand.verify(known, known, split=[split])

    expired = ("a", "expiry", 8)
    stand.deliver(expired)
    stand.forward()
    known.append(expired)
    stand.verify(known, known, split=[split])
    expire(stand.sender, expired)
    stand.deliver(expired)
    stand.forward("duplicate", drop_receipt=True)
    twice = known + [expired]
    stand.verify(twice, known, unsent=[expired], split=[split])
    expire(stand.receiver, expired)
    stand.forward()
    stand.verify(twice, twice, split=[split])
    stand.settled()
    return dict(split=[2, 1], sender_key_removed=[2, 1], both_keys_removed=[2, 2])


def exercise(postgres, redis_image):
    with Postgres(postgres) as sender, Postgres(postgres) as receiver, RedisBroker(redis_image) as broker:
        with sender.connect() as conn:
            version = conn.execute("SHOW server_version").fetchone()[0]
            conn.execute("CREATE DATABASE other")
            conn.execute("CREATE DATABASE checks")
            setup(conn)
        with sender.connect("checks") as conn:
            run_checks(conn)
        with sender.connect("other") as conn:
            setup(conn)
        with receiver.connect() as conn:
            setup(conn, receiver=True)
        with client(broker) as stream:
            stand = Stand(broker, stream, sender, receiver)
            accepted = protected(stand)
            counts = dict(stand.counts)
            require(counts == dict(published=10, deliveries=13, handler_starts=13,
                                   ack_replies=9, lost_ack_replies=1, relay_attempts=8),
                    f"unexpected protected counts {counts}")
            negative = controls(stand, accepted)
            return stand.spans, dict(postgres=version, redis=stream.info("server")["redis_version"],
                                    protected=dict(**counts, accepted=len(accepted),
                                                   sender_effects=len(accepted), receiver_effects=len(accepted),
                                                   pending=0, conflicts_per_side=1),
                                    recovery_seconds=stand.recovery, controls=negative,
                                    including_controls=dict(stand.counts))


def sources():
    paths = ("verify_delivery35.py", "delivery_store35.py", "delivery_trace35.py",
             "postgres35.py", "redis30.py", "test_delivery_store35.py")
    return {name: Path(__file__).with_name(name).read_bytes() for name in paths}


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
    report["mcp"] = replay(binary, spans, snapshot, project=args.project)
    require(report["mcp"]["links"] == report["including_controls"]["deliveries"], "missing delivery links")
    report.update(seconds=seconds(start), binary_sha256=hashlib.sha256(binary.read_bytes()).hexdigest())
    print(json.dumps(report))
    if args.output:
        args.output.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")


if __name__ == "__main__":
    main()
