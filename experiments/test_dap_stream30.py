import hashlib
import json
import os
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

if __package__:
    from . import dap_net30, dap_stream30, redis30
else:
    import dap_net30
    import dap_stream30
    import redis30


real = unittest.skipUnless(os.environ.get("NETCOREDBG") and os.environ.get("REDIS_IMAGE"),
                           "requires NetCoreDbg and a disposable Redis container")


class StreamTests(unittest.TestCase):
    def test_six_sends_keep_their_redis_entry_ids(self):
        prefix = f"{'a' * 32} {'b' * 32} {'c' * 32}"
        rows = [f"send {prefix} {i:032x} 1000-{i}\n" for i in range(6)]
        text = "".join(rows) + "pass 71 module dll source\n"
        events = dap_stream30._receipts(text, 71, "module", "dll", "source", prefix.split(), None)
        self.assertEqual([e["deliveryId"] for e in events], [f"1000-{i}" for i in range(6)])

    def test_receive_requires_the_launched_consumer_ack_and_module_proof(self):
        prefix = f"{'a' * 32} {'b' * 32} {'c' * 32}"
        consumer = "d" * 32
        rows = [f"receive {prefix} {i:032x} 1000-{i} {consumer} ack\r\n" for i in range(3)]
        text = "".join(rows) + "pass 71 module dll source\r\n"
        identity = 71, "module", "dll", "source", prefix.split(), consumer
        events = dap_stream30._receipts(text, *identity)
        self.assertEqual([e["consumerId"] for e in events], [consumer] * 3)
        for token in (*prefix.split(), consumer, " ack", "1000-1", "71", "module", "dll", "source"):
            with self.subTest(token=token), self.assertRaises(RuntimeError):
                dap_stream30._receipts(text.replace(token, "missing", 1), *identity)
        with self.assertRaises(RuntimeError):
            dap_stream30._receipts(text + rows[0], *identity)

    def test_reject_swapped_delivery_ids_even_if_all_message_ids_match(self):
        def run(pid, items):
            return dict(processId=pid, sessionId=str(pid), stops=[
                {"queueEvent": dict(messageId=str(i), deliveryId=f"1000-{i}", consumerId=str(pid))}
                for i in items])

        runs = [run(1, range(6)), run(2, range(0, 6, 2)), run(3, range(1, 6, 2))]
        dap_stream30._validate(runs)
        runs[1]["stops"][0]["queueEvent"]["deliveryId"] = "1000-1"
        runs[2]["stops"][0]["queueEvent"]["deliveryId"] = "1000-0"
        with self.assertRaises(RuntimeError):
            dap_stream30._validate(runs)

    @real
    def test_interruption_reaps_both_blocked_readers_and_their_debuggers(self):
        import _winapi

        with tempfile.TemporaryDirectory() as temp, redis30.RedisBroker(os.environ["REDIS_IMAGE"]) as broker:
            root = Path(temp)
            handles = []
            request = dap_net30._Dap.request
            blocked = broker.wait_blocked

            def observe(dap, command, **arguments):
                if command == "stackTrace":
                    for pid in (dap.child.pid, dap.pid):
                        handle = _winapi.OpenProcess(_winapi.SYNCHRONIZE, False, pid)
                        handles.append(handle)
                        self.addCleanup(_winapi.CloseHandle, handle)
                return request(dap, command, **arguments)

            def interrupt():
                blocked()
                raise KeyboardInterrupt

            with patch.object(dap_net30._Dap, "request", observe), patch.object(broker, "wait_blocked", interrupt):
                with self.assertRaises(KeyboardInterrupt):
                    dap_stream30.capture(root, Path(os.environ["NETCOREDBG"]), broker)
            self.assertEqual(len(handles), 4)
            for handle in handles:
                self.assertEqual(_winapi.WaitForSingleObject(handle, 0), _winapi.WAIT_OBJECT_0)
            self.assertEqual(broker._query("XLEN", broker.queue_id), 0)
            self.assertFalse(list(root.glob("*/runs.jsonl")))

    @real
    def test_real_competing_readers_observe_each_entry_exactly_once(self):
        with tempfile.TemporaryDirectory() as temp, redis30.RedisBroker(os.environ["REDIS_IMAGE"]) as broker:
            root = Path(temp)
            query = dap_stream30.capture(root, Path(os.environ["NETCOREDBG"]), broker)
            self.assertIsInstance(query, dict, "Expected a single stream capture")
            self.assertEqual(broker.blocked, 2)
            self.assertEqual(query["target"], "queue")
            self.assertEqual(query["project"], "Stream/Stream.csproj")
            self.assertRegex(query["batch_id"], "^[0-9a-f]{32}$")
            self.assertEqual(query["trace_file"], "Stream/runs.jsonl")
            rows = (root / query["trace_file"]).read_bytes().splitlines()
            runs = [json.loads(row)["codewaymarkObservations"] for row in rows]
            self.assertEqual(len(runs), 3)
            for key in ("sessionId", "processId"):
                self.assertEqual(len({run[key] for run in runs}), 3)
            self.assertCountEqual([len(run["stops"]) for run in runs], [3, 3, 6])
            program = (root / "Stream/Program.cs").read_bytes()
            project = (root / query["project"]).read_bytes()
            received, sent, readers = [], [], set()
            for run in runs:
                self.assertEqual(run["batchId"], query["batch_id"])
                self.assertEqual(run["buildId"], query["build_id"])
                self.assertEqual(run["project"], query["project"])
                self.assertEqual(run["revision"], query["revision"])
                self.assertEqual(run["projectSha256"], hashlib.sha256(project).hexdigest())
                self.assertIs(run["testPassed"], True)
                for i, stop in enumerate(run["stops"], 1):
                    frame, = stop["stackFrames"]
                    line = frame["line"]
                    self.assertEqual(frame["source"], {"path": "Stream/Program.cs",
                                                       "sha256": hashlib.sha256(program).hexdigest()})
                    self.assertEqual((stop["stop"], stop["reason"], stop["requestedLine"], stop["resolvedLine"]),
                                     (i, "breakpoint", line, line))
                    self.assertIs(stop["verified"], True)
                    event = stop["queueEvent"]
                    self.assertEqual(event["brokerId"], broker.broker_id)
                    self.assertEqual(event["queueId"], broker.queue_id)
                    self.assertEqual(event["groupId"], broker.group_id)
                    self.assertRegex(event["messageId"], "^[0-9a-f]{32}$")
                    self.assertRegex(event["deliveryId"], r"^[0-9]+-[0-9]+$")
                    item = event["messageId"], event["deliveryId"]
                    statement = program.decode().splitlines()[line - 1].strip()
                    if len(run["stops"]) == 6:
                        self.assertEqual(event["kind"], "send")
                        self.assertEqual(statement, "Inbox.Enqueue(message);")
                        sent.append(item)
                    else:
                        self.assertEqual(event["kind"], "receive")
                        self.assertIs(event["acknowledged"], True)
                        self.assertEqual(statement, "Message message = Inbox.Dequeue();")
                        readers.add((event["consumerId"], line))
                        received.append(item)
            self.assertEqual(len({line for _, line in readers}), 2)
            self.assertEqual(len({reader for reader, _ in readers}), 2)
            self.assertEqual(len({item for item, _ in sent}), 6)
            self.assertEqual(len({entry for _, entry in sent}), 6)
            self.assertCountEqual(received, sent)
            stream = broker._query("XRANGE", broker.queue_id, "-", "+")
            self.assertEqual([(fields[1], entry) for entry, fields in stream], sent)


if __name__ == "__main__":
    unittest.main()
