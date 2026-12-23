import os
import subprocess
import unittest
from unittest.mock import patch

if __package__:
    from .redis30 import RedisBroker
else:
    from redis30 import RedisBroker


class BrokerTests(unittest.TestCase):
    def test_wait_for_redis_before_creating_the_group_once(self):
        broker = RedisBroker("sha256:" + "a" * 64)
        docker = RedisBroker.__module__ + "._docker"
        with patch(docker, side_effect=["id", "127.0.0.1:1234", ""]), patch.object(
            broker, "_query", side_effect=[subprocess.CalledProcessError(1, ["redis-cli"]), "PONG", "OK"]
        ) as query:
            with broker:
                self.assertEqual([call.args[0] for call in query.call_args_list], ["PING", "PING", "XGROUP"])

    def test_requires_an_explicit_image(self):
        with self.assertRaises(ValueError):
            RedisBroker("redis:latest")

    def test_group_progress_requires_two_consumers_and_no_pending_messages(self):
        broker = RedisBroker("sha256:" + "a" * 64)
        group = {"name": broker.group_id, "consumers": 2, "pending": 0, "entries-read": 6, "lag": 0}
        for bad in ({"consumers": 1}, {"pending": 1}, {"lag": 1}, {"entries-read": 5}, {"name": "other"}):
            with patch.object(broker, "_query", side_effect=[6, [{**group, **bad}]]):
                with self.assertRaises(RuntimeError):
                    broker.verify()

    @unittest.skipUnless(os.environ.get("REDIS_IMAGE"), "requires a disposable Redis container")
    def test_empty_broker_does_not_confirm_progress_and_is_removed_on_error(self):
        broker = RedisBroker(os.environ["REDIS_IMAGE"])
        with self.assertRaisesRegex(RuntimeError, "progress"):
            with broker:
                self.assertGreater(broker.port, 0)
                self.assertEqual(broker._query("XLEN", broker.queue_id), 0)
                broker.verify()
        self.assertIsNone(broker.container)
