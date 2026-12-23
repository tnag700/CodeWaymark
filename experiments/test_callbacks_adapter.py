"""Binding checks for callback sites in a real Roslyn batch, independent of graph projection."""
import json
import subprocess
import unittest

if __package__:
    from .test_adapter32 import DLL, fragment
else:
    from test_adapter32 import DLL, fragment


class Callbacks(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.proc = subprocess.Popen(["dotnet", str(DLL.resolve(strict=True))], stdin=subprocess.PIPE,
                                    stdout=subprocess.PIPE, text=True, encoding="utf-8")

    @classmethod
    def tearDownClass(cls):
        cls.proc.stdin.close()
        cls.proc.wait(timeout=10)
        cls.proc.stdout.close()
        if cls.proc.returncode:
            raise RuntimeError("Roslyn process failed")

    def index(self, body, other=""):
        self.source = "class C {\nint State;\nTask Work() => Task.CompletedTask;\n" + body + "\n}"
        files = {"Main.cs": self.source, "lib/Queue.cs": other}
        print(json.dumps(dict(files=list(files), changed=list(files), sources=files)),
              file=self.proc.stdin, flush=True)
        response = json.loads(self.proc.stdout.readline())
        self.assertEqual(response["typed_version"], 6)
        self.assertEqual(response.get("callback_version"), 1)
        facts = response["facts"]["Main.cs"]
        self.assertFalse(any("callback" in f for f in facts if f["owner"] != "<anonymous>"))
        return [f for f in facts if f["owner"] == "<anonymous>" and f["kind"] in ("call", "write")]

    def test_spawn_and_await_are_distinct(self):
        direct, inner, outer = self.index("""[Obsolete]
async Task Start() {
    /* 💬 */ _ = Task.Run(() => Work());
    _ = Task.Run(async () => { await Work(); });
    await Task.Run(delegate { State = 1; });
}""")
        for f, line, awaited, joined in [(direct, 6, False, False), (inner, 7, True, False), (outer, 8, False, True)]:
            c = f["callback"]
            self.assertEqual((c["owner"], c["declaration"], c["site"]), ("Start", 5, line))
            self.assertEqual((c["kind"], c["executor"]), ("task_run", "Task.Run"))
            self.assertEqual((c["awaited"], c["task_awaited"]), (awaited, joined))
            self.assertEqual(f["closure"], [c["line"], c["column"]])
            self.assertEqual(c["line"], line)
        self.assertEqual(fragment(self.source, direct["callback"]["span"]), "() => Work()")

    def test_original_parameter_invoked_in_other_file_with_named_arguments(self):
        body = """void Retry() => Queue.Mutate(
    change: () => { State = 1; State = 2; }, id: 1);"""
        target = """static class Queue {
    public static void Mutate(int id, Action change) {
        if (id > 0) change();
    }
}"""
        first, second = self.index(body, target)
        c = first["callback"]
        self.assertEqual(c, second["callback"])
        self.assertEqual((c["kind"], c["executor"]), ("invoked_parameter", "Queue.Mutate"))
        self.assertEqual((c["invoke_file"], c["invoke_line"]), ("lib/Queue.cs", 3))
        self.assertEqual((c["owner"], c["site"]), ("Retry", 4))
        changed, _ = self.index(body, target.replace("change();", "GC.KeepAlive(change);"))
        self.assertEqual(changed["callback"]["kind"], "unresolved")
        self.assertEqual(changed["callback"]["invoke_file"], "lib/Queue.cs")

    def test_configured_await_on_spawn_and_task_like_inner_calls(self):
        body = """async Task RunAsync() {
    await (Task.Run(async () => {
        await (Work()).ConfigureAwait(false);
        await Number().ConfigureAwait(true);
        await Value().ConfigureAwait(false);
        await GenericValue().ConfigureAwait(false);
        _ = Work().ConfigureAwait(false);
    }).ConfigureAwait(false));
}
Task<int> Number() => Task.FromResult(1);
ValueTask Value() => default;
ValueTask<int> GenericValue() => default;"""
        facts = [f for f in self.index(body) if f["name"].startswith("C.")]
        self.assertEqual([f["name"] for f in facts],
                         ["C.Work", "C.Number", "C.Value", "C.GenericValue", "C.Work"])
        self.assertEqual([f["callback"]["awaited"] for f in facts], [True] * 4 + [False])
        self.assertTrue(all(f["callback"]["task_awaited"] for f in facts))

    def test_user_defined_configure_await_does_not_transfer_an_await(self):
        facts = self.index("""async Task RunAsync() {
    await Task.Run(async () => { await GetCustom().ConfigureAwait(false); });
    await Task.Run(() => Work()).ConfigureAwait("custom");
}
Custom GetCustom() => new();""", """class Custom {
    public Task ConfigureAwait(bool flag) => Task.CompletedTask;
}
static class AwaitExtensions {
    public static Task ConfigureAwait(this Task task, string flag) => Task.CompletedTask;
}""")
        calls = {f["name"]: f["callback"] for f in facts}
        self.assertFalse(calls["C.GetCustom"]["awaited"])
        self.assertTrue(calls["Custom.ConfigureAwait"]["awaited"])
        self.assertFalse(calls["C.Work"]["task_awaited"])

    def test_returning_a_task_does_not_imply_awaiting_it(self):
        returned, = self.index("""Task RunAsync() =>
    Task.Run(
        () => Work(),
        CancellationToken.None);""")
        c = returned["callback"]
        self.assertEqual((c["kind"], c["site"], c["line"]), ("task_run", 5, 6))
        self.assertFalse(c["task_awaited"] or c["awaited"])

    def test_delegate_in_a_returned_iterator_is_deferred(self):
        write, = self.index("""void Create() => Later(() => State = 1);
IEnumerable<int> Later(Action callback) { callback(); yield return 1; }""")
        self.assertEqual(write["callback"]["kind"], "unresolved")

    def test_unknown_or_deferred_invocations_stay_unresolved(self):
        for target in ["void Mutate(Action f) { f = () => {}; f(); }",
                       "void Mutate(Action f) { ref Action alias = ref f; alias = () => {}; f(); }",
                       "void Mutate(Action f) { Replace(ref f); f(); } void Replace(ref Action a) => a = () => {};",
                       "void Mutate(Action f) { Action later = () => f(); }",
                       "void Mutate(Action f) { void Later() => f(); }",
                       "virtual protected void Mutate(Action f) => f();",
                       "void Mutate(Action f) { if (false) f(); }",
                       "void Mutate(Action f) { Action copy = f; copy(); }",
                       "void Mutate(Action f) { f(); f(); }"]:
            with self.subTest(target=target):
                write, = self.index("void Retry() => Mutate(() => State = 1);\n" + target)
                self.assertEqual(write["callback"]["kind"], "unresolved")

    def test_nested_and_stored_callbacks_never_escape(self):
        writes = [f for f in self.index("""void Create() {
    Action pending = () => State = 1;
    _ = Task.Run(() => { Action inner = () => State = 2; });
    Fake.Run(() => State = 3);
}""", "class Fake { public static void Run(Action f) {} }") if f["kind"] == "write"]
        self.assertEqual(len(writes), 3)
        self.assertTrue(all(f["callback"]["kind"] == "unresolved" for f in writes))


if __name__ == "__main__":
    unittest.main()
