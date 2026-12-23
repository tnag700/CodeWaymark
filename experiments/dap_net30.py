"""Offline .NET 10 queue fixtures and NetCoreDbg helpers shared with dap_stream30."""

import ctypes
import hashlib
import json
import os
import re
import shutil
import subprocess
import tempfile
import threading
import time
import uuid
from contextlib import contextmanager
from pathlib import Path


FIXTURE = Path(__file__).with_suffix("")
LINES = (15, 21, 29, 30)
OPTIONS = ["--configuration", "Debug", "--disable-build-servers", "-noAutoResponse",
           "-p:ImportDirectoryBuildProps=false", "-p:ImportDirectoryBuildTargets=false",
           "-p:ImportDirectoryPackagesProps=false", "-p:NuGetAudit=false"]


def _require(condition, problem):
    if not condition:
        raise RuntimeError(problem)


def _check_files(files):
    for path, digest in files.items():
        _require(hashlib.sha256(path.read_bytes()).hexdigest() == digest, "Fixture or build changed")


def _fingerprint(entries):
    return hashlib.sha256(json.dumps(entries, sort_keys=True).encode()).hexdigest()


def _receipt(text, pid, module, dll, source):
    match = re.fullmatch(r"send ([0-9a-f]{32}) ([0-9a-f]{32})\r?\nreceive \1 \2\r?\npass "
                         + re.escape(f"{pid} {module} {dll} {source}") + r"\r?\n", text)
    _require(match, "Queue or module receipt mismatch")
    return match.groups()


def _position(point, source, line):
    location = point["source"]
    reference = location.get("sourceReference", 0)
    _require(type(reference) is int and reference == 0 and Path(location["path"]) == source
             and type(point["line"]) is int and point["line"] == line, "Unexpected DAP position")


class _Points:
    def __init__(self, source, points, lines=LINES):
        self.source = source
        self.pending = {}
        for line, point in zip(lines, points, strict=True):
            number = point["id"]
            _require(type(number) is int and number not in self.pending and point["verified"] is False
                     and type(point["line"]) is int and point["line"] == line,
                     "Expected pending NetCoreDbg breakpoint")
            self.pending[number] = line

    def confirm(self, point):
        number = point["id"]
        _require(type(number) is int and number in self.pending and point["verified"] is True,
                 "Unexpected breakpoint change")
        _position(point, self.source, self.pending[number])
        del self.pending[number]


class _Dap:
    def __init__(self, child, dll, *, receipt_limit=512):
        self.child = child
        self.dll = dll
        self.sequence = 0
        self.requests = {}
        self.pending = {}
        self.module = self.pid = self.points = None
        self.output = ""
        self.receipt_limit = receipt_limit

    def send(self, command, **arguments):
        self.sequence += 1
        self.requests[self.sequence] = command
        data = json.dumps(dict(type="request", seq=self.sequence, command=command, arguments=arguments)).encode()
        self.child.stdin.write(f"Content-Length: {len(data)}\r\n\r\n".encode() + data)
        self.child.stdin.flush()

    def read(self):
        stream = self.child.stdout
        header = re.fullmatch(rb"Content-Length: ([0-9]{1,6})\r\n", stream.readline(64))
        _require(header and stream.readline(4) == b"\r\n", "Invalid DAP header or disconnect")
        return json.loads(stream.read(int(header[1])))

    def event(self, name, body):
        if name == "process":
            pid = body["systemProcessId"]
            _require(self.pid is None and type(pid) is int and pid > 0
                     and body["isLocalProcess"] is True and body["startMethod"] == "launch",
                     "Unexpected DAP process")
            self.pid = pid
        elif name == "module" and body["module"]["name"] == self.dll.name:
            module = body["module"]
            _require(self.module is None and Path(module["path"]) == self.dll
                     and module["symbolStatus"] == "Symbols loaded.", "Unexpected DAP module")
            self.module = str(uuid.UUID(module["id"]))
        elif name == "breakpoint":
            _require(self.points and body["reason"] == "changed", "Unexpected breakpoint event")
            self.points.confirm(body["breakpoint"])
        elif name == "output" and body["category"] == "stdout":
            self.output += body["output"]
            _require(len(self.output) <= self.receipt_limit, "Oversized fixture receipt")
        elif name in ("initialized", "stopped", "exited", "terminated"):
            _require(name not in self.pending, "Duplicate DAP event")
            self.pending[name] = body

    def wait(self, name):
        while name not in self.pending:
            _require(not (name == "stopped" and "exited" in self.pending), "Fixture exited before stop")
            _require(not (name == "exited" and "stopped" in self.pending), "Unexpected extra stop")
            message = self.read()
            body = message.get("body", {})
            if message["type"] == "event":
                self.event(message["event"], body)
            else:
                _require(message["type"] == "response", "Unexpected DAP message")
                command = self.requests.pop(message["request_seq"], None)
                _require(command and message["command"] == command and message["success"] is True,
                         "DAP request failed")
                self.pending[command] = body
        return self.pending.pop(name)

    def request(self, command, **arguments):
        self.send(command, **arguments)
        return self.wait(command)


def _observe(dap, source, source_hash, *, args, lines, expected):
    caps = dap.request("initialize", adapterID="coreclr", linesStartAt1=True, pathFormat="path")
    _require(caps["supportsConfigurationDoneRequest"] is True, "Missing configurationDone support")
    dap.send("launch", program=shutil.which("dotnet"), cwd=str(source.parent),
             args=[str(dap.dll), *args], stopAtEntry=False)
    dap.wait("initialized")
    result = dap.request("setBreakpoints", source={"path": str(source)},
                         breakpoints=[{"line": line} for line in lines])
    dap.points = _Points(source, result["breakpoints"], lines)
    dap.request("configurationDone")
    dap.wait("launch")
    stops = []
    for i, line in enumerate(expected, 1):
        stopped = dap.wait("stopped")
        thread = stopped["threadId"]
        _require(dap.pid and dap.module and not dap.points.pending and stopped["reason"] == "breakpoint"
                 and type(thread) is int and thread > 0, "Unexpected stop")
        trace = dap.request("stackTrace", threadId=thread, startFrame=0, levels=1)
        frame = trace["stackFrames"][0]
        _position(frame, source, line)
        _require(frame["moduleId"] == dap.module and frame.get("synthetic", False) is False
                 and frame.get("presentationHint", "normal") == "normal", "Unexpected DAP frame")
        location = {"path": source.relative_to(source.parent.parent).as_posix(), "sha256": source_hash}
        stops.append({"stop": i, "reason": "breakpoint", "verified": True, "requestedLine": line,
                      "resolvedLine": frame["line"], "stackFrames": [{"line": line, "source": location}]})
        dap.request("continue", threadId=thread)
    exit_code = dap.wait("exited")["exitCode"]
    _require(type(exit_code) is int and exit_code == 0, "Fixture assertion failed")
    dap.wait("terminated")
    dap.request("disconnect", terminateDebuggee=True)
    _require(not dap.pending and not dap.requests, "Unexpected extra DAP messages")
    return stops


class _JobAccounting(ctypes.Structure):
    # JOBOBJECT_BASIC_ACCOUNTING_INFORMATION in winnt.h.
    _fields_ = [("times", ctypes.c_longlong * 4), ("page_faults", ctypes.c_uint32),
                ("total", ctypes.c_uint32), ("active", ctypes.c_uint32), ("terminated", ctypes.c_uint32)]


def _wait_empty(kernel, job):
    # Terminating the adapter can leave its debuggee holding the DLL briefly.
    info = _JobAccounting()
    deadline = time.monotonic() + 5
    while True:
        if not kernel.QueryInformationJobObject(job, 1, ctypes.byref(info), ctypes.sizeof(info), None):
            raise ctypes.WinError(ctypes.get_last_error())
        if not info.active:
            return
        if time.monotonic() >= deadline:
            raise TimeoutError("Isolated .NET job did not stop")
        time.sleep(0.01)


@contextmanager
def _owned(command, cwd, env, seconds, *, stdout=subprocess.PIPE):
    # Assign before sending launch. The timer can stop only this job and its descendants.
    kernel = ctypes.WinDLL("kernel32", use_last_error=True)
    kernel.CreateJobObjectW.restype = ctypes.c_void_p
    with subprocess.Popen(command, cwd=cwd, env=env, stdin=subprocess.PIPE, stdout=stdout,
                          stderr=subprocess.DEVNULL) as child:
        job = ctypes.c_void_p(kernel.CreateJobObjectW(None, None))
        if not job or not kernel.AssignProcessToJobObject(job, ctypes.c_void_p(child._handle)):
            error = ctypes.WinError(ctypes.get_last_error())
            child.kill()
            kernel.CloseHandle(job)
            raise error
        timed_out = threading.Event()

        def expire():
            timed_out.set()
            kernel.TerminateJobObject(job, 1)

        timer = threading.Timer(seconds, expire)
        try:
            timer.start()
            yield child
        finally:
            timer.cancel()
            timer.join()
            try:
                kernel.TerminateJobObject(job, 1)
                child.wait(timeout=5)
                _wait_empty(kernel, job)
            finally:
                kernel.CloseHandle(job)
            if timed_out.is_set():
                raise TimeoutError("Isolated .NET fixture timed out") from None


def _build(project, scratch, env):
    out = scratch / project.stem
    dotnet = shutil.which("dotnet")
    _require(dotnet, ".NET 10 SDK required")
    command = [dotnet, "build", project, *OPTIONS, "-p:RestoreConfigFile=" + str(scratch / "NuGet.Config"),
               "-p:BaseIntermediateOutputPath=" + str(out / "obj") + "/", "--output", out]
    with _owned(command, scratch, env, 60, stdout=subprocess.DEVNULL) as child:
        _require(child.wait() == 0, "Offline .NET build failed")
    return out / (project.stem + ".dll")


def _stage(root, names=("North", "South"), fixture=FIXTURE, *, appendix=None):
    files = {}
    for name in names:
        folder = root / name
        folder.mkdir()
        project = folder / (name + ".csproj")
        for src, dst in ((FIXTURE / "Project.csproj.in", project), (fixture / "Program.cs.in", folder / "Program.cs")):
            content = src.read_bytes().replace(b"__PROJECT__", name.encode())
            if appendix and dst.name == "Program.cs":
                content += b"\n" + appendix.read_bytes()
            with dst.open("xb") as file:
                file.write(content)
            files[dst] = hashlib.sha256(content).hexdigest()
    return files


def _adapter(debugger, scratch):
    # NetCoreDbg 3.2 fails configurationDone from a Cyrillic install path on Windows.
    if str(debugger).isascii():
        return debugger
    folder = scratch / "netcoredbg"
    folder.mkdir()
    for name in ("netcoredbg.exe", "dbgshim.dll", "ManagedPart.dll", "Microsoft.CodeAnalysis.dll",
                 "Microsoft.CodeAnalysis.CSharp.dll", "Microsoft.CodeAnalysis.CSharp.Scripting.dll",
                 "Microsoft.CodeAnalysis.Scripting.dll"):
        shutil.copyfile(debugger.parent / name, folder / name)
    return folder / debugger.name


def _build_fixture(project, scratch, env, inputs):
    source = project.parent / "Program.cs"
    path = project.relative_to(project.parent.parent).as_posix()
    files = {project: inputs[project], source: inputs[source]}
    _check_files(files)
    dll = _build(project, scratch, env)
    for ext in (".dll", ".pdb", ".deps.json", ".runtimeconfig.json"):
        artifact = dll.with_suffix(ext)
        files[artifact] = hashlib.sha256(artifact.read_bytes()).hexdigest()
    build = _fingerprint([path, OPTIONS, {p.name: digest for p, digest in files.items()}])
    return dll, files, build


def _capture_project(project, debugger, scratch, env, revision, inputs):
    source = project.parent / "Program.cs"
    path = project.relative_to(project.parent.parent).as_posix()
    dll, files, build = _build_fixture(project, scratch, env, inputs)
    rows = []
    for n in (0, 1):
        _check_files(files)
        with _owned([debugger, "--interpreter=vscode"], project.parent, env, 20) as child:
            dap = _Dap(child, dll)
            stops = _observe(dap, source, files[source], args=[str(n)], lines=LINES,
                             expected=(LINES[0], LINES[1], LINES[2 + n]))
            queue, message = _receipt(dap.output, dap.pid, dap.module, files[dll], files[source])
        _check_files(files)
        for stop, kind in zip(stops[:2], ("send", "receive")):
            stop["queueEvent"] = {"kind": kind, "queueId": queue, "messageId": message}
        run = {"project": path, "projectSha256": files[project], "revision": revision,
               "buildId": build, "testPassed": True, "sessionId": uuid.uuid4().hex,
               "processId": dap.pid, "stops": stops}
        rows.append(json.dumps({"codewaymarkObservations": run}) + "\n")
    query = {"project": path, "trace_file": f"{project.stem}/runs.jsonl", "revision": revision,
             "build_id": build}
    return query, rows


def _paths(root, debugger):
    root = root.resolve(strict=True)
    if any(root.iterdir()):
        raise FileExistsError("Expected a fresh directory")
    debugger = debugger.resolve(strict=True)
    _require(debugger.name == "netcoredbg.exe", "Expected a NetCoreDbg installation")
    return root, debugger


@contextmanager
def _environment(debugger):
    with tempfile.TemporaryDirectory() as directory:
        scratch = Path(directory).resolve()
        (scratch / "NuGet.Config").write_bytes(
            b"<configuration><packageSources><clear/></packageSources></configuration>")
        env = {k: os.environ[k] for k in ("SystemRoot", "PATH", "ProgramFiles") if k in os.environ}
        for key in ("DOTNET_CLI_HOME", "USERPROFILE", "APPDATA", "LOCALAPPDATA", "TEMP", "TMP"):
            env[key] = str(scratch)
        env.update(DOTNET_CLI_TELEMETRY_OPTOUT="1", DOTNET_NOLOGO="1",
                   DOTNET_CLI_WORKLOAD_UPDATE_NOTIFY_DISABLE="true",
                   DOTNET_ADD_GLOBAL_TOOLS_TO_PATH="false", DOTNET_GENERATE_ASPNET_CERTIFICATE="false")
        yield _adapter(debugger, scratch), scratch, env


def capture(root: Path, debugger: Path) -> list[dict]:
    """Run the fixed tests in a caller-owned empty directory on Windows."""
    root, debugger = _paths(root, debugger)
    inputs = _stage(root)
    revision = _fingerprint({p.relative_to(root).as_posix(): digest for p, digest in inputs.items()})
    with _environment(debugger) as (debugger, scratch, env):
        captures = [_capture_project(p, debugger, scratch, env, revision, inputs)
                    for p in inputs if p.suffix == ".csproj"]
    _check_files(inputs)
    for query, rows in captures:
        with (root / query["trace_file"]).open("x", encoding="utf-8", newline="\n") as writer:
            writer.writelines(rows)
    return [query for query, _ in captures]
