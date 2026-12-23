"""Observe the JetStream groups from outside the debugged application."""
import asyncio

if __package__:
    from .nats30 import CONSUMER, NODES, STREAM, _leader, _transport_error
else:
    from nats30 import CONSUMER, NODES, STREAM, _leader, _transport_error


class Stand:
    def __init__(self, cluster):
        self.cluster = cluster

    def __enter__(self):
        for i in NODES.values():
            routes = ",".join(f"nats://{name}:6222" for name, node in NODES.items() if node != i)
            self.cluster.start(i, [4222], command=[
                "nats-server", "--name", f"n{i}", "--jetstream", "--cluster_name", "gw",
                "--cluster", "nats://0.0.0.0:6222", "--routes", routes, "--no_advertise"])
        self.ports = {i: self.cluster.port(i, 4222) for i in NODES.values()}
        self.leader = self._observe(set(self.ports), create=True)
        self.majority = self.ports.keys() - {self.leader}
        nodes = [self.leader, *sorted(self.majority)]
        self.config = {"nodes": nodes, "ports": [self.ports[i] for i in nodes]}
        return self

    def __exit__(self, *_):
        # Cluster owns all containers. Each observation closes its own socket.
        pass

    def current_leader(self):
        connected = self.cluster.connected()
        if connected not in (self.majority, set(self.ports)):
            raise RuntimeError("No expected NATS majority")
        return self._observe(connected, drained=True)

    def split(self):
        return self._observe(self.majority)

    def minority(self):
        self._observe(self.majority, paused={max(self.majority)})

    def recover(self):
        return self._observe(self.majority)

    def rejoin(self):
        return self._observe(set(self.ports), drained=True)

    def _observe(self, connected, *, paused=frozenset(), **options):
        if (self.cluster.running() != self.ports.keys()
                or self.cluster.connected() != connected or self.cluster.paused() != paused):
            raise RuntimeError("Unexpected NATS cluster membership")
        return asyncio.run(self._poll(connected - paused, **options))

    async def _poll(self, active, *, create=False, drained=False):
        import nats

        async with asyncio.timeout(30):
            # The isolated server may receive a new host mapping on Docker rejoin.
            observer = min(active) if create else min(self.majority)
            port = self.ports[observer]
            nc = await nats.connect(f"nats://127.0.0.1:{port}", allow_reconnect=False,
                                    error_cb=_transport_error, connect_timeout=2,
                                    max_reconnect_attempts=3, reconnect_time_wait=0.25)
            try:
                if len(active) == 1:
                    # Stream metadata can still be served locally. The application's
                    # actual publish, not a metadata lookup, tests quorum loss.
                    await nc.flush(timeout=2)
                    await asyncio.sleep(4)
                    await nc.flush(timeout=2)
                    return
                return await self._ready(nc.jetstream(timeout=2), active, create, drained)
            finally:
                await nc.close()

    @staticmethod
    async def _ready(js, active, create, drained):
        import nats
        from nats.js.errors import BadRequestError, NotFoundError, ServerError, ServiceUnavailableError

        while True:
            try:
                # Either create request can succeed even if its reply times out.
                try:
                    stream = await js.stream_info(STREAM)
                except NotFoundError:
                    if not create:
                        raise
                    stream = await js.add_stream(name=STREAM, subjects=[STREAM], num_replicas=3)
                try:
                    consumer = await js.consumer_info(STREAM, CONSUMER)
                except NotFoundError:
                    if not create:
                        raise
                    consumer = await js.add_consumer(STREAM, durable_name=CONSUMER, num_replicas=3)
                create = False
                leader = _leader(stream.cluster, active)
                if leader and _leader(consumer.cluster, active):
                    if drained and (consumer.num_ack_pending != 0 or consumer.num_pending != 0):
                        raise RuntimeError("Outstanding JetStream deliveries")
                    return leader
            except BadRequestError as error:
                if not create or error.err_code != 10005:
                    raise
            except (nats.errors.TimeoutError, ServiceUnavailableError, ServerError):
                pass  # Stream and consumer leaders can change independently.
            await asyncio.sleep(0.25)
