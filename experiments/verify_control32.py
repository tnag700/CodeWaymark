"""End-to-end action explanations via a fresh stdio server on disposable snapshots."""
import argparse
from contextlib import closing
from hashlib import sha256
from itertools import combinations, product
import json
from pathlib import Path
import tempfile
import time

from catalog30 import Client
from snapshot30 import export_snapshot
from verify_semantics31 import match_rows, read_active, read_pages, require

CS = """using System.Collections.Generic;
public static class Delivery {
    public static Queue<int> Restore(HashSet<int> history, int[] items) {
        var queue = new Queue<int>();
        foreach (var item in items) {
            if (history.Contains(item)) continue;
            queue.Enqueue(item);
        }
        return queue;
    }
}
"""
PY = """def restore(history, items):
    queue = []
    for item in items:
        if item in history: continue
        queue.append(item)
    return queue
"""


def query(file, symbol, line, name, **options):
    return dict(file=file, symbol=symbol, line=line, max_hops=1, behavior_version=2,
                include_outcomes=True, action=dict(name=name, **options))


def control(doc):
    rows = [r for r in doc["rows"] if r["kind"] == "control_dependency"]
    require(len(rows) == 1, f"expected one explanation, got {len(rows)}")
    return rows[0]["data"]


def explain(client, args, expected="ok", size=100):
    page = read_pages(client, args, size=size)
    doc, md = read_active(client.root, page["document"], args)
    match_rows(page, doc)
    data = control(doc)
    require(data["status"] == expected, str(data)[:1600])
    require(data["sha256"] == sha256((client.root / args["file"]).read_bytes()).hexdigest(), "stale")
    require("Причина действия" in md, "missing Markdown")
    if expected == "ok":
        require(data.get("control_dependency_id") and data["condition"]["text"] in md, "lost proof")
    else:
        require("control_dependency_id" not in data, "false proof")
    return page["document"], data


QS_OLD = "fceb8ee397c0bf8beb7d45823539c52296b85a4f"
QS_NOW = "60ff791157f847af8e8b0443432c680f171b4797"
SUPERVISOR = "Runtime/AgentSupervisor.cs"
PREDICATE = b"delivered.Contains(message.DeliveryId)"


def polarities(data):
    branches = data["branches"]
    require(len(branches) == 2 and all(type(b["value"]) is bool and type(b["current_iteration"]) is bool
                                       for b in branches), "ambiguous polarity")
    table = {b["value"]: b["current_iteration"] for b in branches}
    require(len(table) == 2 and table[True] != table[False], "branches indistinguishable")
    return [table[False], table[True]]


def published(root, args, path, body, previous):
    start = time.monotonic()
    (root / args["file"]).write_bytes(body)
    last = None
    while time.monotonic() - start < 60:
        try:
            doc, md = read_active(root, path, args)
            data = control(doc)
            last = (data.get("status"), data.get("reason"))
            if data["sha256"] == sha256(body).hexdigest() and data != previous:
                require("Причина действия" in md, "missing Markdown after save")
                return data, round((time.monotonic() - start) * 1000, 1)
        except (OSError, KeyError, ValueError):
            pass
        time.sleep(0.05)
    raise RuntimeError(f"no background publication after save {last}")


def verify_policy(data, inverted):
    require(data["scope"]["kind"] == "iteration", "wrong scope")
    require(data["condition"]["text"] == PREDICATE.decode(), "wrong predicate")
    require(polarities(data) == [not inverted, inverted], "wrong current iteration")
    require(data["diagnostics"]["method_errors"] == 0, "binding failure")
    require(data["partial_compilation"] and data["diagnostics"]["other_errors"] > 0, "partial compilation masked")
    source = data["source"]
    require(source["status"] == "ok" and source["key"] == "message.DeliveryId"
            and source["receiver"] == "delivered" and source["source"] == "conversation"
            and source["comparer"] == "default" and source["items"] == "pending"
            and source["steps"] == ["Where", "Select", "ToHashSet", "Contains"], str(source))
    return dict(sha256=data["sha256"], control_dependency_id=data["control_dependency_id"],
                condition=data["condition"], branches=data["branches"], source=source,
                diagnostics=data["diagnostics"], roslyn=data["roslyn"], scope=data["scope"])


def supervisor(binary, qs, revision):
    with tempfile.TemporaryDirectory(prefix="gw32-qs-") as work:
        snapshot = Path(work) / "snapshot"
        export_snapshot(qs, revision, snapshot)
        root = snapshot / "src/Shoggoth.Core"
        original = (root / SUPERVISOR).read_bytes()
        line = next(i for i, s in enumerate(original.splitlines(), 1) if b"public int RestoreSessions()" in s)
        require(original.count(PREDICATE) == 1, "mutation no longer unique")
        args = query(SUPERVISOR, "RestoreSessions", line, "Enqueue")
        result = dict(revision=revision, declaration=line)
        with closing(Client(binary, root)) as client:
            path, data = explain(client, args)
            result["original"] = verify_policy(data, False)
            mutant = original.replace(PREDICATE, b"!" + PREDICATE)
            inverted, ms = published(root, args, path, mutant, data)
            result["inverted"] = verify_policy(inverted, True)
            require(inverted["control_dependency_id"] != data["control_dependency_id"], "unchanged evidence")
            require(explain(client, args) == (path, inverted), "foreground and background disagree")
            restored, undo_ms = published(root, args, path, original, inverted)
            require(restored == data, "undo failed")
            result["save_ms"] = [ms, undo_ms]
            if revision == QS_OLD:
                validate = query("Board/TaskDependencies.cs", "Validate", 10, "TryGetValue")
                _, board = explain(client, validate)
                require(board["condition"]["text"] == "visited.Add(id)" and polarities(board) == [False, True],
                        str(board))
                result["validate"] = {k: board[k] for k in ("condition", "branches", "source", "diagnostics")}
        with closing(Client(binary, root)) as client:
            require(explain(client, args) == (path, data), "reopened action changed")
            result["restart"] = "same evidence"
        return result


def pair_sources():
    yield "Normal", CS, PY
    yield "Inverted", CS.replace("if (history", "if (!history"), PY.replace("item in history", "item not in history")
    yield "Finally", CS.replace("if (history.Contains(item)) continue;\n            queue.Enqueue(item);",
                                "try { if (history.Contains(item)) continue; } finally { queue.Enqueue(item); }"), \
        PY.replace("if item in history: continue\n        queue.append(item)",
                   "try:\n            if item in history: continue\n        finally:\n            queue.append(item)")


# The only code executed here is defined in this test. Never execute a target repository.
CASES = [
    ("Normal", [1], [1, 2], [2]),
    ("Inverted", [1], [1, 2], [1]),
    ("Normal", [], [2, 2], [2, 2]),
    ("Normal", [1], [], []),
    ("Finally", [1], [1, 2], [1, 2]),
    ("Disabled", [1], [1, 2], [2]),
    ("Normal", [-1, 0], [-1, 1, 0, 1], [1, 1]),
    ("Inverted", [-1, 0], [-1, 1, 0, 1], [-1, 0]),
]

DELIVERIES = """using System.Collections.Generic;
using System.Linq;
public record Message(string Text, int? DeliveryId);
public static class Replay {
    public static Queue<Message> Restore(Message[] past, Message[] pending) {
        var delivered = past.Where(m => m.DeliveryId.HasValue).Select(m => m.DeliveryId).ToHashSet();
        var queue = new Queue<Message>();
        foreach (var message in pending) {
            if (delivered.Contains(message.DeliveryId)) continue;
            queue.Enqueue(message);
        }
        return queue;
    }
}
"""

DELIVERY_INPUT = """
var past = new Message[] { new("same", 1), new("missing", null) };
var pending = new Message[] { new("changed", 1), new("same", 2), new("same", 2), new("missing", null) };
System.Console.WriteLine(System.Text.Json.JsonSerializer.Serialize(Replay.Restore(past, pending)));
foreach (var line in System.IO.File.ReadLines("grid.jsonl")) {
    var pair = System.Text.Json.JsonSerializer.Deserialize<int[][]>(line);
    System.Console.WriteLine(System.Text.Json.JsonSerializer.Serialize(new[] {
        Normal.Restore(new(pair[0]), pair[1]), Inverted.Restore(new(pair[0]), pair[1])
    }));
}
"""


def grid():
    keys = (-1, 0, 1)
    for size in range(4):
        for history in combinations(keys, size):
            for length in range(4):
                for items in product(keys, repeat=length):
                    yield history, items


def check_grid(sharp, python, tables):
    require(len(sharp) == len(python) == 320, "lost execution")
    for (history, items), cs, py in zip(grid(), sharp, python, strict=True):
        # List equality and individual comparisons, independent of set construction.
        keep = [x for x in items if all(x != seen for seen in history)]
        inverse = [x for x in items if any(x == seen for seen in history)]
        require(cs == py == [keep, inverse], f"runtime divergence {history} {items}")
        for table in tables.values():
            predicted = [[x for x in items if table[variant][x in history]]
                         for variant in ("Normal", "Inverted")]
            require(predicted == cs, f"prediction divergence {history} {items}")
    return dict(histories=8, queues_per_history=40, polarities=2, executions_per_language=640,
                mismatches=0)


def execute_pairs(root):
    import subprocess
    import sys
    program = []
    for name, cs, py in pair_sources():
        (root / f"{name}.cs").write_bytes(cs.replace("class Delivery", f"class {name}").encode())
        (root / f"{name}.py").write_bytes(py.encode())
    python = []
    for variant, history, items, _ in CASES:
        name = "Normal" if variant == "Disabled" else variant
        values = ",".join(map(str, history))
        numbers = ",".join(map(str, items))
        program.append("System.Console.WriteLine(System.Text.Json.JsonSerializer.Serialize("
                       f"{name}.Restore(new(){{{values}}},new int[]{{{numbers}}})));")
        python.append(f"from {name} import restore\nprint(restore(set({history}), {items}))")
    (root / "Replay.cs").write_bytes(DELIVERIES.encode())
    program.append(DELIVERY_INPUT)
    (root / "grid.jsonl").write_text("".join(json.dumps(case) + "\n" for case in grid()), encoding="utf-8")
    python.append("""import json, Normal, Inverted
with open("grid.jsonl", encoding="utf-8") as f:
    for line in f:
        history, items = json.loads(line)
        print(json.dumps([fn.restore(set(history), items) for fn in (Normal, Inverted)]))
""")
    (root / "Example.csproj").write_text(
        '<Project Sdk="Microsoft.NET.Sdk"><PropertyGroup><TargetFramework>net10.0</TargetFramework>'
        '<OutputType>Exe</OutputType></PropertyGroup></Project>', encoding="utf-8")
    (root / "Program.cs").write_text("\n".join(program), encoding="utf-8")
    (root / "feed").mkdir()
    subprocess.run(["dotnet", "build", "Example.csproj", "--disable-build-servers", "--source", "feed",
                    "-p:NuGetAudit=false", "-c", "Release", "-v:q"], cwd=root, check=True, timeout=90)
    def run(command):
        return [json.loads(line) for line in subprocess.check_output(command, cwd=root, timeout=25).splitlines()]
    sharp = run(["dotnet", "bin/Release/net10.0/Example.dll"])
    messages = sharp.pop(len(CASES))
    require(messages == [dict(Text="same", DeliveryId=2), dict(Text="same", DeliveryId=2),
                         dict(Text="missing", DeliveryId=None)], "ID or payload semantics changed")
    interpreted = run([sys.executable, "-B", "-S", "-c", "\n".join(python)])
    require(sharp[:len(CASES)] == interpreted[:len(CASES)] == [case[-1] for case in CASES],
            "execution differs from expected queue")
    return sharp, interpreted, messages


def pairs(binary):
    with tempfile.TemporaryDirectory(prefix="gw32-pairs-") as work:
        root = Path(work)
        cs, py, messages = execute_pairs(root)
        result = []
        with closing(Client(binary, root)) as client:
            tools = {t["name"]: t["inputSchema"] for t in client.send("tools/list", {})["tools"]}
            require("action" in tools["build_flow"]["properties"], "outdated MCP schema")
            _, replay = explain(client, query("Replay.cs", "Restore", 5, "Enqueue"))
            source = replay["source"]
            require(source["key"] == "message.DeliveryId" and source["filter"] == "m.DeliveryId.HasValue"
                    and source["projection"] == "m.DeliveryId" and source["source"] == "past", str(source))
            seen = {key for key in [1, None] if key is not None}
            predicted = [key for key in [1, 2, 2, None] if polarities(replay)[key in seen]]
            require(predicted == [m["DeliveryId"] for m in messages], "membership evidence contradicted execution")
            for i, (variant, history, items, expected) in enumerate(CASES):
                disabled = variant == "Disabled"
                name = "Normal" if disabled else variant
                gap = disabled or name == "Finally"
                status = "semantic_gap" if gap else "ok"
                row = dict(variant=variant, history=history, items=items, executed_cs=cs[i], executed_py=py[i])
                for ext, symbol, line, action in [("cs", "Restore", 3, "Enqueue"), ("py", "restore", 1, "append")]:
                    args = query(f"{name}.{ext}", symbol, line, action, enabled=not disabled)
                    _, data = explain(client, args, expected=status, size=2)
                    if gap:
                        require(data["reason"] == ("capability_disabled" if disabled else "finally"), str(data))
                        row[ext] = dict(status=status, reason=data["reason"])
                        continue
                    table = polarities(data)
                    require(data["source"]["status"] == "ok" and data["source"]["key"] == "item"
                            and data["source"]["source"] == "history", str(data))
                    prediction = [v for v in items if table[v in history]]
                    require(table == [name == "Normal", name == "Inverted"] and prediction == expected,
                            f"unexpected static prediction {table} for {name}")
                    row[ext] = dict(status=status, membership_to_write=table, predicted=prediction)
                result.append(row)
        tables = {lang: {r["variant"]: r[lang]["membership_to_write"] for r in result
                        if r["variant"] in ("Normal", "Inverted")} for lang in ("cs", "py")}
        return dict(inputs=result, delivery_ids=dict(predicted=predicted, executed=messages, source=source),
                    grid=check_grid(cs[len(CASES):], py[len(CASES):], tables))


def main(binary, qs):
    result = dict(pairs=pairs(binary), projects=[])
    for revision in (QS_OLD, QS_NOW):
        result["projects"].append(supervisor(binary, qs, revision))
        record = result["projects"][-1]
        print(revision, record["original"]["diagnostics"], record["save_ms"], flush=True)
    return result


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("qs", type=Path)
    parser.add_argument("--output", type=Path)
    options = parser.parse_args()
    report = main(options.binary.resolve(strict=True), options.qs.resolve(strict=True))
    if options.output:
        options.output.write_text(json.dumps(report, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
