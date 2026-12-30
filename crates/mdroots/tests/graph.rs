//! Tests for the link-graph queries (`orphans`, `missing_backlinks`,
//! `related`, `links_to`, `links_from`) on in-memory roots. `related`
//! follows `zk list --related` of [zk](https://github.com/zk-org/zk).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use mdroots::{ErrorKind, IndexMode, NoEnumerator, Options, Workspace};
use mdroots_core::MemFs;
use mdroots_roots::probe::FakeProbe;

/// A marker root at `/v` holding `files` (paths relative to `/v`).
fn open(files: &[(&str, &str)]) -> Workspace {
    let mut fs = MemFs::new().with_file("/v/.mdroots", "");
    let mut probe = FakeProbe::new().home("/h").file("/v/.mdroots", "");
    for (rel, text) in files {
        let path = format!("/v/{rel}");
        fs = fs.with_file(&path, text);
        probe = probe.file(&path, text);
    }
    let opts = Options::default()
        .fs(Arc::new(fs))
        .probe(Arc::new(probe))
        .enumerator(Arc::new(NoEnumerator))
        .index(IndexMode::Memory);
    let first = format!("/v/{}", files[0].0);
    Workspace::open_for(Path::new(&first), opts).unwrap()
}

fn v(rel: &str) -> PathBuf {
    PathBuf::from(format!("/v/{rel}"))
}

fn orphans(w: &Workspace) -> Vec<String> {
    names(w.orphans().unwrap().into_iter().map(|n| n.path))
}

fn names(paths: impl IntoIterator<Item = PathBuf>) -> Vec<String> {
    paths
        .into_iter()
        .map(|p| p.strip_prefix("/v").unwrap().display().to_string())
        .collect()
}

fn pairs(w: &Workspace) -> Vec<(String, String)> {
    w.missing_backlinks()
        .unwrap()
        .into_iter()
        .map(|(a, b)| (names([a]).remove(0), names([b]).remove(0)))
        .collect()
}

#[test]
fn a_linked_note_is_not_an_orphan_and_the_index_note_is() {
    let w = open(&[
        ("index.md", "[[a]] and [b](b.md)\n"),
        ("a.md", "# A\n"),
        ("b.md", "back to [[a]]\n"),
    ]);
    // Nothing links to the index note: an orphan, to be excluded by path.
    assert_eq!(orphans(&w), ["index.md"]);
}

#[test]
fn a_self_link_does_not_count() {
    let w = open(&[("a.md", "[[a]] and [me](a.md)\n"), ("b.md", "")]);
    assert_eq!(orphans(&w), ["a.md", "b.md"]);
    assert!(pairs(&w).is_empty());
    assert!(w.links_to(&v("a.md")).unwrap().is_empty());
    assert!(w.links_from(&v("a.md")).unwrap().is_empty());
}

#[test]
fn links_in_code_do_not_count() {
    let w = open(&[
        ("a.md", "`[[b]]` and\n\n```\n[c](c.md)\n```\n"),
        ("b.md", ""),
        ("c.md", ""),
    ]);
    assert_eq!(orphans(&w), ["a.md", "b.md", "c.md"]);
    assert!(pairs(&w).is_empty());
}

#[test]
fn footnotes_do_not_count() {
    let w = open(&[("a.md", "Text[^b].\n\n[^b]: a footnote\n"), ("b.md", "")]);
    assert_eq!(orphans(&w), ["a.md", "b.md"]);
}

#[test]
fn a_frontmatter_link_counts() {
    let w = open(&[
        ("a.md", "---\nrelated: \"[[b]]\"\nsee: c.md\n---\n# A\n"),
        ("b.md", ""),
        ("c.md", ""),
    ]);
    assert_eq!(orphans(&w), ["a.md"]);
    assert_eq!(
        pairs(&w),
        [
            ("a.md".into(), "b.md".into()),
            ("a.md".into(), "c.md".into())
        ]
    );
}

#[test]
fn an_ambiguous_link_counts_for_every_candidate() {
    let w = open(&[
        ("a.md", "[[twin]]\n"),
        ("one/twin.md", ""),
        ("two/twin.md", ""),
    ]);
    assert_eq!(orphans(&w), ["a.md"]);
    assert_eq!(
        names(
            w.links_from(&v("a.md"))
                .unwrap()
                .into_iter()
                .map(|n| n.path)
        ),
        ["one/twin.md", "two/twin.md"]
    );
}

#[test]
fn a_broken_link_does_not_count() {
    let w = open(&[("a.md", "[[gone]] and [x](missing.md)\n"), ("b.md", "")]);
    assert_eq!(orphans(&w), ["a.md", "b.md"]);
    assert!(pairs(&w).is_empty());
}

#[test]
fn missing_backlinks_are_note_pairs_deduplicated_and_sorted() {
    let w = open(&[
        ("a.md", "[[b]] [[b]] [b](b.md) [[c]]\n"),
        ("b.md", "[[a]]\n"),
        ("c.md", "[[d]]\n"),
        ("d.md", ""),
    ]);
    assert_eq!(
        pairs(&w),
        [
            ("a.md".into(), "c.md".into()),
            ("c.md".into(), "d.md".into())
        ]
    );
}

#[test]
fn links_to_and_from_are_deduplicated_notes() {
    let w = open(&[
        ("a.md", "[[b]] [[b]] [[c]]\n"),
        ("b.md", "[[a]]\n"),
        ("c.md", "[[b]]\n"),
    ]);
    let paths = |v: Vec<mdroots::NoteSummary>| names(v.into_iter().map(|n| n.path));
    assert_eq!(paths(w.links_from(&v("a.md")).unwrap()), ["b.md", "c.md"]);
    assert_eq!(paths(w.links_to(&v("b.md")).unwrap()), ["a.md", "c.md"]);
}

/// `name.md` linking to each of `links` (by wiki link).
fn note(links: &str) -> String {
    links
        .split(',')
        .filter(|l| !l.is_empty())
        .map(|l| format!("[[{l}]]\n"))
        .collect()
}

/// A root of `name:link,link` specs.
fn graph(specs: &[&str]) -> Workspace {
    let files: Vec<(String, String)> = specs
        .iter()
        .map(|s| {
            let (name, links) = s.split_once(':').unwrap();
            (format!("{name}.md"), note(links))
        })
        .collect();
    let refs: Vec<(&str, &str)> = files
        .iter()
        .map(|(p, t)| (p.as_str(), t.as_str()))
        .collect();
    open(&refs)
}

fn related(w: &Workspace, rel: &str) -> Vec<String> {
    names(w.related(&v(rel)).unwrap().into_iter().map(|(n, _)| n.path))
}

/// ```text
/// a → b, c → a, b → d, c → d, c → e, e → f, g → b, a → h, h → a, h → d
/// ```
/// Directed two-hop paths from a: a → b → d, a → h → d. Into a: none
/// (c → a and h → a have nothing linking to c or to h but a). e (a ← c → e)
/// and g (a → b ← g) are two hops apart only undirected: not related, as in
/// zk 0.15.6. d scores 2 (intermediaries b and h); c and h link with a.
#[test]
fn related_follows_directed_two_hop_paths_scored_by_intermediaries() {
    let w = open(&[
        ("a.md", "[[b]] [[h]]\n"),
        ("b.md", "[[d]]\n"),
        ("c.md", "[[a]] [[d]] [[e]]\n"),
        ("d.md", ""),
        ("e.md", "[[f]]\n"),
        ("f.md", ""),
        ("g.md", "[[b]]\n"),
        ("h.md", "[[a]] [[d]]\n"),
    ]);
    let got: Vec<(String, usize)> = w
        .related(&v("a.md"))
        .unwrap()
        .into_iter()
        .map(|(n, s)| (names([n.path]).remove(0), s))
        .collect();
    assert_eq!(got, [("d.md".into(), 2)]);
}

fn scored(w: &Workspace, rel: &str) -> Vec<(String, usize)> {
    w.related(&v(rel))
        .unwrap()
        .into_iter()
        .map(|(n, s)| (names([n.path]).remove(0), s))
        .collect()
}

/// One intermediary on paths both ways (n → k → m and m → k → n) is one
/// intermediary: m scores 1, not 2.
#[test]
fn related_counts_an_intermediary_once_across_both_directions() {
    let w = graph(&["n:k", "k:n,m", "m:k"]);
    assert_eq!(scored(&w, "n.md"), [("m.md".into(), 1)]);
}

/// Higher scores first, then by path among equal scores.
#[test]
fn related_orders_by_score_then_path() {
    // m via j and k (2); y and z via j only (1 each).
    let w = graph(&["n:j,k", "j:m,y,z", "k:m", "m:", "y:", "z:"]);
    assert_eq!(
        scored(&w, "n.md"),
        [("m.md".into(), 2), ("y.md".into(), 1), ("z.md".into(), 1)]
    );
}

/// Answers checked against zk 0.15.6 `zk list --related X.md`.
#[test]
fn related_matches_zk_on_converging_links() {
    // t → o ← y and t ← z: nothing two directed hops from t.
    let w = graph(&["hub:t,x", "t:o", "x:", "y:o", "z:t", "o:"]);
    assert_eq!(related(&w, "t.md"), Vec::<String>::new());
    assert_eq!(related(&w, "z.md"), ["o.md"]);
    assert_eq!(related(&w, "hub.md"), ["o.md"]);
}

#[test]
fn related_matches_zk_on_paths_in_both_orientations() {
    let w = graph(&["t:o,p", "o:a", "a:t", "p:s", "q:p", "r:o", "u:t", "s:"]);
    assert_eq!(related(&w, "t.md"), ["s.md"]);
    assert_eq!(related(&w, "o.md"), ["u.md"]);
    assert_eq!(related(&w, "p.md"), ["a.md", "u.md"]);
    assert_eq!(related(&w, "u.md"), ["o.md", "p.md"]);
}

#[test]
fn related_includes_notes_two_hops_upstream() {
    let w = graph(&["q:j", "j:n", "n:"]);
    assert_eq!(related(&w, "n.md"), ["q.md"]);
}

#[test]
fn related_stops_at_two_hops() {
    // a → b → c → d: d is three hops from a, so not related.
    let w = graph(&["a:b", "b:c", "c:d", "d:"]);
    assert_eq!(related(&w, "a.md"), ["c.md"]);
    assert_eq!(related(&w, "b.md"), ["d.md"]);
    assert_eq!(related(&w, "c.md"), ["a.md"]);
    assert_eq!(related(&w, "d.md"), ["b.md"]);
}

#[test]
fn related_of_an_unlinked_note_is_empty() {
    let w = open(&[("a.md", ""), ("b.md", "[[c]]\n"), ("c.md", "")]);
    assert!(w.related(&v("a.md")).unwrap().is_empty());
}

#[test]
fn a_path_outside_the_root_is_unsupported() {
    let w = open(&[("a.md", "")]);
    let e = w.related(Path::new("/elsewhere/x.md")).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::Unsupported);
}

#[test]
fn graph_queries_on_a_lazy_root_are_unsupported() {
    // A single-file workspace holds one note: lazy.
    let fs = MemFs::new()
        .with_file("/d/a.md", "[[b]]\n")
        .with_file("/d/b.md", "");
    let probe = FakeProbe::new()
        .home("/h")
        .file("/d/a.md", "[[b]]\n")
        .file("/d/b.md", "");
    let opts = Options::default()
        .fs(Arc::new(fs))
        .probe(Arc::new(probe))
        .enumerator(Arc::new(NoEnumerator))
        .index(IndexMode::Memory);
    let w = Workspace::open_single(Path::new("/d/a.md"), opts).unwrap();
    assert_eq!(w.freshness(), mdroots::Freshness::Lazy);
    assert_eq!(w.orphans().unwrap_err().kind(), ErrorKind::Unsupported);
    assert_eq!(
        w.missing_backlinks().unwrap_err().kind(),
        ErrorKind::Unsupported
    );
    let a = Path::new("/d/a.md");
    assert_eq!(w.related(a).unwrap_err().kind(), ErrorKind::Unsupported);
    assert_eq!(w.links_to(a).unwrap_err().kind(), ErrorKind::Unsupported);
    assert_eq!(w.links_from(a).unwrap_err().kind(), ErrorKind::Unsupported);
}

/// 3,000 notes, each linking to the next three: every query builds the
/// graph once, so they stay linear in notes + links.
#[test]
fn graph_queries_stay_fast_on_3000_notes() {
    const N: usize = 3_000;
    let texts: Vec<(String, String)> = (0..N)
        .map(|i| {
            let links: String = (1..=3).map(|d| format!("[[n{}]] ", (i + d) % N)).collect();
            (format!("n{i}.md"), format!("# Note {i}\n\n{links}\n"))
        })
        .collect();
    let files: Vec<(&str, &str)> = texts
        .iter()
        .map(|(p, t)| (p.as_str(), t.as_str()))
        .collect();
    let w = open(&files);
    let t = Instant::now();
    assert!(w.orphans().unwrap().is_empty());
    assert_eq!(w.missing_backlinks().unwrap().len(), 3 * N);
    let rel = w.related(&v("n0.md")).unwrap();
    // Two directed hops reach n4..n6 forwards and n2994..n2996 backwards.
    assert_eq!(rel.len(), 6);
    let took = t.elapsed();
    eprintln!("graph queries on {N} notes: {took:?}");
    assert!(took.as_secs() < 10, "took {took:?}");
}

/// `a/z.md` sorts before `a-b.md` as a `PathBuf` (`"a"` < `"a-b.md"`),
/// whereas as a `String` `'-'` (45) < `'/'` (47) would put `a-b.md` first.
/// Every graph query must preserve `PathBuf` order.
#[test]
fn graph_queries_sort_by_pathbuf_not_string() {
    // Hub links to both `a-b.md` and `a/z.md`, and both link to `target.md`.
    // For `related`, `origin.md -> mid.md -> {a-b.md, a/z.md}` gives equal
    // score 1 to both, exercising the PathBuf tie-breaker.
    // `orphan-a-b.md` vs `orphan-a/z.md` have no incoming links.
    let w = open(&[
        ("hub.md", "[[a-b]] [[a/z]]\n"),
        ("a-b.md", "[[target]]\n"),
        ("a/z.md", "[[target]]\n"),
        ("target.md", ""),
        ("origin.md", "[[mid]]\n"),
        ("mid.md", "[[a-b]] [[a/z]]\n"),
        ("orphan-a-b.md", ""),
        ("orphan-a/z.md", ""),
    ]);

    let paths = |v: Vec<mdroots::NoteSummary>| names(v.into_iter().map(|n| n.path));

    // Confirm the PathBuf order assumption itself.
    assert!(Path::new("/v/a/z.md") < Path::new("/v/a-b.md"));
    assert!("/v/a-b.md" < "/v/a/z.md");

    assert_eq!(
        paths(w.links_from(&v("hub.md")).unwrap()),
        ["a/z.md", "a-b.md"]
    );
    assert_eq!(
        paths(w.links_to(&v("target.md")).unwrap()),
        ["a/z.md", "a-b.md"]
    );
    assert_eq!(
        scored(&w, "origin.md"),
        [("a/z.md".into(), 1), ("a-b.md".into(), 1)]
    );
    assert_eq!(
        orphans(&w),
        ["hub.md", "origin.md", "orphan-a/z.md", "orphan-a-b.md"]
    );
    assert_eq!(
        pairs(&w),
        [
            ("a/z.md".into(), "target.md".into()),
            ("a-b.md".into(), "target.md".into()),
            ("hub.md".into(), "a/z.md".into()),
            ("hub.md".into(), "a-b.md".into()),
            ("mid.md".into(), "a/z.md".into()),
            ("mid.md".into(), "a-b.md".into()),
            ("origin.md".into(), "mid.md".into()),
        ]
    );
}

/// A MOC note with 2,000 links stays linear O(K) instead of O(K^2) across
/// both graph queries and `Workspace::backlinks`.
#[test]
fn moc_note_with_2000_links_stays_linear() {
    const K: usize = 2_000;
    let mut moc = String::from("# MOC\n\n");
    let mut texts: Vec<(String, String)> = Vec::with_capacity(K + 1);
    for i in 0..K {
        moc.push_str(&format!("- [[t{i}]]\n"));
        texts.push((format!("t{i}.md"), format!("# T{i}\n")));
    }
    texts.push(("moc.md".into(), moc));
    let files: Vec<(&str, &str)> = texts
        .iter()
        .map(|(p, t)| (p.as_str(), t.as_str()))
        .collect();
    let w = open(&files);

    let t = Instant::now();
    assert_eq!(w.links_from(&v("moc.md")).unwrap().len(), K);
    assert_eq!(w.links_to(&v("t1999.md")).unwrap().len(), 1);
    assert_eq!(orphans(&w), ["moc.md"]);
    assert_eq!(w.missing_backlinks().unwrap().len(), K);
    assert_eq!(w.backlinks(&v("t1999.md")).unwrap().len(), 1);
    let took = t.elapsed();
    eprintln!("MOC with {K} links: {took:?}");
    assert!(took.as_secs() < 5, "took {took:?}");
}

#[test]
fn unindexed_path_inside_root_returns_empty_and_outside_returns_unsupported() {
    let w = open(&[("a.md", "[[b]]\n"), ("b.md", "")]);

    // Unindexed / missing path inside the root: empty, not an error.
    let missing = v("not-indexed.md");
    assert!(w.links_from(&missing).unwrap().is_empty());
    assert!(w.links_to(&missing).unwrap().is_empty());
    assert!(w.related(&missing).unwrap().is_empty());

    // Outside the root: Unsupported for all path-taking graph queries.
    let outside = Path::new("/elsewhere/x.md");
    assert_eq!(
        w.links_from(outside).unwrap_err().kind(),
        ErrorKind::Unsupported
    );
    assert_eq!(
        w.links_to(outside).unwrap_err().kind(),
        ErrorKind::Unsupported
    );
    assert_eq!(
        w.related(outside).unwrap_err().kind(),
        ErrorKind::Unsupported
    );
}
