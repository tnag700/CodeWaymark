"""Export a complete local commit without checkout, filters or export-ignore."""
import argparse
from contextlib import contextmanager
import hashlib
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import time
import uuid


def finish_snapshot(temp):
    # On Windows the language adapter can still hold its working directory
    # briefly after the stdio server exits. Never suppress a permanent error.
    for attempt in range(7):
        try:
            temp.cleanup()
            return
        except PermissionError as err:
            if getattr(err, "winerror", None) != 32 or attempt == 6:
                raise
            time.sleep(.05 * 2**attempt)


@contextmanager
def temporary_snapshot(prefix):
    temp = tempfile.TemporaryDirectory(prefix=prefix)
    try:
        yield temp.name
    finally:
        finish_snapshot(temp)


def _manifest(tree):
    files = {}
    for record in tree.split(b"\0"):
        if not record:
            continue
        header, raw = record.split(b"\t", 1)
        mode, kind, oid = header.split()
        name = os.fsdecode(raw)
        if mode == b"120000":
            raise ValueError(f"Unsupported symlink {name!r}")
        if mode == b"160000":
            raise ValueError(f"Unsupported submodule {name!r}")
        if kind != b"blob" or mode not in (b"100644", b"100755"):
            raise ValueError(f"Unsupported tree entry {name!r}")
        parts = name.split("/")
        if (name in files or "\\" in name or ":" in name or
                any(not p or p.endswith((" ", ".")) or p.casefold() == ".git" for p in parts) or
                (os.name == "nt" and os.path.isreserved(name))):
            raise ValueError(f"Unsafe or duplicate path {name!r}")
        files[name] = (oid, mode)
    return files


def _write_blob(proc, path, oid):
    proc.stdin.write(oid + b"\n")
    proc.stdin.flush()
    header = proc.stdout.readline().split()
    if len(header) != 3 or header[:2] != [oid, b"blob"]:
        raise ValueError(f"Missing Git blob {oid!r}")
    size = int(header[2])
    path.parent.mkdir(parents=True, exist_ok=True)
    with path.open("xb") as out:
        remaining = size
        while remaining:
            block = proc.stdout.read(min(remaining, 1024 * 1024))
            if not block:
                raise ValueError(f"Truncated Git blob {oid!r}")
            out.write(block)
            remaining -= len(block)
    if proc.stdout.read(1) != b"\n":
        raise ValueError(f"Invalid Git batch response for {oid!r}")
    digest = hashlib.new("sha1" if len(oid) == 40 else "sha256", b"blob %d\0" % size)
    with path.open("rb") as saved:
        if saved.read(128).startswith((b"version https://git-lfs.github.com/spec/",
                                       b"version https://hawser.github.com/spec/")):
            raise ValueError(f"Unsupported Git LFS pointer {path.name!r}")
        saved.seek(0)
        for block in iter(lambda: saved.read(1024 * 1024), b""):
            digest.update(block)
    if digest.hexdigest().encode() != oid:
        raise ValueError(f"Git object ID mismatch for {path.name!r}")


def export_snapshot(repo: Path, revision: str, dest: Path, *, src_only=False) -> int:
    """Verify every regular file in the selected tree and publish to a new directory."""
    if os.path.lexists(dest):
        raise FileExistsError(dest)
    if not re.fullmatch(r"[0-9a-fA-F]{40}(?:[0-9a-fA-F]{24})?", revision):
        raise ValueError("Expected a full Git commit SHA")
    git = ["git", "--no-lazy-fetch", "--no-replace-objects", "-C", repo.resolve(strict=True),
           "-c", "core.fsmonitor=false"]
    env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
    env["GIT_ALLOW_PROTOCOL"] = ""
    commit = subprocess.check_output([*git, "cat-file", "--batch-check"],
                                     input=revision.encode() + b"\n", env=env)
    if commit.split()[:2] != [revision.lower().encode(), b"commit"]:
        raise ValueError("Expected a full Git commit SHA")
    paths = ["--", "src/"] if src_only else []
    tree = subprocess.check_output([*git, "ls-tree", "--full-tree", "-rz", revision, *paths], env=env)
    files = _manifest(tree)
    if src_only and not files:
        raise ValueError("Missing src/ tree")
    parent = dest.parent.resolve(strict=True)
    stage = parent / (".snapshot-" + uuid.uuid4().hex)
    stage.mkdir()
    try:
        with subprocess.Popen([*git, "cat-file", "--batch"], env=env,
                              stdin=subprocess.PIPE, stdout=subprocess.PIPE) as proc:
            for name, (oid, mode) in files.items():
                path = stage / name
                if not path.resolve().is_relative_to(stage):
                    raise ValueError(f"Path outside snapshot {name!r}")
                _write_blob(proc, path, oid)
                if mode == b"100755" and os.name != "nt":
                    path.chmod(0o755)
            proc.stdin.close()
            if proc.wait():
                raise ValueError("git cat-file failed")
        actual = {f.relative_to(stage).as_posix() for f in stage.rglob("*") if f.is_file()}
        if actual != files.keys():
            raise ValueError("Exported paths differ from the Git tree")
        if os.path.lexists(dest):
            raise FileExistsError(dest)
        stage.rename(dest)
        return len(files)
    finally:
        if stage.exists() and stage.resolve() == stage:
            shutil.rmtree(stage)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("repo", type=Path)
    parser.add_argument("full_sha")
    parser.add_argument("new_dest", type=Path)
    args = parser.parse_args()
    try:
        print(export_snapshot(args.repo, args.full_sha, args.new_dest))
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        parser.exit(1, f"{error}\n")
