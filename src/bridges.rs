use super::*;
use crate::report::{Report, Row};
use serde_json::json;

#[derive(Serialize, Deserialize, Default, Clone, Debug)]
pub(super) struct Port {
    file: String,
    scope: String,
    pub(super) channel: String,
    pub(super) owner: String,
    pub(super) line: u32,
    event: bool,
    pub(super) send: bool,
    #[serde(default)]
    pub(super) iteration: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) consumer: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    value: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) handler: Option<(String, u32)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bound: Option<Callback>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    subscription_state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    possible_unsubscribe_line: Option<u32>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
struct Callback {
    file: String,
    id: String,
}

impl Port {
    pub(super) fn key(&self) -> (&str, &str, &str, bool) {
        (&self.file, &self.scope, &self.channel, self.event)
    }

    pub(super) fn kind(&self) -> &'static str {
        if self.event { "event" } else { "queue" }
    }

    pub(super) fn current(&self, files: &Paths) -> bool {
        files.contains(&self.file) && self.bound.as_ref().is_none_or(|b| files.contains(&b.file))
    }
}

// Inspect only the code before the first comment or literal. Track block
// delimiters across lines, including a block following a quoted argument.
fn prefix<'a>(line: &'a str, block: &mut Option<&'static str>) -> &'a str {
    let mut rest = line;
    let mut len = if block.is_some() { 0 } else { line.len() };
    loop {
        if let Some(end) = *block {
            let Some((_, tail)) = rest.split_once(end) else {
                break;
            };
            *block = None;
            rest = tail;
        }
        let Some(i) = rest.find(['/', '#', '"', '\'', '`']) else {
            break;
        };
        len = len.min(line.len() - rest.len() + i);
        rest = &rest[i..];
        if rest.starts_with("//") || rest.starts_with('#') {
            break;
        }
        if rest.starts_with("/*") {
            *block = Some("*/");
            rest = &rest[2..];
        } else if let Some(marker) = ["\"\"\"", "'''", "`"]
            .into_iter()
            .find(|s| rest.starts_with(s))
        {
            *block = Some(marker);
            rest = &rest[marker.len()..];
        } else {
            let quote = rest.as_bytes()[0] as char;
            rest = &rest[1..];
            if quote != '/' {
                let mut escaped = false;
                let end = rest.find(|c| {
                    let done = c == quote && !escaped;
                    escaped = c == '\\' && !escaped;
                    done
                });
                let Some(pos) = end else { break };
                rest = &rest[pos + 1..];
            }
        }
    }
    &line[..len]
}

fn member(before: &str) -> &str {
    before
        .trim_end()
        .rsplit(|c: char| !c.is_alphanumeric() && !"_?.".contains(c))
        .next()
        .unwrap_or("")
}

pub(crate) fn topic<'a>(method: &str, args: &'a str) -> Option<(String, &'a str)> {
    let (key, tail) = args.split_at(args.find([',', ')'])?);
    let key = key.trim();
    let quote = key.chars().next().filter(|c| matches!(c, '\'' | '"'))?;
    let key = key.strip_prefix(quote)?.strip_suffix(quote)?;
    if key.is_empty()
        || !key
            .chars()
            .all(|c| c.is_alphanumeric() || "_-.:/".contains(c))
    {
        return None;
    }
    let api = if matches!(method, "emit" | "on" | "once") {
        "emit"
    } else {
        "publish"
    };
    Some((
        digest(format!("{api}:{key}").as_bytes())[..24].to_owned(),
        tail.strip_prefix(',').unwrap_or(""),
    ))
}

// Cards omit local variables. Inspect them lazily for bare callbacks and stores.
pub(super) struct Locals<'a> {
    source: &'a str,
    names: std::cell::OnceCell<BTreeSet<String>>,
}

fn binding(node: tree_sitter::Node<'_>) -> Option<tree_sitter::Node<'_>> {
    let field = match node.kind() {
        "variable_declarator" => "name",
        "assignment" | "foreach_statement" => "left",
        _ => return None,
    };
    node.child_by_field_name(field)
        .filter(|id| id.kind() == "identifier")
}

impl<'a> Locals<'a> {
    pub(super) fn new(source: &'a str) -> Self {
        Self {
            source,
            names: Default::default(),
        }
    }

    pub(super) fn shadows(&self, language: &str, owner: &Symbol, name: &str) -> bool {
        if shadows(owner, name) {
            return true;
        }
        // Razor markup is not C#. Inspect just the method span mapped by Roslyn.
        if language == "razor" {
            let body = self
                .source
                .lines()
                .take(owner.end as usize)
                .skip(owner.line as usize - 1)
                .collect::<Vec<_>>()
                .join("\n");
            let mut local = false;
            let parsed = crate::syntax::inspect("csharp", &body, |_, node| {
                if let Some(id) = binding(node) {
                    local |= &body[id.byte_range()] == name;
                }
            });
            return local || parsed.defs.iter().any(|d| d.name == name);
        }
        let names = self.names.get_or_init(|| {
            let mut names = BTreeSet::new();
            let parsed = crate::syntax::inspect(language, self.source, |scope, node| {
                if let Some(id) = binding(node) {
                    names.insert(format!(
                        "{}::{}",
                        scope.qualified,
                        &self.source[id.byte_range()]
                    ));
                }
            });
            names.extend(parsed.defs.into_iter().map(|d| d.qualified));
            names
        });
        names.contains(&format!("{}::{name}", owner.name))
    }
}

// Semantic adapters store names only, while syntax cards may include annotations.
fn shadows(owner: &Symbol, name: &str) -> bool {
    owner.signature.as_deref().is_some_and(|signature| {
        signature.trim_matches(['(', ')']).split(',').any(|part| {
            part.split([':', '?', '='])
                .next()
                .and_then(|param| param.split_whitespace().next_back())
                == Some(name)
        })
    })
}

// Keep registration as the endpoint if the callback is computed, belongs to
// another object, or requires overload resolution.
fn callback(
    card: &Card,
    locals: &Locals,
    owner: &Symbol,
    method: &str,
    payload: &str,
) -> Option<(String, u32)> {
    let tail = payload.split(';').next()?.trim();
    let expression = if matches!(method, "+=" | "-=") {
        tail
    } else {
        tail.strip_suffix(')')?.trim_end()
    };
    let local = expression
        .strip_prefix("this.")
        .map(|s| s.strip_suffix(".bind(this)").unwrap_or(s))
        .or_else(|| expression.strip_prefix("self."));
    let target = handler(
        card,
        locals,
        Some(owner),
        local.unwrap_or(expression),
        local.is_some(),
    )?;
    Some((target.name.clone(), target.line))
}

pub(super) fn handler<'a>(
    card: &'a Card,
    locals: &Locals,
    owner: Option<&Symbol>,
    name: &str,
    member: bool,
) -> Option<&'a Symbol> {
    if !identifier(name) {
        return None;
    }
    let class = if member {
        Some(owner?.name.rsplit_once("::")?.0)
    } else if matches!(card.language.as_str(), "csharp" | "razor") {
        owner
            .and_then(|s| s.name.rsplit_once("::"))
            .map(|(class, _)| class)
    } else {
        None
    };
    let mut candidates = card.symbols.iter().filter(|s| {
        matches!(s.kind.as_str(), "function" | "method")
            && s.name.rsplit("::").next() == Some(name)
            && s.name.rsplit_once("::").map(|(class, _)| class) == class
    });
    let handler = candidates.next()?;
    if candidates.next().is_some()
        || !member && owner.is_some_and(|s| locals.shadows(&card.language, s, name))
    {
        return None;
    }
    Some(handler)
}

fn port(
    card: &Card,
    locals: &Locals,
    line: u32,
    code: &str,
    receiver: &str,
    method: &str,
    args: &str,
) -> Option<Port> {
    let (api, send, topic, payload) = match method {
        "TryWrite" | "WriteAsync" => ("channel", true, None, args),
        "TryRead" | "ReadAsync" | "ReadAllAsync" => ("channel", false, None, ""),
        "Enqueue" | "enqueue" => ("queue", true, None, args),
        "Consume" | "consume" => ("queue", false, None, args),
        "Dequeue" | "TryDequeue" | "dequeue" | "foreach" => ("queue", false, None, ""),
        "send" | "recv" => ("send", method == "send", None, args),
        "Invoke" | "+=" | "-=" => ("event", method == "Invoke", None, args),
        "emit" | "on" | "once" | "publish" | "subscribe" | "Publish" | "Subscribe" => {
            let (key, payload) = topic(method, args)?;
            (
                "event",
                matches!(method, "emit" | "publish" | "Publish"),
                Some(key),
                payload,
            )
        }
        _ => return None,
    };
    let event = api == "event";
    let receiver = receiver.trim_end_matches('?');
    let receiver = match method {
        "TryWrite" | "WriteAsync" => receiver.strip_suffix(".Writer").unwrap_or(receiver),
        "TryRead" | "ReadAsync" | "ReadAllAsync" => {
            receiver.strip_suffix(".Reader").unwrap_or(receiver)
        }
        _ => receiver,
    };
    if !receiver.split('.').all(identifier) {
        return None;
    }
    let owner = card
        .symbols
        .iter()
        .filter(|s| {
            matches!(s.kind.as_str(), "method" | "function" | "constructor")
                && s.line <= line
                && line <= s.end
        })
        .max_by_key(|s| s.line)?;
    let name = receiver.rsplit('.').next()?;
    let consumer = matches!(method, "Consume" | "consume");
    let mut handler = if event && !send || consumer {
        callback(card, locals, owner, method, payload)
    } else {
        None
    };
    let kind = if event && topic.is_none() {
        "event"
    } else {
        "read"
    };
    let mut refs = card.facts.iter().filter(|f| {
        f.line == line
            && f.kind == kind
            && f.target_line > 0
            && !f.target_file.is_empty()
            && f.name.rsplit('.').next() == Some(name)
    });
    // A resolved declaration can cross files. An explicit instance member
    // without one is local to this file and declaring type. Bare locals never join.
    let mut bound = None;
    let (file, scope, mut channel) = if let Some(f) = refs.next() {
        if matches!(method, "+=" | "-=") && !f.detail.is_empty() && card.analyzer == "Roslyn" {
            // A method group is bound at the subscription. Never fall back to a
            // local namesake if overload resolution or the target is missing.
            handler = None;
            let expr = payload.split(';').next()?.trim();
            let mut candidates = card.edges.iter().filter(|e| {
                e.kind == "references"
                    && e.provenance == "Roslyn"
                    && e.from.file == card.path
                    && (e.from.name == owner.name
                        || owner.kind == "constructor" && e.from.name == "<module>")
                    && e.line == Some(line)
                    && (e.to.file != f.target_file || e.to.line != f.target_line)
                    && e.to.name.rsplit("::").next() == expr.rsplit('.').next()
            });
            if f.detail != "unresolved"
                && expr.split('.').all(identifier)
                && let Some(edge) = candidates.next()
                && candidates.next().is_none()
            {
                handler = Some((edge.to.name.clone(), edge.to.line));
                bound = Some(Callback {
                    file: edge.to.file.clone(),
                    id: f.detail.clone(),
                });
            }
        }
        // A fact has a line but no column. Another occurrence could be a
        // shadowing local, so it is unsafe to assign it this declaration.
        // A callback with the same spelling as its event is a method on
        // the right-hand side, not a second occurrence of the event.
        let subject = if matches!(method, "+=" | "-=") && handler.is_some() {
            code.split_once(method)?.0
        } else {
            code
        };
        let names = subject.split(|c: char| !c.is_alphanumeric() && c != '_');
        if refs.next().is_some()
            || !f.name.split('.').all(identifier)
            || names.filter(|s| *s == name).count() != 1
        {
            return None;
        }
        // TypeScript records a receiver expression, Roslyn a declaring type.
        let field = if crate::semantic::language(&card.path) == Some("TypeScript") {
            name
        } else {
            &f.name
        };
        (
            f.target_file.clone(),
            format!("{api}:{}", f.target_line),
            field.to_owned(),
        )
    } else {
        let (instance, field) = receiver.split_once('.')?;
        if kind == "event" || !matches!(instance, "this" | "self") || !identifier(field) {
            return None;
        }
        let (class, _) = owner.name.rsplit_once("::")?;
        (
            card.path.clone(),
            format!("{api}::{class}"),
            receiver.to_owned(),
        )
    };
    if let Some(key) = topic {
        channel.push('#');
        channel.push_str(&key);
    }
    let value = payload
        .split_once([',', ')'])
        .map(|(s, _)| s.trim())
        .filter(|s| {
            send && identifier(s)
                && !matches!(
                    *s,
                    "true" | "false" | "null" | "undefined" | "nil" | "None" | "True" | "False"
                )
        })
        .map(str::to_owned);
    Some(Port {
        file,
        scope,
        channel,
        owner: owner.name.clone(),
        line,
        event,
        send,
        iteration: method == "foreach",
        consumer,
        value,
        handler,
        bound,
        subscription_state: None,
        possible_unsubscribe_line: None,
    })
}

// A wrapper such as Dispatcher.Invoke(Updated, item) is plausible only when
// the analyzer bound the first argument to an actual event declaration.
fn wrapped_event<'a>(card: &Card, line: u32, args: &'a str) -> Option<(&'a str, &'a str)> {
    let (event, tail) = args.split_at(args.find([',', ')'])?);
    let payload = tail.strip_prefix(',').unwrap_or("");
    let event = event.trim();
    let mut calls = card.facts.iter().filter(|f| {
        f.kind == "call"
            && f.line == line
            && f.name.rsplit('.').next() == Some("Invoke")
            && f.target_line > 0
            && !f.target_file.is_empty()
    });
    let call = calls.next()?;
    (calls.next().is_none() && call.bindings.first()?.input == event).then_some((event, payload))
}

fn receiver_key<'a>(card: &Card, expression: &'a str) -> &'a str {
    if card.analyzer == "Roslyn" {
        expression.strip_prefix("this.").unwrap_or(expression)
    } else {
        expression
    }
}

pub(super) fn extract(card: &Card, source: &str) -> Vec<Port> {
    let locals = Locals::new(source);
    let mut block = None;
    let mut ports = vec![];
    let mut subscriptions = vec![];
    let mut removals = BTreeMap::<_, Vec<_>>::new();
    let event_lines: BTreeSet<_> = card
        .facts
        .iter()
        .filter(|f| f.kind == "event")
        .map(|f| f.line)
        .collect();
    let mut lines = source.lines().enumerate().peekable();
    while let Some((i, raw)) = lines.next() {
        let line = i as u32 + 1;
        let code = prefix(raw, &mut block);
        if let Some((before, after)) = code.split_once("+=")
            && let Some(add) = port(card, &locals, line, code, member(before), "+=", after)
        {
            subscriptions.push((
                ports.len(),
                (
                    receiver_key(card, member(before)),
                    receiver_key(card, after.split(';').next().unwrap_or_default().trim()),
                ),
            ));
            ports.push(add);
        }
        if let Some((before, after)) = code.split_once("-=")
            && let Some(remove) = port(card, &locals, line, code, member(before), "-=", after)
            && remove.handler.is_some()
        {
            removals
                .entry((
                    receiver_key(card, member(before)),
                    receiver_key(card, after.split(';').next().unwrap_or_default().trim()),
                ))
                .or_default()
                .push(remove);
        }
        if let Some((before, after)) = code.split_once(" in ")
            && before.contains("foreach")
            && let Some((receiver, _)) = after.split_once(')')
        {
            ports.extend(port(
                card,
                &locals,
                line,
                code,
                receiver.trim(),
                "foreach",
                "",
            ));
        }
        for (start, _) in code.match_indices('(') {
            let callee = member(&code[..start]);
            let args = &raw[start + 1..];
            if let Some((receiver, method)) = callee.rsplit_once('.') {
                let joined;
                let args = if matches!(method, "on" | "once" | "subscribe" | "Subscribe")
                    && args.trim_end().ends_with(',')
                    && let Some((_, next)) = lines.peek()
                {
                    joined = format!("{args}\n{next}");
                    &joined
                } else {
                    args
                };
                ports.extend(port(card, &locals, line, code, receiver, method, args));
            } else if event_lines.contains(&line) && identifier(callee) {
                ports.extend(port(card, &locals, line, code, callee, "Invoke", args));
            }
            if event_lines.contains(&line)
                && callee.rsplit('.').next() == Some("Invoke")
                && let Some((event, payload)) = wrapped_event(card, line, args)
            {
                ports.extend(port(card, &locals, line, code, event, "Invoke", payload));
            }
        }
    }
    // Same expression, declaration and callback can still denote distinct
    // runtime instances. A removal is a hint, never a lifetime boundary.
    for (index, receiver) in subscriptions {
        let add = &mut ports[index];
        add.subscription_state = Some("subscription_only".into());
        let Some(sites) = removals.get(&receiver) else {
            continue;
        };
        let mut candidates = sites
            .iter()
            .filter(|r| r.key() == add.key() && r.handler == add.handler && r.bound == add.bound);
        if let Some(site) = candidates.next() {
            let multiple = candidates.next().is_some();
            add.subscription_state = Some("order_unknown".into());
            if multiple {
                continue;
            }
            add.possible_unsubscribe_line = Some(site.line);
            if site.owner == add.owner {
                add.subscription_state = Some(
                    if site.line > add.line {
                        "removal_follows"
                    } else {
                        "removal_precedes"
                    }
                    .into(),
                );
            }
        }
    }
    ports
}

pub(super) fn connect<'a>(files: impl Iterator<Item = (&'a str, &'a [Port])>, report: &mut Report) {
    const LIMIT: usize = 8;
    let mut readers = BTreeMap::<_, Vec<_>>::new();
    let mut writers = vec![];
    let mut publishers = BTreeMap::<_, BTreeSet<_>>::new();
    for (file, ports) in files {
        for port in ports {
            let key = port.key();
            if port.send {
                if port.event {
                    publishers.entry(key).or_default().insert((file, port.line));
                }
                writers.push((file, port, key));
            } else {
                readers.entry(key).or_default().push((file, port));
            }
        }
    }
    let mut truncated = false;
    for (file, from, key) in writers {
        let Some(targets) = readers.get(&key) else {
            continue;
        };
        truncated |= targets.len() > LIMIT;
        for (dest, to) in targets.iter().take(LIMIT) {
            let mut data = json!({"from":from.owner,"to":to.owner,"channel":from.channel,
                "channel_file":from.file,"alternatives":targets.len()});
            if let Some(value) = &from.value {
                data["value"] = json!(value);
            }
            if to.consumer || to.event {
                if to.event {
                    data["publisher_sites"] = json!(publishers[&key].len());
                    data["delivery"] = json!("unknown");
                    data["instance"] = json!("unknown");
                    if let Some(state) = &to.subscription_state {
                        data["subscription_state"] = json!(state);
                    }
                    if let Some(line) = from
                        .scope
                        .strip_prefix("event:")
                        .and_then(|s| s.parse::<u32>().ok())
                    {
                        data["channel_line"] = json!(line);
                    }
                    if let Some(at) = to.possible_unsubscribe_line {
                        data["possible_unsubscribe_line"] = json!(at);
                    }
                }
                data["subscription"] = json!({"file":dest,"line":to.line,"symbol":to.owner});
                if let Some((name, line)) = &to.handler
                    && (!to.consumer || targets.len() == 1)
                {
                    let file = to.bound.as_ref().map_or(*dest, |b| b.file.as_str());
                    data["handler"] = json!({"file":file,"line":line,"symbol":name});
                    if let Some(binding) = &to.bound {
                        data["handler_id"] = json!(binding.id);
                    }
                } else {
                    data["terminal"] = json!(true);
                }
            }
            let kind = from.kind();
            let label = format!("{} → {} → {}", from.owner, from.channel, to.owner);
            report.rows.push(
                Row::new(kind, file, from.line, label, "inferred", 1)
                    .to(dest, to.line)
                    .data(data),
            );
        }
    }
    if truncated {
        report.incomplete = true;
        report.notes.push(format!(
            "Для одного канала показано до {LIMIT} получателей."
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use architecture::{read, routes};
    use serde_json::Value;

    fn ports(file: &str, sites: &[(&str, &str)], facts: serde_json::Value) -> Vec<Port> {
        let symbols: Vec<_> = sites
            .iter()
            .enumerate()
            .map(|(i, (name, _))| json!({"kind":"method","name":name,"line":i+1,"end":i+1}))
            .collect();
        let card = serde_json::from_value(json!({
            "path": file, "language": match file.rsplit('.').next() {
                Some("cs") => "csharp", Some("js") => "javascript", Some("py") => "python", _ => "typescript",
            },
            "lines":sites.len(),"sha256":"","symbols":symbols,"facts":facts,"edges":[]
        }))
        .unwrap();
        extract(
            &card,
            &sites
                .iter()
                .map(|(_, code)| *code)
                .collect::<Vec<_>>()
                .join("\n"),
        )
    }

    fn report(files: &[(&str, &[Port])]) -> Report {
        let mut report = Report::default();
        connect(files.iter().copied(), &mut report);
        report
    }

    #[test]
    fn channel_identity_is_the_referenced_field() {
        let p = ports(
            "Worker.cs",
            &[
                (
                    "App::Worker::Wake",
                    "void Wake(int id) => _jobs.Writer.TryWrite(id);",
                ),
                (
                    "App::Worker::Run",
                    "await foreach (var id in _jobs.Reader.ReadAllAsync(ct))",
                ),
                ("App::Other::Run", "_jobs.Reader.ReadAsync();"),
                (
                    "App::Worker::Local",
                    "var _jobs = queue; _jobs.Reader.ReadAsync();",
                ),
                (
                    "App::Worker::Shadow",
                    "Log(this._jobs); _jobs.Reader.ReadAsync();",
                ),
            ],
            json!([
                {"kind":"call","line":1,"name":"ChannelWriter.TryWrite"},
                {"kind":"read","line":1,"name":"Worker._jobs","target_file":"Worker.cs","target_line":12},
                {"kind":"call","line":2,"name":"ChannelReader.ReadAllAsync"},
                {"kind":"read","line":2,"name":"Worker._jobs","target_file":"Worker.cs","target_line":12},
                {"kind":"call","line":3,"name":"ChannelReader.ReadAsync"},
                {"kind":"read","line":3,"name":"Other._jobs","target_file":"Worker.cs","target_line":20},
                {"kind":"call","line":4,"name":"ChannelReader.ReadAsync"},
                {"kind":"read","line":5,"name":"Worker._jobs","target_file":"Worker.cs","target_line":12},
                {"kind":"call","line":5,"name":"ChannelReader.ReadAsync"}
            ]),
        );
        let result = report(&[("Worker.cs", &p)]);
        assert_eq!(result.rows.len(), 1);
        let row: &Row = &result.rows[0];
        assert_eq!(
            (
                &*row.kind,
                &*row.provenance,
                row.line,
                row.to.as_ref().unwrap().line
            ),
            ("queue", "inferred", 1, 2)
        );
        assert_eq!(row.data["from"], "App::Worker::Wake");
        assert_eq!(row.data["to"], "App::Worker::Run");
        assert_eq!(row.data["value"], "id");
        assert!(row.data["channel"].as_str().unwrap().contains("_jobs"));
    }

    #[test]
    fn resolved_queue_iteration_is_a_read() {
        let p = ports(
            "Worker.cs",
            &[
                ("Worker::Enqueue", "session.Inbox.Enqueue(message);"),
                ("Worker::Drain", "foreach (var entry in session.Inbox)"),
                ("Worker::Count", "var count = session.Inbox.Count;"),
            ],
            json!([
                {"kind":"call","line":1,"name":"Queue.Enqueue"},
                {"kind":"read","line":1,"name":"Session.Inbox","target_file":"Session.cs","target_line":12},
                {"kind":"read","line":2,"name":"Session.Inbox","target_file":"Session.cs","target_line":12},
                {"kind":"read","line":3,"name":"Session.Inbox","target_file":"Session.cs","target_line":12}
            ]),
        );
        let result = report(&[("Worker.cs", &p)]);
        assert_eq!(result.rows.len(), 1);
        assert_eq!(result.rows[0].to.as_ref().unwrap().line, 2);
        assert!(p[0].current(&Paths::from(["Session.cs".to_owned()])));
        assert!(!p[0].current(&Paths::from(["Worker.cs".to_owned()])));
    }

    #[test]
    fn resolved_script_aliases_use_the_same_field_declaration() {
        let producer = ports(
            "producer.js",
            &[("Producer::run", "producer.bus.emit('start', payload);")],
            json!([{"kind":"read","line":1,"name":"producer.bus","target_file":"Feed.ts","target_line":4}]),
        );
        let feed = ports(
            "Feed.ts",
            &[
                ("Feed::listen", "this.bus.on('start', fn);"),
                ("Feed::listen", "this.bus.on('stop', fn);"),
                ("Feed::listen", "this.bus.subscribe('start', fn);"),
                ("Other::listen", "this.bus.on('start', fn);"),
                ("Feed::listen", "this.other.on('start', fn);"),
            ],
            json!([
                {"kind":"read","line":1,"name":"this.bus","target_file":"Feed.ts","target_line":4},
                {"kind":"read","line":2,"name":"this.bus","target_file":"Feed.ts","target_line":4},
                {"kind":"read","line":3,"name":"this.bus","target_file":"Feed.ts","target_line":4},
                {"kind":"read","line":4,"name":"this.bus","target_file":"Feed.ts","target_line":18},
                {"kind":"read","line":5,"name":"this.other","target_file":"Feed.ts","target_line":4}
            ]),
        );
        let result = report(&[("producer.js", &producer), ("Feed.ts", &feed)]);
        assert_eq!(result.rows.len(), 1);
        let row = &result.rows[0];
        assert_eq!(row.to.as_ref().unwrap().line, 1);
        assert!(row.data["channel"].as_str().unwrap().starts_with("bus#"));
    }

    #[test]
    fn queue_operations_do_not_cross_api_families() {
        let p = ports(
            "Worker.ts",
            &[
                ("Worker::a", "this.box.send(value);"),
                ("Worker::b", "this.box.recv();"),
                ("Worker::c", "this.box.Enqueue(value);"),
                ("Worker::d", "this.box.Dequeue();"),
                ("Worker::e", "this.box.WriteAsync(value);"),
                ("Worker::f", "this.box.ReadAsync();"),
                ("Worker::g", "this.box.TryRead(out item);"),
            ],
            json!([]),
        );
        let result = report(&[("Worker.ts", &p)]);
        let pairs = result
            .rows
            .iter()
            .map(|r| (r.line, r.to.as_ref().unwrap().line))
            .collect::<Vec<_>>();
        assert_eq!(pairs, [(1, 2), (3, 4), (5, 6), (5, 7)]);
    }

    #[test]
    fn event25_event_delivery_keeps_the_subscription_and_resolves_one_callback() {
        let feed = ports(
            "Feed.cs",
            &[
                ("Feed::Send", "Bus.Invoke(Changed, item);"),
                ("Feed::Log", "Log(Changed, item);"),
                ("Feed::Other", "Unknown.Invoke(Changed, item);"),
                ("Feed::Direct", "Changed(item);"),
            ],
            json!([
                {"kind":"event","line":1,"name":"Feed.Changed","target_file":"Feed.cs","target_line":12},
                {"kind":"event","line":2,"name":"Feed.Changed","target_file":"Feed.cs","target_line":12},
                {"kind":"event","line":3,"name":"Feed.Changed","target_file":"Feed.cs","target_line":12},
                {"kind":"event","line":4,"name":"Feed.Changed","target_file":"Feed.cs","target_line":12},
                {"kind":"call","line":1,"name":"Bus.Invoke","target_file":"Bus.cs","target_line":7,
                 "bindings":[{"input":"Changed","parameter":"callback"},{"input":"item","parameter":"arg"}]}
            ]),
        );
        let ui = ports(
            "Ui.cs",
            &[
                ("View::Setup", "feed.Changed += Changed;"),
                ("View::Changed", "render();"),
                ("Other::Changed", "render();"),
                ("View::Dispose", "feed.Changed -= Changed;"),
                ("View::Separate", "other.Changed -= Changed;"),
                ("View::Wrong", "feed.Changed -= Dispose;"),
            ],
            json!([
                {"kind":"event","line":1,"name":"Feed.Changed","target_file":"Feed.cs","target_line":12},
                {"kind":"event","line":4,"name":"Feed.Changed","target_file":"Feed.cs","target_line":12},
                {"kind":"event","line":5,"name":"Feed.Changed","target_file":"Feed.cs","target_line":12},
                {"kind":"event","line":6,"name":"Feed.Changed","target_file":"Feed.cs","target_line":12}
            ]),
        );
        let result = report(&[("Feed.cs", &feed), ("Ui.cs", &ui)]);
        assert_eq!(result.rows.len(), 2, "{feed:?} {ui:?}");
        for row in result.rows {
            assert!(matches!(row.line, 1 | 4));
            assert_eq!(row.to.unwrap().line, 1);
            assert_eq!(row.data["value"], "item");
            assert_eq!(row.data["publisher_sites"], 2);
            assert_eq!(row.data["channel_line"], 12);
            assert_eq!(row.data["delivery"], "unknown");
            assert_eq!(row.data["possible_unsubscribe_line"], 4);
            assert_eq!(
                row.data["handler"],
                json!({"file":"Ui.cs","line":2,"symbol":"View::Changed"})
            );
            assert_eq!(
                row.data["subscription"],
                json!({"file":"Ui.cs","line":1,"symbol":"View::Setup"})
            );
            assert_eq!(row.provenance, "inferred");
        }
    }

    #[test]
    fn event27_constructor_subscription_keeps_the_local_callback() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::write(
            root.join("Feed.cs"),
            "class Feed {\n public event System.Action Changed;\n public void Send(){ Changed?.Invoke(); }\n}",
        )?;
        fs::write(
            root.join("View.cs"),
            "class View {\n public View(Feed feed) {\n feed.Changed += Refresh;\n }\n void Refresh() {}\n}",
        )?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        let graph = read(serde_json::from_value(json!({
            "project_path":root,"kind":"event","level":"symbol"
        }))?)?;
        let data = &graph["rows"][0]["data"];
        assert_eq!(data["subscription"]["symbol"], "View::View", "{graph}");
        assert_eq!(data["handler"]["symbol"], "View::Refresh", "{graph}");
        Ok(())
    }

    #[test]
    fn event27_explicit_this_does_not_hide_unsubscription() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::write(
            root.join("Feed.cs"),
            "class Feed {\n public event System.Action Changed;\n public void Send(){ Changed?.Invoke(); }\n}",
        )?;
        fs::write(
            root.join("View.cs"),
            "class View {\n public void Refresh() {}\n}",
        )?;
        fs::write(
            root.join("Wire.cs"),
            "class Wire {\n Feed feed = new(); View view = new();\n void Setup(){\n feed.Changed += view.Refresh;\n this.feed.Changed -= this.view.Refresh;\n }\n}",
        )?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        let graph = read(serde_json::from_value(
            json!({"project_path":root,"kind":"event","level":"symbol"}),
        )?)?;
        assert_eq!(
            graph["rows"][0]["data"]["subscription_state"], "removal_follows",
            "{graph}"
        );
        Ok(())
    }

    #[test]
    fn event27_wiring_resolves_the_method_group_across_files_and_tracks_removal() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::write(
            root.join("Feed.cs"),
            "class Feed {\n public event System.Action Changed;\n public void Send(){ Changed?.Invoke(); }\n}",
        )?;
        let view = "class View {\n public void Refresh(int i) {}\n public void Refresh() {}\n}";
        fs::write(root.join("View.cs"), view)?;
        let add = "feed.Changed += view.Refresh;";
        let remove = "feed.Changed -= view.Refresh;";
        let wire = |body: &str| {
            fs::write(
                root.join("Wire.cs"),
                format!(
                    "class Wire {{\n void Refresh() {{}}\n void Attach(Feed feed, Feed other, View view, View second) {{\n {body}\n }}\n}}"
                ),
            )
        };
        wire(add)?;
        let mut engine = index::Engine::open(root)?;
        engine.refresh(root, &Paths::new())?;
        let event = || -> Result<Value> {
            let graph = read(serde_json::from_value(json!({
                "project_path":root,"kind":"event","level":"symbol"
            }))?)?;
            assert_eq!(graph["total"], 1, "{graph}");
            Ok(graph["rows"][0].clone())
        };
        let row = event()?;
        assert_eq!(row["data"]["subscription"]["file"], "Wire.cs");
        let scoped = read(serde_json::from_value(
            json!({"project_path":root,"kind":"event","level":"symbol","path":"Wire.cs"}),
        )?)?;
        assert_eq!(scoped["total"], 1, "{scoped}");
        assert_eq!(
            row["data"]["handler"],
            json!({"file":"View.cs","symbol":"View::Refresh","line":3}),
            "{row}"
        );
        assert_eq!(row["to"]["file"], "View.cs");
        assert_eq!(row["to"]["line"], 3);
        assert_eq!(row["data"]["delivery"], "unknown");
        assert_eq!(row["data"]["instance"], "unknown");
        for (body, state) in [
            (format!("{add}\n {remove}"), "removal_follows"),
            (format!("{remove}\n {add}"), "removal_precedes"),
            (
                format!("{add}\n other.Changed -= view.Refresh;"),
                "subscription_only",
            ),
            (
                format!("{add}\n feed.Changed -= second.Refresh;"),
                "subscription_only",
            ),
        ] {
            wire(&body)?;
            engine.refresh(root, &Paths::from(["Wire.cs".into()]))?;
            let data = &event()?["data"];
            assert_eq!(data["subscription_state"], state, "{body} {data}");
            assert_eq!(data["delivery"], "unknown");
        }
        fs::write(root.join("View.cs"), format!("\n{view}"))?;
        let stale = read(serde_json::from_value(
            json!({"project_path":root,"kind":"event","level":"symbol"}),
        )?)?;
        assert!(stale["rows"][0]["data"]["handler"].is_null());
        engine.refresh(root, &Paths::from(["View.cs".into()]))?;
        assert_eq!(event()?["data"]["handler"]["line"], 4);
        fs::write(
            root.join("View.cs"),
            view.replace("void Refresh()", "void Rename()"),
        )?;
        engine.refresh(root, &Paths::from(["View.cs".into()]))?;
        assert_eq!(event()?["data"]["terminal"], true);
        Ok(())
    }

    #[test]
    fn razor_event_follows_the_component_method_unless_shadowed() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::write(
            root.join("Signal.cs"),
            r#"public class Signal {
    public event System.Action Changed;
    public void Raise() { Changed?.Invoke(); }
}"#,
        )?;
        let page = r#"@inject Signal Source
@code {
    void Attach() { Source.Changed += Changed; }
    void Changed() { Render(); }
    void Render() {}
    void Local() {
        System.Action Refresh = Render;
        Source.Changed += Refresh;
    }
    void Param(System.Action Refresh) { Source.Changed += Refresh; }
    void AttachMany(System.Action[] items) {
        foreach (var Refresh in items) Source.Changed += Refresh;
    }
    void Refresh() {}
}"#;
        let path = root.join("Panel.razor");
        fs::write(&path, page)?;
        let mut engine = index::Engine::open(root)?;
        engine.refresh(root, &Paths::new())?;
        let events = || -> Result<Value> {
            Ok(read(serde_json::from_value(json!({
                "project_path":root,"kind":"event","level":"symbol"
            }))?)?)
        };
        let graph = events()?;
        assert_eq!(graph["total"], 4, "{graph}");
        for row in graph["rows"].as_array().unwrap() {
            assert_eq!(row["provenance"], "inferred");
            let data = &row["data"];
            if data["subscription"]["line"] == 3 {
                assert_eq!(
                    data["handler"],
                    json!({"file":"Panel.razor","line":4,"symbol":"Panel::Changed"})
                );
            } else {
                assert_eq!(data["terminal"], true, "{row}");
            }
        }
        let trace = routes::trace(serde_json::from_value(json!({
            "project_path":root,"file":"Signal.cs","symbol":"Raise","include_inferred":true
        }))?)?;
        assert!(
            trace["rows"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["label"].as_str().unwrap().ends_with("Render")),
            "{trace}"
        );
        fs::write(&path, page.replace("+= Changed;", "+= Refresh;"))?;
        let stale = events()?;
        assert_eq!(stale["total"], 0);
        assert_eq!(stale["incomplete"], true);
        engine.refresh(root, &Paths::from(["Panel.razor".into()]))?;
        let updated = events()?;
        let targets: Vec<_> = updated["rows"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|r| r["data"]["handler"]["symbol"].as_str())
            .collect();
        assert_eq!(targets, ["Panel::Refresh"], "{updated}");
        Ok(())
    }

    #[test]
    fn multiline_subscriptions_require_an_exact_topic_and_local_receiver() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::write(
            root.join("feed.py"),
            r#"class Feed:
    def send(self):
        self.bus.publish('ready', item)
    def attach(self):
        self.bus.subscribe('ready',
            self.display)
        self.bus.subscribe('ready',
            other.display)
        self.bus.subscribe('other', self.display)
        self.another.subscribe('ready', self.display)
    def display(self, item): pass
"#,
        )?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        let graph = read(serde_json::from_value(json!({
            "project_path":root,"kind":"event","level":"symbol"
        }))?)?;
        assert_eq!(graph["total"], 2, "{graph}");
        let mut rows = graph["rows"].as_array().unwrap().iter().collect::<Vec<_>>();
        rows.sort_by_key(|r| r["data"]["subscription"]["line"].as_u64());
        assert_eq!(rows[0]["data"]["handler"]["line"], 11, "{graph}");
        assert_eq!(rows[1]["data"]["terminal"], true);
        Ok(())
    }

    #[test]
    fn callback_local_alias_hides_a_global_handler_in_all_registrations() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let source = r#"function run() {}
class Worker {
    setup() {
        const run = other.run;
        api.registerTool('job', run);
        app.get('/job', run);
        this.queue.consume(run);
        this.bus.once('job', run);
        api.registerTool('member', this.run);
    }
    ordinary() { api.registerTool('global', run); }
    run() {}
}"#;
        fs::write(root.join("worker.js"), source)?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        let tools = tool_links(root)?;
        let (_, http) = http_links(root)?;
        let listeners = extract(&view::current(root, "worker.js").unwrap(), source);
        assert_eq!(http.len(), 1);
        assert_eq!(http[0].data["terminal"], true);
        assert_eq!(listeners.len(), 2);
        assert_eq!(
            [
                tools.iter().any(|r| r.line == 5),
                http.iter().any(|r| r.label == "run"),
                listeners[0].handler.is_some(),
                listeners[1].handler.is_some()
            ],
            [false; 4],
            "{tools:?} {http:?} {listeners:?}"
        );
        assert!(tools.iter().any(|r| r.data["to"] == "Worker::run"));
        assert!(tools.iter().any(|r| r.data["to"] == "run"));
        Ok(())
    }

    #[test]
    fn callback_parameters_shadow_bare_handlers_but_not_explicit_members() {
        for (file, language, signature, code) in [
            (
                "Ui.cs",
                "csharp",
                "(feed, Refresh)",
                "feed.Changed += Refresh;\nfeed.Changed += this.Refresh;",
            ),
            (
                "Ui.js",
                "javascript",
                "(feed, Refresh)",
                "this.bus.on('news', Refresh);\nthis.bus.on('news', this.Refresh);",
            ),
            (
                "Ui.ts",
                "typescript",
                "(feed: Feed, Refresh: () => void)",
                "this.bus.on('news', Refresh);\nthis.bus.on('news', this.Refresh);",
            ),
        ] {
            let card = serde_json::from_value(json!({
                "path":file,"language":language,"lines":4,"sha256":"","edges":[],
                "symbols":[{"kind":"method","name":"Ui::Bind","line":1,"end":2,"signature":signature},
                    {"kind":"method","name":"Ui::Refresh","line":3,"end":3},
                    {"kind":"function","name":"Refresh","line":4,"end":4}],
                "facts":[{"kind":"event","line":1,"name":"Feed.Changed","target_file":"Feed.cs","target_line":12},
                    {"kind":"event","line":2,"name":"Feed.Changed","target_file":"Feed.cs","target_line":12}]
            })).unwrap();
            let subscriptions = extract(&card, code);
            assert_eq!(subscriptions.len(), 2, "{file}");
            assert_eq!(subscriptions[0].handler, None, "{file}");
            assert_eq!(
                subscriptions[1].handler,
                Some(("Ui::Refresh".into(), 3)),
                "{file}"
            );
        }
    }

    #[test]
    fn named_handlers_are_scoped_and_ambiguous_callbacks_stay_terminal() {
        let listeners = ports(
            "app.ts",
            &[
                ("Pane::start", "this.bus.emit('news', item);"),
                ("Pane::attach", "this.bus.on('news', this.refresh);"),
                (
                    "Pane::attach",
                    "this.bus.on('news', this.refresh.bind(this));",
                ),
                ("Pane::attach", "this.bus.on('news', this.overload);"),
                ("Pane::attach", "this.bus.on('news', other.refresh);"),
                ("Pane::attach", "this.bus.on('news', () => this.refresh());"),
                ("Pane::attach", "this.bus.on('news', this.refresh());"),
                ("Pane::attach", "this.bus.on('news', refresh);"),
                ("Pane::refresh", "paint();"),
                ("Other::refresh", "paint();"),
                ("Pane::overload", "paint();"),
                ("Pane::overload", "paint(value);"),
            ],
            json!([]),
        );
        let result = report(&[("app.ts", &listeners)]);
        assert_eq!(result.rows.len(), 7);
        for row in result.rows {
            match row.to.unwrap().line {
                2 | 3 => assert_eq!(
                    row.data["handler"],
                    json!({"file":"app.ts","line":9,"symbol":"Pane::refresh"})
                ),
                _ => assert!(row.data.get("handler").is_none()),
            }
        }
    }

    #[test]
    fn no_payload_event_wrappers_require_a_resolved_first_binding() {
        let feed = ports(
            "Feed.cs",
            &[
                ("Feed::Notify", "Dispatcher.Invoke(Done);"),
                ("Feed::Notify", "Invoke(Done);"),
                ("Feed::Notify", "Log(Done);"),
                ("Feed::Notify", "Dispatcher.Invoke(SomeOther, Done);"),
                ("Feed::Notify", "Dispatcher.Invoke(Done);"),
                ("Feed::Notify", "Dispatcher.Invoke(Done);"),
                ("Feed::Listen", "Done += Refresh;"),
                ("Feed::Refresh", "paint();"),
            ],
            {
                let mut facts=(1..=7).map(|line|json!({"line":line,"kind":"event","name":"Feed.Done","target_file":"Feed.cs","target_line":12})).collect::<Vec<_>>();
                for line in 1..=5 {
                    let name = if line == 3 { "Log" } else { "Invoke" };
                    let arg = if line == 4 { "SomeOther" } else { "Done" };
                    facts.push(
                        json!({"line":line,"kind":"call","name":format!("Dispatcher.{name}"),
                        "target_file":"Dispatcher.cs","target_line":if line==5 {0}else{7},
                        "bindings":[{"input":arg,"parameter":"callback"}]}),
                    );
                }
                json!(facts)
            },
        );
        let result = report(&[("Feed.cs", &feed)]);
        assert_eq!(
            result.rows.iter().map(|r| r.line).collect::<Vec<_>>(),
            [1, 2]
        );
        assert!(
            result
                .rows
                .iter()
                .all(|r| r.data["value"].is_null() && r.data["handler"]["line"] == 8)
        );
    }

    #[test]
    fn python_method_callback_is_scoped_to_its_local_class() {
        let ports = ports(
            "tasks.py",
            &[
                ("Inbox::publish", "self.queue.publish('ready', task)"),
                (
                    "Inbox::listen",
                    "self.queue.subscribe('ready', self.process)",
                ),
                ("Inbox::process", "pass"),
                ("Other::process", "pass"),
            ],
            json!([]),
        );
        let result = report(&[("tasks.py", &ports)]);
        assert_eq!(result.rows.len(), 1);
        assert_eq!(
            result.rows[0].data["handler"],
            json!({"file":"tasks.py","line":3,"symbol":"Inbox::process"})
        );
    }

    #[test]
    fn same_event_declaration_across_files_only() {
        let emit = ports(
            "Send.cs",
            &[("Feed::Push", "Changed?.Invoke(value);")],
            json!([
                {"kind":"event","line":1,"name":"Feed.Changed","target_file":"Send.cs","target_line":10}
            ]),
        );
        let listen = ports(
            "Ui.cs",
            &[
                ("Ui::Setup", "feed.Changed += Refresh;"),
                ("Ui::Dispose", "feed.Changed -= Refresh;"),
                ("Ui::Setup", "other.Changed += Refresh;"),
            ],
            json!([
                {"kind":"event","line":1,"name":"Feed.Changed","target_file":"Send.cs","target_line":10},
                {"kind":"event","line":2,"name":"Feed.Changed","target_file":"Send.cs","target_line":10},
                {"kind":"event","line":3,"name":"Other.Changed","target_file":"Other.cs","target_line":10}
            ]),
        );
        let result = report(&[("Send.cs", &emit), ("Ui.cs", &listen)]);
        assert_eq!(result.rows.len(), 1);
        let row = &result.rows[0];
        assert_eq!(row.kind, "event");
        assert_eq!(row.to.as_ref().unwrap().file, "Ui.cs");
        assert_eq!(row.to.as_ref().unwrap().line, 1);
        assert_eq!(row.data["to"], "Ui::Setup");
    }

    #[test]
    fn match_exact_topics_and_scopes_without_payloads_or_comments() {
        let p = ports(
            "Feed.ts",
            &[
                ("Feed::push", "this.bus.emit('ready', item);"),
                ("Feed::listen", "this.bus.on('ready', f);"),
                ("Feed::listen", "this.bus.on('other', f);"),
                ("Feed::listen", "this.other.on('ready', f);"),
                ("Other::listen", "this.bus.on('ready', f);"),
                ("Feed::listen", "// this.bus.on('ready', f);"),
                ("Feed::push", "this.bus.publish('jobs', 'secret');"),
                ("Feed::listen", "this.bus.subscribe('jobs', f);"),
                ("Feed::push", "bus.emit('ready', item);"),
                ("Feed::listen", "bus.on('ready', f);"),
                ("Feed::push", "this.bus.emit(topic, item);"),
                ("Feed::listen", "this.bus.on(topic, f);"),
                ("Feed::push", "const demo = \"this.bus.emit('ready', x)\";"),
                ("Feed::listen", "/*"),
                ("Feed::listen", "this.bus.on('ready', f);"),
                ("Feed::listen", "*/"),
                ("Feed::listen", "this.bus.subscribe('ready', f);"),
                ("Feed::listen", "this.bus.on('jobs', f);"),
            ],
            json!([]),
        );
        let other = ports(
            "Other.ts",
            &[("Feed::listen", "this.bus.on('ready', f);")],
            json!([]),
        );
        let result = report(&[("Feed.ts", &p), ("Other.ts", &other)]);
        assert_eq!(result.rows.len(), 2);
        assert!(
            result.rows.iter().any(|r| r.line == 1
                && r.to.as_ref().unwrap().line == 2
                && r.data["value"] == "item")
        );
        assert!(result.rows.iter().any(|r| r.line == 7
            && r.to.as_ref().unwrap().line == 8
            && r.data.get("value").is_none()));
        assert!(!serde_json::to_string(&p).unwrap().contains("secret"));
        assert!(!format!("{:?}", result.rows).contains("secret"));
    }

    #[test]
    fn utf8_quoted_topics_are_scoped_by_type_and_file() {
        let p = ports(
            "проект/Лента.ts",
            &[
                ("Лента::Отправить", "this.канал.emit('готово', запись);"),
                ("Лента::Слушать", "this.канал.on(\"готово\", f);"),
                ("Лента::Слушать", "this.канал.on('другое', f);"),
                ("Лента::Слушать", "this.канал.on('готово' + key, f);"),
            ],
            json!([]),
        );
        assert!(
            p.iter()
                .all(|p| p.current(&Paths::from(["проект/Лента.ts".into()])))
        );
        let result = report(&[("проект/Лента.ts", &p)]);
        assert_eq!(result.rows.len(), 1);
        assert_eq!(result.rows[0].data["value"], "запись");
    }

    #[test]
    fn ambiguous_fanout_is_bounded_and_reported() {
        let mut sites = vec![("Feed::push", "this.bus.emit('ready', item);")];
        sites.extend([("Feed::listen", "this.bus.on('ready', f);"); 9]);
        let p = ports("Feed.ts", &sites, json!([]));
        let result = report(&[("Feed.ts", &p)]);
        assert!(result.incomplete);
        assert!(!result.notes.is_empty());
        assert!(result.rows.len() <= 8);
    }
}
