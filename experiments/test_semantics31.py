"""Negative controls for the frozen denominator, the projections and the replay."""
from hashlib import sha256
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import Mock, patch

import verify_semantics31 as verify


def outcome(kind, line, value):
    action = dict(kind=kind, line=line)
    if value is not None:
        action["value"] = value
    if kind == "return":
        action["value_status"] = "expression" if value else "unknown"
    return action


class FrozenRules(unittest.TestCase):
    def setUp(self):
        self.cases = verify.load_cases()
        self.check = self.cases[0]
        self.watch = next(c for c in self.cases if c.legacy == "equal")
        self.branches = [
            dict(condition="exitCode == RestartRequest.ExitCode && restartMarker",
                 line=28, action=outcome("return", 30, "WatchdogAction.RestartNewVersion")),
            dict(condition="consecutiveCrashes >= maxConsecutiveCrashes",
                 line=33, action=outcome("return", 35, "WatchdogAction.GiveUp")),
        ]
        self.last = dict(kind="action", action=outcome("return", 38, "WatchdogAction.RestartSameVersion"))
        self.throw = dict(condition="card.Revision != revision", line=78,
                          action=outcome("throw", 79, "InvalidOperationException"))

    def test_denominator(self):
        counts = verify.count_cases(self.cases)
        self.assertEqual(counts, dict(declarations=97, conditions=101, actions=107,
                                      throws=24, returns=83, unknown_tails=91))
        with self.assertRaisesRegex(ValueError, "denominator"):
            verify.count_cases(self.cases[:-1])
        with self.assertRaisesRegex(ValueError, "denominator"):
            verify.count_cases([*self.cases[:-1], self.cases[0]])

    def test_throw_cannot_turn_into_return(self):
        tail = dict(kind="normal_end")
        verify.compare(self.check, [self.throw], tail)
        self.throw["action"] = outcome("return", 79, "InvalidOperationException")
        with self.assertRaisesRegex(ValueError, "branches"):
            verify.compare(self.check, [self.throw], tail)

    def test_priority_and_last_action(self):
        verify.compare(self.watch, self.branches, self.last)
        with self.assertRaisesRegex(ValueError, "branches"):
            verify.compare(self.watch, self.branches[::-1], self.last)
        self.last["action"]["value"] = "WatchdogAction.GiveUp"
        with self.assertRaisesRegex(ValueError, "tail"):
            verify.compare(self.watch, self.branches, self.last)

    def test_unknown_does_not_authorize_an_exit(self):
        compute = self.cases[2]
        branches = [dict(condition="messages.Count == 0", line=18,
                         action=dict(kind="return", line=20, value="null", value_status="constant"))]
        verify.compare(compute, branches, dict(kind="unknown", reason="unsupported"))
        for fake in (self.last, dict(kind="normal_end"),
                     dict(kind="action", action=outcome("return", 21, None))):
            with self.subTest(fake=fake), self.assertRaisesRegex(ValueError, "tail"):
                verify.compare(compute, branches, fake)

    def test_refined_tail_requires_specific_line_and_unknown_value(self):
        case = self.cases[15]
        branches = [dict(condition="context.WorkDir is null", line=70,
                         action=outcome("return", 72, "GitToolFormat.NoWorkDir"))]
        tail = dict(kind="action", action=outcome("return", 75, None))
        verify.compare(case, branches, tail)
        with self.assertRaisesRegex(ValueError, "tail"):
            verify.compare(case, branches, dict(kind="unknown", reason="unsupported"))
        for fake in (outcome("return", 74, None), outcome("return", 75, "something")):
            with self.subTest(fake=fake), self.assertRaisesRegex(ValueError, "tail"):
                verify.compare(case, branches, dict(kind="action", action=fake))

    def test_computed_guard_cannot_be_skipped_or_give_an_invented_value(self):
        case = next(c for c in self.cases if c.symbol == verify.EXTRA_GUARD)
        first = dict(condition="number == 0", line=66, action=outcome("return", 68, "profile.ZeroWord"))
        second = dict(condition="number < 0", line=71, action=outcome("return", 73, None))
        tail = dict(kind="action", action=outcome("return", 76, None))
        verify.compare(case, [first, second], tail)
        with self.assertRaisesRegex(ValueError, "branches"):
            verify.compare(case, [first], dict(kind="unknown", reason="unsupported"))
        for bad in ([first], [first, dict(second, line=70)],
                    [first, dict(second, action=outcome("return", 73, "profile.ZeroWord"))],
                    [first, dict(second, action=outcome("return", 74, None))]):
            with self.subTest(bad=bad), self.assertRaises(ValueError):
                verify.compare(case, bad, tail)


class Publication(unittest.TestCase):
    def setUp(self):
        work = tempfile.TemporaryDirectory()
        self.addCleanup(work.cleanup)
        self.root = Path(work.name)
        self.key = "a" * 32
        folder = self.root / ".codewaymark/scenarios"
        self.base = folder / "generations" / self.key
        self.base.mkdir(parents=True)
        self.path = f".codewaymark/scenarios/{self.key}.md"
        self.query = dict(file="probe.py", line=1, symbol="decide", max_hops=1,
                          include_outcomes=True, behavior_version=2)
        self.doc = dict(rows=[dict(kind="decision")], stale=False, incomplete=True)
        active = dict(slot=1)
        for suffix, data in [("md", b"active"), ("json", json.dumps(self.doc).encode())]:
            (self.base / ("1." + suffix)).write_bytes(data)
            active[suffix + "_sha256"] = sha256(data).hexdigest()
        spec = dict(query=self.query, active=active, stale=False, pending=False)
        self.registry = folder / "registry.json"
        self.registry.write_text(json.dumps(dict(documents={self.key: spec})))
        (self.root / self.path).write_text("stale mirror")

    def test_active_pair_only(self):
        self.assertEqual(verify.read_active(self.root, self.path, self.query), (self.doc, "active"))
        for suffix in ("md", "json"):
            path = self.base / ("1." + suffix)
            original = path.read_bytes()
            path.write_bytes(b"corrupt")
            with self.subTest(suffix=suffix), self.assertRaisesRegex(ValueError, "hash"):
                verify.read_active(self.root, self.path, self.query)
            path.write_bytes(original)

    def test_wrong_version_rejected(self):
        with self.assertRaisesRegex(ValueError, "query"):
            verify.read_active(self.root, self.path, dict(self.query, behavior_version=1))

    def test_change_during_read_rejected(self):
        read = Path.read_bytes
        registry = json.loads(read(self.registry))

        def change_pointer(path):
            payload = read(path)
            if path == self.registry:
                registry["documents"][self.key]["active"]["slot"] = 0
                path.write_text(json.dumps(registry))
            return payload

        with patch.object(Path, "read_bytes", change_pointer), self.assertRaisesRegex(ValueError, "pointer"):
            verify.read_active(self.root, self.path, self.query)

    def test_pages_complete_even_when_rank_differs(self):
        first = dict(document=self.path, snapshot="abc", total=2, incomplete=True,
                     rows=[dict(kind="entry", id="a")], next_cursor="abc.1")
        last = dict(first, rows=[dict(kind="decision", id="b")], next_cursor=None)
        client = Mock(root=self.root)
        client.send.side_effect = [dict(structuredContent=page) for page in [first, last]]
        page = verify.read_pages(client, self.query)
        self.assertEqual([r["kind"] for r in page["rows"]], ["entry", "decision"])
        self.assertEqual(client.send.call_args.args[1]["arguments"]["cursor"], "abc.1")
        verify.match_rows(page, dict(self.doc, rows=[dict(kind="decision"), dict(kind="entry")]))
        with self.assertRaisesRegex(ValueError, "rows"):
            verify.match_rows(page, self.doc)
        for bad in [dict(first, next_cursor=None), first, dict(last, snapshot="new")]:
            with self.subTest(bad=bad), self.assertRaises(ValueError):
                client.send.side_effect = [dict(structuredContent=p) for p in (first, bad)]
                verify.read_pages(client, self.query)


class Projections(unittest.TestCase):
    def test_exact_source_span_and_first_match_chain(self):
        source = b"def size(n):\n    if n < 0: return 7\n    n += 1\n    return n\n"
        case = verify.Case("fixture", "probe.py", 1, "size", (("n < 0", "return", "7"),), "unknown", "")
        branch = dict(condition="n < 0", line=2, range=dict(start_byte=20, end_byte=25),
                      action=dict(kind="return", line=2, value="7", value_status="constant",
                                  range=dict(start_byte=27, end_byte=35)),
                      scope=dict(kind="callable", range=dict(start_byte=17, end_byte=60)),
                      strength="syntax", assumptions=["tests_complete_normally"], gaps=[],
                      previous_false=[], claim_id="a"*64, claim_version="b"*64,
                      basis=dict(source="Tree-sitter", range=dict(start_byte=20, end_byte=35)))
        data = dict(schema=2, sha256=sha256(source).hexdigest(), gaps=["unsupported"], branches=[branch],
                    tail=dict(kind="unknown", reason="unsupported", previous_false=["a"*64], gaps=["unsupported"]))
        page = dict(behavior_version=2, incomplete=True,
                    incomplete_reasons=dict(analysis=["unsupported"], observations=[]))
        verify.check_source(case, data, source)
        verify.check_claims(data, page)
        branch["action"]["value_status"] = "expression"
        with self.assertRaisesRegex(ValueError, "status"):
            verify.check_source(case, data, source)
        branch["action"]["value_status"] = "constant"
        branch["range"]["start_byte"] += 1
        with self.assertRaisesRegex(ValueError, "guard"):
            verify.check_source(case, data, source)
        data["tail"]["previous_false"].clear()
        with self.assertRaisesRegex(ValueError, "priority"):
            verify.check_claims(data, page)

    def test_graph_outline_and_markdown_are_independent_gates(self):
        case = verify.Case("fixture", "probe.py", 1, "guarded", (("n < 0", "return", "7"),), "unknown", "")
        data = dict(branches=[dict(condition="n < 0", line=2,
                                   action=dict(kind="return", line=3, value="7", value_status="constant"))],
                    tail=dict(kind="unknown", reason="unsupported"))
        outline = """### Правила · 1 из 1
- `guarded` [`probe.py:1`](../probe.py#L1) · `n < 0 → 7 · продолжение неизвестно`
  - Условия и исходы — [`probe.py:2`](../probe.py#L2) · [`probe.py:3`](../probe.py#L3)
"""
        md = """### `guarded` · `probe.py:1` · `Tree-sitter`

- Если `n < 0` (стр. 2), вернуть `7` (стр. 3).
- Иначе продолжение неизвестно.
"""
        label = "guarded → n < 0 → вернуть 7 · продолжение неизвестно"
        def verify_all(text, document, graph):
            verify.check_text(case, data, verify.parse_outline(text)[case.key], document, graph)

        verify_all(outline, md, label)
        for bad in [(outline.replace("→ 7", "→ 8"), md, label),
                    (outline.replace("#L3", "#L4"), md, label),
                    (outline, md.replace("вернуть", "выбросить"), label),
                    (outline, md.replace("`7`", "`77`"), label),
                    (outline, md.replace("стр. 3", "стр. 2"), label),
                    (outline, md.replace("продолжение неизвестно", "вернуть 1"), label),
                    (outline, md, label.replace("n < 0", "n > 0"))]:
            with self.subTest(bad=bad), self.assertRaises(ValueError):
                verify_all(*bad)


class IndependentInputs(unittest.TestCase):
    def test_extremes_and_throw_before_return(self):
        self.assertEqual(verify.score(verify.throws_first, -(2**63), ("return", "7")), "incorrect")
        self.assertEqual(verify.score(verify.throws_first, 0, ("throw", "ValueError")), "correct")
        self.assertEqual(verify.score(verify.nested, 0, ("return", "0")), "incorrect")
        self.assertEqual(verify.score(verify.nested, 2**63-1, ("unknown", None)), "unknown")

    def test_control_labels_distinguish_partial_and_missing_results(self):
        self.assertEqual(verify.score(verify.computed, 0, ("return", None)), "partial")
        self.assertEqual(verify.score(verify.computed, 0, ("return", "0")), "incorrect")
        self.assertEqual(verify.score(verify.guarded, 0, ("unknown", None)), "unknown")
        self.assertEqual(verify.score(verify.guarded, 0, ("return", "1")), "incorrect")
        self.assertEqual(verify.score(verify.priority, -1, ("return", "7")), "correct")
        self.assertEqual(verify.score(verify.reordered, -1, ("return", "7")), "incorrect")

    def test_overlap_selects_first_even_when_later_guard_is_true(self):
        first = dict(condition="n < 0", action=dict(kind="return", value="7"))
        second = dict(condition="n <= 0", action=dict(kind="return", value="11"))
        data = dict(branches=[first, second], tail=dict(kind="action", action=dict(kind="return", value="13")))
        self.assertEqual([verify.predict(data, n) for n in (-1, 0, 1)],
                         [("return", "7"), ("return", "11"), ("return", "13")])
        data["branches"].reverse()
        self.assertEqual(verify.predict(data, -1), ("return", "11"))

    def test_throw_and_unknown(self):
        data = dict(branches=[dict(condition="n < 0", action=dict(kind="throw", value="ValueError"))],
                    tail=dict(kind="unknown", reason="unsupported"))
        self.assertEqual(verify.predict(data, -1), ("throw", "ValueError"))
        self.assertEqual(verify.predict(data, 0), ("unknown", None))
