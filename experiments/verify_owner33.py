"""Verify callback boundaries and identifier-independent lookup using two real stdio clients."""
import argparse
from contextlib import closing
import json
from pathlib import Path
import time

from catalog30 import Client
from snapshot30 import temporary_snapshot
from verify_search33 import ask
from verify_semantics31 import require

PROGRAM = """using System;
using System.Threading.Tasks;
class Runner {
    int Count;
    Task Process() => Task.CompletedTask;
    void Launch() { _ = Task.Run(async () => { await Process(); }); }
    async Task Join() { await Task.Run(() => Process()); }
    void Register() { Action unused = () => { this.Count = 5; _ = Process(); }; }
    void Change() => Helper.Apply(() => { this.Count = 6; });
    void Twice() { _ = Task.Run(() => Process()); _ = Task.Run(() => Process()); }
    void Deferred(Target other) { Action unused = () => { other.Count = 3; other.Ping(); _ = new Payload(); }; }
    void Applied(Target other) { Helper.Apply(() => { other.Count = 4; _ = new Payload(); }); }
}
"""
TARGET = """class Target {
    public int Count;
    public void Ping() { }
}
class Payload { }
"""
HELPER = """using System;
static class Helper {
    public static void Apply(Action run) { run(); }
}
"""

POLICY = """def PovtoritZadanie(zadanie):
    if zadanie is None: return False
    return True

def OchistitOchered(ochered):
    if not ochered: return False
    return True

def CheckCfgParam(cfg, param):
    if cfg is None or param is None: return False
    return True

def a7(crashes, limit):
    if crashes >= limit: return False
    return True

def b8(x, y):
    if x == y: return True
    return False
"""


def tool(c, name, **args):
    reply = c.send("tools/call", dict(name=name, arguments=dict(project_path=str(c.root), **args)))
    return reply["structuredContent"]


def trace(c, symbol):
    return tool(c, "trace_flow", file="Runner.cs", symbol=symbol, target_symbol="Process", max_hops=2)


def architecture(c, symbol, kind="state"):
    return tool(c, "get_architecture", level="symbol", path="Runner.cs", symbol=symbol,
                direction="outgoing", kind=kind)


def changed(c, published):
    start = time.monotonic()
    while time.monotonic() - start < 35:
        data = architecture(c, "Change")
        if published and data["rows"] and data["rows"][0]["data"].get("callback"):
            return data["rows"][0]["data"]["callback"]
        if not published and not data["rows"] and data.get("callback_gaps"):
            return None
        time.sleep(.08)
    raise RuntimeError(f"delegate rebind did not converge {str(data)[:320]}")


def dependencies(c):
    incoming = tool(c, "get_architecture", level="symbol", path="Target.cs", symbol="Ping",
                    direction="incoming", kind="call")
    deferred = architecture(c, "Deferred", "dependency")
    applied = architecture(c, "Applied", "dependency")
    require(not deferred["rows"] and deferred.get("callback_gaps"), f"deferred dependencies {str(deferred)[:620]}")
    require(not incoming["rows"] and incoming.get("callback_gaps")
            and incoming["callback_gaps"][0]["owner"].endswith("::Deferred"),
            f"missing incoming call gap {str(incoming)[:500]}")
    changes = {r["data"]["relation"] for r in applied["rows"]
               if r["data"].get("callback", {}).get("kind") == "invoked_parameter"}
    require({"writes", "instantiates"} <= changes, f"missing bound dependencies {str(applied)[:620]}")
    return sorted(changes)


def callbacks(c, reader):
    summary = {}
    for symbol in ("Launch", "Join"):
        data = trace(c, symbol)
        require(data["total"] == 1, f"missing {symbol} callback {str(data)[:240]}")
        cb = data["rows"][0]["data"]["steps"][0]["callback"]
        require(cb["kind"] == "task_run" and cb["task_awaited"] == (symbol == "Join")
                and cb["awaited"] == (symbol == "Launch"), f"confused awaits: {cb}")
        summary[symbol] = cb
    for data in (trace(c, "Register"), architecture(c, "Register")):
        require(not data["rows"] and data["incomplete"] and data["semantic_coverage"] == "partial"
                and data["callback_gaps"][0]["kind"] == "unlinked_lambda"
                and data["callback_gaps"][0].get("id"), f"unused callback {data}")
    sites = architecture(c, "Twice", "call")["rows"]
    ids = {row["data"]["callback"]["id"] for row in sites if row["data"]["to"].endswith("Process")}
    require(len(ids) == 2, "same-line callbacks collapsed")
    summary["same_line_ids"] = sorted(ids)
    state = changed(c, True)
    summary["dependencies"] = dependencies(reader)
    require(state["invoke_file"] == "Helper.cs" and state["invoke_line"] == 3, "missing executor")
    helper = c.root / "Helper.cs"
    helper.write_text(HELPER.replace("run();", "/* unused */"), encoding="utf-8")
    changed(c, False)
    changed(reader, False)
    require(not architecture(reader, "Applied", "dependency")["rows"], "reader retained stale dependencies")
    helper.write_text(HELPER, encoding="utf-8")
    require(changed(c, True) == state, "undo failed")
    require(changed(reader, True) == state and dependencies(reader) == summary["dependencies"], "reader undo failed")
    summary["restored"] = state
    return summary


def words(c):
    summary = {}
    for text, target in [
        ("retried jobs", "PovtoritZadanie"), ("повторить задание", "PovtoritZadanie"),
        ("clear queue", "OchistitOchered"), ("очистить очередь", "OchistitOchered"),
        ("configuration parameters", "CheckCfgParam"), ("crashes limit", "a7"),
        ("падения и предел", "a7"),
        ("b8() retried jobs", "b8"), ("b8() crashes limit", "b8"),
    ]:
        answer, _ = ask(c, text, "bilingual")
        require(answer["status"] == "supported" and answer["candidates"][0]["from"] == target,
                f"wrong search for {text} {str(answer)[:260]}")
        summary[text] = target
    for text in ("recover invoices", "восстановить счета", "x9() retried jobs"):
        answer, _ = ask(c, text, "bilingual")
        require(answer["status"] == "insufficient_evidence", "guessed opaque method meaning")
    return summary


def run(binary, section):
    with temporary_snapshot("gw-owner-") as work:
        root = Path(work)
        for file, body in {"Runner.cs": PROGRAM, "Helper.cs": HELPER, "Target.cs": TARGET, "policy.py": POLICY}.items():
            (root / file).write_text(body, encoding="utf-8")
        with closing(Client(binary, root)) as writer, closing(Client(binary, root)) as reader:
            writer.ask("initial index")
            result = {}
            if section != "words":
                result["callbacks"] = callbacks(writer, reader)
                require(trace(reader, "Launch")["rows"][0]["data"]["steps"][0]["callback"]
                        == result["callbacks"]["Launch"], "reader differs from owner")
            if section != "callbacks":
                result["words"] = words(reader)
            return result


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--section", choices=("words", "callbacks"))
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    result = run(args.binary.resolve(strict=True), args.section)
    args.output.write_text(json.dumps(result, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    print("verified", list(result))
