use super::*;
use crate::report::{Report, Row};
use crate::semantic::{Binding, Derivation};
use serde_json::json;
use std::fmt::Write as _;
use std::sync::Arc;

impl std::fmt::Display for Derivation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "L{} · {} → {} · операция {}",
            self.line, self.input, self.output, self.operation
        )
    }
}

#[derive(Clone, Copy)]
struct Cursor<'a> {
    value: &'a str,
    level: u8,
    source_line: Option<u32>,
    inferred: bool,
}

impl<'a> Cursor<'a> {
    fn start(value: &'a str) -> Self {
        Self {
            value,
            level: 1,
            source_line: None,
            inferred: false,
        }
    }

    fn provenance(self, card: &Card) -> &str {
        if self.inferred {
            "inferred"
        } else {
            &card.analyzer
        }
    }
}

impl Binding {
    // At a method boundary only an unchanged parameter can continue the path.
    // Inside the requested method the user can also start at an intermediate name.
    fn route(&self, cursor: Cursor) -> Option<&[Derivation]> {
        let Cursor {
            value,
            level,
            source_line,
            ..
        } = cursor;
        if source_line.is_some() {
            return (self.input == value && self.source_line == source_line).then_some(&[]);
        }
        if self.input == value && (level == 1 || self.forwarded) {
            return Some(&[]);
        }
        let start = self.derivations.iter().position(|d| d.input == value)?;
        (level == 1 || (start == 0 && self.derivations[0].forwarded))
            .then_some(&self.derivations[start..])
    }
}

impl Fact {
    // Passing a value to a constructor does not prove that the object retains it.
    pub(super) fn constructed_result(&self) -> bool {
        self.kind == "return"
            && self
                .bindings
                .iter()
                .flat_map(|b| &b.derivations)
                .any(|d| d.operation == "new")
    }
}

fn slots(method: &Symbol) -> Option<Vec<&str>> {
    let names = method
        .signature
        .as_deref()?
        .strip_prefix('(')?
        .strip_suffix(')')?;
    let names: Vec<_> = names.split(',').map(str::trim).collect();
    names.iter().all(|n| identifier(n)).then_some(names)
}

// Named arguments bind to contract slots. An implementation may rename them.
pub(super) fn mapped<'a>(source: &Symbol, dest: &'a Symbol, parameter: &str) -> Option<&'a str> {
    let from = slots(source)?;
    let to = slots(dest)?;
    let slot = from.iter().position(|&name| name == parameter)?;
    (from.len() == to.len()).then(|| to[slot])
}

impl Card {
    pub(super) fn interface(&self, method: &Symbol) -> Option<&Symbol> {
        let (owner, _) = method.name.rsplit_once("::")?;
        self.symbols
            .iter()
            .find(|s| s.kind == "interface" && s.name == owner)
    }
}

// Both ends of implements are on the interface card. Check uniqueness before
// opening the destination so a missing card cannot disambiguate a call.
pub(super) fn implementation(
    root: &Path,
    contract: &Card,
    interface: &Symbol,
    method: &Symbol,
    view: &View,
) -> Option<(Arc<Card>, usize)> {
    if !view.include_inferred
        || contract
            .symbols
            .iter()
            .filter(|s| s.name == method.name)
            .count()
            != 1
    {
        return None;
    }
    let mut links = contract.edges.iter().filter(|e| {
        e.kind == "implements"
            && e.provenance != "heuristic"
            && (view.include_tests || !e.test)
            && e.to.file == contract.path
            && e.to.name == interface.name
            && e.to.line == interface.line
    });
    let link = links.next()?;
    if links.next().is_some() {
        return None;
    }
    let concrete = view::current(root, &link.from.file)?;
    let qualified = format!("{}::{}", link.from.name, view::short(&method.name));
    let mut candidates = concrete
        .symbols
        .iter()
        .enumerate()
        .filter(|(_, s)| s.kind == "method" && s.name == qualified);
    let (id, dest) = candidates.next()?;
    if candidates.next().is_some() {
        return None;
    }
    // A class may use a default interface body and have an unrelated overload.
    if contract.analyzer == "Roslyn"
        && !contract.edges.iter().any(|e| {
            e.kind == "implements"
                && e.provenance == "Roslyn"
                && e.to.file == contract.path
                && e.to.name == method.name
                && e.to.line == method.line
                && e.from.file == concrete.path
                && e.from.name == dest.name
                && e.from.line == dest.line
        })
    {
        return None;
    }
    Some((concrete, id))
}

// Each hop is backed by a fresh declaration, not just a matching method name.
fn target(root: &Path, path: &str, name: &str, line: u32) -> Option<(Arc<Card>, usize)> {
    let next = view::current(root, path)?;
    let mut ids = next
        .symbols
        .iter()
        .enumerate()
        .filter(|(_, s)| view::short(&s.name) == name && s.line <= line && line <= s.end);
    let id = ids.next()?.0;
    ids.next().is_none().then_some((next, id))
}

struct Trace<'a> {
    root: &'a Path,
    view: &'a View,
    out: String,
    remaining: usize,
    report: Option<Report>,
    trail: Vec<String>,
}

impl Trace<'_> {
    fn reserve(&mut self) -> bool {
        if self.remaining == 0 || self.out.len() >= self.view.budget {
            if let Some(report) = &mut self.report {
                report.incomplete = true;
            }
            return false;
        }
        self.remaining -= 1;
        true
    }

    fn step<'a>(&mut self, card: &'a Card, owner: &Symbol, cursor: Cursor) -> Option<&'a Fact> {
        let Cursor { value, level, .. } = cursor;
        let provenance = cursor.provenance(card);
        if level > self.view.depth || self.out.len() >= self.view.budget {
            return None;
        }
        let scope = reverse::Scope {
            card,
            method: owner,
        };
        let local = |f: &&Fact| {
            ((f.kind == "call" && !f.target_file.is_empty()) || f.kind == "return")
                && scope.owns(&f.owner, f.line)
                && (self.view.include_tests || !is_test(&f.target_file))
        };
        let mut returned = None;
        let mut returns = 0;
        for fact in card.facts.iter().filter(local) {
            if fact.kind == "return" {
                returns += 1;
            }
            if fact.constructed_result() && !self.view.include_inferred {
                continue;
            }
            let inputs = || {
                fact.bindings
                    .iter()
                    .filter_map(|b| b.route(cursor).map(|path| (b, path)))
            };
            let result = level == 1 && fact.result == value;
            if !result && inputs().next().is_none() {
                continue;
            }
            if !self.reserve() {
                return None;
            }
            if fact.kind == "return" {
                returned = Some(fact);
                let provenance = if fact.constructed_result() {
                    "inferred"
                } else {
                    provenance
                };
                for (b, path) in inputs() {
                    if let Some(report) = &mut self.report {
                        report.rows.push(Row::new("return",&card.path,fact.line,
                            format!("{} · {} → return",owner.name,b.input),provenance,level)
                            .data(json!({"caller":owner.name,"caller_line":owner.line,"input":b.input,"parameter":"return","via":path,"trail":self.trail})));
                    }
                    self.local_steps(card, path);
                    let _ = writeln!(
                        self.out,
                        "- {level} · {} → return · {}:{} · {}",
                        b.input, card.path, fact.line, provenance
                    );
                }
                continue;
            }
            let name = fact.name.rsplit('.').next().unwrap();
            let Some((next, id)) = target(self.root, &fact.target_file, name, fact.target_line)
            else {
                if let Some(report) = &mut self.report {
                    report.incomplete = true;
                }
                let _ = writeln!(
                    self.out,
                    "· {}:{} · цель не подтверждена",
                    card.path, fact.line
                );
                continue;
            };
            let loc = format!(
                "{}:{} → {}:{} · {}",
                card.path, fact.line, next.path, fact.target_line, provenance
            );
            if result {
                if let Some(report) = &mut self.report {
                    report.rows.push(
                        Row::new(
                            "result",
                            &card.path,
                            fact.line,
                            format!("{} → {value}", fact.name),
                            &card.analyzer,
                            level,
                        )
                        .to(&next.path, fact.target_line)
                        .data(json!({"caller":owner.name,"caller_line":owner.line,"callee_symbol":next.symbols[id].name,"callee":fact.name,"result":value})),
                    );
                }
                let _ = writeln!(self.out, "- результат · {} → {value} · {loc}", fact.name);
            }
            for (i, (b, path)) in inputs().enumerate() {
                if (result || i > 0) && !self.reserve() {
                    return None;
                }
                self.local_steps(card, path);
                let source = b.source_line.filter(|line| {
                    let mut origins = card
                        .facts
                        .iter()
                        .filter(local)
                        .filter(|f| f.kind == "call" && f.line == *line && f.result == b.input);
                    origins.next().is_some_and(|f| {
                        origins.next().is_none()
                            && target(
                                self.root,
                                &f.target_file,
                                f.name.rsplit('.').next().unwrap(),
                                f.target_line,
                            )
                            .is_some()
                    })
                });
                let from = source.map_or(String::new(), |n| format!(" (результат L{n})"));
                let _ = writeln!(
                    self.out,
                    "- {level} · {} → {}.{}{from} · {loc}",
                    b.input, fact.name, b.parameter
                );
                if let Some(report) = &mut self.report {
                    report.rows.push(Row::new("argument",&card.path,fact.line,
                        format!("{} · {} → {}.{}",owner.name,b.input,fact.name,b.parameter),provenance,level)
                        .to(&next.path,fact.target_line).data(json!({"caller":owner.name,"callee":fact.name,"input":b.input,
                        "caller_line":owner.line,"callee_symbol":next.symbols[id].name,
                        "parameter":b.parameter,"via":path,"source_line":source,"trail":self.trail})));
                    self.trail
                        .push(format!("{}:{}:{}", card.path, fact.line, b.parameter));
                }
                self.follow(
                    card,
                    owner,
                    fact,
                    (&next, &next.symbols[id]),
                    Cursor {
                        value: &b.parameter,
                        level: level + 1,
                        source_line: None,
                        inferred: cursor.inferred,
                    },
                );
                self.trail.pop();
            }
        }
        if self.view.include_inferred && card.analyzer == "Tree-sitter" {
            self.positions(card, owner, value, level);
        }
        returned.filter(|_| returns == 1)
    }

    fn follow(
        &mut self,
        card: &Card,
        owner: &Symbol,
        call: &Fact,
        (target, method): (&Card, &Symbol),
        cursor: Cursor,
    ) {
        if cursor.level > self.view.depth || self.out.len() >= self.view.budget {
            return;
        }
        let saved = self.trail.len();
        let dest;
        let (body, callee, cursor) = if let Some(interface) = target.interface(method) {
            let Some((card_ref, id)) =
                implementation(self.root, target, interface, method, self.view)
            else {
                return;
            };
            dest = card_ref;
            let concrete = &dest.symbols[id];
            let Some(parameter) = mapped(method, concrete, cursor.value) else {
                return;
            };
            if !self.reserve() {
                return;
            }
            let label = format!(
                "{}.{} → {}.{parameter}",
                method.name, cursor.value, concrete.name
            );
            let _ = writeln!(
                self.out,
                "- {} · {label} · {}:{} → {}:{} · inferred",
                cursor.level, target.path, method.line, dest.path, concrete.line
            );
            if let Some(report) = &mut self.report {
                report.rows.push(Row::new("dispatch", &card.path, call.line, label, "inferred", cursor.level)
                    .to(&dest.path, concrete.line)
                    .data(json!({"caller":owner.name,"caller_line":owner.line,"via":method.name,"interface_file":target.path,"interface_line":method.line,
                        "callee_symbol":concrete.name,"input":cursor.value,"parameter":parameter,"trail":self.trail})));
                self.trail
                    .push(format!("{}:{}:{parameter}", dest.path, concrete.line));
            }
            (
                &*dest,
                concrete,
                Cursor {
                    inferred: true,
                    value: parameter,
                    ..cursor
                },
            )
        } else {
            (target, method, cursor)
        };
        if let Some(ret) = self.step(body, callee, cursor)
            && !call.result.is_empty()
            && call.result != "return"
            && card
                .facts
                .iter()
                .filter(|f| f.owner == call.owner && f.line == call.line && f.result == call.result)
                .count()
                == 1
            && self.reserve()
        {
            let line = ret.line;
            let cursor = Cursor {
                inferred: cursor.inferred || ret.constructed_result(),
                ..cursor
            };
            let provenance = cursor.provenance(card);
            let _ = writeln!(
                self.out,
                "- результат · {} → {} · {}:{} → {}:{} · {provenance}",
                callee.name, call.result, body.path, line, card.path, call.line
            );
            if let Some(report) = &mut self.report {
                self.trail.push(format!("{}:{line}:return", body.path));
                report.rows.push(Row::new("result",&card.path,call.line,format!("{} → {}", callee.name, call.result),provenance,cursor.level)
                    .to(&body.path,callee.line)
                    .data(json!({"caller":owner.name,"caller_line":owner.line,"callee_symbol":callee.name,"callee":call.name,
                        "result":call.result,"return_line":line,"trail":self.trail})));
            }
            self.step(
                card,
                owner,
                Cursor {
                    value: &call.result,
                    source_line: Some(call.line),
                    level: cursor.level + 1,
                    ..cursor
                },
            );
        }
        self.trail.truncate(saved);
    }

    fn local_steps(&mut self, card: &Card, steps: &[Derivation]) {
        for step in steps {
            let _ = writeln!(self.out, "  · {} · {step}", card.path);
        }
    }

    fn positions(&mut self, card: &Card, owner: &Symbol, value: &str, level: u8) {
        let Ok(src) = fs::read_to_string(self.root.join(&card.path)) else {
            return;
        };
        if digest(src.as_bytes()) != card.sha256 {
            return;
        }
        let lines: Vec<_> = src.lines().collect();
        for edge in card.edges.iter().filter(|e| {
            e.from.file == card.path
                && e.from.line == owner.line
                && e.from.name == owner.name
                && e.kind == "calls"
                && e.provenance != "heuristic"
                && (self.view.include_tests || !e.test)
        }) {
            let locals = inferred::locals(
                &card.language,
                &lines,
                owner.line,
                edge.line.unwrap_or_default(),
                value,
            );
            if level > 1 && locals.is_none() {
                continue;
            }
            let locals = locals.unwrap_or_default();
            let follows = |arg: &str| arg == value || locals.iter().any(|d| d.output == arg);
            if !(edge.arguments.split(',').any(|a| follows(a.trim()))
                || level == 1 && edge.result == value)
            {
                continue;
            }
            let name = view::short(&edge.to.name);
            let Some((next, id)) = target(self.root, &edge.to.file, name, edge.to.line) else {
                if let Some(report) = &mut self.report {
                    report.incomplete = true;
                }
                continue;
            };
            let loc = format!(
                "{}:{} → {}:{} · inferred",
                card.path,
                edge.line.unwrap_or(owner.line),
                next.path,
                edge.to.line
            );
            if level == 1 && edge.result == value {
                if !self.reserve() {
                    return;
                }
                if let Some(report) = &mut self.report {
                    report.rows.push(
                        Row::new(
                            "result",
                            &card.path,
                            edge.line.unwrap_or(owner.line),
                            format!("{name} → {value}"),
                            "inferred",
                            level,
                        )
                        .to(&next.path, edge.to.line)
                        .data(json!({"caller":owner.name,"caller_line":owner.line,"callee_symbol":next.symbols[id].name,"callee":name,"result":value})),
                    );
                }
                let _ = writeln!(self.out, "- результат · {name} → {value} · {loc}");
            }
            let s = &next.symbols[id];
            if let Some(signature) = &s.signature {
                for (arg, param) in inferred::parameters(&next.language, signature, &edge.arguments)
                {
                    if !follows(&arg) {
                        continue;
                    }
                    if !self.reserve() {
                        return;
                    }
                    if arg != value {
                        for step in &locals {
                            let _ = writeln!(self.out, "  · {} · {step} · inferred", card.path);
                            if step.output == arg {
                                break;
                            }
                        }
                    }
                    let _ = writeln!(self.out, "- {level} · {arg} → {name}.{param} · {loc}");
                    if let Some(report) = &mut self.report {
                        let line = edge.line.unwrap_or(owner.line);
                        let len = locals
                            .iter()
                            .position(|v| v.output == arg)
                            .map_or(0, |i| i + 1);
                        report.rows.push(
                            Row::new(
                                "argument",
                                &card.path,
                                line,
                                format!("{} · {arg} → {name}.{param}", owner.name),
                                "inferred",
                                level,
                            )
                            .to(&next.path, edge.to.line)
                            .data(
                                json!({"caller":owner.name,"callee":name,
                            "caller_line":owner.line,"callee_symbol":next.symbols[id].name,
                            "input":arg,"parameter":param,"via":&locals[..len],"trail":self.trail}),
                            ),
                        );
                        self.trail.push(format!("{}:{line}:{param}", card.path));
                    }
                    self.step(
                        &next,
                        s,
                        Cursor {
                            value: &param,
                            level: level + 1,
                            source_line: None,
                            inferred: true,
                        },
                    );
                    self.trail.pop();
                }
            }
        }
    }
}

pub(super) fn evidence(
    root: &Path,
    view: &View,
    card: &Card,
    method: &Symbol,
    value: &str,
) -> Report {
    let options = View {
        budget: usize::MAX,
        ..view.clone()
    };
    let mut trace = Trace {
        root,
        view: &options,
        out: String::new(),
        remaining: 128,
        report: Some(Report::default()),
        trail: vec![],
    };
    trace.step(card, method, Cursor::start(value));
    trace.report.unwrap()
}

pub(super) fn render(
    root: &Path,
    view: &View,
    card: &Card,
    method: &Symbol,
    value: &str,
) -> String {
    let mut trace = Trace {
        root,
        view,
        out: String::new(),
        remaining: 32,
        report: None,
        trail: vec![],
    };
    trace.step(card, method, Cursor::start(value));
    if trace.out.is_empty() {
        trace.out.push_str(
            "Передач не найдено. Для простых сигнатур Tree-sitter доступен include_inferred.",
        );
    }
    format!("Значение `{value}` · глубина {}\n{}", view.depth, trace.out)
}
