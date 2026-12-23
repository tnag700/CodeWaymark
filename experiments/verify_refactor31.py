"""Verify automatic scenario migration between two local QS commits over real MCP stdio."""
import argparse
from contextlib import closing
from dataclasses import replace
from hashlib import sha256
import json
from pathlib import Path
import re
import tempfile

from catalog30 import Client, REVISION
from snapshot30 import export_snapshot
from verify_semantics31 import (
    check_case, check_claims, check_source, check_text, compare, get_outline, load_cases, parse_outline, require,
)


AFTER = "60ff791157f847af8e8b0443432c680f171b4797"
# Independently matched declarations in the two Git trees. A vanished path is
# never a license to rebind a query to the first method of the same name.
REMOVED = {
    "src/Shoggoth.Core/Board/ProjectDecisions.cs",
    "src/Shoggoth.Core/Specifications/SpecificationService.cs",
    "src/Shoggoth.Core/Tools/Git/GitTools.cs",
    "src/Shoggoth.Infrastructure/Storage/JsonSpecificationStore.cs",
}
MOVED = {
    "Shoggoth.Core.Runtime::AgentSupervisor::RestoreSessions": 2123,
    "Shoggoth.Host.Components.Pages::AgentChat::TryAddAttachment": 183,
    "Shoggoth.Host.Components.Pages::AgentChat::ChatChainServer": 150,
    "Shoggoth.Host.Components.Pages::AgentChat::OnSamplingOverrideChanged": 163,
    "Shoggoth.Infrastructure.Llm::OpenAiLlmClient::ProbeContextTokensAsync": 337,
    "Shoggoth.Infrastructure.Llm::OpenAiLlmClient::TryBuildDataUrl": 602,
}


def target(case):
    if case.file in REMOVED:
        return None
    return replace(case, line=MOVED.get(case.symbol, case.line))


def install_source(work, name):
    """Swap only src between verified exports. Keep the old source for independent checks."""
    require(name in ("before", "after") and work == work.resolve(strict=True), "unexpected snapshot")
    root = work / "project"
    source = work / name / "src"
    live = root / "src"
    backup = work / "before/src"
    for path in (source, live, backup):
        require(path.resolve() == path and path.is_relative_to(work), "path outside temporary project")
    require(source.is_dir(), "missing snapshot source")
    if name == "after":
        require(live.is_dir() and not backup.exists() and (root / ".codewaymark/scenarios/registry.json").is_file(),
                "expected indexed disposable project")
        live.rename(backup)
    require(not live.exists(), "unexpected source directory")
    source.rename(live)


def check_identity(case, binding, card):
    require(binding["file"] == card["path"] == case.file and binding["qualified"] == case.symbol,
            "wrong declaration owner")
    symbols = [s for s in card["symbols"] if s["name"] == case.symbol and s["kind"] == binding["kind"]]
    require(len(symbols) == 1, "ambiguous declaration")
    symbol = symbols[0]
    require(symbol["line"] == case.line and symbol["kind"] in ("method", "function"), "wrong declaration")
    signature = symbol["signature"]
    if card["analyzer"] == "Roslyn":
        _, separator, signature = symbol["symbol_id"].partition(":M:")
        require(separator, "missing Roslyn method signature")
    digest = None if signature is None else sha256(signature.encode()).hexdigest()
    require(binding["signature"] == digest, "wrong binding signature")


def read_pair(directory, key, active):
    require(re.fullmatch(r"[a-f0-9]{32}", key) and active["slot"] in (0, 1), "invalid publication address")
    base = directory / "generations" / key / str(active["slot"])
    pair = {}
    for ext in ("json", "md"):
        raw = base.with_suffix("." + ext).read_bytes()
        require(sha256(raw).hexdigest() == active[ext + "_sha256"], f"wrong active {ext} digest")
        require(raw == (directory / f"{key}.{ext}").read_bytes(), f"outdated {ext} mirror")
        pair[ext] = raw
    return json.loads(pair["json"]), pair["md"].decode("utf-8")


def check_removed(doc, md):
    require(doc["stale"] and doc["incomplete"] and doc["rows"] == [] and not doc.get("observations")
            and doc["candidates"] == [] and doc["reason"]
            and doc["incomplete_reasons"] == dict(analysis=["stale_binding"], observations=[]),
            "removed declaration still has evidence or candidates")
    require("Устарел." in md and doc["reason"] in md and "\n- " not in md and "### " not in md,
            "removed declaration retained Markdown steps")


def verify_live(root, case, spec, doc, md, outline):
    card = json.loads((root / ".codewaymark/cards" / (case.file + ".json")).read_bytes())
    check_identity(case, spec["binding"], card)
    entry, = [r for r in doc["rows"] if r["depth"] == 0 and r["kind"] == "entry"]
    row, = [r for r in doc["rows"] if r["depth"] == 0 and r["kind"] in ("decision", "rule", "rule_gap")]
    for item in (entry, row):
        require((item["file"], item["line"], item["data"]["from"]) == case.key, "wrong document root")
    data = row["data"]
    require(row["kind"] == "decision" and data["declaration"] == case.line
            and card["sha256"] == data["sha256"], "wrong decision address")
    compare(case, data["branches"], data["tail"])
    check_source(case, data, (root / case.file).read_bytes())
    check_claims(data, doc)
    check_text(case, data, outline[case.key], md, row["label"])
    return data


def inspect_publications(root, addresses, before=None):
    """Inspect every active pair before issuing any new build_flow that could repair one."""
    directory = root / ".codewaymark/scenarios"
    registry = directory / "registry.json"
    entries = json.loads(registry.read_bytes())["documents"]
    require(len(entries) == 29 and entries.keys() == set(addresses.values()), "changed document addresses")
    text = (root / ".codewaymark/index.md").read_text(encoding="utf-8")
    outline = parse_outline(text)
    results = {}
    for original, key in addresses.items():
        spec = entries[key]
        case = target(original) if before else original
        stale = case is None
        expected = case or original
        query = spec["query"]
        require(not spec["pending"] and spec["stale"] == stale, f"wrong refresh state {original.symbol}")
        require((query["file"], query["line"], query["symbol"]) == expected.key
                and query["behavior_version"] == 2 and query["include_outcomes"] and query["max_hops"] == 1,
                f"query changed {original.symbol}")
        if before:
            require(spec["binding"] == before[original]["binding"], f"rebound {original.symbol}")
        doc, md = read_pair(directory, key, spec["active"])
        require(doc["stale"] == stale and doc["behavior_version"] == 2 and doc["cards"] == spec["cards"],
                f"wrong active document {original.symbol}")
        link = f"- [`{original.symbol}`](scenarios/{key}.md) · `{original.file}` · формат 2"
        require((link + (" · устарел" if stale else "")) in text.splitlines(), "wrong outline link")
        if stale:
            require(not (root / original.file).exists() and doc["cards"][original.file] is None
                    and original.key not in outline, "removed source still active")
            check_removed(doc, md)
            data = None
        else:
            data = verify_live(root, case, spec, doc, md, outline)
        results[original] = dict(binding=spec["binding"], active=spec["active"], data=data)
    require(json.loads(registry.read_bytes())["documents"] == entries, "active pointer changed during read")
    return results


def claims(data):
    return [(c["claim_id"], c["claim_version"]) for c in [*data["branches"], data["tail"]] if "claim_id" in c]


def meaning(data):
    """Keep unknown continuations, source kind and assumptions, even when no claim has an ID."""
    def relative(value):
        if isinstance(value, dict):
            return {k: relative(v) for k, v in value.items() if k not in ("line", "range")}
        if isinstance(value, list):
            return [relative(v) for v in value]
        return value

    return relative({k: v for k, v in data.items() if k not in ("declaration", "sha256")})


def measure(work, before, after):
    removed, moved, changed, updated = [], [], [], []
    stable_claims = 0
    for case, old in before.items():
        current = target(case)
        new = after[case]
        if old["active"] != new["active"]:
            updated.append(case.symbol)
        if current is None:
            removed.append(case.symbol)
            continue
        source = (work / "before" / case.file).read_bytes()
        replacement = (work / "project" / case.file).read_bytes()
        require(source.splitlines()[case.line-1] == replacement.splitlines()[current.line-1],
                f"changed declaration at {case.symbol}")
        require(claims(old["data"]) == claims(new["data"]), f"changed assertion identity {case.symbol}")
        require(meaning(old["data"]) == meaning(new["data"]), f"changed decision or gap {case.symbol}")
        stable_claims += len(claims(old["data"]))
        if current.line != case.line:
            moved.append(dict(symbol=case.symbol, before=case.line, after=current.line))
        elif source != replacement:
            changed.append(case.symbol)
    require(len(removed) == 7 and len(moved) == 6 and len(changed) == 1, "unexpected revision delta")
    return dict(before=REVISION, after=AFTER, stable_addresses=len(after), stale=len(removed),
                current=len(after)-len(removed), stable_assertions=stable_claims,
                changed_publications=len(updated), removed=removed, moved=moved,
                changed_source_same_line=changed, republished=updated)


def run(binary, qs):
    cases = [c for c in load_cases() if c.project == "qs"]
    require(len(cases) == 29, "expected all 29 QS cases")
    with tempfile.TemporaryDirectory(prefix="gw31-refactor-") as workdir:
        work = Path(workdir).resolve(strict=True)
        root = work / "project"
        root.mkdir()
        export_snapshot(qs, REVISION, work / "before")
        export_snapshot(qs, AFTER, work / "after")
        install_source(work, "before")
        with closing(Client(binary, root)) as client:
            outline = get_outline(client, cases)
            addresses = {c: Path(check_case(client, c, 2, outline)[0]).stem for c in cases}
            before = inspect_publications(root, addresses)
        print("Checked 29 initial publications, replacing src", flush=True)
        install_source(work, "after")
        with closing(Client(binary, root)) as client:
            client.ask("behavior")
            after = inspect_publications(root, addresses, before)
            result = measure(work, before, after)
            print("Checked automatic refresh, requerying surviving declarations", flush=True)
            outline = parse_outline((root / ".codewaymark/index.md").read_text(encoding="utf-8"))
            for original, key in addresses.items():
                if current := target(original):
                    path, data = check_case(client, current, 2, outline)
                    require(Path(path).stem == key and data == after[original]["data"], "requery mismatch")
            require(inspect_publications(root, addresses, before) == after, "requery changed saved evidence")
        return result


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("qs", type=Path)
    parser.add_argument("--output", type=Path)
    args = parser.parse_args()
    text = json.dumps(run(args.binary.resolve(strict=True), args.qs), ensure_ascii=False, indent=2)
    if args.output:
        args.output.write_text(text + "\n", encoding="utf-8")
    print(text)
