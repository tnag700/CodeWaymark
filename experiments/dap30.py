"""Explicit local debugpy experiment for one fixed branch fixture."""

import hashlib
import inspect
import json
import os
import secrets
import socket
import subprocess
import sys
import tempfile
import time
import uuid
from pathlib import Path


FIXTURE = b"def check(n):\n    if n <= 0:\n        return False\n    return True\n"
LINES = (3, 4)
OPTIONS = ["-I", "-B", "-S", "-X", "frozen_modules=off"]
TIMEOUT = 15


def _build(source, options, harness):
    import debugpy
    identity = [sys.version, sys.platform, sys.maxsize, debugpy.__version__, options, harness]
    return hashlib.sha256(json.dumps(identity).encode() + source).hexdigest()


def _test():
    import debugpy
    source = Path("rules.py").resolve()
    data = source.read_bytes()
    index = sys.orig_argv.index("-c")
    actual = _build(data, sys.orig_argv[1:index], sys.orig_argv[index + 1])
    if actual != sys.argv[2]:
        raise SystemExit(2)
    debugpy.configure(subProcess=False)
    debugpy.connect(("127.0.0.1", int(sys.argv[3])), access_token=input())
    debugpy.wait_for_client()
    namespace = {}
    exec(compile(data, str(source), "exec", dont_inherit=True, optimize=0), namespace)
    n = int(sys.argv[4])
    if namespace["check"](n) is not (n == 1):
        raise SystemExit(3)
    print(actual)


def _harness():
    # -I -S keeps the working directory and site hooks out of the import path.
    return ("import hashlib, json, sys\nfrom pathlib import Path\nsys.path.insert(0,sys.argv[1])\n"
            + inspect.getsource(_build) + inspect.getsource(_test) + "_test()\n")


def _require(condition, problem):
    if not condition:
        raise RuntimeError(problem)


def _remaining(deadline):
    seconds = deadline - time.monotonic()
    if seconds <= 0:
        raise TimeoutError("DAP deadline exceeded")
    return seconds


class _Dap:
    def __init__(self, connection, deadline):
        self.connection = connection
        self.deadline = deadline
        self.buffer = bytearray()
        self.requests = {}
        self.seen = set()
        self.pending = {}

    def send(self, command, **arguments):
        seq = len(self.requests) + 1
        self.requests[seq] = command
        data = json.dumps(dict(type="request", seq=seq, command=command, arguments=arguments)).encode()
        self.connection.settimeout(_remaining(self.deadline))
        self.connection.sendall(f"Content-Length: {len(data)}\r\n\r\n".encode() + data)

    def read(self):
        while True:
            header, mark, body = self.buffer.partition(b"\r\n\r\n")
            if mark:
                _require(header.startswith(b"Content-Length: "), "Invalid DAP header")
                size = int(header[16:])
                _require(0 < size <= 1 << 20, "Invalid DAP length")
                if len(body) >= size:
                    self.buffer = body[size:]
                    return json.loads(body[:size])
            else:
                _require(len(header) <= 1024, "Oversized DAP header")
            self.connection.settimeout(_remaining(self.deadline))
            chunk = self.connection.recv(65536)
            _require(chunk, "DAP disconnected")
            self.buffer.extend(chunk)

    def wait(self, name):
        while name not in self.pending:
            message = self.read()
            if message["type"] == "response":
                identifier = message["request_seq"]
                key = self.requests.get(identifier)
                _require(key is not None, "Unknown DAP request")
                _require(message["command"] == key and message["success"] is True, "DAP request failed")
            else:
                _require(message["type"] == "event", "Unexpected DAP message")
                key = message["event"]
                _require(key != "breakpoint", "Breakpoint changed")
                if key not in ("initialized", "stopped"):
                    continue
                identifier = key
            _require(identifier not in self.seen and key not in self.pending, "Duplicate DAP message")
            self.seen.add(identifier)
            self.pending[key] = message.get("body", {})
        return self.pending.pop(name)

    def request(self, command, **arguments):
        self.send(command, **arguments)
        return self.wait(command)

    def resume(self, thread):
        # A new stopped event may arrive before the continue response.
        self.seen.remove("stopped")
        self.request("continue", threadId=thread)


def _local_position(position, source, line):
    location = position["source"]
    reference = location.get("sourceReference", 0)
    return (type(reference) is int and reference == 0 and Path(location["path"]) == source
            and type(position["line"]) is int and position["line"] == line)


def _attach(dap, source, pid, token, lines):
    auth = dap.request("pydevdAuthorize", debugServerAccessToken=None)
    _require(auth["clientAccessToken"] == token, "Unexpected debugger")
    caps = dap.request("initialize", adapterID="python", linesStartAt1=True, pathFormat="path")
    _require(caps["pydevd"]["processId"] == pid and caps["supportsConfigurationDoneRequest"] is True,
             "Unexpected debugger process or capabilities")
    dap.send("attach", justMyCode=False, subProcess=False)
    dap.wait("initialized")
    result = dap.request("setBreakpoints", source={"path": str(source)},
                         breakpoints=[{"line": line} for line in lines])
    for line, point in zip(lines, result["breakpoints"], strict=True):
        _require(point["verified"] is True and _local_position(point, source, line),
                 "Breakpoint moved or unverified")
    dap.request("configurationDone")
    dap.wait("attach")


def _stop(dap, source, expected):
    stopped = dap.wait("stopped")
    thread = stopped["threadId"]
    _require(stopped["reason"] == "breakpoint" and type(thread) is int and thread > 0,
             "Unexpected stop")
    trace = dap.request("stackTrace", threadId=thread, startFrame=0, levels=1)
    frame = trace["stackFrames"][0]
    _require(frame.get("synthetic", False) is False and frame.get("presentationHint", "normal") == "normal"
             and _local_position(frame, source, expected), "Unexpected top frame")
    return thread


def _observe(dap, source, pid, token, expected):
    _attach(dap, source, pid, token, LINES)
    thread = _stop(dap, source, expected)
    dap.request("continue", threadId=thread)
    return expected


def _accept(listener, child, deadline):
    while child.poll() is None:
        listener.settimeout(min(0.1, _remaining(deadline)))
        try:
            return listener.accept()[0]
        except TimeoutError:
            continue
    raise RuntimeError("Fixture build rejected" if child.returncode == 2 else "Debugger failed to start")


def _run(source, harness, build, n):
    import debugpy
    deadline = time.monotonic() + TIMEOUT
    token = secrets.token_hex(16)
    package = Path(debugpy.__file__).resolve().parent.parent
    env = {k: os.environ[k] for k in ("SYSTEMROOT", "TEMP", "TMP") if k in os.environ}
    with socket.create_server(("127.0.0.1", 0), backlog=1) as listener:
        port = listener.getsockname()[1]
        command = [sys.executable, *OPTIONS, "-c", harness, str(package), build, str(port), str(n)]
        with subprocess.Popen(command, cwd=source.parent, env=env, stdin=subprocess.PIPE,
                              stdout=subprocess.PIPE, stderr=subprocess.DEVNULL) as child:
            try:
                child.stdin.write((token + "\n").encode())
                child.stdin.close()
                with _accept(listener, child, deadline) as connection:
                    line = _observe(_Dap(connection, deadline), source, child.pid, token, LINES[n])
                    exit_code = child.wait(timeout=_remaining(deadline))
                _require(exit_code == 0 and child.stdout.read().strip() == build.encode(),
                         "Fixture did not pass on the expected build")
                return child.pid, line
            finally:
                if child.poll() is None:
                    child.kill()
                    child.wait(timeout=3)


def capture(root: Path) -> dict:
    """Run the two fixed inputs only in a caller-owned empty directory."""
    if any(root.iterdir()):
        raise FileExistsError("Expected a fresh directory")
    source = root.resolve() / "rules.py"
    with source.open("xb") as file:
        file.write(FIXTURE)
    revision = hashlib.sha256(FIXTURE).hexdigest()
    harness = _harness()
    build = _build(FIXTURE, OPTIONS, harness)
    rows = []
    for n, requested in enumerate(LINES):
        pid, line = _run(source, harness, build, n)
        frame = {"line": line, "source": {"path": "rules.py", "sha256": revision}}
        stop = {"stop": 1, "reason": "breakpoint", "verified": True, "requestedLine": requested,
                "resolvedLine": line, "stackFrames": [frame]}
        run = {"revision": revision, "buildId": build, "testPassed": True, "processId": pid,
               "sessionId": uuid.uuid4().hex, "stops": [stop]}
        rows.append(json.dumps({"codewaymarkObservations": run}) + "\n")
    _require(source.read_bytes() == FIXTURE, "Fixture changed")
    with (root / "runs.jsonl").open("x", encoding="utf-8", newline="\n") as file:
        file.writelines(rows)
    return {"trace_file": "runs.jsonl", "revision": revision, "build_id": build}


if __name__ == "__main__":
    try:
        with tempfile.TemporaryDirectory() as directory:
            print(json.dumps(capture(Path(directory))))
    except Exception:
        sys.exit("DAP fixture failed")
