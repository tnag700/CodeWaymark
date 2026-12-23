"""Replay the pinned R07 test via xUnit and a second process under NetCoreDbg on Windows."""
import argparse
from contextlib import closing
import ctypes
from hashlib import sha256
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import time
import uuid
import xml.etree.ElementTree as ET

from catalog30 import Client
from dap_net30 import _Dap, _Points, _check_files, _environment, _fingerprint, _owned, _position, _require
from snapshot30 import export_snapshot
from verify_control32 import SUPERVISOR, explain, query, verify_policy
from verify_r07_32 import FILTER, PRED, PROJECT, REV, SOURCE, TEST
from verify_semantics31 import read_pages

CORE = "src/Shoggoth.Core/Shoggoth.Core.csproj"
LINES = (2809, 2810, 2815)
HOST = """<Project Sdk="Microsoft.NET.Sdk">
  <PropertyGroup>
    <TargetFramework>net10.0</TargetFramework>
    <OutputType>Exe</OutputType>
    <ImplicitUsings>enable</ImplicitUsings>
  </PropertyGroup>
  <ItemGroup>
    <ProjectReference Include="../project/{project}" />
  </ItemGroup>
</Project>""".format(project=PROJECT)

# The test body and source project are unchanged. Only the fixed driver lives in a sibling project.
DRIVER = """using System.Reflection.Metadata;
using System.Reflection.PortableExecutable;
using System.Security.Cryptography;
using Shoggoth.Core.Runtime;
using Shoggoth.Core.Tests;

static string Hash(string path) => Convert.ToHexStringLower(SHA256.HashData(File.ReadAllBytes(path)));
var core = typeof(AgentSupervisor).Assembly;
var dll = core.Location;
using var pe = new PEReader(File.OpenRead(dll));
if (!pe.TryOpenAssociatedPortablePdb(dll, File.OpenRead, out var provider, out var pdb)
    || pdb != Path.ChangeExtension(dll, ".pdb")) throw new InvalidDataException();
using (provider) {
    var reader = provider.GetMetadataReader();
    var document = reader.Documents.Select(reader.GetDocument)
        .Single(d => reader.GetString(d.Name) == args.Single());
    if (reader.GetGuid(document.HashAlgorithm) != new Guid("8829d00f-11b8-4213-878b-770e8597ac16")
        || Convert.ToHexStringLower(reader.GetBlobBytes(document.Hash)) != Hash(args[0]))
        throw new InvalidDataException();
}
using (var test = new CoreReviewTests())
    await test.R07_RestartAfterHistoryAppendMustNotReplayTheSameDelivery();
Console.WriteLine($"pass {Environment.ProcessId} {core.ManifestModule.ModuleVersionId} {Hash(dll)} {Hash(pdb)} {Hash(args[0])}");
"""


def digest(path):
    return sha256(path.read_bytes()).hexdigest()


def verify_receipt(output, pid, module, dll, pdb, source):
    _require(output.splitlines() == [f"pass {pid} {module} {dll} {pdb} {source}"],
             "R07 driver receipt or selected debug process mismatch")


def test_outcome(path):
    rows = ET.parse(path).findall(".//{*}UnitTestResult")
    _require(len(rows) == 1 and rows[0].get("testName") == TEST and rows[0].get("outcome") == "Passed",
             "Expected exactly one successful xUnit R07 case")
    return "Passed"


def verify_frames(report, lines, source):
    rows = report["rows"]
    _require(not report["incomplete"] and report["next_cursor"] is None and len(rows) == len(lines),
             "Incomplete DAP frame report")
    frames = sorted(rows, key=lambda row: row["data"]["stop"])
    for n, (row, line) in enumerate(zip(frames, lines, strict=True), 1):
        data = row["data"]
        _require(row["kind"] == "dap_frame" and row["file"] == source and row["line"] == line
                 and data["stop"] == n and data["frame"] == 0 and data["synthetic"] is False
                 and data["breakpoint"] == "verified" and data["scope"]
                 and data["scope"] == frames[0]["data"]["scope"],
                 "Live trace disagrees with the verified DAP stop")


def verify_gap(page, matched_build):
    observed = [r for r in page["rows"] if r["kind"].startswith(("observation_", "observed_"))]
    _require(page["incomplete"] and len(observed) == 1 and observed[0]["kind"] == "observation_gap",
             "An R07 frame must not be interpreted as a return")
    gap = observed[0]
    _require(gap["data"]["build"] == matched_build
             and (gap["label"] == "другая сборка") == (matched_build is None),
             "Build mismatch and missing return must be distinguishable")


def dotnet(work, env, *args):
    with _owned([shutil.which("dotnet"), *args], work, env, 180, stdout=subprocess.PIPE) as proc:
        output = proc.stdout.read()
        if proc.wait() != 0:
            # Keep raw output private and ephemeral. A failing tool reports only error codes.
            codes = sorted(set(re.findall(rb"\b(?:NU|CS|MSB|NETSDK)\d{4}\b", output)))
            raise RuntimeError(f"dotnet {args[0]} failed: {codes}")


def prepare(work, env):
    probe = work / "driver"
    probe.mkdir()
    (probe / "Program.cs").write_text(DRIVER, encoding="utf-8")
    (probe / "Probe.csproj").write_text(HOST, encoding="utf-8")
    flags = ["--disable-build-servers", "-m:1"]
    dotnet(work, env, "restore", "driver/Probe.csproj", "--configfile", "NuGet.Config",
           "-p:NuGetAudit=false", *flags)
    dotnet(work, env, "build", "driver/Probe.csproj", "--no-restore", "-c", "Debug", *flags)
    bin_dir = Path("bin/Debug/net10.0")
    output = probe / bin_dir
    test_dir = work / "project" / Path(PROJECT).parent / bin_dir
    shared = ["Shoggoth.Core.dll", "Shoggoth.Core.pdb", "Shoggoth.Core.Tests.dll", "Shoggoth.Core.Tests.pdb"]
    files = {output / name: digest(output / name) for name in [*shared, "Probe.dll", "Probe.deps.json",
                                                             "Probe.runtimeconfig.json"]}
    for name in shared:
        files[test_dir / name] = files[output / name]
    for name in (CORE, SOURCE, PROJECT, "tests/Shoggoth.Core.Tests/CoreReviewTests.cs"):
        path = work / "project" / name
        files[path] = digest(path)
    _check_files(files)
    dotnet(work / "project", env, "test", PROJECT, "--no-build", "-c", "Debug", "--filter", FILTER,
           "--results-directory", str(work), "--logger", "trx;LogFileName=case.trx", *flags)
    _check_files(files)
    return output, files, test_outcome(work / "case.trx")


def observe(dap, output, source, *, cancel):
    caps = dap.request("initialize", adapterID="coreclr", linesStartAt1=True, pathFormat="path")
    _require(caps["supportsConfigurationDoneRequest"] is True, "Debugger lacks configurationDone")
    dap.send("launch", program=shutil.which("dotnet"), cwd=str(output),
             args=[str(output / "Probe.dll"), str(source)], stopAtEntry=False)
    dap.wait("initialized")
    points = dap.request("setBreakpoints", source={"path": str(source)},
                         breakpoints=[{"line": line} for line in LINES])
    dap.points = _Points(source, points["breakpoints"], LINES)
    dap.request("configurationDone")
    dap.wait("launch")
    hits = []
    while True:
        stopped = dap.wait("stopped")
        thread = stopped["threadId"]
        _require(dap.pid and dap.module and not dap.points.pending and stopped["reason"] == "breakpoint"
                 and type(thread) is int and thread > 0, "Process, symbols or breakpoint mismatch")
        frame = dap.request("stackTrace", threadId=thread, startFrame=0, levels=1)["stackFrames"][0]
        line = frame["line"]
        _position(frame, source, line)
        _require(line in LINES and frame["moduleId"] == dap.module
                 and frame.get("synthetic", False) is False and "RestoreSessions" in frame["name"],
                 "Unexpected module or frame")
        hits.append(line)
        if cancel:
            _require(hits == [LINES[0]], "Unexpected stop before cancellation")
            dap.request("disconnect", terminateDebuggee=True)
            return []
        _require(len(hits) <= 8, "Unexpected loop in R07")
        dap.request("continue", threadId=thread)
        if line == LINES[-1]:
            break
    _require(dap.wait("exited")["exitCode"] == 0, "R07 driver assertion failed")
    dap.wait("terminated")
    dap.request("disconnect", terminateDebuggee=True)
    _require(not dap.requests and not dap.pending, "Unexpected extra DAP messages")
    return hits


def replay(debugger, env, root, output, files):
    dll = output / "Shoggoth.Core.dll"
    source = root / SOURCE
    for cancel in (True, False):
        _check_files(files)
        with _owned([debugger, "--interpreter=vscode"], output, env, 45) as child:
            dap = _Dap(child, dll)
            hits = observe(dap, output, source, cancel=cancel)
        # _owned waits for zero active processes, including on cancellation.
        _check_files(files)
        if cancel:
            _require(not hits and not dap.output, "Cancelled test produced a success receipt")
    verify_receipt(dap.output, dap.pid, dap.module, files[dll], files[dll.with_suffix(".pdb")], files[source])
    _require(hits == [2809, 2809, 2810, 2815], f"Unexpected R07 stops: {hits}")
    return hits, dap.pid


def inspect(client, capture, manifest):
    path = client.root / "r07.json"
    run = dict(capture, project=manifest, projectSha256=digest(client.root / manifest))
    path.write_text(json.dumps({"codewaymarkObservations": run}), encoding="utf-8")
    args = dict(project_path=str(client.root), revision=REV, trace_file=path.name)
    return client.send("tools/call", dict(name="inspect_trace", arguments=args))["structuredContent"]


def verify_live(binary, root, files, hits, pid, build, xunit):
    source = root / SOURCE
    local = root / Path(CORE).parent
    descriptor = dict(path=SUPERVISOR, sha256=files[source])
    stops = [dict(stop=i, reason="breakpoint", verified=True, requestedLine=line, resolvedLine=line,
                  stackFrames=[dict(line=line, source=descriptor)]) for i, line in enumerate(hits, 1)]
    run = dict(sessionId=uuid.uuid4().hex, processId=pid, revision=REV, buildId=build,
               testId=TEST, testPassed=xunit == "Passed",
               stops=stops)
    declaration = next(n for n, line in enumerate(source.read_bytes().splitlines(), 1)
                       if b"public int RestoreSessions()" in line)
    with closing(Client(binary, local)) as client:
        manifest = Path(CORE).name
        verify_frames(inspect(client, run, manifest), hits, SUPERVISOR)
        for name, wrong in (("processId", pid + 1), ("sessionId", "other-run"), ("buildId", "0" * 64)):
            frame = stops[0]["stackFrames"][0]
            frame[name] = wrong
            invalid = inspect(client, run, manifest)
            _require(invalid["incomplete"] and len(invalid["rows"]) < len(hits), "Foreign frame accepted")
            del frame[name]
        verify_frames(inspect(client, run, manifest), hits, SUPERVISOR)
        args = query(SUPERVISOR, "RestoreSessions", declaration, "Enqueue")
        _, data = explain(client, args)
        policy = verify_policy(data, False)
        _require(policy["sha256"] == files[source], "Control refers to different source")
        # Line 2809 contains two operations. Record physical frames only, never a return claim.
        for expected in (_fingerprint([build, "foreign"]), build):
            request = dict(trace_file="r07.json", revision=REV, project=manifest, build_id=expected)
            verify_gap(read_pages(client, dict(args, observations=request)), build if expected == build else None)
    with closing(Client(binary, root)) as client:
        descriptor["path"] = SOURCE
        verify_frames(inspect(client, run, CORE), hits, SOURCE)
        wrong = inspect(client, run, PROJECT)
        _require(wrong["incomplete"] and not wrong["rows"], "Other .csproj accepted")
    return policy["control_dependency_id"]


def study(binary, qs, debugger):
    debugger = debugger.resolve(strict=True)
    _require(debugger.name == "netcoredbg.exe", "Expected NetCoreDbg for Windows")
    ctypes.windll.kernel32.SetErrorMode(3)
    with _environment(debugger) as (adapter, work, env):
        env.update(DOTNET_PROCESSOR_COUNT="4", MSBUILDDISABLENODEREUSE="1",
                   NUGET_PACKAGES=os.environ.get("NUGET_PACKAGES", str(Path.home() / ".nuget/packages")))
        root = work / "project"
        export_snapshot(qs, REV, root)
        _require(PRED in (root / SOURCE).read_bytes().splitlines()[2808], "Pinned guard changed")
        output, files, xunit = prepare(work, env)
        build = _fingerprint({p.relative_to(work).as_posix(): value for p, value in files.items()})
        hits, pid = replay(adapter, env, root, output, files)
        control = verify_live(binary, root, files, hits, pid, build, xunit)
        _check_files(files)
        return dict(revision=REV, test=TEST, xunit=xunit, driver="Passed", source=SOURCE,
                    sha256=files[root / SOURCE], build_id=build, control_dependency_id=control,
                    dap_lines=hits, matched_module_and_pid=True, pdb_document_verified=True,
                    cancelled_and_drained=True, foreign_project_rejected=True, foreign_build_rejected=True,
                    return_claim=False, binary_sha256=digest(binary))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("qs", type=Path)
    parser.add_argument("debugger", type=Path)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    start = time.monotonic()
    report = study(args.binary.resolve(strict=True), args.qs, args.debugger)
    report["seconds"] = round(time.monotonic() - start, 2)
    args.output.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    print(report["seconds"], report["xunit"], report["dap_lines"])
