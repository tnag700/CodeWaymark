use crate::{Failure, semantic::Fact};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    sync::Arc,
    time::Duration,
};

mod session;

#[derive(Debug)]
struct ContentModified;
impl std::fmt::Display for ContentModified {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("rust-analyzer: content modified (-32801)")
    }
}
impl std::error::Error for ContentModified {}

// rust-analyzer may invalidate a query while applying a didChange. Restart
// at prepareCallHierarchy, never mix items from two attempts.
fn stable_hierarchy<T>(
    root: &Path,
    files: &Snapshot,
    mut query: impl FnMut() -> Result<T, Failure>,
) -> Result<T, Failure> {
    for delay in [10, 30, 100] {
        match query() {
            Err(error) if error.is::<ContentModified>() => {
                if snapshot(root)? != *files {
                    return Err("Rust project changed during LSP request".into());
                }
                std::thread::sleep(Duration::from_millis(delay));
            }
            other => return other,
        }
    }
    query()
}

static ANALYZERS: session::Pool<Client> = session::Pool::new(Duration::from_secs(60));

pub(crate) fn shutdown() {
    ANALYZERS.shutdown();
}

fn uri(path: &Path) -> String {
    let path = path.to_string_lossy();
    let path = path.trim_start_matches(r"\\?\").replace('\\', "/");
    let mut value = String::from("file://");
    if !path.starts_with('/') {
        value.push('/');
    }
    for b in path.bytes() {
        if b.is_ascii_alphanumeric() || b"/:._-~".contains(&b) {
            value.push(b as char);
        } else {
            value.push_str(&format!("%{b:02X}"));
        }
    }
    value
}

fn local(root: &Path, url: &str) -> Option<String> {
    let mut encoded = url.strip_prefix("file:///")?.as_bytes().iter().copied();
    let mut bytes = Vec::new();
    while let Some(b) = encoded.next() {
        bytes.push(if b == b'%' {
            let digit = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
            digit(encoded.next()?)? * 16 + digit(encoded.next()?)?
        } else {
            b
        });
    }
    let path = String::from_utf8(bytes).ok()?;
    #[cfg(not(windows))]
    let path = format!("/{path}");
    let target = Path::new(&path).canonicalize().ok()?;
    Some(target.strip_prefix(root).ok()?.to_str()?.replace('\\', "/"))
}

fn line(pos: &Value) -> Option<u32> {
    u32::try_from(pos["line"].as_u64()?).ok()?.checked_add(1)
}

fn facts(root: &Path, symbol: &str, definition: u32, calls: &Value, incoming: bool) -> Vec<Fact> {
    let mut facts = Vec::new();
    for call in calls.as_array().into_iter().flatten() {
        let other = &call[if incoming { "from" } else { "to" }];
        let Some(file) = other["uri"].as_str().and_then(|u| local(root, u)) else {
            continue;
        };
        let Some(target) = line(&other["selectionRange"]["start"]) else {
            continue;
        };
        for range in call["fromRanges"].as_array().into_iter().flatten() {
            let Some(site) = line(&range["start"]) else {
                continue;
            };
            facts.push(Fact {
                owner: symbol.into(),
                kind: if incoming { "caller" } else { "call" }.into(),
                name: other["name"].as_str().unwrap_or_default().into(),
                line: if incoming { definition } else { site },
                target_file: file.clone(),
                target_line: if incoming { site } else { target },
                // fromRanges addresses the caller for both directions.
                detail: range["start"]["character"]
                    .as_u64()
                    .map(|n| n.to_string())
                    .unwrap_or_default(),
                ..Fact::default()
            });
        }
    }
    facts
}

fn send(out: &mut impl Write, message: Value) -> Result<(), Failure> {
    let data = serde_json::to_vec(&message)?;
    write!(out, "Content-Length: {}\r\n\r\n", data.len())?;
    out.write_all(&data)?;
    Ok(out.flush()?)
}

fn receive(input: &mut impl BufRead) -> Result<Value, Failure> {
    let mut size = None;
    loop {
        let mut header = String::new();
        if input.read_line(&mut header)? == 0 {
            return Err("rust-analyzer closed stdout".into());
        }
        if header.trim().is_empty() {
            break;
        }
        if let Some(n) = header.strip_prefix("Content-Length:") {
            size = Some(n.trim().parse::<usize>()?)
        }
    }
    let size = size.ok_or("missing LSP Content-Length")?;
    if size > 16 * 1024 * 1024 {
        return Err("LSP response too large".into());
    }
    let mut data = vec![0; size];
    input.read_exact(&mut data)?;
    Ok(serde_json::from_slice(&data)?)
}

fn position(source: &str, symbol: &str, definition: u32) -> Result<(u32, usize), Failure> {
    let mut names = Vec::new();
    crate::syntax::inspect("rust", source, |def, node| {
        if def.line == definition
            && def.name == symbol
            && node.kind() == "identifier"
            && let Some(parent) = node.parent()
            && matches!(parent.kind(), "function_item" | "function_signature_item")
            && parent.child_by_field_name("name") == Some(node)
        {
            names.push(node.start_position());
        }
    });
    let [name] = names.as_slice() else {
        return Err("expected one Rust function on the definition line".into());
    };
    let text = source.lines().nth(name.row).ok_or("line outside source")?;
    Ok((name.row as u32, text[..name.column].encode_utf16().count()))
}

fn selected<'a>(
    items: &'a Value,
    root: &Path,
    file: &Path,
    symbol: &str,
    row: u32,
    column: usize,
) -> Option<&'a Value> {
    let mut matching = items.as_array()?.iter().filter(|item| {
        let start = &item["selectionRange"]["start"];
        item["name"] == symbol
            && start["line"] == row
            && start["character"] == column
            && item["uri"]
                .as_str()
                .and_then(|u| local(root, u))
                .is_some_and(|path| root.join(path) == file)
    });
    let item = matching.next()?;
    matching.next().is_none().then_some(item)
}

const MAX_TEXT: u64 = 2 * 1024 * 1024;
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Stamp {
    size: u64,
    modified: Option<std::time::SystemTime>,
    created: Option<std::time::SystemTime>,
    #[cfg(unix)]
    change: (i64, i64, u64),
}

type Inventory = BTreeMap<PathBuf, Stamp>;
type Snapshot = Arc<BTreeMap<PathBuf, (Stamp, [u8; 32])>>;

#[cfg(test)]
thread_local! { static HASH_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }

// Include unopened modules too. An edit there can move a call site or change resolution.
fn inventory(root: &Path) -> Result<Inventory, Failure> {
    let mut files = BTreeMap::new();
    let project = root.to_path_buf();
    let walk = ignore::WalkBuilder::new(root)
        .standard_filters(false)
        .filter_entry(move |e| {
            e.depth() == 0
                || (!e.path_is_symlink()
                    && !matches!(
                        e.file_name().to_str(),
                        Some(
                            ".git"
                                | ".codewaymark"
                                | ".graphwatch"
                                | ".codegraph"
                                | "target"
                                | "node_modules"
                        )
                    )
                    && (!e.file_type().is_some_and(|t| t.is_dir())
                        || crate::flows::plain(&project, e.path())))
        })
        .build();
    for entry in walk {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type().is_some_and(|t| t.is_file())
            && (path.extension().is_some_and(|ext| ext == "rs")
                || matches!(
                    entry.file_name().to_str(),
                    Some(
                        "Cargo.toml"
                            | "Cargo.lock"
                            | "rust-toolchain.toml"
                            | "rust-toolchain"
                            | "rust-project.json"
                            | "rust-analyzer.toml"
                    )
                )
                || path.ends_with(".cargo/config.toml")
                || path.ends_with(".cargo/config"))
        {
            let meta = entry.metadata()?;
            files.insert(
                path.to_owned(),
                Stamp {
                    size: meta.len(),
                    modified: meta.modified().ok(),
                    created: meta.created().ok(),
                    #[cfg(unix)]
                    change: {
                        use std::os::unix::fs::MetadataExt;
                        (meta.ctime(), meta.ctime_nsec(), meta.ino())
                    },
                },
            );
        }
    }
    Ok(files)
}

// Only preflight may reuse the checked-out client's digests. The postflight and
// retry paths read all bytes even on filesystems with coarse or restored mtimes.
fn snapshot(root: &Path) -> Result<Snapshot, Failure> {
    fingerprint(&inventory(root)?, &Snapshot::default())
}

fn fingerprint(inputs: &Inventory, previous: &Snapshot) -> Result<Snapshot, Failure> {
    let mut files = BTreeMap::new();
    let mut buffer = [0; 32 * 1024];
    for (path, stamp) in inputs {
        let hash = if stamp.modified.is_some()
            && let Some((old, hash)) = previous.get(path)
            && old == stamp
        {
            *hash
        } else {
            #[cfg(test)]
            HASH_READS.set(HASH_READS.get() + 1);
            let mut source = fs::File::open(path)?;
            let mut hash = Sha256::new();
            let mut size = 0;
            loop {
                let count = source.read(&mut buffer)?;
                if count == 0 {
                    break;
                }
                hash.update(&buffer[..count]);
                size += count as u64;
            }
            if size != stamp.size {
                return Err("Rust project changed during LSP request".into());
            }
            hash.finalize().into()
        };
        files.insert(path.clone(), (*stamp, hash));
    }
    Ok(Arc::new(files))
}

fn checked_text(path: &Path, files: &Snapshot) -> Result<String, Failure> {
    let (stamp, hash) = files
        .get(path)
        .ok_or("Rust source unavailable in this project snapshot")?;
    if stamp.size > MAX_TEXT {
        return Err("LSP source exceeds 2 MiB".into());
    }
    let mut text = String::new();
    fs::File::open(path)?
        .take(MAX_TEXT + 1)
        .read_to_string(&mut text)?;
    if Sha256::digest(text.as_bytes()).as_slice() != hash {
        return Err("Rust source changed before LSP synchronization".into());
    }
    Ok(text)
}

struct Client {
    capabilities: Value,
    out: ChildStdin,
    input: BufReader<ChildStdout>,
    request_id: u32,
    version: u32,
    open: BTreeSet<PathBuf>,
    files: Snapshot,
}

impl Client {
    // Let the server reload large changed modules from disk instead of sending their full text.
    fn reusable(&self, files: &Inventory) -> bool {
        self.files.keys().eq(files.keys())
            && files.iter().all(|(path, stamp)| {
                (stamp.size <= MAX_TEXT && path.extension().is_some_and(|ext| ext == "rs"))
                    || (stamp.modified.is_some()
                        && self.files.get(path).is_some_and(|(old, _)| old == stamp))
            })
    }

    fn request(&mut self, method: &str, params: Value) -> Result<Value, Failure> {
        self.request_id += 1;
        let id = self.request_id;
        send(
            &mut self.out,
            json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}),
        )?;
        self.wait(Some(id))
    }

    fn wait(&mut self, id: Option<u32>) -> Result<Value, Failure> {
        loop {
            let msg = receive(&mut self.input)?;
            if let Some(method) = msg["method"].as_str() {
                if method == "experimental/serverStatus"
                    && id.is_none()
                    && msg["params"]["quiescent"] == true
                {
                    return Ok(Value::Null);
                }
                if !msg["id"].is_null() {
                    send(
                        &mut self.out,
                        json!({"jsonrpc":"2.0","id":msg["id"],"result":null}),
                    )?;
                }
            } else if id.is_some_and(|id| msg["id"] == id) {
                if let Some(error) = msg.get("error") {
                    if error["code"] == -32801 {
                        return Err(ContentModified.into());
                    }
                    return Err(format!("rust-analyzer: {error}").into());
                }
                return Ok(msg["result"].clone());
            }
        }
    }

    fn initialize(&mut self, root: &Path) -> Result<(), Failure> {
        let info = self.request(
            "initialize",
            json!({
                "processId": std::process::id(),
                "rootUri": uri(root),
                "capabilities": {
                    "experimental": {"serverStatusNotification": true},
                    "general": {"positionEncodings":["utf-16"]},
                    "textDocument": {"callHierarchy": {"dynamicRegistration":false}}
                },
                "initializationOptions": {
                    "cargo": {"buildScripts": {"enable": false}, "metadataExtraArgs": ["--locked"]},
                    "files": {"watcher": "client"},
                    "lru": {"capacity": 128},
                    "checkOnSave": false,
                    "procMacro": {"enable": false},
                    "cachePriming": {"enable": false},
                    "diagnostics": {"enable": false}
                }
            }),
        )?;
        self.capabilities = info["capabilities"].clone();
        if info["capabilities"]["positionEncoding"]
            .as_str()
            .is_some_and(|e| e != "utf-16")
        {
            return Err("rust-analyzer requires UTF-16 positions".into());
        }
        send(
            &mut self.out,
            json!({"jsonrpc":"2.0","method":"initialized","params":{}}),
        )
    }

    fn synchronize(&mut self, root: &Path, file: &Path, files: Snapshot) -> Result<(), Failure> {
        if self.version == 0 {
            self.initialize(root)?;
        }
        self.version += 1;
        for (path, version) in files.iter() {
            let changed = self.files.get(path).is_some_and(|old| old != version);
            if !changed && (path != file || self.open.contains(path)) {
                continue;
            }
            let text = checked_text(path, &files)?;
            let mut document = json!({"uri":uri(path),"version":self.version});
            let (method, params) = if self.open.insert(path.clone()) {
                document["languageId"] = json!("rust");
                document["text"] = Value::String(text);
                ("textDocument/didOpen", json!({"textDocument":document}))
            } else {
                (
                    "textDocument/didChange",
                    json!({"textDocument":document,"contentChanges":[{"text":text}]}),
                )
            };
            send(
                &mut self.out,
                json!({"jsonrpc":"2.0","method":method,"params":params}),
            )?;
        }
        if self.version == 1 {
            self.wait(None)?;
        }
        self.files = files;
        Ok(())
    }

    fn hierarchy(
        &mut self,
        root: &Path,
        file: &Path,
        symbol: &str,
        definition: u32,
        (row, column): (u32, usize),
    ) -> Result<Vec<Fact>, Failure> {
        if !self.supports("callHierarchyProvider") {
            return Err("rust-analyzer: callHierarchyProvider unsupported".into());
        }
        let url = uri(file);
        let items = self.request(
            "textDocument/prepareCallHierarchy",
            json!({
                "textDocument":{"uri":url},"position":{"line":row,"character":column}
            }),
        )?;
        let item = selected(&items, root, file, symbol, row, column)
            .ok_or("rust-analyzer could not resolve the method")?;
        let outgoing = self.request("callHierarchy/outgoingCalls", json!({"item":item}))?;
        let incoming = self.request("callHierarchy/incomingCalls", json!({"item":item}))?;
        if snapshot(root)? != self.files {
            return Err("Rust project changed during LSP request".into());
        }
        let mut calls = facts(root, symbol, definition, &outgoing, false);
        calls.extend(facts(root, symbol, definition, &incoming, true));
        Ok(calls)
    }
}

fn start() -> Result<(Child, Client), Failure> {
    let binary = env::var_os("CODEWAYMARK_RUST_ANALYZER")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let name = if cfg!(windows) {
                "rust-analyzer.exe"
            } else {
                "rust-analyzer"
            };
            let bundled = Path::new(env!("CARGO_MANIFEST_DIR")).join("bin").join(name);
            if bundled.is_file() {
                bundled
            } else {
                PathBuf::from(name)
            }
        });
    let mut cmd = Command::new(binary);
    if let Some(bin) = option_env!("CODEWAYMARK_TOOLCHAIN") {
        let path = env::var_os("PATH").unwrap_or_default();
        cmd.env(
            "PATH",
            env::join_paths(std::iter::once(PathBuf::from(bin)).chain(env::split_paths(&path)))?,
        );
    }
    let mut child = cmd
        .env("CARGO_NET_OFFLINE", "true")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let client = Client {
        capabilities: Value::Null,
        out: child.stdin.take().unwrap(),
        input: BufReader::new(child.stdout.take().unwrap()),
        request_id: 0,
        version: 0,
        open: BTreeSet::new(),
        files: Snapshot::default(),
    };
    Ok((child, client))
}

fn synchronized<T: Send + 'static>(
    root: &Path,
    file: &str,
    mut query: impl FnMut(&mut Client, &Path, &Path, &str) -> Result<T, Failure> + Send + 'static,
) -> Result<T, Failure> {
    let root = root.canonicalize()?;
    let path = root.join(file).canonicalize()?;
    path.strip_prefix(&root)?;
    let files = Arc::new(inventory(&root)?);
    let project = root.clone();
    let inputs = files.clone();
    ANALYZERS.run(
        &root,
        |client| client.reusable(&files),
        start,
        Duration::from_secs(30),
        move |client| {
            let revision = fingerprint(&inputs, &client.files)?;
            let source = checked_text(&path, &revision)?;
            client.synchronize(&project, &path, revision.clone())?;
            stable_hierarchy(&project, &revision, || {
                query(client, &project, &path, &source)
            })
        },
    )
}

pub(crate) fn analyze(
    root: &Path,
    file: &str,
    symbol: &str,
    line: u32,
) -> Result<Vec<Fact>, Failure> {
    let name = symbol.to_owned();
    synchronized(root, file, move |client, project, path, source| {
        let location = position(source, &name, line)?;
        client.hierarchy(project, path, &name, line, location)
    })
}

impl Client {
    fn supports(&self, capability: &str) -> bool {
        let value = &self.capabilities[capability];
        value == true || value.is_object()
    }
}

pub(crate) enum Navigation {
    Unsupported,
    Stale,
    // Keep an omitted location distinct from a genuinely empty LSP response.
    Results(Vec<Option<(String, Value)>>),
}

fn navigation_location(project: &Path, item: &Value) -> Option<(String, Value)> {
    let (url, range) = if let Some(url) = item["targetUri"].as_str() {
        (
            url,
            item.get("targetSelectionRange")
                .unwrap_or(&item["targetRange"]),
        )
    } else {
        (item["uri"].as_str()?, &item["range"])
    };
    line(&range["start"])?;
    Some((local(project, url)?, json!({"range":range})))
}

/// Reuse the hierarchy session, including its workspace synchronization and timeout.
pub(crate) fn navigate(
    root: &Path,
    file: &str,
    sha: String,
    method: &'static str,
    line: u32,
    column: u32,
) -> Result<Navigation, Failure> {
    synchronized(root, file, move |client, project, path, source| {
        if !client.supports(&format!("{method}Provider")) {
            return Ok(Navigation::Unsupported);
        }
        if crate::flows::digest(source.as_bytes()) != sha {
            return Ok(Navigation::Stale);
        }
        let mut params = json!({"textDocument":{"uri":uri(path)},
            "position":{"line":line - 1,"character":column - 1}});
        if method == "references" {
            params["context"] = json!({"includeDeclaration":false});
        }
        let result = client.request(&format!("textDocument/{method}"), params)?;
        if snapshot(project)? != client.files {
            return Ok(Navigation::Stale);
        }
        let mut rows = Vec::new();
        let items = result
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_else(|| std::slice::from_ref(&result));
        for item in items.iter().filter(|v| !v.is_null()) {
            if method == "hover" {
                rows.push(Some((
                    local(project, &uri(path)).ok_or("lost source")?,
                    item.clone(),
                )));
            } else {
                rows.push(navigation_location(project, item));
            }
        }
        Ok(Navigation::Results(rows))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    static SHARED_POOL: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn navigation30_location_link_prefers_selection() -> Result<(), Failure> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let file = root.join("a.rs");
        fs::write(&file, "fn a() {}")?;
        let range = json!({"start":{"line":0,"character":3},"end":{"line":0,"character":4}});
        let link = json!({"targetUri":uri(&file),"targetRange":{"start":{"line":0,"character":0}},"targetSelectionRange":range});
        assert_eq!(
            navigation_location(&root, &link),
            Some(("a.rs".into(), json!({"range":range})))
        );
        Ok(())
    }

    #[test]
    fn warm_preflight_hashes_only_changed_sources_and_rediscovers_modules() -> Result<(), Failure> {
        let d = tempfile::tempdir()?;
        let root = d.path();
        let module = root.join("costs.rs");
        fs::write(root.join("lib.rs"), "mod costs;")?;
        fs::write(&module, "fn a() {}")?;
        let before = snapshot(root)?;
        HASH_READS.set(0);
        assert_eq!(fingerprint(&inventory(root)?, &before)?, before);
        assert_eq!(HASH_READS.get(), 0);
        fs::write(&module, "fn b() {}")?;
        let older = std::time::SystemTime::now() - Duration::from_secs(60);
        fs::File::options()
            .write(true)
            .open(&module)?
            .set_modified(older)?;
        let next = fingerprint(&inventory(root)?, &before)?;
        assert_eq!(HASH_READS.get(), 1);
        assert_eq!(checked_text(&module, &next)?, "fn b() {}");
        fs::rename(&module, root.join("other.rs"))?;
        let after = fingerprint(&inventory(root)?, &next)?;
        assert!(!after.contains_key(&module));
        assert!(after.contains_key(&root.join("other.rs")));
        Ok(())
    }

    #[test]
    fn postflight_detects_overwritten_dependency_with_restored_mtime() -> Result<(), Failure> {
        let d = tempfile::tempdir()?;
        let file = d.path().join("unopened.rs");
        fs::write(&file, "fn a() {}")?;
        let time = fs::metadata(&file)?.modified()?;
        let before = snapshot(d.path())?;
        fs::write(&file, "fn b() {}")?;
        fs::File::options()
            .write(true)
            .open(&file)?
            .set_modified(time)?;
        assert!(checked_text(&file, &before).is_err());
        assert_ne!(before, snapshot(d.path())?);
        Ok(())
    }

    #[test]
    fn oversized_lsp_frame_is_rejected_before_reading_the_body() {
        let error = receive(&mut &b"Content-Length: 16777217\r\n\r\n"[..]).unwrap_err();
        assert!(error.to_string().contains("too large"));
    }

    #[test]
    #[ignore = "requires installed rust-analyzer"]
    fn real_rust_analyzer_drops_stalled_and_idle_sessions() -> Result<(), Failure> {
        static POOL: session::Pool<Client> = session::Pool::new(Duration::from_millis(300));
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        // A live server has no reply for an unsent request.
        let result = POOL.run(
            &root,
            |_| true,
            start,
            Duration::from_millis(120),
            |client| client.wait(Some(99)),
        );
        assert!(result.unwrap_err().to_string().contains("timeout"));
        assert!(POOL.child_id(&root).is_none());
        let project = root.clone();
        POOL.run(
            &root,
            |_| true,
            start,
            Duration::from_secs(10),
            move |client| client.initialize(&project),
        )?;
        assert!(POOL.child_id(&root).is_some());
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while POOL.child_id(&root).is_some() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(POOL.child_id(&root).is_none());
        Ok(())
    }

    #[test]
    #[ignore = "requires installed rust-analyzer and cargo"]
    fn real_rust_analyzer_reuses_each_root_and_updates_both_files() -> Result<(), Failure> {
        let _guard = SHARED_POOL.lock().unwrap();
        let project = |price: &str| -> Result<tempfile::TempDir, Failure> {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            fs::create_dir(root.join("src"))?;
            fs::write(
                root.join("Cargo.toml"),
                "[package]\nname=\"probe\"\nversion=\"0.1.0\"\nedition=\"2021\"\n",
            )?;
            fs::write(
                root.join("src/lib.rs"),
                format!("mod costs;\npub fn f() {{ costs::{price}() }}\n"),
            )?;
            fs::write(
                root.join("src/costs.rs"),
                "pub fn price() {}\npub fn total() {}\n",
            )?;
            Ok(dir)
        };
        let check = |root: &Path, name: &str, target: u32| -> Result<u32, Failure> {
            let calls = analyze(root, "src/lib.rs", "f", 2)?;
            assert_eq!(calls.len(), 1, "{calls:?}");
            assert_eq!(calls[0].name, name);
            assert_eq!(calls[0].target_file, "src/costs.rs");
            assert_eq!(calls[0].target_line, target);
            Ok(ANALYZERS.child_id(root).unwrap())
        };
        let a = project("price")?;
        let b = project("total")?;
        let pid = check(a.path(), "price", 1)?;
        assert_ne!(check(b.path(), "total", 2)?, pid);
        fs::write(
            a.path().join("src/lib.rs"),
            "mod costs;\npub fn f() { costs::total() }\n",
        )?;
        assert_eq!(check(&a.path().join("."), "total", 2)?, pid);
        fs::write(
            a.path().join("src/costs.rs"),
            "pub fn total() {}\npub fn price() {}\n",
        )?;
        assert_eq!(check(a.path(), "total", 1)?, pid);
        // Change an unopened dependency between synchronization and the response.
        let root = b.path().canonicalize()?;
        let project = root.clone();
        let error = ANALYZERS
            .run(
                &root,
                |_| true,
                start,
                Duration::from_secs(10),
                move |client| {
                    fs::write(project.join("src/costs.rs"), "pub fn total() {}\n")?;
                    client.hierarchy(&project, &project.join("src/lib.rs"), "f", 2, (1, 7))
                },
            )
            .unwrap_err();
        assert!(error.to_string().contains("changed during LSP"), "{error}");
        assert!(ANALYZERS.child_id(b.path()).is_none());
        assert_eq!(check(a.path(), "total", 1)?, pid);
        fs::write(
            a.path().join("Cargo.toml"),
            "[package]\nname=\"renamed\"\nversion=\"0.2.0\"\nedition=\"2021\"\n",
        )?;
        assert_ne!(check(a.path(), "total", 1)?, pid);
        shutdown();
        assert!(ANALYZERS.child_id(a.path()).is_none());
        assert!(ANALYZERS.child_id(b.path()).is_none());
        Ok(())
    }

    #[test]
    fn definition_position_rejects_two_impl_methods_on_the_same_line() {
        let code = "impl A { fn f(){foo()} } impl B { fn f(){bar()} }";
        assert!(position(code, "f", 1).is_err());
    }

    #[test]
    fn definition_position_uses_the_identifier_in_utf16() -> Result<(), Failure> {
        let code = "/* fn f */ fn g(){ f() } fn f() {}";
        assert_eq!(position(code, "f", 1)?, (0, 28));
        assert!(position("fn g(){ f() }", "f", 1).is_err());
        assert_eq!(position("pub fn\n/*😀*/ f() {}", "f", 1)?, (1, 7));
        Ok(())
    }

    #[test]
    fn prepared_item_keeps_server_data_only_for_one_exact_declaration() -> Result<(), Failure> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let file = root.join("модуль #1.rs");
        let other = root.join("other.rs");
        fs::write(&file, "\n/*😀*/ fn cost() {}")?;
        fs::write(&other, "\n/*😀*/ fn cost() {}")?;
        let item = |path: &Path, name: &str, row: u32, column: u32| {
            json!({
                "uri":uri(path).replace(".rs", "%2Ers"), "name":name,
                "selectionRange":{"start":{"line":row,"character":column}}
            })
        };
        let mut wanted = item(&file, "cost", 1, 10);
        wanted["data"] = json!({"token":[123,"opaque"]});
        let mut candidates = json!([
            item(&other, "cost", 1, 10),
            item(&file, "cost", 0, 10),
            item(&file, "cost", 1, 9),
            item(&file, "other", 1, 10)
        ]);
        assert!(selected(&candidates, &root, &file, "cost", 1, 10).is_none());
        candidates.as_array_mut().unwrap().push(wanted.clone());
        assert_eq!(
            selected(&candidates, &root, &file, "cost", 1, 10),
            Some(&wanted)
        );
        candidates.as_array_mut().unwrap().push(wanted);
        assert!(selected(&candidates, &root, &file, "cost", 1, 10).is_none());
        Ok(())
    }

    #[test]
    fn hierarchy_uses_local_lines_and_filters_external_files() -> Result<(), Failure> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("граф #1");
        std::fs::create_dir(&root)?;
        let root = root.canonicalize()?;
        let file = root.join("lib.rs");
        let external = temp.path().join("outside.rs");
        std::fs::write(&file, "")?;
        std::fs::write(&external, "")?;
        let item = |path: &Path| json!({"uri":uri(path), "name":"cost", "selectionRange":{"start":{"line":6}}});
        let ranges =
            json!([{"start":{"line":13,"character":12}},{"start":{"line":19,"character":7}}]);
        let calls = json!([{"to":item(&file),"fromRanges":ranges},{"to":item(&external),"fromRanges":ranges}]);
        let result = facts(&root, "order", 10, &calls, false);
        assert_eq!(result.len(), 2);
        assert_eq!(result[0].target_file, "lib.rs");
        assert_eq!(result[0].name, "cost");
        assert_eq!(result[0].kind, "call");
        assert_eq!(result[0].detail, "12");
        assert_eq!(
            (result[0].line, result[0].target_line, result[1].line),
            (14, 7, 20)
        );
        let incoming = json!([{"from":item(&file),"fromRanges":ranges}]);
        let caller = facts(&root, "order", 10, &incoming, true);
        assert_eq!(caller[0].kind, "caller");
        assert_eq!(caller[1].detail, "7");
        assert_eq!((caller[0].line, caller[0].target_line), (10, 14));
        Ok(())
    }

    #[test]
    fn content_modified_restarts_the_hierarchy_only_for_the_same_snapshot() -> Result<(), Failure> {
        let d = tempfile::tempdir()?;
        let path = d.path().join("lib.rs");
        fs::write(&path, "fn f() {}")?;
        let files = snapshot(d.path())?;
        let mut calls = 0;
        let value = stable_hierarchy(d.path(), &files, || {
            calls += 1;
            if calls < 3 {
                Err(ContentModified.into())
            } else {
                Ok(calls)
            }
        })?;
        assert_eq!(value, 3);
        calls = 0;
        let error = stable_hierarchy(d.path(), &files, || -> Result<(), Failure> {
            calls += 1;
            fs::write(&path, "fn g() {}")?;
            Err(ContentModified.into())
        })
        .unwrap_err();
        assert_eq!(calls, 1);
        assert!(error.to_string().contains("changed during LSP"));
        let mut retries = 0;
        assert!(
            stable_hierarchy(d.path(), &snapshot(d.path())?, || -> Result<(), Failure> {
                retries += 1;
                Err(ContentModified.into())
            })
            .is_err()
        );
        assert_eq!(retries, 4);
        Ok(())
    }

    #[test]
    fn stdio_handles_notifications_and_unicode_lengths() -> Result<(), Failure> {
        let mut bytes = Vec::new();
        send(
            &mut bytes,
            json!({"method":"window/logMessage","params":{"message":"Привет"}}),
        )?;
        send(&mut bytes, json!({"id":4,"result":"готово"}))?;
        let mut stream = &bytes[..];
        assert_eq!(receive(&mut stream)?["method"], "window/logMessage");
        assert_eq!(receive(&mut stream)?["result"], "готово");
        assert!(receive(&mut stream).is_err());
        Ok(())
    }

    #[test]
    #[ignore = "requires installed rust-analyzer and cargo"]
    fn real_rust_analyzer_resolves_both_directions() -> Result<(), Failure> {
        let _guard = SHARED_POOL.lock().unwrap();
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        std::fs::create_dir(root.join("src"))?;
        std::fs::write(
            root.join("Cargo.toml"),
            "[package]\nname=\"probe\"\nversion=\"0.1.0\"\nedition=\"2021\"\n",
        )?;
        std::fs::write(
            root.join("src/lib.rs"),
            "mod costs;\n/*😀 fn f */ pub fn f() -> u8 { costs::price() }\npub fn checkout() -> u8 { f() }\n",
        )?;
        std::fs::write(root.join("src/costs.rs"), "pub fn price() -> u8 { 9 }\n")?;
        std::fs::write(
            root.join("build.rs"),
            r#"fn main() { std::fs::write("unexpected", "").unwrap() }"#,
        )?;
        fs::create_dir(root.join(".cache"))?;
        fs::write(root.join(".gitignore"), "/.cache/\n")?;
        fs::write(
            root.join(".cache/unused.rs"),
            vec![b' '; 2 * 1024 * 1024 + 1],
        )?;
        let result = analyze(root, "src/lib.rs", "f", 2)?;
        assert!(!root.join("unexpected").exists());
        assert!(!root.join("Cargo.lock").exists());
        assert!(result.iter().any(|f| f.kind == "call"
            && f.name == "price"
            && f.target_file == "src/costs.rs"
            && f.target_line == 1));
        assert!(
            result
                .iter()
                .any(|f| f.kind == "caller" && f.name == "checkout" && f.target_line == 3)
        );
        let padding = " ".repeat(2 * 1024 * 1024);
        for (prefix, target) in [("\n ", 2), ("\n\n", 3)] {
            fs::write(
                root.join("src/costs.rs"),
                format!("{prefix}pub fn price() -> u8 {{ 9 }}\n{padding}"),
            )?;
            let calls = analyze(root, "src/lib.rs", "f", 2)?;
            assert!(
                calls
                    .iter()
                    .any(|f| f.name == "price" && f.target_line == target),
                "{calls:?}"
            );
        }
        shutdown();
        Ok(())
    }
}
