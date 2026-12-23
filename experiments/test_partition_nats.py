import json
import os
import time
import unittest
from importlib.util import find_spec
from types import SimpleNamespace
from unittest.mock import AsyncMock
from uuid import uuid4

if __package__:
    from .client_nats import Client
    from .cluster30 import Cluster
    from .partition_nats import Stand
else:
    from client_nats import Client
    from cluster30 import Cluster
    from partition_nats import Stand


@unittest.skipUnless(find_spec("nats"), "add nats-py to PYTHONPATH")
class ClientTests(unittest.TestCase):
    def setUp(self):
        # Exercise failures independently of timing and the elected replica.
        self.app = Client({"nodes": [1, 2, 3], "ports": [101, 102, 103]})
        self.addCleanup(self.app._runner.close)
        self.app.node = 2
        self.app._nc = SimpleNamespace(flush=AsyncMock(), stats={"out_msgs": 1})
        self.app._transport_error = None

    def test_creation_recovers_lost_replies_without_recreating_resources(self):
        from nats.errors import TimeoutError as RequestTimeout
        from nats.js.errors import NotFoundError

        peers = [SimpleNamespace(name=name, current=True, offline=False) for name in ("n2", "n3")]
        ready = SimpleNamespace(cluster=SimpleNamespace(leader="n1", replicas=peers))
        js = SimpleNamespace(
            stream_info=AsyncMock(side_effect=[NotFoundError(), ready, ready]),
            consumer_info=AsyncMock(side_effect=[NotFoundError(), ready]),
            add_stream=AsyncMock(side_effect=[RequestTimeout()]),
            add_consumer=AsyncMock(side_effect=[RequestTimeout()]))
        leader = self.app._runner.run(Stand._ready(js, {1, 2, 3}, True, False))
        self.assertEqual(leader, 1)
        js.add_stream.assert_awaited_once()
        js.add_consumer.assert_awaited_once()

    def test_local_failure_is_not_a_quorum_result(self):
        from nats.errors import FlushTimeoutError

        async def local_failure(*args, **kwargs):
            self.app._nc.stats["out_msgs"] += 1
            raise FlushTimeoutError

        self.app._js = SimpleNamespace(publish=local_failure)
        with self.assertRaises(FlushTimeoutError):
            self.app.probe("1" * 32)

    def test_probe_rejects_configuration_errors(self):
        from nats.js.errors import BadRequestError

        self.app._js = SimpleNamespace(publish=AsyncMock(side_effect=BadRequestError))
        with self.assertRaises(BadRequestError):
            self.app.probe("1" * 32)

    def test_probe_requires_live_connection_after_send(self):
        from nats.errors import ConnectionClosedError, TimeoutError as RequestTimeout

        async def disconnect(*args, **kwargs):
            self.app._nc.stats["out_msgs"] += 1
            raise RequestTimeout

        self.app._js = SimpleNamespace(publish=disconnect)
        self.app._nc.flush.side_effect = [None, ConnectionClosedError]
        with self.assertRaises(ConnectionClosedError):
            self.app.probe("1" * 32)

    def test_probe_requires_a_sent_request(self):
        from nats.errors import TimeoutError as RequestTimeout

        self.app._js = SimpleNamespace(publish=AsyncMock(side_effect=RequestTimeout))
        with self.assertRaises(RuntimeError):
            self.app.probe("1" * 32)

    def test_probe_cannot_accept_a_confirmation(self):
        self.app._js = SimpleNamespace(publish=AsyncMock(return_value=SimpleNamespace(stream="GW", seq=1)))
        with self.assertRaisesRegex(RuntimeError, "confirmed"):
            self.app.probe("1" * 32)

    def test_exchange_requires_a_fresh_publication_in_the_right_stream(self):
        for stream, seq, duplicate in (("other", 4, False), ("GW", 0, False), ("GW", 4, True)):
            with self.subTest(stream=stream, seq=seq, duplicate=duplicate), self.assertRaises(RuntimeError):
                ack = SimpleNamespace(stream=stream, seq=seq, duplicate=duplicate)
                self.app._js = SimpleNamespace(publish=AsyncMock(return_value=ack))
                self.app._pull = SimpleNamespace(fetch=AsyncMock(return_value=[delivery("4", seq)]))
                self.app.exchange("4" * 32)

    def test_pending_probe_is_acknowledged_separately(self):
        self.app._probe = "3" * 32
        self.app._js = SimpleNamespace(publish=AsyncMock(return_value=SimpleNamespace(
            stream="GW", seq=4, duplicate=False)))
        self.app._pull = SimpleNamespace(fetch=AsyncMock(side_effect=[
            [delivery("3", 3)], [delivery("4", 4)]]))
        self.assertEqual(self.app.exchange("4" * 32), "4" * 32)
        self.assertTrue(self.app.late_probe)

    def test_unrelated_or_unconfirmed_delivery_cannot_complete_exchange(self):
        self.app._js = SimpleNamespace(publish=AsyncMock(return_value=SimpleNamespace(
            stream="GW", seq=4, duplicate=False)))
        for record in (delivery("3", 4), delivery("4", 3), delivery("4", 4, "409"),
                       delivery("4", 4, stream="other")):
            with self.subTest(), self.assertRaises(RuntimeError):
                self.app._pull = SimpleNamespace(fetch=AsyncMock(return_value=[record]))
                self.app.exchange("4" * 32)


def delivery(char, seq, status="200", stream="GW"):
    metadata = SimpleNamespace(stream=stream, consumer="reader", sequence=SimpleNamespace(stream=seq))
    return SimpleNamespace(subject="GW", data=char.encode("ascii") * 32, metadata=metadata,
                           ack_sync=AsyncMock(return_value=SimpleNamespace(headers={"Status": status})))


class PartitionTests(unittest.TestCase):
    @unittest.skipUnless(os.environ.get("NATS_IMAGE"), "set NATS_IMAGE")
    def test_one_client_survives_partition_no_quorum_and_rejoin(self):
        messages = [uuid4().hex for _ in range(5)]
        with Cluster(os.environ["NATS_IMAGE"]) as cluster, Stand(cluster) as stand:
            config = json.loads(json.dumps(stand.config))
            first, second, third = config["nodes"]
            self.assertEqual(first, stand.leader)
            self.assertEqual([second, third], sorted({1, 2, 3} - {first}))
            self.assertEqual(len(set(config["ports"])), 3)
            with Client(config) as app:
                self.assertEqual(app.exchange(messages[0]), messages[0])
                self.assertEqual((app.node, app.generation, app.failures), (first, 1, 0))
                self.assertEqual(stand.current_leader(), first)

                cluster.disconnect(first)
                leader = stand.split()
                self.assertIn(leader, {second, third})
                self.assertEqual(cluster.running(), {1, 2, 3})
                self.assertEqual(cluster.connected(), {second, third})
                self.assertEqual(app.exchange(messages[1]), messages[1])
                self.assertEqual(app.node, second)
                self.assertGreaterEqual(app.failures, 1)
                self.assertGreaterEqual(app.generation, 2)
                self.assertEqual(stand.current_leader(), leader)

                cluster.pause(third)
                try:
                    stand.minority()
                    self.assertEqual(cluster.paused(), {third})
                    started = time.monotonic()
                    self.assertIn(app.probe(messages[2]), {"timeout", "unavailable"})
                    self.assertLess(time.monotonic() - started, 10)
                    self.assertEqual(app.node, second)
                finally:
                    cluster.resume(third)
                leader = stand.recover()
                self.assertIn(leader, {second, third})
                self.assertEqual(app.exchange(messages[3]), messages[3])
                self.assertEqual(app.node, second)
                self.assertEqual(stand.current_leader(), leader)
                late = app.late_probe
                self.assertIsInstance(late, bool)
                cluster.connect(first)
                leader = stand.rejoin()
                self.assertIn(leader, {first, second, third})
                self.assertEqual(cluster.connected(), {first, second, third})
                self.assertEqual(app.exchange(messages[4]), messages[4])
                self.assertEqual(app.node, second)
                self.assertEqual(app.late_probe, late)
                self.assertEqual(stand.current_leader(), leader)


if __name__ == "__main__":
    unittest.main()
