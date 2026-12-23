//! Compare local evidence against externally maintained, revision-pinned flow steps.
//! A match is a location and identifier check, never a proof of the narrative.
use crate::{
    Failure,
    flows::{architecture::publication, digest, plain, publish},
    report::{Page, Report, Row},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    time::SystemTime,
};

const OUT: &str = crate::flows::OUT;

#[path = "chain.rs"]
mod chain;
#[path = "coverage.rs"]
mod coverage;
#[path = "drift.rs"]
mod drift;
#[path = "proof.rs"]
mod proof;
#[path = "yields.rs"]
mod yields;
use drift::Tracking;

// Each Codex session can attach a different external map. Watch publications
// even when another session holds the graph writer lock for this project.
pub(crate) struct Monitor {
    _watch: notify::RecommendedWatcher,
    active: std::sync::Arc<std::sync::Mutex<bool>>,
}

impl Drop for Monitor {
    fn drop(&mut self) {
        // Wait for a publication in progress and cancel any debounced events.
        *self.active.lock().unwrap_or_else(|e| e.into_inner()) = false;
    }
}

impl Monitor {
    pub(crate) fn start(
        root: &Path,
        manifest: Option<&Path>,
        source: Option<&str>,
        revision: Option<&str>,
        path_prefix: Option<&str>,
        flow: Option<&str>,
        options: Option<(&Page, bool, bool)>,
    ) -> Result<(Self, String, Option<Value>), Failure> {
        use notify::Watcher;
        use std::{sync::mpsc, thread, time::Duration};
        let dir = root.join(OUT);
        if !plain(root, &dir) {
            return Err("Unsafe output path".into());
        }
        let default_path = root.join("docs/flows/graph.json");
        let mut audit = Audit::load_prefixed(
            root,
            manifest.unwrap_or(&default_path),
            source,
            revision,
            path_prefix,
        )?;
        fs::create_dir_all(&dir)?;
        let (tx, rx) = mpsc::channel();
        let mut watch = notify::recommended_watcher(tx)?;
        watch.watch(&dir, notify::RecursiveMode::Recursive)?;
        audit.refresh(&BTreeSet::new())?;
        let text = audit.report(flow);
        let data = options
            .map(|(p, drift_only, suggestions_only)| {
                audit.structured(flow, p, drift_only, suggestions_only)
            })
            .transpose()?;
        let active = std::sync::Arc::new(std::sync::Mutex::new(true));
        let current = active.clone();
        thread::spawn(move || {
            loop {
                let retry = if audit.deferred.is_empty() {
                    Duration::from_secs(3)
                } else {
                    Duration::from_millis(100)
                };
                let first = match rx.recv_timeout(retry) {
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(mpsc::RecvTimeoutError::Timeout) => None,
                    Ok(e) => {
                        thread::sleep(Duration::from_millis(250));
                        Some(e)
                    }
                };
                let mut changed = BTreeSet::new();
                for event in first.into_iter().chain(rx.try_iter()).flatten() {
                    if event.kind.is_access() {
                        continue;
                    }
                    for path in event.paths {
                        if let Ok(relative) = path.strip_prefix(&dir)
                            && let Some(file) = relative.to_string_lossy().strip_suffix(".json")
                            && !file.starts_with('.')
                        {
                            changed.insert(file.replace('\\', "/"));
                        }
                    }
                }
                let active = current.lock().unwrap();
                if !*active {
                    break;
                }
                if let Err(e) = audit.refresh(&changed) {
                    eprintln!("CodeWaymark audit: {e}");
                }
            }
        });
        Ok((
            Self {
                _watch: watch,
                active,
            },
            text,
            data,
        ))
    }
}
const FORMAT: &str = "codewaymark.audit.v1";

#[derive(Deserialize)]
struct Manifest {
    sources: BTreeMap<String, String>,
    flows: BTreeMap<String, Flow>,
}
#[derive(Deserialize)]
struct Flow {
    parts: Vec<String>,
}
#[derive(Deserialize)]
struct Part {
    flow: String,
    nodes: BTreeMap<String, Participant>,
    edges: Vec<Transition>,
}
#[derive(Deserialize)]
struct Participant {
    r#type: String,
}
#[derive(Deserialize, Serialize)]
struct Transition {
    step: u32,
    kind: String,
    source: String,
    contract: String,
    from: String,
    to: String,
}

#[derive(Serialize)]
struct Step {
    flow: String,
    origin: String,
    target: String,
    #[serde(flatten)]
    edge: Transition,
    #[serde(skip)]
    file: String,
    #[serde(skip)]
    first: u32,
    #[serde(skip)]
    last: u32,
    #[serde(flatten)]
    check: Check,
    reason: &'static str,
    coverage: &'static str,
    chain: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    operations: Option<Value>,
    #[serde(flatten)]
    tracking: Tracking,
}
#[derive(Serialize)]
struct Check {
    status: &'static str,
    evidence: &'static str,
    line: Option<u32>,
    proof: Option<String>,
    #[serde(skip)]
    transfers: String,
}
impl Check {
    fn status(status: &'static str) -> Self {
        Self {
            status,
            evidence: "none",
            line: None,
            proof: None,
            transfers: String::new(),
        }
    }
}

fn safe(base: &Path, file: &str) -> Result<PathBuf, Failure> {
    let path = base.join(file);
    if file.is_empty()
        || file.contains(['\\', ':'])
        || Path::new(file).is_absolute()
        || !plain(base, &path)
    {
        return Err(format!("Unsafe map path {file}").into());
    }
    Ok(path)
}

type Stamp = (SystemTime, u64);
fn stamp(file: &Path) -> Option<Stamp> {
    let m = fs::metadata(file).ok()?;
    Some((m.modified().ok()?, m.len()))
}

// Only reuse a Git-verified commit while HEAD still names the same loose object.
// Packed refs, linked worktrees and symbolic chains use Git's own resolution.
fn loose_head(root: &Path) -> Option<String> {
    let git = root.join(".git");
    let read = |file: PathBuf| {
        if !plain(root, &file) || fs::metadata(&file).ok()?.len() > 1024 {
            return None;
        }
        fs::read_to_string(file).ok()
    };
    let head = read(git.join("HEAD"))?;
    let value = match head.trim().strip_prefix("ref: ") {
        Some(name)
            if name.starts_with("refs/heads/")
                && !name.contains([':', '\\'])
                && name
                    .split('/')
                    .all(|c| !c.is_empty() && c != "." && c != "..") =>
        {
            read(git.join(name))?
        }
        Some(_) => return None,
        None => head,
    };
    let id = value.trim();
    (matches!(id.len(), 40 | 64) && id.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| id.to_owned())
}

pub(crate) fn revision(root: &Path, declared: Option<&str>) -> (Option<String>, &'static str) {
    if !root.join(".git").exists() {
        return (declared.map(str::to_owned), "declared");
    }
    static VERIFIED: std::sync::Mutex<BTreeMap<PathBuf, String>> =
        std::sync::Mutex::new(BTreeMap::new());
    let current = loose_head(root);
    if let Some(id) = &current
        && VERIFIED
            .lock()
            .is_ok_and(|cache| cache.get(root) == Some(id))
    {
        return (current, "git_head");
    }
    let head = crate::flows::impact::git(root, &["rev-parse", "--verify", "HEAD^{commit}"])
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .map(|s| s.trim().to_owned())
        .filter(|s| matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit()));
    if let Some(id) = &head
        && current.as_ref() == Some(id)
        && let Ok(mut cache) = VERIFIED.lock()
    {
        if cache.len() >= 64 {
            cache.clear();
        }
        cache.insert(root.to_owned(), id.clone());
    }
    (head, "git_head")
}

pub(crate) struct Audit {
    root: PathBuf,
    manifest: PathBuf,
    source: Option<String>,
    path_prefix: Option<String>,
    declared: Option<String>,
    expected: Option<String>,
    actual: Option<String>,
    revision_state: &'static str,
    watched: BTreeMap<PathBuf, Stamp>,
    steps: Vec<Step>,
    first: bool,
    links_pending: bool,
    deferred: BTreeSet<String>,
    generation: Option<String>,
    card_stamps: BTreeMap<String, Option<Stamp>>,
}

impl Audit {
    // Keep existing baseline paths and cursors unchanged for unprefixed maps.
    fn source_key(&self) -> Value {
        match &self.path_prefix {
            Some(prefix) => json!([self.source, prefix]),
            None => json!(self.source),
        }
    }

    #[cfg(test)]
    pub(crate) fn load(
        root: &Path,
        manifest: &Path,
        source: Option<&str>,
        revision_id: Option<&str>,
    ) -> Result<Self, Failure> {
        Self::load_prefixed(root, manifest, source, revision_id, None)
    }

    fn load_prefixed(
        root: &Path,
        manifest: &Path,
        source: Option<&str>,
        revision_id: Option<&str>,
        path_prefix: Option<&str>,
    ) -> Result<Self, Failure> {
        let base = manifest.parent().ok_or("Missing map directory")?;
        if !manifest.is_absolute() || !plain(base, manifest) {
            return Err("Expected absolute graph.json path without links".into());
        }
        let mut watched = BTreeMap::new();
        let mut read = |path: &Path| -> Result<Vec<u8>, Failure> {
            watched.insert(path.to_owned(), stamp(path).ok_or("Missing map file")?);
            Ok(fs::read(path)?)
        };
        let map: Manifest = serde_json::from_slice(&read(manifest)?)?;
        if let Some(prefix) = path_prefix {
            if prefix.len() != 1
                || !prefix.as_bytes()[0].is_ascii_punctuation()
                || matches!(prefix, "." | "/" | "\\" | ":")
            {
                return Err(
                    "path_prefix must be one ASCII punctuation mark except '.', '/', '\\' or ':'"
                        .into(),
                );
            }
            if !source.is_some_and(|s| !s.is_empty() && map.sources.contains_key(s)) {
                return Err("path_prefix requires an explicit source from manifest.sources".into());
            }
        }
        let (actual, kind) = revision(root, revision_id);
        let source = source.map(str::to_owned).or_else(|| {
            let mut candidates = map
                .sources
                .iter()
                .filter(|(_, hash)| map.sources.len() == 1 || actual.as_ref() == Some(hash));
            let (key, _) = candidates.next()?;
            candidates.next().is_none().then(|| key.clone())
        });
        let expected = source.as_ref().and_then(|k| map.sources.get(k)).cloned();
        let revision_state = match (&actual, &expected) {
            (Some(a), Some(b)) if !a.eq_ignore_ascii_case(b) => "mismatch",
            (Some(a), Some(_))
                if matches!(a.len(), 40 | 64) && a.bytes().all(|b| b.is_ascii_hexdigit()) =>
            {
                kind
            }
            _ => "unknown",
        };
        let mut steps = Vec::new();
        for (flow, group) in map.flows {
            for file in group.parts {
                let part: Part = serde_json::from_slice(&read(&safe(base, &file)?)?)?;
                if part.flow != flow {
                    return Err("Map part references another flow".into());
                }
                for edge in part.edges {
                    let location = match path_prefix {
                        Some(prefix) => {
                            let Some(path) = edge.source.strip_prefix(prefix) else {
                                continue;
                            };
                            path
                        }
                        None if edge.source.starts_with(['@', '!']) => continue,
                        None => edge.source.as_str(),
                    };
                    let (file, range) =
                        location.rsplit_once(':').ok_or("Missing map line range")?;
                    safe(root, file)?;
                    let (start, end) = range.split_once('-').unwrap_or((range, range));
                    let participant = |key: &str| {
                        part.nodes
                            .get(key)
                            .map(|p| p.r#type.clone())
                            .ok_or("Unknown map participant")
                    };
                    steps.push(Step {
                        flow: flow.clone(),
                        origin: participant(&edge.from)?,
                        target: participant(&edge.to)?,
                        file: file.to_owned(),
                        first: start.parse()?,
                        last: end.parse()?,
                        edge,
                        check: Check::status("unchecked"),
                        reason: "Ревизия карты не подтверждена",
                        coverage: "unverified",
                        chain: "unverified",
                        operations: None,
                        tracking: Tracking::default(),
                    })
                }
            }
        }
        Ok(Self {
            root: root.to_owned(),
            manifest: manifest.to_owned(),
            source,
            path_prefix: path_prefix.map(str::to_owned),
            declared: revision_id.map(str::to_owned),
            expected,
            actual,
            revision_state,
            watched,
            steps,
            first: true,
            links_pending: false,
            deferred: BTreeSet::new(),
            generation: None,
            card_stamps: BTreeMap::new(),
        })
    }

    pub(crate) fn refresh(&mut self, changed: &BTreeSet<String>) -> Result<(), Failure> {
        if self
            .watched
            .iter()
            .any(|(path, ts)| stamp(path) != Some(*ts))
            || (!self.first && revision(&self.root, self.declared.as_deref()).0 != self.actual)
        {
            *self = Self::load_prefixed(
                &self.root,
                &self.manifest,
                self.source.as_deref(),
                self.declared.as_deref(),
                self.path_prefix.as_deref(),
            )?;
        }
        let verified = matches!(self.revision_state, "git_head" | "declared");
        if self.first && verified {
            self.restore_baselines()?;
        }
        let before = if verified {
            publication(&self.root)?
        } else {
            (false, None)
        };
        if before.0 && !self.deferred.is_empty() && changed.is_empty() {
            return Ok(());
        }
        // Watcher batches can lag the commit. Compare metadata once per generation
        // and load evidence only for the cards that changed.
        let advanced = self.generation != before.1;
        let mut stamps = BTreeMap::new();
        if !before.0 && (advanced || self.first) && verified {
            for step in &self.steps {
                stamps.entry(step.file.clone()).or_insert_with(|| {
                    stamp(&self.root.join(OUT).join(format!("{}.json", step.file)))
                });
            }
        }
        let unknown_batch = before.0
            && self.deferred.is_empty()
            && !self.steps.iter().any(|s| changed.contains(&s.file));
        let mut selected: BTreeMap<String, Vec<&mut Step>> = BTreeMap::new();
        for step in &mut self.steps {
            if self.first
                || unknown_batch
                || changed.contains(&step.file)
                || step
                    .tracking
                    .dependencies
                    .keys()
                    .any(|p| advanced || changed.contains(p))
                || self.deferred.contains(&step.file)
                || (advanced && stamps.get(&step.file) != self.card_stamps.get(&step.file))
                || ((!changed.is_empty() || advanced || self.links_pending)
                    && (step.route().is_some()
                        || step.tool_name().is_some()
                        || step.edge.kind == "event"))
            {
                selected.entry(step.file.clone()).or_default().push(step);
            }
        }
        if !self.first && selected.is_empty() {
            if advanced && !before.0 {
                self.generation = before.1;
                self.card_stamps = stamps;
            }
            return Ok(());
        }
        let mut deferred = BTreeSet::new();
        if verified {
            // A route may be added, removed or disambiguated by another file.
            let need_http = !before.0 && selected.values().flatten().any(|s| s.route().is_some());
            let need_tools = !before.0
                && before.1.is_some()
                && selected.values().flatten().any(|s| s.tool_name().is_some());
            let need_events = !before.0
                && before.1.is_some()
                && selected.values().flatten().any(|s| s.edge.kind == "event");
            let crate::flows::architecture::AuditLinks {
                http,
                tools,
                events,
            } = crate::flows::architecture::audit_links(
                &self.root,
                need_http,
                need_tools,
                need_events,
            )
            .unwrap_or_default();
            let http_pending = need_http && http.is_none();
            let tools_pending = need_tools && tools.is_none();
            let events_pending = need_events && events.is_none();
            let pending = http_pending || tools_pending || events_pending;
            if pending
                && self.links_pending
                && changed.is_empty()
                && self.deferred.is_empty()
                && !advanced
            {
                return Ok(());
            }
            self.links_pending = pending;
            // Do not advance baselines until every selected input belongs to one generation.
            let mut sources = proof::Sources::default();
            if std::env::var("CODEWAYMARK_PROFILE").as_deref() == Ok("1") {
                sources.profile = Some(proof::Profile::default());
            }
            let inputs = selected
                .into_iter()
                .map(|(file, mut steps)| {
                    let data = if before.0 {
                        Err("analysis_unavailable")
                    } else {
                        sources.load(&self.root, &file).clone()
                    };
                    for step in &mut steps {
                        step.tracking.link = None;
                        step.tracking.candidate = None;
                        step.tracking.linked_pairs.clear();
                        step.tracking.event_context = None;
                        if let Ok(here) = &data {
                            sources.prepare(
                                &self.root,
                                step,
                                here,
                                events.as_deref().unwrap_or_default(),
                                tools.as_deref().unwrap_or_default(),
                                http.as_ref(),
                            );
                        }
                    }
                    (file, steps, data)
                })
                .collect::<Vec<_>>();
            let updating = before.0 || before != publication(&self.root)?;
            for (file, steps, mut data) in inputs {
                if updating {
                    deferred.insert(file);
                    data = Err("analysis_unavailable");
                }
                for step in steps {
                    let start = sources.profile.as_ref().map(|_| std::time::Instant::now());
                    step.check = match &data {
                        Ok(e)
                            if step.tracking.lost_analyzer(&e.analyzer)
                                || step.tracking.missing_dependency() =>
                        {
                            Check::status("analysis_unavailable")
                        }
                        Ok(_)
                            if http_pending && step.route().is_some()
                                || events_pending && step.edge.kind == "event" =>
                        {
                            Check::status("analysis_unavailable")
                        }
                        Ok(e) => {
                            let local = step.check_evidence(e, http.as_ref());
                            if local.status == "review"
                                && local.evidence == "none"
                                && step.tool_name().is_some()
                            {
                                if tools_pending {
                                    Check::status("analysis_unavailable")
                                } else {
                                    tools
                                        .as_deref()
                                        .and_then(|rows| step.tool_handler(e, rows))
                                        .unwrap_or(local)
                                }
                            } else {
                                local
                            }
                        }
                        Err(status) => Check::status(status),
                    };
                    if let Some(link) = step.tracking.link.take() {
                        step.apply_link(link);
                    }
                    let mut operations = data
                        .as_ref()
                        .ok()
                        .filter(|_| matches!(step.check.status, "review" | "matched"))
                        .and_then(|e| chain::details(step, e));
                    if let (Ok(e), Some(Value::Array(items))) = (&data, &mut operations)
                        && !e.yields.is_empty()
                        && step.check.status == "review"
                        && matches!(step.check.evidence, "none" | "instantiation")
                    {
                        step.record_yields(&e.yields, items);
                    }
                    if step.check.evidence == "tool_handler"
                        && let Some(item) = operations.as_mut().and_then(|v| v.get_mut(0))
                        && item["status"] == "missing"
                        && item["operation"].as_str() == step.tool_name()
                    {
                        item["kind"] = json!("registration");
                        item["status"] = json!("found");
                        item["line"] = json!(step.check.line);
                    }
                    if let (Ok(e), Some(Value::Array(items))) = (&data, &mut operations) {
                        step.complete_operations(e, items);
                        if step.check.status == "review"
                            && step.check.evidence == "none"
                            && let Some(local) = step.local_fact(e, items)
                        {
                            step.check = local;
                        }
                    }
                    step.operations = operations;
                    step.apply_transition();
                    step.classify_target(data.as_deref().ok(), &sources);
                    step.chain = data
                        .as_ref()
                        .map_or("unverified", |e| step.path_status(e, &sources));
                    step.coverage = step.check.coverage();
                    step.reason = step.reason_for(data.as_deref().ok());
                    let destination = data.as_ref().ok().and_then(|e| step.unique_destination(e));
                    step.observe(
                        &self.manifest,
                        self.source.as_deref(),
                        self.actual.as_deref(),
                        data.as_ref().map_or("", |e| e.analyzer.as_str()),
                        destination,
                    );
                    step.tracking.suggestion = step.suggestion(destination);
                    if let (Some(start), Ok(e), Some(p)) = (start, &data, &mut sources.profile) {
                        p.record(step, e, start.elapsed().as_micros());
                    }
                }
            }
            if let Some(profile) = sources.profile {
                eprintln!("CodeWaymarkAuditProfile {}", json!(profile));
            }
        }
        let previous = std::mem::replace(&mut self.deferred, deferred);
        let generation = before
            .1
            .as_deref()
            .filter(|_| !before.0 && self.deferred.is_empty());
        if let Err(error) = self.save_report(verified, generation) {
            self.deferred = previous;
            return Err(error);
        }
        if self.deferred.is_empty() && (self.first || advanced) {
            self.generation = before.1;
            self.card_stamps = stamps;
        }
        self.first = false;
        Ok(())
    }

    fn save_report(&self, verified: bool, generation: Option<&str>) -> Result<(), Failure> {
        let output = self.root.join(OUT).join(".audit.json");
        if !plain(&self.root, &output) {
            return Err("Unsafe audit destination".into());
        }
        if output.exists()
            && serde_json::from_slice::<Value>(&fs::read(&output)?)?["format"] != FORMAT
        {
            return Err("Audit destination contains an unrelated file".into());
        }
        if verified {
            self.save_baselines()?;
        }
        let mut report = json!({"format":FORMAT,"source":self.source,"expected":self.expected,"actual":self.actual,
            "generation":generation,"analysis_scope":"project_index",
            "revision_state":self.revision_state,"readiness":self.readiness(),"counts":self.counts(None, |c| c.status),
            "coverage_counts":self.counts(None,Check::coverage),
            "coverage_2_5_counts":self.counts(None,Check::coverage_2_5),
            "coverage_2_4_counts":self.counts(None,Check::coverage_2_4),
            "coverage_2_3_counts":self.counts(None,Check::coverage_2_3),
            "chain_counts":self.chain_counts(None),
            "evidence_counts":self.counts(None, |c| c.evidence),"drift_counts":self.drift_counts(None),"steps":self.steps});
        for (i, step) in self.steps.iter().enumerate() {
            report["steps"][i]["assessment"] = step.assessment();
        }
        if let Some(prefix) = &self.path_prefix {
            report["path_prefix"] = json!(prefix);
        }
        publish(&output, &serde_json::to_vec_pretty(&report)?)?;
        Ok(())
    }

    fn chain_counts(&self, flow: Option<&str>) -> BTreeMap<&'static str, usize> {
        let mut totals = BTreeMap::new();
        for step in self
            .steps
            .iter()
            .filter(|s| flow.is_none_or(|id| id == s.flow))
        {
            *totals.entry(step.chain).or_default() += 1;
        }
        totals
    }

    fn counts(
        &self,
        flow: Option<&str>,
        key: fn(&Check) -> &'static str,
    ) -> BTreeMap<&'static str, usize> {
        let mut counts = BTreeMap::new();
        for step in &self.steps {
            if flow.is_none_or(|id| id == step.flow) {
                *counts.entry(key(&step.check)).or_default() += 1;
            }
        }
        counts
    }

    fn readiness(&self) -> &'static str {
        if !self.deferred.is_empty() {
            "publishing"
        } else if !matches!(self.revision_state, "git_head" | "declared") {
            "unverified"
        } else if self.links_pending
            || self
                .steps
                .iter()
                .any(|s| !matches!(s.check.status, "matched" | "review" | "shifted"))
        {
            "incomplete"
        } else {
            "ready"
        }
    }

    pub(crate) fn report(&self, flow: Option<&str>) -> String {
        let mut out = format!(
            "CodeWaymark · {} · {} · {}\nMap {} · project {}\n{} · {OUT}/.audit.json\nEvidence · {}\n",
            self.source.as_deref().unwrap_or("?"),
            self.revision_state,
            self.readiness(),
            self.expected.as_deref().unwrap_or("?"),
            self.actual.as_deref().unwrap_or("?"),
            json!(self.counts(flow, |c| c.status)),
            json!(self.counts(flow, |c| c.evidence))
        );
        out.push_str(&format!(
            "Покрытие · {}\n",
            json!(self.counts(flow, Check::coverage))
        ));
        let drift = self.drift_counts(flow);
        out.push_str(&format!("Цепочки · {}\n", json!(self.chain_counts(flow))));
        if !drift.is_empty() {
            out.push_str(&format!("Drift · {}\n", json!(drift)));
        }
        if let Some(id) = flow {
            for s in self.steps.iter().filter(|s| s.flow == id) {
                let mut found = s.check.line.map(|n| format!(" → L{n}")).unwrap_or_default();
                if let Some(reason) = s.tracking.drift {
                    found.push_str(&format!(" · drift={reason}"));
                }
                if let Some(tip) = &s.tracking.suggestion {
                    if let Some(source) = tip["candidate_source"].as_str() {
                        found.push_str(&format!(" · review_location={source}"));
                    } else {
                        found.push_str(" · manual_review");
                    }
                }
                out.push_str(&format!(
                    "{} #{} · {} · {} · {}{found} · {} · {} · {}\n",
                    s.flow,
                    s.edge.step,
                    s.check.status,
                    s.check.evidence,
                    s.edge.source,
                    s.chain,
                    s.reason,
                    s.check.proof.as_deref().unwrap_or(&s.edge.contract)
                ));
            }
        }
        out
    }

    fn structured(
        &self,
        flow: Option<&str>,
        options: &Page,
        drift_only: bool,
        suggestions_only: bool,
    ) -> Result<Value, String> {
        let mut report = Report {
            incomplete: !matches!(self.revision_state, "git_head" | "declared")
                || !self.deferred.is_empty(),
            readiness: Some(self.readiness()),
            ..Report::default()
        };
        report.notes.push(format!(
            "{} · {} · {}",
            self.source.as_deref().unwrap_or("?"),
            self.revision_state,
            self.expected.as_deref().unwrap_or("?")
        ));
        let mut totals = BTreeMap::<_, usize>::new();
        for s in self
            .steps
            .iter()
            .filter(|s| flow.is_none_or(|id| s.flow == id))
        {
            report.incomplete |= !matches!(s.check.status, "matched" | "review" | "shifted");
            if (drift_only && s.tracking.drift.is_none())
                || (suggestions_only && s.tracking.suggestion.is_none())
            {
                continue;
            }
            *totals.entry(s.coverage).or_default() += 1;
            let label = format!(
                "{}-{} · {} · {}",
                s.flow, s.edge.step, s.check.status, s.edge.contract
            );
            let mut data = json!({"flow":s.flow,"step":s.edge.step,"status":s.check.status,"source":s.edge.source,
                "evidence":s.check.evidence,"reason":s.reason,"coverage":s.coverage,
                "origin":s.origin,"target":s.target,"kind":s.edge.kind,"contract":s.edge.contract,
                "proof":s.check.proof,"expected":self.expected,"revision_state":self.revision_state});
            if let Some(ops) = &s.operations {
                data["operations"] = ops.clone();
            }
            data["chain"] = json!(s.chain);
            data["assessment"] = s.assessment();
            if let Some(link) = &s.tracking.link {
                data["link"] = link.clone();
            }
            if let Some(kind) = s.tracking.drift {
                data["drift"] = json!(kind);
                data["baseline"] = s.previous();
            }
            if let Some(tip) = &s.tracking.suggestion {
                data["suggestion"] = tip.clone();
            }
            report.rows.push(
                Row::new(
                    "map",
                    &s.file,
                    s.check.line.unwrap_or(s.first),
                    label,
                    s.check.evidence,
                    1,
                )
                .data(data),
            );
        }
        report.notes.push(format!("Покрытие · {}", json!(totals)));
        if !drift_only && !suggestions_only {
            report
                .notes
                .push(format!("Цепочки · {}", json!(self.chain_counts(flow))));
        }
        let query = json!([
            "audit_flows",
            self.readiness(),
            self.manifest,
            self.source_key(),
            flow,
            drift_only,
            suggestions_only
        ])
        .to_string();
        report.page(&self.root, &query, options, self.actual.as_deref())
    }
}

struct Evidence {
    identities: BTreeMap<String, (String, u32)>,
    writes: Vec<Value>,
    event_declarations: Vec<(String, u32)>,
    event_refs: Vec<Value>,
    implementations: Vec<Value>,
    calls: Vec<Value>,
    signatures: BTreeMap<(String, u32), String>,
    members: Vec<(String, u32)>,
    incoming: Vec<Value>,
    source: String,
    lines: u32,
    analyzer: String,
    events: Vec<Event>,
    yields: Vec<yields::Site>,
    declarations: Vec<(String, u32)>,
}
#[derive(Clone)]
struct Event {
    replacement: Option<crate::semantic::FileReplacement>,
    span: Option<[u32; 2]>,
    symbol_id: String,
    arguments: Option<String>,
    kind: String,
    name: String,
    site: Option<String>,
    type_args: Option<String>,
    line: u32,
    proof: String,
    transfers: String,
    owner: Option<String>,
    owner_line: Option<u64>,
    detail: Option<String>,
    destination: Option<(String, u64)>,
    received: bool,
}

fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !(c == '_' || c.is_alphanumeric()))
        .filter(|w| !w.is_empty())
}

fn proof(edge: &Value, engine: &str, name: &str) -> String {
    let mut text = format!("{engine} {name}");
    if edge["kind"] == "call" {
        for binding in edge["bindings"].as_array().into_iter().flatten().take(3) {
            if let (Some(input), Some(parameter)) =
                (binding["input"].as_str(), binding["parameter"].as_str())
            {
                text.push_str(&format!(" · {input} → {parameter}"));
            }
        }
        if let Some(result) = edge["result"].as_str().filter(|s| !s.is_empty()) {
            text.push_str(&format!(" · результат {result}"));
        }
    }
    text
}

impl Evidence {
    fn load(root: &Path, file: &str) -> Result<Self, &'static str> {
        let source = safe(root, file).map_err(|_| "unsafe_path")?;
        let path = safe(root, &format!("{OUT}/{file}.json")).map_err(|_| "unsafe_path")?;
        let bytes = fs::read(source).map_err(|_| "missing_source")?;
        let doc: Value = serde_json::from_slice(&fs::read(path).map_err(|_| "missing_card")?)
            .map_err(|_| "invalid_card")?;
        let text = std::str::from_utf8(&bytes).map_err(|_| "invalid_source")?;
        let source: Vec<_> = text.lines().collect();
        let lines = source.len() as u32;
        if doc["schema"] != crate::flows::SCHEMA
            || doc["path"] != file
            || doc["sha256"] != digest(&bytes)
            || doc["lines"] != lines
        {
            return Err("stale_card");
        }
        let mut events = Vec::new();
        // A semantic fact carries a short owner. Resolve it only inside a single
        // enclosing declaration; two same-named methods must not share facts.
        let mut scopes = BTreeMap::<_, Vec<_>>::new();
        let mut declarations = Vec::new();
        let mut identities = BTreeMap::new();
        let mut event_declarations = Vec::new();
        let mut signatures = BTreeMap::new();
        let mut members = Vec::new();
        let mut methods = Vec::new();
        for symbol in doc["symbols"].as_array().into_iter().flatten() {
            if let (Some(name), Some(start), Some(end)) = (
                symbol["name"].as_str(),
                symbol["line"].as_u64(),
                symbol["end"].as_u64(),
            ) {
                scopes
                    .entry(name.rsplit("::").next().unwrap())
                    .or_default()
                    .push((start..=end, name, symbol["kind"].as_str()));
                if symbol["kind"] == "event" && start > 0 && start <= end && end <= u64::from(lines)
                {
                    event_declarations.push((name.to_owned(), start as u32));
                }
                if matches!(symbol["kind"].as_str(), Some("property" | "field"))
                    && start > 0
                    && start <= end
                    && end <= u64::from(lines)
                {
                    members.push((name.to_owned(), start as u32));
                }
                if matches!(symbol["kind"].as_str(), Some("method" | "function"))
                    && start > 0
                    && start <= end
                    && end <= u64::from(lines)
                {
                    declarations.push((name.to_owned(), start as u32));
                    if let Some(id) = symbol["symbol_id"].as_str().filter(|s| !s.is_empty()) {
                        identities
                            .entry(id.to_owned())
                            .and_modify(|v| *v = (String::new(), 0))
                            .or_insert((name.to_owned(), start as u32));
                    }
                    if let Some(signature) = symbol["signature"].as_str() {
                        signatures.insert((name.to_owned(), start as u32), signature.to_owned());
                    }
                    methods.push((start..=end, name));
                }
            }
        }
        let offsets = crate::syntax::Offsets::new(text);
        let mut add = |edge: &Value, name: &Value, engine: &str| {
            let Some(name) = name.as_str() else { return };
            let Some(line) = edge["line"].as_u64().and_then(|n| u32::try_from(n).ok()) else {
                return;
            };
            let kind = match edge["kind"].as_str() {
                Some("call" | "calls") => "call",
                Some("write" | "writes") => "write",
                Some("read" | "reads") => "read",
                Some(k @ ("error" | "return" | "event" | "unknown_call" | "instantiates")) => k,
                _ => return,
            };
            if line > 0 && line <= lines {
                let indexed = edge["from"]["name"].as_str();
                let owner = indexed
                    .or_else(|| edge["owner"].as_str())
                    .and_then(|owner| {
                        if scopes.is_empty() {
                            return indexed.map(|name| (name, None));
                        }
                        let candidates = scopes.get(owner.rsplit("::").next()?)?.iter().filter(
                            |(range, name, _)| {
                                range.contains(&u64::from(line))
                                    && indexed.is_none_or(|id| id == *name)
                            },
                        );
                        // A constructor shares its short name and body range
                        // with its enclosing class. Keep overloads distinct.
                        let constructor = candidates
                            .clone()
                            .any(|(_, _, kind)| *kind == Some("constructor"));
                        let mut candidates = candidates
                            .filter(|(_, _, kind)| !constructor || *kind == Some("constructor"));
                        let (range, name, _) = candidates.next()?;
                        candidates
                            .next()
                            .is_none()
                            .then_some((*name, Some(*range.start())))
                    });
                // Distinct lambdas inside the same method must not form
                // a single sequence, even if they start on the same line.
                let owner = if edge["owner"] == "<module>"
                    || indexed == Some("<module>") && kind == "instantiates"
                {
                    // Adapters also use this label for field initializers.
                    (!scopes
                        .values()
                        .flatten()
                        .any(|(range, ..)| range.contains(&u64::from(line))))
                    .then(|| ("<module>".to_owned(), None))
                } else if edge["owner"] == "<anonymous>" {
                    edge["closure"][0]
                        .as_u64()
                        .zip(edge["closure"][1].as_u64())
                        .and_then(|(start, col)| {
                            if start == 0 || start > u64::from(line) {
                                return None;
                            }
                            if !scopes
                                .values()
                                .flatten()
                                .any(|(range, ..)| range.contains(&start))
                            {
                                return Some((format!("<module>@{start}.{col}"), Some(start)));
                            }
                            let mut enclosing = methods.iter().filter(|(range, _)| {
                                range.contains(&start)
                                    && start <= u64::from(line)
                                    && range.contains(&u64::from(line))
                            });
                            let (_, name) = enclosing.next()?;
                            enclosing
                                .next()
                                .is_none()
                                .then(|| (format!("{name}@{start}.{col}"), Some(start)))
                        })
                } else {
                    owner.map(|(name, line)| (name.to_owned(), line))
                };
                let destination = edge["target_file"]
                    .as_str()
                    .zip(edge["target_line"].as_u64())
                    .or_else(|| edge["to"]["file"].as_str().zip(edge["to"]["line"].as_u64()));
                let span = edge
                    .get("span")
                    .and_then(|v| <[u32; 2]>::deserialize(v).ok());
                let invocation = span.and_then(|[start, end]| {
                    let pos = offsets.byte(start);
                    let row = source[(line - 1) as usize];
                    let offset = row.as_ptr() as usize - text.as_ptr() as usize;
                    (offset..offset + row.len())
                        .contains(&pos)
                        .then(|| text.get(pos..offsets.byte(end)))
                        .flatten()
                        .filter(|s| chain::invocation(s, name))
                });
                let snippet = invocation.unwrap_or(source[(line - 1) as usize]);
                events.push(Event {
                    replacement: edge
                        .get("replacement")
                        .and_then(|v| crate::semantic::FileReplacement::deserialize(v).ok()),
                    span: span.filter(|_| invocation.is_some()),
                    symbol_id: edge["symbol_id"].as_str().unwrap_or_default().into(),
                    arguments: invocation
                        .and_then(|s| s.strip_suffix(')')?.split_once('('))
                        .map(|(_, a)| a.to_owned()),
                    kind: kind.into(),
                    name: name.into(),
                    type_args: chain::type_args(snippet, name),
                    site: if edge["kind"] == "call" {
                        chain::call_site(snippet, name)
                    } else {
                        None
                    },
                    line,
                    proof: proof(edge, engine, name),
                    // The displayed proof only shows three bindings. Changes to
                    // later arguments and unbound positions must still be visible.
                    transfers: json!([
                        edge["bindings"],
                        edge["sinks"],
                        edge["arguments"],
                        edge["result"],
                        edge["target_file"],
                        edge["to"]["file"]
                    ])
                    .to_string(),
                    owner_line: owner.as_ref().and_then(|o| o.1),
                    owner: owner.map(|o| o.0),
                    detail: edge["detail"].as_str().map(str::to_owned),
                    destination: destination.map(|(file, line)| (file.to_owned(), line)),
                    received: edge["result"].as_str().is_some_and(|s| !s.is_empty()),
                });
            }
        };
        let mut resolved = BTreeSet::new();
        let short = |name: &str| {
            name.rsplit(['.', ':'])
                .next()
                .unwrap_or_default()
                .to_owned()
        };
        for fact in doc["facts"].as_array().into_iter().flatten() {
            if fact["kind"] == "call"
                && fact["target_line"].as_u64().is_some_and(|n| n > 0)
                && fact["target_file"].as_str().is_some_and(|f| !f.is_empty())
                && let (Some(line), Some(name)) = (fact["line"].as_u64(), fact["name"].as_str())
            {
                resolved.insert((line, short(name)));
            }
            if fact["target_file"]
                .as_str()
                .is_some_and(crate::flows::is_test)
            {
                continue;
            }
            add(
                fact,
                &fact["name"],
                doc["analyzer"].as_str().unwrap_or("semantic"),
            );
        }
        let mut implementations = Vec::new();
        let mut event_refs = Vec::new();
        let mut writes = Vec::new();
        let mut calls = Vec::new();
        for edge in doc["edges"].as_array().into_iter().flatten() {
            if edge["kind"] == "references"
                && edge["provenance"] == "Roslyn"
                && edge["test"] == false
                && (edge["from"]["file"] == file || edge["to"]["file"] == file)
            {
                event_refs.push(edge.clone());
            }
            // Keep the directed site for strict joins, before deduplicating
            // the local display against short semantic facts.
            if edge["kind"] == "calls" && edge["from"]["file"] == file {
                calls.push(edge.clone());
            }
            if edge["kind"] == "writes"
                && edge["from"]["file"] == file
                && edge["test"] == false
                && edge["provenance"] == doc["analyzer"]
            {
                writes.push(edge.clone());
            }
            // A resolved site supersedes both duplicate and conflicting short-name lookups.
            if matches!(edge["kind"].as_str(), Some("call" | "calls"))
                && let (Some(line), Some(name)) =
                    (edge["line"].as_u64(), edge["to"]["name"].as_str())
                && resolved.contains(&(line, short(name)))
            {
                continue;
            }
            if edge["from"]["file"] == file
                && (edge["provenance"] == "indexed"
                    || matches!(edge["kind"].as_str(), Some("instantiates" | "implements"))
                        && matches!(edge["provenance"].as_str(), Some("Roslyn" | "TypeScript"))
                        && edge["provenance"] == doc["analyzer"])
                && edge["test"] != true
                && !edge["to"]["file"]
                    .as_str()
                    .is_some_and(crate::flows::is_test)
            {
                if edge["kind"] == "implements" {
                    if let (Some(_), Some(line), Some(_)) = (
                        edge["from"]["name"].as_str(),
                        edge["from"]["line"].as_u64(),
                        edge["to"]["name"].as_str(),
                    ) && edge["to"]["line"].as_u64().is_some_and(|n| n > 0)
                        && edge["to"]["file"].as_str().is_some_and(|s| !s.is_empty())
                        && edge["line"] == line
                        && line <= u64::from(lines)
                    {
                        implementations.push(edge.clone());
                    }
                } else {
                    add(
                        edge,
                        &edge["to"]["name"],
                        edge["provenance"].as_str().unwrap_or("indexed"),
                    );
                }
            }
        }
        Ok(Self {
            writes,
            event_refs,
            event_declarations,
            implementations,
            calls,
            identities,
            signatures,
            members,
            incoming: doc["edges"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|e| {
                    e["kind"] == "calls"
                        && e["to"]["file"] == file
                        && e["test"] != true
                        && e["provenance"] != "heuristic"
                })
                .map(|e| {
                    json!({"from":e["from"],"to":e["to"],"line":e["line"],
                    "compiler":if e["test"]==false { &e["provenance"] } else { &Value::Null }})
                })
                .collect(),
            source: text.to_owned(),
            lines,
            analyzer: doc["analyzer"].as_str().unwrap_or("indexed").to_owned(),
            events,
            yields: yields::collect(file, text, &methods),
            declarations,
        })
    }
}

impl Step {
    // A shifted target may belong to another caller, or several overloads on
    // the same line. Never turn that weak observation into an edit candidate.
    fn unique_destination<'a>(&self, evidence: &'a Evidence) -> Option<&'a (String, u64)> {
        if self.check.evidence != "participants" && self.check.status != "shifted" {
            return None;
        }
        let line = self.check.line?;
        let contract = self.normalized_contract();
        let stages = chain::stages(&contract, true)?;
        let mut events = evidence.events.iter().filter(|e| {
            if e.kind != self.edge.kind || e.owner.is_none() || !self.owns(e) {
                return false;
            }
            self.targets(e) && e.named_in(&stages)
        });
        let event = events.next()?;
        if event.line != line || events.next().is_some() {
            return None;
        }
        event
            .destination
            .as_ref()
            .filter(|(file, line)| !file.is_empty() && *line > 0)
    }

    fn observation(&self, event: &Event, status: &'static str, evidence: &'static str) -> Check {
        Check {
            status,
            evidence,
            line: Some(event.line),
            transfers: event.transfers.clone(),
            proof: Some(format!(
                "{} → {}",
                event.owner.as_deref().unwrap_or(&self.file),
                event.proof
            )),
        }
    }

    fn owns(&self, event: &Event) -> bool {
        !crate::flows::is_test(&self.file) && self.owns_site(event)
    }

    fn outcome(&self, event: &Event) -> Option<Check> {
        let detail = event.detail.as_deref().filter(|s| !s.is_empty())?;
        let contract = &self.edge.contract;
        let evidence = match event.kind.as_str() {
            "error" if words(contract).any(|s| s == detail) => "error_detail",
            "return"
                if contract
                    .split_once('→')
                    .map_or(contract.as_str(), |(_, result)| result)
                    .split(|c: char| !(c == '_' || c == '.' || c.is_alphanumeric()))
                    .any(|s| s == detail) =>
            {
                "return_detail"
            }
            _ => return None,
        };
        self.owns(event).then(|| Check {
            status: "review",
            evidence,
            line: Some(event.line),
            transfers: event.transfers.clone(),
            proof: Some(format!(
                "{} · {} · {detail}",
                event.owner.as_deref().unwrap_or(&self.file),
                event.proof
            )),
        })
    }

    fn check_evidence(&self, evidence: &Evidence, http: Option<&(Vec<Row>, Vec<Row>)>) -> Check {
        if self.first == 0 || self.last < self.first {
            return Check::status("invalid_range");
        }
        let contract = self.normalized_contract();
        let stages = chain::operation_stages(self, &contract, true).unwrap_or_default();
        let mut elsewhere = Vec::new();
        let mut matches = Vec::new();
        let mut outcome = None;
        let mut effects = Vec::new();
        for e in &evidence.events {
            let effect = e.kind == "call" && matches!(self.edge.kind.as_str(), "event" | "write");
            if e.kind != self.edge.kind && !effect {
                continue;
            }
            let inside = self.last <= evidence.lines && (self.first..=self.last).contains(&e.line);
            if inside && outcome.is_none() {
                outcome = self.outcome(e);
            }
            if matches!(e.kind.as_str(), "return" | "error")
                || !self.targets(e)
                || !e.named_in(&stages)
            {
                continue;
            }
            if effect {
                if inside && self.owns(e) && e.resolved() {
                    effects.push(e);
                }
            } else if inside {
                matches.push(e);
            } else {
                elsewhere.push(e);
            }
        }
        if let Some(first) = matches.first() {
            if let Some(event) = matches.iter().find(|e| {
                self.owns(e)
                    && !matches.iter().any(|other| {
                        other.name == e.name
                            && other.destination != e.destination
                            && self.owns(other)
                    })
            }) {
                return self.observation(event, "matched", "participants");
            }
            return self.observation(first, "review", "target");
        }
        if self.last <= evidence.lines {
            if let Some(write) = self.collection_write(evidence, &stages) {
                return write;
            }
            let chain = chain::find(self, evidence);
            if chain
                .as_ref()
                .is_some_and(|c| c.evidence.starts_with("ordered_"))
            {
                return chain.unwrap();
            }
            if let [event] = effects.as_slice() {
                return self.observation(event, "review", "effect_call");
            }
            if let Some(local) = outcome
                .or_else(|| self.http_evidence(http))
                .or_else(|| self.result_site(evidence, &stages))
                .or(chain)
                .or_else(|| self.member_group(evidence, &stages))
                .or_else(|| self.local_call(evidence, &stages))
            {
                return local;
            }
            if elsewhere.len() != 1
                && let Some(fragment) = chain::callback_fragment(self, evidence, &stages)
                    .or_else(|| chain::participant_operation(self, evidence, &stages))
                    .or_else(|| self.member_site(evidence, &stages))
                    .or_else(|| self.target_operation(evidence, &stages))
            {
                return fragment;
            }
        }
        match elsewhere.as_slice() {
            [event] => self.observation(event, "shifted", "none"),
            _ if self.last > evidence.lines => Check::status("invalid_range"),
            _ => Check::status("review"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const REV: &str = "1111111111111111111111111111111111111111";

    fn span(source: &str, body: &str) -> [usize; 2] {
        let start = source.split_once(body).unwrap().0.encode_utf16().count();
        [start, start + body.encode_utf16().count()]
    }

    fn fixture(root: &Path) -> Result<PathBuf, Failure> {
        fs::create_dir_all(root.join(OUT))?;
        let path = root.join("graph.json");
        fs::write(
            &path,
            json!({
                "sources":{"sample":REV},
                "flows":{"payment":{"parts":["part.json"]}}
            })
            .to_string(),
        )?;
        fs::write(root.join("part.json"), json!({
            "flow":"payment",
            "nodes":{"A":{"type":"Shop"},"B":{"type":"Price"}},
            "edges":[
                {"step":1,"kind":"call","from":"A","to":"B","source":"a.cs:1-2","contract":"Price.Calculate(amount)"},
                {"step":2,"kind":"call","from":"A","to":"B","source":"b.cs:1","contract":"Price.Calculate(amount)"},
                {"step":3,"kind":"call","from":"A","to":"B","source":"@foreign.cs:1","contract":"Calculate()"},
                {"step":4,"kind":"call","from":"A","to":"B","source":"!other.cs:1","contract":"Calculate()"}
            ]
        }).to_string())?;
        let source = "order\nPrice.Calculate(amount)\n";
        fs::write(root.join("a.cs"), source)?;
        fs::write(root.join(OUT).join("a.cs.json"), json!({
           "schema":crate::flows::SCHEMA,"path":"a.cs","sha256":digest(source.as_bytes()),"lines":2,
           "edges":[{"from":{"file":"a.cs","name":"Shop::Order"},"to":{"name":"Price::Calculate","file":"price.cs","line":12},"line":2,"kind":"calls","provenance":"indexed"}]
        }).to_string())?;
        fs::write(root.join("b.cs"), source)?;
        fs::write(root.join(OUT).join("b.cs.json"), json!({
            "schema":crate::flows::SCHEMA,"path":"b.cs","sha256":digest(source.as_bytes()),"lines":2,
            "edges":[{"from":{"file":"b.cs"},"to":{"name":"Price::Calculate"},"line":1,"kind":"calls","provenance":"heuristic"}],
            "facts":[{"owner":"Order","kind":"call","name":"Price.Calculate","line":2}],"analyzer":"semantic"
        }).to_string())?;
        Ok(path)
    }

    fn result(root: &Path) -> Value {
        serde_json::from_slice(&fs::read(root.join(OUT).join(".audit.json")).unwrap()).unwrap()
    }

    fn yield_report(
        file: &str,
        source: &str,
        contract: &str,
        kind: &str,
        last: usize,
        facts: Value,
    ) -> Result<Value, Failure> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let path = fixture(root)?;
        let lines = source.lines().count();
        let parsed = crate::syntax::parse(crate::syntax::language(file).unwrap(), source);
        let symbols = parsed
            .defs
            .iter()
            .filter(|d| !matches!(d.kind.as_str(), "file" | "import" | "variable"))
            .map(|d| json!({"name":d.qualified,"line":d.line,"end":d.end,"kind":d.kind}))
            .collect::<Vec<_>>();
        fs::write(root.join(file), source)?;
        fs::write(
            root.join(OUT).join(format!("{file}.json")),
            json!({
                "schema":crate::flows::SCHEMA,"path":file,"sha256":digest(source.as_bytes()),
                "lines":lines,"symbols":symbols,"facts":facts
            })
            .to_string(),
        )?;
        fs::write(
            root.join("part.json"),
            json!({
                "flow":"payment","nodes":{"A":{"type":"Shop"},"B":{"type":"Price"}},
                "edges":[{"step":1,"kind":kind,"from":"A","to":"B",
                    "source":format!("{file}:1-{last}"),"contract":contract}]
            })
            .to_string(),
        )?;
        Audit::load(root, &path, None, Some(REV))?.refresh(&BTreeSet::new())?;
        Ok(result(root)["steps"][0].take())
    }

    #[test]
    fn audit24_requires_the_exact_implementation_and_call_site() -> Result<(), Failure> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let manifest = fixture(root)?;
        fs::write(root.join("part.json"),json!({"flow":"payment",
            "nodes":{"A":{"type":"IShop"},"B":{"type":"IPrice"}},
            "edges":[{"step":1,"kind":"call","from":"A","to":"B","source":"a.cs:3-5","contract":"IPrice.Total(int n) → int"}]
        }).to_string())?;
        let text = "interface IShop {\nint Pay(int n); }\nclass Shop : IShop { public int Pay(int n) {\nreturn price.Total(n);\n} }\ninterface IPrice {\nint Total(int n); }";
        fs::write(root.join("a.cs"), text)?;
        let body = json!({"file":"a.cs","name":"Sale::Shop::Pay","line":3});
        let doc = json!({
            "schema":crate::flows::SCHEMA,"sha256":digest(text.as_bytes()),"path":"a.cs",
            "analyzer":"Roslyn","lines":7,
            "symbols":[{"kind":"method","name":"Sale::IShop::Pay","line":2,"end":2,"signature":"(n)"},
                {"kind":"method","name":body["name"],"line":3,"end":5,"signature":"(n)"},
                {"kind":"method","name":"Sale::IPrice::Total","symbol_id":"price","line":7,"end":7,"signature":"(n)"}],
            "edges":[{"kind":"implements","from":body,"to":{"file":"a.cs","name":"Sale::IShop::Pay","line":2},"line":3,"provenance":"Roslyn","test":false},
                {"kind":"calls","from":body,"to":{"file":"a.cs","name":"Sale::IPrice::Total","line":7},"line":4,"provenance":"Roslyn","test":false,"arguments":"n","result":"return"}],
            "facts":[{"kind":"call","name":"IPrice.Total","owner":"Pay","line":4,
                "symbol_id":"price","span":span(text,"price.Total(n)"),
                "target_file":"a.cs","target_line":7,"arguments":"n","result":"return"}]
        });
        let run = |card: &Value| -> Result<Value, Failure> {
            fs::write(root.join(OUT).join("a.cs.json"), card.to_string())?;
            Audit::load(root, &manifest, None, Some(REV))?.refresh(&BTreeSet::new())?;
            Ok(result(root)["steps"][0].clone())
        };
        let step = run(&doc)?;
        assert_eq!(step["evidence"], "implementation_call", "{step}");
        let mut wrong = doc.clone();
        let altered = text.replace(
            "return price.Total(n);",
            "other.Read(n); return price.Total(n);",
        );
        fs::write(root.join("a.cs"), &altered)?;
        wrong["sha256"] = json!(digest(altered.as_bytes()));
        wrong["facts"][0]["span"] = json!(span(&altered, "other.Read(n)"));
        assert_ne!(run(&wrong)?["coverage"], "matched");
        fs::write(root.join("a.cs"), text)?;
        assert_eq!(step["coverage"], "matched");
        assert_eq!(step["link"]["interface"]["line"], 2);
        let mut same_line = doc.clone();
        same_line["symbols"].as_array_mut().unwrap().push(json!({
            "kind":"method","name":"Sale::IShop::Reset","line":2,"end":2,"signature":"()"
        }));
        assert_eq!(run(&same_line)?["link"]["interface"]["signature"], "(n)");
        assert_eq!(step["link"]["site"]["declaration"], 3);
        assert_eq!(step["link"]["definition"]["line"], 7);
        assert_eq!(step["operations"][0]["status"], "found");
        for (ptr, val) in [
            ("/edges/0", Value::Null),
            ("/edges/1/from/line", json!(2)),
            ("/edges/1/to/line", json!(6)),
            ("/edges/0/to/name", json!("Other::IShop::Pay")),
            ("/edges/1/provenance", json!("indexed")),
            ("/edges/0/provenance", json!("indexed")),
            ("/edges/1/arguments", json!("other")),
            ("/symbols/2/signature", Value::Null),
            ("/facts/0/symbol_id", json!("moved")),
            ("/facts/0/span", Value::Null),
            ("/facts/0/span", json!([1, 4])),
            ("/analyzer", json!("TypeScript")),
            (
                "/facts",
                json!([doc["facts"][0],{"kind":"call","name":"Other.Fetch","owner":"Pay","line":4}]),
            ),
            (
                "/edges",
                json!([doc["edges"][0], doc["edges"][1], doc["edges"][1]]),
            ),
            (
                "/edges",
                json!([doc["edges"][0], doc["edges"][0], doc["edges"][1]]),
            ),
            ("/facts", json!([doc["facts"][0], doc["facts"][0]])),
            ("/symbols/0/line", json!(1)),
            ("/symbols/2/name", json!("Other::IPrice::Total")),
        ] {
            let mut mutated = doc.clone();
            *mutated.pointer_mut(ptr).unwrap() = val;
            assert_ne!(run(&mutated)?["coverage"], "matched", "{ptr}");
        }
        for name in [
            "Other::IPrice::Total",
            "Sale::IPrice::Total",
            "Other::IShop::Pay",
        ] {
            let mut mutated = doc.clone();
            mutated["symbols"]
                .as_array_mut()
                .unwrap()
                .push(json!({"kind":"method","name":name,"line":1,"end":1}));
            assert_ne!(run(&mutated)?["coverage"], "matched", "{name}");
        }
        Ok(())
    }

    #[test]
    fn audit24_distinguishes_returned_values_from_guarded_writes() -> Result<(), Failure> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let manifest = fixture(root)?;
        fs::write(root.join("part.json"),json!({"flow":"payment",
            "nodes":{"A":{"type":"Shop"},"B":{"type":"Price"}},
            "edges":[{"step":1,"kind":"return","from":"B","to":"A","source":"a.cs:3","contract":"Total(n) → int?"},
                {"step":2,"kind":"write","from":"A","to":"B","source":"a.cs:3","contract":"Total(n) → int?"}]
        }).to_string())?;
        let text = "class Shop {\nvoid Pay(int n) {\nvar amount = price.Total(n);\n} }\nclass Price {\nint? Total(int x) {\nif (x<0) return null;\nvalue = x;\nreturn x;\n}\nint value;\n}";
        let doc = json!({
            "schema":crate::flows::SCHEMA,"path":"a.cs","analyzer":"Roslyn","lines":12,
            "symbols":[{"kind":"method","name":"Shop::Pay","line":2,"end":4,"signature":"(n)"},
                {"kind":"method","name":"Price::Total","line":6,"end":10,"symbol_id":"price","signature":"(x)"},
                {"kind":"field","name":"Price::value","line":11,"end":11}],
            "edges":[{"kind":"calls","from":{"file":"a.cs","name":"Shop::Pay","line":2},"to":{"file":"a.cs","name":"Price::Total","line":6},"line":3,"provenance":"Roslyn","test":false,"arguments":"n","result":"amount"}],
            "facts":[{"kind":"call","name":"Price.Total","owner":"Pay","line":3,
                "symbol_id":"price","span":span(text,"price.Total(n)"),
                "target_file":"a.cs","target_line":6,"arguments":"n","result":"amount","bindings":[{"input":"n","parameter":"x","forwarded":true}]},
                {"kind":"return","name":"return","owner":"Total","line":7},
                {"kind":"write","name":"Price.value","owner":"Total","line":8,"target_file":"a.cs","target_line":11,
                "bindings":[{"input":"x","parameter":"write","forwarded":true}]},
                {"kind":"return","name":"return","owner":"Total","line":9}]
        });
        let run = |mut card: Value, src: &str| -> Result<Value, Failure> {
            fs::write(root.join("a.cs"), src)?;
            card["sha256"] = json!(digest(src.as_bytes()));
            fs::write(root.join(OUT).join("a.cs.json"), card.to_string())?;
            Audit::load(root, &manifest, None, Some(REV))?.refresh(&BTreeSet::new())?;
            Ok(result(root)["steps"].clone())
        };
        let steps = run(doc.clone(), text)?;
        let ret = &steps[0];
        assert_eq!(ret["evidence"], "result_branches", "{ret}");
        assert_eq!(ret["coverage"], "matched");
        assert_eq!(ret["assessment"]["coverage_2_3"], "partial");
        assert_eq!(ret["assessment"]["contract"], "open");
        assert_eq!(ret["link"]["exits"][0]["kind"], "null");
        assert_eq!(ret["link"]["result"], "amount");
        let write = &steps[1];
        assert_eq!(write["evidence"], "write_effect", "{write}");
        assert_eq!(write["coverage"], "partial");
        assert_eq!(write["link"]["writes"][0]["symbol"], "Price.value");
        assert_eq!(write["link"]["writes"][0]["input"], "n");
        assert_eq!(write["link"]["exits"][0]["branch_line"], 7);
        for expr in ["return;", "throw new Exception();"] {
            let altered = text.replace("return null;", expr);
            assert_ne!(run(doc.clone(), &altered)?[0]["coverage"], "matched");
        }
        let mut altered = doc.clone();
        altered["facts"][1]["line"] = json!(8);
        assert_ne!(run(altered, text)?[0]["coverage"], "matched");
        let mut altered = doc.clone();
        altered["facts"][2]["bindings"][0]["forwarded"] = json!(false);
        assert_ne!(run(altered, text)?[1]["evidence"], "write_effect");
        let mut altered = doc.clone();
        altered["facts"]
            .as_array_mut()
            .unwrap()
            .push(doc["facts"][2].clone());
        assert_ne!(run(altered, text)?[1]["evidence"], "write_effect");
        let mut altered = doc;
        altered["edges"][0]["from"]["line"] = json!(1);
        let bad = run(altered, text)?;
        assert_ne!(bad[0]["coverage"], "matched");
        assert_ne!(bad[1]["evidence"], "write_effect");
        Ok(())
    }

    #[test]
    fn proof21_links_verified_call_sites_to_declarations_and_results() -> Result<(), Failure> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let manifest = fixture(root)?;
        let caller = "class Shop {\n int Pay(){ int n = 1;\n var amount = p.Total(n);\n return amount;\n }\n}";
        let provider = "class Price {\n int Total(){\n return 1;\n }\n}";
        let edge = json!({"kind":"calls","line":3,"provenance":"Roslyn",
            "from":{"name":"Shop::Pay","line":2,"file":"shop.cs"},
            "to":{"name":"Price::Total","line":2,"file":"price.cs"}});
        let write = |f: &str, text: &str, method: &str, facts: Value| -> Result<(), Failure> {
            fs::write(root.join(f), text)?;
            fs::write(root.join(OUT).join(format!("{f}.json")),json!({
                "schema":crate::flows::SCHEMA,"sha256":digest(text.as_bytes()),"path":f,
                "analyzer":"Roslyn","lines":text.lines().count(),"facts":facts,"edges":[edge],
                "symbols":[{"kind":"method","name":method,"symbol_id":method,"line":2,"end":text.lines().count()-1}]
            }).to_string())?;
            Ok(())
        };
        let call = json!({"kind":"call","line":3,"name":"Price.Total","owner":"Pay",
            "symbol_id":"Price::Total","span":span(caller,"p.Total(n)"),
            "bindings":[{"input":"n","parameter":"number","source_line":2}],
            "result":"amount","target_file":"price.cs","target_line":2});
        write("shop.cs", caller, "Shop::Pay", json!([call]))?;
        write(
            "price.cs",
            provider,
            "Price::Total",
            json!([{"kind":"return","line":3,"owner":"Total","name":"return"}]),
        )?;
        fs::write(root.join("part.json"),json!({"flow":"payment",
            "nodes":{"A":{"type":"Shop"},"B":{"type":"Price"}},
            "edges":[{"step":1,"kind":"call","from":"A","to":"B","source":"price.cs:2-4","contract":"Total()"},
                     {"step":2,"kind":"return","from":"B","to":"A","source":"shop.cs:3","contract":"Total() → amount"}]
        }).to_string())?;
        let mut audit = Audit::load(root, &manifest, None, Some(REV))?;
        audit.refresh(&BTreeSet::new())?;
        let report = result(root);
        assert_eq!(report["coverage_counts"]["matched"], 2, "{report}");
        let page = audit.structured(None, &Page::default(), false, false)?;
        for row in page["rows"].as_array().unwrap() {
            let link = &row["data"]["link"];
            assert_eq!(link["site"]["file"], "shop.cs");
            assert_eq!(link["site"]["line"], 3);
            assert_eq!(link["definition"]["line"], 2);
            assert_eq!(link["definition"]["file"], "price.cs");
        }
        assert_eq!(report["steps"][1]["evidence"], "result_binding");
        assert_eq!(report["steps"][1]["link"]["result"], "amount");
        assert_eq!(report["steps"][0]["chain"], "single", "{report}");
        assert_eq!(report["steps"][1]["chain"], "linked", "{report}");
        let mut stale = call.clone();
        stale["symbol_id"] = json!("Price::Other");
        write("shop.cs", caller, "Shop::Pay", json!([stale]))?;
        audit.refresh(&BTreeSet::from(["shop.cs".into()]))?;
        assert!(
            result(root)["steps"]
                .as_array()
                .unwrap()
                .iter()
                .all(|s| s["coverage"] != "matched")
        );
        write("shop.cs", caller, "Shop::Pay", json!([call]))?;
        audit.refresh(&BTreeSet::from(["shop.cs".into()]))?;
        let shift_site = |new_line: u32| -> Result<(), Failure> {
            let mut doc: Value =
                serde_json::from_slice(&fs::read(root.join(OUT).join("price.cs.json"))?)?;
            doc["edges"][0]["line"] = json!(new_line);
            fs::write(root.join(OUT).join("price.cs.json"), doc.to_string())?;
            Ok(())
        };
        let mut shifted = call.clone();
        shifted["line"] = json!(4);
        shifted["span"] = json!(span(&caller.replace(" int n", "\n int n"), "p.Total(n)"));
        shifted["bindings"][0]["source_line"] = json!(3);
        write(
            "shop.cs",
            &caller.replace(" int n", "\n int n"),
            "Shop::Pay",
            json!([shifted]),
        )?;
        shift_site(4)?;
        audit.refresh(&BTreeSet::from(["shop.cs".into(), "price.cs".into()]))?;
        let relocated = result(root);
        assert_eq!(relocated["steps"][0]["drift"], "moved");
        assert!(relocated["steps"][0]["suggestion"]["candidate_source"].is_null());
        write("shop.cs", caller, "Shop::Pay", json!([call]))?;
        shift_site(3)?;
        let part = root.join("part.json");
        let original = fs::read_to_string(&part)?;
        fs::write(&part, original.replace("Total()", "Total<int>()"))?;
        Audit::load(root, &manifest, None, Some(REV))?.refresh(&BTreeSet::new())?;
        assert_ne!(result(root)["steps"][0]["coverage"], "matched");
        fs::write(
            &part,
            original.replace("Total() → amount", "Total() → amount()"),
        )?;
        Audit::load(root, &manifest, None, Some(REV))?.refresh(&BTreeSet::new())?;
        assert_eq!(
            result(root)["steps"][1]["operations"][1]["status"],
            "missing"
        );
        fs::write(&part, original)?;
        fs::write(root.join("shop.cs"), "changed")?;
        audit.refresh(&BTreeSet::from(["shop.cs".into()]))?;
        assert_eq!(result(root)["steps"][0]["status"], "analysis_unavailable");
        let mut modified = call.clone();
        modified["bindings"] = json!([{"input":"new","parameter":"number"}]);
        write("shop.cs", caller, "Shop::Pay", json!([modified]))?;
        audit.refresh(&BTreeSet::from(["shop.cs".into()]))?;
        assert_eq!(result(root)["steps"][0]["drift"], "changed");
        write("shop.cs", caller, "Shop::Pay", json!([call]))?;
        fs::write(root.join("price.cs"), "changed")?;
        audit.refresh(&BTreeSet::from(["price.cs".into()]))?;
        let stale = result(root);
        assert_ne!(stale["steps"][1]["coverage"], "matched");
        assert!(stale["steps"][1]["link"].is_null());
        assert_eq!(stale["steps"][1]["status"], "analysis_unavailable");
        assert!(stale["steps"][1]["drift"].is_null());
        for (src, facts) in [
            (
                "class Price {\n int Total(){\n try { return 1; } finally { throw new System.Exception(); }\n }\n}",
                json!([{"kind":"return","line":3,"owner":"Total","name":"return"},
                    {"kind":"error","line":3,"owner":"Total","name":"throw"}]),
            ),
            (
                "class Price {\n int? Total(){\n return failed ? null :\n 1;\n }\n}",
                json!([{"kind":"return","line":3,"owner":"Total","name":"return"}]),
            ),
            (
                "class Price {\n int Total(){\n if(failed) throw new System.Exception();\n return 1;\n }\n}",
                json!([{"kind":"error","line":3,"owner":"Total","name":"throw"},
                    {"kind":"return","line":4,"owner":"Total","name":"return"}]),
            ),
            (
                "class Price {\n int Total(){\n if(failed) return 0;\n return 1;\n }\n}",
                json!([
                {"kind":"return","line":3,"owner":"Total","name":"return"},
                {"kind":"return","line":4,"owner":"Total","name":"return"}]),
            ),
            (
                "class Price {\n void Total(){\n return;\n }\n}",
                json!([
                {"kind":"return","line":3,"owner":"Total","name":"return"}]),
            ),
        ] {
            write("price.cs", src, "Price::Total", facts)?;
            audit.refresh(&BTreeSet::from(["price.cs".into()]))?;
            assert_ne!(result(root)["steps"][1]["coverage"], "matched");
            if src.contains("failed") {
                let alternatives = &result(root)["steps"][1]["link"]["exits"];
                assert_eq!(alternatives[0]["branch_line"], 3);
                assert_eq!(alternatives[1]["line"], 4);
            }
        }
        write(
            "price.cs",
            provider,
            "Price::Total",
            json!([{"kind":"return","line":3,"owner":"Total","name":"return"}]),
        )?;
        write("shop.cs", caller, "Shop::Pay", json!([call, call]))?;
        audit.refresh(&BTreeSet::from(["price.cs".into(), "shop.cs".into()]))?;
        assert!(result(root)["coverage_counts"]["matched"].is_null());
        write("shop.cs", caller, "Shop::Pay", json!([call]))?;
        write(
            "price.cs",
            "class Price {\n int Total(){\n Save();\n return 1;\n }\n}",
            "Price::Total",
            json!([{"kind":"call","line":3,"owner":"Total","name":"Price.Save"}]),
        )?;
        fs::write(root.join("part.json"),json!({"flow":"payment",
            "nodes":{"A":{"type":"Shop"},"B":{"type":"Price"}},
            "edges":[{"step":1,"kind":"call","from":"A","to":"B","source":"price.cs:2-4","contract":"Total() → Save()"}]
        }).to_string())?;
        Audit::load(root, &manifest, None, Some(REV))?.refresh(&BTreeSet::new())?;
        assert_eq!(result(root)["steps"][0]["operations"][1]["status"], "found");
        Ok(())
    }

    #[test]
    fn proof22_checks_the_reaching_assignment_across_statements() -> Result<(), Failure> {
        let run = |gap: &str| {
            yield_report(
                "Shop.cs",
                &format!(
                    "class Shop {{ void Pay(bool flag) {{\nvar amount = p.Total();\n{gap}\np.Save(amount);\n}} }}\nclass Price {{\nint Total() => 3;\nvoid Save(int n) {{}}\n}}"
                ),
                "Total() → Save(amount)",
                "call",
                5,
                json!([
                    {"kind":"call","owner":"Pay","name":"Price.Total","line":2,"result":"amount","target_file":"Shop.cs","target_line":7},
                    {"kind":"call","owner":"Pay","name":"Price.Save","line":4,"target_file":"Shop.cs","target_line":8,
                     "bindings":[{"input":"amount","parameter":"n","source_line":2}]}
                ]),
            )
        };
        assert_eq!(run("var rate = 4;")?["chain"], "linked");
        for stmt in ["amount = 0;", "if (flag) amount = 0;", "return;"] {
            assert_ne!(run(stmt)?["chain"], "linked", "{stmt}");
        }
        Ok(())
    }

    #[test]
    fn proof21_order_is_not_value_transfer() -> Result<(), Failure> {
        let calls = |value: &str, file: &str, line: Option<u32>| {
            json!([
                {"kind":"call","owner":"Pay","name":"Price.Total","line":2,"result":"amount","target_file":file,"target_line":6},
                {"kind":"call","owner":"Pay","name":"Price.Save","line":3,"target_file":file,"target_line":7,
                 "bindings":[{"input":value,"parameter":"n","source_line":line}]}
            ])
        };
        let check = |value: &str, contract: &str, file: &str, line: Option<u32>| {
            yield_report(
                "Shop.cs",
                &format!(
                    "class Shop {{ void Pay() {{\nvar amount = p.Total();\np.Save({value});\n}} }}\nclass Price {{\nint Total() => 3;\nvoid Save(int n) {{}}\n}}"
                ),
                contract,
                "call",
                4,
                calls(value, file, line),
            )
        };
        let report = |v: &str, c: &str| check(v, c, "Shop.cs", Some(2));
        let contract = "Total() → Save(amount)";
        assert_ne!(
            check("amount", contract, "missing.cs", Some(2))?["chain"],
            "linked"
        );
        assert_ne!(
            check("amount", contract, "Shop.cs", None)?["chain"],
            "linked"
        );
        let s = report("amount", contract)?;
        assert_eq!(s["chain"], "linked", "{s}");
        assert_eq!(
            report("other", "Total() → Save(other)")?["chain"],
            "unlinked"
        );
        assert_ne!(
            report("amount", "Total() → ??? → Save(amount)")?["chain"],
            "linked"
        );
        assert_ne!(
            report("amount", "Total() · Save(amount)")?["chain"],
            "linked"
        );
        assert_ne!(
            report("amount", "Total() → int · Save(amount)")?["chain"],
            "linked"
        );
        Ok(())
    }

    #[test]
    fn proof21_recovers_an_exact_outer_caller_for_a_body_range() -> Result<(), Failure> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let manifest = fixture(root)?;
        let src = "class Shop {\nvoid Buy(){\nPay();\n}\nvoid Pay(){\nSave();\n}\nvoid Save(){}\n}";
        fs::write(root.join("shop.cs"), src)?;
        fs::write(root.join("part.json"),json!({"flow":"payment",
            "nodes":{"A":{"type":"Shop"},"B":{"type":"Price"}},
            "edges":[{"step":1,"kind":"call","from":"A","to":"B","source":"shop.cs:6","contract":"Buy → Pay → Save"}]
        }).to_string())?;
        let report = |target: u32, duplicate: bool, name: &str| -> Result<Value, Failure> {
            let mut facts = vec![
                json!({"kind":"call","line":3,"name":name,"owner":"Buy","target_file":"shop.cs","target_line":target}),
                json!({"kind":"call","line":6,"name":"Shop.Save","owner":"Pay","target_file":"shop.cs","target_line":8}),
            ];
            if duplicate {
                facts.push(facts[0].clone());
            }
            fs::write(
                root.join(OUT).join("shop.cs.json"),
                json!({"schema":crate::flows::SCHEMA,
                    "path":"shop.cs","lines":9,"sha256":digest(src.as_bytes()),"facts":facts,
                    "symbols":[{"kind":"method","name":"Shop::Buy","line":2,"end":4},
                        {"kind":"method","name":"Shop::Pay","line":5,"end":7},
                        {"kind":"method","name":"Shop::Save","line":8,"end":8}]
                })
                .to_string(),
            )?;
            Audit::load(root, &manifest, None, Some(REV))?.refresh(&BTreeSet::new())?;
            Ok(result(root)["steps"][0].take())
        };
        let step = report(5, false, "Shop.Pay")?;
        assert_eq!(step["operations"][0]["line"], 3, "{step}");
        assert_eq!(step["operations"][1]["line"], 5);
        assert_eq!(step["operations"][1]["outside_range"], true);
        assert_eq!(step["chain"], "linked");
        for rejected in [
            report(8, false, "Shop.Pay")?,
            report(5, true, "Shop.Pay")?,
            report(5, false, "Other.Pay")?,
        ] {
            assert_eq!(rejected["operations"][0]["status"], "missing");
        }
        let part = root.join("part.json");
        fs::write(
            &part,
            fs::read_to_string(&part)?.replace("→ Pay →", "→ Pay<int>() →"),
        )?;
        assert_eq!(
            report(5, false, "Shop.Pay")?["operations"][0]["status"],
            "missing"
        );
        Ok(())
    }

    #[test]
    fn qualified_read_at_a_recipient_is_not_delivery() -> Result<(), Failure> {
        let src = "class Price { void Render() {\nvar left = item.Caption;\nvar right = item.Caption;\n} }";
        let read = |line| json!({"kind":"read","name":"Item.Caption","line":line,"owner":"Render","target_file":"items.cs","target_line":3});
        let report =
            |contract: &str, facts| yield_report("Price.cs", src, contract, "event", 4, facts);
        let step = report("Updated → Item.Caption", json!([read(2)]))?;
        assert_eq!(step["evidence"], "member_site", "{step}");
        assert_eq!(step["coverage"], "partial");
        assert_eq!(step["operations"][1]["line"], 2);
        for (contract, facts) in [
            ("Updated → Item.Caption", json!([read(2), read(3)])),
            ("Updated → Other.Caption", json!([read(2)])),
            ("Updated → Caption", json!([read(2)])),
        ] {
            assert_eq!(report(contract, facts)?["evidence"], "none");
        }
        Ok(())
    }

    #[test]
    fn template_results_keep_separate_calls_and_reject_duplicate_sites() -> Result<(), Failure> {
        let src = "class Price { void Render() {\nvar left = service.Total();\nvar right = service.Count();\n} }";
        let calls = json!([
            {"kind":"call","name":"Shop.Total","line":2,"owner":"Render","result":"left","target_file":"store.cs","target_line":3},
            {"kind":"call","name":"Shop.Count","line":3,"owner":"Render","result":"right","target_file":"store.cs","target_line":5}
        ]);
        let report = |facts| {
            yield_report(
                "Price.cs",
                src,
                "Total() → snapshot · Count() → int",
                "return",
                4,
                facts,
            )
        };
        let step = report(calls.clone())?;
        assert_eq!(step["evidence"], "result_site", "{step}");
        assert_eq!(step["coverage"], "partial");
        assert_eq!(step["operations"][0]["line"], 2);
        assert_eq!(step["operations"][2]["line"], 3);
        let mut duplicate = calls;
        duplicate[1]["name"] = json!("Shop.Total");
        assert_eq!(report(duplicate)?["evidence"], "none");
        Ok(())
    }

    #[test]
    fn module_calls_inside_other_types_are_not_file_scope() -> Result<(), Failure> {
        let fact = json!([{"owner":"<module>","kind":"call","name":"Catalog.Load","line":1,"target_file":"Catalog.cs","target_line":4}]);
        let top = yield_report(
            "Shop.cs",
            "Catalog.Load();",
            "Catalog.Load()",
            "event",
            1,
            fact.clone(),
        )?;
        assert_eq!(top["evidence"], "participant_call", "{top}");
        let step = yield_report(
            "Shop.cs",
            "class Other { int n = Catalog.Load(); }",
            "Catalog.Load()",
            "event",
            1,
            fact,
        )?;
        assert_eq!(step["evidence"], "none", "{step}");
        Ok(())
    }

    #[test]
    fn yield_matches_roslyn_name_line_after_attributes() {
        let source =
            "class Shop {\n[Attr]\nIEnumerable<Item>\nStream() {\nyield return new Paid();\n}\n}";
        let sites = |start| yields::collect("a.cs", source, &[(start..=6, "Shop::Stream")]);
        assert_eq!(sites(2).len(), 1);
        assert_eq!(sites(4).len(), 1);
        assert!(sites(5).is_empty());
    }

    #[test]
    fn yield_fingerprint_covers_the_value_line_and_invocation() -> Result<(), Failure> {
        let report = |value: &str| {
            yield_report(
                "a.cs",
                &format!("class Shop {{\nobject Stream() {{\nyield return\n{value};\n}} }}"),
                "Paid",
                "event",
                5,
                json!([]),
            )
        };
        let call = report("new Paid()")?;
        assert_eq!(call["evidence"], "yield_detail", "{call}");
        for value in ["\nnew Paid()", "Paid"] {
            let other = report(value)?;
            assert_eq!(other["evidence"], "yield_detail", "{other}");
            assert_ne!(
                other["baseline"]["proof_hash"],
                call["baseline"]["proof_hash"]
            );
        }
        Ok(())
    }

    #[test]
    fn yield_events_are_local_and_never_expose_arguments() -> Result<(), Failure> {
        let source = "class Shop { IEnumerable<Event> Stream() {\n\
            yield return new Paid(secret);\nyield return new Done(null);\n} }";
        let step = yield_report(
            "a.cs",
            source,
            "Paid(amount) → Done(null)",
            "event",
            4,
            json!([]),
        )?;
        assert_eq!(step["evidence"], "yield_detail", "{step}");
        assert_eq!(step["baseline"]["evidence"], "yield_detail", "{step}");
        assert_eq!(step["status"], "review");
        assert_eq!(step["coverage"], "partial");
        assert_eq!(step["line"], 2);
        assert_eq!(step["operations"][0]["status"], "found");
        assert_eq!(step["operations"][1]["line"], 3);
        assert!(step["proof"].as_str().unwrap().contains("Tree-sitter"));
        assert!(!step.to_string().contains("secret"));
        let typed = yield_report("a.cs", source, "Paid<int>(amount)", "event", 4, json!([]))?;
        assert_eq!(typed["operations"][0]["status"], "missing");
        let with_creation = yield_report(
            "a.cs",
            source,
            "Paid(amount) → Done(null)",
            "event",
            4,
            json!([{"owner":"Stream","kind":"instantiates","name":"Paid","line":2,
                "target_file":"Paid.cs","target_line":1}]),
        )?;
        assert_eq!(with_creation["evidence"], "yield_detail", "{with_creation}");
        assert_eq!(
            with_creation["baseline"]["proof_hash"],
            step["baseline"]["proof_hash"]
        );
        let stronger = yield_report("a.cs", source, "Stream() → Paid", "return", 4, json!([]))?;
        assert_eq!(stronger["evidence"], "declaration_detail", "{stronger}");
        Ok(())
    }

    #[test]
    fn yield_value_may_belong_to_either_named_participant() -> Result<(), Failure> {
        let py = "class Price:\n def stream(self):\n  yield Paid(secret)";
        let js = "class Shop {\n *stream() {\n yield receipt; } }";
        let ts = "class Price {\n *stream() {\n yield new Paid(secret); } }";
        for (file, source, op) in [
            ("a.py", py, "Paid"),
            ("a.js", js, "receipt"),
            ("a.ts", ts, "Paid()"),
        ] {
            let step = yield_report(
                file,
                source,
                &format!("Total → {op}"),
                "return",
                3,
                json!([]),
            )?;
            assert_eq!(step["evidence"], "yield_detail", "{file} {step}");
            assert_eq!(step["line"], 3);
        }
        Ok(())
    }

    #[test]
    fn yield_respects_operation_coordinates_and_shifted_calls() -> Result<(), Failure> {
        let source = "class Shop:\n def stream(self):\n  yield Paid(secret)\n  Price.Paid()";
        let facts = json!([{"owner":"stream","kind":"unknown_call","name":"Paid","line":3}]);
        let step = yield_report("a.py", source, "Paid()", "event", 3, facts)?;
        assert_eq!(step["evidence"], "yield_detail", "{step}");
        let facts = json!([{"owner":"stream","kind":"call","name":"Price.Paid","line":4}]);
        let step = yield_report("a.py", source, "Paid()", "call", 3, facts)?;
        assert_eq!(step["status"], "shifted", "{step}");
        let source = "class Shop { IEnumerable<Event> Stream() {\nyield return\nnew Paid(x);\n} }";
        let step = yield_report("a.cs", source, "Paid", "event", 2, json!([]))?;
        assert_eq!(step["evidence"], "none", "{step}");
        Ok(())
    }

    #[test]
    fn yield_rejects_ambiguous_indirect_and_out_of_scope_values() -> Result<(), Failure> {
        let reject = |file, source: &str, op| -> Result<(), Failure> {
            let lines = source.lines().count();
            let step = yield_report(file, source, op, "event", lines, json!([]))?;
            assert_eq!(step["evidence"], "none", "{source} {step}");
            Ok(())
        };
        for body in [
            "yield return new Paid(x); yield return new Paid(y);",
            "yield return ok ? new Paid(x) : other;",
        ] {
            let source = format!("class Shop {{ IEnumerable<Event> F() {{ {body} }} }}");
            reject("a.cs", &source, "Paid")?;
        }
        reject(
            "a.py",
            "class Other:\n def f(self):\n  yield Paid(x)",
            "Paid",
        )?;
        reject(
            "a.py",
            "class Shop:\n def f(self):\n  yield from Paid(x)",
            "Paid",
        )?;
        reject(
            "a.py",
            "class Shop:\n def f(self):\n  yield Paid(x)",
            "Wrap(Paid)",
        )?;
        reject("a.js", "class Shop { *f() { yield Paid; } }", "Paid()")?;
        reject("a.js", "class Shop { f() { yield Paid(); } }", "Paid")?;
        let split = "class Shop { *f() { yield Paid(); }\n *g() { yield Done(); } }";
        reject("a.js", split, "Paid → Done")?;
        reject(
            "a.js",
            "class Shop { *[key('secret')]() { yield Paid(); } }",
            "Paid",
        )?;
        for body in [
            "yield* Paid(secret);",
            "yield other.Paid(secret);",
            "yield new Wrap(Paid(secret));",
            "'yield Paid()'; /* yield Paid() */",
            "const g = [function*() { yield Paid(); }];",
        ] {
            let source = format!("class Shop {{ *f() {{ {body} }} }}");
            reject("a.ts", &source, "Paid")?;
        }
        Ok(())
    }

    #[test]
    fn audit_operations_disappear_for_stale_sources() -> Result<(), Failure> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let path = fixture(root)?;
        let part = root.join("part.json");
        let mut data: Value = serde_json::from_slice(&fs::read(&part)?)?;
        data["edges"][0]["contract"] = json!("Price.Calculate(amount) → Complete()");
        fs::write(&part, data.to_string())?;
        let card = root.join(OUT).join("a.cs.json");
        let mut data: Value = serde_json::from_slice(&fs::read(&card)?)?;
        data["symbols"] = json!([{"name":"Shop::Order","line":1,"end":2,"kind":"method"}]);
        fs::write(&card, data.to_string())?;
        let mut audit = Audit::load(root, &path, None, Some(REV))?;
        audit.refresh(&BTreeSet::new())?;
        let operations = result(root)["steps"][0]["operations"].clone();
        assert_eq!(operations[0]["line"], 2, "{operations}");
        assert_eq!(operations[1]["status"], "missing");
        let page = audit.structured(None, &Page::default(), false, false)?;
        assert!(
            page["rows"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["data"]["operations"] == operations)
        );
        fs::write(root.join("a.cs"), "changed")?;
        audit.refresh(&BTreeSet::from(["a.cs".into()]))?;
        assert!(result(root)["steps"][0]["operations"].is_null());
        Ok(())
    }

    #[test]
    fn audit_long_chain_can_page_without_optional_details() -> Result<(), Failure> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let path = fixture(root)?;
        let part = root.join("part.json");
        let mut data: Value = serde_json::from_slice(&fs::read(&part)?)?;
        data["edges"][0]["contract"] = json!(
            (0..12)
                .map(|i| format!("Op{}{}()", "a".repeat(155), i))
                .collect::<Vec<_>>()
                .join(" → ")
        );
        fs::write(&part, data.to_string())?;
        let mut audit = Audit::load(root, &path, None, Some(REV))?;
        audit.refresh(&BTreeSet::new())?;
        assert_eq!(
            audit.steps[0]
                .operations
                .as_ref()
                .unwrap()
                .as_array()
                .unwrap()
                .len(),
            12
        );
        let page = audit.structured(None, &Page::default(), false, false)?;
        assert_eq!(page["rows"][0]["data"]["operations_omitted"], true);
        assert!(page.to_string().len() <= 6000);
        Ok(())
    }

    #[test]
    fn audit_generation_collects_unannounced_cards() -> Result<(), Failure> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let path = fixture(root)?;
        let db = rusqlite::Connection::open(root.join(crate::DB))?;
        db.execute_batch(
            "CREATE TABLE publishing(pending INTEGER);
            CREATE TABLE architecture_state(id INTEGER PRIMARY KEY,generation TEXT);
            INSERT INTO architecture_state VALUES(1,'first');",
        )?;
        let mut audit = Audit::load(root, &path, None, Some(REV))?;
        audit.refresh(&BTreeSet::new())?;
        assert_eq!(result(root)["generation"], "first");
        let b = root.join(OUT).join("b.cs.json");
        let initial = fs::read(&b)?;
        db.execute("INSERT INTO publishing VALUES(1)", [])?;
        audit.refresh(&BTreeSet::from(["a.cs".into()]))?;
        let mut data: Value = serde_json::from_slice(&initial)?;
        data["facts"] = json!([]);
        fs::write(&b, data.to_string())?;
        db.execute_batch(
            "DELETE FROM publishing; UPDATE architecture_state SET generation='next';",
        )?;
        audit.refresh(&BTreeSet::new())?;
        assert_eq!(result(root)["steps"][1]["status"], "review");
        assert_eq!(result(root)["generation"], "next");
        fs::write(&b, initial)?;
        db.execute_batch("UPDATE architecture_state SET generation='last';")?;
        audit.refresh(&BTreeSet::new())?;
        assert_eq!(result(root)["steps"][1]["status"], "shifted");
        Ok(())
    }

    #[test]
    fn audit_publication_retries_local_steps_without_losing_baseline() -> Result<(), Failure> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let path = fixture(root)?;
        let db = rusqlite::Connection::open(root.join(crate::DB))?;
        db.execute_batch(
            "CREATE TABLE publishing(pending INTEGER);
            CREATE TABLE architecture_state(id INTEGER PRIMARY KEY,generation TEXT);
            INSERT INTO architecture_state VALUES(1,'first');",
        )?;
        let mut audit = Audit::load(root, &path, None, Some(REV))?;
        audit.refresh(&BTreeSet::new())?;
        let initial = result(root);
        db.execute("INSERT INTO publishing VALUES(1)", [])?;
        audit.refresh(&BTreeSet::from(["a.cs".into()]))?;
        let pending = result(root);
        assert_eq!(pending["readiness"], "publishing");
        assert_eq!(pending["steps"][0]["status"], "analysis_unavailable");
        assert_eq!(pending["steps"][1], initial["steps"][1]);
        assert!(pending["steps"][0]["drift"].is_null());
        let reply = audit.structured(None, &Page::default(), true, false)?;
        assert_eq!(reply["incomplete"], true);
        assert_eq!(reply["readiness"], "publishing");
        db.execute_batch(
            "DELETE FROM publishing; UPDATE architecture_state SET generation='next';",
        )?;
        let out = root.join(OUT).join(".audit.json");
        fs::write(&out, "{}")?;
        assert!(audit.refresh(&BTreeSet::new()).is_err());
        fs::write(&out, pending.to_string())?;
        audit.refresh(&BTreeSet::new())?;
        let done = result(root);
        assert_eq!(done["readiness"], "ready");
        assert_eq!(done["steps"], initial["steps"]);
        db.execute("INSERT INTO publishing VALUES(1)", [])?;
        audit.refresh(&BTreeSet::new())?;
        assert_eq!(result(root)["readiness"], "publishing");
        db.execute("DELETE FROM publishing", [])?;
        audit.refresh(&BTreeSet::new())?;
        assert_eq!(result(root)["steps"], initial["steps"]);
        assert_eq!(
            audit.structured(None, &Page::default(), false, false)?["readiness"],
            "ready"
        );
        Ok(())
    }

    #[test]
    fn retired_monitor_cannot_republish_a_previous_source() -> Result<(), Failure> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let path = fixture(root)?;
        let start = |prefix| {
            Monitor::start(
                root,
                Some(&path),
                Some("sample"),
                Some(REV),
                prefix,
                None,
                None,
            )
        };
        let (old, _, _) = start(None)?;
        let card = root.join(OUT).join("a.cs.json");
        fs::write(&card, fs::read(&card)?)?;
        std::thread::sleep(std::time::Duration::from_millis(70));
        drop(old);
        let (_next, _, _) = start(Some("!"))?;
        std::thread::sleep(std::time::Duration::from_millis(600));
        assert_eq!(result(root)["path_prefix"], "!");
        Ok(())
    }

    #[test]
    fn prefixed_maps_keep_locations_and_separate_baselines_after_reload() -> Result<(), Failure> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let path = fixture(root)?;
        let part = root.join("part.json");
        let body = fs::read_to_string(&part)?
            .replace("@foreign.cs:1", "@a.cs:2")
            .replace("!other.cs:1", "!a.cs:2");
        fs::write(&part, &body)?;
        let card = root.join(OUT).join("a.cs.json");
        let mut doc: Value = serde_json::from_slice(&fs::read(&card)?)?;
        doc["edges"][0]["to"]["file"] = json!("price.cs");
        doc["edges"][0]["to"]["line"] = json!(12);
        fs::write(&card, doc.to_string())?;
        let load = |prefix| Audit::load_prefixed(root, &path, Some("sample"), Some(REV), prefix);
        let all = BTreeSet::new();
        load(Some("!"))?.refresh(&all)?;
        let report = result(root);
        assert_eq!(report["steps"].as_array().unwrap().len(), 1);
        assert_eq!(report["steps"][0]["source"], "!a.cs:2");
        assert_eq!(report["steps"][0]["status"], "matched");
        assert_eq!(report["path_prefix"], "!");
        load(None)?.refresh(&all)?;
        assert_eq!(result(root)["steps"].as_array().unwrap().len(), 2);
        load(Some("@"))?.refresh(&all)?;
        assert_eq!(result(root)["steps"][0]["source"], "@a.cs:2");
        doc["edges"][0]["line"] = json!(1);
        fs::write(&card, doc.to_string())?;
        let mut audit = load(Some("!"))?;
        audit.refresh(&all)?;
        assert_eq!(
            result(root)["steps"][0]["suggestion"]["candidate_source"],
            "!a.cs:1"
        );
        fs::write(&part, format!("{body}\n"))?;
        audit.refresh(&all)?;
        let page = audit.structured(None, &Page::default(), false, false)?;
        assert_eq!(page["total"], 1);
        assert_eq!(page["rows"][0]["file"], "a.cs");
        assert_eq!(page["rows"][0]["data"]["source"], "!a.cs:2");
        Ok(())
    }

    #[test]
    fn prefixed_maps_require_an_explicit_source_safe_path_and_matching_revision()
    -> Result<(), Failure> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let path = fixture(root)?;
        let load =
            |source, prefix| Audit::load_prefixed(root, &path, source, Some(REV), Some(prefix));
        for invalid in ["", "AA", "a", "@@", ".", "/", "\\", ":"] {
            assert!(load(Some("sample"), invalid).is_err(), "{invalid}");
        }
        assert!(load(None, "!").is_err());
        assert!(load(Some("unknown"), "!").is_err());
        let part = root.join("part.json");
        let body = fs::read_to_string(&part)?.replace("!other.cs:1", "#a.cs:2");
        fs::write(&part, &body)?;
        let mut audit = Audit::load_prefixed(
            root,
            &path,
            Some("sample"),
            Some(&"2".repeat(40)),
            Some("#"),
        )?;
        audit.refresh(&BTreeSet::new())?;
        assert_eq!(result(root)["revision_state"], "mismatch");
        assert_eq!(result(root)["steps"][0]["status"], "unchecked");
        fs::write(&part, body.replace("#a.cs", "#../a.cs"))?;
        assert!(load(Some("sample"), "#").is_err());
        Ok(())
    }

    #[test]
    fn suggestions_compare_pinned_proofs_and_only_propose_exact_locations() -> Result<(), Failure> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let manifest = fixture(root)?;
        let part = root.join("part.json");
        let original = fs::read_to_string(&part)?.replace("a.cs:1-2", "a.cs:2");
        fs::write(&part, &original)?;
        let load = || Audit::load(root, &manifest, None, Some(REV));
        let changed = BTreeSet::from(["a.cs".into()]);
        let card = root.join(OUT).join("a.cs.json");
        let mut doc: Value = serde_json::from_slice(&fs::read(&card)?)?;
        doc["edges"][0]["to"]["file"] = json!("price.cs");
        doc["edges"][0]["to"]["line"] = json!(12);
        fs::write(&card, doc.to_string())?;
        load()?.refresh(&changed)?;
        let initial = result(root);
        assert!(initial["steps"][0]["suggestion"].is_null());
        assert_eq!(initial["steps"][1]["suggestion"]["action"], "manual_review");
        assert!(initial["steps"][1]["suggestion"]["candidate_source"].is_null());
        doc["edges"][0]["line"] = json!(1);
        fs::write(&card, doc.to_string())?;
        let mut audit = load()?;
        audit.refresh(&changed)?;
        let moved = result(root);
        let tip = &moved["steps"][0]["suggestion"];
        assert_eq!(tip["action"], "review_location");
        assert_eq!(tip["candidate_source"], "a.cs:1");
        assert_eq!(tip["before"]["line"], 2);
        assert_eq!(tip["before"]["proof"], initial["steps"][0]["proof"]);
        assert_eq!(tip["after"]["line"], 1);
        assert_eq!(tip["after"]["proof"], tip["before"]["proof"]);
        let page = Page {
            page_size: Some(1),
            budget_tokens: Some(600),
            ..Page::default()
        };
        let first = audit.structured(None, &page, false, true)?;
        assert_eq!(first["total"], 2);
        assert!(first.to_string().len() <= 1800);
        let next = Page {
            cursor: Some(first["next_cursor"].as_str().unwrap().into()),
            ..page
        };
        let second = audit.structured(None, &next, false, true)?;
        assert_ne!(first["rows"][0]["id"], second["rows"][0]["id"]);
        assert!(audit.structured(None, &next, false, false).is_err());
        let both = audit.structured(None, &Page::default(), true, true)?;
        assert_eq!(both["total"], 1);
        assert_eq!(&both["rows"][0]["data"]["suggestion"], tip);
        doc["edges"][0]["to"]["line"] = json!(13);
        fs::write(&card, doc.to_string())?;
        audit.refresh(&changed)?;
        assert_eq!(
            result(root)["steps"][0]["suggestion"]["action"],
            "manual_review"
        );
        doc["edges"][0]["to"]["line"] = json!(12);
        doc["edges"][0]["from"]["name"] = json!("Shop::Other");
        fs::write(&card, doc.to_string())?;
        audit.refresh(&changed)?;
        let changed_owner = result(root);
        let tip = &changed_owner["steps"][0]["suggestion"];
        assert_eq!(tip["action"], "manual_review");
        assert!(tip["candidate_source"].is_null());
        assert_ne!(tip["after"]["proof"], tip["before"]["proof"]);
        assert!(audit.structured(None, &next, false, true).is_err());
        doc["edges"][0]["from"]["name"] = json!("Shop::Order");
        doc["edges"] = json!([doc["edges"][0], doc["edges"][0]]);
        fs::write(&card, doc.to_string())?;
        audit.refresh(&changed)?;
        assert_eq!(
            result(root)["steps"][0]["suggestion"]["action"],
            "manual_review"
        );
        assert_eq!(fs::read_to_string(&part)?, original);
        Ok(())
    }

    #[test]
    fn suggestions_require_a_unique_original_destination_even_for_a_semantic_call()
    -> Result<(), Failure> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let manifest = fixture(root)?;
        let load = || Audit::load(root, &manifest, None, Some(REV));
        let card = root.join(OUT).join("a.cs.json");
        let mut doc: Value = serde_json::from_slice(&fs::read(&card)?)?;
        doc["edges"] = json!([]);
        doc["symbols"] = json!([{"name":"Ns::Shop::Buy","line":1,"end":2}]);
        let fact = json!({"owner":"Buy","kind":"call","name":"Price.Calculate","line":2,
            "target_file":"src/price.cs","target_line":12});
        doc["facts"] = json!([fact, fact]);
        fs::write(&card, doc.to_string())?;
        load()?.refresh(&BTreeSet::new())?;
        assert_eq!(result(root)["steps"][0]["evidence"], "participants");
        doc["facts"] = json!([fact]);
        doc["facts"][0]["line"] = json!(1);
        fs::write(&card, doc.to_string())?;
        load()?.refresh(&BTreeSet::new())?;
        assert_eq!(
            result(root)["steps"][0]["suggestion"]["action"],
            "manual_review"
        );
        Ok(())
    }

    #[test]
    fn suggestions_upgrade_legacy_labels_only_after_a_matching_fingerprint() -> Result<(), Failure>
    {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let manifest = fixture(root)?;
        let load = || Audit::load(root, &manifest, None, Some(REV));
        let card = root.join(OUT).join("a.cs.json");
        let mut doc: Value = serde_json::from_slice(&fs::read(&card)?)?;
        doc["edges"][0]["arguments"] = json!("amount, \"private-value\"");
        fs::write(&card, doc.to_string())?;
        load()?.refresh(&BTreeSet::new())?;
        let original = result(root);
        let file = fs::read_dir(root.join(OUT))?
            .flatten()
            .map(|f| f.path())
            .find(|f| f.extension().is_some_and(|ext| ext == "baseline"))
            .unwrap();
        let bytes = fs::read_to_string(&file)?;
        assert!(!bytes.contains("private-value"));
        let mut legacy: BTreeMap<String, Value> = serde_json::from_str(&bytes)?;
        for item in legacy.values_mut().filter_map(Value::as_object_mut) {
            item.remove("proof");
            item.remove("binding_hashes");
            item.remove("unique_destination");
        }
        fs::write(&file, serde_json::to_vec(&legacy)?)?;
        doc["edges"][0]["arguments"] = json!("amount");
        fs::write(&card, doc.to_string())?;
        load()?.refresh(&BTreeSet::new())?;
        let changed = result(root);
        assert_eq!(changed["steps"][0]["drift"], "changed");
        assert!(changed["steps"][0]["suggestion"]["before"]["proof"].is_null());
        doc["edges"][0]["arguments"] = json!("amount, \"private-value\"");
        fs::write(&card, doc.to_string())?;
        load()?.refresh(&BTreeSet::new())?;
        assert_eq!(result(root), original);
        Ok(())
    }

    #[test]
    fn drift_survives_reopen_and_clears_after_restore_or_contract_change() -> Result<(), Failure> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let manifest = fixture(root)?;
        let load = || Audit::load(root, &manifest, None, Some(REV));
        let mut audit = load()?;
        let changed = BTreeSet::from(["a.cs".into()]);
        let card = root.join(OUT).join("a.cs.json");
        let original = fs::read(&card)?;
        let mut doc: Value = serde_json::from_slice(&original)?;
        audit.refresh(&changed)?;
        assert_eq!(result(root)["drift_counts"], json!({}));
        doc["edges"][0]["line"] = json!(1);
        fs::write(&card, doc.to_string())?;
        audit.refresh(&changed)?;
        assert_eq!(result(root)["steps"][0]["drift"], "moved");
        doc["edges"] = json!([]);
        fs::write(&card, doc.to_string())?;
        audit.refresh(&changed)?;
        let mut restarted = load()?;
        restarted.refresh(&BTreeSet::new())?;
        let lost = result(root);
        assert_eq!(lost["drift_counts"], json!({"lost":1}));
        assert_eq!(lost["steps"][0]["status"], "review");
        assert_eq!(lost["steps"][0]["baseline"]["line"], 2);
        assert_eq!(lost["steps"][0]["suggestion"]["action"], "manual_review");
        assert_eq!(lost["steps"][0]["suggestion"]["reason"], "lost");
        assert!(lost["steps"][0]["suggestion"]["after"]["proof"].is_null());
        assert!(restarted.report(None).contains("lost"));
        let page = restarted.structured(None, &Page::default(), true, false)?;
        assert_eq!(page["total"], 1);
        assert_eq!(page["rows"][0]["data"]["drift"], "lost");
        fs::write(&card, &original)?;
        restarted.refresh(&changed)?;
        assert_eq!(result(root)["drift_counts"], json!({}));
        assert!(result(root)["steps"][0]["suggestion"].is_null());
        fs::write(&card, doc.to_string())?;
        let part = root.join("part.json");
        fs::write(
            &part,
            fs::read_to_string(&part)?.replace("Calculate", "Other"),
        )?;
        load()?.refresh(&changed)?;
        assert_eq!(result(root)["drift_counts"], json!({}));
        assert!(result(root)["steps"][0]["baseline"].is_null());
        Ok(())
    }

    #[test]
    fn drift_flags_a_changed_binding_even_when_both_participants_match() -> Result<(), Failure> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let manifest = fixture(root)?;
        let path = root.join(OUT).join("a.cs.json");
        let mut doc: Value = serde_json::from_slice(&fs::read(&path)?)?;
        doc["edges"] = json!([]);
        doc["symbols"] = json!([{"name":"Ns::Shop::Buy","line":1,"end":2}]);
        doc["facts"] = json!([{"owner":"Buy","kind":"call","name":"Price.Calculate","line":2,
            "target_file":"price.cs","target_line":12,
            "bindings":[{"input":"x","parameter":"a"},{"input":"y","parameter":"b"},
                {"input":"z","parameter":"c"},{"input":"amount","parameter":"price"}]}]);
        fs::write(&path, doc.to_string())?;
        let mut audit = Audit::load(root, &manifest, None, Some(REV))?;
        let changed = BTreeSet::from(["a.cs".into()]);
        audit.refresh(&changed)?;
        doc["facts"][0]["bindings"][3]["input"] = json!("discount");
        fs::write(&path, doc.to_string())?;
        audit.refresh(&changed)?;
        let report = result(root);
        assert_eq!(report["steps"][0]["drift"], "changed");
        assert_eq!(report["steps"][0]["suggestion"]["action"], "manual_review");
        assert_eq!(report["steps"][0]["suggestion"]["reason"], "changed");
        assert_eq!(
            report["steps"][0]["suggestion"]["changed_bindings"],
            json!(["price"])
        );
        assert_eq!(report["steps"][0]["evidence"], "participants");
        doc["facts"][0]["bindings"]
            .as_array_mut()
            .unwrap()
            .remove(3);
        fs::write(&path, doc.to_string())?;
        audit.refresh(&changed)?;
        assert_eq!(
            result(root)["steps"][0]["suggestion"]["changed_bindings"],
            json!(["price"])
        );
        doc["facts"][0]["owner"] = json!("Another");
        fs::write(&path, doc.to_string())?;
        audit.refresh(&changed)?;
        assert_eq!(result(root)["steps"][0]["drift"], "weakened");
        assert_eq!(result(root)["steps"][0]["suggestion"]["reason"], "weakened");
        let mut foreign = Audit::load(root, &manifest, None, Some(&"2".repeat(40)))?;
        foreign.refresh(&changed)?;
        assert_eq!(result(root)["drift_counts"], json!({}));
        assert!(result(root)["steps"][0]["baseline"].is_null());
        let page = foreign.structured(None, &Page::default(), false, true)?;
        assert_eq!(page["total"], 0);
        assert_eq!(page["incomplete"], true);
        Ok(())
    }

    #[test]
    fn drift_restoring_an_initially_shifted_step_must_not_raise_an_alert() -> Result<(), Failure> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let path = fixture(root)?;
        let card = root.join(OUT).join("b.cs.json");
        let original = fs::read(&card)?;
        let mut data: Value = serde_json::from_slice(&original)?;
        let mut audit = Audit::load(root, &path, None, Some(REV))?;
        audit.refresh(&BTreeSet::new())?;
        let first = result(root);
        assert_eq!(first["steps"][1]["status"], "shifted");
        data["facts"][0]["line"] = json!(1);
        fs::write(&card, data.to_string())?;
        audit.refresh(&BTreeSet::from(["b.cs".into()]))?;
        assert_eq!(result(root)["steps"][1]["status"], "review");
        assert_eq!(result(root)["steps"][1]["evidence"], "target");
        fs::write(&card, original)?;
        Audit::load(root, &path, None, Some(REV))?.refresh(&BTreeSet::new())?;
        assert_eq!(result(root)["drift_counts"], json!({}));
        assert_eq!(result(root), first);
        Ok(())
    }

    #[test]
    fn drift_unverified_request_does_not_forget_a_previous_match() -> Result<(), Failure> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let map = fixture(root)?;
        let run = |rev| Audit::load(root, &map, None, rev)?.refresh(&BTreeSet::new());
        run(Some(REV))?;
        fs::remove_file(root.join("a.cs"))?;
        run(None)?;
        assert_eq!(result(root)["revision_state"], "unknown");
        run(Some(REV))?;
        assert_eq!(result(root)["steps"][0]["drift"], "missing_source");
        Ok(())
    }

    #[test]
    fn drift_missing_semantics_is_inconclusive() -> Result<(), Failure> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let manifest = fixture(root)?;
        let path = root.join(OUT).join("a.cs.json");
        let mut doc: Value = serde_json::from_slice(&fs::read(&path)?)?;
        doc["analyzer"] = json!("Roslyn");
        doc["edges"] = json!([]);
        doc["facts"] = json!([{"owner":"Buy","kind":"call","name":"Price.Calculate","line":2}]);
        fs::write(&path, doc.to_string())?;
        let mut audit = Audit::load(root, &manifest, None, Some(REV))?;
        let changed = BTreeSet::from(["a.cs".into()]);
        audit.refresh(&changed)?;
        doc["analyzer"] = json!("Tree-sitter");
        doc["facts"] = json!([]);
        fs::write(&path, doc.to_string())?;
        audit.refresh(&changed)?;
        let data = audit.structured(None, &Page::default(), true, false)?;
        assert_eq!(data["total"], 0);
        assert_eq!(data["incomplete"], true);
        let tips = audit.structured(None, &Page::default(), false, true)?;
        assert_eq!(
            tips["rows"][0]["data"]["suggestion"]["reason"],
            "analysis_unavailable"
        );
        doc["analyzer"] = json!("Roslyn");
        fs::write(&path, doc.to_string())?;
        audit.refresh(&changed)?;
        assert_eq!(result(root)["steps"][0]["drift"], "lost");
        Ok(())
    }

    #[test]
    fn drift_ignores_stale_cards_and_foreign_manifests() -> Result<(), Failure> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let path = fixture(root)?;
        let mut audit = Audit::load(root, &path, None, Some(REV))?;
        audit.refresh(&BTreeSet::new())?;
        let changed = BTreeSet::from(["a.cs".into()]);
        fs::write(root.join("a.cs"), "stale")?;
        audit.refresh(&changed)?;
        assert!(result(root)["steps"][0]["drift"].is_null());
        let stale = result(root);
        let tip = &stale["steps"][0]["suggestion"];
        assert_eq!(tip["action"], "manual_review");
        assert_eq!(tip["reason"], "stale_card");
        assert!(tip["candidate_source"].is_null() && tip["after"]["proof"].is_null());
        fs::remove_file(root.join("a.cs"))?;
        audit.refresh(&changed)?;
        assert_eq!(result(root)["steps"][0]["drift"], "missing_source");
        let other = root.join("other.json");
        fs::copy(&path, &other)?;
        Audit::load(root, &other, None, Some(REV))?.refresh(&changed)?;
        assert!(result(root)["steps"][0]["baseline"].is_null());
        Ok(())
    }

    #[test]
    fn composite_calls_use_the_receiver_only_at_the_verified_site() -> Result<(), Failure> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let manifest = fixture(root)?;
        let part = root.join("part.json");
        fs::write(
            &part,
            fs::read_to_string(&part)?.replace(
                "Price.Calculate(amount)",
                "sender?.put(amount) → bus.emit(amount)",
            ),
        )?;
        let path = root.join(OUT).join("a.cs.json");
        let mut doc: Value = serde_json::from_slice(&fs::read(&path)?)?;
        doc["analyzer"] = json!("TypeScript");
        doc["symbols"] = json!([{"name":"Ns::Shop::order","kind":"method","line":1,"end":2}]);
        doc["edges"] = json!([]);
        doc["facts"] = json!([
            {"owner":"order","kind":"call","name":"Sink.put","line":1},
            {"owner":"order","kind":"call","name":"Notifier.emit","line":2}
        ]);
        let mut run = |first: &str, second: &str| -> Result<Value, Failure> {
            let source = format!("{first}\n{second}");
            doc["sha256"] = json!(digest(source.as_bytes()));
            fs::write(root.join("a.cs"), source)?;
            fs::write(&path, doc.to_string())?;
            Audit::load(root, &manifest, None, Some(REV))?.refresh(&BTreeSet::new())?;
            Ok(result(root)["steps"][0].take())
        };
        let first = "await sender?.put(amount);";
        let second = "bus.emit(amount);";
        let before = run(first, second)?;
        assert_eq!(before["status"], "review");
        assert_eq!(before["evidence"], "ordered_operations");
        let proof = before["proof"].as_str().unwrap();
        assert!(proof.contains("Sink.put") && proof.contains("Notifier.emit"));
        for ambiguous in [
            "other.put(amount);",
            "other_sender.put(amount);",
            "queue.sender.put(amount);",
            "queue. sender.put(amount);",
            "$sender.put(amount);",
            "sender.put(x); other.put(y);",
            "other.put(x); // sender.put(x)",
            "log(\"sender.put(x)\");",
        ] {
            let after = run(ambiguous, second)?;
            assert_ne!(after["evidence"], "ordered_operations", "{ambiguous}");
            assert_ne!(after["proof"], before["proof"]);
        }
        assert_eq!(run(first, second)?, before);
        for f in doc["facts"].as_array_mut().unwrap() {
            f["owner"] = json!("<anonymous>");
            f["closure"] = json!([1, 1]);
        }
        fs::write(&path, doc.to_string())?;
        Audit::load(root, &manifest, None, Some(REV))?.refresh(&BTreeSet::new())?;
        assert_eq!(result(root)["steps"][0]["evidence"], "ordered_operations");
        doc["facts"][1]["closure"] = json!([1, 42]);
        fs::write(&path, doc.to_string())?;
        Audit::load(root, &manifest, None, Some(REV))?.refresh(&BTreeSet::new())?;
        assert_ne!(result(root)["steps"][0]["evidence"], "ordered_operations");
        Ok(())
    }

    #[test]
    fn declaration_only_names_a_unique_local_symbol_and_cannot_replace_a_call()
    -> Result<(), Failure> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let manifest = fixture(root)?;
        let part = root.join("part.json");
        let mut map: Value = serde_json::from_slice(&fs::read(&part)?)?;
        let edge = |step, contract| json!({"step":step,"kind":"write","from":"A","to":"B","source":"a.cs:1-2","contract":contract});
        map["edges"] = json!([
            edge(1, "Shop::order(amount) -> Receipt"),
            edge(2, "order(amount) → Receipt"),
            edge(3, "Other.order(amount) → Receipt"),
            edge(4, "Wrap(order(amount)) → Receipt"),
            edge(5, "Skip() | order(amount) → Receipt"),
            edge(6, "order(amount) → Repo.dump(amount)")
        ]);
        fs::write(&part, map.to_string())?;
        let path = root.join(OUT).join("a.cs.json");
        let mut doc: Value = serde_json::from_slice(&fs::read(&path)?)?;
        let symbol = json!({"name":"Ns::Shop::order","kind":"method","line":1,"end":2});
        doc["symbols"] = json!([symbol]);
        doc["edges"] = json!([]);
        doc["facts"] = json!([{"owner":"order","kind":"call","name":"Repo.dump","line":2}]);
        let run = |doc: &Value| -> Result<Value, Failure> {
            fs::write(&path, doc.to_string())?;
            Audit::load(root, &manifest, None, Some(REV))?.refresh(&BTreeSet::new())?;
            Ok(result(root))
        };
        let before = run(&doc)?;
        assert_eq!(before["counts"], json!({"review":6}));
        assert_eq!(
            before["evidence_counts"],
            json!({"declaration_detail":2,"operation_detail":1,"none":3})
        );
        assert_eq!(before["steps"][0]["line"], 1);
        assert_eq!(before["steps"][5]["evidence"], "operation_detail");
        doc["facts"] = json!([]);
        assert_eq!(run(&doc)?["steps"][5]["drift"], "weakened");
        doc["symbols"] =
            json!([symbol,{"name":"Ns::Shop::order","kind":"method","line":2,"end":2}]);
        assert_eq!(run(&doc)?["evidence_counts"], json!({"none":6}));
        Ok(())
    }

    #[test]
    fn composite_evidence_includes_callback_and_same_method_call() -> Result<(), Failure> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let path = fixture(root)?;
        let part = root.join("part.json");
        fs::write(
            &part,
            fs::read_to_string(&part)?
                .replace("Price.Calculate(amount)", "PersistHistory → PersistInbox"),
        )?;
        let card = root.join(OUT).join("a.cs.json");
        let mut doc: Value = serde_json::from_slice(&fs::read(&card)?)?;
        doc["symbols"] = json!([{"name":"Ns::Shop::Buy","line":1,"end":2}]);
        doc["facts"] = json!([
            {"owner":"Buy","kind":"unknown_call","name":"persistHistory","line":1},
            {"owner":"Buy","kind":"call","name":"Shop.PersistInbox","line":2}
        ]);
        fs::write(&card, doc.to_string())?;
        let mut audit = Audit::load(root, &path, None, Some(REV))?;
        audit.refresh(&BTreeSet::new())?;
        let report = result(root);
        assert_eq!(report["steps"][0]["status"], "review");
        assert_eq!(report["steps"][0]["evidence"], "ordered_operations");
        assert_eq!(report["steps"][1]["status"], "review");
        assert_eq!(report["steps"][1]["evidence"], "none");
        let page = audit.structured(None, &Page::default(), false, true)?;
        assert_eq!(page["total"], 0);
        doc["facts"][0]["sinks"] = json!([{"input":"recipient","parameter":"#1"}]);
        fs::write(&card, doc.to_string())?;
        Audit::load(root, &path, None, Some(REV))?.refresh(&BTreeSet::new())?;
        assert_eq!(result(root)["steps"][0]["drift"], "changed");
        Ok(())
    }

    #[test]
    fn legacy_cards_never_supply_current_evidence() -> Result<(), Failure> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let manifest = fixture(root)?;
        let path = root.join(OUT).join("a.cs.json");
        let mut data: Value = serde_json::from_slice(&fs::read(&path)?)?;
        data["schema"] = 5.into();
        fs::write(path, data.to_string())?;
        let mut audit = Audit::load(root, &manifest, None, Some(REV))?;
        audit.refresh(&BTreeSet::new())?;
        let page = audit.structured(None, &Page::default(), false, false)?;
        assert_eq!(page["rows"][0]["data"]["status"], "stale_card");
        assert_eq!(page["incomplete"], true);
        Ok(())
    }

    #[test]
    fn only_affected_steps_are_checked_and_external_map_edits_are_detected() -> Result<(), Failure>
    {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let path = fixture(root)?;
        let original = fs::read(&path)?;
        let mut audit = Audit::load(root, &path, None, Some(REV))?;
        audit.refresh(&BTreeSet::new())?;
        let first = result(root);
        assert_eq!(first["steps"].as_array().unwrap().len(), 2);
        assert_eq!(first["steps"][0]["status"], "matched");
        assert_eq!(first["steps"][0]["evidence"], "participants");
        assert_eq!(first["steps"][1]["status"], "shifted");
        assert_eq!(first["steps"][1]["evidence"], "none");
        assert_eq!(first["steps"][1]["line"], 2);
        assert!(audit.report(Some("payment")).contains("shifted"));
        fs::write(root.join("a.cs"), "stale")?;
        fs::remove_file(root.join("b.cs"))?;
        audit.refresh(&BTreeSet::from(["a.cs".into()]))?;
        assert_eq!(result(root)["steps"][0]["status"], "stale_card");
        assert_eq!(result(root)["steps"][0]["evidence"], "none");
        assert_eq!(result(root)["steps"][1], first["steps"][1]);
        let part = root.join("part.json");
        fs::write(
            &part,
            fs::read_to_string(&part)?.replace("Calculate", "Recalculate"),
        )?;
        audit.refresh(&BTreeSet::new())?;
        assert_eq!(result(root)["steps"][1]["status"], "missing_source");
        assert_eq!(fs::read(&path)?, original);
        Ok(())
    }

    #[test]
    fn audit_distinguishes_caller_and_local_outcomes_from_target_matches() -> Result<(), Failure> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let path = fixture(root)?;
        let part = root.join("part.json");
        let mut map: Value = serde_json::from_slice(&fs::read(&part)?)?;
        let edge = |step, kind, contract| {
            json!({"step":step,"kind":kind,"from":"A","to":"B",
            "source":"a.cs:1-2","contract":contract})
        };
        map["edges"] = json!([
            edge(1, "call", "Price.Calculate(amount)"),
            edge(2, "error", "RateLimitExceeded"),
            edge(3, "return", "Order(amount) → Outcome.Paid"),
            edge(4, "return", "Order(amount) → Other.Paid"),
            edge(5, "error", "RateLimitExceededLater"),
            edge(6, "call", "Price.Skip()")
        ]);
        fs::write(&part, map.to_string())?;
        let card = root.join(OUT).join("a.cs.json");
        let mut data: Value = serde_json::from_slice(&fs::read(&card)?)?;
        data["analyzer"] = json!("Roslyn");
        data["symbols"] = json!([{"name":"Ns::Shop::Buy","kind":"method","line":1,"end":2}]);
        data["edges"][0]["from"]["name"] = json!("Ns::OtherShop::Buy");
        data["facts"] = json!([
            {"owner":"Buy","kind":"error","name":"catch","detail":"RateLimitExceeded","line":1},
            {"owner":"Buy","kind":"return","name":"Outcome.Paid","detail":"Outcome.Paid","line":2},
            {"owner":"Buy","kind":"call","name":"Price.Skip","target_file":"tests/rate.cs","line":2}
        ]);
        fs::write(&card, data.to_string())?;
        let mut audit = Audit::load(root, &path, None, Some(REV))?;
        audit.refresh(&BTreeSet::new())?;
        let first = result(root);
        assert_eq!(first["counts"], json!({"review":6}));
        assert_eq!(
            first["evidence_counts"],
            json!({"target":1,"error_detail":1,"return_detail":1,"none":3})
        );
        assert_eq!(first["steps"][0]["evidence"], "target");
        assert!(
            first["steps"][1]["proof"]
                .as_str()
                .unwrap()
                .contains("RateLimitExceeded")
        );
        assert_eq!(first["steps"][2]["line"], 2);
        assert!(audit.report(Some("payment")).contains("return_detail"));
        assert!(audit.report(None).contains("error_detail"));
        data["symbols"]
            .as_array_mut()
            .unwrap()
            .push(json!({"name":"Other::Shop::Buy","line":1,"end":2}));
        fs::write(&card, data.to_string())?;
        audit.refresh(&BTreeSet::from(["a.cs".into()]))?;
        assert_eq!(
            result(root)["evidence_counts"],
            json!({"target":1,"none":5})
        );
        Ok(())
    }

    #[test]
    fn participants_require_an_unambiguous_operation_in_scope() -> Result<(), Failure> {
        let nested = "Price.Calculate(quote(amount), currency) → Save(total)";
        let ops: Vec<_> = chain::stages(nested, true)
            .unwrap()
            .into_iter()
            .filter_map(chain::operation)
            .collect();
        assert_eq!(ops, ["Price.Calculate", "Save"]);
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let path = fixture(root)?;
        let card = root.join(OUT).join("a.cs.json");
        let mut data: Value = serde_json::from_slice(&fs::read(&card)?)?;
        data["analyzer"] = json!("Roslyn");
        let destination = "class Price { int Calculate(int amount) => amount; }";
        fs::create_dir_all(root.join("src"))?;
        fs::create_dir_all(root.join(OUT).join("src"))?;
        fs::write(root.join("src/price.cs"), destination)?;
        fs::write(root.join(OUT).join("src/price.cs.json"),json!({
            "schema":crate::flows::SCHEMA,"analyzer":"Roslyn","path":"src/price.cs",
            "sha256":digest(destination.as_bytes()),"lines":1,
            "symbols":[{"kind":"method","name":"Price::Calculate","symbol_id":"calculate","line":1,"end":1}]
        }).to_string())?;
        data["symbols"] = json!([{"name":"Ns::Shop::Buy","kind":"method","line":2,"end":2}]);
        data["edges"] = json!([]);
        let calc = json!({"owner":"Buy","kind":"call","name":"Price.Calculate","line":2,
            "target_file":"src/price.cs","target_line":1,"result":"total",
            "symbol_id":"calculate","span":span(&fs::read_to_string(root.join("a.cs"))?,"Price.Calculate(amount)"),
            "bindings":[{"input":"amount","parameter":"net"}]});
        data["facts"] = json!([calc]);
        let mut audit = Audit::load(root, &path, None, Some(REV))?;
        let mut check = |data: &Value| -> Result<Value, Failure> {
            fs::write(&card, data.to_string())?;
            audit.refresh(&BTreeSet::from(["a.cs".into()]))?;
            let step = result(root)["steps"][0].take();
            assert_eq!(
                step["status"],
                if step["evidence"] == "participants" {
                    "matched"
                } else {
                    "review"
                }
            );
            Ok(step)
        };
        let first = check(&data)?;
        assert_eq!(first["evidence"], "participants");
        data["facts"][0]["symbol_id"] = json!("other");
        let stale = check(&data)?;
        assert_eq!(stale["assessment"]["target"], "stale_or_missing");
        assert_eq!(stale["coverage"], "partial");
        data["facts"][0] = calc.clone();
        assert!(first["proof"].as_str().unwrap().contains("amount → net"));
        assert!(first["proof"].as_str().unwrap().contains("total"));
        data["facts"][0]["name"] = json!("Price.amount");
        assert_eq!(check(&data)?["evidence"], "none");
        data["facts"] = json!([calc]);
        data["facts"][0]["line"] = json!(1);
        assert_eq!(check(&data)?["evidence"], "target");
        data["facts"] = json!([calc, calc]);
        data["facts"][1]["target_line"] = json!(13);
        assert_eq!(check(&data)?["evidence"], "target");
        data["facts"] = json!([]);
        data["edges"] = json!([{"from":{"file":"a.cs","name":"Ns::Shop::Buy","line":2},
            "to":{"name":"Price::Calculate"},"line":1,"kind":"calls","provenance":"indexed"}]);
        assert_eq!(check(&data)?["evidence"], "target");
        Ok(())
    }

    #[test]
    fn coverage_distinguishes_participants_effects_and_local_anchors() -> Result<(), Failure> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let manifest = fixture(root)?;
        let part = root.join("part.json");
        let mut map: Value = serde_json::from_slice(&fs::read(&part)?)?;
        map["nodes"] = json!({"A":{"type":"Shop · Web"},"B":{"type":"Price · Offer"},
            "C":{"type":"List<Price>"},"D":{"type":"Offer"}});
        let edge = |step, kind, to, contract, source| {
            json!({"step":step,"kind":kind,
            "from":"A","to":to,"source":source,"contract":contract})
        };
        map["edges"] = json!([
            edge(1, "call", "B", "Price.Calculate(amount)", "a.cs:2"),
            edge(2, "call", "C", "Price.Calculate(amount)", "a.cs:2"),
            edge(3, "write", "B", "Update → Calculate(amount)", "a.cs:2"),
            edge(4, "call", "B", "Quote(amount)", "a.cs:1"),
            edge(5, "call", "D", "Offer.Calculate(amount)", "a.cs:2"),
            edge(6, "call", "B", "Wrap(Calculate)", "a.cs:2"),
            edge(7, "call", "B", "Quote(amount)", "a.cs:2"),
            edge(8, "event", "B", "Wrap(Calculate(amount))", "a.cs:2"),
            edge(9, "call", "B", "Shop.Calculate(amount)", "a.cs:2")
        ]);
        fs::write(&part, map.to_string())?;
        let card = root.join(OUT).join("a.cs.json");
        let mut data: Value = serde_json::from_slice(&fs::read(&card)?)?;
        data["edges"] = json!([]);
        data["symbols"] = json!([{"name":"Ns::Shop::Quote","kind":"method","line":1,"end":2}]);
        data["facts"] = json!([
            {"owner":"Quote","kind":"call","name":"Price.Calculate","line":2,"target_file":"pricing.cs","target_line":12},
            {"owner":"Quote","kind":"call","name":"Price.Quote","line":2,"target_file":"pricing.cs","target_line":15}
        ]);
        fs::write(&card, data.to_string())?;
        Audit::load(root, &manifest, None, Some(REV))?.refresh(&BTreeSet::new())?;
        let report = result(root);
        let steps = report["steps"].as_array().unwrap();
        assert_eq!(steps[0]["evidence"], "participants");
        assert_ne!(steps[1]["status"], "matched");
        assert_eq!(steps[2]["evidence"], "effect_call");
        assert_eq!(steps[2]["coverage"], "partial");
        assert_eq!(steps[3]["evidence"], "declaration_detail");
        assert_eq!(steps[3]["status"], "review");
        for i in [4, 5, 7, 8] {
            assert_eq!(steps[i]["coverage"], "none", "{}", steps[i]);
        }
        assert_eq!(steps[6]["status"], "matched");
        assert!(
            steps
                .iter()
                .all(|s| !s["reason"].as_str().unwrap().is_empty())
        );
        Ok(())
    }

    #[test]
    fn matching_records_requires_the_right_receiver_and_scope() -> Result<(), Failure> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let manifest = fixture(root)?;
        let edge = |step, kind, contract| json!({"step":step,"from":"A","to":"B","source":"a.cs:1-2","kind":kind,"contract":contract});
        fs::write(root.join("part.json"),json!({"flow":"payment",
            "nodes":{"A":{"type":"Shop"},"B":{"type":"Price"}},
            "edges":[edge(1,"write","price.Items.Add(item)"),edge(2,"write","Price.Save(item)"),
                edge(3,"return","Total() → amount"),edge(4,"call","Submitted · Paid"),
                edge(5,"write","cart.Items.Add(item)"),edge(6,"return","OrderState.Free · OrderState.Busy"),
                edge(7,"write","price.Items.Add<string>(item)")]
        }).to_string())?;
        let path = root.join(OUT).join("a.cs.json");
        let mut data: Value = serde_json::from_slice(&fs::read(&path)?)?;
        let body = "price.Items.Add(item);\nreturn amount;";
        fs::write(root.join("a.cs"), body)?;
        data["sha256"] = json!(digest(body.as_bytes()));
        data["edges"] = json!([]);
        data["symbols"] = json!([{"name":"Ns::Shop::Buy","kind":"method","line":1,"end":2},
            {"name":"Ns::Price::Receive","kind":"method","line":2,"end":2}]);
        data["facts"] = json!([
            {"owner":"Buy","kind":"write","line":1,"name":"price.Items.Add"},
            {"owner":"Buy","kind":"read","line":1,"name":"Price.Items","target_file":"p.cs","target_line":3},
            {"owner":"Buy","kind":"call","line":1,"name":"List.Add"},
            {"owner":"Buy","kind":"write","line":2,"name":"Price.Save","target_file":"p.cs","target_line":5},
            {"owner":"Receive","kind":"call","line":2,"name":"Shop.Total","target_file":"s.cs","target_line":3,"result":"amount"},
            {"owner":"Buy","kind":"event","line":1,"name":"Price.Submitted","target_file":"p.cs","target_line":8},
            {"owner":"Buy","kind":"event","line":2,"name":"Price.Paid","target_file":"p.cs","target_line":9},
            {"owner":"Buy","kind":"read","line":1,"name":"OrderState.Free","target_file":"p.cs","target_line":11},
            {"owner":"Buy","kind":"read","line":2,"name":"OrderState.Busy","target_file":"p.cs","target_line":12}
        ]);
        let check = |d: &Value| -> Result<Value, Failure> {
            fs::write(&path, d.to_string())?;
            Audit::load(root, &manifest, None, Some(REV))?.refresh(&BTreeSet::new())?;
            Ok(result(root)["steps"].take())
        };
        let a = check(&data)?;
        assert_eq!(a[0]["evidence"], "modeled_write");
        assert_eq!(a[0]["coverage"], "partial");
        assert_ne!(a[1]["status"], "matched");
        assert_eq!(a[2]["evidence"], "result_site");
        assert_eq!(a[3]["evidence"], "event_detail");
        assert_ne!(a[4]["status"], "matched");
        assert_eq!(a[5]["evidence"], "member_detail");
        assert_ne!(a[6]["status"], "matched");
        data["facts"][1]["name"] = json!("Cart.Items");
        data["facts"][4]["result"] = json!("");
        data["facts"][6]["owner"] = json!("Receive");
        data["facts"][8]["name"] = json!("Other.Busy");
        let b = check(&data)?;
        assert_ne!(b[0]["status"], "matched");
        for i in [2, 3, 5] {
            assert_eq!(b[i]["coverage"], "none", "{}", b[i]);
        }
        Ok(())
    }

    #[test]
    fn indexed_functions_match_explicit_file_participants_only() -> Result<(), Failure> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let manifest = fixture(root)?;
        for (src, dst) in [
            ("web.ts", "price.ts"),
            ("api.py", "price.py"),
            ("shop.rs", "price.rs"),
        ] {
            fs::write(root.join("part.json"),json!({"flow":"payment",
                "nodes":{"A":{"type":src},"B":{"type":dst},"C":{"type":"other.rs"}},
                "edges":[{"step":1,"from":"A","to":"B","source":format!("{src}:2"),"kind":"call","contract":"calculate(price)"},
                         {"step":2,"from":"A","to":"C","source":format!("{src}:2"),"kind":"call","contract":"calculate(price)"}]
            }).to_string())?;
            let body = "checkout\ncalculate(price)";
            fs::write(root.join(src), body)?;
            fs::write(root.join(OUT).join(format!("{src}.json")),json!({
                "path":src,"lines":2,"schema":crate::flows::SCHEMA,"sha256":digest(body.as_bytes()),
                "symbols":[{"name":"checkout","kind":"function","line":1,"end":2}],
                "edges":[{"from":{"file":src,"name":"checkout","line":1},"to":{"file":dst,"name":"calculate","line":9},
                "line":2,"kind":"calls","provenance":"indexed"}]
            }).to_string())?;
            Audit::load(root, &manifest, None, Some(REV))?.refresh(&BTreeSet::new())?;
            let report = result(root);
            assert_eq!(report["coverage_counts"]["matched"], 1, "{report}");
            assert_eq!(report["steps"][0]["status"], "matched");
            let path = root.join(OUT).join(format!("{src}.json"));
            let mut doc: Value = serde_json::from_slice(&fs::read(&path)?)?;
            doc["facts"] = json!([{"kind":"call","owner":"checkout","line":2,"name":"Other.calculate","target_file":"other.rs","target_line":22}]);
            fs::write(&path, doc.to_string())?;
            Audit::load(root, &manifest, None, Some(REV))?.refresh(&BTreeSet::new())?;
            let report = result(root);
            assert_ne!(report["steps"][0]["status"], "matched");
            assert_eq!(report["steps"][1]["status"], "matched");
        }
        Ok(())
    }

    #[test]
    fn audit23_keeps_construction_separate_and_scopes_top_level_callbacks() -> Result<(), Failure> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fixture(root)?;
        let path = root.join(OUT).join("a.cs.json");
        let mut doc: Value = serde_json::from_slice(&fs::read(&path)?)?;
        doc["analyzer"] = json!("Roslyn");
        let creation = json!({"from":{"file":"a.cs","name":"<module>"},
            "to":{"file":"p.cs","name":"Shop::Price","line":3},
            "kind":"instantiates","provenance":"Roslyn","line":2});
        doc["edges"] = json!([creation, creation, creation]);
        doc["edges"][1]["provenance"] = json!("heuristic");
        doc["edges"][2]["test"] = json!(true);
        doc["facts"] = json!([
            {"owner":"<anonymous>","closure":[1,4],"kind":"call","name":"a.first","line":1},
            {"owner":"<anonymous>","closure":[1,9],"kind":"call","name":"a.next","line":2},
            {"owner":"<anonymous>","closure":[3,1],"kind":"call","name":"a.invalid","line":2}
        ]);
        fs::write(&path, doc.to_string())?;
        let data = Evidence::load(root, "a.cs")?;
        assert_eq!(data.events[0].owner.as_deref(), Some("<module>@1.4"));
        assert_ne!(data.events[0].owner, data.events[1].owner);
        assert!(data.events[2].owner.is_none());
        assert_eq!(data.events.len(), 4);
        let created = &data.events[3];
        assert_eq!(created.kind, "instantiates");
        assert_eq!(created.owner.as_deref(), Some("<module>"));
        assert!(created.resolved());
        Ok(())
    }

    #[test]
    fn audit23_partial_anchors_require_a_unique_indexed_site_in_scope() -> Result<(), Failure> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let manifest = fixture(root)?;
        let contract = |step, kind, name| {
            json!({"step":step,"from":"A","to":"B",
            "source":"a.cs:1-2","kind":kind,"contract":name})
        };
        fs::write(
            root.join("part.json"),
            json!({"flow":"payment",
                "nodes":{"A":{"type":"Shop"},"B":{"type":"Receipt"}},
                "edges":[contract(1,"event","Submitted → Persist"),
                    contract(2,"return","Final → Summary.Total · Rejected → Summary.Error"),
                    contract(3,"write","Shop.Buy → {id, amount}"),
                    contract(4,"call","Submitted → Other.Persist"),
                    contract(5,"write","Other.Buy → {id, amount}"),
                    contract(6,"return","Summary.Total() → output"),
                    contract(7,"return","Summary.Total · Summary.Missing")]
            })
            .to_string(),
        )?;
        let path = root.join(OUT).join("a.cs.json");
        let mut card: Value = serde_json::from_slice(&fs::read(&path)?)?;
        card["symbols"] = json!([{"name":"Ns::Shop::Buy","kind":"method","line":1,"end":2}]);
        card["edges"] = json!([]);
        let call = json!({"owner":"Buy","kind":"call","name":"Shop.Persist","line":2,"target_file":"a.cs","target_line":1});
        let field = json!({"owner":"Buy","kind":"write","name":"Summary.Total","line":2,"target_file":"summary.cs","target_line":3});
        card["facts"] = json!([call, field]);
        let run = |card: &Value| -> Result<Value, Failure> {
            fs::write(&path, card.to_string())?;
            Audit::load(root, &manifest, None, Some(REV))?.refresh(&BTreeSet::new())?;
            Ok(result(root)["steps"].take())
        };
        let steps = run(&card)?;
        for i in [0, 1, 2] {
            assert_eq!(steps[i]["coverage"], "partial", "{}", steps[i]);
            assert_eq!(
                steps[i]["operations"][if i == 2 { 0 } else { 1 }]["status"],
                "found"
            );
        }
        for i in [3, 4, 5, 6] {
            assert_eq!(steps[i]["coverage"], "none", "{}", steps[i]);
        }
        card["facts"] = json!([call, call, field, field]);
        let repeated = run(&card)?;
        for i in [0, 1] {
            assert_eq!(repeated[i]["coverage"], "none");
        }
        card["facts"][0]["target_line"] = json!(0);
        card["facts"].as_array_mut().unwrap().truncate(1);
        assert_eq!(run(&card)?[0]["coverage"], "none");
        card["facts"] = json!([call, field]);
        card["symbols"][0]["name"] = json!("Ns::Other::Buy");
        let other = run(&card)?;
        for i in [0, 1, 2] {
            assert_eq!(other[i]["coverage"], "none");
        }
        Ok(())
    }

    #[test]
    fn audit23_receiver_facts_stay_local_and_preserve_ambiguity() -> Result<(), Failure> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let manifest = fixture(root)?;
        let contract = |step, kind, name| {
            json!({"step":step,"from":"A","to":"B",
            "source":"a.cs:1-2","kind":kind,"contract":name})
        };
        fs::write(
            root.join("part.json"),
            json!({"flow":"payment",
                "nodes":{"A":{"type":"Shop"},"B":{"type":"Receipt"}},
                "edges":[contract(1,"event","Submitted → Persist"),
                    contract(2,"return","Final → Summary.Total · Rejected → Summary.Error"),
                    contract(3,"error","Interrupted → Receipt.Receive → Failure"),
                    contract(4,"call","Submitted → Other.Persist"),
                    contract(5,"error","Interrupted → Other.Receive → Failure"),
                    contract(6,"event","Received(id)"),
                    contract(7,"write","Received(id)")]
            })
            .to_string(),
        )?;
        let path = root.join(OUT).join("a.cs.json");
        let mut card: Value = serde_json::from_slice(&fs::read(&path)?)?;
        card["symbols"] = json!([{"name":"Ns::Receipt::Receive","kind":"method","line":2,"end":2},
            {"name":"Ns::Shop::Notify","kind":"method","line":1,"end":1}]);
        card["edges"] = json!([]);
        let call = json!({"owner":"Receive","kind":"call","name":"Receipt.Persist","line":2,"target_file":"a.cs","target_line":1});
        let field = json!({"owner":"Receive","kind":"write","name":"Summary.Total","line":2,"target_file":"summary.cs","target_line":3});
        let publication = json!({"owner":"Notify","kind":"event","name":"Shop.Received",
            "line":1,"target_file":"a.cs","target_line":1});
        card["facts"] = json!([call, field, publication]);
        let run = |card: &Value| -> Result<Value, Failure> {
            fs::write(&path, card.to_string())?;
            Audit::load(root, &manifest, None, Some(REV))?.refresh(&BTreeSet::new())?;
            Ok(result(root)["steps"].take())
        };
        let steps = run(&card)?;
        for i in [0, 1, 2] {
            assert_eq!(steps[i]["coverage"], "partial", "{}", steps[i]);
            assert_eq!(steps[i]["operations"][1]["status"], "found");
        }
        for i in [3, 4] {
            assert_eq!(steps[i]["coverage"], "none");
        }
        assert_eq!(steps[5]["evidence"], "local_fact");
        assert_eq!(steps[6]["coverage"], "none");
        card["facts"] = json!([call, call, field, field, publication, publication]);
        let repeated = run(&card)?;
        assert_eq!(repeated[5]["coverage"], "none");
        for i in [0, 1] {
            assert_eq!(repeated[i]["coverage"], "none");
        }
        Ok(())
    }

    #[test]
    fn audit23_interface_and_constructor_need_matching_symbols() -> Result<(), Failure> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let manifest = fixture(root)?;
        let path = root.join(OUT).join("a.cs.json");
        let mut doc: Value = serde_json::from_slice(&fs::read(&path)?)?;
        doc["analyzer"] = json!("TypeScript");
        doc["symbols"] = json!([
            {"name":"Ns::Store","kind":"class","line":1,"end":2},
            {"name":"Ns::Store::Calculate","kind":"method","line":2,"end":2},
            {"name":"Ns::Store::Store","kind":"constructor","line":1,"end":1}
        ]);
        doc["facts"] = json!([{"owner":"Store","kind":"call","name":"Config.Read","line":1,"target_file":"c.ts","target_line":5}]);
        doc["edges"] = json!([{"from":{"file":"a.cs","name":"Ns::Store::Calculate","line":2},
          "to":{"file":"p.cs","name":"Ns::Price::Calculate","line":5},
          "kind":"implements","provenance":"TypeScript","line":2}]);
        let check = |doc: &Value| -> Result<Value, Failure> {
            fs::write(&path, doc.to_string())?;
            Audit::load(root, &manifest, None, Some(REV))?.refresh(&BTreeSet::new())?;
            Ok(result(root)["steps"][0].take())
        };
        let s = check(&doc)?;
        assert_eq!(s["coverage"], "partial");
        assert_eq!(s["operations"][0]["kind"], "declaration");
        assert_eq!(s["operations"][0]["owner"], "Ns::Store::Calculate");
        assert_eq!(
            Evidence::load(root, "a.cs")?.events[0].owner.as_deref(),
            Some("Ns::Store::Store")
        );
        doc["edges"][0]["provenance"] = json!("heuristic");
        assert_eq!(check(&doc)?["coverage"], "none");
        doc["edges"][0]["provenance"] = json!("TypeScript");
        doc["edges"][0]["from"]["line"] = json!(1);
        assert_eq!(check(&doc)?["coverage"], "none");
        Ok(())
    }

    #[test]
    fn bare_receivers_need_a_unique_resolved_call_and_routes_have_one_label() -> Result<(), Failure>
    {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let manifest = fixture(root)?;
        let mut audit = Audit::load(root, &manifest, None, Some(REV))?;
        let step = &mut audit.steps[0];
        step.edge.contract = "GET /orders/{id}".into();
        let route = Row::new("http","a.cs",2,"HTTP GET @L2".into(),"inferred",0).data(json!({
            "alternatives":1,"terminal":true,"channel":crate::flows::http_channel("GET","/orders/{id}")
        }));
        let proof = step
            .http_evidence(Some(&(vec![], vec![route])))
            .unwrap()
            .proof
            .unwrap();
        let path = root.join(OUT).join("a.cs.json");
        let mut doc: Value = serde_json::from_slice(&fs::read(&path)?)?;
        let body = "checkout()\nstore?.save(amount);";
        fs::write(root.join("a.cs"), body)?;
        doc["sha256"] = json!(digest(body.as_bytes()));
        doc["symbols"] = json!([{"name":"Shop::checkout","kind":"method","line":1,"end":2}]);
        doc["edges"] = json!([]);
        doc["facts"] = json!([{"kind":"call","line":2,"name":"Storage.save","owner":"checkout","target_file":"storage.ts","target_line":4}]);
        let check = |doc: &Value, step: &Step| -> Result<Check, Failure> {
            fs::write(&path, doc.to_string())?;
            Ok(step.check_evidence(&Evidence::load(root, "a.cs")?, None))
        };
        step.edge.contract = "order → store?.save → price".into();
        let anchored = check(&doc, step)?;
        doc["facts"][0]["target_line"] = json!(0);
        assert_eq!(check(&doc, step)?.evidence, "none");
        assert_eq!(
            (anchored.evidence, proof.as_str()),
            ("operation_detail", "HTTP GET @L2")
        );
        Ok(())
    }

    #[test]
    fn upgrade22_additional_result_evidence_preserves_the_original_comparison()
    -> Result<(), Failure> {
        let temp = tempfile::tempdir()?;
        let manifest = fixture(temp.path())?;
        let mut audit = Audit::load(temp.path(), &manifest, None, Some(REV))?;
        let s = &mut audit.steps[0];
        s.edge.kind = "return".into();
        for (binding, enrich, expected) in [
            ("n", false, None),
            ("n", true, None),
            ("other", true, Some("changed")),
        ] {
            s.check = Check {
                status: "review",
                evidence: "result_site",
                line: Some(2),
                proof: Some("Total".into()),
                transfers: binding.into(),
            };
            if enrich {
                s.apply_link(json!({"result":"amount","exits":[{"line":5},{"line":7}]}));
            }
            s.observe(&manifest, Some("sample"), Some(REV), "Roslyn", None);
            assert_eq!(s.tracking.drift, expected);
        }
        Ok(())
    }

    #[test]
    fn upgrade_preserves_the_old_baseline_without_mixing_scoring_rules() -> Result<(), Failure> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let path = fixture(root)?;
        let mut audit = Audit::load(root, &path, None, Some(REV))?;
        let id = digest(json!([path, "sample"]).to_string().as_bytes());
        let old = root
            .join(OUT)
            .join(format!(".audit-v3-{}.baseline", &id[..24]));
        fs::write(&old, b"{}")?;
        audit.refresh(&BTreeSet::new())?;
        assert_eq!(fs::read(&old)?, b"{}");
        assert!(
            root.join(OUT)
                .join(format!(".audit-v4-{}.baseline", &id[..24]))
                .exists()
        );
        Ok(())
    }

    #[test]
    fn head27_tracks_switches_and_does_not_follow_arbitrary_ref_paths() -> Result<(), Failure> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let git = root.join(".git");
        fs::create_dir_all(git.join("refs/heads/topic"))?;
        let a = "a".repeat(40);
        let b = "b".repeat(64);
        fs::write(git.join("HEAD"), format!("{a}\n"))?;
        assert_eq!(loose_head(root), Some(a.clone()));
        fs::write(git.join("HEAD"), "ref: refs/heads/topic/next\n")?;
        let branch = git.join("refs/heads/topic/next");
        assert_eq!(loose_head(root), None);
        fs::write(&branch, &b)?;
        assert_eq!(loose_head(root), Some(b));
        fs::write(&branch, &a)?;
        assert_eq!(loose_head(root), Some(a));
        fs::write(git.join("HEAD"), "ref: refs/heads/../heads/topic/next")?;
        assert_eq!(loose_head(root), None);
        Ok(())
    }

    #[test]
    fn mismatched_revision_and_unsafe_paths_never_validate() -> Result<(), Failure> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let path = fixture(root)?;
        let mut audit = Audit::load(
            root,
            &path,
            None,
            Some("2222222222222222222222222222222222222222"),
        )?;
        audit.refresh(&BTreeSet::new())?;
        assert_eq!(result(root)["revision_state"], "mismatch");
        assert!(!audit.report(None).contains("matched"));
        fs::write(
            &path,
            fs::read_to_string(&path)?.replace("part.json", "../part.json"),
        )?;
        assert!(Audit::load(root, &path, None, Some(REV)).is_err());
        Ok(())
    }
}
