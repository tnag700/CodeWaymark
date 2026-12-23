"""A nearby line, wrong outcome or hint must not count as a supported explanation."""
import unittest

from verify_search33 import grade, location, summarize


class Grade(unittest.TestCase):
    def setUp(self):
        self.row = dict(id="1", group="cross", file="price.py", first="5", last="6",
                        condition="n <= 0", consequence="False", caller_file="shop.py", caller_line="9")
        self.rule = dict(file="price.py", branches=[
            dict(line=5, condition="n <= 0", action=dict(kind="return", line=6, value="False", value_status="constant"))],
            callers=[dict(file="shop.py", line=9)])
        self.answer = dict(status="supported", status_basis="ordered_rule", candidates=[self.rule])

    def test_pair_requires_same_guard_both_lines_and_actual_caller(self):
        self.assertEqual(grade(self.row, self.answer)["first"], True)
        for key, wrong in [("line", 10), ("value", "True"), ("kind", "throw")]:
            with self.subTest(key=key):
                action = self.rule["branches"][0]["action"]
                original = action[key]
                action[key] = wrong
                self.assertTrue(grade(self.row, self.answer)["false_answer"])
                action[key] = original
        self.rule["callers"][0]["line"] = 10
        self.assertTrue(grade(self.row, self.answer)["false_answer"])

    def test_rejects_duplicate_wrong_priority_or_unknown_value(self):
        branches = self.rule["branches"]
        first = branches[0]
        for line in (3, 5):
            branches.insert(0, dict(first, line=line, condition="n > 0"))
            self.assertTrue(grade(self.row, self.answer)["false_answer"])
            branches.pop(0)
        first["action"]["value_status"] = "unknown"
        self.assertTrue(grade(self.row, self.answer)["false_answer"])

    def test_abstention_is_separate_from_ranking(self):
        self.answer["status"] = "insufficient_evidence"
        with self.assertRaises(ValueError):
            grade(self.row, self.answer)
        self.answer["reason"] = "ambiguous"
        result = grade(self.row, self.answer)
        self.assertEqual(result["rank"], 1)
        self.assertFalse(result["first"])
        self.assertEqual(summarize([result])["refused"], 1)
        negative = dict(group="negative", id="n")
        with self.assertRaises(ValueError):
            grade(negative, self.answer)
        self.answer["reason"] = "requires_external_evidence"
        self.assertFalse(grade(negative, self.answer)["false_answer"])

    def test_unsupported_claim_is_an_error_even_when_named(self):
        self.assertTrue(grade(dict(group="negative", id="n"), self.answer)["false_answer"])

    def test_only_first_five_fragment_headers_count(self):
        row = dict(expected_file="a.rs", first="3", last="7")
        self.assertIsNone(location(row, "b.rs:2: a.rs:3\n\na.rs:8: elsewhere"))
        self.assertIsNone(location(row, "x.rs:4\n\n" * 5 + "a.rs:5"))
        self.assertEqual(location(row, "a.rs:7: found"), 1)
