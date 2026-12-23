"""Negative controls for the live-session gates, separate from the real stdio replay."""
import unittest

import verify_refactor31 as migration
import verify_workday31 as live


class LiveSession(unittest.TestCase):
    def test_file_name_and_comment_are_not_rule_evidence(self):
        comment = f"{live.RETRY}:16: // Обычный 429 может прийти уже от движка."
        self.assertEqual(live.search_ranks(comment, live.RETRY, ("429",)), (1, None))
        declaration = f"{live.WATCH}:12 WatchdogAction::GiveUp"
        rule = f"{live.WATCH}:28 [rule] decide · a → b · c → d"
        answer = "\n\n".join([declaration, rule])
        self.assertEqual(live.search_ranks(answer, live.WATCH, ("a → b", "c → d")), (1, 2))
        self.assertEqual(live.search_ranks(answer, live.WATCH, ("c → d", "a → b")), (1, None))
        self.assertEqual(live.search_ranks(answer, live.RETRY, ("c → d",)), (None, None))

    def test_rule_must_be_in_one_hit_among_the_first_five(self):
        first = f"{live.WATCH}:28 [rule] a → b"
        second = f"{live.WATCH}:33 [rule] c → d"
        combined = f"{live.WATCH}:28 [rule] a → b · c → d"
        markers = ("a → b", "c → d")
        for rank, expected in ((4, (1, 5)), (5, (1, None))):
            answer = "\n\n".join(([first, second] * 3)[:rank] + [combined])
            self.assertEqual(live.search_ranks(answer, live.WATCH, markers), expected)

    def test_search_does_not_pass_when_known_hits_are_missing(self):
        for ranks in ([], [None]*4, [1, 2, None, 2], [1, None, 1, 6]):
            with self.subTest(ranks=ranks), self.assertRaises(ValueError):
                live.check_search(ranks)
        self.assertEqual(live.check_search([1, None, 1, 2]), 3)
        self.assertEqual(live.check_search([1, 1, 1, 2]), 4)

    def test_stale_gap_is_not_an_editor_update(self):
        gap = dict(kind="rule_gap", data={})
        self.assertFalse(live.updated_gap(gap, True, "old", "new", ""))
        self.assertFalse(live.updated_gap(gap, False, "new", "new", ""))
        self.assertFalse(live.updated_gap(gap, True, "new", "new", live.STRICT))
        self.assertTrue(live.updated_gap(gap, True, "new", "new", ""))

    def test_unknown_continuation_does_not_disappear_in_a_hash_comparison(self):
        before = dict(branches=[], tail=dict(kind="unknown", reason="unsupported", gaps=["unsupported"]))
        after = dict(branches=[], tail=dict(kind="unknown", reason="guard_limit", gaps=["guard_limit"]))
        self.assertEqual(migration.claims(before), migration.claims(after))
        self.assertNotEqual(migration.meaning(before), migration.meaning(after))

    def test_only_coordinates_may_shift(self):
        old = dict(branches=[dict(condition="n < 0", line=2, range=dict(start_byte=3, end_byte=8))],
                   tail=dict(kind="normal_end", line=3))
        moved = dict(branches=[dict(condition="n < 0", line=8, range=dict(start_byte=18, end_byte=23))],
                     tail=dict(kind="normal_end", line=9))
        self.assertEqual(migration.meaning(old), migration.meaning(moved))
        moved["branches"][0]["condition"] = "n <= 0"
        self.assertNotEqual(migration.meaning(old), migration.meaning(moved))
