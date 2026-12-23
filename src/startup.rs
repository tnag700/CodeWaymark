use crate::flows::{self, View};
use rusqlite::{Connection, OpenFlags};
use std::{fs, path::Path, time::Duration};

// A snapshot is optional. On contention, ambiguity or a changed source, let
// the normal search synchronize the index and resolve the request.
pub(super) fn snapshot(root: &Path, file: Option<&str>, view: &View) -> Option<String> {
    let index = root.join(crate::DB);
    if !flows::plain(root, &index) || !index.is_file() {
        return None;
    }
    if let Some(file) = file {
        return flows::document(root, file, false, view).ok();
    }
    let db = Connection::open_with_flags(index, OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
    db.busy_timeout(Duration::ZERO).ok()?;
    let (path, line, end, hash): (String, u32, u32, String) = db
        .query_row(
            "SELECT n.file_path, n.start_line, coalesce(n.end_line,n.start_line), f.content_hash
         FROM nodes n JOIN files f ON f.path=n.file_path
         WHERE n.name=?1 AND f.generated=0 AND n.kind NOT IN ('file','import','variable')
         GROUP BY n.name HAVING count(*)=1 AND n.kind IN ('method','function')",
            [view.symbol.as_deref()?],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .ok()?;
    let source = root.join(&path);
    if !flows::plain(root, &source) {
        return None;
    }
    let text = fs::read_to_string(source).ok()?;
    if flows::digest(text.as_bytes()) != hash {
        return None;
    }
    let scenario = flows::document(root, &path, false, view).ok()?;
    let mut excerpt = text
        .lines()
        .take(end as usize)
        .skip(line.checked_sub(1)? as usize)
        .take(16)
        .collect::<Vec<_>>()
        .join("\n");
    excerpt.truncate(excerpt.floor_char_boundary(view.budget / 3));
    Some(format!("{path}:{line}\n{excerpt}\n\n{scenario}"))
}

#[test]
fn only_unambiguous_current_snapshots_are_returned() -> Result<(), crate::Failure> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let dir = root.join(".codewaymark/cards");
    fs::create_dir_all(&dir)?;
    let source = "def fee(): return 10";
    let hash = flows::digest(source.as_bytes());
    fs::write(root.join("pay.py"), source)?;
    let db = Connection::open(root.join(crate::DB))?;
    db.execute_batch(
        "CREATE TABLE files (path, content_hash, generated);
         CREATE TABLE nodes (name, kind, file_path, start_line, end_line);
         INSERT INTO nodes VALUES ('fee', 'function', 'pay.py', 1, 1)",
    )?;
    db.execute("INSERT INTO files VALUES ('pay.py',?1,0)", [&hash])?;
    let view = View {
        symbol: Some("fee".into()),
        budget: 1200,
        ..View::default()
    };
    let doc = dir.join("pay.py.json");
    let mut card = serde_json::json!({"schema": 3, "path":"pay.py", "sha256":hash,
        "language":"python", "lines":1, "edges":[],
        "symbols":[{"name":"fee","kind":"function","line":1,"end":1}]});
    fs::write(&doc, card.to_string())?;
    assert!(snapshot(root, None, &view).is_none());
    card["schema"] = flows::SCHEMA.into();
    card["analyzer"] = "Tree-sitter".into();
    fs::write(&doc, card.to_string())?;
    assert!(snapshot(root, None, &view).is_some_and(|s| s.contains(source)));
    db.execute_batch(
        "INSERT INTO files VALUES ('other.py', 'other', 0);
                      INSERT INTO nodes VALUES ('fee','method','other.py',1,1)",
    )?;
    assert!(snapshot(root, None, &view).is_none());
    db.execute("DELETE FROM nodes WHERE file_path='other.py'", [])?;
    fs::write(root.join("pay.py"), "def fee(): return 20")?;
    assert!(snapshot(root, None, &view).is_none());
    assert!(snapshot(root, Some("pay.py"), &view).is_none());
    Ok(())
}
