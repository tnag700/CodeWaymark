//! Project-bound DAP frames and normalized EventPipe TaskWaitBegin records.
use super::*;
use rmcp::schemars;
use std::num::NonZeroU32;

#[path = "observations/correlation.rs"]
mod correlation;
#[path = "observations/history.rs"]
pub(crate) mod history;
#[path = "observations/queue.rs"]
mod queue;
#[path = "observations/recovery.rs"]
mod recovery;
#[path = "observations/redelivery.rs"]
mod redelivery;
#[path = "observations/workspace.rs"]
mod workspace;

#[cfg(test)]
#[path = "observations/decision_tests.rs"]
mod decision_tests;
#[cfg(test)]
#[path = "observations/recovery_tests.rs"]
mod recovery_tests;
#[cfg(test)]
#[path = "observations/redelivery_tests.rs"]
mod redelivery_tests;
#[cfg(test)]
#[path = "observations/workspace_tests.rs"]
mod workspace_tests;

#[derive(Clone, Deserialize, Serialize, schemars::JsonSchema)]
pub(crate) struct ExecutionQuery {
    /// Project-relative codewaymarkObservations JSON or JSONL from a trusted test runner.
    /// Redis v1 uses resourceSpans with codewaymark.attempt.id and queueEvent.otlp.
    /// The receive span must link to the matching send span. See docs/observations.md.
    trace_file: String,
    /// Full expected Git HEAD, or independently checked revision for a disposable export.
    revision: String,
    /// Expected SHA-256 build fingerprint supplied independently of the capture.
    build_id: String,
    /// Workspace-relative .csproj for C# returns and queue deliveries. Omit for Python.
    project: Option<String>,
    /// Explicit 32-hex experiment ID for broker receipts, recovery or redelivery.
    batch_id: Option<String>,
    /// Expected Python test broker. Required for target=recovery and target=redelivery.
    broker: Option<queue::Broker>,
    /// Expected broker, queue, group and leaders established by the cluster test.
    failover: Option<queue::Failover>,
    /// Return (default), queue (requires include_inferred), recovery or redelivery.
    #[serde(default)]
    target: Target,
}

#[derive(Clone, Copy, Default, Deserialize, Serialize, schemars::JsonSchema, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Target {
    #[default]
    Return,
    Queue,
    Recovery,
    Redelivery,
}

impl ExecutionQuery {
    pub(crate) fn selection(&self) -> history::Selection {
        history::Selection {
            build: self.build_id.to_ascii_lowercase(),
            revision: self.revision.to_ascii_lowercase(),
        }
    }

    pub(crate) fn validate(&self, inferred: bool) -> std::result::Result<(), String> {
        if !hex(&self.build_id, 64) || !(hex(&self.revision, 40) || hex(&self.revision, 64)) {
            return Err("Для наблюдений нужны полная revision и SHA-256 сборки в build_id.".into());
        }
        if matches!(self.target, Target::Recovery | Target::Redelivery) {
            if self.broker.is_none()
                || self.batch_id.as_deref().is_none_or(|id| !hex(id, 32))
                || self.project.is_some()
                || self.failover.is_some()
            {
                return Err("Для recovery и redelivery укажите broker и batch_id из 32 hex-символов без project и failover.".into());
            }
            return Ok(());
        }
        if self.broker.is_some() {
            return Err("Отдельное поле broker применимо только к recovery и redelivery.".into());
        }
        if self.target == Target::Queue && (!inferred || self.project.is_none()) {
            return Err("Для очереди укажите project и включите include_inferred.".into());
        }
        if self
            .batch_id
            .as_ref()
            .is_some_and(|id| self.target != Target::Queue || !hex(id, 32))
        {
            return Err(
                "Для распределённой очереди укажите target=queue и 32 hex-символа batch_id.".into(),
            );
        }
        if self
            .failover
            .as_ref()
            .is_some_and(|f| self.batch_id.is_none() || !f.valid())
        {
            return Err("Для смены лидера укажите batch_id, очередь и двух разных лидеров.".into());
        }
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Capture {
    revision: String,
    session_id: String,
    test_id: Option<String>,
    attempt_id: Option<String>,
    process_id: NonZeroU32,
    build_id: String,
    project: Option<String>,
    project_sha256: Option<String>,
    batch_id: Option<String>,
    #[serde(default)]
    test_passed: Value,
    #[serde(default)]
    stops: Vec<Stop>,
    #[serde(default)]
    waits: Vec<Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Stop {
    stop: NonZeroU32,
    verified: Option<bool>,
    requested_line: Option<NonZeroU32>,
    #[serde(default)]
    resolved_line: Value,
    #[serde(default)]
    reason: Value,
    stack_frames: Vec<Value>,
    #[serde(default)]
    queue_event: Value,
    #[serde(flatten)]
    metadata: Value,
}

impl Capture {
    fn same_run(&self, item: &Value) -> bool {
        item.get("processId")
            .is_none_or(|id| id == self.process_id.get())
            && item
                .get("sessionId")
                .is_none_or(|id| id == &self.session_id)
            && item.get("buildId").is_none_or(|id| id == &self.build_id)
    }

    fn same_source(&self, item: &Value) -> bool {
        self.same_run(item)
            && item
                .get("batchId")
                .is_none_or(|id| id.as_str().is_some() && id.as_str() == self.batch_id.as_deref())
            && item.get("revision").is_none_or(|id| id == &self.revision)
            && item
                .get("project")
                .is_none_or(|id| id.as_str().is_some() && id.as_str() == self.project.as_deref())
            && item.get("projectSha256").is_none_or(|id| {
                id.as_str().is_some() && id.as_str() == self.project_sha256.as_deref()
            })
    }

    fn breakpoint<'a>(&self, stop: &'a Stop) -> std::result::Result<&'a Value, &'static str> {
        let frame = &stop.stack_frames[0]; // Capture::validate checked the bounds.
        if !self.same_source(&stop.metadata)
            || !self.same_source(frame)
            || !self.same_source(&frame["source"])
            || frame["source"]
                .get("sourceReference")
                .is_some_and(|id| id != 0)
        {
            return Err("кадр не соответствует локальному запуску");
        }
        if stop.reason != "breakpoint"
            || stop.verified != Some(true)
            || frame.get("synthetic").is_some_and(|s| s != false)
            || frame
                .get("presentationHint")
                .is_some_and(|hint| hint != "normal")
        {
            return Err("точка или верхний кадр не подтверждены");
        }
        if stop
            .requested_line
            .is_none_or(|line| stop.resolved_line != line.get() || frame["line"] != line.get())
        {
            return Err("точка перенесена или координаты неполны");
        }
        Ok(frame)
    }

    fn check_run(
        &self,
        request: &ExecutionQuery,
        project_hash: Option<&str>,
    ) -> std::result::Result<(), &'static str> {
        self.check_identity(request, project_hash)?;
        if self.test_passed != true {
            return Err("нет успешной проверки теста");
        }
        Ok(())
    }

    fn check_identity(
        &self,
        request: &ExecutionQuery,
        project_hash: Option<&str>,
    ) -> std::result::Result<(), &'static str> {
        if !self.build_id.eq_ignore_ascii_case(&request.build_id) {
            return Err("другая сборка");
        }
        if self.batch_id != request.batch_id {
            return Err("не совпадает идентификатор опыта");
        }
        if request.failover.as_ref().is_some_and(|f| !f.ordered(self)) {
            return Err("после смены лидера снова указан прежний лидер");
        }
        if self.project != request.project
            || self.project_sha256.as_deref() != project_hash
            || (request.project.is_some() && project_hash.is_none())
        {
            return Err("проект или его содержимое не совпадает");
        }
        if self.stops.windows(2).any(|s| s[0].stop >= s[1].stop) {
            return Err("нарушен порядок остановок");
        }
        Ok(())
    }

    fn outcome(&self, context: &Evidence<'_>) -> std::result::Result<Row, &'static str> {
        let project = self.project.as_deref();
        let stop = match self.stops.as_slice() {
            [stop] => stop,
            [send, receive, stop]
                if project.is_some()
                    && send.queue_event["kind"] == "send"
                    && receive.queue_event["kind"] == "receive" =>
            {
                stop
            }
            _ => return Err("нужна одна остановка возврата"),
        };
        let frame = self.breakpoint(stop)?;
        if !stop.queue_event.is_null() {
            return Err("вместо возврата указано событие очереди");
        }
        match_return(context.root, context.clean, context.rows, frame, project)
            .ok_or("нет однозначного возврата в этом исходнике")
    }
}

enum ReturnSite<'a> {
    Legacy(&'a str),
    Position {
        id: &'a str,
        version: &'a str,
        range: &'a Value,
    },
}

fn legacy_return(rule: &Value, line: u32) -> Option<(Option<usize>, ReturnSite<'_>)> {
    let guards = rule["branches"].as_array()?;
    let mut exits = guards
        .iter()
        .enumerate()
        .map(|(i, g)| (Some(i + 1), &g["then"]))
        .chain([(None, &rule["otherwise"])])
        .filter(|(_, exit)| exit["line"] == line);
    let (ordinal, hit) = exits.next()?;
    let value = hit["value"].as_str()?;
    exits
        .next()
        .is_none()
        .then_some((ordinal, ReturnSite::Legacy(value)))
}

fn decision_return(data: &Value, line: u32) -> Option<(Option<usize>, ReturnSite<'_>)> {
    let tail = &data["tail"];
    let mut exits = data["branches"]
        .as_array()?
        .iter()
        .enumerate()
        .map(|(i, claim)| (Some(i + 1), claim))
        .chain((tail["kind"] == "action").then_some((None, tail)))
        .filter(|(_, claim)| claim["action"]["line"] == line);
    let (ordinal, claim) = exits.next()?;
    // A breakpoint cannot distinguish two operations on the same line.
    // The parser rejects any other text before or after this action on its line.
    if exits.next().is_some()
        || claim["action"]["kind"] != "return"
        || claim["action"]["standalone"] != true
        || claim.get("ambiguous").is_some_and(|flag| flag != false)
    {
        return None;
    }
    let id = claim["claim_id"].as_str()?;
    let version = claim["claim_version"].as_str()?;
    let range = &claim["action"]["range"];
    (hex(id, 64) && hex(version, 64))
        .then_some((ordinal, ReturnSite::Position { id, version, range }))
}

// Check byte offsets against the verified source, including CRLF and non-ASCII text.
fn covers_return(text: &str, line: u32, range: &Value) -> Option<()> {
    let start = usize::try_from(range["start_byte"].as_u64()?).ok()?;
    let end = usize::try_from(range["end_byte"].as_u64()?).ok()?;
    let instruction = text.get(start..end)?;
    let before = &text[..start];
    let after = &text[end..];
    let next = instruction.strip_prefix("return")?.chars().next()?;
    (!next.is_alphanumeric()
        && next != '_'
        && !instruction.contains('\n')
        && instruction.trim_end() == instruction
        && before.bytes().filter(|b| *b == b'\n').count() + 1 == line as usize
        && before.rsplit('\n').next()?.trim().is_empty()
        && after.split('\n').next()?.trim().is_empty())
    .then_some(())
}

fn match_return(
    root: &Path,
    clean: &Option<Paths>,
    rules: &[Row],
    frame: &Value,
    project: Option<&str>,
) -> Option<Row> {
    let source = &frame["source"];
    let file = project_file(root, source["path"].as_str()?)?;
    if !project.map_or_else(
        || file.ends_with(".py"),
        |p| workspace::owns(root, p, &file),
    ) {
        return None;
    }
    let line = u32::try_from(frame["line"].as_u64()?).ok()?;
    let mut matches = rules
        .iter()
        .filter(|r| r.file == file && r.data["sha256"] == source["sha256"] && r.line != line)
        .filter_map(|row| {
            let candidate = match row.kind.as_str() {
                "rule" => legacy_return(&row.data["rule"], line)?,
                "decision" if row.data["schema"] == 2 => decision_return(&row.data, line)?,
                _ => return None,
            };
            Some((row, candidate))
        });
    let (row, (ordinal, site)) = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    let text = read_source(root, &file, clean)?;
    if digest(text.as_bytes()) != source["sha256"].as_str()? {
        return None;
    }
    let from = row.data["from"].as_str()?;
    let arm = if ordinal.is_some() {
        "then"
    } else {
        "otherwise"
    };
    let mut data = json!({"branch":arm,"guard":ordinal,"declaration":row.line,"from":from,
        "sha256":row.data["sha256"]});
    let label = match site {
        ReturnSite::Legacy(value) => {
            // Legacy rules lack ranges for excluding inline returns.
            if !text
                .lines()
                .nth(line.checked_sub(1)? as usize)?
                .trim_start()
                .starts_with("return")
            {
                return None;
            }
            data["value"] = json!(value);
            format!("{from} → {value}")
        }
        ReturnSite::Position { id, version, range } => {
            covers_return(&text, line, range)?;
            data["basis"] = json!("site_reached");
            data["action"] = json!("return");
            data["claim_id"] = json!(id);
            data["claim_version"] = json!(version);
            format!("{from} · достигнута позиция return")
        }
    };
    Some(
        Row::new(
            "observed_outcome",
            &file,
            line,
            label,
            "observed",
            row.depth,
        )
        .data(data),
    )
}

pub(crate) fn outcomes(
    root: &Path,
    request: &ExecutionQuery,
    rows: &[Row],
) -> std::result::Result<(Report, Option<history::Batch>), String> {
    let mut runs = Vec::new();
    let mut parsed = Report::default();
    let spots = read_spans(
        root,
        &request.trace_file,
        &request.revision,
        &mut parsed,
        &mut runs,
    )?;
    if !(1..=64).contains(&runs.len()) {
        return Err("Для сценария укажите от 1 до 64 запусков DAP.".into());
    }
    let clean = clean_sources(root, &request.revision)?;
    let mut report = link_runs(root, &clean, request, rows, &runs)?;
    if request.target == Target::Queue {
        correlation::apply(&spots, &runs, &mut report, parsed.incomplete);
    }
    let batch = if request.target == Target::Return {
        let project_hash = request
            .project
            .as_deref()
            .and_then(|p| workspace::manifest(root, &clean, p, &rows[0].file));
        let evidence = Evidence {
            root,
            clean: &clean,
            request,
            rows,
            project_hash,
        };
        history::stage(&evidence, &runs, &mut report).map_err(|e| e.to_string())?
    } else {
        None
    };
    Ok((report, batch))
}

fn link_runs(
    root: &Path,
    clean: &Option<Paths>,
    request: &ExecutionQuery,
    rows: &[Row],
    runs: &[Capture],
) -> std::result::Result<Report, String> {
    let entry = rows.first().ok_or("Нет точки входа для сопоставления")?;
    let project_hash = request
        .project
        .as_deref()
        .and_then(|p| workspace::manifest(root, clean, p, &entry.file));
    let mut result = Report::default();
    let evidence = Evidence {
        root,
        clean,
        request,
        rows,
        project_hash,
    };
    if matches!(request.target, Target::Recovery | Target::Redelivery) {
        let run = runs.first().ok_or("Нет запуска для проверки опыта")?;
        let hit = match runs {
            _ if request.target == Target::Redelivery => redelivery::confirm(runs, &evidence),
            [run] => run
                .check_run(request, None)
                .and_then(|()| recovery::confirm(run, &evidence)),
            _ => Err("для проверки восстановления нужен один запуск"),
        };
        evidence.record(&mut result, run, None, hit);
        return Ok(result);
    }
    let mut messages = queue::Messages::default();
    let mut sessions = BTreeSet::new();
    for run in runs {
        if !sessions.insert(&run.session_id) {
            return Err("Для каждого запуска нужен отдельный sessionId.".into());
        }
        let hit = match run.check_run(request, evidence.project_hash.as_deref()) {
            Err(reason) => Err(reason),
            Ok(()) if request.target == Target::Return => run.outcome(&evidence),
            Ok(()) if run.stops.is_empty() => Err("нет остановок очереди"),
            Ok(()) => {
                messages.add(run);
                continue;
            }
        };
        evidence.record(&mut result, run, None, hit);
    }
    messages.finish(&evidence, &mut result);
    if request.target == Target::Queue {
        // Stop numbers describe a single session, never a cross-process timeline.
        result.rows.sort_by(|a, b| {
            a.data["scope"]
                .as_str()
                .cmp(&b.data["scope"].as_str())
                .then_with(|| a.data["stop"].as_u64().cmp(&b.data["stop"].as_u64()))
        });
    }
    Ok(result)
}

struct Evidence<'a> {
    root: &'a Path,
    clean: &'a Option<Paths>,
    request: &'a ExecutionQuery,
    rows: &'a [Row],
    project_hash: Option<String>,
}

impl Evidence<'_> {
    fn record(
        &self,
        result: &mut Report,
        run: &Capture,
        stop: Option<NonZeroU32>,
        hit: std::result::Result<Row, &'static str>,
    ) {
        let entry = &self.rows[0];
        let request = self.request;
        let build = run
            .build_id
            .eq_ignore_ascii_case(&request.build_id)
            .then_some(&request.build_id);
        let mut row = hit.unwrap_or_else(|reason| {
            result.incomplete = true;
            Row::new(
                "observation_gap",
                &entry.file,
                entry.line,
                reason.to_owned(),
                "unknown",
                0,
            )
            .data(json!({}))
        });
        row.data["scope"] = json!(run.scope());
        row.data["revision"] = json!(request.revision);
        row.data["build"] = json!(build);
        if matches!(request.target, Target::Recovery | Target::Redelivery) {
            row.data["target"] = json!(request.target);
            row.data["broker"] = json!(request.broker);
        }
        if request.target == Target::Queue {
            row.data["target"] = json!("queue");
            if let Some(number) = stop {
                row.data["stop"] = json!(number);
            }
        }
        if let Some(hash) = &self.project_hash {
            row.data["project"] = json!(request.project);
            row.data["project_sha256"] = json!(hash);
        }
        if matches!(
            row.kind.as_str(),
            "observed_queue" | "observed_recovery" | "observed_redelivery"
        ) {
            let broker = if row.data["acknowledged"] == true || row.kind == "observed_redelivery" {
                "acknowledged"
            } else if row.kind == "observed_recovery" {
                "recovery_observed"
            } else {
                "not_measured"
            };
            let storage = if row.kind == "observed_redelivery" {
                "commit_observed"
            } else {
                "not_measured"
            };
            row.data["signals"] = json!({"test":"passed","debugger":"site_reached","broker":broker,"storage":storage});
        }
        result.rows.push(row);
    }
}

impl Capture {
    pub(super) fn validate(&self, revision: &str) -> std::result::Result<usize, String> {
        if !self.revision.eq_ignore_ascii_case(revision)
            || self.session_id.trim().is_empty()
            || self
                .test_id
                .iter()
                .chain(&self.attempt_id)
                .any(|s| s.trim().is_empty())
            || self.build_id.trim().is_empty()
        {
            return Err("Проверьте revision, sessionId и buildId снимка".into());
        }
        let mut count = self.waits.len();
        for wait in &self.waits {
            if !self.same_run(wait)
                || wait
                    .get("eventName")
                    .is_some_and(|name| name != "TaskWaitBegin")
            {
                return Err("Событие не соответствует TaskWaitBegin этого запуска".into());
            }
        }
        for stop in &self.stops {
            if !(1..=32).contains(&stop.stack_frames.len()) {
                return Err("Для каждой остановки укажите от 1 до 32 кадров".into());
            }
            count += stop.stack_frames.len();
        }
        if count == 0 {
            return Err("Нет кадров или ожиданий в снимке".into());
        }
        Ok(count)
    }

    fn scope(&self) -> String {
        let mut key = json!([self.session_id, self.process_id, self.build_id]);
        if let Some(project) = &self.project {
            key = json!([key, self.revision, project, self.project_sha256]);
        }
        if let Some(id) = &self.batch_id {
            key = json!([key, id]);
        }
        digest(key.to_string().as_bytes())[..24].to_owned()
    }
}

fn frame_data(scope: &str, stop: &Stop, index: usize, frame: &Value) -> Value {
    let synthetic = frame["synthetic"] == true || frame["presentationHint"] == "label";
    let mut data = json!({"scope":scope, "stop":stop.stop, "frame":index, "synthetic":synthetic,
        "reason":"Кадр стека не идентифицирует задачу или причину продолжения."});
    if index == 0 {
        data["breakpoint"] = json!(match (stop.verified, stop.requested_line) {
            (Some(false), _) => "unverified",
            (Some(true), Some(line)) if frame["line"] != line.get() => "moved",
            (Some(true), Some(_)) => "verified",
            _ => "unknown",
        });
    }
    data
}

// TaskWaitBegin carries a proposed continuation, never evidence of its execution.
fn wait_data(scope: &str, wait: &Value) -> Value {
    let task = |key: &str| {
        wait[key]
            .as_u64()
            .filter(|n| (1..=i32::MAX as u64).contains(n))
    };
    let origin = task("OriginatingTaskID");
    let awaited = task("TaskID");
    let continuation = task("ContinueWithTaskID");
    let behavior = match wait["Behavior"].as_u64() {
        Some(1) => "synchronous",
        Some(2) => "asynchronous",
        _ => "unknown",
    };
    let mut data = json!({"scope":scope, "origin":origin, "awaited":awaited,
        "continuation":continuation, "behavior":behavior, "correlation":"explicit"});
    if behavior == "unknown" || origin.is_none() || awaited.is_none() || continuation.is_none() {
        data["correlation"] = json!("unknown");
        data["reason"] = json!("Неполные идентификаторы или неизвестный вид ожидания.");
    }
    data
}

pub(super) fn append(
    root: &Path,
    clean: &Option<Paths>,
    captures: Vec<Capture>,
    report: &mut Report,
) {
    let mut sources = BTreeMap::new();
    let mut manifests = BTreeMap::new();
    let mut locate = |event: &Value, project: Option<&str>, expected: Option<&str>| {
        let file = project_file(root, event["source"]["path"].as_str()?)?;
        if let Some(project) = project {
            let actual = manifests
                .entry((project.to_owned(), file.clone()))
                .or_insert_with(|| workspace::manifest(root, clean, project, &file));
            if actual.as_deref()? != expected? {
                return None;
            }
        } else if expected.is_some() {
            return None;
        }
        let line = u32::try_from(event["line"].as_u64()?).ok()?;
        let hash = event["source"]["sha256"].as_str()?;
        let (lines, current) = sources
            .entry(file.clone())
            .or_insert_with(|| {
                let src = read_source(root, &file, clean)?;
                Some((src.lines().count(), digest(src.as_bytes())))
            })
            .as_ref()?;
        ((1..=*lines).contains(&(line as usize)) && hash.eq_ignore_ascii_case(current))
            .then_some((file, line))
    };
    let mut skipped = false;
    for capture in captures {
        let scope = capture.scope();
        let mut position = |item: &Value| {
            locate(
                item,
                capture.project.as_deref(),
                capture.project_sha256.as_deref(),
            )
        };
        for stop in &capture.stops {
            for (i, frame) in stop.stack_frames.iter().enumerate() {
                if !capture.same_source(&stop.metadata)
                    || !capture.same_source(frame)
                    || !capture.same_source(&frame["source"])
                {
                    skipped = true;
                    continue;
                }
                let Some((file, line)) = position(frame) else {
                    skipped = true;
                    continue;
                };
                let data = frame_data(&scope, stop, i, frame);
                report.rows.push(
                    Row::new("dap_frame", &file, line, "DAP".into(), "observed", 0).data(data),
                );
            }
        }
        for wait in capture.waits {
            let Some((file, line)) = position(&wait) else {
                skipped = true;
                continue;
            };
            let data = wait_data(&scope, &wait);
            report.incomplete |= data["correlation"] == "unknown";
            report.rows.push(
                Row::new(
                    "task_wait",
                    &file,
                    line,
                    "TaskWaitBegin".into(),
                    "observed",
                    0,
                )
                .data(data),
            );
        }
    }
    if skipped {
        report.incomplete = true;
        report.notes.push("Пропущены кадры или ожидания без актуального проекта, файла, строки или совпадающего SHA-256.".into());
    }
}
