"""Replay the frozen questions against a disposable, map-free QwenShoggoth export."""
import argparse
import csv
import json
import math
from pathlib import Path
import re
import subprocess
import tempfile
import time
from urllib.parse import unquote
import zipfile

REVISION = "ec01a8d404781066d5c8a7c17868739f439a6279"
CORE = "src/Shoggoth.Core/"
HERE = Path(__file__).resolve().parents[1]


def require_rust_revision(repository, revision):
    # Check before the slower external replays. A fresh public checkout
    # need not contain the Git objects from the original measurement.
    result = subprocess.run(["git", "-C", repository, "cat-file", "-e", revision + "^{commit}"],
                            stderr=subprocess.DEVNULL)
    if result.returncode:
        raise ValueError(f"Pass --rust-repo with a local Git archive containing {revision}")


class Client:
    def __init__(self, exe, root, *, env=None):
        self.proc = subprocess.Popen([exe], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                     text=True, encoding="utf-8", env=env)
        self.root = root
        self.seq = 0
        self.send("initialize", dict(protocolVersion="2025-06-18", capabilities={},
                                     clientInfo=dict(name="catalog-replay", version="1")))
        self.send("notifications/initialized", {}, False)

    def send(self, method, params, reply=True):
        msg = dict(jsonrpc="2.0", method=method, params=params)
        if reply:
            self.seq += 1
            msg["id"] = self.seq
        print(json.dumps(msg), file=self.proc.stdin, flush=True)
        while reply:
            raw = self.proc.stdout.readline()
            if not raw:
                raise RuntimeError("CodeWaymark exited")
            data = json.loads(raw)
            if data.get("id") == self.seq:
                if "error" in data or data["result"].get("isError"):
                    raise RuntimeError(data)
                return data["result"]

    def ask(self, task):
        opts = dict(project_path=str(self.root), task=task, wait_for_index=True)
        start = time.perf_counter()
        result = self.send("tools/call", dict(name="get_context", arguments=opts))
        return result["content"][0]["text"], round((time.perf_counter() - start) * 1000, 2)

    def close(self):
        self.proc.stdin.close()
        if self.proc.wait(timeout=15):
            raise RuntimeError("CodeWaymark failed")


def ranks(case):
    """First matching location and first condition with its outcome in the same hit."""
    location = explanation = None
    test, effect = case["condition"], case["consequence"]
    for rank, hit in enumerate(case["answer"].split("\n\n")[:5], 1):
        source = re.match(r"^([^:]+):(\d+)", hit)
        if not source or source[1] != CORE + case["file"]:
            continue
        if not int(case["first"]) <= int(source[2]) <= int(case["last"]) or test not in hit:
            continue
        location = location or rank
        if f"{test} → {effect}" in hit or f"if ({test}) return {effect};" in hit:
            explanation = rank
            break
    return location, explanation


def metrics(data):
    timings = sorted(t for case in data["questions"] for t in case["times_ms"])
    result = {k: v for k, v in data.items() if k != "questions"}
    result["warm_requests"] = len(timings)
    for pct in (50, 95):
        result[f"warm_p{pct}_ms"] = timings[math.ceil(len(timings) * pct / 100) - 1]
    if "updates_ms" in data:
        times = sorted(data["updates_ms"])
        result["update_p95_ms"] = times[math.ceil(len(times) * .95) - 1]
    positions = [ranks(case) for case in data["questions"]]
    result["condition_rank"] = [c for c, _ in positions]
    result["explanation_rank"] = [e for _, e in positions]
    return result


def replay(exe, root, out, baseline):
    with (HERE / "docs/questions-3.0.csv").open(encoding="utf-8-sig") as src:
        cases = list(csv.DictReader(src))
    for case in cases:
        lines = (root / CORE / case["file"]).read_text(encoding="utf-8-sig").splitlines()
        block = "\n".join(lines[int(case["first"]) - 1:int(case["last"])])
        assert case["condition"] in block and case["consequence"].replace("throw ", "throw new ") in block
    data = {"sha": REVISION, "questions": cases}
    for run in ("cold", "reopen"):
        client = Client(exe, root)
        try:
            _, data[run + "_ms"] = client.ask(cases[0]["question"])
            if run == "cold":
                card = root / ".codewaymark/cards" / (CORE + "SelfBuild/WatchdogPolicy.cs.json")
                data["analyzer"] = json.loads(card.read_bytes())["analyzer"]
                assert data["analyzer"] == "Roslyn"
                for case in cases:
                    case["times_ms"] = []
                for _ in range(6):
                    for case in cases:
                        text, ms = client.ask(case["question"])
                        case.setdefault("answer", text)
                        assert case["answer"] == text
                        case["times_ms"].append(ms)
                (out / "answers.json").write_text(json.dumps(data, indent=2, ensure_ascii=False),
                                                   encoding="utf-8")
            page = root / ".codewaymark/index.md"
            if not baseline:
                assert page.is_file()
                if run == "cold":
                    (out / "index.md").write_bytes(page.read_bytes())
                    data["source_links"] = verify_links(root, page, out)
                else:
                    assert (out / "index.md").read_bytes() == page.read_bytes()
                    verify_edits(client, root, cases[0], page, data)
        finally:
            client.close()
    (out / "answers.json").write_text(json.dumps(data, indent=2, ensure_ascii=False),
                                       encoding="utf-8")
    print(json.dumps(metrics(data), indent=2))
    for case in cases:
        print(case["answer"].splitlines()[0][:350])


def verify_links(root, page, out):
    text = page.read_text(encoding="utf-8")
    links = re.findall(r"\]\(\.\./(src/[^)#]+)#L(\d+)\)", text)
    assert links and text.count("](../") == len(links)
    lengths = {}
    for path, number in links:
        path = unquote(path)
        if path not in lengths:
            lengths[path] = len((root / path).read_bytes().splitlines())
        assert 1 <= int(number) <= lengths[path], (path, number)
    for group in re.findall(r"\]\(#(group-\d+)\)", text):
        assert text.count(f'id="{group}"') == 1
    assert "`tool` `Shoggoth.Core.Tools.Git::GitStatusTool::ExecuteAsync`" in text
    assert "context.WorkDir is null → GitToolFormat.NoWorkDir" in text
    assert "RestartRequest.ExitCode = 42" in text
    remote = f"https://github.com/Krokozor/QwenShoggoth/blob/{REVISION}/"
    (out / "QwenShoggoth.md").write_text(text.replace("](../src/", f"]({remote}src/"),
                                        encoding="utf-8")
    return len(links)


def verify_edits(client, root, case, page, data):
    src = root / CORE / case["file"]
    original = src.read_bytes()
    test = case["condition"]
    changed = test.replace(">=", ">")
    data["updates_ms"] = []
    for body, expected in [(original.replace(test.encode(), changed.encode()), changed),
                           (original, test)] * 10:
        start = time.perf_counter()
        src.write_bytes(body)
        while expected not in page.read_text(encoding="utf-8"):
            if time.perf_counter() - start > 45:
                raise RuntimeError("No automatic update")
            time.sleep(.025)
        data["updates_ms"].append(round((time.perf_counter() - start) * 1000, 2))
        first = client.ask(case["question"])[0].splitlines()[0]
        assert expected in first and "[rule]" in first and case["consequence"] in first, first


if __name__ == "__main__":
    args = argparse.ArgumentParser(description=__doc__)
    args.add_argument("binary", type=Path)
    args.add_argument("qs", type=Path)
    args.add_argument("output", type=Path)
    args.add_argument("--baseline", action="store_true", help="alpha.3 without a project outline")
    options = args.parse_args()
    binary, qs, output = options.binary, options.qs, options.output
    output.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="gw30-qs-") as work:
        archive = Path(work) / "src.zip"
        subprocess.run(["git", "-C", qs, "archive", "--format=zip", "-o", archive,
                        REVISION, "src"], check=True)
        project = Path(work) / "project"
        with zipfile.ZipFile(archive) as zip_file:
            zip_file.extractall(project)
        replay(binary.resolve(), project, output, options.baseline)
