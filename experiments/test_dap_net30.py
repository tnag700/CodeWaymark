import hashlib
import json
import os
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

if __package__:
    from . import dap_net30
else:
    import dap_net30


class CaptureTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)

    def test_existing_directory_contents_are_untouched(self):
        (self.root / "North").write_bytes(b"existing")
        with self.assertRaises(FileExistsError):
            dap_net30.capture(self.root, self.root / "unused")
        self.assertEqual((self.root / "North").read_bytes(), b"existing")
        self.assertEqual(len(list(self.root.iterdir())), 1)

    @unittest.skipUnless(sys.platform == "win32", "Windows job objects")
    def test_deadline_kills_only_the_owned_child(self):
        command = [sys.executable, "-I", "-B", "-c", "import time; time.sleep(20)"]
        with self.assertRaises(TimeoutError):
            with dap_net30._owned(command, self.root, {}, 0.1) as child:
                child.wait(timeout=3)
        self.assertIsNotNone(child.returncode)

    def test_receipt_must_confirm_the_same_message_build_and_source(self):
        queue, message = "a" * 32, "b" * 32
        module = "12345678-1234-1234-1234-123456789012"
        dll, source = "c" * 64, "d" * 64
        text = f"send {queue} {message}\nreceive {queue} {message}\npass 71 {module} {dll} {source}\n"
        self.assertEqual(dap_net30._receipt(text, 71, module, dll, source), (queue, message))
        for bad in (text.replace(message, "a" * 32, 1), text.replace(queue, "f" * 32, 1),
                    text.replace("71", "72"), text.replace(module, "other"),
                    text.replace(dll, source), text.replace(source, dll), text + "unexpected"):
            with self.assertRaises(RuntimeError):
                dap_net30._receipt(bad, 71, module, dll, source)

    def test_unbound_point_must_resolve_once_at_its_requested_line(self):
        source = self.root / "Program.cs"
        initial = [{"id": i, "line": line, "verified": False}
                   for i, line in enumerate((15, 21, 29, 30), 1)]
        points = dap_net30._Points(source, initial)
        first = dict(initial[0], verified=True, source={"path": str(source)})
        for change in ({"line": 21}, {"id": 8}, {"verified": False},
                       {"source": {"path": str(self.root / "Other.cs")}}):
            with self.assertRaises(RuntimeError):
                points.confirm({**first, **change})
        points.confirm(first)
        with self.assertRaises(RuntimeError):
            points.confirm(first)

    def test_change_in_fresh_workspace_is_rejected_before_build(self):
        stage = dap_net30._stage
        debugger = self.root / "netcoredbg.exe"
        debugger.touch()
        workspace = self.root / "fixture"
        workspace.mkdir()

        def changed(root):
            staged = stage(root)
            (root / "North" / "Program.cs").write_bytes(b"// replaced")
            return staged

        with patch.object(dap_net30, "_stage", changed), self.assertRaisesRegex(RuntimeError, "changed"):
            dap_net30.capture(workspace, debugger)
        self.assertFalse(list(workspace.glob("*/runs.jsonl")))

    @unittest.skipUnless(os.environ.get("NETCOREDBG"), "set NETCOREDBG to run the .NET fixture")
    def test_interruption_at_a_real_stop_reaps_debugger_and_fixture(self):
        import _winapi

        request = dap_net30._Dap.request
        handles = []

        def interrupt(dap, command, **arguments):
            if command == "stackTrace":
                for pid in (dap.child.pid, dap.pid):
                    handle = _winapi.OpenProcess(_winapi.SYNCHRONIZE, False, pid)
                    handles.append(handle)
                    self.addCleanup(_winapi.CloseHandle, handle)
                raise KeyboardInterrupt
            return request(dap, command, **arguments)

        with patch.object(dap_net30._Dap, "request", interrupt), self.assertRaises(KeyboardInterrupt):
            dap_net30.capture(self.root, Path(os.environ["NETCOREDBG"]))
        self.assertEqual(len(handles), 2)
        for handle in handles:
            self.assertEqual(_winapi.WaitForSingleObject(handle, 3000), _winapi.WAIT_OBJECT_0)
        self.assertFalse(list(self.root.glob("*/runs.jsonl")))

    @unittest.skipUnless(os.environ.get("NETCOREDBG"), "set NETCOREDBG to run the .NET fixture")
    def test_real_runs_bind_queue_and_branch_to_the_same_build(self):
        queries = dap_net30.capture(self.root, Path(os.environ["NETCOREDBG"]))
        self.assertEqual(len(queries), 2)
        self.assertRegex(queries[0]["revision"], "^[0-9a-f]{64}$")
        self.assertEqual(queries[0]["revision"], queries[1]["revision"])
        self.assertNotEqual(queries[0]["build_id"], queries[1]["build_id"])
        sessions, messages, pids = set(), set(), set()
        for project, query in zip(("North", "South"), queries):
            self.assertEqual(set(query), {"project", "trace_file", "build_id", "revision"})
            self.assertEqual(query["project"], f"{project}/{project}.csproj")
            self.assertEqual(query["trace_file"], f"{project}/runs.jsonl")
            self.assertRegex(query["build_id"], "^[0-9a-f]{64}$")
            source = f"{project}/Program.cs"
            program = (self.root / source).read_bytes()
            project_hash = hashlib.sha256((self.root / query["project"]).read_bytes()).hexdigest()
            rows = (self.root / query["trace_file"]).read_text(encoding="utf-8").splitlines()
            for result, row in zip(("return false;", "return true;"), rows, strict=True):
                data = json.loads(row)
                self.assertEqual(set(data), {"codewaymarkObservations"})
                run = data["codewaymarkObservations"]
                self.assertEqual(set(run), {"project", "projectSha256", "revision", "buildId",
                                            "sessionId", "processId", "testPassed", "stops"})
                self.assertEqual(run["project"], query["project"])
                self.assertEqual(run["projectSha256"], project_hash)
                self.assertEqual(run["buildId"], query["build_id"])
                self.assertEqual(run["revision"], query["revision"])
                self.assertIs(run["testPassed"], True)
                self.assertGreater(run["processId"], 0)
                pids.add(run["processId"])
                sessions.add(run["sessionId"])
                send, receive, check = run["stops"]
                event = send["queueEvent"]
                self.assertEqual(set(event), {"kind", "queueId", "messageId"})
                self.assertEqual(event["kind"], "send")
                self.assertTrue(event["queueId"])
                self.assertTrue(event["messageId"])
                messages.add(event["messageId"])
                self.assertEqual(receive["queueEvent"], {**event, "kind": "receive"})
                self.assertNotIn("queueEvent", check)
                for i, stop in enumerate(run["stops"], 1):
                    fields = {"stop", "reason", "verified", "requestedLine", "resolvedLine", "stackFrames"}
                    self.assertEqual(set(stop), fields | ({"queueEvent"} if i <= 2 else set()))
                    frame, = stop["stackFrames"]
                    self.assertEqual(set(frame), {"line", "source"})
                    line = frame["line"]
                    self.assertEqual(frame["source"], {"path": source, "sha256": hashlib.sha256(program).hexdigest()})
                    self.assertEqual((stop["stop"], stop["reason"], stop["requestedLine"], stop["resolvedLine"]),
                                     (i, "breakpoint", line, line))
                    self.assertIs(stop["verified"], True)
                    self.assertIn((".Enqueue(", ".Dequeue(", result)[i - 1], program.decode().splitlines()[line - 1])
        self.assertEqual((len(sessions), len(messages), len(pids)), (4, 4, 4))
        self.assertEqual({p.name for p in (self.root / "North").iterdir()},
                         {"North.csproj", "Program.cs", "runs.jsonl"})


if __name__ == "__main__":
    unittest.main()
