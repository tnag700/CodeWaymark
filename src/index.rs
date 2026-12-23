//! Per-root incremental source index. SQLite owns one committed graph and the
//! parse results needed to relink unchanged callers when definitions move.
use super::*;
use crate::{
    DB, search,
    semantic::{self, Analysis, Analyzers},
    syntax::{self, Def, Parsed},
};
use rusqlite::params;
use std::collections::HashMap;

#[derive(Clone, Default, Serialize, Deserialize)]
struct Model {
    #[serde(default)]
    rust_version: u8,
    #[serde(default)]
    python_version: u8,
    #[serde(default)]
    typed_version: u8,
    #[serde(default)]
    callback_version: u8,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    global_using: bool,
    #[serde(default)]
    imports: Paths,
    shape: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    layout: Option<String>,
    engine: String,
    tree: Parsed,
    facts: Vec<Fact>,
    links: Vec<semantic::Link>,
}

#[derive(Clone)]
struct Unit {
    id: i64,
    hash: String,
    language: String,
    model: Model,
    // (is_link, offset in the unchanged model) -> declaration id. Only
    // references whose target moved need an override of the saved line.
    targets: BTreeMap<(bool, usize), i64>,
}

type Anchors<'a> = HashMap<(&'a str, u32), (&'a Def, u32, i64)>;

impl Unit {
    // Both endpoints must identify a unique declaration. Even the same
    // overloads may share a line before or after a formatting edit.
    fn anchors(&self, result: &Analysis) -> Option<Anchors<'_>> {
        let defs = self.model.tree.defs.get(1..)?;
        if self.model.engine != result.engine
            || result.shape.is_none()
            || self.model.shape != result.shape
            || defs.len() != result.symbols.len()
        {
            return None;
        }
        let mut anchors = Anchors::new();
        let mut destinations = BTreeSet::new();
        let mut owners = BTreeSet::new();
        for (i, (old, new)) in defs.iter().zip(&result.symbols).enumerate() {
            let name = old.name.as_str();
            // Roslyn facts omit namespaces and outer types from Type.Member.
            if result.engine == "Roslyn"
                && matches!(
                    old.kind.as_str(),
                    "class" | "struct" | "record" | "interface" | "enum" | "delegate"
                )
                && !owners.insert(name)
            {
                return None;
            }
            if old.qualified != new.name
                || old.symbol_id != new.symbol_id
                || old.kind != new.kind
                || old.signature != new.signature
                || !destinations.insert((name, new.line))
                || anchors
                    .insert((name, old.line), (old, new.line, self.node(i + 1)))
                    .is_some()
            {
                return None;
            }
        }
        Some(anchors)
    }

    // Stage a copy only after a target actually moved. Missing declarations
    // (e.g. JS object literal properties) require the whole consumer to be checked.
    fn remap(
        &self,
        path: &str,
        shifts: &HashMap<&str, Anchors<'_>>,
        fresh: &mut Units,
    ) -> Option<()> {
        let mut copy = None;
        let mut relocate = |file: &str, name: &str, old: u32, link: bool, index: usize| {
            let Some(anchors) = shifts.get(file) else {
                return Some(());
            };
            let short = view::short(name).rsplit('.').next()?;
            let &(decl, new, node) = anchors.get(&(short, old))?;
            if link {
                (decl.qualified == name).then_some(())?;
            } else if self.model.engine == "Roslyn" {
                // Facts use Type.Member. A generated record property can share
                // a line and short name with another type's explicit field.
                let (owner, _) = name.rsplit_once('.')?;
                let (declaring_type, _) = decl.qualified.rsplit_once("::")?;
                // Named tuple elements share this owner with user-defined types.
                if owner == "ValueTuple" || view::short(declaring_type) != owner {
                    return None;
                }
            }
            if old != new {
                let unit = copy.get_or_insert_with(|| self.clone());
                unit.set_target(link, index, node, new)?;
            }
            Some(())
        };
        for (i, fact) in self.model.facts.iter().enumerate() {
            relocate(&fact.target_file, &fact.name, fact.target_line, false, i)?;
        }
        for (i, link) in self.model.links.iter().enumerate() {
            relocate(&link.target_file, &link.name, link.target_line, true, i)?;
        }
        if let Some(copy) = copy {
            fresh.insert(path.to_owned(), copy);
        }
        Some(())
    }

    fn set_target(&mut self, link: bool, index: usize, node: i64, line: u32) -> Option<()> {
        if link {
            self.model.links.get_mut(index)?.target_line = line;
        } else {
            self.model.facts.get_mut(index)?.target_line = line;
        }
        self.targets.insert((link, index), node);
        Some(())
    }

    fn node(&self, ordinal: usize) -> i64 {
        // Stable within this file, independent of all other edits.
        self.id << 32 | ordinal as i64
    }

    fn save(&self, tx: &Connection, file: &str, previous: Option<&Self>) -> Result<()> {
        if let Some(old) = previous
            && !self.targets.is_empty()
        {
            let mut bind = tx.prepare_cached(
                "INSERT OR REPLACE INTO model_targets(source,link,position,target) VALUES(?,?,?,?)",
            )?;
            for (&(link, index), &target) in &self.targets {
                if old.targets.get(&(link, index)) != Some(&target) {
                    bind.execute(params![self.id, link, index as i64, target])?;
                }
            }
            return Ok(());
        }
        tx.prepare_cached(
            "INSERT OR REPLACE INTO files(id,path,content_hash,language,model) VALUES(?,?,?,?,?)",
        )?
        .execute(params![
            self.id,
            file,
            self.hash,
            self.language,
            serde_json::to_vec(&self.model)?
        ])?;
        // A fresh analysis can still leave the declarations unchanged.
        if previous
            .is_some_and(|old| old.id == self.id && old.model.tree.defs == self.model.tree.defs)
        {
            return Ok(());
        }
        tx.prepare_cached("DELETE FROM nodes WHERE file_path=?")?
            .execute([file])?;
        let mut stmt = tx.prepare_cached("INSERT INTO nodes VALUES(?,?,?,?,?,?,?,?)")?;
        for (i, d) in self.model.tree.defs.iter().enumerate() {
            stmt.execute(params![
                self.node(i),
                file,
                d.name,
                d.qualified,
                d.kind,
                d.line,
                d.end,
                d.signature
            ])?;
        }
        Ok(())
    }

    fn source(&self, owner: &str, line: u32) -> i64 {
        let mut candidates = self.model.tree.defs.iter().enumerate().filter(|(_, d)| {
            d.line <= line
                && line <= d.end
                && if owner == "<anonymous>" {
                    matches!(d.kind.as_str(), "function" | "method" | "constructor")
                } else {
                    d.qualified == owner || d.name == owner
                }
        });
        match (candidates.next(), candidates.next()) {
            (Some((i, _)), None) => self.node(i),
            _ => self.node(0),
        }
    }

    fn target(&self, name: &str, line: u32) -> Option<i64> {
        let short = name.rsplit('.').next()?;
        let mut matches = self
            .model
            .tree
            .defs
            .iter()
            .enumerate()
            .filter(|(_, d)| d.line == line && (d.qualified == name || d.name == short));
        let (i, _) = matches.next()?;
        matches.next().is_none().then(|| self.node(i))
    }
}
// TypeScript inferred types may depend on the entire body. Only a leading
// blank-line shift preserves all syntax, excluding first-line shebangs.
fn typescript_shape(engine: &str, source: &str) -> Option<String> {
    let body = source.trim_start_matches(['\r', '\n']);
    (engine == "TypeScript" && !body.starts_with("#!")).then(|| digest(body.as_bytes()))
}

fn has_global_using(source: &str) -> bool {
    if !source.contains("global") || !source.contains("using") {
        return false;
    }
    let mut found = false;
    syntax::inspect("csharp", source, |_, node| {
        found |=
            node.kind() == "using_directive" && node.child(0).is_some_and(|c| c.kind() == "global");
    });
    found
}

// Preserve the lexical boundary on the raw facts. Only the architecture
// projection may cross a callback, using the invocation evidence below.
fn bind_callbacks(data: &mut Model, path: &str, indexed: &BTreeMap<String, String>) {
    let mut ids = BTreeMap::new();
    for f in &mut data.facts {
        let Some(site) = f.callback.as_mut() else {
            continue;
        };
        let mut owners = data.tree.defs.iter().filter(|d| {
            matches!(d.kind.as_str(), "method" | "function" | "constructor")
                && d.name == site.owner
                && d.line == site.declaration
                && (d.line..=d.end).contains(&f.line)
        });
        let owner = owners.next().filter(|_| owners.next().is_none());
        if data.callback_version != semantic::CALLBACK_VERSION
            || f.owner != "<anonymous>"
            || f.closure != Some([site.line, site.column])
            || site.span[0] >= site.span[1]
            || site.column == 0
            || site.line < site.declaration
            || site.line > f.line
            || site.site == 0
            || f.span
                .is_some_and(|[lo, hi]| lo < site.span[0] || hi > site.span[1])
        {
            f.callback = None;
            continue;
        }
        let Some(owner) = owner else {
            f.callback = None;
            continue;
        };
        site.owner.clone_from(&owner.qualified);
        site.id = ids
            .entry(site.span)
            .or_insert_with(|| {
                digest(
                    &serde_json::to_vec(&(path, &indexed[path], &site.owner, site.span)).unwrap(),
                )
            })
            .clone();
        site.invoke_sha256 = indexed.get(&site.invoke_file).cloned().unwrap_or_default();
        let bound = match site.kind.as_str() {
            "task_run" => site.executor == "Task.Run" && site.invoke_file.is_empty(),
            "invoked_parameter" => !site.invoke_sha256.is_empty() && site.invoke_line > 0,
            _ => false,
        };
        if !bound {
            site.kind = "unresolved".into();
        }
    }
}

fn model(path: &str, lang: &str, source: &str, analysis: Option<Analysis>) -> Model {
    if let Some(result) = analysis {
        let mut defs = vec![Def {
            symbol_id: String::new(),
            name: "<module>".into(),
            qualified: "<module>".into(),
            kind: "file".into(),
            line: 1,
            end: source.lines().count().max(1) as u32,
            signature: None,
        }];
        defs.extend(result.symbols.into_iter().map(|d| Def {
            symbol_id: d.symbol_id,
            name: view::short(&d.name).into(),
            qualified: d.name,
            kind: d.kind,
            line: d.line,
            end: d.end,
            signature: d.signature,
        }));
        Model {
            rust_version: 0,
            python_version: 0,
            typed_version: result.typed_version,
            callback_version: result.callback_version,
            global_using: lang == "csharp" && has_global_using(source),
            engine: result.engine.into(),
            shape: result
                .shape
                .or_else(|| typescript_shape(result.engine, source)),
            layout: result.layout,
            imports: result.imports,
            tree: Parsed {
                defs,
                refs: Vec::new(),
            },
            facts: result.facts,
            links: result.links,
        }
    } else if syntax::language(path).is_some() {
        Model {
            rust_version: u8::from(lang == "rust"),
            python_version: u8::from(lang == "python"),
            engine: "Tree-sitter".into(),
            tree: syntax::parse(lang, source),
            ..Default::default()
        }
    } else {
        Model {
            engine: "text-only".into(),
            ..Default::default()
        }
    }
}

type Units = BTreeMap<String, Unit>;

struct Names<'a>(HashMap<&'a str, Vec<(&'a str, &'a Unit, usize)>>);

fn family(lang: &str) -> &str {
    match lang {
        "javascript" | "typescript" | "tsx" => "typescript",
        "c" | "cpp" => "cpp",
        _ => lang,
    }
}

fn matches_module(file: &str, decl: &Def, path: &str, unit: &Unit, r: &syntax::Ref) -> bool {
    if r.module.is_empty() {
        return true;
    }
    if r.module == "<self>" {
        return file == path
            && decl.kind == "method"
            && decl.qualified.rsplit_once("::").map(|v| v.0)
                == unit.model.tree.defs[r.owner]
                    .qualified
                    .rsplit_once("::")
                    .map(|v| v.0);
    }
    if unit.language == "go" {
        return Path::new(file)
            .parent()
            .is_some_and(|p| !p.as_os_str().is_empty() && Path::new(&r.module).ends_with(p));
    }
    if unit.language == "rust" {
        let module = if let Some((module, receiver)) = r.module.rsplit_once("::") {
            if decl.kind != "method" || decl.qualified.rsplit("::").nth(1) != Some(receiver) {
                return false;
            }
            if module.is_empty() {
                return file == path;
            }
            module
        } else {
            &r.module
        };
        let scope = |file: &str| {
            let stem = Path::new(file).with_extension("");
            if ["mod", "lib", "main"]
                .iter()
                .any(|name| stem.ends_with(name))
            {
                stem.parent().unwrap().to_path_buf()
            } else {
                stem
            }
        };
        let target = scope(file);
        let mut parts = module.split('/').peekable();
        if matches!(parts.peek(), Some(&"self" | &"super")) {
            let mut base = scope(path);
            for part in parts {
                match part {
                    "self" => {}
                    "super" => {
                        if !base.pop() {
                            return false;
                        }
                    }
                    name => base.push(name),
                }
            }
            return target == base;
        }
        if module == "<crate>" {
            return Path::new(file).ends_with("lib.rs") || Path::new(file).ends_with("main.rs");
        }
        return target.ends_with(module);
    }
    let stem = Path::new(file).with_extension("");
    let scope = stem
        .parent()
        .filter(|_| stem.ends_with("__init__") || stem.ends_with("index"))
        .unwrap_or(&stem);
    // from pkg.policy import Policy; Policy.check(...) names a class in
    // pkg/policy.py. Keep a possible pkg/policy/Policy.py as a competing
    // target so resolution remains ambiguous when both really exist.
    let mut import = r.module.as_str();
    if unit.language == "python" && decl.kind == "method" && r.kind == "calls" {
        let Some((module, receiver)) = import.rsplit_once('.') else {
            return false;
        };
        if decl.qualified.rsplit("::").nth(1) != Some(receiver) || module.is_empty() {
            return false;
        }
        import = module;
    }
    let module = import.trim_start_matches('.');
    let dots = import.len() - module.len();
    let module = module.replace('.', "/");
    if unit.language == "python" && dots > 0 {
        return Path::new(path)
            .ancestors()
            .nth(dots)
            .is_some_and(|p| p.join(module) == scope);
    }
    !module.is_empty() && scope.ends_with(module)
}

impl<'a> Names<'a> {
    fn new(units: &'a Units) -> Self {
        let mut names = Self(HashMap::new());
        for (path, u) in units {
            for (i, d) in u.model.tree.defs.iter().enumerate() {
                names.0.entry(&d.name).or_default().push((path, u, i));
            }
        }
        names
    }

    fn resolve(&self, path: &str, unit: &Unit, r: &syntax::Ref) -> Option<i64> {
        let mut local = None;
        let mut locals = 0;
        let mut target = None;
        let mut count = 0;
        for &(file, u, i) in self.0.get(r.name.as_str())? {
            let d = &u.model.tree.defs[i];
            if family(&u.language) != family(&unit.language)
                || (r.kind == "calls"
                    && !matches!(d.kind.as_str(), "function" | "method" | "constructor"))
            {
                continue;
            }
            if !matches_module(file, d, path, unit, r) {
                continue;
            }
            if file == path {
                local = Some(u.node(i));
                locals += 1;
            }
            target = Some(u.node(i));
            count += 1;
        }
        if locals == 1 {
            local
        } else if count == 1 {
            target
        } else {
            None
        }
    }
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct EdgeRow(i64, i64, String, u32, u32);

fn edges(path: &str, unit: &Unit, units: &Units, names: &Names<'_>) -> BTreeSet<EdgeRow> {
    let mut result = BTreeSet::new();
    for r in &unit.model.tree.refs {
        if let Some(target) = names.resolve(path, unit, r) {
            result.insert(EdgeRow(
                unit.node(r.owner),
                target,
                r.kind.clone(),
                r.line,
                r.col,
            ));
        }
    }
    for link in &unit.model.links {
        if let Some(to) = units
            .get(&link.target_file)
            .and_then(|u| u.target(&link.name, link.target_line))
        {
            result.insert(EdgeRow(
                unit.source(&link.owner, link.line),
                to,
                link.kind.clone(),
                link.line,
                0,
            ));
        }
    }
    for f in &unit.model.facts {
        let kind = match f.kind.as_str() {
            "call" => "calls",
            "read" => "reads",
            "write" => "writes",
            "event" => "references",
            "instantiates" | "references" if f.closure.is_some() => &f.kind,
            _ => continue,
        };
        if let Some(to) = units
            .get(&f.target_file)
            .and_then(|u| u.target(&f.name, f.target_line))
        {
            result.insert(EdgeRow(
                unit.source(&f.owner, f.line),
                to,
                kind.into(),
                f.line,
                0,
            ));
        }
    }
    result
}

pub(super) struct Engine {
    db: Connection,
    units: Units,
    cards: State,
    pub(super) analyzers: Analyzers,
    remapped_files: usize,
    next_id: i64,
    recover: bool,
    reconcile_documents: bool,
    retry_outline: bool,
}

/// Build once without attaching a long-lived watcher to a temporary directory.
/// If an interactive session owns the writer, read its committed projection.
pub(crate) fn snapshot_index<'a>(
    root: &Path,
    files: impl Iterator<Item = (&'a str, u64)>,
) -> Result<(usize, usize, BTreeMap<String, usize>)> {
    if !plain(root, &root.join(OUT)) {
        return Err("Недопустимый путь индекса.".into());
    }
    fs::create_dir_all(root.join(OUT))?;
    let lease = open_lock(root, ".writer")?;
    let init = open_lock(root, ".codewaymark-init")?;
    init.lock()?;
    match lease.try_lock() {
        Ok(()) => {
            let mut engine = Engine::open(root)?;
            engine.refresh(root, &Paths::new())?;
        }
        Err(std::fs::TryLockError::WouldBlock) => (),
        Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
    }
    let mut reader = architecture::Index::reader(root)?.ok_or("Нет индекса снимка.")?;
    let db = reader.transaction()?;
    if db.query_row("SELECT EXISTS(SELECT 1 FROM publishing)", [], |r| {
        r.get::<_, bool>(0)
    })? {
        return Err("Индекс обновляется. Повторите импорт.".into());
    }
    let generation: String = db.query_row(
        "SELECT generation FROM architecture_state WHERE id=1",
        [],
        |row| row.get(0),
    )?;
    if documents::current_outline(root, &generation).is_none() {
        return Err("Не удалось опубликовать оглавление снимка.".into());
    }
    let mut statement =
        db.prepare("SELECT path,json_extract(CAST(model AS TEXT),'$.engine') FROM files")?;
    let mut engines = statement
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<HashMap<_, _>>>()?;
    let indexed = engines.len();
    let mut parsed = 0;
    let mut skipped = BTreeMap::new();
    for (path, size) in files {
        let reason = match engines.remove(path).as_deref() {
            Some("text-only") => "Только текст, без языкового разбора",
            Some(_) => {
                parsed += 1;
                continue;
            }
            None if source_language(path).is_none() => "Формат вне индекса кода",
            None if size > 2 * 1024 * 1024 => "Размер больше 2 МиБ",
            None if !visible(path)
                || path.match_indices('/').any(|(i, _)| !visible(&path[..i])) =>
            {
                "Скрытый или исключённый путь"
            }
            None => {
                let file = root.join(path);
                if !plain(root, &file) {
                    return Err("Путь снимка изменился.".into());
                }
                let bytes = fs::read(file)?;
                if bytes.contains(&0) || std::str::from_utf8(&bytes).is_err() {
                    "Двоичные данные или текст не в UTF-8"
                } else {
                    "Правила игнорирования"
                }
            }
        };
        *skipped.entry(reason.into()).or_default() += 1;
    }
    if !engines.is_empty() {
        return Err("Индекс содержит файлы вне снимка.".into());
    }
    Ok((indexed, parsed, skipped))
}

fn visible(file: &str) -> bool {
    let path = Path::new(file);
    let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    file == ".github" || evidence::visible_name(name)
}

pub(super) fn collect(root: &Path, event: notify::Result<notify::Event>, dirty: &mut Paths) {
    let Ok(event) = event else {
        dirty.insert(String::new());
        return;
    };
    if event.need_rescan() {
        dirty.insert(String::new());
    }
    if event.kind.is_access() {
        return;
    }
    for path in event.paths {
        let Ok(rel) = path.strip_prefix(root) else {
            continue;
        };
        let name = rel.to_string_lossy().replace('\\', "/");
        if rel.starts_with(".codewaymark")
            || rel.starts_with(".graphwatch")
            || rel.starts_with(".git")
            || rel.starts_with(".codegraph")
        {
            continue;
        }
        if rel.ends_with(".gitignore") || rel.ends_with(".ignore") {
            dirty.insert(String::new());
        } else if visible(&name) {
            dirty.insert(name);
        }
    }
}

fn source_language(file: &str) -> Option<&'static str> {
    if let Some(lang) = syntax::language(file) {
        return Some(lang);
    }
    let ext = file.rsplit_once('.').map_or("", |(_, ext)| ext);
    match ext.to_ascii_lowercase().as_str() {
        "razor" => Some("razor"),
        "md" | "mdx" | "rst" | "adoc" | "asciidoc" | "markdown" | "lock" | "json" | "toml"
        | "log" | "txt" => None,
        "yml" | "yaml" if !file.starts_with(".github/workflows/") => None,
        _ => Some("text-only"),
    }
}

// Two components with the same class and namespace can make a binding
// ambiguous even across directories. Recheck just the matching file names.
fn component_name(path: &str) -> Option<&str> {
    let (name, ext) = path.rsplit('/').next()?.rsplit_once('.')?;
    let (name, ext) = if ext.eq_ignore_ascii_case("cs") {
        name.rsplit_once('.')?
    } else {
        (name, ext)
    };
    ext.eq_ignore_ascii_case("razor").then_some(name)
}

fn walk_sources(root: &Path, all: bool, paths: Vec<PathBuf>) -> ignore::Walk {
    let base = root.to_path_buf();
    ignore::WalkBuilder::new(root)
        .hidden(false)
        .require_git(false)
        .filter_entry(move |e| {
            if e.depth() == 0 {
                return true;
            }
            let Ok(file) = e.path().strip_prefix(&base) else {
                return false;
            };
            let name = file.to_string_lossy().replace('\\', "/");
            !e.path_is_symlink()
                && visible(&name)
                && (all
                    || paths
                        .iter()
                        .any(|p| e.path().starts_with(p) || p.starts_with(e.path())))
        })
        .build()
}

pub(super) fn roslyn_inputs(root: &Path) -> Result<BTreeMap<String, String>> {
    let mut inputs = BTreeMap::new();
    for entry in walk_sources(root, true, Vec::new()) {
        let entry = entry?;
        if !entry.file_type().is_some_and(|ft| ft.is_file()) {
            continue;
        }
        let path = entry.path();
        let file = path
            .strip_prefix(root)?
            .to_string_lossy()
            .replace('\\', "/");
        if semantic::language(&file) == Some("Roslyn")
            && plain(root, path)
            && entry.metadata()?.len() <= 2 * 1024 * 1024
        {
            let bytes = fs::read(path)?;
            if !bytes.contains(&0) && std::str::from_utf8(&bytes).is_ok() {
                inputs.insert(file, digest(&bytes));
            }
        }
    }
    Ok(inputs)
}

fn scan(root: &Path, dirty: &Paths, units: &Units) -> Result<(BTreeMap<String, String>, Paths)> {
    let all = dirty.is_empty() || dirty.contains("");
    let paths: Vec<_> = dirty.iter().map(|p| root.join(p)).collect();
    let mut removed = units
        .keys()
        .filter(|file| all || paths.iter().any(|p| root.join(file).starts_with(p)))
        .cloned()
        .collect::<Paths>();
    let walk = walk_sources(root, all, paths);
    let mut changed = BTreeMap::new();
    for item in walk {
        let e = item?;
        if !e.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        let path = e.path();
        let file = path
            .strip_prefix(root)?
            .to_string_lossy()
            .replace('\\', "/");
        if source_language(&file).is_none()
            || !plain(root, path)
            || e.metadata()?.len() > 2 * 1024 * 1024
        {
            continue;
        }
        let bytes = fs::read(path)?;
        let Ok(text) = String::from_utf8(bytes) else {
            continue;
        };
        if text.contains('\0') {
            continue;
        }
        removed.remove(&file);
        if units.get(&file).is_none_or(|u| {
            u.hash != digest(text.as_bytes())
                || (u.language == "rust" && u.model.rust_version == 0)
                || (u.language == "python" && u.model.python_version == 0)
                || (all
                    && semantic::language(&file).is_some_and(|engine| {
                        u.model.engine != engine
                            || u.model.typed_version != semantic::ADAPTER_VERSION
                            || (engine == "Roslyn"
                                && u.model.callback_version != semantic::CALLBACK_VERSION)
                    }))
        }) {
            changed.insert(file, text);
        }
    }
    Ok((changed, removed))
}

fn roslyn_hashes(units: &Units) -> BTreeMap<String, String> {
    units
        .iter()
        .filter(|(p, _)| semantic::language(p) == Some("Roslyn"))
        .map(|(p, u)| (p.clone(), u.hash.clone()))
        .collect()
}

impl Engine {
    pub(super) fn reply(&mut self, root: &Path, job: actions::Event) {
        if let actions::Event::Method(method, reply) = job {
            let _ = reply.send(
                actions::graph(
                    root,
                    &mut self.analyzers,
                    &roslyn_hashes(&self.units),
                    &method,
                )
                .map_err(|e| e.to_string()),
            );
        }
    }

    pub(super) fn open(root: &Path) -> Result<Self> {
        let file = root.join(DB);
        if ["", "-wal", "-shm", "-journal"]
            .iter()
            .any(|suffix| !plain(root, &root.join(format!("{DB}{suffix}"))))
        {
            return Err("Unsafe SQLite path".into());
        }
        fs::create_dir_all(root.join(OUT))?;
        let db = Connection::open(file)?;
        if db.query_row(
            "SELECT count(*) FROM sqlite_master WHERE type='table'",
            [],
            |r| r.get::<_, i64>(0),
        )? != 0
            && db.query_row("PRAGMA application_id", [], |row| row.get::<_, i64>(0))? != 0x47573130
        {
            return Err("Unknown database at .codewaymark/index.db".into());
        }
        // A line shift can rewrite both models and graph payloads in consecutive
        // commits. Amortize checkpoints over 32 MiB without changing sync policy.
        let page_size: i64 = db.query_row("PRAGMA page_size", [], |row| row.get(0))?;
        db.pragma_update(None, "wal_autocheckpoint", 32 * 1024 * 1024 / page_size)?;
        db.execute_batch("PRAGMA journal_mode=WAL;
         PRAGMA application_id=0x47573130;
         CREATE TABLE IF NOT EXISTS files(id INTEGER PRIMARY KEY,path TEXT UNIQUE,content_hash TEXT,language TEXT,generated INTEGER DEFAULT 0,model BLOB);
         CREATE TABLE IF NOT EXISTS model_targets(source INTEGER,link INTEGER,position INTEGER,target INTEGER,
             PRIMARY KEY(source,link,position)) WITHOUT ROWID;
         -- Discard the previous model's offsets even if a 1.9 writer replaces it.
         CREATE TRIGGER IF NOT EXISTS drop_replaced_targets AFTER INSERT ON files
             BEGIN DELETE FROM model_targets WHERE source=NEW.id; END;
         CREATE TRIGGER IF NOT EXISTS drop_removed_targets AFTER DELETE ON files
             BEGIN DELETE FROM model_targets WHERE source=OLD.id; END;
         CREATE TABLE IF NOT EXISTS nodes(id INTEGER PRIMARY KEY,file_path TEXT,name TEXT,qualified_name TEXT,kind TEXT,start_line INTEGER,end_line INTEGER,signature TEXT);
         CREATE INDEX IF NOT EXISTS node_files ON nodes(file_path);
         CREATE INDEX IF NOT EXISTS node_names ON nodes(name);
         CREATE TABLE IF NOT EXISTS edges(id INTEGER PRIMARY KEY,source INTEGER,target INTEGER,kind TEXT,line INTEGER,col INTEGER,provenance TEXT);
         CREATE INDEX IF NOT EXISTS outgoing ON edges(source);
         CREATE INDEX IF NOT EXISTS incoming ON edges(target);
         CREATE TABLE IF NOT EXISTS publishing(pending INTEGER);")?;
        search::create(&db)?;
        let recover = db.query_row("SELECT EXISTS(SELECT 1 FROM publishing)", [], |r| r.get(0))?;
        let mut units = Units::new();
        let mut next_id = 1;
        {
            let snapshot = db.unchecked_transaction()?;
            let mut query =
                snapshot.prepare("SELECT id,path,content_hash,language,model FROM files")?;
            let mut rows = query.query([])?;
            while let Some(row) = rows.next()? {
                let id: i64 = row.get(0)?;
                next_id = next_id.max(id + 1);
                let path: String = row.get(1)?;
                if path.is_empty()
                    || Path::new(&path)
                        .components()
                        .any(|c| !matches!(c, Component::Normal(_)))
                {
                    return Err("Invalid indexed path".into());
                }
                units.insert(
                    path,
                    Unit {
                        id,
                        hash: row.get(2)?,
                        language: row.get(3)?,
                        model: serde_json::from_slice(row.get_ref(4)?.as_blob()?)?,
                        targets: BTreeMap::new(),
                    },
                );
            }
            let mut bindings = snapshot.prepare(
                "SELECT f.path,t.link,t.position,t.target,n.start_line
                FROM model_targets t JOIN files f ON f.id=t.source JOIN nodes n ON n.id=t.target",
            )?;
            let mut rows = bindings.query([])?;
            while let Some(row) = rows.next()? {
                let file = row.get_ref(0)?.as_str()?;
                let unit = units.get_mut(file).ok_or("Unknown model in target index")?;
                unit.set_target(
                    row.get(1)?,
                    row.get::<_, i64>(2)? as usize,
                    row.get(3)?,
                    row.get(4)?,
                )
                .ok_or("Invalid target position in saved model")?;
            }
        }
        Ok(Self {
            db,
            units,
            cards: State::load(root)?,
            analyzers: Analyzers::default(),
            remapped_files: 0,
            next_id,
            recover,
            reconcile_documents: false,
            retry_outline: false,
        })
    }

    // A failed registry write may precede the durable pending flag. Reconcile
    // all stored dependency stamps on the next pass, even if edits are unrelated.
    pub(super) fn refresh_documents(&mut self, root: &Path, touched: &Paths, first: bool) {
        let units = &self.units;
        let analyzers = &mut self.analyzers;
        let result = documents::refresh(
            root,
            touched,
            first || self.reconcile_documents,
            &self.cards.architecture,
            |method| actions::graph(root, analyzers, &roslyn_hashes(units), method),
        );
        self.reconcile_documents = result.is_err();
        if let Err(error) = result {
            eprintln!("CodeWaymark: scenario refresh failed: {error}");
        }
        if let Some(body) = &self.cards.architecture.outline
            && (first
                || !touched.is_empty()
                || self.retry_outline
                || !root.join(documents::OUTLINE).is_file())
        {
            match documents::publish_outline(root, body) {
                Ok(()) => self.retry_outline = false,
                Err(error) => {
                    if !self.retry_outline {
                        eprintln!("CodeWaymark: outline pending: {error}");
                    }
                    self.retry_outline = true;
                }
            }
        }
    }

    pub(super) fn refresh(&mut self, root: &Path, dirty: &Paths) -> Result<Paths> {
        self.analyzers.submitted = 0;
        self.remapped_files = 0;
        let started = std::time::Instant::now();
        let (sources, mut removed) = scan(root, dirty, &self.units)?;
        let scanned = started.elapsed();
        let mut analyzed = scanned;
        let first = dirty.is_empty();
        if first {
            removed.extend(
                self.cards
                    .previous
                    .keys()
                    .filter(|p| !self.units.contains_key(*p) && !sources.contains_key(*p))
                    .cloned(),
            );
        }
        let mut edited: Paths = sources.keys().cloned().collect();
        edited.extend(removed.iter().cloned());
        let mut publish = Paths::new();
        if !edited.is_empty() {
            let mut indexed: BTreeMap<_, _> = self
                .units
                .iter()
                .filter(|(p, _)| !removed.contains(*p))
                .map(|(p, u)| (p.clone(), u.hash.clone()))
                .collect();
            for (p, s) in &sources {
                indexed.insert(p.clone(), digest(s.as_bytes()));
            }
            let mut requested = edited.clone();
            // A new provider may make an unresolved import usable. Restrict the
            // retry to its adapter; ordinary body edits only touch dependants.
            let added: BTreeSet<_> = sources
                .keys()
                .filter(|p| !self.units.contains_key(*p))
                .filter_map(|p| semantic::language(p))
                .collect();
            let imports = edited.iter().any(|p| p.ends_with("_Imports.razor"));
            let components: BTreeSet<_> = edited.iter().filter_map(|p| component_name(p)).collect();
            for path in indexed.keys() {
                if semantic::language(path).is_some_and(|lang| added.contains(lang))
                    // Executing the parameter is a body fact. A change to that
                    // statement need not affect the executor's public signature.
                    || self.units.get(path).is_some_and(|u| u.model.facts.iter().any(|f| {
                        f.callback.as_ref().is_some_and(|site| !site.invoke_file.is_empty()
                            && edited.contains(&site.invoke_file))
                    }))
                    || (imports && path.ends_with(".razor"))
                    || (!components.is_empty()
                        && component_name(path).is_some_and(|n| components.contains(n)))
                {
                    requested.insert(path.clone());
                }
            }
            let mut results = self
                .analyzers
                .analyze(root, &indexed, &requested, &edited)?;
            // The old call may no longer be resolved. On a signature change,
            // use the old token index to find consumers, including aliased imports.
            let mut candidates = Paths::new();
            let mut changed_api = edited.clone();
            for (file, result) in &results {
                let Some(old) = self.units.get(file) else {
                    continue;
                };
                // A code-behind change can alter the generated class while the
                // markup itself stays byte-identical.
                if old.language == "razor" && old.model.shape != result.shape {
                    changed_api.insert(file.clone());
                } else if !edited.contains(file) {
                    continue;
                }
                let old_names: BTreeSet<_> = old
                    .model
                    .tree
                    .defs
                    .iter()
                    .map(|d| (&d.qualified, &d.signature))
                    .collect();
                for s in &result.symbols {
                    if !old_names.contains(&(&s.name, &s.signature)) {
                        let name = view::short(&s.name);
                        if identifier(name) {
                            candidates.insert(name.to_owned());
                        }
                    }
                }
            }
            // Validate declarations before narrowing the usual dependency walk.
            let mut shifts = HashMap::new();
            for (p, source) in &sources {
                let Some(result) = results.get_mut(p) else {
                    continue;
                };
                if result.engine == "TypeScript" {
                    result.shape = typescript_shape(result.engine, source);
                }
                if let Some(old) = self.units.get(p)
                    && let Some(anchors) = old.anchors(result)
                {
                    changed_api.remove(p);
                    // Tuple fields and other implicit symbols lack standalone
                    // declarations. Trust unchanged positions only with a full
                    // declaration layout from Roslyn, including the old index.
                    if result.engine != "Roslyn"
                        || result.layout.is_none()
                        || old.model.layout != result.layout
                        || anchors.values().any(|(decl, line, _)| decl.line != *line)
                    {
                        shifts.insert(p.as_str(), anchors);
                    }
                }
            }
            // A re-export can change the final target through several modules.
            let mut importers: HashMap<&str, Vec<&str>> = HashMap::new();
            for (path, unit) in &self.units {
                for module in &unit.model.imports {
                    importers.entry(module).or_default().push(path);
                }
            }
            let mut frontier: Vec<_> = changed_api.iter().map(String::as_str).collect();
            let mut extra = Paths::new();
            let invalid_ids: BTreeSet<_> = changed_api
                .iter()
                .filter_map(|file| self.units.get(file).map(|u| u.id))
                .collect();
            // Global usings affect every tree in the Roslyn compilation without
            // creating an edge to the file declaring the alias. Check both snapshots.
            let globals_changed = !added.contains("Roslyn")
                && changed_api.iter().any(|file| {
                    self.units
                        .get(file)
                        .is_some_and(|unit| unit.model.global_using)
                        || (semantic::language(file) == Some("Roslyn")
                            && sources.get(file).is_some_and(|s| has_global_using(s)))
                });
            while let Some(file) = frontier.pop() {
                if let Some(paths) = importers.remove(file) {
                    for p in paths {
                        // Already requested re-exports still propagate upstream changes.
                        if !requested.contains(p) {
                            extra.insert(p.to_owned());
                        }
                        frontier.push(p);
                    }
                }
            }
            // A previously invalid call has no target dependency. A type or
            // visibility change alone can make it valid again.
            let restored: BTreeSet<_> = changed_api
                .iter()
                .filter_map(|p| results.get(p))
                .filter(|result| result.engine == "Roslyn" && result.shape.is_some())
                .flat_map(|result| result.symbols.iter().map(|d| view::short(&d.name)))
                .collect();
            for (path, unit) in &self.units {
                if !requested.contains(path)
                    && let Some(language) = semantic::language(path)
                    && ((globals_changed && language == "Roslyn")
                        || unit
                            .targets
                            .values()
                            .any(|id| invalid_ids.contains(&(id >> 32)))
                        || unit.model.facts.iter().any(|f| {
                            f.kind == "unknown_call"
                                && restored.contains(f.name.rsplit('.').next().unwrap())
                        })
                        || self
                            .cards
                            .dependencies
                            .get(path)
                            .is_some_and(|deps| !deps.is_disjoint(&changed_api))
                        || unit
                            .model
                            .links
                            .iter()
                            .any(|link| changed_api.contains(&link.target_file)))
                {
                    extra.insert(path.clone());
                }
            }
            if !candidates.is_empty() {
                let mut q=self.db.prepare_cached("SELECT p.path FROM search_terms t JOIN search_paths p ON t.rowid=p.id WHERE search_terms MATCH ?1")?;
                for name in candidates {
                    let Some((_, term)) = search::words(&name) else {
                        continue;
                    };
                    for row in q.query_map([term], |r| r.get::<_, String>(0))? {
                        let p = row?;
                        if !requested.contains(&p)
                            && indexed.contains_key(&p)
                            && semantic::language(&p).is_some()
                        {
                            extra.insert(p);
                        }
                    }
                }
            }
            let mut fresh = Units::new();
            if !shifts.is_empty() {
                for (path, unit) in &self.units {
                    if !requested.contains(path)
                        && !extra.contains(path)
                        && unit.remap(path, &shifts, &mut fresh).is_none()
                    {
                        extra.insert(path.clone());
                    }
                }
                self.remapped_files = fresh.len();
            }
            if !extra.is_empty() {
                results.extend(
                    self.analyzers
                        .analyze(root, &indexed, &extra, &Paths::new())?,
                );
                requested.extend(extra);
            }
            for path in requested.iter().filter(|p| indexed.contains_key(*p)) {
                let owned;
                let source = if let Some(source) = sources.get(path) {
                    source
                } else {
                    if !plain(root, &root.join(path)) {
                        return Err("Source link changed during analysis".into());
                    }
                    owned = fs::read_to_string(root.join(path))?;
                    &owned
                };
                let lang = source_language(path).unwrap_or("text-only");
                let id = self.units.get(path).map(|u| u.id).unwrap_or_else(|| {
                    self.next_id += 1;
                    self.next_id - 1
                });
                let mut data = model(path, lang, source, results.remove(path));
                if data.engine == "Roslyn" {
                    bind_callbacks(&mut data, path, &indexed);
                }
                if !edited.contains(path)
                    && self.units.get(path).is_some_and(|old| {
                        old.targets.is_empty()
                            && old.model.shape == data.shape
                            && old.model.tree.defs == data.tree.defs
                            && old.model.facts == data.facts
                            && old.model.links == data.links
                            && old.model.imports == data.imports
                            && old.model.engine == data.engine
                            && old.model.callback_version == data.callback_version
                    })
                {
                    continue;
                }
                fresh.insert(
                    path.clone(),
                    Unit {
                        id,
                        language: lang.into(),
                        hash: indexed[path].clone(),
                        model: data,
                        targets: BTreeMap::new(),
                    },
                );
            }
            // Adapters read files independently. Never attach a result for a
            // superseded save to the saved hash or to any of its consumers.
            for path in fresh.keys() {
                let source = root.join(path);
                if !plain(root, &source) || digest(&fs::read(source)?) != indexed[path] {
                    return Err(std::io::Error::from(std::io::ErrorKind::Interrupted).into());
                }
            }
            analyzed = started.elapsed();
            self.replace(&sources, &removed, fresh, &mut publish)?;
        }
        let indexed = started.elapsed();
        if first {
            for (path, u) in &self.units {
                if self.recover
                    || self
                        .cards
                        .previous
                        .get(path)
                        .is_none_or(|stamp| stamp.strip_prefix("text:").unwrap_or(stamp) != u.hash)
                {
                    publish.insert(path.clone());
                }
            }
        }
        if !first && publish.is_empty() && removed.is_empty() {
            return Ok(Paths::new());
        }
        let candidates = publish.len();
        let mut pending = Vec::new();
        let mut touched = removed.clone();
        for path in &removed {
            if existing(root, path).is_some() && owned_markdown(&artifact(root, path, "md")) {
                let md = artifact(root, path, "md");
                if md.exists() {
                    fs::remove_file(md)?;
                }
                fs::remove_file(artifact(root, path, "json"))?;
            }
            self.cards.architecture.remove(path);
            self.cards.dependencies.remove(path);
            self.cards.previous.remove(path);
        }
        for path in publish {
            let Some(unit) = self.units.get(&path) else {
                continue;
            };
            let file = root.join(&path);
            if !plain(root, &file) {
                return Err("Source became a link".into());
            }
            let src = fs::read_to_string(file)?;
            if digest(src.as_bytes()) != unit.hash {
                return Err(std::io::Error::from(std::io::ErrorKind::Interrupted).into());
            }
            let mut card = graph(
                &self.db,
                &path,
                &src,
                unit.hash.clone(),
                unit.language.clone(),
                &unit.model.tree.defs,
            )?;
            card.enrich(&unit.model.engine, unit.model.facts.clone());
            if unit.model.engine == "Roslyn" {
                card.callback_version = Some(unit.model.callback_version);
            }
            pending.push(card);
        }
        let built = started.elapsed();
        let written = self.cards.save_batch(root, &pending)?;
        let cards = written.len();
        touched.extend(written);
        // A user-owned file may have blocked the card write. Do not retain
        // its old projection in a generation that already indexes new text.
        for card in &pending {
            if self.cards.previous.get(&card.path) != Some(&card.stamp()) {
                self.cards.architecture.remove(&card.path);
                self.cards.dependencies.remove(&card.path);
                self.cards.previous.remove(&card.path);
                touched.insert(card.path.clone());
            }
        }
        let saved = started.elapsed();
        self.cards.save_incoming(root)?;
        let incoming = started.elapsed();
        self.cards.architecture.publish_to(root, &mut self.db)?;
        let committed = started.elapsed();
        self.refresh_documents(root, &touched, first);
        self.recover = false;
        if std::env::var("CODEWAYMARK_PROFILE").as_deref() == Ok("1") {
            let finished = started.elapsed();
            let record = serde_json::json!({
                "edited":edited.len(), "candidates":candidates, "cards":cards,
                "semantic_files":self.analyzers.submitted, "remapped_files":self.remapped_files,
                "scan_us":scanned.as_micros(), "analysis_us":(analyzed-scanned).as_micros(),
                "replace_us":(indexed-analyzed).as_micros(),
                "materialize_us":(built-indexed).as_micros(),
                "cards_us":(saved-built).as_micros(),
                "incoming_us":(incoming-saved).as_micros(),
                "architecture_us":(committed-incoming).as_micros(),
                "scenarios_us":(finished-committed).as_micros(),
                "publish_us":(finished-built).as_micros()
            });
            eprintln!("CodeWaymarkProfile {record}");
        }
        Ok(touched)
    }

    fn replace(
        &mut self,
        sources: &BTreeMap<String, String>,
        removed: &Paths,
        fresh: Units,
        publish: &mut Paths,
    ) -> Result<()> {
        let changed: Paths = removed.iter().chain(fresh.keys()).cloned().collect();
        let mut structural = Paths::new();
        let mut moved = BTreeSet::new();
        let mut stable = true;
        for path in &changed {
            let (Some(a), Some(b)) = (self.units.get(path), fresh.get(path)) else {
                stable = false;
                structural.insert(path.clone());
                continue;
            };
            stable &= a.model.engine == b.model.engine;
            let (old, new) = (&a.model.tree.defs, &b.model.tree.defs);
            if a.id != b.id || old.len() != new.len() {
                stable = false;
                structural.insert(path.clone());
                continue;
            }
            let before = moved.len();
            for (i, (old, new)) in old.iter().zip(new).enumerate() {
                if old.qualified != new.qualified || old.kind != new.kind {
                    stable = false;
                    structural.insert(path.clone());
                    break;
                }
                if old.line != new.line {
                    moved.insert(a.node(i));
                }
            }
            if moved.len() != before {
                structural.insert(path.clone());
            }
        }
        let names_changed: Paths = structural
            .iter()
            .flat_map(|p| self.units.get(p).into_iter().chain(fresh.get(p)))
            .flat_map(|u| &u.model.tree.defs)
            .map(|d| d.name.clone())
            .collect();
        let mut rebind = changed.clone();
        // Keep unresolved references. A new or removed candidate can change
        // their uniqueness without changing the source text.
        if !structural.is_empty() {
            for (file, u) in &self.units {
                if u.model
                    .tree
                    .refs
                    .iter()
                    .any(|r| names_changed.contains(&r.name))
                    || u.model
                        .links
                        .iter()
                        .any(|l| structural.contains(&l.target_file))
                    || u.model
                        .facts
                        .iter()
                        .any(|f| !f.target_file.is_empty() && structural.contains(&f.target_file))
                {
                    rebind.insert(file.clone());
                }
            }
        }
        let tx = self.db.transaction()?;
        tx.execute("INSERT INTO publishing VALUES(1)", [])?;
        let mut previous = BTreeMap::<EdgeRow, i64>::new();
        for path in &rebind {
            if let Some(unit) = self.units.get(path) {
                let start = unit.node(0);
                let end = unit.node(unit.model.tree.defs.len());
                if stable {
                    let mut stmt = tx.prepare_cached(
                        "SELECT source,target,kind,line,col,id FROM edges WHERE source>=? AND source<?",
                    )?;
                    let mut rows = stmt.query([start, end])?;
                    while let Some(row) = rows.next()? {
                        let edge = EdgeRow(
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                        );
                        previous.insert(edge, row.get(5)?);
                    }
                    continue;
                }
                let mut stmt=tx.prepare_cached("SELECT DISTINCT n.file_path FROM edges e JOIN nodes n ON n.id=e.target WHERE e.source>=? AND e.source<?")?;
                for target in stmt.query_map([start, end], |r| r.get::<_, String>(0))? {
                    publish.insert(target?);
                }
                tx.prepare_cached("DELETE FROM edges WHERE source>=? AND source<?")?
                    .execute([start, end])?;
            }
        }
        for path in removed {
            self.units.remove(path);
            tx.execute("DELETE FROM nodes WHERE file_path=?", [path])?;
            tx.execute("DELETE FROM files WHERE path=?", [path])?;
            search::update(&tx, path, None)?;
        }
        for (path, u) in fresh {
            u.save(&tx, &path, self.units.get(&path))?;
            if let Some(source) = sources.get(&path) {
                search::update(&tx, &path, Some(source))?;
            }
            self.units.insert(path, u);
        }
        // Compiler-resolved edges need no project-wide Tree-sitter name table.
        let names = if rebind
            .iter()
            .filter_map(|path| self.units.get(path))
            .any(|u| !u.model.tree.refs.is_empty())
        {
            Names::new(&self.units)
        } else {
            Names(HashMap::new())
        };
        let files: HashMap<_, _> = self.units.iter().map(|(path, u)| (u.id, path)).collect();
        {
            let mut insert = tx.prepare_cached(
                "INSERT INTO edges(source,target,kind,line,col,provenance) VALUES(?,?,?,?,?,?)",
            )?;
            for path in &rebind {
                let Some(u) = self.units.get(path) else {
                    continue;
                };
                publish.insert(path.clone());
                let provenance = if u.model.engine == "Tree-sitter" {
                    "indexed"
                } else {
                    &u.model.engine
                };
                for edge in edges(path, u, &self.units, &names) {
                    if previous.remove(&edge).is_some() {
                        // The SQL edge is unchanged. Its target card still
                        // shows the source declaration's current start line.
                        if moved.contains(&edge.0) {
                            publish.insert(files[&(edge.1 >> 32)].clone());
                        }
                        continue;
                    }
                    let EdgeRow(from, to, kind, line, col) = edge;
                    insert.execute(params![from, to, kind, line, col, provenance])?;
                    publish.insert(files[&(to >> 32)].clone());
                }
            }
        }
        for (EdgeRow(_, to, ..), id) in previous {
            tx.prepare_cached("DELETE FROM edges WHERE id=?")?
                .execute([id])?;
            publish.insert(files[&(to >> 32)].clone());
        }
        tx.commit()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wal_retains_adjacent_large_commits_until_a_shared_checkpoint() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let engine = Engine::open(temp.path())?;
        let db = &engine.db;
        // Simulate two consecutive rewrites of a multi-file projection.
        db.execute_batch(
            "CREATE TABLE sample(payload BLOB);
            INSERT INTO sample VALUES(zeroblob(5242880));
            PRAGMA wal_checkpoint(TRUNCATE);
            UPDATE sample SET payload=randomblob(5242880);
            UPDATE sample SET payload=randomblob(5242880);",
        )?;
        let frames: i64 = db.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |r| r.get(1))?;
        let page: i64 = db.query_row("PRAGMA page_size", [], |r| r.get(0))?;
        let threshold: i64 = db.query_row("PRAGMA wal_autocheckpoint", [], |r| r.get(0))?;
        assert_eq!(threshold * page, 32 * 1024 * 1024);
        assert!(
            frames * page >= 10 * 1024 * 1024,
            "only {frames} frames of {page} bytes"
        );
        Ok(())
    }

    fn anchor_shift(provider: &str, code: &str, consumer: &str, caller: &str) -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        fs::write(root.join(provider), code)?;
        fs::write(root.join(consumer), caller)?;
        let mut engine = Engine::open(root)?;
        engine.refresh(root, &Paths::new())?;
        let dirty = Paths::from([provider.to_owned()]);
        let call_line = |index: &Engine| {
            index.units[consumer]
                .model
                .facts
                .iter()
                .find(|f| f.kind == "call" && f.target_file == provider)
                .unwrap()
                .target_line
        };
        let original = call_line(&engine);
        let persisted = |engine: &Engine| {
            engine
                .db
                .query_row("SELECT model FROM files WHERE path=?", [consumer], |r| {
                    r.get::<_, Vec<u8>>(0)
                })
        };
        let initial = persisted(&engine)?;
        let before = serde_json::to_value(&engine.cards.architecture)?;
        engine.db.execute_batch(
            "CREATE TEMP TABLE untouched(file TEXT PRIMARY KEY);
             CREATE TEMP TRIGGER keep_nodes BEFORE DELETE ON nodes
             WHEN OLD.file_path IN (SELECT file FROM untouched)
             BEGIN SELECT RAISE(FAIL, 'remap rewrote unchanged declarations'); END;",
        )?;
        engine
            .db
            .execute("INSERT INTO untouched VALUES(?)", [consumer])?;
        engine.db.execute_batch(
            "CREATE TEMP TRIGGER keep_edges BEFORE DELETE ON edges
             BEGIN SELECT RAISE(FAIL, 'unchanged consumer edge was deleted'); END;",
        )?;
        let shifted = if provider.ends_with(".cs") {
            format!(
                "\n{}",
                code.replace("{\n", "{\n\n").replace("=>n;", "=>n+1;")
            )
        } else {
            format!("\n\n{code}")
        };
        fs::write(root.join(provider), shifted)?;
        engine.refresh(root, &dirty)?;
        assert_eq!(call_line(&engine), original + 2);
        assert_eq!(engine.analyzers.submitted, 1);
        assert_eq!(engine.remapped_files, 1);
        assert!(
            initial == persisted(&engine)?,
            "a coordinate-only shift rewrote the caller model"
        );
        let clean = tempfile::tempdir()?;
        for path in [provider, consumer] {
            fs::copy(root.join(path), clean.path().join(path))?;
        }
        let mut clean_engine = Engine::open(clean.path())?;
        clean_engine.refresh(clean.path(), &Paths::new())?;
        let expected = serde_json::to_value(&clean_engine.cards.architecture)?;
        assert_eq!(serde_json::to_value(&engine.cards.architecture)?, expected);
        for path in [provider, consumer] {
            for ext in ["md", "json"] {
                assert_eq!(
                    fs::read_to_string(artifact(root, path, ext))?,
                    fs::read_to_string(artifact(clean.path(), path, ext))?,
                    "{path}"
                );
            }
        }
        drop(engine);
        let mut engine = Engine::open(root)?;
        assert_eq!(call_line(&engine), original + 2);
        assert_eq!(serde_json::to_value(&engine.cards.architecture)?, expected);
        fs::write(root.join(provider), code)?;
        engine.refresh(root, &dirty)?;
        assert_eq!(call_line(&engine), original);
        assert_eq!(serde_json::to_value(&engine.cards.architecture)?, before);
        assert!(initial == persisted(&engine)?);
        assert_eq!(engine.analyzers.submitted, 1);
        assert_eq!(engine.remapped_files, 1);
        Ok(())
    }

    #[test]
    fn anchored_targets_survive_two_providers_and_structural_edits() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let write = |p: &str, s: &str| fs::write(root.join(p), s);
        let a = "export function add(x:number){return x+1;}";
        let b = "export function tax(x:number){return x*2;}";
        write("a.ts", a)?;
        write("b.ts", b)?;
        write(
            "main.ts",
            "import {add} from './a';import {tax} from './b';\nexport function run(n:number){return tax(add(n));}",
        )?;
        let mut engine = Engine::open(root)?;
        engine.refresh(root, &Paths::new())?;
        for (file, src) in [("a.ts", format!("\n{a}")), ("b.ts", format!("\n\n{b}"))] {
            write(file, &src)?;
            engine.refresh(root, &Paths::from([file.into()]))?;
            assert_eq!(engine.remapped_files, 1);
        }
        let lines = |e: &Engine| {
            e.units["main.ts"]
                .model
                .facts
                .iter()
                .filter(|f| f.kind == "call")
                .map(|f| (f.target_file.clone(), f.target_line))
                .collect::<BTreeMap<_, _>>()
        };
        let expected = BTreeMap::from([("a.ts".into(), 2), ("b.ts".into(), 3)]);
        drop(engine);
        let mut engine = Engine::open(root)?;
        assert_eq!(lines(&engine), expected);
        write(
            "a.ts",
            &format!("export function earlier(){{return 0;}}\n{a}"),
        )?;
        engine.refresh(root, &Paths::from(["a.ts".into()]))?;
        drop(engine);
        let mut engine = Engine::open(root)?;
        assert_eq!(lines(&engine), expected);
        write("main.ts", "export function run(){return 0;}")?;
        engine.refresh(root, &Paths::from(["main.ts".into()]))?;
        drop(engine);
        assert!(lines(&Engine::open(root)?).is_empty());
        Ok(())
    }

    #[test]
    fn roslyn_anchor_shift_reuses_calls_and_inheritance() -> Result<()> {
        anchor_shift(
            "a.cs",
            "class A {\n public static int Rate(int n)=>n;\n}",
            "b.cs",
            "class B : A { int Run()=>A.Rate(1); }",
        )
    }

    #[test]
    fn roslyn_tuple_fields_need_analysis_only_when_their_declaration_can_move() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let source = "class Rates { public static (int Ok, int Fee) Rate(int n) => (n, n); }";
        fs::write(root.join("a.cs"), source)?;
        fs::write(
            root.join("b.cs"),
            "class Cart { int Read() => Rates.Rate(1).Ok; }",
        )?;
        let dirty = Paths::from(["a.cs".into()]);
        let line = || {
            existing(root, "b.cs")
                .unwrap()
                .facts
                .into_iter()
                .find(|f| f.name == "ValueTuple.Ok" && f.target_file == "a.cs")
                .unwrap()
                .target_line
        };
        Engine::open(root)?.refresh(root, &Paths::new())?;
        assert_eq!(line(), 1);
        let mut engine = Engine::open(root)?;
        let edited = source.replace("(n, n)", "(n + 1, n)");
        fs::write(root.join("a.cs"), &edited)?;
        engine.refresh(root, &dirty)?;
        assert_eq!(line(), 1);
        assert_eq!(engine.analyzers.submitted, 1);
        fs::write(root.join("a.cs"), edited.replace("int Ok", "\nint Ok"))?;
        engine.refresh(root, &dirty)?;
        assert_eq!(line(), 2);
        assert_eq!(engine.analyzers.submitted, 2);
        // A 1.1 index has no layout, even if all named declarations match.
        engine.units.get_mut("a.cs").unwrap().model.layout = None;
        fs::write(root.join("a.cs"), source.replace("int Ok", "\nint Ok"))?;
        engine.refresh(root, &dirty)?;
        assert_eq!(line(), 2);
        assert_eq!(engine.analyzers.submitted, 2);
        Ok(())
    }

    #[test]
    fn tuple_element_and_explicit_field_may_share_the_same_owner_and_line() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let source = "class Rates { public static (int Ok, int Fee) Rate(int n) => (n,n); } class ValueTuple { public int Ok; }";
        fs::write(root.join("a.cs"), source)?;
        fs::write(
            root.join("b.cs"),
            "class U { int Read(ValueTuple other)=>Rates.Rate(1).Ok + other.Ok; }",
        )?;
        let mut engine = Engine::open(root)?;
        engine.refresh(root, &Paths::new())?;
        fs::write(
            root.join("a.cs"),
            source.replace(" class ValueTuple", "\nclass ValueTuple"),
        )?;
        engine.refresh(root, &Paths::from(["a.cs".into()]))?;
        let lines: Vec<_> = engine.units["b.cs"]
            .model
            .facts
            .iter()
            .filter(|f| f.name == "ValueTuple.Ok")
            .map(|f| f.target_line)
            .collect();
        assert_eq!(lines, [1, 2]);
        Ok(())
    }

    #[test]
    fn typescript_anchor_shift_reuses_calls_and_imports() -> Result<()> {
        anchor_shift(
            "api.ts",
            "export function rate(n:number){return n}",
            "shop.ts",
            "import {rate} from './api'; export function use(){return rate(1)}",
        )
    }

    #[test]
    fn anchor_shift_rechecks_unindexed_js_property_and_anonymous_ts_function() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let code = "export const data = { value: 1 };";
        let anonymous = "export default function(n:number){return n;}";
        fs::write(root.join("api.js"), code)?;
        fs::write(root.join("fee.ts"), anonymous)?;
        fs::write(
            root.join("pay.ts"),
            "import fee from './fee'; export function pay(){return fee(10)}",
        )?;
        fs::write(
            root.join("shop.js"),
            "import {data} from './api'; export function use(){return data.value}",
        )?;
        let mut engine = Engine::open(root)?;
        let line = |file, target: &str| {
            existing(root, file)
                .unwrap()
                .facts
                .into_iter()
                .find(|f| f.target_file == target)
                .unwrap()
                .target_line
        };
        engine.refresh(root, &Paths::new())?;
        assert_eq!(line("shop.js", "api.js"), 1);
        assert_eq!(line("pay.ts", "fee.ts"), 1);
        fs::write(root.join("api.js"), format!("\n{code}"))?;
        fs::write(root.join("fee.ts"), format!("\n{anonymous}"))?;
        engine.refresh(root, &Paths::from(["api.js".into(), "fee.ts".into()]))?;
        assert_eq!(line("shop.js", "api.js"), 2);
        assert_eq!(line("pay.ts", "fee.ts"), 2);
        assert_eq!(engine.analyzers.submitted, 4);
        assert_eq!(engine.remapped_files, 0);
        Ok(())
    }

    #[test]
    fn anchor_shift_updates_target_card_when_the_call_stays_on_its_line() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        fs::write(root.join("pay.py"), "def pay(): pass")?;
        fs::write(root.join("order.py"), "def run():\n\n    pay()")?;
        let mut engine = Engine::open(root)?;
        engine.refresh(root, &Paths::new())?;
        engine.db.execute_batch(
            "CREATE TEMP TRIGGER keep_projection BEFORE INSERT ON architecture
             WHEN NEW.path = 'pay.py'
             BEGIN SELECT RAISE(FAIL, 'incoming edge rewrote the outbound projection'); END;",
        )?;
        fs::write(root.join("order.py"), "\ndef run():\n    pay()")?;
        engine.refresh(root, &Paths::from(["order.py".into()]))?;
        let edge = &existing(root, "pay.py").unwrap().edges[0];
        assert_eq!(edge.line, Some(3));
        assert_eq!(edge.from.line, 2);
        Ok(())
    }

    #[test]
    fn anchor_shift_does_not_move_a_record_property_with_an_unrelated_field() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let code = "record Foo(int X); class Bar {public int X;}";
        fs::write(root.join("a.cs"), code)?;
        fs::write(root.join("b.cs"), "class B { int Read(Foo foo)=>foo.X; }")?;
        fs::write(root.join("c.cs"), "class C { int Read(Bar bar)=>bar.X; }")?;
        let mut engine = Engine::open(root)?;
        let line = |file, name: &str| {
            existing(root, file)
                .unwrap()
                .facts
                .into_iter()
                .find(|f| f.kind == "read" && f.name == name && f.target_file == "a.cs")
                .unwrap()
                .target_line
        };
        engine.refresh(root, &Paths::new())?;
        assert_eq!(line("b.cs", "Foo.X"), 1);
        assert_eq!(line("c.cs", "Bar.X"), 1);
        fs::write(root.join("a.cs"), code.replace("; class", ";\nclass"))?;
        engine.refresh(root, &Paths::from(["a.cs".into()]))?;
        assert_eq!(line("b.cs", "Foo.X"), 1);
        assert_eq!(line("c.cs", "Bar.X"), 2);
        assert!(existing(root, "b.cs").unwrap().edges.is_empty());
        assert!(
            existing(root, "c.cs")
                .unwrap()
                .edges
                .iter()
                .any(|e| e.to.name == "Bar::X" && e.to.line == 2)
        );
        assert_eq!(engine.analyzers.submitted, 2);
        assert_eq!(engine.remapped_files, 1);
        // Even Type.Member is insufficient if two namespaces define Foo.
        let aliases = "namespace Left { record Foo(\nint X); } namespace Right { class Foo { public int X; } }";
        fs::write(root.join("a.cs"), aliases)?;
        fs::write(root.join("b.cs"), "class B { int Read(Left.Foo f)=>f.X; }")?;
        fs::write(root.join("c.cs"), "class C { int Read(Right.Foo f)=>f.X; }")?;
        engine.refresh(root, &Paths::new())?;
        fs::write(
            root.join("a.cs"),
            aliases.replace("} namespace", "}\nnamespace"),
        )?;
        engine.refresh(root, &Paths::from(["a.cs".into()]))?;
        assert_eq!(line("b.cs", "Foo.X"), 2);
        assert_eq!(line("c.cs", "Foo.X"), 3);
        assert_eq!(engine.analyzers.submitted, 3);
        assert_eq!(engine.remapped_files, 0);
        Ok(())
    }

    #[test]
    fn ambiguous_anchor_shift_rechecks_overloaded_call() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let code = "class A { public static int F(int n)=>n; public static int F(string s)=>0; }";
        fs::write(root.join("a.cs"), code)?;
        fs::write(root.join("b.cs"), "class B { int Run()=>A.F(\"s\"); }")?;
        let mut engine = Engine::open(root)?;
        engine.refresh(root, &Paths::new())?;
        fs::write(root.join("a.cs"), code.replace("; public", ";\npublic"))?;
        engine.refresh(root, &Paths::from(["a.cs".into()]))?;
        assert_eq!(engine.analyzers.submitted, 2);
        assert_eq!(engine.remapped_files, 0);
        assert!(
            engine.units["b.cs"]
                .model
                .facts
                .iter()
                .any(|f| f.target_file == "a.cs" && f.target_line == 2)
        );
        Ok(())
    }

    #[test]
    fn rust_module_paths_isolate_same_named_functions() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        for dir in ["src/billing/pricing", "src/other"] {
            fs::create_dir_all(root.join(dir))?;
        }
        let rate = "src/billing/pricing/mod.rs";
        fs::write(root.join(rate), "pub fn rate(){}")?;
        fs::write(root.join("src/other/pricing.rs"), "pub fn rate(){}")?;
        fs::write(
            root.join("src/billing/mod.rs"),
            "pub fn f(){ self::pricing::rate(); }",
        )?;
        fs::write(
            root.join("src/lib.rs"),
            "fn f(){ crate::billing::pricing::rate(); }",
        )?;
        let mut engine = Engine::open(root)?;
        engine.refresh(root, &Paths::new())?;
        for p in ["src/lib.rs", "src/billing/mod.rs"] {
            assert!(
                existing(root, p)
                    .unwrap()
                    .edges
                    .iter()
                    .any(|e| e.to.file == rate),
                "{p}"
            );
        }
        fs::remove_file(root.join(rate))?;
        engine.refresh(root, &Paths::from([rate.into()]))?;
        assert!(existing(root, "src/lib.rs").unwrap().edges.is_empty());
        Ok(())
    }

    #[test]
    fn concurrent_save_while_starting_adapter_requires_rescan() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        for p in ["a.ts", "b.ts"] {
            fs::write(root.join(p), "export const x=1;")?;
        }
        Engine::open(root)?.refresh(root, &Paths::new())?;
        let mut engine = Engine::open(root)?;
        engine.refresh(root, &Paths::new())?;
        for p in ["a.ts", "b.ts"] {
            fs::write(root.join(p), "export const x=2;")?;
        }
        let err = engine
            .refresh(root, &Paths::from(["a.ts".into()]))
            .unwrap_err();
        assert_eq!(
            err.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::Interrupted
        );
        let mut engine = Engine::open(root)?;
        engine.refresh(root, &Paths::new())?;
        for p in ["a.ts", "b.ts"] {
            assert_eq!(engine.units[p].model.engine, "TypeScript");
            assert_eq!(engine.units[p].hash, digest(b"export const x=2;"));
        }
        Ok(())
    }

    #[test]
    fn ambient_alias_edits_and_deletion_refresh_the_unchanged_promise_consumer() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let alias = root.join("types.d.ts");
        let promise = "type Ret = Promise<number>;";
        fs::write(&alias, promise)?;
        fs::write(
            root.join("worker.ts"),
            "declare function get(): Ret; export function run(){ get(); }",
        )?;
        fs::write(root.join("other.ts"), "export const active=true;")?;
        let edges = || -> Result<serde_json::Value> {
            Ok(architecture::async_analysis::analyze(
                serde_json::from_value(serde_json::json!({
                    "project_path":root,"path":"worker.ts"
                }))?,
            )?)
        };
        let mut engine = Engine::open(root)?;
        engine.refresh(root, &Paths::new())?;
        assert_eq!(edges()?["rows"][0]["data"]["relation"], "call");
        let dirty = Paths::from(["types.d.ts".to_owned()]);
        for (src, count) in [("type Ret = number;", 0), (promise, 1)] {
            fs::write(&alias, src)?;
            engine.refresh(root, &dirty)?;
            let report = edges()?;
            assert_eq!(report["total"], count, "{report}");
            assert_eq!(engine.analyzers.submitted, 2);
        }
        fs::remove_file(&alias)?;
        engine.refresh(root, &dirty)?;
        assert_eq!(edges()?["total"], 0);
        assert_eq!(engine.analyzers.submitted, 1);
        fs::write(&alias, promise)?;
        engine.refresh(root, &dirty)?;
        assert_eq!(edges()?["total"], 1);
        Ok(())
    }

    #[test]
    fn global_using_changes_invalidate_unchanged_async_consumers() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let alias = root.join("Alias.cs");
        let task = "global using Ret = System.Threading.Tasks.Task;";
        fs::write(&alias, task)?;
        fs::write(
            root.join("Worker.cs"),
            "class Worker { static Ret Fetch() => default; static void Run() { Fetch(); } }",
        )?;
        fs::write(root.join("view.ts"), "export const active=true;")?;
        let edges = || -> Result<serde_json::Value> {
            Ok(architecture::async_analysis::analyze(
                serde_json::from_value(serde_json::json!({
                    "project_path":root,"path":"Worker.cs"
                }))?,
            )?)
        };
        let mut engine = Engine::open(root)?;
        engine.refresh(root, &Paths::new())?;
        let initial = edges()?;
        assert_eq!(initial["rows"][0]["data"]["relation"], "call");
        let dirty = Paths::from(["Alias.cs".to_owned()]);
        for (src, count) in [
            ("global using Ret = System.Int32;", 0),
            (task, 1),
            ("// global using Ret = System.Threading.Tasks.Task;", 0),
            (task, 1),
        ] {
            fs::write(&alias, src)?;
            engine.refresh(root, &dirty)?;
            let report = edges()?;
            assert_eq!(report["total"], count, "{report}");
            if count == 1 {
                assert_eq!(report["rows"], initial["rows"]);
            }
            assert_eq!(engine.analyzers.submitted, 2);
        }
        fs::write(&alias, format!("// moved\n{task}"))?;
        engine.refresh(root, &dirty)?;
        assert_eq!(engine.analyzers.submitted, 1);
        drop(engine);
        fs::remove_file(alias)?;
        let mut reopened = Engine::open(root)?;
        reopened.refresh(root, &Paths::new())?;
        assert_eq!(edges()?["total"], 0);
        assert_eq!(reopened.analyzers.submitted, 1);
        Ok(())
    }

    #[test]
    fn legacy_writer_replacing_a_caller_drops_its_target_positions() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let provider = "export function rate(){ return 1; }";
        fs::write(root.join("lib.ts"), provider)?;
        fs::write(
            root.join("sale.ts"),
            "import {rate} from './lib'; export function total(){ return rate(); }",
        )?;
        let mut engine = Engine::open(root)?;
        engine.refresh(root, &Paths::new())?;
        fs::write(root.join("lib.ts"), format!("\n{provider}"))?;
        engine.refresh(root, &Paths::from(["lib.ts".into()]))?;
        assert_eq!(engine.remapped_files, 1);
        // 1.9 writes its new model via INSERT OR REPLACE without knowing about anchors.
        let mut empty = engine.units["sale.ts"].model.clone();
        empty.facts.clear();
        empty.links.clear();
        engine.db.execute(
            "INSERT OR REPLACE INTO files(id,path,content_hash,language,model)
            SELECT id,path,content_hash,language,? FROM files WHERE path='sale.ts'",
            [serde_json::to_vec(&empty)?],
        )?;
        drop(engine);
        assert!(Engine::open(root)?.units["sale.ts"].targets.is_empty());
        Ok(())
    }

    #[test]
    fn razor_code_behind_relinks_the_unchanged_view_and_drops_stale_calls() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let view = "Price.razor";
        let behind = "Price.razor.CS";
        let provider = "namespace Shop; public partial class Price { int amount; }";
        fs::write(
            root.join(view),
            "@inject Store db\n@{ var price = db.Get(amount); }",
        )?;
        fs::write(
            root.join("Store.cs"),
            "public class Store { public int Get(int x) => x; }",
        )?;
        fs::write(root.join(behind), provider.replace("partial ", ""))?;
        let mut engine = Engine::open(root)?;
        engine.refresh(root, &Paths::new())?;
        let linked = |e: &Engine| {
            e.units[view]
                .model
                .facts
                .iter()
                .any(|f| f.line == 2 && f.name == "Store.Get" && f.target_file == "Store.cs")
        };
        assert!(!linked(&engine));
        let dirty = Paths::from([behind.to_owned()]);
        for (src, expected) in [(provider, true), ("", false), (provider, true)] {
            fs::write(root.join(behind), src)?;
            engine.refresh(root, &dirty)?;
            assert_eq!(linked(&engine), expected);
        }
        drop(engine);
        fs::remove_file(root.join(behind))?;
        let mut reopened = Engine::open(root)?;
        reopened.refresh(root, &Paths::new())?;
        assert!(!linked(&reopened));
        Ok(())
    }

    #[test]
    fn razor_code_behind_removal_invalidates_template_declarations_and_their_callers() -> Result<()>
    {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let behind = "Price.razor.cs";
        fs::write(root.join("Price.razor"), "@code { public int Get() => 1; }")?;
        fs::write(
            root.join(behind),
            "namespace Shop; public partial class Price {}",
        )?;
        fs::write(
            root.join("Client.cs"),
            "class Client { int Run(Shop.Price p) => p.Get(); }",
        )?;
        let mut engine = Engine::open(root)?;
        engine.refresh(root, &Paths::new())?;
        let has_call = |e: &Engine| {
            e.units["Client.cs"]
                .model
                .facts
                .iter()
                .any(|f| f.kind == "call" && f.target_file == "Price.razor")
        };
        assert!(has_call(&engine));
        fs::remove_file(root.join(behind))?;
        engine.refresh(root, &Paths::from([behind.to_owned()]))?;
        assert!(
            engine.units["Price.razor"]
                .model
                .tree
                .defs
                .iter()
                .any(|d| d.qualified == "Price::Get")
        );
        assert!(!has_call(&engine));
        Ok(())
    }

    #[test]
    fn roslyn_refreshes_legacy_template_facts_once() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        fs::write(root.join("Price.razor"), "@code { public int Get()=>1; }")?;
        fs::write(root.join("Other.razor"), "@code { int Count; }")?;
        fs::write(root.join("Price.Data.cs"), "partial class Price {}")?;
        fs::write(root.join("Plain.cs"), "class Plain {}")?;
        let mut engine = Engine::open(root)?;
        engine.refresh(root, &Paths::new())?;
        for (path, unit) in &engine.units {
            let mut legacy = unit.model.clone();
            legacy.typed_version = if path == "Other.razor" { 2 } else { 5 };
            engine.db.execute(
                "UPDATE files SET model=? WHERE path=?",
                params![serde_json::to_vec(&legacy)?, path],
            )?;
        }
        drop(engine);
        for expected in [4, 0] {
            let mut engine = Engine::open(root)?;
            engine.refresh(root, &Paths::new())?;
            assert_eq!(engine.analyzers.submitted, expected);
            assert_eq!(
                engine.units["Plain.cs"].model.typed_version,
                semantic::ADAPTER_VERSION
            );
        }
        Ok(())
    }

    #[test]
    fn typed_migration_reanalyzes_only_pre_version_semantic_models_once() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        fs::write(root.join("lib.ts"), "export function go(){ return 1 }")?;
        fs::write(root.join("other.ts"), "export function id(){ return 2 }")?;
        fs::write(root.join("other.py"), "def go(): return 1")?;
        {
            let mut engine = Engine::open(root)?;
            engine.refresh(root, &Paths::new())?;
            let mut value = serde_json::to_value(&engine.units["lib.ts"].model)?;
            value.as_object_mut().unwrap().remove("typed_version");
            engine.db.execute(
                "UPDATE files SET model=? WHERE path='lib.ts'",
                [serde_json::to_vec(&value)?],
            )?;
        }
        for count in [1, 0] {
            let mut engine = Engine::open(root)?;
            engine.refresh(root, &Paths::new())?;
            assert_eq!(engine.analyzers.submitted, count);
        }
        Ok(())
    }

    #[test]
    fn relink_after_parameter_type_restored() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let mut engine = Engine::open(root)?;
        fs::write(root.join("b.cs"), "class B { int Run()=>A.Rate(1); }")?;
        for ty in ["int", "string", "int"] {
            fs::write(
                root.join("a.cs"),
                format!("class A {{ public static int Rate({ty} x)=>1; }}"),
            )?;
            engine.refresh(
                root,
                &if engine.units.is_empty() {
                    Paths::new()
                } else {
                    Paths::from(["a.cs".into()])
                },
            )?;
            let facts = existing(root, "b.cs").unwrap().facts;
            assert_eq!(engine.analyzers.submitted, 2);
            assert_eq!(engine.remapped_files, 0);
            assert_eq!(
                facts
                    .iter()
                    .any(|f| f.kind == "call" && f.target_file == "a.cs"),
                ty == "int",
                "{facts:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn relink_snake_case_after_declaration_rename() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        fs::write(
            root.join("a.cs"),
            "class A { public static int Price()=>1; }",
        )?;
        fs::write(root.join("b.cs"), "class B { int Run()=>A.Get_Price(); }")?;
        let mut engine = Engine::open(root)?;
        engine.refresh(root, &Paths::new())?;
        fs::write(
            root.join("a.cs"),
            "class A { public static int Get_Price()=>1; }",
        )?;
        engine.refresh(root, &Paths::from(["a.cs".into()]))?;
        assert!(
            existing(root, "b.cs")
                .unwrap()
                .facts
                .iter()
                .any(|f| f.kind == "call" && f.target_file == "a.cs")
        );
        Ok(())
    }

    #[test]
    fn typescript_reexport_redirects_unedited_transitive_imports() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        for (file, source) in [
            ("a.ts", "export function price(){return 1}"),
            ("b.ts", "export function price(){return 2}"),
            ("barrel.ts", "export {price} from './a'"),
            ("all.ts", "export * from './barrel'"),
            (
                "shop.ts",
                "import {price} from './all'; export function use(){return price()}",
            ),
        ] {
            fs::write(root.join(file), source)?;
        }
        let mut engine = Engine::open(root)?;
        engine.refresh(root, &Paths::new())?;
        let target = || {
            existing(root, "shop.ts")
                .unwrap()
                .facts
                .into_iter()
                .find(|f| f.kind == "call")
                .unwrap()
                .target_file
        };
        assert_eq!(target(), "a.ts");
        fs::write(root.join("barrel.ts"), "export {price} from './b'")?;
        engine.refresh(root, &Paths::from(["barrel.ts".into()]))?;
        assert_eq!(target(), "b.ts");
        fs::write(root.join("barrel.ts"), "export {price} from './a'")?;
        fs::write(root.join("all.ts"), "\nexport * from './barrel'")?;
        engine.refresh(root, &Paths::from(["barrel.ts".into(), "all.ts".into()]))?;
        assert_eq!(target(), "a.ts");
        drop(engine);
        let mut reopen = Engine::open(root)?;
        reopen.refresh(root, &Paths::new())?;
        assert_eq!(target(), "a.ts");
        Ok(())
    }

    #[test]
    fn anonymous_calls_use_a_unique_lexical_method_only() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        fs::write(
            root.join("x.cs"),
            "class First { void Send(){}\nvoid Run() { System.Action callback = () => Send(); }\nvoid F() { Send(); } } class Second { void F() { } }",
        )?;
        let mut engine = Engine::open(root)?;
        engine.refresh(root, &Paths::new())?;
        let doc = existing(root, "x.cs").unwrap();
        assert!(doc.edges.iter().any(|e| e.line == Some(2)
            && e.from.name == "First::Run"
            && e.to.name == "First::Send"));
        assert!(
            !doc.edges
                .iter()
                .any(|e| e.line == Some(3) && e.from.name == "Second::F")
        );
        Ok(())
    }

    #[test]
    fn recover_interrupted_publication_without_reparsing() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        fs::write(root.join("value.py"), "def fresh(): pass")?;
        let mut engine = Engine::open(root)?;
        engine.refresh(root, &Paths::new())?;
        let json = artifact(root, "value.py", "json");
        let bytes = fs::read(&json)?;
        let mut stale: Card = serde_json::from_slice(&bytes)?;
        stale.symbols.clear();
        fs::write(&json, serde_json::to_vec(&stale)?)?;
        engine.db.execute("INSERT INTO publishing VALUES(1)", [])?;
        drop(engine);
        let mut engine = Engine::open(root)?;
        engine.refresh(root, &Paths::new())?;
        assert_eq!(fs::read(json)?, bytes);
        Ok(())
    }
    #[test]
    fn secrets_and_nested_imports() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        for dir in ["billing", "other", "pricing", ".github/workflows"] {
            fs::create_dir_all(root.join(dir))?;
        }
        for (path, text) in [
            ("billing/pricing.py", "def rate(): return 1"),
            ("other/pricing.py", "def rate(): return 2"),
            (
                "consumer.py",
                "from billing.pricing import rate\ndef use(): return rate()",
            ),
            (
                "pricing/cost.go",
                "package pricing\nfunc Cost() int {return 1}\n",
            ),
            (
                "use.go",
                "package main\nimport rates \"shop/pricing\"\nfunc Use() int {return rates.Cost()}\n",
            ),
            ("credentials.py", "def forbidden(): return 'private_tag'"),
            (".github/workflows/key.pem", "private_tag"),
        ] {
            fs::write(root.join(path), text)?;
        }
        let mut index = Engine::open(root)?;
        index.refresh(root, &Paths::new())?;
        assert!(search::explore(root, "private_tag", true)?.is_empty());
        assert!(search::explore(root, "forbidden", true)?.is_empty());
        let targets = |path| {
            existing(root, path)
                .unwrap()
                .edges
                .into_iter()
                .filter(|e| e.kind == "calls")
                .map(|e| e.to.file)
                .collect::<Vec<_>>()
        };
        assert_eq!(targets("consumer.py"), ["billing/pricing.py"]);
        assert_eq!(targets("use.go"), ["pricing/cost.go"]);
        fs::remove_file(root.join("billing/pricing.py"))?;
        index.refresh(root, &Paths::from(["billing/pricing.py".into()]))?;
        assert!(targets("consumer.py").is_empty());
        Ok(())
    }

    #[test]
    fn publish_only_changed_edges() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let file = "order.py";
        for name in ["pay", "tax", "send"] {
            fs::write(
                root.join(format!("{name}.py")),
                format!("def {name}(x): pass"),
            )?;
        }
        fs::write(root.join(file), "def run(x):\n    pay(x)\n    send(x)")?;
        let mut engine = Engine::open(root)?;
        engine.refresh(root, &Paths::new())?;
        engine.db.execute_batch(
            "CREATE TEMP TABLE deleted(id INTEGER);
             CREATE TEMP TRIGGER log_deletes AFTER DELETE ON edges
             BEGIN INSERT INTO deleted VALUES(old.id); END;",
        )?;
        for (body, analyzer, neighbours, deletes) in [
            ("    pay(y)", "Tree-sitter", vec![], 0),
            ("    tax(y)", "Tree-sitter", vec!["pay.py", "tax.py"], 1),
            ("    x = tax(y)", "Tree-sitter", vec!["tax.py"], 1),
            ("    x = tax(y)\n", "Tree-sitter", vec!["send.py"], 1),
            ("    x = tax(y)\n", "semantic", vec!["tax.py", "send.py"], 2),
        ] {
            let src = format!("def run(x):\n{body}\n    send(x)");
            let mut parsed = model(file, "python", &src, None);
            parsed.engine = analyzer.into();
            let unit = Unit {
                id: engine.units[file].id,
                hash: digest(src.as_bytes()),
                language: "python".into(),
                model: parsed,
                targets: BTreeMap::new(),
            };
            let mut publish = Paths::new();
            engine.replace(
                &BTreeMap::from([(file.into(), src)]),
                &Paths::new(),
                Units::from([(file.into(), unit)]),
                &mut publish,
            )?;
            let expected = neighbours
                .into_iter()
                .chain([file])
                .map(str::to_owned)
                .collect();
            assert_eq!(publish, expected, "{body}");
            let deleted: i64 = engine
                .db
                .query_row("SELECT count(*) FROM deleted", [], |r| r.get(0))?;
            assert_eq!(deleted, deletes, "{body}");
            engine.db.execute("DELETE FROM deleted", [])?;
        }
        let links = engine
            .db
            .prepare(
                "SELECT n.name,e.line,e.provenance FROM edges e JOIN nodes n ON n.id=e.target
                 ORDER BY e.line",
            )?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<Vec<(String, u32, String)>>>()?;
        assert_eq!(
            links,
            [
                ("tax".into(), 2, "semantic".into()),
                ("send".into(), 4, "semantic".into()),
            ]
        );
        Ok(())
    }
}
