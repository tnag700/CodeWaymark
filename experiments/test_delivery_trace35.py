"""Replay only local source and OTLP through the actual stdio server."""
from contextlib import closing
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

if __package__:
    from .delivery_trace35 import Client, replay, span
else:
    from delivery_trace35 import Client, replay, span


SOURCE = Path(__file__)
BINARY = Path(os.environ.get("CODEWAYMARK_MCP", SOURCE.resolve().parents[1] / "bin" /
                             ("codewaymark-mcp.exe" if os.name == "nt" else "codewaymark-mcp")))
SOURCES = {SOURCE.name: SOURCE.read_bytes()}
live = unittest.skipUnless(BINARY.is_file(), "Build the MCP or set CODEWAYMARK_MCP")


class DeliveryTrace(unittest.TestCase):
    def test_explicit_delivery_link_and_call_site(self):
        line = sys._getframe().f_lineno + 1
        send = span()
        receive = span(send["traceId"], send["spanId"])
        self.assertRegex(send["traceId"], r"^[a-f0-9]{32}$")
        self.assertRegex(send["spanId"], r"^[a-f0-9]{16}$")
        self.assertEqual(receive["traceId"], send["traceId"])
        self.assertNotEqual(receive["spanId"], send["spanId"])
        self.assertEqual(receive["links"], [dict(traceId=send["traceId"], spanId=send["spanId"])])
        self.assertNotIn("parentSpanId", receive)
        override = span(send["traceId"], send["spanId"], line=line)
        for item, number in ((send, line), (receive, line + 1), (override, line)):
            attrs = {a["key"]: a["value"] for a in item["attributes"]}
            self.assertEqual(attrs["code.file.path"], dict(stringValue=SOURCE.name))
            self.assertEqual(int(attrs["code.line.number"]["intValue"]), number)

    @live
    def test_live_pages_and_revision_control(self):
        events = []
        for _ in range(40):
            send = span()
            events.extend([send, span(send["traceId"], send["spanId"])])
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "copy"
            summary = replay(BINARY, events, SOURCES, project=root)
            hashes = {SOURCE.name: hashlib.sha256(SOURCES[SOURCE.name]).hexdigest()}
            revision = hashlib.sha256(json.dumps(hashes, sort_keys=True).encode()).hexdigest()
            self.assertEqual(summary["revision"], revision)
            self.assertTrue(summary["wrong_revision_rejected"])
            self.assertGreater(summary["pages"], 1)
            self.assertEqual((summary["spans"], summary["links"], summary["rows"]), (80, 40, 120))
            self.assertNotIn(send["traceId"], json.dumps(summary))
            self.assertEqual((root / SOURCE.name).read_bytes(), SOURCES[SOURCE.name])
            export = json.loads((root / summary["trace_file"]).read_bytes())
            self.assertEqual(export["resourceSpans"][0]["scopeSpans"][0]["spans"], events)

    @live
    def test_unresolved_link_fails(self):
        send = span()
        with self.assertRaisesRegex(RuntimeError, "incomplete"):
            replay(BINARY, [span(send["traceId"], send["spanId"])], SOURCES)

    @live
    def test_reversed_link_with_matching_totals_fails(self):
        request = Client.send

        def reverse_reply(*args):
            result = request(*args)
            if args[1] == "tools/call":
                rows = result["structuredContent"]["rows"]
                edge = next(r["data"] for r in rows if r["kind"] == "link")
                edge["from_span"], edge["to_span"] = edge["to_span"], edge["from_span"]
            return result

        send = span()
        receive = span(send["traceId"], send["spanId"])
        with patch.object(Client, "send", reverse_reply), self.assertRaisesRegex(RuntimeError, "pairs"):
            replay(BINARY, [send, receive], SOURCES)

    def test_project_must_be_isolated(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            with self.assertRaises(ValueError):
                replay(BINARY, [span()], {"../escape.py": b"data"}, project=root / "copy")
            self.assertFalse((root / "escape.py").exists())
            existing = root / SOURCE.name
            existing.write_bytes(b"keep")
            with self.assertRaises(FileExistsError):
                replay(BINARY, [span()], SOURCES, project=root)
            self.assertEqual(existing.read_bytes(), b"keep")


class ClientLifetime(unittest.TestCase):
    def run_child(self, reply, timeout, *, request=False):
        # A real pipe reader that never exits on EOF, including after a broken handshake.
        script = ("import sys,time; print('ready', flush=True); sys.stdin.readline(); "
                  f"print({reply!r}, flush=True); time.sleep(8)")
        spawn = subprocess.Popen

        def launch(_, **options):
            self.child = spawn([sys.executable, "-I", "-B", "-c", script], **options)
            # Start the short protocol deadline only once the interpreter is running.
            self.assertEqual(self.child.stdout.readline(), "ready\n")
            return self.child

        self.started = False
        with patch.object(subprocess, "Popen", launch):
            with closing(Client(sys.executable, SOURCE.parent, timeout=timeout)) as client:
                self.started = True
                if request:
                    client.send("tools/call", {})

    def assert_reaped(self):
        self.assertIsNotNone(self.child.poll())
        self.assertTrue(self.child.stdin.closed)
        self.assertTrue(self.child.stdout.closed)

    def test_bad_init_reaps_live_process(self):
        with self.assertRaises(json.JSONDecodeError):
            self.run_child("bad json", 5)
        self.assert_reaped()

    def test_deadline_covers_init_call_and_close(self):
        for phase in ("init", "call", "close"):
            reply = json.dumps(dict(id=0 if phase == "init" else 1, result={}))
            with self.subTest(phase=phase):
                with self.assertRaises(TimeoutError):
                    self.run_child(reply, 0.7, request=phase == "call")
                self.assertEqual(self.started, phase != "init")
                self.assert_reaped()


if __name__ == "__main__":
    unittest.main()
