"""Disposable, labelled Docker network and nodes for the local quorum tests."""
import json
import re
import subprocess
import uuid

ID = re.compile("[0-9a-f]{64}")


def _docker(*args, timeout=30):
    try:
        return subprocess.run(["docker", *args], check=True, capture_output=True,
                              text=True, encoding="utf-8", timeout=timeout).stdout.strip()
    except (subprocess.CalledProcessError, subprocess.TimeoutExpired) as exc:
        # Run arguments may include temporary per-cluster credentials.
        exc.cmd = ["docker", args[0]]
        raise


class Cluster:
    def __init__(self, image):
        if not re.fullmatch("sha256:[0-9a-f]{64}", image):
            raise ValueError("Expected a complete local Docker image ID")
        self.image = image
        self.name = "gw-dap-" + uuid.uuid4().hex
        self.label = "codewaymark.cluster=" + self.name
        self.network = None
        self.nodes = {}

    def __enter__(self):
        if self.network:
            raise RuntimeError("Cluster already used")
        try:
            self.network = _docker("network", "create", "--label", self.label, self.name)
            if not ID.fullmatch(self.network):
                raise RuntimeError("Unexpected network identifier")
            return self
        except BaseException:
            self._remove_network()
            raise

    def start(self, i, ports, *, options=(), command=()):
        if i not in (1, 2, 3) or i in self.nodes or not self.network:
            raise ValueError("Expected a fresh node in the test network")
        host = f"n{i}"
        publish = [arg for port in ports for arg in ("--publish", f"127.0.0.1::{port}")]
        node = _docker("run", "--detach", "--rm", "--pull=never", "--label", self.label,
                       "--name", self.name + "-" + host, "--hostname", host,
                       "--network", self.network, "--network-alias", host,
                       *publish, *options, self.image, *command)
        if not ID.fullmatch(node):
            raise RuntimeError("Unexpected cluster node identifier")
        self.nodes[i] = node

    def port(self, i, port):
        address = _docker("port", self.nodes[i], f"{port}/tcp")
        match = re.fullmatch(r"127\.0\.0\.1:(\d+)", address)
        if not match:
            raise RuntimeError("Expected an isolated port")
        return int(match[1])

    def exec(self, i, *args, timeout=20):
        return _docker("exec", self.nodes[i], *args, timeout=timeout)

    def kill(self, i):
        _docker("kill", self.nodes[i])

    def disconnect(self, i):
        _docker("network", "disconnect", self.network, self.nodes[i])

    def connect(self, i):
        _docker("network", "connect", "--alias", f"n{i}", self.network, self.nodes[i])

    def connected(self):
        members = json.loads(_docker("network", "inspect", self.network,
                                     "--format", "{{json .Containers}}"))
        return {i for i, node in self.nodes.items() if node in members}

    def pause(self, i):
        _docker("pause", self.nodes[i])

    def resume(self, i):
        _docker("unpause", self.nodes[i])

    def paused(self):
        paused = set(self._containers("--filter", "status=paused"))
        return {i for i, node in self.nodes.items() if node in paused}

    def _containers(self, *args):
        return _docker("ps", *args, "--quiet", "--no-trunc", "--filter",
                       "label=" + self.label).splitlines()

    def running(self):
        live = set(self._containers())
        return {i for i, node in self.nodes.items() if node in live}

    def _remove_network(self):
        network = self.network or _docker("network", "ls", "--quiet", "--no-trunc",
                                          "--filter", "label=" + self.label)
        if ID.fullmatch(network):
            _docker("network", "rm", network)

    def __exit__(self, *_):
        # Also find a container whose docker run was interrupted before returning its ID.
        try:
            owned = [c for c in self._containers("--all") if ID.fullmatch(c)]
            if owned:
                _docker("rm", "--force", *owned)
        finally:
            self._remove_network()
