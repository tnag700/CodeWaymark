import unittest
from contextlib import contextmanager
from types import SimpleNamespace as Info
from unittest.mock import AsyncMock, patch

if __package__:
    from . import redelivery_broker as broker, redelivery_client as client
else:
    import redelivery_broker as broker
    import redelivery_client as client


MESSAGE = "a" * 32
NATS = dict(kind="nats_jetstream", ports=[1, 2, 3], stream="events", consumer="worker",
            messageId=MESSAGE, recordId="7")
RABBIT = dict(kind="rabbitmq_quorum", ports=[1, 2, 3], queue="events",
              messageId=MESSAGE, recordId="b" * 32)


class BrokerTests(unittest.TestCase):
    def test_bad_publication_is_rejected_before_connection(self):
        for kind in ("nats_jetstream", "rabbitmq_quorum"):
            with self.subTest(kind=kind), self.assertRaises(ValueError):
                broker.prepare(Info(kind=kind), "z" * 32)

    def test_jetstream_requires_both_raft_groups_and_a_drained_stream(self):
        peers = [Info(name="n1", current=False, offline=True), Info(name="n3", current=True, offline=False)]
        stream = Info(cluster=Info(leader="n2", replicas=peers), state=Info(messages=0))
        consumer = Info(cluster=Info(leader="n2", replicas=peers), num_pending=0, num_ack_pending=0)

        def drained():
            return broker._jet_leader(stream, consumer, {2, 3}, drained=True)

        self.assertEqual(drained(), 2)
        for obj, attr, value in ((stream.state, "messages", 1), (consumer, "num_pending", 1),
                                 (consumer, "num_ack_pending", 1), (consumer, "num_ack_pending", None),
                                 (consumer.cluster, "leader", "n1"),
                                 (stream.cluster, "leader", "n1"), (peers[1], "current", False)):
            with self.subTest(attr=attr), patch.object(obj, attr, value):
                self.assertIsNone(drained())

    def test_in_flight_jetstream_requires_one_outstanding_delivery(self):
        peers = [Info(name=name, current=True, offline=False) for name in ("n1", "n3")]
        group = Info(leader="n2", replicas=peers)
        stream = Info(cluster=group, state=Info(messages=1))
        consumer = Info(cluster=group, num_pending=0, num_ack_pending=1)

        def observed():
            return broker._jet_leader(stream, consumer, {1, 2, 3}, drained=False, in_flight=True)

        self.assertEqual(observed(), 2)
        for obj, attr, value in ((stream.state, "messages", 0), (consumer, "num_pending", 1),
                                 (consumer, "num_ack_pending", 0), (consumer, "num_ack_pending", 2)):
            with self.subTest(attr=attr), patch.object(obj, attr, value):
                self.assertIsNone(observed())

    def test_in_flight_rabbit_requires_one_outstanding_delivery_on_original_leader(self):
        names = ["rabbit@n1", "rabbit@n2", "rabbit@n3"]
        row = dict(name="events", type="quorum", state="running", leader=names[1],
                   members=names, online=names, messages_ready=0, messages_unacknowledged=1)
        reports = iter([[row | dict(messages_ready=1)], [row | dict(messages_unacknowledged=0)],
                        [row], [row | dict(leader=names[2])]])
        vm = Info(kind=RABBIT["kind"], queues=lambda node: next(reports))
        with patch.object(broker.time, "sleep"):
            self.assertEqual(broker.in_flight(vm, RABBIT, 2), 2)
            with self.assertRaises(RuntimeError):
                broker.in_flight(vm, RABBIT, 2)

    def test_rabbit_waits_for_matching_membership_and_statistics(self):
        names = ["rabbit@n1", "rabbit@n2", "rabbit@n3"]
        row = dict(name="events", type="quorum", state="running", leader=names[1],
                   members=names, online=names[1:], messages_ready=0, messages_unacknowledged=0)
        reports = iter([TimeoutError(), [row | dict(online=names)], [row | dict(leader=names[0])],
                        [row | dict(messages_unacknowledged=1)], [row | dict(messages_ready=1)],
                        [row | dict(leader=names[2])]])

        def queues(node):
            report = next(reports)
            if isinstance(report, Exception):
                raise report
            return report

        vm = Info(kind=RABBIT["kind"], queues=queues)
        with patch.object(broker.time, "sleep"):
            self.assertEqual(broker.check(vm, RABBIT, {2, 3}, drained=True), 3)


class DeliveryTests(unittest.TestCase):
    def test_nats_receipt_requires_same_record_and_successful_ack(self):
        metadata = Info(stream="events", consumer="worker", sequence=Info(stream=7), num_delivered=2)
        record = Info(data=MESSAGE.encode(), metadata=metadata, subject="events",
                      ack_sync=AsyncMock(return_value=Info(headers={"Status": "409"})))
        js = Info(pull_subscribe_bind=AsyncMock(return_value=Info(fetch=AsyncMock(return_value=[record]))))
        nc = Info(jetstream=lambda: js, close=AsyncMock())
        with patch.object(client, "_nats", AsyncMock(return_value=nc)):
            for change in (dict(messageId="c" * 32), dict(recordId="8"), dict(consumer="other")):
                with self.subTest(change=change), self.assertRaises(RuntimeError):
                    with client.Delivery(NATS | change, 1):
                        self.fail("unrelated delivery accepted")
            with client.Delivery(NATS, 1) as delivery:
                self.assertIs(delivery.redelivered, True)
                with self.assertRaises(RuntimeError):
                    delivery.ack()

    def test_amqp_redelivery_is_not_an_ack_until_same_channel_rpc_succeeds(self):
        events = []
        method = Info(delivery_tag=42, redelivered=False)
        props = Info(message_id="b" * 32)

        def rpc(queue, passive):
            events.append(("rpc", queue, passive))
            raise TimeoutError

        @contextmanager
        def channel(config, node):
            yield Info(basic_get=lambda queue, auto_ack: (method, props, MESSAGE.encode()),
                       basic_ack=lambda tag: events.append(("ack", tag)), queue_declare=rpc)

        with patch.object(client, "_amqp", channel):
            with self.assertRaises(RuntimeError):
                with client.Delivery(RABBIT | dict(recordId="c" * 32), 1):
                    self.fail("unrelated delivery accepted")
            with client.Delivery(RABBIT, 1) as first:
                self.assertIs(first.redelivered, False)
            self.assertEqual(events, [])
            method.redelivered = True
            with client.Delivery(RABBIT, 2) as second:
                self.assertIs(second.redelivered, True)
                with self.assertRaises(TimeoutError):
                    second.ack()
            self.assertEqual(events, [("ack", 42), ("rpc", "events", True)])


if __name__ == "__main__":
    unittest.main()
