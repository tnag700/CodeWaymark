import subprocess
import sys
import tempfile
import unittest
from unittest.mock import Mock, patch
from pathlib import Path

if __package__:
    from .catalog30 import require_rust_revision
    from .snapshot30 import export_snapshot, finish_snapshot
else:
    from catalog30 import require_rust_revision
    from snapshot30 import export_snapshot, finish_snapshot


class CleanupTests(unittest.TestCase):
    @patch("time.sleep")
    def test_directory_still_nonempty_after_client_exit_has_bounded_retries(self, sleep):
        busy = OSError("directory not empty")
        busy.winerror = 145
        temp = Mock()
        temp.cleanup.side_effect = [busy, None]
        finish_snapshot(temp)
        self.assertEqual(temp.cleanup.call_count, 2)
        sleep.assert_called_once()
        temp.cleanup.side_effect = busy
        with self.assertRaises(OSError):
            finish_snapshot(temp)
        self.assertEqual(temp.cleanup.call_count, 9)

    @patch("time.sleep")
    def test_transient_windows_share_violation_is_retried_but_access_denied_is_not(self, sleep):
        busy = PermissionError()
        busy.winerror = 32
        temp = Mock()
        temp.cleanup.side_effect = [busy, None]
        finish_snapshot(temp)
        self.assertEqual(temp.cleanup.call_count, 2)
        sleep.assert_called_once()
        temp.cleanup.side_effect = PermissionError("access denied")
        with self.assertRaises(PermissionError):
            finish_snapshot(temp)
        self.assertEqual(temp.cleanup.call_count, 3)
        temp.cleanup.side_effect = busy
        with self.assertRaises(PermissionError):
            finish_snapshot(temp)
        self.assertLess(temp.cleanup.call_count, 15)


class SnapshotTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        root = Path(temp.name)
        self.repo, self.dest = root / "repo", root / "snapshot"
        self.repo.mkdir()
        self.git("init", "-q")

    def git(self, *args, data=b""):
        return subprocess.check_output(["git", "-C", self.repo, *args], input=data).strip()

    def revision(self, files):
        for path, (mode, body) in files.items():
            oid = body if mode == "160000" else self.git("hash-object", "-w", "--stdin", data=body)
            self.git("update-index", "--add", "--cacheinfo", mode, oid.decode(), path)
        return self.commit_tree(self.git("write-tree"))

    def commit_tree(self, tree):
        author = b"Local Test <local@example.invalid> 1234567890 +0000"
        commit = b"tree " + tree + b"\nauthor " + author + b"\ncommitter " + author + b"\n\ntest\n"
        return self.git("hash-object", "-w", "-t", "commit", "--stdin", data=commit).decode()

    def test_rust_archive_must_contain_the_exact_commit(self):
        tree = self.git("write-tree")
        revision = self.commit_tree(tree)
        require_rust_revision(self.repo, revision)
        for unavailable in (tree.decode(), "f" * len(revision)):
            with self.subTest(unavailable=unavailable), self.assertRaisesRegex(ValueError, "--rust-repo"):
                require_rust_revision(self.repo, unavailable)

    def test_includes_hidden_and_export_ignored_raw_blobs_from_the_requested_commit(self):
        files = {
            ".gitattributes": ("100644", b"private/ export-ignore\n*.txt export-subst\n"),
            "private/.hidden": ("100644", b"\x00\xff\n"),
            "src/тест 1.txt": ("100755", b"$Format:%H$\r\n"),
            "empty": ("100644", b""),
        }
        sha = self.revision(files)
        (self.repo / "empty").write_bytes(b"dirty")
        self.revision({"extra": ("100644", b"later")})
        self.assertNotIn(b"private/.hidden", self.git("archive", "--format=tar", sha))
        self.assertEqual(export_snapshot(self.repo, sha, self.dest), len(files))
        contents = {p.relative_to(self.dest).as_posix(): p.read_bytes()
                    for p in self.dest.rglob("*") if p.is_file()}
        self.assertEqual(contents, {name: data for name, (_, data) in files.items()})

    def test_rejects_an_existing_destination_and_non_commit_revisions(self):
        sha = self.revision({"a": ("100644", b"one")})
        self.dest.mkdir()
        with self.assertRaises(FileExistsError):
            export_snapshot(self.repo, sha, self.dest)
        for revision in ["HEAD", sha[:12], self.git("write-tree").decode()]:
            with self.subTest(revision=revision), self.assertRaises(ValueError):
                export_snapshot(self.repo, revision, self.dest / "new")
        self.assertEqual(list(self.dest.iterdir()), [])

    def test_refuses_links_submodules_and_lfs_without_partial_output(self):
        base = self.revision({"a": ("100644", b"one")})
        for mode, body, problem in [
            ("120000", b"../repo/a", "symlink"),
            ("160000", base.encode(), "submodule"),
            ("100644", b"version https://git-lfs.github.com/spec/v1\noid sha256:" + b"a"*64 + b"\nsize 4\n", "LFS"),
        ]:
            with self.subTest(problem=problem):
                sha = self.revision({"z": (mode, body)})
                with self.assertRaisesRegex(ValueError, problem):
                    export_snapshot(self.repo, sha, self.dest)
                self.assertFalse(self.dest.exists())

    def test_source_only_keeps_git_paths_and_still_rejects_source_links(self):
        sha = self.revision({"src/a.py": ("100644", b"pass"), "tests/link": ("120000", b"../src")})
        self.assertEqual(export_snapshot(self.repo, sha, self.dest, src_only=True), 1)
        self.assertEqual((self.dest / "src/a.py").read_bytes(), b"pass")
        sha = self.revision({"src/link": ("120000", b"../tests")})
        with self.assertRaisesRegex(ValueError, "symlink"):
            export_snapshot(self.repo, sha, self.dest.parent / "other", src_only=True)

    def test_refuses_paths_outside_the_snapshot(self):
        blob = self.git("hash-object", "-w", "--stdin", data=b"outside")
        raw = b"100644 ../outside\0" + bytes.fromhex(blob.decode())
        tree = self.git("hash-object", "-w", "-t", "tree", "--literally", "--stdin", data=raw)
        sha = self.commit_tree(tree)
        with self.assertRaisesRegex(ValueError, "Unsafe"):
            export_snapshot(self.repo, sha, self.dest)
        self.assertFalse((self.dest.parent / "outside").exists())
        self.assertFalse(self.dest.exists())

    def test_cli_prints_verified_count(self):
        sha = self.revision({"a": ("100644", b"one")})
        result = subprocess.check_output([sys.executable, "-B", Path(__file__).with_name("snapshot30.py"),
                                          self.repo, sha, self.dest], text=True)
        self.assertEqual(result.strip(), "1")
        self.assertEqual((self.dest / "a").read_bytes(), b"one")


if __name__ == "__main__":
    unittest.main()
