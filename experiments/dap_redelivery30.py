"""Two debugpy sessions around a broker VM loss and an unacknowledged SQLite commit."""
import hashlib
import inspect
import json
import os
import secrets
import signal
import socket
import sqlite3
import subprocess
import sys
import time
from contextlib import ExitStack, closing
from copy import deepcopy
from pathlib import Path

if __package__:
    from . import dap30 as dap
else:
    import dap30 as dap


FIXTURE = Path(__file__).with_suffix("") / "application.py.in"
PACKAGES = Path(__file__).resolve().parents[1] / "target/dap-brokers"


def _client_source():
    return Path(__file__).with_name("redelivery_client.py").read_bytes()


def _test_application():
    import debugpy
    source = Path("application.py").resolve()
    data = source.read_bytes()
    index = sys.orig_argv.index("-c")
    actual = _build(data, sys.orig_argv[1:index], sys.orig_argv[index + 1])
    if actual != sys.argv[2]:
        raise SystemExit(2)
    debugpy.configure(subProcess=False)
    debugpy.connect(("127.0.0.1", int(sys.argv[3])), access_token=input())
    debugpy.wait_for_client()
    config, node = json.loads(input())
    namespace = {"__name__": "application"}
    exec(compile(data, str(source), "exec", dont_inherit=True, optimize=0), namespace)
    with namespace["Delivery"](config, node) as delivery:
        namespace["exercise"](delivery)


def _harness():
    return ("import hashlib, json, sys\nfrom pathlib import Path\n"
            "sys.path[:0] = [sys.argv[1], sys.argv[4]]\n"
            + inspect.getsource(dap._build) + inspect.getsource(_test_application)
            + "_test_application()\n")


def _check_database(root, message):
    with closing(sqlite3.connect((root / "effects.sqlite").as_uri() + "?mode=ro", uri=True)) as db:
        dap._require(db.execute("SELECT message FROM processed").fetchall() == [(message,)]
                     and db.execute("SELECT id, effects FROM counter").fetchall() == [(1, 1)],
                     "Unexpected durable effect")


def _sample(root, config, node, retry, acknowledged):
    sample = json.loads((root / "receipt.json").read_bytes())
    fields = {"node", "messageId", "recordId", "redelivered", "applied", "effects", "acknowledged"}
    dap._require(isinstance(sample, dict) and sample.keys() == fields
                 and type(sample["node"]) is int and sample["node"] == node
                 and sample["messageId"] == config["messageId"] and sample["recordId"] == config["recordId"]
                 and sample["redelivered"] is retry and sample["applied"] is (not retry)
                 and type(sample["effects"]) is int and sample["effects"] == 1
                 and sample["acknowledged"] is acknowledged, "Unexpected delivery receipt")
    _check_database(root, config["messageId"])
    return sample


def _observe(client, source, lines, config, node, child, first_loss):
    thread = dap._stop(client, source, lines[0])
    sample = _sample(source.parent, config, node, first_loss is None, False)
    if first_loss is not None:
        # Do not disconnect or resume the debugger before the VM and consumer are gone.
        boots = first_loss()
        dap._require(child.poll() is None, "Consumer exited before controlled termination")
        child.kill()
        code = child.wait(timeout=5)
        sample["terminatedBeforeAck"] = code == (1 if os.name == "nt" else -signal.SIGKILL)
        dap._require(sample["terminatedBeforeAck"], "Unexpected consumer exit")
        return [sample], boots
    client.resume(thread)
    thread = dap._stop(client, source, lines[1])
    after = _sample(source.parent, config, node, True, True)
    client.resume(thread)
    dap._require(child.wait(timeout=dap._remaining(client.deadline)) == 0, "Retry did not complete")
    sample["terminatedBeforeAck"] = after["terminatedBeforeAck"] = False
    return [sample, after], None


def _execute(source, lines, build, config, node, first_loss=None):
    import debugpy
    deadline = time.monotonic() + 150
    token = secrets.token_hex(16)
    package = Path(debugpy.__file__).resolve().parent.parent
    env = {k: os.environ[k] for k in ("SYSTEMROOT", "TEMP", "TMP") if k in os.environ}
    with socket.create_server(("127.0.0.1", 0), backlog=1) as listener:
        args = [sys.executable, *dap.OPTIONS, "-c", _harness(), str(package), build,
                str(listener.getsockname()[1]), str(PACKAGES)]
        with subprocess.Popen(args, cwd=source.parent, env=env, stdin=subprocess.PIPE,
                              stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL) as child, ExitStack() as stack:
            try:
                child.stdin.write((token + "\n" + json.dumps([config, node]) + "\n").encode())
                child.stdin.close()
                # Even on callback failure the socket must stay open until the child is dead.
                connection = stack.enter_context(dap._accept(listener, child, deadline))
                client = dap._Dap(connection, deadline)
                dap._attach(client, source, child.pid, token, lines)
                samples, boots = _observe(client, source, lines, config, node, child, first_loss)
                return child.pid, samples, boots
            finally:
                if child.poll() is None:
                    child.kill()
                    child.wait(timeout=5)


def _run(request, pid, samples, leader, boots, phases, lines):
    stops = []
    for i, (sample, phase, line) in enumerate(zip(samples, phases, lines, strict=True), 1):
        frame = dict(line=line, source=dict(path="application.py", sha256=request["revision"]))
        event = dict(phase=phase, brokerKind=request["broker"], boots=boots, leader=leader, **sample)
        stops.append(dict(stop=i, reason="breakpoint", verified=True, requestedLine=line,
                          resolvedLine=line, stackFrames=[frame], redeliveryEvent=event))
    return dict(revision=request["revision"], buildId=request["build_id"], testPassed=True,
                processId=pid, batchId=request["batch_id"], sessionId=secrets.token_hex(16), stops=stops)


def capture(root, kind, config, leader, first_loss, recovered):
    root = root.resolve(strict=True)
    if any(root.iterdir()):
        raise FileExistsError("Expected a fresh directory")
    dap._require(kind in ("nats_jetstream", "rabbitmq_quorum") and kind == config["kind"]
                 and type(leader) is int and leader in (1, 2, 3)
                 and all(isinstance(config[k], str) and config[k].strip() for k in ("messageId", "recordId")),
                 "Unexpected initial broker configuration")
    fixture = FIXTURE.read_bytes()
    data = fixture + b"\n\n" + _client_source()
    source = root / "application.py"
    with source.open("xb") as writer:
        writer.write(data)
    lines = [i for i, line in enumerate(fixture.splitlines(), 1)
             if line in (b"    delivery.ack()", b"    receipt.unlink()")]
    dap._require(len(lines) == 2, "Unexpected redelivery fixture")
    build = dap._build(data, dap.OPTIONS, _harness())
    original = deepcopy(config)
    pid, first, boots = _execute(source, lines, build, original, leader, first_loss)
    dap._require(isinstance(boots, list) and len(boots) == 3
                 and all(isinstance(b, str) and b.strip() for b in boots) and len(set(boots)) == 3,
                 "Expected three distinct running guests")
    boots = boots.copy()
    expected = boots.copy()
    expected[leader - 1] = None
    new_leader, live = recovered()
    dap._require(config == original, "Broker configuration changed during recovery")
    dap._require(type(new_leader) is int and new_leader in (1, 2, 3) and new_leader != leader
                 and live == expected, "Unexpected recovery topology")
    retry_pid, retry, _ = _execute(source, lines, build, original, new_leader)
    dap._require(pid != retry_pid and source.read_bytes() == data, "Unexpected process or source")
    _check_database(root, original["messageId"])
    request = dict(trace_file="runs.jsonl", revision=hashlib.sha256(data).hexdigest(),
                   build_id=build, target="redelivery", broker=kind, batch_id=secrets.token_hex(16))
    runs = [_run(request, pid, first, leader, boots, ["committed"], lines[:1]),
            _run(request, retry_pid, retry, new_leader, live, ["duplicate", "acknowledged"], lines)]
    with (root / "runs.jsonl").open("x", encoding="utf-8", newline="\n") as file:
        for run in runs:
            file.write(json.dumps(dict(codewaymarkObservations=run)) + "\n")
    return request
