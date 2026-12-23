"""Verify broker VM loss, redelivery and a single SQLite effect through DAP and MCP."""
import argparse
import copy
import hashlib
import json
from pathlib import Path
import secrets
import tempfile
import time

if __package__:
    from . import redelivery_broker as broker
    from .catalog30 import Client
    from .dap_redelivery30 import capture
    from .vm30 import Machines, cohort, KINDS
else:
    import redelivery_broker as broker
    from catalog30 import Client
    from dap_redelivery30 import capture
    from vm30 import Machines, cohort, KINDS


def exercise(root, vm):
    leader, config = broker.prepare(vm, secrets.token_hex(16))
    survivors = set(range(1, 4)) - {leader}
    elected = None

    def first_loss():
        # The debuggee is paused on the actual ack call, before executing it.
        broker.in_flight(vm, config, leader)
        return vm.power_off(leader)

    def recovered():
        nonlocal elected
        elected = broker.check(vm, config, survivors)
        boots = vm.boots()
        cohort(vm.before, boots, leader)
        return elected, boots

    request = capture(root, vm.kind, config, leader, first_loss, recovered)
    final = broker.check(vm, config, survivors, drained=True)
    cohort(vm.before, vm.boots(), leader)
    if final != elected or final not in survivors:
        raise RuntimeError("Unexpected final leader")
    return request


def _controls(runs):
    original = runs[0]["stops"][0]["redeliveryEvent"]
    retry = runs[1]["stops"][0]["redeliveryEvent"]
    for name, run, stop, change in (
        ("no_loss", 1, 0, dict(boots=original["boots"])),
        ("rebooted_survivor", 1, 1, dict(boots=["other" if b else None for b in retry["boots"]])),
        ("unchanged_leader", 1, 0, dict(leader=original["leader"])),
        ("wrong_peer", 1, 1, dict(node=original["leader"])),
        ("no_termination", 0, 0, dict(terminatedBeforeAck=False)),
        ("ack_before_failure", 0, 0, dict(acknowledged=True)),
        ("missing_commit", 0, 0, dict(applied=False)),
        ("other_message", 1, 0, dict(messageId="private-other")),
        ("other_record", 1, 1, dict(recordId="private-other")),
        ("not_redelivered", 1, 0, dict(redelivered=False)),
        ("applied_twice", 1, 0, dict(applied=True)),
        ("second_effect", 1, 1, dict(effects=2)),
        ("no_final_ack", 1, 1, dict(acknowledged=False)),
    ):
        altered = copy.deepcopy(runs)
        altered[run]["stops"][stop]["redeliveryEvent"].update(change)
        yield name, altered
    for name, field, value in (
        ("same_consumer", "processId", runs[0]["processId"]),
        ("reused_session", "sessionId", runs[0]["sessionId"]),
        ("wrong_batch", "batchId", "private-other"),
        ("wrong_build", "buildId", "private-other"),
    ):
        yield name, [runs[0], dict(runs[1], **{field: value})]
    missing = copy.deepcopy(runs)
    del missing[0]["stops"][0]["redeliveryEvent"]["node"]
    yield "missing_peer", missing
    moved = copy.deepcopy(runs)
    moved[1]["stops"][0]["resolvedLine"] += 1
    yield "moved", moved
    yield "missing_retry", runs[:1]
    yield "reversed", runs[::-1]


def _save_controls(root, runs, request):
    queries = {}
    for name, changed in _controls(runs):
        path = root / (name + ".jsonl")
        with path.open("x", encoding="utf-8") as file:
            for run in changed:
                trial = copy.deepcopy(run)
                trial["stops"][0]["stackFrames"][0]["variables"] = {"unapproved": "private-canary"}
                file.write(json.dumps(dict(codewaymarkObservations=trial)) + "\n")
        queries[name] = dict(request, trace_file=path.name)
    return queries


def _verify_stages(hit, frames, runs, request, md):
    assert hit["kind"] == "observed_redelivery" and hit["provenance"] == "observed", hit["label"]
    data = hit["data"]
    assert data["target"] == "redelivery" and data["broker"] == request["broker"]
    assert data["revision"] == request["revision"] and data["build"] == request["build_id"]
    assert data["scope"] != data["retry_scope"] and len(data["stages"]) == len(frames) == 3
    assert "повторная доставка" in md and "один зафиксированный эффект" in md
    seen = {(frame["data"]["scope"], frame["data"]["stop"]): frame for frame in frames}
    stages = iter(data["stages"])
    for process, (run, scope) in enumerate(zip(runs, [data["scope"], data["retry_scope"]], strict=True), 1):
        assert scope in md
        for stop in run["stops"]:
            stage = next(stages)
            frame = seen.pop((scope, stop["stop"]))
            assert frame["kind"] == "dap_frame" and frame["data"]["breakpoint"] == "verified"
            assert frame["file"] == "application.py" and frame["line"] == stage["line"] == stop["resolvedLine"]
            event = stop["redeliveryEvent"]
            assert stage["stop"] == stop["stop"]
            assert stage["live"] == [i for i, boot in enumerate(event["boots"], 1) if boot]
            for field in ("leader", "phase", "redelivered", "applied", "effects", "acknowledged"):
                assert stage[field] == event[field]
            assert f'| {process} | {stage["stop"]} | {stage["line"]} |' in md


def replay(binary, root, request, out):
    runs = [json.loads(line)["codewaymarkObservations"]
            for line in (root / request["trace_file"]).read_bytes().splitlines()]
    first = runs[0]["stops"][0]["redeliveryEvent"]
    controls = _save_controls(root, runs, request)
    hidden = {request["batch_id"], first["messageId"], *first["boots"], "private-other",
              "private-canary", "messageId", "recordId", "processId", "sessionId", "stackFrames"}
    hidden.update(run["sessionId"] for run in runs)
    if len(first["recordId"]) > 10:
        hidden.add(first["recordId"])
    client = Client(binary, root)

    def call(tool, **params):
        args = dict(project_path=str(root), budget_tokens=16000, **params)
        reply = client.send("tools/call", dict(name=tool, arguments=args))["structuredContent"]
        assert not reply["next_cursor"]
        assert all(token not in json.dumps(reply) for token in hidden)
        return reply

    def build(**kwargs):
        page = call("build_flow", file="application.py", symbol="exercise", max_hops=1,
                    page_size=100, include_outcomes=True, **kwargs)
        path = root / page["document"]
        md = path.read_text(encoding="utf-8")
        saved = json.loads(path.with_suffix(".json").read_bytes())
        assert not saved["stale"] and not any(r["provenance"] == "observed" for r in saved["rows"])
        assert all(token not in md and token not in json.dumps(saved) for token in hidden)
        for hit in saved.get("observations", []):
            assert any(r["kind"] == hit["kind"] and r["data"] == hit["data"] for r in page["rows"])
        return saved, md

    try:
        client.ask("exercise")
        trace = call("inspect_trace", trace_file=request["trace_file"], revision=request["revision"])
        assert not trace["incomplete"]
        static, first_md = build()
        assert "observations" not in static
        saved, md = build(observations=request)
        assert saved["rows"] == static["rows"]
        hit, = saved["observations"]
        _verify_stages(hit, trace["rows"], runs, request, md)
        for name, altered in controls.items():
            trial, text = build(observations=altered)
            assert trial["incomplete"] and [r["kind"] for r in trial["observations"]] == ["observation_gap"], name
            assert "| Процесс |" not in text and "один зафиксированный эффект" not in text
        assert build() == (static, first_md)
        code = (root / "application.py").read_bytes()
        assert hashlib.sha256(code).hexdigest() == request["revision"]
        if out:
            out.mkdir()
            (out / "exercise.md").write_text(md, encoding="utf-8")
            (out / "exercise.json").write_text(json.dumps(saved, ensure_ascii=False, indent=2), encoding="utf-8")
            (out / "application.py").write_bytes(code)
        return dict(observation=hit, rejected=list(controls))
    finally:
        client.close()


def verify(binary, kind, image, out=None):
    start = time.monotonic()
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        with Machines(image, kind) as vm:
            request = exercise(root, vm)
        captured = time.monotonic() - start
        result = replay(binary, root, request, out)
    return dict(capture_seconds=round(captured, 2), total_seconds=round(time.monotonic()-start, 2), **result)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("broker", choices=KINDS)
    parser.add_argument("image", help="Local sha256 ID built from experiments/host_vm")
    parser.add_argument("--out", type=Path, help="New folder for source, Markdown and JSON")
    args = parser.parse_args()
    if not __debug__ or (args.out and args.out.exists()):
        parser.error("Enable assertions and select a fresh output directory")
    print(json.dumps(verify(args.binary.resolve(strict=True), args.broker, args.image, args.out),
                     ensure_ascii=False, indent=2))
