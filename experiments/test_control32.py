"""Negative controls for the stage 12 measurements."""
import unittest
from copy import deepcopy
from types import SimpleNamespace
from unittest.mock import patch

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

    def test_search_must_prove_the_same_exit_as_build_flow(self):
        case = SimpleNamespace(symbol="Load", guards=[("id == 1 && ready",)], key=("Q.cs", 4, "Load"))
        decision = dict(branches=[], tail={}, sha256="hash", gaps=[])
        item = dict(decision, file="Q.cs", declaration=4, **{"from": case.symbol})
        answer = dict(candidates=[item], status="supported", status_basis="ordered_rule",
                      control=dict(self.data, status="ok", control_dependency_id="exit-a"))
        record = dict(status="ok", branches=[False, True])
        with patch("verify_search33.ask", return_value=(answer, 1)):
            checks.check_search(None, case, decision, record, "exit-a")
            with self.assertRaisesRegex(ValueError, "lost control dependency"):
                checks.check_search(None, case, decision, record, "exit-b")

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
