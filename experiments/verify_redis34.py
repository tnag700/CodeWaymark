"""Replay a real Redis Streams batch against the MCP OTLP and DAP readers."""

import argparse
import ctypes
import hashlib
import json
import os
import tempfile
import time
import uuid
from collections import Counter
from contextlib import closing
from copy import deepcopy
from pathlib import Path

from catalog30 import Client
import dap_net30 as net
import dap_stream30 as stream
from redis30 import RedisBroker
from verify_dap_stream30 import SOURCE


# Instrument only the disposable .NET fixture. Real Activity IDs cross Redis
# with the message. Each process exports its spans while executing the test.
EMITTER = r'''
    private void Export(System.Diagnostics.Activity activity, string message, string entry,
                        int line, object[] links)
    {
        activity.Stop();
        using var key = new System.IO.MemoryStream();
        foreach (var field in new[] {
            "redis.v1", Environment.GetEnvironmentVariable("CW_BATCH"),
            Environment.GetEnvironmentVariable("CW_BUILD"), broker, queue, group, message, entry
        }) {
            var bytes = System.Text.Encoding.UTF8.GetBytes(field!);
            var size = new byte[4];
            System.Buffers.Binary.BinaryPrimitives.WriteInt32BigEndian(size, bytes.Length);
            key.Write(size);
            key.Write(bytes);
        }
        var attempt = Convert.ToHexStringLower(SHA256.HashData(key.ToArray()))[..32];
        var start = (activity.StartTimeUtc - DateTime.UnixEpoch).Ticks * 100;
        var span = new {
            traceId = activity.TraceId.ToString(), spanId = activity.SpanId.ToString(),
            name = activity.OperationName, links,
            startTimeUnixNano = start.ToString(),
            endTimeUnixNano = (start + activity.Duration.Ticks * 100).ToString(),
            attributes = new object[] {
                new { key = "code.file.path", value = new { stringValue = "Stream/Program.cs" } },
                new { key = "code.line.number", value = new { intValue = line.ToString() } },
                new { key = "codewaymark.attempt.id", value = new { stringValue = attempt } }
            }
        };
        File.AppendAllText($"events-{Environment.ProcessId}.jsonl",
            System.Text.Json.JsonSerializer.Serialize(span) + "\n");
    }
'''


def instrument(source):
    text = source.read_text(encoding="utf-8")
    # Keep every original call site intact, including its line and column.
    replacements = [
        ('Send("XADD", queue, "*", "message", message.Id);',
         '''using var activity = new System.Diagnostics.Activity("send").Start();
        Send("XADD", queue, "*", "message", message.Id, "trace", activity.TraceId.ToString(),
             "span", activity.SpanId.ToString());'''),
        ('Console.WriteLine($"send ',
         '''Export(activity, message.Id, entry, new System.Diagnostics.StackFrame(1, true).GetFileLineNumber(), []);
        Console.WriteLine($"send '''),
        ('Send("XREADGROUP",',
         '''using var activity = new System.Diagnostics.Activity("receive").Start();
        Send("XREADGROUP",'''),
        ('Line() != "*2" || Bulk() != "message"', 'Line() != "*6" || Bulk() != "message"'),
        ('Send("XACK",',
         '''if (Bulk() != "trace") throw new InvalidDataException();
        var traceId = Bulk();
        if (Bulk() != "span") throw new InvalidDataException();
        var spanId = Bulk();
        Send("XACK",'''),
        ('Console.WriteLine($"receive ',
         '''Export(activity, id, entry, new System.Diagnostics.StackFrame(1, true).GetFileLineNumber(),
               [new { traceId, spanId }]);
        Console.WriteLine($"receive '''),
        ('private void Send(params', EMITTER + '\n    private void Send(params'),
    ]
    for before, after in replacements:
        net._require(text.count(before) == 1, "Redis fixture changed")
        text = text.replace(before, after)
    source.write_text(text, encoding="utf-8", newline="\n")


def capture(root, debugger, image):
    root, debugger = net._paths(root, debugger)
    inputs = net._stage(root, ("Stream",), stream.FIXTURE, appendix=stream.FIXTURE / "Redis.cs.in")
    source = root / SOURCE
    project = source.with_name("Stream.csproj")
    instrument(source)
    inputs[source] = hashlib.sha256(source.read_bytes()).hexdigest()
    revision = net._fingerprint({p.relative_to(root).as_posix(): h for p, h in inputs.items()})
    batch = uuid.uuid4().hex
    with net._environment(debugger) as (adapter, scratch, env):
        env.update(DOTNET_PROCESSOR_COUNT="4", MSBUILDDISABLENODEREUSE="1")
        dll, files, build = net._build_fixture(project, scratch, env, inputs)
        env.update(CW_BUILD=build, CW_BATCH=batch)
        with RedisBroker(image) as broker:
            runs = stream._sessions(adapter, env, source, dll, files, broker, None)
            progress = broker.verify()
            del progress["name"]
            progress["blocked"] = broker.blocked
    net._check_files(inputs)
    query = dict(revision=revision, batch_id=batch, project="Stream/Stream.csproj",
                 build_id=build, target="queue")
    resources = []
    for run in runs:
        run.update(project=query["project"], projectSha256=inputs[project],
                   revision=revision, buildId=build, batchId=batch, testPassed=True)
        path = source.parent / f"events-{run['processId']}.jsonl"
        spans = [json.loads(row) for row in path.read_text(encoding="utf-8").splitlines()]
        resources.append(dict(resource=dict(attributes=[
            dict(key="vcs.ref.head.revision", value=dict(stringValue=revision))
        ]), scopeSpans=[dict(spans=spans)]))
        for stop, span in zip(run["stops"], spans, strict=True):
            event = stop["queueEvent"]
            key = ["redis.v1", batch, build, event["brokerId"], event["queueId"],
                   event["groupId"], event["messageId"], event["deliveryId"]]
            packed = b"".join(len(b).to_bytes(4, "big") + b for b in map(str.encode, key))
            attempt = hashlib.sha256(packed).hexdigest()[:32]
            net._require(event["kind"] == span["name"] and
                         span["attributes"][2]["value"]["stringValue"] == attempt,
                         "Independent attempt fingerprints disagree")
            event["otlp"] = dict(traceId=span["traceId"], spanId=span["spanId"], attemptId=attempt)
            stop["stackFrames"][0]["variables"] = {"ignored": "private-canary"}
            span["attributes"].append(dict(key="message.body", value=dict(stringValue="private-canary")))
    return query, progress, runs, resources


def mutate(case, runs, resources):
    received = resources[1]["scopeSpans"][0]["spans"]
    first = received[0]
    event = runs[1]["stops"][0]["queueEvent"]
    if case == "missing_link":
        first["links"] = []
    elif case == "wrong_link":
        first["links"] = received[1]["links"]
    elif case == "duplicate":
        first["links"] *= 2
    elif case == "missing_tags":
        for run in runs:
            for stop in run["stops"]:
                if stop["queueEvent"]["deliveryId"] == event["deliveryId"]:
                    del stop["queueEvent"]["otlp"]
    elif case == "foreign_attempt":
        first["attributes"][2]["value"]["stringValue"] = "e" * 32
    elif case == "foreign_tags":
        # A complete, valid pair for another message at the very same call sites.
        other = runs[1]["stops"][1]["queueEvent"]
        sent = {s["queueEvent"]["deliveryId"]:s["queueEvent"] for s in runs[0]["stops"]}
        sent[event["deliveryId"]]["otlp"] = sent[other["deliveryId"]]["otlp"]
        event["otlp"] = other["otlp"]
    elif case == "wrong_site":
        first["attributes"][1]["value"]["intValue"] = "26"
    elif case == "no_export":
        resources.clear()
    elif case == "no_stops":
        for run in runs:
            run["stops"] = [s for s in run["stops"] if s["queueEvent"]["deliveryId"] != event["deliveryId"]]
    elif case == "reversed":
        resources.reverse()
        runs.reverse()


def replay(binary, root, query, runs, resources):
    private = {query["batch_id"], "private-canary"}
    for run in runs:
        private.add(run["sessionId"])
        for stop in run["stops"]:
            private.update(stop["queueEvent"]["otlp"].values())
            private.update(value for key, value in stop["queueEvent"].items() if key.endswith("Id"))
    cases = ("intact", "missing_link", "wrong_link", "missing_tags", "duplicate",
             "foreign_attempt", "foreign_tags", "wrong_site", "no_export", "reversed", "no_stops")
    # Do not mutate the indexed checkout while a request is being evaluated.
    for case in cases:
        current, spans = deepcopy(runs), deepcopy(resources)
        mutate(case, current, spans)
        records = [dict(codewaymarkObservations=run) for run in current]
        if spans:
            records.append(dict(resourceSpans=spans))
        (root / f"{case}.jsonl").write_text("".join(json.dumps(r) + "\n" for r in records), encoding="utf-8")
    counts = {}
    with closing(Client(binary, root)) as client:
        client.ask("Post")

        def call(name, **args):
            args.update(project_path=str(root), budget_tokens=12000, page_size=100)
            page = client.send("tools/call", dict(name=name, arguments=args))["structuredContent"]
            net._require(page["next_cursor"] is None, "Unexpected extra page")
            net._require(all(item not in json.dumps(page) for item in private), "Raw event disclosed")
            return page

        for case in cases:
            path = root / f"{case}.jsonl"
            if case == "intact":
                trace = call("inspect_trace", trace_file=path.name, revision=query["revision"])
                kinds = Counter(r["kind"] for r in trace["rows"])
                net._require(not trace["incomplete"] and kinds == {"dap_frame":12, "span":12, "link":6},
                             "Missing independent DAP or OTLP observations")
                links = {(r["data"]["from_span"], r["data"]["to_span"])
                         for r in trace["rows"] if r["kind"] == "link"}
            page = call("build_flow", file=SOURCE, symbol="Post", include_inferred=True,
                        include_outcomes=True, max_hops=1, observations=dict(query, trace_file=path.name),
                        behavior_version=2)
            doc = root / page["document"]
            saved = json.loads(doc.with_suffix(".json").read_bytes())
            markdown = doc.read_text(encoding="utf-8")
            text = markdown + json.dumps(saved)
            net._require(all(item not in text for item in private), "Raw event persisted")
            observed = [r for r in page["rows"] if r["kind"] == "observed_queue"]
            gaps = [r for r in page["rows"] if r["kind"] == "observation_gap"]
            expected = 0 if case in ("intact", "reversed") else 6 if case == "no_export" else 1
            net._require(len(observed) == 6 - expected and len(gaps) == expected, f"{case} count")
            net._require(("## Видели в запуске" in markdown) == bool(observed), f"{case} hits heading")
            net._require(("## Неподтверждённые наблюдения" in markdown) == bool(gaps), f"{case} gaps heading")
            net._require(markdown.count("OTLP · попытка") == len(observed), f"{case} Markdown")
            net._require(len(saved["observations"]) == 6, f"{case} saved observations")
            if expected:
                status = "missing" if case in ("missing_link", "missing_tags", "no_export", "no_stops") else "conflict"
                net._require(page["incomplete"] and all(r["data"]["signals"]["otlp"] == status for r in gaps),
                             f"{case} gap status")
            pairs, attempts = set(), set()
            for row in observed:
                data = row["data"]
                net._require(data.get("signals") == dict(test="passed", debugger="site_reached",
                             broker="acknowledged", storage="not_measured", otlp="linked"),
                             "Missing source-specific signals")
                pair = data["otlp"]
                net._require(pair["contract"] == "redis.v1", "Unexpected contract")
                net._require(all(pair[k] in markdown for k in ("from_span", "to_span", "attempt")),
                             "Published Markdown does not identify this attempted delivery")
                pairs.add((pair["from_span"], pair["to_span"]))
                attempts.add(pair["attempt"])
            net._require(pairs <= links and len(pairs) == len(attempts) == len(observed),
                         f"{case} linked spans or attempts")
            counts[case] = len(observed)
    return dict(observed=counts, trace=dict(kinds))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("debugger", type=Path)
    parser.add_argument("image", help="Full sha256 ID of an existing local Redis image")
    parser.add_argument("--output", type=Path)
    args = parser.parse_args()
    kernel = ctypes.windll.kernel32
    kernel.SetErrorMode(kernel.GetErrorMode() | 3)
    os.environ["DOTNET_PROCESSOR_COUNT"] = "4"
    binary = args.binary.resolve(strict=True)
    start = time.monotonic()
    with tempfile.TemporaryDirectory(prefix="cw-redis-") as work:
        root = Path(work)
        query, progress, runs, resources = capture(root, args.debugger, args.image)
        report = replay(binary, root, query, runs, resources)
    report.update(group=progress, seconds=round(time.monotonic() - start, 2),
                  binary_sha256=hashlib.sha256(binary.read_bytes()).hexdigest())
    print(json.dumps(report))
    if args.output:
        args.output.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
