import json
import tempfile
import unittest
from pathlib import Path
from unittest.mock import Mock, patch

from . import dap30


class RepeatedStops(unittest.TestCase):
    def test_leader_change_in_an_operation_invalidates_the_phase(self):
        from .dap_partition30 import Topology
        cluster, stand = Mock(), Mock()
        stand.config = {"nodes": [1, 2, 3]}
        stand.leader = 1
        stand.current_leader.return_value = 2
        cluster.running.return_value = cluster.connected.return_value = {1, 2, 3}
        cluster.paused.return_value = set()
        with self.assertRaisesRegex(RuntimeError, "leader"):
            Topology(cluster, stand)(0)
        cluster.disconnect.assert_not_called()

    def test_only_new_responses_are_allowed_after_continue(self):
        dap = dap30._Dap(None, 0)
        dap.requests[1] = dap.requests[2] = "stackTrace"
        first, second = ({"type": "response", "request_seq": i, "success": True,
                          "command": "stackTrace", "body": {"stop": i}} for i in (1, 2))
        with patch.object(dap, "read", side_effect=[first, second, first]):
            self.assertEqual(dap.wait("stackTrace"), {"stop": 1})
            self.assertEqual(dap.wait("stackTrace"), {"stop": 2})
            with self.assertRaises(RuntimeError):
                dap.wait("stackTrace")

    def test_real_debugger_stops_five_times_in_order(self):
        from . import dap_partition30 as run
        adapter = b"""
class Client:
    def __init__(self, config):
        self.node = self.generation = 1
        self.failures = 0
        self.late_probe = False
        self.n = 0
    def __enter__(self):
        return self
    def __exit__(self, *_):
        pass
    def exchange(self, message):
        self.n += 1
        if self.n == 2:
            self.node = self.generation = 2
            self.failures = 1
        return message
    def probe(self, message):
        return 'timeout'
"""
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp)
            phases = []

            def checkpoint(index):
                phases.append(index)
                return dict(connected=[1, 2, 3] if index in (0, 4) else [2, 3],
                            running=[1, 2, 3], paused=[3] if index == 2 else [],
                            leader=[1, 2, None, 2, 2][index])

            with patch.object(run, "_client_source", return_value=adapter):
                request = run.capture(path, "nats_jetstream", {"nodes": [1, 2, 3]}, checkpoint)
            self.assertEqual(phases, list(range(5)))
            self.assertEqual(request["target"], "recovery")
            row = json.loads((path / request["trace_file"]).read_bytes())["codewaymarkObservations"]
            self.assertEqual(row["batchId"], request["batch_id"])
            self.assertEqual([stop["stop"] for stop in row["stops"]], list(range(1, 6)))
            self.assertEqual([stop["recoveryEvent"]["outcome"] for stop in row["stops"]],
                             ["ack", "ack", "timeout", "ack", "ack"])
