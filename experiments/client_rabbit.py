"""A single AMQP application session, independent of the test controller."""
import logging
import re
import uuid
from contextlib import contextmanager

_PIKA = logging.getLogger("pika")


class _ConfirmTimeout(TimeoutError):
    """The publish left the transport buffer, but no confirm arrived."""


@contextmanager
def _deadline(connection, seconds, *, publishing=None):
    # pika 1.3.2 dispatches public BlockingConnection timers only outside
    # synchronous RPCs. The adapter timer also runs during basic_publish.
    impl = connection._impl
    frames = impl.frames_sent

    def expire():
        # A nonempty AMQP publication has method, header and body frames.
        # Sending them to the socket still does not establish delivery.
        error = TimeoutError("RabbitMQ RPC deadline exceeded")
        if (publishing is not None and publishing.is_open and connection.is_open
                and impl.frames_sent >= frames + 3 and impl._get_write_buffer_size() == 0
                and publishing._puback_return is None
                and not publishing._message_confirmation_result.is_ready()):
            error = _ConfirmTimeout("RabbitMQ confirm deadline exceeded")
        impl._terminate_stream(error)

    timer = impl._adapter_call_later(seconds, expire)
    try:
        yield
    finally:
        if connection.is_open:
            impl._adapter_remove_timeout(timer)


def _close(connection):
    if connection and connection.is_open:
        with _deadline(connection, 5):
            connection.close()


def _publication(message):
    if not re.fullmatch("[0-9a-f]{32}", message):
        raise ValueError("Expected 32 lowercase hexadecimal characters")
    return message, uuid.uuid4().hex


class Client:
    def __init__(self, config):
        self._nodes = tuple(zip(config["nodes"], config["ports"], strict=True))
        self._queue = config["queue"]
        self._credentials = config["user"], config["password"]
        self._connection = None
        self._pending = None
        self.late_probe = False
        self.failures = self.generation = 0

    def __enter__(self):
        # Connection errors in pika's default logs include endpoint details.
        self._log_level = _PIKA.level
        _PIKA.setLevel(logging.CRITICAL + 1)
        try:
            self._open(0)
        except BaseException:
            _PIKA.setLevel(self._log_level)
            raise
        return self

    def __exit__(self, *_):
        try:
            _close(self._connection)
        finally:
            _PIKA.setLevel(self._log_level)

    def _open(self, index):
        import pika
        node, port = self._nodes[index]
        params = pika.ConnectionParameters(
            host="127.0.0.1", port=port, credentials=pika.PlainCredentials(*self._credentials),
            heartbeat=60, socket_timeout=4, stack_timeout=6, blocked_connection_timeout=8)
        connection = pika.BlockingConnection(params)
        try:
            with _deadline(connection, 6):
                channel = connection.channel()
                channel.confirm_delivery()
                channel.queue_declare(queue=self._queue, passive=True)
        except BaseException:
            _close(connection)
            raise
        self._connection, self._channel = connection, channel
        self._index, self.node = index, node
        self.generation += 1

    def _prepare(self):
        import pika
        if self._connection is None:
            # A confirm deadline deliberately retired this connection.
            self._open(self._index)
            return
        try:
            with _deadline(self._connection, 4):
                self._channel.basic_qos(prefetch_count=1)
        except (pika.exceptions.StreamLostError, pika.exceptions.AMQPHeartbeatTimeout,
                TimeoutError):
            self.failures += 1
            self._open((self._index + 1) % len(self._nodes))

    def _publish(self, publication):
        import pika
        message, receipt = publication
        self._channel.basic_publish(
            exchange="", routing_key=self._queue, mandatory=True, body=message.encode("ascii"),
            properties=pika.BasicProperties(message_id=receipt, delivery_mode=2))

    def probe(self, message):
        import pika
        publication = _publication(message)
        # This RPC needs only the local broker. Its failure is not a failed
        # publisher confirm and must propagate.
        with _deadline(self._connection, 4):
            self._channel.basic_qos(prefetch_count=1)
        try:
            with _deadline(self._connection, 3, publishing=self._channel):
                self._publish(publication)
        except _ConfirmTimeout:
            self._pending = publication
            self._connection = None
            return "timeout"
        except pika.exceptions.NackError as exc:
            if exc.messages:  # Basic.Return is a routing error.
                raise
            return "unavailable"
        raise RuntimeError("RabbitMQ confirmed the minority publication")

    def exchange(self, message):
        publication = _publication(message)
        self._prepare()
        # Never retry once a publish could have reached the broker.
        with _deadline(self._connection, 10):
            self._publish(publication)
            while True:
                method, props, body = self._channel.basic_get(self._queue, auto_ack=False)
                if method is None:
                    raise RuntimeError("Missing RabbitMQ delivery")
                received = body.decode("ascii"), props.message_id
                if received not in (publication, self._pending):
                    raise RuntimeError("Unexpected RabbitMQ delivery")
                self._channel.basic_ack(method.delivery_tag)
                self._channel.queue_declare(queue=self._queue, passive=True)
                if received == publication:
                    return received[0]
                self._pending = None
                self.late_probe = True
