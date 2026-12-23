import os
from io import BytesIO
from unittest.mock import Mock
import tempfile
import unittest
from pathlib import Path

from . import dap_stream30, dap_failover30


class TestAdapter:
    """A deterministic stand-in for negative client tests only."""
    def __init__(self):
        self.items = []
        self.leader = 1

    def current_leader(self):
        return self.leader

    def send(self, message):
        entry = str(len(self.items) + 1)
        self.items.append((message, entry))
        return entry

    def receive(self):
        return self.items.pop(0)

    def verify(self):
        if self.items:
            raise RuntimeError("Still pending")

    def failover(self):
        if len(self.items) != 1:
            raise RuntimeError("Expected one outstanding message")
        self.leader = 2


class LeaderTest(unittest.TestCase):
    def test_change_during_operation_aborts_before_receipt(self):
        for observed in ([2], [1, 2]):
            with self.subTest(observed=observed):
                exp = dap_failover30.Experiment("nats_jetstream")
                broker = TestAdapter()
                broker.current_leader = Mock(side_effect=observed)
                exp.listeners["Post"] = None, "-"
                lines = f"ready {exp.scope[0]} -\nsend {'a' * 32}\n"
                exp.clients["Post"] = Mock(), BytesIO(lines.encode("ascii"))
                with self.assertRaisesRegex(RuntimeError, "leader"):
                    exp._turn(broker, "Post")
                self.assertEqual(exp.records["Post"], [])


@unittest.skipUnless(os.environ.get("NETCOREDBG"), "requires NetCoreDbg")
class FailoverTest(unittest.TestCase):
    def test_no_export_when_leader_does_not_change(self):
        broker = TestAdapter()
        broker.failover = lambda: None
        with tempfile.TemporaryDirectory() as temp:
            with self.assertRaisesRegex(RuntimeError, "leader"):
                dap_stream30.capture(Path(temp), Path(os.environ["NETCOREDBG"]), broker,
                                     broker_kind="nats_jetstream")
            self.assertFalse(list(Path(temp).rglob("runs.jsonl")))
