import os
import unittest
from unittest.mock import patch

from . import cluster30 as cluster


class ClusterTest(unittest.TestCase):
    @unittest.skipUnless(os.environ.get("NATS_IMAGE"), "set NATS_IMAGE")
    def test_partition_and_pause_keep_all_three_nodes_alive_and_rejoin(self):
        with cluster.Cluster(os.environ["NATS_IMAGE"]) as broker:
            nodes = {1, 2, 3}
            for i in nodes:
                broker.start(i, [4222])
            self.assertEqual(broker.connected(), nodes)
            with self.assertRaises(KeyError):
                broker.disconnect(4)
            broker.disconnect(1)
            self.assertEqual(broker.connected(), {2, 3})
            broker.pause(3)
            self.assertEqual(broker.paused(), {3})
            self.assertEqual(broker.running(), nodes)
            broker.resume(3)
            broker.connect(1)
            self.assertEqual(broker.connected(), nodes)
            self.assertEqual(broker.paused(), set())
            self.assertEqual(broker.running(), nodes)

    def test_scoped_cleanup_if_start_interrupted(self):
        image = "sha256:" + "1" * 64
        with self.assertRaises(ValueError):
            cluster.Cluster("redis:latest")
        broker = cluster.Cluster(image)
        network, container = "2" * 64, "3" * 64
        def docker(*args, **kwargs):
            if args[:2] == ("network", "create"):
                return network
            if args[0] == "run":
                self.assertIn("127.0.0.1::4222", args)
                self.assertIn("--pull=never", args)
                raise KeyboardInterrupt
            if args[0] == "ps":
                self.assertIn("label=" + broker.label, args)
                return container
            return ""
        with patch.object(cluster, "_docker", side_effect=docker) as cli:
            with self.assertRaises(KeyboardInterrupt), broker:
                broker.start(1, [4222])
        cli.assert_any_call("rm", "--force", container)
        cli.assert_any_call("network", "rm", network)

    @unittest.skipUnless(os.environ.get("NATS_IMAGE"), "set NATS_IMAGE")
    def test_only_own_node_can_be_stopped(self):
        with cluster.Cluster(os.environ["NATS_IMAGE"]) as broker:
            broker.start(1, [4222])
            self.assertGreater(broker.port(1, 4222), 0)
            self.assertEqual(broker.running(), {1})
            with self.assertRaises(KeyError):
                broker.kill(2)
            broker.kill(1)
            self.assertEqual(broker.running(), set())
