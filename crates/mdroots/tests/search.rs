//! `Workspace::full_text` on in-memory trees and on a copy of
//! tests/corpus/zkvault in a temp dir, with a temp cache dir.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use mdroots::{
    Cancel, ErrorKind, Hit, IndexMode, NoEnumerator, Options, Role, StdFs, StdProbe, Workspace,
};
use mdroots_core::MemFs;
use mdroots_roots::probe::FakeProbe;

fn copy_dir(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).unwrap();
    for e in fs::read_dir(src).unwrap() {
        let e = e.unwrap();
        let to = dst.join(e.file_name());
        if e.file_type().unwrap().is_dir() {
            copy_dir(&e.path(), &to);
        } else {
            fs::copy(e.path(), to).unwrap();
        }
    }
}

/// A copy of tests/corpus/zkvault: (temp dir, canonical vault dir).
fn zkvault() -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let dir = fs::canonicalize(tmp.path()).unwrap().join("vault");
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/corpus/zkvault");
    copy_dir(&src, &dir);
    (tmp, dir)
}

fn std_opts() -> Options {
    Options::default()
        .fs(Arc::new(StdFs))
        .probe(Arc::new(StdProbe))
        .enumerator(Arc::new(NoEnumerator))
}

fn paths(hits: &[Hit]) -> BTreeSet<PathBuf> {
    hits.iter().map(|h| h.path.clone()).collect()
}

fn search(ws: &Workspace, q: &str) -> Vec<Hit> {
    ws.full_text(q, 100, &Cancel::new()).unwrap()
}

#[test]
fn the_db_and_the_naive_scan_find_the_same_notes() {
    let (tmp, dir) = zkvault();
    let note = dir.join("journal/2026/W40.md");
    let cached = std_opts().cache_dir(tmp.path().join("cache"));
    let db = Workspace::open_for(&note, cached).unwrap();
    assert_eq!(db.role(), Some(Role::Reconciler));
    let mem = Workspace::open_for(&note, std_opts().index(IndexMode::Memory)).unwrap();
    assert_eq!(mem.role(), None);
    assert_eq!(db.files(), mem.files());
    let mut found = 0;
    for q in [
        "gardening",
        "garden",
        "week",
        "journal",
        "related composting",
        "the",
        "retro last",
        "planning",
        "nothingmatchesthis",
        "a",
        "t",
    ] {
        let (d, m) = (search(&db, q), search(&mem, q));
        assert_eq!(paths(&d), paths(&m), "{q}");
        found += d.len();
        for h in d.iter().chain(&m) {
            assert!(!h.snippet.contains('\n'), "{q}: {:?}", h.snippet);
            assert!(h.snippet.chars().count() <= 120, "{q}: {:?}", h.snippet);
        }
    }
    assert!(found > 10, "{found}");
    // Line numbers come from the current text in both.
    let line = |hits: &[Hit], p: &Path| hits.iter().find(|h| h.path == p).unwrap().line;
    let (d, m) = (search(&db, "retro"), search(&mem, "retro"));
    assert_eq!(line(&d, &note), 15);
    assert_eq!(line(&m, &note), 15);
    assert_eq!(
        m[0].snippet,
        "Retro; last year's same week was [[journal/2025/W40]]."
    );
}

#[test]
fn hits_are_capped_at_the_limit() {
    let (tmp, dir) = zkvault();
    let note = dir.join("journal/2026/W40.md");
    let ws = Workspace::open_for(&note, std_opts().cache_dir(tmp.path().join("cache"))).unwrap();
    assert!(search(&ws, "the").len() > 2);
    assert_eq!(ws.full_text("the", 2, &Cancel::new()).unwrap().len(), 2);
    assert!(ws.full_text("the", 0, &Cancel::new()).unwrap().is_empty());
    assert!(search(&ws, "").is_empty());
    assert!(search(&ws, "- * \"").is_empty());
}

#[test]
fn overlay_text_is_searched_instead_of_the_db() {
    let (tmp, dir) = zkvault();
    let note = dir.join("journal/2026/W40.md");
    let ws = Workspace::open_for(&note, std_opts().cache_dir(tmp.path().join("cache"))).unwrap();
    assert_eq!(paths(&search(&ws, "retro")), BTreeSet::from([note.clone()]));
    ws.set_overlay(&note, "# Draft\n\nunsaved zebra\n").unwrap();
    assert!(search(&ws, "retro").is_empty());
    let hits = search(&ws, "zebra");
    assert_eq!(paths(&hits), BTreeSet::from([note.clone()]));
    assert_eq!(
        (hits[0].line, hits[0].snippet.as_str()),
        (2, "unsaved zebra")
    );
    // A new note that exists only as an overlay.
    let draft = dir.join("draft.md");
    ws.set_overlay(&draft, "zebra   crossing\there").unwrap();
    let hits = search(&ws, "zebra");
    assert_eq!(paths(&hits), BTreeSet::from([note.clone(), draft.clone()]));
    let d = hits.iter().find(|h| h.path == draft).unwrap();
    assert_eq!(d.snippet, "zebra crossing here");
    ws.clear_overlay(&note).unwrap();
    assert_eq!(paths(&search(&ws, "retro")), BTreeSet::from([note]));
}

#[test]
fn a_peer_scans_the_text_it_serves() {
    let (tmp, dir) = zkvault();
    let note = dir.join("journal/2026/W40.md");
    let o = std_opts().cache_dir(tmp.path().join("cache"));
    let _rec = Workspace::open_for(&note, o.clone()).unwrap();
    let peer = Workspace::open_for(&note, o).unwrap();
    assert_eq!(peer.role(), Some(Role::Peer));
    // The file changes on disk; the peer re-reads it without writing the DB.
    fs::write(&note, "# W40\n\nkangaroo\n").unwrap();
    peer.refresh(&Cancel::new()).unwrap();
    assert_eq!(paths(&search(&peer, "kangaroo")), BTreeSet::from([note]));
    assert!(search(&peer, "retro").is_empty());
}

fn mem_ws(files: &[(&str, &str)]) -> Workspace {
    let mut fs = MemFs::new().with_file("/v/.mdroots", "");
    let mut probe = FakeProbe::new().home("/h").file("/v/.mdroots", "");
    for (path, text) in files {
        fs = fs.with_file(path, text);
        probe = probe.file(path, text);
    }
    let o = Options::default()
        .fs(Arc::new(fs))
        .probe(Arc::new(probe))
        .enumerator(Arc::new(NoEnumerator));
    Workspace::open_for(Path::new("/v/a.md"), o).unwrap()
}

#[test]
fn memory_mode_matches_tokens_case_insensitively() {
    let ws = mem_ws(&[
        ("/v/a.md", "# Alpha\n\nThe Linking of NOTES.\n"),
        ("/v/b.md", "linked notes\nand more\n"),
        ("/v/c.md", "unlinked\n"),
        ("/v/d.md", "Café crème\n"),
    ]);
    assert_eq!(ws.role(), None);
    let names = |q: &str| -> Vec<String> {
        search(&ws, q)
            .into_iter()
            .map(|h| h.path.file_name().unwrap().to_string_lossy().into_owned())
            .collect()
    };
    assert_eq!(names("link"), ["a.md", "b.md"]);
    assert_eq!(names("notes LINK"), ["a.md", "b.md"]);
    assert!(
        names("link notes").is_empty(),
        "only the last term is a prefix"
    );
    assert_eq!(names("café"), ["d.md"]);
    assert_eq!(names("\"notes\""), ["a.md", "b.md"]);
    assert!(names("ink").is_empty());
    let hits = search(&ws, "notes linking");
    assert_eq!(
        (hits[0].line, hits[0].snippet.as_str()),
        (2, "The Linking of NOTES.")
    );
}

#[test]
fn cancel_stops_the_search() {
    let ws = mem_ws(&[("/v/a.md", "x\n")]);
    let c = Cancel::new();
    c.cancel();
    let e = ws.full_text("x", 10, &c).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::Cancelled);
}

#[test]
fn accents_fold_in_both_paths_and_the_line_is_the_first_match() {
    let (tmp, dir) = zkvault();
    let note = dir.join("accent.md");
    fs::write(
        &note,
        "# Heading only\n\ntext\n\nA visit to the Café today.\n",
    )
    .unwrap();
    for opts in [
        std_opts().cache_dir(tmp.path().join("cache")),
        std_opts().index(IndexMode::Memory),
    ] {
        let ws = Workspace::open_for(&note, opts).unwrap();
        let hits: Vec<Hit> = search(&ws, "cafe")
            .into_iter()
            .filter(|h| h.path == note)
            .collect();
        assert_eq!(hits.len(), 1, "role {:?}", ws.role());
        assert_eq!(hits[0].line, 4, "role {:?}", ws.role());
    }
}

/// The naive scan folds like FTS5's `unicode61 remove_diacritics 2`: a
/// combining diacritic (U+0300..U+0331) is dropped without splitting the
/// token, a letter folds only to an ASCII base (kana keep their dakuten),
/// and other combining marks separate tokens.
#[test]
fn the_db_and_the_naive_scan_fold_alike() {
    let (tmp, dir) = zkvault();
    let notes = [
        ("fold/decomposed.md", "cafe\u{301}s\n"),
        ("fold/precomposed.md", "Café crème\n"),
        ("fold/kana.md", "ガ\n"),
        ("fold/kana-decomposed.md", "カ\u{3099}\n"),
        ("fold/overline.md", "a\u{305}b\n"),
        ("fold/dotted.md", "İstanbul\n"),
        ("fold/greek.md", "ά\n"),
    ];
    fs::create_dir_all(dir.join("fold")).unwrap();
    for (rel, text) in notes {
        fs::write(dir.join(rel), text).unwrap();
    }
    let note = dir.join("fold/kana.md");
    let db = Workspace::open_for(&note, std_opts().cache_dir(tmp.path().join("cache"))).unwrap();
    assert_eq!(db.role(), Some(Role::Reconciler));
    let mem = Workspace::open_for(&note, std_opts().index(IndexMode::Memory)).unwrap();
    let names = |hits: &[Hit]| -> BTreeSet<String> {
        hits.iter()
            .filter_map(|h| h.path.strip_prefix(dir.join("fold")).ok())
            .map(|p| p.to_string_lossy().into_owned())
            .collect()
    };
    for (q, want) in [
        ("cafes", &["decomposed.md"][..]),
        ("cafe\u{301}s", &["decomposed.md"]),
        ("cafe", &["decomposed.md", "precomposed.md"]),
        ("café", &["decomposed.md", "precomposed.md"]),
        ("CAFÉ crème", &["precomposed.md"]),
        ("カ", &["kana-decomposed.md"]),
        ("ガ", &["kana.md"]),
        ("ab", &[]),
        ("b", &["overline.md"]),
        ("istanbul", &["dotted.md"]),
        ("α", &[]),
        ("ά", &["greek.md"]),
    ] {
        let (d, m) = (names(&search(&db, q)), names(&search(&mem, q)));
        let want: BTreeSet<String> = want.iter().map(|s| s.to_string()).collect();
        assert_eq!(d, want, "db {q:?}");
        assert_eq!(m, want, "memory {q:?}");
    }
}

#[test]
fn promoted_peer_resumes_partial_fts_index_and_matches_memory() {
    use std::time::Duration;

    let (tmp, dir) = zkvault();
    let note = dir.join("journal/2026/W40.md");
    let opts = std_opts().cache_dir(tmp.path().join("cache"));

    // First workspace is the reconciler; its DB starts with fts_complete = 0.
    let rec = Workspace::open_for(&note, opts.clone()).unwrap();
    assert_eq!(rec.role(), Some(Role::Reconciler));
    let db_path = rec.cache().unwrap().to_path_buf();

    // Simulate a partial FTS fill (e.g. cancelled/stopped mid-fill).
    {
        let mut db = mdroots::index::IndexDb::open(&db_path).unwrap();
        assert!(!db.fts_complete().unwrap());
        let done = db.ensure_fts_chunk(2, Duration::from_secs(5)).unwrap();
        assert!(!done);
        assert!(!db.fts_complete().unwrap());
        assert!(db.fts_last_id().unwrap() > 0);
    }

    // Peer opens while reconciler is alive and FTS is partial.
    let peer = Workspace::open_for(&note, opts.clone()).unwrap();
    assert_eq!(peer.role(), Some(Role::Peer));
    assert!(!search(&peer, "gardening").is_empty());

    // Reconciler exits; peer promotes on refresh and sees disk edits/removes.
    drop(rec);
    fs::write(&note, "# W40\n\npromoted_edit_token\n").unwrap();
    let extra = dir.join("new_after_promote.md");
    fs::write(&extra, "# Extra\n\npromoted_added_token\n").unwrap();
    peer.refresh(&Cancel::new()).unwrap();
    assert_eq!(peer.role(), Some(Role::Reconciler));

    // First search as promoted reconciler resumes FTS to completion.
    let mem = Workspace::open_for(&note, std_opts().index(IndexMode::Memory)).unwrap();
    for q in [
        "promoted_edit_token",
        "promoted_added_token",
        "gardening",
        "retro",
        "week",
    ] {
        assert_eq!(paths(&search(&peer, q)), paths(&search(&mem, q)), "{q}");
    }
    let db = mdroots::index::IndexDb::open(&db_path).unwrap();
    assert!(db.fts_complete().unwrap());
}

#[test]
fn latin1_note_is_searchable_in_db_and_memory() {
    let (tmp, dir) = zkvault();
    let latin1_note = dir.join("latin1.md");
    fs::write(&latin1_note, b"# Caf\xe9\n\nlatin1_workspace_token \xff\n").unwrap();

    let db =
        Workspace::open_for(&latin1_note, std_opts().cache_dir(tmp.path().join("cache"))).unwrap();
    assert_eq!(db.role(), Some(Role::Reconciler));
    let mem = Workspace::open_for(&latin1_note, std_opts().index(IndexMode::Memory)).unwrap();

    assert_eq!(
        paths(&search(&db, "latin1_workspace_token")),
        BTreeSet::from([latin1_note.clone()])
    );
    assert_eq!(
        paths(&search(&mem, "latin1_workspace_token")),
        BTreeSet::from([latin1_note])
    );
}

#[test]
fn naive_early_stop_follows_path_order_not_byte_order() {
    // In byte order `a-b.md` ('-' = 0x2d) comes before `a/z.md` ('/' = 0x2f),
    // but in `Path` component order `a/z.md` ("a", "z.md") comes before `a-b.md`.
    let ws = mem_ws(&[
        ("/v/a.md", "unrelated\n"),
        ("/v/a-b.md", "target word\n"),
        ("/v/a/z.md", "target word\n"),
    ]);
    assert_eq!(ws.role(), None);
    let one = ws.full_text("target", 1, &Cancel::new()).unwrap();
    assert_eq!(one.len(), 1);
    assert_eq!(one[0].path, PathBuf::from("/v/a/z.md"));
    let two = ws.full_text("target", 2, &Cancel::new()).unwrap();
    assert_eq!(
        two.iter().map(|h| h.path.as_path()).collect::<Vec<_>>(),
        [Path::new("/v/a/z.md"), Path::new("/v/a-b.md")]
    );
}

#[test]
fn streaming_matcher_handles_phrases_overlaps_accents_and_prefix() {
    let ws = mem_ws(&[
        ("/v/a.md", "Café and cafe\u{301}s\n"),
        ("/v/b.md", "foo\nbar\nbaz\n"),
        ("/v/c.md", "a a a b\n"),
        ("/v/d.md", "a b a b a b c\n"),
        ("/v/e.md", "foo\nbarista\n"),
        ("/v/f.md", "a a a c\n"),
    ]);
    let names = |q: &str| -> Vec<String> {
        search(&ws, q)
            .into_iter()
            .map(|h| h.path.file_name().unwrap().to_string_lossy().into_owned())
            .collect()
    };
    // Accent folding in both precomposed and decomposed forms.
    assert_eq!(names("cafe"), ["a.md"]);
    assert_eq!(names("cafes"), ["a.md"]);
    // Cross-line phrase.
    assert_eq!(names("foo-bar"), ["b.md", "e.md"]);
    // Overlapping partial phrase matches.
    assert_eq!(names("a-a-b"), ["c.md"]);
    assert_eq!(names("a-b-a-b-c"), ["d.md"]);
    // Last-term prefix matching on a multi-token phrase vs non-last exact matching.
    assert_eq!(names("foo-ba"), ["b.md", "e.md"]);
    assert_eq!(names("foo-ba baz"), Vec::<String>::new());
    assert_eq!(names("foo-bar baz"), ["b.md"]);
}

#[test]
fn matching_paths_respects_overlays_in_db_and_memory_modes() {
    let (tmp, dir) = zkvault();
    let note = dir.join("journal/2026/W40.md");
    let draft = dir.join("overlay-only.md");
    for opts in [
        std_opts().cache_dir(tmp.path().join("cache")),
        std_opts().index(IndexMode::Memory),
    ] {
        let ws = Workspace::open_for(&note, opts).unwrap();
        let m = |q: &str| ws.matching_paths(q, &Cancel::new()).unwrap();

        // Baseline: DB and memory agree with full_text.
        assert_eq!(m("retro"), BTreeSet::from([note.clone()]));
        assert_eq!(m("the"), paths(&search(&ws, "the")));
        assert!(m("").is_empty());
        assert!(m("---").is_empty());

        // Edited note overlay: removes old match ("retro"), adds new match ("zebra").
        ws.set_overlay(&note, "# Draft\n\nunsaved zebra\n").unwrap();
        assert!(m("retro").is_empty());
        assert_eq!(m("zebra"), BTreeSet::from([note.clone()]));

        // Overlay-only note: shows up in matching_paths.
        ws.set_overlay(&draft, "zebra crossing\n").unwrap();
        assert_eq!(m("zebra"), BTreeSet::from([note.clone(), draft.clone()]));

        // Clearing overlays restores original state and drops overlay-only note.
        ws.clear_overlay(&draft).unwrap();
        ws.clear_overlay(&note).unwrap();
        assert!(m("zebra").is_empty());
        assert_eq!(m("retro"), BTreeSet::from([note.clone()]));
    }
}
