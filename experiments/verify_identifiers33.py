"""Replay a real decision and controlled renames through the stdio MCP server."""
import argparse
from contextlib import closing
from hashlib import sha256
import json
import os
from pathlib import Path
import re
import subprocess

from catalog30 import Client, CORE
from snapshot30 import temporary_snapshot
from verify_callbacks33 import REVISION
from verify_owner33 import PROGRAM, HELPER, TARGET, trace
from verify_search33 import ask
from verify_semantics31 import require

SOURCE = CORE + "SelfBuild/"
RENAMES = {
    "WatchdogPolicy": "A1", "WatchdogAction": "B2", "Decide": "a7",
    "RestartNewVersion": "N1", "RestartSameVersion": "N2", "GiveUp": "N3",
    "RestartRequest": "C3", "ExitCode": "D4", "exitCode": "u",
    "restartMarker": "v", "consecutiveCrashes": "w", "maxConsecutiveCrashes": "z",
}


def migration(binary, old_adapter):
    with temporary_snapshot("gw33-adapter-") as work:
        root = Path(work)
        for file, body in {"Runner.cs": PROGRAM, "Helper.cs": HELPER, "Target.cs": TARGET}.items():
            (root / file).write_text(body, encoding="utf-8")
        env = dict(os.environ, CODEWAYMARK_ROSLYN=str(old_adapter.resolve(strict=True)))
        with closing(Client(binary, root, env=env)) as old:
            old.ask("initial index")
            before = trace(old, "Launch")
            require(before["incomplete"] and not before["rows"], "legacy adapter silently accepted")
        with closing(Client(binary, root)) as new:
            new.ask("reopen existing index")
            after = trace(new, "Launch")
            require(after["total"] == 1 and after["rows"][0]["data"]["steps"][0]["callback"]["id"],
                    "unchanged model did not upgrade")
        return {"old_partial": before["incomplete"], "old_paths": before["total"], "new_paths": after["total"]}


def measure(binary, sources, variant):
    with temporary_snapshot("gw33-rename-") as work:
        root = Path(work)
        renames = {"original": {}, "short": {"Decide": "a7"},
                   "translit": {"Decide": "ProveritPerezapusk"}, "opaque": RENAMES}[variant]
        for name, body in sources.items():
            body = re.sub(r"\b\w+\b", lambda m: renames.get(m[0], m[0]), body)
            (root / (renames.get(name, name) + ".cs")).write_text(body, encoding="utf-8")
        result = {}
        with closing(Client(binary, root)) as client:
            client.ask("initial index")
            for question in ["restart after a crash", "restarting after crashes", "crashed restarting",
                             "перезапуск после падения", "a7()", "x9() restart marker"]:
                data, _ = ask(client, question, "bilingual")
                first = next(iter(data.get("candidates", [])), {})
                result[question] = first.get("from") if data["status"] == "supported" else None
                if result[question]:
                    require(first["branches"][0]["condition"] == (
                        "u == C3.D4 && v" if variant == "opaque"
                        else "exitCode == RestartRequest.ExitCode && restartMarker"
                    ), f"wrong guard {first['branches'][0]['condition']}")
        return result


def run(args):
    sources = {name: subprocess.check_output(
        ["git", "-C", str(args.qs), "show", f"{REVISION}:{SOURCE}{name}.cs"]).decode("utf-8-sig")
        for name in ("WatchdogPolicy", "RestartRequest")}
    report = dict(revision=REVISION, binary_sha256=sha256(args.binary.read_bytes()).hexdigest())
    if args.old_adapter:
        report["migration"] = migration(args.binary, args.old_adapter)
    if args.before:
        report["previous"] = measure(args.before, sources, "short")
    for mode in ("original", "short", "translit", "opaque"):
        report[mode] = measure(args.binary, sources, mode)
    args.output.write_text(json.dumps(report, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    for mode, name in (("original", "WatchdogPolicy::Decide"), ("translit", "WatchdogPolicy::ProveritPerezapusk"),
                       ("short", "WatchdogPolicy::a7"), ("opaque", "A1::a7")):
        for question, actual in report[mode].items():
            qualified = "Shoggoth.Core.SelfBuild::" + name
            expected = qualified if mode != "opaque" else None
            if question == "a7()":
                expected = qualified if mode in ("short", "opaque") else None
            if question.startswith("x9()"):
                expected = None
            require(actual == expected, f"{mode}: {question} returned {actual}, expected {expected}")
    print("verified exact names, English inflections, Russian queries and evidence limits")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("qs", type=Path)
    parser.add_argument("--before", type=Path)
    parser.add_argument("--old-adapter", type=Path)
    parser.add_argument("--output", type=Path, required=True)
    run(parser.parse_args())
