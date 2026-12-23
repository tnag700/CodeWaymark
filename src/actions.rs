//! A reader never starts an adapter. Requests join the file event queue of
//! the lease holder, which exclusively owns the corresponding compilation.
use super::*;
use crate::{
    report::Row,
    semantic::{Analyzers, Method},
};
use architecture::scenarios::ScenarioQuery;
use rmcp::schemars;
use serde_json::{Value, json};
use std::sync::{LazyLock, Mutex};

#[path = "actions/search.rs"]
mod search;
pub(crate) use search::search_control;

type Reply = std::result::Result<Value, String>;
pub(super) enum Event {
    Changed(notify::Result<notify::Event>),
    Method(Method, mpsc::SyncSender<Reply>),
}

static OWNERS: LazyLock<Mutex<BTreeMap<PathBuf, mpsc::Sender<Event>>>> =
    LazyLock::new(Mutex::default);

pub(super) struct Owner(PathBuf);

pub(super) fn register(root: &Path, tx: mpsc::Sender<Event>) -> Owner {
    let path = root.canonicalize().unwrap_or_else(|_| root.to_owned());
    OWNERS.lock().unwrap().insert(path.clone(), tx);
    Owner(path)
}

impl Drop for Owner {
    fn drop(&mut self) {
        OWNERS.lock().unwrap().remove(&self.0);
    }
}

fn gap(reason: &str) -> Value {
    json!({"status":"semantic_gap","reason":reason})
}

pub(super) fn request(root: &Path, method: &Method) -> Result<Value> {
    let key = root.canonicalize()?;
    let Some(owner) = OWNERS.lock().unwrap().get(&key).cloned() else {
        return Ok(gap("owner_unavailable"));
    };
    let (send, receive) = mpsc::sync_channel(1);
    if owner.send(Event::Method(method.clone(), send)).is_err() {
        return Ok(gap("owner_unavailable"));
    }
    match receive.recv_timeout(Duration::from_secs(40)) {
        Ok(reply) => Ok(reply?),
        Err(_) => Ok(gap("owner_timeout")),
    }
}

pub(super) fn graph(
    root: &Path,
    analyzers: &mut Analyzers,
    inputs: &BTreeMap<String, String>,
    method: &Method,
) -> Result<Value> {
    let current = || -> Result<bool> {
        let (pending, generation) = architecture::publication(root)?;
        Ok(!pending
            && generation.as_ref() == Some(&method.generation)
            && inputs.get(&method.file) == Some(&method.sha256)
            && &index::roslyn_inputs(root)? == inputs)
    };
    if !current()? {
        return Err("Исходники изменились перед запросом графа.".into());
    }
    let mut reply = analyzers.method_cfg(root, inputs, method);
    if !current()? {
        return Err("Исходники изменились во время анализа.".into());
    }
    reply["inputs_sha256"] = json!(digest(&serde_json::to_vec(inputs)?));
    Ok(reply)
}

#[derive(Clone, Deserialize, Serialize, rmcp::schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Selector {
    /// Invocation name (Enqueue, append) or an explicit C# return or throw keyword.
    pub name: String,
    /// Optional one-based source line of the call identifier.
    pub line: Option<u32>,
    /// Optional one-based UTF-16 column of its first letter. Requires line.
    pub column: Option<u32>,
    /// Optional expected SHA-256 of the entire source. A mismatch rejects the request.
    pub sha256: Option<String>,
    /// Set false for a capability-off control. Default true.
    pub enabled: Option<bool>,
}

impl Selector {
    pub(super) fn validate(&self) -> std::result::Result<(), String> {
        if self.name.is_empty()
            || self.name.len() > 128
            || !self.name.chars().all(|c| c == '_' || c.is_alphanumeric())
            || self.line == Some(0)
            || self.column == Some(0)
            || (self.column.is_some() && self.line.is_none())
            || self
                .sha256
                .as_ref()
                .is_some_and(|s| s.len() != 64 || !s.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Err("Проверьте имя действия, строку, столбец UTF-16 и SHA-256.".into());
        }
        Ok(())
    }
}

struct Site {
    span: [usize; 2],
    offset: usize,
    line: u32,
}

fn select(
    card: &Card,
    decl: &Symbol,
    selector: &Selector,
    source: &str,
) -> std::result::Result<Site, &'static str> {
    let mut result = None;
    visit_sites(card, selector, source, |method, name| {
        if !belongs_to(method, decl, source) {
            return Ok(());
        }
        if result.is_some() {
            return Err("ambiguous");
        }
        if method.has_error() {
            return Err("syntax_error");
        }
        let utf16 = |b| source[..b].encode_utf16().count();
        result = Some(Site {
            span: [utf16(method.start_byte()), utf16(method.end_byte())],
            offset: utf16(name.start_byte()),
            line: name.start_position().row as u32 + 1,
        });
        Ok(())
    })?;
    result.ok_or("action_not_found")
}

fn belongs_to(method: tree_sitter::Node, decl: &Symbol, source: &str) -> bool {
    method.child_by_field_name("name").is_some_and(|id| {
        &source[id.byte_range()] == view::short(&decl.name)
            && (method.start_position().row as u32 + 1..=id.start_position().row as u32 + 1)
                .contains(&decl.line)
    })
}

fn visit_sites(
    card: &Card,
    selector: &Selector,
    source: &str,
    mut visit: impl FnMut(tree_sitter::Node, tree_sitter::Node) -> std::result::Result<(), &'static str>,
) -> std::result::Result<(), &'static str> {
    let tree = crate::syntax::tree(&card.language, source).ok_or("unsupported_language")?;
    let mut cursor = tree.walk();
    loop {
        let n = cursor.node();
        let candidate = match n.kind() {
            "return_statement" | "throw_statement" => n.child(0),
            "invocation_expression" | "call" => n.child_by_field_name("function").map(|target| {
                target
                    .child_by_field_name("name")
                    .or_else(|| target.child_by_field_name("attribute"))
                    .unwrap_or(target)
            }),
            _ => None,
        };
        if let Some(name) = candidate
            && source[name.byte_range()] == selector.name
        {
            let line = name.start_position().row as u32 + 1;
            let col = name.start_position().column;
            let column = source[name.start_byte() - col..name.start_byte()]
                .encode_utf16()
                .count() as u32
                + 1;
            let mut parent = n.parent();
            while let Some(p) = parent {
                if matches!(
                    p.kind(),
                    "method_declaration"
                        | "function_definition"
                        | "local_function_statement"
                        | "lambda"
                        | "lambda_expression"
                        | "anonymous_method_expression"
                ) {
                    break;
                }
                parent = p.parent();
            }
            if selector.line.is_none_or(|x| x == line)
                && selector.column.is_none_or(|x| x == column)
                && let Some(method) = parent
                && matches!(method.kind(), "method_declaration" | "function_definition")
            {
                visit(method, name)?;
            }
        }
        if cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return Ok(());
            }
        }
    }
}

#[derive(Clone)]
pub(crate) struct Prepared {
    pub row: Row,
    pub generation: String,
}

fn label(name: &str, data: &Value) -> String {
    if data["status"] == "independent" {
        return format!("{name} · ветви сходятся до действия");
    }
    if data["status"] != "ok" {
        return format!(
            "{name} · причина не установлена ({})",
            data["reason"].as_str().unwrap_or("semantic_gap")
        );
    }
    let test = data["condition"]["text"].as_str().unwrap_or_default();
    let scope = if data["scope"]["kind"] == "iteration" {
        "в текущей итерации"
    } else {
        "в методе"
    };
    let mut result = format!("{name} · {test} · {scope}");
    for branch in data["branches"].as_array().into_iter().flatten() {
        let outcome = if branch["current_iteration"] == true {
            "есть путь к действию"
        } else {
            "путь к действию исключён"
        };
        result.push_str(&format!(" · {} → {outcome}", branch["value"]));
    }
    result
}

fn evaluate(cfg: &Value, source: &str, action: &Selector, site: &Site) -> Value {
    let mut answer = if cfg["status"] == "ok" && cfg["diagnostics"]["method_errors"] == 0 {
        crate::control::dependence::explain(cfg, source, &action.name, site.offset)
    } else {
        let mut answer = gap(cfg["reason"].as_str().unwrap_or("invalid_graph"));
        if matches!(cfg["status"].as_str(), Some("limit" | "ambiguous")) {
            answer["status"] = cfg["status"].clone();
        }
        answer
    };
    for key in ["diagnostics", "roslyn", "inputs_sha256"] {
        if let Some(value) = cfg.get(key) {
            answer[key] = value.clone();
        }
    }
    if cfg["diagnostics"]["other_errors"].as_u64().unwrap_or(0) > 0 {
        answer["partial_compilation"] = json!(true);
    }
    answer
}

pub(super) fn prepare(
    q: &ScenarioQuery,
    fetch: &mut impl FnMut(&Method) -> Result<Value>,
) -> Result<Option<Prepared>> {
    let Some(action) = &q.action else {
        return Ok(None);
    };
    q.validate()?;
    let root = &q.project_path;
    let (pending, generation) = architecture::publication(root)?;
    let generation = generation
        .filter(|_| !pending)
        .ok_or("Индекс обновляется.")?;
    let card = view::current(root, &q.file).ok_or("Устаревший источник действия.")?;
    let mut candidates = card.symbols.iter().filter(|s| {
        matches!(s.kind.as_str(), "function" | "method")
            && (s.name == q.symbol || view::short(&s.name) == q.symbol)
            && q.line.is_none_or(|line| line == s.line)
    });
    let decl = candidates
        .next()
        .filter(|_| candidates.next().is_none())
        .ok_or("Укажите единственное объявление для действия.")?;
    let source = fs::read_to_string(root.join(&q.file))?;
    if digest(source.as_bytes()) != card.sha256
        || action
            .sha256
            .as_ref()
            .is_some_and(|s| !s.eq_ignore_ascii_case(&card.sha256))
    {
        return Err("stale action sha256".into());
    }
    let mut line = decl.line;
    let mut data = match select(&card, decl, action, &source) {
        _ if !matches!(card.language.as_str(), "csharp" | "python") => gap("unsupported_language"),
        Err("ambiguous") => json!({"status":"ambiguous","reason":"multiple_calls"}),
        Err(reason) => gap(reason),
        Ok(site) => {
            line = site.line;
            if action.enabled == Some(false) {
                gap("capability_disabled")
            } else if card.language == "python" {
                crate::control::python::explain(&source, &action.name, site.offset)
            } else if card.analyzer == "Roslyn" && !decl.symbol_id.is_empty() {
                let key = Method {
                    generation: generation.clone(),
                    file: q.file.clone(),
                    sha256: card.sha256.clone(),
                    symbol_id: decl.symbol_id.clone(),
                    span: site.span,
                };
                let cfg = fetch(&key)?;
                evaluate(&cfg, &source, action, &site)
            } else {
                gap("adapter_unavailable")
            }
        }
    };
    // The adapter can take several seconds. The editor may have saved
    // before the watcher has even started publishing another generation.
    let path = root.join(&q.file);
    if !plain(root, &path) || digest(&fs::read(path)?) != card.sha256 {
        return Err("stale action sha256".into());
    }
    data["schema"] = json!(1);
    data["sha256"] = json!(card.sha256);
    data["from"] = json!(decl.name);
    data["declaration"] = json!(decl.line);
    data["requested_action"] = json!(action.name);
    data["coordinates"] = json!("utf16_absolute_half_open");
    let row = slice::attach_control(&q.file, line, label(&action.name, &data), data);
    Ok(Some(Prepared { row, generation }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use architecture::scenarios::ScenarioQuery;

    fn selected(name: &str, line: Option<u32>, column: Option<u32>) -> Selector {
        Selector {
            name: name.into(),
            line,
            column,
            enabled: None,
            sha256: None,
        }
    }

    #[test]
    #[ignore = "requires the Roslyn adapter"]
    fn search33_action_rechecks_source_after_adapter_read() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let file = root.join("Policy.cs");
        fs::write(
            &file,
            "class Policy {\n int Pick(bool x) { if (x) return 1; return 2; }\n}",
        )?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        let query: ScenarioQuery = serde_json::from_value(json!({
            "project_path":root,"file":"Policy.cs","symbol":"Pick",
            "action":{"name":"return","line":2,"column":28},"include_outcomes":true,"behavior_version":2
        }))?;
        let mut called = false;
        let reply = prepare(&query, &mut |_| {
            called = true;
            fs::write(&file, "class Policy {}")?;
            Ok(gap("adapter_unavailable"))
        });
        assert!(called);
        assert!(
            reply.is_err(),
            "accepted an obsolete source after a concurrent save"
        );
        Ok(())
    }

    #[test]
    fn semantic32_control_selector_binds_the_exact_statement() {
        let card: Card = serde_json::from_value(
            json!({"language":"csharp","sha256":"s","path":"x.cs","lines":4,"edges":[],
            "symbols":[{"kind":"method","name":"C::Run","line":2,"signature":null}]}),
        )
        .unwrap();
        let source = "class C {\nint Run(bool stop) { /* 🧪 */ if (stop) throw new Exception();\n int Nested(){return 100;} return 2; } }";
        for (name, where_) in [
            ("throw", source.find("throw").unwrap()),
            ("return", source.rfind("return").unwrap()),
        ] {
            let site =
                select(&card, &card.symbols[0], &selected(name, None, None), source).unwrap();
            assert_eq!(site.offset, source[..where_].encode_utf16().count());
        }
    }

    #[test]
    fn semantic32_invalid_action_requests_are_not_ignored() {
        for action in [
            json!({"name":"Push","column":3}),
            json!({"name":"Push","line":0}),
            json!({"name":""}),
            json!({"name":"Push","sha256":"stale"}),
        ] {
            let query: ScenarioQuery =
                serde_json::from_value(json!({"project_path":"src","file":"a.cs",
                "symbol":"Run","action":action,"include_outcomes":true,"behavior_version":2}))
                .unwrap();
            assert!(query.validate().is_err());
        }
    }
}
