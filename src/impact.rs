use super::*;
use crate::report::{Report, Row};
use serde_json::{Value, json};
use std::io::Read;
use std::process::{Command, Stdio};

const LIMIT: usize = 2048;

fn full(report: &mut Report) -> bool {
    let hit = report.rows.len() >= LIMIT;
    report.incomplete |= hit;
    hit
}

#[derive(Serialize)]
struct Hunk {
    old_start: u32,
    old_count: u32,
    new_start: u32,
    new_count: u32,
}

fn intersects(start: u32, count: u32, first: u32, last: u32) -> bool {
    if count == 0 {
        // Git locates an empty range immediately after the given line.
        first <= start && start < last
    } else {
        start <= last && first < start.saturating_add(count)
    }
}

fn range(token: &str) -> Option<(u32, u32)> {
    let (start, count) = token.split_once(',').unwrap_or((token, "1"));
    Some((start.parse().ok()?, count.parse().ok()?))
}

fn hunk(header: &str) -> Option<Hunk> {
    let mut parts = header.strip_prefix("@@ -")?.split_whitespace();
    let (old_start, old_count) = range(parts.next()?)?;
    let (new_start, new_count) = range(parts.next()?.strip_prefix('+')?)?;
    Some(Hunk {
        old_start,
        old_count,
        new_start,
        new_count,
    })
}

struct Change {
    file: String,
    status: &'static str,
    previous: Option<String>,
    hunks: Vec<Hunk>,
}

pub(crate) fn git(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let mut run = Command::new("git")
        .current_dir(root)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env("GIT_NO_LAZY_FETCH", "1")
        .args([
            "--no-optional-locks",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.hooksPath=",
        ])
        .args(args)
        // The MCP process is reading its stdio transport. Git must never inherit that pipe.
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    // A generated patch can exceed the size of the scanned sources.
    const MAX_BYTES: u64 = 32 * 1024 * 1024;
    let mut bytes = Vec::new();
    let read = run
        .stdout
        .take()
        .unwrap()
        .take(MAX_BYTES + 1)
        .read_to_end(&mut bytes);
    let status = run.wait()?;
    if read? as u64 > MAX_BYTES {
        return Err("Ответ Git больше 32 МиБ. Сократите объём изменений.".into());
    }
    if !status.success() {
        return Err(
            "Не удалось прочитать данные Git. Проверьте HEAD и каталог рабочей копии.".into(),
        );
    }
    Ok(bytes)
}

// NUL-delimited raw headers give exact paths even with tabs and newlines.
// The patch section has the same order. Only hunk coordinates are retained.
fn tracked(bytes: &[u8]) -> Result<Vec<Change>> {
    if bytes.is_empty() {
        return Ok(vec![]);
    }
    let invalid = "Некорректный ответ git diff";
    let sep = bytes.windows(2).position(|w| w == b"\0\0").ok_or(invalid)?;
    let mut fields = std::str::from_utf8(&bytes[..sep])?.split('\0');
    let mut changes = Vec::new();
    while let Some(header) = fields.next() {
        let code = header.split_whitespace().next_back().ok_or(invalid)?;
        let mut file = fields.next().ok_or(invalid)?;
        let mut previous = None;
        let status = match code.as_bytes()[0] {
            b'R' => {
                previous = Some(file.to_owned());
                file = fields.next().ok_or(invalid)?;
                "renamed"
            }
            b'A' => "added",
            b'D' => "deleted",
            _ => "modified",
        };
        changes.push(Change {
            file: file.to_owned(),
            status,
            previous,
            hunks: vec![],
        });
    }
    let mut files = changes.iter_mut();
    let mut current = None;
    for line in String::from_utf8_lossy(&bytes[sep + 2..]).lines() {
        if line.starts_with("diff --git ") {
            current = Some(files.next().ok_or(invalid)?);
        } else if line.starts_with("@@ ") {
            current
                .as_mut()
                .ok_or(invalid)?
                .hunks
                .push(hunk(line).ok_or(invalid)?);
        }
    }
    if files.next().is_some() {
        return Err(invalid.into());
    }
    Ok(changes)
}

fn changes(root: &Path, head: &str) -> Result<Vec<Change>> {
    let diff = git(
        root,
        &[
            "diff",
            "--raw",
            "-z",
            "-U0",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--ignore-submodules=all",
            "--find-renames",
            "--inter-hunk-context=0",
            head,
            "--",
            ".",
            ":(exclude).codewaymark",
            ":(exclude).graphwatch",
            ":(exclude).codegraph",
        ],
    )?;
    let mut changes = tracked(&diff)?;
    let extra = git(
        root,
        &[
            "ls-files",
            "--others",
            "--exclude-standard",
            "-z",
            "--",
            ".",
            ":(exclude).codewaymark",
            ":(exclude).graphwatch",
            ":(exclude).codegraph",
        ],
    )?;
    for file in std::str::from_utf8(&extra)?.split_terminator('\0') {
        changes.push(Change {
            file: file.to_owned(),
            status: "untracked",
            previous: None,
            hunks: vec![],
        });
    }
    let visible = |s: &str| s.split('/').all(evidence::visible_name);
    changes.retain(|c| visible(&c.file) && c.previous.as_deref().is_none_or(visible));
    Ok(changes)
}

type Symbols = BTreeSet<(u32, String)>;
type Targets = BTreeMap<String, Symbols>;

fn key(symbol: &Symbol) -> (u32, String) {
    (symbol.line, view::short(&symbol.name).to_owned())
}

fn changed(change: &Change, card: &Card) -> Symbols {
    if change.hunks.is_empty() || change.previous.is_some() || change.status == "added" {
        return card.symbols.iter().map(key).collect();
    }
    let mut selected = BTreeSet::new();
    for h in &change.hunks {
        let symbols: Vec<_> = card
            .symbols
            .iter()
            .filter(|s| intersects(h.new_start, h.new_count, s.line, s.end))
            .collect();
        for s in &symbols {
            // An edit inside one method need not affect every other member of the class.
            if !symbols.iter().any(|inner| {
                s.line < inner.line
                    && s.end >= inner.end
                    && inner.line <= h.new_start
                    && inner.end >= h.new_start.saturating_add(h.new_count.saturating_sub(1))
            }) {
                selected.insert(key(s));
            }
        }
    }
    selected
}

fn collect(root: &Path, changes: &[Change], report: &mut Report) -> Targets {
    let mut targets = Targets::new();
    let mut missing = false;
    for c in changes {
        if full(report) {
            break;
        }
        let file = &c.file;
        let card = view::current(root, file);
        let symbols = card
            .as_ref()
            .map(|card| changed(c, card))
            .unwrap_or_default();
        let names = symbols
            .iter()
            .map(|(_, name)| name.as_str())
            .take(6)
            .collect::<Vec<_>>();
        let line = c.hunks.first().map_or(1, |h| {
            if c.status == "deleted" {
                h.old_start
            } else {
                h.new_start.max(1)
            }
        });
        let label = if names.is_empty() {
            c.status.to_owned()
        } else {
            format!("{} · {}", c.status, names.join(", "))
        };
        report
            .rows
            .push(Row::new("change", file, line, label, "git", 0).data(json!({
                "status":c.status, "previous":c.previous,"sha256":card.as_ref().map(|c|&c.sha256),
                "hunks": &c.hunks[..c.hunks.len().min(6)],"hunk_count":c.hunks.len(),
                "symbols":names,"symbol_count":symbols.len()
            })));
        if symbols.is_empty() || c.hunks.iter().any(|h| h.new_count == 0) {
            missing = true;
        }
        if !symbols.is_empty() {
            targets.insert(file.clone(), symbols);
        }
    }
    if missing {
        report.incomplete = true;
        report.notes.push("Для части изменений нет свежих символов или удалены строки. Граф показывает текущие зависимости.".into());
    }
    targets
}

// Read each candidate once per level. Keep the semantic fact if the index
// describes the same call site. Check both name and line to avoid binding an
// old edge to an unrelated symbol now occupying the same declaration line.
fn consumers(card: &Card, targets: &Targets, depth: u8, report: &mut Report) -> Symbols {
    let mut next = BTreeSet::new();
    let mut seen = BTreeSet::new();
    let mut record = |line: u32,
                      path: &str,
                      decl: u32,
                      name: &str,
                      owner: &str,
                      source: &str,
                      relation: &str| {
        if full(report) {
            return;
        }
        let short = view::short(name).rsplit('.').next().unwrap();
        if !targets
            .get(path)
            .is_some_and(|t| t.contains(&(decl, short.to_owned())))
            || !seen.insert((line, path.to_owned(), decl, short.to_owned()))
        {
            return;
        }
        let kind = if is_test(&card.path) {
            "test"
        } else {
            "caller"
        };
        report.rows.push(
            Row::new(
                kind,
                &card.path,
                line,
                format!("{owner} → {name}"),
                source,
                depth,
            )
            .to(path, decl)
            .data(json!({"caller":owner,"callee":name,"relation":relation})),
        );
        for s in &card.symbols {
            if s.line <= line && line <= s.end && (s.name == owner || view::short(&s.name) == owner)
            {
                next.insert(key(s));
            }
        }
    };
    for fact in &card.facts {
        if !fact.target_file.is_empty() {
            record(
                fact.line,
                &fact.target_file,
                fact.target_line,
                &fact.name,
                &fact.owner,
                &card.analyzer,
                &fact.kind,
            );
        }
    }
    for e in &card.edges {
        if e.from.file == card.path && e.provenance != "heuristic" {
            record(
                e.line.unwrap_or(e.from.line),
                &e.to.file,
                e.to.line,
                &e.to.name,
                &e.from.name,
                &e.provenance,
                &e.kind,
            );
        }
    }
    next
}

fn trace(root: &Path, mut targets: Targets, depth: u8, report: &mut Report) {
    if targets.is_empty() {
        return;
    }
    let index = incoming_index(root);
    if index.is_none() {
        report.incomplete = true;
        report
            .notes
            .push("Индекс входящих связей ещё не готов.".into());
    }
    let mut visited = targets.clone();
    let mut missing = false;
    for level in 1..=depth {
        if targets.is_empty() {
            break;
        }
        let mut files = Paths::new();
        for path in targets.keys() {
            if let Some(card) = view::current(root, path) {
                files.extend(incoming(index.as_ref(), &card));
            } else {
                missing = true;
            }
        }
        let mut next = Targets::new();
        for (i, path) in files.into_iter().enumerate() {
            if full(report) {
                return;
            }
            if i >= LIMIT {
                report.incomplete = true;
                report
                    .notes
                    .push("Достигнут предел обхода зависимостей.".into());
                return;
            }
            let Some(card) = view::current(root, &path) else {
                missing = true;
                continue;
            };
            let mut lines = consumers(&card, &targets, level, report);
            let earlier = visited.entry(path.clone()).or_default();
            lines.retain(|line| earlier.insert(line.clone()));
            if !lines.is_empty() {
                next.insert(path, lines);
            }
        }
        targets = next;
    }
    if missing {
        report.incomplete = true;
        report
            .notes
            .push("Пропущены потребители без актуальной карточки.".into());
    }
}

fn map_depth(
    change: Option<&Change>,
    file: &str,
    first: u32,
    last: u32,
    rows: &[Row],
) -> Option<u8> {
    // Reference coordinates are pinned to HEAD. A caller in the working tree
    // can shift if the same diff inserts or removes lines above the step.
    let mut shift = 0i64;
    if let Some(change) = change {
        if change.previous.is_some() || change.status == "deleted" {
            return Some(0);
        }
        for h in &change.hunks {
            if intersects(h.old_start, h.old_count, first, last) {
                return Some(0);
            }
            if h.old_start < first {
                shift += i64::from(h.new_count) - i64::from(h.old_count);
            }
        }
    }
    let current = (i64::from(first) + shift)..=(i64::from(last) + shift);
    rows.iter()
        .filter(|row| {
            row.file == file
                && matches!(row.kind.as_str(), "test" | "caller")
                && current.contains(&i64::from(row.line))
        })
        .map(|row| row.depth)
        .min()
}

fn maps(root: &Path, head: &str, changes: &[Change], report: &mut Report) {
    let path = root.join(OUT).join(".audit.json");
    if !path.exists() {
        return;
    }
    let audit = plain(root, &path)
        .then(|| fs::read(path).ok())
        .flatten()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok());
    let Some(steps) = audit
        .as_ref()
        .filter(|a| {
            a["format"] == "codewaymark.audit.v1" && a["actual"] == head && a["expected"] == head
        })
        .and_then(|a| a["steps"].as_array())
    else {
        report.incomplete = true;
        report
            .notes
            .push("Аудит пропущен. Для сверки карт нужен отчёт на текущем HEAD.".into());
        return;
    };
    let prefix = audit
        .as_ref()
        .and_then(|a| a["path_prefix"].as_str())
        .unwrap_or_default();
    for step in steps {
        if full(report) {
            break;
        }
        let Some((file, range)) = step["source"].as_str().and_then(|s| s.rsplit_once(':')) else {
            continue;
        };
        let Some(file) = file.strip_prefix(prefix) else {
            continue;
        };
        let (first, last) = range.split_once('-').unwrap_or((range, range));
        let (Ok(first), Ok(last), Some(flow), Some(n)) = (
            first.parse::<u32>(),
            last.parse::<u32>(),
            step["flow"].as_str(),
            step["step"].as_u64(),
        ) else {
            continue;
        };
        let change = changes
            .iter()
            .find(|c| c.previous.as_ref().unwrap_or(&c.file) == file);
        let depth = map_depth(change, file, first, last, &report.rows);
        if let Some(level) = depth {
            report.rows.push(
                Row::new(
                    "map",
                    file,
                    first,
                    format!("Проверить {flow} #{n} · HEAD"),
                    "map",
                    level,
                )
                .data(json!({"flow":flow,"step":n,"end":last})),
            );
        }
    }
}

pub(crate) fn analyze(root: &Path, depth: u8, head: &str) -> std::result::Result<Report, String> {
    let changes = changes(root, head).map_err(|e| e.to_string())?;
    let mut report = Report::default();
    let targets = collect(root, &changes, &mut report);
    trace(root, targets, depth, &mut report);
    maps(root, head, &changes, &mut report);
    if report.rows.len() == LIMIT && report.incomplete {
        report
            .notes
            .push(format!("Предел анализа · {LIMIT} записей."));
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(root: &Path, args: &[&str]) -> String {
        let run = Command::new("git")
            .current_dir(root)
            .args([
                "-c",
                "core.hooksPath=",
                "-c",
                "commit.gpgSign=false",
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "core.autocrlf=false",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            run.status.success(),
            "{}",
            String::from_utf8_lossy(&run.stderr)
        );
        String::from_utf8(run.stdout).unwrap().trim().to_owned()
    }

    fn edge(from: &str, to: &str, name: &str, line: u32) -> serde_json::Value {
        json!({"kind":"calls","line":2,"provenance":"indexed",
            "from":{"file":from,"name":"run","line":1},
            "to":{"file":to,"name":name,"line":line},"arguments":"","result":""})
    }

    #[test]
    fn stale_reference_at_the_same_position_is_not_a_caller() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        for (file, name, edges, facts) in [
            (
                "api.py",
                "fee",
                vec![edge("old.py", "api.py", "removed", 1)],
                json!([]),
            ),
            (
                "old.py",
                "run",
                vec![edge("old.py", "api.py", "removed", 1)],
                json!([]),
            ),
            (
                "current.py",
                "run",
                vec![],
                json!([{"name":"Api.fee","kind":"call","owner":"run","line":2,
                "target_file":"api.py","target_line":1}]),
            ),
        ] {
            fs::write(root.join(file), name)?;
            let card = json!({"schema":SCHEMA,"analyzer":"TypeScript","path":file,
                "sha256":digest(name.as_bytes()),"language":"typescript","lines":2,
                "symbols":[{"name":name,"line":1,"end":2,"kind":"function"}],"edges":edges,"facts":facts});
            publish(&artifact(root, file, "json"), &serde_json::to_vec(&card)?)?;
        }
        fs::write(
            root.join(OUT).join(".incoming-v1"),
            r#"{"api.py":["current.py"]}"#,
        )?;
        let mut report = Report::default();
        let targets = collect(
            root,
            &[Change {
                file: "api.py".into(),
                status: "added",
                previous: None,
                hunks: vec![],
            }],
            &mut report,
        );
        trace(root, targets, 1, &mut report);
        assert!(
            report
                .rows
                .iter()
                .any(|r| r.file == "current.py" && r.kind == "caller")
        );
        assert!(!report.rows.iter().any(|r| r.file == "old.py"));
        let head = "1".repeat(40);
        let audit = json!({"format":"codewaymark.audit.v1","expected":head,"actual":head,
            "revision_state":"git_head","steps":[{"flow":"f","step":8,"source":"current.py:1"},
            {"flow":"f","step":9,"source":"current.py:2"}]});
        fs::write(root.join(OUT).join(".audit.json"), audit.to_string())?;
        let inserted = Change {
            file: "current.py".into(),
            status: "modified",
            previous: None,
            hunks: vec![hunk("@@ -0,0 +1 @@").unwrap()],
        };
        maps(root, &head, &[inserted], &mut report);
        assert!(
            report
                .rows
                .iter()
                .any(|r| r.kind == "map" && r.data["step"] == 8 && r.depth == 1)
        );
        assert!(!report.rows.iter().any(|r| r.data["step"] == 9));
        report.rows.resize_with(LIMIT, || {
            Row::new("caller", "a", 1, String::new(), "indexed", 1)
        });
        let current = view::current(root, "current.py").unwrap();
        let targets =
            Targets::from([("api.py".to_owned(), Symbols::from([(1, "fee".to_owned())]))]);
        consumers(&current, &targets, 1, &mut report);
        assert_eq!(report.rows.len(), LIMIT);
        assert!(report.incomplete);
        Ok(())
    }

    #[test]
    fn diff_finds_only_affected_callers_tests_and_pinned_steps() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        git(root, &["init", "-q"]);
        let api = "pay bill.py";
        fs::write(
            root.join(api),
            "def fee():\n    return 2\ndef other():\n    return 5\n",
        )?;
        for file in ["shop.py", "test_shop.py", "unused.py", "old.py"] {
            fs::write(root.join(file), "def run():\n    fee()\n")?;
        }
        fs::write(root.join("gone.py"), "def gone(): pass\n")?;
        git(root, &["add", "."]);
        git(root, &["commit", "-qm", "base"]);
        let head = git(root, &["rev-parse", "HEAD"]);
        assert!(analyze(root, 2, &head)?.rows.is_empty());
        fs::write(
            root.join(api),
            "def fee():\n    return 3\ndef other():\n    return 5\n",
        )?;
        git(root, &["add", api]);
        let pay = edge("shop.py", api, "fee", 1);
        let test = edge("test_shop.py", "shop.py", "run", 1);
        let other = edge("unused.py", api, "other", 3);
        for (file, edges) in [
            (api, vec![&pay, &other]),
            ("shop.py", vec![&pay, &test]),
            ("test_shop.py", vec![&test]),
            ("unused.py", vec![&other]),
        ] {
            let symbols = if file == api {
                json!([{"name":"fee","line":1,"end":2,"kind":"function"},{"name":"other","line":3,"end":4,"kind":"function"}])
            } else {
                json!([{"name":"run","line":1,"end":2,"kind":"function"}])
            };
            let card = json!({"schema":SCHEMA,"analyzer":"Tree-sitter","path":file,
                "sha256":digest(&fs::read(root.join(file))?),"language":"python","lines":4,
                "symbols":symbols,"edges":edges});
            publish(&artifact(root, file, "json"), &serde_json::to_vec(&card)?)?;
        }
        let audit = |sha: &str| {
            json!({"format":"codewaymark.audit.v1","expected":sha,"actual":sha,
            "revision_state":"git_head","steps":[{"flow":"pay","step":3,"source":"pay bill.py:1-2"},
            {"flow":"pay","step":4,"source":"pay bill.py:3-4"}]})
            .to_string()
        };
        let audit_path = root.join(OUT).join(".audit.json");
        fs::write(&audit_path, audit(&head))?;
        let report = analyze(root, 2, &head)?;
        assert!(
            report
                .rows
                .iter()
                .any(|r| r.kind == "change" && r.file == api && r.line == 2)
        );
        assert!(report.rows.iter().any(|r| r.kind == "caller"
            && r.file == "shop.py"
            && r.depth == 1
            && r.data["caller"] == "run"
            && r.data["callee"] == "fee"
            && r.data["relation"] == "calls"));
        assert!(
            report
                .rows
                .iter()
                .any(|r| r.kind == "test" && r.file == "test_shop.py" && r.depth == 2)
        );
        assert!(
            report
                .rows
                .iter()
                .any(|r| r.kind == "map" && r.data["step"] == 3)
        );
        assert!(!report.rows.iter().any(|r| r.file == "unused.py"
            || r.data["step"] == 4
            || r.file.starts_with(".codegraph")));
        let mut prefixed: Value = serde_json::from_str(&audit(&head))?;
        prefixed["path_prefix"] = json!("!");
        prefixed["steps"][0]["source"] = json!("!pay bill.py:1-2");
        prefixed["steps"][1]["source"] = json!("pay bill.py:1-2");
        fs::write(&audit_path, prefixed.to_string())?;
        let report = analyze(root, 1, &head)?;
        assert!(
            report
                .rows
                .iter()
                .any(|r| r.kind == "map" && r.data["step"] == 3 && r.file == api)
        );
        assert!(
            !report
                .rows
                .iter()
                .any(|r| r.kind == "map" && r.data["step"] == 4)
        );
        fs::write(&audit_path, audit(&"0".repeat(40)))?;
        let report = analyze(root, 1, &head)?;
        assert!(report.incomplete);
        assert!(
            !report
                .rows
                .iter()
                .any(|r| r.kind == "map" || r.kind == "test")
        );
        fs::write(root.join(api), "edited again")?;
        fs::rename(root.join("old.py"), root.join("renamed.py"))?;
        git(root, &["add", "old.py", "renamed.py"]);
        fs::remove_file(root.join("gone.py"))?;
        fs::write(root.join("extra.py"), "new")?;
        fs::write(root.join("private.secret.py"), "not included")?;
        let report = analyze(root, 2, &head)?;
        assert!(!report.rows.iter().any(|r| r.file.contains("secret")));
        assert!(report.incomplete);
        assert!(
            !report
                .rows
                .iter()
                .any(|r| r.kind == "caller" || r.kind == "test")
        );
        for (path, status) in [
            ("gone.py", "deleted"),
            ("renamed.py", "renamed"),
            ("extra.py", "untracked"),
        ] {
            assert!(
                report
                    .rows
                    .iter()
                    .any(|r| r.file == path && r.data["status"] == status),
                "{path}"
            );
        }
        Ok(())
    }
}
