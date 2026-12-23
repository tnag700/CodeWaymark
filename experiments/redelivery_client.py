"""One unacknowledged delivery. Also embedded in the standalone debuggee."""
import asyncio
import logging
from contextlib import ExitStack, contextmanager


async def _nats(config, node):
    import nats

    async def transport_error(error):
        # The default callback prints endpoints. Each operation has a deadline.
        pass

    port = config["ports"][node - 1]
    nc = await nats.connect(f"nats://127.0.0.1:{port}", allow_reconnect=False,
                            error_cb=transport_error, connect_timeout=10,
                            max_reconnect_attempts=2, reconnect_time_wait=0.5)
    if nc._server_info["server_name"] != f"n{node}" or nc.discovered_servers:
        await nc.close()
        raise RuntimeError("Unexpected NATS peer")
    return nc


@contextmanager
def _amqp(config, node):
    import pika

    params = pika.ConnectionParameters(
        host="127.0.0.1", port=config["ports"][node - 1],
        credentials=pika.PlainCredentials(config["user"], config["password"]),
        heartbeat=120, socket_timeout=15, stack_timeout=30, blocked_connection_timeout=60)
    logger = logging.getLogger("pika")
    level = logger.level
    logger.setLevel(logging.CRITICAL + 1)
    try:
        with pika.BlockingConnection(params) as connection:
            # In pika 1.3.2 the adapter timer also runs during blocking RPCs.
            impl = connection._impl
            # The supervisor maps exactly one loopback port to each guest.
            if impl._transport._sock.getpeername() != ("127.0.0.1", config["ports"][node - 1]):
                raise RuntimeError("Unexpected RabbitMQ peer")
            impl._adapter_call_later(90, lambda: impl._terminate_stream(
                TimeoutError("RabbitMQ operation timed out")))
            yield connection.channel()
    finally:
        logger.setLevel(level)


class Delivery:
    def __init__(self, config, node):
        if type(node) is not int or node not in (1, 2, 3):
            raise ValueError("Invalid broker node")
        self._config = config
        self._node = node
        self._stack = ExitStack()

    def __enter__(self):
        config = self._config
        try:
            if config["kind"] == "nats_jetstream":
                self._runner = self._stack.enter_context(asyncio.Runner())
                self._runner.run(self._fetch())
            elif config["kind"] == "rabbitmq_quorum":
                channel = self._stack.enter_context(_amqp(config, self._node))
                self._channel = channel
                method, props, body = channel.basic_get(config["queue"], auto_ack=False)
                if method is None or type(method.redelivered) is not bool:
                    raise RuntimeError("Missing RabbitMQ delivery or redelivery flag")
                self._tag = method.delivery_tag
                self.message = body.decode("ascii")
                self.record = props.message_id
                self.redelivered = method.redelivered
            else:
                raise ValueError("Unknown broker")
            if self.message != config["messageId"] or self.record != config["recordId"]:
                raise RuntimeError("Unexpected broker delivery")
            # Both connection helpers verify their peer before returning.
            self.node = self._node
            return self
        except BaseException:
            self._stack.close()
            raise

    async def _fetch(self):
        config = self._config
        nc = await _nats(config, self._node)
        self._stack.callback(lambda: self._runner.run(nc.close()))
        pull = await nc.jetstream().pull_subscribe_bind(config["consumer"], config["stream"])
        self._msg, = await pull.fetch(1, timeout=60)
        meta = self._msg.metadata
        if (self._msg.subject != config["stream"] or meta.stream != config["stream"]
                or meta.consumer != config["consumer"] or meta.num_delivered < 1):
            raise RuntimeError("Unexpected JetStream delivery")
        self.message = self._msg.data.decode("ascii")
        self.record = str(meta.sequence.stream)
        self.redelivered = meta.num_delivered > 1

    def ack(self):
        if self._config["kind"] == "nats_jetstream":
            reply = self._runner.run(self._msg.ack_sync(timeout=30))
            if reply.headers and reply.headers.get("Status") not in (None, "200"):
                raise RuntimeError("Rejected JetStream acknowledgement")
        else:
            self._channel.basic_ack(self._tag)
            # basic_ack itself has no reply. Wait for a same-channel RPC.
            self._channel.queue_declare(queue=self._config["queue"], passive=True)

    def __exit__(self, *exc):
        return self._stack.__exit__(*exc)
