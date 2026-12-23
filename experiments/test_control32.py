"""Negative controls for the stage 12 measurements."""
import unittest
from copy import deepcopy

from verify_control32 import check_grid, grid, polarities
import verify_rules32 as checks


class ExitProof(unittest.TestCase):
    def setUp(self):
        self.data = dict(condition=dict(text="ready"), required_before=[dict(text="id == 1", value=True)],
                         branches=[dict(value=True, current_iteration=True),
                                   dict(value=False, current_iteration=False)])

    def test_requires_all_parts_of_the_frozen_guard(self):
        checks.check_guard("id==1 && ready", self.data)
        for previous in [[], [dict(text="id == 2", value=True)], [dict(text="id == 1", value=False)]]:
            with self.subTest(previous=previous), self.assertRaises(ValueError):
                checks.check_guard("id==1 && ready", dict(self.data, required_before=previous))

    def test_swapping_polarity_fails(self):
        for branch in self.data["branches"]:
            branch["current_iteration"] = not branch["current_iteration"]
        with self.assertRaises(ValueError):
            checks.check_guard("id==1 && ready", self.data)

    def test_non_boolean_membership_and_missing_or_duplicate_evidence_fail(self):
        valid = self.data["branches"]
        for broken in [valid[:1], valid * 2, valid[:1] * 2, [dict(valid[0], value=1), valid[1]],
                       [valid[0], dict(valid[1], current_iteration=True)]]:
            with self.subTest(broken=broken), self.assertRaises(ValueError):
                polarities(dict(branches=broken))

    def test_count_is_not_identity(self):
        answers = [[[v for v in q if v not in set(h)], [v for v in q if v in set(h)]] for h, q in grid()]
        tables = dict(cs=dict(Normal=[True, False], Inverted=[False, True]),
                      py=dict(Normal=[True, False], Inverted=[False, True]))
        check_grid(answers, answers, tables)
        altered = deepcopy(answers)
        altered[1][0][0] = 9
        with self.assertRaises(ValueError):
            check_grid(answers, altered, tables)
        tables["cs"]["Normal"].reverse()
        with self.assertRaises(ValueError):
            check_grid(answers, answers, tables)
