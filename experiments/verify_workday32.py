"""Stateful checks for an editor working against a live MCP server."""
import argparse
from contextlib import closing
from hashlib import sha256
import json
from pathlib import Path
import tempfile
import time

from catalog30 import Client
from verify_control32 import CS, control, explain, polarities, query
from verify_semantics31 import match_rows, read_active, read_pages, require
from verify_workday31 import call

CALLS = """class C {
    public string Id(string x){if(x == null) return null;return x;}
    public bool Id(bool x){if(x) return false;return true;}
    public string Run(C first,C second,string a,string b,bool flag){
        var alias = first; var left = alias.Id(a); var right = second.Id(b); var ok = first.Id(flag);
        return right;
    }
    public string Recur(string x){return Recur(x);}
}
"""
TWICE = """class Writer {
    void Write(int item) {}
    void Run(bool skip) {
        /* 🧪 */ if (skip) Write(1); else Write(2);
        Write(3);
    }
    int Save(int value) => value;
    int Choose(bool ok) {return ok ? Save(4) : 0;}
    void Both(bool a, bool b) {if (a) { if (b) Write(5); }}
    void Foo() {}
    void Unicode() {
var s = "яяяяяя"; Foo();Foo();
    }
}
"""


def contexts(client):
    def trace(symbol):
        return call(client, "get_context", file="Calls.cs", symbol=symbol, structured=True, slice=True,
                    wait_for_index=True, budget_tokens=25000, page_size=100)
    rows = trace("Run")["rows"]
    calls = [r["data"]["calls"][0] for r in rows if r["kind"] == "slice_path" and r["data"]["kind"] == "call"]
    by_result = {c["result"]: c for c in calls}
    require(len(calls) == len(by_result) == len({c["context_id"] for c in calls}) == 3, "mixed contexts")
    require(by_result["left"]["symbol_id"] == by_result["right"]["symbol_id"] != by_result["ok"]["symbol_id"],
            "overload not separated")
    values = {}
    for result, receiver, value in [("left", "first", "a"), ("right", "second", "b"), ("ok", "first", "flag")]:
        site = by_result[result]
        require(site["receiver"] == receiver and site["arguments"]["x"] == value, "wrong call argument")
        returns = [r["data"] for r in rows if r["kind"] == "slice_path" and
                   r["data"]["kind"] == "return" and r["data"]["target"] == result]
        require(returns and all(r["calls"][0] == site for r in returns), "return crossed sites")
        values[result] = dict(receiver=receiver, argument=value, span=site["span"])
    args = dict(file="Calls.cs", symbol="Id", line=2, max_hops=1, include_outcomes=True, behavior_version=2)
    page = read_pages(client, args, size=1)
    doc, _ = read_active(client.root, page["document"], args)
    match_rows(page, doc)
    linked = {r["data"]["call_id"] for r in doc["rows"] if r["kind"] == "rule_call"}
    require(linked == {by_result[n]["call_id"] for n in ("left", "right")}, "wrong overload in document")
    recursion = trace("Recur")
    require(recursion["incomplete"] and any("repeated active call context" in r["label"]
                                              for r in recursion["rows"] if r["kind"] == "slice_gap"),
            f"missing recursion gap {str(recursion)[:600]}")
    return dict(calls=values, rule_calls=len(linked), recursion="gap")


def positions(client):
    source = TWICE.splitlines()[3]
    coords = [len(source[:source.index(f"Write({i})")].encode("utf-16-le")) // 2 + 1 for i in [1, 2]]
    args = query("Writer.cs", "Run", 3, "Write")
    args["action"]["line"] = 4
    path, ambiguous = explain(client, args, "ambiguous")
    paths = {path}
    proofs = []
    for column in coords:
        args["action"]["column"] = column
        path, data = explain(client, args)
        paths.add(path)
        proofs.append(data)
    require(polarities(proofs[0]) == [False, True] and polarities(proofs[1]) == [True, False]
            and proofs[0]["control_dependency_id"] != proofs[1]["control_dependency_id"]
            and len(paths) == 3, "same line calls mixed")
    args["action"] = dict(name="Write", line=5)
    _, merged = explain(client, args, "independent")
    _, arm = explain(client, query("Writer.cs", "Choose", 8, "Save"))
    require(polarities(arm) == [False, True] and arm["condition"]["text"] == "ok", "ternary arm")
    _, nested = explain(client, query("Writer.cs", "Both", 9, "Write"))
    require(nested["required_before"][0]["text"] == "a" and nested["required_before"][0]["value"]
            and nested["condition"]["text"] == "b", "missing outer guard")
    # The first Foo starts at byte column 25, the second at UTF-16 column 25.
    unicode_call = query("Writer.cs", "Unicode", 11, "Foo")
    unicode_call["action"].update(line=12, column=25)
    _, exact = explain(client, unicode_call, "independent")
    offset = len(TWICE[:TWICE.rindex("Foo();")].encode("utf-16-le")) // 2
    require(exact["action"]["span"][0] == offset, "byte column selected the first call")
    return dict(ambiguous=ambiguous["reason"], columns=coords, branches=[polarities(d) for d in proofs],
                merged=merged["reason"], ternary=polarities(arm), prerequisite=nested["required_before"],
                cyrillic_utf16_column=25, selected_call=2)


def dependency(client):
    args = query("Delivery.cs", "Restore", 3, "Enqueue")
    hash_now = sha256((client.root / args["file"]).read_bytes()).hexdigest()
    args["action"]["sha256"] = hash_now
    path, original = explain(client, args, size=2)
    first = call(client, "build_flow", page_size=1, **args)
    require(first["next_cursor"], "missing cursor")
    args["action"]["sha256"] = "0"*64
    try:
        call(client, "build_flow", **args)
    except RuntimeError as err:
        require("stale action sha256" in str(err), "wrong stale refusal")
    else:
        raise ValueError("wrong digest accepted")
    args["action"]["sha256"] = hash_now

    def change(text, status, old):
        start = time.monotonic()
        (client.root / "Config.cs").write_bytes(text.encode())
        while time.monotonic() - start < 25:
            try:
                doc, _ = read_active(client.root, path, args)
                data = control(doc)
                if data["status"] == status and data["inputs_sha256"] != old["inputs_sha256"]:
                    require(data["sha256"] == hash_now, "source changed with dependency")
                    return data
            except (OSError, KeyError, ValueError):
                pass
            time.sleep(0.05)
        raise ValueError("dependency change did not invalidate method graph")
    bad = change("public static class Config {}", "semantic_gap", original)
    require(bad["reason"] == "binding_errors" and "control_dependency_id" not in bad, "invalid binding accepted")
    try:
        call(client, "build_flow", cursor=first["next_cursor"], page_size=1, **args)
    except RuntimeError as err:
        require("cursor" in str(err), "wrong cursor refusal")
    else:
        raise ValueError("old page accepted")
    restored = change(CONFIG, "ok", bad)
    require(restored == original and explain(client, args) == (path, original), "failed to restore")
    return dict(old_digest="rejected", old_cursor="rejected", dependency=bad["reason"], undo="same proof")


CONFIG = "public static class Config { public static bool Enabled => true; }"


def collection_cases(client):
    checks = {}
    for symbol in ("Safe", "Comparator", "Mutation", "AmbiguousAlias"):
        args = query("History.cs", symbol, None, "Enqueue")
        _, data = explain(client, args)
        require(polarities(data) == [True, False], "lost structural fact")
        source = data["source"]
        if symbol == "Safe":
            require(source["comparer"] == "default" and source["filter"] == "m.Key.HasValue"
                    and source["projection"] == "m.Key" and source["key"] == "item.Key", str(source))
        else:
            require(source["status"] == "semantic_gap", f"unsound source for {symbol}")
        checks[symbol] = source.get("reason", source["status"])
    return checks


def history():
    methods = []
    for name, comparer, edit in [
        ("Safe", "", ""),
        ("Comparator", "EqualityComparer<int?>.Default", ""),
        ("Mutation", "", "seen.Clear();"),
        ("AmbiguousAlias", "", "var alias = seen; alias.Add(null);"),
    ]:
        methods.append(f"""
    public void {name}(Message[] past, Message[] pending, Queue<Message> queue) {{
        var seen = past.Where(m => m.Key.HasValue).Select(m => m.Key).ToHashSet({comparer});
        {edit}
        foreach (var item in pending) {{
            if (seen.Contains(item.Key)) continue;
            queue.Enqueue(item);
        }}
    }}
""")
    return "record Message(int? Key, string Text);\nclass History {" + "".join(methods) + "}\n"


def second_process(binary, owner):
    args = query("Delivery.cs", "Restore", 3, "Enqueue")
    path, before = explain(owner, args)
    with closing(Client(binary, owner.root)) as observer:
        page = call(observer, "build_flow", **args)
        row = control(page)
        require(row["reason"] == "owner_unavailable" and "control_dependency_id" not in row,
                "second server must not own the writer")
        active, _ = read_active(owner.root, path, args)
        require(control(active) == before and not page.get("document"), "observer replaced the owner's proof")
    return "owner_unavailable, published document unchanged"


def run(binary):
    with tempfile.TemporaryDirectory(prefix="gw32-day-") as work:
        root = Path(work)
        for file, text in {"Calls.cs": CALLS, "Writer.cs": TWICE, "Config.cs": CONFIG, "History.cs": history(),
                           "Delivery.cs": CS.replace("var queue =", "if (!Config.Enabled) return null; var queue =")}.items():
            (root / file).write_bytes(text.encode())
        with closing(Client(binary, root)) as client:
            return dict(second_process=second_process(binary, client), positions=positions(client),
                        contexts=contexts(client), dependency=dependency(client),
                        collection=collection_cases(client))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--output", type=Path)
    args = parser.parse_args()
    output = json.dumps(run(args.binary.resolve(strict=True)), ensure_ascii=False, indent=2)
    print(output)
    if args.output:
        args.output.write_text(output + "\n", encoding="utf-8")
