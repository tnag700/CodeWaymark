"""Compare ranked static answers on Git snapshots through the actual stdio tool."""
import argparse
from collections import Counter
from contextlib import closing, contextmanager
import csv
from hashlib import sha256
import json
import math
from pathlib import Path
import re
import time

from catalog30 import Client, CORE, HERE, require_rust_revision
from catalog30_public import measure
from snapshot30 import export_snapshot, temporary_snapshot
from verify_semantics31 import REVISIONS, require

FROZEN = "dba77c6ecd28e7cea9474f4dbd53e1b093139af46efae96123b41b07db3c44b1"
MODES = ("fts", "links", "core", "bilingual", "deep")
BASE = "353fe5e05aed6de38e40de64dcb12f48c5192761"
BASE_EXE = "1a907d2d0ff6ac4ec6a3ec2e3ec5a7d3a7f03aae989ce5fd62b8c5c6941f799a"
BASE_REPORT = "9e727ccc20f5c75f65a084d280acee2e6144f3107e0579a152293abecf41744d"


def read(name, digest=None):
    text = (HERE / "docs" / name).read_text(encoding="utf-8-sig")
    if digest:
        require(sha256(text.encode()).hexdigest() == digest, "changed frozen cases")
    return list(csv.DictReader(text.splitlines()))


def location(row, text):
    for rank, hit in enumerate(text.split("\n\n")[:5], 1):
        m = re.match(r"^([^:]+):(\d+)", hit)
        if (m and m[1] == row["expected_file"]
                and int(row["first"]) <= int(m[2]) <= int(row["last"])):
            return rank
    return None


def matches(row, item):
    if row["file"] != item["file"]:
        return False
    if row["group"] == "cross" and not any(
            c["file"] == row["caller_file"] and c["line"] == int(row["caller_line"])
            for c in item["callers"]):
        return False
    # All sixty reference sites are the first guard of their respective function.
    if not item["branches"]:
        return False
    branch = item["branches"][0]
    action = branch["action"]
    kind = "throw" if row["consequence"].startswith("throw ") else "return"
    return (int(row["first"]) == branch["line"] and action["line"] <= int(row["last"])
            and action["line"] >= branch["line"]
            and all(b["line"] > int(row["last"]) for b in item["branches"][1:])
            and branch["condition"] == row["condition"] and not branch.get("ambiguous")
            and not branch.get("gaps") and not branch.get("previous_false")
            and (kind == "throw" or action.get("value_status") in ("constant", "expression"))
            and action["kind"] == kind and action.get("value") == row["consequence"].removeprefix("throw "))


def grade(row, answer):
    require(answer["status"] in ("supported", "insufficient_evidence"), "missing verdict")
    refused = answer["status"] == "insufficient_evidence"
    if refused:
        require(bool(answer.get("reason")), "unexplained refusal")
        if row["group"] == "negative":
            require(answer["reason"] == "requires_external_evidence", "unrelated cause of refusal")
    else:
        require(answer.get("status_basis") == "ordered_rule", "wrong evidence type")
    rank = None
    if row["group"] != "negative":
        rank = next((i for i, item in enumerate(answer["candidates"][:5], 1) if matches(row, item)), None)
    return dict(id=row["id"], group=row["group"], rank=rank, first=not refused and rank == 1,
                refused=refused, reason=answer.get("reason"), basis=answer.get("status_basis"),
                false_answer=not refused and rank != 1)


def percentile(values):
    return sorted(values)[math.ceil(len(values) * .95) - 1]


def summarize(results):
    return dict(total=len(results), first=sum(r["first"] for r in results),
                top1=sum(r["rank"] == 1 for r in results),
                top5=sum(r["rank"] is not None for r in results),
                refused=sum(r["refused"] for r in results),
                false_answers=sum(r["false_answer"] for r in results))


@contextmanager
def session(binary, repo, revision, src_only=False):
    with temporary_snapshot("gw33-") as work:
        root = Path(work) / "project"
        export_snapshot(repo, revision, root, src_only=src_only)
        with closing(Client(binary, root)) as client:
            _, cold = client.ask("initial index")
            yield client, cold


def ask(client, question, mode):
    start = time.perf_counter()
    args = dict(project_path=str(client.root), task=question, search_mode=mode, wait_for_index=True)
    data = client.send("tools/call", dict(name="get_context", arguments=args))["structuredContent"]
    require(data["mode"] == mode, "mode ignored")
    return data, round((time.perf_counter() - start) * 1000, 2)


def series(args, *, base=False):
    if base:
        require(sha256(args.binary.read_bytes()).hexdigest() == BASE_EXE, "unexpected alpha.12 binary")
    rows = read("questions-3.0-alpha13.csv", FROZEN)
    require(Counter(r["group"] for r in rows) == dict(named=20, symptom=20, cross=20, negative=15)
            and len({r["id"] for r in rows}) == len({r["question"] for r in rows}) == 75,
            "incomplete evaluation set")
    projects = {r["project"]: r["revision"] for r in rows}
    require(set(projects) == {"click", "requests", "werkzeug"}, "wrong projects")
    results = {m: [] for m in MODES}
    cold_ms = {}
    legacy = []
    for project, revision in sorted(projects.items()):
        with session(args.binary, args.new / project, revision, src_only=True) as (client, cold):
            cold_ms[project] = cold
            cases = [r for r in rows if r["project"] == project]
            for row in cases:
                require(row["revision"] == revision, "mixed snapshot")
                if row["group"] != "negative":
                    text, ms = client.ask(row["question"])
                    legacy.append(dict(id=row["id"], group=row["group"], ms=ms,
                                       rank=measure(row, text)["answer_rank"]))
            if not base:
                for mode in MODES:
                    for row in cases:
                        data, ms = ask(client, row["question"], mode)
                        results[mode].append(dict(**grade(row, data), ms=ms))
        print(project, cold, flush=True)
    out = dict(revisions=projects, csv_sha256=FROZEN, cold_ms=cold_ms, legacy=legacy,
               legacy_first=sum(r["rank"] == 1 for r in legacy))
    if base:
        out["revision"] = BASE
        out["binary_sha256"] = BASE_EXE
        return out
    receipt = args.baseline.read_text(encoding="utf-8")
    require(sha256(receipt.encode()).hexdigest() == BASE_REPORT, "changed alpha.12 report")
    before = json.loads(receipt)
    if args.base_binary:
        replay = series(argparse.Namespace(binary=args.base_binary.resolve(strict=True), new=args.new), base=True)
        ranks = lambda run: {r["id"]: r["rank"] for r in run["legacy"]}
        require(ranks(replay) == ranks(before), "alpha.12 ranks changed")
        before = replay
    require(before["revision"] == BASE and before["csv_sha256"] == FROZEN
            and before["revisions"] == projects
            and Counter((r["id"], r["group"]) for r in before["legacy"])
            == Counter((r["id"], r["group"]) for r in legacy), "different baseline inputs")
    old_groups = Counter(r["group"] for r in before["legacy"] if r["rank"] == 1)
    require(sum(old_groups.values()) == before["legacy_first"], "invalid baseline score")
    out["baseline"] = dict(revision=BASE, first=sum(old_groups.values()), groups=old_groups,
                           replayed=bool(args.base_binary),
                           binary_sha256=before["binary_sha256"])
    for mode, records in results.items():
        by_group = {g: summarize([r for r in records if r["group"] == g])
                    for g in ("named", "symptom", "cross", "negative")}
        positive = summarize([r for r in records if r["group"] != "negative"])
        out[mode] = dict(groups=by_group, positive=positive, p95_ms=percentile([r["ms"] for r in records]),
                         records=records)
        print(mode, positive, by_group["negative"], out[mode]["p95_ms"], flush=True)
    target = min(60, max(out["fts"]["positive"]["first"], before["legacy_first"]) + 6)
    out["target"] = target
    out["passed"] = all(
        out[m]["positive"]["first"] >= target and out[m]["positive"]["false_answers"] == 0
        and out[m]["groups"]["negative"]["refused"] == 15
        and all(out[m]["groups"][g]["first"] >= max(out["fts"]["groups"][g]["first"], old_groups[g])
                for g in ("named", "symptom", "cross")) for m in ("bilingual", "deep"))
    return out


def regression(args):
    broad = read("questions-2.9.csv")
    qs = read("questions-3.0.csv")
    public = read("questions-3.0-public.csv")
    require((len(qs), len(public), len(broad)) == (9, 10, 54), "wrong denominator")
    pairs, fragments, timings = [], [], []
    revisions = dict(REVISIONS, rust="6332c717aba8d2b62fa07b33b9665eaccbb0c546")
    require_rust_revision(args.rust_repo, revisions["rust"])
    cold_ms = {}
    for project, revision in revisions.items():
        repo = {"qs": args.qs, "rust": args.rust_repo}.get(project, args.public / project)
        with session(args.binary, repo, revision, project == "qs") as (client, cold):
            cold_ms[project] = cold
            cases = ([dict(r, file=CORE + r["file"]) for r in qs] if project == "qs"
                     else [r for r in public if r["revision"] == revision])
            for case in cases:
                text, _ = client.ask(case["question"])
                pairs.append(dict(project=project, **measure(case, text)))
            if project == "qs":
                for _ in range(6):
                    for case in qs:
                        _, ms = client.ask(case["question"])
                        timings.append(ms)
            for row in broad:
                if row["revision"] == revision:
                    answer, ms = client.ask(row["question"])
                    fragments.append(dict(group=row["group"], id=row["id"], rank=location(row, answer), ms=ms))
        print(project, cold, flush=True)
    require((len(pairs), len(fragments), len(timings)) == (19, 54, 54), "missing regression cases")
    first = sum(r["answer_rank"] == 1 for r in pairs)
    hits = sum(r["rank"] is not None for r in fragments)
    p95 = percentile(timings)
    print(first, hits, p95)
    return dict(revisions=revisions, cold_ms=cold_ms, pairs=pairs, fragments=fragments,
                warm_ms=timings, p95_ms=p95, first=first, top5=hits,
                passed=first >= 15 and hits >= 20 and p95 <= 25)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--new", type=Path, default=HERE / "target/stage13")
    parser.add_argument("--qs", type=Path, default=HERE.parent / "QwenShoggoth")
    parser.add_argument("--rust-repo", type=Path, default=HERE,
                        help="Local Git repository containing the pinned Rust commit for --regression")
    parser.add_argument("--public", type=Path, default=HERE.parent / "output/codewaymark-3.0/stage4/public")
    parser.add_argument("--output", type=Path, required=True)
    modes = parser.add_mutually_exclusive_group()
    modes.add_argument("--regression", action="store_true")
    modes.add_argument("--base", action="store_true")
    modes.add_argument("--base-binary", type=Path, help="Recheck the original alpha.12 executable and all 60 ranks")
    parser.add_argument("--baseline", type=Path, default=HERE / "docs/measurements-3.0-search-baseline.json")
    args = parser.parse_args()
    args.binary = args.binary.resolve(strict=True)
    result = regression(args) if args.regression else series(args, base=args.base)
    result["binary_sha256"] = sha256(args.binary.read_bytes()).hexdigest()
    args.output.write_text(json.dumps(result, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    if not args.base:
        require(result["passed"], "stage 13 thresholds not met, see report")
