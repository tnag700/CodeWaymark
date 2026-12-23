"""Exercise a single RabbitMQ quorum queue on three disposable nodes."""
import json
import re
import secrets
import subprocess
import time
import uuid
from contextlib import contextmanager


NODES = {i: f"rabbit@n{i}" for i in (1, 2, 3)}
QUEUE_FIELDS = ("name", "type", "state", "members", "online", "leader")
IDENTIFIER = re.compile("[0-9a-f]{32}")
BOOT = """
umask 077
printf '%s' "$COOKIE" > /var/lib/rabbitmq/.erlang.cookie
chown rabbitmq:rabbitmq /var/lib/rabbitmq/.erlang.cookie
unset COOKIE
umask 022
echo 'cluster_formation.classic_config.nodes.1 = rabbit@n1' > /etc/rabbitmq/conf.d/20-cluster.conf
exec docker-entrypoint.sh rabbitmq-server
"""


def _leader(rows, queue, live, ready=None):
    if len(rows) != 1 or len(live) < 2:
        return None
    row = rows[0]
    if (row["name"] != queue or row["type"] != "quorum" or row["state"] != "running"
            or set(row["members"]) != set(NODES.values())
            or set(row["online"]) != {NODES[i] for i in live}):
        return None
    if ready is not None and (row["messages_ready"] != ready or row["messages_unacknowledged"] != 0):
        return None
    return next((i for i in live if NODES[i] == row["leader"]), None)


class Broker:
    def __init__(self, cluster):
        self.cluster = cluster
        self.queue = uuid.uuid4().hex
        self._password = secrets.token_hex(24)
        self._live = set(NODES)

    def __enter__(self):
        options = ["--env", "COOKIE=" + secrets.token_hex(24),
                   "--env", "RABBITMQ_DEFAULT_USER=fixture",
                   "--env", "RABBITMQ_DEFAULT_PASS=" + self._password,
                   "--env", "RABBITMQ_SERVER_ADDITIONAL_ERL_ARGS=+S 2:2",
                   "--env", "RABBITMQ_CTL_ERL_ARGS=+S 2:2"]
        for i in NODES:
            self.cluster.start(i, [5672], options=options, command=["sh", "-ec", BOOT])
        self._wait()
        self._port = self.cluster.port(1, 5672)
        with self._channel() as channel:
            channel.queue_declare(queue=self.queue, durable=True, arguments={
                "x-queue-type": "quorum", "x-quorum-initial-group-size": 3})
        self.leader = self._wait(ready=0)
        return self

    def __exit__(self, *_):
        # Connections are scoped to one operation. Cluster owns all nodes.
        pass

    def _query(self, command, *fields):
        raw = self.cluster.exec(min(self._live), "rabbitmqctl", "-q", "--formatter",
                                "json", command, *fields, "--timeout", "6", timeout=10)
        return json.loads(raw)

    def current_leader(self):
        return _leader(self._query("list_queues", *QUEUE_FIELDS), self.queue, self._live)

    def _wait(self, *, ready=None):
        command = "cluster_status" if ready is None else "list_queues"
        fields = QUEUE_FIELDS + ("messages_ready", "messages_unacknowledged") if ready is not None else ()
        deadline = time.monotonic() + (40 if ready is None else 20)
        while time.monotonic() < deadline:
            if self.cluster.running() != self._live:
                raise RuntimeError("Unexpected running RabbitMQ nodes")
            try:
                data = self._query(command, *fields)
            except (subprocess.CalledProcessError, subprocess.TimeoutExpired):
                time.sleep(0.5)
                continue
            if ready is None:
                if set(data["running_nodes"]) == set(NODES.values()):
                    return
            elif leader := _leader(data, self.queue, self._live, ready):
                return leader
            time.sleep(0.5)
        raise RuntimeError(f"RabbitMQ {command} did not reach expected state")

    @contextmanager
    def _channel(self, *, timeout=10):
        import pika
        parameters = pika.ConnectionParameters(
            host="127.0.0.1", port=self._port,
            credentials=pika.PlainCredentials("fixture", self._password),
            heartbeat=10, blocked_connection_timeout=8, stack_timeout=8, socket_timeout=5)
        with pika.BlockingConnection(parameters) as connection:
            # pika 1.3.2 defers BlockingConnection.call_later during synchronous
            # RPCs. The underlying loop still runs while waiting for a confirm.
            impl = connection._impl
            impl._adapter_call_later(timeout, lambda: impl._terminate_stream(
                TimeoutError("RabbitMQ operation timed out")))
            yield connection.channel()

    def send(self, message):
        if not IDENTIFIER.fullmatch(message):
            raise ValueError("Expected 32 lowercase hexadecimal characters")
        import pika
        receipt = uuid.uuid4().hex
        with self._channel() as channel:
            channel.confirm_delivery()
            channel.basic_publish(exchange="", routing_key=self.queue, mandatory=True,
                                  body=message.encode("ascii"),
                                  properties=pika.BasicProperties(message_id=receipt, delivery_mode=2))
        return receipt

    def receive(self):
        with self._channel() as channel:
            method, properties, body = channel.basic_get(self.queue, auto_ack=False)
            if method is None:
                raise RuntimeError("No RabbitMQ delivery")
            message = body.decode("ascii")
            receipt = properties.message_id
            if not IDENTIFIER.fullmatch(message) or not IDENTIFIER.fullmatch(receipt or ""):
                raise RuntimeError("Invalid RabbitMQ delivery")
            channel.basic_ack(method.delivery_tag)
            # basic_ack is one-way. Wait for a reply on this very channel.
            channel.queue_declare(queue=self.queue, passive=True)
        return message, receipt

    def _check_depth(self, ready):
        # list_queues samples can lag an AMQP operation in either direction.
        with self._channel() as channel:
            response = channel.queue_declare(queue=self.queue, passive=True)
            if response.method.message_count != ready:
                raise RuntimeError("Unexpected RabbitMQ queue depth")

    def failover(self):
        if len(self._live) != 3 or self._wait(ready=1) != self.leader:
            raise RuntimeError("RabbitMQ queue leader changed before the test")
        self._check_depth(1)
        self.cluster.kill(self.leader)
        self._live.remove(self.leader)
        self.leader = self._wait(ready=1)
        self._port = self.cluster.port(min(self._live), 5672)
        self._check_depth(1)

    def verify(self):
        self._check_depth(0)
        channels = self._query("list_channels", "messages_unacknowledged")
        if any(c["messages_unacknowledged"] != 0 for c in channels):
            raise RuntimeError("RabbitMQ has unacknowledged deliveries")
        if len(self._live) != 2 or self._wait(ready=0) != self.leader:
            raise RuntimeError("RabbitMQ queue did not retain its elected leader")
