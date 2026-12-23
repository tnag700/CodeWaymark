use super::*;
use crate::report::{Report, Row};
use serde_json::json;
use std::fmt::Write as _;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::SystemTime;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn error25_control_exposes_only_conditional_candidates() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::write(
            root.join("task.py"),
            "def run():\n    try: work()\n    except Error:\n        fail()\n",
        )?;
        let mut engine = index::Engine::open(root)?;
        engine.refresh(root, &Paths::new())?;
        let view = View {
            symbol: Some("run".into()),
            ..Default::default()
        };
        let report = view.control(root, "task.py").unwrap();
        let row = report
            .rows
            .iter()
            .find(|r| r.kind == "handler_candidate")
            .unwrap();
        assert_eq!(row.line, 4);
        assert_eq!(row.data["handler_line"], 3);
        assert_eq!(row.data["conditional"], true);
        assert!(row.to.is_none());
        Ok(())
    }

    #[test]
    fn slice_rejects_an_unpublished_generation() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::write(root.join("price.py"), "def price(a):\n    return a\n")?;
        let mut engine = index::Engine::open(root)?;
        engine.refresh(root, &Paths::new())?;
        let view = View {
            symbol: Some("price".into()),
            ..Default::default()
        };
        let report = view.slice_report(root, "price.py").unwrap();
        assert_eq!(report.rows[0].data["analysis_scope"], "project_index");
        Connection::open(root.join(crate::DB))?.execute("INSERT INTO publishing VALUES(1)", [])?;
        assert!(matches!(view.slice_report(root, "price.py"), Err(e) if e.contains("publishing")));
        Ok(())
    }

    fn sample(root: &Path) -> Result<()> {
        let cases = [
            (
                "sale.ts",
                "bill",
                json!([
                    {"owner":"bill","kind":"call","name":"price","line":2,"target_file":"fee.ts","target_line":1,"result":"total",
                     "bindings":[{"input":"amount","parameter":"net"}]},
                    {"owner":"bill","kind":"call","name":"store","line":3,"target_file":"db.ts","target_line":1,
                     "bindings":[{"input":"total","parameter":"charge","source_line":2}]}
                ]),
            ),
            (
                "fee.ts",
                "price",
                json!([
                    {"owner":"price","kind":"call","name":"store","line":3,"target_file":"db.ts","target_line":1,
                     "bindings":[{"input":"net","parameter":"charge","forwarded":true},{"input":"net","parameter":"unrelated"}]}
                ]),
            ),
            ("db.ts", "store", json!([])),
        ];
        for (file, name, facts) in cases {
            fs::write(root.join(file), name)?;
            let doc = json!({"schema":SCHEMA,"sha256":digest(name.as_bytes()),"path":file,
                "language":"typescript","analyzer":"TypeScript","lines":4,
                "symbols":[{"name":name,"kind":"function","line":1,"end":4}],
                "edges":[],"facts":facts});
            publish(&artifact(root, file, "json"), &serde_json::to_vec(&doc)?)?;
        }
        Ok(())
    }

    #[test]
    fn structured_rows_hide_changed_destinations() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        sample(root)?;
        let view = View {
            symbol: Some("bill".into()),
            ..View::default()
        };
        fs::write(root.join("fee.ts"), "updated")?;
        let report = view.evidence(root, Some("sale.ts"), false)?;
        assert!(report.incomplete);
        assert_eq!(report.rows.len(), 1);
        assert_eq!(report.rows[0].to.as_ref().unwrap().file, "db.ts");
        Ok(())
    }

    #[test]
    fn transformations_follow_bound_inputs_and_stop_at_unproven_origins() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        sample(root)?;
        let path = artifact(root, "fee.ts", "json");
        let mut doc: serde_json::Value = serde_json::from_slice(&fs::read(&path)?)?;
        doc["facts"] = json!([
            {"owner":"price","kind":"call","name":"store","line":3,"target_file":"db.ts","target_line":1,
             "bindings":[{"input":"total","parameter":"charge","derivations":[
                {"input":"net","output":"copy","operation":"copy","line":1,"forwarded":true},
                {"input":"copy","output":"total","operation":"*","line":2}]}]},
            {"owner":"price","kind":"return","name":"total","line":4,
             "bindings":[{"input":"total","parameter":"return","derivations":[
                {"input":"net","output":"total","operation":"*","line":2,"forwarded":true}]}]},
            {"owner":"price","kind":"error","name":"catch","line":4,"detail":"PriceError"}
        ]);
        publish(&path, &serde_json::to_vec(&doc)?)?;
        let view = View {
            symbol: Some("bill".into()),
            value: Some("amount".into()),
            depth: 2,
            budget: 3000,
            ..View::default()
        };
        let trace = || document(root, "sale.ts", false, &view).unwrap();
        let result = trace();
        for expected in [
            "net → copy",
            "copy → total",
            "total → store.charge",
            "total → return",
            "операция *",
        ] {
            assert!(result.contains(expected), "{expected} missing in {result}");
        }
        assert!(!result.contains("net → store.charge"));
        let mut focus = View {
            symbol: Some("price".into()),
            value: Some("copy".into()),
            ..view.clone()
        };
        let part = document(root, "fee.ts", false, &focus)?;
        assert!(part.contains("copy → total") && !part.contains("net → copy"));
        focus.value = None;
        let scenario = document(root, "fee.ts", false, &focus)?;
        assert!(
            scenario.contains("PriceError") && scenario.contains("copy → total"),
            "{scenario}"
        );
        doc["facts"][0]["bindings"][0]["derivations"][0]["forwarded"] = false.into();
        publish(&path, &serde_json::to_vec(&doc)?)?;
        assert!(!trace().contains("store.charge"));
        Ok(())
    }

    #[test]
    fn simple_locals_are_opt_in_and_never_cross_branches() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let view = View {
            symbol: Some("bill".into()),
            value: Some("raw".into()),
            depth: 2,
            budget: 2000,
            include_inferred: true,
            ..View::default()
        };
        for (lang, head, body, sig) in [
            (
                "python",
                "def bill(raw):",
                "copy = raw\n    net = copy * 2",
                "(charge)",
            ),
            (
                "rust",
                "fn bill(raw: i32) {",
                "let copy = raw;\n    let net = copy * 2;",
                "(charge: i32)",
            ),
            (
                "go",
                "func bill(raw int) {",
                "copy := raw\n    net := copy * 2",
                "(charge int)",
            ),
        ] {
            for (snippet, expected) in [
                (body, true),
                ("if raw:\n        net = raw", false),
                ("net = raw\n    net = other", false),
            ] {
                let src = format!("{head}\n    {snippet}\n    store(net)\n\nstore");
                fs::write(root.join("test.src"), &src)?;
                let doc = json!({"schema":SCHEMA,"sha256":digest(src.as_bytes()),"path":"test.src",
                    "language":lang,"analyzer":"Tree-sitter","lines":6,
                    "symbols":[{"name":"bill","kind":"function","line":1,"end":4},
                    {"name":"store","kind":"function","line":6,"end":6,"signature":sig}],
                    "edges":[{"from":{"file":"test.src","name":"bill","line":1},"to":{"file":"test.src","name":"store","line":6},
                    "kind":"calls","line":4,"arguments":"net","result":"","provenance":"indexed"}]});
                publish(
                    &artifact(root, "test.src", "json"),
                    &serde_json::to_vec(&doc)?,
                )?;
                let result = document(root, "test.src", false, &view)?;
                assert_eq!(
                    result.contains("net → store.charge"),
                    expected,
                    "{lang} {result}"
                );
                if expected {
                    assert!(
                        result.contains("raw → copy")
                            && result.contains("copy → net")
                            && result.contains(" · inferred")
                    );
                    let strict = View {
                        include_inferred: false,
                        ..view.clone()
                    };
                    assert!(!document(root, "test.src", false, &strict)?.contains("store.charge"));
                }
            }
        }
        Ok(())
    }

    #[test]
    fn inferred_second_hop_requires_an_unmodified_parameter() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let view = View {
            symbol: Some("outer".into()),
            value: Some("raw".into()),
            depth: 2,
            budget: 2000,
            include_inferred: true,
            ..View::default()
        };
        for (prefix, expected) in [
            ("copy = x", true),
            ("x = replacement", false),
            ("if ok: x = raw", false),
        ] {
            let src = format!(
                "def outer(raw):\n    return inner(raw)\ndef inner(x):\n    {prefix}\n    return save(x)\ndef save(amount): pass"
            );
            fs::write(root.join("shop.py"), &src)?;
            let doc = json!({"schema":SCHEMA,"sha256":digest(src.as_bytes()),"path":"shop.py",
                "language":"python","analyzer":"Tree-sitter","lines":6,"symbols":[
                {"name":"outer","kind":"function","line":1,"end":2},
                {"name":"inner","kind":"function","line":3,"end":5,"signature":"(x)"},
                {"name":"save","kind":"function","line":6,"end":6,"signature":"(amount)"}],
                "edges":[{"from":{"file":"shop.py","name":"outer","line":1},"to":{"file":"shop.py","name":"inner","line":3},
                    "kind":"calls","line":2,"arguments":"raw","result":"return","provenance":"indexed"},
                    {"from":{"file":"shop.py","name":"inner","line":3},"to":{"file":"shop.py","name":"save","line":6},
                    "kind":"calls","line":5,"arguments":"x","result":"return","provenance":"indexed"}]});
            publish(
                &artifact(root, "shop.py", "json"),
                &serde_json::to_vec(&doc)?,
            )?;
            let result = document(root, "shop.py", false, &view)?;
            assert!(result.contains("inner.x"));
            assert_eq!(
                result.contains("save.amount"),
                expected,
                "{prefix} {result}"
            );
        }
        Ok(())
    }

    #[test]
    fn trace_only_passes_bound_parameters_and_resolved_results() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        sample(root)?;
        let mut view = View {
            symbol: Some("bill".into()),
            value: Some("amount".into()),
            depth: 2,
            budget: 3000,
            ..View::default()
        };
        let trace = |v: &View| document(root, "sale.ts", false, v).unwrap();
        let text = trace(&view);
        assert!(
            text.contains("amount → price.net") && text.contains("net → store.charge"),
            "{text}"
        );
        assert!(!text.contains("unrelated") && !text.contains("total → store.charge"));
        view.depth = 1;
        assert!(!trace(&view).contains("net → store.charge"));
        view.value = Some("total".into());
        view.depth = 3;
        let result = trace(&view);
        assert!(
            result.contains("price → total") && result.contains("total → store.charge"),
            "{result}"
        );
        assert!(result.contains("результат L2"));
        fs::write(root.join("fee.ts"), "new price")?;
        assert!(!trace(&view).contains("price → total"));
        assert!(!trace(&view).contains("результат L2"));
        view.value = Some("missing".into());
        assert!(!trace(&view).contains("store.charge"));
        Ok(())
    }
}

#[derive(Clone, Default)]
pub(crate) struct View {
    pub symbol: Option<String>,
    pub value: Option<String>,
    pub line: Option<u32>,
    pub depth: u8,
    pub include_tests: bool,
    pub include_inferred: bool,
    pub semantic: bool,
    pub budget: usize,
}

type Cache = BTreeMap<PathBuf, (SystemTime, u64, Arc<Card>)>;

// A large JSON card can exceed 1 MB. Keep a small set of decoded cards; always
// check the publication stamp and verify the source hash before serving one.
pub(super) fn cached(root: &Path, file: &str) -> Option<Arc<Card>> {
    static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();
    let path = artifact(root, file, "json");
    if !plain(root, &path) {
        return None;
    }
    let stat = fs::metadata(&path).ok()?;
    let time = stat.modified().ok()?;
    let cache = CACHE.get_or_init(Default::default);
    if let Some((modified, len, card)) = cache.lock().ok()?.get(&path)
        && *modified == time
        && *len == stat.len()
    {
        return Some(card.clone());
    }
    let card = Arc::new(existing(root, file)?);
    let mut store = cache.lock().ok()?;
    if store.len() >= 24 {
        store.pop_first();
    }
    store.insert(path, (time, stat.len(), card.clone()));
    Some(card)
}

pub(super) fn current(root: &Path, file: &str) -> Option<Arc<Card>> {
    let card = cached(root, file)?;
    (card.schema == SCHEMA
        && plain(root, &root.join(file))
        && fs::read(root.join(file)).is_ok_and(|src| digest(&src) == card.sha256))
    .then_some(card)
}

pub(super) fn short(name: &str) -> &str {
    name.rsplit("::").next().unwrap_or(name)
}

#[test]
fn repeated_calls_do_not_exchange_values_and_filters_are_explicit() {
    let mut card: Card = serde_json::from_value(serde_json::json!({
        "path":"src/store.cs","language":"csharp","sha256":"x","lines":4,"symbols":[],
        "edges":[{"from":{"file":"src/store.cs","name":"Sale","line":1},
        "to":{"file":"src/price.cs","name":"Rates::Price","line":7},
        "kind":"calls","line":3,"arguments":"left","result":"first","provenance":"indexed"},
        {"from":{"file":"src/store.cs","name":"Sale","line":1},
        "to":{"file":"src/price.cs","name":"Rates::Tax","line":7},
        "kind":"calls","line":3,"arguments":"","result":"","provenance":"indexed"}]
    }))
    .unwrap();
    let fact = |a: &str| Fact {
        line: 3,
        kind: "call".into(),
        name: "Rates.Price".into(),
        target_file: "src/price.cs".into(),
        target_line: 7,
        arguments: a.into(),
        ..Fact::default()
    };
    let mut tax = fact("base");
    tax.name = "Rates.Tax".into();
    tax.result = "net".into();
    card.enrich("Roslyn", vec![fact("left"), fact("right"), tax]);
    assert_eq!(card.edges[1].arguments, "base");
    assert_eq!(card.edges[1].result, "net");
    let e = &mut card.edges[0];
    assert_eq!(e.arguments, "");
    assert_eq!(e.result, "");
    assert!(View::default().visible(e));
    e.provenance = "heuristic".into();
    assert!(!View::default().visible(e));
    e.test = true;
    assert!(
        !View {
            include_inferred: true,
            ..View::default()
        }
        .visible(e)
    );
    assert!(
        View {
            include_tests: true,
            include_inferred: true,
            ..View::default()
        }
        .visible(e)
    );
}

impl Edge {
    pub(super) fn caption(&self) -> String {
        format!(
            "{} · {}{}",
            self.kind,
            self.provenance,
            if self.test { " · test" } else { "" }
        )
    }
}

impl Fact {
    fn describe(&self) -> String {
        let args = if self.arguments.is_empty() {
            String::new()
        } else {
            format!("({})", self.arguments)
        };
        let result = if self.result.is_empty() {
            String::new()
        } else {
            format!(" → {}", self.result)
        };
        let location = if self.target_file.is_empty() {
            String::new()
        } else {
            format!(" · {}:{}", self.target_file, self.target_line)
        };
        let detail = if self.detail.is_empty() || self.detail == self.name {
            String::new()
        } else {
            format!(" · {}", self.detail)
        };
        format!(
            "L{} · {} · {}{args}{result}{detail}{location}",
            self.line, self.kind, self.name
        )
    }
}

impl Card {
    pub(super) fn enrich(&mut self, engine: &str, facts: Vec<Fact>) {
        self.analyzer = engine.to_owned();
        let mut calls = BTreeMap::new();
        for f in facts
            .iter()
            .filter(|f| f.kind == "call" && !f.target_file.is_empty())
        {
            let name = f.name.rsplit('.').next().unwrap_or_default();
            calls
                .entry((f.line, f.target_file.as_str(), f.target_line, name))
                .and_modify(|v| *v = None)
                .or_insert(Some(f));
        }
        for edge in &mut self.edges {
            if edge.from.file == self.path
                && edge.kind == "calls"
                && edge.provenance != "heuristic"
                && let Some(site) = calls.get(&(
                    edge.line.unwrap_or_default(),
                    edge.to.file.as_str(),
                    edge.to.line,
                    short(&edge.to.name),
                ))
            {
                if let Some(f) = site {
                    edge.span = f.span;
                    edge.provenance = engine.to_owned();
                    edge.arguments.clone_from(&f.arguments);
                    edge.result.clone_from(&f.result);
                } else {
                    // The line-level transfer can pick one of several differently spaced calls.
                    edge.arguments.clear();
                    edge.result.clear();
                }
            }
        }
        self.facts = facts;
    }

    pub(super) fn write_facts(&self, md: &mut String) {
        if self.facts.is_empty() {
            return;
        }
        let _ = writeln!(md, "\n## Сценарии · {}\n", self.analyzer);
        let mut last = "";
        for f in &self.facts {
            if f.owner != last {
                let _ = writeln!(md, "\n### `{}`\n", f.owner);
                last = &f.owner;
            }
            let _ = writeln!(md, "- {}", f.describe());
            for binding in &f.bindings {
                for step in &binding.derivations {
                    let _ = writeln!(md, "  - {step}");
                }
                let _ = writeln!(md, "  - `{} → {}`", binding.input, binding.parameter);
            }
        }
    }

    pub(super) fn select<'a>(
        &'a self,
        view: &View,
    ) -> std::result::Result<Option<&'a Symbol>, String> {
        let Some(name) = &view.symbol else {
            return Ok(None);
        };
        let candidates: Vec<_> = self
            .symbols
            .iter()
            .filter(|s| {
                (s.name == *name || short(&s.name) == name)
                    && view.line.is_none_or(|line| s.line == line)
            })
            .collect();
        match candidates.as_slice() {
            [s] => Ok(Some(s)),
            [] => Err(format!("Символ {name} не найден в {}", self.path)),
            _ => Err(format!(
                "Уточните line для {name} · {:?}",
                candidates.iter().map(|s| s.line).collect::<Vec<_>>()
            )),
        }
    }
}

impl View {
    pub(crate) fn slice_report(
        &self,
        root: &Path,
        file: &str,
    ) -> std::result::Result<Report, String> {
        let symbol = self.symbol.as_deref().ok_or("Укажите символ функции.")?;
        let file = file.replace('\\', "/");
        let publication = || architecture::publication(root).map_err(|e| e.to_string());
        let generation = publication()?;
        if generation.0 {
            return Err("Index is publishing. Retry after refresh.".into());
        }
        let mut data = super::slice::analyze(root, &file, symbol, self.line, self.value.as_deref())
            .map_err(|e| e.to_string())?;
        if publication()? != generation {
            return Err("Index changed during slice analysis. Retry after refresh.".into());
        }
        let mut report = Report {
            incomplete: data["incomplete"] == true,
            ..Report::default()
        };
        let paths = data["paths"].take();
        let gaps = data["gaps"].take();
        let summary = data.as_object_mut().ok_or("Invalid slice")?;
        summary.remove("paths");
        summary.remove("gaps");
        // Cache warmth changes between pages and must not invalidate cursors.
        summary.remove("cache_hits");
        summary.insert("generation".into(), json!(generation.1));
        summary.insert("analysis_scope".into(), json!("project_index"));
        report.rows.push(
            Row::new(
                "slice_summary",
                &file,
                data["declaration"]
                    .as_u64()
                    .ok_or("Missing slice declaration")? as u32,
                symbol.into(),
                "static",
                0,
            )
            .data(data),
        );
        for (kind, items) in [("slice_path", paths), ("slice_gap", gaps)] {
            if let serde_json::Value::Array(items) = items {
                for item in items {
                    let path = item["file"].as_str().unwrap_or(&file);
                    let line = item["line"].as_u64().unwrap_or(1) as u32;
                    let label = item["target"]
                        .as_str()
                        .or_else(|| item["reason"].as_str())
                        .unwrap_or(symbol);
                    report
                        .rows
                        .push(Row::new(kind, path, line, label.into(), "static", 1).data(item));
                }
            }
        }
        Ok(report)
    }

    pub(crate) fn control(&self, root: &Path, file: &str) -> std::result::Result<Report, String> {
        let card = ready(root, file, true)?;
        let file = card.path.as_str();
        let method = card.select(self)?.ok_or("Укажите символ функции.")?;
        let source = fs::read_to_string(root.join(file)).map_err(|e| e.to_string())?;
        if digest(source.as_bytes()) != card.sha256 {
            return Err("Файл изменился. Дождитесь переиндексации.".into());
        }
        let Some(graph) = crate::control::analyze(file, &source, method.line, short(&method.name))
        else {
            if card.language != "razor"
                || !matches!(method.kind.as_str(), "method" | "function" | "constructor")
            {
                return Err("Нет однозначной функции для анализа потока управления.".into());
            }
            let reason = "Razor control flow is unsupported without a source AST";
            let gap = Row::new(
                "control_gap",
                file,
                method.line,
                format!("{} · {reason}", method.name),
                "static",
                0,
            )
            .data(json!({"symbol":method.name,"reason":reason,"hint":"slice"}));
            return Ok(Report {
                rows: vec![gap],
                incomplete: true,
                ..Report::default()
            });
        };
        let mut data = graph.report(self.value.as_deref());
        let mut report = Report {
            incomplete: data["incomplete"] == true,
            ..Report::default()
        };
        let mut exits =
            architecture::function_exits(file, &source, method.line, short(&method.name));
        report.incomplete |= exits.len() > 128;
        exits.truncate(128);
        data["exits"] = json!(exits);
        let mut handlers = error_paths::handlers(file, &source, method.line, short(&method.name));
        report.incomplete |= handlers.len() > 128;
        handlers.truncate(128);
        data["handlers"] = serde_json::Value::Array(handlers);
        for (collection, kind) in [
            ("blocks", "block"),
            ("versions", "version"),
            ("uses", "use"),
            ("exits", "exit"),
            ("handlers", "handler_candidate"),
        ] {
            for (i, item) in data[collection]
                .as_array_mut()
                .into_iter()
                .flatten()
                .enumerate()
            {
                if kind == "block" {
                    item["block"] = json!(i);
                }
                let at = item["line"].as_u64().unwrap_or(method.line as u64) as u32;
                let label = format!(
                    "{} · {kind} · {}",
                    method.name,
                    item["name"]
                        .as_str()
                        .or(item["kind"].as_str())
                        .unwrap_or_default()
                );
                report
                    .rows
                    .push(Row::new(kind, file, at, label, "static", 0).data(item.take()));
            }
        }
        Ok(report)
    }

    pub(crate) fn evidence(
        &self,
        root: &Path,
        file: Option<&str>,
        backward: bool,
    ) -> std::result::Result<Report, String> {
        let Some(file) = file else {
            let symbol = self
                .symbol
                .as_deref()
                .ok_or("Для структурированного поиска укажите symbol или file.")?;
            return self.definitions(root, symbol).map_err(|e| e.to_string());
        };
        let card = ready(root, file, true)?;
        let method = card.select(self)?;
        if let (Some(method), Some(value)) = (method, &self.value) {
            if backward {
                return Ok(reverse::trace(root, &card, method, value, self));
            }
            return Ok(values::evidence(root, self, &card, method, value));
        }
        let mut report = Report::default();
        let relevant = |ep: &Endpoint| {
            ep.file == card.path && method.is_none_or(|s| s.name == ep.name && s.line == ep.line)
        };
        for e in card
            .edges
            .iter()
            .filter(|e| self.visible(e) && (relevant(&e.from) || relevant(&e.to)))
        {
            let row=Row::new(&e.kind,&e.from.file,e.line.unwrap_or(e.from.line),
                format!("{} → {}",e.from.name,e.to.name),&e.provenance,1)
                .to(&e.to.file,e.to.line)
                .data(json!({"from":e.from.name,"to":e.to.name,"arguments":e.arguments,"result":e.result,"test":e.test}));
            report.rows.push(row);
        }
        if let Some(s) = method {
            for f in card.facts.iter().filter(|f| {
                f.owner == short(&s.name)
                    && (s.line..=s.end).contains(&f.line)
                    && (self.include_tests || !is_test(&f.target_file))
            }) {
                let mut data =
                    json!({"owner":s.name,"bindings":f.bindings,"sinks":f.sinks,"detail":f.detail});
                if matches!(f.kind.as_str(), "call" | "unknown_call") {
                    if let Some(pair) = &f.replacement {
                        data["replacement"] = pair.evidence(f.line);
                    }
                    if let Some(span) = f.span {
                        data["span"] = json!(span);
                    }
                    if !f.symbol_id.is_empty() {
                        data["symbol_id"] = json!(f.symbol_id);
                    }
                    if !f.argument_parameters.is_empty() {
                        data["argument_parameters"] = json!(f.argument_parameters);
                    }
                }
                let mut row = Row::new(
                    &f.kind,
                    &card.path,
                    f.line,
                    format!("{} · {} {}", f.kind, f.name, f.detail),
                    &card.analyzer,
                    1,
                )
                .data(data);
                if !f.target_file.is_empty() {
                    row = row.to(&f.target_file, f.target_line);
                }
                report.rows.push(row);
            }
        }
        let mut verified = BTreeMap::new();
        let mut fresh = |file: &str| {
            file == card.path
                || *verified
                    .entry(file.to_string())
                    .or_insert_with(|| current(root, file).is_some())
        };
        let before = report.rows.len();
        report
            .rows
            .retain(|row| fresh(&row.file) && row.to.as_ref().is_none_or(|t| fresh(&t.file)));
        report.incomplete = before != report.rows.len();
        if report.rows.is_empty() {
            report.rows.push(
                Row::new(
                    "source",
                    &card.path,
                    method.map_or(1, |s| s.line),
                    method.map_or_else(|| card.path.clone(), |s| s.name.clone()),
                    &card.analyzer,
                    0,
                )
                .data(json!({"sha256":card.sha256,"language":card.language})),
            );
        }
        Ok(report)
    }

    fn definitions(&self, root: &Path, symbol: &str) -> Result<Report> {
        let db =
            Connection::open_with_flags(root.join(crate::DB), OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let mut q = db.prepare(
            "SELECT n.file_path,n.start_line,n.qualified_name,n.kind,f.content_hash
          FROM nodes n JOIN files f ON f.path=n.file_path WHERE n.name=?1 AND f.generated=0
          AND n.kind NOT IN ('file','import') ORDER BY n.file_path,n.start_line LIMIT 513",
        )?;
        let mut rows = q.query([symbol])?;
        let mut report = Report::default();
        let mut count = 0;
        while let Some(r) = rows.next()? {
            count += 1;
            if count > 512 {
                report.incomplete = true;
                break;
            }
            let file: String = r.get(0)?;
            if !self.include_tests && is_test(&file) {
                continue;
            }
            let path = root.join(&file);
            let hash: String = r.get(4)?;
            if !plain(root, &path) || !fs::read(path).is_ok_and(|b| digest(&b) == hash) {
                report.incomplete = true;
                continue;
            }
            report.rows.push(
                Row::new(
                    &r.get::<_, String>(3)?,
                    &file,
                    r.get(1)?,
                    r.get(2)?,
                    "indexed",
                    1,
                )
                .data(json!({"sha256":hash})),
            );
        }
        Ok(report)
    }

    fn visible(&self, e: &Edge) -> bool {
        (self.include_tests || !e.test) && (self.include_inferred || e.provenance != "heuristic")
    }

    pub(super) fn render(
        &self,
        root: &Path,
        card: &Arc<Card>,
    ) -> std::result::Result<String, String> {
        if card.language == "text-only" && self.symbol.is_none() {
            return Ok(card.markdown());
        }
        let method = card.select(self)?;
        let mut output = format!("# {} · {} · {}\n", card.path, card.language, card.analyzer);
        if let Some(s) = method {
            let _ = writeln!(
                output,
                "## Сценарий `{}` L{}–{} · {}",
                s.name,
                s.line,
                s.end,
                s.signature.as_deref().unwrap_or("")
            );
            if let Some(value) = &self.value {
                output.push_str(&values::render(root, self, card, s, value));
                return Ok(output);
            }
        }
        let relevant = |end: &Endpoint| {
            end.file == card.path && method.is_none_or(|s| end.name == s.name && end.line == s.line)
        };
        let mut calls: Vec<_> = card
            .edges
            .iter()
            .filter(|e| self.visible(e) && (relevant(&e.from) || relevant(&e.to)))
            .collect();
        calls.sort_by_key(|e| (e.kind != "calls", !relevant(&e.from), e.line));
        let hidden = card
            .edges
            .iter()
            .filter(|e| !self.visible(e) && (relevant(&e.from) || relevant(&e.to)))
            .count();
        let _ = writeln!(
            output,
            "Связей {} · скрыто {} · SHA-256 `{}`",
            calls.len(),
            hidden,
            card.sha256
        );
        let mut diagram = String::from("```mermaid\nflowchart LR\n");
        let mut ids = BTreeMap::new();
        for edge in calls.iter().take(6) {
            let mut id = |ep: &Endpoint| {
                let next = ids.len();
                *ids.entry((ep.file.clone(), ep.name.clone(), ep.line))
                    .or_insert(next)
            };
            let (a, b) = (id(&edge.from), id(&edge.to));
            let row = format!(
                " n{a}[\"{} L{}\"] -->|{}| n{b}[\"{} L{}\"]\n",
                label(short(&edge.from.name)),
                edge.from.line,
                edge.caption(),
                label(short(&edge.to.name)),
                edge.to.line
            );
            if output.len() + diagram.len() + row.len() + 5 > self.budget.min(1250) {
                break;
            }
            diagram.push_str(&row);
        }
        if diagram.contains("-->") {
            output.push_str(&diagram);
            output.push_str("```\n");
        }
        if let Some(s) = method {
            let name = short(&s.name);
            if self.semantic && card.language == "rust" {
                let facts = crate::rust_lsp::analyze(root, &card.path, name, s.line)
                    .map_err(|e| e.to_string())?;
                let facts: Vec<_> = facts
                    .into_iter()
                    .filter(|f| self.include_tests || !is_test(&f.target_file))
                    .collect();
                let _ = writeln!(output, "rust-analyzer · {} связей", facts.len());
                for f in facts {
                    let _ = writeln!(output, "- {}", f.describe());
                }
            }
            for e in calls.iter().filter(|e| relevant(&e.to)).take(5) {
                let _ = writeln!(
                    output,
                    "Вход · {} · {}:{} · {}",
                    e.from.name,
                    e.from.file,
                    e.line.unwrap_or(e.from.line),
                    e.caption()
                );
            }
            let facts: Vec<_> = card
                .facts
                .iter()
                .filter(|f| {
                    f.owner == name
                        && (s.line..=s.end).contains(&f.line)
                        && (self.include_tests || !is_test(&f.target_file))
                })
                .collect();
            let owners: BTreeSet<_> = facts
                .iter()
                .filter(|f| matches!(f.kind.as_str(), "write" | "event"))
                .filter_map(|f| f.name.split_once('.').map(|v| v.0))
                .collect();
            if !owners.is_empty() {
                let _ = writeln!(
                    output,
                    "Изменяемые объекты · {}",
                    owners.into_iter().collect::<Vec<_>>().join(", ")
                );
            }
            let mut steps: Vec<&Fact> = Vec::new();
            for (kinds, limit) in [
                (&["error", "write", "event", "storage", "return"][..], 12),
                (&["guard"][..], 4),
                (&["call", "unknown_call"][..], 7),
                (&["read"][..], 4),
            ] {
                steps.extend(
                    facts
                        .iter()
                        .filter(|f| kinds.contains(&f.kind.as_str()))
                        .take(limit),
                );
            }
            steps.sort_by_key(|f| f.line);
            for f in steps {
                let _ = writeln!(output, "- {}", f.describe());
                for step in f.bindings.iter().flat_map(|b| &b.derivations) {
                    let _ = writeln!(output, "  - {step}");
                }
            }
        }
        let mut queue = std::collections::VecDeque::new();
        for edge in calls.iter().filter(|e| relevant(&e.from)).take(12) {
            let args = if edge.arguments.is_empty() {
                String::new()
            } else {
                format!("({})", edge.arguments)
            };
            let result = if edge.result.is_empty() {
                String::new()
            } else {
                format!(" → {}", edge.result)
            };
            let _ = writeln!(
                output,
                "L{} · {} → {}{args}{result} · {}:{}",
                edge.line.unwrap_or(edge.from.line),
                edge.caption(),
                edge.to.name,
                edge.to.file,
                edge.to.line
            );
            if edge.kind == "calls" {
                queue.push_back((&edge.to.file, &edge.to.name, edge.to.line));
            }
        }
        if method.is_none() {
            for s in &card.symbols {
                if output.len() >= self.budget {
                    break;
                }
                let _ = writeln!(output, "- L{} {} {}", s.line, s.kind, s.name);
            }
        } else if self.depth > 1 {
            let mut seen = BTreeSet::new();
            let mut frontier: Vec<_> = queue
                .into_iter()
                .map(|(f, n, l)| (f.clone(), n.clone(), l))
                .collect();
            for level in 2..=self.depth {
                for (file, name, line) in std::mem::take(&mut frontier) {
                    if output.len() >= self.budget || seen.len() >= 12 {
                        break;
                    }
                    if !seen.insert((file.clone(), name.clone(), line)) {
                        continue;
                    }
                    let Some(next) = current(root, &file) else {
                        continue;
                    };
                    for edge in next
                        .edges
                        .iter()
                        .filter(|e| {
                            e.from.file == file
                                && e.from.name == name
                                && e.from.line == line
                                && e.kind == "calls"
                                && self.visible(e)
                        })
                        .take(5)
                    {
                        let _ = writeln!(
                            output,
                            "↳ {level} · {} → {} · {}:{} · {}",
                            short(&name),
                            edge.to.name,
                            edge.to.file,
                            edge.to.line,
                            edge.caption()
                        );
                        frontier.push((edge.to.file.clone(), edge.to.name.clone(), edge.to.line));
                    }
                }
            }
        }
        Ok(output)
    }
}
