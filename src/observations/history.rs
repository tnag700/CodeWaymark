//! A project-local journal of validated v2 return sites. No frame or raw export is stored.
use super::*;
use rusqlite::params;
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(test)]
#[path = "history_tests.rs"]
mod tests;

const DB_PATH: &str = ".codewaymark/observations.db";
const APP_ID: i64 = 0x43574f31; // CWO1
const RETENTION: i64 = 30 * 86400;
const PAGE: usize = 64;

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Selection {
    pub(super) build: String,
    pub(super) revision: String,
}

fn signals(conflict: bool, passed: bool) -> Value {
    let (test, debugger) = if conflict {
        ("conflict", "conflict")
    } else if !passed {
        ("failed", "site_reached")
    } else {
        ("passed", "site_reached")
    };
    json!({"test":test,"debugger":debugger,"broker":"not_measured","storage":"not_measured"})
}

pub(crate) fn clock() -> Result<i64> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)?
        .as_secs()
        .try_into()?)
}

fn project_key(root: &Path) -> Result<String> {
    Ok(digest(root.canonicalize()?.as_os_str().as_encoded_bytes()))
}

fn open(root: &Path, write: bool) -> Result<Option<Connection>> {
    let path = root.join(DB_PATH);
    for suffix in ["", "-journal", "-wal", "-shm"] {
        if !plain(root, &root.join(format!("{DB_PATH}{suffix}"))) {
            return Err("Unsafe observation database path".into());
        }
    }
    if !write && !path.try_exists()? {
        return Ok(None);
    }
    let db = if write {
        fs::create_dir_all(root.join(".codewaymark"))?;
        Connection::open(path)?
    } else {
        Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?
    };
    db.busy_timeout(Duration::from_secs(5))?;
    let id: i64 = db.pragma_query_value(None, "application_id", |r| r.get(0))?;
    if id != APP_ID {
        if !write
            || id != 0
            || db.query_row("SELECT count(*) FROM sqlite_master", [], |r| {
                r.get::<_, i64>(0)
            })? != 0
        {
            return Err("Unknown database at .codewaymark/observations.db".into());
        }
        db.execute_batch("PRAGMA journal_mode=WAL; BEGIN IMMEDIATE;")?;
        db.pragma_update(None, "application_id", APP_ID)?;
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS facts (
            project TEXT NOT NULL, claim_id TEXT NOT NULL, claim_version TEXT NOT NULL,
            build TEXT NOT NULL, run TEXT NOT NULL, attempt TEXT NOT NULL, event INTEGER NOT NULL,
            proof TEXT NOT NULL, imported INTEGER NOT NULL, conflict INTEGER NOT NULL DEFAULT 0,
            UNIQUE(project,claim_id,claim_version,build,run,attempt,event)
        );
        CREATE INDEX IF NOT EXISTS expiry ON facts(project,imported);
        COMMIT;",
        )?;
    }
    Ok(Some(db))
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Proof {
    passed: bool,
    scope: String,
    revision: String,
    sha256: String,
    line: u32,
    test_id: Option<String>,
    project: Option<String>,
    project_sha256: Option<String>,
}

#[derive(Clone, Serialize)]
struct Fact {
    claim_id: String,
    claim_version: String,
    build: String,
    run: String,
    attempt: String,
    event: u32,
    #[serde(flatten)]
    proof: Proof,
}

struct Stored {
    fact: Fact,
    imported: i64,
    conflict: bool,
}

const COLUMNS: &str = "claim_id,claim_version,build,run,attempt,event,proof,imported,conflict";

impl Stored {
    fn read(row: &rusqlite::Row<'_>) -> Result<Self> {
        let proof = serde_json::from_str(&row.get::<_, String>(6)?)?;
        Ok(Self {
            fact: Fact {
                claim_id: row.get(0)?,
                claim_version: row.get(1)?,
                build: row.get(2)?,
                run: row.get(3)?,
                attempt: row.get(4)?,
                event: row.get(5)?,
                proof,
            },
            imported: row.get(7)?,
            conflict: row.get(8)?,
        })
    }

    fn summary(&self) -> Value {
        let mut row = json!(self.fact);
        row["imported_at"] = json!(self.imported);
        row["expires_at"] = json!(self.imported + RETENTION);
        row["conflict"] = json!(self.conflict);
        row["signals"] = signals(self.conflict, self.fact.proof.passed);
        row
    }
}

// One transaction per capture batch, held until the complete page and sources validate.
// Dropping an uncommitted connection rolls the whole batch back, including conflicts.
pub(crate) struct Batch {
    db: Connection,
    project: String,
    now: i64,
}

impl Batch {
    fn start(root: &Path, now: i64) -> Result<Self> {
        let db = open(root, true)?.ok_or("Cannot create observation journal")?;
        db.execute_batch("BEGIN IMMEDIATE")?;
        Ok(Self {
            db,
            project: project_key(root)?,
            now,
        })
    }

    fn store(&mut self, fact: &Fact) -> Result<(bool, i64)> {
        Ok(self.db.query_row(
            "INSERT INTO facts(project,claim_id,claim_version,build,run,attempt,event,proof,imported)
             VALUES(?,?,?,?,?,?,?,?,?)
             ON CONFLICT(project,claim_id,claim_version,build,run,attempt,event)
             DO UPDATE SET conflict = conflict OR proof <> excluded.proof
             RETURNING conflict,imported",
            params![self.project,fact.claim_id,fact.claim_version,fact.build,fact.run,
                    fact.attempt,fact.event,serde_json::to_string(&fact.proof)?,self.now],
            |r| Ok((r.get(0)?,r.get(1)?)),
        )?)
    }

    pub(crate) fn commit(self) -> Result<()> {
        self.db.execute_batch("COMMIT")?;
        Ok(())
    }
}

#[derive(Default, Deserialize, schemars::JsonSchema, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Operation {
    #[default]
    List,
    Prune,
    Clear,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct HistoryQuery {
    /// Absolute project root. Reading the journal does not require opening the source index.
    pub project_path: PathBuf,
    /// list (default) reads active facts, prune removes expired facts, clear deletes all selected facts.
    #[serde(default)]
    operation: Operation,
    /// Optional SHA-256 claim identifier across versions. Also restricts clear and prune.
    claim_id: Option<String>,
    /// For list only, continue at the next_offset returned by the preceding page.
    #[serde(default)]
    offset: u32,
}

impl HistoryQuery {
    pub(crate) fn execute(self) -> Result<Value> {
        self.execute_at(clock()?)
    }

    fn execute_at(&self, now: i64) -> Result<Value> {
        if self.claim_id.as_ref().is_some_and(|id| !hex(id, 64)) {
            return Err("Expected a SHA-256 claim_id".into());
        }
        let root = &self.project_path;
        let claim = self.claim_id.as_ref().map(|id| id.to_ascii_lowercase());
        let project = project_key(root)?;
        let cutoff = now - RETENTION;
        if self.operation != Operation::List {
            if self.offset != 0 {
                return Err("offset is only valid for list".into());
            }
            if !root.join(DB_PATH).try_exists()? {
                return Ok(json!({"deleted":0}));
            }
            // Same lock order as build_flow. Mark dependent pages pending before commit.
            let _registry = documents::invalidate_history(root)?;
            let batch = Batch::start(root, now)?;
            let deleted = batch.db.execute(
                "DELETE FROM facts WHERE project=?1 AND (?2 IS NULL OR claim_id=?2)
                 AND (?3 OR imported<=?4)",
                params![project, claim, self.operation == Operation::Clear, cutoff],
            )?;
            batch.commit()?;
            return Ok(json!({"deleted":deleted}));
        }
        let mut rows = vec![];
        let mut total = 0i64;
        if let Some(db) = open(root, false)? {
            let tx = db.unchecked_transaction()?;
            let filter =
                "FROM facts WHERE project=?1 AND (?2 IS NULL OR claim_id=?2) AND imported>?3";
            total = tx.query_row(
                &format!("SELECT count(*) {filter}"),
                params![project, claim, cutoff],
                |r| r.get(0),
            )?;
            let mut statement = tx.prepare(&format!(
                "SELECT {COLUMNS} {filter} ORDER BY rowid DESC LIMIT ?4 OFFSET ?5"
            ))?;
            let mut facts =
                statement.query(params![project, claim, cutoff, PAGE as i64, self.offset])?;
            while let Some(row) = facts.next()? {
                rows.push(Stored::read(row)?.summary());
            }
        }
        let next = i64::from(self.offset) + rows.len() as i64;
        Ok(
            json!({"total":total,"rows":rows,"next_offset":(next<total).then_some(next),"retention_days":30}),
        )
    }
}

impl Fact {
    // Called only for a checked, uniquely matched, standalone v2 return.
    fn from_hit(run: &Capture, row: &Row) -> Result<Self> {
        let hash = |s: &str| digest(s.as_bytes());
        let stop = run.stops.last().ok_or("Missing debugger stop")?;
        let text = |name: &str| {
            row.data[name]
                .as_str()
                .map(str::to_owned)
                .ok_or("Missing claim evidence")
        };
        Ok(Self {
            claim_id: text("claim_id")?,
            claim_version: text("claim_version")?,
            build: run.build_id.to_ascii_lowercase(),
            run: hash(&run.session_id),
            attempt: hash(run.attempt_id.as_deref().unwrap_or(&run.session_id)),
            event: stop.stop.get(),
            proof: Proof {
                passed: run.test_passed == true,
                scope: run.scope(),
                revision: run.revision.to_ascii_lowercase(),
                sha256: text("sha256")?,
                line: row.line,
                test_id: run.test_id.as_deref().map(hash),
                project: run.project.clone(),
                project_sha256: run.project_sha256.clone(),
            },
        })
    }

    fn apply(&self, row: &mut Row, conflict: bool, imported: i64) {
        let proof = &self.proof;
        if conflict || !proof.passed {
            row.kind = "observation_gap".into();
            row.label = if conflict {
                "конфликт наблюдений одного события"
            } else {
                "нет успешной проверки теста"
            }
            .into();
            row.provenance = "unknown".into();
            row.data = json!({"claim_id":self.claim_id,"claim_version":self.claim_version,"conflict":conflict});
        }
        row.data["build"] = json!(self.build);
        row.data["scope"] = json!(proof.scope);
        row.data["revision"] = json!(proof.revision);
        row.data["attempt"] = json!(self.attempt);
        row.data["event"] = json!(self.event);
        row.data["signals"] = signals(conflict, proof.passed);
        row.data["expires_at"] = json!(imported + RETENTION);
        if let Some(id) = &proof.test_id {
            row.data["test_id"] = json!(id);
        }
        if let Some(project) = &proof.project {
            row.data["project"] = json!(project);
            row.data["project_sha256"] = json!(proof.project_sha256);
        }
    }
}

pub(super) fn stage(
    evidence: &Evidence<'_>,
    runs: &[Capture],
    report: &mut Report,
) -> Result<Option<Batch>> {
    let mut batch = None;
    for (run, row) in runs.iter().zip(&mut report.rows) {
        // A failed test can contradict an earlier receipt but never confirm a return.
        // Require the same project, build, source and exact breakpoint for this negative fact.
        if run.test_passed == false
            && run
                .check_identity(evidence.request, evidence.project_hash.as_deref())
                .is_ok()
            && let Ok(site) = run.outcome(evidence)
            && site.data["basis"] == "site_reached"
        {
            *row = site;
        }
        if row.kind != "observed_outcome" || row.data["basis"] != "site_reached" {
            continue;
        }
        let fact = Fact::from_hit(run, row)?;
        let writer = match &mut batch {
            Some(writer) => writer,
            None => {
                let writer = Batch::start(evidence.root, clock()?)?;
                writer.db.execute(
                    "DELETE FROM facts WHERE project=? AND imported<=?",
                    params![writer.project, writer.now - RETENTION],
                )?;
                batch.insert(writer)
            }
        };
        let (conflict, imported) = writer.store(&fact)?;
        fact.apply(row, conflict, imported);
        report.incomplete |= row.kind == "observation_gap";
    }
    Ok(batch)
}

impl Stored {
    // Reconstruct from the current source, not a stored label, value or frame.
    fn site(&self, root: &Path, clean: &Option<Paths>, rules: &[Row], rule: &Row) -> Option<Row> {
        let proof = &self.fact.proof;
        let project = proof.project.as_deref();
        if let Some(p) = project {
            let current = workspace::manifest(root, clean, p, &rules.first()?.file)?;
            if Some(&current) != proof.project_sha256.as_ref() {
                return None;
            }
        }
        let frame = json!({"line":proof.line,"source":{"path":rule.file,"sha256":proof.sha256}});
        let mut row = match_return(root, clean, rules, &frame, project)?;
        if row.data["claim_id"] != self.fact.claim_id
            || row.data["claim_version"] != self.fact.claim_version
        {
            return None;
        }
        self.fact.apply(&mut row, self.conflict, self.imported);
        Some(row)
    }
}

pub(crate) fn compatible(root: &Path, rules: &[Row], selection: &Selection) -> Result<Report> {
    let mut report = Report::default();
    let Some(db) = open(root, false)? else {
        return Ok(report);
    };
    let tx = db.unchecked_transaction()?;
    let project = project_key(root)?;
    let cutoff = clock()? - RETENTION;
    let mut statement = tx.prepare(&format!(
        "SELECT {COLUMNS} FROM facts
        WHERE project=?1 AND claim_id=?2 AND claim_version=?3 AND imported>?4 AND build=?6
        ORDER BY rowid DESC LIMIT ?5"
    ))?;
    let mut verified = None;
    for rule in rules
        .iter()
        .filter(|r| r.kind == "decision" && r.data["schema"] == 2)
    {
        let branches = rule.data["branches"].as_array().into_iter().flatten();
        for claim in branches.chain([&rule.data["tail"]]) {
            if claim["action"]["kind"] != "return" || claim["ambiguous"] == true {
                continue;
            }
            let mut candidates = statement.query(params![
                project,
                claim["claim_id"].as_str(),
                claim["claim_version"].as_str(),
                cutoff,
                PAGE as i64 + 1,
                selection.build
            ])?;
            let mut seen = 0;
            while let Some(record) = candidates.next()? {
                seen += 1;
                if seen > PAGE || report.rows.len() >= PAGE {
                    report.incomplete = true;
                    break;
                }
                let entry = Stored::read(record)?;
                // The original payload can refer to an older source. Preserve the
                // conflict for this claim and build without reusing its coordinates.
                if entry.conflict {
                    let mut gap = Row::new(
                        "observation_gap",
                        &rule.file,
                        rule.line,
                        String::new(),
                        "unknown",
                        rule.depth,
                    );
                    entry.fact.apply(&mut gap, true, entry.imported);
                    report.incomplete = true;
                    report.rows.push(gap);
                    continue;
                }
                if entry.fact.proof.sha256 != rule.data["sha256"]
                    || entry.fact.proof.revision != selection.revision
                {
                    continue;
                }
                if verified.is_none() {
                    let (head, kind) = revision(root, None);
                    let clean = match head.as_deref() {
                        Some(id) => clean_sources(root, id)?,
                        None if kind == "declared" => None,
                        _ => return Err("Cannot verify current Git revision".into()),
                    };
                    verified = Some((head, clean));
                }
                let (head, clean) = verified.as_ref().unwrap();
                if head
                    .as_ref()
                    .is_some_and(|id| !id.eq_ignore_ascii_case(&entry.fact.proof.revision))
                {
                    continue;
                }
                if let Some(row) = entry.site(root, clean, rules, rule) {
                    report.incomplete |= row.kind == "observation_gap";
                    report.rows.push(row);
                }
            }
        }
    }
    Ok(report)
}
