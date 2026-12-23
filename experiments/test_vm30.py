import os
import unittest
from unittest.mock import patch

from .vm30 import Machines, cohort


class HostFailure(unittest.TestCase):
    def test_three_listeners_do_not_imply_a_rabbit_cluster(self):
        vm = Machines("sha256:" + "1" * 64, "rabbitmq_quorum")
        with patch.object(vm, "_control", return_value={"running_nodes": ["rabbit@n1"]}):
            self.assertFalse(vm.joined())
        with patch.object(vm, "_control", return_value={"running_nodes": ["rabbit@n2", "rabbit@n1", "rabbit@n3"]}):
            self.assertTrue(vm.joined())

    def test_missing_or_reused_boot_id_cannot_prove_host_loss(self):
        before = ["alpha", "bravo", "charlie"]
        self.assertEqual(cohort(before, ["alpha", None, "charlie"], 2), {1, 3})
        for invalid in [before, ["alpha", "", "charlie"], [None, None, "charlie"],
                        ["bravo", None, "charlie"], ["alpha", None, "other"]]:
            with self.assertRaises(RuntimeError):
                cohort(before, invalid, 2)
        with self.assertRaises(RuntimeError):
            cohort(["a", "a", "c"], ["a", None, "c"], 2)

    @unittest.skipUnless(os.environ.get("GW_VM_IMAGE"), "set GW_VM_IMAGE for Linux guests")
    def test_abrupt_shutdown_preserves_the_other_two_kernels(self):
        with Machines(os.environ["GW_VM_IMAGE"], "nats_jetstream") as vm:
            before = vm.boots()
            self.assertEqual(len(set(before)), 3)
            self.assertEqual(vm.power_off(2), before)
            self.assertEqual(cohort(before, vm.boots(), 2), {1, 3})
            with self.assertRaises(RuntimeError):
                vm.power_off(1)
