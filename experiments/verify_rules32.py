"""Ask about the first known exit of every frozen alpha.10 rule on a real MCP."""
import argparse
from collections import Counter
from contextlib import closing
import json
from pathlib import Path

from catalog30 import Client
from snapshot30 import export_snapshot, temporary_snapshot
from verify_control32 import control, polarities
from verify_semantics31 import (REVISIONS, check_case, get_outline, load_cases,
                                match_rows, read_active, read_pages, require)


def check_guard(expected, proof):
    # Current positive controls have a simple guard or a conjunction.
    # Never silently skip a polarity check for a different expression.
    def compact(text):
        return "".join(text.split())

    terms = [compact(term) for term in expected.split("&&")]
    previous = proof["required_before"]
    require(len(previous) == len(terms) - 1 and
            all(step["value"] is True and compact(step["text"]) == term
                for step, term in zip(previous, terms[:-1], strict=True)), f"prior guards differ {expected}")
    text = compact(proof["condition"]["text"])
    table = polarities(proof)
    require((terms[-1] == text and table == [False, True]) or
            (terms[-1] == "!" + text and table == [True, False]), f"guard or polarity differs {expected}")
    return table


def check_exit(client, case, decision):
    branch = decision["branches"][0]
    action = branch["action"]
    raw = (client.root / case.file).read_bytes()
    start = action["range"]["start_byte"]
    column = len(raw[:start].split(b"\n")[-1].decode().encode("utf-16-le")) // 2 + 1
    args = dict(file=case.file, symbol=case.symbol, line=case.line, max_hops=1, include_outcomes=True,
                behavior_version=2, action=dict(name=action["kind"], line=action["line"], column=column))
    page = read_pages(client, args)
    doc, md = read_active(client.root, page["document"], args)
    match_rows(page, doc)
    proof = control(doc)
    rule, = [r["data"] for r in page["rows"] if r["kind"] == "decision"
             and r["depth"] == 0 and r["data"]["from"] == case.symbol]
    require(rule == decision and proof["sha256"] == rule["sha256"], "changed prior evidence")
    status = proof["status"]
    record = dict(symbol=case.symbol, line=action["line"], action=action["kind"], status=status)
    if status == "ok":
        require(case.file.endswith(".cs") and proof["diagnostics"]["method_errors"] == 0, "unbound exit")
        require(proof["control_dependency_id"] in md, "missing Markdown proof")
        require(proof["action"]["name"] == action["kind"], "wrong exit kind")
        offset = len(raw[:start].decode().encode("utf-16-le")) // 2
        require(proof["action"]["span"][0] == offset, "wrong exit span")
        lo, hi = proof["condition"]["span"]
        guard = branch["range"]
        def half(b):
            return len(raw[:b].decode().encode("utf-16-le")) // 2

        require(half(guard["start_byte"]) <= lo < hi <= half(guard["end_byte"]), "unrelated guard")
        table = check_guard(case.guards[0][0], proof)
        record.update(condition=proof["condition"]["text"], branches=table)
        if proof["required_before"]:
            record["required_before"] = proof["required_before"]
    else:
        require(status in ("semantic_gap", "ambiguous", "limit") and doc["incomplete"]
                and "control_dependency_id" not in proof and proof.get("reason"),
                f"incorrect unsupported exit {proof}")
        record["reason"] = proof["reason"]
    return record, proof.get("control_dependency_id")


def run(binary, qs, public, *, search=False):
    cases = load_cases()
    records = []
    for project, revision in REVISIONS.items():
        with temporary_snapshot("gw32-exits-") as work:
            snapshot = Path(work) / "snapshot"
            export_snapshot(qs if project == "qs" else public / project, revision, snapshot)
            root = snapshot
            if project == "qs":
                root = Path(work) / "project"
                root.mkdir()
                (snapshot / "src").rename(root / "src")
            group = [c for c in cases if c.project == project]
            with closing(Client(binary, root)) as client:
                outline = get_outline(client, group)
                for case in group:
                    try:
                        _, decision = check_case(client, case, 2, outline)
                        record, proof_id = check_exit(client, case, decision)
                        if search:
                            record["search"] = check_search(client, case, decision, record, proof_id)
                        records.append(dict(project=project, **record))
                    except Exception as error:
                        raise ValueError(f"{case.key}: {error}") from error
            print(project, len(group), Counter(r["status"] for r in records if r["project"] == project), flush=True)
    require(len(records) == 97 and sum(r["status"] == "ok" for r in records) >= 45, "coverage regression")
    if search:
        print("search", Counter(r["search"]["rank"] for r in records), flush=True)
        require(all(r["search"]["rank"] for r in records), "rule absent from search results")
        require(sum(r["search"]["status"] == "supported" for r in records) >= 95, "search regression")
    return dict(revisions=REVISIONS, count=len(records), statuses=Counter(r["status"] for r in records),
                gaps=Counter(r["reason"] for r in records if "reason" in r), records=records)


def check_search(client, case, decision, exit_record, proof_id):
    from verify_search33 import ask
    # Address control. Only the closed questions measure unaided discovery.
    prompt = f"{case.symbol} {case.guards[0][0]}"
    result, ms = ask(client, prompt, "deep")
    rank = None
    for i, item in enumerate(result["candidates"], 1):
        if (item["file"], item["declaration"], item["from"]) == case.key:
            rank = i
            require(all(item[key] == decision[key] for key in ("branches", "tail", "sha256", "gaps")),
                    "search evidence differs from build_flow")
            break
    if result["status"] == "supported":
        require(rank == 1 and result["status_basis"] == "ordered_rule", "wrong decision selected")
        proof = result["control"]
        if exit_record["status"] == "ok":
            require(proof["status"] == "ok" and proof_id and proof.get("control_dependency_id") == proof_id
                    and check_guard(case.guards[0][0], proof) == exit_record["branches"],
                    "lost control dependency")
        else:
            require("control_dependency_id" not in proof, "unsupported dependency became proven")
    else:
        require(exit_record["status"] != "ok" and result["reason"] == "ambiguous",
                "missed proof or unexplained refusal")
    return dict(rank=rank, status=result["status"], reason=result.get("reason"),
                control=result.get("control", {}).get("status"), ms=ms)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("qs", type=Path)
    parser.add_argument("public", type=Path)
    parser.add_argument("--output", type=Path)
    parser.add_argument("--search", action="store_true", help="Also compare stage 13 search and build_flow")
    args = parser.parse_args()
    report = run(args.binary.resolve(strict=True), args.qs, args.public, search=args.search)
    print(report["statuses"], report["gaps"])
    if args.output:
        args.output.write_text(json.dumps(report, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
