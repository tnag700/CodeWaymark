"""Replay one fresh two-process DAP export through both build_flow formats."""

import argparse
import json
import tempfile
import time
from pathlib import Path

from catalog30 import Client
from dap30 import capture


def negative_control(root, request):
    # Prepare the control before indexing so file updates cannot race publication.
    records = [json.loads(line) for line in (root / request["trace_file"]).read_bytes().splitlines()]
    records[0]["codewaymarkObservations"]["stops"][0]["resolvedLine"] = 2
    records[1]["codewaymarkObservations"]["buildId"] = "f" * 64
    for entry in records:
        frame = entry["codewaymarkObservations"]["stops"][0]["stackFrames"][0]
        frame["variables"] = {"unapproved": "private-canary"}
    export = root / "control.jsonl"
    export.write_text("".join(json.dumps(r) + "\n" for r in records), encoding="utf-8")
    return dict(request, trace_file=export.name)


def check_sites(saved, markdown, runs):
    decisions = [r["data"] for r in saved["rows"] if r["kind"] == "decision"]
    decision, = decisions
    assert decision["schema"] == 2 and decision["tail"]["kind"] == "action"
    claims = [*decision["branches"], decision["tail"]]
    section = markdown.split("## Видели в запуске", 1)[1]
    assert "позици" in section
    for hit, claim, literal in zip(runs, claims, ("False", "True"), strict=True):
        data = hit["data"]
        action = claim["action"]
        assert action["kind"] == data["action"] == "return"
        assert action["line"] == hit["line"] and action["standalone"] is True
        assert action["value"] == literal and action["value_status"] == "constant"
        assert data["basis"] == "site_reached" and "value" not in data
        assert literal not in section and literal not in hit["label"]
        for field in ("claim_id", "claim_version"):
            assert len(claim[field]) == 64 and claim[field] == data[field]


def verify(binary, root):
    start = time.monotonic()
    request = capture(root)
    elapsed = time.monotonic() - start
    control = negative_control(root, request)
    client = Client(binary, root)
    args = dict(project_path=str(root), file="rules.py", symbol="check", include_outcomes=True)

    def call(tool, **params):
        result = client.send("tools/call", dict(name=tool, arguments=params))
        return result["structuredContent"]

    def build(**extra):
        page = call("build_flow", **args, **extra)
        path = root / page["document"]
        markdown = path.read_text(encoding="utf-8")
        saved = json.loads(path.with_suffix(".json").read_bytes())
        assert not page["next_cursor"] and not saved["stale"]
        assert "n <= 0" in markdown
        if extra.get("behavior_version") == 2:
            assert page["behavior_version"] == saved["behavior_version"] == 2
            assert page["incomplete_reasons"] == saved["incomplete_reasons"]
            reasons = saved["incomplete_reasons"]
            assert reasons["analysis"] == []
            assert bool(reasons["observations"]) == saved["incomplete"] == page["incomplete"]
            assert ("## Неподтверждённые наблюдения" in markdown) == saved["incomplete"]
        return page, markdown, saved

    def replay(frames, **options):
        original, md, static = build(**options)
        assert "Видели в запуске" not in md and "observations" not in static
        page, md, saved = build(observations=request, **options)
        assert original["document"] == page["document"] and static["rows"] == saved["rows"]
        assert "## Видели в запуске" in md
        runs = saved["observations"]
        assert len(runs) == 2 and not page["incomplete"]
        for hit, (line, arm, value) in zip(runs, [(3, "then", "False"), (4, "otherwise", "True")]):
            data = hit["data"]
            assert hit["kind"] == "observed_outcome" and hit["provenance"] == "observed"
            assert frames[data["scope"]] == hit["line"] == line
            assert data["branch"] == arm
            if options.get("behavior_version") != 2:
                assert data["value"] == value
            assert data["build"] == request["build_id"] and data["build"] in md
            assert data["revision"] == data["sha256"] == request["revision"]
            assert data["scope"] in md and f"rules.py:{line}" in md
            assert any(r["data"] == data for r in page["rows"])
        if options.get("behavior_version") == 2:
            check_sites(saved, md, runs)

        rejected, md, saved = build(observations=control, **options)
        assert rejected["incomplete"] and saved["incomplete"]
        assert [r["kind"] for r in saved["observations"]] == ["observation_gap"] * 2
        assert saved["observations"][1]["data"]["build"] is None
        assert md.count("не подтверждена") == 2
        assert "## Видели в запуске" not in md and "## Неподтверждённые наблюдения" in md
        if options.get("behavior_version") == 2:
            assert {r["label"] for r in saved["observations"]} == set(saved["incomplete_reasons"]["observations"])
        for text in (md, json.dumps(saved), json.dumps(rejected)):
            assert "observed_outcome" not in text and "private-canary" not in text and "f" * 64 not in text
        if options.get("behavior_version") == 2:
            _, md, restored = build(**options)
            assert "## Видели в запуске" in md and not restored["incomplete"]
            assert restored["rows"] == static["rows"]
            assert sorted(restored["observations"], key=lambda row: row["line"]) == runs
            cleared = call("observation_history", project_path=str(root), operation="clear")
            assert cleared["deleted"] == 2
        _, md, reset = build(**options)
        assert "Видели в запуске" not in md and reset == static
        return dict(document=page["document"], observations=runs, rejected=2)

    try:
        tools = client.send("tools/list", {})["tools"]
        flow = next(t for t in tools if t["name"] == "build_flow")
        assert {"observations", "behavior_version"} <= flow["inputSchema"]["properties"].keys()
        client.ask("check")
        trace = call("inspect_trace", project_path=str(root), trace_file=request["trace_file"],
                     revision=request["revision"])
        frames = {r["data"]["scope"]: r["line"] for r in trace["rows"] if r["kind"] == "dap_frame"}
        assert sorted(frames.values()) == [3, 4]
        legacy = replay(frames)
        current = replay(frames, behavior_version=2)
        assert legacy["document"] != current["document"]
        return dict(dap_seconds=round(elapsed, 2), total_seconds=round(time.monotonic() - start, 2),
                    **legacy, behavior_v2=current)
    finally:
        client.close()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    options = parser.parse_args()
    if not __debug__:
        parser.error("Run with assertions enabled")
    with tempfile.TemporaryDirectory() as directory:
        print(json.dumps(verify(options.binary.resolve(strict=True), Path(directory)),
                         ensure_ascii=False, indent=2))
