"""A/B/A check of a single control-flow mutation in a disposable local QS export."""
from pathlib import Path
import argparse
import hashlib
import json
import re
import subprocess
import tempfile
import time
from snapshot30 import export_snapshot
import xml.etree.ElementTree as ET

REV = "fceb8ee397c0bf8beb7d45823539c52296b85a4f"
TEST = "Shoggoth.Core.Tests.CoreReviewTests.R07_RestartAfterHistoryAppendMustNotReplayTheSameDelivery"
PROJECT = "tests/Shoggoth.Core.Tests/Shoggoth.Core.Tests.csproj"
SOURCE = "src/Shoggoth.Core/Runtime/AgentSupervisor.cs"
FILTER = "FullyQualifiedName=" + TEST
PRED = b"delivered.Contains(message.DeliveryId)"


def run(cmd, root):
    return subprocess.run(cmd, cwd=root, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=180)


def study(work, qs):
    src = work / 'project'
    export_snapshot(qs, REV, src)
    feed = work / "empty-feed"
    feed.mkdir()
    flags = ["--disable-build-servers", "-m:1"]
    run(["dotnet", "restore", PROJECT, "--source", feed, "-p:NuGetAudit=false", *flags], src).check_returncode()
    path = src / SOURCE
    original = path.read_bytes()
    assert original.count(PRED) == 1 and PRED in original.splitlines()[2808]
    mutant = original.replace(PRED, b"!" + PRED)
    assert len(mutant) == len(original) + 1
    results = []
    for name, body in [("original", original), ("inverted", mutant), ("restored", original)]:
        path.write_bytes(body)
        start = time.monotonic()
        result = run(["dotnet", "test", PROJECT, "--no-restore", "-c", "Release", "--filter", FILTER,
                      "--results-directory", work, "--logger", "trx;LogFileName="+name+".trx", *flags], src)
        entry, = ET.parse(work / (name+".trx")).findall(".//{*}UnitTestResult")
        assert entry.get("testName") == TEST
        row = dict(variant=name, file_sha256=hashlib.sha256(body).hexdigest(),
                   outcome=entry.get("outcome"), exit=result.returncode, duration=entry.get("duration"),
                   wall_seconds=round(time.monotonic()-start, 2))
        if body == mutant:
            msg = entry.findtext(".//{*}Message", "")
            stack = entry.findtext(".//{*}StackTrace", "")
            row["failed_assertion"] = msg.splitlines()[0][:80] if msg else ""
            row["expected_site"] = bool(re.search(r"CoreReviewTests.cs[^\n]*382\b", stack))
        print(row, flush=True)
        results.append(row)
    assert [r["outcome"] for r in results] == ["Passed","Failed","Passed"]
    assert results[1]["expected_site"] and "Assert.NotEqual" in results[1]["failed_assertion"]
    assert results[0]["exit"] == results[2]["exit"] == 0 and results[1]["exit"] != 0
    return dict(revision=REV, test=TEST, file=SOURCE, line=2809, cases=results)


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("Run with assertions enabled")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("qs", type=Path)
    parser.add_argument("--output", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="gw-restore-aba-") as directory:
        data = study(Path(directory), args.qs)
    if args.output:
        args.output.write_text(json.dumps(data, indent=2) + "\n", encoding="utf-8")
