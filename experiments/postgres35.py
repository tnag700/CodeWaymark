"""Disposable PostgreSQL 18 for the local delivery experiment."""
import os
import re
import secrets
import subprocess
import time
import uuid


def _docker(*args, env=None, timeout=20):
    return subprocess.run(["docker", *args], env=env, check=True, capture_output=True,
                          text=True, encoding="utf-8", timeout=timeout).stdout.strip()


def _statement_ms(deadline):
    limit = 15_000
    if deadline is None:
        return limit
    ms = int(1000 * (deadline - time.monotonic()))
    if ms <= 0:  # PostgreSQL treats zero as no timeout.
        raise TimeoutError("indeterminate delivery at Postgres deadline")
    return min(ms, limit)


class Postgres:
    def __init__(self, image):
        if not re.fullmatch("sha256:[0-9a-f]{64}", image):
            raise ValueError("Expected the full local postgres:18 image ID")
        self.image = image
        self.label = "codewaymark.delivery.pg=" + uuid.uuid4().hex
        self.container = self.port = self._password = None

    def __enter__(self):
        if self.container:
            raise RuntimeError("Postgres already running")
        if _docker("image", "inspect", "--format", "{{.Id}}", "postgres:18") != self.image:
            raise ValueError("Image ID does not match local postgres:18")
        self._password = secrets.token_urlsafe(32)
        try:
            # The anonymous PG18 data volume survives restart and is removed with the container.
            cid = _docker(
                "run", "--detach", "--rm", "--pull=never", "--label", self.label,
                "--publish", "127.0.0.1::5432", "--volume", "/var/lib/postgresql",
                "--env", "POSTGRES_PASSWORD", "--env", "POSTGRES_HOST_AUTH_METHOD=scram-sha-256",
                "--env", "POSTGRES_INITDB_ARGS=--auth-local=scram-sha-256 --auth-host=scram-sha-256",
                self.image, env={**os.environ, "POSTGRES_PASSWORD": self._password})
            if not re.fullmatch("[0-9a-f]{64}", cid):
                raise RuntimeError("Unexpected Postgres container ID")
            self.container = cid
            self._wait_ready(time.monotonic() + 30)
            return self
        except BaseException:
            self.__exit__()
            raise

    def __exit__(self, *_):
        self.port = self._password = None
        # A timed-out docker run can leave a container without returning its ID.
        cid = _docker("ps", "--all", "--quiet", "--no-trunc", "--filter", "label=" + self.label)
        if cid:
            if not re.fullmatch("[0-9a-f]{64}", cid) or self.container not in (None, cid):
                raise RuntimeError("Ambiguous Postgres container ownership")
            _docker("rm", "--force", "--volumes", cid)
        self.container = None

    def connect(self, database="postgres", *, deadline=None):
        if self.port is None:
            raise RuntimeError("Postgres is not running")
        limit = _statement_ms(deadline)
        conn = self._connect(database, self.port, limit)
        try:
            remaining = _statement_ms(deadline)
            if remaining < limit:
                conn.execute(f"SET statement_timeout = {remaining}")
                _statement_ms(deadline)  # Reject a connection whose setup finished too late.
            return conn
        except BaseException:
            conn.close()
            raise

    def _connect(self, database, port, statement_ms):
        import psycopg

        return psycopg.connect(host="127.0.0.1", hostaddr="127.0.0.1", port=port,
                               dbname=database, user="postgres", password=self._password,
                               autocommit=True, connect_timeout=2,
                               options=f"-c statement_timeout={statement_ms}")

    def restart(self):
        if not self.container:
            raise RuntimeError("Postgres is not running")
        deadline = time.monotonic() + 30
        self.port = None
        _docker("restart", "--time", "5", self.container, timeout=15)
        self._wait_ready(deadline)

    def _wait_ready(self, deadline):
        address = _docker("port", self.container, "5432/tcp", timeout=5)
        match = re.fullmatch(r"127\.0\.0\.1:([0-9]{1,5})", address)
        if not match or not 1 <= int(match[1]) <= 65535:
            raise RuntimeError("Expected one loopback port")
        port = int(match[1])
        import psycopg

        # Reserve time for connection setup and the probe within the restart budget.
        while time.monotonic() + 4 < deadline:
            try:
                with self._connect("postgres", port, 1500) as conn:
                    if conn.execute("SELECT 1").fetchone() != (1,):
                        raise RuntimeError("Unexpected Postgres readiness reply")
                if time.monotonic() >= deadline:
                    break
                self.port = port
                return
            except psycopg.OperationalError:
                time.sleep(0.1)
        raise TimeoutError("Postgres SQL readiness timed out")
