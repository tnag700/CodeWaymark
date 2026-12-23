"""Single-session client copied into the standalone debugpy experiment."""
import asyncio
import re


STREAM = "GW"
CONSUMER = "reader"


class Client:
    def __init__(self, config):
        nodes, ports = config["nodes"], config["ports"]
        if (len(nodes) != 3 or set(nodes) != {1, 2, 3} or len(ports) != 3
                or len(set(ports)) != 3 or any(type(p) is not int or not 1 <= p <= 65535 for p in ports)):
            raise ValueError("Invalid NATS cluster configuration")
        self._nodes = tuple(nodes)
        self._ports = tuple(ports)
        self._runner = asyncio.Runner()
        self._nc = None
        self.generation = self.failures = 0
        self._probe = None
        self.late_probe = False

    def __enter__(self):
        try:
            self._runner.run(self._open(0))
            return self
        except BaseException:
            self.__exit__()
            raise

    def __exit__(self, *_):
        try:
            if self._nc:
                self._runner.run(self._nc.close())
        finally:
            self._runner.close()

    async def _error(self, error):
        # The default nats-py callback logs endpoints.
        self._transport_error = error

    async def _open(self, index):
        import nats

        self._transport_error = None
        async with asyncio.timeout(8):
            self._nc = await nats.connect(
                f"nats://127.0.0.1:{self._ports[index]}", allow_reconnect=False,
                error_cb=self._error, connect_timeout=2, max_reconnect_attempts=2,
                reconnect_time_wait=0.25, ping_interval=2, max_outstanding_pings=3)
            # nats-py 2.13.1 does not expose server_name via its public properties.
            if (self._nc._server_info["server_name"] != f"n{self._nodes[index]}"
                    or self._nc.discovered_servers):
                raise RuntimeError("Unexpected NATS peer")
            self._js = self._nc.jetstream(timeout=4)
            self._pull = await self._js.pull_subscribe_bind(CONSUMER, STREAM)
            await self._nc.flush(timeout=2)
        self._index = index
        self.node = self._nodes[index]
        self.generation += 1

    async def _check(self):
        from nats.errors import ConnectionClosedError, FlushTimeoutError, StaleConnectionError

        try:
            await self._nc.flush(timeout=2)
        except (ConnectionClosedError, FlushTimeoutError, StaleConnectionError, ConnectionError):
            self.failures += 1
            await self._nc.close()
            await self._open((self._index + 1) % 3)

    def exchange(self, message):
        return self._runner.run(self._exchange(message))

    async def _exchange(self, message):
        if not re.fullmatch("[0-9a-f]{32}", message):
            raise ValueError("Invalid JetStream message")
        await self._check()
        # A failed publish may already have reached the log. Never repeat it.
        ack = await self._js.publish(STREAM, message.encode("ascii"), stream=STREAM)
        if ack.stream != STREAM or ack.duplicate or ack.seq < 1:
            raise RuntimeError("Invalid JetStream publication receipt")
        while True:
            record, = await self._pull.fetch(1, timeout=5)
            metadata = record.metadata
            if metadata.stream != STREAM or metadata.consumer != CONSUMER or record.subject != STREAM:
                raise RuntimeError("Unexpected JetStream delivery")
            body = record.data.decode("ascii")
            seq = metadata.sequence.stream
            late = body == self._probe and not self.late_probe and 0 < seq < ack.seq
            if not late and (body != message or seq != ack.seq):
                raise RuntimeError("Mismatched JetStream delivery")
            result = await record.ack_sync(timeout=4)
            if result.headers and result.headers.get("Status") not in (None, "200"):
                raise RuntimeError("Rejected JetStream acknowledgement")
            if not late:
                return body
            self.late_probe = True

    def probe(self, message):
        if not re.fullmatch("[0-9a-f]{32}", message) or self._probe is not None:
            raise ValueError("Invalid JetStream probe")
        return self._runner.run(self._attempt(message))

    async def _attempt(self, message):
        import nats.errors
        from nats.js.errors import NoStreamResponseError, ServiceUnavailableError

        if self.node != self._nodes[1]:
            raise RuntimeError("Probe requires the surviving NATS connection")
        await self._nc.flush(timeout=2)
        sent = self._nc.stats["out_msgs"]
        self._probe = message
        try:
            await self._js.publish(STREAM, message.encode("ascii"), stream=STREAM, timeout=3)
        except nats.errors.TimeoutError as error:
            # Flush and drain timeouts are local transport failures.
            if type(error) is not nats.errors.TimeoutError:
                raise
            outcome = "timeout"
        except (NoStreamResponseError, ServiceUnavailableError):
            outcome = "unavailable"
        else:
            raise RuntimeError("JetStream confirmed publication without a quorum")
        # A PONG on the same connection confirms the request made it to the server.
        await self._nc.flush(timeout=2)
        if self._transport_error or self._nc.stats["out_msgs"] != sent + 1:
            raise RuntimeError("Unverified JetStream probe")
        return outcome
