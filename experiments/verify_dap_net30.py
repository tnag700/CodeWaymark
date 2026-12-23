"""Replay four real C# DAP runs through CodeWaymark with and without Roslyn."""
import argparse
import hashlib
import json
import os
import tempfile
import time
from pathlib import Path

from catalog30 import Client
from dap_net30 import capture


def controls(root, query):
    rows = [json.loads(line) for line in (root / query["trace_file"]).read_bytes().splitlines()]
    first, second = [r["codewaymarkObservations"]["stops"] for r in rows]
    del first[1]["queueEvent"]["messageId"]
    second[1]["queueEvent"]["messageId"] = first[0]["queueEvent"]["messageId"]
    for stops in (first, second):
        stops[0]["stackFrames"][0]["variables"] = {"unapproved": "private-canary"}
    path = root / "control.jsonl"
    path.write_text("".join(json.dumps(r) + "\n" for r in rows), encoding="utf-8")
    return dict(query, trace_file=path.name)


def replay(binary, root, queries, roslyn):
    started = time.monotonic()
    control = controls(root, queries[0])
    env = None if roslyn else dict(os.environ, CODEWAYMARK_ROSLYN=str(root / "absent.dll"))
    client = Client(binary, root, env=env)
    samples, documents, scopes = [], set(), set()

    def call(tool, **params):
        result = client.send("tools/call", dict(name=tool, arguments=dict(project_path=str(root), **params)))
        return result["structuredContent"]

    def build(file, symbol, query=None):
        # Exercise paging on one positive case. Keep the controls to one request each.
        paged = symbol == "Post" and query == queries[0] and file.startswith("North/")
        args = dict(file=file, symbol=symbol, include_outcomes=True, include_inferred=True,
                    page_size=6 if paged else 100, budget_tokens=6000)
        if query:
            args["observations"] = query if symbol == "Check" else dict(query, target="queue")
        page = call("build_flow", **args)
        rows = list(page["rows"])
        while page["next_cursor"]:
            previous = page["next_cursor"]
            page = call("build_flow", **args, cursor=previous)
            assert page["next_cursor"] != previous
            rows.extend(page["rows"])
        path = root / page["document"]
        saved = json.loads(path.with_suffix(".json").read_bytes())
        md = path.read_text(encoding="utf-8")
        assert len(rows) == page["total"] and not saved["stale"]
        assert page["incomplete"] == saved["incomplete"]
        observed = any(r["kind"] != "observation_gap" for r in saved.get("observations", []))
        assert ("## Видели в запуске" in md) == observed
        assert ("## Неподтверждённые наблюдения" in md) == any(
            r["kind"] == "observation_gap" for r in saved.get("observations", []))
        if query:
            assert ("квитанции" in md) == (symbol == "Post")
            assert ("Остановка на строке возврата" in md) == (symbol == "Check" and observed)
        assert ("observations" in saved) == bool(query)
        for obs in saved.get("observations", []):
            assert any(row["data"] == obs["data"] and row["kind"] == obs["kind"] for row in rows)
        for text in (md, json.dumps(saved), json.dumps(rows)):
            assert all(value not in text for value in private)
        return page["document"], saved, md

    try:
        client.ask("Check")
        private = {"private-canary", "runs.jsonl", "control.jsonl"}
        for q in queries:
            for record in (root / q["trace_file"]).read_bytes().splitlines():
                run = json.loads(record)["codewaymarkObservations"]
                event = run["stops"][0]["queueEvent"]
                private.update([run["sessionId"], event["queueId"], event["messageId"]])
        for index, query in enumerate(queries):
            project = query["project"]
            folder = Path(project).parent
            file = (folder / "Program.cs").as_posix()
            card = root / ".codewaymark/cards" / (file + ".json")
            analyzer = json.loads(card.read_bytes())["analyzer"]
            assert analyzer == ("Roslyn" if roslyn else "Tree-sitter"), analyzer
            trace = call("inspect_trace", trace_file=query["trace_file"], revision=query["revision"])
            frames = {(r["data"]["scope"], r["data"]["stop"]): r["line"] for r in trace["rows"]
                      if r["kind"] == "dap_frame" and r["file"] == file and r["data"]["breakpoint"] == "verified"}
            assert len(frames) == 6 and not trace["incomplete"]
            current = {scope for scope, _ in frames}
            assert len(current) == 2 and not current.intersection(scopes)
            scopes.update(current)
            for symbol in ("Check", "Post"):
                doc, static, _ = build(file, symbol)
                assert doc not in documents
                documents.add(doc)
                path, saved, md = build(file, symbol, query)
                assert doc == path and static["rows"] == saved["rows"]
                assert all(row["provenance"] != "observed" for row in static["rows"])
                kinds = [row["kind"] for row in static["rows"]]
                if symbol == "Check":
                    assert "rule" in kinds and ("semantic_gap" in kinds) == (not roslyn)
                else:
                    assert kinds.count("queue") == int(roslyn)
                hits = saved["observations"]
                assert {r["data"]["scope"] for r in hits} == current and len(hits) == 2
                for i, hit in enumerate(hits):
                    data = hit["data"]
                    scope = data["scope"]
                    assert data["project"] == project and data["revision"] == query["revision"]
                    assert data["project_sha256"] == hashlib.sha256((root / project).read_bytes()).hexdigest()
                    assert data["build"] == query["build_id"] and data["build"] in md
                    assert hit["file"] == file and project in md and scope in md
                    if symbol == "Check":
                        assert hit["kind"] == "observed_outcome" and hit["provenance"] == "observed"
                        assert hit["line"] == frames[scope, 3] == 29 + i
                        assert data["value"] == ("false", "true")[i]
                        assert data["branch"] == ("then", "otherwise")[i]
                        assert f"{file}:{29 + i}" in md
                    elif roslyn:
                        assert hit["kind"] == "observed_queue" and hit["provenance"] == "observed"
                        assert hit["line"] == frames[scope, 1] == 15
                        assert hit["to"] == dict(file=file, line=frames[scope, 2]) and frames[scope, 2] == 21
                        assert data["from"].endswith("::Post") and data["to"].endswith("::Read")
                        assert data["channel"] == "Program.Inbox" and data["correlation"] in md
                        assert f"{file}:15" in md and f"{file}:21" in md
                    else:
                        assert saved["incomplete"] and hit["kind"] == "observation_gap"
                        assert "доставка не подтверждена" in md
                samples.append(dict(project=project, entry=symbol, document=doc,
                                    incomplete=saved["incomplete"], observations=hits))
                _, swapped, _ = build(file, symbol, queries[1 - index])
                assert swapped["incomplete"] and [r["kind"] for r in swapped["observations"]] == ["observation_gap"] * 2
                if index == 0:
                    _, changed, _ = build(file, symbol, control)
                    expected = "observed_outcome" if symbol == "Check" else "observation_gap"
                    assert [r["kind"] for r in changed["observations"]] == [expected] * 2
                _, reset, _ = build(file, symbol)
                assert reset == static
        return dict(analyzer=analyzer, seconds=round(time.monotonic() - started, 2),
                    rejected_foreign=8, uncorrelated_gaps=2, samples=samples)
    finally:
        client.close()


def verify(binary, debugger):
    with tempfile.TemporaryDirectory() as first, tempfile.TemporaryDirectory() as second:
        root, fallback = Path(first), Path(second)
        start = time.monotonic()
        queries = capture(root, debugger)
        elapsed = time.monotonic() - start
        assert len(queries) == 2 and queries[0]["build_id"] != queries[1]["build_id"]
        for query in queries:
            folder = Path(query["project"]).parent
            (fallback / folder).mkdir()
            for name in (query["project"], query["trace_file"], folder / "Program.cs"):
                (fallback / name).write_bytes((root / name).read_bytes())
        runs = [replay(binary, root, queries, True), replay(binary, fallback, queries, False)]
        return dict(dap_seconds=round(elapsed, 2), total_seconds=round(time.monotonic() - start, 2),
                    processes=4, stops=12, replays=runs)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("debugger", type=Path)
    options = parser.parse_args()
    if not __debug__:
        parser.error("Run with assertions enabled")
    print(json.dumps(verify(options.binary.resolve(strict=True), options.debugger.resolve(strict=True)),
                     indent=2, ensure_ascii=False))
