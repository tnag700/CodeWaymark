"""Own a short-lived Redis Streams instance for the isolated DAP experiment."""
import json
import re
import subprocess
import time
import uuid


def _docker(*args):
    return subprocess.run(["docker", *args], check=True, capture_output=True,
                          text=True, encoding="utf-8", timeout=20).stdout.strip()


class RedisBroker:
    def __init__(self, image):
        if not re.fullmatch(r"sha256:[0-9a-f]{64}", image):
            raise ValueError("Provide the full ID of a trusted local Redis image")
        self.image = image
        self.broker_id = uuid.uuid4().hex
        self.queue_id = uuid.uuid4().hex
        self.group_id = uuid.uuid4().hex
        self.container = None
        self.port = None
        self.blocked = 0

    def _query(self, *args):
        return json.loads(_docker("exec", self.container, "redis-cli", "--json", *args))

    def __enter__(self):
        if self.container or self.port:
            raise RuntimeError("Broker already used")
        name = "codewaymark-dap-" + self.broker_id
        try:
            self.container = _docker(
                "run", "--detach", "--rm", "--pull=never", "--name", name,
                "--label", "codewaymark.dap=" + self.broker_id, "--publish", "127.0.0.1::6379",
                "--tmpfs", "/data:rw,size=16m", "--memory", "128m", self.image,
                "redis-server", "--save", "", "--appendonly", "no")
            address = _docker("port", self.container, "6379/tcp")
            match = re.fullmatch(r"127\.0\.0\.1:(\d+)", address)
            if not match:
                raise RuntimeError("Expected one loopback port")
            self.port = int(match[1])
            # Docker exposes the port before Redis necessarily accepts commands.
            deadline = time.monotonic() + 8
            while True:
                try:
                    if self._query("PING") != "PONG":
                        raise RuntimeError("Unexpected Redis readiness reply")
                    break
                except subprocess.CalledProcessError:
                    if time.monotonic() >= deadline:
                        raise
                    time.sleep(0.1)
            if self._query("XGROUP", "CREATE", self.queue_id, self.group_id, "0", "MKSTREAM") != "OK":
                raise RuntimeError("Could not create the isolated consumer group")
            return self
        except BaseException:
            self._close()
            raise

    def _close(self):
        # Also recover a docker run interrupted before it returned its ID.
        ids = _docker("ps", "--all", "--quiet", "--no-trunc", "--filter",
                      "label=codewaymark.dap=" + self.broker_id).splitlines()
        for cid in ids:
            if re.fullmatch("[0-9a-f]{64}", cid) and (not self.container or cid == self.container):
                _docker("rm", "--force", cid)
        self.container = None

    def __exit__(self, *_):
        self._close()

    def wait_blocked(self):
        deadline = time.monotonic() + 12
        while time.monotonic() < deadline:
            clients = _docker("exec", self.container, "redis-cli", "--raw", "CLIENT", "LIST")
            self.blocked = sum("cmd=xreadgroup" in line.split() and "flags=b" in line.split()
                               for line in clients.splitlines())
            if self.blocked == 2:
                return
            time.sleep(0.1)
        raise RuntimeError("Two simultaneous blocked group reads were not observed")

    def verify(self):
        count = self._query("XLEN", self.queue_id)
        groups = self._query("XINFO", "GROUPS", self.queue_id)
        expected = {"name": self.group_id, "consumers": 2, "pending": 0, "entries-read": 6, "lag": 0}
        if count != 6 or len(groups) != 1 or any(groups[0].get(k) != v for k, v in expected.items()):
            raise RuntimeError("Unexpected group progress or pending receipts")
        return expected
