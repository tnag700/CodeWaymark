//! Resolve returns and synchronous exception handlers over indexed call sites.
//! Never persist source expressions, literal arguments or thrown messages.
use super::*;
use tree_sitter::Node;

#[derive(Default, Serialize, Deserialize)]
pub(super) struct Summary(pub(super) Vec<Method>);

#[derive(Default, Serialize, Deserialize)]
pub(super) struct Method {
    pub(super) name: String,
    pub(super) line: u32,
    asynchronous: bool,
    pub(super) returns: Vec<(u32, String)>,
    pub(super) throws: Vec<(u32, String)>,
    calls: Vec<Site>,
}

#[derive(Serialize, Deserialize)]
struct Site {
    line: u32,
    target: Endpoint,
    result: String,
    handler: Guard,
    awaited: bool,
}

#[derive(Clone, Default, Serialize, Deserialize)]
enum Guard {
    #[default]
    Open,
    Stop,
    // A finally cancels the exit but not an earlier local assignment.
    #[serde(skip)]
    Replaced,
    // Exact type names separated by '|'. Empty means an untyped catch.
    Catch(u32, String),
}

fn line(node: Node) -> u32 {
    node.start_position().row as u32 + 1
}

pub(super) fn thrown_type<'a>(expr: Node, src: &'a str) -> Option<&'a str> {
    let ty = match expr.kind() {
        "object_creation_expression" | "new_expression" => expr
            .child_by_field_name("type")
            .or_else(|| expr.child_by_field_name("constructor"))?,
        // Python has no separate constructor syntax. Restrict its candidate
        // exceptions to conventional class names in direct raise calls.
        "call" => crate::syntax::call_target(expr)?,
        _ => return None,
    };
    let name = &src[ty.byte_range()];
    let class = &src[crate::syntax::identifier(ty)?.byte_range()];
    (name.split('.').all(identifier)
        && (expr.kind() != "call" || class.starts_with(char::is_uppercase)))
    .then_some(name)
}

// Roslyn gives the class name. Keep a written qualifier only for an
// unambiguous throw site whose constructor agrees with that class.
fn constructor<'a>(line: &'a str, class: &'a str) -> &'a str {
    let mut parts = line.split("throw");
    let Some((prefix, constructor)) = parts.next().zip(parts.next()) else {
        return class;
    };
    if parts.next().is_some() || prefix.ends_with(|c: char| c.is_alphanumeric() || c == '_') {
        return class;
    }
    constructor
        .trim_start()
        .strip_prefix("new")
        .and_then(|s| s.strip_prefix(char::is_whitespace))
        .and_then(|s| s.split_once('('))
        .map(|(name, _)| name.trim())
        .filter(|name| name.rsplit('.').next() == Some(class) && name.split('.').all(identifier))
        .unwrap_or(class)
}

fn catch_types(clause: Node, src: &str) -> Option<String> {
    if clause.child_by_field_name("parameter").is_some() {
        return Some(String::new()); // JavaScript/TypeScript catch binding
    }
    let first = clause.named_child(0)?;
    if matches!(first.kind(), "block" | "statement_block") {
        return Some(String::new());
    }
    if clause.named_child(1).is_some_and(|n| n.kind() != "block")
        || clause.child(1).is_some_and(|n| n.kind() == "*")
    {
        return None;
    }
    let ty = match first.kind() {
        "catch_declaration" => first.child_by_field_name("type")?,
        "catch_formal_parameter" => first
            .named_children(&mut first.walk())
            .find(|n| n.kind() == "catch_type")?,
        "as_pattern" => first.named_child(0)?,
        "identifier" | "attribute" | "tuple" => first,
        _ => return None,
    };
    if first.kind() == "catch_declaration"
        && matches!(&src[ty.byte_range()], "System.Exception" | "Exception")
    {
        return Some(String::new());
    }
    let qualified = |n: Node| {
        let name = &src[n.byte_range()];
        name.split('.').all(identifier).then_some(name)
    };
    if matches!(ty.kind(), "tuple" | "catch_type") {
        let names = ty
            .named_children(&mut ty.walk())
            .map(qualified)
            .collect::<Option<Vec<_>>>()?;
        return (!names.is_empty()).then(|| names.join("|"));
    }
    qualified(ty).map(str::to_owned)
}

fn replaces_outcome(parent: Node, branch: Node) -> bool {
    let Some(clause) = parent
        .named_children(&mut parent.walk())
        .find(|n| n.kind() == "finally_clause" && n.id() != branch.id())
    else {
        return false;
    };
    clause.named_children(&mut clause.walk()).any(|block| {
        block.named_children(&mut block.walk()).any(|s| {
            matches!(
                s.kind(),
                "return_statement"
                    | "raise_statement"
                    | "throw_statement"
                    | "break_statement"
                    | "continue_statement"
            )
        })
    })
}

// The nearest protected block wins. A filter or a nonmatching type may
// depend on runtime values or inheritance, so do not pass through it.
fn guard(mut node: Node, src: &str) -> Guard {
    let mut handler = Guard::Open;
    while let Some(parent) = node.parent() {
        match parent.kind() {
            "lambda"
            | "closure_expression"
            | "lambda_expression"
            | "func_literal"
            | "function_expression"
            | "arrow_function" => return Guard::Stop,
            "function_definition"
            | "function_item"
            | "method_declaration"
            | "function_declaration"
            | "local_function_statement" => break,
            "try_statement" | "try_with_resources_statement" if replaces_outcome(parent, node) => {
                return Guard::Replaced;
            }
            "try_statement" | "try_with_resources_statement"
                if parent
                    .child_by_field_name("body")
                    .or_else(|| parent.named_child(0))
                    == Some(node)
                    && matches!(handler, Guard::Open) =>
            {
                if parent.has_error() {
                    return Guard::Stop;
                }
                let mut cursor = parent.walk();
                let mut clauses = parent
                    .named_children(&mut cursor)
                    .filter(|n| matches!(n.kind(), "catch_clause" | "except_clause"));
                let Some(clause) = clauses.next() else {
                    node = parent;
                    continue;
                };
                if clauses.next().is_some() {
                    return Guard::Stop;
                }
                let Some(label) = catch_types(clause, src) else {
                    return Guard::Stop;
                };
                handler = Guard::Catch(line(clause), label);
            }
            _ => {}
        }
        node = parent;
    }
    handler
}

// Classify exits without exporting literal values, exceptions or conditions.
fn exit_kind(node: Node, src: &str, selected_arrow: bool) -> &'static str {
    let value = node
        .named_children(&mut node.walk())
        .find(|c| !c.is_extra());
    match guard(node, src) {
        Guard::Replaced => "replaced",
        Guard::Stop if !selected_arrow => "unknown",
        _ if node.has_error() => "unknown",
        _ if matches!(
            node.kind(),
            "raise_statement" | "throw_statement" | "throw_expression"
        ) =>
        {
            "exception"
        }
        _ => value.map_or("empty", |v| value_kind(v, src)),
    }
}

fn value_kind(node: Node, src: &str) -> &'static str {
    match &src[node.byte_range()] {
        "null" | "None" | "nil" | "undefined" => "null",
        "false" | "true" | "False" | "True" => "boolean",
        _ => "value",
    }
}

pub(crate) fn function_exits(file: &str, src: &str, definition: u32, name: &str) -> Vec<Value> {
    let Some(lang) = crate::syntax::language(file) else {
        return vec![];
    };
    let mut exits = vec![];
    crate::syntax::inspect(lang, src, |def, node| {
        if def.line != definition
            || def.name != name
            || !crate::control::possible(node, src)
            || !matches!(
                node.kind(),
                "return_statement"
                    | "return_expression"
                    | "raise_statement"
                    | "throw_statement"
                    | "throw_expression"
            )
        {
            return;
        }
        let mut parent = node.parent();
        let mut branch = None;
        let mut selected_arrow = false;
        while let Some(p) = parent {
            match p.kind() {
                "function_definition"
                | "function_item"
                | "local_function_statement"
                | "method_declaration"
                | "function_declaration" => break,
                "if_statement" | "if_expression" | "switch_section" | "match_arm"
                | "catch_clause" | "except_clause" => {
                    branch.get_or_insert(line(p));
                }
                "arrow_function"
                    if p.parent().is_some_and(|var| {
                        var.kind() == "variable_declarator"
                            && line(var) == definition
                            && var
                                .child_by_field_name("name")
                                .is_some_and(|n| &src[n.byte_range()] == name)
                    }) =>
                {
                    selected_arrow = true;
                    break;
                }
                "arrow_function"
                | "lambda"
                | "lambda_expression"
                | "closure_expression"
                | "function_expression" => return,
                _ => {}
            }
            parent = p.parent();
        }
        let kind = exit_kind(node, src, selected_arrow);
        if kind == "value"
            && let Some(expr) = node.named_child(0)
            && matches!(expr.kind(), "conditional_expression" | "ternary_expression")
        {
            let arms = if lang == "python" {
                expr.named_child(0).zip(expr.named_child(2))
            } else {
                expr.child_by_field_name("consequence")
                    .zip(expr.child_by_field_name("alternative"))
            };
            if let Some((yes, no)) = arms
                && expr.named_child_count() == 3
            {
                for arm in [yes, no] {
                    // A nested throw expression is visited separately.
                    if arm.kind() != "throw_expression" {
                        exits.push(json!({"line":line(arm),"kind":value_kind(arm,src),"branch_line":line(expr)}));
                    }
                }
                return;
            }
        }
        let mut exit = json!({"line":line(node),"kind":kind});
        if let Some(at) = branch {
            exit["branch_line"] = json!(at);
        }
        exits.push(exit);
    });
    exits
}

// A return fact locates a statement. Its value may be absent or a finally
// clause may unconditionally replace it before it reaches the caller.
pub(crate) fn returns_value(exits: &[Value], at: u32) -> bool {
    matches!(exits,[e] if e["line"]==at && matches!(e["kind"].as_str(),Some("value" | "boolean" | "null")))
}

fn owner<'a>(
    card: &Card,
    methods: &'a mut [Method],
    name: &str,
    at: u32,
) -> Option<&'a mut Method> {
    let mut candidates = card.symbols.iter().zip(methods).filter(|(s, _)| {
        matches!(s.kind.as_str(), "function" | "method" | "constructor")
            && (s.line..=s.end).contains(&at)
            && (s.name == name || view::short(&s.name) == name)
    });
    let (_, method) = candidates.next()?;
    candidates.next().is_none().then_some(method)
}

// Semantic analyzers resolve targets. Only the syntax of the caller governs
// which call sites are awaited or protected by a local catch.
pub(super) struct Local {
    guards: BTreeMap<(u32, String), (Guard, bool)>,
    throws: BTreeSet<u32>,
    interrupted: BTreeMap<(u32, String), VecDeque<bool>>,
}

#[cfg(test)]
thread_local! { static PARSES: std::cell::Cell<usize> = const {std::cell::Cell::new(0)}; }

pub(super) fn extract(
    card: &Card,
    src: &str,
    previous: Option<&Arc<Local>>,
) -> (Summary, Option<Arc<Local>>) {
    let lines: Vec<_> = src.lines().collect();
    let mut methods: Vec<_> = card
        .symbols
        .iter()
        .map(|s| Method {
            name: s.name.clone(),
            line: s.line,
            asynchronous: lines
                .get(s.line.saturating_sub(1) as usize)
                .is_some_and(|v| {
                    v.split(['{', '('])
                        .next()
                        .unwrap_or_default()
                        .split_whitespace()
                        .any(|w| w == "async")
                }),
            ..Method::default()
        })
        .collect();
    let syntax = card.analyzer == "Tree-sitter";
    let has_finally = src.contains("finally");
    let inspect = syntax
        || has_finally
        || card
            .facts
            .iter()
            .any(|f| f.kind == "error" && f.name == "catch");
    let mut guards = BTreeMap::new();
    let mut receivers = BTreeMap::new();
    let mut local_throws = BTreeSet::new();
    let mut interrupted = BTreeMap::new();
    let reusable = inspect && !syntax;
    let previous = previous.filter(|_| reusable);
    if let Some(local) = previous {
        guards = local.guards.clone();
        local_throws = local.throws.clone();
        interrupted = local.interrupted.clone();
    } else if inspect {
        #[cfg(test)]
        PARSES.set(PARSES.get() + 1);
        crate::syntax::inspect(&card.language, src, |def, node| {
            let at = line(node);
            let name = match node.kind() {
                "return_statement" if !syntax && has_finally => {
                    // Adapters visit statements in source order. Two returns
                    // in the same method may share a line across a finally.
                    interrupted
                        .entry((at, def.name.clone()))
                        .or_default()
                        .push_back(matches!(guard(node, src), Guard::Replaced));
                    return;
                }
                "return_statement" | "return_expression"
                    if syntax && node.named_child_count() > 0 =>
                {
                    if !matches!(guard(node, src), Guard::Stop | Guard::Replaced)
                        && let Some(m) = owner(card, &mut methods, &def.qualified, at)
                    {
                        let detail = node
                            .named_child(0)
                            .filter(|n| n.kind() == "identifier")
                            .map(|n| src[n.byte_range()].to_owned())
                            .unwrap_or_default();
                        m.returns.push((at, detail));
                    }
                    return;
                }
                "throw_statement" | "throw_expression" | "raise_statement" => {
                    if syntax {
                        if matches!(guard(node, src), Guard::Open)
                            && let Some(expr) = node.named_child(0)
                            && let Some(name) = thrown_type(expr, src)
                            && let Some(m) = owner(card, &mut methods, &def.qualified, at)
                        {
                            m.throws.push((at, name.into()));
                        }
                        return;
                    }
                    if matches!(guard(node, src), Guard::Open) {
                        local_throws.insert(at);
                    }
                    return;
                }
                _ => {
                    let Some(id) =
                        crate::syntax::call_target(node).and_then(crate::syntax::identifier)
                    else {
                        return;
                    };
                    (line(id), &src[id.byte_range()])
                }
            };
            let mut expr = node;
            let mut awaited = false;
            while let Some(p) = expr.parent() {
                match p.kind() {
                    "await_expression" | "await" => awaited = true,
                    "parenthesized_expression" => {}
                    _ => break,
                }
                expr = p;
            }
            if syntax && let Some(parent) = expr.parent() {
                // Use the AST for direct returns and Python assignments. Literal
                // arguments and a preceding await can defeat line-based transfer.
                let result = match parent.kind() {
                    "return_statement" | "return_expression" => "return",
                    "assignment" if parent.child_by_field_name("right") == Some(expr) => parent
                        .child_by_field_name("left")
                        .filter(|n| n.kind() == "identifier")
                        .map_or("", |n| &src[n.byte_range()]),
                    _ => "",
                };
                if !result.is_empty() {
                    receivers.insert(name, result);
                }
            }
            guards
                .entry((name.0, name.1.to_owned()))
                .and_modify(|g| *g = (Guard::Stop, false))
                .or_insert_with(|| (guard(node, src), awaited));
        });
    }
    let cache = reusable.then(|| {
        previous.cloned().unwrap_or_else(|| {
            Arc::new(Local {
                guards: guards.clone(),
                throws: local_throws.clone(),
                interrupted: interrupted.clone(),
            })
        })
    });
    let mut site = |m: &mut Method, at: u32, target: Endpoint, result: &str| {
        let name = view::short(&target.name);
        let (handler, awaited) = if inspect {
            guards
                .remove(&(at, name.to_owned()))
                .unwrap_or((Guard::Stop, false))
        } else {
            let awaited = lines.get(at.saturating_sub(1) as usize).is_some_and(|s| {
                s.split_once(name)
                    .and_then(|(before, _)| before.rsplit([';', '{', '}', '(', ')', ',']).next())
                    .is_some_and(|expr| expr.split_whitespace().any(|w| w == "await"))
            });
            (Guard::Open, awaited)
        };
        let result = match (syntax, &handler) {
            (true, Guard::Stop) => "",
            (true, _) if card.language == "python" => {
                receivers.get(&(at, name)).copied().unwrap_or_default()
            }
            (true, _) => receivers.get(&(at, name)).copied().unwrap_or(result),
            _ => result,
        };
        m.calls.push(Site {
            line: at,
            target,
            handler: if matches!(handler, Guard::Replaced) {
                Guard::Stop
            } else {
                handler
            },
            awaited,
            result: if !(result == "_" && card.language == "csharp")
                && result.split('.').all(identifier)
            {
                result.into()
            } else {
                String::new()
            },
        });
    };
    if syntax {
        for e in &card.edges {
            if e.kind == "calls"
                && e.from.file == card.path
                && e.provenance != "heuristic"
                && let Some(at) = e.line
                && let Some(m) = owner(card, &mut methods, &e.from.name, at)
            {
                site(m, at, e.to.clone(), &e.result);
            }
        }
    } else {
        for f in &card.facts {
            if f.closure.is_some() || !matches!(f.kind.as_str(), "return" | "call" | "error") {
                continue;
            }
            let Some(m) = owner(card, &mut methods, &f.owner, f.line) else {
                continue;
            };
            match f.kind.as_str() {
                "call" if f.target_line > 0 && !f.target_file.is_empty() => site(
                    m,
                    f.line,
                    Endpoint {
                        file: f.target_file.clone(),
                        line: f.target_line,
                        name: f.name.rsplit('.').next().unwrap().into(),
                    },
                    &f.result,
                ),
                "return"
                    if has_finally
                        && interrupted
                            .get_mut(&(f.line, view::short(&m.name).to_owned()))
                            .and_then(VecDeque::pop_front)
                            == Some(true) => {}
                "return" => m.returns.push((
                    f.line,
                    if f.detail.split('.').all(identifier) {
                        f.detail.clone()
                    } else {
                        String::new()
                    },
                )),
                "error"
                    if f.name == "throw"
                        && identifier(&f.detail)
                        && (!inspect || local_throws.contains(&f.line)) =>
                {
                    let mut ty = f.detail.as_str();
                    if card.analyzer == "Roslyn"
                        && let Some(line) = lines.get(f.line as usize - 1)
                    {
                        ty = constructor(line, ty);
                    }
                    m.throws.push((f.line, ty.into()))
                }
                _ => {}
            }
        }
    }
    let summary = Summary(
        methods
            .into_iter()
            .zip(&card.symbols)
            .filter_map(|(m, s)| {
                matches!(s.kind.as_str(), "function" | "method" | "constructor").then_some(m)
            })
            .collect(),
    );
    (summary, cache)
}

#[derive(Clone, Copy)]
struct Caller<'a> {
    file: &'a str,
    method: &'a Method,
    site: &'a Site,
}

type Key<'a> = (&'a str, u32, &'a str);
type Incoming<'a> = BTreeMap<Key<'a>, Vec<Caller<'a>>>;

fn key<'a>(file: &'a str, m: &'a Method) -> Key<'a> {
    (file, m.line, view::short(&m.name))
}

fn incoming<'a>(graph: &'a Snapshot<'a>) -> Incoming<'a> {
    let mut incoming = Incoming::new();
    let mut counts = BTreeMap::new();
    for (&file, e) in &graph.files {
        for m in &e.outcomes.0 {
            *counts.entry(key(file, m)).or_insert(0usize) += 1;
            let mut sites = BTreeMap::new();
            for site in &m.calls {
                // Multiple calls to the same short name on one line have no
                // stable per-expression coordinates in the published index.
                sites
                    .entry((site.line, view::short(&site.target.name)))
                    .and_modify(|s| *s = None)
                    .or_insert(Some(site));
            }
            for site in sites.into_values().flatten() {
                let target = &site.target;
                let id = (target.file.as_str(), target.line, view::short(&target.name));
                incoming.entry(id).or_default().push(Caller {
                    file,
                    method: m,
                    site,
                });
            }
        }
    }
    incoming.retain(|k, _| counts.get(k) == Some(&1));
    incoming
}

#[derive(Clone, Copy)]
enum Outcome<'a> {
    Return(&'a str),
    Exception(&'a str),
}

struct Propagation<'a, 'b> {
    incoming: &'b Incoming<'a>,
    prefix: &'b str,
    report: &'b mut Report,
    budget: usize,
}

impl<'a> Propagation<'a, '_> {
    fn follow(&mut self, file: &'a str, m: &'a Method, line: u32, outcome: Outcome) {
        let mut stack = vec![(file, m, Vec::<Caller>::new())];
        while let Some((source, method, via)) = stack.pop() {
            let Some(callers) = self.incoming.get(&key(source, method)) else {
                continue;
            };
            for &caller in callers {
                if self.budget == 0 || self.report.rows.len() >= 10_000 {
                    self.report.incomplete = true;
                    return;
                }
                self.budget -= 1;
                if method.asynchronous && !caller.site.awaited
                    || std::ptr::eq(m, caller.method)
                    || via.iter().any(|c| std::ptr::eq(c.method, caller.method))
                {
                    continue;
                }
                let site = caller.site;
                let terminal = match outcome {
                    Outcome::Return(_) => match site.result.as_str() {
                        "" => continue,
                        "return" if matches!(site.handler, Guard::Stop) => continue,
                        "return" => None,
                        result => Some(("return", site.line, result)),
                    },
                    Outcome::Exception(ty) => match &site.handler {
                        Guard::Open => None,
                        Guard::Catch(at, names)
                            if names.is_empty() || names.split('|').any(|n| n == ty) =>
                        {
                            Some(("exception", *at, ty))
                        }
                        _ => continue,
                    },
                };
                let Some((kind, at, detail)) = terminal else {
                    if via.len() < 2 {
                        let mut path = via.clone();
                        path.push(caller);
                        stack.push((caller.file, caller.method, path));
                    }
                    continue;
                };
                if !scoped(file, self.prefix) && !scoped(caller.file, self.prefix) {
                    continue;
                }
                let mut data = json!({"from":m.name,"declaration":m.line,"to":caller.method.name,
                    "to_declaration":caller.method.line,"terminal":true});
                if m.returns.len() + m.throws.len() > 1 {
                    data["alternative_exits"] = json!(
                        m.returns
                            .iter()
                            .map(|(n, _)| (*n, "return"))
                            .chain(m.throws.iter().map(|(n, _)| (*n, "exception")))
                            .filter(|(n, _)| *n != line)
                            .take(8)
                            .collect::<Vec<_>>()
                    );
                    data["exit_count"] = json!(m.returns.len() + m.throws.len());
                }
                match outcome {
                    Outcome::Return(value) => {
                        data["returned"] = json!(value);
                        data["result"] = json!(detail);
                    }
                    Outcome::Exception(ty) => data["exception"] = json!(ty),
                }
                if !via.is_empty() || matches!(outcome, Outcome::Exception(_)) {
                    data["via"] = via
                        .iter()
                        .chain([&caller])
                        .map(|c| {
                            json!({"file":c.file,"line":c.site.line,
                            "symbol":c.method.name,"declaration":c.method.line})
                        })
                        .collect();
                }
                self.report.rows.push(
                    Row::new(
                        kind,
                        file,
                        line,
                        format!("{} → {} · {detail}", m.name, caller.method.name),
                        "inferred",
                        (via.len() + 1) as u8,
                    )
                    .to(caller.file, at)
                    .data(data),
                );
            }
        }
    }
}

pub(super) fn connect(graph: &Snapshot, prefix: &str, kind: &str, report: &mut Report) {
    let incoming = incoming(graph);
    let mut walk = Propagation {
        incoming: &incoming,
        prefix,
        report,
        budget: 50_000,
    };
    for (&file, entry) in &graph.files {
        for method in &entry.outcomes.0 {
            if !incoming.contains_key(&key(file, method)) {
                continue;
            }
            let returns = method
                .returns
                .iter()
                .filter(|_| matches!(kind, "all" | "return"))
                .map(|(line, value)| (*line, Outcome::Return(value)));
            let throws = method
                .throws
                .iter()
                .filter(|_| matches!(kind, "all" | "exception"))
                .map(|(line, ty)| (*line, Outcome::Exception(ty)));
            for (line, outcome) in returns.chain(throws) {
                walk.follow(file, method, line, outcome);
                if walk.budget == 0 || walk.report.rows.len() >= 10_000 {
                    walk.report.incomplete = true;
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(index: &Index, kind: &str) -> Report {
        let snapshot = Snapshot {
            registrations_ready: true,
            files: index.files.iter().map(|(f, e)| (f.as_str(), e)).collect(),
            verified: BTreeMap::new(),
        };
        let mut report = Report::default();
        connect(&snapshot, "", kind, &mut report);
        report
    }

    fn put(
        root: &Path,
        index: &mut Index,
        file: &str,
        body: &str,
        symbols: Value,
        facts: Value,
    ) -> Result<()> {
        fs::write(root.join(file), body)?;
        let card = serde_json::from_value(json!({
            "schema":SCHEMA, "path":file,"sha256":digest(body.as_bytes()), "lines":body.lines().count(),
            "language":if file.ends_with(".cs") {"csharp"} else {"typescript"},
            "analyzer":if file.ends_with(".cs") {"Roslyn"} else {"TypeScript"},
            "symbols":symbols, "facts":facts, "edges":[]
        }))?;
        index.remember(root, &card);
        Ok(())
    }

    #[test]
    fn sites26_exits_omit_statically_unreachable_returns() {
        let exits = function_exits(
            "run.ts",
            "function run() { while (false) {return null;} return true; }",
            1,
            "run",
        );
        assert_eq!(exits.len(), 1);
        assert_eq!(exits[0]["kind"], "boolean");
    }

    #[test]
    fn exits22_show_both_arms_of_a_conditional_return() {
        for (file, src) in [
            (
                "t.cs",
                "class C { int? run(bool ok) {\nreturn ok\n ? 5\n : null;\n} }",
            ),
            ("t.js", "function run(ok) {\nreturn ok ? 5 : null;\n}"),
            ("t.py", "def run(ok):\n    return 5 if ok else None\n"),
        ] {
            let exits = function_exits(file, src, 1, "run");
            assert_eq!(exits.len(), 2, "{file} {exits:?}");
            assert_eq!(exits[0]["kind"], "value");
            assert_eq!(exits[1]["kind"], "null");
            assert_eq!(exits[0]["branch_line"], 2);
            assert_eq!(exits[1]["line"], if file == "t.cs" { 4 } else { 2 });
        }
    }

    #[test]
    fn exits22_distinguish_returned_flags_and_thrown_errors_in_the_selected_callback() {
        let src = "const run = (x) => {\n if (x) return true;\n if (!x) throw new Error('confidential');\n return false;\n}";
        let exits = function_exits("code.js", src, 1, "run");
        assert_eq!(
            exits
                .iter()
                .map(|e| e["kind"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["boolean", "exception", "boolean"]
        );
        assert!(
            !serde_json::to_string(&exits)
                .unwrap()
                .contains("confidential")
        );
    }

    #[test]
    fn forwarded_result_reaches_only_concrete_receivers_and_tracks_edits() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let file = "shop.py";
        let body = "def price(n):\n    return n\ndef quote(n):\n    return price(n)\ndef pay(n):\n    total = quote(n)\ndef adjust(n):\n    return price(n) + 1\ndef show(n):\n    amount = adjust(n)\n    changed = not quote(n)\n";
        fs::write(root.join(file), body)?;
        let mut engine = index::Engine::open(root)?;
        engine.refresh(root, &Paths::new())?;
        let query = || -> Result<Value> {
            Ok(read(serde_json::from_value(
                json!({"project_path":root,"level":"symbol",
                "path":file,"symbol":"price","kind":"return","direction":"outgoing"}),
            )?)?)
        };
        let page = query()?;
        assert_eq!(page["total"], 1, "{page}");
        let row = &page["rows"][0];
        assert_eq!(row["data"]["result"], "total", "{row}");
        assert_eq!(row["data"]["returned"], "n");
        assert_eq!(row["line"], 2);
        assert_eq!(row["to"]["line"], 6);
        assert_eq!(row["depth"], 2);
        assert_eq!(row["provenance"], "inferred");
        assert_eq!(
            row["data"]["via"],
            json!([
                {"file":file,"symbol":"quote","declaration":3,"line":4},
                {"file":file,"symbol":"pay","declaration":5,"line":6}
            ])
        );
        fs::write(
            root.join(file),
            body.replacen("return n", "if n:\n        return n\n    return 0", 1),
        )?;
        engine.refresh(root, &Paths::from([file.into()]))?;
        let split = query()?;
        assert_eq!(split["rows"][0]["data"]["exit_count"], 2, "{split}");
        assert_eq!(
            split["rows"][0]["data"]["alternative_exits"],
            json!([[4, "return"]])
        );
        fs::write(
            root.join(file),
            body.replace("return price(n)", "return 2 * price(n)"),
        )?;
        engine.refresh(root, &Paths::from([file.into()]))?;
        assert_eq!(query()?["total"], 0);
        Ok(())
    }

    #[test]
    fn forwarded_result_requires_await_and_skips_discards() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::write(
            root.join("shop.py"),
            "async def price(n):\n    return n\nasync def quote():\n    return await price(3)\nasync def pay():\n    total = await quote()\nasync def wrong():\n    future = quote()\n",
        )?;
        fs::write(
            root.join("Shop.cs"),
            "class Shop {\n int Price(int n) { return n; }\n int Quote() { return Price(3); }\n void Pay() { var total = Quote(); }\n void Skip() { _ = Quote(); }\n}",
        )?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        for (file, symbol) in [("Shop.cs", "Price"), ("shop.py", "price")] {
            let page = read(serde_json::from_value(
                json!({"project_path":root,"level":"symbol",
                "path":file,"symbol":symbol,"kind":"return","direction":"outgoing"}),
            )?)?;
            assert_eq!(page["total"], 1, "{file} {page}");
            assert_eq!(page["rows"][0]["data"]["result"], "total", "{page}");
        }
        Ok(())
    }

    #[test]
    fn qualified_exceptions_cannot_cross_modules() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::write(
            root.join("shop.py"),
            "def fail():\n    raise alpha.Failure()\ndef use():\n    try: fail()\n    except (alpha.Failure, KeyError): pass\ndef skip():\n    try: fail()\n    except (beta.Failure, KeyError): pass\n",
        )?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        let page = read(serde_json::from_value(json!({"project_path":root,
            "level":"symbol","kind":"exception"}))?)?;
        assert_eq!(page["total"], 1, "{page}");
        assert_eq!(page["rows"][0]["to"]["line"], 5);
        assert_eq!(page["rows"][0]["data"]["exception"], "alpha.Failure");
        Ok(())
    }

    #[test]
    fn forwarded_result_stops_at_a_replacing_finally() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::write(
            root.join("shop.py"),
            "def price(): return 3\ndef quote():\n    try: return price()\n    finally: return 0\ndef clean():\n    try: return price()\n    finally: pass\ndef pay():\n    lost = quote()\n    total = clean()\n",
        )?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        let page = read(serde_json::from_value(json!({"project_path":root,
            "level":"symbol","path":"shop.py","symbol":"price","kind":"return","direction":"outgoing"}))?)?;
        assert_eq!(page["total"], 1, "{page}");
        assert_eq!(page["rows"][0]["data"]["result"], "total");
        Ok(())
    }

    #[test]
    fn replacing_finally_preserves_the_local_assignment() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::write(
            root.join("shop.py"),
            "def price(): return 3\ndef pay():\n    try: total = price()\n    finally: return 0\n",
        )?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        let page = read(serde_json::from_value(json!({"project_path":root,
            "level":"symbol","path":"shop.py","symbol":"price","kind":"return","direction":"outgoing"}))?)?;
        assert_eq!(page["total"], 1, "{page}");
        assert_eq!(page["rows"][0]["data"]["result"], "total");
        Ok(())
    }

    #[test]
    fn semantic_finally_replaces_only_the_interrupted_return() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut index = Index::default();
        put(
            dir.path(),
            &mut index,
            "shop.ts",
            "function quote(x:number){try {return x;} finally {return 0;}}\nfunction pay(){ const total = quote(4); }",
            json!([{"name":"quote","kind":"function","line":1,"end":1},
                {"name":"pay","kind":"function","line":2,"end":2}]),
            json!([{"owner":"quote","kind":"return","name":"x","line":1,"detail":"x"},
                {"owner":"quote","kind":"return","name":"return","line":1},
                {"owner":"pay","kind":"call","name":"quote","line":2,"target_file":"shop.ts","target_line":1,"result":"total"}]),
        )?;
        let rows = report(&index, "return").rows;
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].data["result"], "total");
        assert_eq!(rows[0].data["returned"], "");
        Ok(())
    }

    #[test]
    fn semantic_forwarding_observes_finally_without_a_catch() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut index = Index::default();
        for (cleanup, forwarded) in [("cleanup();", true), ("return 0;", false)] {
            put(
                dir.path(),
                &mut index,
                "shop.ts",
                &format!(
                    "function price() {{ return 3; }}\nfunction quote() {{ try {{ return price(); }} finally {{ {cleanup} }} }}\nfunction pay() {{ const total = quote(); }}"
                ),
                json!([{"name":"price","kind":"function","line":1,"end":1},
                    {"name":"quote","kind":"function","line":2,"end":2},
                    {"name":"pay","kind":"function","line":3,"end":3}]),
                json!([{"owner":"price","kind":"return","name":"return","line":1},
                    {"owner":"quote","kind":"call","name":"price","line":2,"target_file":"shop.ts","target_line":1,"result":"return"},
                    {"owner":"pay","kind":"call","name":"quote","line":3,"target_file":"shop.ts","target_line":2,"result":"total"}]),
            )?;
            let rows = report(&index, "return").rows;
            assert_eq!(
                rows.iter().any(|r| r.data["result"] == "total"),
                forwarded,
                "{rows:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn typed_handlers_match_only_explicit_alternatives() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::write(
            root.join("shop.py"),
            "def fail():\n    raise ValueError('PRIVATE')\ndef use():\n    try:\n        fail()\n    except (TypeError, ValueError) as err:\n        pass\ndef skip():\n    try:\n        fail()\n    except (TypeError, KeyError):\n        pass\n",
        )?;
        fs::write(
            root.join("Shop.java"),
            "class Shop {\n void fail() {\n throw new IllegalStateException();\n }\n void use() {\n try {\n fail();\n } catch (final IllegalArgumentException | IllegalStateException ex) {}\n }\n void skip() {\n try {\n fail();\n } catch (IllegalArgumentException | NullPointerException ex) {}\n }\n}",
        )?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        let page = read(serde_json::from_value(json!({"project_path":root,
            "level":"symbol","kind":"exception"}))?)?;
        let rows = page["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 2, "{page}");
        for (file, at) in [("shop.py", 6), ("Shop.java", 8)] {
            assert!(
                rows.iter().any(|r| r["file"] == file
                    && r["to"]["line"] == at
                    && r["provenance"] == "inferred"),
                "{page}"
            );
        }
        assert!(!page.to_string().contains("PRIVATE"));
        Ok(())
    }

    #[test]
    fn roslyn_preserves_the_qualified_constructor_for_handlers() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut index = Index::default();
        for (namespace, expected) in [("System", 1), ("Other", 0)] {
            put(
                dir.path(),
                &mut index,
                "Shop.cs",
                &format!(
                    "class Shop {{\n void Fail() {{ throw new System.InvalidOperationException(); }}\n void Use() {{ try {{ Fail(); }} catch ({namespace}.InvalidOperationException) {{}} }}\n}}"
                ),
                json!([{"name":"Shop::Fail","kind":"method","line":2,"end":2},
                    {"name":"Shop::Use","kind":"method","line":3,"end":3}]),
                json!([{"owner":"Fail","kind":"error","name":"throw","line":2,"detail":"InvalidOperationException"},
                    {"owner":"Use","kind":"call","name":"Shop.Fail","line":3,"target_file":"Shop.cs","target_line":2},
                    {"owner":"Use","kind":"error","name":"catch","line":3,"detail":"InvalidOperationException"}]),
            )?;
            let rows = report(&index, "exception").rows;
            assert_eq!(rows.len(), expected, "{rows:?}");
            if expected == 1 {
                assert_eq!(
                    rows[0].data["exception"],
                    "System.InvalidOperationException"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn shifting_a_target_reuses_the_local_catch_and_preserves_receiver_lines() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let provider =
            "class A {\n public static int Rate() {\n throw new System.ArgumentException();\n }\n}";
        let caller = "class B {\n public int Read() {\n try {\n var total = A.Rate();\n return total;\n } catch(System.ArgumentException) { return 0; }\n }\n}";
        fs::write(root.join("a.cs"), provider)?;
        fs::write(root.join("b.cs"), caller)?;
        let mut engine = index::Engine::open(root)?;
        engine.refresh(root, &Paths::new())?;
        let parses = PARSES.get();
        assert_eq!(parses, 1);
        let call_line = |idx: &Index| idx.files["b.cs"].outcomes.0[0].calls[0].target.line;
        assert_eq!(call_line(Index::load(root)?.as_ref()), 2);
        assert_eq!(
            report(Index::load(root)?.as_ref(), "exception").rows.len(),
            1
        );
        fs::write(root.join("a.cs"), format!("\n{provider}"))?;
        engine.refresh(root, &Paths::from(["a.cs".into()]))?;
        assert_eq!(call_line(Index::load(root)?.as_ref()), 3);
        assert_eq!(PARSES.get(), parses);
        fs::write(root.join("b.cs"), format!("\n{caller}"))?;
        engine.refresh(root, &Paths::from(["b.cs".into()]))?;
        assert_eq!(PARSES.get(), parses + 1);
        assert!(matches!(
            Index::load(root)?.files["b.cs"].outcomes.0[0].calls[0].handler,
            Guard::Catch(7, _)
        ));
        Ok(())
    }

    #[test]
    fn result_binds_the_exact_overload_and_call_site_only() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let mut index = Index::default();
        let symbols = json!([{"name":"Api::load","kind":"method","line":2,"end":2},
            {"name":"Api::load","kind":"method","line":3,"end":3}]);
        put(
            root,
            &mut index,
            "api.cs",
            "class Api {\n int load(){return a;}\n int load(int n){return b;}\n}",
            symbols,
            json!([
                {"owner":"load","name":"a","kind":"return","line":2,"detail":"a"},
                {"owner":"load","name":"b","kind":"return","line":3,"detail":"b"}
            ]),
        )?;
        let call = json!({"owner":"run","kind":"call","name":"Api.load","line":3,"target_file":"api.cs","target_line":3,"result":"value"});
        let caller = |index: &mut Index, facts| {
            put(
                root,
                index,
                "use.cs",
                "class Use {\n void run(){\n var value = api.load(n);\n }\n}",
                json!([{"name":"Use::run","kind":"method","line":2,"end":4}]),
                facts,
            )
        };
        caller(&mut index, json!([call]))?;
        let rows = report(&index, "return").rows;
        assert_eq!(rows.len(), 1, "{rows:?}");
        let row = &rows[0];
        assert_eq!(
            (&*row.file, row.line, &*row.provenance),
            ("api.cs", 3, "inferred")
        );
        let dest = row.to.as_ref().unwrap();
        assert_eq!((&*dest.file, dest.line), ("use.cs", 3));
        assert_eq!(row.data["result"], "value");
        assert_eq!(row.data["returned"], "b");
        assert_eq!(row.data["to"], "Use::run");
        caller(&mut index, json!([call, call]))?;
        assert!(report(&index, "return").rows.is_empty());
        let mut missing = call;
        missing["target_file"] = json!("external.cs");
        caller(&mut index, json!([missing]))?;
        assert!(report(&index, "return").rows.is_empty());
        Ok(())
    }

    #[test]
    fn exceptions_stop_at_the_nearest_protected_caller_or_uncertain_boundary() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let mut index = Index::default();
        let throw = |idx: &mut Index, detail: &str| {
            put(
                root,
                idx,
                "api.cs",
                "class Api {\n void save(){\n throw new InvalidDataException(\"PRIVATE\");\n }\n}",
                json!([{"name":"Api::save","kind":"method","line":2,"end":4}]),
                json!([{"owner":"save","kind":"error","name":"throw","line":3,"detail":detail}]),
            )
        };
        throw(&mut index, "InvalidDataException")?;
        put(
            root,
            &mut index,
            "mid.cs",
            "class Mid {\n void send(){\n api.save();\n }\n}",
            json!([{"name":"Mid::send","kind":"method","line":2,"end":4}]),
            json!([{"owner":"send","kind":"call","name":"Api.save","line":3,"target_file":"api.cs","target_line":2}]),
        )?;
        let catch = |idx: &mut Index, clause: &str| {
            put(
                root,
                idx,
                "use.cs",
                &format!(
                    "class Use {{\n void run(){{\n try {{\n mid.send();\n }} {clause} {{}}\n }}\n}}"
                ),
                json!([{"name":"Use::run","kind":"method","line":2,"end":6}]),
                json!([{"owner":"run","kind":"call","name":"Mid.send","line":4,"target_file":"mid.cs","target_line":2},
                {"owner":"run","kind":"error","name":"catch","line":5}]),
            )
        };
        catch(&mut index, "catch (InvalidDataException ex)")?;
        let rows = report(&index, "exception").rows;
        assert_eq!(rows.len(), 1, "{rows:?}");
        let row = &rows[0];
        assert_eq!((&*row.file, row.line), ("api.cs", 3));
        assert_eq!(row.to.as_ref().unwrap().line, 5);
        assert_eq!(row.data["via"][0]["symbol"], "Mid::send");
        assert_eq!(row.data["exception"], "InvalidDataException");
        assert!(!row.data.to_string().contains("PRIVATE"));
        catch(&mut index, "catch (Other ex)")?;
        assert!(report(&index, "exception").rows.is_empty());
        catch(&mut index, "catch (InvalidDataException ex) when (enabled)")?;
        assert!(report(&index, "exception").rows.is_empty());
        catch(&mut index, "catch")?;
        assert_eq!(report(&index, "exception").rows.len(), 1);
        catch(&mut index, "catch (System.Exception ex)")?;
        assert_eq!(report(&index, "exception").rows.len(), 1);
        throw(&mut index, "")?;
        assert!(report(&index, "exception").rows.is_empty());
        Ok(())
    }

    #[test]
    fn async_rejection_requires_an_await_at_the_protected_site() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let mut index = Index::default();
        put(
            root,
            &mut index,
            "api.ts",
            "async function fetchIt(){\n throw new Error('PRIVATE');\n}",
            json!([{"name":"fetchIt","kind":"function","line":1,"end":3}]),
            json!([{"owner":"fetchIt","kind":"error","name":"throw","line":2,"detail":"Error"}]),
        )?;
        for (prefix, expected) in [("", 0), ("await start(); ", 0), ("await ", 1)] {
            put(
                root,
                &mut index,
                "run.ts",
                &format!(
                    "async function run(){{\n try {{\n {prefix}fetchIt();\n }} catch(e) {{}}\n}}"
                ),
                json!([{"name":"run","kind":"function","line":1,"end":5}]),
                json!([{"owner":"run","kind":"call","name":"fetchIt","line":3,"target_file":"api.ts","target_line":1},
                    {"owner":"run","kind":"error","name":"catch","line":4}]),
            )?;
            assert_eq!(report(&index, "all").rows.len(), expected, "{prefix}");
        }
        Ok(())
    }

    #[test]
    fn tree_sitter_does_not_infer_a_thrown_type_from_a_factory() -> Result<()> {
        let body = "function price(n) {\n if (n < 0) throw factory();\n throw new RangeError();\n}";
        let card = serde_json::from_value(json!({
            "schema":SCHEMA, "path":"shop.js","sha256":digest(body.as_bytes()), "lines":4,
            "language":"javascript", "analyzer":"Tree-sitter",
            "symbols":[{"name":"price","kind":"function","line":1,"end":4}], "edges":[]
        }))?;
        let (summary, _) = extract(&card, body, None);
        assert_eq!(summary.0[0].throws, [(3, "RangeError".into())]);
        Ok(())
    }

    #[test]
    fn tree_sitter_handles_python_try_scope_without_mixing_other_calls() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::write(
            root.join("shop.py"),
            "def price(n):\n    if n < 0:\n        raise ValueError('PRIVATE')\n    return n\n\ndef checkout(n):\n    price(n)\n    try:\n        amount = price(n)\n    except ValueError:\n        pass\n",
        )?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        let index = Index::load(root)?;
        let ret = report(&index, "return").rows;
        assert_eq!(ret.len(), 1, "{ret:?}");
        assert_eq!(ret[0].to.as_ref().unwrap().line, 9);
        let errs = report(&index, "exception").rows;
        assert_eq!(errs.len(), 1, "{errs:?}");
        assert_eq!(errs[0].to.as_ref().unwrap().line, 10);
        assert_eq!(errs[0].data["via"][0]["line"], 9);
        Ok(())
    }
}
