"""Protocol controls for an actual Roslyn worker. No application is built or executed."""
from hashlib import sha256
import json
import os
from pathlib import Path
import subprocess
import unittest

DLL = Path(os.environ.get("CODEWAYMARK_ROSLYN", "target/roslyn/v4/Release/net10.0/CodeWaymark.Roslyn.dll"))
FILE = "Queue.cs"
PREFIX = "// 🧪\nrecord Message(Guid? Key);\nclass C {\n"
BODY = """[Obsolete]
void Load(Message[] past, Message[] pending, Queue<Message> queue) {
    var seen = past.Where(m => m.Key.HasValue).Select(m => m.Key).ToHashSet();
    foreach (var item in pending) {
        if (seen.Contains(item.Key)) continue;
        queue.Enqueue(item);
    }
}"""


def units(text):
    return len(text.encode("utf-16-le")) // 2


def fragment(text, span):
    a, b = span
    return text.encode("utf-16-le")[a * 2:b * 2].decode("utf-16-le")


class Protocol(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.proc = subprocess.Popen(["dotnet", str(DLL.resolve(strict=True))],
                                    stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True, encoding="utf-8")

    @classmethod
    def tearDownClass(cls):
        cls.proc.stdin.close()
        cls.proc.wait(timeout=10)
        cls.proc.stdout.close()
        if cls.proc.returncode:
            raise RuntimeError("Roslyn process failed")

    def send(self, data):
        print(json.dumps(data), file=self.proc.stdin, flush=True)
        return json.loads(self.proc.stdout.readline())

    def index(self, body=BODY, extra=""):
        self.source = PREFIX + body + "\n}\n"
        files = {FILE: self.source, "Other.cs": extra}
        batch = self.send(dict(files=list(files), changed=list(files), sources=files))
        self.assertEqual(batch["typed_version"], 6)
        self.assertEqual(batch.get("capabilities", {}).get("method_cfg"), 1)
        method = next(s for s in batch["symbols"][FILE] if s["kind"] == "method")
        return dict(op="method_cfg", version=1, id=18446744073709551614, generation="ab" * 16,
                    file=FILE, sha256=sha256(self.source.encode()).hexdigest(),
                    symbol_id=method["symbol_id"], span=[units(PREFIX), units(PREFIX + body)])

    def graph(self, body=BODY, extra=""):
        request = self.index(body, extra)
        graph = self.send(request)
        self.assertEqual(request, {key: graph[key] for key in request})
        self.assertEqual(graph["status"], "ok", graph.get("reason"))
        self.assertEqual(graph["diagnostics"]["method_errors"], 0)
        self.assertTrue(graph["roslyn"])
        self.assertTrue(graph["regions"])
        return graph

    @staticmethod
    def guard(graph):
        return next(b for b in graph["blocks"] if b.get("condition", {}).get("name") == "Contains")

    def test_move_next_and_both_polarities(self):
        for op, direction in [("", "WhenFalse"), ("!", "WhenTrue")]:
            with self.subTest(op=op):
                graph = self.graph(BODY.replace("if (seen", f"if ({op}seen"))
                guard = self.guard(graph)
                self.assertEqual(guard["condition_kind"], direction)
                self.assertFalse(guard["condition"]["invert"])
                self.assertEqual(fragment(self.source, guard["condition"]["span"]), "seen.Contains(item.Key)")
                header, step = next((b, o) for b in graph["blocks"] for o in b["operations"]
                                    if o.get("name") == "MoveNext" and o["implicit"])
                action = next(o for b in graph["blocks"] for o in b["operations"] if o.get("name") == "Enqueue")
                self.assertEqual(fragment(self.source, action["name_span"]), "Enqueue")
                self.assertEqual(fragment(self.source, action["span"]), "queue.Enqueue(item)")
                self.assertEqual(action["loop_span"], step["loop_span"])
                self.assertEqual(guard["fallthrough"]["to"], header["id"])
                self.assertNotEqual(guard["conditional"]["to"], header["id"])
                source = guard["condition"]["source"]
                self.assertEqual(source["status"], "ok")
                self.assertEqual(source["source"], "past")
                self.assertEqual(source["key"], "item.Key")
                self.assertEqual(source["items"], "pending")
                self.assertEqual(fragment(self.source, source["key_span"]), "item.Key")
                self.assertEqual(fragment(self.source, source["receiver_span"]), "seen")
                self.assertEqual(fragment(self.source, source["source_span"]), "past")
                self.assertEqual(source["steps"], ["Where", "Select", "ToHashSet", "Contains"])

    def test_hash_range_symbol_and_protocol_fail_closed_without_poisoning_batch(self):
        request = self.index()
        for change in (dict(sha256="0"*64), dict(span=[0, 3]), dict(symbol_id="another"), dict(version=2)):
            with self.subTest(change=change):
                reply = self.send(request | change)
                self.assertIn(reply["status"], ("stale", "semantic_gap"))
                self.assertTrue(reply["reason"])
                self.assertNotIn("blocks", reply)
        self.graph()

    def test_missing_request_identity_cannot_default_to_zero(self):
        request = self.index()
        for field in ("id", "generation", "file", "symbol_id", "span", "sha256", "version"):
            with self.subTest(field=field):
                reply = self.send({k: v for k, v in request.items() if k != field})
                self.assertEqual(reply["status"], "semantic_gap")
                self.assertNotIn("blocks", reply)
        self.assertEqual(self.send(request)["status"], "ok")

    def test_unknown_operation_replies_with_same_key_and_leaves_snapshot_untouched(self):
        request = self.index()
        unknown = request | dict(op="future_operation")
        reply = self.send(unknown)
        self.assertEqual({k: reply[k] for k in unknown}, unknown)
        self.assertEqual(reply["status"], "semantic_gap")
        self.assertEqual(reply["reason"], "unsupported_protocol")
        self.assertNotIn("blocks", reply)
        self.assertEqual(self.send(request)["status"], "ok")

    def test_malformed_line_does_not_close_or_desynchronize_worker(self):
        request = self.index()
        for line in ['{"op":"method_cfg",', '[]', '{}', '{"files":5,"changed":[]}']:
            print(line, file=self.proc.stdin, flush=True)
            raw = self.proc.stdout.readline()
            self.assertTrue(raw, f"process exited on {line}")
            self.assertEqual(json.loads(raw)["reason"], "bad_request")
            self.assertEqual(self.send(request)["status"], "ok")

    def test_implicit_enumerator_call_does_not_claim_explicit_name_position(self):
        graph = self.graph(BODY.replace("in pending)", "in pending.ToArray())"))
        calls = [o for b in graph["blocks"] for o in b["operations"] if o.get("name")]
        self.assertTrue(any(o["name"] == "MoveNext" for o in calls))
        for call in calls:
            if call["implicit"]:
                self.assertNotIn("name_span", call)
            else:
                self.assertEqual(fragment(self.source, call["name_span"]), call["name"])

    def test_method_errors_and_other_diagnostics_are_separate(self):
        self.assertEqual(self.graph()["diagnostics"]["other_errors"], 0)
        graph = self.graph(extra="class Other { Unknown o; }")
        self.assertEqual(graph["diagnostics"]["other_errors"], 1)
        failed = self.send(self.index(BODY.replace("queue.Enqueue", "queue.DoesNotExist")))
        self.assertEqual(failed["status"], "semantic_gap")
        self.assertGreater(failed["diagnostics"]["method_errors"], 0)
        self.assertNotIn("blocks", failed)

    def test_dependency_changes_even_when_method_bytes_and_symbol_are_unchanged(self):
        body = BODY.replace("queue.Enqueue(item);", "Other.Use(item);")
        request = self.index(body, "static class Other { public static void Use(Message m) {} }")
        self.assertEqual(self.send(request)["status"], "ok")
        changed = self.index(body, "static class Other { public static void Use(int m) {} }")
        self.assertEqual(request, changed)
        reply = self.send(changed)
        self.assertEqual(reply["reason"], "binding_errors")
        self.assertNotIn("blocks", reply)

    def test_repeated_symbol_id_is_ambiguous_even_with_a_valid_range(self):
        # A duplicate method's diagnostic may be attached to the *other* declaration.
        request = self.index(BODY + "\n" + BODY)
        request["span"][1] = units(PREFIX + BODY)
        reply = self.send(request)
        self.assertEqual(reply["status"], "ambiguous")
        self.assertNotIn("blocks", reply)

    def test_unrelated_or_computed_key_cannot_be_attributed_to_loop_item(self):
        for expression in ("other.Key", "Find().Key", "past[0].Key", "other /*private*/.Key"):
            body = BODY.replace("foreach", "Message other = past[0]; Message Find() => other; foreach")
            source = self.guard(self.graph(body.replace("item.Key", expression)))["condition"]["source"]
            self.assertEqual(source["status"], "semantic_gap")
            self.assertNotIn("private", json.dumps(source))

    def test_large_graph_is_rejected_before_publication(self):
        body = "void Load(bool ok) {" + "if(ok) Console.WriteLine();" * 130 + "}"
        reply = self.send(self.index(body))
        self.assertEqual(reply["status"], "limit")
        self.assertNotIn("blocks", reply)

    def test_bound_set_is_not_validated_after_escape_mutation_or_custom_comparer(self):
        for body in [
            BODY.replace(".ToHashSet()", ".ToHashSet(EqualityComparer<Guid?>.Default)"),
            BODY.replace("foreach", "var alias = seen; foreach"),
            BODY.replace("if (seen", "seen.Clear(); if (seen"),
            BODY.replace("queue.Enqueue(item);", "seen.Add(item.Key);"),
            BODY.replace("m.Key.HasValue", "!m.Key.HasValue"),
        ]:
            with self.subTest(body=body):
                source = self.guard(self.graph(body))["condition"]["source"]
                self.assertEqual(source["status"], "semantic_gap")
                self.assertTrue(source["reason"])

    def test_direct_set_parameter_and_finally(self):
        direct = """void Load(HashSet<int> past, int[] pending, Queue<int> queue) {
            foreach (var n in pending) { if (past.Contains(n)) continue; queue.Enqueue(n); }
        }"""
        graph = self.graph(direct)
        source = self.guard(graph)["condition"]["source"]
        self.assertEqual((source["status"], source["source"], source["key"]), ("ok", "past", "n"))
        self.assertEqual(source["comparer"], "provided")
        self.assertEqual(fragment(self.source, source["source_span"]), "past")
        graph = self.graph(direct.replace("if (past", "try { if (past").replace("queue.Enqueue(n);", "} finally { queue.Enqueue(n); }"))
        action = next(o for b in graph["blocks"] for o in b["operations"] if o.get("name") == "Enqueue")
        self.assertEqual(action["handler"], "finally")
        self.assertEqual(self.guard(graph)["condition"]["handler"], "finally")

    def test_two_calls_on_same_line_have_distinct_spans(self):
        graph = self.graph(BODY.replace("queue.Enqueue(item);", "queue.Enqueue(item); queue.Enqueue(item);"))
        spans = [o["span"] for b in graph["blocks"] for o in b["operations"] if o.get("name") == "Enqueue"]
        self.assertEqual(len(spans), 2)
        self.assertLess(spans[0][1], spans[1][0])

    @staticmethod
    def explicit_exits(graph):
        return [(b["fallthrough"]["kind"], o) for b in graph["blocks"] for o in b["operations"]
                if o["kind"] in ("Throw", "Return") and not o["implicit"]]

    def test_return_and_throw_appear_only_at_their_own_branch_exit(self):
        body = """int Load(int n) {
            if (n < 0) throw new InvalidOperationException("private");
            if (n == 0) return 7;
            if (n > 10) return Math.Max(0, n);
            return n > 3 ? 13 : 11;
        }"""
        graph = self.graph(body)
        self.assertNotIn("private", json.dumps(graph))
        exits = self.explicit_exits(graph)
        self.assertEqual([fragment(self.source, o["span"]) for _, o in exits],
                         ['throw new InvalidOperationException("private");', "return 7;", "return Math.Max(0, n);"])
        for kind, operation in exits:
            self.assertEqual(operation["kind"], kind)
            self.assertEqual(operation["name"], kind.lower())
            self.assertEqual(fragment(self.source, operation["name_span"]), kind.lower())

    def test_exit_preserves_loop_and_handler_and_ignores_nested_lambda(self):
        graph = self.graph("""int Load(int[] items) {
            Func<int> fn = () => { return 12; };
            foreach (var n in items) {
                try { if (n > 0) return fn(); }
                finally { Console.WriteLine(n); }
            }
            return 0;
        }""")
        exits = self.explicit_exits(graph)
        self.assertEqual(len(exits), 2)
        guarded = next(o for _, o in exits if o.get("loop_kind") == "ForEachStatement")
        self.assertEqual(fragment(self.source, guarded["span"]), "return fn();")
        self.assertEqual(guarded["handler"], "finally")
        self.assertTrue(fragment(self.source, guarded["loop_span"]).startswith("foreach"))

    def test_not_invoked_lambda_and_local_function_do_not_supply_calls(self):
        graph = self.graph("""void Load(Queue<int> queue) {
            Action unused = () => queue.Enqueue(1);
            void Local() { queue.Enqueue(2); }
            queue.Enqueue(3);
        }""")
        actions = [fragment(self.source, o["span"]) for b in graph["blocks"] for o in b["operations"]
                   if o.get("name") == "Enqueue"]
        self.assertEqual(actions, ["queue.Enqueue(3)"])

    def test_catch_before_finally_is_a_distinct_handler(self):
        graph = self.graph("""void Load(Queue<int> queue) {
            try { Console.WriteLine(0); }
            catch (Exception) { queue.Enqueue(1); }
            finally { queue.Enqueue(2); }
        }""")
        handlers = {fragment(self.source, o["span"]): o["handler"] for b in graph["blocks"]
                    for o in b["operations"] if o.get("name") == "Enqueue"}
        self.assertEqual(handlers, {"queue.Enqueue(1)": "exception", "queue.Enqueue(2)": "finally"})


if __name__ == "__main__":
    unittest.main()
