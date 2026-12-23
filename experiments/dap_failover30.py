"""Give each .NET client a turn only when the corresponding broker leader is ready."""
import re
import socket
import uuid

if __package__:
    from .dap_net30 import _require
else:
    from dap_net30 import _require


class Experiment:
    def __init__(self, kind):
        if kind not in ("nats_jetstream", "rabbitmq_quorum"):
            raise ValueError("Unsupported cluster experiment")
        self.kind = kind
        self.scope = tuple(uuid.uuid4().hex for _ in range(3))
        self.leaders = {node: uuid.uuid4().hex for node in (1, 2, 3)}
        self.listeners = {}
        self.clients = {}
        self.records = {"Post": [], "ReadA": [], "ReadB": []}

    def listen(self, jobs, role, consumer):
        listener = jobs.enter_context(socket.socket())
        listener.bind(("127.0.0.1", 0))
        listener.listen(1)
        listener.settimeout(20)
        self.listeners[role] = listener, consumer or "-"
        return listener.getsockname()[1]

    def _turn(self, broker, role):
        transport, reader = self.clients[role]
        _, consumer = self.listeners[role]
        _require(reader.readline(96) == f"ready {self.scope[0]} {consumer}\n".encode("ascii"),
                 "Unexpected fixture client or turn")
        transport.sendall(b"go\n")
        request = reader.readline(64)
        leader = broker.current_leader()
        _require(leader == broker.leader, "Unexpected queue leader before operation")
        if role == "Post":
            match = re.fullmatch(rb"send ([0-9a-f]{32})\n", request)
            _require(match, "Missing publication request")
            message = match[1].decode("ascii")
            receipt = broker.send(message)
            reply = receipt
        else:
            _require(request == b"receive\n", "Missing delivery request")
            message, receipt = broker.receive()
            reply = f"{message} {receipt} ack"
        _require(broker.current_leader() == leader, "Queue leader changed during operation")
        self.records[role].append((message, receipt, self.leaders[leader]))
        transport.sendall((reply + "\n").encode("ascii"))

    def execute(self, jobs, broker):
        for role, (listener, _) in self.listeners.items():
            transport = jobs.enter_context(listener.accept()[0])
            transport.settimeout(20)
            self.clients[role] = transport, jobs.enter_context(transport.makefile("rb"))
        first = broker.leader
        for role in ("Post", "Post", "Post", "ReadA", "ReadB"):
            self._turn(broker, role)
        _require(broker.leader == first, "Unexpected leader before fault")
        broker.failover()
        second = broker.leader
        _require(second in self.leaders and first != second, "Queue leader did not change")
        # No new send is permitted until the outstanding message has survived the election.
        self._turn(broker, "ReadA")
        _require(self.records["ReadA"][-1][:2] == self.records["Post"][2][:2],
                 "The confirmed outstanding message was not recovered")
        for role in ("Post", "Post", "Post", "ReadB", "ReadA", "ReadB"):
            self._turn(broker, role)
        _require(broker.leader == second, "Unexpected leader after fault")
        self.expectation = dict(broker=self.kind, broker_id=self.scope[0],
                                queue_id=self.scope[1], group_id=self.scope[2],
                                previous_leader=self.leaders[first], current_leader=self.leaders[second])

    def bind(self, runs):
        for role, run in zip(("Post", "ReadA", "ReadB"), runs, strict=True):
            for record, stop in zip(self.records[role], run["stops"], strict=True):
                event = stop["queueEvent"]
                _require(record[:2] == (event["messageId"], event["deliveryId"]),
                         "DAP output differs from the broker receipt")
                event.update(brokerKind=self.kind, leaderId=record[2])
