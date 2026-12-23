"""Negative controls for the stage 15 measurement, without Docker."""
import unittest
from unittest.mock import Mock, patch

import verify_delivery35 as verify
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

    def test_delivery_cannot_borrow_a_different_publication_link(self):
        source = verify.span()
        other = verify.span()
        wrong = verify.span(other["traceId"], other["spanId"])
        with self.assertRaisesRegex(AssertionError, "publication"):
            verify.check_link(source, wrong)
        verify.check_link(source, verify.span(source["traceId"], source["spanId"]))

    def test_report_counts_are_read_from_effect_rows(self):
        conn = Mock()
        event = ("a", "race", 1)
        conn.execute.return_value.fetchall.side_effect = [[event, event], [event]]
        conn.execute.return_value.fetchone.return_value = (0,)
        self.assertEqual(verify.check_effects(conn, "sender", [event, event]), {event: 2})

    def test_recovery_includes_readback_before_retry(self):
        stand = Mock()
        stand.recovery = {}
        with patch.object(verify.time, "monotonic", return_value=200):
            with self.assertRaisesRegex(TimeoutError, "indeterminate"):
                verify.recover(stand, "after_commit", [], ("a", "after_commit", 3), start=79)
        stand.deliver.assert_not_called()


if __name__ == "__main__":
    unittest.main()
