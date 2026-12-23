//! Read-only navigation, scoped to one published project and source version.
use super::*;
use crate::{rust_lsp, semantic};

#[derive(Deserialize, Serialize, schemars::JsonSchema, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Operation {
    Definition,
    References,
    Implementation,
    Type,
    Hover,
    Diagnostics,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub(crate) struct Query {
    /// Trusted absolute project root.
    pub project_path: PathBuf,
    /// Project-relative source file.
    file: String,
    operation: Operation,
    /// One-based line of the occurrence or declaration. Omit for file diagnostics.
    #[serde(default)]
    line: u32,
    /// One-based UTF-16 column on the identifier. Do not combine with symbol.
    column: Option<u32>,
    /// Exact declaration name for indexed references or implementations.
    symbol: Option<String>,
    /// Optional SHA-256 of the UTF-8 bytes including BOM and CRLF.
    sha256: Option<String>,
    #[serde(flatten)]
    page: Page,
}

type Answer<T> = std::result::Result<T, String>;

impl Query {
    pub(crate) fn validate(&self) -> Answer<()> {
        if self.file.trim().is_empty()
            || self.file.contains(':')
            || !Path::new(&self.file)
                .components()
                .all(|c| matches!(c, Component::Normal(_)))
        {
            return Err("Укажите файл относительно корня проекта.".into());
        }
        if self.operation == Operation::Diagnostics {
            if self.line != 0 || self.column.is_some() || self.symbol.is_some() {
                return Err("Для diagnostics укажите файл без позиции и символа.".into());
            }
            return Ok(());
        }
        if self.line == 0
            || self.column == Some(0)
            || self.column.is_some() == self.symbol.is_some()
            || self.symbol.as_ref().is_some_and(|s| s.trim().is_empty())
        {
            return Err(
                "Нужны line и один из параметров column или symbol. Нумерация с единицы.".into(),
            );
        }
        Ok(())
    }

    fn page(&self, engine: &str, sha: &str, status: &str, mut report: Report) -> Answer<Value> {
        let status = if status == "ok" && report.rows.is_empty() {
            "empty"
        } else {
            status
        };
        report.incomplete |= !matches!(status, "ok" | "empty");
        let meta = json!({"operation":self.operation,"engine":engine,"status":status,"sha256":sha});
        let key = json!([
            "navigate",
            self.file,
            self.line,
            self.column,
            self.symbol,
            meta
        ])
        .to_string();
        let mut options = self.page.clone();
        let budget = options.budget_tokens.unwrap_or(2000);
        options.budget_tokens =
            Some(budget.saturating_sub(meta.to_string().len().div_ceil(3) as u32));
        let mut page = report.page(&self.project_path, &key, &options, None)?;
        page.as_object_mut()
            .unwrap()
            .extend(meta.as_object().unwrap().clone());
        if page.to_string().len() > budget as usize * 3 {
            return Err("Увеличьте budget_tokens для ответа navigate.".into());
        }
        Ok(page)
    }
}

fn offset(text: &str, line: u32, column: u32) -> Option<u32> {
    let mut parts = text.split_inclusive('\n');
    let mut base = 0;
    for _ in 1..line {
        base += parts.next()?.encode_utf16().count();
    }
    let body = parts.next()?.trim_end_matches(['\r', '\n']);
    let mut position = 1;
    for c in body.chars() {
        if position == column {
            return Some(base as u32 + column - 1);
        }
        position += c.len_utf16() as u32;
    }
    None
}

pub(crate) fn run(mut q: Query) -> Answer<Value> {
    q.file = q.file.replace('\\', "/");
    let root = &q.project_path;
    let index = Index::load(root).map_err(|e| e.to_string())?;
    let mut report = Report::default();
    let graph = Snapshot::new(&index, root, true, &mut report)?;
    let engine = match semantic::language(&q.file) {
        _ if q.operation == Operation::Diagnostics => "Tree-sitter",
        Some(name) => name,
        None if q.file.ends_with(".rs") => "rust-analyzer",
        _ => "none",
    };
    let Some(entry) = graph.files.get(q.file.as_str()) else {
        return q.page(engine, "", "stale", report);
    };
    let sha = &entry.sha;
    if q.sha256.as_ref().is_some_and(|expected| expected != sha)
        || graph.files.len() != index.files.len()
    {
        return q.page(engine, sha, "stale", report);
    }
    if index.pending(root).map_err(|e| e.to_string())? {
        return q.page(engine, sha, "loading", report);
    }
    let Some(card) = view::current(root, &q.file).filter(|c| c.sha256 == *sha) else {
        return q.page(engine, sha, "stale", report);
    };
    let position = if let Some(column) = q.column {
        let text = fs::read_to_string(root.join(&q.file)).map_err(|e| e.to_string())?;
        if digest(text.as_bytes()) != *sha {
            return q.page(engine, sha, "stale", report);
        }
        Some(offset(&text, q.line, column).ok_or("Позиция вне текста или внутри пары UTF-16.")?)
    } else {
        None
    };
    let mut dependencies = BTreeSet::from([q.file.as_str()]);
    let status = match engine {
        "Tree-sitter" => diagnostics(root, &card, &mut report),
        "none" => "unsupported",
        "rust-analyzer" => rust(&q, &graph, &mut report),
        _ if engine != card.analyzer => "unavailable",
        _ => indexed(&q, &graph, &card, position, &mut report, &mut dependencies),
    };
    if index.pending(root).map_err(|e| e.to_string())?
        || !current(&index, root, dependencies, &report)
    {
        return q.page(engine, sha, "stale", Report::default());
    }
    q.page(engine, sha, status, report)
}

fn current<'a>(
    index: &Index,
    root: &Path,
    mut files: BTreeSet<&'a str>,
    report: &'a Report,
) -> bool {
    for row in &report.rows {
        files.insert(&row.file);
        if let Some(to) = &row.to {
            files.insert(&to.file);
        }
    }
    files
        .into_iter()
        .all(|path| index.files.contains_key(path) && index.scenario_source_current(root, path))
}

fn diagnostics(root: &Path, card: &Card, report: &mut Report) -> &'static str {
    let Ok(source) = fs::read_to_string(root.join(&card.path)) else {
        return "stale";
    };
    if digest(source.as_bytes()) != card.sha256 {
        return "stale";
    }
    let Some(tree) = crate::syntax::tree(&card.language, &source) else {
        return "unsupported";
    };
    let offsets = crate::syntax::Offsets::new(&source);
    let mut cursor = tree.walk();
    loop {
        let node = cursor.node();
        // Some grammars hide the missing token under a zero-width leaf
        // (e.g. C# identifier -> MISSING _identifier_token). The cursor
        // cannot descend to the hidden token itself.
        let missing = node.is_missing()
            || (node.has_error()
                && !node.is_error()
                && node.child_count() == 0
                && node.start_byte() == node.end_byte());
        if node.is_error() || missing {
            let label = if missing {
                format!("Пропущен узел {}", node.kind())
            } else {
                "Ошибка синтаксиса".into()
            };
            report.rows.push(
                Row::new(
                    "syntax_error",
                    &card.path,
                    node.start_position().row as u32 + 1,
                    label,
                    "Tree-sitter",
                    0,
                )
                .data(json!({"span":offsets.span(node), "missing":missing})),
            );
            if report.rows.len() >= 512 {
                report.incomplete = true;
                break;
            }
        }
        if node.has_error() && cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return "ok";
            }
        }
    }
    "ok"
}

fn indexed<'a>(
    q: &Query,
    graph: &Snapshot,
    card: &'a Card,
    position: Option<u32>,
    report: &mut Report,
    dependencies: &mut BTreeSet<&'a str>,
) -> &'static str {
    if let Some(symbol) = &q.symbol {
        let mut symbols = card
            .symbols
            .iter()
            .filter(|s| s.line == q.line && (s.name == *symbol || view::short(&s.name) == symbol));
        let Some(decl) = symbols.next() else {
            return "empty";
        };
        if symbols.next().is_some() {
            return "ambiguous";
        }
        return match q.operation {
            Operation::References => references(q, graph, &card.path, &decl.symbol_id, report),
            Operation::Implementation => implementations(graph, card, decl, report),
            _ => "unsupported",
        };
    }
    let mut matches = card.facts.iter().filter(|f| {
        let token = if f.kind == "read" {
            f.span
        } else {
            f.name_span
        };
        token.is_some_and(|[a, b]| position.is_some_and(|p| a <= p && p < b))
    });
    let Some(site) = matches.next() else {
        return "empty";
    };
    if matches.next().is_some() {
        return "ambiguous";
    }
    if !site.target_file.is_empty() {
        if !graph.files.contains_key(site.target_file.as_str()) {
            return "stale";
        }
        // Type answers depend on the target even when they have no outgoing link.
        dependencies.insert(&site.target_file);
    }
    if q.operation == Operation::References {
        return references(q, graph, &site.target_file, &site.symbol_id, report);
    }
    if q.operation == Operation::Implementation {
        if site.target_file.is_empty() || site.symbol_id.is_empty() {
            return "unsupported";
        }
        let Some(target) = view::current(&q.project_path, &site.target_file)
            .filter(|card| card.sha256 == graph.files[site.target_file.as_str()].sha)
        else {
            return "stale";
        };
        if let Some(decl) = target
            .symbols
            .iter()
            .find(|s| s.symbol_id == site.implementation_id && !s.symbol_id.is_empty())
        {
            report.rows.push(Row::new(
                "implementation",
                &target.path,
                decl.line,
                decl.name.clone(),
                &target.analyzer,
                0,
            ));
            return "ok";
        }
        let Some(decl) = target
            .symbols
            .iter()
            .find(|s| s.symbol_id == site.symbol_id)
        else {
            return "empty";
        };
        return implementations(graph, &target, decl, report);
    }
    let kind = match q.operation {
        Operation::Definition if !site.target_file.is_empty() => "definition",
        Operation::Type if !site.value_type.is_empty() => "type",
        Operation::Hover => "hover",
        _ => return "empty",
    };
    let mut data = site.site_data();
    if !site.constant.is_empty() {
        data["constant"] = json!(site.constant);
    }
    let mut row = Row::new(
        kind,
        &card.path,
        site.line,
        site.name.clone(),
        &card.analyzer,
        0,
    )
    .data(data);
    if q.operation != Operation::Type && !site.target_file.is_empty() {
        row = row.to(&site.target_file, site.target_line);
    }
    report.rows.push(row);
    "ok"
}

fn implementations(
    graph: &Snapshot,
    card: &Card,
    decl: &Symbol,
    report: &mut Report,
) -> &'static str {
    // Implements edges address the declaration by file, line and name.
    // A precise call ID alone cannot distinguish two edges to the same slot.
    if card
        .symbols
        .iter()
        .filter(|s| s.line == decl.line && s.name == decl.name && s.kind == decl.kind)
        .nth(1)
        .is_some()
    {
        return "ambiguous";
    }
    for (&path, entry) in &graph.files {
        for link in &entry.links {
            if link.kind == "implements"
                && link.to.file == card.path
                && link.to.line == decl.line
                && link.to.name == decl.name
                && link.provenance == card.analyzer
            {
                report.rows.push(link.row("implementation", path));
            }
        }
    }
    "ok"
}

fn references(
    q: &Query,
    graph: &Snapshot,
    file: &str,
    id: &str,
    report: &mut Report,
) -> &'static str {
    if id.is_empty() || file.is_empty() {
        return "unsupported";
    }
    for (&path, entry) in &graph.files {
        if !entry
            .links
            .iter()
            .any(|l| l.kind == "calls" && l.to.file == file)
        {
            continue;
        }
        let Some(caller) = view::current(&q.project_path, path).filter(|c| c.sha256 == entry.sha)
        else {
            report.rows.clear();
            return "stale";
        };
        for site in caller.facts.iter().filter(|f| f.calls(file, id)) {
            report.rows.push(
                Row::new(
                    "reference",
                    path,
                    site.line,
                    site.name.clone(),
                    &caller.analyzer,
                    0,
                )
                .to(file, site.target_line)
                .data(site.site_data()),
            );
        }
    }
    "ok"
}

fn rust(q: &Query, graph: &Snapshot, report: &mut Report) -> &'static str {
    let Some(column) = q.column else {
        return "unsupported";
    };
    let method = match q.operation {
        Operation::Definition => "definition",
        Operation::References => "references",
        Operation::Implementation => "implementation",
        Operation::Type => "typeDefinition",
        Operation::Hover => "hover",
        Operation::Diagnostics => return "unsupported",
    };
    let sha = graph.files[q.file.as_str()].sha.clone();
    let rows = match rust_lsp::navigate(&q.project_path, &q.file, sha, method, q.line, column) {
        Ok(rust_lsp::Navigation::Unsupported) => return "unsupported",
        Ok(rust_lsp::Navigation::Stale) => return "stale",
        Ok(rust_lsp::Navigation::Results(rows)) => rows,
        Err(e) if e.to_string().contains("busy") => return "loading",
        Err(_) => return "unavailable",
    };
    rust_rows(q.line, graph, report, method, rows)
}

fn rust_rows(
    line_number: u32,
    graph: &Snapshot,
    report: &mut Report,
    method: &str,
    rows: Vec<Option<(String, Value)>>,
) -> &'static str {
    let mut status = "ok";
    for row in rows {
        let Some((file, data)) = row.filter(|(file, _)| graph.files.contains_key(file.as_str()))
        else {
            report.incomplete = true;
            status = "outside_snapshot";
            continue;
        };
        let line = data["range"]["start"]["line"]
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .and_then(|n| n.checked_add(1))
            .unwrap_or(line_number);
        report
            .rows
            .push(Row::new(method, &file, line, method.into(), "rust-analyzer", 0).data(data));
    }
    status
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semantics31_csharp_missing_comparison_operand_is_a_diagnostic() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let file = "Check.cs";
        let mut engine = index::Engine::open(root)?;
        for (expr, broken) in [
            ("count >=", true),
            ("count >", true),
            ("count > limit", false),
        ] {
            let code = format!(
                "class Policy {{ bool Check(int count, int limit) {{\n    if ({expr}) return true;\n    return false;\n}} }}"
            );
            fs::write(root.join(file), &code)?;
            engine.refresh(root, &Paths::from([file.into()]))?;
            let card = view::current(root, file).unwrap();
            let mut report = Report::default();
            assert_eq!(diagnostics(root, &card, &mut report), "ok");
            let tree = crate::syntax::tree("csharp", &code).unwrap();
            assert_eq!(
                !report.rows.is_empty(),
                broken,
                "{} error={} tree={}",
                expr,
                tree.root_node().has_error(),
                tree.root_node().to_sexp()
            );
            if broken {
                assert_eq!(report.rows.len(), 1);
                assert_eq!(report.rows[0].kind, "syntax_error");
                assert_eq!(report.rows[0].line, 2);
                assert_eq!(report.rows[0].data["missing"], true);
            }
        }
        Ok(())
    }

    #[test]
    fn navigation30_checks_changed_target_before_reply() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::write(root.join("a.py"), "def a(): pass")?;
        fs::write(root.join("b.py"), "def b(): pass")?;
        let mut engine = index::Engine::open(root)?;
        engine.refresh(root, &Paths::new())?;
        let index = Index::load(root)?;
        let mut report = Report::default();
        report
            .rows
            .push(Row::new("definition", "a.py", 1, "b".into(), "test", 0).to("b.py", 1));
        assert!(current(&index, root, BTreeSet::from(["a.py"]), &report));
        fs::write(root.join("b.py"), "\ndef b(): pass")?;
        assert!(!current(&index, root, BTreeSet::from(["a.py"]), &report));
        report.rows[0].to = None;
        assert!(!current(
            &index,
            root,
            BTreeSet::from(["a.py", "b.py"]),
            &report
        ));
        Ok(())
    }

    #[test]
    fn navigation30_omitted_location_cannot_mean_empty() {
        let graph = Snapshot {
            registrations_ready: true,
            files: BTreeMap::new(),
            verified: BTreeMap::new(),
        };
        let mut report = Report::default();
        let status = rust_rows(
            1,
            &graph,
            &mut report,
            "definition",
            vec![Some(("generated.rs".into(), Value::Null))],
        );
        assert_eq!(status, "outside_snapshot");
        assert!(report.incomplete && report.rows.is_empty());
    }
}
