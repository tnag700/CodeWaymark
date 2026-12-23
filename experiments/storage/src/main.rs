//! Compare precomputed adjacency lists, without changing the CodeWaymark database.
//! Run from CodeWaymark on a static snapshot (retain any index.db-wal).
//! cargo run --release --locked --manifest-path experiments/storage/Cargo.toml -- path/to/index.db
use heed::types::Bytes;
use redb::ReadableDatabase;
use rusqlite::{Connection, OpenFlags, params};
use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, Instant};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
type Key = [u8; 9];
type Rows = BTreeMap<Key, Vec<u8>>;

fn key(direction: u8, node: i64) -> Key {
    let mut k = [direction; 9];
    k[1..].copy_from_slice(&node.to_be_bytes());
    k
}

// Bag of (neighbour ID, edge ID) pairs per direction and node. Parallel
// call sites stay distinct. The edge payload itself is out of scope.
fn lists(conn: &Connection) -> Result<Rows> {
    let mut data = Rows::new();
    let mut query = conn.prepare(
        "SELECT 0,source,target,id FROM edges UNION ALL
         SELECT 1,target,source,id FROM edges ORDER BY 1,2,3,4",
    )?;
    let mut rows = query.query([])?;
    while let Some(row) = rows.next()? {
        let list = data.entry(key(row.get(0)?, row.get(1)?)).or_default();
        list.extend_from_slice(&row.get::<_, i64>(2)?.to_be_bytes());
        list.extend_from_slice(&row.get::<_, i64>(3)?.to_be_bytes());
    }
    Ok(data)
}

#[derive(Clone, Copy, Debug)]
enum Engine {
    Sqlite,
    Redb,
    Lmdb,
}
const ENGINES: [Engine; 3] = [Engine::Sqlite, Engine::Redb, Engine::Lmdb];
const TABLE: redb::TableDefinition<&[u8], &[u8]> = redb::TableDefinition::new("adj");

enum Store {
    Sqlite(Connection),
    Redb(redb::Database),
    Lmdb(heed::Env, heed::Database<Bytes, Bytes>),
}

impl Engine {
    fn open(self, dir: &Path) -> Result<Store> {
        Ok(match self {
            Self::Sqlite => {
                let db = Connection::open(dir.join("sqlite.db"))?;
                db.execute_batch(
                    "PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL; PRAGMA cache_size=-65536;
                     CREATE TABLE IF NOT EXISTS adj(k BLOB PRIMARY KEY,v BLOB NOT NULL) WITHOUT ROWID",
                )?;
                Store::Sqlite(db)
            }
            Self::Redb => {
                let db = redb::Database::builder()
                    .set_cache_size(64 * 1024 * 1024)
                    .create(dir.join("redb.db"))?;
                let tx = db.begin_write()?;
                tx.open_table(TABLE)?;
                tx.commit()?;
                Store::Redb(db)
            }
            Self::Lmdb => {
                // SAFETY: this is a private temporary directory. No other handle
                // can modify the memory-mapped database outside these transactions.
                let db = unsafe {
                    heed::EnvOpenOptions::new()
                        .map_size(256 * 1024 * 1024)
                        .open(dir)?
                };
                let mut tx = db.write_txn()?;
                let table = db.create_database(&mut tx, None)?;
                tx.commit()?;
                Store::Lmdb(db, table)
            }
        })
    }
}

impl Store {
    fn write(&mut self, data: &Rows) -> Result<()> {
        match self {
            Self::Sqlite(db) => {
                let tx = db.transaction()?;
                {
                    let mut stmt = tx.prepare_cached("INSERT OR REPLACE INTO adj VALUES(?1,?2)")?;
                    for (k, v) in data {
                        stmt.execute(params![k.as_slice(), v])?;
                    }
                }
                tx.commit()?;
            }
            Self::Redb(db) => {
                let mut tx = db.begin_write()?;
                tx.set_durability(redb::Durability::Immediate)?;
                {
                    let mut table = tx.open_table(TABLE)?;
                    for (k, v) in data {
                        table.insert(k.as_slice(), v.as_slice())?;
                    }
                }
                tx.commit()?;
            }
            Self::Lmdb(db, table) => {
                let mut tx = db.write_txn()?;
                for (k, v) in data {
                    table.put(&mut tx, k, v)?;
                }
                tx.commit()?;
            }
        }
        Ok(())
    }

    fn verify(&mut self, expected: &[(&Key, &[u8])]) -> Result<()> {
        match self {
            Self::Sqlite(db) => {
                let tx = db.transaction()?;
                {
                    let mut query = tx.prepare_cached("SELECT v FROM adj WHERE k=?1")?;
                    for &(k, v) in expected {
                        let same = query
                            .query_row([k.as_slice()], |r| Ok(r.get_ref(0)?.as_blob()? == v))?;
                        if !same {
                            return Err("unexpected SQLite row".into());
                        }
                    }
                }
                tx.commit()?;
            }
            Self::Redb(db) => {
                let tx = db.begin_read()?;
                let table = tx.open_table(TABLE)?;
                for &(k, v) in expected {
                    if table.get(k.as_slice())?.is_none_or(|row| row.value() != v) {
                        return Err("unexpected redb row".into());
                    }
                }
            }
            Self::Lmdb(db, table) => {
                let tx = db.read_txn()?;
                for &(k, v) in expected {
                    if table.get(&tx, k)? != Some(v) {
                        return Err("unexpected LMDB row".into());
                    }
                }
            }
        }
        Ok(())
    }
}

fn shuffled(data: &Rows) -> Vec<(&Key, &[u8])> {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut values: Vec<_> = data.iter().map(|(k, v)| (k, v.as_slice())).collect();
    values.sort_by_cached_key(|(k, _)| {
        let mut h = DefaultHasher::new();
        k.hash(&mut h);
        h.finish()
    });
    values
}

// Input must be a static snapshot. Copy WAL as well, so SQLite's shared
// memory sidecar can only be recreated or updated in the temporary directory.
fn snapshot(path: &Path) -> Result<Rows> {
    let dir = tempfile::tempdir()?;
    let copy = dir.path().join("index.db");
    std::fs::copy(path, &copy)?;
    let mut wal = path.as_os_str().to_owned();
    wal.push("-wal");
    if Path::new(&wal).try_exists()? {
        std::fs::copy(wal, dir.path().join("index.db-wal"))?;
    }
    let conn = Connection::open_with_flags(copy, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    lists(&conn)
}

fn main() -> Result<()> {
    let source = std::env::args_os()
        .nth(1)
        .ok_or("Pass a quiescent CodeWaymark index.db snapshot")?;
    let data = snapshot(Path::new(&source))?;
    let keys = shuffled(&data);
    if keys.is_empty() {
        return Err("The index has no edges".into());
    }
    let bytes: usize = data.values().map(Vec::len).sum();
    let sample = &keys[..64.min(keys.len())];
    let mut patch = Rows::new();
    for &(k, v) in sample {
        let mut edited = v.to_vec();
        edited[8] ^= 0x40; // synthetic edge-ID change, same value length
        patch.insert(*k, edited);
    }
    let edited = shuffled(&patch);
    let mut timings: [Vec<[Duration; 4]>; 3] = Default::default();
    println!(
        "edges={} keys={} payload_bytes={} sample={}",
        bytes / 32,
        keys.len(),
        bytes,
        sample.len()
    );
    println!("round engine write_all_ms read_all_ms read_sample_ms update_sample_ms");
    let exe = std::env::current_exe()?;
    for round in 0..9 {
        for offset in 0..ENGINES.len() {
            let i = (round + offset) % ENGINES.len();
            let engine = ENGINES[i];
            let dir = tempfile::tempdir_in(exe.parent().unwrap())?;
            let mut store = engine.open(dir.path())?;
            let start = Instant::now();
            store.write(&data)?;
            let write = start.elapsed();
            drop(store);
            let mut store = engine.open(dir.path())?;
            store.verify(&keys)?; // check persistence and warm the cache
            let start = Instant::now();
            store.verify(&keys)?;
            let read = start.elapsed();
            let start = Instant::now();
            store.verify(sample)?;
            let lookup = start.elapsed();
            let start = Instant::now();
            store.write(&patch)?;
            let update = start.elapsed();
            store.verify(&edited)?;
            timings[i].push([write, read, lookup, update]);
            print!("{} {engine:?}", round + 1);
            for t in [write, read, lookup, update] {
                print!(" {:.4}", t.as_secs_f64() * 1000.0);
            }
            println!();
        }
    }
    for (engine, mut results) in ENGINES.into_iter().zip(timings) {
        print!("median {engine:?}");
        for i in 0..4 {
            results.sort_unstable_by_key(|r| r[i]);
            print!(
                " {:.4}",
                results[results.len() / 2][i].as_secs_f64() * 1000.0
            );
        }
        println!();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_includes_uncheckpointed_rows_and_does_not_change_input() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("source.db");
        let wal = dir.path().join("source.db-wal");
        let conn = Connection::open(&path)?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL; CREATE TABLE edges(id,source,target);
            PRAGMA wal_checkpoint(TRUNCATE); INSERT INTO edges VALUES(1,8,9)",
        )?;
        let original = [std::fs::read(&path)?, std::fs::read(&wal)?];
        assert_eq!(snapshot(&path)?, lists(&conn)?);
        assert_eq!(original, [std::fs::read(&path)?, std::fs::read(&wal)?]);
        Ok(())
    }

    #[test]
    fn both_directions_preserve_parallel_and_self_edges_after_reopen() -> Result<()> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(
            "CREATE TABLE edges(id,source,target);
            INSERT INTO edges VALUES(3,8,8),(2,8,9),(1,8,9)",
        )?;
        let rows = lists(&conn)?;
        assert_eq!(rows.len(), 3);
        let edges = |direction, id| {
            let (pairs, rest) = rows[&key(direction, id)].as_chunks::<16>();
            assert!(rest.is_empty());
            pairs
                .iter()
                .map(|p| {
                    (
                        i64::from_be_bytes(p[..8].try_into().unwrap()),
                        i64::from_be_bytes(p[8..].try_into().unwrap()),
                    )
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(edges(0, 8), [(8, 3), (9, 1), (9, 2)]);
        assert_eq!(edges(1, 8), [(8, 3)]);
        assert_eq!(edges(1, 9), [(8, 1), (8, 2)]);
        for backend in ENGINES {
            let temp = tempfile::tempdir()?;
            let mut store = backend.open(temp.path())?;
            store.write(&rows)?;
            drop(store);
            let mut store = backend.open(temp.path())?;
            let keys = shuffled(&rows);
            store.verify(&keys)?;
            let changed = BTreeMap::from([(key(0, 8), vec![1; 16])]);
            store.write(&changed)?;
            assert!(store.verify(&keys).is_err());
            store.write(&rows)?;
            store.verify(&keys)?;
        }
        Ok(())
    }
}
