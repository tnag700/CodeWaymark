"""Change an isolated broker network at real debugpy stops and replay the proof through MCP."""
import argparse
import copy
import hashlib
import json
from pathlib import Path
import tempfile
import time

if __package__:
    from .catalog30 import Client
    from .cluster30 import Cluster
    from .dap_partition30 import Topology, capture, PHASES
    from .partition_nats import Stand as JetStream
    from .partition_rabbit import Stand as Rabbit
else:
    from catalog30 import Client
    from cluster30 import Cluster
    from dap_partition30 import Topology, capture, PHASES
    from partition_nats import Stand as JetStream
    from partition_rabbit import Stand as Rabbit


BROKERS = {"nats_jetstream": JetStream, "rabbitmq_quorum": Rabbit}


def _controls(run):
    for name, index, change in (
        ("no_disconnect", 1, dict(failures=0)),
        ("same_connection", 1, dict(generation=1)),
        ("same_node", 1, dict(node=run["stops"][0]["recoveryEvent"]["node"])),
        ("no_partition", 1, dict(connected=[1, 2, 3])),
        ("still_quorate", 2, dict(paused=[])),
        ("false_confirm", 2, dict(outcome="ack", receivedId=run["stops"][2]["recoveryEvent"]["messageId"])),
        ("wrong_delivery", 3, dict(receivedId="private-other")),
        ("wrong_process", 3, dict(processId=run["processId"] + 1)),
        ("premature_late_probe", 0, dict(lateProbe=True)),
        ("missing_node", 4, dict(running=[1, 2])),
    ):
        altered = copy.deepcopy(run)
        altered["stops"][index]["recoveryEvent"].update(change)
        yield name, altered
    moved = copy.deepcopy(run)
    moved["stops"][0]["resolvedLine"] += 1
    yield "moved", moved
    yield "truncated", dict(run, stops=run["stops"][:-1])
    yield "wrong_batch", dict(run, batchId="private-other")


def replay(binary, root, request, out):
    raw = json.loads((root / request["trace_file"]).read_bytes())
    run = raw["codewaymarkObservations"]
    events = [s["recoveryEvent"] for s in run["stops"]]
    private = {request["batch_id"], run["sessionId"], "private-other", "private-canary",
               "messageId", "receivedId", "stackFrames", "sessionId", "processId", "batchId"}
    private.update(e["messageId"] for e in events)
    # Keep the indexed workspace immutable throughout every MCP comparison.
    controls = {}
    for name, altered in _controls(run):
        altered["stops"][0]["stackFrames"][0]["variables"] = {"unapproved": "private-canary"}
        control = root / (name + ".jsonl")
        with control.open("x", encoding="utf-8") as file:
            file.write(json.dumps(dict(codewaymarkObservations=altered)) + "\n")
        controls[name] = dict(request, trace_file=control.name)
    client = Client(binary, root)

    def call(tool, **params):
        args = dict(project_path=str(root), budget_tokens=16000, **params)
        reply = client.send("tools/call", dict(name=tool, arguments=args))["structuredContent"]
        assert not reply["next_cursor"]
        assert all(token not in json.dumps(reply) for token in private)
        return reply

    def build(**kwargs):
        page = call("build_flow", file="application.py", symbol="exercise", max_hops=1,
                    page_size=100, include_outcomes=True, **kwargs)
        path = root / page["document"]
        md = path.read_text(encoding="utf-8")
        saved = json.loads(path.with_suffix(".json").read_bytes())
        assert not saved["stale"] and not any(r["provenance"] == "observed" for r in saved["rows"])
        assert all(token not in md and token not in json.dumps(saved) for token in private)
        for hit in saved.get("observations", []):
            assert any(r["kind"] == hit["kind"] and r["data"] == hit["data"] for r in page["rows"])
        return saved, md

    try:
        client.ask("exercise")
        trace = call("inspect_trace", trace_file=request["trace_file"], revision=request["revision"])
        frames = trace["rows"]
        assert not trace["incomplete"] and len(frames) == len(PHASES)
        assert all(f["kind"] == "dap_frame" and f["file"] == "application.py"
                   and f["data"]["breakpoint"] == "verified" for f in frames)
        static, first_md = build()
        assert "observations" not in static
        saved, md = build(observations=request)
        assert static["rows"] == saved["rows"] and "## Видели в запуске" in md
        hit, = saved["observations"]
        assert hit["kind"] == "observed_recovery" and hit["provenance"] == "observed", hit["label"]
        data = hit["data"]
        assert data["broker"] == request["broker"] and data["target"] == "recovery"
        assert data["build"] == request["build_id"] and data["revision"] == request["revision"]
        assert data["scope"] in md and "переподключ" in md.lower()
        for i, (frame, event, stage) in enumerate(zip(frames, events, data["stages"], strict=True)):
            assert stage["line"] == frame["line"] == run["stops"][i]["resolvedLine"]
            assert stage["stop"] == frame["data"]["stop"] == i + 1
            assert data["scope"] == frame["data"]["scope"]
            assert stage["phase"] == PHASES[i]
            assert stage["late_probe"] == event["lateProbe"]
            leader = stage["leader"] or "—"
            prefix = f'| {i + 1} | {stage["line"]} | '
            suffix = f' | {leader} | {stage["node"]} | {stage["generation"]} | `{stage["outcome"]}` |'
            assert any(line.startswith(prefix) and line.endswith(suffix) for line in md.splitlines())
            for field in ("connected", "paused", "leader", "node", "generation", "failures", "outcome"):
                assert stage[field] == event[field], field
        rejected = []
        for name, control in controls.items():
            trial, text = build(observations=control)
            assert trial["incomplete"] and [r["kind"] for r in trial["observations"]] == ["observation_gap"], name
            assert "| Остановка |" not in text and "автоматически переподключился" not in text
            rejected.append(name)
        assert build() == (static, first_md)
        code = (root / "application.py").read_bytes()
        assert hashlib.sha256(code).hexdigest() == data["revision"]
        if out:
            out.mkdir()
            (out / "exercise.md").write_text(md, encoding="utf-8")
            (out / "exercise.json").write_text(json.dumps(saved, ensure_ascii=False, indent=2), encoding="utf-8")
            (out / "application.py").write_bytes(code)
        return dict(observation=hit, rejected=rejected)
    finally:
        client.close()


def verify(binary, kind, image, out=None):
    start = time.monotonic()
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        with Cluster(image) as cluster, BROKERS[kind](cluster) as stand:
            request = capture(root, kind, stand.config, Topology(cluster, stand))
        elapsed = time.monotonic() - start
        result = replay(binary, root, request, out)
    return dict(capture_seconds=round(elapsed, 2), total_seconds=round(time.monotonic()-start, 2), **result)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("broker", choices=BROKERS)
    parser.add_argument("image", help="Full sha256 ID of the local image")
    parser.add_argument("--out", type=Path, help="New folder for the source and both documents")
    args = parser.parse_args()
    if not __debug__ or (args.out and args.out.exists()):
        parser.error("Enable assertions and select a fresh output directory")
    print(json.dumps(verify(args.binary.resolve(strict=True), args.broker, args.image, args.out),
                     ensure_ascii=False, indent=2))
