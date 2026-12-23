"""Publish once and observe the replicated queue outside both consumers."""
import asyncio
import time
from uuid import uuid4

if __package__:
    from . import nats30, rabbit30
    from .redelivery_client import _amqp, _nats
else:
    import nats30
    import rabbit30
    from redelivery_client import _amqp, _nats


def prepare(vm, message):
    if not nats30.MESSAGE.fullmatch(message):
        raise ValueError("Invalid message ID")
    ports = [vm.ports[i] for i in (1, 2, 3)]
    if len(set(ports)) != 3 or any(type(p) is not int or not 1 <= p <= 65535 for p in ports):
        raise ValueError("Invalid broker ports")
    config = dict(kind=vm.kind, ports=ports, messageId=message)
    if vm.kind == "nats_jetstream":
        config.update(stream="GW" + uuid4().hex, consumer="reader")
        leader = asyncio.run(_jetstream(config, {1, 2, 3}, publish=True))
    elif vm.kind == "rabbitmq_quorum":
        config.update(queue=uuid4().hex, user=vm.user, password=vm.password, recordId=uuid4().hex)
        _publish_amqp(config)
        leader = check(vm, config, {1, 2, 3})
    else:
        raise ValueError("Unknown broker")
    return leader, config


def check(vm, config, live, drained=False):
    if vm.kind != config["kind"] or len(live) < 2 or not live <= {1, 2, 3}:
        raise ValueError("Unexpected broker or quorum")
    if vm.kind == "nats_jetstream":
        return asyncio.run(_jetstream(config, live, drained=drained))
    if vm.kind != "rabbitmq_quorum":
        raise ValueError("Unknown broker")
    return _rabbit(vm, config, live, ready=0 if drained else 1, unacked=0)


def in_flight(vm, config, leader):
    """Recheck the live triple at the first pre-ack breakpoint."""
    live = {1, 2, 3}
    if vm.kind != config["kind"] or type(leader) is not int or leader not in live:
        raise ValueError("Unexpected broker or leader")
    if vm.kind == "nats_jetstream":
        current = asyncio.run(_jetstream(config, live, in_flight=True))
    elif vm.kind == "rabbitmq_quorum":
        current = _rabbit(vm, config, live, ready=0, unacked=1)
    else:
        raise ValueError("Unknown broker")
    if current != leader:
        raise RuntimeError("Broker leader changed before host loss")
    return current


def _rabbit(vm, config, live, *, ready, unacked):
    deadline = time.monotonic() + (90 if unacked else 240)
    while time.monotonic() < deadline:
        try:
            rows = [r for r in vm.queues(min(live)) if r["name"] == config["queue"]]
            leader = rabbit30._leader(rows, config["queue"], live)
            if (leader and rows[0]["messages_ready"] == ready
                    and rows[0]["messages_unacknowledged"] == unacked):
                if time.monotonic() > deadline:
                    break
                return leader
        except TimeoutError:
            pass  # Both election and queue statistics can lag the client.
        time.sleep(1)
    raise TimeoutError("RabbitMQ quorum or queue depth did not converge")


def _publish_amqp(config):
    import pika

    with _amqp(config, 1) as channel:
        channel.queue_declare(queue=config["queue"], durable=True, arguments={
            "x-queue-type": "quorum", "x-quorum-initial-group-size": 3})
        channel.confirm_delivery()
        channel.basic_publish(
            exchange="", routing_key=config["queue"], body=config["messageId"].encode("ascii"),
            mandatory=True, properties=pika.BasicProperties(message_id=config["recordId"], delivery_mode=2))


def _jet_leader(stream, consumer, live, drained, in_flight=False):
    leader = nats30._leader(stream.cluster, live)
    if not leader or not nats30._leader(consumer.cluster, live):
        return None
    # WorkQueue retention removes the record itself on acknowledgement.
    depth = stream.state.messages, consumer.num_pending, consumer.num_ack_pending
    if drained and depth != (0, 0, 0):
        return None
    if in_flight and depth != (1, 0, 1):
        return None
    return leader


async def _jetstream(config, live, *, publish=False, drained=False, in_flight=False):
    async with asyncio.timeout(10 if in_flight else 240):
        nc = await _nats(config, min(live))
        try:
            js = nc.jetstream(timeout=15)
            if publish:
                await _ready(js, config, live, create=True)
                name = config["stream"]
                # A lost confirmation must not cause another publication.
                ack = await js.publish(name, config["messageId"].encode("ascii"), stream=name, timeout=30)
                if ack.stream != name or ack.duplicate or ack.seq < 1:
                    raise RuntimeError("Unexpected JetStream publication receipt")
                config["recordId"] = str(ack.seq)
            return await _ready(js, config, live, drained=drained, in_flight=in_flight)
        finally:
            await nc.close()


async def _ready(js, config, live, *, create=False, drained=False, in_flight=False):
    from nats.js.api import RetentionPolicy
    from nats.js.errors import BadRequestError, NotFoundError, ServerError, ServiceUnavailableError

    name, reader = config["stream"], config["consumer"]
    while True:
        try:
            # Resolve lost create replies by looking up both resources first.
            try:
                stream = await js.stream_info(name)
            except NotFoundError:
                if not create:
                    raise
                stream = await js.add_stream(name=name, subjects=[name], num_replicas=3,
                                             retention=RetentionPolicy.WORK_QUEUE)
            try:
                consumer = await js.consumer_info(name, reader)
            except NotFoundError:
                if not create:
                    raise
                consumer = await js.add_consumer(name, durable_name=reader, num_replicas=3, ack_wait=15)
            leader = _jet_leader(stream, consumer, live, drained, in_flight)
            if leader and (create or drained or (stream.state.messages == 1
                                                 and consumer.num_pending + consumer.num_ack_pending == 1)):
                return leader
        except BadRequestError as error:
            if not create or error.err_code != 10005:  # replica placement during startup
                raise
        except (TimeoutError, ServerError, ServiceUnavailableError):
            pass  # The stream and consumer Raft groups elect their leaders independently.
        await asyncio.sleep(0.5)
