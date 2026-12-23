"""Replay two real debugpy runs through stdio, including restart, edits and cleanup."""
import argparse
from contextlib import closing
from hashlib import sha256
import json
from pathlib import Path
import time

from catalog30 import Client
from dap30 import capture, FIXTURE, LINES
from snapshot30 import temporary_snapshot
from verify_semantics31 import match_rows, read_active, read_pages as fetch_pages, require


QUERY = dict(file="rules.py", symbol="check", line=1, include_outcomes=True, behavior_version=2)
MARKER = "private-variable-not-for-storage"
SIGNALS = dict(test="passed", debugger="site_reached", broker="not_measured", storage="not_measured")


def read_pages(client, query):
    # Replacing an export can race the index generation guard. That rejection is
    # pre-publication. Retry only that specific response from the first page.
    deadline = time.monotonic() + 5
    while True:
        try:
            return fetch_pages(client, query)
        except RuntimeError as error:
            if "Индекс изменился во время обхода" not in str(error) or time.monotonic() >= deadline:
                raise
            time.sleep(.1)


def key(data):
    return data["claim_id"], data["claim_version"]


def document(root, path, guard, expected, page=None):
    doc, md = read_active(root, path, QUERY)
    observations = doc.get("observations", [])
    if page is not None:
        require(page["document"] == path, "changing evidence created another scenario")
        match_rows(page, dict(doc, rows=doc["rows"] + observations))
    decision, = [r["data"] for r in doc["rows"] if r["kind"] == "decision"]
    branch, = decision["branches"]
    require(branch["condition"] == guard and guard in md, "wrong guard in active pair")
    claims = {r["action"]["line"]: key(r) for r in (branch, decision["tail"])}
    hits = [r for r in observations if r["kind"] == "observed_outcome"]
    require(len(hits) == expected, f"expected {expected} observations, got {len(hits)}")
    require(("## Видели в запуске" in md) == bool(expected), "wrong observation heading")
    if hits:
        require(len(observations) == len(hits), "unexpected gap for a verified capture")
        require({r["line"]: key(r["data"]) for r in hits} == claims, "wrong claim binding")
        require(all(r["data"]["basis"] == "site_reached" and "value" not in r["data"] for r in hits),
                "a breakpoint was presented as a measured value")
        require(all(r["data"]["signals"] == SIGNALS for r in hits), "mixed observation sources")
    return claims


def history(client, **options):
    query = dict(project_path=str(client.root), **options)
    return client.send("tools/call", dict(name="observation_history", arguments=query))["structuredContent"]


def check_history(client, claims, build, forbidden, **options):
    result = history(client, **options)
    rows = result["rows"]
    require(result["total"] == len(rows) == len(claims), "missing or duplicated history")
    require({key(row) for row in rows} == set(claims), "wrong claim version in history")
    require(all(row["build"] == build and row["conflict"] is False for row in rows),
            "wrong build or unexpected conflict")
    require(all(row["signals"] == SIGNALS for row in rows), "history changed observation sources")
    check_private(json.dumps(result, ensure_ascii=False).encode(), forbidden)


def check_private(raw, forbidden):
    for text in forbidden:
        require(text.encode() not in raw and json.dumps(text, ensure_ascii=False)[1:-1].encode() not in raw,
                "raw input leaked into history")


def check_gaps(client, query, path, guard):
    page = read_pages(client, query)
    document(client.root, path, guard, 0, page)
    require(page["incomplete"] and sum(r["kind"] == "observation_gap" for r in page["rows"]) == 2,
            "each unconfirmed run should report a gap")


def wait_for_guard(root, path, guard):
    deadline = time.monotonic() + 15
    while time.monotonic() < deadline:
        try:
            if guard in read_active(root, path, QUERY)[1]:
                return
        except (ValueError, FileNotFoundError):
            pass  # The writer may still be publishing the pair.
        time.sleep(.025)
    raise TimeoutError("watcher did not publish the edited guard")


def check_paging(client, request, runs):
    # Synthetic session IDs exercise the 64-row boundary independently of the two debugpy runs.
    export = client.root / request["trace_file"]
    for batch in (range(64), [64]):
        events = []
        for i in batch:
            run = dict(runs[i % 2]["codewaymarkObservations"], sessionId=f"page-test-{i}")
            events.append(json.dumps(dict(codewaymarkObservations=run)))
        export.write_bytes(("\n".join(events) + "\n").encode())
        read_pages(client, dict(QUERY, observations=request))
    first = history(client)
    require(first["total"] == 65 and first["next_offset"] == len(first["rows"]) == 64,
            "wrong journal page size")
    second = history(client, offset=first["next_offset"])
    rows = first["rows"] + second["rows"]
    require(second["next_offset"] is None and len(rows) == len({row["run"] for row in rows}) == 65,
            "missing or repeated events across pages")
    claim = rows[0]["claim_id"]
    require(history(client, operation="prune")["deleted"] == 0, "fresh history was pruned")
    require(history(client, operation="clear", claim_id=claim)["deleted"] == 33, "wrong deletion scope")
    remaining = history(client)
    require(remaining["total"] == 32 and all(row["claim_id"] != claim for row in remaining["rows"]),
            "selective cleanup affected another claim")
    require(history(client, operation="clear")["deleted"] == 32, "incomplete cleanup")
    require(history(client)["total"] == 0, "history remained after clear")


def lifecycle(binary, root):
    request = capture(root)
    export = root / request["trace_file"]
    runs = [json.loads(line) for line in export.read_bytes().splitlines()]
    forbidden = [MARKER, export.name]
    for i, row in enumerate(runs):
        capture_data = row["codewaymarkObservations"]
        capture_data.update(testId=f"debugpy-check-{i}", attemptId=f"first-attempt-{i}")
        forbidden.extend([capture_data["testId"], capture_data["attemptId"]])
        forbidden.append(capture_data["sessionId"])
        capture_data["message"] = MARKER
        capture_data["stops"][0]["stackFrames"][0]["variables"] = {"private": MARKER}
    payload = b"".join(json.dumps(row).encode() + b"\n" for row in runs)
    export.write_bytes(payload)
    importing = dict(QUERY, observations=request)
    before, after = "n <= 0", "n < 0"
    with closing(Client(binary, root)) as writer:
        writer.ask("initial index")
        page = read_pages(writer, importing)
        path = page["document"]
        original = document(root, path, before, 2, page)
        require(set(original) == set(LINES), "debugger sites moved")
    export.unlink()
    with closing(Client(binary, root)) as writer, closing(Client(binary, root)) as reader:
        writer.ask("reopen index")
        require(document(root, path, before, 2) == original, "restart changed the active claims")
        require(document(root, path, before, 2, read_pages(writer, QUERY)) == original,
                "missing evidence after removing the export")
        storage = root / ".codewaymark"
        require((storage / "observations.db").is_file(), "missing observation database")
        # The registry stores the scenario's own project_path. History must not.
        check_private((storage / "scenarios/registry.json").read_bytes(), forbidden)
        forbidden.extend([str(root), root.as_posix()])
        build = request["build_id"]
        check_history(reader, original.values(), build, forbidden)
        export.write_bytes(payload)
        # A failed explicit import must not borrow valid hits from the same source.
        wrong = dict(request, build_id=sha256(b"unrelated build").hexdigest())
        check_gaps(reader, dict(QUERY, observations=wrong), path, before)
        check_history(writer, original.values(), build, forbidden)
        document(root, path, before, 2, read_pages(reader, importing))
        check_history(writer, original.values(), build, forbidden)
        (root / QUERY["file"]).write_bytes(FIXTURE.replace(before.encode(), after.encode()))
        wait_for_guard(root, path, after)
        changed = document(root, path, after, 0)
        tail = LINES[-1]
        require(changed[tail][0] == original[tail][0] and changed[tail][1] != original[tail][1],
                "the unchanged tail must depend on the new guard")
        check_gaps(writer, importing, path, after)
        check_history(reader, original.values(), build, forbidden)
        check_history(reader, [original[tail]], build, forbidden, claim_id=original[tail][0])
    for file in storage.glob("observations.db*"):
        check_private(file.read_bytes(), forbidden)
    with closing(Client(binary, root)) as client:
        history(client, operation="clear")
        check_history(client, [], build, forbidden)
        (root / QUERY["file"]).write_bytes(FIXTURE)
        client.ask("check")
        wait_for_guard(root, path, before)
        document(root, path, before, 0, read_pages(client, QUERY))
        check_paging(client, request, runs)
    return dict(imported=2, restart=2, without_export=2, wrong_build_hits=0, reimported=2, after_edit=0,
                stale_capture_hits=0, historical=2, after_clear=0, synthetic_pages=[64, 1])


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--output", type=Path)
    args = parser.parse_args()
    start = time.monotonic()
    with temporary_snapshot("codewaymark-history-") as work:
        results = lifecycle(args.binary.resolve(strict=True), Path(work))
    results["seconds"] = round(time.monotonic() - start, 2)
    results["binary_sha256"] = sha256(args.binary.read_bytes()).hexdigest()
    text = json.dumps(results, indent=2)
    if args.output:
        args.output.write_text(text + "\n", encoding="utf-8")
    print(text)
