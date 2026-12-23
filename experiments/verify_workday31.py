"""Exercise an actual stdio session while editing only a disposable copy of QwenShoggoth."""
import argparse
from contextlib import closing
from hashlib import sha256
import json
from pathlib import Path
import tempfile
import time

from catalog30 import Client, CORE
from snapshot30 import export_snapshot
from verify_semantics31 import match_rows, read_active, read_pages, require

REVISION = "60ff791157f847af8e8b0443432c680f171b4797"
WATCH = CORE + "SelfBuild/WatchdogPolicy.cs"
RETRY = CORE + "Slots/TurnRetryPolicy.cs"
LOOP = CORE + "SelfBuild/WatchdogLoop.cs"
SUPERVISOR = CORE + "Runtime/AgentSupervisor.cs"
ORIGINAL = "consecutiveCrashes >= maxConsecutiveCrashes"
STRICT = "consecutiveCrashes > maxConsecutiveCrashes"


def call(client, name, **args):
    reply = client.send("tools/call", dict(name=name, arguments=dict(project_path=str(client.root), **args)))
    return reply["structuredContent"]


def query(file, symbol, line):
    return dict(file=file, symbol=symbol, line=line, max_hops=1, include_outcomes=True, behavior_version=2)


def root_row(doc, file):
    rows = [r for r in doc["rows"] if r["depth"] == 0 and r["file"] == file
            and r["kind"] in ("decision", "rule_gap")]
    require(len(rows) == 1, f"ambiguous decision for {file}")
    return rows[0]


def flow(client, args):
    page = read_pages(client, args, size=2)
    doc, md = read_active(client.root, page["document"], args)
    match_rows(page, doc)
    row = root_row(doc, args["file"])
    require(row["kind"] == "decision", f"{args['symbol']} has {row['kind']}")
    data = row["data"]
    require(data["sha256"] == sha256((client.root / args["file"]).read_bytes()).hexdigest(),
            "flow does not describe the open editor buffer")
    require(all(b["condition"] in md for b in data["branches"]), "condition absent from Markdown")
    return page["document"], data


def updated_gap(row, incomplete, card_hash, expected_hash, markdown):
    return (card_hash == expected_hash and row["kind"] == "rule_gap" and incomplete
            and ORIGINAL not in markdown and STRICT not in markdown)


def await_publication(root, path, args, code, condition):
    # No MCP request is allowed to trigger this refresh.
    start = time.perf_counter()
    expected_hash = sha256(code).hexdigest()
    (root / args["file"]).write_bytes(code)
    last = None
    while time.perf_counter() - start < 35:
        try:
            doc, md = read_active(root, path, args)
            row = root_row(doc, args["file"])
            last = row["kind"]
            if condition is None:
                card = json.loads((root / ".codewaymark/cards" / (args["file"] + ".json")).read_bytes())
                if updated_gap(row, doc["incomplete"], card["sha256"], expected_hash, md):
                    return round(1000 * (time.perf_counter() - start), 1)
            elif last == "decision" and row["data"]["sha256"] == expected_hash:
                require(row["data"]["branches"][1]["condition"] == condition and condition in md,
                        "published condition differs from saved source")
                return round(1000 * (time.perf_counter() - start), 1)
        except (OSError, KeyError, ValueError) as error:
            last = str(error)
        time.sleep(0.05)
    raise RuntimeError(f"watcher failed to publish {condition}, last state {last}")


def check_search(ranks):
    # Keep the open-ended symptom visible as a miss, without hiding regressions
    # on either exact name or the independently observed gateway question.
    require(len(ranks) == 4 and all(ranks[i] in range(1, 6) for i in (0, 2, 3)),
            f"lost expected files in get_context: {ranks}")
    return sum(rank is not None for rank in ranks)


def search_ranks(answer, file, markers):
    """Separate locating a file from finding a decision in the same ranked result."""
    location = None
    for rank, hit in enumerate(answer.split("\n\n")[:5], 1):
        if not hit.startswith(file + ":"):
            continue
        location = location or rank
        line, _, body = hit[len(file) + 1:].partition(" [rule] ")
        if not line.isdigit():
            continue
        for marker in markers:
            _, matched, body = body.partition(marker)
            if not matched:
                break
        else:
            return location, rank
    return location, None


def search(client):
    watchdog = ("exitCode == RestartRequest.ExitCode && restartMarker → WatchdogAction.RestartNewVersion",
                ORIGINAL + " → WatchdogAction.GiveUp", "иначе → WatchdogAction.RestartSameVersion")
    retry = ("ex is ServerListUnavailableException → true", "endpoint.ExactRouting → false",
             "ex is SlotWaitTimeoutException → true")
    queries = [
        ("Когда WatchdogLoop получает GiveUp и какой предел срабатывает?", WATCH, watchdog),
        ("Почему процесс перезапускается после нескольких падений?", WATCH, watchdog),
        ("TurnRetryPolicy IsRetryable SlotWaitTimeoutException", RETRY, retry),
        ("Почему нельзя повторять запрос после 429 в общем пуле шлюза?", RETRY,
         ("endpoint.GatewayManaged", "StatusCode: 429", "GatewayBusyRetryAfter: not null")),
    ]
    timings = []
    for question, file, markers in queries:
        answer, elapsed = client.ask(question)
        rank, rule = search_ranks(answer, file, markers)
        timings.append(dict(question=question, expected_file=file, rank_in_top_five=rank,
                            rule_rank_in_top_five=rule, ms=elapsed))
    require(all(timings[i]["rule_rank_in_top_five"] for i in (0, 2)), "lost a known rule in get_context")
    return timings


def navigate(client, file, symbol, line, caller, expected_call):
    result = call(client, "navigate", file=file, operation="references", symbol=symbol, line=line)
    require(result["status"] == "ok" and result["engine"] == "Roslyn", "references unavailable")
    hits = [r for r in result["rows"] if r["file"] == caller]
    require(len(hits) == 1, f"expected one reference in {caller}")
    site = hits[0]["line"]
    code = (client.root / caller).read_text(encoding="utf-8-sig").splitlines()[site-1]
    require(expected_call in code, f"wrong call at {caller}:{site}")
    column = len(code[:code.index(expected_call)+expected_call.index(symbol)].encode("utf-16-le")) // 2 + 1
    reverse = call(client, "navigate", operation="definition", file=caller, line=site, column=column)
    require(any(r["to"]["file"] == file and r["to"]["line"] == line for r in reverse["rows"]),
            "definition did not lead back to the original method")
    return site


def diagnose(client, expected, broken):
    states = []
    timeout = time.monotonic() + 10
    while True:
        page = call(client, "navigate", file=WATCH, operation="diagnostics", sha256=sha256(expected).hexdigest())
        states.append(page["status"])
        if page["status"] not in ("loading", "stale") or time.monotonic() > timeout:
            break
        time.sleep(0.1)
    require(page["sha256"] == sha256(expected).hexdigest(), "diagnostics on an old source")
    if broken:
        require(page["status"] == "ok" and any(r["kind"] == "syntax_error" and r["line"] == 33
                                                for r in page["rows"]), f"broken save undetected {page}")
    else:
        require(page["status"] == "empty" and not page["rows"], f"error survived undo: {page}")
    return dict(status=states[-1], transient_states=states[:-1])


def check_ranked(client, expected):
    from verify_search33 import ask
    data, ms = ask(client, "Почему процесс перезапускается после нескольких падений?", "deep")
    rules = [item for item in data["candidates"] if item["file"] == WATCH]
    if expected is None:
        require(not rules and data["status"] == "insufficient_evidence", "broken source produced a rule")
    else:
        require(len(rules) == 1 and all(rules[0][key] == expected[key]
                for key in ("sha256", "branches", "tail")), "missing or obsolete watchdog decision")
        require(data["status"] != "supported" or data["candidates"][0] == rules[0],
                "unrelated rule returned as a watchdog explanation")
    return dict(status=data["status"], reason=data.get("reason"),
                rank=data["candidates"].index(rules[0]) + 1 if rules else None, ms=ms)


def session(binary, root):
    args = query(WATCH, "Decide", 22)
    retry = query(RETRY, "IsRetryable", 20)
    report = dict(revision=REVISION, calls={}, update_ms={})
    with closing(Client(binary, root)) as client:
        tools = {t["name"]: t["inputSchema"] for t in client.send("tools/list", {})["tools"]}
        require("behavior_version" in tools["build_flow"]["properties"], "old server schema")
        report["search"] = search(client)
        report["hits_in_top_five"] = check_search([q["rank_in_top_five"] for q in report["search"]])
        report["rules_in_top_five"] = sum(q["rule_rank_in_top_five"] is not None for q in report["search"])
        report["calls"]["Decide"] = navigate(client, WATCH, "Decide", 22, LOOP, "WatchdogPolicy.Decide")
        report["calls"]["IsRetryable"] = navigate(client, RETRY, "IsRetryable", 20, SUPERVISOR,
                                                  "TurnRetryPolicy.IsRetryable")
        print("search and navigation", report["search"], report["calls"], flush=True)
        path, old = flow(client, args)
        if "search_mode" in tools["get_context"]["properties"]:
            report["ranked"] = dict(initial=check_ranked(client, old))
        require(old["branches"][1]["condition"] == ORIGINAL, "wrong initial comparison")
        first = call(client, "build_flow", page_size=1, **args)
        require(first["next_cursor"], "missing cursor")
        original = (root / WATCH).read_bytes()
        strict = original.replace(ORIGINAL.encode(), STRICT.encode())
        require(strict != original, "fixture changed")
        times = report["update_ms"]
        times["strict"] = await_publication(root, path, args, strict, STRICT)
        try:
            call(client, "build_flow", page_size=1, cursor=first["next_cursor"], **args)
        except RuntimeError as error:
            require("cursor" in str(error), "unexpected refusal")
        else:
            raise ValueError("cursor survived a semantic change")
        stale = call(client, "navigate", operation="references", file=WATCH, symbol="Decide",
                     line=22, sha256=old["sha256"])
        require(stale["status"] == "stale", "old source digest accepted")
        same, new = flow(client, args)
        if "ranked" in report:
            report["ranked"]["changed"] = check_ranked(client, new)
        require(same == path and all(new["branches"][0][k] == old["branches"][0][k]
                                     for k in ("claim_id", "claim_version")),
                "unaffected guard changed identity")
        require(new["branches"][1]["claim_id"] != old["branches"][1]["claim_id"]
                and new["tail"]["claim_version"] != old["tail"]["claim_version"], "stale fallback")
        broken = strict.replace(STRICT.encode(), b"consecutiveCrashes >")
        times["incomplete_edit"] = await_publication(root, path, args, broken, None)
        report["incomplete_save"] = diagnose(client, broken, True)
        if "ranked" in report:
            report["ranked"]["broken"] = check_ranked(client, None)
        times["restore"] = await_publication(root, path, args, original, ORIGINAL)
        report["undo"] = diagnose(client, original, False)
        require(flow(client, args) == (path, old), "undo did not restore the decision")
        if "ranked" in report:
            report["ranked"]["restored"] = check_ranked(client, old)
        print("edit, invalid save, undo and stale requests", times, flush=True)
        retry_path, policy = flow(client, retry)
        expected = [("ex is ServerListUnavailableException", "true"), ("endpoint.ExactRouting", "false"),
                    ("ex is SlotWaitTimeoutException", "true")]
        actual = [(b["condition"], b["action"]["value"]) for b in policy["branches"]]
        require(actual == expected and policy["tail"]["kind"] == "unknown"
                and policy["tail"]["reason"] == "unsupported", "wrong retry policy prefix")
        report["supported_retry_guards"] = len(actual)
        if "ranked" in report:
            partial = call(client, "get_context", task=report["search"][3]["question"], search_mode="deep")
            require(partial["status"] == "insufficient_evidence", "unproved 429 outcome")
            report["ranked"]["partial"] = partial["reason"]
    with closing(Client(binary, root)) as client:
        require(flow(client, args) == (path, old), "decision changed after restart")
        require(flow(client, retry) == (retry_path, policy), "retry policy changed after restart")
        report["warm_search"] = search(client)
        report["warm_hits_in_top_five"] = check_search([q["rank_in_top_five"] for q in report["warm_search"]])
        report["warm_rules_in_top_five"] = sum(q["rule_rank_in_top_five"] is not None for q in report["warm_search"])
        report["restart"] = "same documents and claims"
        if "ranked" in report:
            report["ranked"]["restart"] = check_ranked(client, old)
    return report


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("qs", type=Path)
    parser.add_argument("--output", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="gw31-live-") as work:
        snapshot = Path(work) / "snapshot"
        export_snapshot(args.qs, REVISION, snapshot)
        root = Path(work) / "project"
        root.mkdir()
        (snapshot / "src").rename(root / "src")
        result = session(args.binary.resolve(strict=True), root)
    output = json.dumps(result, indent=2, ensure_ascii=False)
    if args.output:
        args.output.write_text(output + "\n", encoding="utf-8")
    print(output)
