"""Verify Redis deliveries or the loss of a JetStream / RabbitMQ queue leader under DAP."""
import argparse
import copy
import json
import os
import tempfile
import time
from pathlib import Path

from catalog30 import Client
from dap_stream30 import capture
from redis30 import RedisBroker


SOURCE = "Stream/Program.cs"


def controls(root, query, runs):
    def save(name, records):
        path = root / (name + ".jsonl")
        with path.open("x", encoding="utf-8") as writer:
            for record in records:
                writer.write(json.dumps({"codewaymarkObservations": record}) + "\n")
        return dict(query, trace_file=path.name)

    tests = {"reversed": save("reversed", reversed(runs))}
    cases = ["no_ack", "wrong_broker", "duplicate", "foreign_batch"]
    if "failover" in query:
        cases.extend(["other_leader", "other_broker_kind"])
        tests["no_failover"] = {k: v for k, v in query.items() if k != "failover"}
    for case in cases:
        changed = copy.deepcopy(runs)
        reader = changed[1]
        stop = reader["stops"][0]
        stop["stackFrames"][0]["variables"] = {"unapproved": "private-canary"}
        if case == "no_ack":
            del stop["queueEvent"]["acknowledged"]
        elif case == "wrong_broker":
            stop["queueEvent"]["brokerId"] = "private-other"
        elif case == "duplicate":
            repeat = copy.deepcopy(stop)
            repeat["stop"] = 4
            if "failover" in query:
                repeat["queueEvent"]["leaderId"] = query["failover"]["current_leader"]
            reader["stops"].append(repeat)
        elif case == "other_leader":
            stop["queueEvent"]["leaderId"] = "private-other"
        elif case == "other_broker_kind":
            stop["queueEvent"]["brokerKind"] = "private-other"
        else:
            reader["batchId"] = "f" * 32 if query["batch_id"] != "f" * 32 else "a" * 32
        tests[case] = save(case, changed)
    tests["no_batch"] = {k: v for k, v in query.items() if k not in ("batch_id", "failover")}
    return tests


def verified_pairs(runs, trace, hits, md):
    scopes = {r["line"]: r["data"]["scope"] for r in trace["rows"]}
    assert len(trace["rows"]) == 12 and len(set(scopes.values())) == 3
    assert all(r["kind"] == "dap_frame" and r["data"]["breakpoint"] == "verified"
               and r["file"] == SOURCE for r in trace["rows"])
    sent = {s["queueEvent"]["deliveryId"]: s["stop"] for s in runs[0]["stops"]}
    expected = {(sent[s["queueEvent"]["deliveryId"]], s["stackFrames"][0]["line"], s["stop"])
                for run in runs[1:] for s in run["stops"]}
    pairs, readers, correlations = set(), set(), set()
    for hit in hits:
        data = hit["data"]
        line = hit["to"]["line"]
        assert hit["line"] == 16 and data["scope"] == scopes[16]
        assert data["receiver_scope"] == scopes[line] and data["acknowledged"] is True
        assert data["to"].endswith({21: "::ReadA", 26: "::ReadB"}[line])
        assert all(data[key] in md for key in ("consumer", "receiver_scope", "scope", "correlation"))
        pairs.add((data["stop"], line, data["receive_stop"]))
        readers.add((line, data["consumer"]))
        correlations.add(data["correlation"])
    assert pairs == expected and len(pairs) == len(correlations) == 6 and len(readers) == 2
    assert [r["data"]["stop"] for r in hits] == list(range(1, 7))


def replay(binary, root, query, runs, roslyn, out):
    tests = controls(root, query, runs) if roslyn else {}
    private = {"private-canary", "private-other", query["batch_id"], query["trace_file"]}
    for run in runs:
        private.add(run["sessionId"])
        for stop in run["stops"]:
            # A JetStream sequence is a small integer and also occurs as a stop number.
            private.update(v for k, v in stop["queueEvent"].items() if k.endswith("Id")
                           and not (k == "deliveryId" and v.isdecimal() and len(v) < 20))
    private.update('"'+key+'"' for key in ("deliveryId", "leaderId", "messageId", "queueId", "brokerId"))
    env = None if roslyn else dict(os.environ, CODEWAYMARK_ROSLYN=str(root / "absent.dll"))
    client = Client(binary, root, env=env)

    def call(tool, **params):
        params["project_path"] = str(root)
        return client.send("tools/call", dict(name=tool, arguments=params))["structuredContent"]

    def build(request=None, paged=False):
        args = dict(file=SOURCE, symbol="Post", include_inferred=True, include_outcomes=True,
                    max_hops=1, budget_tokens=12000, page_size=7 if paged else 100)
        if request:
            args["observations"] = request
        rows = []
        while True:
            page = call("build_flow", **args)
            rows.extend(page["rows"])
            if not page["next_cursor"]:
                break
            assert page["rows"] and len(rows) < page["total"]
            args["cursor"] = page["next_cursor"]
        path = root / page["document"]
        saved = json.loads(path.with_suffix(".json").read_bytes())
        md = path.read_text(encoding="utf-8")
        assert len(rows) == page["total"] and not saved["stale"]
        assert ("observations" in saved) == bool(request)
        assert ("## Видели в запуске" in md) == any(
            r["kind"] == "observed_queue" for r in saved.get("observations", []))
        assert ("## Неподтверждённые наблюдения" in md) == any(
            r["kind"] == "observation_gap" for r in saved.get("observations", []))
        assert all(row["provenance"] != "observed" for row in saved["rows"])
        for hit in saved.get("observations", []):
            assert any(r["kind"] == hit["kind"] and r["data"] == hit["data"] for r in rows)
        for text in (json.dumps(rows), md, json.dumps(saved)):
            assert all(token not in text for token in private)
        return saved, md

    try:
        client.ask("Post")
        analyzer = json.loads((root / (".codewaymark/cards/" + SOURCE + ".json")).read_bytes())["analyzer"]
        assert analyzer == ("Roslyn" if roslyn else "Tree-sitter")
        trace = call("inspect_trace", trace_file=query["trace_file"], revision=query["revision"],
                     budget_tokens=6000)
        assert not trace["incomplete"] and all(s not in json.dumps(trace) for s in private)
        static, _ = build()
        edges = [r for r in static["rows"] if r["kind"] == "queue"]
        assert len(edges) == (2 if roslyn else 0)
        saved, md = build(query, paged=True)
        assert saved["rows"] == static["rows"]
        hits = saved["observations"]
        assert len(hits) == 6
        if not roslyn:
            assert saved["incomplete"] and all(r["kind"] == "observation_gap" for r in hits)
            return dict(analyzer=analyzer, gaps=len(hits))
        assert all(r["kind"] == "observed_queue" and r["provenance"] == "observed" for r in hits)
        verified_pairs(runs, trace, hits, md)
        if "failover" in query:
            kind = query["failover"]["broker"]
            assert {r["data"]["broker"] for r in hits} == {kind}
            assert [r["data"]["failover"] for r in hits] == ["before"]*2 + ["across"] + ["after"]*3
            assert md.count("отправлено до смены лидера, получено после") == 1
            assert md.count("доставка до смены лидера") == 2 and md.count("доставка после смены лидера") == 3
            assert md.count({"nats_jetstream":"NATS JetStream","rabbitmq_quorum":"RabbitMQ quorum queue"}[kind]) == 6
        counts = {}
        for name, request in tests.items():
            trial, _ = build(request)
            observed = [r for r in trial["observations"] if r["kind"] == "observed_queue"]
            if name == "reversed":
                assert trial == saved
            else:
                assert trial["incomplete"] and any(r["kind"] == "observation_gap" for r in trial["observations"])
                excluded = {"no_batch": {21, 26}, "no_failover": {21, 26}, "foreign_batch": {21}}.get(name, set())
                allowed = [r for r in hits if r["to"]["line"] not in excluded
                           and (excluded or r["to"]["line"] != 21 or r["data"]["receive_stop"] != 1)]
                assert observed == allowed, name
            counts[name] = len(observed)
        assert build()[0] == static
        if out:
            out.mkdir()
            (out / "Post.md").write_text(md, encoding="utf-8")
            (out / "Post.json").write_text(json.dumps(saved, ensure_ascii=False, indent=2), encoding="utf-8")
            (out / "Program.cs").write_bytes((root / SOURCE).read_bytes())
        return dict(analyzer=analyzer, candidates=len(edges), confirmed=counts, deliveries=hits)
    finally:
        client.close()


def verify(binary, debugger, image, out, *, kind="redis"):
    started = time.monotonic()
    progress = {}
    with tempfile.TemporaryDirectory() as first, tempfile.TemporaryDirectory() as second:
        root, fallback = Path(first), Path(second)
        if kind == "redis":
            with RedisBroker(image) as broker:
                query = capture(root, debugger, broker)
                group = broker.verify()
                assert broker.blocked == 2
                group.pop("name")
                progress = dict(blocked_readers=broker.blocked, group=group)
        else:
            from cluster30 import Cluster
            from nats30 import Broker as Nats
            from rabbit30 import Broker as Rabbit
            adapter = {"nats_jetstream": Nats, "rabbitmq_quorum": Rabbit}[kind]
            with Cluster(image) as cluster, adapter(cluster) as broker:
                initial = cluster.running()
                previous = broker.leader
                assert initial == {1, 2, 3} and previous in initial
                query = capture(root, debugger, broker, broker_kind=kind)
                survivors = cluster.running()
                assert survivors == initial - {previous} and broker.leader in survivors
                progress = dict(broker=kind, nodes=sorted(initial), stopped_leader=previous,
                                survivors=sorted(survivors), elected_leader=broker.leader)
        captured = time.monotonic() - started
        runs = [json.loads(line)["codewaymarkObservations"]
                for line in (root / query["trace_file"]).read_bytes().splitlines()]
        (fallback / "Stream").mkdir()
        for path in (SOURCE, query["trace_file"], query["project"]):
            (fallback / path).write_bytes((root / path).read_bytes())
        positive = replay(binary, root, query, runs, True, out)
        negative = replay(binary, fallback, query, runs, False, None)
    return dict(capture_seconds=round(captured, 2), total_seconds=round(time.monotonic()-started, 2),
                **progress, primary=positive, fallback=negative)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("debugger", type=Path)
    parser.add_argument("image", help="Full sha256 ID of a local broker image")
    parser.add_argument("--broker", choices=("redis","nats_jetstream","rabbitmq_quorum"), default="redis")
    parser.add_argument("--out", type=Path, help="New directory for the sample document and its source")
    args = parser.parse_args()
    if not __debug__ or (args.out and args.out.exists()):
        parser.error("Enable assertions and select a fresh output directory")
    print(json.dumps(verify(args.binary.resolve(strict=True), args.debugger.resolve(strict=True),
                            args.image, args.out, kind=args.broker), ensure_ascii=False, indent=2))
