"""Negative controls for the stage 15 measurement, without Docker."""
import unittest
from unittest.mock import patch

from verify_delivery35 import compare, remaining


class OracleTests(unittest.TestCase):
    def test_equal_totals_can_hide_a_duplicate_and_a_missing_subscriber(self):
        a, b = ("a", "race", 1), ("b", "race", 1)
        with self.assertRaisesRegex(AssertionError, "receiver"):
            compare("receiver", [a, b], [a, a])
        with self.assertRaisesRegex(AssertionError, "sender"):
            compare("sender", [a], [("a", "race", 2)])
        compare("split", [a, a], [a, a])
        compare("sender", [a, b], [b, a])

    def test_late_success_is_indeterminate(self):
        with patch("verify_delivery35.time.monotonic", return_value=125.0):
            self.assertEqual(remaining(126.0), 1.0)
            for deadline in (124.9, 125.0):
                with self.assertRaisesRegex(TimeoutError, "indeterminate"):
                    remaining(deadline)


if __name__ == "__main__":
    unittest.main()
