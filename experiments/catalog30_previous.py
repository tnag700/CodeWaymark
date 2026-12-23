"""Compare top-five source locations on the earlier QS and Rust question sets."""
import argparse
import csv
import json
from pathlib import Path
import re
import subprocess
import tempfile
import zipfile

from catalog30 import Client, HERE, require_rust_revision


def rank(case, text):
    for index, hit in enumerate(text.split("\n\n")[:5], 1):
        m = re.match(r"^([^:]+):(\d+)", hit)
        if m and m[1] == case["expected_file"] and int(case["first"]) <= int(m[2]) <= int(case["last"]):
            return index
    return None


def compare(options, label, repo, paths, cases):
    data = {}
    revision, = {case["revision"] for case in cases}
    with tempfile.TemporaryDirectory(prefix="gw30-previous-") as work:
        archive = Path(work) / "source.zip"
        subprocess.run(["git", "-C", repo, "archive", "--format=zip", "-o", archive,
                        revision, *paths], check=True)
        for build, exe in (("alpha3", options.before), ("alpha4", options.after)):
            project = Path(work) / build
            with zipfile.ZipFile(archive) as zipped:
                zipped.extractall(project)
            client = Client(exe.resolve(), project)
            try:
                for case in cases:
                    text, _ = client.ask(case["question"])
                    key = case["group"] + case["id"]
                    data.setdefault(key, {})[build] = [rank(case, text), text]
                    if "[rule]" in text:
                        print(key, build, text.splitlines()[0][:240], flush=True)
            finally:
                client.close()
    assert len(data) == len(cases)
    (options.output / f"{label}-legacy.json").write_text(
        json.dumps(data, ensure_ascii=False, indent=2), encoding="utf-8")
    for build in ("alpha3", "alpha4"):
        ranks = [row[build][0] for row in data.values()]
        print(label, build, len(data), "top 1", ranks.count(1), "top 5", len(data) - ranks.count(None))
    for key, row in data.items():
        before, after = row["alpha3"][0], row["alpha4"][0]
        if before != after:
            print(key, before, "→", after)


if __name__ == "__main__":
    args = argparse.ArgumentParser(description=__doc__)
    for name in ("before", "after", "qs", "output"):
        args.add_argument(name, type=Path)
    args.add_argument("--rust-repo", type=Path, default=HERE,
                      help="Local Git repository containing the original Rust benchmark commit")
    options = args.parse_args()
    options.output.mkdir(parents=True, exist_ok=True)
    with (HERE / "docs/questions-2.9.csv").open(encoding="utf-8-sig") as src:
        rows = list(csv.DictReader(src))
    rust_revision, = {r["revision"] for r in rows if r["group"].endswith("rust")}
    require_rust_revision(options.rust_repo, rust_revision)
    for label, repo, paths in (("qs", options.qs, ["src", "tests"]), ("rust", options.rust_repo, ["src"])):
        compare(options, label, repo, paths, [r for r in rows if r["group"].endswith(label)])
