//! The per-root [SQLite](https://sqlite.org) DB (docs/DECISIONS.md D4,
//! docs/specs/index.md §1). It caches each indexed note's content and stat,
//! so a process can hydrate its in-memory index without opening unchanged
//! files. The DB is a disposable cache: correctness never depends on it.
//! An [FTS5](https://sqlite.org/fts5.html) table `fts` mirrors each row's
//! content for [`IndexDb::search`]; its rowid is the `files` row id. `fts`
//! is populated lazily on the first search via [`IndexDb::ensure_fts`] in
//! resumable short transactions, then maintained inline by [`IndexDb::apply`].
//!
//! Only the reconciler (see [`crate::lock`]) calls [`IndexDb::apply`] or
//! [`IndexDb::ensure_fts`]. Every write is one `BEGIN IMMEDIATE` transaction,
//! because a deferred read-then-write transaction gets `SQLITE_BUSY` at once
//! and ignores `busy_timeout`.

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use mdroots_core::{Cancel, Error, ErrorKind};
use rusqlite::{Connection, ErrorCode, OptionalExtension, TransactionBehavior, params};

/// Schema version; also part of the DB file name, so binaries with
/// different schemas never share a file.
pub const SCHEMA: u32 = 3;

/// How long a connection waits for a lock another process holds.
const BUSY_TIMEOUT: Duration = Duration::from_secs(2);

/// `change_log` keeps this many newest entries. Nothing reads the log yet:
/// peers re-stat every row on each sync.
const CHANGE_LOG_KEEP: i64 = 10_000;

/// Rows per [`IndexDb::ensure_fts`] transaction.
const FTS_CHUNK_ROWS: usize = 200;
/// Time budget per [`IndexDb::ensure_fts`] transaction.
const FTS_CHUNK_TIME: Duration = Duration::from_millis(50);

/// Chunk size for `WHERE path IN (?, ...)` lookups (safely under SQLite's
/// variable limit).
const PATH_LOOKUP_CHUNK: usize = 500;

const SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS files(
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    path TEXT UNIQUE NOT NULL,
    ino INTEGER,
    ctime_ns INTEGER,
    mtime_ns INTEGER,
    size INTEGER,
    content BLOB NOT NULL,
    indexed_at INTEGER
);
CREATE TABLE IF NOT EXISTS change_log(
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    path TEXT,
    kind TEXT
);
CREATE TABLE IF NOT EXISTS meta(
    key TEXT PRIMARY KEY,
    value TEXT
);
CREATE VIRTUAL TABLE IF NOT EXISTS fts USING fts5(
    path UNINDEXED,
    body,
    tokenize = 'unicode61 remove_diacritics 2'
);
";

/// One cached file: its root-relative path, the stat it was read with and
/// its bytes.
#[derive(Debug, Clone, PartialEq)]
pub struct FileRow {
    pub path: String,
    pub ino: u64,
    pub ctime_ns: i64,
    pub mtime_ns: i64,
    pub size: u64,
    pub content: Arc<[u8]>,
}

/// One write for [`IndexDb::apply`].
#[derive(Debug, Clone, PartialEq)]
pub enum Change {
    /// Insert or replace the row with this path.
    Upsert(FileRow),
    /// Delete the row with this root-relative path.
    Remove(String),
    /// Update only the stat columns of an existing row (same content, e.g.
    /// after `touch`); no `change_log` entry, so peers do not re-read it.
    /// A missing row is left alone.
    Stat(FileRow),
}

/// A connection to one root's DB.
#[derive(Debug)]
pub struct IndexDb {
    conn: Connection,
}

/// Map a SQLite error: corruption is [`ErrorKind::Corrupt`] (the caller
/// rebuilds), everything else [`ErrorKind::Io`] with the message kept.
pub(crate) fn sql_err(e: rusqlite::Error) -> Error {
    let corrupt = matches!(
        e.sqlite_error_code(),
        Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase)
    );
    let kind = if corrupt {
        ErrorKind::Corrupt
    } else {
        ErrorKind::Io
    };
    Error::new(kind, e.to_string())
}

/// 16 hex digits, different per DB creation: std's per-process random hash
/// keys over the time and pid.
pub(crate) fn new_generation() -> String {
    let mut h = RandomState::new().build_hasher();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    h.write_u128(now.as_nanos());
    h.write_u32(std::process::id());
    format!("{:016x}", h.finish())
}

/// Set `busy_timeout`, then switch `conn` to WAL if it is not already.
///
/// The switch upgrades a read lock, which SQLite fails with `SQLITE_BUSY` at
/// once, without calling the busy handler. Processes that start together on a
/// new file all try it, so retry for as long as `busy_timeout` would wait.
pub(crate) fn enter_wal(conn: &Connection) -> rusqlite::Result<()> {
    conn.busy_timeout(BUSY_TIMEOUT)?;
    let attempt = || -> rusqlite::Result<()> {
        let mode: String = conn.query_row("PRAGMA journal_mode", [], |r| r.get(0))?;
        if !mode.eq_ignore_ascii_case("wal") {
            conn.query_row("PRAGMA journal_mode=WAL", [], |r| r.get::<_, String>(0))?;
        }
        Ok(())
    };
    let deadline = Instant::now() + BUSY_TIMEOUT;
    let mut pause = Duration::from_millis(1);
    loop {
        match attempt() {
            Err(e) if e.sqlite_error_code() == Some(ErrorCode::DatabaseBusy) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(e);
                }
                std::thread::sleep(pause.min(remaining));
                pause = (pause * 2).min(Duration::from_millis(50));
            }
            done => return done,
        }
    }
}

fn now_ms() -> i64 {
    let d = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    i64::try_from(d.as_millis()).unwrap_or(i64::MAX)
}

impl IndexDb {
    /// Open or create the DB at `path` (creating its parent dir, 0700), set
    /// WAL, `synchronous=NORMAL`, `busy_timeout` 2 s and foreign keys, and
    /// create the schema in one `BEGIN IMMEDIATE` transaction.
    ///
    /// A DB of another schema version is [`ErrorKind::Corrupt`].
    pub fn open(path: &Path) -> Result<IndexDb, Error> {
        IndexDb::open_with_generation(path, &new_generation())
    }

    /// [`IndexDb::open`], with `generation` as `meta.generation` if the DB
    /// is created now (an existing DB keeps its own).
    pub fn open_with_generation(path: &Path, generation: &str) -> Result<IndexDb, Error> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            crate::create_private_dir(parent)?;
        }
        let conn = Connection::open(path).map_err(sql_err)?;
        IndexDb::init(conn, generation)
    }

    /// An empty DB in memory, never shared: the stand-in a peer serves from
    /// while the root's DB file is corrupt and not yet rebuilt.
    pub fn open_in_memory() -> Result<IndexDb, Error> {
        let conn = Connection::open_in_memory().map_err(sql_err)?;
        IndexDb::init(conn, &new_generation())
    }

    /// Build a new generation file for a corrupt DB: `<dir>/<stem>-<gen8>.db`
    /// where `gen8` is the first 8 hex digits of its new `meta.generation`.
    /// Returns the DB and its file name. The old file is left alone (it may
    /// still be open elsewhere); GC deletes it once nobody holds the root.
    pub fn open_new_generation(dir: &Path, stem: &str) -> Result<(IndexDb, String), Error> {
        let generation = new_generation();
        let name = format!("{stem}-{}.db", &generation[..8]);
        let db = IndexDb::open_with_generation(&dir.join(&name), &generation)?;
        Ok((db, name))
    }

    /// `PRAGMA quick_check`; anything but `ok` is [`ErrorKind::Corrupt`].
    pub fn quick_check(&self) -> Result<(), Error> {
        let mut st = self.conn.prepare("PRAGMA quick_check").map_err(sql_err)?;
        let lines = st
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(sql_err)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(sql_err)?;
        match lines.as_slice() {
            [ok] if ok == "ok" => Ok(()),
            _ => Err(Error::new(
                ErrorKind::Corrupt,
                format!("quick_check: {}", lines.join("; ")),
            )),
        }
    }

    fn init(mut conn: Connection, generation: &str) -> Result<IndexDb, Error> {
        enter_wal(&conn).map_err(sql_err)?;
        conn.execute_batch(
            "PRAGMA synchronous=NORMAL;
             PRAGMA foreign_keys=ON;
             PRAGMA temp_store=MEMORY;
             PRAGMA cache_size=-8192;",
        )
        .map_err(sql_err)?;
        // Fast path for an already-initialised DB: verify schema read-only
        // without acquiring a write lock (so peers never contend with an
        // in-progress reconciler write or FTS fill).
        match conn
            .query_row("SELECT value FROM meta WHERE key = 'schema'", [], |r| {
                r.get::<_, String>(0)
            })
            .optional()
        {
            Ok(Some(schema)) if schema == SCHEMA.to_string() => return Ok(IndexDb { conn }),
            Ok(Some(schema)) => {
                return Err(Error::new(ErrorKind::Corrupt, format!("schema {schema}")));
            }
            Err(e)
                if matches!(
                    e.sqlite_error_code(),
                    Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase)
                ) =>
            {
                return Err(sql_err(e));
            }
            Ok(None) | Err(_) => {}
        }
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql_err)?;
        tx.execute_batch(SCHEMA_SQL).map_err(sql_err)?;
        tx.execute(
            "INSERT OR IGNORE INTO meta(key, value)
             VALUES ('schema', ?1), ('generation', ?2), ('fts_complete', '0'), ('fts_last_id', '0')",
            params![SCHEMA.to_string(), generation],
        )
        .map_err(sql_err)?;
        let schema: Option<String> = tx
            .query_row("SELECT value FROM meta WHERE key = 'schema'", [], |r| {
                r.get(0)
            })
            .map_err(sql_err)?;
        tx.commit().map_err(sql_err)?;
        let schema = schema.unwrap_or_default();
        if schema != SCHEMA.to_string() {
            return Err(Error::new(ErrorKind::Corrupt, format!("schema {schema}")));
        }
        Ok(IndexDb { conn })
    }

    /// `meta.generation`: changes only when the DB is rebuilt.
    pub fn generation(&self) -> Result<String, Error> {
        self.conn
            .query_row("SELECT value FROM meta WHERE key = 'generation'", [], |r| {
                r.get(0)
            })
            .map_err(sql_err)
    }

    /// `PRAGMA data_version`: changes when another connection commits.
    pub fn data_version(&self) -> Result<i64, Error> {
        self.conn
            .query_row("PRAGMA data_version", [], |r| r.get(0))
            .map_err(sql_err)
    }

    /// Every `files` row, sorted by path.
    pub fn rows(&self) -> Result<Vec<FileRow>, Error> {
        let mut st = self
            .conn
            .prepare_cached(
                "SELECT path, ino, ctime_ns, mtime_ns, size, content FROM files ORDER BY path",
            )
            .map_err(sql_err)?;
        let rows = st.query_map([], row_from_sql).map_err(sql_err)?;
        rows.collect::<Result<_, _>>().map_err(sql_err)
    }

    /// The `files` rows whose `path` is in `paths`, sorted by path (matching
    /// [`rows`](Self::rows)). Missing paths are omitted; duplicates in
    /// `paths` return at most one row.
    pub fn rows_for_paths(&self, paths: &[String]) -> Result<Vec<FileRow>, Error> {
        let mut unique: Vec<&str> = paths.iter().map(String::as_str).collect();
        unique.sort_unstable();
        unique.dedup();
        if unique.len() == 1 {
            let mut st = self
                .conn
                .prepare_cached(
                    "SELECT path, ino, ctime_ns, mtime_ns, size, content FROM files WHERE path = ?1",
                )
                .map_err(sql_err)?;
            let row = st
                .query_row([unique[0]], row_from_sql)
                .optional()
                .map_err(sql_err)?;
            return Ok(row.into_iter().collect());
        }
        let mut out = Vec::with_capacity(unique.len());
        for chunk in unique.chunks(PATH_LOOKUP_CHUNK) {
            let mut sql = String::from(
                "SELECT path, ino, ctime_ns, mtime_ns, size, content FROM files WHERE path IN (?",
            );
            sql.extend(std::iter::repeat_n(",?", chunk.len() - 1));
            sql.push(')');
            let mut st = self.conn.prepare(&sql).map_err(sql_err)?;
            let rows = st
                .query_map(
                    rusqlite::params_from_iter(chunk.iter().copied()),
                    row_from_sql,
                )
                .map_err(sql_err)?;
            for r in rows {
                out.push(r.map_err(sql_err)?);
            }
        }
        out.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(out)
    }

    /// Apply `changes` in one `BEGIN IMMEDIATE` transaction, logging each
    /// effective change to `change_log` (`add`: new row, `mod`: replaced
    /// row, `del`: deleted row; removing a missing row logs nothing), then
    /// trim `change_log` to its newest 10,000 entries.
    ///
    /// FTS5 maintenance depends on `meta.fts_complete` / `meta.fts_last_id`:
    /// - `fts_complete == "1"`: maintain `fts` inline for every upsert/remove.
    /// - `fts_complete == "0"` and `fts_last_id == 0`: skip `fts` writes.
    /// - `fts_complete == "0"` and `fts_last_id > 0`: maintain `fts` only for
    ///   rows with `id <= fts_last_id`; rows with `id > fts_last_id` will be
    ///   indexed when [`IndexDb::ensure_fts`] resumes.
    pub fn apply(&mut self, changes: &[Change]) -> Result<(), Error> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql_err)?;
        {
            let (fts_complete, fts_last_id) = read_fts_state(&tx)?;
            let maintain_fts = fts_complete || fts_last_id > 0;
            let mut id_of = tx
                .prepare_cached("SELECT id FROM files WHERE path = ?1")
                .map_err(sql_err)?;
            let mut fts_del = tx
                .prepare_cached("DELETE FROM fts WHERE rowid = ?1")
                .map_err(sql_err)?;
            let mut fts_add = tx
                .prepare_cached("INSERT INTO fts(rowid, path, body) VALUES (?1, ?2, ?3)")
                .map_err(sql_err)?;
            let mut upsert = tx
                .prepare_cached(
                    "INSERT INTO files(path, ino, ctime_ns, mtime_ns, size, content, indexed_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                     ON CONFLICT(path) DO UPDATE SET
                       ino = excluded.ino, ctime_ns = excluded.ctime_ns,
                       mtime_ns = excluded.mtime_ns, size = excluded.size,
                       content = excluded.content, indexed_at = excluded.indexed_at",
                )
                .map_err(sql_err)?;
            let mut remove = tx
                .prepare_cached("DELETE FROM files WHERE path = ?1")
                .map_err(sql_err)?;
            let mut stat = tx
                .prepare_cached(
                    "UPDATE files SET ino = ?2, ctime_ns = ?3, mtime_ns = ?4, size = ?5,
                       indexed_at = ?6 WHERE path = ?1",
                )
                .map_err(sql_err)?;
            let mut log = tx
                .prepare_cached("INSERT INTO change_log(path, kind) VALUES (?1, ?2)")
                .map_err(sql_err)?;
            let now = now_ms();
            for c in changes {
                match c {
                    Change::Upsert(f) => {
                        let had: Option<i64> = id_of
                            .query_row([&f.path], |r| r.get(0))
                            .optional()
                            .map_err(sql_err)?;
                        upsert
                            .execute(params![
                                f.path,
                                f.ino as i64,
                                f.ctime_ns,
                                f.mtime_ns,
                                f.size as i64,
                                &f.content[..],
                                now
                            ])
                            .map_err(sql_err)?;
                        if maintain_fts {
                            // The id survives ON CONFLICT DO UPDATE.
                            let id: i64 = match had {
                                Some(id) => id,
                                None => {
                                    id_of.query_row([&f.path], |r| r.get(0)).map_err(sql_err)?
                                }
                            };
                            if fts_complete || id <= fts_last_id {
                                fts_del.execute([id]).map_err(sql_err)?;
                                let body = String::from_utf8_lossy(&f.content);
                                fts_add
                                    .execute(params![id, f.path, body.as_ref()])
                                    .map_err(sql_err)?;
                            }
                        }
                        let kind = if had.is_some() { "mod" } else { "add" };
                        log.execute(params![f.path, kind]).map_err(sql_err)?;
                    }
                    Change::Stat(f) => {
                        stat.execute(params![
                            f.path,
                            f.ino as i64,
                            f.ctime_ns,
                            f.mtime_ns,
                            f.size as i64,
                            now
                        ])
                        .map_err(sql_err)?;
                    }
                    Change::Remove(p) => {
                        if maintain_fts {
                            let id: Option<i64> = id_of
                                .query_row([p], |r| r.get(0))
                                .optional()
                                .map_err(sql_err)?;
                            if let Some(id) = id.filter(|&id| fts_complete || id <= fts_last_id) {
                                fts_del.execute([id]).map_err(sql_err)?;
                            }
                        }
                        if remove.execute([p]).map_err(sql_err)? > 0 {
                            log.execute(params![p, "del"]).map_err(sql_err)?;
                        }
                    }
                }
            }
            tx.execute(
                "DELETE FROM change_log WHERE seq <= (SELECT MAX(seq) FROM change_log) - ?1",
                [CHANGE_LOG_KEEP],
            )
            .map_err(sql_err)?;
        }
        tx.commit().map_err(sql_err)
    }

    /// Whether the `fts` table has caught up to every row in `files`.
    pub fn fts_complete(&self) -> Result<bool, Error> {
        Ok(read_fts_state(&self.conn)?.0)
    }

    /// Highest `files.id` indexed into `fts` so far (`0` before the first
    /// fill chunk).
    pub fn fts_last_id(&self) -> Result<i64, Error> {
        Ok(read_fts_state(&self.conn)?.1)
    }

    /// Lazily populate `fts` in resumable short transactions (at most 200
    /// rows or 50 ms each), checking `cancel` between transactions.
    ///
    /// Returns `Ok(())` once `fts_complete == "1"` (a no-op if already
    /// complete), or `Err(Cancelled)` if cancelled mid-fill (committed
    /// chunks remain and the next call resumes from `fts_last_id`).
    pub fn ensure_fts(&mut self, cancel: &Cancel) -> Result<(), Error> {
        if self.fts_complete()? {
            return Ok(());
        }
        loop {
            cancel.check()?;
            if self.ensure_fts_chunk(FTS_CHUNK_ROWS, FTS_CHUNK_TIME)? {
                return Ok(());
            }
        }
    }

    /// Run at most one `BEGIN IMMEDIATE` chunk of [`IndexDb::ensure_fts`],
    /// indexing up to `max_rows` rows or until `max_time` elapses (always
    /// making progress on at least one row when rows remain). Returns `true`
    /// once `fts_complete` is `"1"`.
    pub fn ensure_fts_chunk(&mut self, max_rows: usize, max_time: Duration) -> Result<bool, Error> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql_err)?;
        let (complete, mut last_id) = read_fts_state(&tx)?;
        if complete {
            tx.commit().map_err(sql_err)?;
            return Ok(true);
        }
        let max_rows = max_rows.max(1);
        let limit = i64::try_from(max_rows.saturating_add(1)).unwrap_or(i64::MAX);
        let started = Instant::now();
        let mut done = true;
        {
            let mut select = tx
                .prepare_cached(
                    "SELECT id, path, content FROM files WHERE id > ?1 ORDER BY id ASC LIMIT ?2",
                )
                .map_err(sql_err)?;
            let mut fts_add = tx
                .prepare_cached("INSERT INTO fts(rowid, path, body) VALUES (?1, ?2, ?3)")
                .map_err(sql_err)?;
            let mut rows = select.query(params![last_id, limit]).map_err(sql_err)?;
            let mut count = 0usize;
            while let Some(r) = rows.next().map_err(sql_err)? {
                if count >= max_rows || (count > 0 && started.elapsed() >= max_time) {
                    done = false;
                    break;
                }
                let id: i64 = r.get(0).map_err(sql_err)?;
                let path = r
                    .get_ref(1)
                    .map_err(sql_err)?
                    .as_str()
                    .map_err(|e| Error::new(ErrorKind::Io, e.to_string()))?;
                let content = r
                    .get_ref(2)
                    .map_err(sql_err)?
                    .as_blob()
                    .map_err(|e| Error::new(ErrorKind::Io, e.to_string()))?;
                let body = String::from_utf8_lossy(content);
                fts_add
                    .execute(params![id, path, body.as_ref()])
                    .map_err(sql_err)?;
                last_id = id;
                count += 1;
            }
        }
        tx.execute(
            "INSERT OR REPLACE INTO meta(key, value) VALUES ('fts_last_id', ?1)",
            [last_id.to_string()],
        )
        .map_err(sql_err)?;
        if done {
            tx.execute(
                "INSERT OR REPLACE INTO meta(key, value) VALUES ('fts_complete', '1')",
                [],
            )
            .map_err(sql_err)?;
        }
        tx.commit().map_err(sql_err)?;
        Ok(done)
    }

    /// Full-text search over the cached contents: up to `limit` notes as
    /// `(path, snippet)`, best first (bm25, then path). The snippet is
    /// FTS5's `snippet()` of about 12 tokens, unmarked, raw (it may span
    /// lines).
    ///
    /// `query` is plain text, never FTS5 syntax: it is split on whitespace,
    /// terms without a letter or digit are dropped, each remaining term is
    /// quoted (so `AND`, `NEAR(`, `-x` or `"` match as text), all terms must
    /// match, and the last one also matches as a prefix. A query without
    /// terms finds nothing.
    pub fn search(&self, query: &str, limit: usize) -> Result<Vec<(String, String)>, Error> {
        let Some(q) = fts_query(query) else {
            return Ok(Vec::new());
        };
        let mut st = self
            .conn
            .prepare_cached(
                "SELECT path, snippet(fts, 1, '', '', '…', 12) FROM fts
                 WHERE fts MATCH ?1 ORDER BY bm25(fts), path LIMIT ?2",
            )
            .map_err(sql_err)?;
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let rows = st
            .query_map(params![q, limit], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(sql_err)?;
        rows.collect::<Result<_, _>>().map_err(sql_err)
    }

    /// Path-only full-text search over the cached contents: up to `limit`
    /// matching root-relative paths, unordered (skips `snippet()`, `bm25()`,
    /// and `ORDER BY`). Same plain-text query rules as [`IndexDb::search`].
    pub fn search_paths(&self, query: &str, limit: usize) -> Result<Vec<String>, Error> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let Some(q) = fts_query(query) else {
            return Ok(Vec::new());
        };
        let mut st = self
            .conn
            .prepare_cached("SELECT path FROM fts WHERE fts MATCH ?1 LIMIT ?2")
            .map_err(sql_err)?;
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let rows = st
            .query_map(params![q, limit], |r| r.get(0))
            .map_err(sql_err)?;
        rows.collect::<Result<_, _>>().map_err(sql_err)
    }
}

/// Read `(fts_complete, fts_last_id)` from `meta`.
fn read_fts_state(conn: &Connection) -> Result<(bool, i64), Error> {
    let complete = conn
        .query_row(
            "SELECT value FROM meta WHERE key = 'fts_complete'",
            [],
            |r| r.get::<_, String>(0),
        )
        .optional()
        .map_err(sql_err)?
        .is_some_and(|v| v == "1");
    let last_id = conn
        .query_row(
            "SELECT value FROM meta WHERE key = 'fts_last_id'",
            [],
            |r| r.get::<_, String>(0),
        )
        .optional()
        .map_err(sql_err)?
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(0);
    Ok((complete, last_id))
}

fn row_from_sql(r: &rusqlite::Row<'_>) -> rusqlite::Result<FileRow> {
    // Stored as SQLite's signed 64-bit integers; bit-cast back.
    Ok(FileRow {
        path: r.get(0)?,
        ino: r.get::<_, i64>(1)? as u64,
        ctime_ns: r.get(2)?,
        mtime_ns: r.get(3)?,
        size: r.get::<_, i64>(4)? as u64,
        content: Arc::from(r.get::<_, Vec<u8>>(5)?),
    })
}

/// The FTS5 query for the plain-text `query` (see [`IndexDb::search`]);
/// `None` without terms.
fn fts_query(query: &str) -> Option<String> {
    let terms: Vec<String> = query
        .split_whitespace()
        .filter(|t| t.chars().any(char::is_alphanumeric))
        .map(|t| format!("\"{}\"", t.replace('"', "\"\"")))
        .collect();
    if terms.is_empty() {
        return None;
    }
    Some(terms.join(" AND ") + "*")
}
