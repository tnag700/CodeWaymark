"""Negative controls for the live callback evidence gate."""
import unittest

from verify_callbacks33 import check_callback, check_gaps


class CallbackEvidence(unittest.TestCase):
    def setUp(self):
        self.body = "void Run() {\r\n    /* 💽 */ Task.Run(async () => await Process());\r\n}"
        start = self.body.index("async")
        end = self.body.index(");")
        offset = lambda n: len(self.body[:n].encode("utf-16-le")) // 2
        self.site = dict(id="id1", owner="Jobs::Run", declaration=1, span=[offset(start), offset(end)],
                         line=2, column=offset(start) - offset(self.body.index("    ")) + 1,
                         site=2, kind="task_run", executor="Task.Run", task_awaited=False, awaited=True)

    def verify(self, site):
        return check_callback(self.body, site, owner="Run", declaration=1,
                              site=2, text="async () => await Process()", awaited=True)

    def test_utf16_range_owner_and_independent_await_flags(self):
        self.verify(self.site)
        for key, value in (("span", [self.site["span"][0] - 1, self.site["span"][1]]),
                           ("column", self.site["column"] - 1), ("owner", "<anonymous>"),
                           ("declaration", 2), ("task_awaited", True), ("awaited", False), ("id", "")):
            with self.subTest(key=key), self.assertRaises(ValueError):
                self.verify(dict(self.site, **{key: value}))

    def test_partial_analysis_cannot_claim_completeness(self):
        page = dict(callback_gaps=[dict(kind="unlinked_lambda", file="a.cs", line=3, owner="Run")],
                    semantic_coverage="partial", incomplete=True)
        check_gaps(page)
        for key, value in (("incomplete", False), ("semantic_coverage", "full"), ("callback_gaps", [{}])):
            with self.subTest(key=key), self.assertRaises(ValueError):
                check_gaps(dict(page, **{key: value}))
