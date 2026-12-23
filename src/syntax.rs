//! Source-local declarations and unresolved references. Resolution belongs to the project index.

#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub(crate) struct Parsed {
    pub(crate) defs: Vec<Def>,
    pub(crate) refs: Vec<Ref>,
}

#[derive(Debug, Default, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub(crate) struct Def {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(crate) symbol_id: String,
    pub(crate) name: String,
    pub(crate) qualified: String,
    pub(crate) kind: String,
    pub(crate) line: u32,
    pub(crate) end: u32,
    pub(crate) signature: Option<String>,
}

#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub(crate) struct Ref {
    pub(crate) owner: usize,
    pub(crate) name: String,
    pub(crate) kind: String,
    pub(crate) line: u32,
    pub(crate) col: u32,
    /// Empty for a bare name. Python keeps leading dots, Go the full import path.
    /// Rust paths are slash-separated, retaining self/super, with <crate> for the root.
    /// A Rust method's receiver type follows its module as ::Type.
    /// A self/this call may only resolve on its own type in the same file.
    pub(crate) module: String,
}

use tree_sitter::Node;

/// Cumulative byte surplus at each non-ASCII character end. Both coordinates
/// are absolute in the original document (including its BOM and CRLF).
pub(crate) struct Offsets(Vec<(u32, u32)>);

impl Offsets {
    pub(crate) fn new(source: &str) -> Self {
        let mut extra = 0;
        Self(
            source
                .char_indices()
                .filter(|(_, c)| !c.is_ascii())
                .map(|(i, c)| {
                    extra += (c.len_utf8() - c.len_utf16()) as u32;
                    ((i + c.len_utf8()) as u32, extra)
                })
                .collect(),
        )
    }

    pub(crate) fn span(&self, n: Node<'_>) -> [u32; 2] {
        [n.start_byte() as u32, n.end_byte() as u32].map(|pos| {
            let i = self.0.partition_point(|(end, _)| *end <= pos);
            pos - self.0[..i].last().map_or(0, |p| p.1)
        })
    }

    pub(crate) fn byte(&self, unit: u32) -> usize {
        let i = self.0.partition_point(|(end, extra)| end - extra <= unit);
        unit as usize + self.0[..i].last().map_or(0, |p| p.1 as usize)
    }
}

#[test]
fn sites26_positions_use_original_utf16_offsets() {
    let source = "\u{feff}class A { m(){\r\n/*🚲*/ f(); f(); } }";
    let mut positions = Vec::new();
    let offsets = Offsets::new(source);
    inspect("typescript", source, |_, node| {
        if node.kind() == "call_expression" {
            let span = offsets.span(node);
            assert_eq!(
                span.map(|i| offsets.byte(i)),
                [node.start_byte(), node.end_byte()]
            );
            positions.push(span);
        }
    });
    let first = source.split("f()").next().unwrap().encode_utf16().count() as u32;
    assert_eq!(positions, [[first, first + 3], [first + 5, first + 8]]);
}

pub(crate) fn language(path: &str) -> Option<&'static str> {
    Some(
        match path.rsplit_once('.')?.1.to_ascii_lowercase().as_str() {
            "py" | "pyi" | "pyw" => "python",
            "rs" => "rust",
            "go" => "go",
            "js" | "jsx" | "mjs" | "cjs" => "javascript",
            "ts" | "mts" | "cts" => "typescript",
            "tsx" => "tsx",
            "cs" | "csx" => "csharp",
            "java" => "java",
            "php" | "phtml" => "php",
            "c" | "h" => "c",
            "cc" | "cpp" | "cxx" | "hpp" | "hxx" | "hh" | "ipp" => "cpp",
            _ => return None,
        },
    )
}

pub(crate) fn parse(lang: &str, source: &str) -> Parsed {
    inspect(lang, source, |_, _| {})
}

pub(crate) fn tree(lang: &str, source: &str) -> Option<tree_sitter::Tree> {
    let grammar = match lang {
        "python" => tree_sitter_python::LANGUAGE,
        "rust" => tree_sitter_rust::LANGUAGE,
        "go" => tree_sitter_go::LANGUAGE,
        "javascript" => tree_sitter_javascript::LANGUAGE,
        "typescript" => tree_sitter_typescript::LANGUAGE_TYPESCRIPT,
        "tsx" => tree_sitter_typescript::LANGUAGE_TSX,
        "csharp" => tree_sitter_c_sharp::LANGUAGE,
        "java" => tree_sitter_java::LANGUAGE,
        "php" => tree_sitter_php::LANGUAGE_PHP,
        "c" => tree_sitter_c::LANGUAGE,
        "cpp" => tree_sitter_cpp::LANGUAGE,
        _ => return None,
    };
    let mut parser = tree_sitter::Parser::new();
    parser
        .set_language(&grammar.into())
        .expect("bundled grammar");
    parser.parse(source, None)
}

pub(crate) fn inspect(lang: &str, source: &str, mut visit: impl FnMut(&Def, Node<'_>)) -> Parsed {
    let Some(tree) = tree(lang, source) else {
        return Parsed::default();
    };
    let mut file = File {
        source,
        parsed: Parsed::default(),
        imports: vec![],
        locals: Default::default(),
    };
    file.parsed.defs.push(Def {
        symbol_id: String::new(),
        name: "<module>".into(),
        qualified: "<module>".into(),
        kind: "file".into(),
        line: 1,
        end: source.lines().count().max(1) as u32,
        signature: None,
    });
    // Traverse without recursion. Each named declaration owns exactly its AST range.
    let mut scopes = Vec::new();
    let mut cursor = tree.walk();
    loop {
        let n = cursor.node();
        if n.is_named() && !n.is_missing() {
            while scopes.last().is_some_and(|&(_, end)| n.start_byte() >= end) {
                let (done, _) = scopes.pop().unwrap();
                while file
                    .imports
                    .last()
                    .is_some_and(|binding| binding.owner == done)
                {
                    file.imports.pop();
                }
            }
            let owner = scopes.last().map_or(0, |&(id, _)| id);
            if lang == "rust" {
                while file
                    .imports
                    .last()
                    .is_some_and(|item| item.end <= n.start_byte())
                {
                    file.imports.pop();
                }
                file.rust_local(owner, n);
            }
            if let Some(def) = file.declaration(n, owner) {
                let end = match n.kind() {
                    "file_scoped_namespace_declaration" => source.len(),
                    _ => n.end_byte(),
                };
                let index = file.parsed.defs.len();
                if def.kind != "variable" {
                    scopes.push((index, end));
                }
                file.parsed.defs.push(def);
                if n.kind() == "impl_item"
                    && let Some(base) = n.child_by_field_name("trait").and_then(identifier)
                {
                    file.push(base, index, "implements", file.text(base), "");
                } else if let Some(bases) = n.child_by_field_name("superclasses") {
                    for base in bases
                        .named_children(&mut bases.walk())
                        .filter_map(identifier)
                    {
                        file.push(base, index, "extends", file.text(base), "");
                    }
                }
            } else {
                visit(&file.parsed.defs[owner], n);
                file.reference(n, owner);
            }
        }
        if cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return file.parsed;
            }
        }
    }
}

struct File<'a> {
    source: &'a str,
    parsed: Parsed,
    imports: Vec<Import<'a>>,
    locals: std::collections::HashMap<&'a str, Vec<Local>>,
}

struct Local {
    owner: usize,
    scope: std::ops::Range<usize>,
    receiver: Option<String>,
}

struct Import<'a> {
    owner: usize,
    end: usize,
    key: String,
    module: String,
    symbol: &'a str,
}

// Only descend through names and selections. Guessing from the last identifier
// in an expression would turn calls like table[key]() into calls to key.
pub(crate) fn identifier(mut n: Node<'_>) -> Option<Node<'_>> {
    loop {
        n = match n.kind() {
            "identifier"
            | "type_identifier"
            | "property_identifier"
            | "field_identifier"
            | "name"
            | "namespace_identifier" => return Some(n),
            "field_expression" | "selector_expression" => n.child_by_field_name("field")?,
            "member_expression" => n.child_by_field_name("property")?,
            "attribute" => n.child_by_field_name("attribute")?,
            "generic_type" | "generic_name" | "pointer_type" => n.named_child(0)?,
            "generic_function" => n.child_by_field_name("function")?,
            "qualified_name"
            | "member_access_expression"
            | "conditional_access_expression"
            | "member_binding_expression"
            | "scoped_identifier"
            | "scoped_type_identifier"
            | "qualified_identifier"
            | "template_function"
            | "template_method" => n
                .child_by_field_name("name")
                .or_else(|| n.named_child(n.named_child_count().checked_sub(1)? as u32))?,
            _ => return None,
        };
    }
}

pub(crate) fn call_target(n: Node<'_>) -> Option<Node<'_>> {
    match n.kind() {
        "call"
        | "call_expression"
        | "invocation_expression"
        | "function_call_expression"
        | "method_invocation"
        | "member_call_expression"
        | "nullsafe_member_call_expression"
        | "scoped_call_expression" => n
            .child_by_field_name("function")
            .or_else(|| n.child_by_field_name("name")),
        _ => None,
    }
}

fn rust_module(path: &str) -> String {
    if path == "crate" {
        return "<crate>".into();
    }
    path.strip_prefix("crate::")
        .unwrap_or(path)
        .replace("::", "/")
}

impl<'a> File<'a> {
    fn text(&self, n: Node<'_>) -> &'a str {
        self.source.get(n.byte_range()).unwrap_or_default()
    }

    fn declaration(&self, n: Node<'_>, owner: usize) -> Option<Def> {
        let parent = &self.parsed.defs[owner];
        let mut name = n.child_by_field_name("name");
        let mut params = n.child_by_field_name("parameters");
        let mut container = None;
        let kind = match n.kind() {
            "class_definition"
            | "class_declaration"
            | "class_specifier"
            | "record_declaration"
            | "abstract_class_declaration" => "class",
            "struct_declaration" | "struct_item" | "struct_specifier" => "struct",
            "enum_declaration" | "enum_item" | "enum_specifier" => "enum",
            "interface_declaration" => "interface",
            "trait_item" => "trait",
            "mod_item"
            | "namespace_definition"
            | "namespace_declaration"
            | "file_scoped_namespace_declaration" => "namespace",
            "type_spec" => match n.child_by_field_name("type")?.kind() {
                "interface_type" => "interface",
                "struct_type" => "struct",
                _ => "type",
            },
            "type_alias_declaration" | "type_item" => "type",
            "impl_item" => {
                name = identifier(n.child_by_field_name("type")?);
                "impl"
            }
            "constructor_declaration" => "constructor",
            "method_declaration"
            | "method_definition"
            | "method_signature"
            | "abstract_method_signature"
            | "method_elem" => {
                if let Some(receiver) = n.child_by_field_name("receiver") {
                    container = identifier(receiver.named_child(0)?.child_by_field_name("type")?);
                }
                "method"
            }
            "function_definition"
            | "function_item"
            | "function_declaration"
            | "function_signature_item"
            | "generator_function_declaration"
            | "local_function_statement" => {
                if let Some(mut item) = n.child_by_field_name("declarator") {
                    while item.kind() != "function_declarator" {
                        item = item
                            .child_by_field_name("declarator")
                            .or_else(|| item.named_child(0))?;
                    }
                    params = item.child_by_field_name("parameters");
                    let target = item.child_by_field_name("declarator")?;
                    container = target.child_by_field_name("scope");
                    name = identifier(target);
                }
                if container.is_some()
                    || matches!(parent.kind.as_str(), "class" | "struct" | "impl" | "trait")
                {
                    "method"
                } else {
                    "function"
                }
            }
            "variable_declarator"
                if n.child_by_field_name("value").is_some_and(|v| {
                    matches!(
                        v.kind(),
                        "arrow_function" | "function_expression" | "generator_function"
                    )
                }) =>
            {
                let f = n.child_by_field_name("value")?;
                params = f
                    .child_by_field_name("parameters")
                    .or_else(|| f.child_by_field_name("parameter"));
                "function"
            }
            "field_declaration" | "property_declaration" | "public_field_definition" => "field",
            "variable_declarator" if matches!(parent.kind.as_str(), "class" | "struct") => "field",
            "variable_declarator" | "const_item" | "static_item" | "const_spec" | "var_spec"
                if owner == 0 =>
            {
                "variable"
            }
            "assignment" | "init_declarator" if owner == 0 => {
                name = n
                    .child_by_field_name("left")
                    .or_else(|| n.child_by_field_name("declarator"))
                    .filter(|id| id.kind() == "identifier");
                "variable"
            }
            _ => return None,
        };
        let name = name?;
        let label = self.text(name);
        if label.is_empty() || label.contains(['\r', '\n']) {
            return None;
        }
        let mut qualified = String::new();
        if owner != 0 {
            qualified.push_str(&parent.qualified);
            qualified.push_str("::");
        }
        if let Some(c) = container {
            qualified.push_str(self.text(c));
            qualified.push_str("::");
        }
        qualified.push_str(label);
        let end = n.end_position();
        Some(Def {
            symbol_id: String::new(),
            name: label.into(),
            qualified,
            kind: kind.into(),
            line: n.start_position().row as u32 + 1,
            end: end.row as u32 + u32::from(end.column != 0),
            signature: params.map(|v| self.text(v).to_owned()),
        })
    }

    fn push(
        &mut self,
        n: Node<'_>,
        owner: usize,
        kind: &str,
        name: &str,
        module: impl Into<String>,
    ) {
        let start = n.start_position();
        self.parsed.refs.push(Ref {
            owner,
            kind: kind.into(),
            name: name.into(),
            module: module.into(),
            line: start.row as u32 + 1,
            col: start.column as u32 + 1,
        });
    }

    fn import(
        &mut self,
        n: Node<'_>,
        owner: usize,
        module: &str,
        symbol: &'a str,
        alias: Option<Node<'_>>,
    ) {
        let name = if symbol.is_empty() { module } else { symbol };
        let key = alias.map_or_else(|| name.rsplit('/').next().unwrap_or(name), |n| self.text(n));
        self.imports.push(Import {
            owner,
            end: usize::MAX,
            key: key.into(),
            module: module.into(),
            symbol,
        });
        self.push(n, owner, "imports", name, module);
    }

    fn python_import(&mut self, n: Node<'_>, owner: usize) {
        let from = n.child_by_field_name("module_name").map(|m| self.text(m));
        for item in n.children_by_field_name("name", &mut n.walk()) {
            let path = self.text(item.child_by_field_name("name").unwrap_or(item));
            let (module, symbol) = match from {
                Some(module) => (module, path),
                None => (path, ""),
            };
            self.import(
                item,
                owner,
                module,
                symbol,
                item.child_by_field_name("alias"),
            );
        }
    }

    fn path_import(&mut self, n: Node<'_>, owner: usize, s: Node<'_>) {
        let path = self.text(s).trim_matches(['"', '\'', '<', '>', '\u{60}']);
        if n.kind() == "import_spec" {
            self.import(s, owner, path, "", n.child_by_field_name("name"));
            return;
        }
        let stem = std::path::Path::new(path)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(path);
        if let Some(clause) = n.named_child(0).filter(|c| c.kind() == "import_clause") {
            for part in clause.named_children(&mut clause.walk()) {
                match part.kind() {
                    "named_imports" => {
                        for item in part.named_children(&mut part.walk()) {
                            if let Some(sym) = item.child_by_field_name("name") {
                                self.import(
                                    item,
                                    owner,
                                    stem,
                                    self.text(sym),
                                    item.child_by_field_name("alias"),
                                );
                            }
                        }
                    }
                    "namespace_import" => self.import(part, owner, stem, "", part.named_child(0)),
                    "identifier" => self.import(part, owner, stem, "", Some(part)),
                    _ => {}
                }
            }
        } else {
            self.import(s, owner, stem, "", n.child_by_field_name("name"));
        }
    }

    fn rust_import(&mut self, owner: usize, item: Node<'_>, prefix: &str) {
        let path = match item.kind() {
            "use_as_clause" => item.child_by_field_name("path").unwrap_or(item),
            "scoped_identifier" | "identifier" => item,
            _ => return,
        };
        let raw = self.text(path);
        let (base, name) = raw.rsplit_once("::").unwrap_or(("", raw));
        let module = match (prefix, base) {
            ("", path) | (path, "") => rust_module(path),
            _ => rust_module(&format!("{prefix}::{base}")),
        };
        self.import(
            item,
            owner,
            &module,
            name,
            item.child_by_field_name("alias"),
        );
    }

    fn rust_path(&self, path: &str) -> String {
        let (head, rest) = path.split_once("::").unwrap_or((path, ""));
        let Some(binding) = self.imports.iter().rev().find(|r| r.key == head) else {
            return rust_module(path);
        };
        let mut base = if binding.module == "<crate>" || binding.module.is_empty() {
            binding.symbol.into()
        } else {
            format!("{}/{}", binding.module, binding.symbol)
        };
        if !rest.is_empty() {
            base.push('/');
            base.push_str(&rest.replace("::", "/"));
        }
        base
    }

    fn rust_receiver(&self, binding: Node<'_>) -> Option<String> {
        let mut ty = if let Some(ty) = binding.child_by_field_name("type") {
            ty
        } else {
            let mut value = binding.child_by_field_name("value")?;
            if value.kind() == "try_expression" {
                value = value.named_child(0)?;
            }
            match value.kind() {
                "struct_expression" => value.child_by_field_name("name")?,
                "call_expression" => {
                    let call = value.child_by_field_name("function")?;
                    let path = call.child_by_field_name("path")?;
                    if !matches!(self.text(call.child_by_field_name("name")?), "new" | "open")
                        || !self.text(identifier(path)?).starts_with(char::is_uppercase)
                    {
                        return None;
                    }
                    path
                }
                _ => return None,
            }
        };
        while matches!(ty.kind(), "reference_type" | "generic_type") {
            ty = ty.child_by_field_name("type")?;
        }
        if !matches!(
            ty.kind(),
            "identifier" | "type_identifier" | "scoped_identifier" | "scoped_type_identifier"
        ) {
            return None;
        }
        let ty = self.text(ty);
        Some(if let Some((module, name)) = ty.rsplit_once("::") {
            format!("{}::{name}", self.rust_path(module))
        } else if let Some(alias) = self.imports.iter().rev().find(|r| r.key == ty) {
            format!("{}::{}", alias.module, alias.symbol)
        } else {
            format!("::{ty}")
        })
    }

    fn rust_local(&mut self, owner: usize, n: Node<'_>) {
        fn body(node: Node<'_>) -> Option<Node<'_>> {
            node.child_by_field_name("body")
        }
        let scope = match n.kind() {
            // A shadowing let must not hide the old binding in its own initializer.
            "let_declaration" => n.parent().map(|block| n.end_byte()..block.end_byte()),
            "parameter" => n
                .parent()
                .and_then(|params| params.parent())
                .and_then(body)
                .map(|v| v.byte_range()),
            "closure_parameters" => n.parent().and_then(body).map(|v| v.byte_range()),
            "for_expression" => body(n).map(|v| v.byte_range()),
            "match_arm" => Some(n.byte_range()),
            "let_condition" => n
                .parent()
                .and_then(|p| {
                    if p.kind() == "let_chain" {
                        p.parent()
                    } else {
                        Some(p)
                    }
                })
                .and_then(|p| p.child_by_field_name("consequence").or_else(|| body(p)))
                .map(|v| n.end_byte()..v.end_byte()),
            _ => return,
        };
        let Some(scope) = scope else { return };
        let pattern = n.child_by_field_name("pattern").unwrap_or(n);
        // Unknown and destructured bindings still hide variables in outer blocks.
        let receiver = if pattern.kind() == "identifier"
            && matches!(n.kind(), "let_declaration" | "parameter")
        {
            self.rust_receiver(n)
        } else {
            None
        };
        for key in self
            .text(pattern)
            .split(|c: char| c != '_' && !c.is_alphanumeric())
            .filter(|s| !s.is_empty())
        {
            let stack = self.locals.entry(key).or_default();
            while stack.last().is_some_and(|b| b.scope.end <= n.start_byte()) {
                stack.pop();
            }
            stack.push(Local {
                owner,
                scope: scope.clone(),
                receiver: receiver.clone(),
            });
        }
    }

    fn reference(&mut self, n: Node<'_>, owner: usize) {
        match n.kind() {
            "import_from_statement" | "import_statement" | "import_spec" | "preproc_include" => {
                if let Some(s) = n
                    .child_by_field_name("source")
                    .or_else(|| n.child_by_field_name("path"))
                {
                    self.path_import(n, owner, s);
                } else {
                    self.python_import(n, owner);
                }
            }
            "use_declaration" => {
                let first = self.imports.len();
                if let Some(item) = n.child_by_field_name("argument") {
                    if let Some(list) = item.child_by_field_name("list") {
                        let prefix = item
                            .child_by_field_name("path")
                            .map_or("", |x| self.text(x));
                        for member in list.named_children(&mut list.walk()) {
                            self.rust_import(owner, member, prefix);
                        }
                    } else {
                        self.rust_import(owner, item, "");
                    }
                }
                if let Some(scope) = n.parent() {
                    for binding in &mut self.imports[first..] {
                        binding.end = scope.end_byte();
                    }
                }
            }
            "namespace_use_clause" | "import_declaration" => {
                if let Some(path) = n
                    .named_child(0)
                    .filter(|node| matches!(node.kind(), "scoped_identifier" | "qualified_name"))
                {
                    let mut parts = self.text(path).rsplit(['.', '\\']);
                    let name = parts.next().unwrap();
                    let module = parts.next().unwrap_or_default();
                    self.import(n, owner, module, name, n.child_by_field_name("alias"));
                }
            }
            "base_list"
            | "base_clause"
            | "implements_clause"
            | "extends_clause"
            | "class_interface_clause"
            | "base_class_clause"
            | "superclass"
            | "type_list"
            | "class_heritage" => {
                if n.kind() == "type_list"
                    && !n.parent().is_some_and(|p| {
                        matches!(p.kind(), "super_interfaces" | "extends_interfaces")
                    })
                {
                    return;
                }
                let relation = if matches!(
                    n.kind(),
                    "implements_clause" | "class_interface_clause" | "base_list"
                ) || n.parent().is_some_and(|p| p.kind() == "super_interfaces")
                {
                    "implements"
                } else {
                    "extends"
                };
                for child in n.named_children(&mut n.walk()).filter_map(identifier) {
                    self.push(child, owner, relation, self.text(child), "");
                }
            }
            "object_creation_expression" | "new_expression" => {
                if let Some(t) = n
                    .child_by_field_name("type")
                    .or_else(|| n.child_by_field_name("constructor"))
                    .and_then(identifier)
                {
                    self.push(t, owner, "instantiates", self.text(t), "");
                }
            }
            _ => {
                if let Some(target) = call_target(n) {
                    self.call(owner, n, target);
                }
            }
        }
    }

    fn call(&mut self, owner: usize, n: Node<'_>, target: Node<'_>) {
        let Some(id) = identifier(target) else { return };
        let mut name = self.text(id);
        let mut module = String::new();
        let import = |key: &str| self.imports.iter().rev().find(|r| r.key == key);
        let local = |key: &str| {
            self.locals
                .get(key)?
                .iter()
                .rev()
                .find(|b| b.owner == owner && b.scope.contains(&n.start_byte()))
        };
        let target = if target.kind() == "generic_function" {
            target.child_by_field_name("function").unwrap_or(target)
        } else {
            target
        };
        let receiver = match target.kind() {
            "scoped_identifier" => target.child_by_field_name("path"),
            "qualified_identifier" => target.child_by_field_name("scope"),
            "field_expression" => target
                .child_by_field_name("argument")
                .or_else(|| target.child_by_field_name("value")),
            "member_expression" | "attribute" => target.child_by_field_name("object"),
            "selector_expression" => target.child_by_field_name("operand"),
            "member_access_expression" => target.child_by_field_name("expression"),
            "conditional_access_expression" => target.child_by_field_name("condition"),
            _ => n
                .child_by_field_name("object")
                .or_else(|| n.child_by_field_name("scope")),
        };
        if let Some(receiver) = receiver {
            let prefix = self.text(receiver);
            if target.kind() == "scoped_identifier" && prefix != "Self" {
                module = self.rust_path(prefix);
            } else if matches!(prefix, "self" | "Self" | "this" | "$this") {
                module = "<self>".into();
            } else if let Some(binding) = local(prefix) {
                let Some(ty) = &binding.receiver else { return };
                module.clone_from(ty);
            } else if let Some(binding) = import(prefix) {
                module.clone_from(&binding.module);
                if target.kind() == "attribute" && !binding.symbol.is_empty() {
                    if !module.ends_with('.') {
                        module.push('.');
                    }
                    module.push_str(binding.symbol);
                }
            } else {
                // A method on an unknown object is not a bare function call.
                return;
            }
        } else if local(name).is_some() {
            return;
        } else if let Some(binding) = import(name)
            && !binding.symbol.is_empty()
        {
            module.clone_from(&binding.module);
            name = binding.symbol;
        }
        self.push(id, owner, "calls", name, module);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refresh_sites(source: &str) -> Vec<(u32, String)> {
        parse("rust", source)
            .refs
            .into_iter()
            .filter(|r| r.kind == "calls" && r.name == "refresh")
            .map(|r| (r.line, r.module))
            .collect()
    }

    #[test]
    fn rust_local_methods_keep_the_type_and_module() {
        assert_eq!(
            refresh_sites(
                "use crate::Root as R; fn f(x:&R) { x.refresh(); let r=crate::Root::new(); r.refresh(); }"
            ),
            [(1, "<crate>::Root".into()), (1, "<crate>::Root".into())]
        );
        let source = "use crate::storage::Engine as Db;
fn run(store: &mut Db) {
    let mut index = index::Engine::open(root)?;
    index.refresh(root)?;
    store.refresh(root)?;
    let i: other::Engine = factory();
    i.refresh();
    let local = Local::new();
    local.refresh();
    let item = crate::storage::Record { id: 1 };
    item.refresh();
}";
        assert_eq!(
            refresh_sites(source),
            [
                (4, "index::Engine".into()),
                (5, "storage::Engine".into()),
                (7, "other::Engine".into()),
                (9, "::Local".into()),
                (11, "storage::Record".into())
            ]
        );
    }

    #[test]
    fn rust_block_import_does_not_change_outer_receiver() {
        let source = "use crate::a::Engine;
fn run() {
    { use crate::b::Engine; let b = Engine::new(); b.refresh(); }
    let a = Engine::new(); a.refresh();
}";
        assert_eq!(
            refresh_sites(source),
            [(3, "b::Engine".into()), (4, "a::Engine".into())]
        );
    }

    #[test]
    fn rust_let_chain_shadows_the_receiver_through_its_body() {
        let source = "fn run() {
    let item = a::Engine::new();
    if let Some(item) = alt && item.refresh() { item.refresh(); }
    item.refresh();
}";
        assert_eq!(refresh_sites(source), [(4, "a::Engine".into())]);
    }

    #[test]
    fn rust_receiver_scope_excludes_unknown_and_shadowed_types() {
        let source = "fn run() {
    let item = src::Store::new();
    { let item = unknown(); item.refresh(); }
    let callback = |item| item.refresh();
    for item in list { item.refresh(); }
    if let Some(item) = v { item.refresh(); }
    match v { Some(item) => item.refresh(), None => {} }
    item.refresh();
    let item = src::Store::get_other();
    item.refresh();
}
fn elsewhere() { item.refresh(); }";
        assert_eq!(refresh_sites(source), [(8, "src::Store".into())]);
    }

    #[test]
    fn rust_local_closures_hide_same_named_functions_until_block_end() {
        let parsed = parse(
            "rust",
            "fn caller() {
    { let mut run = || 42; run(); }
    run();
}",
        );
        let lines: Vec<_> = parsed
            .refs
            .iter()
            .filter(|r| r.name == "run")
            .map(|r| r.line)
            .collect();
        assert_eq!(lines, [3]);
    }

    #[test]
    fn rust_paths_keep_all_module_components_including_relative_scopes() {
        for (binding, call, expected) in [
            ("", "crate::billing::pricing::rate", "billing/pricing"),
            (
                "use crate::billing::pricing::rate;",
                "rate",
                "billing/pricing",
            ),
            (
                "use crate::billing::pricing::{rate as pay};",
                "pay",
                "billing/pricing",
            ),
            (
                "use crate::billing::{pricing::rate};",
                "rate",
                "billing/pricing",
            ),
            (
                "use crate::billing::pricing as p;",
                "p::rate",
                "billing/pricing",
            ),
            (
                "use crate::billing as b;",
                "b::pricing::rate",
                "billing/pricing",
            ),
            ("", "self::pricing::rate", "self/pricing"),
            (
                "use super::super::pricing::rate;",
                "rate",
                "super/super/pricing",
            ),
            ("", "crate::rate", "<crate>"),
            ("", "self::rate", "self"),
            ("", "super::rate", "super"),
        ] {
            let p = parse("rust", &format!("{binding} fn checkout() {{ {call}(); }}"));
            let site = p.refs.iter().find(|r| r.kind == "calls").unwrap();
            assert_eq!(site.name, "rate", "{binding} {call}");
            assert_eq!(site.module, expected, "{binding} {call}");
            if call == "rate" {
                assert!(
                    p.refs
                        .iter()
                        .any(|r| r.kind == "imports" && r.module == expected && r.name == "rate")
                );
            }
        }
    }

    #[test]
    fn package_names_and_relative_import_levels_survive_resolution() {
        for (lang, source, expected) in [
            (
                "python",
                "from ..billing.pricing import rate\nrate()",
                "..billing.pricing",
            ),
            (
                "python",
                "from . import pricing\npricing.rate()",
                ".pricing",
            ),
            (
                "python",
                "from billing import pricing as p\np.rate()",
                "billing.pricing",
            ),
            (
                "python",
                "import billing.pricing\nbilling.pricing.rate()",
                "billing.pricing",
            ),
            (
                "go",
                "package client; import \"example.com/shop/pricing\"; func total(){ pricing.rate() }",
                "example.com/shop/pricing",
            ),
            (
                "go",
                "package client; import p \"shop/pricing\"; func total(){ p.rate() }",
                "shop/pricing",
            ),
        ] {
            let p = parse(lang, source);
            let site = p.refs.iter().find(|r| r.kind == "calls").unwrap();
            assert_eq!(site.name, "rate");
            assert_eq!(site.module, expected, "{p:?}");
        }
    }

    #[test]
    fn unknown_receivers_are_not_global_calls_and_self_is_local() {
        for (lang, src) in [
            (
                "python",
                "class Cart:\n    def run(self, obj):\n        obj.save()\n        self.obj.save()\n        self.save()",
            ),
            ("java", "class Cart {void run() {obj.save(); this.save();}}"),
            (
                "php",
                "<?php class Cart {function run() {$obj->save(); $this->save();}}",
            ),
            ("javascript", "class Cart {run(){obj.save();this.save();}}"),
            (
                "csharp",
                "class Cart { void Run() { obj?.save(); this.save(); } }",
            ),
            ("rust", "impl Cart {fn run(&self){obj.save();self.save();}}"),
            ("cpp", "void Cart::run(){obj.save();this->save();}"),
        ] {
            let p = parse(lang, src);
            let calls = p
                .refs
                .iter()
                .filter(|r| r.kind == "calls")
                .collect::<Vec<_>>();
            assert_eq!(calls.len(), 1, "{lang}: {p:?}");
            assert_eq!(calls[0].module, "<self>", "{lang}: {p:?}");
        }
        let p = parse("go", "package shop; func run(){ obj.save() }");
        assert!(!p.refs.iter().any(|r| r.kind == "calls"));
    }

    #[test]
    fn global_variables_are_searchable_without_stealing_calls() {
        for (lang, source) in [
            ("rust", "const TAX:u32=1;"),
            ("python", "TAX=1"),
            ("javascript", "const TAX=1;"),
            ("go", "package store; const TAX=1"),
            ("c", "int TAX=1;"),
        ] {
            let p = parse(lang, source);
            assert!(
                p.defs
                    .iter()
                    .any(|d| d.name == "TAX" && d.kind == "variable"),
                "{lang}: {p:?}"
            );
        }
        let p = parse(
            "python",
            "TAX=rate()\ndef total():\n    n = rate()\n    return n",
        );
        let callers = p
            .refs
            .iter()
            .map(|r| p.defs[r.owner].name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(callers, ["<module>", "total"]);
    }

    #[test]
    fn identifies_base_types_only_in_inheritance_clauses() {
        for (lang, source) in [
            ("python", "class Cart(Base):\n    pass"),
            ("php", "<?php class Cart extends Base {}"),
            ("java", "class Cart extends Base {}"),
        ] {
            let p = parse(lang, source);
            assert!(
                p.refs.iter().any(|r| r.kind == "extends"
                    && r.name == "Base"
                    && p.defs[r.owner].name == "Cart"),
                "{lang}: {p:?}"
            );
        }
    }

    #[test]
    fn qualified_calls_and_import_aliases_retain_the_module() {
        for (lang, src) in [
            ("rust", "use crate::pricing as p; fn total() {p::rate();}"),
            (
                "rust",
                "use crate::pricing::{rate as fee}; fn total() { fee(); }",
            ),
            ("python", "import pricing as rates\nrates.rate()"),
            (
                "typescript",
                "import { rate as fee } from './pricing'; const total=()=>fee()",
            ),
            ("javascript", "import * as p from './pricing.js'; p.rate();"),
            (
                "java",
                "import static shop.pricing.rate; class Cart { void total(){ rate(); } }",
            ),
            (
                "php",
                "<?php use function Shop\\pricing\\rate as fee; function total(){fee();}",
            ),
        ] {
            let p = parse(lang, src);
            assert!(
                p.refs
                    .iter()
                    .any(|r| r.kind == "calls" && r.module == "pricing" && r.name == "rate"),
                "{lang}: {p:?}"
            );
        }
    }

    #[test]
    fn rust_trait_impl_and_javascript_class_are_owned_by_their_types() {
        let p = parse(
            "rust",
            "struct Cart;\nimpl Price for Cart { fn total(&self) { self.rate() } }",
        );
        let edge = p
            .refs
            .iter()
            .find(|r| r.kind == "implements" && r.name == "Price")
            .unwrap();
        assert_eq!(p.defs[edge.owner].name, "Cart");
        let p = parse(
            "javascript",
            "class Cart extends Basket { total(n) { return table[key](n) } }",
        );
        assert!(
            p.refs
                .iter()
                .any(|r| r.kind == "extends" && r.name == "Basket")
        );
        assert!(!p.refs.iter().any(|r| r.kind == "calls"));
    }

    #[test]
    fn a_local_import_does_not_change_another_functions_call() {
        let p = parse(
            "python",
            "def only_here():\n    from shop import rate as fee\n    fee()\n\ndef elsewhere():\n    fee()",
        );
        let names = p
            .refs
            .iter()
            .filter(|r| r.kind == "calls")
            .map(|r| (&*r.name, &*r.module))
            .collect::<Vec<_>>();
        assert_eq!(names, [("rate", "shop"), ("fee", "")]);
    }

    #[test]
    fn python_calls_keep_the_nearest_owner_and_explicit_import() {
        let src = "from billing.pricing import rate as fee\nclass Cart:\n    def total(self, n: int):\n        # fake()\n        msg = 'fake()'\n        def nested(x):\n            return fee(x)\n        return nested(n)\n";
        let p = parse("python", src);
        let mut calls = p.refs.iter().filter(|r| r.kind == "calls");
        let first = calls.next().expect("imported call");
        let second = calls.next().expect("outer call");
        assert!(calls.next().is_none());
        assert_eq!(p.defs[first.owner].qualified, "Cart::total::nested");
        assert_eq!(
            (&*first.name, &*first.module, first.line),
            ("rate", "billing.pricing", 7)
        );
        assert_eq!((&*second.name, second.line), ("nested", 8));
        let total = &p.defs[second.owner];
        assert_eq!(
            (&*total.qualified, total.line, total.end),
            ("Cart::total", 3, 8)
        );
        assert_eq!(total.signature.as_deref(), Some("(self, n: int)"));
        assert!(
            p.refs
                .iter()
                .any(|r| r.kind == "imports" && r.module == "billing.pricing")
        );
    }

    #[test]
    fn grammars_distinguish_declarations_from_invocations() {
        for (path, lang, src) in [
            (
                "a.rs",
                "rust",
                "impl Cart { fn total(&self, n: u32) -> u32 {\n pricing::rate(n)\n} }",
            ),
            (
                "a.go",
                "go",
                "package a; import \"pricing\"; func (c *Cart) total(n int) int {\n return pricing.Rate(n)\n}",
            ),
            (
                "a.java",
                "java",
                "class Cart { int total(int n) {\n return rate(n);\n} }",
            ),
            (
                "a.php",
                "php",
                "<?php function total($n) {\n return rate($n);\n}",
            ),
            ("a.c", "c", "int total(int n) {\n return rate(n);\n}"),
            (
                "a.cpp",
                "cpp",
                "int Cart::total(int n) {\n return this->rate(n);\n}",
            ),
            (
                "a.js",
                "javascript",
                "function total(n) {\n return rate(n);\n}",
            ),
            (
                "a.ts",
                "typescript",
                "export const total = (n: number) => {\n return rate(n);\n}",
            ),
            (
                "a.tsx",
                "tsx",
                "function total(n: number) {\n return <b>{rate(n)}</b>;\n}",
            ),
            (
                "a.cs",
                "csharp",
                "namespace Shop;\nclass Cart { int total(int n) {\n return Rate(n);\n} }",
            ),
        ] {
            assert_eq!(language(path), Some(lang));
            let p = parse(lang, src);
            let calls = p
                .refs
                .iter()
                .filter(|r| r.kind == "calls")
                .collect::<Vec<_>>();
            assert_eq!(calls.len(), 1, "{lang}: {p:?}");
            let site = calls[0];
            let owner = &p.defs[site.owner];
            assert_eq!(owner.name, "total", "{lang}: {p:?}");
            assert!(owner.signature.as_deref().unwrap().contains('n'));
            assert_eq!((owner.line + 1, owner.end - 1), (site.line, site.line));
            assert!(site.name.eq_ignore_ascii_case("rate"));
            if matches!(lang, "go" | "rust") {
                assert_eq!(owner.qualified, "Cart::total");
                assert_eq!(site.module, "pricing");
            }
        }
        assert_eq!(language("opaque.custom"), None);
    }

    #[test]
    fn distinguishes_interface_implementation_and_method() {
        let p = parse(
            "csharp",
            "namespace Shop.Core;\ninterface IPrice { int Get(); }\nclass Bill : IPrice {\n public int Get() => Charge();\n}",
        );
        let edge = p.refs.iter().find(|r| r.kind == "implements").unwrap();
        assert_eq!(edge.name, "IPrice");
        assert_eq!(p.defs[edge.owner].qualified, "Shop.Core::Bill");
        assert!(
            p.defs
                .iter()
                .any(|d| d.kind == "interface" && d.name == "IPrice")
        );
        assert!(
            p.defs
                .iter()
                .any(|d| d.qualified == "Shop.Core::Bill::Get" && d.line == 4)
        );
    }
}
