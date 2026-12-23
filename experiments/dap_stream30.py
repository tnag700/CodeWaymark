"""Capture three NetCoreDbg sessions sharing one disposable broker."""

import json
import re
import uuid
from concurrent.futures import ThreadPoolExecutor, as_completed
from contextlib import ExitStack
from pathlib import Path

if __package__:
    from . import dap_net30 as net
    from . import dap_failover30 as failover
else:
    import dap_net30 as net
    import dap_failover30 as failover


FIXTURE = Path(__file__).with_suffix("")
LINES = {"Post": 16, "ReadA": 21, "ReadB": 26}


def _receipts(text, pid, module, dll, source, scope, consumer, broker_kind=None):
    rows = text.replace("\r\n", "\n").split("\n")
    count = 3 if consumer else 6
    net._require(len(rows) == count + 2 and rows[-2:] == [f"pass {pid} {module} {dll} {source}", ""],
                 "Unexpected receipt count or module identity")
    broker, queue, group = scope
    kind = "receive" if consumer else "send"
    prefix = f"{kind} {broker} {queue} {group} "
    suffix = f" {consumer} ack" if consumer else ""
    events = []
    entry = {None: r"[0-9]{1,20}-[0-9]{1,20}", "nats_jetstream": r"[1-9][0-9]{0,19}",
             "rabbitmq_quorum": r"[0-9a-f]{32}"}[broker_kind]
    for row in rows[:count]:
        match = re.fullmatch(re.escape(prefix) + r"([0-9a-f]{32}) (" + entry + ")"
                             + re.escape(suffix), row)
        net._require(match, "Unexpected stream receipt")
        event = dict(kind=kind, brokerId=broker, queueId=queue, groupId=group,
                     messageId=match[1], deliveryId=match[2])
        if consumer:
            event.update(consumerId=consumer, acknowledged=True)
        events.append(event)
    return events


def _session(dap, source, files, role, port, scope, consumer, broker_kind=None):
    net._check_files(files)
    args = [role, str(port), *scope, consumer or "-"]
    line = LINES[role]
    stops = net._observe(dap, source, files[source], args=args, lines=[line],
                         expected=[line] * (3 if consumer else 6))
    events = _receipts(dap.output, dap.pid, dap.module, files[dap.dll], files[source], scope, consumer, broker_kind)
    net._check_files(files)
    for stop, event in zip(stops, events, strict=True):
        stop["queueEvent"] = event
    return dict(processId=dap.pid, sessionId=uuid.uuid4().hex, stops=stops)


def _validate(runs):
    for field in ("processId", "sessionId"):
        net._require(len({run[field] for run in runs}) == 3, "Duplicate stream session or process")
    producer, *readers = runs
    sent = [stop["queueEvent"] for stop in producer["stops"]]
    received = [stop["queueEvent"] for run in readers for stop in run["stops"]]
    net._require(len({event["consumerId"] for event in received}) == 2, "Duplicate stream consumer")
    net._require(len({e["messageId"] for e in sent}) == len({e["deliveryId"] for e in sent}) == 6,
                 "Duplicate stream message or entry")
    pairs = {(e["messageId"], e["deliveryId"]) for e in sent}
    net._require(pairs == {(e["messageId"], e["deliveryId"]) for e in received},
                 "Received stream entries do not match sends")


def _sessions(debugger, env, source, dll, files, broker, experiment):
    scope = experiment.scope if experiment else (broker.broker_id, broker.queue_id, broker.group_id)
    # Unwind job objects before joining the threads, including on interruption
    # while the readers are blocked inside Redis.
    with ThreadPoolExecutor(max_workers=3) as pool, ExitStack() as jobs:
        def start(role):
            child = jobs.enter_context(net._owned([debugger, "--interpreter=vscode"], source.parent, env,
                                                 150 if experiment else 35))
            dap = net._Dap(child, dll, receipt_limit=1536)
            consumer = None if role == "Post" else uuid.uuid4().hex
            port = experiment.listen(jobs, role, consumer) if experiment else broker.port
            return pool.submit(_session, dap, source, files, role, port, scope, consumer,
                               experiment.kind if experiment else None)

        readers = [start("ReadA"), start("ReadB")]
        try:
            if not experiment:
                broker.wait_blocked()
        except RuntimeError:
            for reader in readers:
                if reader.done():
                    reader.result()
            raise
        sessions = [start("Post"), *readers]
        if experiment:
            experiment.execute(jobs, broker)
        for session in as_completed(sessions):
            session.result()
        runs = [session.result() for session in sessions]
    broker.verify()
    _validate(runs)
    if experiment:
        experiment.bind(runs)
    return runs


def capture(root: Path, debugger: Path, broker, *, broker_kind=None) -> dict:
    """Run in a fresh caller-owned directory with an already started broker."""
    root, debugger = net._paths(root, debugger)
    experiment = failover.Experiment(broker_kind) if broker_kind else None
    appendix = FIXTURE / ("Cluster.cs.in" if experiment else "Redis.cs.in")
    inputs = net._stage(root, ("Stream",), FIXTURE, appendix=appendix)
    project = root / "Stream/Stream.csproj"
    source = project.parent / "Program.cs"
    revision = net._fingerprint({p.relative_to(root).as_posix(): digest for p, digest in inputs.items()})
    batch = uuid.uuid4().hex
    with net._environment(debugger) as (debugger, scratch, env):
        dll, files, build = net._build_fixture(project, scratch, env, inputs)
        runs = _sessions(debugger, env, source, dll, files, broker, experiment)
    net._check_files(inputs)
    query = dict(project=project.relative_to(root).as_posix(), trace_file="Stream/runs.jsonl",
                 revision=revision, build_id=build, target="queue", batch_id=batch)
    if experiment:
        query["failover"] = experiment.expectation
    with (root / query["trace_file"]).open("x", encoding="utf-8", newline="\n") as writer:
        for run in runs:
            run.update(project=query["project"], projectSha256=inputs[project], revision=revision,
                       buildId=build, batchId=batch, testPassed=True)
            writer.write(json.dumps({"codewaymarkObservations": run}) + "\n")
    return query
