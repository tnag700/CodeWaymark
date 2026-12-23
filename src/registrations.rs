//! Resolve tool names against the current projection, including constants
//! declared in another file. Only digests of literal keys enter the index.
use super::*;

#[derive(Default, Serialize, Deserialize)]
pub(in super::super) struct Registrations {
    constants: Vec<(u32, String, String)>,
    tools: Vec<Tool>,
}

impl Registrations {
    pub(in super::super) fn is_empty(&self) -> bool {
        self.constants.is_empty() && self.tools.is_empty()
    }
}

#[derive(Serialize, Deserialize)]
struct Tool {
    owner: String,
    line: u32,
    key: Key,
    handler: Option<(String, u32)>,
}

#[derive(Serialize, Deserialize)]
enum Key {
    Literal(String),
    Constant(Endpoint),
}

pub(crate) fn tool_channel(name: &str) -> String {
    channel("tool", "", name)
}

fn unique<T>(mut candidates: impl Iterator<Item = T>) -> Option<T> {
    let first = candidates.next()?;
    candidates.next().is_none().then_some(first)
}

fn literal_key(token: &str) -> Option<Key> {
    let key = literal(token)?;
    (!key.is_empty()
        && key
            .chars()
            .all(|c| c.is_alphanumeric() || "_-.".contains(c)))
    .then(|| Key::Literal(tool_channel(key)))
}

fn assignment(card: &Card, write: &Fact, tokens: &[&str]) -> Option<Key> {
    if let ["Name", "=", value, "," | "}", ..] = tokens {
        return literal_key(value);
    }
    let [binding] = write.bindings.as_slice() else {
        return None;
    };
    let ["Name", "=", class, ".", field, "," | "}", ..] = tokens else {
        return None;
    };
    if binding.parameter != "write" || binding.input != format!("{class}.{field}") {
        return None;
    }
    let read = unique(card.facts.iter().filter(|f| {
        f.kind == "read"
            && f.owner == write.owner
            && f.line == write.line
            && f.name == binding.input
    }))?;
    Some(Key::Constant(Endpoint {
        file: read.target_file.clone(),
        line: read.target_line,
        name: read.name.clone(),
    }))
}

fn definition(card: &Card, write: &Fact, tokens: &[&str], lines: &[u32]) -> Option<Tool> {
    let owner = unique(card.symbols.iter().filter(|s| {
        s.kind == "property"
            && view::short(&s.name) == write.owner
            && (s.line..=s.end).contains(&write.line)
    }))?;
    let (class, _) = owner.name.rsplit_once("::")?;
    let handler = unique(card.symbols.iter().filter(|s| {
        s.kind == "method" && matches!(s.name.rsplit_once("::"), Some((scope, "ExecuteAsync" | "Execute")) if scope == class)
    }));
    let start = lines.partition_point(|&line| line < write.line);
    let site = unique(
        (start..lines.len())
            .take_while(|&i| lines[i] == write.line)
            .filter(|&i| tokens[i..].starts_with(&["Name", "="])),
    )?;
    Some(Tool {
        owner: owner.name.clone(),
        line: write.line,
        key: assignment(card, write, &tokens[site..])?,
        handler: handler.map(|s| (s.name.clone(), s.line)),
    })
}

pub(super) fn extract(
    card: &Card,
    locals: &bridges::Locals,
    tokens: &[&str],
    lines: &[u32],
    owners: &[Option<&Symbol>],
) -> Registrations {
    let mut result = Registrations::default();
    for (i, &name) in tokens.iter().enumerate() {
        if matches!(name, "registerTool" | "register_tool" | "RegisterTool")
            && let ["(", token, ",", args @ ..] = &tokens[i + 1..]
            && let Some(key) = literal_key(token)
        {
            let line = lines[i];
            let owner = owners[line as usize];
            let callback = match args {
                ["this" | "self", ".", name, ")", ..] => {
                    bridges::handler(card, locals, owner, name, true)
                }
                [name, ")", ..] => bridges::handler(card, locals, owner, name, false),
                _ => None,
            };
            result.tools.push(Tool {
                owner: owner.map_or_else(|| "<module>".into(), |s| s.name.clone()),
                line,
                key,
                handler: callback.map(|s| (s.name.clone(), s.line)),
            });
        }
    }
    if card.language != "csharp" {
        return result;
    }
    for (i, window) in tokens.windows(6).enumerate() {
        if let ["const", "string", name, "=", value, ";"] = window
            && let Some(Key::Literal(channel)) = literal_key(value)
            && let Some(symbol) = unique(card.symbols.iter().filter(|s| {
                s.kind == "field" && s.line == lines[i + 2] && view::short(&s.name) == *name
            }))
            && let Some((class, _)) = symbol.name.rsplit_once("::")
        {
            result.constants.push((
                symbol.line,
                format!("{}.{name}", view::short(class)),
                channel,
            ));
        }
    }
    for write in &card.facts {
        if write.kind == "write"
            && write.name == "ToolDefinition.Name"
            && let Some(t) = definition(card, write, tokens, lines)
        {
            result.tools.push(t);
        }
    }
    result
}

fn resolved<'a>(graph: &'a Snapshot, key: &'a Key) -> Option<&'a str> {
    match key {
        Key::Literal(channel) => Some(channel),
        Key::Constant(key) => {
            let decl = graph.files.get(key.file.as_str())?;
            let (_, _, channel) = unique(
                decl.registrations
                    .constants
                    .iter()
                    .filter(|(line, name, _)| *line == key.line && *name == key.name),
            )?;
            Some(channel)
        }
    }
}

pub(in super::super) fn tools(graph: &Snapshot, prefix: &str, report: &mut Report) {
    let mut by_channel = BTreeMap::<_, Vec<_>>::new();
    let mut callers = BTreeMap::<_, Vec<_>>::new();
    for (&file, entry) in &graph.files {
        for port in entry
            .transports
            .iter()
            .filter(|p| p.kind == "tool" && p.current(graph))
        {
            callers
                .entry(port.channel.as_str())
                .or_default()
                .push((file, port));
        }
        for tool in &entry.registrations.tools {
            if let Some(channel) = resolved(graph, &tool.key) {
                by_channel.entry(channel).or_default().push((file, tool));
            }
        }
    }
    for (channel, items) in by_channel {
        for &(file, tool) in &items {
            let Some((handler, line)) = &tool.handler else {
                continue;
            };
            let mut data = json!({"to":handler,"channel":channel,"alternatives":items.len(),
                "subscription":{"file":file,"line":tool.line,"symbol":tool.owner},
                "handler":{"file":file,"line":line,"symbol":handler}});
            if let Key::Constant(key) = &tool.key {
                data["constant"] = json!({"file":key.file,"line":key.line,"symbol":key.name});
            }
            let calls = callers
                .get(channel)
                .filter(|_| items.len() == 1)
                .into_iter()
                .flatten()
                .map(|&(file, p)| (file, p.line, &p.owner, false));
            for (source, at, owner, registration) in
                std::iter::once((file, tool.line, &tool.owner, true)).chain(calls)
            {
                if !scoped(source, prefix) && !scoped(file, prefix) {
                    continue;
                }
                if report.rows.len() >= 10_000 {
                    report.incomplete = true;
                    report
                        .notes
                        .push("Достигнут предел регистраций инструментов.".into());
                    return;
                }
                data["from"] = json!(owner);
                data["registration"] = json!(registration);
                report.rows.push(
                    Row::new(
                        "tool",
                        source,
                        at,
                        format!("{owner} → {handler}"),
                        "inferred",
                        1,
                    )
                    .to(file, *line)
                    .data(data.clone()),
                );
            }
        }
    }
}

#[cfg(test)]
pub(crate) fn tool_links(root: &Path) -> std::result::Result<Vec<Row>, String> {
    super::super::audit_links(root, false, true, false)?
        .tools
        .ok_or("Индекс инструментов недоступен".into())
}
