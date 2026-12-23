use super::*;
use std::io::Cursor;

const SHA: &str = "0123456789abcdef0123456789abcdef01234567";
const OTHER: &str = "1123456789abcdef0123456789abcdef01234567";

#[test]
fn only_public_repository_urls_and_single_revisions() {
    for url in [
        "https://github.com/owner/project.git/",
        "https://gitlab.com/group/name/repo",
        "https://bitbucket.org/team/repo",
    ] {
        assert!(Source::parse(url, Some("refs/heads/topic/v2")).is_ok());
    }
    for url in [
        "file:///repo",
        "http://github.com/org/name",
        "https://localhost/a/b",
        "https://github.com@other.org/o/r",
        "https://github.com/o/%2e%2e",
        "https://github.com/o/a?token=x",
        "https://github.com/a/../b",
        "https://github.com/org/repo/tree/main",
        "https://github.com/a/.git",
        "https://github.com/a/CON",
    ] {
        assert!(Source::parse(url, None).is_err(), "{url}");
    }
    for rev in [
        "-v",
        "main:other",
        "x^",
        "a..b",
        "x\n",
        "a b",
        "refs/pull/1",
        "*",
        "HEAD~1",
        "",
    ] {
        assert!(
            Source::parse("https://github.com/a/b", Some(rev)).is_err(),
            "{rev:?}"
        );
    }
}

#[test]
fn resolves_one_commit_including_peeled_tags_and_rejects_ambiguous_names() {
    let tags = format!("{SHA}\trefs/tags/v1\n{OTHER}\trefs/tags/v1^{{}}\n");
    assert_eq!(git::select(&tags, "v1").unwrap(), OTHER);
    let ambiguous = format!("{tags}{SHA}\trefs/heads/v1\n");
    assert!(git::select(&ambiguous, "v1").is_err());
    assert_eq!(git::select(&ambiguous, "refs/heads/v1").unwrap(), SHA);
    assert_eq!(git::select(&format!("{SHA}\tHEAD\n"), "HEAD").unwrap(), SHA);
    assert!(git::select("", "missing").is_err());
}

fn entry() -> tree::Entry {
    tree::Entry {
        path: "a b.txt".into(),
        oid: "ce013625030ba8dba906f756967f9e9ca394464a".into(),
        size: 6,
        executable: false,
    }
}

#[test]
fn interrupted_git_stream_or_disk_shortage_does_not_publish() -> Result<()> {
    let cache = tempfile::tempdir()?;
    let old = cache.path().join("previous");
    fs::write(&old, b"ready")?;
    let stop = Stop::new();
    let files = [entry()];
    assert!(check_space(&files, 5).is_err());
    {
        let stage = tempfile::tempdir_in(cache.path())?;
        let data = format!("{} blob 6\nhell", files[0].oid);
        assert!(extract(stage.path(), &files, &mut Cursor::new(data), &stop).is_err());
    }
    assert_eq!(fs::read(old)?, b"ready");
    assert_eq!(fs::read_dir(cache.path())?.count(), 1);
    Ok(())
}

#[test]
fn verifies_raw_disk_content_and_inventory_even_on_reuse() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let files = [entry()];
    let stop = Stop::new();
    let data = format!("{} blob 6\nhello\n\n", files[0].oid);
    extract(root, &files, &mut Cursor::new(data), &stop)?;
    assert_eq!(verify(root, &files, &stop)?, 1);
    fs::write(root.join("extra"), "")?;
    assert!(verify(root, &files, &stop).is_err());
    fs::remove_file(root.join("extra"))?;
    fs::write(root.join("a b.txt"), "hallo\n")?;
    assert!(verify(root, &files, &stop).is_err());
    fs::remove_file(root.join("a b.txt"))?;
    assert!(verify(root, &files, &stop).is_err());
    Ok(())
}

#[test]
fn cancellation_prevents_publication() -> Result<()> {
    let cache = tempfile::tempdir()?;
    let stop = Stop::new();
    stop.cancel();
    let mut data = Cursor::new(format!("{} blob 6\nhello\n\n", entry().oid));
    assert!(extract(cache.path(), &[entry()], &mut data, &stop).is_err());
    assert_eq!(fs::read_dir(cache.path())?.count(), 0);
    Ok(())
}

#[test]
fn active_writer_does_not_expose_pending_counts() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    fs::write(root.join("a.rs"), "fn a() {}")?;
    let report = || flows::snapshot_index(root, [("a.rs", 9)].into_iter());
    assert_eq!(report()?.0, 1);
    let lock = File::options()
        .write(true)
        .open(root.join(".codewaymark/.writer"))?;
    lock.lock()?;
    let db = rusqlite::Connection::open(root.join(crate::DB))?;
    db.execute("INSERT INTO publishing VALUES(1)", [])?;
    assert!(report().is_err(), "pending projection was treated as ready");
    Ok(())
}

#[cfg(windows)]
#[test]
fn verified_paths_can_exceed_windows_legacy_limit() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let mut file = entry();
    file.path = format!("{}/long.rs", "folder/".repeat(34).trim_end_matches('/'));
    let files = [file];
    let stop = Stop::new();
    let data = format!("{} blob 6\nhello\n\n", files[0].oid);
    extract(root, &files, &mut Cursor::new(data), &stop)?;
    assert_eq!(verify(root, &files, &stop)?, 1);
    Ok(())
}

#[test]
fn cancelled_import_waiting_for_the_same_commit_never_fetches() -> Result<()> {
    let cache = tempfile::tempdir()?;
    let source = Source::parse("https://github.com/test/sample", Some(SHA))?;
    let id = flows::digest(format!("{}\n{SHA}", source.url).as_bytes());
    let lease = File::create_new(cache.path().join(format!("{id}.lock")))?;
    lease.lock()?;
    let stop = Stop::new();
    std::thread::scope(|s| {
        let handle = s.spawn(|| prepare(cache.path(), source, &stop));
        std::thread::sleep(std::time::Duration::from_millis(100));
        let staged = fs::read_dir(cache.path()).unwrap().count();
        stop.cancel();
        let reply = handle.join().unwrap();
        assert_eq!(staged, 1);
        assert!(reply.err().unwrap().to_string().contains("отменён"));
    });
    Ok(())
}

#[test]
fn empty_commit_still_has_a_navigable_index() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let counts = flows::snapshot_index(dir.path(), std::iter::empty())?;
    assert_eq!(counts, (0, 0, BTreeMap::new()));
    assert!(dir.path().join(".codewaymark/index.md").is_file());
    Ok(())
}

#[test]
fn lfs_failure_describes_what_remains_available() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut pointer = entry();
    pointer.path = "large.dat".to_owned();
    let body = "version https://git-lfs.github.com/spec/v1\n";
    pointer.size = body.len() as u64;
    let data = format!(
        "{} blob 6\nhello\n\n{} blob {}\n{body}\n",
        entry().oid,
        pointer.oid,
        pointer.size
    );
    let error = extract(
        dir.path(),
        &[entry(), pointer],
        &mut Cursor::new(data),
        &Stop::new(),
    )
    .unwrap_err()
    .to_string();
    assert!(
        error.contains("large.dat") && error.contains("LFS") && error.contains("не опубликован"),
        "{error}"
    );
    Ok(())
}

#[test]
fn ignored_and_binary_files_have_distinct_reasons() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let files = [
        (".gitignore", "excluded.rs\n"),
        ("excluded.rs", "fn f(){}"),
        ("bin.dat", "a\0b"),
        ("src/x.rs", "fn x(){}"),
        ("doc.md", "readme"),
    ];
    fs::create_dir(dir.path().join("src"))?;
    for (name, data) in files {
        fs::write(dir.path().join(name), data)?;
    }
    let (indexed, parsed, skipped) = flows::snapshot_index(
        dir.path(),
        files.iter().map(|(name, data)| (*name, data.len() as u64)),
    )?;
    assert_eq!((indexed, parsed), (1, 1));
    assert_eq!(skipped.len(), 4, "{skipped:?}");
    Ok(())
}
