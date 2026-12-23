"""JetStream adapter for the disposable three-node DAP experiment."""
import asyncio
import re
from typing import NamedTuple

NODES = {"n1": 1, "n2": 2, "n3": 3}
STREAM = "GW"
CONSUMER = "reader"
MESSAGE = re.compile("[0-9a-f]{32}")


class _Progress(NamedTuple):
    stored: int
    last_sequence: int
    pending: int
    unacknowledged: int


def _leader(group, running):
    if not group or not group.replicas or len(running) < 2:
        return None
    leader = NODES.get(group.leader)
    if leader not in running:
        return None
    if {peer.name for peer in group.replicas} != NODES.keys() - {group.leader}:
        return None
    ready = {NODES[peer.name] for peer in group.replicas if peer.current and not peer.offline}
    if running - {leader} <= ready:
        return leader


async def _transport_error(_error):
    # The default callback logs endpoints. Operations have their own bounded errors.
    pass


class Broker:
    def __init__(self, cluster):
        self.cluster = cluster
        self.running = set(NODES.values())
        self.runner = asyncio.Runner()
        self.client = None

    def __enter__(self):
        for i in sorted(self.running):
            routes = ",".join(f"nats://{name}:6222" for name, node in NODES.items() if node != i)
            self.cluster.start(i, [4222], command=[
                "nats-server", "--name", f"n{i}", "--jetstream", "--cluster_name", "gw",
                "--cluster", "nats://0.0.0.0:6222", "--routes", routes])
        try:
            self._connect()
            self.leader, _ = self._status(create=True)
            return self
        except BaseException:
            self.__exit__()
            raise

    def __exit__(self, *_):
        try:
            if self.client:
                self.runner.run(self.client.close())
        finally:
            self.runner.close()

    def _connect(self):
        import nats

        port = self.cluster.port(min(self.running), 4222)
        self.client = self.runner.run(nats.connect(
            f"nats://127.0.0.1:{port}", allow_reconnect=False, error_cb=_transport_error,
            connect_timeout=2, max_reconnect_attempts=3, reconnect_time_wait=0.25))
        self.js = self.client.jetstream(timeout=2)
        self.subscription = self.runner.run(self.js.pull_subscribe_bind(CONSUMER, STREAM))

    def _check_membership(self):
        if self.cluster.running() != self.running:
            raise RuntimeError("Unexpected NATS cluster membership")

    def _status(self, *, create=False):
        self._check_membership()
        return self.runner.run(self._ready(create))

    async def _ready(self, create):
        from nats.js.errors import BadRequestError, ServerError, ServiceUnavailableError

        async with asyncio.timeout(25):
            while True:
                try:
                    if create:
                        await self.js.add_stream(name=STREAM, subjects=[STREAM], num_replicas=3)
                        await self.js.add_consumer(STREAM, durable_name=CONSUMER, num_replicas=3)
                        create = False
                    stream = await self.js.stream_info(STREAM)
                    consumer = await self.js.consumer_info(STREAM, CONSUMER)
                    leader = _leader(stream.cluster, self.running)
                    if leader and _leader(consumer.cluster, self.running):
                        return leader, _Progress(stream.state.messages, stream.state.last_seq,
                                                 consumer.num_pending, consumer.num_ack_pending)
                except BadRequestError as error:
                    # The third node may still be joining when placement is first requested.
                    if not create or error.err_code != 10005:
                        raise
                except (TimeoutError, ServerError, ServiceUnavailableError):
                    pass  # The metadata, stream and consumer groups elect leaders separately.
                await asyncio.sleep(0.2)

    def current_leader(self):
        # A live stream sample, independent of the consumer's own Raft group.
        self._check_membership()
        info = self.runner.run(self.js.stream_info(STREAM))
        return _leader(info.cluster, self.running)

    def send(self, message):
        if not MESSAGE.fullmatch(message):
            raise ValueError("Invalid JetStream message ID")
        ack = self.runner.run(self.js.publish(STREAM, message.encode("ascii"), stream=STREAM))
        if ack.stream != STREAM or ack.duplicate or ack.seq < 1:
            raise RuntimeError("Unexpected JetStream publish acknowledgement")
        return str(ack.seq)

    def receive(self):
        record, = self.runner.run(self.subscription.fetch(1, timeout=5))
        metadata = record.metadata
        message = record.data.decode("ascii")
        if metadata.stream != STREAM or metadata.consumer != CONSUMER or not MESSAGE.fullmatch(message):
            raise RuntimeError("Unexpected JetStream delivery")
        ack = self.runner.run(record.ack_sync(timeout=5))
        if ack.headers and ack.headers.get("Status") not in (None, "200"):
            raise RuntimeError("JetStream rejected the delivery acknowledgement")
        return message, str(metadata.sequence.stream)

    def failover(self):
        leader, before = self._status()
        if leader != self.leader or len(self.running) != 3:
            raise RuntimeError("Unexpected JetStream leader before failover")
        self.runner.run(self.client.close())
        self.cluster.kill(leader)
        self.running.remove(leader)
        self._connect()
        replacement, after = self._status()
        if before != after:
            raise RuntimeError("JetStream progress changed during failover")
        self.leader = replacement

    def verify(self):
        leader, progress = self._status()
        if (len(self.running) != 2 or leader != self.leader
                or progress.pending != 0 or progress.unacknowledged != 0):
            raise RuntimeError("Unexpected JetStream leader or pending deliveries")
