//! On-demand syntax evidence for async calls. Never execute project code.
use super::*;
use crate::semantic::AsyncKind;
use tree_sitter::Node;

#[derive(Deserialize, schemars::JsonSchema)]
pub(crate) struct AsyncQuery {
    /// Trusted absolute project root.
    pub project_path: PathBuf,
    /// Project-relative file or directory. Omit for a bounded scan.
    path: Option<String>,
    /// Filter by calling method in an exact file.
    symbol: Option<String>,
    /// One-based declaration line of an overloaded symbol.
    line: Option<u32>,
    /// Include test files. Default false.
    include_tests: Option<bool>,
    #[serde(flatten)]
    page: Page,
}

pub(super) struct Cache(BTreeMap<String, OnceLock<Arc<Scan>>>);

#[derive(Default)]
struct Scan {
    methods: BTreeSet<(u32, String)>,
    sites: Vec<Site>,
    limited: bool,
}

struct Site {
    owner: String,
    declaration: u32,
    name: String,
    typed: Option<AsyncKind>,
    line: u32,
    column: u32,
    target: Option<usize>,
    relation: &'static str,
}

const MAX_FILES: usize = 1024;
const MAX_ROWS: usize = 10_000;

fn line(n: Node<'_>) -> u32 {
    n.start_position().row as u32 + 1
}
fn text<'a>(n: Node<'_>, src: &'a str) -> &'a str {
    &src[n.byte_range()]
}

fn is_async(n: Node<'_>, src: &str) -> bool {
    n.children(&mut n.walk()).any(|child| match child.kind() {
        "async" | "async_block" => true,
        "modifier" | "function_modifiers" => text(child, src)
            .split_whitespace()
            .any(|token| token == "async"),
        _ => false,
    })
}

fn async_declaration(id: Node<'_>, src: &str) -> bool {
    let Some(parent) = id
        .parent()
        .filter(|p| p.child_by_field_name("name") == Some(id))
    else {
        return false;
    };
    let item = match parent.kind() {
        "variable_declarator" => parent
            .child_by_field_name("value")
            .filter(|v| matches!(v.kind(), "arrow_function" | "function_expression")),
        "method_definition"
        | "method_declaration"
        | "function_definition"
        | "function_item"
        | "function_declaration"
        | "local_function_statement" => Some(parent),
        _ => None,
    };
    item.is_some_and(|item| {
        is_async(item, src)
            && !item
                .child_by_field_name("returns")
                .or_else(|| item.child_by_field_name("type"))
                .is_some_and(|r| text(r, src) == "void")
            && !item.children(&mut item.walk()).any(|c| c.kind() == "*")
    })
}

fn member_object(n: Node<'_>) -> Option<Node<'_>> {
    n.child_by_field_name("expression")
        .or_else(|| n.child_by_field_name("object"))
}

fn operand(mut n: Node<'_>) -> Option<Node<'_>> {
    while matches!(n.kind(), "parenthesized_expression" | "non_null_expression") {
        n = n.named_child(0)?;
    }
    Some(n)
}

fn api<'a>(n: Node<'_>, src: &'a str) -> Option<(&'static str, &'a str)> {
    let member = crate::syntax::call_target(n).or_else(|| n.child_by_field_name("macro"))?;
    let name = if n.kind() == "method_invocation" {
        &src[n.child_by_field_name("object")?.start_byte()..member.end_byte()]
    } else {
        text(member, src)
    };
    let mode = match name {
        "Task.Run"
        | "Task.Factory.StartNew"
        | "ThreadPool.QueueUserWorkItem"
        | "asyncio.create_task"
        | "asyncio.ensure_future"
        | "tokio::spawn"
        | "tokio::task::spawn"
        | "std::thread::spawn"
        | "async_std::task::spawn"
        | "CompletableFuture.runAsync"
        | "CompletableFuture.supplyAsync"
        | "queueMicrotask"
        | "setTimeout"
        | "setImmediate" => "spawn",
        "Task.WhenAll"
        | "Task.WhenAny"
        | "Promise.all"
        | "Promise.race"
        | "Promise.any"
        | "Promise.allSettled"
        | "asyncio.gather"
        | "asyncio.wait"
        | "tokio::join"
        | "tokio::try_join"
        | "CompletableFuture.allOf"
        | "CompletableFuture.anyOf" => "join",
        "Task.WaitAll" | "Task.WaitAny" | "Thread.Sleep" | "time.sleep" | "std::thread::sleep"
        | "Thread.sleep" | "Atomics.wait" => "blocking",
        _ if name.ends_with(".GetResult")
            && member_object(member)
                .and_then(crate::syntax::call_target)
                .is_some_and(|inner| text(inner, src).ends_with(".GetAwaiter")) =>
        {
            return Some(("blocking", "GetAwaiter().GetResult"));
        }
        _ => return None,
    };
    Some((mode, name))
}

// Keep an explicit await on a call even across parentheses or ConfigureAwait.
fn call_relation(mut n: Node<'_>, src: &str) -> Option<&'static str> {
    while let Some(p) = n.parent() {
        match p.kind() {
            "await_expression" | "await" => return Some("await"),
            "parenthesized_expression" | "non_null_expression" => n = p,
            "member_access_expression"
                if p.child_by_field_name("name")
                    .is_some_and(|id| text(id, src) == "ConfigureAwait")
                    && p.parent()
                        .is_some_and(|v| v.kind() == "invocation_expression") =>
            {
                n = p.parent().unwrap()
            }
            "foreach_statement" if p.child(0).is_some_and(|c| c.kind() == "await") => {
                return Some("await");
            }
            "go_statement" => return Some("spawn"),
            "assignment_expression"
            | "assignment"
            | "variable_declarator"
            | "let_declaration"
            | "short_var_declaration"
            | "return_statement"
            | "return_expression"
            | "arrow_expression_clause"
            | "arrow_function"
            | "expression_statement" => return Some("call"),
            "unary_expression" if p.child(0).is_some_and(|c| c.kind() == "void") => {
                return Some("call");
            }
            _ => return None,
        }
    }
    None
}

// Only expose plain names, never the source of a receiver expression or arguments.
fn target_name<'a>(member: Node<'_>, src: &'a str) -> &'a str {
    let name = text(member, src);
    if name
        .chars()
        .all(|c| c.is_alphanumeric() || matches!(c, '_' | '$' | '.' | ':'))
    {
        name
    } else {
        crate::syntax::identifier(member).map_or("callback", |id| text(id, src))
    }
}

fn typed_sites(entry: &Entry, src: &str) -> BTreeMap<usize, AsyncKind> {
    let mut typed = entry.typed.clone().unwrap_or_default();
    typed.sort_unstable_by_key(|t| t.end);
    let mut result = BTreeMap::new();
    let (mut bytes, mut utf16) = (0, 0);
    let mut chars = src.chars();
    for t in typed {
        while utf16 < t.end {
            let Some(ch) = chars.next() else {
                return result;
            };
            utf16 += ch.len_utf16();
            bytes += ch.len_utf8();
        }
        if utf16 == t.end {
            result.insert(bytes, t.kind);
        }
    }
    result
}

fn extract(root: &Path, file: &str, entry: &Entry, src: &str) -> Scan {
    let types = typed_sites(entry, src);
    let card = std::cell::OnceCell::new();
    let mut scan = Scan::default();
    let mut targets = BTreeMap::new();
    for (i, line, name) in call_inputs(entry) {
        targets
            .entry((line, name))
            .and_modify(|v| *v = None)
            .or_insert(Some(i));
    }
    let mut consumed = BTreeSet::new();
    let mut repeated = BTreeSet::new();
    let js = matches!(entry.language.as_str(), "javascript" | "typescript" | "tsx");
    crate::syntax::inspect(&entry.language, src, |def, n| {
        if scan.sites.len() >= MAX_ROWS {
            scan.limited = true;
            return;
        }
        if matches!(n.kind(), "identifier" | "property_identifier") && async_declaration(n, src) {
            scan.methods.insert((line(n), text(n, src).into()));
            scan.methods.insert((def.line, def.name.clone()));
            return;
        }
        if matches!(n.kind(), "yield" | "yield_statement") {
            scan.methods.remove(&(def.line, def.name.clone()));
            return;
        }

        let call = crate::syntax::call_target(n);
        let result = n.kind() == "member_access_expression"
            && types.get(&n.end_byte()) == Some(&AsyncKind::BlockingResult);
        let await_value = matches!(n.kind(), "await_expression" | "await")
            .then(|| n.named_child(0))
            .flatten()
            .and_then(operand)
            .filter(|v| crate::syntax::identifier(*v).is_some());
        if (call.is_none() && !result && await_value.is_none() && n.kind() != "macro_invocation")
            || n.is_missing()
            || n.has_error()
        {
            return;
        }
        let id = call.and_then(crate::syntax::identifier);
        let at = line(n);
        let typed = types.get(&n.end_byte()).copied();
        let name = id.map(|v| text(v, src)).unwrap_or_default();
        if name == "ConfigureAwait"
            && call
                .and_then(member_object)
                .and_then(operand)
                .and_then(crate::syntax::call_target)
                .is_some()
        {
            return;
        }
        let target = targets
            .get(&(at, name))
            .or_else(|| targets.get(&(id.map_or(at, line), name)))
            .copied()
            .flatten();
        if let Some(i) = target
            && !consumed.insert(i)
        {
            repeated.insert(i);
        }
        let (relation, label) = if result {
            ("blocking", target_name(n, src))
        } else if typed == Some(AsyncKind::BlockingWait) {
            ("blocking", name)
        } else if let Some(value) = await_value {
            ("await", target_name(value, src))
        } else if let Some(pair) = api(n, src) {
            pair
        } else if js
            && name == "setInterval"
            && target.is_none()
            && call.is_some_and(|c| c.kind() == "identifier")
        {
            ("interval", name)
        } else {
            let Some(relation) = call_relation(n, src) else {
                return;
            };
            if relation == "call" && target.is_none() && typed.is_none() {
                return;
            }
            let Some(member) = call else { return };
            (relation, target_name(member, src))
        };
        // For overloads use the same symbol range as the line filter. An AST
        // declaration can start at attributes preceding the indexed method.
        let declaration = match entry.methods.get(&def.qualified) {
            Some(0) => card
                .get_or_init(|| view::cached(root, file))
                .as_deref()
                .filter(|c| c.schema == SCHEMA && c.sha256 == entry.sha)
                .and_then(|c| routes::method(c, &def.qualified, Some(at), true))
                .map_or(def.line, |m| m.line),
            Some(&line) => line,
            None => def.line,
        };
        scan.sites.push(Site {
            owner: def.qualified.clone(),
            declaration,
            typed,
            name: label.into(),
            line: at,
            column: n.start_position().column as u32 + 1,
            target,
            relation,
        });
    });
    for site in &mut scan.sites {
        if site.target.is_some_and(|i| repeated.contains(&i)) {
            site.target = None;
        }
    }
    scan
}

fn row(file: &str, site: &Site, target: Option<&Endpoint>) -> Row {
    let to = target.map_or(&site.name, |t| &t.name);
    let provenance = match site.typed {
        Some(AsyncKind::Promise) => "TypeScript",
        Some(_) => "Roslyn",
        None if site.relation == "await" => "Tree-sitter",
        None => "inferred",
    };
    let mut r = Row::new(
        "async",
        file,
        site.line,
        format!("{} · {} → {to}", site.relation, site.owner),
        provenance,
        0,
    );
    if let Some(t) = target {
        r = r.to(&t.file, t.line);
    }
    r.data(
        json!({"from":site.owner,"declaration":site.declaration,"to":to,
        "relation":site.relation,"approximate":true,"column":site.column}),
    )
}

fn supported(e: &Entry) -> bool {
    matches!(
        e.language.as_str(),
        "python" | "rust" | "go" | "javascript" | "typescript" | "tsx" | "csharp" | "java"
    )
}

// A scan stores indices, not endpoints. Resolve the destination from the current snapshot.
fn call_inputs(e: &Entry) -> impl Iterator<Item = (usize, u32, &str)> {
    e.links
        .iter()
        .enumerate()
        .filter(|(_, l)| l.kind == "calls")
        .map(|(i, l)| (i, l.line, view::short(&l.to.name)))
}

impl Cache {
    pub(super) fn new(index: &Index, previous: Option<&Index>) -> Self {
        let files = index
            .files
            .iter()
            .filter(|(_, e)| supported(e))
            .map(|(file, e)| {
                let scan = previous.and_then(|old| {
                    let ready = old.async_data.get()?.0.get(file)?.get()?;
                    let prior = old.files.get(file)?;
                    (e.sha == prior.sha
                        && e.language == prior.language
                        && e.typed == prior.typed
                        && e.methods == prior.methods
                        && call_inputs(e).eq(call_inputs(prior)))
                    .then(|| ready.clone())
                });
                (file.clone(), scan.map(OnceLock::from).unwrap_or_default())
            });
        Self(files.collect())
    }

    fn load(&self, root: &Path, file: &str, e: &Entry) -> Option<&Scan> {
        let cached = self.0.get(file)?;
        if let Some(scan) = cached.get() {
            return Some(scan);
        }
        let path = root.join(file);
        if !plain(root, &path) {
            return None;
        }
        let src = fs::read_to_string(path).ok()?;
        (digest(src.as_bytes()) == e.sha).then(|| {
            cached
                .get_or_init(|| Arc::new(extract(root, file, e, &src)))
                .as_ref()
        })
    }
}

fn async_method(callee: &Scan, target: &Endpoint) -> bool {
    callee
        .methods
        .contains(&(target.line, view::short(&target.name).to_owned()))
}

pub(crate) fn analyze(q: AsyncQuery) -> std::result::Result<Value, String> {
    let root = &q.project_path;
    let path = q.path.as_deref().unwrap_or("").replace('\\', "/");
    let prefix = path.trim_end_matches('/');
    let tests = q.include_tests.unwrap_or(false);
    if !Path::new(&path)
        .components()
        .all(|c| matches!(c, Component::Normal(_)))
        || (q.symbol.is_some() && prefix.is_empty())
        || (q.line.is_some() && q.symbol.is_none())
    {
        return Err(
            "Для symbol нужен относительный путь к файлу. Строка line уточняет объявление.".into(),
        );
    }
    let index = Index::load(root).map_err(|e| e.to_string())?;
    let mut report = Report::default();
    let graph = Snapshot::new(&index, root, tests, &mut report)?;
    graph.check_version(&mut report);
    let focus = if let Some(name) = &q.symbol {
        let card = view::current(root, prefix)
            .filter(|c| graph.files.get(prefix).is_some_and(|e| e.sha == c.sha256))
            .ok_or("Нет актуальной карточки выбранного файла.")?;
        Some(
            routes::method(&card, name, q.line, false)
                .ok_or("Уточните имя метода и строку объявления.")?,
        )
    } else {
        None
    };
    let cache = index.async_data.get_or_init(|| Cache::new(&index, None));
    let mut files = BTreeSet::new();
    let mut limited = false;
    let mut skipped = 0;
    'scan: for (&file, e) in &graph.files {
        if !scoped(file, prefix) {
            continue;
        }
        if !supported(e) {
            skipped += 1;
            continue;
        }
        callbacks::diagnose(&mut report, file, e, focus.as_ref(), "call");
        files.insert(file);
        if files.len() > MAX_FILES {
            limited = true;
            break;
        }
        let Some(scan) = cache.load(root, file, e) else {
            report.incomplete = true;
            continue;
        };
        limited |= scan.limited;
        for site in &scan.sites {
            if focus
                .as_ref()
                .is_some_and(|m| !m.accepts(&site.owner, site.line))
            {
                continue;
            }
            let link = site
                .target
                .map(|i| &e.links[i])
                .filter(|l| l.current(&graph));
            let target = link
                .map(|l| &l.to)
                .filter(|t| graph.files.contains_key(t.file.as_str()));
            if site.typed.is_none() && site.relation == "call" {
                let Some(t) = target else { continue };
                files.insert(&t.file);
                if files.len() > MAX_FILES {
                    limited = true;
                    break 'scan;
                }
                let dest = graph.files[t.file.as_str()];
                if !supported(dest) {
                    continue;
                }
                let Some(callee) = cache.load(root, &t.file, dest) else {
                    report.incomplete = true;
                    continue;
                };
                if !async_method(callee, t) {
                    continue;
                }
            }
            if report.rows.len() >= MAX_ROWS {
                limited = true;
                break 'scan;
            }
            let mut item = row(file, site, target);
            if let Some(callback) = link.and_then(|l| l.callback.as_deref()) {
                item.data["callback"] = json!(callback);
            }
            report.rows.push(item);
        }
    }
    if files.is_empty() {
        report
            .notes
            .push("Нет поддерживаемых исходников. Проверьте путь, язык и include_tests.".into());
    } else if skipped > 0 {
        report.notes.push(format!(
            "Без анализа async · файлов с неподдерживаемым языком {skipped}."
        ));
    }
    if limited {
        report.incomplete = true;
        report
            .notes
            .push("Достигнут лимит анализа. Уточните path или symbol.".into());
    }
    report.notes.push("Приблизительный граф по исходникам. Связи не показывают порядок исполнения. Для внешних и неразрешённых целей дана только подпись.".into());
    let key = json!([
        "analyze_async",
        prefix,
        q.symbol,
        q.line,
        tests,
        graph.fingerprint()
    ])
    .to_string();
    let revision = crate::maps::revision(root, None).0;
    report.readiness = Some(if report.incomplete || files.is_empty() {
        "incomplete"
    } else {
        "ready"
    });
    report.page_verified(root, &key, &q.page, revision.as_deref(), &graph.verified)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn query(root: &Path, mut args: Value) -> Result<Value> {
        args["project_path"] = json!(root);
        args["budget_tokens"] = json!(8000);
        Ok(analyze(serde_json::from_value(args)?)?)
    }

    fn loaded<'a>(index: &'a Index, root: &Path, file: &str, previous: Option<&Index>) -> &'a Scan {
        index.inherit_async(previous);
        index
            .async_data
            .get_or_init(|| Cache::new(index, None))
            .load(root, file, &index.files[file])
            .unwrap()
    }

    #[test]
    fn async_cache_reuses_caller_but_resolves_new_declaration_in_current_project() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let caller = "from api import load\nasync def run():\n    await load()\n";
        let api = "async def load():\n    return 7\n";
        fs::write(root.join("use.py"), caller)?;
        fs::write(root.join("api.py"), api)?;
        let mut engine = index::Engine::open(root)?;
        engine.refresh(root, &Paths::new())?;
        let args = json!({});
        assert_eq!(site(&query(root, args.clone())?, 3)["to"]["line"], 1);
        let before = Index::load(root)?;
        let original = loaded(&before, root, "use.py", None);
        let original_api = loaded(&before, root, "api.py", None);
        fs::write(root.join("api.py"), format!("\n{api}"))?;
        engine.refresh(root, &Paths::from(["api.py".into()]))?;
        let after = Index::load(root)?;
        let reused = loaded(&after, root, "use.py", Some(&before));
        assert!(std::ptr::eq(original, reused));
        let changed = loaded(&after, root, "api.py", Some(&before));
        assert!(!std::ptr::eq(original_api, changed));
        let warm = query(root, args.clone())?;
        assert_eq!(site(&warm, 3)["to"]["line"], 2);

        let other = tempfile::tempdir()?;
        fs::write(other.path().join("use.py"), caller)?;
        fs::write(other.path().join("api.py"), format!("\n{api}"))?;
        index::Engine::open(other.path())?.refresh(other.path(), &Paths::new())?;
        let cold = query(other.path(), args.clone())?;
        assert_eq!(warm["rows"], cold["rows"]);
        let isolated = Index::load(other.path())?;
        let separate = loaded(&isolated, other.path(), "use.py", None);
        assert!(!std::ptr::eq(original, separate));
        fs::write(root.join("use.py"), "")?;
        let stale = query(root, args)?;
        assert_eq!(stale["incomplete"], true);
        assert_eq!(stale["total"], 0);
        Ok(())
    }

    #[test]
    fn async_cache_invalidates_shifted_call_slots_and_changed_types() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let src = "async def work(): pass\nasync def run():\n    await work()\n";
        fs::write(root.join("main.py"), src)?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        let first = Index::load(root)?;
        let original = loaded(&first, root, "main.py", None);
        let snapshot = |entry: &Value| -> Result<Index> {
            let mut index = Index::default();
            index
                .files
                .insert("main.py".into(), serde_json::from_value(entry.clone())?);
            Ok(index)
        };
        let mut entry = serde_json::to_value(&first.files["main.py"])?;
        let same = snapshot(&entry)?;
        let scan = loaded(&same, root, "main.py", Some(&first));
        assert!(std::ptr::eq(scan, original));
        let links = entry["links"].as_array_mut().unwrap();
        let mut extra = links[0].clone();
        extra["kind"] = json!("dependency");
        links.insert(0, extra);
        let shifted = snapshot(&entry)?;
        let parsed = loaded(&shifted, root, "main.py", Some(&same));
        assert!(!std::ptr::eq(scan, parsed));
        assert_eq!(scan.sites[0].target, Some(0));
        assert_eq!(parsed.sites[0].target, Some(1));
        entry["typed"] = json!([{"kind":"promise", "end":src.trim_end().len()}]);
        let typed = snapshot(&entry)?;
        let parsed = loaded(&typed, root, "main.py", Some(&shifted));
        assert_eq!(parsed.sites[0].typed, Some(AsyncKind::Promise));
        Ok(())
    }

    #[test]
    fn async_graph_preserves_join_sites_and_reports_missing_types() -> Result<()> {
        let d = tempfile::tempdir()?;
        let root = d.path();
        fs::write(
            root.join("jobs.ts"),
            "async function run(a: Promise<number>) {\n Promise.all([a]);\n await Promise.all([a]);\n const group=Promise.all([a]);\n void Promise.all([a]);\n}",
        )?;
        let mut engine = index::Engine::open(root)?;
        engine.refresh(root, &Paths::new())?;
        let q = json!({});
        let page = query(root, q.clone())?;
        assert_eq!(page["total"], 4, "{page}");
        assert!(
            page["rows"]
                .as_array()
                .unwrap()
                .iter()
                .all(|r| r["data"]["relation"] == "join")
        );
        assert_eq!(page["incomplete"], false);
        let db = Connection::open(root.join(crate::DB))?;
        db.execute_batch("UPDATE architecture SET payload=CAST(json_remove(CAST(payload AS TEXT),'$.typed') AS BLOB);
            UPDATE architecture_state SET generation='legacy';")?;
        let legacy = query(root, q)?;
        assert_eq!(legacy["incomplete"], true, "{legacy}");
        Ok(())
    }

    #[test]
    fn typed_calls_follow_the_return_type_and_distinguish_blocking_members() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let api = root.join("Jobs.cs");
        fs::write(
            &api,
            "class Jobs { public static Task<int> Fetch()=>Task.FromResult(1); }",
        )?;
        fs::write(
            root.join("Worker.cs"),
            r#"class Similar { public int Result => 1; public void Wait() {} }
class Worker {
  ValueTask<int> Next()=>default;
  async Task Run(Task<int> t, Similar x) {
    /* 🦀 */ Jobs.Fetch(); Next();
    t.Wait(); x.Wait();
    var n=t.Result; n=x.Result;
    var label = nameof(t.Result);
    await Task.Delay(1);
  }
}"#,
        )?;
        fs::write(
            root.join("use.ts"),
            "declare function load(): Promise<number>;\nexport function run(){ /* Ж */ load(); unknown(); }",
        )?;
        let mut engine = index::Engine::open(root)?;
        engine.refresh(root, &Paths::new())?;
        let args = json!({"path":"Worker.cs","symbol":"Run"});
        let report = query(root, args.clone())?;
        assert_eq!(report["total"], 5, "{report}");
        for (line, relation) in [(5, "call"), (6, "blocking"), (7, "blocking"), (9, "await")] {
            assert_eq!(site(&report, line)["data"]["relation"], relation);
        }
        let ts = query(root, json!({"path":"use.ts"}))?;
        assert_eq!(ts["total"], 1, "{ts}");
        assert_eq!(site(&ts, 2)["data"]["relation"], "call");
        assert_eq!(site(&ts, 2)["data"]["to"], "load");
        fs::write(&api, "class Jobs { public static int Fetch()=>1; }")?;
        engine.refresh(root, &Paths::from(["Jobs.cs".into()]))?;
        let updated = query(root, args)?;
        assert_eq!(updated["total"], 4, "{updated}");
        assert!(!updated.to_string().contains("Fetch"), "{updated}");
        Ok(())
    }

    #[test]
    fn async_graph_distinguishes_await_and_call_and_ignores_legacy_flags() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::write(
            root.join("work.py"),
            "async def fetch():\n    return 3\nasync def run():\n    await fetch()\n    fetch()\n    pending = fetch()\n    return fetch()\n",
        )?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        let report = query(root, json!({"path":"work.py","symbol":"run"}))?;
        assert_eq!(report["total"], 4, "{report}");
        for (line, relation) in [(4, "await"), (5, "call"), (6, "call"), (7, "call")] {
            let r = site(&report, line);
            assert_eq!(r["data"]["relation"], relation, "{r}");
            assert_eq!(r["data"]["approximate"], true);
            assert_eq!(r["data"]["to"], "fetch");
            assert_eq!(r["data"]["from"], "run");
            assert_eq!(r["to"]["file"], "work.py");
            assert_eq!(r["to"]["line"], 1);
            assert_eq!(r["data"]["declaration"], 3);
        }
        let legacy = query(
            root,
            json!({"path":"work.py","symbol":"run","deep":true,
            "diagnostics_only":true,"predict":true,"group_by_cause":true}),
        )?;
        assert_eq!(legacy, report);
        assert!(query(root, json!({"symbol":"run"})).is_err());
        assert!(query(root, json!({"path":"work.py","symbol":"run","line":2})).is_err());
        assert!(query(root, json!({"path":"../work.py"})).is_err());
        let before = query(root, json!({"page_size":1}))?;
        assert!(
            query(
                root,
                json!({"cursor":before["next_cursor"],"path":"work.py"})
            )
            .is_err()
        );
        fs::write(root.join("work.py"), "")?;
        let stale = query(root, json!({}))?;
        assert_eq!(stale["total"], 0);
        assert_eq!(stale["incomplete"], true);
        Ok(())
    }

    fn site(report: &Value, line: u32) -> &Value {
        report["rows"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["line"] == line)
            .unwrap_or_else(|| panic!("{report}"))
    }

    #[test]
    fn async_graph_shows_sites_without_lifecycle_lock_rules_or_predictions() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::write(
            root.join("worker.py"),
            r#"import asyncio
async def run(lock, left, right):
    pending = asyncio.create_task(send())
    async with lock:
        await pending
        await asyncio.wait([left, right], return_when=asyncio.FIRST_COMPLETED)
"#,
        )?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        let report = query(root, json!({"predict":true,"deep":true}))?;
        assert_eq!(report["total"], 3, "{report}");
        for (line, column, relation, to) in [
            (3, 15, "spawn", "asyncio.create_task"),
            (5, 9, "await", "pending"),
            (6, 15, "join", "asyncio.wait"),
        ] {
            let r = site(&report, line);
            assert_eq!(r["kind"], "async");
            assert_eq!(
                r["data"],
                json!({"from":"run","declaration":2,"relation":relation,
                "to":to,"approximate":true,"column":column})
            );
        }
        Ok(())
    }

    #[test]
    fn async_graph_keeps_one_edge_per_await_through_parentheses() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::write(
            root.join("Worker.cs"),
            r#"class Worker {
  async Task Run(Task pending) {
    await (Task.Delay(1)).ConfigureAwait(false);
    await (pending);
  }
}"#,
        )?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        let graph = query(root, json!({}))?;
        assert_eq!(graph["total"], 2, "{graph}");
        assert_eq!(site(&graph, 3)["data"]["to"], "Task.Delay");
        assert_eq!(site(&graph, 4)["data"]["to"], "pending");
        Ok(())
    }

    #[test]
    fn async_graph_filters_tests_and_omits_stale_target_coordinates() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::create_dir(root.join("tests"))?;
        fs::write(root.join("api.py"), "async def fetch(): pass\n")?;
        fs::write(
            root.join("tests/check.py"),
            "from api import fetch\nasync def check():\n    await fetch()\n    await client('secret').send()\n",
        )?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        assert_eq!(query(root, json!({}))?["total"], 0);
        let args = json!({"include_tests":true, "path":"tests/"});
        let page = query(root, args.clone())?;
        assert_eq!(page["total"], 2, "{page}");
        assert_eq!(site(&page, 3)["to"], json!({"file":"api.py","line":1}));
        assert_eq!(site(&page, 4)["data"]["to"], "send");
        assert!(!page.to_string().contains("secret"));
        fs::write(root.join("api.py"), "\nasync def fetch(): pass\n")?;
        let stale = query(root, args)?;
        assert_eq!(stale["readiness"], "incomplete");
        assert!(site(&stale, 3).get("to").is_none());
        assert_eq!(site(&stale, 3)["data"]["to"], "fetch");
        Ok(())
    }

    #[test]
    fn unsupported_scope_is_marked_incomplete() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::write(root.join("main.c"), "int main(void) { return 0; }\n")?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        let result = query(root, json!({"path":"main.c"}))?;
        assert_eq!(result["total"], 0);
        assert_eq!(result["readiness"], "incomplete");
        assert!(
            result["notes"].to_string().contains("Нет поддерживаемых"),
            "{result}"
        );
        Ok(())
    }

    #[test]
    fn reusable_join_and_spawn_rules_with_no_guess_from_method_suffix() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::write(
            root.join("api.py"),
            "async def stream():\n    yield 1\nasync def load():\n    return 7\n",
        )?;
        fs::write(
            root.join("use.py"),
            "import asyncio\nfrom api import load, stream\nasync def run():\n    stream()\n    readAsync()\n    await asyncio.gather(load())\n    asyncio.create_task(load())\n    load()\n",
        )?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        let report = query(root, json!({"path":"use.py"}))?;
        assert_eq!(report["total"], 3, "{report}");
        assert_eq!(site(&report, 6)["data"]["relation"], "join");
        assert_eq!(site(&report, 7)["data"]["relation"], "spawn");
        assert_eq!(site(&report, 8)["to"]["file"], "api.py");
        Ok(())
    }

    #[test]
    fn async_iterators_and_void_are_not_task_calls() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::write(
            root.join("Worker.cs"),
            r#"class Worker {
  async IAsyncEnumerable<int> Stream() { yield return 1; }
  void Run() {
    async void Notify() { await Task.Delay(1); }
    Notify();
    Stream();
  }
}"#,
        )?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        let report = query(root, json!({}))?;
        assert_eq!(report["total"], 1, "{report}");
        assert_eq!(site(&report, 4)["data"]["relation"], "await");
        Ok(())
    }

    #[test]
    fn async_graph_only_reports_direct_calls_and_timers() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::write(
            root.join("app.ts"),
            "const helper=()=>{ Atomics.wait(buf,0,0); };\nconst run=async ()=>{\n helper();\n};\nasync function later() { setTimeout(()=>helper(), 1); }\nfunction repeat() { setInterval(helper, 10); }\n",
        )?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        let report = query(root, json!({"deep":true,"diagnostics_only":true}))?;
        assert_eq!(report["total"], 3, "{report}");
        assert_eq!(site(&report, 1)["data"]["to"], "Atomics.wait");
        assert_eq!(site(&report, 5)["data"]["relation"], "spawn");
        assert_eq!(site(&report, 6)["data"]["relation"], "interval");
        Ok(())
    }

    #[test]
    fn language_specific_operations_stay_syntax_local() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::write(
            root.join("app.rs"),
            "async fn go(){\n    other().await;\n    tokio::spawn(job());\n    std::thread::sleep(duration);\n}\n",
        )?;
        fs::write(
            root.join("main.go"),
            "package main\nfunc goNow(){\n go serve()\n}\n",
        )?;
        fs::write(
            root.join("ui.ts"),
            "async function save() { return 7; }\nasync function run(){\n  void save();\n  await Promise.all([save()]);\n  await save();\n  save();\n  console.log('await save()');\n  // save()\n}\n",
        )?;
        fs::write(
            root.join("Worker.java"),
            "class Worker { void run(){\n CompletableFuture.runAsync(() -> {});\n CompletableFuture.allOf();\n Thread.sleep(1);\n} }",
        )?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        let java = query(root, json!({"path":"Worker.java"}))?;
        assert_eq!(java["total"], 3, "{java}");
        assert_eq!(site(&java, 2)["data"]["relation"], "spawn");
        assert_eq!(site(&java, 3)["data"]["relation"], "join");
        assert_eq!(site(&java, 4)["data"]["relation"], "blocking");
        let rs = query(root, json!({"path":"app.rs"}))?;
        assert_eq!(site(&rs, 2)["data"]["relation"], "await");
        assert_eq!(site(&rs, 3)["data"]["relation"], "spawn");
        assert_eq!(site(&rs, 4)["data"]["relation"], "blocking");
        let go = query(root, json!({"path":"main.go"}))?;
        assert_eq!(site(&go, 3)["data"]["relation"], "spawn");
        let ts = query(root, json!({"path":"ui.ts"}))?;
        assert_eq!(ts["total"], 4, "{ts}");
        assert_eq!(site(&ts, 3)["data"]["relation"], "call");
        assert_eq!(site(&ts, 4)["data"]["relation"], "join");
        assert_eq!(site(&ts, 6)["data"]["relation"], "call");
        Ok(())
    }
}
