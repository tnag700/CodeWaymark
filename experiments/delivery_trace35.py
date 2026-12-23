"""Observed Redis send/receive sites for the isolated delivery experiment."""
from collections import Counter
from contextlib import closing, nullcontext
from hashlib import sha256
import json
from pathlib import Path
import secrets
import sys
from tempfile import TemporaryDirectory

if __package__:
    from .catalog30 import Client
else:
    from catalog30 import Client


TRACE_FILE = "delivery.json"


def span(trace=None, link=None):
    caller = sys._getframe(1)
    item = dict(traceId=trace if trace is not None else secrets.token_hex(16),
                spanId=secrets.token_hex(8), attributes=[
                    dict(key="code.file.path", value=dict(stringValue=Path(caller.f_code.co_filename).name)),
                    dict(key="code.line.number", value=dict(intValue=str(caller.f_lineno))),
                ])
    if link is not None:
        item["links"] = [dict(traceId=trace, spanId=link)]
    return item


def _key(item):
    # inspect_trace exposes a digest of the two identifiers, scoped to this report.
    return sha256((item["traceId"] + item["spanId"]).lower().encode()).hexdigest()[:24]


def _expected(spans):
    rows = Counter()
    for item in spans:
        attrs = {a["key"]: a["value"] for a in item["attributes"]}
        site = attrs["code.file.path"]["stringValue"], int(attrs["code.line.number"]["intValue"])
        rows["span", _key(item), *site] += 1
        for link in item.get("links", []):
            rows["link", _key(link), _key(item)] += 1
    return rows


def _row(row):
    data = row["data"]
    if row["kind"] == "span":
        return "span", data["span"], row["file"], row["line"]
    return row["kind"], data["from_span"], data["to_span"]


def _inspect(client, revision, expected):
    args = dict(project_path=str(client.root), trace_file=TRACE_FILE, revision=revision,
                page_size=100, budget_tokens=12000)

    def request(options):
        return client.send("tools/call", dict(name="inspect_trace", arguments=options))["structuredContent"]

    wrong = sha256(revision.encode()).hexdigest()
    try:
        request(dict(args, revision=wrong))
    except RuntimeError as error:
        if "Нет ресурса OTLP с vcs.ref.head.revision" not in str(error):
            raise
    else:
        raise RuntimeError("inspect_trace accepted the wrong revision")

    actual = Counter()
    for pages in range(1, expected.total() + 1):
        page = request(args)
        if page["incomplete"] or page["revision"] != revision or page["total"] != expected.total():
            raise RuntimeError("Unexpected or incomplete OTLP report")
        actual.update(map(_row, page["rows"]))
        if not page["rows"] or not actual <= expected:
            raise RuntimeError("OTLP sites or linked span pairs differ")
        if page["next_cursor"] is None:
            if actual != expected:
                raise RuntimeError("OTLP report ended early")
            return pages
        args["cursor"] = page["next_cursor"]
    raise RuntimeError("OTLP pagination did not end")


def replay(binary: Path, spans: list, sources: dict[str, bytes], *, project: Path | None = None):
    """Keep the OTLP export for a second local reader only when a fresh project is supplied."""
    if not sources or any(Path(name).name != name or not name.endswith(".py") or ":" in name
                          for name in sources):
        raise ValueError("Expected Python filenames inside the experiment directory")
    expected = _expected(spans)
    if not 1 <= expected.total() <= 4096:
        raise ValueError("Expected 1 to 4096 OTLP spans and links")
    hashes = {name: sha256(data).hexdigest() for name, data in sources.items()}
    revision = sha256(json.dumps(hashes, sort_keys=True).encode()).hexdigest()
    resource = dict(attributes=[dict(key="vcs.ref.head.revision", value=dict(stringValue=revision))])
    export = dict(resourceSpans=[dict(resource=resource, scopeSpans=[dict(spans=spans)])])
    with TemporaryDirectory() if project is None else nullcontext(project) as directory:
        root = Path(directory).resolve()
        root.mkdir(exist_ok=True)
        if any(root.iterdir()):
            raise FileExistsError("Expected an empty trace project")
        for name, data in sources.items():
            with (root / name).open("xb") as file:
                file.write(data)
        with (root / TRACE_FILE).open("x", encoding="utf-8") as file:
            json.dump(export, file)
        client = Client(binary, root)
        with client.proc.stdout, closing(client):
            pages = _inspect(client, revision, expected)
    return dict(revision=revision, trace_file=TRACE_FILE, spans=len(spans), pages=pages,
                links=expected.total() - len(spans), rows=expected.total(), wrong_revision_rejected=True)
