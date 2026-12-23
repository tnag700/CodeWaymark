"""Replay the frozen alpha.10 rules and independent inputs on isolated local snapshots."""
import argparse
from collections import Counter
from contextlib import closing
import csv
from dataclasses import dataclass
from hashlib import sha256
import inspect
import json
from pathlib import Path
import re
import tempfile
from urllib.parse import unquote

from catalog30 import Client, HERE, REVISION
from snapshot30 import export_snapshot


REVISIONS = {
    "qs": REVISION,
    "semver": "9e60e4c214ce1d6df47e0db031eb5bf9453789d4",
    "Humanizer": "d64c128aa261eeaf5af964964ff3b90df13667ad",
}
CSV_SHA256 = "f8d074c94964f163fc01d342e61cb67a1dd36d65e2e66e9b6292737366b2abed"
DENOMINATOR = dict(declarations=97, conditions=101, actions=107, throws=24, returns=83, unknown_tails=91)
NORMAL_END = "метод завершается без возвращаемого значения"
UNKNOWN_VALUE = "если вычисление завершится нормально, метод вернёт его результат, значение неизвестно"
UNKNOWN_TAIL = "продолжение неизвестно"
THROW_ASSUMPTION = " (если вычисление аргументов и создание исключения завершатся успешно)"
CHECK_REVISION = "Shoggoth.Core.Board::KanbanService::CheckRevision"
EXTRA_GUARD = "Humanizer::IndianGroupingGenderedNumberToWordsConverter::ConvertCardinal"

# Independently inspected in the Git trees above. A known return statement does
# not make its value known. ConvertCardinal also has a preceding negative case.
COMPUTED_RETURNS = {
    "Shoggoth.Core.Tools.Git::GitStatusTool::ExecuteAsync": 75,
    "Humanizer.SourceGenerators::HumanizerSourceGenerator::NumberToWordsEngineContractFactory::CreateEnumValue": 447,
    "Humanizer.SourceGenerators::HumanizerSourceGenerator::TimeOnlyToClockNotationEngineContractFactory::CreateEnumValue": 64,
    "Humanizer::CardinalPluralRules::SelectHebrew": 172,
    "Humanizer::BillionStrategyNumberToWordsConverter::ApplyOrdinalGender": 268,
    EXTRA_GUARD: 76,
    "Humanizer::UnitLeadingCompoundNumberToWordsConverter::BuildCardinalScalePart": 148,
    "Humanizer::NumberToWordsExtension::TryGetNativeFirstOrdinalWord": 133,
}


def require(ok, message):
    if not ok:
        raise ValueError(message)


@dataclass(frozen=True)
class Case:
    project: str
    file: str
    line: int
    symbol: str
    guards: tuple
    tail: str
    expression: str | None
    legacy: str = "gap"

    @property
    def key(self):
        return self.file, self.line, self.symbol


def load_cases():
    text = (HERE / "docs/rules-3.0-alpha10.csv").read_text(encoding="utf-8-sig")
    require(sha256(text.encode()).hexdigest() == CSV_SHA256, "frozen alpha.10 CSV changed")
    result = []
    for r in csv.DictReader(text.splitlines()):
        guards = tuple((r["condition"+i], r["action"+i], r["expression"+i])
                       for i in ("1", "2") if r["condition"+i])
        result.append(Case(r["project"], r["file"], int(r["line"]), r["symbol"], guards,
                           r["tail"], r["tail_expression"], r["scenario_alpha10"]))
    return result


def count_cases(cases):
    actions = Counter(action for case in cases for _, action, _ in case.guards)
    tails = Counter(c.tail for c in cases)
    counts = dict(declarations=len(cases), conditions=actions.total(), actions=actions.total()+tails["return"],
                  throws=actions["throw"], returns=actions["return"]+tails["return"], unknown_tails=tails["unknown"])
    require(counts == DENOMINATOR and len({(c.project, c.key) for c in cases}) == len(cases)
            and Counter(c.project for c in cases) == {"qs": 29, "semver": 5, "Humanizer": 63}
            and Counter(c.legacy for c in cases) == {"equal": 1, "gap": 96}, f"wrong denominator: {counts}")
    return counts


def compare(case, branches, tail):
    """Compare ordered facts, not two generated descriptions of the same facts."""
    expected = case.guards
    if case.symbol == EXTRA_GUARD:
        require(len(branches) == 2, "wrong branches for refined tail")
        expected += (("number < 0", "return", None),)
        require((branches[1]["line"], branches[1]["action"]["line"]) == (71, 73), "new branches moved")
    actual = tuple((b["condition"], b["action"]["kind"], b["action"].get("value")) for b in branches)
    require(actual == expected, f"wrong branches: {actual}")
    action = tail.get("action")
    if case.tail == "return":
        require(tail["kind"] == "action" and action["kind"] == "return"
                and action.get("value") == case.expression, "wrong final return tail")
    elif case.symbol == CHECK_REVISION:
        require(tail["kind"] == "normal_end" and action is None, "expected void tail")
    elif case.symbol not in COMPUTED_RETURNS:
        require(tail["kind"] == "unknown" and tail.get("reason") and action is None,
                "unknown tail needs a reason and no action")
    else:
        require(tail["kind"] == "action" and action["kind"] == "return"
                and action["line"] == COMPUTED_RETURNS.get(case.symbol)
                and (case.symbol != EXTRA_GUARD or len(branches) == 2)
                and action.get("value_status") == "unknown" and "value" not in action,
                "unsupported refinement of unknown tail")


def read_active(root, path, query):
    match = re.fullmatch(r"\.codewaymark/scenarios/([0-9a-f]{32})\.md", path)
    require(match, "unexpected document address")
    key = match[1]
    directory = root / ".codewaymark/scenarios"

    def spec():
        return json.loads((directory / "registry.json").read_bytes())["documents"][key]

    entry = spec()
    require(not entry["stale"] and not entry.get("pending"), "stale or pending scenario")
    for field in ("file", "symbol", "line", "max_hops", "include_outcomes", "behavior_version"):
        default = 1 if field == "behavior_version" else None
        require(entry["query"].get(field, default) == query.get(field, default), f"wrong query {field}")
    active = entry["active"]
    require(active["slot"] in (0, 1), "invalid active slot")
    base = directory / "generations" / key / str(active["slot"])
    md, raw = base.with_suffix(".md").read_bytes(), base.with_suffix(".json").read_bytes()
    require(sha256(md).hexdigest() == active["md_sha256"] and
            sha256(raw).hexdigest() == active["json_sha256"], "active pair hash mismatch")
    require(spec() == entry, "registry pointer changed while reading")
    doc = json.loads(raw)
    require(not doc["stale"], "stale active document")
    return doc, md.decode("utf-8")


def read_pages(client, query, size=100):
    args = dict(query, project_path=str(client.root), budget_tokens=250000, page_size=size)
    stamps = set()
    rows = []
    while True:
        page = client.send("tools/call", dict(name="build_flow", arguments=args))["structuredContent"]
        if not rows:
            first = page
        for field in ("document", "snapshot", "total", "incomplete", "behavior_version", "incomplete_reasons"):
            require(page.get(field) == first.get(field), f"page changed {field}")
        require(page["rows"], "empty page")
        for row in page["rows"]:
            require(row["id"] not in stamps, "duplicate page row")
            stamps.add(row["id"])
            rows.append({k: v for k, v in row.items() if k != "id"})
        if page["next_cursor"] is None:
            require(len(rows) == first["total"], "lost page")
            return dict(first, rows=rows, next_cursor=None)
        require(len(rows) < first["total"], "unexpected continuation")
        args = dict(args, cursor=page["next_cursor"])


def canonical(value):
    return json.dumps(value, sort_keys=True, ensure_ascii=False, separators=(",", ":"))


def match_rows(page, doc):
    # MCP ranks rows. The order *inside* a decision must remain unchanged.
    require(sorted(map(canonical, page["rows"])) == sorted(map(canonical, doc["rows"])),
            "MCP and active JSON rows differ")
    require(page["incomplete"] == doc["incomplete"], "inconsistent incomplete flag")
    if page.get("behavior_version") == 2:
        require(doc["behavior_version"] == 2 and page["incomplete_reasons"] == doc["incomplete_reasons"],
                "wrong document version or reasons")


def parse_outline(text):
    rules = {}
    section = False
    for line in text.splitlines():
        if line.startswith("#"):
            section = line.startswith("### Правила")
        if not section:
            continue
        if line.startswith("- `"):
            match = re.match(r"- `([^`]+)` .*?\]\(\.\./([^#]+)#L(\d+)\) · `([^`]+)`", line)
            require(match, "bad rule link in outline")
            key = unquote(match[2]), int(match[3]), match[1]
            require(key not in rules, f"duplicate outline address {key}")
            rules[key] = (match[4], set())
        elif line.startswith("  - Условия и исходы"):
            rules[key][1].update((unquote(path), int(n))
                                 for path, n in re.findall(r"\]\(\.\./([^#]+)#L(\d+)\)", line))
    return rules


def action_text(action, catalog=False):
    if action["kind"] == "throw":
        return ("throw " if catalog else "выбросить ") + action["value"] + THROW_ASSUMPTION
    if action["value_status"] == "unknown":
        return UNKNOWN_VALUE
    return ("" if catalog else "вернуть ") + action["value"]


def summary_text(data, catalog=False):
    parts = [b["condition"] + " → " + action_text(b["action"], catalog) for b in data["branches"]]
    tail = data["tail"]
    if tail["kind"] == "action":
        parts.append("иначе → " + action_text(tail["action"], catalog))
    else:
        parts.append(UNKNOWN_TAIL if tail["kind"] == "unknown" else "иначе → " + NORMAL_END)
    return " · ".join(parts)


def check_text(case, data, outline, markdown, label):
    summary, links = outline
    require(summary == summary_text(data, True), f"wrong outline: {summary}")
    require(label == case.symbol + " → " + summary_text(data), f"wrong graph label: {label}")
    heading = f"### `{case.symbol}` · `{case.file}:{case.line}`"
    require(markdown.count(heading) == 1, "wrong Markdown root")
    block = markdown.split(heading)[1].split("\n##")[0]
    lines = [line.replace("`", "") for line in block.splitlines() if line.startswith("- ")]
    expected_lines = []
    expected_links = set()
    for claim in [*data["branches"], data["tail"]]:
        prefix = "- Иначе"
        if "condition" in claim:
            expected_links.add((case.file, claim["line"]))
            prefix = f"- Если {claim['condition']} (стр. {claim['line']}),"
        if action := claim.get("action"):
            expected_links.add((case.file, action["line"]))
            expected_lines.append(f"{prefix} {action_text(action)} (стр. {action['line']}).")
        else:
            end = UNKNOWN_TAIL if claim["kind"] == "unknown" else NORMAL_END
            if claim["kind"] == "normal_end":
                expected_links.add((case.file, claim["line"]))
                end += f" (стр. {claim['line']})"
            expected_lines.append(f"- Иначе {end}.")
    require(lines == expected_lines, f"Markdown mismatch: {lines}")
    require(expected_links == links, f"wrong outline links {expected_links ^ links}")


def source_span(raw, site):
    span = site["range"]
    start, end = span["start_byte"], span["end_byte"]
    require(0 <= start < end <= len(raw) and raw.count(b"\n", 0, start)+1 == site["line"],
            "wrong site coordinates")
    return " ".join(raw[start:end].decode("utf-8").split())


def check_source(case, data, raw):
    require(data["sha256"] == sha256(raw).hexdigest(), "wrong source digest")
    if case.symbol == CHECK_REVISION:
        require(b"void CheckRevision(" in raw.splitlines()[75] and data["tail"]["line"] == 80
                and source_span(raw, data["tail"]) == "}", "missing void evidence")
    current = case.line
    for claim in [*data["branches"], data["tail"]]:
        if "condition" in claim:
            n = claim["line"]
            require(current <= n and claim["condition"] == source_span(raw, claim), f"wrong guard line {n}")
            current = n
        if "action" not in claim:
            continue
        action = claim["action"]
        n = action["line"]
        line = source_span(raw, action)
        require(current <= n < case.line+24, f"unexpected action line {n}")
        current = n
        value = action.get("value")
        if action["kind"] == "return":
            status = "constant" if value in ("true", "false", "null") or (value or "").isdigit() else "expression"
            require(action["value_status"] == (status if value else "unknown"), f"wrong value status at {n}")
            require(line.startswith("return ") and (not value or line.rstrip(";") == "return " + value),
                    f"missing return at {n}")
        else:
            keyword = "raise " if case.file.endswith(".py") else "throw new "
            require(line.startswith(keyword + value + "("), f"missing throw at {n}")


def check_claims(data, page):
    require(data["schema"] == 2 and page["behavior_version"] == 2, "wrong behavior schema")
    reasons = page["incomplete_reasons"]
    require(not reasons["observations"] and bool(reasons["analysis"]) == page["incomplete"],
            "wrong analysis status")
    previous = []
    gaps = set()
    for claim in [*data["branches"], data["tail"]]:
        require(claim["previous_false"] == previous, "wrong branch priority")
        gaps.update(claim["gaps"])
        if claim.get("kind") == "unknown":
            require(claim["reason"] in claim["gaps"], "missing continuation gap")
            continue
        for field in ("claim_id", "claim_version"):
            require(re.fullmatch("[0-9a-f]{64}", claim[field]), f"invalid {field}")
        previous.append(claim["claim_id"])
        scope, basis = claim["scope"], claim["basis"]
        require(scope["kind"] == "callable" and scope["range"] and basis["source"] == "Tree-sitter"
                and basis["range"] and claim["strength"] == "syntax"
                and "tests_complete_normally" in claim["assumptions"], "missing claim provenance")
        action = claim.get("action", {})
        if action.get("kind") == "throw":
            require("arguments_and_exception_creation_succeed" in claim["assumptions"], "missing throw assumption")
        if action.get("value_status") == "unknown":
            require("unknown_value" in claim["gaps"] and "value" not in action, "missing value gap")
    require(gaps == set(data["gaps"]) and gaps <= set(reasons["analysis"]), "missing gap")
    require(len(set(previous)) == len(previous), "duplicate claim")


def check_legacy(case, row, page):
    if case.legacy == "gap":
        require(row["kind"] == "rule_gap" and page["incomplete"], "lost legacy gap")
        return
    require(row["kind"] == "rule", "lost complete v1 rule")
    rule = row["data"]["rule"]
    guards = tuple((b["condition"], "return", b["then"]["value"]) for b in rule["branches"])
    require(guards == case.guards and rule["otherwise"]["value"] == case.expression, "changed v1 rule")


def check_case(client, case, version, outline):
    query = dict(file=case.file, line=case.line, symbol=case.symbol, max_hops=1,
                 include_outcomes=True, behavior_version=version)
    page = read_pages(client, query, size=1 if case.project == "fixture" else 100)
    doc, md = read_active(client.root, page["document"], query)
    match_rows(page, doc)
    root = [r for r in page["rows"] if r["depth"] == 0 and r["file"] == case.file and r["line"] == case.line]
    entry, = [r for r in root if r["kind"] == "entry"]
    row, = [r for r in root if r["kind"] in ("rule", "rule_gap", "decision")]
    data = row["data"]
    require(entry["data"]["from"] == data["from"] == case.symbol, "wrong owner")
    if version == 1:
        check_legacy(case, row, page)
    else:
        require(row["kind"] == "decision", f"missing v2 decision: {row['kind']}")
        compare(case, data["branches"], data["tail"])
        check_source(case, data, (client.root / case.file).read_bytes())
        check_claims(data, page)
        check_text(case, data, outline[case.key], md, row["label"])
    return page["document"], data


def predict(data, n):
    tests = {"n < 0": n < 0, "n <= 0": n <= 0}
    for branch in data["branches"]:
        if tests[branch["condition"]]:
            action = branch["action"]
            return action["kind"], action.get("value")
    if data["tail"]["kind"] == "unknown":
        return "unknown", None
    action = data["tail"]["action"]
    return action["kind"], action.get("value")


# Only these local fixtures are executed. No source from a snapshot is run.
def priority(n):
    if n < 0:
        return 7
    if n <= 0:
        return 11
    return 13


def reordered(n):
    if n <= 0:
        return 11
    if n < 0:
        return 7
    return 13


def computed(n):
    if n < 0:
        return 7
    if n <= 0:
        return abs(n)
    return n + 2


def guarded(n):
    if n < 0:
        raise ValueError("private")
    positive = n + 1
    return positive


def throws_first(n):
    if n <= 0:
        raise ValueError("private")
    if n < 0:
        return 7
    return 13


def nested(n):
    if n < 0:
        return 7
    if n <= 0:
        if n == 0:
            return 0
    return 13


def score(function, n, predicted):
    try:
        observed = "return", str(function(n))
    except ValueError:
        observed = "throw", "ValueError"
    if function in (guarded, nested) and n >= 0:
        return "unknown" if predicted == ("unknown", None) else "incorrect"
    if function == computed and n >= 0:
        return "partial" if predicted == ("return", None) and observed[0] == "return" else "incorrect"
    return "correct" if predicted == observed else "incorrect"


def independent(binary):
    negative, nonpositive = ("n < 0", "return", "7"), ("n <= 0", "return", "11")
    source, cases = "", []
    for fn, guards, tail, expression in [
        (priority, (negative, nonpositive), "return", "13"),
        (reordered, (nonpositive, negative), "return", "13"),
        (computed, (negative, ("n <= 0", "return", None)), "return", None),
        (guarded, (("n < 0", "throw", "ValueError"),), "unknown", ""),
        (throws_first, (("n <= 0", "throw", "ValueError"), negative), "return", "13"),
        (nested, (negative,), "unknown", ""),
    ]:
        case = Case("fixture", "probe.py", source.count("\n")+1, fn.__name__, guards, tail, expression)
        cases.append((fn, case))
        source += inspect.getsource(fn) + "\n"
    scores = dict(correct=0, partial=0, incorrect=0, unknown=0)
    inputs = [-(2**63), -2, -1, 0, 1, 2, 2**63 - 1]
    controls = {}
    with tempfile.TemporaryDirectory(prefix="gw31-input-") as work:
        root = Path(work)
        (root / "probe.py").write_text(source, encoding="utf-8")
        with closing(Client(binary, root)) as client:
            outline = get_outline(client, [c for _, c in cases])
            for fn, case in cases:
                _, data = check_case(client, case, 2, outline)
                verdicts = [score(fn, n, predict(data, n)) for n in inputs]
                controls[fn.__name__] = verdicts
                for verdict in verdicts:
                    scores[verdict] += 1
    require(scores == dict(correct=30, partial=4, incorrect=0, unknown=8), f"input controls: {controls}")
    return dict(**scores, inputs=inputs, by_function=controls)


def get_outline(client, cases):
    client.ask("behavior")
    outline = parse_outline((client.root / ".codewaymark/index.md").read_text(encoding="utf-8"))
    missing = {c.key for c in cases} - outline.keys()
    require(not missing, f"missing outline addresses: {missing}")
    return outline


def replay(binary, root, cases):
    saved = {}
    addresses = set()
    legacy = Counter()
    for restart in (False, True):
        with closing(Client(binary, root)) as client:
            outline = get_outline(client, cases)
            for case in (reversed(cases) if restart else cases):
                try:
                    if not restart:
                        old, _ = check_case(client, case, 1, outline)
                        legacy[case.legacy] += 1
                        addresses.add(old)
                    path, data = check_case(client, case, 2, outline)
                    if restart:
                        require(saved[case] == (path, data), "decision changed after restart")
                    else:
                        addresses.add(path)
                        saved[case] = (path, data)
                except Exception as error:
                    raise ValueError(f"{case.key}, restart={restart}: {error}") from error
            require(parse_outline((root / ".codewaymark/index.md").read_text(encoding="utf-8")) == outline,
                    "outline changed during replay")
    require(len(addresses) == 2*len(cases), "shared scenario address")
    require(len(saved) == len(cases), "lost case")
    claims = [d for _, d in saved.values()]
    refinements = {c.symbol: (data["tail"].get("action") or data["tail"])["line"]
                   for c, (_, data) in saved.items() if c.tail == "unknown" and data["tail"]["kind"] != "unknown"}
    additional = sorted(outline.keys() - {c.key for c in cases})
    return dict(declarations=len(cases), v1=dict(equal=legacy["equal"], gap=legacy["gap"]),
                additional_addresses=additional,
                v2=len(saved), reversed_after_restart=len(saved), additional_methods=len(outline)-len(cases),
                additional_guards=sum(len(d["branches"])-len(c.guards) for c, (_, d) in saved.items()),
                tails=dict(Counter(d["tail"]["kind"] for d in claims)), refined_tail_lines=refinements,
                decisions_sha256=sha256(canonical(claims).encode()).hexdigest())


def run(binary, qs, public):
    cases = load_cases()
    result = dict(csv_sha256=CSV_SHA256, frozen=count_cases(cases), projects={})
    result["independent_inputs"] = independent(binary)
    for name, revision in REVISIONS.items():
        with tempfile.TemporaryDirectory(prefix="gw31-") as work:
            print(f"{name} @ {revision}", flush=True)
            root = Path(work) / name
            if name == "qs":
                # The frozen QS catalog covers only src. Keep the rest outside the indexed root.
                snapshot = Path(work) / "snapshot"
                export_snapshot(qs, revision, snapshot)
                root.mkdir()
                (snapshot / "src").rename(root / "src")
            else:
                export_snapshot(public / name, revision, root)
            require(not (root / ".codewaymark").exists(), "unexpected pre-existing index")
            rows = replay(binary, root, [c for c in cases if c.project == name])
            result["projects"][name] = dict(revision=revision, **rows)
    return result


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("qs", type=Path)
    parser.add_argument("public", type=Path)
    parser.add_argument("--output", type=Path)
    args = parser.parse_args()
    report = run(args.binary.resolve(strict=True), args.qs, args.public)
    text = json.dumps(report, ensure_ascii=False, indent=2)
    if args.output:
        args.output.write_text(text + "\n", encoding="utf-8")
    print(text)
