use super::*;
use crate::report::{Page, Report, Row};
use discovery::catalog;
use rmcp::schemars;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, OnceLock};
#[path = "async_analysis.rs"]
pub(crate) mod async_analysis;
#[path = "callbacks.rs"]
mod callbacks;
use crate::semantic::Callback;
#[path = "discovery.rs"]
pub(crate) mod discovery;
#[path = "navigation.rs"]
pub(crate) mod navigation;
#[path = "outcomes.rs"]
mod outcomes;
pub(crate) use outcomes::{function_exits, returns_value};
#[path = "routes.rs"]
pub(crate) mod routes;
#[path = "scenarios.rs"]
pub(crate) mod scenarios;
#[path = "subsystems.rs"]
mod subsystems;
#[path = "trace_paths.rs"]
mod trace_paths;
#[path = "transports.rs"]
mod transports;
pub(crate) use transports::{http_channel, tool_channel};
#[cfg(test)]
pub(crate) use transports::{http_links, tool_links};

const INDEX: &str = ".architecture-v1";
const HEADER: &[u8] = b"CodeWaymark architecture v1\n";

#[derive(Deserialize, schemars::JsonSchema)]
pub(crate) struct Query {
    /// Trusted absolute project root.
    pub project_path: PathBuf,
    /// module (default), subsystem (inferred from links), file or symbol.
    level: Option<String>,
    /// For level=file, restrict to members and internal links of this subsystem label.
    subsystem: Option<String>,
    /// For level=symbol with an exact file path, select one method.
    symbol: Option<String>,
    /// One-based declaration line to disambiguate symbol.
    line: Option<u32>,
    /// incoming, outgoing or both (default) relative to path or symbol.
    direction: Option<String>,
    /// Project-relative directory or file. Select either end of a link.
    path: Option<String>,
    /// Directory depth for module groups, 1 to 8, default 2.
    depth: Option<u8>,
    /// all, call, dependency, dispatch, queue, event, tool, http, websocket, rpc, return, exception or state.
    /// Select state explicitly for per-symbol create, read, update and delete operations.
    kind: Option<String>,
    /// Add inferred dispatch, queues, events and transport links. An explicit kind opts in.
    include_inferred: Option<bool>,
    /// Include test files and their links.
    include_tests: Option<bool>,
    #[serde(flatten)]
    page: Page,
}

// Persist one projection per published card. Readers in other MCP sessions can
// share the writer's snapshot without opening every JSON card.
#[derive(Default, Serialize, Deserialize)]
pub(super) struct Index {
    files: BTreeMap<String, Entry>,
    // None until the first successful publication reconciles the on-disk cards.
    #[serde(skip)]
    changed: Option<Paths>,
    #[serde(skip)]
    pub(super) generation: Option<String>,
    // Shared by readers of this generation for each combination of transfer options.
    #[serde(skip)]
    transfer_keys: [OnceLock<scenarios::TransferKeys>; 8],
    #[serde(skip)]
    async_data: OnceLock<async_analysis::Cache>,
    // The writer retries a failed mirror after the SQLite commit. Reopening
    // reconstructs the outline from the cards even when no source changed.
    #[serde(skip)]
    pub(super) outline: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct Entry {
    sha: String,
    #[serde(default)]
    scenario_stamp: String,
    language: String,
    links: Vec<Link>,
    // Absent on a snapshot still published by a pre-1.7 writer.
    typed: Option<Vec<crate::semantic::AsyncType>>,
    methods: BTreeMap<String, u32>,
    contracts: BTreeMap<String, u32>,
    ports: Vec<bridges::Port>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    transports: Vec<transports::Port>,
    #[serde(default, skip_serializing_if = "transports::Registrations::is_empty")]
    registrations: transports::Registrations,
    #[serde(default)]
    registrations_indexed: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    states: Vec<transports::State>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    callback_gaps: Vec<callbacks::Gap>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    callback_version: Option<u8>,
    #[serde(default)]
    outcomes: outcomes::Summary,
    #[serde(skip)]
    local: Option<Arc<outcomes::Local>>,
    #[serde(skip)]
    projection_input: Option<[u8; 32]>,
    #[serde(skip)]
    rules: catalog::Local,
}

#[derive(Serialize, Deserialize)]
struct Link {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    callback: Option<Box<Callback>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    span: Option<[u32; 2]>,
    from: String,
    #[serde(default)]
    declaration: Option<u32>,
    line: u32,
    to: Endpoint,
    kind: String,
    provenance: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    bindings: Vec<(String, String)>,
}

fn qualified(owner: &str, name: &str) -> String {
    format!("{owner}::{name}")
}

/// The pending flag and committed generation must describe the same SQLite snapshot.
pub(crate) fn publication(root: &Path) -> Result<(bool, Option<String>)> {
    let Some(mut db) = Index::reader(root)? else {
        return Ok((false, None));
    };
    let tx = db.transaction()?;
    let pending = tx.table_exists(None, "publishing")?
        && tx.query_row("SELECT EXISTS(SELECT 1 FROM publishing)", [], |r| r.get(0))?;
    let generation = if tx.table_exists(None, "architecture_state")? {
        tx.query_row("SELECT MAX(generation) FROM architecture_state", [], |r| {
            r.get(0)
        })?
    } else {
        None
    };
    Ok((pending, generation))
}

impl Index {
    pub(super) fn scenario_source_current(&self, root: &Path, file: &str) -> bool {
        let path = root.join(file);
        plain(root, &path)
            && self
                .files
                .get(file)
                .is_none_or(|entry| fs::read(path).is_ok_and(|bytes| digest(&bytes) == entry.sha))
    }

    pub(super) fn scenario_stamp(&self, file: &str) -> Option<String> {
        self.files
            .get(file)
            .map(|entry| entry.scenario_stamp.clone())
    }

    fn mark(&mut self, file: &str) {
        if let Some(changed) = &mut self.changed {
            changed.insert(file.to_owned());
        }
    }

    pub(super) fn merge(&mut self, batch: Self) {
        for (file, entry) in batch.files {
            self.mark(&file);
            self.files.insert(file, entry);
        }
    }

    pub(super) fn remove(&mut self, file: &str) {
        self.files.remove(file);
        self.mark(file);
    }

    pub(super) fn remember(&mut self, root: &Path, card: &Card) {
        self.project(root, card, None);
    }

    pub(super) fn project(&mut self, root: &Path, card: &Card, old: Option<&Self>) {
        if card.schema != SCHEMA {
            return;
        }
        let path = root.join(&card.path);
        let mut projection_input = None;
        let (ports, extracted, (outcomes, local), rules) = if (!card.symbols.is_empty()
            || matches!(
                card.language.as_str(),
                "javascript" | "typescript" | "tsx" | "csharp"
            ))
            && plain(root, &path)
            && let Ok(src) = fs::read_to_string(path)
            && digest(src.as_bytes()) == card.sha256
        {
            // Incoming edges are displayed on the card, but do not participate
            // in its outgoing projection. Include resolved targets even when
            // a consumer's own source hash did not change.
            let outgoing: Vec<_> = card
                .edges
                .iter()
                .filter(|e| e.from.file == card.path)
                .collect();
            projection_input = Some(
                Sha256::digest(
                    serde_json::to_vec(&(
                        &card.analyzer,
                        card.callback_version,
                        &card.symbols,
                        &card.facts,
                        outgoing,
                    ))
                    .unwrap(),
                )
                .into(),
            );
            let previous = old
                .and_then(|index| index.files.get(&card.path))
                .filter(|entry| entry.sha == card.sha256 && entry.language == card.language);
            if previous.is_some_and(|entry| entry.projection_input == projection_input) {
                return;
            }
            (
                if card.symbols.is_empty() {
                    vec![]
                } else {
                    bridges::extract(card, &src)
                },
                transports::extract(card, &src),
                outcomes::extract(card, &src, previous.and_then(|entry| entry.local.as_ref())),
                catalog::extract(card, &src),
            )
        } else {
            Default::default()
        };
        let (transports, states, registrations) = extracted;
        let mut methods = BTreeMap::new();
        let mut contracts = BTreeMap::new();
        for sym in &card.symbols {
            let map = match sym.kind.as_str() {
                "interface" | "trait" => &mut contracts,
                "method" | "function" => &mut methods,
                _ => continue,
            };
            // Overloads require semantic dispatch beyond a name match.
            map.entry(sym.name.clone())
                .and_modify(|line| *line = 0)
                .or_insert(sym.line);
        }
        let mut links = Vec::new();
        let mut sites = BTreeMap::new();
        let mut resolved = BTreeMap::<_, BTreeSet<_>>::new();
        let mut precise = BTreeMap::new();
        let mut closure_calls = BTreeSet::new();
        let mut destinations = BTreeMap::new();
        let dependencies = callbacks::dependencies(card);
        for f in &card.facts {
            if f.kind == "call" && !f.target_file.is_empty() && f.target_line > 0 {
                let name = f.name.rsplit('.').next().unwrap_or_default();
                let key = (f.line, f.target_file.as_str(), f.target_line, name);
                if card.analyzer == "Roslyn" && f.closure.is_some() {
                    closure_calls.insert(key);
                }
                *precise.entry(key).or_insert(true) &= f.span.is_some() && identifier(name);
                resolved
                    .entry((f.line, name))
                    .or_default()
                    .insert((&f.target_file, f.target_line));
            }
        }
        for edge in &card.edges {
            if edge.from.file != card.path || edge.provenance == "heuristic" {
                continue;
            }
            let line = edge.line.unwrap_or(edge.from.line);
            if edge.kind == "calls" {
                // A short-name lookup can point at an unrelated interface. Prefer
                // the analyzer's destinations for the same source operation.
                if resolved
                    .get(&(line, view::short(&edge.to.name)))
                    .is_some_and(|targets| !targets.contains(&(&edge.to.file, edge.to.line)))
                {
                    continue;
                }
                let key = (
                    line,
                    edge.to.file.as_str(),
                    edge.to.line,
                    view::short(&edge.to.name),
                );
                if precise.get(&key) == Some(&true) || closure_calls.contains(&key) {
                    // The compiler will supply one link per invocation below.
                    destinations
                        .entry(key)
                        .and_modify(|name| {
                            if *name != Some(edge.to.name.as_str()) {
                                *name = None
                            }
                        })
                        .or_insert(Some(edge.to.name.as_str()));
                    continue;
                }
                sites
                    .entry((key, None))
                    .and_modify(|site| *site = None)
                    .or_insert(Some(links.len()));
            } else if edge.from.file == edge.to.file && edge.kind != "implements" {
                continue;
            }
            let key = (
                line,
                edge.to.file.as_str(),
                edge.to.line,
                edge.kind.as_str(),
                view::short(&edge.to.name),
            );
            let sites = dependencies.get(&key).map_or(&[None][..], Vec::as_slice);
            for &site in sites {
                links.push(Link {
                    callback: site.cloned().map(Box::new),
                    span: None,
                    from: site.map_or(&edge.from.name, |s| &s.owner).clone(),
                    declaration: Some(site.map_or(edge.from.line, |s| s.declaration)),
                    line,
                    to: edge.to.clone(),
                    kind: edge.kind.clone(),
                    provenance: edge.provenance.clone(),
                    bindings: Vec::new(),
                });
            }
        }
        let mut observed = BTreeSet::new();
        for f in &card.facts {
            if f.kind != "call" || f.target_file.is_empty() || f.target_line == 0 {
                continue;
            }
            let name = f.name.rsplit('.').next().unwrap_or_default();
            if !identifier(name) {
                continue;
            }
            let key = (f.line, f.target_file.as_str(), f.target_line, name);
            let span = f.span.filter(|_| precise[&key]);
            let callback = callbacks::bound(f);
            if card.analyzer == "Roslyn" && f.closure.is_some() && callback.is_none() {
                continue;
            }
            let Some(index) = *sites.entry((key, span)).or_insert_with(|| {
                let mut owners = card.symbols.iter().filter(|s| {
                    (s.name == f.owner || view::short(&s.name) == f.owner)
                        && s.line <= f.line
                        && s.end >= f.line
                });
                let from = owners.next().filter(|_| owners.next().is_none());
                links.push(Link {
                    callback: callback.cloned().map(Box::new),
                    span,
                    from: callback
                        .map_or_else(|| from.map_or(&f.owner, |s| &s.name), |s| &s.owner)
                        .clone(),
                    declaration: callback
                        .map(|s| s.declaration)
                        .or_else(|| from.map(|s| s.line)),
                    line: f.line,
                    to: Endpoint {
                        file: f.target_file.clone(),
                        name: destinations
                            .get(&key)
                            .copied()
                            .flatten()
                            .unwrap_or(name)
                            .into(),
                        line: f.target_line,
                    },
                    kind: "calls".into(),
                    provenance: card.analyzer.clone(),
                    bindings: Vec::new(),
                });
                Some(links.len() - 1)
            }) else {
                continue;
            };
            let site = &mut links[index];
            if !observed.insert(index) {
                site.bindings.clear();
            } else {
                site.bindings.extend(
                    f.bindings
                        .iter()
                        .filter(|b| identifier(&b.parameter) && b.input.split('.').all(identifier))
                        .map(|b| (b.input.clone(), b.parameter.clone())),
                );
            }
        }
        self.mark(&card.path);
        self.files.insert(
            card.path.clone(),
            Entry {
                callback_version: card.callback_version,
                callback_gaps: callbacks::gaps(card),
                registrations_indexed: true,
                // Card edges also contain incoming references. A caller moving
                // elsewhere does not change a scenario starting in this file.
                scenario_stamp: digest(
                    &serde_json::to_vec(&(
                        &card.sha256,
                        &card.analyzer,
                        &card.facts,
                        &links,
                        &states,
                        &outcomes,
                        &ports,
                    ))
                    .unwrap(),
                ),
                sha: card.sha256.clone(),
                language: card.language.clone(),
                links,
                typed: Some(card.facts.iter().filter_map(|f| f.typed).collect()),
                methods,
                contracts,
                ports,
                transports,
                registrations,
                states,
                outcomes,
                rules,
                local,
                projection_input,
            },
        );
    }

    #[cfg(test)]
    fn save(&mut self, root: &Path) -> Result<()> {
        drop(index::Engine::open(root)?);
        self.publish_to(root, &mut Connection::open(root.join(crate::DB))?)
    }

    pub(super) fn publish_to(&mut self, root: &Path, db: &mut Connection) -> Result<()> {
        let path = root.join(OUT).join(INDEX);
        if !plain(root, &path) {
            return Err("Unsafe architecture index path".into());
        }
        if path.exists() {
            use std::io::Read;
            let mut prefix = [0; HEADER.len()];
            File::open(&path)?.read_exact(&mut prefix)?;
            if prefix != HEADER {
                return Err("Not a CodeWaymark architecture file".into());
            }
        }
        let tx = db.transaction()?;
        let mut initial = Paths::new();
        let paths = if let Some(changed) = &self.changed {
            changed
        } else {
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS architecture(path TEXT PRIMARY KEY,payload BLOB NOT NULL);
                 CREATE TABLE IF NOT EXISTS architecture_state(id INTEGER PRIMARY KEY CHECK(id=1),generation TEXT NOT NULL);",
            )?;
            // A previous writer may have exited after deleting a card but before publishing.
            initial.extend(self.files.keys().cloned());
            let mut query = tx.prepare("SELECT path FROM architecture")?;
            for path in query.query_map([], |row| row.get::<_, String>(0))? {
                initial.insert(path?);
            }
            &initial
        };
        let mut writes = 0;
        {
            let mut put = tx.prepare(
                "INSERT INTO architecture(path,payload) VALUES(?,?)
                 ON CONFLICT(path) DO UPDATE SET payload=excluded.payload WHERE payload<>excluded.payload",
            )?;
            let mut remove = tx.prepare("DELETE FROM architecture WHERE path=?")?;
            for path in paths {
                writes += match self.files.get(path) {
                    Some(entry) => put.execute((path, serde_json::to_vec(entry)?))?,
                    None => remove.execute([path])?,
                };
            }
        }
        tx.execute(
            "INSERT INTO architecture_state VALUES(1,hex(randomblob(16)))
             ON CONFLICT(id) DO UPDATE SET generation=excluded.generation WHERE ?",
            [writes != 0],
        )?;
        let outline = if writes != 0 || self.changed.is_none() {
            Some(catalog::prepare(self, &tx)?)
        } else {
            None
        };
        // Never announce completion before all projections and the cache key are durable.
        tx.execute("DELETE FROM publishing", [])?;
        tx.commit()?;
        if outline.is_some() {
            self.outline = outline;
        }
        self.changed = Some(Paths::new());
        Ok(())
    }

    pub(super) fn reader(root: &Path) -> Result<Option<Connection>> {
        let file = root.join(crate::DB);
        if !file.exists() {
            return Ok(None);
        }
        if ["", "-wal", "-shm", "-journal"]
            .iter()
            .any(|suffix| !plain(root, &root.join(format!("{}{suffix}", crate::DB))))
        {
            return Err("Unsafe SQLite path".into());
        }
        Ok(Some(Connection::open_with_flags(
            file,
            OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?))
    }

    pub(super) fn published(root: &Path) -> Result<bool> {
        let Some(db) = Self::reader(root)? else {
            return Ok(false);
        };
        Ok(db.table_exists(None, "architecture_state")? || root.join(OUT).join(INDEX).is_file())
    }

    fn inherit_async(&self, previous: Option<&Self>) {
        if let Some(old) = previous.filter(|old| old.async_data.get().is_some()) {
            self.async_data
                .get_or_init(|| async_analysis::Cache::new(self, Some(old)));
        }
    }

    fn cached(
        path: PathBuf,
        key: String,
        read: impl FnOnce() -> Result<Self>,
    ) -> Result<Arc<Self>> {
        type Cache = VecDeque<(PathBuf, String, Arc<Index>)>;
        static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();
        let cache = CACHE.get_or_init(Default::default);
        let previous = {
            let entries = cache.lock().unwrap();
            match entries.iter().find(|(p, _, _)| p == &path) {
                Some((_, hash, hit)) if hash == &key => return Ok(hit.clone()),
                Some((_, _, old)) => Some(old.clone()),
                None => None,
            }
        };
        let index = Arc::new(read()?);
        index.inherit_async(previous.as_deref());
        let mut entries = cache.lock().unwrap();
        entries.retain(|(p, _, _)| p != &path);
        entries.push_front((path, key, index.clone()));
        entries.truncate(4);
        Ok(index)
    }

    pub(super) fn load(root: &Path) -> Result<Arc<Self>> {
        let path = root.join(OUT).join(INDEX);
        if !plain(root, &path) {
            return Err("Unsafe architecture index path".into());
        }
        for _ in 0..180 {
            if let Some(mut db) = Self::reader(root)?
                && db.table_exists(None, "architecture_state")?
            {
                // Read the token and rows in one snapshot, even during concurrent publication.
                let tx = db.transaction()?;
                let key: String = tx.query_row(
                    "SELECT generation FROM architecture_state WHERE id=1",
                    [],
                    |r| r.get(0),
                )?;
                return Self::cached(path, key.clone(), || {
                    let mut index = Self {
                        generation: Some(key),
                        ..Self::default()
                    };
                    let mut query = tx.prepare("SELECT path,payload FROM architecture")?;
                    let mut rows = query.query([])?;
                    while let Some(row) = rows.next()? {
                        index.files.insert(
                            row.get(0)?,
                            serde_json::from_slice(row.get_ref(1)?.as_blob()?)?,
                        );
                    }
                    Ok(index)
                });
            }
            if path.exists() {
                let bytes = fs::read(&path)?;
                let payload = bytes
                    .strip_prefix(HEADER)
                    .ok_or("Unknown architecture file")?;
                return Self::cached(path, digest(payload), || {
                    Ok(serde_json::from_slice(payload)?)
                });
            }
            thread::sleep(Duration::from_millis(100));
        }
        Err("Карта ещё строится. Повторите запрос после индексации.".into())
    }

    fn pending(&self, root: &Path) -> Result<bool> {
        let Some(db) = Self::reader(root)? else {
            return Ok(false);
        };
        if db.query_row("SELECT EXISTS(SELECT 1 FROM publishing)", [], |r| r.get(0))? {
            return Ok(true);
        }
        if let Some(key) = &self.generation
            && db.query_row(
                "SELECT generation<>? FROM architecture_state WHERE id=1",
                [key],
                |r| r.get(0),
            )?
        {
            return Ok(true);
        }
        let mut files = db.prepare("SELECT path,content_hash FROM files WHERE generated=0")?;
        let mut rows = files.query([])?;
        while let Some(row) = rows.next()? {
            let file: String = row.get(0)?;
            let hash: String = row.get(1)?;
            if self.files.get(&file).is_none_or(|entry| entry.sha != hash) {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

// Queries share decoded entries but never a freshness decision. Verify sources
// on every request, including declarations used only for inferred transfers.
struct Snapshot<'a> {
    registrations_ready: bool,
    files: BTreeMap<&'a str, &'a Entry>,
    verified: BTreeMap<&'a str, &'a str>,
}

impl<'a> Snapshot<'a> {
    fn check_version(&self, report: &mut Report) {
        if self.files.values().any(|entry| entry.typed.is_none()) {
            report.incomplete = true;
            report.notes.push("Индекс старой версии. Перезапустите процессы CodeWaymark, которые следят за этим проектом, и повторите запрос.".into());
        }
    }

    fn fingerprint(&self) -> String {
        digest(
            serde_json::to_string(
                &self
                    .files
                    .iter()
                    .map(|(f, e)| (f, &e.sha))
                    .collect::<Vec<_>>(),
            )
            .unwrap()
            .as_bytes(),
        )
    }

    fn new(
        index: &'a Index,
        root: &Path,
        tests: bool,
        report: &mut Report,
    ) -> std::result::Result<Self, String> {
        let entries: Vec<_> = index
            .files
            .iter()
            .filter(|(file, _)| tests || !is_test(file))
            .map(|(f, e)| (f.as_str(), e))
            .collect();
        let verify = |items: &[(&'a str, &'a Entry)]| {
            items
                .iter()
                .copied()
                .filter_map(|(file, e)| {
                    let path = root.join(file);
                    if !plain(root, &path) {
                        return None;
                    }
                    let src = fs::read(path).ok()?;
                    (digest_hex(&src) == e.sha.as_bytes()).then_some((file, e, src.len()))
                })
                .collect::<Vec<_>>()
        };
        let current = if entries.len() < 64 {
            verify(&entries)
        } else {
            thread::scope(|scope| {
                entries
                    .chunks(entries.len().div_ceil(6))
                    .map(|part| scope.spawn(move || verify(part)))
                    .collect::<Vec<_>>()
                    .into_iter()
                    .flat_map(|job| job.join().expect("verify sources"))
                    .collect()
            })
        };
        let registrations_indexed = entries.iter().all(|(_, e)| e.registrations_indexed);
        if !registrations_indexed {
            report.incomplete = true;
            report
                .notes
                .push("Для анализа регистраций обновите индекс в CodeWaymark 2.0.".into());
        }
        if current.len() != entries.len() {
            report.incomplete = true;
            report
                .notes
                .push("Исключены изменённые или недоступные файлы.".into());
        }
        let pending = index.pending(root).map_err(|e| e.to_string())?;
        if pending {
            report.incomplete = true;
            report
                .notes
                .push("Карта ещё синхронизируется с индексом.".into());
        }
        // Larger legacy files use a metadata fingerprint in pagination.
        let registrations_ready =
            registrations_indexed && !pending && current.len() == entries.len();
        let mut verified = BTreeMap::new();
        let files = current
            .into_iter()
            .map(|(file, e, len)| {
                if len as u64 <= crate::report::MAX_HASH_BYTES {
                    verified.insert(file, e.sha.as_str());
                }
                (file, e)
            })
            .collect();
        Ok(Self {
            files,
            verified,
            registrations_ready,
        })
    }

    fn transfers(&self, prefix: &str, kind: &str) -> Report {
        let mut report = Report::default();
        if matches!(kind, "all" | "dispatch") {
            self.dispatch(prefix, &mut report);
        }
        if self.registrations_ready && matches!(kind, "all" | "event" | "queue") {
            let files: Paths = self.files.keys().map(|f| (*f).to_owned()).collect();
            let ports: Vec<_> = self
                .files
                .iter()
                .filter(|(_, e)| !e.ports.is_empty())
                .map(|(&f, e)| {
                    let selected: Vec<_> = e
                        .ports
                        .iter()
                        .filter(|p| p.current(&files) && (kind == "all" || kind == p.kind()))
                        .cloned()
                        .collect();
                    (f, selected)
                })
                .collect();
            bridges::connect(ports.iter().map(|(f, p)| (*f, p.as_slice())), &mut report);
            for row in &mut report.rows {
                if let Some(handler) = row.data["handler"]["symbol"].as_str()
                    && let Some(line) = row.data["handler"]["line"].as_u64()
                    && let Some(file) = row.data["handler"]["file"].as_str()
                    && let Some(to) = &mut row.to
                {
                    to.file = file.to_owned();
                    to.line = line as u32;
                    row.label = format!(
                        "{} → {handler}",
                        row.data["from"].as_str().unwrap_or_default()
                    );
                    row.data["to"] = json!(handler);
                }
            }
        }
        if self.registrations_ready && matches!(kind, "all" | "tool") {
            transports::tools(self, prefix, &mut report);
        }
        if self.registrations_ready && matches!(kind, "all" | "http" | "websocket" | "rpc") {
            transports::connect(self, prefix, kind, &mut report);
        }
        if matches!(kind, "return" | "exception") {
            outcomes::connect(self, prefix, kind, &mut report);
        }
        report
    }

    fn dispatch(&self, prefix: &str, report: &mut Report) {
        let mut targets = BTreeMap::<_, Vec<_>>::new();
        for (&file, entry) in &self.files {
            for link in &entry.links {
                if link.kind != "implements" {
                    continue;
                }
                let Some(contract) = self.files.get(link.to.file.as_str()) else {
                    continue;
                };
                if contract.contracts.get(&link.to.name) != Some(&link.to.line) {
                    continue;
                }
                let prefix = qualified(&link.to.name, "");
                for (method, &line) in contract
                    .methods
                    .range(prefix.clone()..)
                    .take_while(|(m, _)| m.starts_with(&prefix))
                {
                    let name = &method[prefix.len()..];
                    let concrete = qualified(&link.from, name);
                    if line > 0
                        && identifier(name)
                        && !contract.methods.iter().any(|(other, &n)| {
                            n == line && other != method && view::short(other) == name
                        })
                        && let Some(&dest) = entry.methods.get(&concrete)
                        && dest > 0
                        && (link.provenance != "Roslyn"
                            || entry.links.iter().any(|member| {
                                member.kind == "implements"
                                    && member.from == concrete
                                    && member.declaration == Some(dest)
                                    && member.to.file == link.to.file
                                    && member.to.name == *method
                                    && member.to.line == line
                            }))
                    {
                        targets
                            .entry((&link.to.file, line, name))
                            .or_default()
                            .push((file, dest, concrete, method));
                    }
                }
            }
        }
        for (&file, entry) in &self.files {
            for call in &entry.links {
                if call.kind != "calls" || !call.current(self) {
                    continue;
                }
                let key = (&call.to.file, call.to.line, view::short(&call.to.name));
                if let Some(matches) = targets.get(&key) {
                    for (dest, line, method, via) in matches {
                        if !scoped(file, prefix) && !scoped(dest, prefix) {
                            continue;
                        }
                        if report.rows.len() >= 10_000 {
                            report.incomplete = true;
                            report.notes.push(
                                "Показано до 10000 переходов через интерфейсы. Уточните path."
                                    .into(),
                            );
                            return;
                        }
                        let mut data = json!({"from":call.from,"to":method,"via":via,
                            "interface_file":call.to.file,"interface_line":call.to.line,
                            "bindings":call.bindings,"span":call.span,"alternatives":matches.len()});
                        if let Some(callback) = &call.callback {
                            data["callback"] = json!(callback);
                        }
                        report.rows.push(
                            Row::new(
                                "dispatch",
                                file,
                                call.line,
                                format!("{} → {via} → {method}", call.from),
                                "inferred",
                                1,
                            )
                            .to(dest, *line)
                            .data(data),
                        );
                    }
                }
            }
        }
    }
}

impl Link {
    fn current(&self, graph: &Snapshot) -> bool {
        self.callback
            .as_deref()
            .is_none_or(|c| callbacks::current(c, graph))
    }

    fn row(&self, category: &str, file: &str) -> Row {
        let mut data = json!({"from":self.from,"declaration":self.declaration,"to":self.to.name,
            "relation":self.kind,"bindings":self.bindings,"span":self.span});
        if let Some(callback) = &self.callback {
            data["callback"] = json!(callback);
        }
        Row::new(
            category,
            file,
            self.line,
            format!("{} → {}", self.from, self.to.name),
            &self.provenance,
            1,
        )
        .to(&self.to.file, self.to.line)
        .data(data)
    }
}

#[derive(Default)]
pub(crate) struct AuditLinks {
    pub http: Option<(Vec<Row>, Vec<Row>)>,
    pub tools: Option<Vec<Row>>,
    pub events: Option<Vec<Row>>,
}

// Verify the project once per audit, even when the map spans several transports.
pub(crate) fn audit_links(
    root: &Path,
    http: bool,
    tools: bool,
    events: bool,
) -> std::result::Result<AuditLinks, String> {
    if !(http || tools || events) {
        return Ok(AuditLinks::default());
    }
    if !Index::published(root).map_err(|e| e.to_string())? {
        return Err("Индекс архитектуры ещё не опубликован.".into());
    }
    let index = Index::load(root).map_err(|e| e.to_string())?;
    let mut report = Report::default();
    let graph = Snapshot::new(&index, root, false, &mut report)?;
    if report.incomplete {
        return Err(report.notes.join(" "));
    }
    let http = http.then(|| transports::http_rows(&graph).ok()).flatten();
    let tools = tools
        .then(|| {
            transports::tools(&graph, "", &mut report);
            report.rows.retain(|r| r.data["registration"] == true);
            (!report.incomplete).then_some(report.rows)
        })
        .flatten();
    let events = events.then(|| graph.transfers("", "event").rows);
    Ok(AuditLinks {
        http,
        tools,
        events,
    })
}

pub(crate) fn compare_trace(
    root: &Path,
    file: &str,
    hash: &str,
) -> std::result::Result<Report, String> {
    // On cold start wait for publication before checking Git or reading cards.
    let index = Index::load(root).map_err(|e| e.to_string())?;
    let (mut trace, clean) = observed::inspect_checked(root, file, hash)?;
    let observed: BTreeSet<_> = trace
        .rows
        .iter()
        .filter_map(|row| row.to.as_ref().map(|to| (&*row.file, &*to.file)))
        .collect();
    let mut report = Report::default();
    if observed.is_empty() {
        return Ok(trace);
    }
    let snapshot = Snapshot::new(&index, root, true, &mut report)?;
    for (&file, entry) in &snapshot.files {
        for link in &entry.links {
            if link.kind == "calls"
                && link.current(&snapshot)
                && observed.contains(&(file, &link.to.file))
                && snapshot.files.contains_key(link.to.file.as_str())
            {
                report.rows.push(link.row("call", file));
            }
        }
    }
    let inferred = snapshot.transfers("", "all");
    report.incomplete |= inferred.incomplete;
    report.notes.extend(inferred.notes);
    report.rows.extend(inferred.rows.into_iter().filter(|row| {
        row.to
            .as_ref()
            .is_some_and(|to| observed.contains(&(&row.file, &to.file)))
    }));
    observed::compare(root, &clean, &mut trace, &report);
    trace_paths::refine(root, &snapshot, &clean, &mut trace, report.incomplete);
    trace.notes.extend(report.notes);
    Ok(trace)
}

fn scoped(path: &str, prefix: &str) -> bool {
    prefix.is_empty()
        || path == prefix
        || path
            .strip_prefix(prefix)
            .is_some_and(|s| s.starts_with('/'))
}

fn group(path: &str, level: &str, depth: usize) -> String {
    if level != "module" {
        return path.into();
    }
    path.rsplit_once('/').map_or_else(
        || ".".into(),
        |(dir, _)| dir.split('/').take(depth).collect::<Vec<_>>().join("/"),
    )
}

pub(crate) fn read(q: Query) -> std::result::Result<Value, String> {
    let root = &q.project_path;
    let level = q.level.as_deref().unwrap_or("module");
    let depth = q.depth.unwrap_or(2);
    let kind = q.kind.as_deref().unwrap_or("all");
    let path = q.path.as_deref().unwrap_or("").replace('\\', "/");
    let prefix = path.trim_end_matches('/');
    let tests = q.include_tests.unwrap_or(false);
    let inferred_kind = matches!(
        kind,
        "dispatch"
            | "queue"
            | "event"
            | "tool"
            | "http"
            | "websocket"
            | "rpc"
            | "state"
            | "return"
            | "exception"
    );
    let inferred = q.include_inferred.unwrap_or(false) || inferred_kind;
    let direction = q.direction.as_deref().unwrap_or("both");
    if !matches!(level, "module" | "subsystem" | "file" | "symbol")
        || !matches!(direction, "both" | "incoming" | "outgoing")
        || (q.symbol.is_some() && (level != "symbol" || prefix.is_empty()))
        || (q.line.is_some() && q.symbol.is_none())
        || (q.subsystem.is_some() && level != "file")
        || !(1..=8).contains(&depth)
        || !(inferred_kind || matches!(kind, "all" | "call" | "dependency"))
        || !Path::new(&path)
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
    {
        return Err(
            "Проверьте level, depth, kind, path, direction и фильтры symbol, line, subsystem."
                .into(),
        );
    }
    let decoded = Index::load(root).map_err(|e| e.to_string())?;
    let mut report = Report::default();
    let index = Snapshot::new(&decoded, root, tests, &mut report)?;
    let focus = q.symbol.as_deref().map(|name| {
        let entry = index.files.get(prefix)?;
        let card = view::current(root, prefix)?;
        if card.sha256 != entry.sha {
            return None;
        }
        routes::method(&card, name, q.line, false)
    });
    let focus = match focus {
        Some(None) => return Err("Уточните путь к файлу, имя метода и строку объявления.".into()),
        other => other.flatten(),
    };
    let clusters = if level == "subsystem" || q.subsystem.is_some() {
        subsystems::groups(&index)
    } else {
        BTreeMap::new()
    };
    if let Some(name) = &q.subsystem
        && !clusters.values().any(|id| id == name)
    {
        return Err("Подсистема не найдена в текущем индексе.".into());
    }
    let member = |file: &str| {
        q.subsystem
            .as_ref()
            .is_none_or(|id| clusters.get(file) == Some(id))
    };
    if !matches!(kind, "return" | "exception") && direction != "incoming" {
        for (&file, entry) in &index.files {
            if scoped(file, prefix) && member(file) {
                callbacks::diagnose(&mut report, file, entry, focus.as_ref(), kind);
            }
        }
    }
    if matches!(kind, "all" | "call" | "dependency") && direction != "outgoing" {
        for (&file, entry) in &index.files {
            if member(file) {
                callbacks::incoming(&mut report, file, entry, kind, |target, line| {
                    scoped(target, prefix)
                        && member(target)
                        && index.files.contains_key(target)
                        && focus
                            .as_ref()
                            .is_none_or(|m| m.file == target && m.line == line)
                });
            }
        }
    }
    if kind == "state" && direction != "incoming" {
        for (&file, entry) in &index.files {
            if scoped(file, prefix) && member(file) {
                report.rows.extend(
                    entry
                        .states
                        .iter()
                        .filter(|s| {
                            s.current(&index)
                                && focus.as_ref().is_none_or(|m| m.accepts(&s.owner, s.line))
                        })
                        .map(|state| state.row(file)),
                );
            }
        }
    }
    let transfers = if inferred {
        index.transfers(prefix, kind)
    } else {
        Report::default()
    };
    report.incomplete |= transfers.incomplete;
    report.notes.extend(transfers.notes);
    let groups: BTreeMap<_, _> = index
        .files
        .keys()
        .filter(|&&f| member(f))
        .map(|&f| {
            (
                f,
                if level == "subsystem" {
                    clusters[f].clone()
                } else {
                    group(f, level, depth.into())
                },
            )
        })
        .collect();
    let mut internal = BTreeMap::new();
    let mut samples = BTreeMap::<_, Vec<_>>::new();
    let mut nodes = BTreeMap::new();
    let mut counts = BTreeMap::new();
    let mut add = |category: &str,
                   file: &str,
                   target: &str,
                   registration: bool,
                   via_subscription: bool,
                   row: &mut dyn FnMut() -> Row| {
        let outgoing = direction != "incoming" && scoped(file, prefix);
        let incoming = direction != "outgoing" && scoped(target, prefix);
        if !(kind == "all" || kind == category) || !(outgoing || incoming || via_subscription) {
            return;
        }
        let (Some(from), Some(to)) = (groups.get(file), groups.get(target)) else {
            return;
        };
        if level == "symbol" {
            let mut r = row();
            let dest = r.to.as_ref().unwrap().line;
            let name = r.data["from"].as_str().unwrap_or_default();
            let other = r.data["to"].as_str().unwrap_or_default();
            let at_source = focus
                .as_ref()
                .is_some_and(|m| outgoing && m.accepts(name, r.line));
            let at_dest = focus
                .as_ref()
                .is_some_and(|m| incoming && m.accepts(other, dest));
            if focus.is_some() && !at_source && !at_dest && !via_subscription {
                return;
            }
            let definition = |path: &str, symbol: &str, selected: bool| {
                if selected {
                    return focus.as_ref().map(|m| m.line);
                }
                index.files[path]
                    .methods
                    .get(symbol)
                    .copied()
                    .filter(|n| *n != 0)
            };
            let source_line = definition(file, name, at_source);
            let dest_line =
                if matches!(category, "call" | "dispatch") || r.data["handler"].is_object() {
                    Some(dest)
                } else {
                    definition(target, other, at_dest)
                };
            if let Some(line) = source_line {
                r.data["declaration"] = json!(line)
            }
            if let Some(line) = dest_line {
                r.data["to_declaration"] = json!(line)
            }
            report.rows.push(r);
        } else if level == "subsystem" && from == to {
            if file != target {
                *internal.entry(from).or_insert(0usize) += 1;
            }
        } else if from != to || kind != "all" {
            let key = (from, to, category.to_owned());
            let (_, n, registrations) =
                counts.entry(key).or_insert_with(|| (row(), 0usize, 0usize));
            *registrations += usize::from(registration);
            *n += 1;
        }
    };
    for (&file, entry) in &index.files {
        if (kind == "all" || level == "subsystem")
            && level != "symbol"
            && scoped(file, prefix)
            && member(file)
        {
            let node = &groups[file];
            if level == "subsystem" {
                let paths = samples.entry(node).or_default();
                if paths.len() < 5 {
                    paths.push(file);
                }
            }
            let (_, languages) = nodes.entry(node).or_insert_with(|| (file, BTreeMap::new()));
            *languages.entry(&entry.language).or_insert(0usize) += 1;
        }
        if matches!(kind, "all" | "call" | "dependency") {
            for link in entry.links.iter().filter(|link| link.current(&index)) {
                let category = if link.kind == "calls" {
                    "call"
                } else {
                    "dependency"
                };
                add(category, file, &link.to.file, false, false, &mut || {
                    link.row(category, file)
                });
            }
        }
    }
    for row in transfers.rows {
        let Some(to) = &row.to else {
            continue;
        };
        let (category, file, target) = (row.kind.clone(), row.file.clone(), to.file.clone());
        let registration = row.data["registration"] == true;
        let subscription = &row.data["subscription"];
        let via_subscription = category == "event"
            && direction == "both"
            && subscription["file"]
                .as_str()
                .is_some_and(|path| scoped(path, prefix))
            && focus.as_ref().is_none_or(|m| {
                subscription["symbol"]
                    .as_str()
                    .zip(subscription["line"].as_u64())
                    .is_some_and(|(name, line)| m.accepts(name, line as u32))
            });
        let mut row = Some(row);
        add(
            &category,
            &file,
            &target,
            registration,
            via_subscription,
            &mut || row.take().unwrap(),
        );
    }
    for (node, (file, languages)) in nodes {
        let mut data = json!({"files":languages.values().sum::<usize>(),"languages":languages});
        let mut provenance = "indexed";
        if level == "subsystem" {
            provenance = "inferred";
            data["samples"] = json!(samples[node]);
            data["internal_links"] = json!(internal.get(node).copied().unwrap_or(0));
            data["basis"] = json!(if node.ends_with('/') {
                "Каталог файлов без внешних связей"
            } else {
                "Группа по вызовам и зависимостям между файлами"
            });
        }
        report
            .rows
            .push(Row::new(level, file, 1, node.clone(), provenance, 0).data(data));
    }
    let mut links: Vec<_> = counts.into_iter().collect();
    links.sort_by_key(|(_, (_, n, _))| std::cmp::Reverse(*n));
    for ((from, to, category), (mut row, n, registrations)) in links {
        row.label = format!("{from} → {to} ×{n}");
        if matches!(category.as_str(), "call" | "dependency") {
            row.provenance = "indexed".into();
        }
        let mut data = json!({"from":from,"to":to,"count":n,"level":level});
        if category == "tool" {
            data["registrations"] = json!(registrations);
            data["calls"] = json!(n - registrations);
        }
        report.rows.push(row.data(data));
    }
    let hash = index.fingerprint();
    let key = json!([
        "architecture",
        level,
        direction,
        q.symbol,
        q.line,
        q.subsystem,
        depth,
        prefix,
        kind,
        tests,
        inferred,
        hash
    ])
    .to_string();
    let revision = crate::maps::revision(root, None).0;
    report.page_verified(root, &key, &q.page, revision.as_deref(), &index.verified)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn fixture(root: &Path) -> Result<Index> {
        let mut index = Index::default();
        for (file, symbols, edges, facts) in [
            (
                "src/api/store.ts",
                json!([
                    {"kind":"interface","name":"Store","line":2,"end":6},
                    {"kind":"method","name":"Store::save","line":4}
                ]),
                json!([]),
                json!([]),
            ),
            (
                "src/db/sql.ts",
                json!([
                    {"kind":"class","name":"Sql","line":2,"end":6},
                    {"kind":"method","name":"Sql::save","line":4},
                    {"kind":"method","name":"Other::save","line":8}
                ]),
                json!([{"kind":"implements","from":{"file":"src/db/sql.ts","name":"Sql","line":2},
              "to":{"file":"src/api/store.ts","name":"Store","line":2},"arguments":"","result":""}]),
                json!([]),
            ),
            (
                "src/ui/use.ts",
                json!([{"kind":"function","name":"send","line":1,"end":9}]),
                json!([]),
                json!([{"owner":"send","kind":"call","name":"Store.save","line":3,
                "target_file":"src/api/store.ts","target_line":4,
                "bindings":[{"input":"payload","parameter":"item"},{"input":"\"SECRET\"","parameter":"bad"}]}]),
            ),
            ("tests/fake.py", json!([]), json!([]), json!([])),
        ] {
            fs::create_dir_all(root.join(file).parent().unwrap())?;
            fs::write(root.join(file), "body")?;
            let doc: Card = serde_json::from_value(
                json!({"schema":SCHEMA,"sha256":digest(b"body"),"path":file,
                "language":"typescript","analyzer":"TypeScript","lines":9,
                "symbols":symbols,"edges":edges,"facts":facts}),
            )?;
            index.remember(root, &doc);
        }
        Ok(index)
    }

    #[test]
    fn callback_legacy_anonymous_edges_are_not_proof_of_execution() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let file = "Runner.cs";
        fs::write(root.join(file), "body")?;
        let card: Card = serde_json::from_value(json!({
            "schema":SCHEMA,"sha256":digest(b"body"),"path":file,
            "language":"csharp","analyzer":"Roslyn","lines":9,
            "symbols":[{"kind":"method","name":"Run","line":1,"end":6}],
            "edges":[{"kind":"calls","from":{"file":file,"name":"Run","line":1},
                "to":{"file":file,"name":"Ping","line":7},"line":3,
                "provenance":"Roslyn","arguments":"","result":""}],
            "facts":[{"owner":"<anonymous>","closure":[3,8],"kind":"call","name":"Ping",
                "line":3,"target_file":file,"target_line":7}]
        }))?;
        let mut index = Index::default();
        index.remember(root, &card);
        assert!(index.files[file].links.is_empty());
        assert_eq!(index.files[file].callback_gaps.len(), 1);
        let mut legacy = serde_json::to_value(&index.files[file])?;
        legacy.as_object_mut().unwrap().remove("callback_version");
        legacy.as_object_mut().unwrap().remove("callback_gaps");
        index
            .files
            .insert(file.into(), serde_json::from_value(legacy)?);
        let mut report = Report::default();
        let snapshot = Snapshot::new(&index, root, true, &mut report)?;
        callbacks::diagnose(&mut report, file, snapshot.files[file], None, "call");
        assert!(report.incomplete && report.notes.iter().any(|n| n.contains("Roslyn")));
        Ok(())
    }

    #[test]
    fn roslyn_dispatch_requires_an_implemented_member() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let mut index = fixture(root)?;
        let file = "src/db/sql.ts";
        index.files.get_mut(file).unwrap().links[0].provenance = "Roslyn".into();
        index.save(root)?;
        let args = json!({"level":"symbol","kind":"dispatch"});
        assert_eq!(query(root, args.clone())?["total"], 0);
        let links = &mut index.files.get_mut(file).unwrap().links;
        let mut member = serde_json::to_value(&links[0])?;
        member["from"] = json!("Sql::save");
        member["declaration"] = json!(4);
        member["to"]["name"] = json!("Store::save");
        member["to"]["line"] = json!(4);
        links.push(serde_json::from_value(member)?);
        index.mark(file);
        index.save(root)?;
        assert_eq!(query(root, args)?["total"], 1);
        Ok(())
    }

    #[test]
    fn ambiguous_sites_and_same_line_methods_do_not_mix_bindings() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let mut index = fixture(root)?;
        let mut repeated: Card = serde_json::from_value(
            json!({"schema":SCHEMA,"sha256":digest(b"body"),"path":"src/ui/use.ts",
                "language":"typescript","analyzer":"TypeScript","lines":9,"symbols":[],"edges":[],"facts":[
                {"owner":"send","kind":"call","name":"Store.save","line":3,
                    "target_file":"src/api/store.ts","target_line":4,
                    "bindings":[{"input":"a","parameter":"item"}]}
            ]}),
        )?;
        repeated.facts.push(repeated.facts[0].clone());
        repeated.facts[1].bindings[0].input = "b".into();
        index.remember(root, &repeated);
        index.save(root)?;
        let args = json!({"level":"symbol","kind":"dispatch"});
        let page = query(root, args.clone())?;
        assert!(
            page["rows"]
                .as_array()
                .unwrap()
                .iter()
                .all(|r| r["data"]["bindings"] == json!([])),
            "{page}"
        );
        repeated.facts[0].span = Some([40, 47]);
        repeated.facts[1].span = Some([49, 56]);
        repeated.edges.push(serde_json::from_value(json!({
            "from":{"file":"src/ui/use.ts","line":2,"name":"send"},
            "to":{"file":"src/api/store.ts","line":4,"name":"Store::save"},
            "line":3,"arguments":"","result":"","kind":"calls","provenance":"TypeScript","test":false
        }))?);
        index.remember(root, &repeated);
        assert_eq!(index.files["src/ui/use.ts"].links[0].to.name, "Store::save");
        repeated.symbols = serde_json::from_value(json!([
            {"name":"A::send","kind":"method","line":3,"end":3},
            {"name":"B::send","kind":"method","line":3,"end":3}
        ]))?;
        index.remember(root, &repeated);
        assert!(
            index.files["src/ui/use.ts"]
                .links
                .iter()
                .all(|l| l.declaration.is_none())
        );
        index.save(root)?;
        let precise = query(root, args.clone())?;
        let rows = precise["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 2, "{precise}");
        for (row, input) in rows.iter().zip(["a", "b"]) {
            assert_eq!(row["data"]["bindings"], json!([[input, "item"]]));
            assert!(row["data"]["span"].is_array());
        }
        repeated.facts.pop();
        index.remember(root, &repeated);
        index
            .files
            .get_mut("src/api/store.ts")
            .unwrap()
            .methods
            .insert("Other::save".into(), 4);
        index.mark("src/api/store.ts");
        index.save(root)?;
        assert_eq!(query(root, args)?["total"], 0);
        Ok(())
    }

    #[test]
    fn foreign_file_is_preserved_and_pending_new_files_are_reported() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let mut index = fixture(root)?;
        index.save(root)?;
        let db = Connection::open(root.join(crate::DB))?;
        db.execute_batch(
            "INSERT INTO files(path,content_hash,generated) VALUES('new.ts','pending',0)",
        )?;
        assert_eq!(query(root, json!({}))?["incomplete"], true);
        db.execute_batch("DELETE FROM files; INSERT INTO publishing VALUES(1)")?;
        assert!(index.pending(root)?);
        let path = root.join(OUT).join(INDEX);
        fs::write(&path, "foreign")?;
        assert!(index.save(root).is_err());
        assert_eq!(fs::read_to_string(path)?, "foreign");
        Ok(())
    }

    #[test]
    fn resolved_call_displaces_a_conflicting_indexed_name() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let mut index = fixture(root)?;
        let card = serde_json::from_value(
            json!({"schema":SCHEMA,"sha256":digest(b"body"),"path":"src/ui/use.ts",
            "language":"typescript","analyzer":"TypeScript","lines":9,"symbols":[],"edges":[
                {"from":{"file":"src/ui/use.ts","line":2,"name":"run"},"to":{"file":"src/api/store.ts","line":4,"name":"Store::save"},
                 "line":3,"arguments":"","result":"","kind":"calls","provenance":"indexed"}],
            "facts":[{"owner":"run","kind":"call","name":"Other.save","line":3,
                "target_file":"src/db/sql.ts","target_line":8}]}),
        )?;
        index.remember(root, &card);
        index.save(root)?;
        assert_eq!(query(root, json!({"kind":"dispatch"}))?["total"], 0);
        let calls = query(root, json!({"level":"symbol","kind":"call"}))?;
        assert_eq!(calls["total"], 1);
        assert_eq!(calls["rows"][0]["to"]["file"], "src/db/sql.ts");
        Ok(())
    }

    fn query(root: &Path, fields: Value) -> Result<Value> {
        let mut args = fields;
        args["project_path"] = json!(root);
        Ok(read(serde_json::from_value(args)?)?)
    }

    #[test]
    fn transport_inline_http_is_inferred_and_stops_at_the_registration() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::write(
            root.join("source.js"),
            r#"async function poll() {
    await fetch('/private', {cache:'no-store'});
    fetch('/upload', {headers: {method:'GET'}, body: JSON.stringify(msg), method:'post'});
    fetch('/view', {});
    fetch('/private', {method:'GET', ...options});
    fetch('/private', {method:'GET', method:'POST'});
    fetch('/private', {method});
    fetch('/private', {method: verb});
    fetch('/private', {['method']: verb});
    store.fetch('/private');
    fetch('/private', cond ? {} : {method:'POST'});
    fetch('/private', {method:'GET'} || options);
    fetch('/extra');
}"#,
        )?;
        fs::write(
            root.join("Host.cs"),
            "// API\napp.MapGet(\"/private\", () => 1);",
        )?;
        fs::write(
            root.join("routes.ts"),
            r#"function register() {
    router.post('/upload', async (req: Request, res: Response) => res.send(1));
    app.get('/view', function(req, res) { res.end(); });
    app.get('/extra', wrap(() => 1));
    other();
}
function other() {}"#,
        )?;
        let mut engine = index::Engine::open(root)?;
        engine.refresh(root, &Paths::new())?;
        let page = query(root, json!({"kind":"http","level":"symbol"}))?;
        assert_eq!(page["total"], 3, "{page}");
        assert!(!page.to_string().contains("private"));
        let args =
            json!({"project_path":root,"file":"source.js","symbol":"poll","include_inferred":true});
        let trace = routes::trace(serde_json::from_value(args.clone())?)?;
        assert_eq!(trace["total"], 3, "{trace}");
        let scenarios::Document {
            rows,
            files,
            incomplete: partial,
            ..
        } = scenarios::document(&serde_json::from_value(args)?)?;
        assert!(!partial && files.contains("Host.cs") && files.contains("routes.ts"));
        assert!(rows.iter().all(|r| r["file"] == "source.js"));
        for (src, dest, line, verb) in [
            (2, "Host.cs", 2, "GET"),
            (3, "routes.ts", 2, "POST"),
            (4, "routes.ts", 3, "GET"),
        ] {
            for entries in [
                page["rows"].as_array().unwrap(),
                trace["rows"].as_array().unwrap(),
                &rows,
            ] {
                let row = entries
                    .iter()
                    .find(|r| r["line"] == src && r["to"]["file"] == dest)
                    .unwrap();
                assert_eq!(row["to"]["line"], line);
                assert_eq!(row["provenance"], "inferred");
                let data = &row["data"];
                let step = if row["kind"] == "path" {
                    &data["steps"][0]
                } else {
                    data
                };
                assert_eq!(step["terminal"], true);
                assert_eq!(step["verb"], verb);
            }
        }
        Ok(())
    }

    #[test]
    fn transport_audit_excludes_stale_and_ambiguous_http_links() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        assert!(http_links(root).is_err());
        let client =
            "function send(){\nfetch('/one');\nfetch('/two');\nfetch('/one'); fetch('/three');\n}";
        fs::write(root.join("request.js"), client)?;
        fs::write(
            root.join("api.py"),
            "@app.get('/one')\ndef read(): pass\n@app.get('/two')\ndef write(): pass",
        )?;
        fs::write(
            root.join("other.js"),
            "app.get('/two', () => 1);\napp.get('/three', () => 3);",
        )?;
        let mut engine = index::Engine::open(root)?;
        engine.refresh(root, &Paths::new())?;
        let (links, routes) = crate::flows::http_links(root)?;
        assert_eq!(links.len(), 1, "{links:?}");
        let link = &links[0];
        assert_eq!(link.line, 2);
        assert_eq!(link.to.as_ref().unwrap().line, 2);
        assert_eq!(
            link.data["channel"],
            crate::flows::http_channel("get", "/one")
        );
        assert_eq!(routes.len(), 4);
        assert!(routes.iter().any(|r| r.file == "api.py"
            && r.line == 1
            && r.data["channel"] == link.data["channel"]
            && r.data["alternatives"] == 1));
        assert_eq!(
            routes
                .iter()
                .filter(|r| r.data["alternatives"] == 2)
                .count(),
            2
        );
        let revision = "1".repeat(40);
        let path = root.join("graph.json");
        fs::write(
            &path,
            json!({"sources":{"project":revision},
            "flows":{"poll":{"parts":["part.json"]}}})
            .to_string(),
        )?;
        fs::write(
            root.join("part.json"),
            json!({"flow":"poll",
            "nodes":{"A":{"type":"request.js"},"B":{"type":"api.py"}},
            "edges":[{"step":1,"kind":"call","from":"A","to":"B",
                "source":"request.js:2","contract":"GET /one"}]})
            .to_string(),
        )?;
        let step = || -> Result<Value> {
            let report: Value =
                serde_json::from_slice(&fs::read(root.join(OUT).join(".audit.json"))?)?;
            Ok(report["steps"][0].clone())
        };
        let mut audit = crate::maps::Audit::load(root, &path, None, Some(&revision))?;
        audit.refresh(&BTreeSet::new())?;
        let first = step()?;
        assert_eq!(first["coverage"], "partial", "{first}");
        assert_eq!(first["evidence"], "http_link");
        let db = Connection::open(root.join(crate::DB))?;
        db.execute("INSERT INTO publishing VALUES(1)", [])?;
        audit.refresh(&BTreeSet::from(["request.js".into()]))?;
        let pending = step()?;
        assert_eq!(pending["status"], "analysis_unavailable", "{pending}");
        assert!(pending["drift"].is_null());
        db.execute("DELETE FROM publishing", [])?;
        audit.refresh(&BTreeSet::new())?;
        assert_eq!(step()?["evidence"], "http_link");
        fs::write(root.join("request.js"), "stale")?;
        assert!(crate::flows::http_links(root).is_err());
        fs::write(root.join("request.js"), client)?;
        fs::write(root.join("api.py"), "stale")?;
        assert!(crate::flows::http_links(root).is_err());
        Ok(())
    }

    #[test]
    fn transport_literal_route_parameters_are_registration_only() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::write(
            root.join("api.cs"),
            r#"app.MapGet("/orders/{id}/part", () => 1);
app.MapGet("/orders/{id:guid}", () => 2);
app.MapGet($"/orders/{name}", () => 3);
app.MapGet("/orders/{}", () => 4);
app.MapGet("/orders/{id}/part" + suffix, () => 5);"#,
        )?;
        fs::write(
            root.join("request.js"),
            r#"app.get(`/orders/${name}`, () => 1);
function send(id) {
    fetch('/orders/123/part');
    fetch('/orders/{id}/part');
    fetch('/orders/' + id + '/part');
    fetch(`/orders/${id}/part`);
}"#,
        )?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        let (links, routes) = http_links(root)?;
        assert!(links.is_empty());
        assert_eq!(routes.len(), 2, "{routes:?}");
        for (line, path) in [(1, "/orders/{id}/part"), (2, "/orders/{id:guid}")] {
            assert!(routes.iter().any(|r| r.file == "api.cs"
                && r.line == line
                && r.data["channel"] == http_channel("GET", path)));
        }
        Ok(())
    }

    #[test]
    fn transport_snapshot_is_rebuilt_from_old_cards_on_reopen() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::write(root.join("client.py"), "def poll(): requests.get('/x')")?;
        fs::write(root.join("api.cs"), r#"app.MapGet("/x", () => 1);"#)?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        let mut old: Index = serde_json::from_value(json!(&*Index::load(root)?))?;
        old.files.get_mut("api.cs").unwrap().transports.clear();
        let legacy = root.join(OUT).join(INDEX);
        let mut bytes = HEADER.to_vec();
        serde_json::to_writer(&mut bytes, &old)?;
        publish(&legacy, &bytes)?;
        for use_legacy in [false, true] {
            for name in old.files.keys() {
                let mut card = existing(root, name).unwrap();
                card.schema = 6;
                publish(&artifact(root, name, "json"), &serde_json::to_vec(&card)?)?;
            }
            if use_legacy {
                Connection::open(root.join(crate::DB))?
                    .execute_batch("DROP TABLE architecture_state; DROP TABLE architecture;")?;
            } else {
                old.save(root)?;
            }
            assert!(http_links(root)?.0.is_empty());
            let touched = index::Engine::open(root)?.refresh(root, &Paths::new())?;
            assert!(touched.contains("api.cs") && touched.contains("client.py"));
            assert_eq!(existing(root, "api.cs").unwrap().schema, SCHEMA);
            assert_eq!(http_links(root)?.0.len(), 1);
            assert_eq!(fs::read(&legacy)?, bytes);
        }
        Ok(())
    }

    #[test]
    fn transport_routes_require_static_matching_endpoints_and_current_sources() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let mut index = Index::default();
        for (file, src, symbols) in [
            (
                "ui/client.ts",
                r#"function send() {
    fetch('/secret', {method: 'POST'});
    new WebSocket("ws://localhost:9000/live");
    rpc.call('inbox.send', payload);
    fetch('/secret');
    fetch('/secret' + key, {method: 'POST'});
    fetch('/secret', options);
    const example = "rpc.call('inbox.send', payload)";
    // new WebSocket('/live')
}"#,
                vec![("send", 1, 10)],
            ),
            (
                "api/server.py",
                "@app.post('/secret')\ndef save(): pass\n@app.websocket('/live')\ndef feed(): pass\n@rpc.method('inbox.send')\ndef inbox(): pass",
                vec![("save", 2, 2), ("feed", 4, 4), ("inbox", 6, 6)],
            ),
        ] {
            fs::create_dir_all(root.join(file).parent().unwrap())?;
            fs::write(root.join(file), src)?;
            let symbols: Vec<_> = symbols.into_iter().map(|(name, line, end)|
                json!({"kind":"function","name":name,"line":line,"end":end})).collect();
            let raw = json!({"schema":SCHEMA,"sha256":digest(src.as_bytes()),"path":file,
                "language":crate::syntax::language(file),"lines":src.lines().count(),
                "symbols":symbols,"edges":[]});
            publish(&artifact(root, file, "json"), raw.to_string().as_bytes())?;
            index.remember(root, &serde_json::from_value(raw)?);
        }
        index.save(root)?;
        assert_eq!(query(root, json!({"level":"symbol"}))?["total"], 0);
        for (kind, name, line) in [
            ("http", "save", 2),
            ("websocket", "feed", 4),
            ("rpc", "inbox", 6),
        ] {
            let page = query(root, json!({"kind":kind,"level":"symbol","path":"api"}))?;
            assert_eq!(page["total"], 1, "{page}");
            let row = &page["rows"][0];
            assert_eq!(row["data"]["to"], name);
            assert_eq!(row["to"]["line"], line);
            assert_eq!(row["provenance"], "inferred");
            assert!(!page.to_string().contains("secret"));
            assert_eq!(
                query(root, json!({"kind":kind}))?["rows"][0]["provenance"],
                "inferred"
            );
        }
        let paths = routes::trace(serde_json::from_value(
            json!({"project_path":root,"file":"ui/client.ts","symbol":"send","include_inferred":true}),
        )?)?;
        assert_eq!(paths["total"], 3, "{paths}");
        fs::write(root.join("api/server.py"), "def gone(): pass")?;
        let stale = query(root, json!({"kind":"http"}))?;
        assert_eq!(stale["total"], 0);
        assert_eq!(stale["incomplete"], true);
        Ok(())
    }

    #[test]
    fn state_operations_follow_changes_and_ignore_quoted_examples() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let path = root.join("items.py");
        fs::write(
            &path,
            "class Cart:\n    def __init__(self):\n        self.items = {}\n    def use(self, k):\n        value = self.items[k]\n        self.items[k] = 4\n        del self.items[k]\n        print('self.other = 3')",
        )?;
        let mut engine = index::Engine::open(root)?;
        engine.refresh(root, &Paths::new())?;
        let args = json!({"kind":"state","level":"symbol","path":"items.py"});
        let page = query(root, args.clone())?;
        assert_eq!(page["total"], 4, "{page}");
        for (i, operation) in ["create", "read", "update", "delete"].iter().enumerate() {
            let row = &page["rows"][i];
            assert_eq!(row["data"]["operation"], *operation, "{page}");
            assert_eq!(row["data"]["state"], "self.items");
            assert_eq!(row["provenance"], "inferred");
        }
        fs::write(&path, "def empty(): pass")?;
        engine.refresh(root, &Paths::from(["items.py".into()]))?;
        assert_eq!(query(root, args)?["total"], 0);
        Ok(())
    }

    #[test]
    fn transport_registrations_resolve_named_handlers_without_guessing_wrappers() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let mut index = Index::default();
        for (file, src) in [
            (
                "app.ts",
                "function send(){\naxios.post('/a', data);\nfetch('/b');\nclient.call('Get', {});\n}",
            ),
            (
                "api.go",
                "func handle() {}\nfunc register(){http.HandleFunc(\"POST /a\", handle)}",
            ),
            (
                "app.rs",
                "fn handle() {}\nfn register(){ router.route(\"/b\", get(handle)); }",
            ),
            (
                "api.ts",
                "function handle() {}\nserver.register('Get',handle);\napp.post('/a', wrapper(handle));",
            ),
        ] {
            fs::write(root.join(file), src)?;
            let (name, end) = if file == "app.ts" {
                ("send", 5)
            } else {
                ("handle", 1)
            };
            index.remember(
                root,
                &serde_json::from_value(json!({
                    "schema":SCHEMA,"sha256":digest(src.as_bytes()),"path":file,
                    "language":crate::syntax::language(file),"lines":src.lines().count(),
                    "symbols":[{"kind":"function","name":name,"line":1,"end":end}],"edges":[]
                }))?,
            );
        }
        index.save(root)?;
        let page = query(root, json!({"level":"symbol","include_inferred":true}))?;
        let dest: Vec<_> = page["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| &r["to"]["file"])
            .collect();
        assert_eq!(dest, ["api.go", "app.rs", "api.ts"], "{page}");
        Ok(())
    }

    #[test]
    fn state_operations_use_only_current_receiver_and_storage_evidence() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let mut index = Index::default();
        let src = "class Store {\n void apply() {\n  _items.Clear();\n  _value = _count;\n  session.Pending.RemoveRange(0, 1); other.db.Clear();\n }\n}";
        fs::write(root.join("session.cs"), "class Session {}")?;
        index.remember(
            root,
            &serde_json::from_value(json!({
                "schema":SCHEMA,"sha256":digest(b"class Session {}"),"path":"session.cs",
                "language":"csharp","lines":1,"symbols":[],"edges":[]
            }))?,
        );
        fs::write(root.join("store.cs"), src)?;
        index.remember(root,&serde_json::from_value(json!({
            "schema":SCHEMA,"sha256":digest(src.as_bytes()),"path":"store.cs",
            "language":"csharp","lines":6,"symbols":[{"kind":"method","name":"Store::apply","line":2,"end":5}],
            "edges":[],"facts":[
                {"kind":"read","owner":"apply","name":"Store._items","line":3,"target_file":"store.cs","target_line":1},
                {"kind":"write","owner":"apply","name":"_items.Clear","line":3},
                {"kind":"write","owner":"apply","name":"Store._value","line":4,"target_file":"store.cs","target_line":1},
                {"kind":"read","owner":"apply","name":"Store._count","line":4,"target_file":"store.cs","target_line":1},
                {"kind":"read","owner":"apply","name":"Session.Pending","line":5,"target_file":"session.cs","target_line":1}
            ]
        }))?);
        let src = "function save(){ localStorage.setItem('SECRET',payload); }";
        fs::write(root.join("save.js"), src)?;
        index.remember(root,&serde_json::from_value(json!({
            "schema":SCHEMA,"sha256":digest(src.as_bytes()),"path":"save.js",
            "language":"javascript","lines":1,"symbols":[{"kind":"function","name":"save","line":1,"end":1}],
            "edges":[],"facts":[{"kind":"storage","owner":"save","name":"localStorage.setItem","line":1}]
        }))?);
        index.save(root)?;
        let page = query(root, json!({"kind":"state","level":"symbol"}))?;
        let has = |state: &str, operation: &str| {
            page["rows"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["data"]["state"] == state && r["data"]["operation"] == operation)
        };
        assert!(has("Store._items", "delete"), "{page}");
        assert!(has("Store._value", "update"));
        assert!(has("Store._count", "read"));
        assert!(has("Session.Pending", "delete"));
        assert!(!has("db", "delete"));
        fs::write(root.join("session.cs"), "class Changed {}")?;
        let stale = query(root, json!({"kind":"state"}))?;
        assert!(!stale.to_string().contains("Session.Pending"));
        assert!(has("localStorage", "update"));
        assert!(!page.to_string().contains("SECRET"));
        Ok(())
    }

    #[test]
    fn incremental_publication_retries_atomically_and_reads_legacy_snapshots() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let mut index = fixture(root)?;
        drop(index::Engine::open(root)?);
        assert!(!Index::published(root)?);
        let legacy = root.join(OUT).join(INDEX);
        let mut bytes = HEADER.to_vec();
        serde_json::to_writer(&mut bytes, &index)?;
        publish(&legacy, &bytes)?;
        assert!(Index::published(root)?);
        assert_eq!(Index::load(root)?.files.len(), 4);
        index.save(root)?;
        let before = Index::load(root)?;
        let db = Connection::open(root.join(crate::DB))?;
        db.execute_batch(
            "INSERT INTO publishing VALUES(1);
             CREATE TRIGGER untouched BEFORE INSERT ON architecture WHEN NEW.path = 'src/db/sql.ts'
             BEGIN SELECT RAISE(ABORT,'unchanged file was republished'); END;
             CREATE TRIGGER fail BEFORE UPDATE ON architecture WHEN NEW.path = 'src/ui/use.ts'
             BEGIN SELECT RAISE(ABORT,'interrupted'); END;",
        )?;
        index.remove("src/api/store.ts");
        // A changed target can invalidate links without changing the caller's source hash.
        index.remember(
            root,
            &serde_json::from_value(json!({
                "schema":SCHEMA,"sha256":digest(b"body"),"path":"src/ui/use.ts",
                "language":"typescript","analyzer":"TypeScript","lines":9,"symbols":[],"edges":[]
            }))?,
        );
        assert!(index.save(root).is_err());
        assert_eq!(before.generation, Index::load(root)?.generation);
        assert!(before.pending(root)?);
        assert_eq!(
            db.query_row("SELECT count(*) FROM architecture", [], |r| r
                .get::<_, i64>(0))?,
            4
        );
        db.execute_batch("DROP TRIGGER fail")?;
        index.save(root)?;
        let after = Index::load(root)?;
        assert!(!after.pending(root)?);
        assert!(before.pending(root)?);
        assert!(!after.files.contains_key("src/api/store.ts"));
        assert!(after.files["src/ui/use.ts"].links.is_empty());
        assert!(!before.files["src/ui/use.ts"].links.is_empty());
        assert_eq!(fs::read(legacy)?, bytes);
        Ok(())
    }

    #[test]
    fn interrupted_deletion_is_reconciled_after_reopening() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let source = root.join("old.py");
        fs::write(&source, "def old(): pass")?;
        let mut engine = index::Engine::open(root)?;
        engine.refresh(root, &Paths::new())?;
        assert!(Index::published(root)?);
        let db = Connection::open(root.join(crate::DB))?;
        db.execute_batch(
            "CREATE TRIGGER stop_delete BEFORE DELETE ON architecture
             BEGIN SELECT RAISE(ABORT,'interrupted'); END;",
        )?;
        fs::remove_file(source)?;
        assert!(
            engine
                .refresh(root, &Paths::from(["old.py".into()]))
                .is_err()
        );
        drop(engine);
        assert!(existing(root, "old.py").is_none());
        let interrupted = Index::load(root)?;
        assert!(interrupted.files.contains_key("old.py"));
        assert!(interrupted.pending(root)?);
        db.execute_batch("DROP TRIGGER stop_delete")?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        let recovered = Index::load(root)?;
        assert!(recovered.files.is_empty());
        assert!(!recovered.pending(root)?);
        Ok(())
    }

    #[test]
    fn reads_share_the_same_decoded_snapshot_until_publication() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let mut index = fixture(root)?;
        index.save(root)?;
        let first = Index::load(root)?;
        let second = Index::load(root)?;
        assert_eq!(
            first.files["src/ui/use.ts"].links.as_ptr(),
            second.files["src/ui/use.ts"].links.as_ptr()
        );
        index.remove("src/ui/use.ts");
        index.save(root)?;
        assert!(!Index::load(root)?.files.contains_key("src/ui/use.ts"));
        assert!(first.files.contains_key("src/ui/use.ts"));
        Ok(())
    }

    #[test]
    fn inferred_target_requires_contract_owner_and_fresh_sources() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let mut index = fixture(root)?;
        index.save(root)?;
        let args = json!({"level":"symbol","kind":"dispatch","path":"src/db"});
        let page = query(root, args.clone())?;
        assert_eq!(page["total"], 1, "{page}");
        let link = &page["rows"][0];
        assert_eq!(link["line"], 3);
        assert_eq!(link["data"]["via"], "Store::save");
        assert_eq!(link["data"]["to"], "Sql::save");
        assert_eq!(link["data"]["bindings"][0], json!(["payload", "item"]));
        assert_eq!(link["provenance"], "inferred");
        assert!(!page.to_string().contains("SECRET"));
        assert!(
            !query(root, json!({"level":"symbol"}))?
                .to_string()
                .contains("dispatch")
        );
        fs::write(root.join("src/api/store.ts"), "edit")?;
        let stale = query(root, args.clone())?;
        assert_eq!(stale["total"], 0);
        assert_eq!(stale["incomplete"], true);
        fs::write(root.join("src/api/store.ts"), "body")?;
        index.remove("src/db/sql.ts");
        index.save(root)?;
        assert_eq!(query(root, args)?["total"], 0);
        Ok(())
    }

    #[test]
    fn symbol_pages_reuse_current_hashes_and_recheck_equal_length_edits() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fixture(root)?.save(root)?;
        let args = json!({"level":"symbol","page_size":1});
        crate::report::FINGERPRINT_READS.set(0);
        let first = query(root, args.clone())?;
        assert!(first["next_cursor"].is_string());
        assert_eq!(crate::report::FINGERPRINT_READS.get(), 0);
        fs::write(root.join("src/api/store.ts"), "edit")?;
        let mut next = args.clone();
        next["cursor"] = first["next_cursor"].clone();
        assert!(query(root, next).is_err());
        assert_eq!(query(root, args)?["incomplete"], true);
        Ok(())
    }

    #[test]
    fn oversized_legacy_sources_keep_the_metadata_fingerprint() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let mut index = fixture(root)?;
        let large = vec![b'a'; 2 * 1024 * 1024 + 1];
        let file = "src/api/store.ts";
        fs::write(root.join(file), &large)?;
        index.files.get_mut(file).unwrap().sha = digest(&large);
        index.save(root)?;
        crate::report::FINGERPRINT_READS.set(0);
        let page = query(root, json!({"level":"symbol"}))?;
        assert_eq!(page["total"], 2);
        assert_eq!(crate::report::FINGERPRINT_READS.get(), 1);
        Ok(())
    }

    #[test]
    fn neighbors_keep_the_declaration_of_overloaded_callers() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let src = "class Store {\n  int Resolve() {\n    return Resolve(1);\n  }\n  int Resolve(int n) {\n    return Load(n);\n  }\n  int Load(int n) { return n; }\n}";
        fs::write(root.join("Store.cs"), src)?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        let page = query(
            root,
            json!({"level":"symbol","path":"Store.cs","kind":"call"}),
        )?;
        let rows = page["rows"].as_array().unwrap();
        for (site, decl, dest) in [(3, 2, 5), (6, 5, 8)] {
            let row = rows
                .iter()
                .find(|r| r["line"] == site)
                .unwrap_or_else(|| panic!("{page}"));
            assert_eq!(row["data"]["declaration"], decl, "{page}");
            assert_eq!(row["data"]["to_declaration"], dest);
        }
        Ok(())
    }

    #[test]
    fn neighbors_are_scoped_by_file_method_direction_and_definition() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let src = "def price():\n    return 3\ndef pay():\n    return price()\ndef show():\n    return pay()\n";
        fs::write(root.join("shop.py"), src)?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        let ask = |symbol: &str, line: u32, dir: &str| {
            query(
                root,
                json!({"level":"symbol","path":"shop.py",
            "symbol":symbol,"line":line,"direction":dir,"kind":"call"}),
            )
        };
        let page = ask("pay", 3, "incoming")?;
        assert_eq!(page["total"], 1, "{page}");
        assert_eq!(page["rows"][0]["data"]["from"], "show");
        assert_eq!(page["rows"][0]["data"]["declaration"], 5);
        assert_eq!(page["rows"][0]["data"]["to_declaration"], 3);
        let out = ask("pay", 3, "outgoing")?;
        assert_eq!(out["total"], 1);
        assert_eq!(out["rows"][0]["data"]["to"], "price");
        assert_eq!(ask("pay", 3, "both")?["total"], 2);
        assert!(ask("pay", 4, "incoming").is_err());
        assert!(ask("pay", 3, "diagonal").is_err());
        assert!(query(root, json!({"level":"file","symbol":"pay"})).is_err());
        Ok(())
    }

    #[test]
    fn subsystem_groups_cross_directories_by_links_and_drills_into_members() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let mut index = Index::default();
        for (file, other) in [
            ("web/a.ts", "core/b.rs"),
            ("core/b.rs", "web/a.ts"),
            ("web/c.ts", "core/d.rs"),
            ("core/d.rs", "web/c.ts"),
            ("misc/alone.py", ""),
        ] {
            fs::create_dir_all(root.join(file).parent().unwrap())?;
            fs::write(root.join(file), "body")?;
            let facts = if other.is_empty() {
                vec![]
            } else {
                vec![
                    json!({"owner":"run","kind":"call","line":1,"name":"run","target_file":other,"target_line":1}),
                ]
            };
            let raw = json!({"schema":SCHEMA,"sha256":digest(b"body"),"path":file,
                "language":file.rsplit('.').next(),"lines":1,"symbols":[{"kind":"function","name":"run","line":1,"end":1}],"edges":[],"facts":facts});
            index.remember(root, &serde_json::from_value(raw)?);
        }
        index.save(root)?;
        let page = query(root, json!({"level":"subsystem"}))?;
        assert_eq!(page["total"], 3, "{page}");
        let nodes = page["rows"].as_array().unwrap();
        let a = nodes
            .iter()
            .find(|r| r["data"]["samples"].to_string().contains("web/a.ts"))
            .unwrap();
        assert_eq!(a["data"]["files"], 2);
        assert_eq!(a["data"]["internal_links"], 2);
        assert_eq!(a["provenance"], "inferred");
        let group = &a["label"];
        let inside = query(root, json!({"level":"file","subsystem":group}))?;
        assert_eq!(inside["total"], 4, "{inside}");
        assert!(!inside.to_string().contains("web/c.ts"));
        assert!(query(root, json!({"level":"file","subsystem":"missing"})).is_err());
        assert_eq!(query(root, json!({"level":"subsystem"}))?, page);
        fs::write(root.join("core/b.rs"), "stale")?;
        let changed = query(root, json!({"level":"subsystem"}))?;
        assert_eq!(changed["incomplete"], true);
        assert!(!changed.to_string().contains("core/b.rs"));
        Ok(())
    }

    #[test]
    fn components_expand_to_files_and_path_has_a_segment_boundary() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fixture(root)?.save(root)?;
        let summary = query(root, json!({}))?;
        assert!(summary.to_string().contains("src/ui"));
        assert!(!summary.to_string().contains("fake.py"));
        assert!(
            query(root, json!({"level":"file","include_tests":true}))?
                .to_string()
                .contains("fake.py")
        );
        assert_eq!(query(root, json!({"path":"src/u"}))?["total"], 0);
        let cursor = query(root, json!({"page_size":1}))?["next_cursor"].clone();
        assert!(query(root, json!({"level":"file","cursor":cursor})).is_err());
        Ok(())
    }

    #[test]
    fn registration20_tool_follows_resolved_constant_and_same_type_handler() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let mut index = Index::default();
        let keys = "class Keys {\n public const string Job = \"run_private\";\n}";
        let src = r#"class Worker {
    public ToolDefinition Definition { get; } = new() {
        Name = Keys.Job,
    };
    public void ExecuteAsync() {
        store.Save();
    }
}
class Other { public void ExecuteAsync() {} }"#;
        for (file, code, symbols, facts) in [
            (
                "Keys.cs",
                keys,
                json!([{"kind":"field","name":"Keys::Job","line":2,"end":2}]),
                json!([]),
            ),
            (
                "Action.cs",
                src,
                json!([
                    {"kind":"property","name":"Worker::Definition","line":2,"end":4},
                    {"kind":"method","name":"Worker::ExecuteAsync","line":5,"end":7},
                    {"kind":"method","name":"Other::ExecuteAsync","line":9,"end":9}
                ]),
                json!([
                    {"kind":"write","owner":"Definition","name":"ToolDefinition.Name","line":3,
                        "bindings":[{"input":"Keys.Job","parameter":"write"}]},
                    {"kind":"read","owner":"Definition","name":"Keys.Job","line":3,
                        "target_file":"Keys.cs","target_line":2},
                    {"kind":"call","owner":"ExecuteAsync","name":"Store.Save","line":6,
                        "target_file":"Store.cs","target_line":1}
                ]),
            ),
            (
                "Store.cs",
                "class Store { public void Save() {} }",
                json!([{"kind":"method","name":"Store::Save","line":1,"end":1}]),
                json!([]),
            ),
        ] {
            fs::write(root.join(file), code)?;
            let raw = json!({"schema":SCHEMA,"sha256":digest(code.as_bytes()),"path":file,
                "language":"csharp","analyzer":"Roslyn","lines":code.lines().count(),
                "symbols":symbols,"edges":[],"facts":facts});
            publish(&artifact(root, file, "json"), raw.to_string().as_bytes())?;
            index.remember(root, &serde_json::from_value(raw)?);
        }
        index.save(root)?;
        let request = json!({"level":"symbol","include_inferred":true,"path":"Action.cs"});
        let page = query(root, request.clone())?;
        let row = page["rows"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["kind"] == "tool")
            .unwrap_or_else(|| panic!("{page}"));
        assert_eq!(row["line"], 3);
        assert_eq!(row["to"]["line"], 5);
        assert_eq!(row["data"]["to"], "Worker::ExecuteAsync");
        assert_eq!(
            row["data"]["constant"],
            json!({"file":"Keys.cs","line":2,"symbol":"Keys.Job"})
        );
        assert_eq!(row["data"]["alternatives"], 1);
        assert_eq!(row["provenance"], "inferred");
        assert!(!page.to_string().contains("run_private"));
        assert_eq!(query(root, json!({"level":"symbol"}))?["total"], 1);
        let trace = routes::trace(serde_json::from_value(json!({"project_path":root,
            "file":"Action.cs","symbol":"Worker::ExecuteAsync","include_inferred":true}))?)?;
        assert_eq!(trace["rows"][0]["to"]["file"], "Store.cs");
        // Opening an index from before registrations existed reprojects the
        // current cards even if no declarations changed.
        index.files.get_mut("Action.cs").unwrap().registrations = Default::default();
        let mut legacy = serde_json::to_value(&index.files["Action.cs"])?;
        legacy
            .as_object_mut()
            .unwrap()
            .remove("registrations_indexed");
        index
            .files
            .insert("Action.cs".into(), serde_json::from_value(legacy)?);
        index.mark("Action.cs");
        index.save(root)?;
        assert!(tool_links(root).is_err());
        State::load(root)?.architecture.save(root)?;
        assert_eq!(
            tool_links(root)?[0].data["channel"],
            tool_channel("run_private")
        );
        fs::write(
            root.join("Keys.cs"),
            keys.replace("run_private", "new_name"),
        )?;
        let stale = query(root, request)?;
        assert_eq!(stale["total"], 1, "{stale}");
        assert_eq!(stale["incomplete"], true);
        Ok(())
    }

    #[test]
    fn registration20_callbacks_keep_both_sites_and_skip_setup_calls() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let src = r#"class Worker {
    send(data) {
        fetch('/job');
        this.bus.emit('start', data);
        this.queue.enqueue(data);
    }
    setup() {
        app.get('/job', this.run);
        this.bus.once('start', this.run);
        this.queue.consume(this.run);
        this.other();
    }
    run() { this.finish(); }
    finish() {}
    other() {}
}
class Other { run() {} }"#;
        fs::write(root.join("service.js"), src)?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        let page = query(root, json!({"level":"symbol","include_inferred":true}))?;
        for (kind, from, registration) in [("http", 3, 8), ("event", 4, 9), ("queue", 5, 10)] {
            let row = page["rows"]
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r["kind"] == kind && r["line"] == from)
                .unwrap_or_else(|| panic!("{kind}: {page}"));
            assert_eq!(row["to"]["line"], 13, "{row}");
            assert_eq!(row["data"]["handler"]["symbol"], "Worker::run");
            assert_eq!(row["data"]["subscription"]["line"], registration);
            assert_eq!(row["data"]["alternatives"], 1);
            assert_eq!(row["provenance"], "inferred");
        }
        let route = |inferred| -> Result<Value> {
            Ok(routes::trace(serde_json::from_value(
                json!({"project_path":root,
                "file":"service.js","symbol":"send","include_inferred":inferred}),
            )?)?)
        };
        assert_eq!(route(false)?["total"], 0);
        let trace = route(true)?;
        assert!(trace.to_string().contains("finish"), "{trace}");
        assert!(!trace.to_string().contains("other"));
        Ok(())
    }

    #[test]
    fn registration20_named_tools_cross_languages_with_static_keys_only() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::write(
            root.join("actions.py"),
            "def persist(item):\n    audit(item)\ndef audit(item): pass\nregister_tool('private.save', persist)\n",
        )?;
        fs::write(
            root.join("worker.js"),
            r#"class Worker {
    bind(shadow) {
        registry.registerTool('private.load', this.load);
        registry.registerTool('misbound', shadow);
        registry.registerTool('foreign', other.load);
        registry.registerTool('computed', wrap(this.load));
        registry.registerTool('dynamic' + suffix, this.load);
    }
    load() {}
    send(input) { registry.callTool('private.save', input); }
    missing() { registry.registerTool('unbound', load); }
}
function shadow() {}"#,
        )?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        let links = tool_links(root)?;
        assert_eq!(links.len(), 2, "{links:?}");
        for (file, registration, handler, channel) in [
            ("actions.py", 4, 1, "private.save"),
            ("worker.js", 3, 9, "private.load"),
        ] {
            let row = links.iter().find(|r| r.file == file).unwrap();
            assert_eq!(row.line, registration);
            assert_eq!(row.to.as_ref().unwrap().line, handler);
            assert_eq!(row.data["channel"], tool_channel(channel));
        }
        let trace = routes::trace(serde_json::from_value(json!({"project_path":root,
            "file":"worker.js","symbol":"send","include_inferred":true}))?)?;
        let end = trace["rows"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["to"]["line"] == 3)
            .unwrap_or_else(|| panic!("{trace}"));
        let first = &end["data"]["steps"][0];
        assert_eq!(first["kind"], "tool");
        assert_eq!(first["subscription"]["line"], 4);
        assert_eq!(first["handler"]["line"], 1);
        assert!(!trace.to_string().contains("private.save"));
        Ok(())
    }

    #[test]
    fn registration20_discovery_starts_at_callback_without_invoking_it_from_setup() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::write(
            root.join("service.js"),
            r#"class Feature {
    consume(item) { this.job = item; }
    setup() {
        api.registerTool('job', this.run);
        this.queue.consume(this.consume);
    }
    run(item) { this.saved = item; }
    send(item) { api.callTool('job', item); }
}"#,
        )?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        let page = discovery::discover(serde_json::from_value(
            json!({"project_path":root,"include_inferred":true}),
        )?)?;
        for level in ["module", "file"] {
            let grouped = query(root, json!({"level":level, "kind":"tool"}))?;
            let totals = &grouped["rows"][0]["data"];
            assert_eq!(totals["count"], 2, "{grouped}");
            assert_eq!(totals["registrations"], 1);
            assert_eq!(totals["calls"], 1);
        }
        for (kind, site, line) in [("tool", 4, 7), ("queue", 5, 2)] {
            assert!(
                page["rows"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|r| r["data"]["entry_kind"] == kind
                        && r["data"]["entry_line"] == site
                        && r["line"] == line
                        && r["data"]["effect"]["line"] == line),
                "{page}"
            );
        }
        let trace = routes::trace(serde_json::from_value(json!({"project_path":root,
            "file":"service.js","symbol":"setup","include_inferred":true}))?)?;
        assert_eq!(trace["total"], 0, "{trace}");
        let feature = scenarios::feature(serde_json::from_value(json!({"project_path":root,
            "query":"Feature::run","include_inferred":true}))?)?;
        assert!(feature.to_string().contains("Feature::send"), "{feature}");
        assert!(!feature.to_string().contains("Feature::setup"), "{feature}");
        Ok(())
    }

    #[test]
    fn registration20_does_not_infer_uniqueness_from_stale_files() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::write(
            root.join("service.js"),
            "function send(){ api.callTool('job'); }\nfunction run(){}\napi.registerTool('job', run);",
        )?;
        let other = root.join("other.js");
        fs::write(&other, "function job(){}\napi.registerTool('job', job);")?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        fs::write(other, "function job(){}\n\napi.registerTool('job', job);")?;
        let trace = routes::trace(serde_json::from_value(json!({"project_path":root,
            "file":"service.js","symbol":"send","include_inferred":true}))?)?;
        assert_eq!(trace["incomplete"], true);
        assert_eq!(trace["total"], 0, "{trace}");
        Ok(())
    }

    #[test]
    fn registration20_unknown_handler_cannot_make_another_route_unique() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::write(
            root.join("service.js"),
            r#"class Feature {
    send() { fetch('/job'); }
    setup() {
        app.get('/job', this.one);
        app.get('/job', other.two);
    }
    one() { this.effect(); }
    effect() {}
}"#,
        )?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        let (links, routes) = http_links(root)?;
        assert!(links.is_empty(), "{links:?}");
        assert_eq!(routes.len(), 2);
        assert!(routes.iter().all(|r| r.data["alternatives"] == 2));
        let trace = routes::trace(serde_json::from_value(json!({"project_path":root,
            "file":"service.js","symbol":"send","include_inferred":true}))?)?;
        assert!(!trace.to_string().contains("effect"), "{trace}");
        Ok(())
    }

    #[test]
    fn registration20_competing_destinations_do_not_expand_into_guessed_effects() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::write(
            root.join("service.js"),
            r#"class Feature {
    send(item) {
        api.callTool('job', item);
        this.queue.enqueue(item);
        fetch('/job');
    }
    setup() {
        api.registerTool('job', this.one);
        api.registerTool('job', this.two);
        this.queue.consume(this.one);
        this.queue.consume(this.two);
        app.get('/job', this.one);
        app.get('/job', this.two);
    }
    one() { this.effect(); }
    two() { this.effect(); }
    effect() {}
}"#,
        )?;
        index::Engine::open(root)?.refresh(root, &Paths::new())?;
        let links = tool_links(root)?;
        assert_eq!(links.len(), 2);
        assert!(links.iter().all(|r| r.data["alternatives"] == 2));
        let trace = routes::trace(serde_json::from_value(json!({"project_path":root,
            "file":"service.js","symbol":"send","include_inferred":true}))?)?;
        assert!(!trace.to_string().contains("effect"), "{trace}");
        assert_eq!(trace["total"], 4, "{trace}");
        let feature = scenarios::feature(serde_json::from_value(json!({"project_path":root,
            "query":"send","include_inferred":true}))?)?;
        assert_eq!(feature["total"], 1, "{feature}");
        for row in trace["rows"].as_array().unwrap() {
            let first = &row["data"]["steps"][0];
            assert_eq!(first["alternatives"], 2);
            assert_eq!(first["terminal"], true);
        }
        Ok(())
    }

    #[test]
    fn registration20_rejects_unrelated_writes_and_overloaded_handlers() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let file = "Action.cs";
        let source = r#"class Action {
    public ToolDefinition Definition { get; } = new() {
        Name = "secret_tool",
    };
    public void ExecuteAsync() {}
    public void ExecuteAsync(string input) {}
}"#;
        fs::write(root.join(file), source)?;
        for (target, overloaded, expected) in [
            ("ToolDefinition.Name", false, 1),
            ("ToolDefinition.Name", true, 0),
            ("FakeToolDefinition.Name", false, 0),
        ] {
            let mut index = Index::default();
            let mut symbols = vec![
                json!({"kind":"property","name":"Action::Definition","line":2,"end":4}),
                json!({"kind":"method","name":"Action::ExecuteAsync","line":5,"end":5}),
            ];
            if overloaded {
                symbols
                    .push(json!({"kind":"method","name":"Action::ExecuteAsync","line":6,"end":6}));
            }
            index.remember(root, &serde_json::from_value(json!({
                "schema":SCHEMA,"sha256":digest(source.as_bytes()),"path":file,
                "language":"csharp","analyzer":"Roslyn","lines":source.lines().count(),
                "symbols":symbols,"edges":[],"facts":[{"kind":"write","owner":"Definition","name":target,"line":3}]
            }))?);
            index.save(root)?;
            let page = query(root, json!({"kind":"tool","level":"symbol"}))?;
            assert_eq!(page["total"], expected, "{page}");
            if expected == 1 {
                assert_eq!(
                    page["rows"][0]["data"]["channel"],
                    tool_channel("secret_tool")
                );
            }
        }
        Ok(())
    }
}
