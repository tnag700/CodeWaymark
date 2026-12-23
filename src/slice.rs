//! Demand-driven static candidates. Cache only the syntax of a method. Every
//! invocation joins its own compiler facts and carries its own actual arguments.
use super::*;
use crate::{control, syntax};
use serde_json::{Value, json};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Instant;
use tree_sitter::Node;

const METHODS: usize = 64;
pub(super) const DEPTH: usize = 8;
const NODES: usize = 10_000;
const ROWS: usize = 128;
const TIME_MS: u64 = 2000;

pub(crate) fn attach_control(
    file: &str,
    line: u32,
    label: String,
    mut data: Value,
) -> crate::report::Row {
    if data["status"] == "ok"
        && let Some(id) = control_id(file, &data)
    {
        data["control_dependency_id"] = json!(id);
    }
    crate::report::Row::new("control_dependency", file, line, label, "static", 0).data(data)
}

// Physical CFG ordinals, edge labels and diagnostics may change independently
// of the predicate. Hash the truth table in predicate order within this snapshot.
fn control_id(file: &str, data: &Value) -> Option<String> {
    let branches = data["branches"].as_array()?;
    let mut reaches = [None; 2];
    for branch in branches {
        let value = branch["value"].as_bool()?;
        reaches[value as usize] = Some(branch["current_iteration"].as_bool()?);
    }
    if branches.len() != 2 || reaches[0]? == reaches[1]? {
        return None;
    }
    let condition = &data["condition"];
    let scope = &data["scope"];
    let key = json!([
        "control/v1",
        file,
        data["sha256"],
        data["inputs_sha256"],
        data["action"],
        scope["kind"],
        scope["span"],
        condition["span"],
        condition["text"],
        condition["symbol"],
        data["required_before"],
        reaches,
        data["assumptions"]
    ]);
    Some(digest(key.to_string().as_bytes()))
}

// A site is shared by the graph and the slice. An invocation of that site
// also depends on its parent context and actual arguments.
pub(super) fn call_id(caller: &Card, site: &Fact) -> String {
    digest(
        json!([
            "call/v1",
            caller.path,
            caller.sha256,
            site.span,
            site.target_file,
            site.symbol_id,
            site.implementation_id
        ])
        .to_string()
        .as_bytes(),
    )
}

#[derive(Clone, Serialize)]
struct Guard {
    line: u32,
    test: String,
    branch: bool,
}

#[derive(Default)]
struct Summary {
    ops: Vec<Op>,
    nodes: usize,
}

#[derive(Clone)]
struct Argument {
    parameter: Option<String>,
    input: String,
    origins: Vec<String>,
}

#[derive(Clone)]
struct Op {
    line: u32,
    span: Option<[u32; 2]>,
    origins: Vec<String>,
    conditions: Vec<Guard>,
    kind: &'static str,
    input: String,
    target: String,
    args: Vec<Argument>,
    receiver: Option<String>,
    producer: Option<(u32, String)>,
}

fn line(node: Node<'_>) -> u32 {
    node.start_position().row as u32 + 1
}

fn children(n: Node<'_>) -> impl Iterator<Item = Node<'_>> {
    (0..n.named_child_count() as u32)
        .filter_map(move |i| n.named_child(i))
        .filter(|n| !n.is_extra())
}

fn unwrap(mut node: Node<'_>) -> Node<'_> {
    while matches!(
        node.kind(),
        "parenthesized_expression" | "await_expression" | "arrow_expression_clause"
    ) {
        let Some(child) = children(node).next() else {
            break;
        };
        node = child;
    }
    node
}

// Only paths and a finite set of literal kinds leave the parser.
fn atom(src: &str, node: Node<'_>) -> String {
    let n = unwrap(node);
    let text = &src[n.byte_range()];
    match n.kind() {
        "tuple_expression" => "tuple".into(),
        "object_creation_expression"
        | "implicit_object_creation_expression"
        | "anonymous_object_creation_expression"
        | "new_expression"
        | "object" => "new".into(),
        "shorthand_property_identifier"
        | "identifier"
        | "property_identifier"
        | "member_access_expression"
        | "member_expression"
        | "boolean_literal"
        | "true"
        | "false"
        | "null_literal"
        | "null"
        | "this"
            if text.len() <= 160 && text.split('.').all(identifier) =>
        {
            text.into()
        }
        _ => "?".into(),
    }
}

// An indexed write identifies the container. Never export the literal key
// or assume an indexer is the same storage as a named property.
fn indexed_target(src: &str, n: Node<'_>) -> Option<String> {
    if !matches!(
        n.kind(),
        "element_access_expression" | "subscript_expression"
    ) {
        return None;
    }
    let mut parts = children(n);
    let base = parts.next()?;
    if base.kind() != "identifier" {
        return None;
    }
    let mut key = parts.next()?;
    if key.kind() == "bracketed_argument_list" {
        let mut args = children(key);
        key = children(args.next()?).next()?;
        if args.next().is_some() {
            return None;
        }
    }
    if !matches!(
        key.kind(),
        "string_literal" | "string" | "number" | "integer_literal"
    ) && atom(src, key) == "?"
    {
        return None;
    }
    let name = atom(src, base);
    (name != "?").then(|| format!("{name}[]"))
}

fn guard(src: &str, node: Node<'_>, branch: bool) -> Guard {
    let n = unwrap(node);
    if matches!(n.kind(), "prefix_unary_expression" | "unary_expression")
        && n.child(0).is_some_and(|op| op.kind() == "!")
        && let Some(inner) = children(n).next()
    {
        return Guard {
            line: line(n),
            test: atom(src, inner),
            branch: !branch,
        };
    }
    Guard {
        line: line(n),
        test: atom(src, n),
        branch,
    }
}

struct Builder<'a> {
    source: &'a str,
    offsets: syntax::Offsets,
    flow: control::Flow,
    summary: Summary,
    guards: Vec<Guard>,
    switch_break: bool,
}

impl Builder<'_> {
    fn origins(&self, n: Node<'_>) -> Vec<String> {
        let expr = unwrap(n);
        if expr.kind() == "identifier" {
            self.flow.sources(expr.start_byte()).unwrap_or_default()
        } else {
            Vec::new()
        }
    }

    fn push(&mut self, n: Node<'_>, kind: &'static str, input: &str, target: &str) {
        self.summary.ops.push(Op {
            line: line(n),
            span: None,
            origins: if matches!(kind, "write" | "local" | "return") {
                self.origins(n)
            } else {
                Vec::new()
            },
            conditions: self.guards.clone(),
            kind,
            input: input.into(),
            target: target.into(),
            args: vec![],
            receiver: None,
            producer: None,
        });
    }

    fn call(&mut self, n: Node<'_>, target: &str) -> Option<()> {
        let func = syntax::call_target(n)?;
        let name = atom(self.source, syntax::identifier(func)?);
        let mut args = vec![];
        for arg in children(n.child_by_field_name("arguments")?) {
            let mut expr = arg;
            if arg.kind() == "argument" {
                if arg
                    .children(&mut arg.walk())
                    .any(|n| matches!(n.kind(), "ref" | "out" | "in"))
                {
                    return None;
                }
                expr = children(arg).last()?;
            }
            args.push(Argument {
                parameter: None,
                input: atom(self.source, expr),
                origins: self.origins(expr),
            });
            if args.len() > 32 {
                return None;
            }
        }
        let receiver = func
            .child_by_field_name("expression")
            .or_else(|| func.child_by_field_name("object"))
            .map(unwrap);
        if let Some(choice) =
            receiver.filter(|r| matches!(r.kind(), "conditional_expression" | "ternary_expression"))
        {
            for (field, yes) in [("consequence", true), ("alternative", false)] {
                self.guards.push(guard(
                    self.source,
                    choice.child_by_field_name("condition")?,
                    yes,
                ));
                let object = atom(self.source, choice.child_by_field_name(field)?);
                self.push(n, "receiver", &object, &name);
                self.summary.ops.last_mut()?.args = args.clone();
                self.guards.pop();
            }
        }
        // Receiver and argument evaluation can change a later argument such
        // as row.text before the outer call sees it.
        let receiver = receiver.map(|n| atom(self.source, n));
        if receiver.as_deref() == Some("?") || args.iter().any(|arg| arg.input == "?") {
            self.push(n, "field_barrier", "", "opaque call expression");
        }
        self.push(n, "call", &name, target);
        let op = self.summary.ops.last_mut()?;
        op.span = Some(self.offsets.span(n));
        op.args = args;
        op.receiver = receiver;
        op.producer = op
            .receiver
            .as_deref()
            .filter(|id| *id != "?")
            .and_then(|id| receiver::producer(self.source, n, id))
            .map(|(line, name)| (line, name.to_owned()));
        Some(())
    }

    // A spread or a computed key can overwrite earlier properties.
    fn initializer(&mut self, expr: Node<'_>, target: &str) -> Option<()> {
        if children(expr).any(|n| {
            matches!(n.kind(), "argument_list" | "arguments") && children(n).next().is_some()
        }) {
            self.push(expr, "gap", "", "constructor arguments unresolved");
        }
        let fields = if matches!(
            expr.kind(),
            "object" | "anonymous_object_creation_expression"
        ) {
            expr
        } else if let Some(init) = children(expr).find(|n| n.kind() == "initializer_expression") {
            init
        } else {
            return Some(());
        };
        if !identifier(target) {
            self.push(expr, "gap", "", "local object fields not propagated");
            return Some(());
        }
        let mut direct = Vec::new();
        let mut members = children(fields);
        while let Some(field) = members.next() {
            self.summary.nodes += 1;
            if self.summary.nodes > NODES || self.summary.ops.len() + direct.len() >= 512 {
                return None;
            }
            let pair = match field.kind() {
                "pair" => field
                    .child_by_field_name("key")
                    .zip(field.child_by_field_name("value")),
                "assignment_expression" => field
                    .child_by_field_name("left")
                    .zip(field.child_by_field_name("right")),
                "shorthand_property_identifier" => Some((field, field)),
                "identifier" if fields.kind() == "anonymous_object_creation_expression" => {
                    let value = if field.next_sibling().is_some_and(|s| s.kind() == "=") {
                        members.next()?
                    } else {
                        field
                    };
                    Some((field, value))
                }
                "member_access_expression"
                    if fields.kind() == "anonymous_object_creation_expression" =>
                {
                    field.child_by_field_name("name").map(|key| (key, field))
                }
                _ => None,
            };
            let Some((key, value)) = pair.filter(|(k, _)| {
                matches!(
                    k.kind(),
                    "identifier" | "property_identifier" | "shorthand_property_identifier"
                )
            }) else {
                self.push(field, "gap", "", "computed or unsupported object field");
                if fields.kind() == "object" {
                    direct.clear();
                }
                continue;
            };
            let name = atom(self.source, key);
            let input = atom(self.source, value);
            direct.retain(|(_, prev, _)| *prev != name);
            if name == "?" || matches!(input.as_str(), "?" | "new" | "tuple") {
                self.push(field, "gap", "", "unsupported object field value");
            } else {
                direct.push((field, name, input));
            }
        }
        for (field, name, input) in direct {
            if target == "return" {
                self.push(field, "return_field", &input, &name);
            } else {
                self.push(field, "local_field", &input, &format!("{target}.{name}"));
            }
        }
        Some(())
    }

    fn expression(&mut self, n: Node<'_>, kind: &'static str, target: &str) -> Option<()> {
        if self.guards.len() > 32 || self.summary.ops.len() >= 512 {
            return None;
        }
        let expr = unwrap(n);
        if matches!(
            expr.kind(),
            "lambda_expression" | "arrow_function" | "function_expression"
        ) {
            self.push(expr, "barrier", "", "closure captures unresolved");
        }
        if syntax::call_target(expr).is_some() {
            return self.call(expr, target);
        }
        if matches!(expr.kind(), "conditional_expression" | "ternary_expression") {
            for (field, yes) in [("consequence", true), ("alternative", false)] {
                let value = expr.child_by_field_name(field)?;
                self.guards.push(guard(
                    self.source,
                    expr.child_by_field_name("condition")?,
                    yes,
                ));
                self.expression(value, kind, target)?;
                self.guards.pop();
            }
        } else {
            let input = atom(self.source, expr);
            if input == "?" && expr.named_child_count() > 0 {
                self.push(
                    expr,
                    "field_barrier",
                    "",
                    "opaque expression may alias an object",
                );
            }
            if input == "new" {
                if kind != "return" {
                    self.push(n, kind, &input, target);
                    return self.initializer(expr, target);
                }
                self.initializer(expr, target)?;
            }
            self.push(n, kind, &input, target);
        }
        Some(())
    }

    // On an unsupported break or continue, preserve unrelated values only
    // if every statement is a simple local assignment or a jump.
    fn loop_targets(&self, n: Node<'_>) -> Option<Vec<String>> {
        let test = n.child_by_field_name("condition")?;
        if !matches!(
            unwrap(test).kind(),
            "identifier" | "boolean_literal" | "true" | "false"
        ) {
            return None;
        }
        let body = n.child_by_field_name("body")?;
        let mut names = Vec::new();
        let block = matches!(body.kind(), "block" | "statement_block");
        if !block && body.kind() != "expression_statement" {
            return None;
        }
        for (i, stmt) in children(body).enumerate() {
            if i >= 128 {
                return None;
            }
            if matches!(stmt.kind(), "break_statement" | "continue_statement") {
                continue;
            }
            let write = if block && stmt.kind() == "expression_statement" {
                children(stmt).next()?
            } else {
                stmt
            };
            if write.kind() != "assignment_expression"
                || write.child_by_field_name("left")?.kind() != "identifier"
                || !matches!(
                    unwrap(write.child_by_field_name("right")?).kind(),
                    "identifier" | "boolean_literal" | "true" | "false"
                )
            {
                return None;
            }
            names.push(atom(self.source, write.child_by_field_name("left")?));
        }
        Some(names)
    }

    // Model a possible element, never a concrete iteration or the state after it.
    fn each(&mut self, n: Node<'_>, depth: usize) -> Option<()> {
        let binding = n.child_by_field_name("left")?;
        let collection = n.child_by_field_name("right")?;
        let body = n.child_by_field_name("body")?;
        let item = atom(self.source, binding);
        let source = atom(self.source, collection);
        let is_of =
            n.kind() == "foreach_statement" || n.children(&mut n.walk()).any(|x| x.kind() == "of");
        let block = matches!(body.kind(), "block" | "statement_block");
        let statement = if block {
            children(body).next()
        } else {
            Some(body)
        };
        if is_of
            && identifier(&item)
            && source.split('.').all(identifier)
            && source != "new"
            && let Some(expr) = statement.filter(|x| {
                x.kind() == "expression_statement" && (!block || children(body).count() == 1)
            })
            && children(expr)
                .next()
                .is_some_and(|v| syntax::call_target(v).is_some())
        {
            self.push(binding, "enter", "", &item);
            self.push(collection, "element", &source, &item);
            self.guards.push(Guard {
                line: line(n),
                test: "foreach".into(),
                branch: true,
            });
            self.walk(expr, depth + 1)?;
            self.guards.pop();
            self.push(binding, "leave", "", &item);
        }
        self.push(n, "barrier", "", n.kind());
        Some(())
    }

    // True terminates this arm. A sibling after an early return inherits the
    // opposite condition, never a value assigned only on the terminated arm.
    fn walk(&mut self, n: Node<'_>, depth: usize) -> Option<bool> {
        self.summary.nodes += 1;
        if depth > 40
            || self.summary.nodes > NODES
            || self.summary.ops.len() >= 512
            || self.guards.len() > 32
        {
            return None;
        }
        match n.kind() {
            "statement_block" => {
                // let/const hide the previous binding from the beginning of
                // the block, including reads before initialization.
                let mut names = Vec::new();
                for id in control::lexical_names(n) {
                    let name = atom(self.source, id);
                    if name == "?" || self.summary.ops.len() >= 512 {
                        return None;
                    }
                    self.push(id, "enter", "", &name);
                    names.push(name);
                }
                let mut exits = false;
                for child in children(n) {
                    if self.walk(child, depth + 1)? {
                        exits = true;
                        break;
                    }
                }
                for name in names.into_iter().rev() {
                    self.push(n, "leave", "", &name);
                }
                return Some(exits);
            }
            "if_statement" => {
                let test = n.child_by_field_name("condition")?;
                self.walk(test, depth + 1)?;
                let saved = self.guards.len();
                let mut exits = [false; 2];
                for (i, key) in ["consequence", "alternative"].iter().enumerate() {
                    if let Some(body) = n.child_by_field_name(key) {
                        self.guards.push(guard(self.source, test, i == 0));
                        exits[i] = self.walk(body, depth + 1)?;
                        self.guards.truncate(saved);
                    }
                }
                if exits[0] != exits[1] {
                    self.guards.push(guard(self.source, test, exits[1]));
                }
                return Some(exits == [true, true]);
            }
            "switch_body" => {
                let outer_break = std::mem::take(&mut self.switch_break);
                let mut exhaustive = false;
                let mut last_exits = false;
                for arm in children(n) {
                    exhaustive |= arm.child(0).is_some_and(|c| c.kind() == "default");
                    // A non-terminating case falls through to the next label.
                    last_exits = self.walk(arm, depth + 1)?;
                }
                // A break ends this arm but reaches the statement after this switch.
                let terminates = exhaustive && last_exits && !self.switch_break;
                self.switch_break = outer_break;
                if !terminates {
                    self.push(n, "gap", "", "switch continuation unresolved");
                }
                return Some(terminates);
            }
            "switch_section" | "switch_case" | "switch_default" => {
                let saved = self.guards.len();
                self.guards.push(Guard {
                    line: line(n),
                    test: "case".into(),
                    branch: true,
                });
                for child in children(n) {
                    if self.walk(child, depth + 1)? {
                        self.guards.truncate(saved);
                        return Some(true);
                    }
                }
                self.guards.truncate(saved);
            }
            "break_statement" => {
                self.switch_break = true;
                return Some(true);
            }
            "return_statement" | "arrow_expression_clause" => {
                if let Some(expr) = children(n).next() {
                    self.expression(expr, "return", "return")?;
                } else {
                    self.push(n, "return", "void", "return");
                }
                return Some(true);
            }
            "throw_statement" | "throw_expression" => {
                self.push(n, "throw", "exception", "throw");
                return Some(true);
            }
            "variable_declarator" | "assignment_expression" => {
                let id = n
                    .child_by_field_name("name")
                    .or_else(|| n.child_by_field_name("left"))?;
                let target = atom(self.source, id);
                let kind = if n.kind() == "variable_declarator" {
                    "local"
                } else {
                    "write"
                };
                let rhs = n
                    .child_by_field_name("right")
                    .or_else(|| n.child_by_field_name("value"))
                    .or_else(|| {
                        n.children(&mut n.walk())
                            .skip_while(|c| c.kind() != "=")
                            .find(|c| c.is_named() && !c.is_extra())
                    });
                if rhs.is_none() && kind == "local" && n.parent()?.child(0)?.kind() == "var" {
                    self.push(id, "declare", "", &target);
                } else if let Some(expr) = rhs
                    && n.child_by_field_name("operator")
                        .is_none_or(|o| o.kind() == "=")
                {
                    if kind == "write"
                        && target == "?"
                        && atom(self.source, expr) != "?"
                        && let Some(indexed) = indexed_target(self.source, id)
                    {
                        self.push(expr, kind, &atom(self.source, expr), &indexed);
                    } else {
                        self.expression(expr, kind, &target)?;
                    }
                } else {
                    self.push(id, kind, "?", &target);
                }
            }
            "call_expression" | "invocation_expression" => {
                if self.call(n, "").is_none() {
                    self.push(n, "barrier", "", "unsupported argument or invocation");
                }
            }
            "try_statement" if !children(n).any(|c| c.kind() == "finally_clause") => {
                self.push(n, "gap", "", "exception dispatch unresolved");
                let saved = self.guards.len();
                let mut exits = true;
                for arm in children(n) {
                    let catch = arm.kind() == "catch_clause";
                    self.guards.push(Guard {
                        line: line(if catch { arm } else { n }),
                        test: if catch { "catch" } else { "try" }.into(),
                        branch: true,
                    });
                    exits &= self.walk(arm, depth + 1)?;
                    self.guards.truncate(saved);
                }
                return Some(exits);
            }
            "while_statement" | "do_statement" => {
                let test = n.child_by_field_name("condition")?;
                let known = control::constant(test, self.source);
                if known == Some(false) && n.kind() == "while_statement" {
                    return Some(false);
                }
                if known == Some(false) && self.flow.complete() {
                    return self.walk(n.child_by_field_name("body")?, depth + 1);
                }
                if let Some(targets) = self.loop_targets(n) {
                    if !self.flow.complete() {
                        self.push(n, "gap", "", n.kind());
                    }
                    for target in targets {
                        self.push(n, "local", "?", &target);
                    }
                } else {
                    self.push(n, "barrier", "", "unsupported loop body");
                }
                return Some(known == Some(true) && self.flow.complete());
            }
            "foreach_statement" | "for_in_statement" => {
                self.each(n, depth)?;
            }
            "unary_expression" if n.child(0).is_some_and(|op| op.kind() == "delete") => {
                self.push(n, "barrier", "", "property removed");
            }
            "try_statement" | "for_statement" | "goto_statement" | "preproc_if" => {
                // Unknown control may fall through, with any earlier binding changed.
                self.push(n, "barrier", "", n.kind());
            }
            "lambda_expression"
            | "arrow_function"
            | "local_function_statement"
            | "function_declaration"
            | "function_expression" => self.push(n, "barrier", "", "closure captures unresolved"),
            "update_expression"
            | "augmented_assignment_expression"
            | "postfix_unary_expression" => self.push(n, "barrier", "", "unsupported mutation"),
            _ => {
                for child in children(n) {
                    if self.walk(child, depth + 1)? {
                        return Some(true);
                    }
                }
            }
        }
        Some(false)
    }
}

type Key = (String, String, String, u32);
type Cache = BTreeMap<Key, Arc<Summary>>;

fn summary(root: &Path, card: &Card, method: &Symbol, hits: &mut usize) -> Option<Arc<Summary>> {
    static CACHE: LazyLock<Mutex<Cache>> = LazyLock::new(Default::default);
    let key = (
        card.path.clone(),
        card.sha256.clone(),
        method.name.clone(),
        method.line,
    );
    if let Some(found) = CACHE.lock().ok()?.get(&key).cloned() {
        *hits += 1;
        return Some(found);
    }
    let lang = syntax::language(&card.path)?;
    let source = fs::read_to_string(root.join(&card.path)).ok()?;
    if digest(source.as_bytes()) != card.sha256 {
        return None;
    }
    let mut result = None;
    let selected = |d: &syntax::Def| {
        d.line == method.line
            && d.name == view::short(&method.name)
            && matches!(d.kind.as_str(), "function" | "method" | "constructor")
    };
    let parsed = syntax::inspect(lang, &source, |d, n| {
        if result.is_some() || !selected(d) {
            return;
        }
        let Some(parent) = n
            .parent()
            .filter(|f| f.child_by_field_name("name") == Some(n))
        else {
            return;
        };
        let function = parent.child_by_field_name("value").unwrap_or(parent);
        let Some(body) = function.child_by_field_name("body") else {
            return;
        };
        if body.has_error() {
            return;
        }
        let mut b = Builder {
            source: &source,
            offsets: syntax::Offsets::new(&source),
            flow: control::analyze_body(lang, &source, function, body),
            summary: Summary::default(),
            guards: vec![],
            switch_break: false,
        };
        let complete = if function.kind() == "arrow_function" && body.kind() != "statement_block" {
            b.expression(body, "return", "return").is_some()
        } else {
            b.walk(body, 0).is_some()
        };
        if complete {
            result = Some(Arc::new(b.summary))
        }
    });
    if parsed.defs.iter().filter(|d| selected(d)).count() != 1 {
        return None;
    }
    let result = result?;
    let mut cache = CACHE.lock().ok()?;
    if cache.len() >= METHODS {
        cache.pop_first();
    }
    cache.insert(key, result.clone());
    Some(result)
}

type Env = BTreeMap<String, String>;

fn parameters(method: &Symbol) -> impl Iterator<Item = &str> {
    method
        .signature
        .as_deref()
        .unwrap_or("")
        .trim_matches(['(', ')'])
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn overload_body<'a>(
    card: &'a Card,
    declaration: &Symbol,
    fact: &Fact,
    args: &Env,
) -> Option<(&'a Symbol, Env)> {
    let (body, slots) = overload_slots(card, declaration, fact)?;
    if slots.len() != args.len() {
        return None;
    }
    let mut bound = Env::new();
    for (slot, name) in slots {
        if bound.insert(name, args.get(&slot)?.clone()).is_some() {
            return None;
        }
    }
    Some((body, bound))
}

/// A selected overload and its implementation can use different parameter names.
pub(super) fn overload_slots<'a>(
    card: &'a Card,
    declaration: &Symbol,
    fact: &Fact,
) -> Option<(&'a Symbol, BTreeMap<String, String>)> {
    let mut candidates = card.symbols.iter().filter(|s| {
        s.symbol_id == fact.implementation_id
            && s.name == declaration.name
            && s.kind == declaration.kind
    });
    let body = candidates.next()?;
    if candidates.next().is_some()
        || card.analyzer != "TypeScript"
        || body.symbol_id == declaration.symbol_id
        || !parameters(declaration).eq(&fact.argument_parameters)
        || parameters(body).count() != fact.argument_parameters.len()
    {
        return None;
    }
    let mut slots = BTreeMap::new();
    for (name, slot) in parameters(body).zip(&fact.argument_parameters) {
        if !identifier(name)
            || slots.values().any(|other| other == name)
            || slots.insert(slot.clone(), name.to_owned()).is_some()
        {
            return None;
        }
    }
    Some((body, slots))
}

// Field facts describe one instance. A rebind, escape or opaque mutation
// ends the association. Do not copy projections onto a new alias.
fn forget_fields(env: &mut Env, name: &str) -> bool {
    let count = env.len();
    env.retain(|key, _| {
        key.split_once('.')
            .is_none_or(|(base, _)| name != "?" && base != name)
    });
    count != env.len()
}

fn resolve_member(env: &Env, input: &str) -> String {
    if let Some((object, member)) = input.split_once('.')
        && let Some(bound) = env.get(object)
        && !matches!(
            bound.as_str(),
            "?" | "new" | "tuple" | "null" | "true" | "false"
        )
    {
        return format!("{bound}.{member}");
    }
    input.into()
}

fn resolve(env: &Env, input: &str) -> String {
    env.get(input)
        .cloned()
        .unwrap_or_else(|| resolve_member(env, input))
}

// Keep a known call-specific value. A local unknown mutation invalidates it,
// while a join of parameter copies can recover alternatives at this exact use.
fn reaching(env: &Env, inputs: &Env, name: &str, origins: &[String]) -> (String, Vec<String>) {
    let local = resolve(env, name);
    if origins == ["?"] {
        return ("?".into(), vec![]);
    }
    if local != "?" || origins.is_empty() {
        return (local, vec![]);
    }
    let mut values: Vec<_> = origins.iter().map(|name| resolve(inputs, name)).collect();
    values.sort_unstable();
    values.dedup();
    if values.len() == 1 {
        (values.remove(0), vec![])
    } else if values.iter().any(|v| v == "?") {
        ("?".into(), vec![])
    } else {
        ("?".into(), values)
    }
}

fn active(env: &Env, conditions: &[Guard]) -> Option<Env> {
    let mut scoped = env.clone();
    for guard in conditions {
        if resolve(&scoped, &guard.test)
            .parse::<bool>()
            .is_ok_and(|value| value != guard.branch)
        {
            return None;
        }
        if identifier(&guard.test) && !matches!(guard.test.as_str(), "case" | "try" | "catch") {
            scoped.insert(guard.test.clone(), guard.branch.to_string());
        }
    }
    Some(scoped)
}

#[derive(Default, Clone)]
struct Context {
    calls: Vec<Value>,
    guards: Vec<Guard>,
    recipient: String,
    alternatives: Vec<String>,
    storage: Option<Value>,
}

#[derive(Default)]
struct Outcome {
    values: Vec<String>,
    fields: Env,
    success: Vec<Guard>,
    throws: bool,
    site: Option<Value>,
}

struct Query<'a> {
    root: &'a Path,
    value: Option<&'a str>,
    start: Instant,
    methods: usize,
    hits: usize,
    nodes: usize,
    paths: Vec<Value>,
    gaps: Vec<Value>,
    bytes: usize,
}

impl Query<'_> {
    fn gap(&mut self, card: &Card, line: u32, reason: &str) {
        self.call_gap(card, line, reason, None);
    }

    fn call_gap(&mut self, card: &Card, line: u32, reason: &str, site: Option<&str>) {
        if self.gaps.len() < 32
            && !self.gaps.iter().any(|g| {
                g["file"] == card.path
                    && g["reason"] == reason
                    && g["line"] == line
                    && g["call_id"].as_str() == site
            })
        {
            let mut gap = json!({"file":card.path,"line":line,"reason":reason});
            if let Some(id) = site {
                gap["call_id"] = json!(id);
            }
            self.gaps.push(gap);
        }
    }

    fn charge(&mut self, card: &Card, line: u32, count: usize) -> bool {
        if count > NODES - self.nodes {
            self.gap(card, line, "node budget");
            return false;
        }
        self.nodes += count;
        true
    }

    fn emit(
        &mut self,
        card: &Card,
        method: &Symbol,
        op: &Op,
        ctx: &Context,
        source: &str,
        target: &str,
    ) {
        if let Some(value) = self.value
            && source != value
            && !source
                .strip_prefix(value)
                .is_some_and(|s| s.starts_with("[]"))
            && source.split_once('.').is_none_or(|(base, _)| base != value)
            && target != value
            && target.strip_suffix("[]") != Some(value)
            && op.input != value
            && !target.split('.').any(|p| p == value)
            && !(matches!(op.kind, "return" | "throw")
                && ctx.calls.last().is_some_and(|c| {
                    c["result"] == value
                        || c["arguments"]
                            .as_object()
                            .is_some_and(|args| args.values().any(|s| s == value))
                }))
        {
            return;
        }
        let mut row = json!({"file":card.path,"symbol":method.name,"line":op.line,"kind":op.kind,
            "source":source,"target":target,"conditions":ctx.guards,"calls":ctx.calls});
        if let Some(plan) = &ctx.storage {
            row["storage"] = plan.clone();
        }
        if !ctx.alternatives.is_empty() {
            row["alternatives"] = json!(ctx.alternatives);
        }
        self.bytes += row.to_string().len();
        if self.bytes <= 65536 && self.paths.len() < ROWS {
            self.paths.push(row);
        } else {
            self.gap(card, op.line, "output budget");
        }
    }

    fn invoke(
        &mut self,
        card: &Card,
        method: &Symbol,
        op: &Op,
        ctx: &Context,
        env: &Env,
    ) -> Outcome {
        let mut candidates = card.facts.iter().filter(|f| {
            matches!(f.kind.as_str(), "call" | "unknown_call")
                && f.line == op.line
                && f.span == op.span
                && f.owner == view::short(&method.name)
                && f.closure.is_none()
                && f.name.rsplit('.').next() == Some(&op.input[..])
        });
        let Some(fact) = candidates.next().filter(|_| candidates.next().is_none()) else {
            self.gap(card, op.line, "missing or ambiguous call target");
            return Outcome::default();
        };
        if fact.kind == "unknown_call" {
            self.gap(card, op.line, "unresolved call");
            return Outcome::default();
        }
        if fact.target_file.is_empty() {
            if let Some(pair) = &fact.replacement {
                let mut projected = ctx.clone();
                projected.storage = Some(json!({"temporary":pair.temporary,
                    "move_line":fact.line + pair.move_delta,"persistence":"unknown",
                    "order":"write_then_move_if_successful","destination":pair.destination}));
                self.emit(
                    card,
                    method,
                    &Op {
                        kind: "file_replace",
                        ..op.clone()
                    },
                    &projected,
                    &resolve(env, &pair.input),
                    &pair.destination,
                );
            }
            self.gap(card, op.line, "external declaration");
            return Outcome::default();
        }
        let Some(next) = view::current(self.root, &fact.target_file) else {
            self.gap(card, op.line, "stale or unavailable callee");
            return Outcome::default();
        };
        let mut methods = next.symbols.iter().filter(|s| {
            s.line == fact.target_line
                && view::short(&s.name) == op.input
                && !s.symbol_id.is_empty()
                && s.symbol_id == fact.symbol_id
        });
        let Some(dest) = methods.next().filter(|_| methods.next().is_none()) else {
            self.gap(card, op.line, "ambiguous or missing declaration");
            return Outcome::default();
        };
        let id = call_id(card, fact);
        // The adapter may omit the result of an expression-bodied return.
        // A named local, however, requires the same recipient on both sides.
        let recipient_required = identifier(&op.target) && op.target != "return";
        if (recipient_required || !fact.result.is_empty()) && op.target != fact.result {
            self.call_gap(card, op.line, "inconsistent result binding", Some(&id));
            return Outcome::default();
        }
        let mut args = Env::new();
        let slots = parameters(dest).collect::<Vec<_>>();
        if !card.path.ends_with(".razor") && fact.argument_parameters.len() != op.args.len() {
            self.gap(card, op.line, "missing or inconsistent parameter mapping");
            return Outcome::default();
        }
        for (i, arg) in op.args.iter().enumerate() {
            let input = &arg.input;
            let Some(name) = arg
                .parameter
                .as_deref()
                .or_else(|| fact.argument_parameters.get(i).map(String::as_str))
                .filter(|p| identifier(p) && slots.contains(p))
            else {
                self.gap(card, op.line, "unknown parameter");
                return Outcome::default();
            };
            if !matches!(input.as_str(), "true" | "false" | "null" | "?")
                && !fact
                    .bindings
                    .iter()
                    .any(|b| b.parameter == name && b.input == *input)
            {
                self.gap(card, op.line, "unverified parameter binding");
                return Outcome::default();
            }
            if args.insert(name.into(), resolve(env, input)).is_some() {
                self.gap(card, op.line, "ambiguous parameter");
                return Outcome::default();
            }
        }
        let receiver = op.receiver.as_deref().map(|object| resolve(env, object));
        if receiver.as_deref() == Some("?") {
            self.call_gap(card, op.line, "unknown receiver", Some(&id));
            return Outcome::default();
        }
        let actuals = json!(args);
        let object = json!(receiver);
        if ctx
            .calls
            .iter()
            .any(|c| c["call_id"] == id && c["arguments"] == actuals && c["receiver"] == object)
        {
            self.call_gap(card, op.line, "repeated active call context", Some(&id));
            return Outcome::default();
        }
        let limit = if ctx.calls.len() >= DEPTH {
            Some("depth budget")
        } else if self.methods >= METHODS {
            Some("method budget")
        } else {
            None
        };
        if let Some(reason) = limit {
            self.call_gap(card, op.line, reason, Some(&id));
            return Outcome::default();
        }
        let parent = ctx.calls.last().and_then(|c| c["context_id"].as_str());
        let context = digest(
            json!(["invocation/v1", parent, id, object, actuals])
                .to_string()
                .as_bytes(),
        );
        let mut child = ctx.clone();
        if op.target != "return" {
            child.recipient = op.target.clone();
        }
        child.calls.push(
            json!({"call_id":id,"context_id":context,"receiver":object,"file":card.path,"line":op.line,"span":fact.span,
            "target_file":next.path,"target_line":dest.line,"symbol_id":fact.symbol_id,
            "arguments":actuals,"result":op.target}),
        );
        for input in args.values().filter(|v| v.as_str() != "?") {
            self.emit(card, method, op, &child, input, &fact.name);
        }
        if op.target == "return" && args.values().all(|v| v == "?") {
            self.emit(card, method, op, &child, "?", &fact.name);
        }
        if args.len() != slots.len() {
            self.gap(card, op.line, "unbound parameter or default argument");
            return Outcome::default();
        }
        let target = if fact.implementation_id.is_empty() {
            // Tree-sitter can see an unrelated body on the same line as an ambient signature.
            if next.analyzer == "TypeScript"
                && next.symbols.iter().any(|s| {
                    s.line == dest.line
                        && view::short(&s.name) == op.input
                        && s.symbol_id != dest.symbol_id
                        && matches!(s.kind.as_str(), "function" | "method")
                })
            {
                self.gap(
                    card,
                    op.line,
                    "ambiguous implementation on declaration line",
                );
                return Outcome::default();
            }
            dest
        } else {
            let Some((body, bound)) = overload_body(&next, dest, fact, &args) else {
                self.gap(
                    card,
                    op.line,
                    "missing or incompatible overload implementation",
                );
                return Outcome::default();
            };
            args = bound;
            if let Some(site) = child.calls.last_mut() {
                site["implementation_id"] = json!(body.symbol_id);
            }
            body
        };
        if let Some(object) = receiver {
            args.insert("this".into(), object);
        }
        let mut outcome = self.visit(&next, target, &child, args);
        if fact.result == op.target {
            outcome.site = child.calls.pop();
        }
        outcome
    }

    fn visit(&mut self, card: &Card, method: &Symbol, ctx: &Context, mut env: Env) -> Outcome {
        let mut returns = Outcome::default();
        let mut continuation = ctx.clone();
        if self.start.elapsed() >= Duration::from_millis(TIME_MS) {
            self.gap(card, method.line, "time budget");
            return returns;
        }
        self.methods += 1;
        if !matches!(card.analyzer.as_str(), "Roslyn" | "TypeScript") {
            self.gap(card, method.line, "missing compiler facts");
            return returns;
        }
        let s = if card.path.ends_with(".razor") {
            self.gap(
                card,
                method.line,
                "only compiler result bindings, no Razor control flow",
            );
            let ops = card
                .facts
                .iter()
                .filter(|f| {
                    f.kind == "call"
                        && f.owner == view::short(&method.name)
                        && !f.result.is_empty()
                        && f.closure.is_none()
                })
                .map(|f| Op {
                    line: f.line,
                    span: f.span,
                    origins: vec![],
                    kind: "call",
                    conditions: vec![],
                    receiver: None,
                    producer: None,
                    input: f.name.rsplit('.').next().unwrap_or("").into(),
                    target: f.result.clone(),
                    args: f
                        .bindings
                        .iter()
                        .map(|b| Argument {
                            parameter: Some(b.parameter.clone()),
                            input: b.input.clone(),
                            origins: vec![],
                        })
                        .collect(),
                })
                .take(ROWS)
                .collect();
            Arc::new(Summary { ops, nodes: 1 })
        } else if let Some(s) = summary(self.root, card, method, &mut self.hits) {
            s
        } else {
            self.gap(
                card,
                method.line,
                "missing or unsupported body, or syntax budget",
            );
            return returns;
        };
        if !self.charge(card, method.line, s.nodes) {
            return returns;
        }
        let mut previous: Option<(&Op, Value)> = None;
        if ctx.calls.is_empty() {
            env.extend(parameters(method).map(|p| (p.into(), p.into())));
        }
        let inputs = env.clone();
        let mut hidden = Vec::new();
        for op in &s.ops {
            if !self.charge(card, op.line, 1) {
                break;
            }
            if self.start.elapsed() >= Duration::from_millis(TIME_MS)
                || self.paths.len() >= ROWS
                || self.bytes > 65536
            {
                self.gap(card, op.line, "time or output budget");
                break;
            }
            if matches!(op.kind, "enter" | "leave") {
                forget_fields(&mut env, &op.target);
            }
            if op.kind == "enter" {
                hidden.push(env.insert(op.target.clone(), "?".into()));
                continue;
            }
            if op.kind == "leave" {
                env.remove(&op.target);
                if let Some(Some(old)) = hidden.pop() {
                    env.insert(op.target.clone(), old);
                }
                continue;
            }
            let Some(mut bound) = active(&env, &op.conditions) else {
                continue;
            };
            for arg in op.args.iter().filter(|a| !a.origins.is_empty()) {
                let (value, alternatives) = reaching(&bound, &inputs, &arg.input, &arg.origins);
                if !alternatives.is_empty() {
                    self.gap(
                        card,
                        op.line,
                        "multiple argument sources, propagation stopped",
                    );
                }
                bound.insert(arg.input.clone(), value);
            }
            for guard in op.conditions.iter().filter(|g| g.test == "?") {
                self.gap(card, guard.line, "guard identified by location only");
            }
            let mut here = continuation.clone();
            here.guards.extend_from_slice(&op.conditions);
            let definite = op
                .conditions
                .iter()
                .all(|g| resolve(&env, &g.test).parse::<bool>().is_ok());
            let (source, alternatives) = reaching(&env, &inputs, &op.input, &op.origins);
            here.alternatives = alternatives;
            if source == "?"
                && here.alternatives.is_empty()
                && matches!(op.kind, "write" | "return" | "return_field")
            {
                self.gap(card, op.line, "unknown value");
            }
            match op.kind {
                "declare" => {
                    env.entry(op.target.clone()).or_insert_with(|| "?".into());
                }
                "element" => {
                    if source != "?" {
                        env.insert(op.target.clone(), format!("{source}[]"));
                    }
                }
                "local_field" => {
                    if source == "new" {
                        forget_fields(&mut env, &op.input);
                        self.gap(card, op.line, "nested object escapes");
                    } else if definite && source != "?" {
                        env.insert(op.target.clone(), source);
                    } else {
                        self.gap(card, op.line, "conditional or unknown object field");
                    }
                }
                "barrier" => {
                    self.gap(card, op.line, &op.target);
                    for value in env.values_mut() {
                        *value = "?".into();
                    }
                }
                "field_barrier" => {
                    if forget_fields(&mut env, "?") {
                        self.gap(card, op.line, &op.target);
                    }
                }
                "gap" => {
                    forget_fields(&mut env, "?");
                    self.gap(card, op.line, &op.target);
                }
                "call" => {
                    let result = self.invoke(card, method, op, &here, &bound);
                    for name in op.args.iter().map(|a| &a.input).chain(op.receiver.iter()) {
                        if forget_fields(&mut env, name) {
                            self.gap(card, op.line, "object passed to a call");
                        }
                    }
                    if result.throws {
                        if definite {
                            returns.throws = true;
                            break;
                        }
                        self.gap(card, op.line, "conditionally throwing call");
                        continue;
                    }
                    if let (Some((first, site)), Some((line, name)), Some(end), Some(id)) = (
                        previous.take(),
                        &op.producer,
                        &result.site,
                        op.receiver.as_deref(),
                    ) && first.line == *line
                        && first.input == *name
                        && first.target == id
                    {
                        let mut pair = here.clone();
                        pair.calls.extend([site, end.clone()]);
                        self.emit(
                            card,
                            method,
                            &Op {
                                kind: "result_receiver",
                                ..op.clone()
                            },
                            &pair,
                            id,
                            &op.input,
                        );
                    }
                    previous = result.site.map(|site| (op, site));
                    let values = result.values;
                    if op.target == "return" {
                        if definite && returns.values.is_empty() && values.len() == 1 {
                            returns.fields = result.fields;
                        }
                        returns.values.extend(values);
                        returns.success = op.conditions.clone();
                        returns.success.extend(result.success);
                    } else if !op.target.is_empty() {
                        let value = if values.len() == 1 && definite {
                            continuation.guards.extend(result.success);
                            values[0].clone()
                        } else {
                            "?".into()
                        };
                        if values.len() > 1 {
                            self.gap(card, op.line, "multiple results, propagation stopped");
                        }
                        // A member write does not establish a fresh instance.
                        // Its return edge is still emitted by the callee.
                        if let Some((base, _)) = op.target.split_once('.') {
                            forget_fields(&mut env, base);
                            self.gap(card, op.line, "object field assigned by call");
                            continue;
                        }
                        if op.target == "?" {
                            forget_fields(&mut env, "?");
                            self.gap(card, op.line, "unsupported call recipient");
                            continue;
                        }
                        forget_fields(&mut env, &op.target);
                        if value == "new" && identifier(&op.target) {
                            for (name, input) in result.fields {
                                env.insert(format!("{}.{name}", op.target), input);
                            }
                        }
                        env.insert(op.target.clone(), value);
                    }
                }
                "receiver" => {
                    for arg in &op.args {
                        self.emit(
                            card,
                            method,
                            op,
                            &here,
                            &resolve(&bound, &arg.input),
                            &format!("{}.{}", op.input, op.target),
                        );
                    }
                }
                "return" | "return_field" => {
                    let target = if here.recipient.is_empty() {
                        "return"
                    } else {
                        &here.recipient
                    };
                    if op.kind == "return_field" {
                        if definite && source != "?" {
                            returns.fields.insert(op.target.clone(), source.clone());
                        }
                        self.emit(
                            card,
                            method,
                            op,
                            &here,
                            &source,
                            &format!("{target}.{}", op.target),
                        );
                        continue;
                    }
                    if source == "new" && identifier(&op.input) && definite {
                        for (key, input) in &env {
                            if let Some((base, name)) = key.split_once('.')
                                && base == op.input
                                && input != "?"
                            {
                                returns.fields.insert(name.into(), input.clone());
                                self.emit(
                                    card,
                                    method,
                                    &Op {
                                        kind: "return_field",
                                        ..op.clone()
                                    },
                                    &here,
                                    input,
                                    &format!("{target}.{name}"),
                                );
                            }
                        }
                    }
                    if here.alternatives.is_empty() {
                        self.emit(card, method, op, &here, &source, target);
                        returns.values.push(source);
                    } else {
                        for value in &here.alternatives {
                            self.emit(card, method, op, &here, value, target);
                        }
                        returns.values.extend(here.alternatives);
                    }
                    returns.success = here.guards[ctx.guards.len()..].to_vec();
                }
                "throw" => {
                    self.emit(card, method, op, &here, &source, &op.target);
                    if definite {
                        returns.throws = true;
                        break;
                    }
                }
                _ => {
                    if op.target == "?" {
                        forget_fields(&mut env, "?");
                        self.gap(card, op.line, "unsupported assignment target");
                        continue;
                    }
                    if op.kind == "write" {
                        let target = resolve_member(&env, &op.target);
                        if source != "?" {
                            self.emit(card, method, op, &here, &source, &target);
                        }
                        for value in &here.alternatives {
                            self.emit(card, method, op, &here, value, &target);
                        }
                    }
                    if op.target.ends_with("[]") {
                        forget_fields(&mut env, "?");
                        self.gap(card, op.line, "indexed write, key and effect unknown");
                        continue;
                    }
                    if source == "new"
                        && identifier(&op.input)
                        && forget_fields(&mut env, &op.input)
                    {
                        self.gap(card, op.line, "object alias escapes");
                    }
                    if let Some((base, _)) = op.target.split_once('.') {
                        if env.contains_key(&op.target) {
                            self.gap(card, op.line, "object field reassigned");
                        }
                        forget_fields(&mut env, base);
                    } else {
                        forget_fields(&mut env, &op.target);
                        env.insert(
                            op.target.clone(),
                            if definite { source } else { "?".into() },
                        );
                    }
                }
            }
        }
        returns
    }
}

pub(crate) fn analyze(
    root: &Path,
    file: &str,
    symbol: &str,
    line: Option<u32>,
    value: Option<&str>,
) -> Result<Value> {
    let card = ready(root, file, false)?;
    let method = card
        .select(&View {
            symbol: Some(symbol.into()),
            line,
            ..Default::default()
        })?
        .ok_or("missing symbol")?;
    let mut q = Query {
        root,
        value,
        start: Instant::now(),
        methods: 0,
        nodes: 0,
        hits: 0,
        paths: vec![],
        gaps: vec![],
        bytes: 0,
    };
    q.visit(&card, method, &Context::default(), Env::new());
    Ok(
        json!({"basis":"static candidates: compiler calls + syntax","declaration":method.line,"paths":q.paths,"gaps":q.gaps,
        "incomplete":!q.gaps.is_empty(),"methods":q.methods,"cache_hits":q.hits,"nodes":q.nodes,
        "limits":{"depth":DEPTH,"methods":METHODS,"nodes":NODES,"rows":ROWS,"time_ms":TIME_MS}}),
    )
}

#[cfg(test)]
#[path = "slice/call_tests.rs"]
mod call_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn returned(data: &Value) -> Vec<&str> {
        data["paths"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|r| r["target"] == "return" && r["kind"] == "return" && r["calls"] == json!([]))
            .map(|r| r["source"].as_str().unwrap())
            .collect()
    }

    #[test]
    fn index27_keeps_the_container_but_not_the_key_or_aliased_fields() -> Result<()> {
        for (file, src) in [
            (
                "put.ts",
                "function put(box:any, x:string){box['private_key']=x;}
function other(box:any,x:string){box[pick()]=x;}",
            ),
            (
                "put.cs",
                "class Sink {
void put(string[] box,string x,int index){box[index]=x;}
void other(string[] box,string x){box[pick()]=x;}
int pick()=>0; }",
            ),
        ] {
            let tmp = tempfile::tempdir()?;
            let root = tmp.path();
            fs::write(root.join(file), src)?;
            index::Engine::open(root)?.refresh(root, &Paths::new())?;
            let report = analyze(root, file, "put", None, Some("box"))?;
            assert!(
                report["paths"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|r| r["kind"] == "write" && r["target"] == "box[]" && r["source"] == "x"),
                "{report}"
            );
            assert!(!report.to_string().contains("private_key"));
            assert_eq!(report["incomplete"], true);
            let other = analyze(root, file, "other", None, None)?;
            assert!(!other.to_string().contains("box[]"), "{other}");
        }
        Ok(())
    }

    #[test]
    fn fields27_multiple_returns_do_not_reuse_an_earlier_projection() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        fs::write(
            root.join("a.ts"),
            "function mutate(row:{text:string}) { row.text=''; }
function choose(c:boolean,a:string){const row={text:a}; if(c) return row; mutate(row); return row;}
function run(c:boolean,a:string){const row=choose(c,a);return row.text;}",
        )?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        let data = analyze(root, "a.ts", "run", None, None)?;
        assert!(!returned(&data).contains(&"a"), "{data}");
        assert_eq!(data["incomplete"], true, "{data}");
        Ok(())
    }

    #[test]
    fn fields27_invalidate_opaque_writes_and_nested_calls() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        fs::write(
            root.join("a.ts"),
            "function index(a:string,b:string){const row={text:a}; row['text']=b; return row.text;}
function remove(a:string){const row={text:a}; delete row.text; return row.text;}
function escape(a:string){const row={text:a}; log(mutate(row)); return row.text;}
function error(a:string){const row={text:a}; row.text=read(); return row.text;}
function alias(a:string,b:string){const row={text:a}; const copy=row; copy.text=b; return row.text;}
function holder(a:string,b:string){const row={text:a}; const box={item:row}; box.item.text=b; return row.text;}
function array(a:string,b:string){const row={text:a}; const box=[row]; mutate(box); return row.text;}
function nested(a:string){const row={text:a}; const box={item:mutate(row)}; return row.text;}
function receiver(a:string){const row={text:a}; mutate(row).next(); return row.text;}
function computed(a:string,b:string){const row={text:a}; row['text']=read(b); return row.text;}
function echo(x:string){return x;}
function revive(a:string,b:string){const row={text:a}; const copy=row; row.text=echo(a); copy.text=b; return row.text;}
function second(a:string,b:string){return b;}
function args(a:string){const row={text:a}; return second(mutate(row),row.text);}
function detached(a:string,b:string){const row={text:a}; const other={text:b}; other.text=a; return row.text;}",
        )?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        let control = analyze(root, "a.ts", "detached", None, None)?;
        assert_eq!(returned(&control), ["a"], "{control}");
        for name in [
            "index", "remove", "escape", "error", "alias", "holder", "array", "nested", "receiver",
            "computed", "args", "revive",
        ] {
            let data = analyze(root, "a.ts", name, None, None)?;
            assert!(!returned(&data).contains(&"a"), "{name} {data}");
            assert_eq!(data["incomplete"], true, "{name} {data}");
        }
        Ok(())
    }

    #[test]
    fn each27_forwards_a_conditional_element_without_leaking_it() -> Result<()> {
        for (file, source) in [
            ("a.cs","class Row { public string text; }
class C {
void save(string v) {}
string test(Row[] rows, string other) { foreach (var row in rows) { save(row.text); } return other; }
}"),
            ("a.ts","function save(v:string) {}
function test(rows:{text:string}[],other:string) { for(const row of rows){ save(row.text); } return other; }")
        ] {
            let temp=tempfile::tempdir()?;
            let root=temp.path();
            fs::write(root.join(file),source)?;
            index::Engine::open(root)?.refresh(root,&Paths::new())?;
            let data=analyze(root,file,"test",None,Some("rows"))?;
            assert!(data["paths"].as_array().unwrap().iter().any(|r| r["source"]=="rows[].text" && r["kind"]=="call" && r["conditions"][0]["test"]=="foreach"),"{file} {data}");
            assert!(!returned(&data).contains(&"rows[].text"));
        }
        Ok(())
    }

    #[test]
    fn storage27_pairs_only_real_adjacent_writes_to_the_same_path() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        fs::write(
            root.join("Save.cs"),
            r#"using System.IO;
class Archive {
public string Store(string path,byte[] content) {
 var temp=path+".tmp";
 File.WriteAllBytes(temp,content);
 File.Move(temp,path,true);
 return path;
}
void Other(string path,string temp,byte[] bytes) {
 File.WriteAllBytes(path,bytes);
 File.Move(temp,path);
}
void Split(string path,string temp,byte[] bytes) {
 File.WriteAllBytes(temp,bytes);
 temp=path;
 File.Move(temp,path);
}
void Fake(string path,string temp,byte[] bytes) {
 Dummy.WriteAllBytes(temp,bytes);
 Dummy.Move(temp,path);
}
System.Text.Encoding Change(ref string tmp){tmp="other";return System.Text.Encoding.UTF8;}
void Changed(string path,string tmp,string content){
 File.WriteAllText(tmp,content,Change(ref tmp));
 File.Move(tmp,path);
}
}
class Dummy {
 public static void WriteAllBytes(string path,byte[] data){}
 public static void Move(string path,string to){}
}"#,
        )?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        let current = ready(root, "Save.cs", false)?;
        assert!(
            current
                .facts
                .iter()
                .all(|f| f.owner != "Changed" || f.replacement.is_none())
        );
        for name in ["Store", "Other", "Split", "Fake", "Changed"] {
            let d = analyze(root, "Save.cs", name, None, None)?;
            let pairs: Vec<_> = d["paths"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|x| x["kind"] == "file_replace")
                .collect();
            assert_eq!(pairs.len(), usize::from(name == "Store"), "{d}");
            if let Some(pair) = pairs.first() {
                assert_eq!(pair["source"], "content");
                assert_eq!(pair["target"], "path");
                assert_eq!(pair["storage"]["temporary"], "temp");
                assert_eq!(pair["storage"]["move_line"], 6);
                assert_eq!(pair["storage"]["persistence"], "unknown");
            }
        }
        Ok(())
    }

    #[test]
    fn fields27_carry_only_the_selected_instance_through_a_wrapper() -> Result<()> {
        for (file, source) in [
            (
                "a.ts",
                "function make(x:string) { const result={text:x}; return result; }
function forward(z:string){ return make(z); }
function use(a:string,b:string){ const row=forward(a); return row.text; }
function replace(a:string,b:string){ const row=forward(a); row.text=b; return row.text; }
function pick(a:string,b:string){ let row=forward(a); row=forward(b); return row.text; }
function changed(a:string,b:string){ const row=forward(a); mutate(row); return row.text; }",
            ),
            (
                "a.cs",
                "class Row { public string text; }
class Test {
Row make(string x) { var result=new Row {text=x}; return result; }
Row forward(string z){ return make(z); }
string use(string a,string b){ var row=forward(a); return row.text; }
string replace(string a,string b){ var row=forward(a); row.text=b; return row.text; }
string pick(string a,string b){ var row=forward(a); row=forward(b); return row.text; }
string changed(string a,string b){ var row=forward(a); mutate(row); return row.text; }
}",
            ),
        ] {
            let tmp = tempfile::tempdir()?;
            let root = tmp.path();
            fs::write(root.join(file), source)?;
            index::Engine::open(root)?.refresh(root, &Paths::new())?;
            for name in ["use", "pick", "replace", "changed"] {
                let data = analyze(root, file, name, None, None)?;
                let values = returned(&data);
                assert_eq!(values.contains(&"a"), name == "use", "{file} {name} {data}");
                if name == "pick" {
                    assert_eq!(values, ["b"], "{data}");
                }
                if name == "changed" {
                    assert_eq!(data["incomplete"], true, "{data}");
                }
            }
        }
        Ok(())
    }

    #[test]
    fn lexical_bindings_hide_outer_names_but_assignment_and_var_survive_blocks() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        fs::write(
            root.join("a.ts"),
            "
function shadow(a:string,b:string) { let v=a; { let v=b; } return v; }
function assign(a:string,b:string) { let v=a; { v=b; } return v; }
function param(a:string,b:string) { { const a=b; } return a; }
function scoped(a:string,b:string) { var v=a; {var v=b;} return v; }
function early(a:string,b:string) { let v=a; { return v; let v=b; } }
function captured(a:string,b:string) { let v=a; const f=()=>{v=b;}; f(); return v; }",
        )?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        for (name, expected) in [
            ("shadow", "a"),
            ("assign", "b"),
            ("param", "a"),
            ("scoped", "b"),
        ] {
            let data = analyze(root, "a.ts", name, None, None)?;
            assert_eq!(returned(&data), [expected], "{name}: {data}");
            assert_eq!(data["incomplete"], false, "{data}");
        }
        for name in ["early", "captured"] {
            let data = analyze(root, "a.ts", name, None, None)?;
            assert_eq!(data["incomplete"], true, "{name}: {data}");
            assert!(!returned(&data).contains(&"a"), "{data}");
        }
        Ok(())
    }

    #[test]
    fn unsupported_mutation_cannot_leave_a_unique_stale_parameter() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        fs::write(
            root.join("a.cs"),
            "class C {
void reset(ref string x) { x = null; }
string run(string a) { reset(ref a); return a; }
string receiver(string a) { var v=a; v.Reset(); return v; }
}",
        )?;
        fs::write(
            root.join("a.ts"),
            "
function latent(a:string,b:string) { function change(){a=b;} change(); return a; }
function mutate(a:number) { a++; return a; }
function loop(a:string,b:string,ok:boolean) { while(ok) { a=b; break; } return a; }",
        )?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        for (file, name) in [
            ("a.cs", "run"),
            ("a.cs", "receiver"),
            ("a.ts", "latent"),
            ("a.ts", "mutate"),
            ("a.ts", "loop"),
        ] {
            let data = analyze(root, file, name, None, None)?;
            assert_ne!(returned(&data), ["a"], "{file} {name}: {data}");
            assert_eq!(data["incomplete"], true, "{data}");
        }
        Ok(())
    }

    #[test]
    fn only_direct_returned_fields_show_their_inputs_and_complex_fields_leave_gaps() -> Result<()> {
        for (file, source) in [
            (
                "a.cs",
                "class Request { public string SystemPrompt, Other, Model; }
class C {
Request build(string text, string model, string ignored) {
 var local = new Request { SystemPrompt = ignored };
 return new Request { SystemPrompt = text, Other = text.Trim(), Model = model };
}
Request simple(string text) => new() { SystemPrompt = text };
}",
            ),
            (
                "a.ts",
                "function build(text:string, model:string, ignored:string) {
 const local = { SystemPrompt: ignored };
 return { SystemPrompt: text, Other: text.trim(), Model: model };
}
function simple(text:string) { return {SystemPrompt:text, text}; }",
            ),
            (
                "a.js",
                "function build(text, model, ignored) {
 const local = { SystemPrompt: ignored };
 return { SystemPrompt: text, Other: text.trim(), Model: model };
}
function simple(text) { return {SystemPrompt:text, text}; }",
            ),
        ] {
            let temp = tempfile::tempdir()?;
            let root = temp.path();
            fs::write(root.join(file), source)?;
            index::Engine::open(root)?.refresh(root, &Paths::new())?;
            for name in ["build", "simple"] {
                let data = analyze(root, file, name, None, Some("text"))?;
                let rows = data["paths"].as_array().unwrap();
                assert!(
                    rows.iter()
                        .any(|r| r["source"] == "text" && r["target"] == "return.SystemPrompt"),
                    "{file} {name}: {data}"
                );
                assert_eq!(data["incomplete"], name == "build", "{data}");
                if name == "simple" && file != "a.cs" {
                    assert!(
                        rows.iter()
                            .any(|r| r["source"] == "text" && r["target"] == "return.text"),
                        "{data}"
                    );
                }
            }
            let data = analyze(root, file, "build", None, None)?;
            let rows = data["paths"].as_array().unwrap();
            assert!(
                rows.iter()
                    .any(|r| r["source"] == "model" && r["target"] == "return.Model"),
                "{data}"
            );
            assert!(
                !rows
                    .iter()
                    .any(|r| r["source"] == "ignored" || r["target"] == "return.Other"),
                "{data}"
            );
        }
        Ok(())
    }

    #[test]
    fn anonymous_properties_and_member_inputs_keep_the_returned_instance() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        fs::write(
            root.join("a.cs"),
            "class C {
public string Name;
object build(C session, string systemPrompt) {
 return new { SystemPrompt = systemPrompt, session.Name, session };
}
}",
        )?;
        fs::write(
            root.join("a.js"),
            "function build(text, key, other) {
 return {Old:text,[key]:text,Empty:text,...other,Keep:text};
}",
        )?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        let cs = analyze(root, "a.cs", "build", None, Some("session"))?;
        let rows = cs["paths"].as_array().unwrap();
        assert!(
            rows.iter()
                .any(|r| r["target"] == "return.Name" && r["source"] == "session.Name"),
            "{cs}"
        );
        assert!(
            rows.iter()
                .any(|r| r["target"] == "return.session" && r["source"] == "session"),
            "{cs}"
        );
        assert_eq!(cs["incomplete"], false, "{cs}");
        let js = analyze(root, "a.js", "build", None, Some("text"))?;
        let rows = js["paths"].as_array().unwrap();
        assert_eq!(rows.len(), 1, "{js}");
        assert_eq!(rows[0]["target"], "return.Keep", "{js}");
        assert_eq!(js["incomplete"], true, "{js}");
        Ok(())
    }

    #[test]
    fn selected_constructor_exposes_writes_even_before_an_unsupported_loop() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        fs::write(
            root.join("a.cs"),
            "class Board {
string[] log;
public Board(string[] events) {
 this.log = events;
 foreach(var e in events) { System.Console.WriteLine(e); }
}
}",
        )?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        let data = analyze(root, "a.cs", "Board", Some(3), Some("events"))?;
        assert!(
            data["paths"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["source"] == "events" && r["target"] == "this.log"),
            "{data}"
        );
        assert_eq!(data["incomplete"], true, "{data}");
        Ok(())
    }

    #[test]
    fn joins_keep_common_origins_and_report_alternatives_without_dead_arms() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        fs::write(root.join("a.cs"), "class C {
string Same(bool ok, string a, string b) { var v=a; if(ok) v=b; else v=b; return v; }
string Either(bool ok, string a, string b) { var v=a; if(ok) v=b; return v; }
string Live(bool ok, string a, string b) { var v=a; if(ok) throw new System.Exception(); else v=b; return v; }
string Dead(string a, string b) { var v=a; if(false) v=b; return v; }
}")?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        for (name, expected) in [
            ("Same", vec!["b"]),
            ("Either", vec!["a", "b"]),
            ("Live", vec!["b"]),
            ("Dead", vec!["a"]),
        ] {
            let data = analyze(root, "a.cs", name, None, None)?;
            let mut values = returned(&data);
            values.sort_unstable();
            assert_eq!(values, expected, "{data}");
        }
        Ok(())
    }

    #[test]
    fn bounded_loops_preserve_unaffected_values_and_zero_iterations() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        fs::write(
            root.join("a.ts"),
            "
function stable(ok:boolean,a:string,b:string) { let v=a; while(ok){ok=false;} return v; }
function changed(ok:boolean,a:string,b:string) { let v=a; while(ok){v=b;ok=false;} return v; }
function skipped(a:string,b:string) { let v=a; while(false){v=b;} return v; }
function once(a:string,b:string) { let v=a; do{v=b;}while(false); return v; }
function unsafeLoop(ok:boolean,a:string,b:string) { let v=a; while(ok){v=b;break;} return v; }",
        )?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        for (name, expected) in [
            ("stable", vec!["a"]),
            ("changed", vec!["a", "b"]),
            ("skipped", vec!["a"]),
            ("once", vec!["b"]),
        ] {
            let data = analyze(root, "a.ts", name, None, None)?;
            let mut values = returned(&data);
            values.sort_unstable();
            assert_eq!(values, expected, "{data}");
        }
        let data = analyze(root, "a.ts", "unsafeLoop", None, None)?;
        assert_eq!(data["incomplete"], true, "{data}");
        assert_ne!(returned(&data), ["a"], "{data}");
        Ok(())
    }

    #[test]
    fn call_arguments_keep_stable_aliases_across_joins_and_loops() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        fs::write(root.join("a.ts"), "
function id(x:string) { return x; }
function joined(a:string,b:string,ok:boolean) {let v=a; if(ok) v=b; else v=b; const x=id(v); return x;}
function stable(a:string,b:string,ok:boolean) {let v=a; while(ok){ok=false;} const x=id(v); return x;}
function copied(a:string) {const x=id(a); const y=x; return y;}
function redeclared(a:string) {var x=id(a); {var x;} return x;}
function select(a:string,b:string,ok:boolean) {let v=a; if(ok) v=b; return v;}
function actual(a:string,b:string) {const x=select(a,b,true); return x;}
function branch(a:string,b:string,ok:boolean){let v=a; if(ok) v=b; return v;}
function exits(a:string,b:string,ok:boolean){while(ok){return b;} return a;}
function forever(a:string){while(true){} return a;}")?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        for (name, expected) in [
            ("joined", "b"),
            ("stable", "a"),
            ("copied", "a"),
            ("actual", "b"),
            ("redeclared", "a"),
        ] {
            let data = analyze(root, "a.ts", name, None, None)?;
            assert_eq!(returned(&data), [expected], "{name} {data}");
        }
        let data = analyze(root, "a.ts", "branch", None, Some("a"))?;
        assert!(
            data["paths"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["alternatives"] == json!(["a", "b"])),
            "{data}"
        );
        let data = analyze(root, "a.ts", "exits", None, None)?;
        assert!(
            data["incomplete"] == true || returned(&data).contains(&"b"),
            "{data}"
        );
        let data = analyze(root, "a.ts", "forever", None, None)?;
        assert!(returned(&data).is_empty(), "{data}");
        Ok(())
    }

    #[test]
    fn same_line_calls_bind_their_own_arguments_after_unicode_prefixes() -> Result<()> {
        for (file, source) in [
            (
                "a.ts",
                "\u{feff}function id(v:string){return v;}\r\nfunction run(a:string,b:string){ /*🙂*/ const x=id(a); const y=id(b); return x; }",
            ),
            (
                "a.cs",
                "\u{feff}class C { string id(string v){return v;}\r\nstring run(string a, string b){ /*🙂*/ var x=id(a); var y=id(b); return x; }}",
            ),
        ] {
            let temp = tempfile::tempdir()?;
            let root = temp.path();
            let mut index = index::Engine::open(root)?;
            for text in [source.to_owned(), source.replace("; ", ";\r\n")] {
                fs::write(root.join(file), text)?;
                index.refresh(root, &Paths::from([file.into()]))?;
                let data = analyze(root, file, "run", None, None)?;
                assert_eq!(returned(&data), ["a"], "{file}: {data}");
                assert_eq!(data["incomplete"], false, "{file}: {data}");
            }
        }
        Ok(())
    }

    #[test]
    fn overload26_follows_only_the_verified_body_and_preserves_the_signature() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let api = "export function pick(x:string):string;\nexport function pick(x:number):number;\nexport function pick(value:any){return value;}";
        fs::write(root.join("api.ts"), api)?;
        fs::write(
            root.join("run.ts"),
            "import {pick} from './api';
function run(a:string){return pick(a);}
function left(x:string,y:string):string; function left(y:any,x:any){return y;}
function same(a:string,b:string){const result=left(a,b); return result;}",
        )?;
        let mut engine = index::Engine::open(root)?;
        engine.refresh(root, &Paths::new())?;
        let same = analyze(root, "run.ts", "same", None, None)?;
        assert_eq!(returned(&same), ["a"], "{same}");
        for offset in [0, 1] {
            if offset == 1 {
                fs::write(root.join("api.ts"), format!("\n{api}"))?;
                engine.refresh(root, &Paths::from(["api.ts".into()]))?;
            }
            let data = analyze(root, "run.ts", "run", None, None)?;
            assert_eq!(data["incomplete"], false, "{data}");
            let site = data["paths"]
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r["file"] == "api.ts" && r["kind"] == "return" && r["source"] == "a")
                .unwrap_or_else(|| panic!("{data}"));
            assert_eq!(site["line"], 3 + offset);
            assert_eq!(site["calls"][0]["target_line"], 1 + offset);
            assert_eq!(site["calls"][0]["arguments"], json!({"x":"a"}));
            assert!(site["calls"][0]["implementation_id"].is_string());
            assert_ne!(
                site["calls"][0]["implementation_id"],
                site["calls"][0]["symbol_id"]
            );
        }
        let path = artifact(root, "run.ts", "json");
        let original: Value = serde_json::from_slice(&fs::read(&path)?)?;
        for field in ["symbol_id", "implementation_id"] {
            let mut card = original.clone();
            let call = card["facts"]
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .find(|f| f["kind"] == "call")
                .unwrap();
            call[field] = json!("unrelated");
            fs::write(&path, serde_json::to_vec(&card)?)?;
            let data = analyze(root, "run.ts", "run", None, None)?;
            assert_eq!(data["incomplete"], true, "{field} {data}");
            assert!(
                !data["paths"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|r| r["file"] == "api.ts")
            );
        }
        Ok(())
    }

    #[test]
    fn overload26_never_guesses_an_ambient_ambiguous_or_incompatible_body() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        fs::write(
            root.join("api.d.ts"),
            "export declare function read(x:string):string;",
        )?;
        fs::write(
            root.join("run.ts"),
            "import {read} from './api';
function ambient(a:string){return read(a);}
function pick(x:string):string;
function pick(x:any){return x;}
function pick(y:any){return y;}
function ambiguous(a:string){return pick(a);}
function pair(x:string):string;
function pair(y:any, extra?:any){return y;}
declare function decide(x:string):string; class Unrelated { decide(x:string){return x;} }
function coincident(a:string){return decide(a);}
function pack(first:string,...rest:string[]):string;
function pack(first:any,rest:any){return rest;}
function packed(a:string,b:string){return pack(a,b);}
function incompatible(a:string){return pair(a);}",
        )?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        for method in [
            "ambient",
            "ambiguous",
            "incompatible",
            "coincident",
            "packed",
        ] {
            let data = analyze(root, "run.ts", method, None, None)?;
            assert_eq!(data["incomplete"], true, "{method} {data}");
            assert!(
                !data["paths"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|r| r["kind"] == "return"),
                "{data}"
            );
        }
        Ok(())
    }

    #[test]
    fn named_arguments_follow_the_implemented_partial_method_parameter() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        fs::write(
            root.join("a.cs"),
            "partial class C {
private partial string id(string value);
private partial string id(string n) { return n; }
string run(string a) { var x = id(value:a); return x; }
}",
        )?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        let data = analyze(root, "a.cs", "run", None, None)?;
        assert_eq!(returned(&data), ["a"], "{data}");
        assert!(
            data["paths"].as_array().unwrap().iter().any(
                |r| r["calls"][0]["target_line"] == 3 && r["calls"][0]["arguments"]["n"] == "a"
            ),
            "{data}"
        );
        Ok(())
    }

    #[test]
    fn a_stale_site_identity_or_parameter_cannot_be_substituted_by_name() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        fs::write(
            root.join("a.cs"),
            "class C {
string id(string v) { return v; }
string run(string a) { var x=id(v:a); return x; }
}",
        )?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        let path = artifact(root, "a.cs", "json");
        let original: Value = serde_json::from_slice(&fs::read(&path)?)?;
        let mut missing = original.clone();
        let target = missing["symbols"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|s| s["line"] == 2)
            .unwrap();
        target.as_object_mut().unwrap().remove("symbol_id");
        fs::write(&path, serde_json::to_vec(&missing)?)?;
        let data = analyze(root, "a.cs", "run", None, None)?;
        assert_ne!(
            returned(&data),
            ["a"],
            "missing declaration identity {data}"
        );
        assert_eq!(data["incomplete"], true, "{data}");
        for (field, invalid) in [
            ("span", json!([1, 2])),
            ("symbol_id", json!("unrelated")),
            ("result", json!("wrong_recipient")),
            ("result", json!("")),
            ("argument_parameters", json!(["other"])),
            ("argument_parameters", json!([])),
        ] {
            let mut card = original.clone();
            let fact = card["facts"]
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .find(|f| f["kind"] == "call")
                .unwrap();
            fact[field] = invalid;
            fs::write(&path, serde_json::to_vec(&card)?)?;
            let data = analyze(root, "a.cs", "run", None, None)?;
            assert_ne!(returned(&data), ["a"], "{field} {data}");
            assert_eq!(data["incomplete"], true, "{field} {data}");
        }
        Ok(())
    }

    #[test]
    fn conditional_fields_keep_guards_and_never_promote_the_unused_arm() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        fs::write(
            root.join("a.ts"),
            "
function build(ok:boolean,a:string,b:string) {
 return ok ? { Prompt:a } : { Prompt:b };
}
function run(a:string,b:string) { return build(false,a,b); }",
        )?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        let data = analyze(root, "a.ts", "run", None, None)?;
        let rows: Vec<_> = data["paths"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|r| r["target"] == "return.Prompt")
            .collect();
        assert_eq!(rows.len(), 1, "{data}");
        assert_eq!(rows[0]["source"], "b");
        assert_eq!(rows[0]["conditions"][0]["branch"], false);
        Ok(())
    }

    #[test]
    fn external_and_unbound_calls_have_distinct_gaps() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        fs::write(
            root.join("a.cs"),
            "class C {
void run(string value) {
 System.Console.WriteLine(value);
 Missing.Save(value);
}}",
        )?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        let data = analyze(root, "a.cs", "run", None, None)?;
        let gaps = data["gaps"].as_array().unwrap();
        for (line, reason) in [(3, "external declaration"), (4, "unresolved call")] {
            assert!(
                gaps.iter()
                    .any(|g| g["line"] == line && g["reason"] == reason),
                "{data}"
            );
        }
        Ok(())
    }

    #[test]
    fn receiver25_slice_includes_both_sites() -> Result<()> {
        for (file, source) in [
            (
                "a.cs",
                "class C {\nC Find() { return this; }\nvoid Apply() {}\nvoid Run() {\nvar p = Find();\np.Apply();\n}}",
            ),
            (
                "a.ts",
                "class C {\nFind(): C { return this; }\nApply() {}\nRun() {\nconst p = this.Find();\np.Apply();\n}}",
            ),
        ] {
            let temp = tempfile::tempdir()?;
            let root = temp.path();
            let mut index = index::Engine::open(root)?;
            for (usage, expected) in [("p.Apply()", true), ("this.Apply()", false)] {
                fs::write(root.join(file), source.replace("p.Apply()", usage))?;
                index.refresh(root, &Paths::from([file.into()]))?;
                let data = analyze(root, file, "Run", None, Some("p"))?;
                assert_eq!(
                    data["paths"].as_array().unwrap().iter().any(|r| r["kind"]
                        == "result_receiver"
                        && r["line"] == 6
                        && r["source"] == "p"
                        && r["calls"][0]["line"] == 5
                        && r["calls"][1]["line"] == 6),
                    expected,
                    "{file}: {data}"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn actual_flags_select_only_the_matching_write_after_a_guard_and_an_edit() -> Result<()> {
        for (file, source) in [
            (
                "a.cs",
                "class C { string Left, Right; bool closed;
void run(string a, string b) {
 send(flag: true, v: a);
 send(b, false);
}
void send(string v, bool flag) {
 if (closed) return;
 if (flag) this.Left = v; else this.Right = v;
}}",
            ),
            (
                "a.ts",
                "class C { Left=''; Right=''; closed=false;
run(a: string, b: string) {
 this.send(a, true);
 this.send(b, false);
}
send(v: string, flag: boolean) {
 if (this.closed) return;
 if (flag) this.Left = v; else this.Right = v;
}}",
            ),
        ] {
            let temp = tempfile::tempdir()?;
            let root = temp.path();
            let mut index = index::Engine::open(root)?;
            let swapped = source
                .replace("true", "TEMP")
                .replace("b, false", "b, true")
                .replace("TEMP", "false");
            for (text, expected) in [(source, "this.Left"), (swapped.as_str(), "this.Right")] {
                fs::write(root.join(file), text)?;
                index.refresh(root, &Paths::from([file.into()]))?;
                let data = analyze(root, file, "run", None, Some("a"))?;
                let writes: Vec<_> = data["paths"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|r| r["kind"] == "write")
                    .collect();
                assert_eq!(writes.len(), 1, "{file}: {data}");
                assert_eq!(writes[0]["source"], "a");
                assert_eq!(writes[0]["target"], expected);
                assert_eq!(writes[0]["calls"][0]["line"], 3);
                assert!(
                    writes[0]["conditions"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|g| g["line"] == 7 && g["branch"] == false)
                );
                let warm = analyze(root, file, "run", None, Some("a"))?;
                assert_eq!(warm["paths"], data["paths"]);
                assert!(warm["cache_hits"].as_u64().unwrap() >= 2);
            }
        }
        Ok(())
    }

    #[test]
    fn returns_keep_call_site_null_and_throw_separate_and_overwrites_kill_a_value() -> Result<()> {
        for (file, source) in [
            (
                "a.cs",
                "class C { string result;
void run(string a, string b, bool ok){
 var first=pick(a,ok);
 var second=pick(b,true);
 first=second;
 this.result=first;
}
string pick(string value, bool ok){
 if (!ok) return null;
 if (value==null) throw new System.Exception();
 return value;
}}",
            ),
            (
                "a.ts",
                "class C { result: string|null=null;
run(a:string,b:string,ok:boolean){
 let first=this.pick(a,ok);
 let second=this.pick(b,true);
 first=second;
 this.result=first;
}
pick(value:string,ok:boolean){
 if(!ok) return null;
 if(value==null) throw new Error('hidden');
 return value;
}}",
            ),
        ] {
            let temp = tempfile::tempdir()?;
            let root = temp.path();
            fs::write(root.join(file), source)?;
            index::Engine::open(root)?.refresh(root, &Paths::new())?;
            let data = analyze(root, file, "run", None, None)?;
            let rows = data["paths"].as_array().unwrap();
            let returns: Vec<_> = rows
                .iter()
                .filter(|r| r["kind"] == "return")
                .map(|r| (&r["source"], &r["target"]))
                .collect();
            assert_eq!(
                json!(returns),
                json!([["null", "first"], ["a", "first"], ["b", "second"]]),
                "{file}: {data}"
            );
            let writes: Vec<_> = rows
                .iter()
                .filter(|r| r["target"] == "this.result")
                .map(|r| &r["source"])
                .collect();
            assert_eq!(json!(writes), json!(["b"]), "{file}: {data}");
            assert!(rows.iter().any(|r| r["kind"] == "throw" && r["line"] == 10));
            assert!(!data.to_string().contains("hidden"));
        }
        Ok(())
    }

    #[test]
    fn caller_guards_and_object_parameters_do_not_cross_paths() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        fs::write(
            root.join("a.ts"),
            "class C { left=''; right='';
run(flag:boolean,v:string,a:C,b:C) {
 if(flag) this.take(a,v,flag);
 else this.take(b,v,flag);
}
take(dest:C,s:string,useLeft:boolean){
 if(useLeft) dest.left=s;
 else dest.right=s;
}}",
        )?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        let data = analyze(root, "a.ts", "run", None, Some("v"))?;
        let writes: Vec<_> = data["paths"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|r| r["kind"] == "write")
            .map(|r| &r["target"])
            .collect();
        assert_eq!(json!(writes), json!(["a.left", "b.right"]), "{data}");
        Ok(())
    }

    #[test]
    fn recursive_budget_and_ambiguous_line_are_explicit_gaps() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        fs::write(
            root.join("a.ts"),
            "function run(a:string,b:string){
 pick(a); pick(b);
 run(a,b);
}
function pick(x:string){return x;}",
        )?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        // A caller lacking exact positions must still abstain on this line.
        let path = artifact(root, "a.ts", "json");
        let mut card: Card = serde_json::from_slice(&fs::read(&path)?)?;
        for fact in card.facts.iter_mut().filter(|f| f.line == 2) {
            fact.span = None;
        }
        fs::write(path, serde_json::to_vec(&card)?)?;
        let data = analyze(root, "a.ts", "run", None, None)?;
        assert_eq!(data["incomplete"], true);
        assert!(
            data["paths"]
                .as_array()
                .unwrap()
                .iter()
                .all(|r| r["kind"] != "return")
        );
        assert!(
            data["gaps"]
                .as_array()
                .unwrap()
                .iter()
                .any(|g| g["line"] == 2 && g["reason"].as_str().unwrap().contains("ambiguous"))
        );
        assert!(
            data["gaps"]
                .as_array()
                .unwrap()
                .iter()
                .any(|g| g["reason"] == "repeated active call context")
        );
        assert!(data["methods"].as_u64().unwrap() <= METHODS as u64);
        Ok(())
    }

    #[test]
    fn caller_preserves_receiver_and_rechecks_callee_before_reusing_a_summary() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        fs::write(
            root.join("a.cs"),
            "class Entry { void run(Store first, Store second, string a, string b) {
 first.Save(a);
 second.Save(b);
}}",
        )?;
        let original =
            "class Store {string Left, Right; public void Save(string v){ this.Left = v; }}";
        fs::write(root.join("b.cs"), original)?;
        let mut engine = index::Engine::open(root)?;
        engine.refresh(root, &Paths::new())?;
        let slice = || analyze(root, "a.cs", "run", None, Some("a"));
        let targets = |data: &Value| {
            data["paths"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| r["target"].clone())
                .collect::<Vec<_>>()
        };
        let first = slice()?;
        assert_eq!(
            json!(targets(&first)),
            json!(["Store.Save", "first.Left"]),
            "{first}"
        );
        fs::write(
            root.join("b.cs"),
            original.replace("this.Left", "this.Right"),
        )?;
        let stale = slice()?;
        assert!(stale["incomplete"] == true);
        assert!(
            stale["gaps"]
                .as_array()
                .unwrap()
                .iter()
                .any(|g| g["reason"] == "stale or unavailable callee"),
            "{stale}"
        );
        assert!(
            stale["paths"]
                .as_array()
                .unwrap()
                .iter()
                .all(|r| r["kind"] != "write")
        );
        engine.refresh(root, &Paths::from(["b.cs".into()]))?;
        assert_eq!(
            json!(targets(&slice()?)),
            json!(["Store.Save", "first.Right"])
        );
        Ok(())
    }

    #[test]
    fn exhaustive_switch_exits_but_break_and_unmatched_cases_can_continue() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let cases = "class C { result='';
run(x:number,v:string){ switch(x){case 1:return;default:throw new Error();} this.result=v; }
grouped(x:number,v:string){ switch(x){case 1:case 2:return;default:return;} this.result=v; }
ok(x:number,v:string){ switch(x){case 1:break;default:return;} this.result=v; }
partial(x:number,v:string){ switch(x){case 1:return;} this.result=v; }
}";
        fs::write(root.join("a.ts"), cases)?;
        fs::write(
            root.join("a.cs"),
            "class C { string result;
void run(int x,string v){ switch(x){case 1:return;default:return;} this.result=v; }
void grouped(int x,string v){ switch(x){case 1:case 2:return;default:return;} this.result=v; }
void ok(int x,string v){ switch(x){case 1:break;default:return;} this.result=v; }
void partial(int x,string v){ switch(x){case 1:return;} this.result=v; }
}",
        )?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        for file in ["a.ts", "a.cs"] {
            for name in ["run", "grouped", "ok", "partial"] {
                let continues = matches!(name, "ok" | "partial");
                let data = analyze(root, file, name, None, None)?;
                let rows = data["paths"].as_array().unwrap();
                assert!(
                    rows.iter()
                        .any(|r| r["kind"] == "return" || r["kind"] == "throw"),
                    "{file} {name} {data}"
                );
                assert_eq!(
                    rows.iter().any(|r| r["target"] == "this.result"),
                    continues,
                    "{file} {name} {data}"
                );
                if continues {
                    assert!(
                        data["gaps"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .any(|g| g["reason"].as_str().unwrap().contains("switch")),
                        "{file} {name} {data}"
                    );
                }
            }
        }
        Ok(())
    }

    #[test]
    fn loop_is_not_an_exit_and_an_unknown_write_invalidates_the_alias() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        fs::write(
            root.join("a.ts"),
            "class C { after=''; other='';
run(flag:boolean, a:string,b:string) {
 let x=a;
 if(flag){while(flag){x=b;break;}}
 this.after=b;
 this.other=x;
}}",
        )?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        let data = analyze(root, "a.ts", "run", None, None)?;
        let rows = data["paths"].as_array().unwrap();
        assert!(
            rows.iter()
                .any(|r| r["target"] == "this.after" && r["conditions"] == json!([])),
            "{data}"
        );
        assert!(
            !rows
                .iter()
                .any(|r| r["target"] == "this.other" && r["source"] == "a")
        );
        assert_eq!(data["declaration"], 2);
        assert!(data["incomplete"] == true);
        Ok(())
    }

    #[test]
    fn protected_call_rethrow_and_error_return_remain_separate() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        fs::write(
            root.join("a.cs"),
            "using System.Threading.Tasks;
interface I { Task<string> Get(string x); }
class C {
async Task<string> run(I tool, string v) {
 try { return await tool.Get(v); }
 catch (System.OperationCanceledException) { throw; }
 catch (System.Exception) { return Fail(\"hidden\"); }
}
string Fail(string error, bool fatal=false) => error;
}",
        )?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        let data = analyze(root, "a.cs", "run", None, None)?;
        let rows = data["paths"].as_array().unwrap();
        for (line, kind) in [(5, "call"), (6, "throw"), (7, "call")] {
            assert!(
                rows.iter().any(|r| r["line"] == line
                    && r["kind"] == kind
                    && r["conditions"][0]["line"] == line),
                "{data}"
            );
        }
        assert!(data["incomplete"] == true);
        Ok(())
    }

    #[test]
    fn missing_default_parameter_does_not_invent_branch_choices() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        fs::write(
            root.join("a.cs"),
            "class C { string Left, Right;
void run(string a) { send(a); }
void send(string v, bool flag=false) {
 if(flag) this.Left=v; else this.Right=v;
}}",
        )?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        let data = analyze(root, "a.cs", "run", None, None)?;
        assert!(
            !data["paths"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["target"] == "this.Left"),
            "{data}"
        );
        assert!(data["incomplete"] == true);
        Ok(())
    }

    #[test]
    fn definite_throw_stops_caller_and_conditional_success_guards_its_consumer() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        fs::write(
            root.join("a.ts"),
            "class C { result='';
run(a:string){ this.guard(false); this.result=a; }
guard(ok:boolean){ if(!ok) throw new Error(); }
save(a:string,ok:boolean){let x=this.pick(a,ok);this.result=x;}
pick(v:string,flag:boolean){if (!flag) throw new Error();return v;}
}",
        )?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        let data = analyze(root, "a.ts", "run", None, None)?;
        assert!(
            data["paths"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["kind"] == "throw"),
            "{data}"
        );
        assert!(
            !data["paths"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["target"] == "this.result"),
            "{data}"
        );
        let saved = analyze(root, "a.ts", "save", None, None)?;
        assert!(
            saved["paths"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["target"] == "this.result"
                    && r["source"] == "a"
                    && r["conditions"][0]["branch"] == true),
            "{saved}"
        );
        Ok(())
    }
}
