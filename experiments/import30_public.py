"""Verify public MCP imports against Git, then replay the frozen catalog questions."""
import argparse
import csv
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile
import time

from catalog30 import Client, HERE
from catalog30_public import ask_twice, measure, outline, verify_cases
from snapshot30 import _manifest

PROJECTS = {"dtolnay/semver": 28, "Humanizr/Humanizer": 2773}
CASES = HERE / "docs/questions-3.0-public.csv"


def git_tree(url, revision):
    """Fetch only the pinned commit, without checkout, filters or project hooks."""
    env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
    env.update(GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_GLOBAL=os.devnull, GIT_TERMINAL_PROMPT="0")
    with tempfile.TemporaryDirectory(prefix="gw30-git-") as work:
        git = ["git", "-C", work]
        subprocess.run([*git, "init", "-q", "--bare", "--template="], env=env, check=True)
        subprocess.run([*git, "fetch", "-q", "--depth=1", "--no-tags", "--no-recurse-submodules",
                        url, revision], env=env, check=True, timeout=180)
        tree = subprocess.check_output([*git, "ls-tree", "-rz", "--full-tree", revision], env=env)
    return _manifest(tree)


def verify_snapshot(project, tree):
    """Check all regular files, including hidden files. Only the root index is generated."""
    pending = [project]
    seen = set()
    while pending:
        directory = pending.pop()
        for path in directory.iterdir():
            name = path.relative_to(project).as_posix()
            if path.is_symlink() or (os.name == "nt" and path.is_junction()):
                raise ValueError(f"Unexpected link: {name}")
            if path.is_dir():
                if name != ".codewaymark":
                    pending.append(path)
                continue
            if not path.is_file() or name not in tree:
                raise ValueError(f"Unexpected file: {name}")
            data = path.read_bytes()
            digest = hashlib.sha1(b"blob %d\0" % len(data))
            digest.update(data)
            if digest.hexdigest().encode() != tree[name][0]:
                raise ValueError(f"Git blob ID mismatch: {name}")
            seen.add(name)
    if seen != tree.keys():
        raise ValueError(f"Missing files: {sorted(tree.keys() - seen)[:5]}")


def validate_import(data, request, count, reused):
    assert data["url"].removesuffix(".git") == request["url"]
    assert data["revision"] == request["revision"]
    assert data["reused"] is reused
    for key in ("tree_files", "downloaded_files", "indexed_files", "parsed_files"):
        assert type(data[key]) is int, key
    assert data["tree_files"] == data["downloaded_files"] == count
    assert 0 < data["parsed_files"] <= data["indexed_files"] <= count
    skipped = data["skipped"]
    assert isinstance(skipped, dict)
    assert all(reason.strip() and type(n) is int and n >= 0 for reason, n in skipped.items())
    assert sum(skipped.values()) + data["parsed_files"] == count


def import_repository(client, request, count, reused):
    start = time.perf_counter()
    result = client.send("tools/call", dict(name="import_repository", arguments=request))
    elapsed = round((time.perf_counter() - start) * 1000, 2)
    data = result["structuredContent"]
    validate_import(data, request, count, reused)
    return data, elapsed


def check(exe, snapshots, repo, cases):
    count = PROJECTS[repo]
    revision, = {case["revision"] for case in cases}
    assert len(cases) == 5 and re.fullmatch(r"[a-f0-9]{40}", revision)
    request = dict(url=f"https://github.com/{repo}", revision=revision)
    client = Client(exe, None, env=dict(os.environ, CODEWAYMARK_REPOSITORIES=str(snapshots)))
    try:
        first, import_ms = import_repository(client, request, count, False)
        project = Path(first["project_path"]).resolve(strict=True)
        assert any(p.samefile(snapshots) for p in project.parents), "Import outside snapshots"
        tree = git_tree(request["url"], revision)
        assert len(tree) == count
        hidden = [p for p in (".gitattributes", ".gitignore") if p in tree]
        if repo == "Humanizr/Humanizer":
            assert len(hidden) == 2
        verify_snapshot(project, tree)
        verify_cases(project, cases)
        again, reuse_ms = import_repository(client, request, count, True)
        for key in ("project_path", "indexed_files", "parsed_files", "skipped"):
            assert again[key] == first[key], key
        client.root = first["project_path"]
        answers = ask_twice(client, cases)
    finally:
        client.close()

    verify_snapshot(project, tree)
    catalog = outline(project, repo, revision, None, sources=tree)
    assert catalog["source_links"] > 0
    indexed = catalog.pop("indexed")
    assert indexed == sum(catalog["cards"].values()) == first["indexed_files"]
    assert first["parsed_files"] == indexed - catalog["cards"].get("text-only", 0)
    fields = ("tree_files", "downloaded_files", "indexed_files", "parsed_files", "skipped")
    return dict(repository=repo, revision=revision, **{k: first[k] for k in fields},
                verified_blobs=len(tree), hidden_files=hidden, reused=again["reused"],
                import_ms=import_ms, reuse_ms=reuse_ms, **catalog,
                questions=[measure(c, a) for c, a in zip(cases, answers)])


if __name__ == "__main__":
    args = argparse.ArgumentParser(description=__doc__)
    args.add_argument("binary", type=Path)
    args.add_argument("output", type=Path)
    opt = args.parse_args()
    if not __debug__:
        args.error("Verification requires Python assertions")
    exe = opt.binary.resolve(strict=True)
    with CASES.open(encoding="utf-8-sig") as src:
        rows = list(csv.DictReader(src))
    assert {row["repository"] for row in rows} == PROJECTS.keys()
    opt.output.mkdir(parents=True)
    snapshots = opt.output.resolve() / "snapshots"
    snapshots.mkdir()
    report = dict(cases=CASES.name, rank="1-based, null outside first 5. CSV order within each repository.",
                  results=[])
    for repo in PROJECTS:
        result = check(exe, snapshots, repo, [row for row in rows if row["repository"] == repo])
        report["results"].append(result)
        print(json.dumps(result, ensure_ascii=False), flush=True)
    (opt.output / "import-public.json").write_text(json.dumps(report, ensure_ascii=False, indent=2)
                                                  + "\n", encoding="utf-8")
