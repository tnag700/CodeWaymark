//! Read local observations on demand. No payloads are added to the static graph.
use super::*;
#[path = "observations.rs"]
mod observations;
use crate::report::{Report, Row};
pub(crate) use observations::{ExecutionQuery, history, outcomes};
use serde_json::{Value, json};
use std::io::Read;

const BYTE_LIMIT: u64 = 8 * 1024 * 1024;
const EVENT_LIMIT: usize = 4096;

#[derive(Deserialize)]
struct Export {
    #[serde(default, rename = "resourceSpans")]
    resources: Vec<Resource>,
    #[serde(rename = "codewaymarkObservations", alias = "graphwatchObservations")]
    capture: Option<observations::Capture>,
}

#[derive(Deserialize)]
struct Resource {
    #[serde(default)]
    resource: Value,
    #[serde(rename = "scopeSpans")]
    scopes: Vec<Scope>,
}

#[derive(Deserialize)]
struct Scope {
    spans: Vec<Value>,
}

fn attribute<'a>(item: &'a Value, names: &[&str]) -> Option<&'a Value> {
    let mut matches = item["attributes"]
        .as_array()?
        .iter()
        .filter(|a| a["key"].as_str().is_some_and(|k| names.contains(&k)));
    let attr = matches.next()?;
    matches.next().is_none().then_some(&attr["value"])
}

pub(super) fn hex(name: &str, len: usize) -> bool {
    name.len() == len
        && name.bytes().all(|b| b.is_ascii_hexdigit())
        && name.bytes().any(|b| b != b'0')
}

// A span ID is unique only within its trace. Keep the opaque key local to the report.
fn key(trace: &str, span: &str) -> Option<String> {
    (hex(trace, 32) && hex(span, 16))
        .then(|| digest(format!("{trace}{span}").to_ascii_lowercase().as_bytes())[..24].to_owned())
}

struct Spot {
    file: String,
    line: u32,
    attempt: Option<String>,
    refs: Vec<(&'static str, Option<String>)>,
    resource: usize,
    interval: Option<(u64, u64)>,
}

fn interval(span: &Value) -> Option<(u64, u64)> {
    let ns = |v: &Value| v.as_u64().or_else(|| v.as_str()?.parse().ok());
    let start = ns(&span["startTimeUnixNano"])?;
    let end = ns(&span["endTimeUnixNano"])?;
    (start > 0 && end >= start).then_some((start, end))
}

// Compare half-open intervals only within one OTLP resource and a known
// parent. Temporal overlap is an observation, never a new causal edge.
type Boundaries = (Vec<u64>, Vec<u64>);

#[derive(Default)]
struct Timing<'a> {
    siblings: BTreeMap<(usize, &'a str), Boundaries>,
    history: BTreeMap<(usize, &'a str, u32), Vec<u64>>,
}

impl Spot {
    fn parent(&self) -> Option<&str> {
        self.refs.iter().find(|r| r.0 == "parent")?.1.as_deref()
    }
}

impl<'a> Timing<'a> {
    fn collect(spots: &'a BTreeMap<String, Spot>) -> Self {
        let mut stats = Self::default();
        for (id, s) in spots {
            let Some((start, end)) = s.interval else {
                continue;
            };
            stats
                .history
                .entry((s.resource, &s.file, s.line))
                .or_default()
                .push(end - start);
            if let Some(parent) = s.parent().filter(|p| *p != id && spots.contains_key(*p))
                && start < end
            {
                let (starts, ends) = stats.siblings.entry((s.resource, parent)).or_default();
                starts.push(start);
                ends.push(end);
            }
        }
        for (starts, ends) in stats.siblings.values_mut() {
            starts.sort_unstable();
            ends.sort_unstable();
        }
        for samples in stats.history.values_mut() {
            samples.sort_unstable();
        }
        stats
    }
    fn add(&self, data: &mut Value, spot: &Spot) {
        let Some((start, end)) = spot.interval else {
            return;
        };
        data["duration_ns"] = json!(end - start);
        if let Some(parent) = spot.parent()
            && let Some((starts, ends)) = self.siblings.get(&(spot.resource, parent))
        {
            let count = if start == end {
                0
            } else {
                starts
                    .partition_point(|t| *t < end)
                    .saturating_sub(ends.partition_point(|t| *t <= start) + 1)
            };
            data["overlapping_siblings"] = json!(count);
        }
        let samples = &self.history[&(spot.resource, spot.file.as_str(), spot.line)];
        let n = samples.len();
        if n >= 5 {
            data["site_history"] = json!({"samples":n,"p50_ns":samples[n.div_ceil(2)-1],
                "p95_ns":samples[(n*95).div_ceil(100)-1]});
        }
    }
}

fn project_file(root: &Path, path: &str) -> Option<String> {
    let path = path.replace('\\', "/");
    let path = Path::new(&path);
    let rel = if path.is_absolute() {
        path.strip_prefix(root).ok()?
    } else {
        path
    };
    let file = rel.to_str()?;
    if file.is_empty()
        || file.contains(':')
        || file.chars().any(char::is_control)
        || !file.split('/').all(evidence::visible_name)
        || !plain(root, &root.join(rel))
    {
        return None;
    }
    Some(file.to_owned())
}

fn parse(root: &Path, span: &Value) -> Option<(String, Spot)> {
    let trace = span["traceId"].as_str()?;
    let id = key(trace, span["spanId"].as_str()?)?;
    let path = attribute(span, &["code.file.path", "code.filepath"])?["stringValue"].as_str()?;
    let file = project_file(root, path)?;
    let raw = &attribute(span, &["code.line.number", "code.lineno"])?["intValue"];
    let line = match raw.as_str() {
        Some(s) => s.parse().ok()?,
        None => u32::try_from(raw.as_u64()?).ok()?,
    };
    let mut refs = vec![];
    if let Some(parent) = span["parentSpanId"].as_str().filter(|s| !s.is_empty()) {
        refs.push(("parent", key(trace, parent)));
    }
    if let Some(links) = span["links"].as_array() {
        for link in links {
            refs.push((
                "link",
                key(link["traceId"].as_str()?, link["spanId"].as_str()?),
            ));
        }
    }
    Some((
        id,
        Spot {
            file,
            line,
            attempt: attribute(span, &["codewaymark.attempt.id"])
                .and_then(|v| v["stringValue"].as_str())
                .filter(|id| hex(id, 32))
                .map(str::to_owned),
            refs,
            resource: 0,
            interval: interval(span),
        },
    ))
}

// A trusted export can live under a build tree or temp folder in another repository.
// Only allow declared provenance there if neither HEAD nor the index owns its files.
pub(crate) fn revision(root: &Path, declared: Option<&str>) -> (Option<String>, &'static str) {
    let repo = root
        .ancestors()
        .find(|dir| dir.join(".git").exists())
        .unwrap_or(root);
    let resolved = crate::maps::revision(repo, declared);
    if repo != root
        && resolved.0.as_ref().is_none_or(|head| {
            impact::git(root, &["ls-tree", "--name-only", head, "--", "."])
                .is_ok_and(|v| v.is_empty())
        })
        && impact::git(root, &["ls-files", "--cached", "--", "."]).is_ok_and(|v| v.is_empty())
    {
        return (declared.map(str::to_owned), "declared");
    }
    resolved
}

// The commit ID alone does not establish that the worktree still contains that source.
pub(super) fn clean_sources(
    root: &Path,
    revision: &str,
) -> std::result::Result<Option<Paths>, String> {
    let (head, kind) = self::revision(root, None);
    if kind == "declared" {
        return Ok(None);
    }
    if !head.is_some_and(|sha| sha.eq_ignore_ascii_case(revision)) {
        return Err("Ревизия наблюдений не соответствует HEAD рабочей копии".into());
    }
    let files = |args: &[&str]| {
        let output = impact::git(root, args).map_err(|_| "Не удалось проверить исходники Git")?;
        Ok::<Paths, String>(
            output
                .split(|b| *b == 0)
                .filter_map(|s| std::str::from_utf8(s).ok().map(str::to_owned))
                .collect(),
        )
    };
    let mut tracked = files(&["ls-tree", "-r", "-z", "--name-only", revision, "--", "."])?;
    let dirty = files(&[
        "diff",
        "--relative",
        "--no-ext-diff",
        "--no-textconv",
        "--no-renames",
        "--name-only",
        "-z",
        revision,
        "--",
        ".",
    ])?;
    tracked.retain(|name| !dirty.contains(name));
    Ok(Some(tracked))
}

pub(crate) fn validate_export(root: &Path, file: &str) -> std::result::Result<PathBuf, String> {
    let path = root.join(file);
    if file.contains(':') || Path::new(file).is_absolute() || !plain(root, &path) || !path.is_file()
    {
        return Err("Укажите файл наблюдений внутри проекта".into());
    }
    Ok(path)
}

fn read_export(root: &Path, file: &str) -> std::result::Result<Vec<u8>, String> {
    let path = validate_export(root, file)?;
    let mut bytes = vec![];
    File::open(path)
        .and_then(|f| f.take(BYTE_LIMIT + 1).read_to_end(&mut bytes))
        .map_err(|_| "Не удалось прочитать файл наблюдений")?;
    if bytes.len() as u64 > BYTE_LIMIT {
        return Err("Файл наблюдений больше 8 МиБ".into());
    }
    Ok(bytes)
}

fn read_spans(
    root: &Path,
    file: &str,
    revision: &str,
    report: &mut Report,
    captures: &mut Vec<observations::Capture>,
) -> std::result::Result<BTreeMap<String, Spot>, String> {
    let bytes = read_export(root, file)?;
    let mut matched = false;
    let mut spots = BTreeMap::new();
    let mut count = 0;
    let mut group = 0;
    for batch in serde_json::Deserializer::from_slice(&bytes).into_iter::<Export>() {
        let batch =
            batch.map_err(|_| "Ожидается JSON с resourceSpans или codewaymarkObservations")?;
        if let Some(capture) = batch.capture {
            count += capture.validate(revision)?;
            if count > EVENT_LIMIT {
                return Err("Не более 4096 наблюдений и связей за запрос".into());
            }
            captures.push(capture);
            matched = true;
        } else if batch.resources.is_empty() {
            return Err("Нет данных resourceSpans или codewaymarkObservations".into());
        }
        for resource in batch.resources {
            let hash = attribute(&resource.resource, &["vcs.ref.head.revision"])
                .and_then(|v| v["stringValue"].as_str());
            if !hash.is_some_and(|s| s.eq_ignore_ascii_case(revision)) {
                report.incomplete = true;
                continue;
            }
            matched = true;
            group += 1;
            for span in resource.scopes.into_iter().flat_map(|s| s.spans) {
                let Some((id, mut spot)) = parse(root, &span) else {
                    report.incomplete = true;
                    continue;
                };
                spot.resource = group;
                report.incomplete |= spot.interval.is_none()
                    && (span.get("startTimeUnixNano").is_some()
                        || span.get("endTimeUnixNano").is_some());
                count += 1 + spot.refs.len();
                if count > EVENT_LIMIT {
                    return Err("Не более 4096 наблюдений и связей за запрос".into());
                }
                if spots.insert(id, spot).is_some() {
                    return Err("Повтор одного идентификатора операции OTLP в одной трассе".into());
                }
            }
        }
    }
    if !matched {
        return Err("Нет ресурса OTLP с vcs.ref.head.revision этой ревизии".into());
    }
    Ok(spots)
}

struct Source {
    lines: usize,
    card: Option<std::sync::Arc<Card>>,
}

fn read_source(root: &Path, file: &str, clean: &Option<Paths>) -> Option<String> {
    if clean.as_ref().is_some_and(|files| !files.contains(file)) {
        return None;
    }
    let path = root.join(file);
    let meta = fs::metadata(&path).ok()?;
    if !meta.is_file() || meta.len() > BYTE_LIMIT {
        return None;
    }
    let src = fs::read_to_string(path).ok()?;
    if src.contains('\0') {
        return None;
    }
    Some(src)
}

fn source(root: &Path, file: &str, clean: &Option<Paths>) -> Option<Source> {
    let src = read_source(root, file, clean)?;
    Some(Source {
        lines: src.lines().count(),
        card: view::current(root, file),
    })
}

// Disambiguate using the declaration range, not a short name shared by overloads.
fn enclosing(card: &Card, line: u32) -> Option<(usize, &Symbol)> {
    let scopes = card
        .symbols
        .iter()
        .enumerate()
        .filter(|(_, s)| (s.line..=s.end).contains(&line));
    let (index, inner) = scopes.clone().min_by_key(|(_, s)| s.end - s.line)?;
    (scopes
        .filter(|(_, s)| s.end - s.line == inner.end - inner.line)
        .count()
        == 1)
        .then_some((index, inner))
}

pub(crate) fn inspect(
    root: &Path,
    file: &str,
    revision: &str,
) -> std::result::Result<Report, String> {
    inspect_checked(root, file, revision).map(|(report, _)| report)
}

pub(crate) fn inspect_checked(
    root: &Path,
    file: &str,
    revision: &str,
) -> std::result::Result<(Report, Option<Paths>), String> {
    if !hex(revision, 40) && !hex(revision, 64) {
        return Err("Укажите полный SHA проверенного проекта".into());
    }
    let mut report = Report::default();
    let mut captures = vec![];
    let mut spots = read_spans(root, file, revision, &mut report, &mut captures)?;
    let clean = clean_sources(root, revision)?;
    let mut sources = BTreeMap::new();
    spots.retain(|_, spot| {
        let source = sources
            .entry(spot.file.clone())
            .or_insert_with(|| source(root, &spot.file, &clean));
        let valid = source
            .as_ref()
            .is_some_and(|s| (1..=s.lines).contains(&(spot.line as usize)));
        report.incomplete |= !valid;
        valid
    });
    let timing = Timing::collect(&spots);
    for (id, spot) in &spots {
        let card = sources[&spot.file].as_ref().and_then(|s| s.card.as_ref());
        let symbol = card
            .and_then(|c| enclosing(c, spot.line))
            .map(|(_, s)| &s.name);
        let label = symbol.map_or_else(|| "OTLP".to_owned(), |s| format!("OTLP · {s}"));
        let mut data = json!({"span":id,"static_symbol":symbol,"card_current":card.is_some()});
        timing.add(&mut data, spot);
        report
            .rows
            .push(Row::new("span", &spot.file, spot.line, label, "observed", 0).data(data));
        for (kind, reference) in &spot.refs {
            let Some((from, prev)) = reference
                .as_ref()
                .filter(|k| *k != id)
                .and_then(|k| spots.get_key_value(k))
            else {
                report.incomplete = true;
                continue;
            };
            report.rows.push(
                Row::new(
                    kind,
                    &prev.file,
                    prev.line,
                    format!("OTLP · {kind}"),
                    "observed",
                    1,
                )
                .to(&spot.file, spot.line)
                .data(json!({"from_span":from,"to_span":id})),
            );
        }
    }
    if report.incomplete {
        report.notes.push("Пропущены операции или связи без совпадающей ревизии, актуального исходника, координат или идентификаторов.".into());
    }
    observations::append(root, &clean, captures, &mut report);
    Ok((report, clean))
}

pub(super) fn owner(card: &Card, line: u32) -> Option<usize> {
    let (index, symbol) = enclosing(card, line)?;
    matches!(symbol.kind.as_str(), "method" | "function" | "constructor").then_some(index)
}

// Each pair is directed. Several static edges in the same scope do not
// establish which operation produced a span. Keep exact sites separately.
#[derive(Default)]
struct Sites<'a> {
    coordinates: BTreeMap<(u32, u32), Option<&'a Row>>,
    symbols: BTreeMap<(usize, usize), Option<&'a Row>>,
}

impl<'a> Sites<'a> {
    fn add(&mut self, edge: &'a Row, from: &Card, to: &Card, dest: u32) {
        self.coordinates
            .entry((edge.line, dest))
            .and_modify(|r| *r = None)
            .or_insert(Some(edge));
        if edge.data["terminal"] != true
            && let (Some(a), Some(b)) = (owner(from, edge.line), owner(to, dest))
        {
            self.symbols
                .entry((a, b))
                .and_modify(|r| *r = None)
                .or_insert(Some(edge));
        }
    }

    fn find(
        &self,
        from: &Card,
        start: u32,
        to: &Card,
        end: u32,
    ) -> Option<(&'static str, Option<&'a Row>)> {
        if let Some(r) = self.coordinates.get(&(start, end)) {
            return Some(("coordinates", *r));
        }
        self.symbols
            .get(&(owner(from, start)?, owner(to, end)?))
            .map(|r| ("symbols", *r))
    }
}

pub(crate) fn compare(
    root: &Path,
    clean: &Option<Paths>,
    report: &mut Report,
    static_graph: &Report,
) {
    // Apply the same revision check to declarations not mentioned by OTLP
    // (e.g. an interface or a queue field in a third file).
    let tracked = |file: &str| clean.as_ref().is_none_or(|s| s.contains(file));
    let mut cards = BTreeMap::new();
    for row in &report.rows {
        if row.kind == "span"
            && tracked(&row.file)
            && !cards.contains_key(&row.file)
            && let Some(card) = view::current(root, &row.file)
        {
            cards.insert(row.file.clone(), card);
        }
    }
    let mut pairs = BTreeMap::<_, Sites>::new();
    for row in &static_graph.rows {
        if !matches!(
            row.kind.as_str(),
            "call" | "dispatch" | "queue" | "event" | "http" | "websocket" | "rpc"
        ) {
            continue;
        }
        let Some(dest) = &row.to else {
            continue;
        };
        if let (Some(a), Some(b)) = (cards.get(&row.file), cards.get(&dest.file)) {
            pairs
                .entry((row.file.as_str(), dest.file.as_str()))
                .or_default()
                .add(row, a, b, dest.line);
        }
    }
    let mut declarations = BTreeMap::new();
    let mut current = |edge: &Row| {
        let file = match edge.kind.as_str() {
            "dispatch" => edge.data["interface_file"].as_str(),
            "queue" | "event" => edge.data["channel_file"].as_str().or(Some(&edge.file)),
            _ => return true,
        };
        file.is_some_and(|f| {
            *declarations.entry(f.to_owned()).or_insert_with(|| {
                cards.contains_key(f) || (tracked(f) && view::current(root, f).is_some())
            })
        })
    };
    report.incomplete |= static_graph.incomplete;
    for row in &mut report.rows {
        if !matches!(row.kind.as_str(), "parent" | "link") {
            continue;
        }
        let Some(to) = &row.to else {
            continue;
        };
        let found = cards
            .get(&row.file)
            .zip(cards.get(&to.file))
            .and_then(|(a, b)| {
                pairs
                    .get(&(row.file.as_str(), to.file.as_str()))?
                    .find(a, row.line, b, to.line)
            });
        let (level, edge) = match found {
            Some((level, Some(edge))) if current(edge) => (level, Some(edge)),
            Some((_, None)) => ("ambiguous", None),
            None if !static_graph.incomplete
                && cards.contains_key(&row.file)
                && cards.contains_key(&to.file) =>
            {
                ("none", None)
            }
            _ => ("unavailable", None),
        };
        report.incomplete |= level == "unavailable";
        let reason = match level {
            "coordinates" => "Совпадают файлы и строки обоих концов связи.",
            "symbols" => "Между методами обеих операций найдена одна прямая связь.",
            "ambiguous" => "Этим операциям соответствуют несколько прямых связей.",
            "none" => "Прямой связи между операциями в графе нет.",
            _ => "Для проверки недостаточно актуальных данных графа.",
        };
        // Keep observed span identifiers and provenance separate from the
        // static explanation. Never copy payloads, bindings or raw labels.
        row.data["static_match"] = if let Some(edge) = edge {
            json!({"level":level,"reason":reason,"kind":edge.kind,"provenance":edge.provenance,
                "line":edge.line,"to_line":edge.to.as_ref().map(|t|t.line)})
        } else {
            json!({"level":level,"reason":reason})
        };
    }
    summarize(report);
}

pub(super) fn summarize(report: &mut Report) {
    let mut counts = BTreeMap::new();
    for row in &report.rows {
        if let Some(level) = row.data["static_match"]["level"].as_str() {
            *counts.entry(level).or_insert(0usize) += 1;
        }
    }
    let prefix = "OTLP · static_match ";
    report.notes.retain(|note| !note.starts_with(prefix));
    report.notes.push(format!("{prefix}{}", json!(counts)));
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";
    const TRACE: &str = "123456789012345678901234567890AB";
    const OTHER: &str = "11111111111111111111111111111111";
    const A: &str = "aaaaaaaaaaaaaaaa";
    const B: &str = "bbbbbbbbbbbbbbbb";
    const FILE: &str = "sample.json";

    fn capture() -> Value {
        json!({"revision":SHA,"sessionId":"private-session","processId":42,"buildId":"private-build"})
    }

    fn site() -> Value {
        json!({"path":"worker.py","sha256":digest(b"start\nresume\n")})
    }

    fn snapshots(root: &Path, captures: &[Value]) -> Result<Report> {
        let text = captures
            .iter()
            .map(|c| json!({"codewaymarkObservations":c}).to_string())
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(root.join(FILE), text)?;
        Ok(inspect(root, FILE, SHA)?)
    }

    #[test]
    fn observation_export_accepts_one_namespace_at_a_time() -> Result<()> {
        let run = capture();
        for field in ["codewaymarkObservations", "graphwatchObservations"] {
            let export: Export = serde_json::from_value(json!({(field):run}))?;
            assert!(export.capture.is_some());
        }
        let duplicate = json!({"codewaymarkObservations":run, "graphwatchObservations":run});
        assert!(serde_json::from_value::<Export>(duplicate).is_err());
        Ok(())
    }

    #[test]
    fn dap_same_stack_in_reverse_runs_never_identifies_the_resuming_task() -> Result<()> {
        let dir = tempfile::tempdir()?;
        fs::write(dir.path().join("worker.py"), "start\nresume\n")?;
        let mut ab = capture();
        let stop = |n, token| {
            json!({"stop":n,"threadId":1,"verified":true,"requestedLine":1,
            "stackFrames":[{"id":9,"name":"private","line":2,"source":site(),"locals":token},
            {"id":10,"line":1,"source":site(),"synthetic":true}]})
        };
        ab["stops"] = json!([stop(1, "private-A"), stop(2, "private-B")]);
        let mut ba = ab.clone();
        ba["sessionId"] = json!("private-another");
        ba["stops"] = json!([stop(1, "private-B"), stop(2, "private-A")]);
        let report = snapshots(dir.path(), &[ab, ba])?;
        assert_eq!(report.rows.len(), 8);
        assert!(report.rows.iter().all(|r| r.kind == "dap_frame"
            && r.to.is_none()
            && r.data["task"].is_null()
            && r.data["static_match"].is_null()));
        assert_eq!(report.rows[0].line, 2);
        assert_eq!(report.rows[0].data["breakpoint"], "moved");
        assert_eq!(report.rows[1].data["synthetic"], true);
        assert_eq!(report.rows[2].data["stop"], 2);
        assert_ne!(report.rows[0].data["scope"], report.rows[4].data["scope"]);
        assert!(!serde_json::to_string(&report.rows)?.contains("private"));
        Ok(())
    }

    #[test]
    fn waits_keep_explicit_ids_per_process_even_when_reordered_or_missing() -> Result<()> {
        let dir = tempfile::tempdir()?;
        fs::write(dir.path().join("worker.py"), "start\nresume\n")?;
        let mut a = capture();
        let wait = |origin, task, next| {
            json!({"OriginatingTaskID":origin,"TaskID":task,
            "ContinueWithTaskID":next,"Behavior":2,"line":1,"source":site(),"payload":"private"})
        };
        a["waits"] = json!([wait(10, 20, 30), wait(11, 20, 31), wait(12, 21, 0)]);
        let mut b = a.clone();
        b["processId"] = json!(43);
        b["waits"] = json!([wait(11, 20, 31), wait(10, 20, 30), wait(0, 21, 32)]);
        let report = snapshots(dir.path(), &[a, b])?;
        assert!(report.incomplete);
        assert_eq!(report.rows.len(), 6);
        assert!(
            report
                .rows
                .iter()
                .all(|r| r.kind == "task_wait" && r.to.is_none())
        );
        let data = |i: usize| &report.rows[i].data;
        assert_ne!(data(0)["scope"], data(4)["scope"]);
        assert_eq!(data(0)["origin"], 10);
        assert_eq!(data(0)["awaited"], 20);
        assert_eq!(data(0)["behavior"], "asynchronous");
        assert_eq!(data(0)["continuation"], 30);
        assert_eq!(data(3)["continuation"], 31);
        assert_eq!(data(4)["correlation"], "explicit");
        assert!(data(2)["continuation"].is_null());
        assert_eq!(data(2)["correlation"], "unknown");
        assert_eq!(data(5)["correlation"], "unknown");
        assert!(!serde_json::to_string(&report.rows)?.contains("private"));
        Ok(())
    }

    #[test]
    fn snapshot_rejects_conflicting_event_identity_or_kind() -> Result<()> {
        let dir = tempfile::tempdir()?;
        fs::write(dir.path().join("worker.py"), "start\nresume\n")?;
        let mut a = capture();
        a["waits"] = json!([{"eventName":"TaskWaitBegin","processId":42,
            "OriginatingTaskID":1,"TaskID":2,"ContinueWithTaskID":3,"Behavior":2,
            "line":1,"source":site()}]);
        assert_eq!(
            snapshots(dir.path(), std::slice::from_ref(&a))?.rows.len(),
            1
        );
        for (key, value) in [
            ("processId", json!(43)),
            ("sessionId", json!("different")),
            ("buildId", json!("different")),
            ("eventName", json!("TaskCompleted")),
        ] {
            let mut bad = a.clone();
            bad["waits"][0][key] = value;
            assert!(snapshots(dir.path(), &[bad]).is_err(), "{key}");
        }
        Ok(())
    }

    #[test]
    fn snapshots_require_matching_source_bytes_session_and_revision() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let mut a = capture();
        a["stops"] = json!([{"stop":1,"stackFrames":[{"line":2,"source":site()}]}]);
        fs::write(root.join("worker.py"), "start\nchanged\n")?;
        let report = snapshots(root, std::slice::from_ref(&a))?;
        assert!(report.incomplete && report.rows.is_empty());
        assert!(report.notes.iter().any(|n| n.contains("SHA-256")));
        fs::write(root.join("worker.py"), "start\nresume\n")?;
        for field in ["sessionId", "revision", "buildId", "processId"] {
            let mut bad = a.clone();
            bad[field] = json!("");
            assert!(snapshots(root, &[bad]).is_err());
        }
        a["stops"][0]["stackFrames"] = json!(vec![json!({"line":2,"source":site()}); 33]);
        assert!(snapshots(root, &[a]).is_err());
        Ok(())
    }

    fn span(trace: &str, id: &str, path: &str, line: u32) -> Value {
        json!({"traceId":trace,"spanId":id,"name":"private payload","attributes":[
            {"key":"code.file.path","value":{"stringValue":path}},
            {"key":"code.line.number","value":{"intValue":line.to_string()}},
            {"key":"secret.value","value":{"stringValue":"private token"}}
        ]})
    }

    fn batch(sha: &str, spans: Vec<Value>) -> Value {
        json!({"resourceSpans":[{"resource":{"attributes":[
            {"key":"vcs.ref.head.revision","value":{"stringValue":sha}}
        ]},"scopeSpans":[{"spans":spans}]}]})
    }

    #[test]
    fn trace_timing_keeps_overlap_separate_from_causality_and_late_samples() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        fs::write(root.join("shop.py"), "def sell():\n    pay()\n    done()\n")?;
        let timed = |id: &str, line: u32, start: u64, end: u64| {
            let mut s = span(TRACE, id, "shop.py", line);
            s["startTimeUnixNano"] = json!((1_700_000_000_000_000_000 + start).to_string());
            s["endTimeUnixNano"] = json!((1_700_000_000_000_000_000 + end).to_string());
            s["parentSpanId"] = json!(A);
            s
        };
        let mut spans = vec![
            span(TRACE, A, "shop.py", 1),
            timed(B, 2, 20, 60),
            timed("eeeeeeeeeeeeeeee", 3, 70, 50),
        ];
        for i in 1..=5 {
            spans.push(timed(&format!("{i:016x}"), 3, i * 10, i * 10 + i));
        }
        let mut foreign = batch(SHA, vec![timed("ffffffffffffffff", 2, 30, 50)]);
        let mut data = batch(SHA, spans);
        data["resourceSpans"]
            .as_array_mut()
            .unwrap()
            .push(foreign["resourceSpans"][0].take());
        fs::write(root.join(FILE), data.to_string())?;
        let result = inspect(root, FILE, SHA)?;
        let row = |id: &str| {
            &result
                .rows
                .iter()
                .find(|r| r.data["span"] == key(TRACE, id).unwrap())
                .unwrap()
                .data
        };
        assert_eq!(row(B)["duration_ns"], 40);
        assert_eq!(row(B)["overlapping_siblings"], 4);
        assert_eq!(row("ffffffffffffffff")["overlapping_siblings"], 0);
        assert!(row("eeeeeeeeeeeeeeee")["duration_ns"].is_null());
        assert!(result.incomplete);
        assert_eq!(
            row("0000000000000001")["site_history"],
            json!({"samples":5,"p50_ns":3,"p95_ns":5})
        );
        assert!(!serde_json::to_string(&result.rows)?.contains("1700000000000"));
        assert!(!result.rows.iter().any(|r| r.kind == "link"));
        Ok(())
    }

    #[test]
    fn resolves_only_explicit_parent_and_link_ids_across_batches() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        fs::write(root.join("shop.py"), "def sell():\n    pay()\n")?;
        fs::write(root.join("fee.rs"), "fn pay() {}")?;
        let mut child = span(TRACE, B, "fee.rs", 1);
        child["parentSpanId"] = json!(A.to_ascii_uppercase());
        child["links"] = json!([{"traceId":OTHER, "spanId":A}]);
        let first = batch(SHA, vec![child]);
        let second = batch(
            SHA,
            vec![
                span(&TRACE.to_ascii_lowercase(), A, "shop.py", 2),
                span(OTHER, A, "shop.py", 1),
            ],
        );
        fs::write(root.join(FILE), format!("{first}\n{second}\n"))?;
        let report = inspect(root, FILE, SHA)?;
        assert_eq!(report.rows.len(), 5);
        for (kind, line) in [("parent", 2), ("link", 1)] {
            let row = report.rows.iter().find(|r| r.kind == kind).unwrap();
            assert_eq!(row.line, line);
            assert_eq!(row.file, "shop.py");
            assert_eq!(row.to.as_ref().unwrap().file, "fee.rs");
            assert_eq!(row.provenance, "observed");
        }
        let text = serde_json::to_string(&report.rows)?;
        for blocked in ["private", TRACE, A, "secret.value"] {
            assert!(!text.contains(blocked), "{text}");
        }
        Ok(())
    }

    fn card(root: &Path, file: &str, body: &str, symbols: Value) -> Result<()> {
        fs::write(root.join(file), body)?;
        let doc = json!({"schema":SCHEMA,"sha256":digest(body.as_bytes()),"path":file,
            "language":"test","lines":body.lines().count(),"edges":[],"symbols":symbols});
        publish(&artifact(root, file, "json"), &serde_json::to_vec(&doc)?)
    }

    fn relation<'a>(report: &'a Report, kind: &str) -> &'a Value {
        &report.rows.iter().find(|r| r.kind == kind).unwrap().data["static_match"]
    }

    #[test]
    fn compares_each_parent_and_link_by_directed_coordinates_then_unique_scopes() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        card(
            root,
            "shop.py",
            "def sell():\n    pay()\n    pay(2)\n",
            json!([{"name":"sell","kind":"function","line":1,"end":3}]),
        )?;
        card(
            root,
            "fee.rs",
            "fn pay() {}\nfn pay(v: u8) {}",
            json!([{"name":"pay","kind":"function","line":1,"end":1},
                   {"name":"pay","kind":"function","line":2,"end":2}]),
        )?;
        let mut child = span(TRACE, B, "fee.rs", 1);
        child["parentSpanId"] = json!(A);
        child["links"] = json!([{"traceId":OTHER,"spanId":A}]);
        let data = batch(
            SHA,
            vec![
                span(TRACE, A, "shop.py", 2),
                span(OTHER, A, "shop.py", 1),
                child,
            ],
        );
        fs::write(root.join(FILE), data.to_string())?;
        let edge = |kind, site, target| {
            Row::new(kind, "shop.py", site, "private".into(), "inferred", 1)
                .to("fee.rs", target)
                .data(json!({"from":"sell","to":"pay","value":"private"}))
        };
        let mut graph = Report::default();
        graph.rows.push(edge("queue", 2, 1));
        graph.rows.push(edge("event", 3, 2));
        graph
            .rows
            .push(Row::new("call", "fee.rs", 1, "reverse".into(), "indexed", 1).to("shop.py", 2));
        let checked = |graph: &Report| -> Result<Report> {
            let (mut r, clean) = inspect_checked(root, FILE, SHA)?;
            assert!(relation(&r, "parent").is_null());
            compare(root, &clean, &mut r, graph);
            for kind in ["parent", "link"] {
                assert!(
                    relation(&r, kind)["reason"]
                        .as_str()
                        .is_some_and(|s| !s.is_empty())
                );
            }
            Ok(r)
        };
        let r = checked(&graph)?;
        assert_eq!(relation(&r, "parent")["level"], "coordinates");
        for kind in ["http", "websocket", "rpc"] {
            let mut network = Report::default();
            network.rows.push(edge(kind, 2, 1));
            let result = checked(&network)?;
            assert_eq!(relation(&result, "parent")["kind"], kind);
            assert_eq!(relation(&result, "link")["level"], "symbols");
            assert!(!serde_json::to_string(&result.rows)?.contains("private"));
            network.rows[0].data["terminal"] = json!(true);
            assert_eq!(relation(&checked(&network)?, "link")["level"], "none");
        }
        assert_eq!(relation(&r, "link")["level"], "symbols");
        assert_eq!(relation(&r, "link")["line"], 2);
        assert_eq!(relation(&r, "link")["to_line"], 1);
        assert_eq!(relation(&r, "parent")["kind"], "queue");
        assert_eq!(relation(&r, "parent")["provenance"], "inferred");
        assert!(r.rows.iter().all(|row| row.provenance == "observed"));
        assert!(!serde_json::to_string(&r.rows)?.contains("private"));
        assert!(!r.incomplete && !r.notes.is_empty());
        graph.rows.push(edge("event", 3, 1));
        let r = checked(&graph)?;
        assert_eq!(relation(&r, "parent")["level"], "coordinates");
        assert_eq!(relation(&r, "link")["level"], "ambiguous");
        graph.rows.push(edge("call", 2, 1));
        assert_eq!(relation(&checked(&graph)?, "parent")["level"], "ambiguous");
        graph
            .rows
            .retain(|row| row.file == "fee.rs" || row.to.as_ref().unwrap().line == 2);
        assert_eq!(relation(&checked(&graph)?, "link")["level"], "none");
        graph.incomplete = true;
        let r = checked(&graph)?;
        assert!(r.incomplete);
        assert_eq!(relation(&r, "link")["level"], "unavailable");
        Ok(())
    }

    #[test]
    fn changed_interface_or_endpoint_cannot_confirm_dispatch() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        for file in ["sender.ts", "api.ts", "receiver.ts"] {
            card(root, file, "fn()", json!([]))?;
        }
        let mut child = span(TRACE, B, "receiver.ts", 1);
        child["parentSpanId"] = json!(A);
        fs::write(
            root.join(FILE),
            batch(SHA, vec![span(TRACE, A, "sender.ts", 1), child]).to_string(),
        )?;
        let mut graph = Report::default();
        graph.rows.push(
            Row::new("dispatch", "sender.ts", 1, String::new(), "inferred", 1)
                .to("receiver.ts", 1)
                .data(json!({"interface_file":"api.ts"})),
        );
        for change in [None, Some("api.ts"), Some("receiver.ts")] {
            let (mut r, clean) = inspect_checked(root, FILE, SHA)?;
            if let Some(file) = change {
                fs::write(root.join(file), "edit")?;
            }
            compare(root, &clean, &mut r, &graph);
            assert_eq!(r.incomplete, change.is_some());
            assert_eq!(
                relation(&r, "parent")["level"],
                if change.is_some() {
                    "unavailable"
                } else {
                    "coordinates"
                }
            );
            if let Some(file) = change {
                fs::write(root.join(file), "fn()")?;
            }
        }
        Ok(())
    }

    #[test]
    fn refuses_unsafe_or_unpinned_exports_and_omits_bad_coordinates() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        fs::write(root.join("x.go"), "func X() {}\n")?;
        fs::write(root.join(".env"), "private")?;
        let mut valid = span(TRACE, A, "x.go", 1);
        valid["parentSpanId"] = json!(B);
        let invalid = vec![
            span(TRACE, B, "../escape", 1),
            span(OTHER, A, ".env", 1),
            span(OTHER, B, "x.go", 2),
            span("invalid", B, "x.go", 1),
        ];
        let data = batch(SHA, [vec![valid], invalid].concat());
        fs::write(root.join(FILE), data.to_string())?;
        assert!(inspect(root, FILE, &"1".repeat(40)).is_err());
        assert!(inspect(root, "../sample.json", SHA).is_err());
        assert!(inspect(root, root.join(FILE).to_str().unwrap(), SHA).is_err());
        let report = inspect(root, FILE, SHA)?;
        assert!(report.incomplete);
        assert_eq!(report.rows.len(), 1);
        assert_eq!(report.rows[0].kind, "span");
        fs::write(root.join(FILE), "this is not an export")?;
        assert!(inspect(root, FILE, SHA).is_err());
        Ok(())
    }

    #[test]
    fn skips_foreign_resources_self_edges_and_stale_symbols() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let file = "worker.js";
        let program = "function run() {}";
        fs::write(root.join(file), program)?;
        let card = json!({"schema":SCHEMA,"sha256":digest(program.as_bytes()),"path":file,
            "language":"javascript","lines":1,"edges":[],
            "symbols":[{"name":"run","kind":"function","line":1,"end":1}]});
        publish(&artifact(root, file, "json"), &serde_json::to_vec(&card)?)?;
        let mut op = span(TRACE, A, root.join(file).to_str().unwrap(), 1);
        op["attributes"][0]["key"] = json!("code.filepath");
        op["attributes"][1] = json!({"key":"code.lineno","value":{"intValue":1}});
        op["parentSpanId"] = json!(A);
        let mut data = batch(SHA, vec![op]);
        let resources = data["resourceSpans"].as_array_mut().unwrap();
        resources.push(json!({"scopeSpans":[]}));
        resources.push(
            batch(&"2".repeat(40), vec![span(TRACE, B, file, 1)])["resourceSpans"][0].clone(),
        );
        fs::write(root.join(FILE), data.to_string())?;
        let report = inspect(root, FILE, SHA)?;
        assert!(report.incomplete);
        assert_eq!(report.rows.len(), 1);
        assert_eq!(report.rows[0].data["static_symbol"], "run");
        let mut ambiguous = card;
        ambiguous["symbols"]
            .as_array_mut()
            .unwrap()
            .push(json!({"name":"other","kind":"function","line":1,"end":1}));
        publish(
            &artifact(root, file, "json"),
            &serde_json::to_vec(&ambiguous)?,
        )?;
        assert!(inspect(root, FILE, SHA)?.rows[0].data["static_symbol"].is_null());
        fs::write(root.join(file), "function other() {}")?;
        let stale = inspect(root, FILE, SHA)?;
        assert_eq!(stale.rows[0].data["card_current"], false);
        assert!(stale.rows[0].data["static_symbol"].is_null());
        Ok(())
    }

    #[test]
    fn rejects_duplicate_ids_and_oversized_input() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        fs::write(root.join("a.cs"), "fn();")?;
        let op = span(TRACE, A, "a.cs", 1);
        let data = batch(SHA, vec![op.clone(), op]);
        fs::write(root.join(FILE), data.to_string())?;
        assert!(inspect(root, FILE, SHA).is_err());
        File::create(root.join(FILE))?.set_len(BYTE_LIMIT + 1)?;
        assert!(read_export(root, FILE).is_err());
        Ok(())
    }

    #[test]
    fn nested_git_evidence_uses_parent_head_and_relative_clean_sources() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let project = root.join("app");
        let export = root.join("export");
        fs::create_dir(&project)?;
        fs::create_dir(&export)?;
        fs::write(root.join(".gitignore"), "export/\n")?;
        fs::write(project.join("worker.py"), "start\nresume\n")?;
        fs::write(root.join("worker.py"), "elsewhere\n")?;
        let git = |args: &[&str]| impact::git(root, args);
        git(&["init", "-q"])?;
        git(&["add", ".gitignore", "app/worker.py", "worker.py"])?;
        git(&[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.com",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "fixture",
        ])?;
        let head = String::from_utf8(git(&["rev-parse", "HEAD"])?)?
            .trim()
            .to_owned();
        let trace = |sha: &str| batch(sha, vec![span(TRACE, A, "worker.py", 1)]);
        fs::write(root.join("worker.py"), "dirty sibling\n")?;
        fs::write(project.join(FILE), trace(&head).to_string())?;
        let (report, clean) = inspect_checked(&project, FILE, &head)?;
        assert_eq!(report.rows.len(), 1);
        assert_eq!(clean, Some(Paths::from(["worker.py".into()])));
        assert_eq!(revision(&project, None), (Some(head.clone()), "git_head"));
        assert_eq!(
            revision(&project, Some(SHA)),
            (Some(head.clone()), "git_head")
        );
        fs::write(project.join(FILE), trace(SHA).to_string())?;
        assert!(inspect(&project, FILE, SHA).is_err());
        fs::write(project.join(FILE), trace(&head).to_string())?;
        fs::write(project.join("worker.py"), "dirty\n")?;
        let dirty = inspect(&project, FILE, &head)?;
        assert!(dirty.rows.is_empty() && dirty.incomplete);
        git(&["add", "app/worker.py"])?;
        let dirty = inspect(&project, FILE, &head)?;
        assert!(dirty.rows.is_empty() && dirty.incomplete);
        fs::write(export.join("worker.py"), "verified\n")?;
        fs::write(export.join(FILE), trace(SHA).to_string())?;
        assert_eq!(revision(&export, None), (None, "declared"));
        assert_eq!(revision(&export, Some(SHA)), (Some(SHA.into()), "declared"));
        assert_eq!(inspect(&export, FILE, SHA)?.rows.len(), 1);
        Ok(())
    }

    #[test]
    fn git_ignores_dirty_and_untracked_sources() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let git = |args: &[&str]| {
            let cmd = std::process::Command::new("git")
                .current_dir(root)
                .args(args)
                .output()
                .unwrap();
            assert!(cmd.status.success(), "{cmd:?}");
            String::from_utf8(cmd.stdout).unwrap().trim().to_owned()
        };
        git(&["init", "-q"]);
        card(root, "good.ts", "ok()\n", json!([]))?;
        git(&["add", "good.ts"]);
        git(&[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.com",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "fixture",
        ]);
        let head = git(&["rev-parse", "HEAD"]);
        card(root, "extra.ts", "new()\n", json!([]))?;
        let mut child = span(TRACE, "cccccccccccccccc", "good.ts", 1);
        child["parentSpanId"] = json!(A);
        let data = batch(
            &head,
            vec![
                span(TRACE, A, "good.ts", 1),
                span(TRACE, B, "extra.ts", 1),
                child,
            ],
        );
        fs::write(root.join(FILE), data.to_string())?;
        let (mut current, clean) = inspect_checked(root, FILE, &head)?;
        assert_eq!(current.rows.len(), 3);
        assert!(current.rows.iter().all(|r| r.file == "good.ts"));
        let mut graph = Report::default();
        graph.rows.push(
            Row::new("event", "good.ts", 1, String::new(), "inferred", 1)
                .to("good.ts", 1)
                .data(json!({"channel_file":"extra.ts"})),
        );
        compare(root, &clean, &mut current, &graph);
        assert_eq!(relation(&current, "parent")["level"], "unavailable");
        fs::write(root.join("good.ts"), "changed()\n")?;
        git(&["add", "good.ts"]);
        let dirty = inspect(root, FILE, &head)?;
        assert!(dirty.rows.is_empty() && dirty.incomplete);
        Ok(())
    }
}
