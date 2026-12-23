use super::*;
use crate::report::{Report, Row};
use crate::semantic::{Binding, Derivation};
use serde_json::json;
use std::sync::Arc;

#[derive(Clone, Copy)]
pub(super) struct Scope<'a> {
    pub(super) card: &'a Card,
    pub(super) method: &'a Symbol,
}

fn at<'a>(card: &'a Card, name: &str, line: u32) -> Option<Scope<'a>> {
    let mut candidates = card
        .symbols
        .iter()
        .filter(|s| view::short(&s.name) == name && (s.line..=s.end).contains(&line));
    let mut method = candidates.next()?;
    for other in candidates {
        if other.line > method.line && other.end < method.end {
            method = other;
        } else if other.line >= method.line || other.end <= method.end {
            // Same-line overloads and intersecting scopes are ambiguous.
            return None;
        }
    }
    Some(Scope { card, method })
}

impl<'a> Scope<'a> {
    pub(super) fn owns(self, name: &str, line: u32) -> bool {
        name == view::short(&self.method.name)
            && (self.method.line..=self.method.end).contains(&line)
            && at(self.card, name, line)
                .is_some_and(|found| std::ptr::eq(found.method, self.method))
    }

    fn facts(self) -> impl Iterator<Item = &'a Fact> {
        self.card
            .facts
            .iter()
            .filter(move |f| self.owns(&f.owner, f.line))
    }

    fn row(self, kind: &str, line: u32, label: String, depth: u8) -> Row {
        let provenance = if self.card.analyzer == "Tree-sitter" {
            "inferred"
        } else {
            &self.card.analyzer
        };
        Row::new(kind, &self.card.path, line, label, provenance, depth)
    }
}

struct Search<'a> {
    root: &'a Path,
    view: &'a View,
    cards: BTreeMap<String, Option<Arc<Card>>>,
    index: Option<BTreeMap<String, Paths>>,
    trail: Vec<String>,
    report: Report,
}

impl Search<'_> {
    // An inferred step also weakens the upstream part of that path.
    fn mark_inferred(&mut self, start: usize) {
        for row in &mut self.report.rows[start..] {
            row.provenance = "inferred".into();
        }
    }

    fn card(&mut self, file: &str) -> Option<Arc<Card>> {
        if let Some(card) = self.cards.get(file) {
            return card.clone();
        }
        if self.cards.len() >= 192 {
            self.report.incomplete = true;
            return None;
        }
        let current = view::current(self.root, file);
        self.report.incomplete |= current.is_none();
        self.cards.insert(file.into(), current.clone());
        current
    }

    fn full(&mut self) -> bool {
        if self.report.rows.len() < 128 {
            return false;
        }
        self.report.incomplete = true;
        true
    }

    fn callers(&mut self, target: Scope, parameter: &str, depth: u8) {
        if depth > self.view.depth {
            return;
        }
        for file in incoming(self.index.as_ref(), target.card) {
            if self.full() {
                break;
            }
            if !self.view.include_tests && is_test(&file) {
                continue;
            }
            if file == target.card.path {
                self.calls(target.card, target, parameter, depth);
            } else if let Some(card) = self.card(&file) {
                self.calls(&card, target, parameter, depth);
            }
        }
    }

    fn calls(&mut self, card: &Card, target: Scope, parameter: &str, depth: u8) {
        if self.view.include_inferred && card.analyzer == "Tree-sitter" {
            self.positions(card, target, parameter, depth);
            return;
        }
        for call in &card.facts {
            if call.kind != "call"
                || call.target_file != target.card.path
                || !target.owns(call.name.rsplit('.').next().unwrap(), call.target_line)
            {
                continue;
            }
            let Some(b) = call.bindings.iter().find(|b| b.parameter == parameter) else {
                continue;
            };
            if let Some(caller) = at(card, &call.owner, call.line) {
                self.argument(
                    caller,
                    call,
                    b,
                    depth,
                    "argument",
                    Some(&target.method.name),
                );
            }
        }
    }

    fn argument(
        &mut self,
        caller: Scope,
        call: &Fact,
        b: &Binding,
        depth: u8,
        kind: &str,
        symbol: Option<&str>,
    ) {
        if self.full() {
            return;
        }
        let (owner, callee) = (&caller.method.name, &call.name);
        let label = if kind == "write" {
            format!("{owner} · {} → {callee}", b.input)
        } else {
            format!("{owner} · {} → {callee}.{}", b.input, b.parameter)
        };
        let mut data = json!({"caller":owner,"caller_line":caller.method.line,"callee":callee,"callee_symbol":symbol,"input":b.input,
            "parameter":b.parameter,"via":b.derivations,"trail":self.trail});
        let mut row = caller.row(kind, call.line, label, depth);
        if call.target_file.is_empty() {
            data["resolved"] = false.into();
        } else {
            row = row.to(&call.target_file, call.target_line);
        }
        self.report.rows.push(row.data(data));
        self.upstream(caller, call.line, b, depth);
    }

    fn upstream(&mut self, caller: Scope, site: u32, b: &Binding, depth: u8) {
        if depth == self.view.depth {
            return;
        }
        self.trail.push(format!(
            "{}:{site}:{}→{}",
            caller.card.path, b.input, b.parameter
        ));
        if let Some(line) = b.source_line {
            let mut origins = caller
                .facts()
                .filter(|c| c.kind == "call" && c.line == line && c.result == b.input);
            if let Some(call) = origins.next()
                && origins.next().is_none()
            {
                self.result(caller, call, depth + 1);
            } else {
                self.report.incomplete = true;
            }
        } else if let Some(param) = forwarded(b) {
            self.callers(caller, param, depth + 1);
        }
        self.trail.pop();
    }

    // Follow a return into the particular call that produced this value. Never
    // restart the search from every caller of the producing method.
    fn result(&mut self, caller: Scope, call: &Fact, depth: u8) {
        if call.target_file.is_empty() || (!self.view.include_tests && is_test(&call.target_file)) {
            return;
        }
        let Some(card) = self.card(&call.target_file) else {
            return;
        };
        let Some(callee) = at(
            &card,
            call.name.rsplit('.').next().unwrap(),
            call.target_line,
        ) else {
            self.report.incomplete = true;
            return;
        };
        let interface = card.interface(callee.method);
        let dispatch = interface.and_then(|owner| {
            values::implementation(self.root, &card, owner, callee.method, self.view)
        });
        let body = dispatch.as_ref().map_or(callee, |(dest, id)| Scope {
            card: dest,
            method: &dest.symbols[*id],
        });
        let mut found = false;
        for ret in body
            .facts()
            .filter(|r| r.kind == "return" && !r.detail.is_empty())
        {
            if interface.is_some() && dispatch.is_none() {
                break;
            }
            if ret.constructed_result() && !self.view.include_inferred {
                continue;
            }
            let start = self.report.rows.len();
            found = true;
            if self.full() {
                return;
            }
            let binding = ret.bindings.first();
            let slot = binding.and_then(forwarded);
            let contract = if dispatch.is_some() {
                slot.and_then(|param| values::mapped(body.method, callee.method, param))
            } else {
                slot
            };
            let origin =
                contract.and_then(|param| call.bindings.iter().find(|b| b.parameter == param));
            let label = format!(
                "{} · {}.{} → {}",
                caller.method.name, call.name, ret.detail, call.result
            );
            let mut data = json!({"caller":caller.method.name,"callee":call.name,"result":call.result,
                "caller_line":caller.method.line,"callee_symbol":body.method.name,
                "return_line":ret.line,"returned":ret.detail,"via":binding.map(|b|&b.derivations),
                "caller_via":origin.map(|b|&b.derivations),
                "input":origin.map(|b|&b.input),"parameter":origin.map(|b|&b.parameter),"trail":self.trail});
            let line = if dispatch.is_some() {
                data["interface_file"] = json!(card.path);
                data["interface_line"] = json!(call.target_line);
                data["implementation_parameter"] = json!(slot);
                body.method.line
            } else {
                call.target_line
            };
            self.report.rows.push(
                caller
                    .row("result", call.line, label, depth)
                    .to(&body.card.path, line)
                    .data(data),
            );
            if let Some(b) = origin {
                self.upstream(caller, call.line, b, depth);
            }
            if ret.constructed_result() || dispatch.is_some() {
                self.mark_inferred(start);
            }
        }
        if !found && !self.full() {
            let label = format!("{} · {} → {}", caller.method.name, call.name, call.result);
            let data = json!({"caller":caller.method.name,"caller_line":caller.method.line,"callee_symbol":callee.method.name,
                "callee":call.name,"result":call.result,"trail":self.trail});
            self.report.rows.push(
                caller
                    .row("result", call.line, label, depth)
                    .to(&card.path, call.target_line)
                    .data(data),
            );
        }
    }

    fn sinks(&mut self, scope: Scope, value: &str) {
        let named_call = value.strip_prefix("call:");
        for f in scope.facts() {
            let (kind, inputs) = match f.kind.as_str() {
                "write" if value == "write" || value == f.name => ("write", &f.bindings),
                "call" | "unknown_call" if named_call == Some(&f.name) => (
                    "sink",
                    if f.target_file.is_empty() {
                        &f.sinks
                    } else {
                        &f.bindings
                    },
                ),
                _ => continue,
            };
            if !f.target_file.is_empty()
                && ((!self.view.include_tests && is_test(&f.target_file))
                    || (f.target_file != scope.card.path && self.card(&f.target_file).is_none()))
            {
                continue;
            }
            for b in inputs {
                self.argument(scope, f, b, 1, kind, None);
            }
        }
    }

    fn local(&mut self, scope: Scope, value: &str) {
        let mut seen = BTreeSet::new();
        for f in scope.facts() {
            if f.constructed_result() && !self.view.include_inferred {
                continue;
            }
            let start = self.report.rows.len();
            if self.full() {
                return;
            }
            if f.kind == "call" && f.result == value {
                self.result(scope, f, 1);
            }
            if value == "return" && f.kind == "return" && !f.detail.is_empty() {
                let b = f.bindings.first();
                let label = format!("{} · {} → return", scope.method.name, f.detail);
                let data = json!({"caller":scope.method.name,"caller_line":scope.method.line,"input":f.detail,"parameter":"return","via":b.map(|x|&x.derivations)});
                self.report
                    .rows
                    .push(scope.row("return", f.line, label, 1).data(data));
                if let Some(binding) = b {
                    self.upstream(scope, f.line, binding, 1);
                }
            }
            for b in f.bindings.iter().chain(&f.sinks) {
                if let Some(i) = b.derivations.iter().position(|s| s.output == value) {
                    let step = &b.derivations[i];
                    if !seen.insert(step.line) {
                        continue;
                    }
                    let label = format!("{} · {step}", scope.method.name);
                    let data = json!({"caller":scope.method.name,"caller_line":scope.method.line,"input":step.input,"output":value,"via":&b.derivations[..=i]});
                    self.report
                        .rows
                        .push(scope.row("local", step.line, label, 1).data(data));
                    self.upstream(scope, step.line, b, 1);
                }
            }
            if f.constructed_result() {
                self.mark_inferred(start);
            }
        }
    }

    fn positions(&mut self, card: &Card, target: Scope, parameter: &str, depth: u8) {
        let Some(signature) = &target.method.signature else {
            return;
        };
        let Ok(src) = fs::read_to_string(self.root.join(&card.path)) else {
            return;
        };
        if digest(src.as_bytes()) != card.sha256 {
            self.report.incomplete = true;
            return;
        }
        let lines: Vec<_> = src.lines().collect();
        for e in card.edges.iter().filter(|e| {
            e.kind == "calls"
                && e.from.file == card.path
                && e.to.file == target.card.path
                && e.to.name == target.method.name
                && e.to.line == target.method.line
                && e.provenance != "heuristic"
                && (self.view.include_tests || !e.test)
        }) {
            let Some(site) = e.line else { continue };
            let Some(caller) = at(card, view::short(&e.from.name), site) else {
                continue;
            };
            if caller.method.line != e.from.line || caller.method.name != e.from.name {
                continue;
            }
            for (input, param) in
                inferred::parameters(&target.card.language, signature, &e.arguments)
            {
                if param != parameter {
                    continue;
                }
                let (forwarded, derivations) =
                    simple_locals(&card.language, &lines, e.from.line, site, &input);
                let b = Binding {
                    input,
                    parameter: param,
                    forwarded,
                    source_line: None,
                    derivations,
                };
                let call = Fact {
                    name: view::short(&e.to.name).into(),
                    line: site,
                    target_line: e.to.line,
                    target_file: e.to.file.clone(),
                    ..Fact::default()
                };
                self.argument(
                    caller,
                    &call,
                    &b,
                    depth,
                    "argument",
                    Some(&target.method.name),
                );
            }
        }
    }
}

fn forwarded(binding: &Binding) -> Option<&str> {
    if binding.forwarded {
        Some(&binding.input)
    } else {
        binding
            .derivations
            .first()
            .filter(|d| d.forwarded)
            .map(|d| d.input.as_str())
    }
}

fn simple_locals(
    lang: &str,
    lines: &[&str],
    start: u32,
    site: u32,
    input: &str,
) -> (bool, Vec<Derivation>) {
    if inferred::locals(lang, lines, start, site, input).is_some_and(|v| v.is_empty()) {
        return (true, vec![]);
    }
    let first = lines
        .get(start as usize)
        .and_then(|line| line.split_once('='))
        .and_then(|(_, rhs)| rhs.split_whitespace().next())
        .map(|name| name.trim_end_matches(';'));
    if let Some(source) = first
        && let Some(mut steps) = inferred::locals(lang, lines, start, site, source)
        && let Some(index) = steps.iter().position(|d| d.output == input)
    {
        steps.truncate(index + 1);
        steps[0].forwarded = true;
        return (false, steps);
    }
    (false, vec![])
}

pub(super) fn trace(root: &Path, card: &Card, method: &Symbol, value: &str, view: &View) -> Report {
    let mut search = Search {
        root,
        view,
        cards: BTreeMap::new(),
        index: incoming_index(root),
        trail: vec![],
        report: Report::default(),
    };
    let scope = Scope { card, method };
    if value == "write"
        || value.starts_with("call:")
        || scope.facts().any(|f| f.kind == "write" && f.name == value)
    {
        search.sinks(scope, value);
    } else {
        search.local(scope, value);
        if value != "return" {
            search.callers(scope, value, 1);
        }
    }
    if search.index.is_none() {
        search.report.incomplete = true;
        search
            .report
            .notes
            .push("Индекс входящих связей ещё не готов.".into());
    }
    search.report
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simple_locals_restore_each_language_prefix() {
        for (lang, one, two) in [
            ("rust", "let draft = total;", "let gross = draft * 2;"),
            ("go", "draft := total", "gross := draft * 2"),
            ("python", "draft = total", "gross = draft * 2"),
        ] {
            let (_, path) = simple_locals(lang, &["entry", one, two, "send(gross)"], 1, 4, "gross");
            assert_eq!(path.len(), 2, "{lang}");
            assert_eq!(path[0].input, "total");
            assert!(path[0].forwarded);
            assert_eq!(path[1].operation, "*");
        }
    }

    fn save(root: &Path, doc: serde_json::Value, src: &str) -> Result<Card> {
        let mut card: Card = serde_json::from_value(doc)?;
        card.schema = SCHEMA;
        card.sha256 = digest(src.as_bytes());
        fs::write(root.join(&card.path), src)?;
        publish(
            &artifact(root, &card.path, "json"),
            &serde_json::to_vec(&card)?,
        )?;
        Ok(card)
    }

    #[test]
    fn value_route_constructor_input_never_becomes_a_direct_source() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let card = save(
            root,
            json!({
                "path":"make.cs","sha256":"","language":"csharp","analyzer":"Roslyn","lines":4,"edges":[],
                "symbols":[{"name":"Run","kind":"method","line":1,"end":2},{"name":"Make","kind":"method","line":3,"end":4}],
                "facts":[
                    {"owner":"Run","kind":"call","name":"Make","line":2,"target_file":"make.cs","target_line":3,"result":"item",
                     "bindings":[{"input":"amount","parameter":"raw","forwarded":true}]},
                    {"owner":"Make","kind":"return","name":"Box","detail":"Box","line":4,
                     "bindings":[{"input":"Box","parameter":"return","derivations":[
                        {"input":"raw","output":"Box","operation":"new","line":4,"forwarded":true}]}]}
                ]
            }),
            "make",
        )?;
        for (i, value) in [(0, "item"), (1, "return"), (1, "Box")] {
            let query = |include_inferred| {
                trace(
                    root,
                    &card,
                    &card.symbols[i],
                    value,
                    &View {
                        depth: 3,
                        include_inferred,
                        ..View::default()
                    },
                )
            };
            assert!(
                query(false)
                    .rows
                    .iter()
                    .all(|r| r.data["input"] != "amount")
            );
            let via = query(true);
            assert!(via.rows.iter().any(|r| r.data["input"] == "amount"));
            assert!(via.rows.iter().all(|r| r.provenance == "inferred"));
        }
        Ok(())
    }

    #[test]
    fn result_returns_only_to_its_own_call_site() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let card = save(
            root,
            json!({
            "path":"pay.ts","sha256":"","language":"typescript","analyzer":"TypeScript",
            "lines":18,"edges":[],"symbols":[
                {"name":"pay","kind":"function","line":1,"end":4},
                {"name":"price","kind":"function","line":5,"end":8},
                {"name":"audit","kind":"function","line":9,"end":13},
                {"name":"store","kind":"function","line":14,"end":15},
                {"name":"store","kind":"function","line":16,"end":17},
                {"name":"entry","kind":"function","line":18,"end":18}
            ],"facts":[
                {"kind":"call","owner":"pay","line":2,"name":"price","result":"total","target_file":"pay.ts","target_line":5,
                 "bindings":[{"input":"amount","parameter":"net","forwarded":true}]},
                {"kind":"call","owner":"pay","line":3,"name":"store","target_file":"pay.ts","target_line":14,
                 "bindings":[{"input":"total","parameter":"charge","source_line":2}]},
                {"kind":"return","owner":"price","line":7,"name":"cost","detail":"cost",
                 "bindings":[{"input":"cost","parameter":"return","derivations":[
                    {"input":"net","output":"cost","operation":"*","line":6,"forwarded":true}]}]},
                {"kind":"call","owner":"audit","line":10,"name":"price","result":"other","target_file":"pay.ts","target_line":5,
                 "bindings":[{"input":"wrong","parameter":"net"}]},
                {"kind":"call","owner":"audit","line":11,"name":"store","target_file":"pay.ts","target_line":16,
                 "bindings":[{"input":"other","parameter":"charge"}]},
                {"kind":"call","owner":"<anonymous>","line":12,"name":"store","target_file":"pay.ts","target_line":14,
                 "bindings":[{"input":"nested","parameter":"charge"}]},
                {"kind":"call","owner":"entry","line":18,"name":"pay","target_file":"pay.ts","target_line":1,
                 "bindings":[{"input":"start","parameter":"amount"}]}
            ]}),
            "pay",
        )?;
        let query = |index: usize, value: &str, depth| {
            let view = View {
                depth,
                ..View::default()
            };
            let report = trace(root, &card, &card.symbols[index], value, &view);
            serde_json::to_string(&report.rows).unwrap()
        };
        let single = query(3, "charge", 1);
        assert!(single.contains("total → store.charge"), "{single}");
        assert!(!single.contains("price"));
        let path = query(3, "charge", 3);
        for expected in ["amount", "price", "cost", "net", "start", "entry"] {
            assert!(path.contains(expected), "{expected}: {path}");
        }
        for unrelated in ["audit", "other", "wrong", "nested"] {
            assert!(!path.contains(unrelated), "{path}");
        }
        assert!(query(1, "cost", 1).contains("net"));
        let result = query(0, "total", 2);
        assert!(result.contains("net") && result.contains("amount") && !result.contains("wrong"));
        let both = query(1, "net", 1);
        assert!(both.contains("wrong") && both.contains("amount"));
        Ok(())
    }

    #[test]
    fn direct_return_resolves_only_bound_inputs_and_follows_local_producers() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let mut card = save(
            root,
            json!({
            "path":"cost.cs","sha256":"","language":"csharp","analyzer":"Roslyn",
            "lines":12,"edges":[],"symbols":[
                {"name":"Order::Start","kind":"method","line":1,"end":6},
                {"name":"Order::Echo","kind":"method","line":6,"end":9},
                {"name":"Order::Base","kind":"method","line":10,"end":12}
            ],"facts":[
                {"kind":"call","owner":"Start","line":2,"name":"Order.Base","result":"tax","target_file":"cost.cs","target_line":10},
                {"kind":"call","owner":"Start","line":3,"name":"Order.Echo","result":"total","target_file":"cost.cs","target_line":7,
                 "bindings":[{"input":"tax","parameter":"num","source_line":2},{"input":"fallback","parameter":"other"}]},
                {"kind":"return","owner":"Echo","line":8,"name":"num","detail":"num",
                 "bindings":[{"input":"num","parameter":"return","forwarded":true}]}
            ]}),
            "cost",
        )?;
        let view = View {
            depth: 2,
            ..View::default()
        };
        let returned = trace(root, &card, &card.symbols[1], "return", &view);
        assert_eq!(returned.rows.len(), 2);
        assert_eq!(returned.rows[1].data["input"], "tax");
        assert_eq!(returned.rows[1].data["callee"], "Order.Echo");
        assert_eq!(returned.rows[1].to.as_ref().unwrap().line, 7);
        let result = trace(root, &card, &card.symbols[0], "total", &view);
        assert_eq!(result.rows[0].data["input"], "tax");
        assert_eq!(result.rows[0].data["parameter"], "num");
        assert!(result.rows.iter().any(|r| r.data["callee"] == "Order.Base"));
        let producer = card.facts[1].bindings[0].clone();
        card.facts[1].bindings[0] = serde_json::from_value(json!({
            "input":"tax","parameter":"num","derivations":[
                {"input":"raw","output":"tax","operation":"*","line":2,"forwarded":true}
            ]
        }))?;
        let derived = trace(root, &card, &card.symbols[0], "total", &view);
        assert_eq!(derived.rows[0].data["caller_via"][0]["input"], "raw");
        card.facts[1].bindings[0] = producer;
        card.facts.push(card.facts[0].clone());
        let ambiguous = trace(root, &card, &card.symbols[0], "total", &view);
        assert!(ambiguous.incomplete && ambiguous.rows.len() == 1);
        card.facts[2].bindings.clear();
        let changed = trace(root, &card, &card.symbols[1], "return", &view);
        assert_eq!(changed.rows.len(), 1);
        Ok(())
    }

    #[test]
    fn write_and_call_sinks_keep_receiver_and_argument_positions_separate() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let card = save(
            root,
            json!({
            "path":"send.ts","sha256":"","language":"typescript","analyzer":"TypeScript",
            "lines":16,"edges":[],"symbols":[
                {"name":"start","kind":"function","line":1,"end":3},
                {"name":"submit","kind":"function","line":4,"end":12},
                {"name":"getKey","kind":"function","line":13,"end":14},
                {"name":"save","kind":"function","line":15,"end":16}
            ],"facts":[
                {"owner":"start","kind":"call","name":"submit","line":2,"target_file":"send.ts","target_line":4,
                 "bindings":[{"input":"initial","parameter":"raw"},{"input":"wrong","parameter":"write"},
                    {"input":"wrong","parameter":"return"},{"input":"wrong","parameter":"call:http.send"}]},
                {"owner":"submit","kind":"call","name":"getKey","line":5,"target_file":"send.ts","target_line":13,"result":"key"},
                {"owner":"submit","kind":"write","name":"state.tax","line":7,
                 "bindings":[{"input":"fee","parameter":"write","derivations":[
                    {"input":"raw","output":"fee","line":6,"operation":"*","forwarded":true}]}]},
                {"owner":"submit","kind":"write","name":"other.tax","line":8,
                 "bindings":[{"input":"key","parameter":"write","source_line":5}]},
                {"owner":"submit","kind":"unknown_call","name":"http.send","line":9,
                 "sinks":[{"input":"key","parameter":"#1","source_line":5},{"input":"raw","parameter":"#3","forwarded":true}]},
                {"owner":"submit","kind":"call","name":"save","line":10,"target_file":"send.ts","target_line":15,
                 "bindings":[{"input":"raw","parameter":"price","forwarded":true}]}
            ]}),
            "send",
        )?;
        let view = View {
            depth: 2,
            ..View::default()
        };
        let run = |value| trace(root, &card, &card.symbols[1], value, &view);
        let all = run("write");
        assert_eq!(all.rows.len(), 4);
        let tax = run("state.tax");
        assert_eq!(tax.rows.len(), 2);
        assert_eq!(tax.rows[0].kind, "write");
        assert_eq!(tax.rows[0].data["via"][0]["input"], "raw");
        assert_eq!(tax.rows[1].data["input"], "initial");
        let external = run("call:http.send");
        assert_eq!(external.rows.len(), 4);
        assert_eq!(external.rows[0].kind, "sink");
        assert!(external.rows[0].to.is_none());
        assert_eq!(external.rows[0].data["parameter"], "#1");
        assert_eq!(external.rows[1].data["callee"], "getKey");
        assert_eq!(external.rows[2].data["parameter"], "#3");
        assert_eq!(external.rows[3].data["input"], "initial");
        let known = run("call:save");
        assert_eq!(known.rows[0].to.as_ref().unwrap().line, 15);
        assert_eq!(known.rows[0].data["parameter"], "price");
        assert!(run("call:send").rows.is_empty());
        assert!(run("return").rows.is_empty());
        Ok(())
    }

    #[test]
    fn semantic_only_callers_are_bounded_and_do_not_cross_reassignment() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let card = save(
            root,
            json!({"path":"api.cs","sha256":"","language":"csharp","analyzer":"Roslyn",
            "lines":3,"edges":[],"symbols":[{"name":"Api::Save","kind":"method","line":2,"end":2}]}),
            "api",
        )?;
        publish(
            &root.join(OUT).join(".incoming-v1"),
            br#"{"api.cs":["flow.cs"]}"#,
        )?;
        let call = json!({"owner":"Post","kind":"call","name":"Api.Save","line":2,
            "target_file":"api.cs","target_line":2,"bindings":[{"input":"amount","parameter":"net"}]});
        let mut caller = save(
            root,
            json!({"path":"flow.cs","sha256":"","language":"csharp","analyzer":"Roslyn",
            "lines":140,"edges":[],"symbols":[{"name":"Post","kind":"method","line":1,"end":135},
                {"name":"Enter","kind":"method","line":136,"end":140}],
            "facts":[call, {"owner":"Enter","kind":"call","name":"Post","line":138,
            "target_file":"flow.cs","target_line":1,"bindings":[{"input":"before","parameter":"amount"}]}]}),
            "flow",
        )?;
        let view = View {
            depth: 2,
            ..View::default()
        };
        let result = trace(root, &card, &card.symbols[0], "net", &view);
        assert_eq!(result.rows.len(), 1);
        assert_eq!(result.rows[0].data["input"], "amount");
        assert_eq!(result.rows[0].data["caller_line"], 1);
        assert_eq!(result.rows[0].data["callee_symbol"], "Api::Save");
        for line in 3..135 {
            caller.facts.push(Fact {
                line,
                ..caller.facts[0].clone()
            });
        }
        publish(
            &artifact(root, "flow.cs", "json"),
            &serde_json::to_vec(&caller)?,
        )?;
        let capped = trace(root, &card, &card.symbols[0], "net", &view);
        assert_eq!(capped.rows.len(), 128);
        assert!(capped.incomplete);
        Ok(())
    }

    #[test]
    fn same_named_nested_method_does_not_contribute_returns_to_outer_scope() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let card = save(
            root,
            json!({
            "path":"main.ts","sha256":"","language":"typescript","analyzer":"TypeScript",
            "lines":6,"edges":[],"symbols":[
                {"name":"pick","kind":"function","line":1,"end":6},
                {"name":"pick::pick","kind":"function","line":2,"end":4}
            ],"facts":[
                {"kind":"return","owner":"pick","line":3,"name":"inner","detail":"inner"},
                {"kind":"return","owner":"pick","line":5,"name":"outer","detail":"outer"}
            ]}),
            "function pick(){\nfunction pick(){\nreturn inner;\n}\nreturn outer;\n}",
        )?;
        let view = View {
            depth: 2,
            ..View::default()
        };
        let result = trace(root, &card, &card.symbols[0], "return", &view);
        assert_eq!(result.rows.len(), 1);
        assert_eq!(result.rows[0].data["input"], "outer");
        let nested = trace(root, &card, &card.symbols[1], "return", &view);
        assert_eq!(nested.rows.len(), 1);
        assert_eq!(nested.rows[0].data["input"], "inner");
        Ok(())
    }

    #[test]
    fn inferred_sources_require_opt_in_and_current_call_site() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let edge = json!({"from":{"file":"test_pay.py","name":"pay","line":1},
            "to":{"file":"db.py","name":"store","line":1},"kind":"calls","line":3,
            "arguments":"fee","result":"","test":true,"provenance":"indexed"});
        let db = save(
            root,
            json!({"path":"db.py","sha256":"","language":"python","analyzer":"Tree-sitter",
            "lines":2,"symbols":[{"name":"store","kind":"function","line":1,"end":2,"signature":"(tax)"}],
            "edges":[edge]}),
            "def store(tax):\n    pass",
        )?;
        save(
            root,
            json!({"path":"test_pay.py","sha256":"","language":"python","analyzer":"Tree-sitter",
            "lines":3,"symbols":[{"name":"pay","kind":"function","line":1,"end":3,"signature":"(amount)"}],
            "edges":[edge]}),
            "def pay(amount):\n    fee = amount * 2\n    store(fee)",
        )?;
        let query = |include_tests, include_inferred| {
            let view = View {
                depth: 2,
                include_tests,
                include_inferred,
                ..View::default()
            };
            trace(root, &db, &db.symbols[0], "tax", &view)
        };
        assert!(query(false, true).rows.is_empty());
        assert!(query(true, false).rows.is_empty());
        let found = serde_json::to_string(&query(true, true).rows)?;
        assert!(
            found.contains("inferred")
                && found.contains("fee → store.tax")
                && found.contains("amount"),
            "{found}"
        );
        fs::write(root.join("test_pay.py"), "pass")?;
        let stale = query(true, true);
        assert!(stale.rows.is_empty() && stale.incomplete);
        Ok(())
    }
}
