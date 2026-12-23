use crate::Failure;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

pub(crate) const ADAPTER_VERSION: u8 = 6;
pub(crate) const CALLBACK_VERSION: u8 = 1;
mod cfg;
pub(crate) use cfg::Method;

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
pub(crate) struct Derivation {
    pub input: String,
    pub output: String,
    pub operation: String,
    pub line: u32,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub forwarded: bool,
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
pub(crate) struct Binding {
    pub input: String,
    pub parameter: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub forwarded: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_line: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub derivations: Vec<Derivation>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AsyncKind {
    Task,
    ValueTask,
    Promise,
    BlockingWait,
    BlockingResult,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct AsyncType {
    /// End of the original expression in UTF-16 code units, exclusive.
    pub end: usize,
    pub kind: AsyncKind,
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
pub(crate) struct FileReplacement {
    pub temporary: String,
    pub destination: String,
    pub input: String,
    pub move_delta: u32,
}
impl FileReplacement {
    pub(crate) fn evidence(&self, line: u32) -> serde_json::Value {
        serde_json::json!({"temporary":self.temporary,"input":self.input,
            "destination":self.destination,"write_line":line,
            "move_line":line + self.move_delta,"persistence":"unknown"})
    }
}

#[derive(Debug, Default, Serialize, Deserialize, Clone, PartialEq, Eq)]
#[serde(default)]
pub(crate) struct Callback {
    pub owner: String,
    pub declaration: u32,
    pub span: [u32; 2],
    pub line: u32,
    pub column: u32,
    pub site: u32,
    pub kind: String,
    pub executor: String,
    pub invoke_file: String,
    pub invoke_line: u32,
    pub task_awaited: bool,
    pub awaited: bool,
    // Bound by the index, never asserted by a language adapter.
    pub id: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub invoke_sha256: String,
}

#[derive(Debug, Default, Serialize, Deserialize, Clone, PartialEq, Eq)]
#[serde(default)]
pub(crate) struct Fact {
    pub owner: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub closure: Option<[u32; 2]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub callback: Option<Box<Callback>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replacement: Option<FileReplacement>,
    pub kind: String,
    pub name: String,
    pub line: u32,
    /// Half-open UTF-16 offsets of a complete invocation or a read identifier.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub span: Option<[u32; 2]>,
    /// Only the invoked identifier. An argument never selects its enclosing call.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name_span: Option<[u32; 2]>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub value_type: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub constant: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub consumer_line: Option<u32>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub consumer_kind: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub symbol_id: String,
    /// Unique TypeScript overload implementation in the selected declaration's file.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub implementation_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub typed: Option<AsyncType>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub target_file: String,
    pub target_line: u32,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub arguments: String,
    /// Parameter names in source argument order, with unknown slots left empty.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub argument_parameters: Vec<String>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub result: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub detail: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub bindings: Vec<Binding>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub sinks: Vec<Binding>,
}

impl Fact {
    pub(crate) fn calls(&self, file: &str, id: &str) -> bool {
        self.kind == "call"
            && self.target_file == file
            && !id.is_empty()
            && (self.symbol_id == id || self.implementation_id == id)
    }

    pub(crate) fn site_data(&self) -> serde_json::Value {
        serde_json::json!({"name":self.name, "span":self.span, "name_span":self.name_span,
            "symbol_id":self.symbol_id, "implementation_id":self.implementation_id,
            "bindings":self.bindings, "value_type":self.value_type, "result":self.result,
            "consumer_kind":self.consumer_kind, "consumer_line":self.consumer_line})
    }
}

#[derive(Deserialize)]
pub(crate) struct Symbol {
    pub name: String,
    #[serde(default)]
    pub symbol_id: String,
    pub kind: String,
    pub line: u32,
    pub end: u32,
    pub signature: Option<String>,
}

#[derive(Deserialize, Serialize, Clone, PartialEq, Eq)]
pub(crate) struct Link {
    pub owner: String,
    pub name: String,
    pub kind: String,
    pub line: u32,
    pub target_file: String,
    pub target_line: u32,
}

#[derive(Deserialize)]
struct Batch {
    // Only the original untagged batch is valid on the indexing path.
    op: Option<String>,
    #[serde(default)]
    capabilities: cfg::Capabilities,
    #[serde(default)]
    typed_version: u8,
    #[serde(default)]
    callback_version: u8,
    #[serde(default)]
    imports: BTreeMap<String, BTreeSet<String>>,
    #[serde(default)]
    shapes: BTreeMap<String, String>,
    #[serde(default)]
    layouts: BTreeMap<String, String>,
    facts: BTreeMap<String, Vec<Fact>>,
    symbols: BTreeMap<String, Vec<Symbol>>,
    links: BTreeMap<String, Vec<Link>>,
}

impl Batch {
    fn decode(bytes: &[u8]) -> Result<Self, Failure> {
        let batch: Self = serde_json::from_slice(bytes)?;
        if batch.op.is_some() {
            return Err("unexpected semantic operation while indexing".into());
        }
        let version = batch.typed_version;
        if version != ADAPTER_VERSION {
            return Err(format!("incompatible semantic adapter version {version}").into());
        }
        Ok(batch)
    }
}

pub(crate) struct Analysis {
    pub typed_version: u8,
    pub callback_version: u8,
    pub imports: BTreeSet<String>,
    pub shape: Option<String>,
    pub layout: Option<String>,
    pub engine: &'static str,
    pub facts: Vec<Fact>,
    pub symbols: Vec<Symbol>,
    pub links: Vec<Link>,
}

pub(crate) struct Worker {
    child: Child,
    replies: mpsc::Receiver<Vec<u8>>,
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn semantic26_preserves_identity_and_leaves_legacy_sites_unknown() -> Result<(), Failure> {
    let site = serde_json::json!({"kind":"call","name":"C.Id","span":[19,24],
        "symbol_id":"M:A.C.Id(System.Int32)", "argument_parameters":["n"]});
    let fact: Fact = serde_json::from_value(site.clone())?;
    let saved = serde_json::to_value(fact)?;
    assert_eq!(saved["span"], site["span"]);
    assert_eq!(saved["symbol_id"], site["symbol_id"]);
    assert_eq!(saved["argument_parameters"], site["argument_parameters"]);
    let legacy: Fact = serde_json::from_str(r#"{"kind":"call","name":"C.Id","line":2}"#)?;
    let saved = serde_json::to_value(legacy)?;
    assert!(saved.get("span").is_none() && saved.get("symbol_id").is_none());
    Ok(())
}

#[test]
fn semantic32_cfg_cannot_be_decoded_as_a_batch() {
    let response = serde_json::json!({"op":"method_cfg","version":1,"id":2,
        "typed_version":6,"facts":{},"symbols":{},"links":{}});
    assert!(Batch::decode(&serde_json::to_vec(&response).unwrap()).is_err());
}

#[test]
fn semantic26_rejects_mixed_adapter_versions() -> Result<(), Failure> {
    for version in [0, 2, 3, 4, 5, 6] {
        let batch = serde_json::json!({"typed_version":version,"facts":{},"symbols":{},"links":{}});
        assert_eq!(
            Batch::decode(&serde_json::to_vec(&batch)?).is_ok(),
            version == 6
        );
    }
    Ok(())
}

#[test]
fn semantic30_site_roundtrip() -> Result<(), Failure> {
    let data = serde_json::json!({"value_type":"int","constant":"42",
        "name_span":[18,20], "consumer_line":12,"consumer_kind":"switch"});
    let fact: Fact = serde_json::from_value(data.clone())?;
    let encoded = serde_json::to_value(fact)?;
    for key in data.as_object().unwrap().keys() {
        assert_eq!(encoded[key], data[key]);
    }
    Ok(())
}

#[test]
fn configured_snapshots_never_retain_previous_files() -> Result<(), Failure> {
    let temp = tempfile::tempdir()?;
    let mut worker = Worker::start(temp.path(), "TypeScript")?;
    let mut view = serde_json::json!({"configuration":"tsconfig.json","documents":{
        "tsconfig.json":"{\"include\":[\"*.ts\"]}","old.ts":"export function old(){}","api.ts":"export function api(){}"
    }});
    for keep in [true, false] {
        if !keep {
            view["documents"].as_object_mut().unwrap().remove("old.ts");
        }
        writeln!(worker.child.stdin.as_mut().unwrap(), "{view}")?;
        let output: serde_json::Value =
            serde_json::from_slice(&worker.replies.recv_timeout(Duration::from_secs(10))?)?;
        assert_eq!(output["membership"]["old.ts"].is_string(), keep);
    }
    Ok(())
}

impl Worker {
    pub(crate) fn project(
        root: &Path,
        request: &serde_json::Value,
    ) -> Result<serde_json::Value, Failure> {
        let mut worker = Self::start(root, "TypeScript")?;
        let pipe = worker.child.stdin.as_mut().unwrap();
        let mut bytes = serde_json::to_vec(request)?;
        bytes.push(b'\n');
        pipe.write_all(&bytes)?;
        pipe.flush()?;
        Ok(serde_json::from_slice(
            &worker.replies.recv_timeout(Duration::from_secs(30))?,
        )?)
    }

    fn start(root: &Path, engine: &str) -> Result<Self, Failure> {
        let base = Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut command = if engine == "Roslyn" {
            let dll = std::env::var_os("CODEWAYMARK_ROSLYN")
                .map(PathBuf::from)
                .unwrap_or_else(|| {
                    base.join("target/roslyn/v4/Release/net10.0/CodeWaymark.Roslyn.dll")
                });
            if !dll.is_file() {
                return Err("Build adapters/roslyn in Release to enable Roslyn".into());
            }
            let mut cmd = Command::new("dotnet");
            cmd.arg(dll).env("DOTNET_CLI_TELEMETRY_OPTOUT", "1");
            cmd
        } else {
            let mut cmd = Command::new(crate::node());
            cmd.arg(base.join("adapters/typescript.cjs"));
            cmd
        };
        let mut child = command
            .current_dir(root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let mut reader = BufReader::new(child.stdout.take().unwrap());
        let (sender, replies) = mpsc::sync_channel(1);
        thread::spawn(move || {
            loop {
                let mut data = Vec::new();
                if !matches!(reader.read_until(b'\n',&mut data),Ok(n) if n>0)
                    || sender.send(data).is_err()
                {
                    break;
                }
            }
        });
        Ok(Self { child, replies })
    }

    fn submit(
        &mut self,
        files: &[&String],
        changed: &[&String],
        edited: &[&String],
        sources: &BTreeMap<&String, String>,
    ) -> Result<Instant, Failure> {
        // Borrow the snapshots directly. Building a Value would copy every source.
        #[derive(Serialize)]
        struct Request<'a> {
            changed: &'a [&'a String],
            edited: &'a [&'a String],
            files: &'a [&'a String],
            sources: &'a BTreeMap<&'a String, String>,
        }
        let pipe = self.child.stdin.as_mut().unwrap();
        let mut bytes = serde_json::to_vec(&Request {
            changed,
            edited,
            files,
            sources,
        })?;
        bytes.push(b'\n');
        pipe.write_all(&bytes)?;
        pipe.flush()?;
        Ok(Instant::now())
    }

    fn receive(&self, sent: Instant) -> Result<Batch, Failure> {
        let remaining = Duration::from_secs(90).saturating_sub(sent.elapsed());
        let bytes = self.replies.recv_timeout(remaining)?;
        Batch::decode(&bytes)
    }
}

pub(crate) fn language(file: &str) -> Option<&'static str> {
    match file.rsplit_once('.')?.1.to_ascii_lowercase().as_str() {
        "cs" | "razor" => Some("Roslyn"),
        "js" | "jsx" | "ts" | "tsx" | "mjs" | "cjs" | "mts" | "cts" => Some("TypeScript"),
        _ => None,
    }
}

#[derive(Default)]
pub(crate) struct Analyzers {
    workers: BTreeMap<&'static str, Worker>,
    cfg: cfg::Session,
    pub submitted: usize,
}

impl Analyzers {
    #[cfg(test)]
    pub(crate) fn running(&self, engine: &str) -> bool {
        self.workers.contains_key(engine)
    }

    #[cfg(test)]
    pub fn worker_id(&self, engine: &str) -> u32 {
        self.workers[engine].child.id()
    }

    pub fn analyze(
        &mut self,
        root: &Path,
        indexed: &BTreeMap<String, String>,
        changed: &BTreeSet<String>,
        edited: &BTreeSet<String>,
    ) -> Result<BTreeMap<String, Analysis>, Failure> {
        let mut pending = Vec::new();
        for engine in ["Roslyn", "TypeScript"] {
            let requested: Vec<_> = changed
                .iter()
                .filter(|n| language(n) == Some(engine))
                .collect();
            if requested.is_empty() {
                continue;
            }
            if engine == "Roslyn" {
                self.cfg.invalidate();
            }
            let files: Vec<_> = indexed
                .keys()
                .filter(|n| language(n) == Some(engine) && crate::flows::plain(root, &root.join(n)))
                .collect();
            if files.is_empty() {
                self.workers.remove(engine);
                continue;
            }
            let updates: Vec<_> = requested
                .into_iter()
                .filter(|n| files.binary_search(n).is_ok())
                .collect();
            let reads: Vec<_> = updates
                .iter()
                .copied()
                .filter(|n| edited.contains(*n))
                .collect();
            let sent = (|| {
                // Send the exact bytes matching the pending graph, including on a
                // cold start. A transient save/undo cannot race a second adapter read.
                let inputs = if self.workers.contains_key(engine) {
                    &reads
                } else {
                    &files
                };
                let mut sources = BTreeMap::new();
                for &path in inputs {
                    let source = match std::fs::read_to_string(root.join(path)) {
                        Ok(data) => data,
                        Err(_) if !indexed[path].is_empty() => {
                            return Err(
                                std::io::Error::from(std::io::ErrorKind::Interrupted).into()
                            );
                        }
                        Err(e) => return Err(e.into()),
                    };
                    if !indexed[path].is_empty()
                        && crate::flows::digest(source.as_bytes()) != indexed[path]
                    {
                        return Err(std::io::Error::from(std::io::ErrorKind::Interrupted).into());
                    }
                    sources.insert(path, source);
                }
                let worker = match self.workers.entry(engine) {
                    std::collections::btree_map::Entry::Vacant(slot) => {
                        slot.insert(Worker::start(root, engine)?)
                    }
                    std::collections::btree_map::Entry::Occupied(slot) => slot.into_mut(),
                };
                worker.submit(&files, &updates, &reads, &sources)
            })();
            if sent.is_ok() {
                self.submitted += updates.len();
            }
            pending.push((engine, sent));
        }
        // Each process has its own stdout reader. Submit once per engine before waiting.
        let mut output = BTreeMap::new();
        for (engine, sent) in pending {
            match sent.and_then(|start| self.workers[engine].receive(start)) {
                Ok(mut batch) => {
                    if engine == "Roslyn" {
                        self.cfg.enable(batch.capabilities);
                    }
                    for (path, facts) in batch.facts {
                        if let Some(symbols) = batch.symbols.remove(&path) {
                            let links = batch.links.remove(&path).unwrap_or_default();
                            let imports = batch.imports.remove(&path).unwrap_or_default();
                            let shape = batch.shapes.remove(&path);
                            let layout = batch.layouts.remove(&path);
                            output.insert(
                                path,
                                Analysis {
                                    typed_version: batch.typed_version,
                                    callback_version: batch.callback_version,
                                    imports,
                                    shape,
                                    layout,
                                    engine,
                                    facts,
                                    symbols,
                                    links,
                                },
                            );
                        }
                    }
                }
                Err(e)
                    if e.downcast_ref::<std::io::Error>()
                        .is_some_and(|io| io.kind() == std::io::ErrorKind::Interrupted) =>
                {
                    // Discard the batch including any unread responses from peers.
                    self.workers.clear();
                    return Err(e);
                }
                Err(e) => {
                    eprintln!("CodeWaymark: {engine} unavailable: {e}");
                    self.workers.remove(engine);
                }
            }
        }
        Ok(output)
    }
}

#[test]
fn mixed_requests_dispatch_before_waiting_for_either_reply() -> Result<(), Failure> {
    const SOURCE: &str = "Касса(\"чек\")\r\n// \\ 🦀";
    let temp = tempfile::tempdir()?;
    let mut analyzers = Analyzers::default();
    let (sent, requests) = mpsc::channel();
    for engine in ["Roslyn", "TypeScript"] {
        let mut child = Command::new(crate::node())
            .args(["-e", "process.stdin.pipe(process.stdout)"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let stdout = child.stdout.take().unwrap();
        let (reply, replies) = mpsc::channel();
        let sent = sent.clone();
        thread::spawn(move || {
            if let Some(Ok(line)) = BufReader::new(stdout).lines().next() {
                let _ = sent.send((line, reply));
            }
        });
        analyzers.workers.insert(engine, Worker { child, replies });
    }
    let responder = thread::spawn(move || {
        let next = || {
            requests
                .recv_timeout(Duration::from_secs(5))
                .expect("missing concurrent request")
        };
        // Hold both replies until both processes have received their work.
        for (line, reply) in [next(), next()] {
            let query: serde_json::Value = serde_json::from_str(&line).unwrap();
            let file = query["files"][0].as_str().unwrap();
            assert_eq!(query["changed"], serde_json::json!([file]));
            assert_eq!(query["edited"], serde_json::json!([file]));
            assert_eq!(query["sources"][file], SOURCE);
            let response = serde_json::json!({"typed_version": ADAPTER_VERSION,
                "facts": {file: []}, "symbols": {file: []}, "links": {file: []}});
            reply.send(serde_json::to_vec(&response).unwrap()).unwrap();
        }
    });
    let files = BTreeMap::from([
        ("a.cs".into(), String::new()),
        ("b.ts".into(), String::new()),
    ]);
    let changed = files.keys().cloned().collect();
    std::fs::write(temp.path().join("a.cs"), SOURCE)?;
    std::fs::write(temp.path().join("b.ts"), SOURCE)?;
    let facts = analyzers.analyze(temp.path(), &files, &changed, &changed)?;
    responder.join().unwrap();
    assert_eq!(facts["a.cs"].engine, "Roslyn");
    assert_eq!(facts["b.ts"].engine, "TypeScript");
    assert!(analyzers.running("TypeScript"));
    assert_eq!(analyzers.workers.len(), 2);
    Ok(())
}

#[test]
fn failed_adapter_does_not_discard_peer_or_its_next_update() -> Result<(), Failure> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let mut analyzers = Analyzers::default();
    let child = Command::new(crate::node())
        .args(["-e", "process.stdin.resume()"])
        .stdin(Stdio::piped())
        .spawn()?;
    analyzers.workers.insert(
        "Roslyn",
        Worker {
            child,
            replies: mpsc::channel().1,
        },
    );
    let files = BTreeMap::from([
        ("a.cs".into(), String::new()),
        ("b.ts".into(), String::new()),
    ]);
    let changed = files.keys().cloned().collect();
    let source = root.join("b.ts");
    std::fs::write(&source, "function f(x:number){return x;}")?;
    let first = analyzers.analyze(root, &files, &changed, &changed)?;
    assert!(!first.contains_key("a.cs"));
    assert!(!analyzers.running("Roslyn"));
    assert!(first["b.ts"].facts.iter().any(|f| f.detail == "x"));
    let pid = analyzers.workers["TypeScript"].child.id();
    std::fs::write(&source, "function f(y:number){return y;}")?;
    let edited = BTreeSet::from(["b.ts".into()]);
    let next = analyzers.analyze(root, &files, &edited, &edited)?;
    assert!(next["b.ts"].facts.iter().any(|f| f.detail == "y"));
    assert_eq!(analyzers.workers["TypeScript"].child.id(), pid);
    assert_eq!(analyzers.workers.len(), 1);
    Ok(())
}
