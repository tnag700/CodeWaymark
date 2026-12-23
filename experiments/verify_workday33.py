"""Two MCP clients searching, following evidence and editing a disposable checkout."""
import argparse
from contextlib import closing
import json
from pathlib import Path
import tempfile
import time

from catalog30 import Client
from verify_control32 import CS, PY, polarities
from verify_search33 import ask
from verify_semantics31 import read_pages, require

RULE = """def check_limit(crashes, limit):
    if crashes >= limit: return False
    return True
"""
CALLER = """from policy import check_limit
def restart_service(crashes):
    return check_limit(crashes, 3)
"""
QUESTION = "Почему после падений достигнут предел перезапуска?"
CROSS = "When does restart_service reject the crash limit with False?"
ROUTER = """def allow_redirect(host, domain):
    if host != domain: return False
    return True

def parse_token(separator, prefix):
    if separator == prefix: return None
    return prefix

def read_console(terminal, buffer):
    if not terminal or not buffer: return False
    return True
"""


def dictionary_trials(client, root):
    # Constructed vocabulary checks are reported separately from the frozen set.
    cases = [
        ("Когда запрещено перенаправление на другой домен?", "allow_redirect"),
        ("Что вернётся, если разделитель совпадает с префиксом?", "parse_token"),
        ("Когда чтение из буфера терминала не проходит?", "read_console"),
    ]
    trials = {}
    for question, symbol in cases:
        results = {}
        for mode in ("core", "bilingual"):
            args = dict(project_path=str(root), task=question, search_mode=mode)
            reply = client.send("tools/call", dict(name="get_context", arguments=args))["structuredContent"]
            if reply["status"] == "supported":
                require(first(reply)["from"] == symbol, "misleading translation")
            results[mode] = reply["status"]
        require(results["bilingual"] == "supported", f"missing dictionary match for {symbol}")
        trials[symbol] = results
    return trials


def action(client, name, question):
    args = dict(project_path=str(client.root), task=question, search_mode="deep", search_action=name)
    start = time.perf_counter()
    reply = client.send("tools/call", dict(name="get_context", arguments=args))["structuredContent"]
    return reply, round(1000 * (time.perf_counter() - start), 2)


def first(data):
    require(data["status"] == "supported", str(data)[:320])
    return data["candidates"][0]


def verify_contract(client):
    schema = next(t for t in client.send("tools/list", {})["tools"]
                  if t["name"] == "get_context")["inputSchema"]
    require({"search_mode", "search_action"} <= schema["properties"].keys(), "missing search parameters")
    for opts, expected in [
            (dict(search_mode="links", search_action="append"), "search_mode=deep"),
            (dict(search_mode="deep", file="policy.py"), "только task"),
            (dict(search_mode="core", page_size=1), "только task"),
            (dict(search_mode="bilingual", structured=True), "только task")]:
        try:
            client.send("tools/call", dict(name="get_context", arguments=dict(
                project_path=str(client.root), task=QUESTION, **opts)))
        except RuntimeError as err:
            require(expected in str(err), f"unexpected tool error {str(err)[:160]}")
        else:
            raise AssertionError(f"ignored options {opts}")


def wait_for(client, check, question=QUESTION):
    start = time.perf_counter()
    while time.perf_counter() - start < 35:
        data, _ = ask(client, question, "bilingual")
        if check(data):
            return round(1000 * (time.perf_counter() - start), 2)
        time.sleep(.05)
    raise RuntimeError(f"search did not converge: {str(data)[:500]}")


def session(binary, root, other):
    policy = root / "policy.py"
    policy.write_text(RULE, encoding="utf-8")
    (root / "service.py").write_text(CALLER, encoding="utf-8")
    (root / "queue.py").write_text(PY, encoding="utf-8")
    (root / "Delivery.cs").write_text(CS, encoding="utf-8")
    stats = {}
    with closing(Client(binary, root)) as writer, closing(Client(binary, root)) as reader:
        verify_contract(writer)
        modes = {}
        for mode in ("fts", "links", "core", "bilingual", "deep"):
            data, ms = ask(writer, QUESTION, mode)
            modes[mode] = data["status"]
            stats[mode + "_ms"] = ms
            if mode == "bilingual":
                static = first(data)
        require(modes["fts"] == modes["links"] == "insufficient_evidence", str(modes))
        rule = first(data)
        require(rule == static, "different static and deep evidence")
        require(rule["file"] == "policy.py" and rule["branches"][0]["condition"] == "crashes >= limit",
                "wrong static rule")
        stats["modes"] = modes
        require(first(ask(reader, "What did check_limit return when crashes >= limit?", "links")[0]) == rule,
                "past tense without runtime evidence is not sufficient to block source lookup")
        require(data["status_basis"] == "ordered_rule" and data["control"]["status"] == "semantic_gap",
                "ordinary Python guard promoted to control evidence")
        # Two projects, identical filenames and symbols, different return values.
        (other / "policy.py").write_text(RULE.replace("False", "None"), encoding="utf-8")
        (other / "router.py").write_text(ROUTER, encoding="utf-8")
        args = dict(project_path=str(other), task=QUESTION, search_mode="bilingual")
        second = writer.send("tools/call", dict(name="get_context", arguments=args))["structuredContent"]
        require(first(second)["branches"][0]["action"]["value"] == "None"
                and first(ask(writer, QUESTION, "bilingual")[0]) == rule, "shared project state")
        stats["isolated"] = True
        stats["dictionary_trials"] = dictionary_trials(writer, other)
        cross = first(ask(reader, CROSS, "links")[0])
        require(cross["callers"][0]["file"] == "service.py" and cross["callers"][0]["line"] == 3,
                "missing reverse edge")
        args = dict(file=rule["file"], symbol=rule["from"], line=rule["declaration"],
                    behavior_version=2, include_outcomes=True, max_hops=1)
        flow = read_pages(writer, args)
        decision, = [r["data"] for r in flow["rows"] if r["kind"] == "decision" and not r["depth"]]
        require(decision["branches"] == rule["branches"], "search and build_flow disagree")
        for name in ("append", "Enqueue"):
            proof, ms = action(writer, name, "Why is a queue item skipped when already in history?")
            require(proof["status"] == "supported" and proof["status_basis"] == "control"
                    and first(proof)["sha256"] == proof["control"]["sha256"]
                    and polarities(proof["control"]) == [True, False]
                    and proof["control"]["control_dependency_id"], f"missing {name} proof: {str(proof)[:400]}")
            stats[name] = dict(ms=ms, condition=proof["control"]["condition"]["text"])
        absent, _ = action(reader, "unknown_call", "Where is the item queued?")
        require(absent["status"] == "insufficient_evidence" and not absent["candidates"]
                and "control_dependency_id" not in absent["control"], "unsupported invocation")
        for question in ("Why did the author choose check_limit?",
                         "Какая версия в логе вызвала check_limit?",
                         "What did check_limit actually return on the last run?",
                         "Какой вход получил check_limit при прошлом запуске?"):
            refused, _ = ask(reader, question, "deep")
            require(refused["status"] == "insufficient_evidence"
                    and refused["reason"] == "requires_external_evidence", "external fact inferred")
        (root / "service.py").write_text("# caller deleted\n", encoding="utf-8")
        stats["remove_caller_ms"] = wait_for(reader, lambda d: d["status"] == "insufficient_evidence"
                                            and all(not c["callers"] for c in d["candidates"]), CROSS)
        (root / "service.py").write_text(CALLER, encoding="utf-8")
        stats["restore_caller_ms"] = wait_for(reader, lambda d: d["status"] == "supported"
                                             and first(d)["callers"] == rule["callers"], CROSS)
        duplicate = root / "other.py"
        duplicate.write_text(RULE, encoding="utf-8")
        stats["ambiguous_ms"] = wait_for(reader, lambda d: d["status"] == "insufficient_evidence"
                                         and len(d["candidates"]) == 2)
        duplicate.unlink()
        stats["unique_ms"] = wait_for(reader, lambda d: d["status"] == "supported")
        policy.write_text(RULE.replace(">=", ">"), encoding="utf-8")
        stats["save_ms"] = wait_for(reader, lambda d: d["status"] == "supported"
                                    and first(d)["branches"][0]["condition"] == "crashes > limit")
        policy.write_text("def check_limit(:\n", encoding="utf-8")
        stats["invalid_ms"] = wait_for(reader, lambda d: d["status"] == "insufficient_evidence"
                                       and not d["candidates"])
        policy.write_text(RULE, encoding="utf-8")
        stats["undo_ms"] = wait_for(reader, lambda d: d["status"] == "supported"
                                    and first(d)["branches"] == rule["branches"])
    with closing(Client(binary, root)) as client:
        require(first(ask(client, QUESTION, "bilingual")[0])["branches"] == rule["branches"],
                "different rule after restart")
    return stats


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--output", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="gw33-work-") as work:
        root, other = Path(work) / "first", Path(work) / "second"
        root.mkdir()
        other.mkdir()
        result = session(args.binary.resolve(strict=True), root, other)
    text = json.dumps(result, indent=2, ensure_ascii=False)
    if args.output:
        args.output.write_text(text + "\n", encoding="utf-8")
    print(text)
