"""Exercise concurrent import, cancellation and retry over MCP with a disposable cache."""
import argparse
from concurrent.futures import ThreadPoolExecutor
import json
import os
from pathlib import Path
import tempfile
import time

from catalog30 import Client

URL = "https://github.com/dtolnay/semver"
COMMIT = "9e60e4c214ce1d6df47e0db031eb5bf9453789d4"
TAG_COMMIT = "6ed8561154715b2c34df417a2052597d586f2c43"
HUMANIZER = "d64c128aa261eeaf5af964964ff3b90df13667ad"


def request(client, revision):
    args = dict(url=URL, revision=revision)
    return client.send("tools/call", dict(name="import_repository", arguments=args))["structuredContent"]


def wait_for(predicate, message):
    deadline = time.monotonic() + 15
    while not predicate():
        if time.monotonic() > deadline:
            raise TimeoutError(message)
        time.sleep(0.025)


def cancel_during_transfer(client, cache):
    # Write a request without waiting for a response. The next send skips cancelled IDs.
    client.seq += 1
    args = dict(url="https://github.com/Humanizr/Humanizer", revision=HUMANIZER)
    params = dict(name="import_repository", arguments=args)
    message = dict(jsonrpc="2.0", id=client.seq, method="tools/call", params=params)
    print(json.dumps(message), file=client.proc.stdin, flush=True)
    wait_for(lambda: any(cache.glob(".import-*/.objects/config")), "Git transfer did not start")
    client.send("notifications/cancelled", dict(requestId=client.seq, reason="test"), False)
    wait_for(lambda: not any(cache.glob(".import-*")), "Staging directory still present")
    assert len([p for p in cache.iterdir() if p.is_dir()]) == 2


def expect_error(client, revision, diagnostic):
    try:
        request(client, revision)
    except RuntimeError as error:
        assert diagnostic in str(error), error
    else:
        raise AssertionError(f"Import unexpectedly succeeded for {revision}")


def check(binary, cache):
    env = dict(os.environ, CODEWAYMARK_REPOSITORIES=str(cache))
    clients = [Client(binary, None, env=env) for _ in range(2)]
    try:
        with ThreadPoolExecutor(2) as pool:
            first, second = pool.map(request, clients, (COMMIT, COMMIT))
        assert first["project_path"] == second["project_path"]
        assert {first["reused"], second["reused"]} == {True, False}
        client = clients[0]
        tag = request(client, "1.0.27")
        assert tag["revision"] == TAG_COMMIT and tag["project_path"] != first["project_path"]
        print("One publication, one reuse. Annotated tag resolved to", tag["revision"], flush=True)
        path = Path(first["project_path"]) / "src/eval.rs"
        assert path.resolve(strict=True).is_relative_to(cache.resolve(strict=True))
        before = path.read_bytes()
        cancel_during_transfer(client, cache)
        assert request(client, COMMIT)["reused"] and path.read_bytes() == before
        expect_error(client, "1" * 40, "Git")
        assert request(client, COMMIT)["reused"] and path.read_bytes() == before
        assert not any(cache.glob(".import-*"))
        print("Cancellation and failed fetch retained both snapshots. Retry passed.", flush=True)
        path.write_bytes(before + b"changed")
        expect_error(client, COMMIT, "eval.rs")
        assert path.read_bytes() == before + b"changed" and request(client, TAG_COMMIT)["reused"]
        print("Local change preserved and reported. Other revision still available.", flush=True)
    finally:
        for client in clients:
            client.close()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    if not __debug__:
        parser.error("Verification requires Python assertions")
    with tempfile.TemporaryDirectory(prefix="gw30-recovery-") as work:
        check(parser.parse_args().binary.resolve(strict=True), Path(work) / "snapshots")
