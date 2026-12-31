//! The per-root [SQLite](https://sqlite.org) DB, in tempdirs.

use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use mdroots_core::{Cancel, ErrorKind};
use mdroots_index::db::{Change, FileRow, IndexDb};

fn row(path: &str, body: &str) -> FileRow {
    FileRow {
        path: path.into(),
        ino: u64::MAX - 1,
        ctime_ns: 1_700_000_000_000_000_001,
        mtime_ns: -5,
        size: body.len() as u64,
        content: Arc::from(body.as_bytes()),
    }
}

fn change_log(db: &Path) -> Vec<(String, String)> {
    let c = rusqlite::Connection::open(db).unwrap();
    let mut st = c
        .prepare("SELECT path, kind FROM change_log ORDER BY seq")
        .unwrap();
    st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn kinds(v: &[(&str, &str)]) -> Vec<(String, String)> {
    v.iter()
        .map(|(p, k)| (p.to_string(), k.to_string()))
        .collect()
}

#[test]
fn two_connections_share_generation() {
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path().join("roots/r.v3.db"); // parent not yet created
    let a = IndexDb::open(&p).unwrap();
    let b = IndexDb::open(&p).unwrap();
    let g = a.generation().unwrap();
    assert_eq!(g.len(), 16);
    assert!(g.chars().all(|c| c.is_ascii_hexdigit()));
    assert_eq!(b.generation().unwrap(), g);
    drop((a, b));
    assert_eq!(IndexDb::open(&p).unwrap().generation().unwrap(), g);
    let other = IndexDb::open(&tmp.path().join("other.db")).unwrap();
    assert_ne!(other.generation().unwrap(), g);
}

#[test]
fn apply_upsert_remove_upsert() {
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path().join("r.db");
    let mut db = IndexDb::open(&p).unwrap();
    db.apply(&[
        Change::Upsert(row("b.md", "bee")),
        Change::Upsert(row("a.md", "ay")),
    ])
    .unwrap();
    assert_eq!(
        db.rows().unwrap(),
        vec![row("a.md", "ay"), row("b.md", "bee")]
    );

    db.apply(&[
        Change::Upsert(row("a.md", "ay2")),
        Change::Remove("b.md".into()),
        Change::Remove("missing.md".into()),
    ])
    .unwrap();
    assert_eq!(db.rows().unwrap(), vec![row("a.md", "ay2")]);

    db.apply(&[Change::Upsert(row("b.md", "again"))]).unwrap();
    assert_eq!(
        db.rows().unwrap(),
        vec![row("a.md", "ay2"), row("b.md", "again")]
    );
    assert_eq!(
        change_log(&p),
        kinds(&[
            ("b.md", "add"),
            ("a.md", "add"),
            ("a.md", "mod"),
            ("b.md", "del"),
            ("b.md", "add"),
        ])
    );
}

#[test]
fn data_version_changes_for_other_connection() {
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path().join("r.db");
    let mut writer = IndexDb::open(&p).unwrap();
    let reader = IndexDb::open(&p).unwrap();
    let before = reader.data_version().unwrap();
    assert_eq!(reader.data_version().unwrap(), before);
    writer.apply(&[Change::Upsert(row("a.md", "x"))]).unwrap();
    assert_ne!(reader.data_version().unwrap(), before);
    assert_eq!(reader.rows().unwrap(), vec![row("a.md", "x")]);
}

/// Cold processes race to switch a new file to WAL. SQLite fails that lock
/// upgrade with `SQLITE_BUSY` without calling `busy_timeout`, so open retries.
#[test]
fn open_waits_for_a_writer_before_switching_to_wal() {
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path().join("r.db");
    let holder = rusqlite::Connection::open(&p).unwrap();
    holder.execute_batch("BEGIN IMMEDIATE").unwrap();
    let release = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(200));
        holder.execute_batch("COMMIT").unwrap();
    });
    IndexDb::open(&p).unwrap();
    release.join().unwrap();
    let check = rusqlite::Connection::open(&p).unwrap();
    let mode: String = check
        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .unwrap();
    assert!(mode.eq_ignore_ascii_case("wal"), "journal_mode={mode}");
}

#[test]
fn schema_mismatch_is_corrupt() {
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path().join("r.db");
    drop(IndexDb::open(&p).unwrap());
    let c = rusqlite::Connection::open(&p).unwrap();
    c.execute("UPDATE meta SET value = '99' WHERE key = 'schema'", [])
        .unwrap();
    drop(c);
    let e = IndexDb::open(&p).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::Corrupt);
    assert_eq!(e.message(), "schema 99");
}

#[test]
fn not_a_database_is_corrupt() {
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path().join("r.db");
    std::fs::write(&p, vec![b'x'; 4096]).unwrap();
    let e = IndexDb::open(&p).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::Corrupt, "{e}");
}

#[test]
fn thousand_rows_under_a_second() {
    let tmp = tempfile::tempdir().unwrap();
    let mut db = IndexDb::open(&tmp.path().join("r.db")).unwrap();
    let body = "# Title\n\nSome text with a [[link]].\n".repeat(20);
    let changes: Vec<Change> = (0..1000)
        .map(|i| Change::Upsert(row(&format!("n/{i:04}.md"), &body)))
        .collect();
    let t = Instant::now();
    db.apply(&changes).unwrap();
    let took = t.elapsed();
    assert!(took.as_secs_f64() < 1.0, "{took:?}");
    assert_eq!(db.rows().unwrap().len(), 1000);
}

#[test]
fn stat_change_updates_stat_columns_without_a_change_log_entry() {
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path().join("r.db");
    let mut db = IndexDb::open(&p).unwrap();
    db.apply(&[Change::Upsert(row("a.md", "ay"))]).unwrap();
    let mut touched = row("a.md", "ignored: content is not written");
    touched.ino = 7;
    touched.ctime_ns = 42;
    touched.mtime_ns = 43;
    touched.size = 2;
    db.apply(&[Change::Stat(touched), Change::Stat(row("missing.md", ""))])
        .unwrap();
    let rows = db.rows().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        (rows[0].ino, rows[0].ctime_ns, rows[0].mtime_ns),
        (7, 42, 43)
    );
    assert_eq!(&rows[0].content[..], b"ay");
    assert_eq!(change_log(&p), kinds(&[("a.md", "add")]));
}

fn paths(db: &IndexDb, q: &str) -> Vec<String> {
    db.search(q, 10)
        .unwrap()
        .into_iter()
        .map(|(p, _)| p)
        .collect()
}

#[test]
fn search_follows_upserts_and_removes() {
    let tmp = tempfile::tempdir().unwrap();
    let mut db = IndexDb::open(&tmp.path().join("r.db")).unwrap();
    db.apply(&[
        Change::Upsert(row("a.md", "alpha beta")),
        Change::Upsert(row("b.md", "gamma")),
    ])
    .unwrap();
    // FTS is lazy: untouched until ensure_fts runs.
    assert!(!db.fts_complete().unwrap());
    assert_eq!(db.fts_last_id().unwrap(), 0);
    assert!(paths(&db, "alpha").is_empty());
    db.ensure_fts(&Cancel::new()).unwrap();
    assert!(db.fts_complete().unwrap());
    assert_eq!(paths(&db, "alpha"), ["a.md"]);
    db.apply(&[
        Change::Upsert(row("a.md", "delta")),
        Change::Remove("b.md".into()),
    ])
    .unwrap();
    assert!(paths(&db, "alpha").is_empty());
    assert!(paths(&db, "gamma").is_empty());
    assert_eq!(paths(&db, "delta"), ["a.md"]);
    // A stat-only change leaves the text alone.
    db.apply(&[Change::Stat(row("a.md", "ignored"))]).unwrap();
    assert_eq!(paths(&db, "delta"), ["a.md"]);
    assert!(paths(&db, "ignored").is_empty());
}

#[test]
fn search_terms_are_and_ed_with_a_prefix_on_the_last() {
    let tmp = tempfile::tempdir().unwrap();
    let mut db = IndexDb::open(&tmp.path().join("r.db")).unwrap();
    db.apply(&[
        Change::Upsert(row("a.md", "linking notes together")),
        Change::Upsert(row("b.md", "notes about Café life")),
    ])
    .unwrap();
    db.ensure_fts(&Cancel::new()).unwrap();
    assert_eq!(paths(&db, "link"), ["a.md"]);
    assert!(paths(&db, "ink").is_empty());
    assert!(
        paths(&db, "link notes").is_empty(),
        "only the last is a prefix"
    );
    assert_eq!(paths(&db, "notes link"), ["a.md"]);
    assert_eq!(paths(&db, "NOTES"), ["a.md", "b.md"]);
    assert_eq!(paths(&db, "cafe"), ["b.md"]);
    assert!(paths(&db, "").is_empty());
    assert!(paths(&db, "  \t ").is_empty());
}

#[test]
fn search_query_syntax_is_plain_text() {
    let tmp = tempfile::tempdir().unwrap();
    let mut db = IndexDb::open(&tmp.path().join("r.db")).unwrap();
    db.apply(&[Change::Upsert(row(
        "a.md",
        "say \"hi\" AND NEAR(x) or -y * done",
    ))])
    .unwrap();
    db.ensure_fts(&Cancel::new()).unwrap();
    for q in [
        "\"", "\"hi\"", "hi\"", "AND", "OR", "NOT", "-", "-y", "*", "NEAR(", "NEAR(x", ")",
        "a AND", "col:x", "^", "\"\"\"", "say -", "{x}",
    ] {
        db.search(q, 10).unwrap_or_else(|e| panic!("{q:?}: {e}"));
    }
    assert_eq!(paths(&db, "\"hi\""), ["a.md"]);
    assert_eq!(paths(&db, "AND"), ["a.md"]);
    assert_eq!(paths(&db, "NEAR("), ["a.md"]);
    assert_eq!(paths(&db, "-y"), ["a.md"]);
    assert!(paths(&db, "-").is_empty());
    assert!(paths(&db, "*").is_empty());
}

#[test]
fn search_orders_by_rank_and_returns_snippets() {
    let tmp = tempfile::tempdir().unwrap();
    let mut db = IndexDb::open(&tmp.path().join("r.db")).unwrap();
    db.apply(&[
        Change::Upsert(row("b.md", "one fox among many other words here")),
        Change::Upsert(row("a.md", "fox fox fox")),
        Change::Upsert(row("c.md", "fox fox fox")),
    ])
    .unwrap();
    db.ensure_fts(&Cancel::new()).unwrap();
    let hits = db.search("fox", 10).unwrap();
    let p: Vec<&str> = hits.iter().map(|(p, _)| p.as_str()).collect();
    assert_eq!(p, ["a.md", "c.md", "b.md"]);
    assert_eq!(hits[0].1, "fox fox fox");
    assert_eq!(db.search("fox", 1).unwrap().len(), 1);
}

#[test]
fn peer_opens_db_while_fts_fill_is_running() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;

    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path().join("r.v3.db");
    let mut writer = IndexDb::open(&p).unwrap();
    let body = "# Heading\n\nSome searchable alpha beta gamma content.\n".repeat(10);
    let changes: Vec<Change> = (0..1500)
        .map(|i| Change::Upsert(row(&format!("n/{i:04}.md"), &format!("{body} needle{i}"))))
        .collect();
    writer.apply(&changes).unwrap();
    assert!(!writer.fts_complete().unwrap());

    let done = Arc::new(AtomicBool::new(false));
    let done_r = done.clone();
    let p_r = p.clone();
    let reader = thread::spawn(move || {
        let mut opens = 0usize;
        while !done_r.load(Ordering::Relaxed) || opens < 5 {
            let peer = IndexDb::open(&p_r).expect("peer open must not fail with busy/locked");
            let rows = peer.rows().expect("peer rows must not fail");
            assert_eq!(rows.len(), 1500);
            opens += 1;
        }
    });

    writer.ensure_fts(&Cancel::new()).unwrap();
    done.store(true, Ordering::Relaxed);
    reader.join().unwrap();
    assert!(writer.fts_complete().unwrap());
    assert_eq!(paths(&writer, "needle0"), ["n/0000.md"]);
    assert_eq!(paths(&writer, "needle1499"), ["n/1499.md"]);
}

#[test]
fn cancel_or_stop_mid_fill_resumes_to_exact_results() {
    use std::time::Duration;

    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path().join("r.v3.db");
    let mut db = IndexDb::open(&p).unwrap();
    let changes: Vec<Change> = (0..500)
        .map(|i| Change::Upsert(row(&format!("n/{i:03}.md"), &format!("unique_tok_{i}"))))
        .collect();
    db.apply(&changes).unwrap();
    assert!(!db.fts_complete().unwrap());
    assert_eq!(db.fts_last_id().unwrap(), 0);

    // Pre-cancelled token stops immediately without marking complete.
    let c = Cancel::new();
    c.cancel();
    let err = db.ensure_fts(&c).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Cancelled);
    assert!(!db.fts_complete().unwrap());
    assert_eq!(db.fts_last_id().unwrap(), 0);

    // Simulate abrupt stop after one chunk of 150 rows.
    let done = db.ensure_fts_chunk(150, Duration::from_secs(5)).unwrap();
    assert!(!done);
    assert!(!db.fts_complete().unwrap());
    let mid_id = db.fts_last_id().unwrap();
    assert!(mid_id > 0);
    assert_eq!(paths(&db, "unique_tok_0"), ["n/000.md"]);
    assert!(paths(&db, "unique_tok_499").is_empty());

    // Reopen fresh connection (simulating process restart) and resume to completion.
    drop(db);
    let mut db = IndexDb::open(&p).unwrap();
    assert!(!db.fts_complete().unwrap());
    assert_eq!(db.fts_last_id().unwrap(), mid_id);
    db.ensure_fts(&Cancel::new()).unwrap();
    assert!(db.fts_complete().unwrap());
    assert_eq!(paths(&db, "unique_tok_0"), ["n/000.md"]);
    assert_eq!(paths(&db, "unique_tok_149"), ["n/149.md"]);
    assert_eq!(paths(&db, "unique_tok_150"), ["n/150.md"]);
    assert_eq!(paths(&db, "unique_tok_499"), ["n/499.md"]);
}

#[test]
fn edits_and_removes_before_during_and_after_fts_fill() {
    use std::time::Duration;

    let tmp = tempfile::tempdir().unwrap();
    let mut db = IndexDb::open(&tmp.path().join("r.v3.db")).unwrap();

    // Initial insert (ids 1..=6).
    db.apply(&[
        Change::Upsert(row("n1.md", "tok_n1_orig")),
        Change::Upsert(row("n2.md", "tok_n2_orig")),
        Change::Upsert(row("n3.md", "tok_n3_orig")),
        Change::Upsert(row("n4.md", "tok_n4_orig")),
        Change::Upsert(row("n5.md", "tok_n5_orig")),
        Change::Upsert(row("n6.md", "tok_n6_orig")),
    ])
    .unwrap();
    assert!(!db.fts_complete().unwrap());
    assert_eq!(db.fts_last_id().unwrap(), 0);

    // BEFORE fill: edit n1, remove n2, add n7.
    db.apply(&[
        Change::Upsert(row("n1.md", "tok_n1_before")),
        Change::Remove("n2.md".into()),
        Change::Upsert(row("n7.md", "tok_n7_before")),
    ])
    .unwrap();
    assert!(!db.fts_complete().unwrap());
    assert_eq!(db.fts_last_id().unwrap(), 0);
    assert!(paths(&db, "tok_n1_before").is_empty());

    // Advance fill by 2 rows -> covers n1 (id=1) and n3 (id=3); n4, n5, n6, n7 remain > last_id.
    let done = db.ensure_fts_chunk(2, Duration::from_secs(5)).unwrap();
    assert!(!done);
    assert!(!db.fts_complete().unwrap());
    let last_id = db.fts_last_id().unwrap();
    assert_eq!(last_id, 3);
    assert_eq!(paths(&db, "tok_n1_before"), ["n1.md"]);
    assert_eq!(paths(&db, "tok_n3_orig"), ["n3.md"]);
    assert!(paths(&db, "tok_n4_orig").is_empty());

    // DURING partial fill:
    // - edit n1 (id <= last_id) -> FTS updated immediately
    // - remove n3 (id <= last_id) -> FTS deleted immediately
    // - edit n4 (id > last_id) -> skipped for now, picked up on resume
    // - remove n5 (id > last_id) -> skipped, never enters FTS
    // - add n8 (id > last_id) -> skipped for now, picked up on resume
    db.apply(&[
        Change::Upsert(row("n1.md", "tok_n1_during")),
        Change::Remove("n3.md".into()),
        Change::Upsert(row("n4.md", "tok_n4_during")),
        Change::Remove("n5.md".into()),
        Change::Upsert(row("n8.md", "tok_n8_during")),
    ])
    .unwrap();
    assert!(paths(&db, "tok_n1_before").is_empty());
    assert_eq!(paths(&db, "tok_n1_during"), ["n1.md"]);
    assert!(paths(&db, "tok_n3_orig").is_empty());
    assert!(paths(&db, "tok_n4_during").is_empty());
    assert!(paths(&db, "tok_n8_during").is_empty());

    // Resume fill to completion.
    db.ensure_fts(&Cancel::new()).unwrap();
    assert!(db.fts_complete().unwrap());
    assert_eq!(paths(&db, "tok_n1_during"), ["n1.md"]);
    assert!(paths(&db, "tok_n1_orig").is_empty());
    assert!(paths(&db, "tok_n2_orig").is_empty());
    assert!(paths(&db, "tok_n3_orig").is_empty());
    assert_eq!(paths(&db, "tok_n4_during"), ["n4.md"]);
    assert!(paths(&db, "tok_n4_orig").is_empty());
    assert!(paths(&db, "tok_n5_orig").is_empty());
    assert_eq!(paths(&db, "tok_n6_orig"), ["n6.md"]);
    assert_eq!(paths(&db, "tok_n7_before"), ["n7.md"]);
    assert_eq!(paths(&db, "tok_n8_during"), ["n8.md"]);

    // AFTER fill: edits, removes, and adds update FTS inline without calling ensure_fts.
    db.apply(&[
        Change::Upsert(row("n6.md", "tok_n6_after")),
        Change::Remove("n7.md".into()),
        Change::Upsert(row("n9.md", "tok_n9_after")),
    ])
    .unwrap();
    assert!(paths(&db, "tok_n6_orig").is_empty());
    assert_eq!(paths(&db, "tok_n6_after"), ["n6.md"]);
    assert!(paths(&db, "tok_n7_before").is_empty());
    assert_eq!(paths(&db, "tok_n9_after"), ["n9.md"]);
}

#[test]
fn search_handles_latin1_non_utf8_content() {
    let tmp = tempfile::tempdir().unwrap();
    let mut db = IndexDb::open(&tmp.path().join("r.v3.db")).unwrap();
    let latin1: Vec<u8> = b"Caf\xe9 latin1needle \xff\xfe end".to_vec();
    let f = FileRow {
        path: "latin1.md".into(),
        ino: 1,
        ctime_ns: 1,
        mtime_ns: 1,
        size: latin1.len() as u64,
        content: Arc::from(latin1),
    };
    db.apply(&[Change::Upsert(f)]).unwrap();
    db.ensure_fts(&Cancel::new()).unwrap();
    assert_eq!(paths(&db, "latin1needle"), ["latin1.md"]);

    // Updating and removing a non-UTF-8 row must not corrupt own-content FTS5.
    let latin1_v2: Vec<u8> = b"Updated \xe9 updatedneedle".to_vec();
    let f2 = FileRow {
        path: "latin1.md".into(),
        ino: 1,
        ctime_ns: 2,
        mtime_ns: 2,
        size: latin1_v2.len() as u64,
        content: Arc::from(latin1_v2),
    };
    db.apply(&[Change::Upsert(f2)]).unwrap();
    assert!(paths(&db, "latin1needle").is_empty());
    assert_eq!(paths(&db, "updatedneedle"), ["latin1.md"]);
    db.apply(&[Change::Remove("latin1.md".into())]).unwrap();
    assert!(paths(&db, "updatedneedle").is_empty());
    db.quick_check().unwrap();
}

#[test]
fn rows_for_paths_handles_empty_single_missing_case_dups_and_chunks() {
    let tmp = tempfile::tempdir().unwrap();
    let mut db = IndexDb::open(&tmp.path().join("r.db")).unwrap();

    // Empty DB and empty input.
    assert_eq!(db.rows_for_paths(&[]).unwrap(), Vec::new());
    assert_eq!(db.rows_for_paths(&["a.md".into()]).unwrap(), Vec::new());

    // Populate >1000 rows so we cross multiple 500-item chunk boundaries.
    let changes: Vec<Change> = (0..1200)
        .map(|i| Change::Upsert(row(&format!("dir/{i:04}.md"), &format!("body {i}"))))
        .collect();
    db.apply(&changes).unwrap();

    // Empty query on populated DB.
    assert_eq!(db.rows_for_paths(&[]).unwrap(), Vec::new());

    // Single hit, single miss, wrong-case miss.
    assert_eq!(
        db.rows_for_paths(&["dir/0042.md".into()]).unwrap(),
        vec![row("dir/0042.md", "body 42")]
    );
    assert_eq!(
        db.rows_for_paths(&["dir/9999.md".into()]).unwrap(),
        Vec::new()
    );
    assert_eq!(
        db.rows_for_paths(&["DIR/0042.md".into()]).unwrap(),
        Vec::new()
    );

    // Multi-chunk (>500), unsorted, with duplicates, missing paths, and wrong-case paths.
    let mut query: Vec<String> = Vec::new();
    for i in (0..1200).step_by(2).rev() {
        query.push(format!("dir/{i:04}.md"));
    }
    // Add duplicates spanning chunks, missing, and wrong-case entries.
    query.push("dir/0000.md".into());
    query.push("dir/1198.md".into());
    query.push("dir/missing.md".into());
    query.push("DIR/0002.md".into());
    assert!(query.len() > 500);

    let got = db.rows_for_paths(&query).unwrap();
    let want_set: std::collections::BTreeSet<String> = query.iter().cloned().collect();
    let expected: Vec<FileRow> = db
        .rows()
        .unwrap()
        .into_iter()
        .filter(|r| want_set.contains(&r.path))
        .collect();
    assert_eq!(got.len(), 600);
    assert_eq!(got, expected);
}
