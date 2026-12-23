"""Quorum observations for the disposable RabbitMQ partition experiment."""
import secrets
import subprocess
import time

if __package__:
    from .rabbit30 import BOOT, NODES, QUEUE_FIELDS, Broker, _leader
else:
    from rabbit30 import BOOT, NODES, QUEUE_FIELDS, Broker, _leader


def _observed_leader(rows, queue, live):
    # list_queues can repeat a queue during rejoin. All reports must agree.
    if not rows or any(row != rows[0] for row in rows[1:]):
        return None
    if rows[0]["messages_unacknowledged"] == 0:
        return _leader(rows[:1], queue, live)
    return None


class Stand(Broker):
    def __enter__(self):
        options = ["--env", "COOKIE=" + secrets.token_hex(24),
                   "--env", "RABBITMQ_DEFAULT_USER=fixture",
                   "--env", "RABBITMQ_DEFAULT_PASS=" + self._password,
                   "--env", "RABBITMQ_SERVER_ADDITIONAL_ERL_ARGS=+S 2:2 -kernel net_ticktime 4",
                   "--env", "RABBITMQ_CTL_ERL_ARGS=+S 2:2"]
        for i in NODES:
            self.cluster.start(i, [5672], options=options, command=["sh", "-ec", BOOT])
        self._wait()
        self._port = self.cluster.port(1, 5672)
        with self._channel() as channel:
            channel.queue_declare(queue=self.queue, durable=True, arguments={
                "x-queue-type": "quorum", "x-quorum-initial-group-size": 3})
        self.leader = self._wait(ready=0)
        nodes = [self.leader, *sorted(set(NODES) - {self.leader})]
        self.config = {"nodes": nodes, "ports": [self.cluster.port(i, 5672) for i in nodes],
                       "queue": self.queue, "user": "fixture", "password": self._password}
        return self

    def _topology(self, paused=frozenset()):
        if (self.cluster.running() != set(NODES) or self.cluster.connected() != self._live
                or self.cluster.paused() != paused):
            raise RuntimeError("Unexpected RabbitMQ partition topology")

    def current_leader(self):
        self._topology()
        deadline = time.monotonic() + 30
        while time.monotonic() < deadline:
            try:
                rows = self._query("list_queues", *QUEUE_FIELDS, "messages_unacknowledged")
                if leader := _observed_leader(rows, self.queue, self._live):
                    return leader
            except (subprocess.CalledProcessError, subprocess.TimeoutExpired):
                pass
            time.sleep(0.5)
        raise RuntimeError("RabbitMQ quorum queue did not converge")

    def split(self):
        self._live = set(NODES) - {self.leader}
        return self.current_leader()

    def minority(self):
        self._topology({max(self._live)})
        # Inspect the local Erlang distribution. Queue metadata may itself
        # require a majority. The temporary rabbitmqctl peer is not a broker.
        check = 'lists:any(fun(N) -> lists:prefix("rabbit@", atom_to_list(N)) end, nodes()).'
        deadline = time.monotonic() + 15
        while time.monotonic() < deadline:
            if self.cluster.exec(min(self._live), "rabbitmqctl", "-q", "eval", check,
                                 timeout=6) == "false":
                return
            time.sleep(0.5)
        raise RuntimeError("The remaining RabbitMQ node still sees another broker")

    def recover(self):
        return self.current_leader()

    def rejoin(self):
        self._live = set(NODES)
        leader = self.current_leader()
        channels = self._query("list_channels", "messages_unacknowledged")
        if any(c["messages_unacknowledged"] != 0 for c in channels):
            raise RuntimeError("RabbitMQ has unacknowledged deliveries")
        return leader
