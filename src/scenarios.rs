#[path = "scenarios/links.rs"]
mod links;
#[path = "scenarios/rules.rs"]
pub(super) mod rules;
use super::*;
use crate::report::IncompleteReasons;
pub(crate) use rules::{action_text, tail_text};

type Answer<T> = std::result::Result<T, String>;
#[derive(Default)]
pub(crate) struct Document {
    pub history: Option<observed::history::Batch>,
    pub rows: Vec<Value>,
    pub files: Paths,
    pub incomplete: bool,
    pub reasons: IncompleteReasons,
    pub pending: Pending,
}

impl IncompleteReasons {
    fn from_analysis(report: &Report) -> Self {
        let mut reasons = Self::default();
        if report.incomplete {
            let analysis = &mut reasons.analysis;
            if !report.callback_gaps.is_empty() {
                analysis.insert("unlinked_lambda".into());
            }
            for row in &report.rows {
                match row.kind.as_str() {
                    "control_dependency" => {
                        if !matches!(row.data["status"].as_str(), Some("ok" | "independent")) {
                            analysis.insert(
                                row.data["reason"]
                                    .as_str()
                                    .unwrap_or("semantic_gap")
                                    .to_owned(),
                            );
                            analysis.insert("semantic_gap".to_owned());
                        }
                        if row.data["source"]["status"] == "semantic_gap" {
                            analysis.insert("source_gap".to_owned());
                        }
                        if row.data["partial_compilation"] == true {
                            analysis.insert("partial_compilation".to_owned());
                        }
                    }
                    "decision" => analysis.extend(
                        row.data["gaps"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(Value::as_str)
                            .map(str::to_owned),
                    ),
                    "rule_gap" | "semantic_gap" | "limit" => {
                        analysis.insert(row.kind.clone());
                    }
                    _ => {}
                }
            }
            if analysis.is_empty() || !report.notes.is_empty() {
                analysis.insert("partial_analysis".into());
            }
        }
        reasons
    }
}

#[derive(Default)]
pub(crate) struct Pending {
    pub files: Paths,
    pub registrations: bool,
}

#[derive(Clone, Deserialize, Serialize, schemars::JsonSchema)]
pub(crate) struct ScenarioQuery {
    /// Trusted absolute project root.
    pub project_path: PathBuf,
    /// Project-relative source containing the entry point.
    pub file: String,
    /// Starting function or qualified method.
    pub symbol: String,
    /// One-based declaration line when the name is ambiguous.
    pub line: Option<u32>,
    /// Maximum transitions, 1 to 6. Defaults to 3.
    pub max_hops: Option<u8>,
    /// Include inferred links and state operations.
    pub include_inferred: Option<bool>,
    /// Include ordered static return rules, inferred return receivers and exception handlers as terminal steps.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_outcomes: Option<bool>,
    /// 1 (default) for legacy rules. 2 with include_outcomes=true for ordered
    /// decisions, explicit unknowns and evidence of reached return sites.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub behavior_version: Option<u8>,
    /// Explain a selected invocation in the entry method. Requires behavior_version=2.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<actions::Selector>,
    #[serde(skip)]
    pub prepared: Option<actions::Prepared>,
    /// Import a local DAP export. V2 stores normalized verified return sites, never the export path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observations: Option<observed::ExecutionQuery>,
    /// Include tests. Defaults to false.
    pub include_tests: Option<bool>,
    #[serde(flatten)]
    pub page: Page,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub(crate) struct FeatureQuery {
    /// Trusted absolute project root.
    pub project_path: PathBuf,
    /// Feature name, identifier, or project-relative path fragment.
    pub query: String,
    /// Steps from matching symbols, 1 to 6. Defaults to 1.
    pub max_hops: Option<u8>,
    /// Include inferred links and state operations.
    pub include_inferred: Option<bool>,
    /// Include matching and connected tests. Defaults to true.
    pub include_tests: Option<bool>,
    #[serde(flatten)]
    pub page: Page,
}

impl ScenarioQuery {
    fn route(&self) -> routes::Route {
        routes::Route {
            project_path: self.project_path.clone(),
            file: self.file.clone(),
            symbol: self.symbol.clone(),
            line: self.line,
            max_hops: self.max_hops,
            include_tests: self.include_tests,
            include_inferred: self.include_inferred,
            include_outcomes: self.include_outcomes,
            target_file: None,
            target_symbol: None,
            page: Page::default(),
        }
    }

    pub(crate) fn validate(&self) -> Answer<()> {
        match self.behavior_version {
            None | Some(1) => {}
            Some(2) if self.include_outcomes == Some(true) => {}
            Some(2) => return Err("Для behavior_version=2 включите include_outcomes.".into()),
            _ => return Err("Допустимы только behavior_version 1 и 2.".into()),
        }
        if let Some(action) = &self.action {
            if self.behavior_version != Some(2) {
                return Err("Для action требуется behavior_version=2.".into());
            }
            action.validate()?;
        }
        if let Some(request) = &self.observations {
            if self.include_outcomes != Some(true) {
                return Err("Для наблюдений включите include_outcomes.".into());
            }
            request.validate(self.include_inferred == Some(true))?;
        }
        self.route().validate()
    }
}

impl FeatureQuery {
    pub(crate) fn validate(&self) -> Answer<()> {
        if self.query.trim().is_empty() || !(1..=6).contains(&self.max_hops.unwrap_or(1)) {
            return Err("Укажите признак функции и max_hops от 1 до 6.".into());
        }
        Ok(())
    }
}

// While publishing, compare the affected outgoing transfers in the committed
// projection. This catches a new receiver outside the previous scenario.
pub(super) struct TransferKeys {
    incomplete: bool,
    files: BTreeMap<String, String>,
}

fn transfer_keys(index: &Index, tests: bool, inferred: bool, outcomes: bool) -> TransferKeys {
    let graph = Snapshot {
        registrations_ready: true,
        files: index
            .files
            .iter()
            .filter(|(file, _)| tests || !is_test(file))
            .map(|(f, e)| (f.as_str(), e))
            .collect(),
        verified: BTreeMap::new(),
    };
    let mut links = if inferred {
        graph.transfers("", "all")
    } else {
        Report::default()
    };
    #[derive(Default, Serialize)]
    struct Dependencies<'a> {
        transfers: Vec<&'a Row>,
        callers: Vec<(&'a str, &'a Link)>,
    }
    let mut by_file = BTreeMap::<&str, Dependencies>::new();
    if outcomes {
        outcomes::connect(&graph, "", "all", &mut links);
        // A new call may feed a rule even if its result is discarded.
        // Existing callers are also watched via the document's reverse file index.
        for (file, entry) in &graph.files {
            for link in &entry.links {
                if link.kind == "calls" && link.span.is_some() && link.current(&graph) {
                    by_file
                        .entry(&link.to.file)
                        .or_default()
                        .callers
                        .push((file, link));
                }
            }
        }
    }
    for row in &links.rows {
        by_file.entry(&row.file).or_default().transfers.push(row);
    }
    let files = by_file
        .into_iter()
        .map(|(file, deps)| {
            let bytes = if deps.callers.is_empty() {
                serde_json::to_vec(&deps.transfers)
            } else {
                serde_json::to_vec(&deps)
            };
            (file.to_owned(), digest(&bytes.unwrap()))
        })
        .collect();
    TransferKeys {
        files,
        incomplete: links.incomplete,
    }
}

pub(crate) fn inferred_key(q: &ScenarioQuery, deps: &Paths) -> Answer<String> {
    let index = Index::load(&q.project_path).map_err(|e| e.to_string())?;
    let tests = q.include_tests.unwrap_or(false);
    let inferred = q.include_inferred.unwrap_or(false);
    let outcomes = q.include_outcomes.unwrap_or(false);
    let policy = tests as usize + 2 * inferred as usize + 4 * outcomes as usize;
    let links = index.transfer_keys[policy]
        .get_or_init(|| transfer_keys(&index, tests, inferred, outcomes));
    let keys = deps
        .iter()
        .filter_map(|file| links.files.get(file))
        .collect::<Vec<_>>();
    Ok(digest(
        &serde_json::to_vec(&(keys, links.incomplete)).unwrap(),
    ))
}

#[cfg(test)]
pub(crate) fn build(q: &ScenarioQuery, document: String) -> Answer<(Value, Document)> {
    scenario(q, Some(document), None)
}

#[cfg(test)]
pub(crate) fn document(q: &ScenarioQuery) -> Answer<Document> {
    Ok(scenario(q, None, None)?.1)
}

pub(crate) fn scenario(
    q: &ScenarioQuery,
    document: Option<String>,
    selection: Option<&observed::history::Selection>,
) -> Answer<(Value, Document)> {
    q.validate()?;
    let root = &q.project_path;
    let tests = q.include_tests.unwrap_or(false);
    let inferred = q.include_inferred.unwrap_or(false);
    let index = Index::load(root).map_err(|e| e.to_string())?;
    let mut report = Report::default();
    let graph = Snapshot::new(&index, root, tests, &mut report)?;
    let mut flow = Flow {
        root,
        decisions: q.behavior_version == Some(2),
        inferred,
        max_hops: q.max_hops.unwrap_or(3),
        syntax: BTreeMap::new(),
        rules: BTreeMap::new(),
    };
    routes::walk(&q.route(), &graph, &mut report, Some(&mut flow))?;
    if q.action.is_some() {
        let prepared = q.prepared.as_ref().ok_or("Нет анализа действия.")?;
        if index.generation.as_ref() != Some(&prepared.generation) {
            return Err("Граф действия устарел.".into());
        }
        let data = &prepared.row.data;
        report.incomplete |= !matches!(data["status"].as_str(), Some("ok" | "independent"))
            || data["partial_compilation"] == true
            || data["source"]["status"] == "semantic_gap";
        report
            .rows
            .insert(usize::from(!report.rows.is_empty()), prepared.row.clone());
    }
    let mut files = Paths::new();
    let mut seen = BTreeSet::new();
    let mut rows = Vec::new();
    report.rows.retain(|row| {
        if !seen.insert(serde_json::to_vec(row).unwrap()) {
            return false;
        }
        files.insert(row.file.clone());
        if let Some(to) = &row.to {
            files.insert(to.file.clone());
        }
        if let Some(file) = row.data["interface_file"].as_str() {
            files.insert(file.to_owned());
        }
        for value in row.data["via"]
            .as_array()
            .into_iter()
            .flatten()
            .chain([&row.data["subscription"]])
        {
            if let Some(file) = value["file"].as_str() {
                files.insert(file.to_owned());
            }
        }
        if let Some(file) = row.data["state_declaration"]["file"].as_str() {
            files.insert(file.to_owned());
        }
        rows.push(json!(row));
        true
    });
    let skipped = index
        .files
        .keys()
        .filter(|f| (tests || !is_test(f)) && !graph.files.contains_key(f.as_str()))
        .cloned()
        .collect();
    let pending = Pending {
        files: skipped,
        registrations: inferred && !graph.registrations_ready,
    };
    let mut reasons = IncompleteReasons::from_analysis(&report);
    // An explicit import shows exactly this batch, including any gaps.
    // Rebuilds can only consult the journal, never a previously supplied export.
    let (observations, history) =
        if let Some(request) = q.observations.as_ref().filter(|_| document.is_some()) {
            observed::outcomes(root, request, &report.rows)?
        } else if flow.decisions
            && let Some(selection) = selection
        {
            (
                observed::history::compatible(root, &report.rows, selection)
                    .map_err(|e| e.to_string())?,
                None,
            )
        } else {
            (Report::default(), None)
        };
    if !observations.rows.is_empty() || observations.incomplete {
        report.incomplete |= observations.incomplete;
        if observations.incomplete {
            reasons.observations.extend(
                observations
                    .rows
                    .iter()
                    .filter(|r| r.kind == "observation_gap")
                    .map(|r| r.label.clone()),
            );
            if reasons.observations.is_empty() {
                reasons.observations.insert("partial_observation".into());
            }
        }
        rows.extend(observations.rows.iter().map(|row| json!(row)));
        report.rows.extend(observations.rows);
    }
    let doc = Document {
        history,
        rows,
        files,
        incomplete: report.incomplete,
        reasons,
        pending,
    };
    let Some(document) = document else {
        return Ok((Value::Null, doc));
    };
    report.document = Some(document);
    let mut key = json!([
        "build_flow",
        q.file,
        q.symbol,
        q.line,
        flow.max_hops,
        tests,
        inferred,
        q.include_outcomes.unwrap_or(false),
        graph.fingerprint()
    ]);
    if flow.decisions {
        key.as_array_mut()
            .unwrap()
            .extend([json!(2), json!(doc.reasons)]);
        report.behavior = Some(doc.reasons.clone());
    }
    if let Some(action) = &q.action {
        key.as_array_mut().unwrap().push(json!(action));
    }
    let key = key.to_string();
    let revision = crate::maps::revision(root, None).0;
    let page = report.page_verified(root, &key, &q.page, revision.as_deref(), &graph.verified)?;
    Ok((page, doc))
}

pub(super) struct Visit<'a> {
    pub method: &'a routes::Method,
    pub after: u32,
    pub depth: u8,
    pub uncertain: bool,
    pub outgoing: bool,
}

impl Visit<'_> {
    fn row(&self, kind: &str, line: u32, detail: &str, source: &str) -> Row {
        let provenance = if self.uncertain { "inferred" } else { source };
        let method = self.method;
        let label = if detail.is_empty() {
            method.name.clone()
        } else {
            format!("{} → {detail}", method.name)
        };
        Row::new(kind, &method.file, line, label, provenance, self.depth)
            .data(json!({"from":method.name,"declaration":method.line}))
    }
}

pub(super) struct Flow<'a> {
    root: &'a Path,
    decisions: bool,
    inferred: bool,
    max_hops: u8,
    syntax: BTreeMap<String, Vec<Fact>>,
    rules: BTreeMap<String, BTreeMap<u32, rules::Decision>>,
}

fn in_closure(node: tree_sitter::Node<'_>) -> bool {
    std::iter::successors(node.parent(), |n| n.parent())
        .take_while(|p| {
            !matches!(
                p.kind(),
                "function_item"
                    | "function_definition"
                    | "method_declaration"
                    | "function_declaration"
            )
        })
        .any(|p| match p.kind() {
            "closure_expression" | "lambda_expression" | "lambda" | "func_literal" => true,
            "arrow_function" | "function_expression" => !p
                .parent()
                .is_some_and(|parent| parent.kind() == "variable_declarator"),
            _ => false,
        })
}

fn syntax_facts(root: &Path, card: &Card) -> Vec<Fact> {
    let mut facts = vec![];
    if let Ok(source) = fs::read_to_string(root.join(&card.path))
        && digest(source.as_bytes()) == card.sha256
    {
        let calls: BTreeSet<_> = card
            .edges
            .iter()
            .filter(|e| {
                e.kind == "calls" && e.from.file == card.path && e.provenance != "heuristic"
            })
            .map(|e| (e.from.name.as_str(), e.line))
            .collect();
        crate::syntax::inspect(&card.language, &source, |def, node| {
            let (kind, site, name) = match node.kind() {
                "return_statement" | "return_expression" => ("return", node, ""),
                "throw_statement" | "raise_statement" => ("error", node, ""),
                _ => {
                    let Some(id) =
                        crate::syntax::call_target(node).and_then(crate::syntax::identifier)
                    else {
                        return;
                    };
                    let line = id.start_position().row as u32 + 1;
                    if calls.contains(&(def.qualified.as_str(), Some(line))) {
                        return;
                    }
                    ("unknown_call", id, &source[id.byte_range()])
                }
            };
            if !in_closure(node) {
                facts.push(Fact {
                    owner: def.qualified.clone(),
                    line: site.start_position().row as u32 + 1,
                    kind: kind.into(),
                    name: name.into(),
                    ..Fact::default()
                });
            }
        });
    }
    facts
}

fn decision_row(
    visit: &Visit,
    card: &Card,
    graph: &Snapshot,
    decision: &rules::Decision,
) -> Option<Row> {
    let method = visit.method;
    let data = ClaimInputs::new(card, method, decision)?.evidence(decision, graph);
    let label = rules::decision_summary(&data);
    Some(
        visit
            .row("decision", method.line, &label, "Tree-sitter")
            .data(data),
    )
}

// Catalog publication and build_flow must version the same declaration
// and constant inputs, even when the file's line numbers change.
pub(super) struct ClaimInputs {
    owner: String,
    name: String,
    line: u32,
    sha: String,
    constants: Vec<(String, String, String, bool)>,
}

impl ClaimInputs {
    pub(super) fn new(
        card: &Card,
        method: &routes::Method,
        decision: &rules::Decision,
    ) -> Option<Self> {
        let owner = crate::flows::documents::claim_owner(card, &method.name, method.line)?;
        // Hash the compiler's constant facts, never line numbers or a whole file:
        // moving a declaration must not invalidate an unchanged claim.
        let constants = card
            .facts
            .iter()
            .filter(|f| {
                f.kind == "read"
                    && !f.constant.is_empty()
                    && f.span.is_some()
                    && f.closure.is_none()
                    && method.accepts(&f.owner, f.line)
                    && decision.reads(f.line, &f.name)
            })
            .map(|f| {
                let key = json!([f.target_file, f.name, f.value_type]).to_string();
                (
                    key,
                    f.target_file.clone(),
                    f.constant.clone(),
                    f.target_line != 0,
                )
            })
            .collect();
        Some(Self {
            owner,
            name: method.name.clone(),
            line: method.line,
            sha: card.sha256.clone(),
            constants,
        })
    }

    pub(super) fn evidence(&self, decision: &rules::Decision, graph: &Snapshot) -> Value {
        let dependencies = self
            .constants
            .iter()
            .map(|(key, file, value, resolved)| {
                let available = *resolved && graph.files.contains_key(file.as_str());
                (
                    key.clone(),
                    digest(json!([available, value]).to_string().as_bytes()),
                )
            })
            .collect();
        let mut data = rules::evidence(decision, &self.owner, &dependencies);
        data["from"] = json!(self.name);
        data["declaration"] = json!(self.line);
        data["sha256"] = json!(self.sha);
        data
    }
}

impl Flow<'_> {
    pub(super) fn full(&self, report: &mut Report) -> bool {
        if report.rows.len() < 2048 {
            return false;
        }
        report.rows.truncate(2048);
        report.incomplete = true;
        report
            .notes
            .push("Показано до 2048 шагов. Уменьшите max_hops.".into());
        true
    }

    pub(super) fn rule(
        &mut self,
        visit: &Visit,
        card: &Card,
        graph: &Snapshot,
        report: &mut Report,
        source: &mut impl FnMut(&str) -> Option<Arc<Card>>,
    ) {
        let method = visit.method;
        // A queue consumer may resume mid-method. Never apply earlier guards to that path.
        if visit.after > method.line {
            report.incomplete = true;
            report
                .rows
                .push(visit.row("rule_gap", visit.after, "вход внутри метода", "static"));
            return;
        }
        let rules = self.rules.entry(card.path.clone()).or_insert_with(|| {
            fs::read_to_string(self.root.join(&card.path))
                .ok()
                .filter(|source| digest(source.as_bytes()) == card.sha256)
                .map(|source| rules::decisions(&card.language, &source, &mut BTreeMap::new()))
                .unwrap_or_default()
        });
        let row = rules.get(&method.line).and_then(|decision| {
            if self.decisions {
                return decision_row(visit, card, graph, decision);
            }
            let rule = rules::legacy(decision)?;
            let mut row = visit.row("rule", method.line, &rules::summary(&rule), "Tree-sitter");
            row.data["rule"] = rule;
            row.data["sha256"] = json!(card.sha256);
            Some(row)
        });
        if let Some(row) = row {
            report.incomplete |= row.data["gaps"].as_array().is_some_and(|g| !g.is_empty());
            report.rows.push(row);
            links::explain(self.root, visit, card, graph, report, source);
        } else {
            report.incomplete = true;
            report.rows.push(visit.row(
                "rule_gap",
                method.line,
                "условия возврата не установлены",
                "static",
            ));
        }
    }

    pub(super) fn effects(
        &mut self,
        visit: &Visit,
        card: &Card,
        graph: &Snapshot,
        report: &mut Report,
    ) {
        let method = visit.method;
        if visit.depth == 0 {
            report
                .rows
                .push(visit.row("entry", method.line, "", "indexed"));
        }
        let start = report.rows.len();
        let facts = if card.analyzer == "Tree-sitter" {
            self.syntax
                .entry(card.path.clone())
                .or_insert_with(|| syntax_facts(self.root, card))
        } else {
            &card.facts
        };
        for f in facts.iter().filter(|f| {
            f.closure.is_none() && f.line >= visit.after && method.accepts(&f.owner, f.line)
        }) {
            let kind = match f.kind.as_str() {
                "call" if f.target_file.is_empty() => "external",
                "unknown_call" => "unresolved",
                "return" | "error" | "storage" | "write" => &f.kind,
                _ => continue,
            };
            let detail = if f.name.is_empty() || f.name == kind {
                kind.into()
            } else {
                format!("{kind} {}", f.name)
            };
            let mut row = visit.row(kind, f.line, &detail, &card.analyzer);
            row.data["name"] = json!(f.name);
            report.rows.push(row);
        }
        if self.inferred {
            for s in graph.files[method.file.as_str()].states.iter().filter(|s| {
                s.line >= visit.after && method.accepts(&s.owner, s.line) && s.current(graph)
            }) {
                let mut row = visit.row(
                    "state",
                    s.line,
                    &format!("{} {}", s.operation, s.state),
                    "inferred",
                );
                row.data["state"] = json!(s.state);
                row.data["operation"] = json!(s.operation);
                if let Some(site) = &s.callback {
                    row.data["callback"] = json!(site);
                }
                if let Some(d) = &s.declaration {
                    row.data["state_declaration"] = json!(d);
                }
                report.rows.push(row);
            }
        }
        if visit.outgoing && visit.depth == self.max_hops {
            report.incomplete = true;
            report
                .rows
                .push(visit.row("limit", method.line, "max_hops", "indexed"));
        } else if !visit.outgoing && report.rows.len() == start {
            report.rows.push(visit.row(
                "leaf",
                method.line,
                "нет следующих связей в индексе",
                "indexed",
            ));
        }
    }
}

pub(crate) fn feature(q: FeatureQuery) -> Answer<Value> {
    q.validate()?;
    let root = &q.project_path;
    let query = q.query.trim();
    let tests = q.include_tests.unwrap_or(true);
    let inferred = q.include_inferred.unwrap_or(false);
    let depth = q.max_hops.unwrap_or(1);
    let index = Index::load(root).map_err(|e| e.to_string())?;
    let mut report = Report::default();
    let graph = Snapshot::new(&index, root, tests, &mut report)?;
    expand(&graph, query, depth, inferred, &mut report);
    for (file, line) in evidence::documentation(root, query) {
        if tests || !is_test(&file) {
            report.rows.push(
                Row::new("docs", &file, line, format!("{query} · {file}"), "text", 0)
                    .data(json!({"symbol":query,"reason":"mention"})),
            );
        }
    }
    let key = json!([
        "get_feature",
        query,
        depth,
        tests,
        inferred,
        graph.fingerprint()
    ])
    .to_string();
    let revision = crate::maps::revision(root, None).0;
    report.page_verified(root, &key, &q.page, revision.as_deref(), &graph.verified)
}

fn layer(file: &str, symbol: &str) -> &'static str {
    if is_test(file) {
        return "tests";
    }
    let lower = format!("{file}/{symbol}").to_lowercase();
    let parts: Vec<_> = lower.split(|c: char| !c.is_alphanumeric()).collect();
    let ends = |terms: &[&str]| {
        parts
            .iter()
            .any(|part| terms.iter().any(|term| part.ends_with(term)))
    };
    if ends(&[
        "razor",
        "tsx",
        "jsx",
        "component",
        "components",
        "frontend",
        "view",
        "views",
        "page",
        "pages",
        "screen",
        "widget",
        "form",
        "button",
    ]) || parts.contains(&"ui")
    {
        "ui"
    } else if ends(&[
        "storage",
        "store",
        "repository",
        "repositories",
        "persistence",
        "database",
        "cache",
        "dao",
        "sql",
    ]) || parts.contains(&"db")
    {
        "storage"
    } else if ends(&[
        "server",
        "api",
        "controller",
        "handler",
        "service",
        "services",
        "endpoint",
        "router",
        "routes",
        "backend",
        "host",
        "runtime",
    ]) {
        "server"
    } else {
        "code"
    }
}

fn normalize(input: &str) -> String {
    input
        .chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

type Node<'a> = (&'a str, &'a str);

#[derive(Clone, Copy)]
struct Match<'a> {
    node: Node<'a>,
    depth: u8,
    reason: &'static str,
    via: Option<Node<'a>>,
    uncertain: bool,
}

fn hits<'a>(graph: &'a Snapshot<'_>, query: &str, inferred: bool) -> VecDeque<Match<'a>> {
    let pattern = normalize(query);
    let mut ranked = BTreeMap::<u8, VecDeque<_>>::new();
    if pattern.is_empty() {
        return VecDeque::new();
    }
    for (&file, entry) in &graph.files {
        let path = normalize(file).contains(&pattern);
        for (symbol, &line) in &entry.methods {
            if line == 0 {
                continue;
            }
            let name = normalize(symbol);
            let (rank, reason) = if name == pattern || normalize(view::short(symbol)) == pattern {
                (0, "exact")
            } else if name.contains(&pattern) {
                (1, "symbol")
            } else if inferred
                && entry.states.iter().any(|s| {
                    s.owner == *symbol && s.current(graph) && normalize(&s.state).contains(&pattern)
                })
            {
                (2, "state")
            } else if path {
                (3, "path")
            } else {
                continue;
            };
            let bucket = ranked.entry(rank).or_default();
            if bucket.len() < 513 {
                bucket.push_back(Match {
                    node: (file, symbol),
                    depth: 0,
                    reason,
                    via: None,
                    uncertain: reason == "state",
                });
            }
        }
    }
    ranked.into_values().flatten().collect()
}

fn related<'a>(
    graph: &'a Snapshot<'_>,
    transfers: &'a [Row],
) -> BTreeMap<Node<'a>, Vec<(Node<'a>, &'static str, bool)>> {
    let mut links = BTreeMap::<_, Vec<_>>::new();
    let mut connect = |a: Node<'a>, b: Node<'a>, uncertain| {
        if [a, b].iter().all(|(file, name)| {
            graph
                .files
                .get(*file)
                .and_then(|e| e.methods.get(*name))
                .is_some_and(|&n| n > 0)
        }) {
            links.entry(a).or_default().push((b, "callee", uncertain));
            links.entry(b).or_default().push((a, "caller", uncertain));
        }
    };
    for (&file, entry) in &graph.files {
        for link in &entry.links {
            if link.kind == "calls" && link.current(graph) {
                connect((file, &link.from), (&link.to.file, &link.to.name), false);
            }
        }
    }
    for row in transfers {
        if row.data["registration"] == true || row.data["terminal"] == true {
            continue;
        }
        if let (Some(a), Some(b), Some(to)) =
            (row.data["from"].as_str(), row.data["to"].as_str(), &row.to)
        {
            connect((&row.file, a), (&to.file, b), true);
        }
    }
    links
}

fn describe(m: Match<'_>, graph: &Snapshot<'_>, inferred: bool) -> Row {
    let (file, symbol) = m.node;
    let entry = graph.files[file];
    let mut data = json!({"symbol":symbol, "reason":m.reason, "layer_evidence":"heuristic"});
    if let Some((origin, name)) = m.via {
        data["related_to"] =
            json!({"file":origin,"symbol":name,"line":graph.files[origin].methods[name]});
    }
    if inferred {
        let states: Vec<_> = entry
            .states
            .iter()
            .filter(|s| s.owner == symbol && s.current(graph))
            .take(8)
            .collect();
        if !states.is_empty() {
            data["operations"] = json!(states);
            data["operations_evidence"] = json!("inferred");
        }
    }
    let provenance = if m.uncertain { "inferred" } else { "indexed" };
    Row::new(
        layer(file, symbol),
        file,
        entry.methods[symbol],
        symbol.to_owned(),
        provenance,
        m.depth,
    )
    .data(data)
}

fn expand(graph: &Snapshot<'_>, query: &str, depth: u8, inferred: bool, report: &mut Report) {
    let mut pending = hits(graph, query, inferred);
    if pending.is_empty() {
        return;
    }
    let transfers = if inferred {
        graph.transfers("", "all")
    } else {
        Report::default()
    };
    report.incomplete |= transfers.incomplete;
    report.notes.extend(transfers.notes);
    let links = related(graph, &transfers.rows);
    let mut seen = BTreeSet::new();
    while let Some(m) = pending.pop_front() {
        if !seen.insert(m.node) {
            continue;
        }
        if seen.len() > 512 {
            report.incomplete = true;
            report
                .notes
                .push("Показано до 512 символов. Уточните запрос.".into());
            break;
        }
        report.rows.push(describe(m, graph, inferred));
        if m.depth < depth
            && let Some(neighbors) = links.get(&m.node)
        {
            for &(node, reason, uncertain) in neighbors {
                pending.push_back(Match {
                    node,
                    depth: m.depth + 1,
                    reason,
                    via: Some(m.node),
                    uncertain: m.uncertain || uncertain,
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project(root: &Path) -> Result<()> {
        for (file, src) in [
            (
                "ui/cart.py",
                "from server.api import pay\ndef checkout():\n    return pay()",
            ),
            (
                "server/api.py",
                "from storage.disk import save\ndef pay():\n    return save()\ndef other(): pass",
            ),
            ("storage/disk.py", "def save():\n    return 42"),
            (
                "tests/test_cart.py",
                "from ui.cart import checkout\ndef test_order():\n    checkout()",
            ),
            ("guide.md", "# Orders\nUse checkout to submit."),
            ("secret.md", "Never list checkout from this file."),
        ] {
            fs::create_dir_all(root.join(file).parent().unwrap())?;
            fs::write(root.join(file), src)?;
        }
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        Ok(())
    }

    #[test]
    fn builds_full_document_and_bounded_page_from_the_same_snapshot() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        project(root)?;
        let mut q: ScenarioQuery = serde_json::from_value(json!({
            "project_path":root,"file":"ui/cart.py","symbol":"checkout","page_size":1
        }))?;
        let (
            page,
            Document {
                rows,
                files,
                incomplete: partial,
                pending,
                ..
            },
        ) = build(&q, "scenario.md".into())?;
        assert!(pending.files.is_empty() && !pending.registrations);
        assert_eq!(page["rows"][0]["kind"], "entry");
        assert_eq!(page["rows"].as_array().unwrap().len(), 1);
        assert_eq!(page["total"], rows.len());
        assert_eq!(
            files,
            Paths::from([
                "ui/cart.py".into(),
                "server/api.py".into(),
                "storage/disk.py".into()
            ])
        );
        assert!(!partial);
        assert!(
            rows.iter()
                .any(|r| r["kind"] == "return" && r["file"] == "storage/disk.py" && r["line"] == 2)
        );
        assert!(
            rows.iter()
                .any(|r| r["kind"] == "call" && r["data"]["to"] == "save" && r["depth"] == 2)
        );
        assert_eq!(document(&q)?.rows, rows);
        q.page.cursor = Some(page["next_cursor"].as_str().unwrap().into());
        assert_eq!(
            build(&q, "scenario.md".into())?.0["rows"][0]["kind"],
            "call"
        );
        q.page.cursor = None;
        q.max_hops = Some(1);
        let Document {
            rows: limited,
            incomplete: partial,
            ..
        } = document(&q)?;
        assert!(partial && limited.iter().any(|r| r["kind"] == "limit"));
        assert!(limited.iter().all(|r| r["file"] != "storage/disk.py"));
        q.max_hops = None;
        q.page.cursor = Some(page["next_cursor"].as_str().unwrap().into());
        fs::write(root.join("storage/disk.py"), "def save():\n    return 41")?;
        assert!(build(&q, "scenario.md".into()).is_err());
        q.page.cursor = None;
        let (
            _,
            Document {
                files,
                incomplete: partial,
                pending,
                ..
            },
        ) = build(&q, "scenario.md".into())?;
        assert_eq!(pending.files, Paths::from(["storage/disk.py".into()]));
        assert!(partial && !files.contains("storage/disk.py"));
        q.file = "../other.py".into();
        assert!(document(&q).is_err());
        Ok(())
    }

    #[test]
    fn new_handler_changes_only_inferred_scenarios_and_preserves_uncertainty() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::write(
            root.join("frontend.rs"),
            "fn checkout() { client.get(\"/v1/pay\"); }",
        )?;
        let mut engine = index::Engine::open(root)?;
        engine.refresh(root, &Paths::new())?;
        let mut q: ScenarioQuery = serde_json::from_value(json!({
            "project_path":root,"file":"frontend.rs","symbol":"checkout","include_inferred":true
        }))?;
        let deps = document(&q)?.files;
        let key = inferred_key(&q, &deps)?;
        fs::write(
            root.join("api.py"),
            "@app.get('/v1/pay')\ndef pay():\n    self.total = 1\n    return save()\ndef save():\n    return 42",
        )?;
        engine.refresh(root, &Paths::from(["api.py".into()]))?;
        assert_ne!(inferred_key(&q, &deps)?, key);
        let rows = document(&q)?.rows;
        for kind in ["http", "state", "call", "return"] {
            assert!(
                rows.iter()
                    .any(|r| r["kind"] == kind && r["provenance"] == "inferred"),
                "{rows:?}"
            );
        }
        q.include_inferred = Some(false);
        assert_eq!(document(&q)?.files, deps);
        let result = feature(serde_json::from_value(json!({
            "project_path":root,"query":"checkout","include_inferred":true
        }))?)?;
        let pay = result["rows"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["file"] == "api.py")
            .unwrap();
        assert_eq!(pay["provenance"], "inferred");
        assert_eq!(pay["data"]["operations"][0]["operation"], "update");
        Ok(())
    }

    #[test]
    fn closure_returns_do_not_escape_to_enclosing_function() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::write(
            root.join("lib.rs"),
            "fn run() {\n let get = || { return 7; };\n sink.emit(\"PRIVATE\");\n}",
        )?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        let Document { rows, .. } = document(&serde_json::from_value(json!({
            "project_path":root,"file":"lib.rs","symbol":"run"
        }))?)?;
        assert!(
            rows.iter()
                .all(|r| r["kind"] != "return" && !r.to_string().contains("PRIVATE"))
        );
        assert!(
            rows.iter()
                .any(|r| r["kind"] == "unresolved" && r["data"]["name"] == "emit")
        );
        Ok(())
    }

    #[test]
    fn feature_expands_callers_and_callees_without_unrelated_methods() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        project(root)?;
        let ask = |tests, max_hops| -> Result<Value> {
            Ok(feature(serde_json::from_value(json!({
                "project_path":root,"query":"checkout","include_tests":tests,"max_hops":max_hops
            }))?)?)
        };
        let result = ask(true, 2)?;
        let rows = result["rows"].as_array().unwrap();
        for kind in ["ui", "server", "storage", "tests", "docs"] {
            assert!(rows.iter().any(|r| r["kind"] == kind), "{result}");
        }
        assert!(
            rows.iter()
                .all(|r| r["file"] != "secret.md" && r["data"]["symbol"] != "other")
        );
        let limited = ask(false, 1)?;
        assert!(
            limited["rows"]
                .as_array()
                .unwrap()
                .iter()
                .all(|r| r["kind"] != "tests" && r["kind"] != "storage")
        );
        assert!(ask(false, 0).is_err());
        Ok(())
    }
}
