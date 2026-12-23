//! Bounded, intraprocedural control and reaching definitions. Only local
//! bindings are tracked. Unknown effects end the proof, preserving the prefix.
pub(crate) mod dependence;
pub(crate) mod python;
use crate::syntax;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use tree_sitter::Node;

const LIMIT: usize = 128;

#[derive(Serialize)]
struct Block {
    line: u32,
    kind: &'static str,
    next: Vec<usize>,
}

#[derive(Serialize)]
struct Version {
    id: usize,
    name: String,
    line: u32,
    block: usize,
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    inputs: Option<[Option<usize>; 2]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    copied_from: Option<usize>,
}

#[derive(Serialize)]
struct Read {
    name: String,
    line: u32,
    block: usize,
    version: usize,
    #[serde(skip)]
    byte: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    sources: Option<Vec<String>>,
}

#[derive(Default)]
pub(crate) struct Flow {
    blocks: Vec<Block>,
    versions: Vec<Version>,
    uses: Vec<Read>,
    incomplete: bool,
}

impl Flow {
    pub(crate) fn complete(&self) -> bool {
        !self.incomplete
    }

    pub(crate) fn sources(&self, byte: usize) -> Option<Vec<String>> {
        self.uses.iter().find(|r| r.byte == byte)?.sources.clone()
    }

    // A copy or join depends only on its inputs. Walking the closed graph
    // backwards visits at most LIMIT versions, including any loop back edges.
    fn origins(&self, version: usize) -> Option<Vec<String>> {
        let mut pending = vec![version];
        let mut seen = BTreeSet::new();
        let mut names = BTreeSet::new();
        let mut joined = false;
        while let Some(id) = pending.pop() {
            if !seen.insert(id) {
                continue;
            }
            let v = &self.versions[id - 1];
            match (v.kind, v.copied_from, v.inputs) {
                ("parameter", _, _) => {
                    names.insert(v.name.clone());
                }
                ("write", Some(input), _) => pending.push(input),
                ("phi", _, Some([Some(left), Some(right)])) => {
                    joined = true;
                    pending.extend([left, right]);
                }
                ("unknown" | "uninitialized" | "phi", _, _) => return Some(vec!["?".into()]),
                // A direct call or literal has its own representation in slice.
                _ if !joined => return None,
                _ => return Some(vec!["?".into()]),
            }
        }
        (!names.is_empty()).then(|| names.into_iter().collect())
    }

    pub(crate) fn report(&self, value: Option<&str>) -> Value {
        let keep = |name: &str| value.is_none_or(|v| v == name);
        json!({
            "blocks": self.blocks,
            "versions": self.versions.iter().filter(|v| keep(&v.name)).collect::<Vec<_>>(),
            "uses": self.uses.iter().filter(|r| keep(&r.name)).collect::<Vec<_>>(),
            "incomplete": self.incomplete
        })
    }

    pub(crate) fn unique_source(&self, value: &str, use_line: u32) -> Option<u32> {
        if !self.complete() {
            return None;
        }
        let mut reads = self
            .uses
            .iter()
            .filter(|r| r.name == value && r.line == use_line);
        let source = &self.versions[reads.next()?.version - 1];
        // The caller identifies both sites by line. Distinct writes on one
        // line cannot be attributed to a specific producer.
        (source.kind == "write"
            && reads.next().is_none()
            && !self
                .versions
                .iter()
                .any(|v| v.name == value && v.line == source.line && v.id != source.id))
        .then_some(source.line)
    }
}

fn line(n: Node<'_>) -> u32 {
    n.start_position().row as u32 + 1
}

fn children(n: Node<'_>) -> impl Iterator<Item = Node<'_>> {
    (0..n.named_child_count() as u32)
        .filter_map(move |i| n.named_child(i))
        .filter(|n| !n.is_extra())
}

pub(crate) fn lexical_names(block: Node<'_>) -> impl Iterator<Item = Node<'_>> {
    children(block)
        .filter(|c| c.kind() == "lexical_declaration")
        .flat_map(children)
        .filter_map(|item| item.child_by_field_name("name"))
}

fn unwrapped(mut n: Node<'_>) -> Option<Node<'_>> {
    while matches!(n.kind(), "parenthesized_expression" | "catch_filter_clause") {
        n = children(n).next()?;
    }
    Some(n)
}

pub(crate) fn constant(n: Node, source: &str) -> Option<bool> {
    let n = unwrapped(n)?;
    match (n.kind(), &source[n.byte_range()]) {
        ("false", _) | ("boolean_literal", "false") | ("integer" | "number", "0") => Some(false),
        ("true", _) | ("boolean_literal", "true") => Some(true),
        _ => None,
    }
}

fn may_jump(n: Node, depth: u8, include_continue: bool) -> bool {
    depth == 0
        || matches!(n.kind(), "break_statement" | "goto_statement")
        || include_continue && n.kind() == "continue_statement"
        || children(n).any(|s| may_jump(s, depth - 1, include_continue))
}

fn stops(n: Node, depth: u8, source: &str) -> bool {
    if depth == 0 {
        return false;
    }
    match n.kind() {
        "throw_statement" | "raise_statement" | "return_statement" | "return_expression"
        | "goto_statement" | "break_statement" | "continue_statement" => true,
        "block" | "statement_block" | "else_clause" | "expression_statement" => {
            children(n).any(|s| stops(s, depth - 1, source))
        }
        "while_statement" | "while_expression" | "do_statement" => {
            let Some(body) = n.child_by_field_name("body") else {
                return false;
            };
            let always = n
                .child_by_field_name("condition")
                .and_then(|c| constant(c, source))
                == Some(true);
            (always || n.kind() == "do_statement" && stops(body, depth - 1, source))
                && !may_jump(body, depth - 1, !always)
        }
        "if_statement" | "if_expression" => {
            let exits = |field: &str| {
                n.child_by_field_name(field)
                    .is_some_and(|s| stops(s, depth - 1, source))
            };
            match n
                .child_by_field_name("condition")
                .and_then(|c| constant(c, source))
            {
                Some(true) => exits("consequence"),
                Some(false) => exits("alternative"),
                None => exits("consequence") && exits("alternative"),
            }
        }
        _ => false,
    }
}

/// Excludes dead statements in the enclosing function. A surviving site
/// remains conditional, even if none of its guards can be evaluated.
pub(crate) fn possible(mut node: Node, source: &str) -> bool {
    while let Some(parent) = node.parent() {
        match parent.kind() {
            "method_declaration"
            | "constructor_declaration"
            | "method_definition"
            | "function_definition"
            | "function_declaration"
            | "function_item"
            | "local_function_statement"
            | "arrow_function" => return !parent.has_error(),
            "lambda_expression" | "anonymous_method_expression" => return false,
            "block" | "statement_block" => {
                if children(parent)
                    .take_while(|n| *n != node)
                    .any(|s| stops(s, 24, source))
                {
                    return false;
                }
            }
            "if_statement" | "if_expression" => {
                if let Some(known) = parent
                    .child_by_field_name("condition")
                    .and_then(|c| constant(c, source))
                {
                    let dead_arm = if known { "alternative" } else { "consequence" };
                    if parent.child_by_field_name(dead_arm) == Some(node) {
                        return false;
                    }
                }
            }
            "while_statement" | "while_expression" | "for_statement"
                if parent.child_by_field_name("body") == Some(node)
                    && parent
                        .child_by_field_name("condition")
                        .and_then(|c| constant(c, source))
                        == Some(false) =>
            {
                return false;
            }
            _ => {}
        }
        node = parent;
    }
    false
}

pub(crate) fn analyze(file: &str, source: &str, definition: u32, name: &str) -> Option<Flow> {
    let lang = syntax::language(file)?;
    if !matches!(
        lang,
        "python" | "rust" | "javascript" | "typescript" | "tsx" | "csharp"
    ) {
        return None;
    }
    let selected = |d: &syntax::Def| {
        d.line == definition
            && d.name == name
            && matches!(d.kind.as_str(), "method" | "function" | "constructor")
    };
    let mut result = None;
    // inspect visits children under their indexed owner. The name is a
    // direct child even for JS functions assigned to a variable.
    let parsed = syntax::inspect(lang, source, |d, n| {
        if result.is_some() || !selected(d) {
            return;
        }
        let Some(mut f) = n.parent() else { return };
        if line(f) != definition
            || f.child_by_field_name("name") != Some(n)
            || &source[n.byte_range()] != name
        {
            return;
        }
        if f.kind() == "variable_declarator" {
            let Some(value) = f.child_by_field_name("value") else {
                return;
            };
            f = value;
        }
        let Some(body) = f.child_by_field_name("body") else {
            return;
        };
        result = Some(analyze_body(lang, source, f, body));
    });
    (parsed.defs.iter().filter(|d| selected(d)).count() == 1).then_some(result)?
}

pub(crate) fn analyze_body(lang: &str, source: &str, f: Node<'_>, body: Node<'_>) -> Flow {
    let mut walker = Walker {
        source,
        lang,
        flow: Flow::default(),
        tail: None,
        env: BTreeMap::new(),
        declared: Vec::new(),
    };
    walker.flow.incomplete = f.has_error() || walker.function(f, body).is_none();
    let mut flow = walker.flow;
    if flow.complete() {
        for i in 0..flow.uses.len() {
            flow.uses[i].sources = flow.origins(flow.uses[i].version);
        }
    }
    flow
}

struct Walker<'a> {
    source: &'a str,
    lang: &'a str,
    flow: Flow,
    tail: Option<usize>,
    env: BTreeMap<&'a str, usize>,
    declared: Vec<(&'a str, Option<usize>)>,
}

impl<'a> Walker<'a> {
    fn name(&self, n: Node<'_>) -> Option<&'a str> {
        let name = (n.kind() == "identifier" && n.byte_range().len() <= 128)
            .then(|| &self.source[n.byte_range()])?;
        Some(if self.lang == "csharp" {
            name.trim_start_matches('@')
        } else {
            name
        })
    }

    fn block(&mut self, n: Node<'_>, kind: &'static str) -> Option<usize> {
        let id = self.flow.blocks.len();
        if id >= LIMIT {
            return None;
        }
        self.flow.blocks.push(Block {
            line: line(n),
            kind,
            next: vec![],
        });
        if let Some(from) = self.tail.replace(id) {
            self.flow.blocks[from].next.push(id);
        }
        Some(id)
    }

    fn define(
        &mut self,
        name: &'a str,
        at: Node<'_>,
        kind: &'static str,
        inputs: Option<[Option<usize>; 2]>,
    ) -> Option<()> {
        let id = self.flow.versions.len() + 1;
        if id > LIMIT {
            return None;
        }
        self.flow.versions.push(Version {
            id,
            name: name.into(),
            line: line(at),
            block: self.tail?,
            kind,
            inputs,
            copied_from: None,
        });
        self.env.insert(name, id);
        Some(())
    }

    fn function(&mut self, f: Node<'_>, body: Node<'_>) -> Option<()> {
        self.block(f, "entry")?;
        if let Some(params) = f.child_by_field_name("parameters") {
            for p in params
                .named_children(&mut params.walk())
                .filter(|p| !p.is_extra())
            {
                let id = match p.kind() {
                    "identifier" => p,
                    "typed_parameter" => p.named_child(0)?,
                    "self_parameter" | "positional_separator" | "keyword_separator" => continue,
                    _ => p
                        .child_by_field_name("name")
                        .or_else(|| p.child_by_field_name("pattern"))?,
                };
                self.define(self.name(id)?, id, "parameter", None)?;
            }
        } else if let Some(id) = f.child_by_field_name("parameter") {
            self.define(self.name(id)?, id, "parameter", None)?;
        }
        self.statement(body, 0)
    }

    fn statement(&mut self, n: Node<'_>, depth: usize) -> Option<()> {
        if depth > 24 {
            return None;
        }
        match n.kind() {
            "block" | "statement_block" => {
                let mark = self.declared.len();
                // JS let/const hide the outer name even before initialization.
                if n.kind() == "statement_block" {
                    for item in lexical_names(n) {
                        let name = self.name(item)?;
                        self.declared.push((name, self.env.remove(name)));
                    }
                }
                for child in children(n) {
                    if self.tail.is_none() {
                        break;
                    }
                    self.statement(child, depth + 1)?;
                }
                // Restore shadowed bindings, retaining writes to outer locals.
                for (name, old) in self.declared.drain(mark..).rev() {
                    self.env.remove(name);
                    if let Some(id) = old {
                        self.env.insert(name, id);
                    }
                }
            }
            "expression_statement"
            | "else_clause"
            | "local_declaration_statement"
            | "lexical_declaration"
            | "variable_declaration" => {
                for child in children(n).filter(|c| {
                    !matches!(c.kind(), "modifier" | "implicit_type" | "predefined_type")
                        && n.child_by_field_name("type") != Some(*c)
                }) {
                    self.statement(child, depth + 1)?;
                }
            }
            "assignment" | "assignment_expression" | "variable_declarator" | "let_declaration" => {
                self.write(n)?
            }
            "if_statement" | "if_expression" => self.branch(n, depth + 1)?,
            "return_statement" | "return_expression" | "throw_statement" | "raise_statement" => {
                self.block(n, "exit")?;
                for child in children(n) {
                    self.read(child, 0)?;
                }
                self.tail = None;
            }
            "while_statement" | "while_expression" | "do_statement" | "foreach_statement" => {
                self.loop_body(n, depth + 1)?;
            }
            "for_statement" | "for_in_statement" | "loop_expression" | "for_expression" => {
                let header = self.block(n, "loop")?;
                self.flow.blocks[header].next.push(header);
                return None;
            }
            _ => {
                self.block(n, "step")?;
                self.read(n, 0)?;
            }
        }
        Some(())
    }

    fn write(&mut self, n: Node<'_>) -> Option<()> {
        self.block(n, "assign")?;
        let declaration = matches!(n.kind(), "variable_declarator" | "let_declaration");
        let target = n
            .child_by_field_name("name")
            .or_else(|| n.child_by_field_name("pattern"))
            .or_else(|| n.child_by_field_name("left"))?;
        // A write to this.field consumes the RHS without rebinding a local.
        if self.lang == "csharp"
            && target.kind() == "member_access_expression"
            && target.child_by_field_name("expression")?.kind() == "this"
        {
            return self.read(n.child_by_field_name("right")?, 0);
        }
        let name = self.name(target)?;
        if n.child_by_field_name("alternative").is_some()
            || n.child_by_field_name("operator")
                .is_some_and(|op| op.kind() != "=")
            || !declaration && self.lang != "python" && !self.env.contains_key(name)
        {
            return None;
        }
        let value = if self.lang == "csharp" && declaration {
            n.children(&mut n.walk())
                .skip_while(|c| c.kind() != "=")
                .find(|c| c.is_named() && !c.is_extra())
        } else {
            n.child_by_field_name("value")
                .or_else(|| n.child_by_field_name("right"))
        };
        if let Some(rhs) = value {
            self.read(rhs, 0)?;
        } else if declaration
            && matches!(self.lang, "javascript" | "typescript" | "tsx")
            && n.parent()?.kind() == "variable_declaration"
            && self.env.contains_key(name)
        {
            return Some(()); // A second var declaration performs no write.
        }
        // JS var is function-scoped. A write in a nested block survives it.
        if declaration && matches!(self.lang, "rust" | "csharp") {
            self.declared.push((name, self.env.get(name).copied()));
        }
        let copied_from = value
            .and_then(unwrapped)
            .and_then(|rhs| self.name(rhs))
            .and_then(|id| self.env.get(id).copied());
        self.define(
            name,
            target,
            if value.is_some() {
                "write"
            } else {
                "uninitialized"
            },
            None,
        )?;
        self.flow.versions.last_mut()?.copied_from = copied_from;
        Some(())
    }

    fn branch(&mut self, n: Node<'_>, depth: usize) -> Option<()> {
        let branch = self.block(n, "branch")?;
        let condition = n.child_by_field_name("condition")?;
        self.read(condition, 0)?;
        if let Some(known) = constant(condition, self.source) {
            let arm = if known { "consequence" } else { "alternative" };
            if let Some(body) = n.child_by_field_name(arm) {
                self.statement(body, depth)?;
            }
            return Some(());
        }
        let before = self.env.clone();
        let body = n.child_by_field_name("consequence")?;
        self.block(body, "then")?;
        self.statement(body, depth)?;
        let left = self.tail.replace(branch);
        let then_env = std::mem::replace(&mut self.env, before);
        let mut cursor = n.walk();
        let mut alternatives = n.children_by_field_name("alternative", &mut cursor);
        let alternative = alternatives.next();
        if alternatives.next().is_some() {
            return None;
        }
        self.block(alternative.unwrap_or(n), "else")?;
        if let Some(alt) = alternative {
            self.statement(alt, depth)?;
        }
        let Some(left) = left else { return Some(()) };
        if self.tail.is_none() {
            self.env = then_env;
            self.tail = Some(left);
            return Some(());
        }
        let join = self.block(n, "join")?;
        self.flow.blocks[left].next.push(join);
        let names = then_env
            .keys()
            .chain(self.env.keys())
            .copied()
            .collect::<BTreeSet<_>>();
        for name in names {
            let inputs = [then_env.get(name).copied(), self.env.get(name).copied()];
            if inputs[0] != inputs[1] {
                self.define(name, n, "phi", Some(inputs))?;
            }
        }
        Some(())
    }

    fn loop_body(&mut self, n: Node<'_>, depth: usize) -> Option<()> {
        if n.child_by_field_name("alternative").is_some() {
            return None;
        }
        let body = n.child_by_field_name("body")?;
        let post_test = n.kind() == "do_statement";
        let condition = n.child_by_field_name("condition");
        let known = condition.and_then(|c| constant(c, self.source));
        let item = if n.kind() == "foreach_statement" {
            self.block(n, "iterate")?;
            self.read(n.child_by_field_name("right")?, 0)?;
            let id = n.child_by_field_name("left")?;
            Some((self.name(id)?, id))
        } else {
            None
        };
        let header = self.block(n, "loop")?;
        let before = self.env.clone();
        if !post_test && item.is_none() {
            self.read(condition?, 0)?;
            if self.env != before {
                return None; // A mutating test also runs on the exit edge.
            }
            if known == Some(false) {
                return Some(());
            }
        }
        self.block(body, "body")?;
        if let Some((name, id)) = item {
            if self.env.contains_key(name) {
                return None;
            }
            self.define(name, id, "unknown", None)?;
        }
        self.statement(body, depth)?;
        if let Some((name, _)) = item {
            self.env.remove(name);
        }
        if self.tail.is_none() {
            if !post_test && known != Some(true) {
                self.tail = Some(header);
                self.env = before;
            }
            return Some(());
        }
        if post_test {
            self.block(n, "test")?;
            self.read(condition?, 0)?;
            if known == Some(false) {
                return Some(());
            }
        }
        let back = self.tail.replace(header)?;
        self.flow.blocks[back].next.push(header);
        let after = std::mem::replace(&mut self.env, before);
        for (&name, &last) in &after {
            let first = self.env.get(name).copied();
            if first != Some(last) {
                self.define(name, n, "phi", Some([first, Some(last)]))?;
                if let Some(first) = first {
                    self.loop_inputs(header, first, self.env[name]);
                }
            }
        }
        if post_test {
            self.tail = Some(back);
            self.env = after;
        }
        if known == Some(true) {
            self.tail = None;
        }
        Some(())
    }

    // Close the loop only after the surviving back edge is known. Every
    // in-loop use of the entry version may also observe a later iteration.
    fn loop_inputs(&mut self, header: usize, first: usize, joined: usize) {
        for read in &mut self.flow.uses {
            if read.block >= header && read.version == first {
                read.version = joined;
            }
        }
        for v in self.flow.versions.iter_mut().filter(|v| v.block > header) {
            if v.copied_from == Some(first) {
                v.copied_from = Some(joined);
            }
            if let Some(inputs) = &mut v.inputs {
                for input in inputs.iter_mut().flatten() {
                    if *input == first {
                        *input = joined;
                    }
                }
            }
        }
    }

    // A C# extension can take 'this ref'. The syntax does not distinguish it
    // from a regular method, so only this binding loses its known source.
    fn possible_write(&mut self, mut target: Node<'_>) -> Option<()> {
        while matches!(
            target.kind(),
            "parenthesized_expression" | "member_access_expression"
        ) {
            target = children(target).next()?;
        }
        if let Some(name) = self.name(target)
            && self.env.contains_key(name)
        {
            self.define(name, target, "unknown", None)?;
        }
        Some(())
    }

    fn read(&mut self, n: Node<'_>, depth: usize) -> Option<()> {
        if depth > 24 {
            return None;
        }
        match n.kind() {
            "identifier" => {
                let name = self.name(n)?;
                if name == "eval" && matches!(self.lang, "javascript" | "typescript" | "tsx") {
                    return None;
                }
                if let Some(&version) = self.env.get(name) {
                    if self.flow.uses.len() >= LIMIT {
                        return None;
                    }
                    self.flow.uses.push(Read {
                        name: name.into(),
                        line: line(n),
                        block: self.tail?,
                        version,
                        byte: n.start_byte(),
                        sources: None,
                    });
                } else if self.declared.iter().any(|(id, _)| *id == name) {
                    return None; // Read before a block-scoped declaration.
                }
                return Some(());
            }
            "member_access_expression" if syntax::call_target(n.parent()?) == Some(n) => {
                let receiver = n.child_by_field_name("expression")?;
                self.read(receiver, depth + 1)?;
                return self.possible_write(receiver);
            }
            "attribute" | "member_expression" | "member_access_expression" | "field_expression" => {
                return self.read(n.named_child(0)?, depth + 1);
            }
            "argument"
                if n.children(&mut n.walk())
                    .any(|c| matches!(c.kind(), "ref" | "out")) =>
            {
                let target = children(n).last()?;
                self.name(target)?;
                return self.possible_write(target);
            }
            "prefix_unary_expression" | "unary_expression" if n.child(0)?.kind() == "!" => {}
            "object_creation_expression" if n.child_by_field_name("initializer").is_none() => {
                return self.read(n.child_by_field_name("arguments")?, depth + 1);
            }
            "call"
            | "new_expression"
            | "not_operator"
            | "call_expression"
            | "invocation_expression"
            | "argument"
            | "arguments"
            | "argument_list"
            | "parenthesized_expression"
            | "binary_expression"
            | "binary_operator"
            | "comparison_operator"
            | "boolean_operator"
            | "await"
            | "await_expression"
            | "arrow_expression_clause"
            | "string"
            | "concatenated_string"
            | "string_literal" => {}
            "integer_literal" | "integer" | "number" | "float" | "float_literal"
            | "real_literal" | "boolean_literal" | "true" | "false" | "null_literal" | "null"
            | "none" | "this" | "self" | "string_fragment" | "string_content" | "string_start"
            | "string_end" | "escape_sequence" => return Some(()),
            _ => return None,
        }
        for child in n
            .named_children(&mut n.walk())
            .filter(|c| !c.is_extra() && n.child_by_field_name("name") != Some(*c))
        {
            self.read(child, depth + 1)?;
        }
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn selected_definition_tracks_each_write_until_the_next_one() {
        for (file, source) in [
            (
                "a.cs",
                "class C {\nvoid run(int x) {\nvar y = pick(x);\nuseIt(y);\ny = fresh();\nuseIt(y);\n}}",
            ),
            (
                "a.py",
                "# comment\ndef run(x):\n y = pick(x)\n useIt(y)\n y = fresh()\n useIt(y)\n",
            ),
            (
                "a.js",
                "\nfunction run(x){\nlet y = pick(x);\nuseIt(y);\ny = fresh();\nuseIt(y);\n}",
            ),
            (
                "a.ts",
                "\nconst run = (x: number) => {\nlet y = pick(x);\nuseIt(y);\ny = fresh();\nuseIt(y);\n}",
            ),
            (
                "a.rs",
                "\nfn run(x: i32){\nlet mut y = pick(x);\nuse_it(y);\ny = fresh();\nuse_it(y);\n}",
            ),
        ] {
            assert!(analyze(file, source, 1, "run").is_none());
            assert!(analyze(file, source, 2, "other").is_none());
            let flow = analyze(file, source, 2, "run").expect(file);
            assert_eq!(flow.unique_source("y", 4), Some(3), "{file}");
            assert_eq!(flow.unique_source("y", 5), None);
            assert_eq!(flow.unique_source("y", 6), Some(5));
            let report = flow.report(Some("y"));
            assert_eq!(report["incomplete"], false);
            assert_eq!(report["versions"].as_array().unwrap().len(), 2);
            assert_eq!(report["uses"][1]["version"], report["versions"][1]["id"]);
            assert_eq!(flow.report(Some("x"))["versions"][0]["kind"], "parameter");
        }
    }

    #[test]
    fn branch_join_reports_both_versions_and_no_unique_source() {
        let source =
            "def run(ok):\n y = first('private input')\n if ok:\n  y = other()\n save(y)\n";
        let flow = analyze("a.py", source, 1, "run").unwrap();
        let report = flow.report(Some("y"));
        assert_eq!(report["incomplete"], false);
        assert!(!report.to_string().contains("private input"));
        let blocks = report["blocks"].as_array().unwrap();
        let branch = blocks.iter().find(|b| b["kind"] == "branch").unwrap();
        assert_eq!(branch["line"], 3);
        assert_eq!(branch["next"].as_array().unwrap().len(), 2);
        let versions = &report["versions"];
        assert_eq!(versions[2]["kind"], "phi");
        assert_eq!(
            versions[2]["inputs"],
            json!([versions[1]["id"], versions[0]["id"]])
        );
        assert_eq!(
            blocks[versions[2]["block"].as_u64().unwrap() as usize]["kind"],
            "join"
        );
        assert_eq!(report["uses"][0]["version"], versions[2]["id"]);
        assert_eq!(flow.unique_source("y", 5), None);
    }

    #[test]
    fn only_a_surviving_arm_reaches_the_use() {
        for (file, source) in [
            (
                "a.cs",
                "class C {void run(bool ok){\nvar y = first();\nif(ok){y = other(); return;}\nsave(y);\n}}",
            ),
            (
                "a.rs",
                "fn run(ok: bool){\nlet mut y = first();\nif ok {y = other(); return;}\nsave(y);\n}",
            ),
            (
                "a.ts",
                "function run(ok: boolean){\nlet y = first();\nif(ok){y = other(); throw new Error('stop');}\nsave(y);\n}",
            ),
            (
                "a.py",
                "def run(ok):\n y = first()\n if ok: y = other(); raise Error()\n save(y)\n",
            ),
        ] {
            let flow = analyze(file, source, 1, "run").expect(file);
            assert_eq!(flow.unique_source("y", 4), Some(2), "{file}");
            let report = flow.report(None);
            let exit = report["blocks"]
                .as_array()
                .unwrap()
                .iter()
                .find(|b| b["kind"] == "exit")
                .unwrap();
            assert_eq!(exit["next"], json!([]));
        }
    }

    #[test]
    fn shadowed_rust_let_does_not_replace_the_outer_binding() {
        let flow = analyze(
            "a.rs",
            "fn run(){\nlet y = first();\n{let y = other();\nsave(y);}\nsave(y);\n}",
            1,
            "run",
        )
        .unwrap();
        assert_eq!(flow.unique_source("y", 4), Some(3));
        assert_eq!(flow.unique_source("y", 5), Some(2));
    }

    #[test]
    fn js_var_is_function_scoped_but_let_is_lexical() {
        for (binding, expected) in [("var", None), ("let", Some(2))] {
            let code = format!(
                "function run(ok){{\nvar y = first();\nif(ok){{{binding} y=second();}}\nsave(y);\n}}"
            );
            let flow = analyze("a.js", &code, 1, "run").unwrap();
            assert_eq!(flow.unique_source("y", 4), expected, "{binding}");
            assert_eq!(flow.report(None)["incomplete"], false);
        }
    }

    #[test]
    fn constant_conditions_prune_unreachable_reads_and_writes() {
        let code = "class C {void run(){\nvar y=load();\nif(false) y=other();\nsave(y);\nif(true) return;\nsave(y);\n}}";
        let flow = analyze("a.cs", code, 1, "run").unwrap();
        assert_eq!(flow.unique_source("y", 4), Some(2));
        assert_eq!(flow.unique_source("y", 6), None);
    }

    #[test]
    fn read_origins_follow_lexical_identity_and_only_live_join_inputs() {
        for (middle, expected) in [
            ("{ let v=b; }", json!(["a"])),
            ("{ v=b; }", json!(["b"])),
            ("{ v=(b); }", json!(["b"])),
            ("if(ok) v=b; else v=b;", json!(["b"])),
            ("if(ok) v=b;", json!(["a", "b"])),
            ("if(ok) { v=b; return 0; }", json!(["a"])),
            ("if(false) v=b;", json!(["a"])),
        ] {
            let code = format!("function run(ok,a,b) {{ let v=a; {middle} return v; }}");
            let flow = analyze("a.js", &code, 1, "run").unwrap();
            let report = flow.report(Some("v"));
            assert_eq!(report["uses"][0]["sources"], expected, "{middle}: {report}");
        }
    }

    #[test]
    fn loop_headers_include_zero_and_later_iterations_but_not_dead_bodies() {
        for (middle, expected) in [
            ("while(ok) { ok=false; }", json!(["a"])),
            ("while(ok) { v=b; }", json!(["a", "b"])),
            ("while(false) { v=b; }", json!(["a"])),
            ("do { v=b; } while(false);", json!(["b"])),
            ("while(ok) { v=w; w=b; }", json!(["a", "b", "c"])),
            ("do { v=w; w=b; } while(ok);", json!(["b", "c"])),
            ("while(ok) { if (other) v=b; }", json!(["a", "b"])),
            ("while(ok) { while(other) v=b; }", json!(["a", "b"])),
            ("while(ok) { v=b; return 0; }", json!(["a"])),
        ] {
            let code = format!("function run(ok,a,b,c) {{ let v=a, w=c; {middle} return v; }}");
            let flow = analyze("a.js", &code, 1, "run").unwrap();
            let report = flow.report(Some("v"));
            assert_eq!(report["incomplete"], false, "{middle}: {report}");
            assert_eq!(report["uses"][0]["sources"], expected, "{middle}: {report}");
        }
    }

    #[test]
    fn a_repeated_var_declaration_does_not_assign_undefined() {
        let code = "function run(a) { var v=a; { var v; } return v; }";
        let flow = analyze("a.js", code, 1, "run").unwrap();
        assert_eq!(
            flow.sources(code.rfind("v;").unwrap()),
            Some(vec!["a".into()])
        );
    }

    #[test]
    fn unresolved_or_unassigned_inputs_prevent_unique_origins() {
        for middle in [
            "if(ok) v=a;",
            "v=a; Reset(ref v);",
            "v=a; while(ok) Reset(out v);",
        ] {
            let code = format!(
                "class C {{ string run(bool ok, string a) {{ string v; {middle} return v; }} }}"
            );
            let report = analyze("a.cs", &code, 1, "run").unwrap().report(Some("v"));
            assert_eq!(
                report["uses"][0]["sources"],
                json!(["?"]),
                "{middle}: {report}"
            );
        }
    }

    #[test]
    fn unsupported_loop_control_and_closures_fail_closed() {
        for middle in [
            "while(ok){v=b;break;}",
            "while(ok){v=b;continue;}",
            "while(ok){try{v=b;}finally{v=a;}}",
            "const f=()=>{v=b};f();",
            "{return v;let v=b;}",
        ] {
            let code = format!("function run(ok,a,b) {{ let v=a; {middle} return v; }}");
            let flow = analyze("a.js", &code, 1, "run").unwrap();
            let report = flow.report(Some("v"));
            assert_eq!(report["incomplete"], true, "{middle}: {report}");
            assert!(
                report["uses"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|u| u["sources"].is_null())
            );
        }
    }

    #[test]
    fn constructor_reads_survive_a_foreach_over_a_parameter() {
        let code = "class Board { string[] log;
            public Board(string[] events) {
                this.log = events;
                foreach(var e in events) { Consume(e); }
                Save(events);
            }
        }";
        let report = analyze("a.cs", code, 2, "Board")
            .unwrap()
            .report(Some("events"));
        assert_eq!(report["incomplete"], false, "{report}");
        assert_eq!(report["uses"].as_array().unwrap().len(), 3);
    }

    #[test]
    fn a_throwing_guard_does_not_obscure_the_only_definition() {
        let code = "class C {void run(bool ok){\nint y;\nif(!ok) throw new Exception(); else y=load();\nsave(y);\n}}";
        let flow = analyze("a.cs", code, 1, "run").unwrap();
        assert_eq!(flow.unique_source("y", 4), Some(3));
        assert_eq!(flow.report(None)["incomplete"], false);
    }

    #[test]
    fn hidden_writes_and_uninitialized_shadows_cannot_reuse_outer_values() {
        for (file, code) in [
            (
                "a.cs",
                "class C {void run(){\nvar y=load();\nchange(++y);\nsave(y);\n}}",
            ),
            (
                "a.js",
                "function run(){\nlet y=first();\neval('y = other()');\nsave(y);\n}",
            ),
            (
                "a.js",
                "function run(){\nlet y=first();\n{\nsave(y);\nlet y=other();}\n}",
            ),
        ] {
            assert_eq!(
                analyze(file, code, 1, "run").unwrap().unique_source("y", 4),
                None,
                "{code}"
            );
        }
    }

    #[test]
    fn csharp_receiver_and_ref_calls_only_kill_the_affected_binding() {
        for call in [
            "amount.Reset();",
            "(amount).Reset();",
            "@amount.Reset();",
            "Reset(ref amount);",
            "Reset(out amount);",
            "Reset(x: ref amount);",
        ] {
            let source = format!(
                "class C {{void run(){{\nint amount = Get();\nint other = Get();\n{call}\nSave(amount);\nSave(other);\namount = Get();\nSave(amount);\n}}}}\nstatic class Ext {{public static void Reset(this ref int x) => x = 0;}}"
            );
            let flow = analyze("a.cs", &source, 1, "run").unwrap();
            assert_eq!(flow.unique_source("amount", 5), None, "{call}");
            assert_eq!(flow.unique_source("other", 6), Some(3), "{call}");
            assert_eq!(flow.unique_source("amount", 8), Some(7), "{call}");
        }
    }

    #[test]
    fn csharp_ref_to_one_local_keeps_the_other_source() {
        let source = "class C {void run(){\nint amount = Get();\nint copy = amount;\nReset(ref copy);\nSave(amount);\nSave(copy);\n}}";
        let flow = analyze("a.cs", source, 1, "run").unwrap();
        assert_eq!(flow.unique_source("amount", 5), Some(2));
        assert_eq!(flow.unique_source("copy", 6), None);
    }

    #[test]
    fn copying_an_opaque_call_preserves_slice_resolution_until_a_join() {
        for (middle, expected) in [("", None), ("if (ok) w=b;", Some(vec!["?".into()]))] {
            let code =
                format!("function run(a,b,ok) {{ let v=id(a); let w=v; {middle} return w; }}");
            let flow = analyze("a.js", &code, 1, "run").unwrap();
            assert_eq!(
                flow.sources(code.rfind("w;").unwrap()),
                expected,
                "{middle}"
            );
        }
    }

    #[test]
    fn loop_back_edges_reach_reads_before_the_write_and_respect_shadowing() {
        let code = "function run(a,b,ok) {
            let v=a;
            while(ok) {
                read(v);
                { let v=b; read(v); }
                v=b;
            }
            return v;
        }";
        let flow = analyze("a.js", code, 1, "run").unwrap();
        let report = flow.report(Some("v"));
        assert_eq!(report["uses"][0]["sources"], json!(["a", "b"]));
        assert_eq!(report["uses"][1]["sources"], json!(["b"]));
        assert_eq!(report["uses"][2]["sources"], json!(["a", "b"]));
        assert_eq!(flow.unique_source("v", 4), None);
    }

    #[test]
    fn unknown_writes_and_loops_cannot_prove_a_transfer() {
        let code = "function run(ok){\nlet y = first();\nwhile(ok){y = other();}\nsave(y);\n}";
        let flow = analyze("a.js", code, 1, "run").unwrap();
        assert_eq!(flow.unique_source("y", 4), None);
        assert_eq!(flow.report(Some("y"))["uses"][0]["sources"], json!(["?"]));
        for middle in [
            "while(ok){y = other(); break;}",
            "y++;",
            "if(ok && (y = other())){}",
            "const f = () => y = 2; f();",
        ] {
            let code = format!("function run(ok){{\nlet y = first();\n{middle}\nsave(y);\n}}");
            let flow = analyze("a.js", &code, 1, "run").unwrap();
            assert_eq!(flow.unique_source("y", 4), None, "{middle}");
            assert_eq!(flow.report(None)["incomplete"], true);
        }
        let source = "class C {void run(){\nvar y=first();\nchange(ref y);\nsave(y);\n}}";
        assert_eq!(
            analyze("a.cs", source, 1, "run")
                .unwrap()
                .unique_source("y", 4),
            None
        );
    }

    #[test]
    fn ambiguous_coordinates_are_not_proof() {
        assert!(analyze("a.cs", "class C {void run(){} void run(int x){}}", 1, "run").is_none());
        for code in [
            "function run(){\nlet y=first(); y=other();\nsave(y);\n}",
            "function run(){\nlet y=first();\nsave(y); save(y);\n}",
        ] {
            let flow = analyze("a.js", code, 1, "run").unwrap();
            assert_eq!(flow.report(None)["incomplete"], false);
            assert_eq!(flow.unique_source("y", 3), None);
        }
    }

    #[test]
    fn partial_reports_have_bounded_output_and_no_proof() {
        let source = format!(
            "function run(){{\nlet y=first();\nsave(y);\n{}\nsave(y);\n}}",
            "useIt(y);\n".repeat(1000)
        );
        let flow = analyze("a.js", &source, 1, "run").unwrap();
        assert_eq!(flow.unique_source("y", 3), None);
        let report = flow.report(None);
        assert_eq!(report["incomplete"], true);
        assert!(report["blocks"].as_array().unwrap().len() <= 128);
        assert!(report["uses"].as_array().unwrap().len() <= 128);
    }
}
