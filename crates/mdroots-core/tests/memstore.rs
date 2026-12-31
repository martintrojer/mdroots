use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use mdroots_core::{
    AnchorStatus, Cancel, DiagCode, DiagnosticPolicy, ErrorKind, FileSystem, FsKind, MemFs,
    MemStore, Meta, StdFs,
};
use mdroots_resolve::dialect::{LinkStyle, link_style};
use mdroots_resolve::keys::{KeyKind, KeyLookup, ResolveStep};
use mdroots_resolve::ladder::{LinkStatus, Resolution};
use mdroots_syntax::{Anchor, Context, Link};

fn corpus(name: &str) -> MemStore {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/corpus")
        .join(name);
    MemStore::open(Arc::new(StdFs), root, &Cancel::new()).unwrap()
}

fn mem(fs: MemFs) -> MemStore {
    MemStore::open(Arc::new(fs), PathBuf::from("/"), &Cancel::new()).unwrap()
}

/// The resolution of the only link in `from` whose raw target is `raw`.
fn link(s: &MemStore, from: &str, raw: &str) -> (Link, Resolution) {
    let mut hits: Vec<(Link, Resolution)> = s
        .links(from)
        .into_iter()
        .filter(|(l, _)| l.target().raw() == raw)
        .collect();
    assert!(!hits.is_empty(), "no link {raw:?} in {from}");
    hits.swap_remove(0)
}

/// Raw targets of the links in `rel` that the diagnostics policy reports
/// with `code`, in source order.
fn diagnosed(s: &MemStore, rel: &str, code: DiagCode) -> Vec<String> {
    let links = s.links(rel);
    DiagnosticPolicy::for_store(s, false)
        .diagnostics(s, rel)
        .into_iter()
        .filter(|d| d.code == code)
        .map(|d| {
            let (l, _) = links.iter().find(|(l, _)| l.range == d.range).unwrap();
            l.target().raw().to_owned()
        })
        .collect()
}

/// Broken links in `rel`.
fn broken(s: &MemStore, rel: &str) -> Vec<String> {
    diagnosed(s, rel, DiagCode::BrokenLink)
}

/// Links in `rel` to one note in which their anchor is missing.
fn broken_anchors(s: &MemStore, rel: &str) -> Vec<String> {
    diagnosed(s, rel, DiagCode::BrokenAnchor)
}

fn froms(back: &[(String, Link)]) -> Vec<&str> {
    let mut v: Vec<&str> = back.iter().map(|(f, _)| f.as_str()).collect();
    v.dedup();
    v
}

#[test]
fn zkvault_resolutions() {
    let s = corpus("zkvault");
    assert!(s.skipped().is_empty(), "{:?}", s.skipped());
    assert!(s.files().any(|f| f == "org-archive/old.org"));
    assert!(s.files().is_sorted());

    // Root-relative wiki written in a subdirectory file.
    let (_, r) = link(&s, "journal/2026/W40.md", "reference/gardening");
    assert_eq!(r.status, LinkStatus::Resolved);
    assert_eq!(r.step, Some(ResolveStep::RootRelative));
    assert_eq!(r.targets, ["reference/gardening.md"]);

    // The duplicate W40 stem, written root-relative: step 2, one target.
    let (_, r) = link(&s, "journal/2026/W40.md", "journal/2025/W40");
    assert_eq!(r.step, Some(ResolveStep::RootRelative));
    assert_eq!(r.targets, ["journal/2025/W40.md"]);
    assert_eq!(r.status, LinkStatus::Resolved);

    // Gitignored cache/x.html exists on disk but is not markdown.
    let (_, r) = link(&s, "README.md", "cache/x.html");
    assert_eq!(r.status, LinkStatus::Unindexed);
    assert_eq!(r.targets, ["cache/x.html"]);

    // The broken link.
    let (_, r) = link(&s, "reference/composting.md", "reference/does-not-exist");
    assert_eq!(r.status, LinkStatus::Broken);
    assert!(broken(&s, "reference/composting.md").contains(&"reference/does-not-exist".to_owned()));

    // Org `[[T:1][x]]` expands through #+LINK to another scheme.
    let (_, r) = link(&s, "org-archive/old.org", "https://t/1");
    assert_eq!(r.status, LinkStatus::External);

    // Wiki candidates in inline code and fences are never broken.
    assert!(broken(&s, "reference/gardening.md").is_empty());
    assert!(broken(&s, "org-archive/old.org").is_empty());

    // Piped wiki: the left side resolves.
    let (l, r) = link(&s, "README.md", "reference/composting");
    assert_eq!(l.label(), Some("composting notes"));
    assert_eq!(r.targets, ["reference/composting.md"]);
    assert_eq!(r.status, LinkStatus::Resolved);
}

#[test]
fn notesvault_resolutions() {
    let s = corpus("notesvault");

    // Stem: the target is not in the linking file's directory.
    let (_, r) = link(&s, "README.md", "note-a");
    assert_eq!(r.step, Some(ResolveStep::Stem));
    assert_eq!(r.targets, ["notes/note-a.md"]);
    let (_, r) = link(&s, "references/paper-1.md", "note-a");
    assert_eq!(r.step, Some(ResolveStep::Stem));
    // Same directory: step 1 wins.
    let (_, r) = link(&s, "notes/note-b.md", "note-a");
    assert_eq!(r.step, Some(ResolveStep::FileRelative));

    // Piped links resolve on their target.
    let (l, r) = link(&s, "concepts/c.md", "b");
    assert_eq!(l.label(), Some("Concept B"));
    assert_eq!(r.targets, ["concepts/b.md"]);
    assert_eq!(r.status, LinkStatus::Resolved);

    // `[[project-scope]]` inside the README fence: a link, but never broken.
    let (l, _) = link(&s, "README.md", "project-scope");
    assert_eq!(l.context, Context::CodeBlock);
    assert!(broken(&s, "README.md").is_empty());
    // Nor does it make README a referrer of project-scope.
    assert!(s.backlinks("notes/project-scope.md").is_empty());

    assert_eq!(broken(&s, "references/paper-2.md"), ["missing-paper"]);

    // Backlinks list every referrer, in referencing contexts only
    // (note-b is listed for its prose `[[note-a|A]]`, not its inline code).
    let back = s.backlinks("notes/note-a.md");
    assert_eq!(
        froms(&back),
        [
            "README.md",
            "concepts/b.md",
            "notes/note-b.md",
            "notes/project-scope.md",
            "references/paper-1.md"
        ]
    );
    assert!(back.iter().all(|(_, l)| l.context != Context::InlineCode));
}

#[test]
fn bare_duplicate_stem_is_ambiguous() {
    let s = mem(MemFs::new()
        .with_file("journal/2025/W40.md", "# 2025")
        .with_file("journal/2026/W40.md", "# 2026")
        .with_file("notes/n.md", "See [[W40]] and [[journal/2026/W40]]."));
    let (_, r) = link(&s, "notes/n.md", "W40");
    assert_eq!(r.status, LinkStatus::Ambiguous);
    assert_eq!(r.step, Some(ResolveStep::Stem));
    assert_eq!(r.targets, ["journal/2025/W40.md", "journal/2026/W40.md"]);
    let (_, r) = link(&s, "notes/n.md", "journal/2026/W40");
    assert_eq!(r.step, Some(ResolveStep::RootRelative));
    assert_eq!(r.status, LinkStatus::Resolved);
    // Ambiguous links count as backlinks of each candidate.
    assert_eq!(froms(&s.backlinks("journal/2025/W40.md")), ["notes/n.md"]);
}

#[test]
fn stem_from_another_directory_and_backlink_pair() {
    let s = mem(MemFs::new()
        .with_file("a/one.md", "To [[two]].\n\n```\n[[gone]]\n```\n`[[gone]]`")
        .with_file(
            "b/two.md",
            "Back to [one](../a/one.md). Missing [[gone]].[^1]\n\n[^1]: x",
        ));
    let (_, r) = link(&s, "a/one.md", "two");
    assert_eq!(r.step, Some(ResolveStep::Stem));
    assert_eq!(r.targets, ["b/two.md"]);
    assert_eq!(froms(&s.backlinks("b/two.md")), ["a/one.md"]);
    assert_eq!(froms(&s.backlinks("a/one.md")), ["b/two.md"]);
    // Code and inline-code candidates are not broken; footnotes never are.
    assert!(broken(&s, "a/one.md").is_empty());
    assert_eq!(broken(&s, "b/two.md"), ["gone"]);
}

/// Backlinks of every note as (source, raw target, range).
fn all_backlinks(s: &MemStore) -> Vec<(String, String, String, std::ops::Range<usize>)> {
    s.files()
        .flat_map(|t| {
            s.backlinks(t)
                .into_iter()
                .map(move |(f, l)| (t.to_owned(), f, l.target().raw().to_owned(), l.range))
        })
        .collect()
}

#[test]
fn backlinks_after_an_overlay_match_a_fresh_store() {
    let fs = MemFs::new()
        .with_file("a.md", "[[b]] [[c]]\n")
        .with_file("b.md", "[[c]]\n")
        .with_file("c.md", "[[a]]\n");
    let mut s = mem(fs);
    // Built before the overlay, so the overlay must patch the cached index.
    assert_eq!(froms(&s.backlinks("b.md")), ["a.md"]);

    let text = "[[b]] and again [[b]]\n";
    s.set_overlay("c.md", text);
    let fresh = mem(MemFs::new()
        .with_file("a.md", "[[b]] [[c]]\n")
        .with_file("b.md", "[[c]]\n")
        .with_file("c.md", text));
    assert_eq!(all_backlinks(&s), all_backlinks(&fresh));
    let back = s.backlinks("b.md");
    assert_eq!(froms(&back), ["a.md", "c.md"]);
    assert_eq!(back.len(), 3, "both links from c.md, in link order");
    assert!(back[1].1.range.start < back[2].1.range.start);
    assert!(s.backlinks("a.md").is_empty());
}

#[test]
fn overlay_changes_links_and_backlinks() {
    let mut s = mem(MemFs::new()
        .with_file("a.md", "nothing")
        .with_file("sub/b.md", "# B"));
    assert!(s.links("a.md").is_empty());
    assert!(s.backlinks("sub/b.md").is_empty());

    s.set_overlay("a.md", "now [[b]]");
    let (_, r) = link(&s, "a.md", "b");
    assert_eq!(r.targets, ["sub/b.md"]);
    assert_eq!(froms(&s.backlinks("sub/b.md")), ["a.md"]);

    s.clear_overlay("a.md");
    assert!(s.links("a.md").is_empty());
    assert!(s.backlinks("sub/b.md").is_empty());

    // An overlay on a file with no disk copy adds it, and its keys.
    s.set_overlay("new/c.md", "# C\n[[a]]");
    assert!(s.files().any(|f| f == "new/c.md"));
    assert_eq!(froms(&s.backlinks("a.md")), ["new/c.md"]);
    s.set_overlay("a.md", "to [[c]]");
    assert_eq!(link(&s, "a.md", "c").1.targets, ["new/c.md"]);
    s.clear_overlay("new/c.md");
    assert!(!s.files().any(|f| f == "new/c.md"));
    assert_eq!(link(&s, "a.md", "c").1.status, LinkStatus::Broken);

    // Overlays re-key: a changed H1 is found by the new title only.
    assert_eq!(s.lookup(KeyKind::TitleSlug, "b"), ["sub/b.md"]);
    s.set_overlay("sub/b.md", "# Bee");
    assert!(s.lookup(KeyKind::TitleSlug, "b").is_empty());
    assert_eq!(s.lookup(KeyKind::TitleSlug, "bee"), ["sub/b.md"]);
    s.clear_overlay("sub/b.md");
    assert_eq!(s.lookup(KeyKind::TitleSlug, "b"), ["sub/b.md"]);
}

#[test]
fn binary_files_are_skipped() {
    let fs = MemFs::new()
        .with_file("ok.md", "fine")
        .with_file("bin.md", "a\0b")
        .with_file("org/x.org", "* H");
    let s = mem(fs);
    let skipped: Vec<(&str, ErrorKind)> = s
        .skipped()
        .iter()
        .map(|(p, e)| (p.as_str(), e.kind()))
        .collect();
    assert_eq!(skipped, [("bin.md", ErrorKind::Unsupported)]);
    assert_eq!(s.files().collect::<Vec<_>>(), ["ok.md", "org/x.org"]);
}

#[test]
fn cancelled_open_fails() {
    let c = Cancel::new();
    c.cancel();
    let err = MemStore::open(
        Arc::new(MemFs::new().with_file("a.md", "")),
        PathBuf::from("/"),
        &c,
    )
    .err()
    .unwrap();
    assert_eq!(err.kind(), ErrorKind::Cancelled);
}

#[test]
fn anchors_are_checked_separately_from_file_status() {
    let mut s = mem(MemFs::new()
        .with_file(
            "a.md",
            "[m](b.md#missing) [i](b.md#intro) [c](b.md#custom) [v](b.md#visible)\n\
             [[#Local]] [[#nowhere]] [[b#^blk]] [[b#^nope]] [u](u.md#x) [h](cache/x.html#y)\n\
             `[[b#gone]]`\n\n# Local\n",
        )
        .with_file("b.md", "# Intro\n\n## Visible {#custom}\n\ntext ^blk\n")
        .with_file("u1/u.md", "")
        .with_file("u2/u.md", "")
        .with_file("cache/x.html", "")
        .with_file(
            "org/o.org",
            "[[file:b.org::#cid]] [[file:b.org::#nope]] [[file:b.org::*Intro]]",
        )
        .with_file(
            "org/b.org",
            "* Intro\n:PROPERTIES:\n:CUSTOM_ID: cid\n:END:\n",
        ));

    // The file resolves either way: the anchor does not change the status.
    let (l, r) = link(&s, "a.md", "b.md#missing");
    assert_eq!(r.status, LinkStatus::Resolved);
    assert_eq!(
        s.check_anchor(&r.targets[0], l.target().anchor().unwrap()),
        AnchorStatus::Missing
    );
    assert!(broken(&s, "a.md").is_empty());

    // Missing headings and block ids, in prose only; the ambiguous u.md and
    // the unindexed html target are never listed.
    assert_eq!(
        broken_anchors(&s, "a.md"),
        ["b.md#missing", "#nowhere", "b#^nope"]
    );
    assert_eq!(
        s.check_anchor("b.md", &Anchor::Block("blk".into())),
        AnchorStatus::Found
    );
    assert_eq!(
        s.check_anchor("cache/x.html", &Anchor::Heading("y".into())),
        AnchorStatus::NotChecked
    );

    // Org custom ids; search anchors are not checked.
    assert_eq!(broken_anchors(&s, "org/o.org"), ["file:b.org::#nope"]);
    assert_eq!(
        s.check_anchor("org/b.org", &Anchor::Search("*Nope".into())),
        AnchorStatus::NotChecked
    );

    // A block id must end its line.
    assert_eq!(
        s.check_anchor("b.md", &Anchor::Block("bl".into())),
        AnchorStatus::Missing
    );
    // An overlay that adds the heading fixes the link (and drops the ones
    // it no longer has).
    s.set_overlay("b.md", "# Intro\n\n## Missing\n\ntext ^blk\n\nmore ^nope\n");
    assert_eq!(
        broken_anchors(&s, "a.md"),
        ["b.md#custom", "b.md#visible", "#nowhere"]
    );
    s.clear_overlay("b.md");
    assert_eq!(
        broken_anchors(&s, "a.md"),
        ["b.md#missing", "#nowhere", "b#^nope"]
    );
}

/// A [`FileSystem`] wrapper that counts `read` and `read_dir` calls.
struct Recording {
    inner: MemFs,
    reads: Mutex<Vec<PathBuf>>,
    read_dirs: AtomicUsize,
}

impl Recording {
    fn new(inner: MemFs) -> Arc<Self> {
        Arc::new(Recording {
            inner,
            reads: Mutex::new(Vec::new()),
            read_dirs: AtomicUsize::new(0),
        })
    }

    fn read_paths(&self) -> Vec<PathBuf> {
        self.reads.lock().unwrap().clone()
    }
}

impl FileSystem for Recording {
    fn read(&self, p: &Path) -> io::Result<(Arc<[u8]>, Meta)> {
        self.reads.lock().unwrap().push(p.to_path_buf());
        self.inner.read(p)
    }
    fn stat(&self, p: &Path) -> io::Result<Meta> {
        self.inner.stat(p)
    }
    fn read_dir(&self, p: &Path) -> io::Result<Vec<(String, Meta)>> {
        self.read_dirs.fetch_add(1, Ordering::SeqCst);
        self.inner.read_dir(p)
    }
    fn canonicalize(&self, p: &Path) -> io::Result<PathBuf> {
        self.inner.canonicalize(p)
    }
    fn case_sensitive(&self, dir: &Path) -> bool {
        self.inner.case_sensitive(dir)
    }
    fn fs_kind(&self, dir: &Path) -> FsKind {
        self.inner.fs_kind(dir)
    }
}

fn open_files(fs: Arc<Recording>, files: &[&str], force: &[&str]) -> MemStore {
    let files = files.iter().map(|s| s.to_string()).collect();
    let force: Vec<String> = force.iter().map(|s| s.to_string()).collect();
    MemStore::open_files(fs, PathBuf::from("/"), files, &force, &Cancel::new()).unwrap()
}

fn skipped(s: &MemStore) -> Vec<(&str, ErrorKind, &str)> {
    s.skipped()
        .iter()
        .map(|(p, e)| (p.as_str(), e.kind(), e.message()))
        .collect()
}

#[test]
fn open_files_indexes_exactly_the_listed_files() {
    let fs = Recording::new(
        MemFs::new()
            .with_file("a.md", "[[b]]")
            .with_file("sub/b.md", "# B")
            .with_file("unlisted.md", "")
            .with_file("notes.txt", "plain"),
    );
    let s = open_files(
        fs.clone(),
        &["sub/b.md", "a.md", "gone.md", "a.md", "notes.txt"],
        &[],
    );
    assert_eq!(
        s.files().collect::<Vec<_>>(),
        ["a.md", "notes.txt", "sub/b.md"]
    );
    let sk = skipped(&s);
    assert_eq!(sk.len(), 1);
    assert_eq!((sk[0].0, sk[0].1), ("gone.md", ErrorKind::Io));
    assert!(sk[0].2.starts_with("gone.md: "), "{}", sk[0].2);
    assert_eq!(fs.read_dirs.load(Ordering::SeqCst), 0);
    assert_eq!(link(&s, "a.md", "b").1.targets, ["sub/b.md"]);
}

#[test]
fn open_files_rejects_invalid_paths() {
    let fs = Recording::new(MemFs::new().with_file("a.md", "").with_file("d/b.md", ""));
    let s = open_files(
        fs.clone(),
        &[
            "",
            "/a.md",
            "./a.md",
            "d/../a.md",
            "d//b.md",
            "d/b.md/",
            "d/b.md",
        ],
        &[],
    );
    assert_eq!(s.files().collect::<Vec<_>>(), ["d/b.md"]);
    let sk = skipped(&s);
    let want: Vec<(&str, ErrorKind, String)> =
        ["", "./a.md", "/a.md", "d/../a.md", "d//b.md", "d/b.md/"]
            .into_iter()
            .map(|p| (p, ErrorKind::Unsupported, format!("{p}: invalid path")))
            .collect();
    let got: Vec<(&str, ErrorKind, String)> = sk
        .into_iter()
        .map(|(p, k, m)| (p, k, m.to_owned()))
        .collect();
    assert_eq!(got, want);
    assert_eq!(fs.read_paths(), [PathBuf::from("/d/b.md")]);
}

#[test]
fn dataless_files_are_skipped_unread_unless_forced() {
    let fs = Recording::new(
        MemFs::new()
            .with_file("a.md", "local")
            .with_file("cloud.md", "remote")
            .with_file("opened.md", "remote too")
            .with_dataless("cloud.md")
            .with_dataless("opened.md"),
    );
    let s = open_files(
        fs.clone(),
        &["a.md", "cloud.md", "opened.md"],
        &["opened.md"],
    );
    assert_eq!(s.files().collect::<Vec<_>>(), ["a.md", "opened.md"]);
    assert_eq!(
        skipped(&s),
        [(
            "cloud.md",
            ErrorKind::Unsupported,
            "cloud.md: dataless: not downloaded"
        )]
    );
    assert!(!fs.read_paths().contains(&PathBuf::from("/cloud.md")));
    assert!(fs.read_paths().contains(&PathBuf::from("/opened.md")));
}

#[test]
fn open_skips_dataless_without_reading() {
    let fs = Recording::new(
        MemFs::new()
            .with_file("a.md", "")
            .with_file("cloud.md", "")
            .with_file("cdir/x.md", "")
            .with_dataless("cloud.md")
            .with_dataless("cdir"),
    );
    let s = MemStore::open(fs.clone(), PathBuf::from("/"), &Cancel::new()).unwrap();
    assert_eq!(s.files().collect::<Vec<_>>(), ["a.md"]);
    assert!(s.skipped().is_empty());
    assert_eq!(fs.read_paths(), [PathBuf::from("/a.md")]);
}

#[test]
fn dataless_tool_config_is_not_read() {
    let fs = Recording::new(
        MemFs::new()
            .with_file(
                ".zk/config.toml",
                "[lsp.diagnostics]\ndead-link = \"error\"\n",
            )
            .with_dataless(".zk/config.toml")
            .with_file("a.md", ""),
    );
    let s = open_files(fs.clone(), &["a.md"], &[]);
    assert_eq!(fs.read_paths(), [PathBuf::from("/a.md")]);
    assert_eq!(s.conventions().dead_link_severity, None);
}

#[test]
fn cancelled_open_files_fails() {
    let c = Cancel::new();
    c.cancel();
    let fs = Recording::new(MemFs::new().with_file("a.md", ""));
    let err = MemStore::open_files(fs.clone(), PathBuf::from("/"), vec!["a.md".into()], &[], &c)
        .err()
        .unwrap();
    assert_eq!(err.kind(), ErrorKind::Cancelled);
    assert!(fs.read_paths().is_empty());
}

fn contents(v: &[(&str, &[u8])]) -> Vec<(String, Arc<[u8]>)> {
    v.iter()
        .map(|(p, b)| (p.to_string(), Arc::from(*b)))
        .collect()
}

#[test]
fn from_contents_parses_given_bytes_without_reading_notes() {
    let fs = Recording::new(
        MemFs::new()
            .with_file(
                ".zk/config.toml",
                "[lsp.diagnostics]\ndead-link = \"error\"\n",
            )
            .with_file("a.md", "stale disk text")
            .with_file("sub/b.md", "# Disk B"),
    );
    let s = MemStore::from_contents(
        fs.clone(),
        PathBuf::from("/"),
        contents(&[
            ("sub/b.md", b"# Cached B"),
            ("a.md", b"[[b]]"),
            ("a.md", b"duplicate"),
            ("bin.md", b"x\0y"),
            ("../out.md", b""),
        ]),
        &Cancel::new(),
    )
    .unwrap();
    assert_eq!(s.files().collect::<Vec<_>>(), ["a.md", "sub/b.md"]);
    assert_eq!(s.document("a.md").unwrap().source(), "[[b]]");
    assert_eq!(s.document("sub/b.md").unwrap().source(), "# Cached B");
    assert_eq!(link(&s, "a.md", "b").1.targets, ["sub/b.md"]);
    assert_eq!(
        skipped(&s),
        [
            (
                "../out.md",
                ErrorKind::Unsupported,
                "../out.md: invalid path"
            ),
            ("bin.md", ErrorKind::Unsupported, "bin.md: binary file"),
        ]
    );
    // Only the tool config was read, for convention detection.
    assert_eq!(fs.read_paths(), [PathBuf::from("/.zk/config.toml")]);
    assert!(s.conventions().dead_link_severity.is_some());
    assert_eq!(fs.read_dirs.load(Ordering::SeqCst), 0);
}

#[test]
fn cancelled_from_contents_fails() {
    let c = Cancel::new();
    c.cancel();
    let fs = Recording::new(MemFs::new());
    let err = MemStore::from_contents(fs, PathBuf::from("/"), contents(&[("a.md", b"")]), &c)
        .err()
        .unwrap();
    assert_eq!(err.kind(), ErrorKind::Cancelled);
}

#[test]
fn valid_rel_rejects_empty_absolute_and_dot_components() {
    use mdroots_core::valid_rel;
    assert!(valid_rel("a.md") && valid_rel("d/b.md"));
    for bad in ["", "/a.md", "./a.md", "d/../a.md", "d//b.md", "d/b.md/"] {
        assert!(!valid_rel(bad), "{bad}");
    }
}

fn change(p: &str, b: Option<&[u8]>) -> (String, Option<Arc<[u8]>>) {
    (p.to_owned(), b.map(Arc::from))
}

#[test]
fn apply_contents_replaces_adds_and_removes_in_place() {
    let fs = MemFs::new()
        .with_file("/a.md", "[[b]]\n")
        .with_file("/c.md", "# C\n");
    let mut s = mem(fs);
    assert_eq!(broken(&s, "a.md"), ["b"]);
    let changed = s.apply_contents(vec![
        change("b.md", Some(b"# B\n")),
        change("c.md", None),
        change("gone.md", None),
        change("a.md", Some(b"[[b]]\n")),
    ]);
    // a.md had these bytes already; gone.md was never indexed.
    assert_eq!(changed, ["b.md", "c.md"]);
    assert_eq!(s.files().collect::<Vec<_>>(), ["a.md", "b.md"]);
    // The caches were dropped: the link now resolves and has a backlink.
    assert!(broken(&s, "a.md").is_empty());
    assert_eq!(froms(&s.backlinks("b.md")), ["a.md"]);
}

#[test]
fn apply_contents_keeps_overlays_and_records_binary_files() {
    let mut s = mem(MemFs::new().with_file("/a.md", "disk\n"));
    s.set_overlay("a.md", "overlay\n");
    assert_eq!(
        s.apply_contents(vec![change("a.md", Some(b"new disk\n"))]),
        ["a.md"]
    );
    assert_eq!(s.document("a.md").unwrap().source(), "overlay\n");
    s.clear_overlay("a.md");
    assert_eq!(s.document("a.md").unwrap().source(), "new disk\n");
    // A binary file drops the note and is listed as skipped ...
    assert_eq!(
        s.apply_contents(vec![change("a.md", Some(b"\0bin"))]),
        ["a.md"]
    );
    assert!(s.document("a.md").is_none());
    assert_eq!(s.skipped().len(), 1);
    // ... until it is text again.
    s.apply_contents(vec![change("a.md", Some(b"text\n"))]);
    assert!(s.skipped().is_empty());
    assert_eq!(s.document("a.md").unwrap().source(), "text\n");
}

// --- vote --------------------------------------------------------------

/// The notes of a corpus root in a `MemFs` at `/`, without its tool config
/// (`.zk/`, dotfiles): a root the vote alone decides.
fn corpus_without_config(name: &str) -> MemStore {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/corpus")
        .join(name);
    let mut fs = MemFs::new();
    let mut dirs = vec![PathBuf::new()];
    while let Some(dir) = dirs.pop() {
        for e in std::fs::read_dir(root.join(&dir)).unwrap() {
            let e = e.unwrap();
            let name = e.file_name().into_string().unwrap();
            if name.starts_with('.') {
                continue;
            }
            let rel = dir.join(&name);
            if e.file_type().unwrap().is_dir() {
                dirs.push(rel);
            } else if name.ends_with(".md") {
                let text = std::fs::read_to_string(e.path()).unwrap();
                fs = fs.with_file(&format!("/{}", rel.display()), &text);
            }
        }
    }
    mem(fs)
}

#[test]
fn zkvault_vote_is_root_relative_wiki() {
    let s = corpus("zkvault");
    let v = s.vote();
    assert!(v.explicit_links > 0);
    assert!(v.wiki_share >= 0.5, "{v:?}");
    assert_eq!(v.insert_style, Some(ResolveStep::RootRelative));
    // Its config says the same: `link-format = "wiki"`.
    assert_eq!(link_style(s.conventions(), &v), LinkStyle::WikiPath);
}

#[test]
fn obsidian_shaped_vault_votes_wiki_stem() {
    // Bare stems to root-level notes resolve by joining the root, but they
    // are stem links, not root-relative ones. No `.obsidian` marker: the
    // vote alone decides.
    let s = mem(MemFs::new()
        .with_file("/top.md", "# Top\n")
        .with_file("/other.md", "# Other\n")
        .with_file("/x/one.md", "# One\n\n[[top]] [[other]]\n")
        .with_file("/y/two.md", "# Two\n\n[[top]] [[one]]\n"));
    let v = s.vote();
    assert_eq!(v.explicit_links, 4);
    assert_eq!(v.insert_style, Some(ResolveStep::Stem), "{v:?}");
    assert_eq!(link_style(s.conventions(), &v), LinkStyle::WikiStem);
}

#[test]
fn notesvault_config_wins_and_its_majority_is_wiki_stem() {
    let s = corpus("notesvault");
    // `link-format = "wiki"`: zk's root-relative wiki links.
    assert_eq!(link_style(s.conventions(), &s.vote()), LinkStyle::WikiPath);

    let bare = corpus_without_config("notesvault");
    assert!(bare.conventions().markers.is_empty());
    let v = bare.vote();
    // Bare stems: same-directory ones stop at step 1, the rest at Stem;
    // either way not root-relative.
    assert_eq!(v.insert_style, Some(ResolveStep::FileRelative), "{v:?}");
    assert!(v.wiki_share >= 0.5, "{v:?}");
    assert_eq!(link_style(bare.conventions(), &v), LinkStyle::WikiStem);
}

#[test]
fn vote_counts_referencing_non_external_links_only() {
    let s = mem(MemFs::new()
        .with_file(
            "/a.md",
            "# A\n\n[b](b.md) <https://example.com> `[[b]]`\n\n```\n[[b]]\n```\n",
        )
        .with_file("/b.md", "# B\n"));
    let v = s.vote();
    assert_eq!(v.explicit_links, 1);
    assert_eq!(v.wiki_share, 0.0);
    assert_eq!(v.md_suffix_share, 1.0);
    assert_eq!(v.insert_style, Some(ResolveStep::FileRelative));
    assert!(v.h1_is_title);
}

#[test]
fn vote_cache_is_updated_by_set_overlay() {
    let mut s = mem(MemFs::new()
        .with_file("/a.md", "[b](b.md)\n")
        .with_file("/b.md", ""));
    assert_eq!(s.vote().wiki_share, 0.0);
    s.set_overlay("a.md", "[[b]] [[b]]\n");
    let v = s.vote();
    assert_eq!(v.wiki_share, 1.0);
    assert_eq!(v.explicit_links, 2);
    s.clear_overlay("a.md");
    assert_eq!(s.vote().wiki_share, 0.0);
}

#[test]
fn code_dirs_extend_code_mention_lookup() {
    let fs = MemFs::new()
        .with_file("/p/notes/docs/a.md", "`src/main.rs:12` `lib.rs`\n")
        .with_file("/p/notes/docs/lib.rs", "")
        .with_file("/p/src/main.rs", "")
        .with_file("/p/lib.rs", "");
    let mut s = MemStore::open(Arc::new(fs), PathBuf::from("/p/notes"), &Cancel::new()).unwrap();

    let (_, r) = link(&s, "docs/a.md", "src/main.rs:12");
    assert_eq!(r.status, LinkStatus::Unchecked);
    assert!(r.targets.is_empty());

    s.set_code_dirs(vec!["..".to_owned()]);
    assert_eq!(s.code_dirs(), [".."]);
    let (_, r) = link(&s, "docs/a.md", "src/main.rs:12");
    assert_eq!(r.status, LinkStatus::Unindexed);
    assert_eq!(r.targets, ["../src/main.rs"]);
    // The linking note's dir wins over a code dir.
    let (_, r) = link(&s, "docs/a.md", "lib.rs");
    assert_eq!(r.targets, ["docs/lib.rs"]);

    s.set_code_dirs(Vec::new());
    let (_, r) = link(&s, "docs/a.md", "src/main.rs:12");
    assert_eq!(r.status, LinkStatus::Unchecked);
}

// --- ordering under note-id reuse ---------------------------------------

/// A store whose later notes reuse the slots of deleted ones: every
/// path-sorted answer must stay path-sorted, whatever the slot order.
fn store_with_reused_slots() -> MemStore {
    let note = "---\naliases: [shared]\n---\n# T\n[[target]] #tag\n";
    let mut fs = MemFs::new().with_file("/target.md", "# Target\n");
    for n in ["a", "b", "c", "m", "n"] {
        fs = fs.with_file(&format!("/{n}-note.md"), note);
    }
    let mut s = mem(fs);
    // Free the first slots, then add notes that sort before and after
    // the survivors, from disk and as overlays.
    s.apply_contents(vec![change("a-note.md", None), change("b-note.md", None)]);
    s.apply_contents(vec![
        change("z-note.md", Some(note.as_bytes())),
        change("d-note.md", Some(note.as_bytes())),
    ]);
    s.set_overlay("0-note.md", note);
    s.set_overlay("y-note.md", note);
    s
}

const REUSED: [&str; 7] = [
    "0-note.md",
    "c-note.md",
    "d-note.md",
    "m-note.md",
    "n-note.md",
    "y-note.md",
    "z-note.md",
];

#[test]
fn files_stay_path_sorted_after_slot_reuse() {
    let s = store_with_reused_slots();
    let mut want: Vec<&str> = REUSED.to_vec();
    want.push("target.md");
    want.sort();
    assert_eq!(s.files().collect::<Vec<_>>(), want);
}

#[test]
fn lookup_and_partial_stay_path_sorted_after_slot_reuse() {
    let s = store_with_reused_slots();
    assert_eq!(s.lookup(KeyKind::TitleSlug, "t"), REUSED);
    assert_eq!(s.lookup(KeyKind::Alias, "shared"), REUSED);
    // Stem matches first ...
    assert_eq!(s.partial("-note"), REUSED);
    // ... and paths only when no stem matches.
    let mut s = s;
    s.set_overlay("dir/x.md", "x\n");
    s.set_overlay("dir/w.md", "w\n");
    assert_eq!(s.partial("dir/"), ["dir/w.md", "dir/x.md"]);
    assert_eq!(s.partial("x"), ["dir/x.md"]);
}

#[test]
fn backlinks_stay_path_sorted_after_slot_reuse() {
    let s = store_with_reused_slots();
    assert_eq!(froms(&s.backlinks("target.md")), REUSED);
    assert_eq!(s.backlinks("target.md").len(), REUSED.len());
}

#[test]
fn overlay_that_changes_keys_restores_disk_keys_when_cleared() {
    let mut s = mem(MemFs::new().with_file(
        "/n.md",
        "---\nid: disk-id\naliases: [old]\n---\n# Disk Title\n",
    ));
    s.set_overlay("n.md", "---\nid: new-id\naliases: [new]\n---\n# Over\n");
    assert!(s.lookup(KeyKind::Alias, "old").is_empty());
    assert!(s.lookup(KeyKind::Id, "disk-id").is_empty());
    assert_eq!(s.lookup(KeyKind::Alias, "new"), ["n.md"]);
    assert_eq!(s.lookup(KeyKind::Id, "new-id"), ["n.md"]);
    // Disk changes under the overlay do not show until it is cleared.
    s.apply_contents(vec![change(
        "n.md",
        Some(b"---\naliases: [disk2]\n---\n# Disk Title\n"),
    )]);
    assert!(s.lookup(KeyKind::Alias, "disk2").is_empty());
    assert_eq!(s.lookup(KeyKind::Alias, "new"), ["n.md"]);
    s.clear_overlay("n.md");
    assert!(s.lookup(KeyKind::Alias, "new").is_empty());
    assert!(s.lookup(KeyKind::Id, "new-id").is_empty());
    assert_eq!(s.lookup(KeyKind::Alias, "disk2"), ["n.md"]);
    assert_eq!(s.lookup(KeyKind::TitleSlug, "disk-title"), ["n.md"]);
    assert_eq!(s.lookup(KeyKind::Stem, "n"), ["n.md"]);
    // An overlay-only note leaves no keys behind.
    s.set_overlay("o.md", "---\naliases: [gone]\n---\n");
    assert_eq!(s.lookup(KeyKind::Alias, "gone"), ["o.md"]);
    s.clear_overlay("o.md");
    assert!(s.lookup(KeyKind::Alias, "gone").is_empty());
    assert!(s.lookup(KeyKind::Stem, "o").is_empty());
    assert!(s.partial("o").is_empty());
}

#[test]
fn a_folded_code_mention_spelling_is_not_a_backlink() {
    // On a case-insensitive fs a code mention resolves to the spelling it
    // was written in, not the indexed one; code mentions are inline code,
    // which never counts as a reference, so neither spelling gets one.
    let fs = MemFs::new()
        .case_insensitive()
        .with_file("/Notes/A.md", "# A\n")
        .with_file("/b.md", "see `notes/a.md`\n")
        .with_file("/c.md", "[[A]]\n");
    let s = mem(fs);
    let (l, r) = link(&s, "b.md", "notes/a.md");
    assert_eq!(l.context, Context::InlineCode);
    assert_eq!(r.status, LinkStatus::Resolved);
    assert_eq!(r.targets, ["notes/a.md"]);
    assert!(s.backlinks("notes/a.md").is_empty());
    assert_eq!(froms(&s.backlinks("Notes/A.md")), ["c.md"]);
}

// --- incremental cache differential tests -------------------------------

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn range(&mut self, n: usize) -> usize {
        (self.next() as usize) % n
    }

    fn pick<'a, T>(&mut self, slice: &'a [T]) -> &'a T {
        &slice[self.range(slice.len())]
    }
}

#[derive(Clone)]
struct NoteHeader {
    fm: String,
    first_h1: Option<String>,
}

fn gen_header(rng: &mut Rng) -> NoteHeader {
    let fm = match rng.range(5) {
        0 => String::new(),
        1 => format!("---\ntitle: Title {}\n---\n", rng.range(4)),
        2 => format!("---\nid: id-{}\n---\n", rng.range(4)),
        3 => format!(
            "---\naliases: [al-{}, al-{}]\n---\n",
            rng.range(4),
            rng.range(4)
        ),
        _ => format!(
            "---\ntitle: T{}\nid: id-{}\naliases: [al-{}]\nslug: /s/{}/\n---\n",
            rng.range(3),
            rng.range(3),
            rng.range(3),
            rng.range(3),
        ),
    };
    let first_h1 = match rng.range(3) {
        0 => None,
        _ => Some(format!("# Heading {}\n", rng.range(4))),
    };
    NoteHeader { fm, first_h1 }
}

fn gen_body(rng: &mut Rng) -> String {
    const LINKS: &[&str] = &[
        "[[a]]",
        "[[b]]",
        "[[c]]",
        "[[sub/c]]",
        "[[sub/d|D]]",
        "[[other/c]]",
        "[[deep/sub/e]]",
        "[[missing]]",
        "[[al-0]]",
        "[[id-0]]",
        "[m](a.md)",
        "[m](../a.md)",
        "[m](sub/c.md)",
        "[m](b)",
        "[m](assets/pic.png)",
        "[m](nope.md)",
        "[ext](https://example.com)",
        "`[[a]]`",
        "[^fn1]",
    ];
    const TAGS: &[&str] = &["#alpha", "#beta", "#gamma", "#delta", "#epsilon"];

    let mut out = String::new();
    // Optional second H1 (tests h1_is_title without changing first H1 key).
    if rng.range(4) == 0 {
        out.push_str("# Second H1\n\n");
    }
    // Optional H2s.
    for i in 0..rng.range(3) {
        out.push_str(&format!("## Sub {i} {}\n\n", rng.range(5)));
    }
    // Prose + links.
    let n_links = rng.range(6);
    for i in 0..n_links {
        out.push_str(&format!("word{i} {} ", rng.pick(LINKS)));
    }
    out.push('\n');
    // Tags (with possible duplicates in the same doc).
    let n_tags = rng.range(4);
    for _ in 0..n_tags {
        out.push_str(rng.pick::<&str>(TAGS));
        out.push(' ');
    }
    out.push('\n');
    // Optional code block with link-like text (must be ignored).
    if rng.range(3) == 0 {
        out.push_str("```\n[[a]] [m](b.md)\n```\n");
    }
    out
}

fn render_note(h: &NoteHeader, body: &str) -> String {
    let mut s = h.fm.clone();
    if let Some(h1) = &h.first_h1 {
        s.push_str(h1);
        s.push('\n');
    }
    s.push_str(body);
    s
}

fn fresh_store_from(
    fs: Arc<MemFs>,
    disk: &std::collections::BTreeMap<String, String>,
    overlays: &std::collections::BTreeMap<String, String>,
) -> MemStore {
    let contents: Vec<(String, Arc<[u8]>)> = disk
        .iter()
        .map(|(p, text)| (p.clone(), Arc::from(text.as_bytes())))
        .collect();
    let mut s = MemStore::from_contents(fs, PathBuf::from("/"), contents, &Cancel::new()).unwrap();
    for (p, text) in overlays {
        s.set_overlay(p, text);
    }
    s
}

#[test]
fn incremental_caches_match_fresh_store_over_1000_randomized_steps() {
    use std::collections::BTreeMap;

    const POOL: &[&str] = &[
        "a.md",
        "b.md",
        "sub/c.md",
        "sub/d.md",
        "other/c.md",
        "deep/sub/e.md",
        "f.md",
        "g.md",
    ];

    let mut rng = Rng(0x5eed_cafe_1234_5678);
    let mut disk: BTreeMap<String, String> = BTreeMap::new();
    let mut overlays: BTreeMap<String, String> = BTreeMap::new();
    let mut headers: BTreeMap<String, NoteHeader> = BTreeMap::new();

    // Seed initial notes.
    for &p in &POOL[..5] {
        let h = gen_header(&mut rng);
        let body = gen_body(&mut rng);
        disk.insert(p.to_owned(), render_note(&h, &body));
        headers.insert(p.to_owned(), h);
    }

    let fs = Arc::new(MemFs::new().with_file("/assets/pic.png", "png"));
    let mut store = fresh_store_from(fs.clone(), &disk, &overlays);

    for step in 0..1000 {
        let path = (*rng.pick(POOL)).to_owned();
        let op = rng.range(10);
        match op {
            // Same-key overlay edit (high frequency: exercises incremental patching).
            0..=3 => {
                let h = headers
                    .entry(path.clone())
                    .or_insert_with(|| gen_header(&mut rng))
                    .clone();
                let body = gen_body(&mut rng);
                let text = render_note(&h, &body);
                overlays.insert(path.clone(), text.clone());
                store.set_overlay(&path, &text);
            }
            // Key-changing overlay edit.
            4 => {
                let h = gen_header(&mut rng);
                let body = gen_body(&mut rng);
                let text = render_note(&h, &body);
                headers.insert(path.clone(), h);
                overlays.insert(path.clone(), text.clone());
                store.set_overlay(&path, &text);
            }
            // Clear overlay.
            5 => {
                overlays.remove(&path);
                store.clear_overlay(&path);
            }
            // Same-key disk edit via apply_contents.
            6..=7 => {
                let h = headers
                    .entry(path.clone())
                    .or_insert_with(|| gen_header(&mut rng))
                    .clone();
                let body = gen_body(&mut rng);
                let text = render_note(&h, &body);
                disk.insert(path.clone(), text.clone());
                store.apply_contents(vec![(path, Some(Arc::from(text.as_bytes())))]);
            }
            // Key-changing disk edit (or add) via apply_contents.
            8 => {
                let h = gen_header(&mut rng);
                let body = gen_body(&mut rng);
                let text = render_note(&h, &body);
                headers.insert(path.clone(), h);
                disk.insert(path.clone(), text.clone());
                store.apply_contents(vec![(path, Some(Arc::from(text.as_bytes())))]);
            }
            // Delete from disk via apply_contents (forces NoteId reuse).
            _ => {
                disk.remove(&path);
                store.apply_contents(vec![(path, None)]);
            }
        }

        let fresh = fresh_store_from(fs.clone(), &disk, &overlays);
        assert_eq!(
            store.files().collect::<Vec<_>>(),
            fresh.files().collect::<Vec<_>>(),
            "step {step}: files mismatch"
        );
        assert_eq!(
            all_backlinks(&store),
            all_backlinks(&fresh),
            "step {step}: backlinks mismatch"
        );
        assert_eq!(
            store.policy(false),
            fresh.policy(false),
            "step {step}: policy(false) mismatch"
        );
        assert_eq!(
            store.policy(true),
            fresh.policy(true),
            "step {step}: policy(true) mismatch"
        );
        assert_eq!(store.vote(), fresh.vote(), "step {step}: vote mismatch");
    }
}

#[test]
fn partial_cache_population_matches_fresh_store() {
    use std::collections::BTreeMap;

    let mut disk: BTreeMap<String, String> = BTreeMap::new();
    disk.insert("a.md".into(), "# A\n\n[[b]] #one #two\n".into());
    disk.insert("b.md".into(), "# B\n\n[a](a.md) #three\n".into());
    disk.insert(
        "c.md".into(),
        "# C\n\n[[missing]] [p](assets/pic.png)\n".into(),
    );
    let fs = Arc::new(MemFs::new().with_file("/assets/pic.png", "png"));
    let mut overlays: BTreeMap<String, String> = BTreeMap::new();
    let mut store = fresh_store_from(fs.clone(), &disk, &overlays);

    // Populate ONLY backlinks, then do same-key edits.
    let _ = store.backlinks("b.md");
    overlays.insert("a.md".into(), "# A\n\n[[b]] [[c]] #one #two #four\n".into());
    store.set_overlay("a.md", overlays.get("a.md").unwrap());
    let fresh = fresh_store_from(fs.clone(), &disk, &overlays);
    assert_eq!(all_backlinks(&store), all_backlinks(&fresh));

    // Populate ONLY policy(false) next, edit again, then check policy(true) & vote.
    let _ = store.policy(false);
    overlays.insert("b.md".into(), "# B\n\n[[a]] [[missing]]\n".into());
    store.set_overlay("b.md", overlays.get("b.md").unwrap());
    let fresh = fresh_store_from(fs.clone(), &disk, &overlays);
    assert_eq!(store.policy(false), fresh.policy(false));
    assert_eq!(store.policy(true), fresh.policy(true));
    assert_eq!(store.vote(), fresh.vote());
    assert_eq!(all_backlinks(&store), all_backlinks(&fresh));
}

#[test]
fn heading_index_precedence_and_edge_cases() {
    use mdroots_core::memstore::heading_index;
    use mdroots_syntax::{Dialect, parse};

    // `# X {#b}` (idx 0, id "b") then `# B` (idx 1, slug "b"): `#b` must return 0.
    let doc = parse("# X {#b}\n# B\n", Dialect::Markdown);
    assert_eq!(heading_index(&doc, &Anchor::Heading("b".into())), Some(0));
    // CustomId matches id/custom_id, never a slug.
    assert_eq!(heading_index(&doc, &Anchor::CustomId("b".into())), Some(0));
    let slug_only = parse("# B\n", Dialect::Markdown);
    assert_eq!(
        heading_index(&slug_only, &Anchor::CustomId("b".into())),
        None
    );

    // `# a b` (idx 0, slug "a-b") then `# a20b` (idx 1, slug "a20b"):
    // `#a%20b` must return 0 (decoded form matches earlier heading than raw slug).
    let doc = parse("# a b\n# a20b\n", Dialect::Markdown);
    assert_eq!(
        heading_index(&doc, &Anchor::Heading("a%20b".into())),
        Some(0)
    );

    // Empty slug (`# !!!` has slug `""`) is NOT skipped.
    let doc = parse("# !!!\n# Next\n", Dialect::Markdown);
    assert_eq!(heading_index(&doc, &Anchor::Heading("".into())), Some(0));
    assert_eq!(heading_index(&doc, &Anchor::Heading("!!!".into())), Some(0));

    // Org `:ID:` and `:CUSTOM_ID:` share `by_id` with first heading winning.
    let org = parse(
        "* One\n:PROPERTIES:\n:CUSTOM_ID: dup\n:END:\n* Two\n:PROPERTIES:\n:ID: dup\n:END:\n* SlugOnly\n",
        Dialect::Org,
    );
    assert_eq!(
        heading_index(&org, &Anchor::CustomId("dup".into())),
        Some(0)
    );
    assert_eq!(
        heading_index(&org, &Anchor::CustomId("slugonly".into())),
        None
    );
}

#[test]
fn block_id_edge_cases() {
    let fs = MemFs::new().with_file(
        "/doc.md",
        concat!(
            "---\nkey: val ^fm-id\n---\n",
            "bare ^\n",
            "double ^^a\n",
            "glued foo^a\n",
            "nbsp\u{00a0}^uni\u{3000}\n",
            "case ^MyBlock\n",
            "```\ncode ^in-code\n```\n",
        ),
    );
    let s = mem(fs);
    assert_eq!(
        s.check_anchor("doc.md", &Anchor::Block("".into())),
        AnchorStatus::Found
    );
    assert_eq!(
        s.check_anchor("doc.md", &Anchor::Block("^a".into())),
        AnchorStatus::Found
    );
    assert_eq!(
        s.check_anchor("doc.md", &Anchor::Block("a".into())),
        AnchorStatus::Missing
    );
    assert_eq!(
        s.check_anchor("doc.md", &Anchor::Block("uni".into())),
        AnchorStatus::Found
    );
    assert_eq!(
        s.check_anchor("doc.md", &Anchor::Block("MyBlock".into())),
        AnchorStatus::Found
    );
    assert_eq!(
        s.check_anchor("doc.md", &Anchor::Block("myblock".into())),
        AnchorStatus::Missing
    );
    assert_eq!(
        s.check_anchor("doc.md", &Anchor::Block("fm-id".into())),
        AnchorStatus::Found
    );
    assert_eq!(
        s.check_anchor("doc.md", &Anchor::Block("in-code".into())),
        AnchorStatus::Found
    );
}

#[test]
fn backlinks_direct_elem_idx_with_interleaved_elements() {
    let fs = MemFs::new()
        .with_file("/target.md", "# Target\n")
        .with_file(
            "/src.md",
            "## H2\n#tag1 [[target]] #tag2\n## H2b\n[ref][r] [[target#target]]\n\n[r]: target.md\n",
        );
    let s = mem(fs);
    let bl = s.backlinks("target.md");
    assert_eq!(bl.len(), 4);
    assert!(bl.iter().all(|(from, _)| from == "src.md"));
    let raws: Vec<&str> = bl.iter().map(|(_, l)| l.target().raw()).collect();
    assert_eq!(raws, ["target", "target.md", "target#target", "target.md"]);
}
