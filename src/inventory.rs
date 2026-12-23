use super::*;
use crate::report::{Page, Report, Row};
use rmcp::schemars;
use serde_json::{Value, json};

#[derive(Deserialize, rmcp::schemars::JsonSchema)]
pub(crate) struct Query {
    pub project_path: PathBuf,
    /// Project-relative tsconfig.json or jsconfig.json. Restricts semantic queries to that program.
    configuration: Option<String>,
    /// Optional project-relative source file.
    file: Option<String>,
    /// Function or method name for a call hierarchy. Requires file.
    symbol: Option<String>,
    /// One-based declaration line to disambiguate overloaded functions.
    line: Option<u32>,
    #[serde(flatten)]
    page: Page,
}

#[derive(Deserialize)]
struct Model {
    engine: String,
    #[serde(default)]
    typed_version: u8,
    facts: Vec<Op>,
}
#[derive(Deserialize)]
struct Op {
    kind: String,
}

fn configuration(file: &str) -> bool {
    let name = file.rsplit('/').next().unwrap();
    matches!(
        name,
        "Cargo.toml"
            | "Cargo.lock"
            | "rust-project.json"
            | "rust-analyzer.toml"
            | "go.mod"
            | "go.work"
            | "compile_commands.json"
            | "pyproject.toml"
            | "package.json"
            | "Directory.Build.props"
            | "Directory.Build.targets"
            | "global.json"
    ) || name.ends_with(".csproj")
        || name.ends_with(".slnx")
        || name.ends_with(".sln")
        || is_tsconfig(name)
}

fn is_tsconfig(file: &str) -> bool {
    let name = file.rsplit('/').next().unwrap();
    (name.starts_with("jsconfig") || name.starts_with("tsconfig")) && name.ends_with(".json")
}

fn compiler_input(file: &str) -> bool {
    is_tsconfig(file)
        || Path::new(file).ends_with("package.json")
        || crate::semantic::language(file) == Some("TypeScript")
}

// The invocation owns its snapshots. Never let a project parser walk the host filesystem.
fn documents(root: &Path, typescript: bool) -> Result<BTreeMap<String, String>> {
    snapshots(root, typescript, 64 * 1024 * 1024)
}

fn snapshots(root: &Path, typescript: bool, mut budget: usize) -> Result<BTreeMap<String, String>> {
    let mut docs = BTreeMap::new();
    let walker = ignore::WalkBuilder::new(root)
        .require_git(false)
        .filter_entry(|e| e.depth() == 0 || evidence::visible(e))
        .build();
    for entry in walker {
        let entry = entry?;
        let path = entry.path();
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        let file = path
            .strip_prefix(root)?
            .to_string_lossy()
            .replace('\\', "/");
        if !(configuration(&file)
            || typescript && crate::semantic::language(&file) == Some("TypeScript"))
        {
            continue;
        }
        if plain(root, path) && entry.metadata()?.len() <= crate::report::MAX_HASH_BYTES {
            let bytes = fs::read(path)?;
            let data = if typescript && compiler_input(&file) {
                budget = budget
                    .checked_sub(bytes.len())
                    .ok_or("TypeScript project snapshot exceeds 64 MiB")?;
                String::from_utf8(bytes)?
            } else {
                digest(&bytes)
            };
            docs.insert(file, data);
        }
    }
    Ok(docs)
}

fn configured(
    input: &Query,
    docs: &BTreeMap<String, String>,
    report: &mut Report,
) -> Result<Value> {
    let Some(config) = input.configuration.as_deref() else {
        return Ok(Value::Null);
    };
    if !is_tsconfig(config) || !docs.contains_key(config) {
        return Err("Expected an indexed tsconfig or jsconfig path".into());
    }
    let sources: BTreeMap<_, _> = docs.iter().filter(|(k, _)| compiler_input(k)).collect();
    let output = crate::semantic::Worker::project(
        &input.project_path,
        &json!({
            "configuration":config,"documents":sources,"file":input.file,"symbol":input.symbol,"line":input.line
        }),
    )?;
    if let Some(error) = output["error"].as_str() {
        return Err(format!("TypeScript {error} {}", output["code"]).into());
    }
    let incomplete =
        output["missing"] != 0 || output["references"] != 0 || output["unresolved"] != 0;
    report.readiness = match output["status"].as_str() {
        Some("outside") => Some("outside"),
        Some("ambiguous") => Some("ambiguous"),
        Some("unresolved") => Some("unresolved"),
        Some("found") => Some("found"),
        Some("empty") => Some("empty"),
        _ => None,
    };
    report.incomplete |= incomplete
        || matches!(
            report.readiness,
            Some("outside" | "ambiguous" | "unresolved")
        );
    report.notes.push(format!("TypeScript {} · {config} · {} · missing roots {} · project references {} · unresolved imports {} · visible sources only",
        output["version"],output["status"].as_str().unwrap_or("inventory"),output["missing"],output["references"],output["unresolved"]));
    let program = digest(&serde_json::to_vec(&(
        config,
        &sources,
        &output["version"],
    ))?);
    for edge in output["calls"].as_array().into_iter().flatten() {
        report.rows.push(
            Row::new(
                edge["kind"].as_str().unwrap(),
                edge["file"].as_str().unwrap(),
                edge["line"].as_u64().unwrap() as u32,
                edge["name"].as_str().unwrap().into(),
                "TypeScript",
                0,
            )
            .to(
                edge["to"].as_str().unwrap(),
                edge["definition"].as_u64().unwrap() as u32,
            )
            .data(json!({"utf16_column":edge["column"],"configuration":config,
                "program_sha256":program,"analysis_scope":"configured_program"})),
        );
    }
    Ok(output["membership"].clone())
}

fn rust_calls(input: &Query, file: &str, name: &str, report: &mut Report) -> Result<()> {
    let root = &input.project_path;
    let card = ready(root, file, false)?;
    if card.language != "rust" {
        return Err("For JS/TS select configuration. Live LSP supports Rust.".into());
    }
    let method = card
        .select(&View {
            symbol: Some(name.into()),
            line: input.line,
            ..Default::default()
        })?
        .ok_or("missing symbol")?;
    let calls = crate::rust_lsp::analyze(root, file, view::short(name), method.line)?;
    report.readiness = Some(if calls.is_empty() { "empty" } else { "found" });
    report.notes.push(format!(
        "rust-analyzer · {} local sites · UTF-16 · build scripts and proc macros disabled",
        calls.len()
    ));
    for fact in calls {
        let mut row = Row::new(&fact.kind, file, fact.line, fact.name, "rust-analyzer", 0)
            .to(&fact.target_file, fact.target_line);
        if fact.kind == "caller" {
            let target = row.to.as_mut().unwrap();
            std::mem::swap(&mut row.file, &mut target.file);
            std::mem::swap(&mut row.line, &mut target.line);
        }
        report
            .rows
            .push(row.data(json!({"utf16_column":fact.detail.parse::<u32>().ok()})));
    }
    Ok(())
}

pub(crate) fn inspect(mut input: Query) -> Result<Value> {
    for path in [&mut input.file, &mut input.configuration]
        .into_iter()
        .flatten()
    {
        *path = path.replace('\\', "/");
        if path.is_empty()
            || !Path::new(path)
                .components()
                .all(|c| matches!(c, Component::Normal(_)))
        {
            return Err("Supply a project-relative path".into());
        }
    }
    let root = &input.project_path;
    if input.symbol.is_some() && input.file.is_none()
        || input.line.is_some() && input.symbol.is_none()
    {
        return Err("Supply file + symbol for hierarchy or file alone for coverage".into());
    }
    let generation = architecture::publication(root)?;
    if generation.0 {
        return Err("Index is publishing. Retry after refresh.".into());
    }
    let ts = input.configuration.is_some();
    let docs = documents(root, ts)?;
    let mut report = Report::default();
    let membership = configured(&input, &docs, &mut report)?;
    if !ts && let (Some(file), Some(symbol)) = (&input.file, &input.symbol) {
        rust_calls(&input, file, symbol, &mut report)?;
    }
    let db = architecture::Index::reader(root)?.ok_or("Missing index")?;
    let mut stmt =
        db.prepare("SELECT path,content_hash,language,model FROM files ORDER BY path")?;
    let mut rows = stmt.query([])?;
    let mut engines = BTreeMap::<String, usize>::new();
    let mut unknown = 0;
    let mut discovered = 0;
    let mut hashes = BTreeMap::new();
    while let Some(row) = rows.next()? {
        let path = row.get_ref(0)?.as_str()?;
        if input.symbol.is_none() && input.file.as_deref().is_some_and(|f| f != path) {
            continue;
        }
        let hash = row.get_ref(1)?.as_str()?;
        let language = row.get_ref(2)?.as_str()?;
        let model: Model = serde_json::from_slice(row.get_ref(3)?.as_blob()?)?;
        let unresolved = model
            .facts
            .iter()
            .filter(|f| f.kind == "unknown_call")
            .count();
        let member = membership[path].as_str().unwrap_or("unknown");
        let p = root.join(path);
        let fresh = plain(root, &p)
            && p.metadata()
                .is_ok_and(|m| m.len() <= crate::report::MAX_HASH_BYTES)
            && fs::read(&p).is_ok_and(|b| digest(&b) == hash);
        let state = if !fresh {
            "stale"
        } else if language == "text-only" {
            "text_only"
        } else if crate::semantic::language(path).is_some_and(|e| e == model.engine) {
            "semantic"
        } else {
            "syntax"
        };
        if fresh {
            hashes.insert(path.to_owned(), hash.to_owned());
        }
        report.incomplete |= !fresh;
        discovered += 1;
        unknown += unresolved;
        *engines.entry(state.into()).or_default() += 1;
        report.rows.push(
            Row::new(
                "coverage",
                path,
                1,
                format!("{language} {state} {member}"),
                &model.engine,
                1,
            )
            .data(
                json!({"language":language,"state":state,"membership":member,"sha256":hash,
            "adapter_version":model.typed_version,"count_basis":"project_index","unknown_calls":unresolved,
            "calls":model.facts.iter().filter(|f|f.kind=="call").count()}),
            ),
        );
    }
    if generation != architecture::publication(root)? || docs != documents(root, ts)? {
        return Err("Project changed during coverage inspection. Retry.".into());
    }
    let fingerprint = digest(&serde_json::to_vec(&docs)?);
    report.notes.push(format!("Indexed {discovered} · {} · unknown calls {unknown} · build membership unknown unless explicitly configured",json!(engines)));
    report.notes.push(format!(
        "Configuration SHA-256 {fingerprint} · generation {}",
        generation.1.as_deref().unwrap_or("unknown")
    ));
    report.readiness.get_or_insert(if report.incomplete {
        "partial"
    } else {
        "ready"
    });
    let key = json!([
        "coverage",
        input.file,
        input.configuration,
        input.symbol,
        input.line
    ])
    .to_string();
    let verified = hashes
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let page = report.page_verified(
        root,
        &key,
        &input.page,
        crate::maps::revision(root, None).0.as_deref(),
        &verified,
    )?;
    verify_sources(root, &hashes)?;
    Ok(page)
}

fn verify_sources(root: &Path, hashes: &BTreeMap<String, String>) -> Result<()> {
    for (file, hash) in hashes {
        if crate::report::fingerprint(root, file).as_ref() != Some(hash) {
            return Err("Source changed during coverage inspection. Retry.".into());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configured_snapshot_limits_all_compiler_inputs_together() -> Result<()> {
        let dir = tempfile::tempdir()?;
        fs::write(dir.path().join("a.ts"), "let a;")?;
        fs::write(dir.path().join("b.ts"), "let b;")?;
        assert_eq!(snapshots(dir.path(), true, 12)?.len(), 2);
        assert!(snapshots(dir.path(), true, 11).is_err());
        Ok(())
    }

    #[test]
    fn coverage_rechecks_non_config_sources_before_returning() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let file = root.join("Job.cs");
        fs::write(&file, "class A {}")?;
        let expected = BTreeMap::from([("Job.cs".into(), digest(b"class A {}"))]);
        verify_sources(root, &expected)?;
        fs::write(&file, "class B {}")?;
        assert!(verify_sources(root, &expected).is_err());
        Ok(())
    }
}
