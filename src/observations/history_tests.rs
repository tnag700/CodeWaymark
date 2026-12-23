use super::*;

fn fact() -> Fact {
    Fact {
        claim_id: digest(b"id"),
        claim_version: digest(b"version"),
        build: digest(b"build"),
        run: digest(b"run"),
        attempt: digest(b"attempt"),
        event: 1,
        proof: Proof {
            passed: true,
            scope: digest(b"scope")[..24].to_owned(),
            revision: digest(b"fixture"),
            sha256: digest(b"file"),
            line: 3,
            test_id: None,
            project: None,
            project_sha256: None,
        },
    }
}

#[test]
fn history34_pending_batch_is_invisible_and_drops_atomically() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let mut row = fact();
    let mut pending = Batch::start(root, 1)?;
    assert!(!pending.store(&row)?.0);
    pending.commit()?;
    let mut pending = Batch::start(root, 2)?;
    row.event = 2;
    assert!(!pending.store(&row)?.0);
    row.event = 3;
    assert!(!pending.store(&row)?.0);
    assert_eq!(list(root, 2)?["total"], 1);
    drop(pending);
    assert_eq!(list(root, 2)?["total"], 1);
    Ok(())
}

fn list(root: &Path, now: i64) -> Result<Value> {
    let query: HistoryQuery = serde_json::from_value(json!({"project_path":root}))?;
    query.execute_at(now)
}

#[test]
fn history34_conflict_is_sticky_and_replay_cannot_extend_retention() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let mut row = fact();
    for time in [10, 50] {
        let mut batch = Batch::start(root, time)?;
        assert!(!batch.store(&row)?.0);
        batch.commit()?;
    }
    let mut other = row.clone();
    other.proof.test_id = Some(digest(b"other test"));
    let mut batch = Batch::start(root, 60)?;
    assert!(batch.store(&other)?.0);
    assert!(batch.store(&row)?.0);
    row.attempt = digest(b"second attempt");
    assert!(!batch.store(&row)?.0);
    batch.commit()?;
    let before = list(root, 10 + RETENTION - 1)?;
    assert_eq!(before["total"], 2);
    assert_eq!(
        before["rows"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|r| r["conflict"] == true)
            .count(),
        1
    );
    assert_eq!(list(root, 10 + RETENTION)?["total"], 1);
    let query: HistoryQuery =
        serde_json::from_value(json!({"project_path":root,"operation":"prune"}))?;
    assert_eq!(query.execute_at(10 + RETENTION)?["deleted"], 1);
    assert_eq!(query.execute_at(10 + RETENTION)?["deleted"], 0);
    assert_eq!(query.execute_at(60 + RETENTION)?["deleted"], 1);
    Ok(())
}

#[test]
fn history34_project_scope_survives_database_copy_and_unknown_db_is_untouched() -> Result<()> {
    let one = tempfile::tempdir()?;
    let two = tempfile::tempdir()?;
    let mut batch = Batch::start(one.path(), 1)?;
    batch.store(&fact())?;
    batch.commit()?;
    fs::create_dir(two.path().join(".codewaymark"))?;
    let copy = two.path().join(DB_PATH);
    fs::copy(one.path().join(DB_PATH), &copy)?;
    assert_eq!(list(two.path(), 2)?["total"], 0);
    fs::write(&copy, b"foreign database")?;
    assert!(Batch::start(two.path(), 3).is_err());
    assert_eq!(fs::read(copy)?, b"foreign database");
    Ok(())
}
