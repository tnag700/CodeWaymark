import hashlib
import json
import sqlite3
import subprocess
import tempfile
import unittest
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing, contextmanager
from pathlib import Path
from unittest.mock import patch

from . import dap_redelivery30 as run


class Transaction(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.database = Path(temp.name) / "effects.sqlite"
        namespace = {}
        exec(compile(run.FIXTURE.read_bytes(), str(run.FIXTURE), "exec"), namespace)
        self.apply = namespace["apply_once"]

    def test_repeat_and_second_message_survive_reopen(self):
        self.assertEqual(self.apply(self.database, "a"), (True, 1))
        self.assertEqual(self.apply(self.database, "a"), (False, 1))
        self.assertEqual(self.apply(self.database, "b"), (True, 2))
        self.assertEqual(self.apply(self.database, "a"), (False, 2))

    def test_counter_failure_rolls_back_the_deduplication_key(self):
        self.apply(self.database, "first")
        with closing(sqlite3.connect(self.database)) as db:
            db.execute("CREATE TRIGGER fail BEFORE UPDATE ON counter "
                       "BEGIN SELECT RAISE(ABORT, 'no increment'); END")
            with self.assertRaisesRegex(sqlite3.IntegrityError, "no increment"):
                self.apply(self.database, "other")
            self.assertEqual(db.execute("SELECT message FROM processed").fetchall(), [("first",)])
            self.assertEqual(db.execute("SELECT effects FROM counter").fetchall(), [(1,)])
            db.execute("DROP TRIGGER fail")
        self.assertEqual(self.apply(self.database, "other"), (True, 2))

    def test_competing_deliveries_only_increment_once(self):
        with ThreadPoolExecutor(max_workers=4) as pool:
            outcomes = list(pool.map(lambda _: self.apply(self.database, "a"), range(8)))
        self.assertCountEqual(outcomes, [(True, 1)] + [(False, 1)] * 7)


# Replace only the broker. The two processes, debugger and SQLite file are real.
ADAPTER = b"""
from pathlib import Path

class Delivery:
    def __init__(self, config, node):
        self.message = config["messageId"]
        self.record = config["recordId"]
        self.redelivered = node == 3 and not config.get("missing_flag")
        self.node = node
    def __enter__(self):
        if self.node != (3 if Path("recovered").exists() else 2):
            raise RuntimeError("wrong leader")
        return self
    def __exit__(self, *_):
        Path("closed").write_text(str(self.node))
    def ack(self):
        with Path("acks").open("a") as f:
            f.write(str(self.node))
"""


class Redelivery(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.config = dict(kind="nats_jetstream", messageId="f" * 32, recordId="1")
        self.children = []

    def lost(self):
        self.assertIsNone(self.children[0].poll())
        self.assertFalse((self.root / "acks").exists())
        with closing(sqlite3.connect(self.root / "effects.sqlite")) as db:
            self.assertEqual(db.execute("SELECT effects FROM counter").fetchall(), [(1,)])
            self.assertEqual(db.execute("SELECT message FROM processed").fetchall(), [("f" * 32,)])
        return ["a", "b", "c"]

    def recovered(self):
        self.assertIsNotNone(self.children[0].poll())
        self.assertNotEqual(self.children[0].returncode, 0)
        self.assertFalse((self.root / "acks").exists())
        self.assertFalse((self.root / "closed").exists())
        self.assertFalse((self.root / "runs.jsonl").exists())
        (self.root / "recovered").touch()
        return 3, ["a", None, "c"]

    def capture(self):
        start = subprocess.Popen

        def record(*args, **kwargs):
            self.children.append(start(*args, **kwargs))
            return self.children[-1]

        with patch.object(run, "_client_source", return_value=ADAPTER), patch.object(subprocess, "Popen", record):
            return run.capture(self.root, self.config["kind"], self.config, 2, self.lost, self.recovered)

    def test_two_debuggers_one_effect_and_only_retry_acknowledges(self):
        observed = []
        observe = run._observe

        def record_exit(*args):
            samples, boots = observe(*args)
            observed.extend(sample.get("terminatedBeforeAck") for sample in samples)
            return samples, boots

        with patch.object(run, "_observe", record_exit):
            request = self.capture()
        self.assertEqual(observed, [True, False, False])
        self.assertEqual(self.children[1].returncode, 0)
        self.assertEqual((self.root / "acks").read_text(), "3")
        self.assertEqual((self.root / "closed").read_text(), "3")
        self.assertEqual(request["target"], "redelivery")
        self.assertEqual(request["broker"], "nats_jetstream")
        revision = hashlib.sha256((self.root / "application.py").read_bytes()).hexdigest()
        self.assertEqual(request["revision"], revision)
        rows = (self.root / request["trace_file"]).read_bytes().splitlines()
        first, retry = [json.loads(row)["codewaymarkObservations"] for row in rows]
        self.assertNotEqual(first["sessionId"], retry["sessionId"])
        self.assertNotEqual(first["processId"], retry["processId"])
        for row, child in zip((first, retry), self.children, strict=True):
            self.assertEqual(row["processId"], child.pid)
            self.assertEqual(row["revision"], revision)
            self.assertEqual(row["batchId"], request["batch_id"])
            self.assertEqual(row["buildId"], request["build_id"])
            self.assertIs(row["testPassed"], True)
        before, = first["stops"]
        repeated, after = retry["stops"]
        self.assertEqual(before["requestedLine"], repeated["requestedLine"])
        self.assertGreater(after["requestedLine"], repeated["requestedLine"])
        for stop, number, phase in [(before, 1, "committed"), (repeated, 1, "duplicate"), (after, 2, "acknowledged")]:
            self.assertEqual(stop["stop"], number)
            self.assertEqual(stop["stackFrames"], [dict(line=stop["requestedLine"],
                             source=dict(path="application.py", sha256=revision))])
            initial = phase == "committed"
            self.assertEqual(stop["redeliveryEvent"], dict(
                phase=phase, brokerKind="nats_jetstream", boots=["a", "b" if initial else None, "c"],
                leader=2 if initial else 3, node=2 if initial else 3,
                messageId="f" * 32, recordId="1", redelivered=not initial,
                applied=initial, effects=1, acknowledged=number == 2, terminatedBeforeAck=initial))

    def test_missing_redelivery_flag_cannot_produce_a_trace(self):
        self.config["missing_flag"] = True
        with self.assertRaisesRegex(RuntimeError, "delivery receipt"):
            self.capture()
        self.assertEqual(len(self.children), 2)
        self.assertFalse((self.root / "acks").exists())
        self.assertFalse((self.root / "runs.jsonl").exists())
        self.assertTrue(all(child.poll() is not None for child in self.children))

    def test_unexpected_exit_after_kill_rejects_the_experiment(self):
        wait = subprocess.Popen.wait

        def report_wrong_exit(child, *args, **kwargs):
            wait(child, *args, **kwargs)
            return 7

        with patch.object(subprocess.Popen, "wait", report_wrong_exit), self.assertRaisesRegex(
                RuntimeError, "consumer exit"):
            self.capture()
        self.assertEqual(len(self.children), 1)
        self.assertIsNotNone(self.children[0].poll())
        self.assertFalse((self.root / "recovered").exists())
        self.assertFalse((self.root / "runs.jsonl").exists())

    def test_record_replacement_during_election_cannot_qualify_as_redelivery(self):
        recovery = self.recovered

        def substitute_record():
            self.config["recordId"] = "2"
            return recovery()

        with patch.object(self, "recovered", substitute_record), self.assertRaises(RuntimeError):
            self.capture()
        self.assertFalse((self.root / "acks").exists())
        self.assertFalse((self.root / "runs.jsonl").exists())

    def test_failed_power_off_reaps_stopped_process_before_disconnecting(self):
        accept = run.dap._accept

        @contextmanager
        def watch_disconnect(listener, child, deadline):
            with accept(listener, child, deadline) as connection:
                try:
                    yield connection
                finally:
                    self.assertIsNotNone(child.poll(), "Debugger detached from live consumer")

        with patch.object(run.dap, "_accept", watch_disconnect), patch.object(
                self, "lost", side_effect=TimeoutError), self.assertRaises(TimeoutError):
            self.capture()
        self.assertFalse((self.root / "acks").exists())
        self.assertFalse((self.root / "runs.jsonl").exists())

    def test_only_declared_receipt_fields_can_enter_the_export(self):
        namespace = {}
        exec(compile(run.FIXTURE.read_bytes(), str(run.FIXTURE), "exec"), namespace)
        namespace["apply_once"](self.root / "effects.sqlite", "f" * 32)
        receipt = dict(node=2, messageId="f" * 32, recordId="1", redelivered=False, applied=True,
                       effects=1, acknowledged=False)
        for change in (dict(node=True), dict(node=1), dict(effects=True), dict(recordId="2"), dict(extra="private")):
            with self.subTest(field=next(iter(change))):
                (self.root / "receipt.json").write_text(json.dumps(receipt | change))
                with self.assertRaisesRegex(RuntimeError, "delivery receipt"):
                    run._sample(self.root, self.config, 2, False, False)
