"""Own only three ephemeral guest kernels, never a user's VM or Docker context."""
import json
import secrets
import socket
import subprocess
import time

if __package__:
    from .cluster30 import Cluster
else:
    from cluster30 import Cluster

NODES = (1, 2, 3)
KINDS = {"nats_jetstream": "nats", "rabbitmq_quorum": "rabbit"}


def cohort(before, after, failed):
    if (failed not in NODES or len(before) != 3 or len(set(before)) != 3
            or not all(isinstance(s, str) and s.strip() for s in before)
            or after != [None if i == failed else boot for i, boot in enumerate(before, 1)]):
        raise RuntimeError("The surviving guest kernels do not match the initial quorum")
    return set(NODES) - {failed}


class Machines:
    def __init__(self, image, kind):
        self.cluster = Cluster(image)
        self.kind = kind
        self.user = "fixture"
        self.password = secrets.token_hex(24)
        self.before = None
        self.failed = None

    def __enter__(self):
        self.cluster.__enter__()
        try:
            self.cluster.start(1, [4100 + i for i in NODES], command=[KINDS[self.kind]],
                               options=["--env", "GW_COOKIE=" + secrets.token_hex(24),
                                        "--env", "GW_PASSWORD=" + self.password])
            self.ports = {i: self.cluster.port(1, 4100 + i) for i in NODES}
            self._ready()
            return self
        except BaseException:
            self.__exit__()
            raise

    def __exit__(self, *_):
        self.cluster.__exit__()

    def _ready(self):
        deadline = time.monotonic() + (300 if self.kind == "rabbitmq_quorum" else 90)
        pending = set(NODES)
        while time.monotonic() < deadline:
            if self.cluster.running() != {1}:
                raise RuntimeError("Virtual machine supervisor exited")
            try:
                if self.before is None:
                    self.before = self.boots()
                    if not all(self.before) or len(set(self.before)) != 3:
                        raise RuntimeError("Three boot IDs required")
                for i in list(pending):
                    if self._listening(i):
                        pending.remove(i)
                if not pending and (self.kind != "rabbitmq_quorum" or self.joined()):
                    return
            except (OSError, subprocess.CalledProcessError):
                pass
            time.sleep(1)
        raise TimeoutError("Virtual broker hosts did not become ready")

    def _listening(self, node):
        with socket.create_connection(("127.0.0.1", self.ports[node]), timeout=2) as channel:
            if self.kind == "nats_jetstream":
                return channel.recv(5) == b"INFO "
            channel.sendall(b"AMQP\x00\x00\x09\x01")
            return channel.recv(1) == b"\x01"

    def _control(self, *args, timeout=10):
        return json.loads(self.cluster.exec(1, "python3", "-B", "/machines.py", *args, timeout=timeout))

    def boots(self):
        return self._control("status")

    def joined(self):
        state = self._control("members", "1", timeout=85)
        return isinstance(state, dict) and set(state["running_nodes"]) == {f"rabbit@n{i}" for i in NODES}

    def power_off(self, node):
        if self.failed or node not in NODES or self.boots() != self.before:
            raise RuntimeError("Refusing to stop another guest")
        self.failed = node
        cohort(self.before, self._control(str(node)), node)
        return self.before.copy()

    def queues(self, i):
        if self.kind != "rabbitmq_quorum" or i not in NODES or i == self.failed:
            raise ValueError("Expected a surviving RabbitMQ node")
        try:
            rows = self._control("queues", str(i), timeout=85)
        except (subprocess.SubprocessError, json.JSONDecodeError) as error:
            raise TimeoutError("Queue inspection not ready") from error
        if not isinstance(rows, list):
            raise TimeoutError("Missing RabbitMQ queue report")
        return rows
