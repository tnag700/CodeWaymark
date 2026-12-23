//! Ordered guards and their continuation. Syntax is recognized once. The
//! catalog, legacy JSON and versioned claims are projections of this value.
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use tree_sitter::Node;

#[path = "rules/claims.rs"]
mod claims;
#[path = "rules/expressions.rs"]
mod expressions;
use expressions::{Expression, condition};

const MAX_GUARDS: usize = 8;
const MAX_ATOM_BYTES: usize = 96;

#[derive(Clone, Copy, serde::Serialize)]
struct Span {
    start_byte: usize,
    end_byte: usize,
}

impl From<Node<'_>> for Span {
    fn from(node: Node<'_>) -> Self {
        Self {
            start_byte: node.start_byte(),
            end_byte: node.end_byte(),
        }
    }
}

struct Site {
    line: u32,
    end_line: u32,
    range: Span,
    standalone: bool,
    syntax: [u8; 32],
}

struct Guard {
    condition: Expression,
    test: Site,
    action: Action,
}

struct Action {
    site: Site,
    kind: ActionKind,
}

enum ActionKind {
    Return(Option<Expression>),
    Throw(String),
    RaiseName(String),
}

enum Continuation {
    Action(Action),
    NormalEnd { range: Span, line: u32 },
    Unknown(&'static str),
}

pub(in crate::flows::architecture) struct Decision {
    guards: Vec<Guard>,
    tail: Continuation,
    language: String,
    body: Span,
    // Eligibility is determined while recognizing syntax, never by
    // re-parsing the normalized expression or the rendered description.
    legacy: bool,
}

impl Action {
    fn known_value(&self) -> Option<String> {
        match &self.kind {
            ActionKind::Return(expr) => Some(expr.as_ref()?.text.clone()),
            ActionKind::Throw(ty) | ActionKind::RaiseName(ty) => Some(format!("throw {ty}")),
        }
    }

    fn legacy(&self) -> bool {
        matches!(&self.kind, ActionKind::Return(Some(expr)) if expr.legacy_atom)
    }

    fn original(&self) -> Option<Value> {
        Some(json!({"line":self.site.line, "value":self.known_value()?}))
    }
}

impl Decision {
    fn original(&self) -> Value {
        let branches: Vec<_> = self.guards.iter().map(|g| {
            json!({"condition":g.condition.text, "line":g.test.line, "then":g.action.original()})
        }).collect();
        let mut rule = json!({"branches":branches});
        if let Continuation::Action(action) = &self.tail
            && let Some(otherwise) = action.original()
        {
            rule["otherwise"] = otherwise;
        }
        rule
    }

    pub(in crate::flows::architecture) fn reads(&self, line: u32, name: &str) -> bool {
        let mentions = |site: &Site, expr: &Expression| {
            (site.line..=site.end_line).contains(&line)
                && expr.text.split_whitespace().any(|word| {
                    word == name
                        || word
                            .rsplit_once('.')
                            .is_some_and(|(_, member)| member == name)
                })
        };
        let returned = |action: &Action| matches!(&action.kind, ActionKind::Return(Some(expr)) if mentions(&action.site,expr));
        self.guards
            .iter()
            .any(|g| mentions(&g.test, &g.condition) || returned(&g.action))
            || matches!(&self.tail, Continuation::Action(action) if returned(action))
    }

    pub(in crate::flows::architecture) fn lines(&self) -> BTreeSet<u32> {
        let mut lines: BTreeSet<_> = self
            .guards
            .iter()
            .flat_map(|g| [g.test.line, g.action.site.line])
            .collect();
        match &self.tail {
            Continuation::Action(a) => {
                lines.insert(a.site.line);
            }
            Continuation::NormalEnd { line, .. } => {
                lines.insert(*line);
            }
            Continuation::Unknown(_) => {}
        }
        lines
    }

    pub(in crate::flows::architecture) fn terms(&self) -> String {
        use std::fmt::Write as _;
        let mut terms = String::new();
        for guard in &self.guards {
            let _ = write!(
                terms,
                " {} {}",
                guard.condition.text,
                guard.action.known_value().unwrap_or_default()
            );
        }
        terms
    }

    pub(in crate::flows::architecture) fn fallback(&self) -> Option<String> {
        match &self.tail {
            Continuation::Action(action) => action.known_value(),
            _ => None,
        }
    }
}

#[cfg(test)]
fn extract(language: &str, source: &str) -> BTreeMap<u32, Value> {
    decisions(language, source, &mut BTreeMap::new())
        .into_iter()
        .filter_map(|(line, d)| Some((line, legacy(&d)?)))
        .collect()
}

pub(super) fn legacy(decision: &Decision) -> Option<Value> {
    decision.legacy.then(|| decision.original())
}

#[cfg(test)]
fn catalog(language: &str, source: &str) -> BTreeMap<u32, Value> {
    decisions(language, source, &mut BTreeMap::new())
        .into_iter()
        .map(|(line, d)| (line, d.original()))
        .collect()
}

pub(in crate::flows::architecture) fn decisions(
    language: &str,
    source: &str,
    stops: &mut BTreeMap<u32, u32>,
) -> BTreeMap<u32, Decision> {
    let mut rules = BTreeMap::new();
    let parsed = crate::syntax::inspect(language, source, |def, body| {
        if matches!(body.kind(), "block" | "statement_block")
            && let Some(parent) = body.parent()
            && is_callable(parent)
            && parent.child_by_field_name("body") == Some(body)
            && !parent.has_error()
        {
            let (rule, stop) = decision(language, body, source);
            if let Some(line) = stop {
                stops.insert(def.line, line);
            }
            if let Some(rule) = rule {
                rules.insert(def.line, rule);
            }
        }
    });
    // A row address cannot distinguish two declarations sharing a line.
    let mut seen = BTreeSet::new();
    for def in parsed.defs {
        if matches!(def.kind.as_str(), "method" | "function" | "constructor")
            && !seen.insert(def.line)
        {
            rules.remove(&def.line);
            stops.remove(&def.line);
        }
    }
    rules
}

// Skip only siblings following an unconditional top-level exit. An exit
// nested in a guard never cuts off the rest of the enclosing method.
fn dead_from(statement: Node<'_>, next: Option<&Node<'_>>) -> Option<u32> {
    let inner = unwrap_statement(statement)?;
    if matches!(
        inner.kind(),
        "return_statement" | "return_expression" | "throw_statement" | "raise_statement"
    ) {
        Some(next?.start_position().row as u32 + 1)
    } else {
        None
    }
}

fn is_callable(parent: Node<'_>) -> bool {
    match parent.kind() {
        "method_declaration"
        | "method_definition"
        | "function_definition"
        | "function_declaration"
        | "function_item" => true,
        "arrow_function" => parent.parent().is_some_and(|p| {
            p.kind() == "variable_declarator" && p.child_by_field_name("value") == Some(parent)
        }),
        _ => false,
    }
}

pub(in crate::flows::architecture) fn summary(rule: &Value) -> String {
    let mut parts = Vec::new();
    for branch in rule["branches"].as_array().into_iter().flatten() {
        parts.push(format!(
            "{} → {}",
            branch["condition"].as_str().unwrap_or_default(),
            branch["then"]["value"].as_str().unwrap_or_default()
        ));
    }
    parts.push(match rule["otherwise"]["value"].as_str() {
        Some(value) => format!("иначе → {value}"),
        None => "продолжение неизвестно".into(),
    });
    parts.join(" · ")
}

fn decision(language: &str, body: Node<'_>, source: &str) -> (Option<Decision>, Option<u32>) {
    let mut guards = Vec::new();
    let mut tail = None;
    let mut stop = None;
    // Comments are not actions. Keep the old eligibility check, which
    // treated an extra named child as a gap in the legacy projection.
    let mut commented = false;
    let mut cursor = body.walk();
    let mut statements = body
        .named_children(&mut cursor)
        .filter(|n| {
            let comment = matches!(n.kind(), "comment" | "line_comment" | "block_comment");
            commented |= comment;
            !comment
        })
        .peekable();
    // Only a leading plain string can be a docstring. An interpolated
    // string may call user code before reaching the first condition.
    let docstring = language == "python"
        && statements.peek().is_some_and(|&statement| {
            unwrap_statement(statement).is_some_and(|expr| {
                expr.kind() == "string"
                    && source[expr.byte_range()]
                        .trim_start_matches(['r', 'R', 'u', 'U'])
                        .starts_with(['"', '\''])
            })
        });
    if docstring {
        statements.next();
    }
    while let Some(statement) = statements.next() {
        // Even after the first gap the catalog needs the cutoff for dead calls.
        if let Some(line) = dead_from(statement, statements.peek()) {
            stop = Some(line);
            tail.get_or_insert(Continuation::Unknown("unsupported"));
            break;
        }
        if tail.is_some() {
            continue;
        }
        if !guards.is_empty()
            && statements.peek().is_none()
            && let Some(exit) = final_action(language, statement, source)
        {
            tail = Some(Continuation::Action(exit));
            break;
        }
        let inner = unwrap_statement(statement).unwrap_or(statement);
        if !matches!(inner.kind(), "if_statement" | "if_expression") {
            tail = Some(Continuation::Unknown("unsupported"));
        } else if guards.len() == MAX_GUARDS {
            tail = Some(Continuation::Unknown("guard_limit"));
        } else if let Some(guard) = guard(language, inner, source, guards.is_empty()) {
            guards.push(guard);
            if inner.child_by_field_name("alternative").is_some() {
                tail = Some(Continuation::Unknown("unsupported"));
            }
        } else {
            tail = Some(Continuation::Unknown("unsupported"));
        }
    }
    if guards.is_empty() {
        return (None, stop);
    }
    let tail = tail.unwrap_or_else(|| end_of_body(language, body, source));
    let legacy = !commented
        && !docstring
        && matches!(&tail, Continuation::Action(exit) if exit.legacy())
        && guards
            .iter()
            .all(|g| g.condition.legacy_test && g.action.legacy());
    let rule = Decision {
        guards,
        tail,
        language: language.into(),
        body: body.into(),
        legacy,
    };
    (Some(rule), stop)
}

fn end_of_body(language: &str, body: Node<'_>, source: &str) -> Continuation {
    let field = match language {
        "csharp" => "returns",
        "java" => "type",
        _ => return Continuation::Unknown("unsupported"),
    };
    if let Some(method) = body.parent()
        && method.kind() == "method_declaration"
        && let Some(ty) = method.child_by_field_name(field)
        && &source[ty.byte_range()] == "void"
        && let Some(close) = body.child(body.child_count().saturating_sub(1) as u32)
        && close.kind() == "}"
        && !close.is_missing()
    {
        return Continuation::NormalEnd {
            range: close.into(),
            line: close.start_position().row as u32 + 1,
        };
    }
    Continuation::Unknown("unsupported")
}

fn final_action(language: &str, statement: Node<'_>, source: &str) -> Option<Action> {
    // Implicit Rust tails are admitted only for recognized expressions.
    // The presence of an explicit return is evidence even when its value is opaque.
    if language == "rust"
        && !matches!(
            statement.kind(),
            "expression_statement" | "return_expression"
        )
    {
        let expression = condition(statement, source, 0)?;
        return Some(Action {
            site: site(statement, source),
            kind: ActionKind::Return(Some(expression)),
        });
    }
    action(language, statement, source)
}

fn guard(language: &str, guard: Node<'_>, source: &str, first: bool) -> Option<Guard> {
    if language != "python" && guard.named_child_count() != 2 {
        return None;
    }
    let mut test = guard.child_by_field_name("condition")?;
    // Keep the existing range for previously admitted tests. For new Python
    // predicates retain even the outer parentheses in both text and evidence.
    if test.kind() == "parenthesized_expression"
        && test.named_child_count() == 1
        && let Some(inner) = test.named_child(0)
        && (language != "python" || condition(inner, source, 0).is_some())
    {
        test = inner;
    }
    let mut condition = if language == "python" {
        expressions::python_test(test, source)?
    } else {
        condition(test, source, 0)?
    };
    let mut arm = guard.child_by_field_name("consequence")?;
    if language == "python" && arm.kind() == "block" {
        condition.legacy_test &= guard.named_child_count() == 2 && arm.named_child_count() == 1;
        let mut cursor = arm.walk();
        let mut statements = arm
            .named_children(&mut cursor)
            .filter(|n| n.kind() != "comment");
        arm = statements.next()?;
        if statements.next().is_some() {
            return None;
        }
    } else if matches!(arm.kind(), "block" | "statement_block") && arm.named_child_count() == 1 {
        arm = arm.named_child(0)?;
    }
    let action = action(language, arm, source)?;
    // Keep the original admission boundary. Once a supported guard anchors
    // a rule, an explicit return remains evidence even if its value is opaque.
    if first && matches!(action.kind, ActionKind::Return(None)) {
        return None;
    }
    Some(Guard {
        condition,
        test: site(test, source),
        action,
    })
}

fn unwrap_statement(node: Node<'_>) -> Option<Node<'_>> {
    if node.kind() == "expression_statement" && node.named_child_count() == 1 {
        node.named_child(0)
    } else {
        Some(node)
    }
}

fn action(language: &str, outer: Node<'_>, source: &str) -> Option<Action> {
    let statement = unwrap_statement(outer)?;
    if language == "python"
        && statement.kind() == "return_statement"
        && &source[statement.byte_range()] == "return"
    {
        return Some(Action {
            site: site(outer, source),
            kind: ActionKind::Return(Some(Expression::atom("None", true, false))),
        });
    }
    let expr = statement.named_child(0)?;
    let single = statement.named_child_count() == 1
        && statement.child_by_field_name("cause").is_none()
        && matches!(
            source[expr.end_byte()..statement.end_byte()].trim(),
            "" | ";"
        );
    let kind = match statement.kind() {
        "return_statement" | "return_expression" => ActionKind::Return(if single {
            condition(expr, source, 0)
        } else {
            None
        }),
        "raise_statement" if single && expr.kind() == "identifier" => {
            let name = &source[expr.byte_range()];
            if name.len() > MAX_ATOM_BYTES || !name.starts_with(char::is_uppercase) {
                return None;
            }
            ActionKind::RaiseName(name.into())
        }
        "throw_statement" | "raise_statement" if single => {
            expr.child_by_field_name("arguments")?;
            let ty = super::super::outcomes::thrown_type(expr, source)?;
            if ty.len() > MAX_ATOM_BYTES || ty.contains('.') || expr.named_child_count() != 2 {
                return None;
            }
            ActionKind::Throw(ty.into())
        }
        _ => return None,
    };
    Some(Action {
        site: site(outer, source),
        kind,
    })
}

fn site(node: Node<'_>, source: &str) -> Site {
    let start = node.start_position();
    let suffix = &source[node.end_byte()..];
    let standalone = start.row == node.end_position().row
        && source[node.start_byte() - start.column..node.start_byte()]
            .trim()
            .is_empty()
        && suffix
            .split('\n')
            .next()
            .is_none_or(|s| s.trim().is_empty());
    Site {
        line: start.row as u32 + 1,
        end_line: node.end_position().row as u32 + 1,
        range: node.into(),
        standalone,
        syntax: claims::syntax_key(node, source),
    }
}

pub(super) fn evidence(
    decision: &Decision,
    owner: &str,
    dependencies: &BTreeMap<String, String>,
) -> Value {
    claims::evidence(decision, owner, dependencies)
}

const UNKNOWN_VALUE: &str =
    "если вычисление завершится нормально, метод вернёт его результат, значение неизвестно";
const NORMAL_END: &str = "метод завершается без возвращаемого значения";
const UNKNOWN_TAIL: &str = "продолжение неизвестно";
const UNKNOWN_EXCEPTION: &str = "тип исключения неизвестен";
const THROW_ASSUMPTION: &str =
    "если вычисление аргументов и создание исключения завершатся успешно";

pub(crate) fn action_text(action: &Value, markdown: bool) -> String {
    let Some(value) = action["value"].as_str() else {
        return UNKNOWN_VALUE.into();
    };
    let quote = if markdown { "`" } else { "" };
    if action["value_status"] == "written_operand" {
        format!("{quote}raise {value}{quote} ({UNKNOWN_EXCEPTION})")
    } else if action["kind"] == "throw" {
        format!("выбросить {quote}{value}{quote} ({THROW_ASSUMPTION})")
    } else {
        format!("вернуть {quote}{value}{quote}")
    }
}

pub(crate) fn tail_text(tail: &Value, markdown: bool) -> String {
    match tail["kind"].as_str() {
        Some("action") => action_text(&tail["action"], markdown),
        Some("normal_end") => NORMAL_END.into(),
        _ => UNKNOWN_TAIL.into(),
    }
}

fn sequence(mut parts: Vec<String>, tail: Option<String>) -> String {
    parts.push(match tail {
        Some(text) => format!("иначе → {text}"),
        None => UNKNOWN_TAIL.into(),
    });
    parts.join(" · ")
}

pub(super) fn decision_summary(data: &Value) -> String {
    let parts = data["branches"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|g| {
            let condition = g["condition"].as_str().unwrap_or_default();
            format!("{condition} → {}", action_text(&g["action"], false))
        })
        .collect();
    let tail = &data["tail"];
    sequence(
        parts,
        (tail["kind"] != "unknown").then(|| tail_text(tail, false)),
    )
}

// Preserve the compact index wording and search tokens of alpha.10.
pub(in crate::flows::architecture) fn catalog_summary(decision: &Decision) -> String {
    fn compact(action: &Action) -> String {
        match &action.kind {
            ActionKind::Throw(ty) => format!("throw {ty} ({THROW_ASSUMPTION})"),
            ActionKind::RaiseName(name) => format!("raise {name} ({UNKNOWN_EXCEPTION})"),
            ActionKind::Return(Some(expr)) => expr.text.clone(),
            ActionKind::Return(None) => UNKNOWN_VALUE.into(),
        }
    }
    let parts = decision
        .guards
        .iter()
        .map(|g| format!("{} → {}", g.condition.text, compact(&g.action)))
        .collect();
    let tail = match &decision.tail {
        Continuation::Action(action) => Some(compact(action)),
        Continuation::NormalEnd { .. } => Some(NORMAL_END.into()),
        Continuation::Unknown(_) => None,
    };
    sequence(parts, tail)
}

#[cfg(test)]
#[path = "rules/decision_tests.rs"]
mod decision_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn catalog_compares_rust_fields_before_an_unknown_continuation() {
        let src = "fn has_space(order: &Order, stock: &Supply) -> bool {
            if order.count != stock.count {
                return order.count < stock.count;
            }
            available(order)
        }";
        assert_eq!(
            catalog("rust", src).remove(&1),
            Some(
                json!({"branches":[{"condition":"order.count != stock.count","line":2,
                "then":{"line":3,"value":"order.count < stock.count"}}]})
            )
        );
    }

    #[test]
    fn catalog_compares_java_fields_in_a_return() {
        let src = "class C {
            boolean fits(Box box, int limit) {
                if (box.item.size > 0) return box.item.size <= limit;
                return false;
            }
        }";
        assert_eq!(
            catalog("java", src).get(&2).map(summary).as_deref(),
            Some("box.item.size > 0 → box.item.size <= limit · иначе → false")
        );
        assert!(extract("java", src).is_empty());
    }

    #[test]
    fn catalog_compares_values_in_a_rust_tail_without_changing_scenarios() {
        let src = "fn fits(x: i32, y: i32) -> bool { if x == 0 { return false; } x < y }";
        assert_eq!(
            catalog("rust", src).get(&1).map(summary).as_deref(),
            Some("x == 0 → false · иначе → x < y")
        );
        assert!(extract("rust", src).is_empty());
    }

    #[test]
    fn catalog_rejects_complex_or_literal_comparison_operands() {
        for expr in [
            "x.read().count < y",
            "x.count < compute(y)",
            "x.data.item.count < y",
            "x.0 < y",
            "x.label == \"hidden\"",
        ] {
            let src =
                format!("fn f(x: Item, y: i32) -> bool {{ if y > 0 {{ return {expr}; }} false }}");
            assert!(catalog("rust", &src).is_empty(), "{expr}");
        }
        let java =
            "class C { boolean f(Box x) { if (x.item().size > 0) return true; return false; } }";
        assert!(catalog("java", java).is_empty());
    }

    #[test]
    fn catalog_combines_simple_null_checks() {
        let src = "class C { int Pick(int? a, int? b, int limit) { if (a is null && b is null) return limit; return Read(); } }";
        assert_eq!(
            catalog("csharp", src).get(&1).map(summary).as_deref(),
            Some("a is null && b is null → limit · продолжение неизвестно")
        );
        assert!(catalog("csharp", &src.replace("&&", "||")).is_empty());
    }

    #[test]
    fn catalog_preserves_complete_rules() {
        let source = "fn choose(n:i32)->i32 { if n < 0 { return -1; } 1 }";
        let rules = catalog("rust", source);
        assert_eq!(rules, extract("rust", source));
        assert_eq!(summary(&rules[&1]), "n < 0 → -1 · иначе → 1");
    }

    #[test]
    fn catalog_never_attaches_a_fallback_after_the_guard_limit() {
        let guards = (1..=8)
            .map(|n| format!("if (x == {n}) return {n}; "))
            .collect::<String>();
        let full = format!("function f(x) {{ {guards} return 0; }}");
        assert_eq!(catalog("javascript", &full)[&1]["otherwise"]["value"], "0");
        let long = format!("function f(x) {{ {guards} if (x == 9) return 9; return 0; }}");
        let rules = catalog("javascript", &long);
        assert_eq!(rules[&1]["branches"].as_array().unwrap().len(), 8);
        assert!(rules[&1].get("otherwise").is_none());
        assert!(extract("javascript", &long).is_empty());
    }

    #[test]
    fn catalog_can_prove_the_fallback_after_a_simple_throw() {
        let source = "def f(x):\n    if x is None: raise ValueError('hidden')\n    return x";
        assert!(extract("python", source).is_empty());
        assert_eq!(
            summary(&catalog("python", source)[&1]),
            "x is None → throw ValueError · иначе → x"
        );
    }

    #[test]
    fn catalog_requires_simple_construction_for_an_exception() {
        let source = "class C { void F(bool x) { if (x) throw new Failure { Code = Read() }; } }";
        assert!(catalog("csharp", source).is_empty());
    }

    #[test]
    fn catalog_keeps_only_the_ordered_prefix_and_hides_exception_arguments() {
        let source = r#"class C {
            int Check(Request x) {
                if (x is null)
                    throw new InvalidRequest("private detail");
                if (x.items.Count == 0) { return -1; }
                x.Refresh();
                if (x.ready) return 1;
                return 2;
            }
        }"#;
        assert!(extract("csharp", source).is_empty());
        let rule = catalog("csharp", source).remove(&2);
        assert_eq!(
            rule,
            Some(json!({"branches":[
                {"condition":"x is null","line":3,"then":{"line":4,"value":"throw InvalidRequest"}},
                {"condition":"x.items.Count == 0","line":5,"then":{"line":5,"value":"-1"}}
            ]}))
        );
        let text = summary(&rule.unwrap());
        assert!(
            text.contains("продолжение неизвестно") && !text.contains("иначе"),
            "{text}"
        );
    }

    #[test]
    fn catalog_handles_standalone_guards_without_guessing_an_exit() {
        for (language, source, condition, value) in [
            (
                "javascript",
                "function f(x) { if (x === null) throw new Error('hidden'); }",
                "x === null",
                "throw Error",
            ),
            (
                "python",
                "def f(x):\n    if x is None: raise ValueError('hidden')",
                "x is None",
                "throw ValueError",
            ),
            (
                "java",
                "class C { void f(Object x) { if (x == null) throw new BadInput(); } }",
                "x == null",
                "throw BadInput",
            ),
            (
                "csharp",
                "class C { object F(object x) { if (x == null) return null; return Load(x); } }",
                "x == null",
                "null",
            ),
            (
                "rust",
                "fn f(x: i32) -> i32 { if x < 0 { return -1; } compute(x) }",
                "x < 0",
                "-1",
            ),
        ] {
            let line = source.lines().count();
            assert_eq!(
                catalog(language, source).remove(&1),
                Some(json!({"branches":[
                    {"condition":condition,"line":line,"then":{"line":line,"value":value}}
                ]})),
                "{language}"
            );
            assert!(extract(language, source).is_empty(), "{language}");
        }
    }

    #[test]
    fn catalog_skips_unsafe_or_ambiguous_guards() {
        for source in [
            "function f(x) { before(); if (x) return true; }",
            "function f(x) { if (x) { log(); return true; } }",
            "function f(x) { if (x) return true; else fail(); }",
            "function f(x) { if (x) return 'hidden'; }",
            "function f(x) { if (x) throw buildError('hidden'); }",
            "function f(x) { if (x) throw new lookup.Type('hidden'); }",
            "function f(x) { if (x.load().items) return true; }",
            "function f(x) { if (x.a.b.c) return true; }",
            "function f(x) { if (x === 'hidden') return true; }",
            "function f(x) { if (x) return true; broken( ; }",
            "function f(x) { if (x) return true; } function other() {}",
        ] {
            assert!(catalog("javascript", source).is_empty(), "{source}");
        }
    }

    #[test]
    fn rule30_boundary_and_provenance() {
        for op in ["<=", "<"] {
            let source =
                format!("def check(n):\n    if n {op} 0:\n        return False\n    return True\n");
            assert_eq!(
                extract("python", &source).remove(&1),
                Some(json!({
                    "branches":[{"condition":format!("n {op} 0"), "line":2,
                    "then":{"line":3,"value":"False"}}],
                    "otherwise":{"line":4,"value":"True"}
                }))
            );
        }
    }

    #[test]
    fn rule30_shared_shape() {
        for (lang, source) in [
            (
                "csharp",
                "class C {\n bool Check(int n) { if (n <= 0) { return false; } return true; }\n}",
            ),
            (
                "javascript",
                "\nfunction check(n) { if (n <= 0) return false; return true; }",
            ),
        ] {
            assert_eq!(
                extract(lang, source).remove(&2),
                Some(json!({
                    "branches":[{"condition":"n <= 0", "line":2,
                    "then":{"line":2,"value":"false"}}],
                    "otherwise":{"line":2,"value":"true"}
                })),
                "{lang}"
            );
        }
    }

    #[test]
    fn rule30_ordered_guards() {
        let source = "class C {\n Action Choose(int n, bool ready, int limit) {
            if (n == Config.Code && ready) { return Action.Start; }
            if (n >= limit) return Action.Stop;
            return Action.Wait;
        }}";
        assert_eq!(
            extract("csharp", source).remove(&2),
            Some(json!({
                "branches":[
                    {"condition":"n == Config.Code && ready","line":3,"then":{"line":3,"value":"Action.Start"}},
                    {"condition":"n >= limit","line":4,"then":{"line":4,"value":"Action.Stop"}}
                ],"otherwise":{"line":5,"value":"Action.Wait"}
            }))
        );
        let two = "function a(n){if(n<1)return false;return true;} function b(){}";
        assert!(extract("javascript", two).is_empty());
    }

    #[test]
    fn rule30_rejects_unsupported_bodies() {
        for body in [
            "if n < 0: return 'hidden'\n    return True",
            "if check(n) < 0: return False\n    return True",
            "if n < 0: return False\n    else: return True\n    return False",
            "if n < 0: return False\n    return True, False",
            "while n:\n        if n < 0: return False\n        return True",
        ] {
            let source = format!("def check(n):\n    {body}\n");
            assert_eq!(extract("python", &source).remove(&1), None, "{body}");
        }
    }

    #[test]
    fn rule30_constructor_collision() {
        assert!(extract("csharp","class C { C(int n) {} bool Check(int n) { if (n < 0) return false; return true; } }").is_empty());
    }
    #[test]
    fn rule30_rust_returns() {
        for end in ["true", "return true;"] {
            let code = format!("fn check(n:i32)->bool {{ if n <= 0 {{ return false; }} {end} }}");
            assert_eq!(extract("rust", &code)[&1]["otherwise"]["value"], "true");
        }
    }
    #[test]
    fn rule30_arrow() {
        let source =
            "export const check = (n: number) => { if (n < 0) return false; return true; };";
        assert_eq!(
            extract("typescript", source)[&1]["branches"][0]["condition"],
            "n < 0"
        );
        assert!(
            extract(
                "javascript",
                "function outer(){ return xs.map(n => { if(n<0)return false;return true; }); }"
            )
            .is_empty()
        );
    }
    #[test]
    fn rule30_signed() {
        let source = "def check(n):\n    if n < -1: return -1\n    return 0";
        assert_eq!(
            extract("python", source)[&1]["branches"][0]["then"]["value"],
            "-1"
        );
    }
}
