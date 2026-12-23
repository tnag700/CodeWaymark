"""Observe a single application process while changing only its disposable broker network."""
import hashlib
import inspect
import json
import os
import secrets
import socket
import subprocess
import sys
import time
from pathlib import Path

if __package__:
    from . import dap30 as dap
else:
    import dap30 as dap


PHASES = ("baseline", "partition", "no_quorum", "recovered", "rejoined")
FIXTURE = Path(__file__).with_suffix("") / "application.py.in"
CLIENTS = {"nats_jetstream": "client_nats.py", "rabbitmq_quorum": "client_rabbit.py"}
PACKAGES = Path(__file__).resolve().parents[1] / "target/dap-brokers"


def _client_source(kind):
    return Path(__file__).with_name(CLIENTS[kind]).read_bytes()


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
    config, messages = json.loads(input())
    namespace = {"__name__": "application"}
    exec(compile(data, str(source), "exec", dont_inherit=True, optimize=0), namespace)
    with namespace["Client"](config) as app:
        samples = namespace["exercise"](app, messages)
    print(json.dumps([actual, samples]))


def _harness():
    return ("import hashlib, json, sys\nfrom pathlib import Path\n"
            "sys.path[:0] = [sys.argv[1], sys.argv[4]]\n"
            + inspect.getsource(dap._build) + inspect.getsource(_test_application)
            + "_test_application()\n")


def _execute(source, lines, build, config, messages, checkpoint):
    import debugpy
    deadline = time.monotonic() + 240
    token = secrets.token_hex(16)
    package = Path(debugpy.__file__).resolve().parent.parent
    env = {k: os.environ[k] for k in ("SYSTEMROOT", "TEMP", "TMP") if k in os.environ}
    with socket.create_server(("127.0.0.1", 0), backlog=1) as listener:
        args = [sys.executable, *dap.OPTIONS, "-c", _harness(), str(package), build,
                str(listener.getsockname()[1]), str(PACKAGES)]
        with subprocess.Popen(args, cwd=source.parent, env=env, stdin=subprocess.PIPE,
                              stdout=subprocess.PIPE, stderr=subprocess.DEVNULL) as child:
            try:
                # The child receives all endpoints exactly once, before the first operation.
                child.stdin.write((token + "\n" + json.dumps([config, messages]) + "\n").encode())
                child.stdin.close()
                with dap._accept(listener, child, deadline) as connection:
                    client = dap._Dap(connection, deadline)
                    dap._attach(client, source, child.pid, token, lines)
                    states = []
                    for index, line in enumerate(lines):
                        try:
                            thread = dap._stop(client, source, line)
                        except Exception as error:
                            raise RuntimeError(f"Application did not reach {PHASES[index]}") from error
                        states.append(checkpoint(index))
                        client.resume(thread)
                    code = child.wait(timeout=dap._remaining(deadline))
                dap._require(code == 0, "Application did not complete")
                actual, samples = json.loads(child.stdout.read(4096))
                dap._require(actual == build, "Application build mismatch")
                return child.pid, states, samples
            finally:
                if child.poll() is None:
                    child.kill()
                    child.wait(timeout=3)


class Topology:
    """Snapshot the current phase and apply the next fault while DAP holds the app."""
    def __init__(self, cluster, stand):
        self.cluster, self.stand = cluster, stand
        self.first, self.second, self.third = stand.config["nodes"]
        self.leader = stand.leader
        dap._require(self.first == self.leader and {self.first, self.second, self.third} == {1, 2, 3},
                     "The initial connection must use the current leader")

    def __call__(self, index):
        c, stand = self.cluster, self.stand
        running, connected, paused = c.running(), c.connected(), c.paused()
        expected = {1, 2, 3} if index in (0, 4) else {self.second, self.third}
        dap._require(running == {1, 2, 3} and connected == expected
                     and paused == ({self.third} if index == 2 else set()),
                     "Unexpected broker topology at breakpoint")
        if index == 2:
            dap._require(self.leader is None, "Unexpected leader without quorum")
            stand.minority()
        else:
            dap._require(self.leader in connected - paused and stand.current_leader() == self.leader,
                         "No matching leader for topology")
        state = dict(running=sorted(running), connected=sorted(connected),
                     paused=sorted(paused), leader=self.leader)
        if index == 0:
            c.disconnect(self.first)
            self.leader = stand.split()
        elif index == 1:
            c.pause(self.third)
            stand.minority()
            self.leader = None
        elif index == 2:
            c.resume(self.third)
            self.leader = stand.recover()
        elif index == 3:
            c.connect(self.first)
            self.leader = stand.rejoin()
        return state


def _evidence(samples, messages, nodes):
    dap._require(len(samples) == len(PHASES), "Unexpected number of application observations")
    previous = None
    for i, (row, message) in enumerate(zip(samples, messages, strict=True)):
        dap._require(row["messageId"] == message, "Unexpected application message")
        if i == 2:
            dap._require(row["receivedId"] is None and row["outcome"] in ("timeout", "unavailable"),
                         "Publication confirmed without a quorum")
        else:
            dap._require(row["receivedId"] == message and row["outcome"] == "ack",
                         "No matching confirmed delivery")
        values = row["node"], row["generation"], row["failures"]
        if not previous:
            dap._require(values == (nodes[0], 1, 0), "Expected initial connection")
        else:
            dap._require(values[0] == nodes[1] and values[1] >= max(2, previous["generation"])
                         and values[2] >= max(1, previous["failures"]),
                         "Missing application reconnect")
        dap._require(type(row["lateProbe"]) is bool and (i >= 3 or not row["lateProbe"])
                     and (not previous or not previous["lateProbe"] or row["lateProbe"]),
                     "Invalid late-delivery state")
        previous = row


def capture(root, kind, config, checkpoint):
    root = root.resolve(strict=True)
    if any(root.iterdir()):
        raise FileExistsError("Expected a fresh directory")
    data = FIXTURE.read_bytes() + b"\n\n" + _client_source(kind)
    source = root / "application.py"
    with source.open("xb") as writer:
        writer.write(data)
    lines = [i for i, line in enumerate(FIXTURE.read_bytes().splitlines(), 1)
             if line.startswith(b"    samples.append(")]
    dap._require(len(lines) == len(PHASES), "Unexpected recovery fixture")
    messages = [secrets.token_hex(16) for _ in PHASES]
    batch = secrets.token_hex(16)
    build = dap._build(data, dap.OPTIONS, _harness())
    pid, states, samples = _execute(source, lines, build, config, messages, checkpoint)
    dap._require(source.read_bytes() == data, "Source changed during recovery test")
    _evidence(samples, messages, config["nodes"])
    revision = hashlib.sha256(data).hexdigest()
    stops = []
    for i, (phase, line, state, sample) in enumerate(zip(PHASES, lines, states, samples, strict=True), 1):
        frame = dict(line=line, source=dict(path=source.name, sha256=revision))
        event = dict(phase=phase, brokerKind=kind, **sample, **state)
        stops.append(dict(stop=i, reason="breakpoint", verified=True, requestedLine=line,
                          resolvedLine=line, stackFrames=[frame], recoveryEvent=event))
    run = dict(revision=revision, buildId=build, testPassed=True, processId=pid,
               batchId=batch, sessionId=secrets.token_hex(16), stops=stops)
    with (root / "runs.jsonl").open("x", encoding="utf-8") as file:
        file.write(json.dumps(dict(codewaymarkObservations=run)) + "\n")
    return dict(trace_file="runs.jsonl", revision=revision, build_id=build, target="recovery",
                broker=kind, batch_id=batch)
