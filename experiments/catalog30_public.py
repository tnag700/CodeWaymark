"""Replay the frozen questions on two entire Git trees without building third-party code."""
import argparse
from collections import Counter
import csv
import json
from pathlib import Path
import re
import sqlite3
import tempfile
from urllib.parse import unquote

from catalog30 import Client, HERE
from snapshot30 import export_snapshot


def measure(case, answer):
    result = {"source_rank": None, "answer_rank": None}
    test, effect = case["condition"], case["consequence"]
    for rank, hit in enumerate(answer.split("\n\n")[:5], 1):
        m = re.match(r"^([^:]+):(\d+)", hit)
        if not m or m[1] != case["file"] or not int(case["first"]) <= int(m[2]) <= int(case["last"]):
            continue
        if test in hit:
            result["source_rank"] = result["source_rank"] or rank
            if (f"{test} → {effect}" in hit or f"if ({test}) return {effect};" in hit
                    or f"if ({test}) throw new {effect.removeprefix('throw ')}(" in hit):
                result["answer_rank"] = rank
                break
    return result


def outline(project, repo, revision, dest, *, sources=None):
    page = (project / ".codewaymark/index.md").read_text(encoding="utf-8")
    links = re.findall(r"\]\(\.\./([^#)]+)#L(\d+)\)", page)
    lengths = {}
    for path, number in links:
        path = unquote(path)
        if sources is not None and path not in sources:
            raise ValueError(f"Source link outside the Git tree: {path!r}")
        if path not in lengths:
            lengths[path] = len((project / path).read_bytes().splitlines())
        assert 1 <= int(number) <= lengths[path], (path, number)
    assert page.count("](../") == len(links)
    for anchor in re.findall(r"\]\(#(group-\d+)\)", page):
        assert page.count(f'id="{anchor}"') == 1
    if dest is not None:
        base = f"https://github.com/{repo}/blob/{revision}/"
        dest.write_text(page.replace("](../", f"]({base}"), encoding="utf-8")
    with sqlite3.connect((project / ".codewaymark/index.db").as_uri() + "?mode=ro", uri=True) as db:
        languages = dict(db.execute("SELECT language, count(*) FROM files GROUP BY language"))
        count, = db.execute("SELECT COUNT(*) FROM search_rules").fetchone()
    db.close()
    assert f"правил {count}." in page
    cards = (project / ".codewaymark/cards").rglob("*.json")
    analyzers = Counter(json.loads(p.read_bytes()).get("analyzer", "unspecified") or "unspecified"
                        for p in cards)
    return dict(indexed=sum(languages.values()), by_language=languages, cards=dict(analyzers),
                rules=count, source_links=len(links))


def verify_cases(project, cases):
    for case in cases:
        lines = (project / case["file"]).read_text(encoding="utf-8-sig").splitlines()
        block = "\n".join(lines[int(case["first"]) - 1:int(case["last"])])
        assert case["condition"] in block and case["consequence"].replace("throw ", "throw new ") in block


def ask_twice(client, cases):
    answers = [client.ask(case["question"])[0] for case in cases]
    for case, answer in zip(cases, answers):
        assert client.ask(case["question"])[0] == answer
    return answers


def check(exe, parent, out, repo, cases):
    name = repo.split("/")[1]
    revision, = {case["revision"] for case in cases}
    with tempfile.TemporaryDirectory(prefix="gw30-public-") as work:
        project = Path(work) / name
        count = export_snapshot(parent / name, revision, project)
        assert not (project / ".codewaymark").exists()
        print(name, "exported", count, flush=True)
        verify_cases(project, cases)
        client = Client(exe.resolve(), project)
        try:
            answers = ask_twice(client, cases)
        finally:
            client.close()
        result = dict(repository=repo, revision=revision, exported=count,
                      **outline(project, repo, revision, out / f"{name}.md"))
        result["questions"] = [measure(c, a) for c, a in zip(cases, answers)]
        print(json.dumps(result, ensure_ascii=False), flush=True)
        for answer in answers:
            print(answer.splitlines()[0][:230], flush=True)
        (out / f"{name}.json").write_text(json.dumps(dict(result, answers=answers),
            indent=2, ensure_ascii=False), encoding="utf-8")
        return result


if __name__ == "__main__":
    args = argparse.ArgumentParser(description=__doc__)
    for key in ("binary", "repositories", "output"):
        args.add_argument(key, type=Path)
    opt = args.parse_args()
    opt.output.mkdir(parents=True, exist_ok=True)
    with (HERE / "docs/questions-3.0-public.csv").open(encoding="utf-8-sig") as src:
        rows = list(csv.DictReader(src))
    results = [check(opt.binary, opt.repositories, opt.output, repo,
                     [c for c in rows if c["repository"] == repo])
               for repo in dict.fromkeys(r["repository"] for r in rows)]
    (opt.output / "public.json").write_text(json.dumps(results, indent=2) + "\n", encoding="utf-8")
