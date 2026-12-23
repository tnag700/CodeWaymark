"""Verify early exits and loop counterexamples on a fresh stdio MCP server."""
import argparse
from contextlib import closing
import csv
from hashlib import sha256
import json
from pathlib import Path

from catalog30 import HERE, Client
from snapshot30 import temporary_snapshot
from verify_control32 import control, polarities, query
from verify_semantics31 import REVISIONS, match_rows, read_active, read_pages, require


COUNT = """    static int CountOccurrences(string text, string value) {
        if (value.Length == 0) return 0;
        int i = 0, count = 0;
        while (i + value.Length <= text.Length) {
            if (text.Substring(i, value.Length) == value) count++;
            i++;
        }
        return count;
    }
"""
INVERTED = COUNT.replace("CountOccurrences", "Inverted").replace("(value.Length == 0)", "(!(value.Length == 0))")
SOURCE = "static class Loops {\n" + COUNT + INVERTED + """    static int Outer(bool stop, int n, int inner) {
        while (n-- > 0) {
            if (stop) return -1;
            while (inner > 0) inner--;
            stop = n == 1;
        }
        return n;
    }
    static int Reject(bool invalid, int n) {
        if (invalid) throw new System.ArgumentException();
        while (n > 0) n--;
        return n;
    }
    static int AfterLoop(bool stop, int n) {
        while (n > 0) n--;
        if (stop) return -1;
        return n;
    }
    static int BackPath(bool stop, int n) {
    retry:
        if (stop) return -1;
        while (n-- > 0) {
            stop = n == 1;
            if (stop) goto retry;
        }
        return n;
    }
    static int Protected(bool stop, int n) {
        if (stop) return -1;
        while (n > 0) {
            try { n--; } finally { System.GC.KeepAlive(n); }
        }
        return n;
    }
    static int Skip(bool stop, int n) {
        if (stop) return -1;
        while (n > 0) {
            n--;
            if (n == 3) continue;
            if (n == 2) break;
        }
        return n;
    }
    static int Each(bool stop, int[] items) {
        if (stop) return -1;
        foreach (var item in items) {
            if (item == 0) continue;
            if (item == 1) break;
        }
        return 2;
    }
    static int EachList(bool stop, System.Collections.Generic.List<int> items) {
        if (stop) return -1;
        int total = 0;
        foreach (var item in items) total += item;
        return total;
    }
    static int NestedEach(bool stop, System.Collections.Generic.IEnumerable<int> items) {
        if (stop) return -1;
        foreach (var a in items) {
            foreach (var b in items) {
                if (a == b) return 1;
            }
        }
        return 2;
    }
    static int UserFinally(bool stop, int[] items) {
        if (stop) return -1;
        foreach (var item in items) {
            try { if (item == 0) break; }
            finally { System.GC.KeepAlive(item); }
        }
        return 2;
    }
    static int WithResource(bool stop, int[] items, System.IDisposable resource) {
        if (stop) return -1;
        foreach (var item in items) {
            using (resource) { if (item == 0) break; }
        }
        return 2;
    }
    static int FromInner(bool stop, int n, int m) {
        while (n-- > 0) {
            while (m-- > 0) {
                if (stop) return -1;
            }
        }
        return n;
    }
    static int CanReach(bool stop, int n) {
        while (n-- > 0) {
            while (n > 0) {
                if (stop) break;
                n--;
            }
            if (stop) return -1;
        }
        return 0;
    }
}
"""


def check(client, symbol, action, guard=None, *, scope="method", inverted=False, gap=None):
    # Select the first explicit exit of the given kind. This fixture is ASCII.
    start = SOURCE.index(f"static int {symbol}(")
    offset = SOURCE.index(action + " ", start)
    args = query("Loops.cs", symbol, SOURCE.count("\n", 0, start) + 1, action)
    args["action"].update(line=SOURCE.count("\n", 0, offset) + 1,
                          column=offset - SOURCE.rfind("\n", 0, offset))
    page = read_pages(client, args, size=2)
    doc, md = read_active(client.root, page["document"], args)
    match_rows(page, doc)
    proof = control(doc)
    require(proof["status"] == ("semantic_gap" if gap else "ok"), f"{symbol} {proof}")
    require(proof["sha256"] == sha256(SOURCE.encode("ascii")).hexdigest(), f"{symbol} stale source")
    require(proof["diagnostics"] == {"method_errors": 0, "other_errors": 0}, f"{symbol} binding error")
    record = dict(symbol=symbol, action=action, line=args["action"]["line"], status=proof["status"])
    if gap:
        require(doc["incomplete"] and proof.get("reason") == gap and gap in md
                and "control_dependency_id" not in proof and "branches" not in proof,
                f"{symbol} incorrect gap {proof}")
        return dict(record, reason=proof["reason"])
    require(proof.get("control_dependency_id") and proof["control_dependency_id"] in md and guard in md,
            f"{symbol} missing Markdown proof")
    require(proof["action"]["name"] == action and proof["action"]["span"][0] == offset,
            f"{symbol} wrong exit")
    require(proof["scope"]["kind"] == scope and not proof["required_before"], f"{symbol} wrong scope or guards")
    table = polarities(proof)
    require(proof["condition"]["text"] == guard and table == [inverted, not inverted],
            f"{symbol} wrong guard or polarity {proof}")
    return dict(record, scope=scope, condition=guard, branches=table,
                control_dependency_id=proof["control_dependency_id"])


def check_report(report):
    """Compare the --search replay with the pinned alpha.16 results, ignoring timing."""
    require(report["revisions"] == REVISIONS, "different source snapshots")
    with (HERE / "docs/measurements-loops36.csv").open(encoding="utf-8", newline="") as stream:
        expected = list(csv.DictReader(stream))
    actual = report["records"]
    require(len(actual) == len(expected) == 97, "incomplete rule set")
    # verify_rules32 emits the frozen cases in project and declaration order.
    for ref, row in zip(expected, actual, strict=True):
        site = (ref["project"], ref["symbol"], int(ref["exit_line"]), ref["action"])
        require(site == (row["project"], row["symbol"], row["line"], row["action"]), f"wrong exit {site}")
        reason = ref["alpha16"]
        status = "ok" if reason == "ok" else "semantic_gap"
        require(row["status"] == status and row.get("reason", "ok") == reason,
                f"changed control dependency {site}")
        search = row["search"]
        require(search["rank"] == int(ref["deep_rank"]) and search["status"] == ref["deep_status"],
                f"changed deep search result {site}")


def run(binary):
    with temporary_snapshot("cw-loops36-") as work:
        root = Path(work)
        (root / "Loops.cs").write_bytes(SOURCE.encode("ascii"))
        client = Client(binary, root)
        with closing(client.proc.stdout), closing(client):
            return [
                check(client, "CountOccurrences", "return", "value.Length == 0"),
                check(client, "Inverted", "return", "value.Length == 0", inverted=True),
                check(client, "Outer", "return", "stop", scope="iteration"),
                check(client, "Reject", "throw", "invalid"),
                check(client, "AfterLoop", "return", gap="nested_loop"),
                check(client, "BackPath", "return", gap="nested_loop"),
                check(client, "Protected", "return", gap="finally"),
                check(client, "Skip", "return", "stop"),
                check(client, "Each", "return", "stop"),
                check(client, "EachList", "return", "stop"),
                check(client, "NestedEach", "return", "stop"),
                check(client, "UserFinally", "return", gap="finally"),
                check(client, "WithResource", "return", gap="finally"),
                check(client, "FromInner", "return", "stop", scope="iteration"),
                check(client, "CanReach", "return", gap="nested_loop"),
            ]


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--output", type=Path)
    parser.add_argument("--rules-report", type=Path, help="Compare a verify_rules32.py --search report with alpha.16")
    args = parser.parse_args()
    if args.rules_report:
        check_report(json.loads(args.rules_report.read_bytes()))
        print("97 pinned exit and search results match alpha.16")
    report = run(args.binary.resolve(strict=True))
    for row in report:
        print(row["symbol"], row["status"], row.get("branches", row.get("reason")))
    if args.output:
        args.output.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
