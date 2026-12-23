import os
import unittest
from types import SimpleNamespace
from unittest.mock import AsyncMock

if __package__:
    from . import nats30
    from .cluster30 import Cluster
else:
    import nats30
    from cluster30 import Cluster


class JetStreamTests(unittest.TestCase):
    def test_leader_sample_requires_the_expected_live_nodes(self):
        broker = nats30.Broker(SimpleNamespace(running=lambda: {1, 2}))
        self.addCleanup(broker.runner.close)
        peers = [SimpleNamespace(name=name, current=True, offline=False) for name in ("n2", "n3")]
        cached = SimpleNamespace(cluster=SimpleNamespace(leader="n1", replicas=peers))
        broker.js = SimpleNamespace(stream_info=AsyncMock(return_value=cached))
        with self.assertRaisesRegex(RuntimeError, "membership"):
            broker.current_leader()

    def test_leader_needs_current_replicas_on_the_surviving_nodes(self):
        first = SimpleNamespace(name="n1", current=True, offline=False)
        third = SimpleNamespace(name="n3", current=True, offline=False)
        group = SimpleNamespace(leader="n2", replicas=[first, third])
        self.assertEqual(nats30._leader(group, {1, 2, 3}), 2)
        self.assertIsNone(nats30._leader(group, {1, 3}))
        self.assertIsNone(nats30._leader(group, {2}))
        first.offline = True
        self.assertIsNone(nats30._leader(group, {1, 2, 3}))
        self.assertEqual(nats30._leader(group, {2, 3}), 2)
        first.name = "foreign"
        self.assertIsNone(nats30._leader(group, {2, 3}))
        first.name = "n1"
        third.current = False
        self.assertIsNone(nats30._leader(group, {2, 3}))

    def test_only_lowercase_hex_message_ids_may_be_published(self):
        broker = nats30.Broker(None)
        for bad in ("A" * 32, "1" * 31, "1" * 33, "!" * 32):
            with self.subTest(message=bad), self.assertRaises(ValueError):
                broker.send(bad)

    def test_ack_error_cannot_return_a_delivery_receipt(self):
        broker = nats30.Broker(None)
        self.addCleanup(broker.runner.close)
        metadata = SimpleNamespace(stream="GW", consumer="reader", sequence=SimpleNamespace(stream=3))
        record = SimpleNamespace(data=b"a" * 32, metadata=metadata,
                                 ack_sync=AsyncMock(return_value=SimpleNamespace(headers={"Status": "409"})))
        broker.subscription = SimpleNamespace(fetch=AsyncMock(return_value=[record]))
        with self.assertRaises(RuntimeError):
            broker.receive()
        record.ack_sync.side_effect = TimeoutError
        with self.assertRaises(TimeoutError):
            broker.receive()

    @unittest.skipUnless(os.environ.get("NATS_IMAGE"), "set NATS_IMAGE")
    def test_acknowledged_publish_survives_loss_of_the_stream_leader(self):
        with Cluster(os.environ["NATS_IMAGE"]) as cluster, nats30.Broker(cluster) as broker:
            original = broker.leader
            self.assertIn(original, {1, 2, 3})
            self.assertEqual(cluster.running(), {1, 2, 3})
            messages = [f"{i:032x}" for i in range(1, 7)]
            sent = [(m, broker.send(m)) for m in messages[:3]]
            self.assertEqual([broker.receive(), broker.receive()], sent[:2])
            broker.failover()
            survivors = {1, 2, 3} - {original}
            self.assertEqual(cluster.running(), survivors)
            self.assertIn(broker.leader, survivors)
            with self.assertRaises(RuntimeError):
                broker.verify()
            self.assertEqual(broker.receive(), sent[2])
            sent.extend((m, broker.send(m)) for m in messages[3:])
            self.assertEqual([receipt for _, receipt in sent], ["1", "2", "3", "4", "5", "6"])
            self.assertEqual([broker.receive() for _ in range(3)], sent[3:])
            broker.verify()

            # An empty pull queue can still have an outstanding acknowledgement.
            broker.send("f" * 32)
            broker.runner.run(broker.subscription.fetch(1, timeout=5))
            with self.assertRaises(RuntimeError):
                broker.verify()


if __name__ == "__main__":
    unittest.main()
