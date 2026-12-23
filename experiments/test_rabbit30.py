import os
import unittest
from contextlib import nullcontext
from types import SimpleNamespace
from unittest.mock import patch

if __package__:
    from . import rabbit30
    from .cluster30 import Cluster
else:
    import rabbit30
    from cluster30 import Cluster


class RabbitTest(unittest.TestCase):
    def test_require_the_named_quorum_and_a_live_leader(self):
        members = ["rabbit@n1", "rabbit@n2", "rabbit@n3"]
        row = dict(name="test", type="quorum", state="running", members=members,
                   online=members[1:], leader="rabbit@n3", messages_ready=1,
                   messages_unacknowledged=0)
        self.assertEqual(rabbit30._leader([row], "test", {2, 3}, 1), 3)
        alone = row | dict(online=members[2:])
        self.assertIsNone(rabbit30._leader([alone], "test", {3}, 1))
        for change in (dict(name="other"), dict(type="classic"), dict(state="down"),
                       dict(members=members[1:]), dict(online=members[2:]),
                       dict(leader="rabbit@n1"), dict(messages_ready=0),
                       dict(messages_unacknowledged=1)):
            with self.subTest(change=change):
                self.assertIsNone(rabbit30._leader([row | change], "test", {2, 3}, 1))

    def test_invalid_message_is_rejected_before_publication(self):
        broker = rabbit30.Broker(None)
        for message in ("", "a" * 31, "A" * 32, "z" * 32, "f" * 32 + "\n"):
            with self.assertRaises(ValueError):
                broker.send(message)

    def test_second_failover_must_not_kill_the_majority(self):
        cluster = SimpleNamespace(kill=lambda _: self.fail("attempted to stop a second node"))
        broker = rabbit30.Broker(cluster)
        broker.leader = 2
        broker._live = {2, 3}
        with patch.object(broker, "_wait", return_value=2), self.assertRaises(RuntimeError):
            broker.failover()

    def test_ack_requires_a_reply_after_the_delivery_tag_was_sent(self):
        def check_ack(*, queue, passive):
            if acknowledged == [42] and queue == broker.queue and passive:
                raise TimeoutError
            self.fail("the ack must precede the passive queue check")

        acknowledged = []
        broker = rabbit30.Broker(None)
        delivery = SimpleNamespace(delivery_tag=42), SimpleNamespace(message_id="f" * 32), b"a" * 32
        channel = SimpleNamespace(basic_get=lambda queue, auto_ack: delivery,
                                  basic_ack=acknowledged.append, queue_declare=check_ack)
        with patch.object(broker, "_channel", return_value=nullcontext(channel)):
            with self.assertRaises(TimeoutError):
                broker.receive()

    @unittest.skipUnless(os.environ.get("RABBIT_IMAGE"), "set RABBIT_IMAGE")
    def test_confirmed_message_outlives_the_queue_leader(self):
        import pika
        messages = [f"{i:032x}" for i in range(1, 7)]
        with Cluster(os.environ["RABBIT_IMAGE"]) as cluster, rabbit30.Broker(cluster) as broker:
            original = broker.leader
            self.assertEqual(cluster.running(), {1, 2, 3})
            sent = [(m, broker.send(m)) for m in messages[:3]]
            self.assertEqual([broker.receive() for _ in range(2)], sent[:2])
            broker.failover()
            self.assertEqual(cluster.running(), {1, 2, 3} - {original})
            self.assertNotEqual(broker.leader, original)
            with self.assertRaises(RuntimeError):
                broker.verify()
            self.assertEqual(broker.receive(), sent[2])
            sent.extend((m, broker.send(m)) for m in messages[3:])
            self.assertEqual([broker.receive() for _ in range(3)], sent[3:])
            receipts = {receipt for _, receipt in sent}
            self.assertEqual(len(receipts), 6)
            self.assertTrue(receipts.isdisjoint(messages))
            broker.verify()

            # A responsive connection cannot postpone the operation deadline.
            with self.assertRaises(TimeoutError):
                with broker._channel(timeout=0.5) as channel:
                    channel.connection.process_data_events(time_limit=2)

            broker.send("e" * 32)
            with broker._channel(timeout=30) as channel:
                delivery, _, _ = channel.basic_get(broker.queue, auto_ack=False)
                self.assertIsNotNone(delivery)
                with self.assertRaisesRegex(RuntimeError, "unacknowledged"):
                    broker.verify()

            # A missing route must fail even when the exchange confirms it.
            with patch.object(broker, "queue", "missing"), self.assertRaises(pika.exceptions.UnroutableError):
                broker.send("f" * 32)


if __name__ == "__main__":
    unittest.main()
