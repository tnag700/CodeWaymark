//! Only cross a call boundary with compiler identity and a verified source card.
use super::*;

pub(super) fn explain(
    root: &Path,
    visit: &Visit,
    card: &Card,
    graph: &Snapshot,
    report: &mut Report,
    source: &mut impl FnMut(&str) -> Option<Arc<Card>>,
) {
    let method = visit.method;
    if let Some(engine) = crate::semantic::language(&card.path)
        && card.analyzer != engine
    {
        let mut gap = visit.row(
            "semantic_gap",
            method.line,
            &format!("{engine} недоступен. Источники и потребители не подтверждены"),
            &card.analyzer,
        );
        gap.data["engine"] = json!(engine);
        gap.data["status"] = json!("unavailable");
        report.rows.push(gap);
        report.incomplete = true;
        return;
    }
    let Some(symbol) = card
        .symbols
        .iter()
        .find(|s| s.line == method.line && s.name == method.name && !s.symbol_id.is_empty())
    else {
        return;
    };
    for read in card
        .facts
        .iter()
        .filter(|f| method.accepts(&f.owner, f.line))
    {
        constant(visit, card, read, graph, report);
    }

    // At a nested rule only explain the exact sites already reached by this walk.
    // The entry rule also accepts callers from outside the forward path.
    for (&path, entry) in &graph.files {
        if !entry
            .links
            .iter()
            .any(|l| l.kind == "calls" && l.to.file == card.path && l.span.is_some())
        {
            continue;
        }
        let Some(caller) = source(path) else {
            report.incomplete = true;
            continue;
        };
        let mut source_units = None;
        for call in &caller.facts {
            let Some(span) = call.span else { continue };
            if !call.calls(&card.path, &symbol.symbol_id) || call.closure.is_some() {
                continue;
            }
            if visit.depth != 0
                && !report.rows.iter().any(|row| {
                    row.kind == "call" && row.file == path && row.data["span"] == json!(span)
                })
            {
                continue;
            }
            if report.rows.len() >= 2048 {
                report.incomplete = true;
                return;
            }
            let Some(call) = bind_call(card, symbol, call) else {
                report.incomplete = true;
                continue;
            };
            let units = source_units.get_or_insert_with(|| {
                fs::read_to_string(root.join(path))
                    .ok()
                    .filter(|text| digest(text.as_bytes()) == caller.sha256)
                    .map(|text| text.encode_utf16().collect::<Vec<_>>())
            });
            let Some(units) = units else {
                report.incomplete = true;
                break;
            };
            report.rows.push(call_row(visit, &caller, &call, units));
            sources(visit, &caller, &call, graph, report);
        }
    }
}

fn bind_call<'a>(
    card: &Card,
    symbol: &Symbol,
    call: &'a Fact,
) -> Option<std::borrow::Cow<'a, Fact>> {
    use std::borrow::Cow;
    if call.implementation_id != symbol.symbol_id {
        return Some(Cow::Borrowed(call));
    }
    let decl = card
        .symbols
        .iter()
        .find(|s| s.symbol_id == call.symbol_id && s.line == call.target_line)?;
    let (_, slots) = slice::overload_slots(card, decl, call)?;
    let mut mapped = call.clone();
    for binding in &mut mapped.bindings {
        binding.parameter = slots.get(&binding.parameter)?.clone();
    }
    Some(Cow::Owned(mapped))
}

// The compiler gives both spans in UTF-16. Keep simple written qualifiers
// only. A member can be static, and alias resolution belongs to the slice.
fn qualifier(units: &[u16], call: &Fact) -> Option<String> {
    let [start, end] = call.span?;
    let [name, after] = call.name_span?;
    if start >= name
        || name >= after
        || after > end
        || end as usize > units.len()
        || name - start > 160
    {
        return None;
    }
    let prefix = String::from_utf16(units.get(start as usize..name as usize)?).ok()?;
    let path = prefix.trim_end().strip_suffix('.')?.trim_end();
    path.split('.').all(identifier).then(|| path.to_owned())
}

fn call_row(visit: &Visit, caller: &Card, call: &Fact, units: &[u16]) -> Row {
    let method = visit.method;
    let mut label = format!("{} → {}", call.owner, method.name);
    for b in &call.bindings {
        label.push_str(&format!(" · {} → {}", b.input, b.parameter));
    }
    if !call.value_type.is_empty() {
        label.push_str(&format!(" · {}", call.value_type));
    }
    if !call.result.is_empty() {
        label.push_str(&format!(" → {}", call.result));
    }
    if let Some(line) = call.consumer_line {
        label.push_str(&format!(" → {} (стр. {line})", call.consumer_kind));
    }
    let provenance = if visit.uncertain {
        "inferred"
    } else {
        &caller.analyzer
    };
    let mut data = call.site_data();
    data["call_id"] = json!(slice::call_id(caller, call));
    if let Some(name) = qualifier(units, call) {
        data["receiver"] = json!(name);
        data["receiver_basis"] = json!("syntax");
    }
    data["from"] = json!(call.owner);
    data["to"] = json!(method.name);
    data["to_declaration"] = json!(method.line);
    Row::new(
        "rule_call",
        &caller.path,
        call.line,
        label,
        provenance,
        visit.depth.max(1),
    )
    .to(&method.file, method.line)
    .data(data)
}

fn constant(visit: &Visit, card: &Card, read: &Fact, graph: &Snapshot, report: &mut Report) {
    if read.kind != "read" || read.constant.is_empty() || read.span.is_none() {
        return;
    }
    if read.target_line == 0 || !graph.files.contains_key(read.target_file.as_str()) {
        report.incomplete = true;
        return;
    }
    let label = format!("{} = {}", read.name, read.constant);
    let provenance = if visit.uncertain {
        "inferred"
    } else {
        &card.analyzer
    };
    report.rows.push(
        Row::new(
            "rule_constant",
            &card.path,
            read.line,
            label,
            provenance,
            visit.depth,
        )
        .to(&read.target_file, read.target_line)
        .data(
            json!({"from":read.owner,"name":read.name,"constant":read.constant,
            "value_type":read.value_type,"span":read.span,"rule_name":visit.method.name}),
        ),
    );
}

// Follow only single-assignment initializers certified by the adapter. A line
// alone is not a call identity, even within one method.
fn sources(visit: &Visit, caller: &Card, site: &Fact, graph: &Snapshot, report: &mut Report) {
    let mut pending = vec![(site, 0)];
    let mut seen = BTreeSet::new();
    while let Some((call, depth)) = pending.pop() {
        let Some([start, end]) = call.span else {
            continue;
        };
        if !seen.insert([start, end]) {
            continue;
        }
        for read in caller.facts.iter().filter(|f| {
            f.owner == call.owner && f.span.is_some_and(|[a, b]| start <= a && b <= end)
        }) {
            constant(visit, caller, read, graph, report);
        }
        for b in call.bindings.iter().chain(&call.sinks) {
            let Some(line) = b.source_line else { continue };
            let mut matches = caller.facts.iter().filter(|f| {
                f.kind == "call"
                    && f.owner == call.owner
                    && f.line == line
                    && f.result == b.input
                    && f.closure.is_none()
                    && f.span.is_some_and(|[_, to]| to <= start)
            });
            let Some(producer) = matches.next() else {
                continue;
            };
            if report.rows.len() >= 2048 {
                report.incomplete = true;
                return;
            }
            if depth >= slice::DEPTH {
                report.incomplete = true;
                report.rows.push(
                    Row::new(
                        "limit",
                        &caller.path,
                        call.line,
                        "Достигнут предел глубины поиска источника".into(),
                        "static",
                        visit.depth.max(1),
                    )
                    .data(json!({
                        "reason":"depth budget", "max_depth":slice::DEPTH,
                        "call_id":slice::call_id(caller,call), "span":call.span
                    })),
                );
                break;
            }
            if matches.next().is_some() || producer.symbol_id.is_empty() {
                report.incomplete = true;
                continue;
            }
            let label = format!("{} → {} → {}", producer.name, b.input, b.parameter);
            let provenance = if visit.uncertain {
                "inferred"
            } else {
                &caller.analyzer
            };
            report.rows.push(
                Row::new(
                    "rule_source",
                    &caller.path,
                    line,
                    label,
                    provenance,
                    visit.depth.max(1),
                )
                .to(&caller.path, call.line)
                .data(
                    json!({"from":producer.owner,"name":producer.name,"span":producer.span,
                    "producer_id":slice::call_id(caller,producer),"symbol_id":producer.symbol_id,
                    "call_id":slice::call_id(caller,call),
                    "input":b.input,"parameter":b.parameter,"call_span":call.span}),
                ),
            );
            pending.push((producer, depth + 1));
        }
    }
}
