use super::*;

// Roslyn and TypeScript can use the declaring type instead of the receiver
// written in the map. Only associate a spelling with a unique semantic call
// on that line. Never include the source line or its arguments in the proof.
pub(super) fn call_site(line: &str, name: &str) -> Option<String> {
    let method = name.rsplit(['.', ':']).next()?;
    let (prefix, rest) = line.split_once(method)?;
    if method.is_empty()
        || rest.contains(method)
        || !after_generics(rest)?.trim_start().starts_with('(')
        || !prefix.ends_with('.')
        || prefix.contains(['"', '\'', '`', '#', '/'])
    {
        return None;
    }
    let receiver = prefix
        .rsplit(|c: char| !(c.is_alphanumeric() || "_.?".contains(c)))
        .next()?;
    if prefix
        .strip_suffix(receiver)?
        .trim_end()
        .ends_with(['.', ':', '>', '$', '@'])
    {
        return None;
    }
    let receiver = receiver.replace("?.", ".");
    let site = format!("{receiver}{method}");
    site.split('.').all(identifier).then_some(site)
}

pub(super) fn identifier(name: &str) -> bool {
    name.starts_with(|c: char| c == '_' || c.is_alphabetic())
        && name.chars().all(|c| c == '_' || c.is_alphanumeric())
}

// Skip one attached type argument list, including nested generic types.
fn after_generics(rest: &str) -> Option<&str> {
    let Some(types) = rest.strip_prefix('<') else {
        return Some(rest);
    };
    let mut depth = 1;
    for (i, c) in types.char_indices() {
        match c {
            '<' => depth += 1,
            '>' => {
                depth -= 1;
                if depth == 0 {
                    return (!types[..i].trim().is_empty()).then_some(&types[i + 1..]);
                }
            }
            c if c.is_alphanumeric() || "_.,?[] ".contains(c) => {}
            _ => return None,
        }
    }
    None
}

// Compare only explicit type arguments at a unique call site. Do not infer
// types from value arguments or retain the source line.
pub(super) fn type_args(line: &str, name: &str) -> Option<String> {
    if !line.contains('<') {
        return None;
    }
    let method = name.rsplit(['.', ':']).next()?;
    let (prefix, rest) = line.split_once(method)?;
    if method.is_empty()
        || rest.contains(method)
        || !rest.starts_with('<')
        || prefix.ends_with(|c: char| c.is_alphanumeric() || c == '_')
    {
        return None;
    }
    let suffix = after_generics(rest)?;
    suffix
        .trim_start()
        .starts_with('(')
        .then(|| rest[..rest.len() - suffix.len()].replace(' ', ""))
}

impl Event {
    pub(super) fn accepts_types(&self, stage: &str) -> bool {
        let Some((head, _)) = stage.split_once('(') else {
            return true;
        };
        let Some(start) = head.find('<') else {
            return true;
        };
        self.type_args
            .as_ref()
            .is_some_and(|args| *args == head[start..].trim().replace(' ', ""))
    }
}

// A call must occupy the entire stage. Ignore nested arguments and reject
// alternatives like "A() | B()" where either call could be absent.
pub(super) fn operation(stage: &str) -> Option<&str> {
    if stage.starts_with("new ") {
        return None;
    }
    let Some((name, arguments)) = stage.split_once('(') else {
        return Some(stage);
    };
    top_level(arguments.strip_suffix(')')?, |_, _| {})?;
    let name = name.trim();
    let end = name.find('<').unwrap_or(name.len());
    after_generics(&name[end..])?
        .is_empty()
        .then_some(&name[..end])
}

// Record initializers describe a type, not a call to a same-named method.
fn local_operation(stage: &str) -> Option<&str> {
    let stage = stage.strip_prefix("new ").unwrap_or(stage).trim_start();
    if let Some((name, fields)) = stage.strip_suffix('}').and_then(|s| s.split_once('{')) {
        top_level(fields, |_, _| {})?;
        return Some(name.trim_end());
    }
    operation(stage)
}

fn names(name: &str, call: bool, event: &Event) -> bool {
    if call && !matches!(event.kind.as_str(), "call" | "unknown_call" | "event") {
        return false;
    }
    if let Some(result) = name.strip_prefix("return ") {
        return event.kind == "return" && event.detail.as_deref() == Some(result.trim());
    }
    if matches!(event.kind.as_str(), "error" | "return") {
        return false;
    }
    if coverage::qualified(&event.name, name) {
        return true;
    }
    // A delegate parameter can be the lower-camel spelling of a named operation.
    event.kind == "unknown_call"
        && !event.name.contains(['.', ':'])
        && name.split_at_checked(1).is_some_and(|(first, rest)| {
            event.name.strip_prefix(&first.to_ascii_lowercase()) == Some(rest)
        })
}

fn top_level(contract: &str, mut visit: impl FnMut(usize, char)) -> Option<()> {
    let mut delimiters = Vec::new();
    let mut quote = None;
    let mut escaped = false;
    for (i, c) in contract.char_indices() {
        if let Some(q) = quote {
            if !escaped && c == q {
                quote = None;
            }
            escaped = !escaped && c == '\\';
            continue;
        }
        match c {
            '"' | '\'' | '`' => quote = Some(c),
            '(' => {
                if delimiters.is_empty() {
                    visit(i, c);
                }
                delimiters.push(')');
            }
            '[' => delimiters.push(']'),
            '{' => delimiters.push('}'),
            ')' | ']' | '}' if delimiters.pop() != Some(c) => return None,
            _ if delimiters.is_empty() => visit(i, c),
            _ => {}
        }
    }
    (quote.is_none() && delimiters.is_empty()).then_some(())
}

// Verify the outer call, including calls on the result of another call.
// Matching a name somewhere inside the arguments would accept a stale span.
pub(super) fn invocation(text: &str, name: &str) -> bool {
    let mut last = None;
    if !text.ends_with(')')
        || top_level(text, |i, c| {
            if c == '(' {
                last = Some(i)
            }
        })
        .is_none()
    {
        return false;
    }
    let Some(open) = last else { return false };
    let head = text[..open].trim_end().trim_end_matches("?.");
    let bare = head.rsplit(')').next().unwrap_or(head);
    let method = bare
        .split('<')
        .next()
        .unwrap_or_default()
        .trim_end()
        .rsplit(['.', ':'])
        .next();
    method == name.rsplit(['.', ':']).next()
}

fn split_top_level(
    contract: &str,
    separator: impl Fn(&str, char) -> Option<usize>,
) -> Option<Vec<&str>> {
    let mut result = Vec::new();
    let mut start = 0;
    let mut resume = 0;
    top_level(contract, |i, c| {
        if i < resume {
            return;
        }
        let rest = &contract[i..];
        if c == '<'
            && let Some(suffix) = after_generics(rest)
        {
            resume = contract.len() - suffix.len();
        } else if let Some(width) = separator(rest, c) {
            result.push(contract[start..i].trim());
            start = i + width;
            resume = start;
        }
    })?;
    result.push(contract[start..].trim());
    (!result.contains(&"")).then_some(result)
}

pub(super) fn stages(contract: &str, clauses: bool) -> Option<Vec<&str>> {
    split_top_level(contract, |_, c| {
        (c == '→' || clauses && c == '·').then_some(c.len_utf8())
    })
}

// Only the right hand side of a call arrow can be a result annotation.
// In particular, keep bare events and methods such as string() intact.
pub(super) fn operation_stages<'a>(
    step: &Step,
    contract: &'a str,
    clauses: bool,
) -> Option<Vec<&'a str>> {
    let mut parts = stages(contract, clauses)?;
    let cs = step.file.ends_with(".cs") || step.file.ends_with(".razor");
    let ts = step.file.ends_with(".ts") || step.file.ends_with(".tsx");
    if cs || ts {
        parts.retain(|part| {
            let result = matches!(*part, "string" | "void")
                || cs
                    && matches!(
                        *part,
                        "bool"
                            | "byte"
                            | "sbyte"
                            | "char"
                            | "short"
                            | "ushort"
                            | "uint"
                            | "ulong"
                            | "float"
                            | "nint"
                            | "nuint"
                            | "dynamic"
                            | "int"
                            | "long"
                            | "double"
                            | "decimal"
                            | "object"
                            | "Task"
                            | "ValueTask"
                    )
                || ts
                    && matches!(
                        *part,
                        "boolean"
                            | "number"
                            | "bigint"
                            | "symbol"
                            | "any"
                            | "undefined"
                            | "null"
                            | "object"
                            | "unknown"
                            | "never"
                    );
            if !result {
                return true;
            }
            let prefix = &contract[..part.as_ptr() as usize - contract.as_ptr() as usize];
            !prefix
                .trim_end()
                .strip_suffix('→')
                .is_some_and(|s| s.trim_end().ends_with(')'))
        });
    }
    Some(parts)
}

// Expand only explicit calls in a list. A bare word can be a result type or
// a value. Keep the original stages for every check that depends on order.
pub(super) fn independent<'a>(stages: &[&'a str]) -> Vec<(&'a str, bool)> {
    let mut result = Vec::new();
    for &stage in stages {
        let Some(mut parts) = split_top_level(stage, |rest, c| match c {
            ',' | '|' => Some(1),
            ' ' => [" or ", " или ", " / ", " + "]
                .into_iter()
                .find(|s| rest.starts_with(*s))
                .map(str::len),
            _ => None,
        }) else {
            continue;
        };
        let listed = parts.len() > 1;
        if listed {
            parts.retain(|s| {
                s.ends_with(')') && local_operation(s).is_some_and(|n| n.split('.').all(identifier))
            });
        }
        result.extend(parts.into_iter().map(|part| (part, listed)));
    }
    result
}

pub(super) fn find(step: &Step, evidence: &Evidence) -> Option<Check> {
    let contract = step.edge.contract.replace("->", "→").replace("::", ".");
    // Keep an existing observation stable on upgrade. Receiver spellings and
    // independent clauses only supply evidence where the prior match failed.
    let arrows = stages(&contract, false)?;
    let normalized = contract.replace("?.", ".");
    let stages = stages(&normalized, true)?;
    if stages.len() < 2 {
        return declaration(step, evidence, &stages);
    }
    if let Some(check) = sequence(step, evidence, &arrows, Mode::Legacy) {
        return Some(check);
    }
    let mode = if arrows.len() == stages.len() {
        Mode::Sequence
    } else {
        Mode::Clauses
    };
    sequence(step, evidence, &stages, mode).or_else(|| declaration(step, evidence, &stages))
}

fn declaration(step: &Step, evidence: &Evidence, stages: &[&str]) -> Option<Check> {
    if crate::flows::is_test(&step.file) {
        return None;
    }
    let mut matches = evidence.declarations.iter().filter(|(name, line)| {
        if !(step.first..=step.last).contains(line) {
            return false;
        }
        stages
            .iter()
            .filter(|s| s.ends_with(')'))
            .filter_map(|s| operation(s))
            .any(|op| {
                if !op.split('.').all(identifier) {
                    return false;
                }
                coverage::qualified(name, op)
                    && (op.contains('.')
                        || [&step.origin, &step.target]
                            .iter()
                            .any(|p| coverage::role(p, &step.file, name)))
            })
    });
    let (name, line) = matches.next()?;
    matches.next().is_none().then(|| Check {
        status: "review",
        evidence: "declaration_detail",
        line: Some(*line),
        proof: Some(format!("indexed declaration · {name}")),
        transfers: String::new(),
    })
}

#[derive(PartialEq, Clone, Copy)]
enum Mode {
    Legacy,
    Sequence,
    Clauses,
    Participant { listed: bool },
    Detail { listed: bool },
}

enum Candidate<'a> {
    Found(&'a Event),
    Missing,
    Ambiguous,
}

fn candidate<'a>(
    step: &Step,
    evidence: &'a Evidence,
    index: usize,
    stage: &str,
    mode: Mode,
) -> Candidate<'a> {
    let Some(name) = local_operation(stage) else {
        return Candidate::Missing;
    };
    let call = stage.ends_with(')');
    let detail = matches!(mode, Mode::Detail { .. });
    if let Mode::Detail { listed } = mode
        && matches!(
            step.check.evidence,
            "participant_call" | "instantiation" | "event_route"
        )
    {
        let local = candidate(step, evidence, index, stage, Mode::Participant { listed });
        if !matches!(local, Candidate::Missing) {
            return local;
        }
    }
    let mut matches = evidence.events.iter().filter(|e| {
        if !(step.first..=step.last).contains(&e.line) || !e.accepts_types(stage) {
            return false;
        }
        if e.kind == "instantiates" {
            return (detail || matches!(mode, Mode::Participant { .. }))
                && name.split('.').all(identifier)
                && coverage::same_scope(&e.name.replace("::", "."), name)
                && step.participant_call(e);
        }
        if stage.starts_with("new ") || stage.ends_with('}') {
            return false;
        }
        if let Mode::Participant { listed } = mode {
            if !e.named_in(&[stage]) {
                return false;
            }
            if call
                && e.kind == "call"
                && e.resolved()
                && !crate::flows::is_test(&step.file)
                && evidence.implementations.iter().any(|edge| {
                    e.owner.is_some()
                        && e.owner.as_deref() == edge["from"]["name"].as_str()
                        && e.owner_line == edge["from"]["line"].as_u64()
                        && edge["to"]["name"]
                            .as_str()
                            .is_some_and(|interface| coverage::role(&step.origin, "", interface))
                })
            {
                return true;
            }
            return step.participant_call(e)
                && (name.contains('.')
                    || call
                        && identifier(name)
                        && (step.owns_site(e)
                            || step.targets(e)
                            || step.edge.kind == "return"
                                && e.received
                                && step.owner_in(&step.target, e.owner.as_deref())
                            || listed
                                && step.edge.kind == "return"
                                && step.destination_in(&step.origin, e)));
        }
        // The first name can refer to the enclosing function, not an inner call.
        let enclosing =
            index == 0 && e.owner.as_deref().and_then(|id| id.rsplit("::").next()) == Some(name);
        // A confirmed destination is useful for navigation even when the
        // caller is unknown. Never use it to strengthen an ordered chain.
        let target = detail
            && match step.check.evidence {
                "target" | "implementation_call" => e.kind == step.edge.kind,
                "target_operation" => {
                    call && e.kind == "call" && e.resolved() && step.check.line == Some(e.line)
                }
                _ => false,
            }
            && step.targets(e);
        (target
            || e.owner_line.is_some() && step.owns(e)
            || detail
                && step.check.evidence == "incoming_call"
                && step.tracking.link.as_ref().is_some_and(|link| {
                    let def = &link["definition"];
                    def["symbol"].as_str() == e.owner.as_deref()
                        && def["line"].as_u64() == e.owner_line
                })
            || detail
                && matches!(
                    step.check.evidence,
                    "result_site" | "result_binding" | "result_alternatives" | "result_branches"
                )
                && step.received_result(e)
            || detail
                && step.check.evidence == "member_site"
                && step.local_member(e)
                && stage == e.name)
            && !enclosing
            && (names(name, call, e)
                || call
                    && match mode {
                        Mode::Legacy => false,
                        Mode::Detail { .. } => e.site_matches(name),
                        _ => e.site.as_deref() == Some(name),
                    })
    });
    match matches.next() {
        None => Candidate::Missing,
        Some(_) if matches.next().is_some() => Candidate::Ambiguous,
        Some(event) => Candidate::Found(event),
    }
}

pub(super) fn participant_operation(
    step: &Step,
    evidence: &Evidence,
    stages: &[&str],
) -> Option<Check> {
    let mut witnesses = Vec::new();
    for (i, (stage, listed)) in independent(stages).into_iter().take(12).enumerate() {
        if let Candidate::Found(e) =
            candidate(step, evidence, i, stage, Mode::Participant { listed })
        {
            witnesses.push((i, e));
        }
    }
    let first = witnesses.first()?.1;
    let kind = if first.kind == "instantiates" {
        "instantiation"
    } else {
        "participant_call"
    };
    let mut check = step.observation(first, "review", kind);
    check.transfers = json!(
        witnesses
            .iter()
            .map(|(i, e)| (i, e.line, &e.owner, &e.name, &e.transfers))
            .collect::<Vec<_>>()
    )
    .to_string();
    Some(check)
}

fn qualified_call(stage: &str, e: &Event, receiver: bool) -> bool {
    e.kind == "call"
        && (stage.ends_with(')') || receiver && e.resolved())
        && operation(stage).is_some_and(|n| {
            n.contains('.')
                && (n == e.name.replace("::", ".") || receiver && e.site.as_deref() == Some(n))
        })
}

fn sequence(step: &Step, evidence: &Evidence, stages: &[&str], mode: Mode) -> Option<Check> {
    if stages.len() < 2 || stages.iter().any(|s| s.is_empty()) {
        return None;
    }
    let mut sequence: Vec<&Event> = Vec::new();
    let mut qualified = Vec::new();
    let mut ambiguous_stage = false;
    for (index, stage) in stages.iter().enumerate() {
        let found = candidate(step, evidence, index, stage, mode);
        let Candidate::Found(event) = found else {
            ambiguous_stage |= matches!(found, Candidate::Ambiguous);
            if sequence.len() >= 2 {
                break;
            }
            sequence.clear();
            continue;
        };
        if qualified_call(stage, event, mode != Mode::Legacy) {
            qualified.push(event);
        }
        if mode == Mode::Clauses {
            continue;
        }
        if let Some(prev) = sequence.last()
            && (event.owner != prev.owner
                || event.owner_line != prev.owner_line
                || event.line <= prev.line)
        {
            return None;
        }
        sequence.push(event);
    }
    let mut level = "ordered_operations";
    if sequence.len() < 2
        && mode == Mode::Sequence
        && !ambiguous_stage
        && let [first, last] = qualified.as_slice()
        && stages
            .iter()
            .all(|s| operation(s).is_some_and(|name| name.split('.').all(identifier)))
        && first.owner == last.owner
        && first.owner_line == last.owner_line
        && first.line < last.line
    {
        sequence = qualified.clone();
        level = "ordered_fragment";
    }
    if sequence.len() < 2 {
        // A concrete operation in a longer business contract may have a
        // different recipient from the ultimate target on the manual map.
        let [event] = qualified.as_slice() else {
            return None;
        };
        return Some(Check {
            status: "review",
            evidence: "operation_detail",
            line: Some(event.line),
            proof: Some(format!("{} · {}", event.owner.as_ref()?, event.proof)),
            transfers: event.transfers.clone(),
        });
    }
    ordered(&sequence, level)
}

fn ordered(sequence: &[&Event], level: &'static str) -> Option<Check> {
    let mut proof = sequence[0].owner.clone()?;
    for event in sequence {
        proof.push_str(&format!(" · L{} {} {}", event.line, event.kind, event.name));
    }
    Some(Check {
        status: "review",
        evidence: level,
        line: Some(sequence[0].line),
        proof: Some(proof),
        transfers: sequence
            .iter()
            .map(|event| event.transfers.as_str())
            .collect(),
    })
}

// An indexed method may start before the mapped lines. Tie it to an operation
// inside the range using both parts of the scope identity, including overloads.
fn owner_detail(step: &Step, evidence: &Evidence, name: &str) -> Option<Value> {
    let mut owners = evidence.declarations.iter().filter(|(owner, line)| {
        owner.len() <= 160
            && coverage::qualified(owner, name)
            && evidence.events.iter().any(|e| {
                (step.first..=step.last).contains(&e.line)
                    && e.owner.as_ref() == Some(owner)
                    && e.owner_line == Some(u64::from(*line))
                    && step.owns(e)
            })
    });
    let (owner, line) = owners.next()?;
    if owners.next().is_some() {
        return Some(json!({"operation":name,"status":"ambiguous"}));
    }
    let mut item = json!({"operation":name,"status":"found","kind":"declaration",
        "owner":owner,"line":line});
    if *line < step.first {
        item["outside_range"] = json!(true);
    }
    Some(item)
}

pub(super) fn details(step: &Step, evidence: &Evidence) -> Option<Value> {
    if step.first == 0 || step.first > step.last || step.last > evidence.lines {
        return None;
    }
    let contract = step.normalized_contract();
    let mut items = Vec::new();
    let stages = operation_stages(step, &contract, true)?;
    for (index, (stage, listed)) in independent(&stages).into_iter().enumerate().take(12) {
        let Some(name) = local_operation(stage).filter(|n| {
            n.len() <= 160
                && (n.split('.').all(identifier)
                    || index == 0
                        && step.check.evidence == "tool_handler"
                        && step.tool_name() == Some(*n))
        }) else {
            continue;
        };
        items.push(
            match candidate(step, evidence, index, stage, Mode::Detail { listed }) {
                Candidate::Found(e) => {
                    let mut item = json!({"operation":name,"status":"found","line":e.line});
                    if e.kind == "instantiates" {
                        item["kind"] = json!(e.kind);
                    }
                    if let Some(owner) = e.owner.as_deref().filter(|o| o.len() <= 160) {
                        item["owner"] = json!(owner);
                    }
                    item
                }
                Candidate::Missing if stage.ends_with('}') => continue,
                Candidate::Missing => {
                    if index == 0
                        && !stage.starts_with("new ")
                        && step.check.evidence != "tool_handler"
                        && let Some(item) = owner_detail(step, evidence, name)
                    {
                        item
                    } else {
                        json!({"operation":name,"status":"missing"})
                    }
                }
                Candidate::Ambiguous => json!({"operation":name,"status":"ambiguous"}),
            },
        );
    }
    (!items.is_empty()).then_some(Value::Array(items))
}

// A scope change breaks the chain. Retain only the separately observed pair
// inside the callback, never the outer operation that precedes it.
pub(super) fn callback_fragment(step: &Step, evidence: &Evidence, parts: &[&str]) -> Option<Check> {
    if parts.len() < 3 || parts.len() != stages(&step.normalized_contract(), false)?.len() {
        return None;
    }
    let mut pairs = parts.windows(3).enumerate().filter_map(|(i, window)| {
        let [
            Candidate::Found(outer),
            Candidate::Found(first),
            Candidate::Found(last),
        ] = std::array::from_fn(|j| candidate(step, evidence, i + j, window[j], Mode::Sequence))
        else {
            return None;
        };
        let parent = first.owner.as_deref()?.rsplit_once('@')?.0;
        (outer.owner.as_deref() == Some(parent)
            && u64::from(outer.line) < first.owner_line?
            && first.owner == last.owner
            && first.owner_line == last.owner_line
            && first.line < last.line
            && window[1..].iter().all(|s| s.ends_with(')'))
            && qualified_call(window[1], first, true)
            && qualified_call(window[2], last, true))
        .then_some([first, last])
    });
    let pair = pairs.next()?;
    if pairs.next().is_some() {
        return None;
    }
    ordered(&pair, "ordered_fragment")
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    pub(in crate::maps) fn event(kind: &str, name: &str, line: u32) -> Event {
        Event {
            replacement: None,
            span: None,
            symbol_id: String::new(),
            arguments: None,
            kind: kind.into(),
            name: name.into(),
            site: None,
            type_args: None,
            line,
            owner: Some("Service::submit".into()),
            owner_line: Some(1),
            proof: name.into(),
            transfers: String::new(),
            detail: (kind == "return").then(|| name.into()),
            destination: None,
            received: false,
        }
    }

    pub(in crate::maps) fn fixture(contract: &str, events: Vec<Event>) -> (Step, Evidence) {
        let step = Step {
            flow: "checkout".into(),
            origin: "Service".into(),
            target: "Store".into(),
            edge: Transition {
                step: 1,
                kind: "write".into(),
                source: "service.ts:2-8".into(),
                contract: contract.into(),
                from: "a".into(),
                to: "b".into(),
            },
            file: "service.ts".into(),
            first: 2,
            last: 8,
            check: Check::status("unchecked"),
            reason: "",
            coverage: "unverified",
            chain: "unverified",
            operations: None,
            tracking: Default::default(),
        };
        (
            step,
            Evidence {
                identities: BTreeMap::new(),
                lines: 12,
                source: String::new(),
                incoming: Vec::new(),
                analyzer: String::new(),
                events,
                yields: Vec::new(),
                declarations: Vec::new(),
                implementations: Vec::new(),
                writes: Vec::new(),
                event_refs: Vec::new(),
                event_declarations: Vec::new(),
                calls: Vec::new(),
                signatures: BTreeMap::new(),
                members: Vec::new(),
            },
        )
    }

    fn check(contract: &str, events: Vec<Event>) -> Option<Check> {
        let (step, evidence) = fixture(contract, events);
        find(&step, &evidence)
    }

    #[test]
    fn sites26_types_after_calls_are_not_missing_operations() {
        for (result, count) in [
            ("bool", 1),
            ("float", 1),
            ("string", 1),
            ("Task<T>", 1),
            ("Changed", 2),
            ("bool()", 2),
            ("string()", 2),
        ] {
            let (mut step, evidence) = fixture(&format!("Read(x) → {result}"), vec![]);
            step.file = "service.cs".into();
            let items = details(&step, &evidence).unwrap();
            assert_eq!(items.as_array().unwrap().len(), count, "{result}");
        }
        let (step, evidence) = fixture("Read → bool", vec![]);
        for ty in ["undefined", "null", "any"] {
            let (typed, e) = fixture(&format!("Read(x) → {ty}"), vec![]);
            assert_eq!(
                details(&typed, &e).unwrap().as_array().unwrap().len(),
                1,
                "{ty}"
            );
        }
        assert_eq!(
            details(&step, &evidence).unwrap().as_array().unwrap().len(),
            2
        );
    }

    #[test]
    fn a_bare_call_cannot_fill_in_a_same_named_constructor() {
        let mut call = event("call", "Service.Entry", 3);
        call.destination = Some(("service.ts".into(), 18));
        let (step, evidence) = fixture("Entry → new Entry()", vec![call]);
        let mut items = details(&step, &evidence).unwrap();
        step.local_fact(&evidence, items.as_array_mut().unwrap());
        assert_eq!(items[0]["status"], "found");
        assert_eq!(items[1]["status"], "missing");
    }

    #[test]
    fn generic_and_constructor_calls_exclude_type_arguments_and_nested_calls() {
        let mut creation = event("instantiates", "Domain::Entry", 3);
        creation.destination = Some(("entry.ts".into(), 5));
        let mut read = event("call", "Cache.Read", 5);
        assert!(!read.accepts_types("Read<T>(id)"));
        read.type_args = type_args("cache.Read<Map<Key,T>>(id)", &read.name);
        let (step, evidence) = fixture(
            r#"new Entry(id) → Read<Map<Key, T>>(Prepare(id), ")") → List<T>"#,
            vec![creation, read],
        );
        assert_eq!(
            details(&step, &evidence),
            Some(json!([
                {"operation":"Entry","kind":"instantiates","status":"found","line":3,"owner":"Service::submit"},
                {"operation":"Read","status":"found","line":5,"owner":"Service::submit"}
            ]))
        );
        assert_eq!(
            call_site("cache.Read<Map<Key, T>>(id)", "Cache.Read").as_deref(),
            Some("cache.Read")
        );
        for invalid in [
            "Read<>(arg)",
            "Read<T(arg)",
            "Read<T> + F<U>(id)",
            "Read<T>(x).Next()",
            "new Entry(id)",
        ] {
            assert!(operation(invalid).is_none(), "{invalid}");
        }
    }

    #[test]
    fn creation_requires_one_resolved_type_in_scope_and_never_implies_a_call() {
        let mut creation = event("instantiates", "Domain::Entry", 3);
        creation.destination = Some(("entry.ts".into(), 5));
        let (mut step, mut evidence) = fixture("Entry", vec![creation]);
        for contract in [
            "Entry",
            "Entry { id, payload }",
            "Entry(id)",
            "new Domain.Entry(id)",
        ] {
            step.edge.contract = contract.into();
            step.check = step.check_evidence(&evidence, None);
            assert_eq!(step.check.coverage(), "partial", "{contract}");
            assert_eq!(step.check.evidence, "instantiation");
            assert_eq!(
                details(&step, &evidence).unwrap()[0]["kind"],
                "instantiates"
            );
            assert!(find(&step, &evidence).is_none());
        }
        for contract in ["Another.Entry(id)", "Other { Entry }", "Wrap(Entry(id))"] {
            step.edge.contract = contract.into();
            assert_eq!(
                step.check_evidence(&evidence, None).evidence,
                "none",
                "{contract}"
            );
        }
        step.edge.contract = "new Entry(id)".into();
        let mut duplicate = event("instantiates", "Domain::Entry", 4);
        duplicate.destination = Some(("entry.ts".into(), 5));
        evidence.events.push(duplicate);
        assert_eq!(step.check_evidence(&evidence, None).evidence, "none");
        assert_eq!(details(&step, &evidence).unwrap()[0]["status"], "ambiguous");
        evidence.events.pop();
        evidence.events[0].owner = Some("Other::submit".into());
        assert_eq!(step.check_evidence(&evidence, None).evidence, "none");
        evidence.events[0] = event("call", "Service.Entry", 3);
        evidence.declarations.push(("Service::Entry".into(), 3));
        assert!(find(&step, &evidence).is_none());
        assert_eq!(details(&step, &evidence).unwrap()[0]["status"], "missing");
    }

    #[test]
    fn generic_declaration_requires_the_exact_participant_scope() {
        let (mut step, mut evidence) = fixture("Load<T>(path) → List<T>", vec![]);
        evidence
            .declarations
            .push(("app::Shop::Handler::Load".into(), 4));
        step.origin = "app.Shop.Handler".into();
        assert_eq!(
            find(&step, &evidence).unwrap().evidence,
            "declaration_detail"
        );
        step.origin = "Shop.Handler".into();
        assert!(find(&step, &evidence).is_none());
    }

    #[test]
    fn a_partial_namespace_does_not_identify_a_call_its_owner_or_a_type() {
        let (mut step, mut evidence) = fixture(
            "Billing.Store.Load(id)",
            vec![event("call", "vendor::Billing::Store::Load", 3)],
        );
        evidence
            .declarations
            .push(("vendor::Billing::Store::Load".into(), 2));
        assert!(find(&step, &evidence).is_none());
        assert_eq!(details(&step, &evidence).unwrap()[0]["status"], "missing");
        step.origin = "Store".into();
        let e = &mut evidence.events[0];
        e.name = "Cache.Get".into();
        e.owner = Some("vendor::Billing::Store::Load".into());
        e.owner_line = Some(2);
        assert_eq!(details(&step, &evidence).unwrap()[0]["status"], "missing");
        let mut creation = event("instantiates", "vendor::Billing::Store", 3);
        creation.destination = Some(("store.ts".into(), 5));
        let (step, evidence) = fixture("new Billing.Store(id)", vec![creation]);
        assert_eq!(step.check_evidence(&evidence, None).evidence, "none");
    }

    #[test]
    fn alternative_and_list_calls_are_local_facts_without_an_order() {
        for separator in [" | ", " или ", " or ", " / ", ", ", " + "] {
            let contract = format!("Load<T, K>(Inner(x, y), z){separator}Save(z) → List<T>");
            let mut load = event("call", "Store.Load", 3);
            load.type_args = type_args("store.Load<T,K>(args)", &load.name);
            let mut save = event("call", "Store.Save", 5);
            for e in [&mut load, &mut save] {
                e.owner = Some("Store::dispatch".into());
                e.destination = Some(("store.ts".into(), 12));
            }
            let (mut step, evidence) = fixture(&contract, vec![load, save]);
            step.edge.kind = "return".into();
            step.check = step.check_evidence(&evidence, None);
            assert_eq!(step.check.evidence, "participant_call", "{contract}");
            assert_eq!(step.check.status, "review");
            assert!(find(&step, &evidence).is_none());
            assert_eq!(
                details(&step, &evidence),
                Some(json!([
                    {"operation":"Load","status":"found","line":3,"owner":"Store::dispatch"},
                    {"operation":"Save","status":"found","line":5,"owner":"Store::dispatch"}
                ]))
            );
        }
    }

    #[test]
    fn new_handler_operations_preserve_a_route_only_baseline() {
        let mut call = event("call", "Store.Refresh", 5);
        call.destination = Some(("store.ts".into(), 30));
        call.owner = Some("Store::handle".into());
        let (mut step, evidence) = fixture("Changed → Store.handle() → Refresh()", vec![call]);
        step.edge.kind = "event".into();
        let mut route = json!({"channel":"Service.Changed",
            "site":{"file":"source.ts","line":2,"symbol":"Service::send"},
            "definition":{"file":"service.ts","line":4,"symbol":"Store::handle"},
            "subscription":{"file":"service.ts","line":1,"symbol":"Store::init"}});
        let observe =
            |s: &mut Step| s.observe(Path::new("graph.json"), None, None, "indexed", None);
        step.check = Check::status("review");
        step.apply_link(route.clone());
        observe(&mut step);
        step.check = step.check_evidence(&evidence, None);
        assert_eq!(step.check.evidence, "participant_call");
        step.apply_link(route.clone());
        observe(&mut step);
        assert_eq!(step.tracking.drift, None);
        let items = details(&step, &evidence).unwrap();
        assert_eq!(items[2]["line"], 5);
        route["subscription"]["line"] = json!(2);
        step.check = step.check_evidence(&evidence, None);
        step.apply_link(route);
        observe(&mut step);
        assert_eq!(step.tracking.drift, Some("changed"));
    }

    #[test]
    fn interface_method_body_and_received_values_are_only_local_evidence() {
        let mut call = event("call", "Adapter.Parse", 4);
        call.destination = Some(("adapter.ts".into(), 30));
        call.owner = Some("Adapter::stream".into());
        let (mut step, mut evidence) = fixture("Parse(data)", vec![call]);
        step.edge.kind = "return".into();
        evidence.implementations.push(
            json!({"from":{"name":"Adapter::stream","line":1},"to":{"name":"Service::stream"}}),
        );
        step.check = step.check_evidence(&evidence, None);
        assert_eq!(step.check.evidence, "participant_call");
        assert_eq!(details(&step, &evidence).unwrap()[0]["line"], 4);
        evidence.implementations[0]["from"]["line"] = json!(2);
        assert_eq!(step.check_evidence(&evidence, None).evidence, "none");
        evidence.events[0].owner = Some("Store::fetch".into());
        assert_eq!(step.check_evidence(&evidence, None).evidence, "none");
        evidence.events[0].received = true;
        assert_eq!(
            step.check_evidence(&evidence, None).evidence,
            "participant_call"
        );
        evidence.events[0].owner = Some("Other::fetch".into());
        assert_eq!(step.check_evidence(&evidence, None).evidence, "none");
    }

    #[test]
    fn recipient_can_read_from_the_sender_without_proving_a_return() {
        let mut read = event("call", "Service.Read", 5);
        let mut list = event("call", "Cache.List", 3);
        list.site = Some("service.Usage.List".into());
        for e in [&mut read, &mut list] {
            e.owner = Some("Store::render".into());
            e.destination = Some(("domain.ts".into(), 9));
        }
        let (mut step, mut evidence) = fixture("items + Read(id) + Usage.List()", vec![read, list]);
        step.edge.kind = "return".into();
        step.check = step.check_evidence(&evidence, None);
        assert_eq!(step.check.evidence, "participant_call");
        let ops = details(&step, &evidence).unwrap();
        assert_eq!(ops[0]["line"], 5);
        assert_eq!(ops[1]["line"], 3);
        step.edge.contract = "Read(id) → amount".into();
        assert_eq!(step.check_evidence(&evidence, None).evidence, "none");
        step.edge.contract = "items + Read(id) + Usage.List()".into();
        evidence.events[0].name = "Foreign.Read".into();
        evidence.events[1].destination = None;
        assert_eq!(step.check_evidence(&evidence, None).evidence, "none");
    }

    #[test]
    fn independent_calls_ignore_literals_paths_and_unqualified_words_and_preserve_ambiguity() {
        let (step, evidence) = fixture(
            r#"Load("or Skip(), Save() |") или Retry(x) | value, "Hide()", /api/Run(), List<T>, Stop()"#,
            vec![
                event("call", "Store.Load", 3),
                event("call", "A.Retry", 5),
                event("call", "B.Retry", 6),
            ],
        );
        assert_eq!(
            details(&step, &evidence),
            Some(json!([
                {"operation":"Load","status":"found","line":3,"owner":"Service::submit"},
                {"operation":"Retry","status":"ambiguous"},
                {"operation":"Stop","status":"missing"}
            ]))
        );
        let (step, evidence) = fixture(&["Load()"; 20].join(" | "), Vec::new());
        assert_eq!(
            details(&step, &evidence).unwrap().as_array().unwrap().len(),
            12
        );
    }

    #[test]
    fn independent_module_calls_are_navigable_without_claiming_an_order() {
        let mut a = event("call", "First.Load", 6);
        let mut b = event("call", "Catalog.Load", 4);
        b.site = Some("second.Load".into());
        for e in [&mut a, &mut b] {
            e.owner = Some("<module>".into());
            e.owner_line = None;
            e.destination = Some(("lib.ts".into(), 12));
        }
        let (mut step, mut evidence) = fixture("First.Load · second.Load", vec![a, b]);
        step.origin = "service".into();
        step.check = step.check_evidence(&evidence, None);
        assert_eq!(step.check.status, "review");
        assert_eq!(step.check.evidence, "participant_call");
        let operations = details(&step, &evidence).unwrap();
        assert_eq!(operations[0]["line"], 6);
        assert_eq!(operations[1]["line"], 4);
        evidence.events.pop();
        assert_ne!(
            step.check.transfers,
            step.check_evidence(&evidence, None).transfers
        );
    }

    #[test]
    fn one_resolved_call_in_the_recipient_is_local_evidence_only() {
        let mut call = event("call", "Ledger::Append", 4);
        call.destination = Some(("ledger.ts".into(), 5));
        call.owner = Some("Store::save".into());
        let mut flush = event("call", "A.Flush", 4);
        flush.owner = Some("Store::save".into());
        flush.destination = Some(("lib.ts".into(), 12));
        let (mut step, mut evidence) = fixture("Flush() → Ledger.Append(x)", vec![call, flush]);
        step.check = step.check_evidence(&evidence, None);
        assert_eq!(step.check.evidence, "participant_call");
        assert_eq!(step.check.status, "review");
        assert_eq!(details(&step, &evidence).unwrap()[0]["status"], "missing");
        assert_eq!(details(&step, &evidence).unwrap()[1]["line"], 4);
        evidence.events.push(event("unknown_call", "Flush", 3));
        assert_eq!(details(&step, &evidence).unwrap()[0]["line"], 3);
        evidence.events.push(event("unknown_call", "Flush", 5));
        assert_eq!(details(&step, &evidence).unwrap()[0]["status"], "ambiguous");
        evidence.events.truncate(2);
        let mut other = event("call", "Ledger::Append", 6);
        other.destination = Some(("ledger.ts".into(), 5));
        other.owner = Some("Store::save".into());
        evidence.events.push(other);
        assert_eq!(step.check_evidence(&evidence, None).evidence, "none");
        evidence.events.pop();
        evidence.events[0].owner = Some("Other::save".into());
        assert_eq!(step.check_evidence(&evidence, None).evidence, "none");
        evidence.events[0].owner = Some("<module>".into());
        evidence.events[0].owner_line = None;
        step.origin = "service".into();
        step.check = step.check_evidence(&evidence, None);
        assert_eq!(step.check.evidence, "participant_call");
        assert_eq!(details(&step, &evidence).unwrap()[1]["line"], 4);
        evidence.events[0].destination = None;
        assert_eq!(step.check_evidence(&evidence, None).evidence, "none");
    }

    #[test]
    fn details_show_the_first_operations_owner_at_its_declaration() {
        let mut call = event("call", "Store.Save", 5);
        call.owner = Some("Ns::Service::submit".into());
        call.owner_line = Some(2);
        let (mut step, mut evidence) = fixture("submit(id) → Save", vec![call]);
        evidence
            .declarations
            .push(("Ns::Service::submit".into(), 2));
        assert_eq!(
            details(&step, &evidence),
            Some(json!([
                {"operation":"submit","status":"found","line":2,"kind":"declaration","owner":"Ns::Service::submit"},
                {"operation":"Save","status":"found","line":5,"owner":"Ns::Service::submit"}
            ]))
        );
        step.first = 4;
        step.edge.contract = "Service.submit → Save".into();
        assert_eq!(
            details(&step, &evidence).unwrap()[0],
            json!({"operation":"Service.submit","status":"found","line":2,"kind":"declaration",
                "owner":"Ns::Service::submit","outside_range":true})
        );
        step.edge.contract = "Send → submit → Save".into();
        let ops = details(&step, &evidence).unwrap();
        assert_eq!(ops[0]["status"], "missing");
        assert_eq!(ops[1]["status"], "missing");
    }

    #[test]
    fn details_require_an_indexed_owner_and_keep_an_existing_call() {
        let (mut step, mut evidence) =
            fixture("submit → Save", vec![event("call", "Store.Save", 5)]);
        let first = |s: &Step, e: &Evidence| details(s, e).unwrap()[0].clone();
        assert_eq!(first(&step, &evidence)["status"], "missing");
        evidence.declarations.push(("Service::submit".into(), 1));
        assert_eq!(first(&step, &evidence)["kind"], "declaration");
        step.check.evidence = "tool_handler";
        assert_eq!(first(&step, &evidence)["status"], "missing");
        step.check.evidence = "none";
        evidence.declarations.push(("Service::submit".into(), 1));
        assert_eq!(first(&step, &evidence)["status"], "ambiguous");
        evidence.declarations.pop();
        step.origin = "Other".into();
        assert_eq!(first(&step, &evidence)["status"], "missing");
        step.origin = "Service".into();
        for owner in ["Service::submit@3.4", "Service::nested", "Other::submit"] {
            evidence.events[0].owner = Some(owner.into());
            assert_eq!(first(&step, &evidence)["status"], "missing");
        }
        evidence.events[0] = event("call", "Store.Save", 9);
        assert_eq!(first(&step, &evidence)["status"], "missing");
        evidence.events[0].line = 5;
        evidence.events[0].owner_line = Some(3);
        assert_eq!(first(&step, &evidence)["status"], "missing");
        evidence.declarations.push(("Service::submit".into(), 3));
        evidence.events.push(event("call", "Store.Save", 2));
        assert_eq!(first(&step, &evidence)["status"], "ambiguous");
        let mut call = event("call", "Service.submit", 6);
        call.owner = Some("Service::run".into());
        evidence.events.push(call);
        assert_eq!(
            first(&step, &evidence),
            json!({"operation":"submit","status":"found","line":6,"owner":"Service::run"})
        );
    }

    #[test]
    fn details_keep_the_receiving_call_for_a_proven_result() {
        let mut call = event("call", "Service.Load", 5);
        call.owner = Some("Store::save".into());
        call.received = true;
        call.destination = Some(("service.ts".into(), 7));
        let (mut step, evidence) = fixture("Load() → Save", vec![call]);
        step.edge.kind = "return".into();
        step.check.evidence = "result_binding";
        assert_eq!(details(&step, &evidence).unwrap()[0]["line"], 5);
    }

    #[test]
    fn details_include_observed_target_even_when_origin_is_unknown() {
        let (mut step, mut evidence) =
            fixture("Poll() → Save(id)", vec![event("call", "Store.Save", 5)]);
        step.origin = "Queue".into();
        evidence.events[0].destination = Some(("store.ts".into(), 9));
        step.check = step.check_evidence(&evidence, None);
        assert_eq!(step.check.evidence, "target_operation");
        assert_eq!(details(&step, &evidence).unwrap()[1]["line"], 5);
        evidence.events[0].destination = None;
        assert_eq!(details(&step, &evidence).unwrap()[1]["status"], "missing");
        step.edge.kind = "call".into();
        step.check = step.check_evidence(&evidence, None);
        assert_eq!(step.check.evidence, "target");
        let operations = details(&step, &evidence).unwrap();
        assert_eq!(operations[1]["status"], "found");
        assert_eq!(operations[1]["line"], 5);
        assert_eq!(step.check.status, "review");
        evidence.events[0].owner = None;
        evidence.events[0].owner_line = None;
        step.check = step.check_evidence(&evidence, None);
        assert_eq!(step.check.evidence, "target");
        assert_eq!(step.check.status, "review");
        assert_eq!(
            details(&step, &evidence).unwrap()[1],
            json!({"operation":"Save","status":"found","line":5})
        );
        assert!(find(&step, &evidence).is_none());
    }

    #[test]
    fn operation_details_keep_ambiguity_and_receiver_without_replacing_proof() {
        let mut cancel = event("call", "Token.Cancel", 5);
        cancel.site = Some("linked.Cancel".into());
        let mut foreign = event("call", "Else.Skip", 6);
        foreign.owner = Some("Else::submit".into());
        let (step, evidence) = fixture(
            "Task.Wait(secret) → linked.Cancel() → Finish(id) → Skip()",
            vec![
                event("call", "Task.Wait", 4),
                cancel,
                foreign,
                event("call", "Service.Finish", 2),
                event("call", "Service.Finish", 7),
                event("call", "Service.Skip", 10),
            ],
        );
        let old = find(&step, &evidence).unwrap();
        assert_eq!(old.proof.as_deref(), Some("Service::submit · Task.Wait"));
        assert_eq!(
            details(&step, &evidence),
            Some(json!([
                {"operation":"Task.Wait","status":"found","line":4,"owner":"Service::submit"},
                {"operation":"linked.Cancel","status":"found","line":5,"owner":"Service::submit"},
                {"operation":"Finish","status":"ambiguous"},
                {"operation":"Skip","status":"missing"}
            ]))
        );
    }

    #[test]
    fn details_bound_long_chains_and_skip_unscoped_or_invalid_data() {
        let (mut step, mut evidence) =
            fixture(&["Load()"; 20].join(" → "), vec![event("call", "Load", 3)]);
        evidence.events[0].owner = Some(format!("{}::Service::submit", "a".repeat(200)));
        let operations = details(&step, &evidence).unwrap();
        assert_eq!(operations.as_array().unwrap().len(), 12);
        assert!(operations[0].get("owner").is_none());
        evidence.events[0].owner_line = None;
        assert_eq!(details(&step, &evidence).unwrap()[0]["status"], "missing");
        step.last = 20;
        assert!(details(&step, &evidence).is_none());
    }

    #[test]
    fn only_a_unique_ordered_pair_inside_the_callback_forms_a_fragment() {
        let (step, mut evidence) = fixture(
            "Check(id) → Task.Delay(ms) → Restart.Request(dir)",
            vec![
                event("call", "Service.Check", 2),
                event("call", "Task.Delay", 5),
                event("call", "Restart.Request", 6),
            ],
        );
        for e in &mut evidence.events[1..] {
            e.owner = Some("Service::submit@4.1".into());
            e.owner_line = Some(4);
        }
        let observed = step.check_evidence(&evidence, None);
        assert_eq!(
            (observed.status, observed.evidence, observed.line),
            ("review", "ordered_fragment", Some(5))
        );
        assert_eq!(
            observed.proof.as_deref(),
            Some("Service::submit@4.1 · L5 call Task.Delay · L6 call Restart.Request")
        );
        evidence.events[2].owner = Some("Service::submit@4.2".into());
        assert_eq!(step.check_evidence(&evidence, None).evidence, "none");
        evidence.events[2].owner = Some("Service::submit@4.1".into());
        evidence.events[2].line = 4;
        assert_eq!(step.check_evidence(&evidence, None).evidence, "none");
        evidence.events[2].line = 6;
        evidence.events.push(event("call", "Restart.Request", 8));
        assert_eq!(step.check_evidence(&evidence, None).evidence, "none");
    }

    #[test]
    fn qualified_operations_in_independent_clauses_never_imply_order() {
        let save = || event("call", "Storage.Save", 3);
        let result = check(
            "submit(amount) → Result · Storage.Save(amount)",
            vec![save()],
        )
        .unwrap();
        assert_eq!(
            (result.evidence, result.status),
            ("operation_detail", "review")
        );
        for contract in [
            "submit(Storage.Save(amount) · x) → y",
            "submit() → Storage.Save(amount) | Cancel()",
            "Storage.Save(amount) · Store.Save(amount)",
            "submit() → {X · Storage.Save(amount)}",
            "submit() → something · Storage.Save(amount) · ",
            "Storage.Save(amount) → Value · ",
        ] {
            assert!(
                check(contract, vec![save(), event("call", "Store.Save", 5)]).is_none(),
                "{contract}"
            );
        }
    }

    #[test]
    fn qualified_operations_with_an_unknown_middle_step_remain_a_fragment() {
        let pair = || {
            vec![
                event("call", "Storage.Save", 3),
                event("call", "Bus.emit", 5),
            ]
        };
        let result = check("Storage.Save(amount) → schedule → Bus.emit(amount)", pair()).unwrap();
        assert_eq!(
            (result.evidence, result.status),
            ("ordered_fragment", "review")
        );
        assert!(result.proof.unwrap().contains("L5"));
        for contract in [
            "Storage.Save(amount) → a | b → Bus.emit(amount)",
            "Storage.Save(amount) → → Bus.emit(amount)",
            "Bus.emit(amount) → schedule → Storage.Save(amount)",
        ] {
            assert!(check(contract, pair()).is_none(), "{contract}");
        }
        let mut events = pair();
        events[1].owner_line = Some(4);
        assert!(check("Storage.Save(amount) → schedule → Bus.emit(amount)", events).is_none());
        let mut events = pair();
        events.extend([
            event("call", "one.schedule", 4),
            event("call", "two.schedule", 4),
        ]);
        assert!(check("Storage.Save(amount) → schedule → Bus.emit(amount)", events).is_none());
    }

    #[test]
    fn bare_qualified_operation_requires_a_resolved_target() {
        let mut save = event("call", "Storage.Save", 3);
        save.destination = Some(("store.ts".into(), 0));
        assert!(check("Storage.Save → saved", vec![save]).is_none());
        let mut save = event("call", "Storage.Save", 3);
        save.destination = Some(("store.ts".into(), 41));
        assert_eq!(
            check("Storage.Save → saved", vec![save]).unwrap().evidence,
            "operation_detail"
        );
    }

    #[test]
    fn an_existing_qualified_observation_survives_receiver_resolution() {
        let mut save = event("call", "Storage.Save", 3);
        save.site = Some("sender.Save".into());
        let emit = event("call", "Bus.emit", 4);
        let result = check("sender.Save(x) → Bus.emit(x)", vec![save, emit]).unwrap();
        assert_eq!(
            (result.evidence, result.line),
            ("operation_detail", Some(4))
        );
    }

    #[test]
    fn ambiguous_neighbors_do_not_discard_a_unique_qualified_operation() {
        let mut save = event("call", "Storage.Save", 5);
        save.site = Some("sender.Save".into());
        let events = vec![
            event("call", "A.notify", 2),
            event("call", "B.notify", 3),
            save,
        ];
        let result = check("notify() → sender.Save(x)", events).unwrap();
        assert_eq!(
            (result.evidence, result.line),
            ("operation_detail", Some(5))
        );
    }

    #[test]
    fn delegate_and_later_call_supply_only_partial_evidence() {
        let events = vec![
            event("call", "Service.Commit", 8),
            event("unknown_call", "persistOrder", 3),
        ];
        let result = check("Order { id } → PersistOrder → Commit(order)", events).unwrap();
        assert_eq!(
            (result.status, result.evidence),
            ("review", "ordered_operations")
        );
        assert_eq!(result.line, Some(3));
        let proof = result.proof.unwrap();
        for word in [
            "Service::submit",
            "persistOrder",
            "Service.Commit",
            "L3",
            "L8",
        ] {
            assert!(proof.contains(word), "{proof}");
        }
    }

    #[test]
    fn a_single_qualified_stage_only_confirms_that_operation() {
        let call = || event("call", "Interface.Load", 3);
        let result = check("Interface.Load(id) → result", vec![call()]).unwrap();
        assert_eq!(
            (result.status, result.evidence),
            ("review", "operation_detail")
        );
        assert!(result.proof.unwrap().contains("Interface.Load"));
        for input in [
            "Load(id) → result",
            "Interface.Load(x → y)",
            "Interface.Load(x -> y)",
            "Interface.Load(x) → ",
            "→ Interface.Load(x)",
            "Other.Load(id) → result",
            "Wrap(Interface.Load(id)) → result",
            "Interface.Load(id) | Skip() → result",
        ] {
            assert!(check(input, vec![call()]).is_none());
        }
        assert!(
            check(
                "Interface.Load(id) → result",
                vec![call(), event("call", "Interface.Load", 4)]
            )
            .is_none()
        );
        assert!(
            check(
                "Interface.Load(id) → result",
                vec![event("unknown_call", "Interface.Load", 3)]
            )
            .is_none()
        );
    }

    #[test]
    fn enclosing_operation_is_not_an_unrelated_inner_call_of_the_same_name() {
        let result = check(
            "submit(id) → Changed → Save()",
            vec![
                event("call", "Other.submit", 3),
                event("event", "Service.Changed", 5),
                event("call", "Service.Save", 7),
            ],
        )
        .unwrap();
        assert_eq!(result.line, Some(5));
        assert!(!result.proof.unwrap().contains("Other.submit"));
    }

    #[test]
    fn fields_and_return_follow_explicit_contract_order() {
        let events = || {
            vec![
                event("read", "Cart.price", 2),
                event("write", "Order.total", 4),
                event("return", "receipt", 6),
            ]
        };
        let result = check("Cart.price -> Order.total -> return receipt", events()).unwrap();
        let proof = result.proof.unwrap();
        for word in ["Cart.price", "Order.total", "receipt"] {
            assert!(proof.contains(word), "{proof}");
        }
        assert!(check("Cart.price() → Order.total", events()).is_none());
        assert!(check("Other.price → Order.total", events()).is_none());
        assert!(check("receipt → Order.total", events()).is_none());
    }

    #[test]
    fn reject_unrelated_signals_and_argument_names() {
        for contract in [
            "Save → Load",
            "Transform(Load) → Save",
            "Transform(arg → Load → more) → Save",
            "Other { Load } → Save",
            "LoadOrCreate → Save",
            "Load() | Fallback() → Save",
            "Load → Save() · Rollback()",
            "Load → Load",
            "load → Save",
            "Load → SAVE",
        ] {
            let events = vec![
                event("call", "Store.Load", 3),
                event("call", "Store.Save", 5),
            ];
            assert!(check(contract, events).is_none(), "{contract}");
        }
    }

    #[test]
    fn do_not_cross_ranges_overloads_or_ambiguous_scopes() {
        let first = || event("call", "Store.Load", 3);
        let last = || event("call", "Store.Save", 5);
        let check_pair = |a, b| check("Load → Save", vec![a, b]);
        assert!(check_pair(first(), last()).is_some());
        for line in [1, 3, 9] {
            assert!(check_pair(first(), event("call", "Store.Save", line)).is_none());
        }
        for owner in [None, Some("Service::other"), Some("Other::submit")] {
            let mut other = last();
            other.owner = owner.map(str::to_string);
            assert!(check_pair(first(), other).is_none());
        }
        let mut overload = last();
        overload.owner_line = Some(4);
        assert!(check_pair(first(), overload).is_none());
        let mut no_scope = last();
        no_scope.owner_line = None;
        assert!(check_pair(first(), no_scope).is_none());
        assert!(
            check(
                "Load → Save",
                vec![first(), event("call", "Other.Load", 4), last()]
            )
            .is_none()
        );
    }
}
