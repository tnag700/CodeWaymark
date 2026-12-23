import json
import logging
import os
import time
import unittest
import uuid
from unittest.mock import patch

if __package__:
    from .cluster30 import Cluster
    from .partition_rabbit import Stand, _observed_leader
    from .client_rabbit import Client
else:
    from cluster30 import Cluster
    from partition_rabbit import Stand, _observed_leader
    from client_rabbit import Client


class RabbitPartitionTest(unittest.TestCase):
    def test_connection_failure_restores_pika_logging(self):
        config = dict(nodes=[1, 2, 3], ports=[1, 2, 3], queue="test", user="", password="")
        logger = logging.getLogger("pika")
        level = logger.level
        with patch.object(Client, "_open", side_effect=ConnectionError):
            with self.assertRaises(ConnectionError), Client(config):
                self.fail("the failed session cannot run")
        self.assertEqual(logger.level, level)

    def test_repeated_queue_reports_must_agree_on_leader_and_members(self):
        names = ["rabbit@n1", "rabbit@n2", "rabbit@n3"]
        row = dict(name="test", type="quorum", state="running", members=names,
                   online=names, leader="rabbit@n2", messages_unacknowledged=0)
        live = {1, 2, 3}
        self.assertIsNone(_observed_leader([], "test", live))
        self.assertEqual(_observed_leader([row, row.copy()], "test", live), 2)
        for change in (dict(name="other"), dict(leader="rabbit@n1"),
                       dict(online=names[1:]), dict(messages_unacknowledged=1)):
            with self.subTest(change=change):
                self.assertIsNone(_observed_leader([row, row | change], "test", live))

    @unittest.skipUnless(os.environ.get("RABBIT_IMAGE"), "set RABBIT_IMAGE")
    def test_one_client_survives_split_quorum_loss_and_rejoin(self):
        first, second, probe, fourth, fifth = (uuid.uuid4().hex for _ in range(5))
        with Cluster(os.environ["RABBIT_IMAGE"]) as cluster, Stand(cluster) as stand:
            nodes = stand.config["nodes"]
            majority = {1, 2, 3} - {stand.leader}
            self.assertEqual(nodes, [stand.leader, *sorted(majority)])
            self.assertTrue(stand.config["ports"] == [cluster.port(i, 5672) for i in nodes])
            with Client(json.loads(json.dumps(stand.config))) as app:
                self.assertEqual(app.exchange(first), first)
                self.assertEqual((app.node, app.generation, app.failures), (nodes[0], 1, 0))
                self.assertEqual(stand.current_leader(), nodes[0])
                cluster.disconnect(nodes[0])
                split_leader = stand.split()
                self.assertIn(split_leader, majority)
                self.assertEqual(cluster.running(), {1, 2, 3})
                self.assertEqual(cluster.connected(), majority)
                self.assertEqual(app.exchange(second), second)
                self.assertEqual((app.node, app.generation, app.failures), (nodes[1], 2, 1))
                self.assertEqual(stand.current_leader(), split_leader)

                cluster.pause(nodes[2])
                stand.minority()
                self.assertEqual(cluster.paused(), {nodes[2]})
                start = time.monotonic()
                status = app.probe(probe)
                elapsed = time.monotonic() - start
                self.assertIn(status, {"timeout", "unavailable"})
                self.assertLess(elapsed, 10)
                if status == "timeout":
                    self.assertGreaterEqual(elapsed, 2.9)
                self.assertEqual((app.node, app.generation), (nodes[1], 2))
                self.assertIs(app.late_probe, False)

                cluster.resume(nodes[2])
                recovered_leader = stand.recover()
                self.assertIn(recovered_leader, majority)
                self.assertEqual(app.exchange(fourth), fourth)
                self.assertEqual(app.node, nodes[1])
                self.assertEqual(app.failures, 1)
                self.assertEqual(app.generation, 3 if status == "timeout" else 2)
                self.assertIsInstance(app.late_probe, bool)
                self.assertEqual(stand.current_leader(), recovered_leader)
                cluster.connect(nodes[0])
                leader = stand.rejoin()
                self.assertIn(leader, {1, 2, 3})
                self.assertEqual(cluster.running(), {1, 2, 3})
                self.assertEqual(cluster.connected(), {1, 2, 3})
                self.assertEqual(cluster.paused(), set())
                self.assertEqual(app.exchange(fifth), fifth)
                self.assertEqual(stand.current_leader(), leader)

                import pika
                with patch.object(app._channel, "basic_publish", side_effect=TimeoutError):
                    with self.assertRaises(TimeoutError):
                        app.probe(uuid.uuid4().hex)
                with patch.object(app._channel, "basic_qos", side_effect=TimeoutError):
                    with self.assertRaises(TimeoutError):
                        app.probe(uuid.uuid4().hex)
                with patch.object(app, "_queue", "missing"):
                    with self.assertRaises(pika.exceptions.UnroutableError):
                        app.probe(uuid.uuid4().hex)
                with self.assertRaisesRegex(RuntimeError, "confirmed"):
                    app.probe(uuid.uuid4().hex)


if __name__ == "__main__":
    unittest.main()
