"""Controls for the two-revision CodeWaymark replay."""
from hashlib import sha256
import json
from pathlib import Path
import tempfile
import unittest

import verify_refactor31 as replay
from verify_semantics31 import CHECK_REVISION, load_cases


class Identity(unittest.TestCase):
    def test_pinned_declarations_do_not_follow_removed_names(self):
        cases = [c for c in load_cases() if c.project == "qs"]
        missing = [c for c in cases if replay.target(c) is None]
        moved = [c for c in cases if replay.target(c) not in (None, c)]
        self.assertEqual(len(cases), 29)
        self.assertEqual(len(missing), 7)
        self.assertIn(CHECK_REVISION, {c.symbol for c in missing})
        self.assertEqual(len(moved), 6)
        self.assertEqual([(c.line, replay.target(c).line) for c in moved if c.symbol.endswith("::RestoreSessions")],
                         [(2419, 2123)])

    def test_same_line_and_name_cannot_mask_changed_overload(self):
        case = load_cases()[1]
        signature = "AgentDraftStore.CleanupStale(System.String,System.TimeSpan)"
        symbol = dict(kind="method", name=case.symbol, line=case.line, signature="agentId,ttl",
                      symbol_id="local:M:" + signature)
        card = dict(analyzer="Roslyn", path=case.file, symbols=[symbol])
        binding = dict(qualified=case.symbol, file=case.file, kind="method",
                       signature=sha256(signature.encode()).hexdigest())
        replay.check_identity(case, binding, card)
        symbol["symbol_id"] = "local:M:AgentDraftStore.CleanupStale(System.String,System.Int32)"
        with self.assertRaisesRegex(ValueError, "signature"):
            replay.check_identity(case, binding, card)
        symbol["symbol_id"] = "local:M:" + signature
        card["symbols"].append(dict(symbol, line=999))
        with self.assertRaisesRegex(ValueError, "ambiguous"):
            replay.check_identity(case, binding, card)

    def test_stale_is_empty_and_has_no_candidate(self):
        doc = dict(rows=[], stale=True, incomplete=True, candidates=[], reason="removed",
                   incomplete_reasons=dict(analysis=["stale_binding"], observations=[]))
        text = "Устарел. Проверьте точку входа.\nremoved"
        replay.check_removed(doc, text)
        for change in (dict(stale=False), dict(incomplete=False), dict(rows=[dict(kind="decision")]),
                       dict(candidates=[76]), dict(observations=[dict(kind="observed_outcome")])):
            with self.subTest(change=change), self.assertRaises(ValueError):
                replay.check_removed(dict(doc, **change), text)
        with self.assertRaises(ValueError):
            replay.check_removed(doc, text + "\n- Если здесь осталось старое правило")


class Publication(unittest.TestCase):
    def test_active_pair_and_mirrors_are_independently_required(self):
        with tempfile.TemporaryDirectory() as work:
            folder = Path(work)
            key = "a"*32
            base = folder / "generations" / key
            base.mkdir(parents=True)
            active = dict(slot=1)
            contents = {"json": b'{"rows":[]}', "md": b"rendered"}
            files = {}
            for ext, data in contents.items():
                active[ext + "_sha256"] = sha256(data).hexdigest()
                for path in (base / ("1." + ext), folder / (key + "." + ext)):
                    path.write_bytes(data)
                    files[path] = data
            self.assertEqual(replay.read_pair(folder, key, active), (dict(rows=[]), "rendered"))
            for file, data in files.items():
                file.write_bytes(b"old")
                with self.subTest(file=file.name), self.assertRaises(ValueError):
                    replay.read_pair(folder, key, active)
                file.write_bytes(data)
            for ext in contents:
                with self.subTest(ext=ext), self.assertRaises(ValueError):
                    replay.read_pair(folder, key, dict(active, **{ext + "_sha256": "0"*64}))

    def test_swap_only_the_disposable_source_tree(self):
        with tempfile.TemporaryDirectory() as work:
            folder = Path(work).resolve()
            root = folder / "project"
            for name in ("before", "after"):
                source = folder / name / "src"
                source.mkdir(parents=True)
                (source / "version").write_text(name)
            root.mkdir()
            replay.install_source(folder, "before")
            registry = root / ".codewaymark/scenarios/registry.json"
            registry.parent.mkdir(parents=True)
            registry.write_text(json.dumps({"documents": {}}))
            with self.assertRaises(ValueError):
                replay.install_source(folder, "../after")
            replay.install_source(folder, "after")
            self.assertEqual((root / "src/version").read_text(), "after")
            self.assertEqual(json.loads(registry.read_bytes()), {"documents": {}})
            self.assertEqual((folder / "before/src/version").read_text(), "before")
