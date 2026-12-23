//! Conservative source-local evidence. Literal endpoint keys never leave this module.
use super::*;
use std::cell::OnceCell;
use tree_sitter::{Node, Tree};
#[path = "registrations.rs"]
mod registrations;
#[path = "response_fields.rs"]
mod response_fields;
pub(crate) use registrations::tool_channel;
#[cfg(test)]
pub(crate) use registrations::tool_links;
pub(super) use registrations::{Registrations, tools};
pub(super) use response_fields::response_candidate;

#[derive(Serialize, Deserialize)]
pub(super) struct Port {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    callback: Option<Box<Callback>>,
    pub(super) kind: String,
    channel: String,
    pub(super) owner: String,
    pub(super) line: u32,
    pub(super) send: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    verb: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) terminal: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    unresolved: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) registration: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    site: Option<String>,
}

impl Port {
    pub(super) fn current(&self, graph: &Snapshot) -> bool {
        self.callback
            .as_deref()
            .is_none_or(|c| callbacks::current(c, graph))
    }
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct State {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub callback: Option<Box<Callback>>,
    pub owner: String,
    pub operation: String,
    pub state: String,
    pub line: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub declaration: Option<Declaration>,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct Declaration {
    file: String,
    line: u32,
}

impl State {
    pub(super) fn current(&self, graph: &Snapshot) -> bool {
        self.callback
            .as_deref()
            .is_none_or(|c| callbacks::current(c, graph))
            && self
                .declaration
                .as_ref()
                .is_none_or(|d| graph.files.contains_key(d.file.as_str()))
    }

    pub(super) fn row(&self, file: &str) -> Row {
        Row::new(
            "state",
            file,
            self.line,
            format!("{} → {} ({})", self.owner, self.state, self.operation),
            "inferred",
            0,
        )
        .data(json!(self))
    }
}

// Split once per changed source. Keep literal arguments atomic and ignore comments.
fn words(source: &str, python: bool) -> (Vec<&str>, Vec<u32>) {
    let (mut text, mut lines) = (Vec::new(), Vec::new());
    let mut block: Option<&str> = None;
    for (line, mut rest) in source.lines().enumerate() {
        while !rest.is_empty() {
            if let Some(end) = block {
                let Some((_, tail)) = rest.split_once(end) else {
                    break;
                };
                block = None;
                rest = tail;
                continue;
            }
            rest = rest.trim_start();
            if rest.starts_with("//") || (python && rest.starts_with('#')) {
                break;
            }
            if let Some(tail) = rest.strip_prefix("/*") {
                block = Some("*/");
                rest = tail;
                continue;
            }
            if let Some(mark) = ["\"\"\"", "'''", "`"]
                .into_iter()
                .find(|q| rest.starts_with(q))
            {
                block = Some(mark);
                rest = &rest[mark.len()..];
                continue;
            }
            let Some(first) = rest.chars().next() else {
                break;
            };
            let n = if matches!(first, '"' | '\'') {
                let mut escaped = false;
                let end = rest[1..].find(|c| {
                    let done = c == first && !escaped;
                    escaped = c == '\\' && !escaped;
                    done
                });
                end.map_or(rest.len(), |i| i + 2)
            } else if first.is_alphanumeric() || first == '_' {
                rest.find(|c: char| !c.is_alphanumeric() && c != '_')
                    .unwrap_or(rest.len())
            } else if !python && (rest.starts_with("++") || rest.starts_with("--")) {
                2
            } else {
                first.len_utf8()
            };
            text.push(&rest[..n]);
            lines.push(line as u32 + 1);
            rest = &rest[n..];
        }
    }
    (text, lines)
}

fn literal(word: &str) -> Option<&str> {
    let quote = word.chars().next().filter(|q| matches!(q, '\'' | '"'))?;
    word.strip_prefix(quote)?.strip_suffix(quote)
}

fn verb(name: &str) -> Option<&'static str> {
    match name {
        "get" => Some("GET"),
        "post" => Some("POST"),
        "put" => Some("PUT"),
        "patch" => Some("PATCH"),
        "delete" => Some("DELETE"),
        "head" => Some("HEAD"),
        _ => None,
    }
}

fn action(method: &str) -> Option<&'static str> {
    match method {
        "add" | "append" | "push" | "insert" | "create" | "tryadd" | "enqueue" => Some("create"),
        "get" | "getitem" | "read" | "load" | "find" | "trygetvalue" | "containskey" => {
            Some("read")
        }
        "put" | "set" | "setitem" | "write" | "save" | "update" | "replace" => Some("update"),
        "clear" | "remove" | "removeitem" | "removeat" | "removerange" | "tryremove" | "delete"
        | "pop" | "dequeue" => Some("delete"),
        _ => None,
    }
}

fn write(owner: &Symbol) -> &'static str {
    if owner.kind == "constructor" || matches!(view::short(&owner.name), "__init__" | "constructor")
    {
        "create"
    } else {
        "update"
    }
}

fn field(before: &[&str], after: &[&str], owner: &Symbol) -> Option<&'static str> {
    if matches!(before.last(), Some(&"del" | &"delete")) {
        return Some("delete");
    }
    let mut rest = after;
    if after.first() == Some(&"[") {
        let mut depth = 0;
        let end = after.iter().take(12).position(|word| {
            match *word {
                "[" => depth += 1,
                "]" => depth -= 1,
                _ => {}
            }
            depth == 0
        })?;
        rest = &after[end + 1..];
        // A method called on an element does not mutate the collection itself.
        if rest.first() == Some(&".") {
            return Some("read");
        }
    }
    match rest {
        ["(", ..] => None,
        [".", method, "(", ..] => action(&method.to_ascii_lowercase()),
        ["=", "=" | ">", ..] => Some("read"),
        ["=", ..] => Some(write(owner)),
        ["+" | "-" | "*" | "/", "=", ..] | ["++" | "--", ..] => Some("update"),
        _ => Some("read"),
    }
}

// Tokens are slices of the original source. Roslyn spans count UTF-16 units.
fn token_at(tokens: &[&str], source: &str, byte: usize) -> usize {
    tokens.partition_point(|t| (t.as_ptr() as usize - source.as_ptr() as usize) < byte)
}

fn callback_tokens(
    card: &Card,
    source: &str,
    tokens: &[&str],
    lines: &[u32],
    offsets: &OnceCell<crate::syntax::Offsets>,
) -> Vec<bool> {
    let mut masked = vec![false; tokens.len()];
    let mut seen = BTreeSet::new();
    for f in card
        .facts
        .iter()
        .filter(|f| card.analyzer == "Roslyn" && f.closure.is_some())
    {
        if let Some(site) = &f.callback {
            let offsets = offsets.get_or_init(|| crate::syntax::Offsets::new(source));
            let [lo, hi] = site.span.map(|p| offsets.byte(p));
            if lo < hi && source.get(lo..hi).is_some() {
                if seen.insert(site.span) {
                    masked[token_at(tokens, source, lo)..token_at(tokens, source, hi)].fill(true);
                }
                continue;
            }
        }
        // Legacy facts have no trustworthy end position.
        masked[lines.partition_point(|&n| n < f.line)..lines.partition_point(|&n| n <= f.line)]
            .fill(true);
    }
    masked
}

// Roslyn reports an indexed write as a read of its receiver. Recover the
// operation only at that exact token so a sibling lambda cannot supply it.
fn callback_mutation(
    fact: &Fact,
    owner: &Symbol,
    source: &str,
    tokens: &[&str],
    offsets: &crate::syntax::Offsets,
) -> Option<&'static str> {
    let [lo, hi] = fact.span?.map(|p| offsets.byte(p));
    let i = token_at(tokens, source, lo);
    let name = source.get(lo..hi)?;
    if !std::ptr::eq(*tokens.get(i)?, name) || fact.name.rsplit('.').next()? != name {
        return None;
    }
    let after = &tokens[i + 1..];
    if !matches!(after, [".", _, "(", ..] | ["[", ..]) {
        return None;
    }
    field(&tokens[..i], after, owner).filter(|op| *op != "read")
}

pub(super) fn extract(card: &Card, source: &str) -> (Vec<Port>, Vec<State>, Registrations) {
    let mut ports = vec![];
    let mut states = vec![];
    let methods: Vec<_> = card
        .symbols
        .iter()
        .filter(|s| matches!(s.kind.as_str(), "method" | "function" | "constructor"))
        .collect();
    let syntax = OnceCell::new();
    let locals = bridges::Locals::new(source);
    let (tokens, lines) = words(source, card.language == "python");
    let mut owners = vec![None; lines.last().copied().unwrap_or(0) as usize + 1];
    for &method in &methods {
        let end = owners.len().min(method.end as usize + 1);
        if let Some(span) = owners.get_mut(method.line as usize..end) {
            span.fill(Some(method));
        }
    }
    let mut record =
        |owner: &Symbol, line, state: String, operation: &str, resolved: Option<&Fact>| {
            states.push(State {
                callback: resolved.and_then(callbacks::bound).cloned().map(Box::new),
                declaration: resolved
                    .filter(|f| f.kind != "storage")
                    .map(|f| Declaration {
                        file: f.target_file.clone(),
                        line: f.target_line,
                    }),
                line,
                state,
                operation: operation.into(),
                owner: owner.name.clone(),
            });
        };
    // Resolved fields include implicit receivers, e.g. C#'s _cache.
    let mut fields = BTreeMap::<_, Option<&Fact>>::new();
    let offsets = OnceCell::new();
    let masked = callback_tokens(card, source, &tokens, &lines, &offsets);
    for f in &card.facts {
        let Some(Some(owner)) = owners.get(f.line as usize) else {
            continue;
        };
        let owner = if card.analyzer == "Roslyn" && f.closure.is_some() {
            let Some(site) = callbacks::bound(f) else {
                continue;
            };
            let Some(symbol) = methods
                .iter()
                .find(|s| s.line == site.declaration && s.name == site.owner)
            else {
                continue;
            };
            symbol
        } else if view::short(&owner.name) == f.owner {
            owner
        } else {
            continue;
        };
        if !f.name.split('.').all(identifier) {
            continue;
        }
        if f.kind == "storage"
            && let Some((store, method)) = f.name.rsplit_once('.')
            && let Some(op) = action(&method.to_ascii_lowercase())
            && !locals.shadows(&card.language, owner, store)
        {
            record(owner, f.line, store.into(), op, Some(f));
        }
        // A subscription is not an update to a field, even with explicit this.
        if f.kind == "event"
            && f.target_line > 0
            && let Some((_, name)) = f.name.rsplit_once('.')
        {
            fields.insert((f.line, name), None);
        }
        if matches!(f.kind.as_str(), "read" | "write")
            && !f.target_file.is_empty()
            && f.target_line > 0
            && !f.name.starts_with("this.")
        {
            if card.analyzer == "Roslyn" && f.closure.is_some() {
                if f.kind == "read"
                    && let Some(offsets) = offsets.get()
                    && let Some(op) = callback_mutation(f, owner, source, &tokens, offsets)
                {
                    record(owner, f.line, f.name.clone(), op, Some(f));
                }
            } else if let Some((_, name)) = f.name.rsplit_once('.') {
                fields
                    .entry((f.line, name))
                    .and_modify(|entry| {
                        *entry = entry.filter(|prior| {
                            prior.target_file == f.target_file && prior.target_line == f.target_line
                        });
                    })
                    .or_insert(Some(f));
            }
            record(
                owner,
                f.line,
                f.name.clone(),
                if f.kind == "read" {
                    "read"
                } else {
                    write(owner)
                },
                Some(f),
            );
        }
    }
    let port_calls = OnceCell::new();
    for (i, &word) in tokens.iter().enumerate() {
        let line = lines[i];
        let owner = owners[line as usize];
        let before = &tokens[..i];
        let after = &tokens[i + 1..];
        if matches!(after, ["(", arg, "," | ")", ..] if literal(arg).is_some())
            && let Some(mut port) = endpoint(
                before,
                word,
                &after[1..],
                line,
                owner,
                (card, &locals),
                || second_argument(&syntax, &card.language, source, after[1]),
            )
        {
            if masked[i] {
                // A registration and its deferred handler can share a line.
                // Check the invocation's own identifier, never the outer call.
                let calls = port_calls.get_or_init(|| {
                    let offsets = offsets.get_or_init(|| crate::syntax::Offsets::new(source));
                    card.facts
                        .iter()
                        .filter_map(|f| Some((f.name_span?.map(|p| offsets.byte(p)), f)))
                        .collect::<BTreeMap<_, _>>()
                });
                let lo = word.as_ptr() as usize - source.as_ptr() as usize;
                let Some(f) = calls.get(&[lo, lo + word.len()]) else {
                    continue;
                };
                if f.closure.is_some() || f.owner == "<anonymous>" {
                    let Some(site) = callbacks::bound(f) else {
                        continue;
                    };
                    if port.send {
                        port.owner.clone_from(&site.owner);
                    }
                    port.callback = Some(Box::new(site.clone()));
                }
            }
            ports.push(port);
        }
        let Some(owner) = owner else { continue };
        if masked[i] {
            continue;
        }
        if let [".", name, tail @ ..] = after
            && identifier(name)
            && matches!(word, "self" | "this")
            && !fields.contains_key(&(line, *name))
            && let Some(operation) = field(before, tail, owner)
        {
            record(owner, line, format!("{word}.{name}"), operation, None);
        } else if matches!(after, [".", _, "(", ..] | ["[", ..]) {
            if let Some(fact) = fields.get(&(line, word)) {
                let Some(fact) = fact else { continue };
                let Some(operation) = field(before, after, owner) else {
                    continue;
                };
                if operation == "read" {
                    continue;
                }
                // Facts lack columns. Repeated names are safe only if all refer
                // to the same declaration through an explicit receiver.
                let start = lines.partition_point(|&n| n < line);
                let end = lines.partition_point(|&n| n <= line);
                let explicit = |at| tokens[..at].ends_with(&["this", "."]);
                if (start..end).any(|j| {
                    j != i && !masked[j] && tokens[j] == word && !(explicit(i) && explicit(j))
                }) {
                    continue;
                }
                record(owner, line, fact.name.clone(), operation, Some(fact));
            } else if let [".", method, "(", ..] = after
                && !before.ends_with(&["."])
                && matches!(
                    word.trim_start_matches('_'),
                    "db" | "store"
                        | "cache"
                        | "repository"
                        | "storage"
                        | "repo"
                        | "localStorage"
                        | "sessionStorage"
                )
                && let Some(operation) = action(&method.to_ascii_lowercase())
                && !locals.shadows(&card.language, owner, word)
            {
                record(owner, line, word.into(), operation, None);
            }
        }
    }
    states.sort_by_key(|s| s.line);
    states.dedup();
    (
        ports,
        states,
        registrations::extract(card, &locals, &tokens, &lines, &owners),
    )
}

fn source_tree(language: &str, source: &str) -> Option<Tree> {
    let grammar = match language {
        "javascript" => tree_sitter_javascript::LANGUAGE,
        "typescript" => tree_sitter_typescript::LANGUAGE_TYPESCRIPT,
        "tsx" => tree_sitter_typescript::LANGUAGE_TSX,
        "csharp" => tree_sitter_c_sharp::LANGUAGE,
        _ => return None,
    };
    let mut parser = tree_sitter::Parser::new();
    parser
        .set_language(&grammar.into())
        .expect("bundled grammar");
    parser.parse(source, None)
}

// Parse only files with candidate callbacks or fetch options. The literal token
// is a slice of this source. Its exact position disambiguates calls on one line.
fn second_argument<'a>(
    syntax: &'a OnceCell<Option<Tree>>,
    language: &str,
    source: &'a str,
    token: &str,
) -> Option<(Node<'a>, &'a str)> {
    let tree = syntax
        .get_or_init(|| source_tree(language, source))
        .as_ref()?;
    let start = token.as_ptr().addr() - source.as_ptr().addr();
    let end = start + token.len();
    let mut list = tree
        .root_node()
        .descendant_for_byte_range(start, end)?
        .parent()?;
    if list.kind() == "argument" {
        list = list.parent()?;
    }
    if !matches!(list.kind(), "arguments" | "argument_list") || list.has_error() {
        return None;
    }
    let mut cursor = list.walk();
    let mut args = list.named_children(&mut cursor).filter(|n| !n.is_extra());
    let first = args.next()?;
    let mut arg = args.next()?;
    if first.byte_range() != (start..end) || args.next().is_some() {
        return None;
    }
    if arg.kind() == "argument" {
        arg = arg.named_child(0)?;
    }
    Some((arg, source))
}

fn fetch_verb(options: Node<'_>, source: &str) -> Option<&'static str> {
    if options.kind() != "object" {
        return None;
    }
    let mut method = None;
    for pair in options
        .named_children(&mut options.walk())
        .filter(|n| !n.is_extra())
    {
        let key = &source[pair.child_by_field_name("key")?.byte_range()];
        let key = literal(key).unwrap_or(key);
        // Exclude spreads, computed keys, accessors and prototype overrides.
        if pair.kind() != "pair" || !identifier(key) || key == "__proto__" {
            return None;
        }
        if key == "method" {
            let value = pair.child_by_field_name("value")?;
            if method.is_some() || value.kind() != "string" {
                return None;
            }
            method = Some(verb(
                &literal(&source[value.byte_range()])?.to_ascii_lowercase(),
            )?);
        }
    }
    Some(method.unwrap_or("GET"))
}

fn route_parameter(segment: &str) -> bool {
    let Some(name) = segment.strip_prefix('{').and_then(|s| s.strip_suffix('}')) else {
        return false;
    };
    match name.split_once(':') {
        Some((name, constraint)) => identifier(name) && identifier(constraint),
        None => identifier(name),
    }
}

fn endpoint<'a>(
    before: &[&str],
    method: &str,
    args: &[&str],
    line: u32,
    owner: Option<&Symbol>,
    (card, locals): (&Card, &bridges::Locals),
    argument: impl Fn() -> Option<(Node<'a>, &'a str)>,
) -> Option<Port> {
    let receiver = match before {
        [.., receiver, "."] => receiver.trim_start_matches('_'),
        _ => "",
    };
    let mut key = literal(args[0])?;
    let tail = &args[1..];
    let method = method.to_ascii_lowercase();
    let decorator = matches!(before, [.., "@", _, "."] | [.., "@" | "["]);
    let (kind, verb, send) = match method.as_str() {
        "fetch"
            if !before.ends_with(&["."])
                || matches!(receiver, "window" | "globalThis" | "self") =>
        {
            let v = match tail {
                [")", ..] => "GET",
                [",", "{", ..] => {
                    let (options, source) = argument()?;
                    fetch_verb(options, source)?
                }
                _ => return None,
            };
            ("http", v, true)
        }
        "websocket" if matches!(before.last(), Some(&"new")) => {
            if let Some((scheme, url)) = key.split_once("://") {
                if !matches!(scheme, "ws" | "wss") {
                    return None;
                }
                key = &url[url.find('/')?..];
            }
            ("websocket", "", true)
        }
        "websocket" | "ws" | "mapwebsocket" => ("websocket", "", false),
        "calltool" | "call_tool" => ("tool", "", true),
        "call" | "request" | "invoke" | "invokeasync"
            if matches!(receiver, "rpc" | "client" | "hub" | "connection") =>
        {
            ("rpc", "", true)
        }
        "method" | "register" | "handle" if matches!(receiver, "rpc" | "server") => {
            ("rpc", "", false)
        }
        "handlefunc" => {
            let (v, path) = key.split_once(' ')?;
            key = path;
            ("http", verb(&v.to_ascii_lowercase())?, false)
        }
        "route" => match tail {
            [",", v, "(", ..] => ("http", verb(v)?, false),
            [")", ..] if decorator => ("http", "GET", false),
            _ => return None,
        },
        name if decorator
            || name.starts_with("map")
            || matches!(receiver, "app" | "router" | "server") =>
        {
            let v = name
                .trim_start_matches("map")
                .trim_start_matches("http")
                .trim_end_matches("mapping");
            ("http", verb(v)?, false)
        }
        name if matches!(
            receiver,
            "requests" | "axios" | "http" | "client" | "httpClient"
        ) =>
        {
            (
                "http",
                verb(name.trim_end_matches("async").trim_end_matches("asjson"))?,
                true,
            )
        }
        _ => return None,
    };
    if key.is_empty()
        || (!matches!(kind, "rpc" | "tool") && (!key.starts_with('/') || key.starts_with("//")))
        || !key.split('/').all(|segment| {
            segment
                .chars()
                .all(|c| c.is_alphanumeric() || "_.-".contains(c))
                || (!send && kind == "http" && route_parameter(segment))
        })
    {
        return None;
    }
    let symbol = if send {
        Some(owner?)
    } else if decorator && tail.starts_with(&[")"]) {
        let methods = card
            .symbols
            .iter()
            .filter(|s| matches!(s.kind.as_str(), "method" | "function"));
        let start = methods
            .clone()
            .map(|m| m.line)
            .filter(|n| (line..=line + 1).contains(n))
            .min()?;
        let mut candidates = methods.filter(|m| m.line == start);
        let first = candidates.next()?;
        if candidates.next().is_some() {
            return None;
        }
        Some(first)
    } else {
        let callback = match tail {
            [",", "this" | "self", ".", name, ")", ..] => {
                bridges::handler(card, locals, owner, name, true)
            }
            [",", name, ")", ..] if identifier(name) => {
                bridges::handler(card, locals, owner, name, false)
            }
            [",", _, "(", name, ")", ")", ..] if method == "route" => {
                bridges::handler(card, locals, owner, name, false)
            }
            // An unresolved handler still competes for this verb and path.
            [",", ..] if kind == "http" => None,
            _ => return None,
        };
        if kind != "http" && callback.is_none() {
            return None;
        }
        callback
    };
    Some(Port {
        callback: None,
        kind: kind.into(),
        channel: channel(kind, verb, key),
        line: if send {
            line
        } else {
            symbol.map_or(line, |s| s.line)
        },
        owner: symbol.map_or_else(|| format!("HTTP {verb} @L{line}"), |s| s.name.clone()),
        terminal: symbol.is_none(),
        unresolved: symbol.is_none()
            && !argument().is_some_and(|(node, _)| {
                matches!(
                    node.kind(),
                    "lambda_expression" | "arrow_function" | "function_expression"
                )
            }),
        registration: (kind == "http" && !send).then_some(line),
        site: owner
            .filter(|_| kind == "http" && !send)
            .map(|s| s.name.clone()),
        verb: verb.into(),
        send,
    })
}

fn channel(kind: &str, verb: &str, key: &str) -> String {
    digest(format!("{kind}:{verb}:{key}").as_bytes())[..24].to_owned()
}

pub(crate) fn http_channel(verb: &str, path: &str) -> String {
    channel("http", &verb.to_ascii_uppercase(), path)
}

#[cfg(test)]
pub(crate) fn http_links(root: &Path) -> std::result::Result<(Vec<Row>, Vec<Row>), String> {
    super::audit_links(root, true, false, false)?
        .http
        .ok_or("HTTP недоступен".into())
}

pub(super) fn http_rows(graph: &Snapshot) -> std::result::Result<(Vec<Row>, Vec<Row>), String> {
    let mut report = graph.transfers("", "http");
    if report.incomplete {
        return Err(report.notes.join(" "));
    }
    let mut sites = BTreeMap::new();
    let mut channels = BTreeMap::<_, Vec<_>>::new();
    for (&file, entry) in &graph.files {
        for port in entry
            .transports
            .iter()
            .filter(|p| p.kind == "http" && p.current(graph))
        {
            if port.send {
                *sites.entry((file, port.line)).or_insert(0) += 1;
            } else if let Some(line) = port.registration {
                channels
                    .entry(&port.channel)
                    .or_default()
                    .push((file, line, port));
            }
        }
    }
    report.rows.retain(|row| {
        row.data["alternatives"] == 1 && sites.get(&(row.file.as_str(), row.line)) == Some(&1)
    });
    let mut routes = vec![];
    for (channel, items) in channels {
        for &(file, line, port) in &items {
            if routes.len() == 10_000 {
                return Err("Достигнут предел регистраций HTTP-маршрутов.".into());
            }
            routes.push(Row::new("http", file, line, port.owner.clone(), "inferred", 0)
                .data(json!({"channel":channel, "verb":port.verb, "terminal":port.terminal, "alternatives":items.len()})));
        }
    }
    Ok((report.rows, routes))
}

pub(super) fn connect(graph: &Snapshot, prefix: &str, kind: &str, report: &mut Report) {
    let ports = || {
        graph.files.iter().flat_map(|(&file, entry)| {
            entry
                .transports
                .iter()
                .filter(|p| (kind == "all" || kind == p.kind) && p.current(graph))
                .map(move |p| (file, p))
        })
    };
    let mut handlers = BTreeMap::<_, Vec<_>>::new();
    for (file, port) in ports().filter(|(_, p)| !p.send) {
        handlers
            .entry(&port.channel)
            .or_default()
            .push((file, port));
    }
    for (file, from) in ports().filter(|(_, p)| p.send) {
        let Some(matches) = handlers.get(&from.channel) else {
            continue;
        };
        for &(dest, to) in matches {
            if to.unresolved || (!scoped(file, prefix) && !scoped(dest, prefix)) {
                continue;
            }
            if report.rows.len() >= 10_000 {
                report.incomplete = true;
                report
                    .notes
                    .push("Достигнут предел переходов. Уточните path.".into());
                return;
            }
            let mut data = json!({"from":from.owner,"to":to.owner,"channel":from.channel,"alternatives":matches.len()});
            if let Some(callback) = &from.callback {
                data["callback"] = json!(callback);
            }
            if from.kind == "http" {
                data["verb"] = json!(from.verb);
                let terminal = to.terminal || matches.len() != 1;
                data["terminal"] = json!(terminal);
                if let Some(line) = to.registration {
                    data["subscription"] = json!({"file":dest,"line":line,"symbol":to.site});
                    if !terminal {
                        data["handler"] = json!({"file":dest,"line":to.line,"symbol":to.owner});
                    }
                }
            }
            report.rows.push(
                Row::new(
                    &from.kind,
                    file,
                    from.line,
                    format!("{} → {} → {}", from.owner, from.kind, to.owner),
                    "inferred",
                    1,
                )
                .to(dest, to.line)
                .data(data),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn callback_http_requires_execution_on_both_sides() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::write(
            root.join("Client.cs"),
            r#"class Client {
    void Send(System.Net.Http.HttpClient client) {
        System.Action unused = () => client.GetAsync("/leak");
        client.GetAsync("/ghost");
        client.GetAsync("/direct");
        _ = System.Threading.Tasks.Task.Run(() => client.GetAsync("/task"));
    }
}"#,
        )?;
        fs::write(
            root.join("Server.cs"),
            r#"class Server {
    void MapGet(string path, System.Func<int> handler) {}
    void Setup(Server app) {
        app.MapGet("/leak", () => 1);
        System.Action unused = () => app.MapGet("/ghost", () => 1);
        app.MapGet("/direct", () => 1);
        app.MapGet("/task", () => 1);
    }
}"#,
        )?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        let (links, routes) = http_links(root)?;
        let mut pairs: Vec<_> = links
            .iter()
            .map(|row| {
                let to = row.to.as_ref().unwrap();
                (row.file.as_str(), row.line, to.file.as_str(), to.line)
            })
            .collect();
        pairs.sort_unstable();
        assert_eq!(
            pairs,
            [
                ("Client.cs", 5, "Server.cs", 6),
                ("Client.cs", 6, "Server.cs", 7),
            ]
        );
        assert_eq!(routes.len(), 3);
        Ok(())
    }

    #[test]
    fn callback_http_drops_stale_executor_links() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let executor = root.join("Executor.cs");
        fs::write(
            &executor,
            "static class Executor { public static void Run(System.Action f) => f(); }",
        )?;
        fs::write(
            root.join("Client.cs"),
            r#"class Client {
    void Send(System.Net.Http.HttpClient client) {
        Executor.Run(() => client.GetAsync("/work"));
    }
}"#,
        )?;
        fs::write(
            root.join("Server.cs"),
            r#"app.MapGet("/work", () => Results.Ok());"#,
        )?;
        let mut engine = index::Engine::open(root)?;
        engine.refresh(root, &Paths::new())?;
        let http = || -> Result<Value> {
            Ok(read(serde_json::from_value(json!({
                "project_path":root,"level":"symbol","path":"Client.cs","kind":"http"
            }))?)?)
        };
        assert_eq!(http()?["total"], 1);
        fs::write(
            &executor,
            "static class Executor { public static void Run(System.Action f) {} }",
        )?;
        assert_eq!(http()?["total"], 0);
        engine.refresh(root, &Paths::from(["Executor.cs".into()]))?;
        assert_eq!(http()?["total"], 0);
        Ok(())
    }

    #[test]
    fn callback_storage_requires_the_current_executor() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::write(
            root.join("Book.cs"),
            r#"class Book {
    void Run(string path) {
        Queue.Mutate(() => System.IO.File.Delete(path));
        System.Action unused = () => System.IO.File.Delete(path);
    }
}"#,
        )?;
        let queue = root.join("Queue.cs");
        fs::write(
            &queue,
            "static class Queue { public static void Mutate(System.Action f) => f(); }",
        )?;
        let mut engine = index::Engine::open(root)?;
        engine.refresh(root, &Paths::new())?;
        let deletes = || -> Result<Vec<Value>> {
            let graph = read(serde_json::from_value(json!({
                "project_path":root,"kind":"state","level":"symbol","path":"Book.cs"
            }))?)?;
            Ok(graph["rows"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|r| r["data"]["operation"] == "delete")
                .cloned()
                .collect())
        };
        let rows = deletes()?;
        assert_eq!(rows.len(), 1, "{rows:?}");
        let operation = &rows[0]["data"];
        assert_eq!(operation["line"], 3);
        assert_eq!(operation["state"], "File");
        assert!(operation["declaration"].is_null());
        assert_eq!(operation["callback"]["invoke_file"], "Queue.cs");
        fs::write(
            &queue,
            "static class Queue { public static void Mutate(System.Action f) {} }",
        )?;
        assert!(deletes()?.is_empty());
        engine.refresh(root, &Paths::from(["Queue.cs".into()]))?;
        assert!(deletes()?.is_empty());
        Ok(())
    }

    #[test]
    fn callback_array_updates_are_scoped_to_the_receiver_span() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let source = r#"class Book {
    int[] entries = new int[10];
    void Run() {
        /* 💬 */ System.Action later = () => entries[0] = 4; entries[1] = 5;
        System.Threading.Tasks.Task.Run(() => entries[2] = 6);
        System.Action unused = () => this.entries[3]++;
    }
}"#
        .replace('\n', "\r\n");
        fs::write(root.join("Book.cs"), &source)?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        let card = view::current(root, "Book.cs").unwrap();
        let changes = |card: &Card| {
            extract(card, &source)
                .1
                .into_iter()
                .filter(|s| s.operation == "update")
                .map(|s| (s.line, s.state, s.callback.map(|c| c.kind)))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            changes(&card),
            [
                (4, "Book.entries".into(), None),
                (5, "Book.entries".into(), Some("task_run".into())),
            ]
        );
        let mut legacy: Card = serde_json::from_value(json!(*card))?;
        for f in &mut legacy.facts {
            f.callback = None;
            f.span = None;
        }
        assert!(changes(&legacy).is_empty());
        Ok(())
    }

    #[test]
    fn response_candidates_require_shared_scope_and_forward_local_order() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::write(
            root.join("api.cs"),
            r#"app.MapGet("/orders", () => {
    return Results.Json(store.Orders.Select(o => new { amount = o.Total }).ToArray());
});"#,
        )?;
        let mut engine = index::Engine::open(root)?;
        let mut trace = |src: String| -> Result<Value> {
            fs::write(
                root.join("shop.js"),
                src.replace("async function load", "\nasync function load"),
            )?;
            engine.refresh(root, &Paths::from(["shop.js".into(), "api.cs".into()]))?;
            Ok(routes::trace(serde_json::from_value(
                json!({"project_path":root,"file":"shop.js","symbol":"load","include_inferred":true}),
            )?)?)
        };
        let init = "let rows = [];";
        let write = "const r = await fetch('/orders'); if (r.ok) rows = await r.json();";
        let read = "for (const item of rows) { show(item.amount); }";
        let mut unexpected = Vec::new();
        for (case, source) in [
            (
                "unrelated",
                format!("function view() {{ {init} {read} }} async function load() {{ {write} }}"),
            ),
            (
                "local",
                format!("function view() {{ {read} }} async function load() {{ {init} {write} }}"),
            ),
            (
                "nested",
                format!("async function load() {{ {{ {init} {write} }} {read} }}"),
            ),
            (
                "shadow",
                format!(
                    "{init} function view(rows) {{ {read} }} async function load() {{ {write} }}"
                ),
            ),
            (
                "alias",
                format!(
                    "async function load() {{ {init} {write} for(const item of rows) {{ {{ let item = other; show(item.amount); }} }} }}"
                ),
            ),
            (
                "loop_body_alias",
                format!(
                    "async function load() {{ {init} {write} for(const item of rows) {{ const item = other; show(item.amount); }} }}"
                ),
            ),
            (
                "write_only",
                format!(
                    "async function load() {{ {init} {write} for(const item of rows) {{ item.amount = other; }} }}"
                ),
            ),
            (
                "before",
                format!("async function load() {{ {init} {read} {write} }}"),
            ),
            (
                "late_init",
                format!("async function load() {{ {write} {init} {read} }}"),
            ),
        ] {
            let page = trace(source)?;
            assert_eq!(
                page["rows"][0]["data"]["steps"][0]["kind"], "http",
                "{case}: {page}"
            );
            if page.to_string().contains("response_candidate") {
                unexpected.push(case);
            }
        }
        assert!(unexpected.is_empty(), "{unexpected:?}");
        for source in [
            format!("async function load() {{ {init} {write} {read} }}"),
            format!(
                "(() => {{ {init} function view() {{ {read} }} async function load() {{ {write} }} }})();"
            ),
        ] {
            let page = trace(source)?;
            let candidate = &page["rows"][0]["data"]["steps"][0]["response_candidate"];
            assert_eq!(candidate["fields"][0]["field"], "amount", "{page}");
            assert_eq!(candidate["status"], "candidate");
            assert_eq!(candidate["order_verified"], false);
        }
        Ok(())
    }

    #[test]
    fn response_candidates_require_a_matching_route_guard_and_projected_field() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let api = r#"app.MapGet("/other", () => Results.Json(new { amount = 0 }));
app.MapGet("/orders", () => {
    if (paused) return Results.Json(Array.Empty<object>());
    return Results.Json(store.Orders.Select(o => new {
        amount = o.Total, currency = o.Currency
    }).ToArray());
});"#;
        let ui = r#"let rows = [];
function view() {
    for (const order of rows) {
        display(order.amount, order.secret);
    }
}
async function load() {
    const res = await fetch('/orders', {cache: 'no-store'});
    if (res.ok) rows = await res.json();
}"#;
        let trace = || -> Result<Value> {
            Ok(routes::trace(serde_json::from_value(
                json!({"project_path":root,
                "file":"shop.ts","symbol":"load","include_inferred":true}),
            )?)?)
        };
        fs::write(root.join("shop.ts"), ui)?;
        fs::write(root.join("api.cs"), api)?;
        let mut engine = index::Engine::open(root)?;
        engine.refresh(root, &Paths::new())?;
        let page = trace()?;
        let step = &page["rows"][0]["data"]["steps"][0];
        let response = &step["response_candidate"];
        assert_eq!(
            response["fields"],
            json!([{"field":"amount","projection_line":5,"read_line":4}]),
            "{page}"
        );
        assert_eq!(response["empty_line"], 3);
        assert_eq!(response["ok_json_line"], 9);
        assert_eq!(response["status"], "candidate");
        assert!(step["bindings"].is_null());
        for negative in [
            ui.replace("/orders", "/missing"),
            ui.replace("/orders", "https://elsewhere.invalid/orders"),
            ui.replace("res.ok", "!res.ok"),
            ui.replace("res.json", "other.json"),
            ui.replace("order.amount", "order.total"),
            ui.replace("of rows", "of others"),
        ] {
            fs::write(root.join("shop.ts"), negative)?;
            engine.refresh(root, &Paths::from(["shop.ts".into()]))?;
            let page = trace()?;
            assert!(!page.to_string().contains("response_candidate"), "{page}");
        }
        fs::write(root.join("shop.ts"), ui)?;
        engine.refresh(root, &Paths::from(["shop.ts".into()]))?;
        fs::write(
            root.join("api.cs"),
            api.replace("amount = o.Total", "cost = o.Total"),
        )?;
        let stale = trace()?;
        assert_eq!(stale["incomplete"], true);
        assert!(!stale.to_string().contains("response_candidate"));
        engine.refresh(root, &Paths::from(["api.cs".into()]))?;
        assert!(!trace()?.to_string().contains("response_candidate"));
        for nested in [
            api.replace(
                "amount = o.Total",
                "info = new { sku = o.Id, amount = o.Total }",
            ),
            api.replace(".ToArray());", ".ToArray(), serializerOptions);"),
        ] {
            fs::write(root.join("api.cs"), nested)?;
            engine.refresh(root, &Paths::from(["api.cs".into()]))?;
            assert!(!trace()?.to_string().contains("response_candidate"));
        }
        fs::write(root.join("api.cs"), api)?;
        fs::write(
            root.join("shop.ts"),
            ui.replace("});", "}).then(transform);"),
        )?;
        engine.refresh(root, &Paths::from(["api.cs".into(), "shop.ts".into()]))?;
        assert!(!trace()?.to_string().contains("response_candidate"));
        Ok(())
    }

    #[test]
    fn indexed_updates_require_the_resolved_receiver_not_a_shadow_or_comparison() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let source = r#"class Book {
    int[] entries = new int[10];
    void Store(int k, int v) {
        entries[k] = v;
        if (entries[k] == v) return;
    }
    void Other(int[] entries, int k) {
        entries[k] = this.entries[k];
    }
    event System.Action Changed;
    void Attach() { this.Changed += () => {}; }
    void Set() { this.entries[1] = 7; }
    void Shift(int i, int j) { this.entries[i] = this.entries[j]; }
    int Gap(int i) { return entries[i] - -1; }
    void Lower(int i) { entries[i]--; }
}"#;
        let path = root.join("Book.cs");
        fs::write(&path, source)?;
        let mut engine = index::Engine::open(root)?;
        engine.refresh(root, &Paths::new())?;
        let changes = || -> Result<Vec<Value>> {
            let graph = read(serde_json::from_value(json!({
                "project_path":root,"kind":"state","level":"symbol"
            }))?)?;
            Ok(graph["rows"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|r| r["data"]["operation"] != "read")
                .cloned()
                .collect())
        };
        let writes = changes()?;
        assert_eq!(writes.len(), 4, "{writes:?}");
        for (row, line) in writes.iter().zip([4, 12, 13, 15]) {
            assert_eq!(row["data"]["state"], "Book.entries");
            assert_eq!(row["data"]["operation"], "update");
            assert_eq!(row["data"]["line"], line, "{writes:?}");
            assert_eq!(
                row["data"]["declaration"],
                json!({"file":"Book.cs","line":2})
            );
            assert_eq!(row["provenance"], "inferred");
        }
        fs::write(
            &path,
            source
                .replace("entries[k] = v;", "v = entries[k];")
                .replace("this.entries[1] = 7;", "")
                .replace("this.entries[i] = this.entries[j];", "")
                .replace("entries[i]--;", ""),
        )?;
        engine.refresh(root, &Paths::from(["Book.cs".into()]))?;
        assert!(changes()?.is_empty());
        Ok(())
    }

    #[test]
    fn nested_indexes_and_local_collections_do_not_mutate_the_wrong_state() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::write(
            root.join("book.py"),
            r#"class Book:
    def store(self, keys, cache):
        self.values[keys[0]] = 5
        if self.values[keys[0]] == 3: return
        cache.clear()
        self.values[0].clear()
        return self.values[0]--1
"#,
        )?;
        fs::write(
            root.join("book.js"),
            r#"class Other {
    store(keys, localStorage) {
        this.items[keys[0]] += 1;
        const cache = new Map();
        cache.clear();
        this.items[0].push(2);
        localStorage.setItem("key", "text");
    }
}"#,
        )?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        let graph = read(serde_json::from_value(json!({
            "project_path":root,"kind":"state","level":"symbol"
        }))?)?;
        let mut writes: Vec<_> = graph["rows"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|r| r["data"]["operation"] != "read")
            .map(|r| {
                (
                    r["data"]["state"].as_str().unwrap(),
                    r["data"]["line"].as_u64().unwrap(),
                    r["data"]["operation"].as_str().unwrap(),
                )
            })
            .collect();
        writes.sort_unstable();
        assert_eq!(
            writes,
            [("self.values", 3, "update"), ("this.items", 3, "update")],
            "{graph}"
        );
        Ok(())
    }
}
