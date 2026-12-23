import hashlib
import json
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest.mock import Mock, patch

if __package__:
    from . import dap30
else:
    import dap30


class CaptureTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)

    def test_isolated_runs_export_only_confirmed_branch_coordinates(self):
        result = dap30.capture(self.root)
        self.assertTrue((self.root / "runs.jsonl").is_file())
        fixture = b"def check(n):\n    if n <= 0:\n        return False\n    return True\n"
        revision = hashlib.sha256(fixture).hexdigest()
        self.assertEqual((self.root / "rules.py").read_bytes(), fixture)
        self.assertRegex(result["build_id"], r"^[0-9a-f]{64}$")
        self.assertNotEqual(result["build_id"], revision)
        self.assertEqual(result, {"trace_file": "runs.jsonl", "revision": revision,
                                  "build_id": result["build_id"]})
        rows = (self.root / "runs.jsonl").read_text(encoding="utf-8").splitlines()
        sessions, processes = set(), set()
        for line, row in zip((3, 4), rows, strict=True):
            entry = json.loads(row)
            run = entry["codewaymarkObservations"]
            self.assertRegex(run["sessionId"], r"^[0-9a-f]{32}$")
            self.assertGreater(run["processId"], 0)
            sessions.add(run["sessionId"])
            processes.add(run["processId"])
            self.assertEqual(entry, {"codewaymarkObservations": {
                "revision": revision, "buildId": result["build_id"], "testPassed": True,
                "sessionId": run["sessionId"], "processId": run["processId"],
                "stops": [{"stop": 1, "reason": "breakpoint", "verified": True,
                           "requestedLine": line, "resolvedLine": line,
                           "stackFrames": [{"line": line, "source": {
                               "path": "rules.py", "sha256": revision}}]}]}})
        self.assertEqual((len(sessions), len(processes)), (2, 2))
        self.assertEqual({p.name for p in self.root.iterdir()}, {"rules.py", "runs.jsonl"})

    def test_existing_directory_contents_are_untouched(self):
        path = self.root / "rules.py"
        path.write_bytes(b"existing")
        with self.assertRaises(FileExistsError):
            dap30.capture(self.root)
        self.assertEqual(path.read_bytes(), b"existing")
        self.assertFalse((self.root / "runs.jsonl").exists())

    def test_child_rejects_different_source_before_debugging(self):
        run = dap30._run

        def changed(source, *args):
            source.write_bytes(b"raise RuntimeError('wrong source')\n")
            return run(source, *args)

        try:
            with patch.object(dap30, "_run", changed), self.assertRaisesRegex(RuntimeError, "build"):
                dap30.capture(self.root)
        except TimeoutError:
            self.fail("Build rejection must not leave the parent waiting for a debugger")
        self.assertFalse((self.root / "runs.jsonl").exists())

    def test_timeout_and_interrupted_stop_reap_the_owned_process(self):
        start = subprocess.Popen
        request = dap30._Dap.request
        children = []

        def interrupt_stack(dap, command, **args):
            if command == "stackTrace":
                raise KeyboardInterrupt
            return request(dap, command, **args)

        def record(*args, **kwargs):
            children.append(start(*args, **kwargs))
            return children[-1]

        for error, failure in [
                (TimeoutError, patch.object(dap30, "TIMEOUT", 0)),
                (KeyboardInterrupt, patch.object(dap30._Dap, "request", interrupt_stack))]:
            root = self.root / error.__name__
            root.mkdir()
            with patch.object(subprocess, "Popen", record), failure, self.assertRaises(error):
                dap30.capture(root)
            self.assertIsNotNone(children[-1].returncode)
            self.assertFalse((root / "runs.jsonl").exists())

    def test_only_concrete_local_top_frame_can_confirm_a_stop(self):
        source = self.root / "rules.py"
        local = {"path": str(source)}
        for change in ({"synthetic": True}, {"presentationHint": "label"},
                       {"source": {**local, "sourceReference": 7}},
                       {"source": {"path": str(self.root / "other.py")}}, {"line": 4}):
            with self.subTest(change=change):
                dap = Mock()
                dap.wait.side_effect = [{}, {}, {"reason": "breakpoint", "threadId": 1}]
                dap.request.side_effect = [
                    {"clientAccessToken": "token"},
                    {"pydevd": {"processId": 5}, "supportsConfigurationDoneRequest": True},
                    {"breakpoints": [{"verified": True, "line": line, "source": local}
                                     for line in (3, 4)]},
                    {}, {"stackFrames": [{"line": 3, "source": local, **change}]}, {}]
                with self.assertRaisesRegex(RuntimeError, "frame"):
                    dap30._observe(dap, source, 5, "token", 3)

    def test_duplicate_stop_or_changed_breakpoint_invalidates_evidence(self):
        stop = {"type": "event", "event": "stopped", "body": {"reason": "breakpoint", "threadId": 1}}
        moved = {"type": "event", "event": "breakpoint", "body": {
            "reason": "changed", "breakpoint": {"id": 0, "verified": True, "line": 2}}}
        for event in (stop, moved):
            dap = dap30._Dap(None, 0)
            dap.requests[1] = "continue"
            resumed = {"type": "response", "request_seq": 1, "command": "continue", "success": True}
            with patch.object(dap, "read", side_effect=[stop, event, resumed]):
                dap.wait("stopped")
                with self.assertRaises(RuntimeError):
                    dap.wait("continue")


if __name__ == "__main__":
    unittest.main()
