"""Replay the QwenShoggoth background queue report on a disposable Git export."""
import argparse
from contextlib import closing
from hashlib import sha256
import json
from pathlib import Path
import time

from catalog30 import Client
from snapshot30 import export_snapshot, temporary_snapshot
from verify_semantics31 import require

REVISION = "602a49242ce2f4eed4090ceb7da4bd50db97949d"
CORE = "src/Shoggoth.Core/Background/"
HOST = "src/Shoggoth.Host/BackgroundJobRunnerService.cs"
RAZOR = "src/Shoggoth.Host/Components/Pages/Background.razor"
RUNNER = CORE + "BackgroundJobRunner.cs"
FACADE = CORE + "BackgroundJobs.cs"
QUEUE = CORE + "BackgroundJobQueue.cs"
STORE = "src/Shoggoth.Infrastructure/Storage/JsonBackgroundJobStore.cs"
FIELDS = {
    "Retry": dict(enumerate(("Status", "Attempts", "LastError", "CooldownUntil", "UpdatedAt"), 226)),
    "CompleteStep": dict(enumerate(("CompletedSteps", "DispatchingStep", "UpdatedAt"), 97)),
}


def queries():
    """The original 27 requests plus directed controls for both Task.Run sites."""
    for name, file in (("cov", RUNNER), ("hostcov", HOST), ("queue_cov", QUEUE), ("razor", RAZOR)):
        yield name, "inspect_coverage", dict(file=file)
    for name, file, symbol, line, hops, target, destination in (
        ("take", RUNNER, "RunAsync", None, 3, "Save", STORE),
        ("trace_test", RAZOR, "Retry", 214, 5, "Save", None),
        ("flowtojob", "src/Shoggoth.Core/Projects/ProjectNameTrigger.cs", "OnAgentEvent", None, 4, "Enqueue", QUEUE),
        ("traceHtoJob", HOST, "ExecuteAsync", 17, 5, "ProcessJobAsync", RUNNER),
        ("procRaw", RUNNER, "RunAsync", 80, 5, "ProcessJobAsync", None),
        ("traceFree", HOST, "ExecuteAsync", 17, 4, None, None),
        ("traceFacade", HOST, "ExecuteAsync", 17, 4, "RunAsync", FACADE),
    ):
        yield name, "trace_flow", dict(file=file, symbol=symbol, line=line, max_hops=hops, target_symbol=target,
                                       target_file=destination, include_inferred=True, include_outcomes=True)
    for name, path in (("run", RUNNER), ("host", HOST)):
        yield name, "analyze_async", dict(path=path)
    for name, path, symbol, line, kind, direction in (
        ("notify", RUNNER, "Emit", None, "dispatch", None),
        ("asyncIn", RUNNER, "ProcessJobAsync", 195, "call", "incoming"),
        ("asyncOut", RUNNER, "RunAsync", 80, "call", "outgoing"),
        ("hostOut", HOST, "ExecuteAsync", 17, "call", "outgoing"),
        ("facadeIn", FACADE, "RunAsync", 110, "call", "incoming"),
        ("archretry", QUEUE, "Retry", None, "state", "outgoing"),
        ("qstatus", QUEUE, "CompleteStep", 90, "state", None),
        ("predicate", QUEUE, "Get", 243, "state", "outgoing"),
        ("state", QUEUE, None, None, "state", None),
    ):
        yield name, "get_architecture", dict(path=path, level="symbol", symbol=symbol, line=line,
                                             kind=kind, direction=direction)
    context = dict(file=RUNNER, symbol="ProcessJobAsync", include_inferred=True, structured=True)
    yield "handle", "get_context", dict(**context, slice=True, value="job", depth=2)
    yield "steps", "get_context", dict(**context, control_flow=True)
    for name, file, symbol, line, inferred in (
        ("take_s", QUEUE, "TryDequeue", None, False),
        ("job", RUNNER, "ProcessJobAsync", None, True),
        ("progress", QUEUE, "CompleteStep", None, True),
        ("stateRetry", QUEUE, "Retry", None, False),
        ("recover", QUEUE, "Requeue", None, True),
        ("hostctx", HOST, "ExecuteAsync", 17, True),
        ("facade", FACADE, "RunAsync", 110, True),
    ):
        yield name, "get_context", dict(file=file, symbol=symbol, line=line, structured=True, wait_for_index=True,
                                        **(dict(depth=1, include_inferred=True) if inferred else {}))
    yield "flow", "build_flow", dict(file=RUNNER, symbol="ProcessJobAsync", include_inferred=True,
                                    include_outcomes=True, max_hops=3)


def request(client, tool, args):
    params = {k: v for k, v in args.items() if v is not None}
    params.update(project_path=str(client.root), budget_tokens=18000, page_size=120)
    def fetch():
        return client.send("tools/call", dict(name=tool, arguments=params))["structuredContent"]

    page = fetch()
    if tool == "get_architecture" and params.get("kind") == "state":
        seen = set()
        while cursor := page.get("next_cursor"):
            require(cursor not in seen and len(seen) < 20, "repeated state cursor")
            seen.add(cursor)
            params["cursor"] = cursor
            more = fetch()
            require(more["snapshot"] == page["snapshot"] and more["total"] == page["total"],
                    "changed state snapshot")
            page["rows"].extend(more["rows"])
            page["next_cursor"] = more.get("next_cursor")
        require(len(page["rows"]) == len({row["id"] for row in page["rows"]}) == page["total"],
                "incomplete state pagination")
        page["pages"] = 1 + len(seen)
    return page


def check_gaps(page):
    gaps = page.get("callback_gaps", [])
    if gaps:
        require(page["incomplete"] is True and page.get("semantic_coverage") == "partial",
                "unresolved callback was reported as complete")
        require(all(g.get("kind") == "unlinked_lambda" and g.get("file") and g.get("line")
                    and g.get("owner") for g in gaps), "missing callback diagnostic address")


def check_callback(body, callback, *, owner, declaration, site, text, awaited=False):
    """Match both UTF-16 offsets against the pinned source, independent of the adapter."""
    start = body.index(text)
    require(body.count(text) == 1, "ambiguous reference fixture")
    prefix = body[:start]
    lo = len(prefix.encode("utf-16-le")) // 2
    hi = lo + len(text.encode("utf-16-le")) // 2
    column = len(prefix.rsplit("\n", 1)[-1].encode("utf-16-le")) // 2 + 1
    require(callback.get("id") and callback.get("owner", "").endswith("::" + owner)
            and callback.get("declaration") == declaration and callback.get("site") == site,
            f"missing containing method for {owner}")
    require(callback.get("span") == [lo, hi] and callback.get("line") == prefix.count("\n") + 1
            and callback.get("column") == column, f"incorrect callback position for {owner}")
    if owner in FIELDS:
        require(callback.get("kind") == "invoked_parameter" and callback.get("executor", "").endswith(".Mutate")
                and callback.get("invoke_file") == QUEUE and callback.get("invoke_line") == 262,
                f"unproven Mutate parameter in {owner}")
    else:
        require(callback.get("kind") == "task_run" and callback.get("executor") == "Task.Run"
                and callback.get("task_awaited") is False and callback.get("awaited") is awaited,
                f"confused worker and outer task in {owner}")


def check_evidence(root, pages, state, calls, paths):
    require(all(paths.values()), "missing callback path")
    require(any(gap["owner"].endswith("::Get") and gap["line"] == 247 and gap["file"] == QUEUE
                for gap in pages["predicate"].get("callback_gaps", [])), "missing Snapshot.Find predicate gap")
    ids = set()
    for file, owner, declaration, site, first, last, incoming, outgoing, route, index in (
        (HOST, "ExecuteAsync", 17, 56, 57, 57, "facadeIn", "hostOut", "traceFacade", 0),
        (RUNNER, "RunAsync", 80, 137, 137, 152, "asyncIn", "asyncOut", "procRaw", 2),
    ):
        body = (root / file).read_bytes().decode("utf-8")
        raw = "".join(body.splitlines(keepends=True)[first-1:last])
        text = raw.split("Task.Run(", 1)[-1].rstrip().split(", CancellationToken.None")[0].strip().rstrip(",")
        step = paths[route][0]
        callback = step.get("callback", {})
        check_callback(body, callback, owner=owner, declaration=declaration, site=site, text=text,
                       awaited=file == RUNNER)
        ids.add(callback["id"])
        require(len(calls[incoming]) == len(calls[outgoing]) == 1, f"missing/duplicate edges for {owner}")
        for edge in (step, paths["traceHtoJob"][index], calls[incoming][0], calls[outgoing][0]):
            require(edge.get("from") == callback["owner"] and edge.get("declaration") == declaration
                    and edge.get("callback") == callback, f"callback mismatch at {owner}")
            require(edge.get("to_declaration") == step["to"]["line"], f"wrong endpoint for {owner}")
    require("callback" not in paths["traceHtoJob"][1], "direct facade call became a callback")
    body = (root / QUEUE).read_bytes().decode("utf-8")
    for owner, declaration, last in (("Retry", 219, 232), ("CompleteStep", 90, 101)):
        raw = "".join(body.splitlines(keepends=True)[declaration-1:last])
        text = raw[raw.index("job =>"):raw.rindex(");")]
        require(state[owner].keys() == set(FIELDS[owner].values()), f"missing fields of {owner}")
        owners = set()
        for field, hits in state[owner].items():
            require(len(hits) == 1, f"duplicate write to {field} in {owner}")
            hit, = hits
            cb = hit.get("callback", {})
            check_callback(body, cb, owner=owner, declaration=declaration, site=declaration, text=text)
            require(cb["invoke_sha256"] == sha256(body.encode()).hexdigest(), "stale mutator hash")
            require(hit.get("owner") == cb["owner"] and hit.get("operation") == "update"
                    and hit.get("state") == "BackgroundJob." + field, f"wrong write to {field}")
            require(any(r.get("data") == hit for r in pages["state"]["rows"]), f"lost file-wide write {field}")
            owners.add(cb["id"])
        require(len(owners) == 1, f"one lambda has multiple IDs for {owner}")
        ids.update(owners)
    require(len(ids) == 4, "distinct lambda IDs collided")


def run(client):
    pages, counts = {}, {}
    for key, tool, args in queries():
        page = request(client, tool, args)
        check_gaps(page)
        counts[key] = dict(total=page["total"], returned=len(page["rows"]), incomplete=page["incomplete"])
        if "pages" in page:
            counts[key]["pages"] = page["pages"]
        if page.get("callback_gaps"):
            counts[key].update(gaps=len(page["callback_gaps"]), coverage=page["semantic_coverage"])
            if key == "predicate":
                counts[key]["callback_gaps"] = page["callback_gaps"]
        pages[key] = page
        if tool == "inspect_coverage":
            row, = page["rows"]
            expected = sha256((client.root / args["file"]).read_bytes()).hexdigest()
            require(row["provenance"] == "Roslyn" and row["data"]["sha256"] == expected, key)
            counts[key].update(sha256=expected, adapter_version=row["data"]["adapter_version"])
    return pages, counts


def chain(page, sites):
    for row in page["rows"]:
        steps = row.get("data", {}).get("steps", [])
        if [(s["file"], s["line"], s["to"]["file"], s["to"]["line"]) for s in steps] == sites:
            return steps
    return []


def examine(root, pages, baseline):
    def line(file, number):
        return (root / file).read_text(encoding="utf-8-sig").splitlines()[number - 1]

    def rows(name):
        return pages[name]["rows"]

    retry = [(RAZOR, 216, FACADE, 86), (FACADE, 88, QUEUE, 219), (QUEUE, 219, QUEUE, 251),
             (QUEUE, 265, STORE, 27)]
    for name, sites in (("trace_test", retry), ("take", [(RUNNER, 121, QUEUE, 55), (QUEUE, 71, STORE, 27)])):
        steps = chain(pages[name], sites)
        require(steps and steps[-1]["provenance"] == "inferred"
                and steps[-1]["via"].endswith("IBackgroundJobStore::Save"), f"lost store path {name}")
    for name, file, number, relation, token in (
        ("host", HOST, 56, "spawn", "Task.Run"), ("host", HOST, 36, "await", "task"),
        ("run", RUNNER, 137, "spawn", "Task.Run"), ("run", RUNNER, 141, "await", "ProcessJobAsync")
    ):
        require(token in line(file, number) and any(
            r["file"] == file and r["line"] == number and r["data"]["relation"] == relation
            and token in r["data"]["to"] for r in rows(name)), f"missing {relation} {token}")
    require("changed = mutate(job)" in line(QUEUE, 262)
            and "Snapshot.Find(job => job.Id" in line(QUEUE, 247), "queue fixture moved")
    require(any(r["line"] == 57 and r["kind"] == "calls"
                and r.get("to") == dict(file=FACADE, line=110) for r in rows("hostctx")), "lost host context")
    state = {}
    for owner, context, arch in (("Retry", "stateRetry", "archretry"), ("CompleteStep", "progress", "qstatus")):
        fields = {}
        for number, field in FIELDS[owner].items():
            require(f"job.{field} =" in line(QUEUE, number), f"moved {field}")
            target, = [r["to"] for r in rows(context) if r["kind"] == "writes" and r["line"] == number]
            require(target["file"] == CORE + "BackgroundJob.cs" and field in line(target["file"], target["line"]),
                    f"bad target {field}")
            hits = [r["data"] for r in rows(arch)
                    if r["kind"] == "state" and r["file"] == QUEUE and r["line"] == number
                    and r["data"].get("operation") == "update"]
            require(all(h.get("declaration") == target for h in hits), f"declaration mismatch {owner}.{field}")
            if hits:
                fields[field] = hits
        state[owner] = fields
    calls = {}
    for name, source, site, target, declaration in (
        ("asyncIn", RUNNER, 141, RUNNER, 195), ("asyncOut", RUNNER, 141, RUNNER, 195),
        ("hostOut", HOST, 57, FACADE, 110), ("facadeIn", HOST, 57, FACADE, 110),
    ):
        calls[name] = [r["data"] for r in rows(name) if r["file"] == source and r["line"] == site
                       and r.get("to") == dict(file=target, line=declaration)]
    start, middle, end = (HOST, 57, FACADE, 110), (FACADE, 110, RUNNER, 80), (RUNNER, 141, RUNNER, 195)
    paths = {name: chain(pages[name], sites) for name, sites in (
        ("traceFacade", [start]), ("traceHtoJob", [start, middle, end]), ("procRaw", [end]))}
    if not baseline:
        check_evidence(root, pages, state, calls, paths)
        awaited, = [r["data"] for r in rows("run") if r["line"] == 141
                    and r["data"]["relation"] == "await" and "ProcessJobAsync" in r["data"]["to"]]
        require(awaited.get("callback") == paths["procRaw"][0]["callback"],
                "async await lost its callback provenance")
        require(chain(pages["traceFree"], [start]) == paths["traceFacade"], "lost unfiltered ExecuteAsync path")
    return dict(calls=calls, paths=paths, state=state)


def replay(binary, qs, baseline):
    report = dict(revision=REVISION, binary_sha256=sha256(binary.read_bytes()).hexdigest(), baseline=baseline)
    with temporary_snapshot("gw33-callbacks-") as work:
        root = Path(work) / "project"
        export_snapshot(qs, REVISION, root, src_only=True)
        for key in ("cold", "restart"):
            with closing(Client(binary, root)) as client:
                client.ask("initial index")
                pages, counts = run(client)
                result = examine(root, pages, baseline)
                report[key] = counts
                if key == "cold":
                    report.update(result)
                else:
                    require(all(report[k] == v for k, v in result.items()), "changed addresses after restart")
    return report


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("qs", type=Path)
    parser.add_argument("--baseline", action="store_true")
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    start = time.perf_counter()
    report = replay(args.binary.resolve(strict=True), args.qs, args.baseline)
    report["seconds"] = round(time.perf_counter() - start, 2)
    output = json.dumps(report, ensure_ascii=False, indent=2)
    require(":\\" not in output and ":/" not in output, "unexpected absolute path in evidence")
    args.output.write_text(output + "\n", encoding="utf-8")
    print(report["seconds"], {k: len(v) for k, v in report["paths"].items()})
