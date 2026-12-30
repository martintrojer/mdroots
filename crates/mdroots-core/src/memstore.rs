//! An in-memory index of one root: every note parsed, its keys indexed, and
//! link queries answered through the resolve ladder. The store `default-features
//! = false` embedders and tests use (docs/specs/library.md §2).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use mdroots_resolve::dialect::{RootConventions, VoteResult, detect};
use mdroots_resolve::env::ResolveEnv;
use mdroots_resolve::keys::{KeyKind, KeyLookup, ResolveStep, doc_keys};
use mdroots_resolve::ladder::{LinkStatus, Resolution, ResolveCtx, resolve};
use mdroots_resolve::normalize::percent_decode;
use mdroots_syntax::{
    Anchor, Confidence, Context, Dialect, Document, Element, Link, LinkKind, ParseOptions,
    TagSyntax, parse_bytes, parse_with, slug,
};

use crate::cancel::Cancel;
use crate::diagnostics::{DiagnosticPolicy, policy_from_counts, policy_note_counts};
use crate::error::{Error, ErrorKind};
use crate::fs::FileSystem;

/// Config files larger than this are ignored by dialect detection.
const MAX_CONFIG: usize = 256 * 1024;

/// A note's disk parse and editor overlay; the overlay wins. Its keys are
/// not stored: [`doc_keys`] recomputes them from the current parse when the
/// note changes.
#[derive(Default)]
struct Entry {
    disk: Option<Document>,
    overlay: Option<Document>,
}

impl Entry {
    fn current(&self) -> Option<&Document> {
        self.overlay.as_ref().or(self.disk.as_ref())
    }
}

/// A note's index in [`MemStore::slots`]: stable while the note is indexed,
/// reused after it is dropped, so ids say nothing about path order.
type NoteId = u32;

/// An indexed note: its path (shared with [`MemStore::paths`]) and entry.
struct Slot {
    path: Arc<str>,
    entry: Box<Entry>,
}

/// Key -> the notes found by it, unsorted and without duplicates.
type Postings = HashMap<Box<str>, Vec<NoteId>>;

/// [`ResolveEnv`] over a [`FileSystem`] and a root.
struct FsEnv {
    fs: Arc<dyn FileSystem>,
    root: PathBuf,
    case_sensitive: bool,
    home: Option<PathBuf>,
}

impl ResolveEnv for FsEnv {
    fn exists(&self, root_rel: &str) -> bool {
        self.fs.stat(&self.root.join(root_rel)).is_ok()
    }

    fn is_file(&self, root_rel: &str) -> bool {
        self.fs
            .stat(&self.root.join(root_rel))
            .is_ok_and(|m| m.is_file)
    }

    fn case_sensitive(&self) -> bool {
        self.case_sensitive
    }

    fn home_dir(&self) -> Option<&Path> {
        self.home.as_deref()
    }

    fn read_config(&self, root_rel: &str) -> Option<String> {
        let p = self.root.join(root_rel);
        let meta = self.fs.stat(&p).ok()?;
        // A cloud placeholder: reading it would start a download.
        if meta.dataless || meta.size > MAX_CONFIG as u64 {
            return None;
        }
        let (bytes, _) = self.fs.read(&p).ok()?;
        (bytes.len() <= MAX_CONFIG)
            .then(|| String::from_utf8(bytes.to_vec()).ok())
            .flatten()
    }
}

/// Whether a link's anchor exists in its target. Reported separately from
/// the link status, which depends only on the file.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnchorStatus {
    /// Not checkable: org search anchors, or the target is not an indexed note.
    NotChecked,
    Found,
    Missing,
}

/// A link that reaches a note: (source note, index of the [`Element::Link`]
/// in the source's [`Document::elements`]).
type Backlink = (NoteId, usize);

/// Target note -> the links that reach it, sorted by source path, then
/// link order, plus deduplicated non-self forward (`out_edges`) and reverse
/// (`in_edges`) adjacency lists for link-graph queries. Ids are those of the
/// store the index was built from; same-key edits patch it in place, while
/// adds, deletes, and key-changing edits drop it.
struct Backlinks {
    /// Indexed by the target's [`NoteId`]. Every target of a counted
    /// Resolved or Ambiguous link is an indexed path: code mentions, the one
    /// resolution that keeps a written spelling, are inline code and never
    /// count (`counts`).
    by_target: Vec<Vec<Backlink>>,
    /// Indexed by the source's [`NoteId`]. Deduplicated target ids currently
    /// containing at least one backlink from this source (including self).
    outgoing: Vec<Vec<NoteId>>,
    /// Indexed by the source's [`NoteId`]: deduplicated targets excluding
    /// self-links, sorted by [`NoteId`] for O(log deg) membership checks.
    out_edges: Vec<Vec<NoteId>>,
    /// Indexed by the target's [`NoteId`]: deduplicated sources excluding
    /// self-links, in source path order.
    in_edges: Vec<Vec<NoteId>>,
}

impl Backlinks {
    fn patch(
        &mut self,
        id: NoteId,
        rel: &str,
        edges: Vec<(NoteId, usize)>,
        slots: &[Option<Slot>],
    ) {
        let old_targets = std::mem::take(&mut self.outgoing[id as usize]);
        for to in old_targets {
            self.by_target[to as usize].retain(|&(from, _)| from != id);
        }
        let old_out = std::mem::take(&mut self.out_edges[id as usize]);
        for to in old_out {
            self.in_edges[to as usize].retain(|&from| from != id);
        }
        let out_targets = &mut self.outgoing[id as usize];
        let out_edges = &mut self.out_edges[id as usize];
        let mut rest = edges.as_slice();
        while let Some(&(to, _)) = rest.first() {
            let n = rest.partition_point(|&(t, _)| t == to);
            let run = &rest[..n];
            rest = &rest[n..];
            out_targets.push(to);
            let bucket = &mut self.by_target[to as usize];
            let pos = bucket.partition_point(|&(from, _)| {
                let p = &*slots[from as usize]
                    .as_ref()
                    .expect("an indexed note has a slot")
                    .path;
                p < rel
            });
            bucket.splice(pos..pos, run.iter().map(|&(_, i)| (id, i)));
            if to != id {
                out_edges.push(to);
                let in_bucket = &mut self.in_edges[to as usize];
                let in_pos = in_bucket.partition_point(|&from| {
                    let p = &*slots[from as usize]
                        .as_ref()
                        .expect("an indexed note has a slot")
                        .path;
                    p < rel
                });
                in_bucket.insert(in_pos, id);
            }
        }
    }
}

/// Cached [`DiagnosticPolicy`] plus per-note `(total, resolved)` counts so
/// same-key edits update the totals incrementally without re-resolving old
/// text.
struct PolicyCache {
    lazy: bool,
    total: u32,
    resolved: u32,
    /// Per-slot `(total, resolved)` counts, indexed by [`NoteId`].
    per_note: Vec<(u32, u32)>,
    policy: DiagnosticPolicy,
}

impl PolicyCache {
    fn patch(&mut self, id: NoteId, new_counts: (u32, u32), conv: &RootConventions) {
        let (old_t, old_r) = self.per_note[id as usize];
        self.total = self.total - old_t + new_counts.0;
        self.resolved = self.resolved - old_r + new_counts.1;
        self.per_note[id as usize] = new_counts;
        self.policy = policy_from_counts(self.total, self.resolved, conv, self.lazy);
    }
}

const VOTE_STEP_ORDER: [ResolveStep; 4] = [
    ResolveStep::FileRelative,
    ResolveStep::RootRelative,
    ResolveStep::Stem,
    ResolveStep::Title,
];

fn vote_share(n: u32, d: u32) -> f32 {
    if d == 0 { 0.0 } else { n as f32 / d as f32 }
}

/// One note's contribution to [`VoteCache`]. Kept separate from
/// [`PolicyCache`] because on-disk (`Unindexed`) targets have `step: None`
/// (counted as resolved by policy, not by vote).
#[derive(Clone, Default)]
struct NoteVote {
    explicit_links: u32,
    resolved: u32,
    wiki: u32,
    markdown: u32,
    md_suffix: u32,
    /// FileRelative, RootRelative, Stem, Title.
    steps: [u32; 4],
    one_h1: bool,
    /// Sorted, deduplicated `#tag` names in this note.
    hash_tags: Vec<String>,
}

/// Cached [`VoteResult`] plus aggregate counters, per-tag document counts,
/// and per-note contributions so same-key edits patch it incrementally.
#[derive(Default)]
struct VoteCache {
    explicit_links: u32,
    resolved: u32,
    wiki: u32,
    markdown: u32,
    md_suffix: u32,
    steps: [u32; 4],
    docs: u32,
    docs_one_h1: u32,
    hash_tag_counts: HashMap<String, usize>,
    files_with_hash_tags: u32,
    per_note: Vec<NoteVote>,
    result: VoteResult,
}

impl VoteCache {
    fn add_note(&mut self, nv: &NoteVote) {
        self.docs += 1;
        self.docs_one_h1 += u32::from(nv.one_h1);
        if !nv.hash_tags.is_empty() {
            self.files_with_hash_tags += 1;
            for tag in &nv.hash_tags {
                *self.hash_tag_counts.entry(tag.clone()).or_insert(0) += 1;
            }
        }
        self.explicit_links += nv.explicit_links;
        self.resolved += nv.resolved;
        self.wiki += nv.wiki;
        self.markdown += nv.markdown;
        self.md_suffix += nv.md_suffix;
        for (dst, &src) in self.steps.iter_mut().zip(&nv.steps) {
            *dst += src;
        }
    }

    fn remove_note(&mut self, nv: &NoteVote) {
        self.docs -= 1;
        self.docs_one_h1 -= u32::from(nv.one_h1);
        if !nv.hash_tags.is_empty() {
            self.files_with_hash_tags -= 1;
            for tag in &nv.hash_tags {
                if let Some(c) = self.hash_tag_counts.get_mut(tag) {
                    *c -= 1;
                    if *c == 0 {
                        self.hash_tag_counts.remove(tag);
                    }
                }
            }
        }
        self.explicit_links -= nv.explicit_links;
        self.resolved -= nv.resolved;
        self.wiki -= nv.wiki;
        self.markdown -= nv.markdown;
        self.md_suffix -= nv.md_suffix;
        for (dst, &src) in self.steps.iter_mut().zip(&nv.steps) {
            *dst -= src;
        }
    }

    fn compute_result(&self) -> VoteResult {
        let insert_style = {
            let max = *self.steps.iter().max().unwrap_or(&0);
            if max == 0 {
                None
            } else if self.steps[1] == max {
                Some(ResolveStep::RootRelative)
            } else {
                VOTE_STEP_ORDER
                    .iter()
                    .zip(self.steps)
                    .find(|(_, n)| *n == max)
                    .map(|(s, _)| *s)
            }
        };
        let mut out = VoteResult::default();
        out.insert_style = insert_style;
        out.wiki_share = vote_share(self.wiki, self.wiki + self.markdown);
        out.md_suffix_share = vote_share(self.md_suffix, self.markdown);
        out.h1_is_title = self.docs > 0 && self.docs_one_h1 * 10 >= self.docs * 7;
        out.hashtags_seen = self.hash_tag_counts.len() >= 3 && self.files_with_hash_tags >= 2;
        out.resolved_share = if self.explicit_links == 0 {
            1.0
        } else {
            vote_share(self.resolved, self.explicit_links)
        };
        out.explicit_links = self.explicit_links;
        out
    }

    fn patch(&mut self, id: NoteId, new_nv: NoteVote) {
        let old_nv = std::mem::take(&mut self.per_note[id as usize]);
        self.remove_note(&old_nv);
        self.add_note(&new_nv);
        self.per_note[id as usize] = new_nv;
        self.result = self.compute_result();
    }
}

/// Whole-root results computed on first use. Same-key edits (`replace` when
/// the note was indexed before and after with unchanged [`doc_keys`]) patch
/// already-built caches incrementally and leave unbuilt ones unbuilt; adds,
/// deletes, key-changing edits, and `set_code_dirs` drop all caches, so they
/// always match the current notes. Link targets that are files on disk but
/// not notes (`Unindexed`) are not tracked: such a file appearing or
/// disappearing shows only after a cache rebuild or an edit to a linking
/// note (a refresh builds a new store).
#[derive(Default)]
struct Caches {
    /// [`DiagnosticPolicy::for_store`], indexed by the `lazy` flag.
    policy: [OnceLock<PolicyCache>; 2],
    backlinks: OnceLock<Backlinks>,
    vote: OnceLock<VoteCache>,
}

pub struct MemStore {
    env: FsEnv,
    conventions: RootConventions,
    /// Every indexed note's path -> its slot, sorted by path: the order of
    /// every path-sorted answer (files, lookups, backlinks, the vote).
    paths: BTreeMap<Arc<str>, NoteId>,
    /// Indexed by [`NoteId`]; `None` slots are listed in `free_ids`.
    slots: Vec<Option<Slot>>,
    free_ids: Vec<NoteId>,
    /// Each kind's keys and the notes they find.
    index: HashMap<KeyKind, Postings>,
    /// Always-lowercase file stem -> number of indexed notes with that stem.
    /// Maintained in O(1) on note add/remove so `is_stem_shared` never scans
    /// the store or allocates postings.
    stem_counts: HashMap<Box<str>, usize>,
    skipped: Vec<(String, Error)>,
    caches: Caches,
    /// Extra code-mention dirs, root-relative (see
    /// [`set_code_dirs`](Self::set_code_dirs)).
    code_dirs: Vec<String>,
}

impl MemStore {
    /// Detect the root's conventions, walk it and parse every note: the
    /// root is canonicalized, walked with [`walk_md`](crate::walk::walk_md)
    /// and indexed by [`open_files`](Self::open_files). A file that cannot be
    /// read or is binary is listed in [`skipped`](Self::skipped) and never
    /// fails the open; cancellation and an unreadable root do.
    pub fn open(
        fs: Arc<dyn FileSystem>,
        root: PathBuf,
        cancel: &Cancel,
    ) -> Result<MemStore, Error> {
        cancel.check()?;
        let root = fs.canonicalize(&root).unwrap_or(root);
        let files = crate::walk::walk_md(&*fs, &root, cancel)?;
        Self::open_files(fs, root, files, &[], cancel)
    }

    /// Like [`open`](Self::open), but index exactly `files` (root-relative,
    /// `/`-separated) without listing any directory. Exact duplicates are
    /// dropped; there is no extension filter. Each file is statted first.
    /// These go to [`skipped`](Self::skipped) instead of the index: invalid
    /// paths (empty, absolute, or with an empty, `.` or `..` component;
    /// `Unsupported`), failed stats and reads (`Io`), binary files
    /// (`Unsupported`), and dataless files (`Unsupported`), which are not read
    /// because reading would download them, unless listed in `force_read`.
    pub fn open_files(
        fs: Arc<dyn FileSystem>,
        root: PathBuf,
        mut files: Vec<String>,
        force_read: &[String],
        cancel: &Cancel,
    ) -> Result<MemStore, Error> {
        cancel.check()?;
        let mut store = Self::empty(fs, root);
        files.sort();
        files.dedup();
        for rel in files {
            cancel.check()?;
            let force = force_read.contains(&rel);
            match store.read_listed(&rel, force) {
                Ok(p) => store.replace(&rel, |e| e.disk = Some(p)),
                Err(e) => store.skipped.push((rel, e)),
            }
        }
        Ok(store)
    }

    /// Like [`open_files`](Self::open_files), but the files' bytes are given
    /// (for example from a cache), so no note is read; the filesystem is
    /// still used for convention detection (tool configs) and link targets.
    /// Exact duplicate paths keep the first. Invalid paths and binary files
    /// go to [`skipped`](Self::skipped) as in `open_files`.
    pub fn from_contents(
        fs: Arc<dyn FileSystem>,
        root: PathBuf,
        mut contents: Vec<(String, Arc<[u8]>)>,
        cancel: &Cancel,
    ) -> Result<MemStore, Error> {
        cancel.check()?;
        let mut store = Self::empty(fs, root);
        contents.sort_by(|a, b| a.0.cmp(&b.0));
        contents.dedup_by(|a, b| a.0 == b.0);
        for (rel, bytes) in contents {
            cancel.check()?;
            let parsed = match valid_rel(&rel) {
                true => store.parse_disk(&rel, &bytes),
                false => Err(invalid_path(&rel)),
            };
            match parsed {
                Ok(p) => store.replace(&rel, |e| e.disk = Some(p)),
                Err(e) => store.skipped.push((rel, e)),
            }
        }
        Ok(store)
    }

    /// Update notes in place from new disk bytes: `(path, Some(bytes))`
    /// replaces (or adds) a note's disk content, `(path, None)` drops it.
    /// Overlays are kept and still win; other notes are untouched. Same-key
    /// edits patch already-built whole-root caches incrementally, while adds,
    /// deletes, and key-changing edits drop them. Invalid
    /// paths and binary files go to [`skipped`](Self::skipped) (dropping
    /// any disk content they had); a path's earlier `skipped` entry is
    /// cleared. Returns the paths whose disk content changed, sorted (bytes
    /// equal to the current disk text are not a change).
    pub fn apply_contents(&mut self, mut changes: Vec<(String, Option<Arc<[u8]>>)>) -> Vec<String> {
        changes.sort_by(|a, b| a.0.cmp(&b.0));
        changes.dedup_by(|a, b| a.0 == b.0);
        let mut changed = Vec::new();
        for (rel, bytes) in changes {
            self.skipped.retain(|(p, _)| *p != rel);
            let disk = self.entry(&rel).and_then(|e| e.disk.as_ref());
            let had_disk = disk.is_some();
            let parsed = match bytes {
                None if !had_disk => continue,
                None => None,
                Some(b) => {
                    let same = disk.is_some_and(|d| {
                        !d.is_lossy() && std::str::from_utf8(&b) == Ok(d.source())
                    });
                    if same {
                        continue;
                    }
                    let p = match valid_rel(&rel) {
                        true => self.parse_disk(&rel, &b),
                        false => Err(invalid_path(&rel)),
                    };
                    match p {
                        Ok(p) => Some(p),
                        Err(e) => {
                            self.skipped.push((rel.clone(), e));
                            self.skipped.sort_by(|a, b| a.0.cmp(&b.0));
                            if !had_disk {
                                continue;
                            }
                            None
                        }
                    }
                }
            };
            self.replace(&rel, |e| e.disk = parsed);
            changed.push(rel);
        }
        changed
    }

    /// A store with no notes: the root canonicalized and its conventions
    /// detected.
    fn empty(fs: Arc<dyn FileSystem>, root: PathBuf) -> MemStore {
        let root = fs.canonicalize(&root).unwrap_or(root);
        let env = FsEnv {
            case_sensitive: fs.case_sensitive(&root),
            home: std::env::var_os("HOME").map(PathBuf::from),
            fs,
            root,
        };
        let conventions = detect(&env);
        MemStore {
            env,
            conventions,
            paths: BTreeMap::new(),
            slots: Vec::new(),
            free_ids: Vec::new(),
            index: HashMap::new(),
            stem_counts: HashMap::new(),
            skipped: Vec::new(),
            caches: Caches::default(),
            code_dirs: Vec::new(),
        }
    }

    pub fn root(&self) -> &Path {
        &self.env.root
    }

    pub fn conventions(&self) -> &RootConventions {
        &self.conventions
    }

    /// Indexed notes (disk and overlay-only), sorted.
    pub fn files(&self) -> impl Iterator<Item = &str> {
        self.paths.keys().map(|p| &**p)
    }

    /// Number of indexed notes.
    pub fn len(&self) -> usize {
        self.paths.len()
    }

    /// Whether no notes are indexed.
    pub fn is_empty(&self) -> bool {
        self.paths.is_empty()
    }

    /// Indexed notes with their current parse (overlay wins), sorted by path.
    pub fn documents(&self) -> impl Iterator<Item = (&str, &Document)> {
        self.paths
            .iter()
            .filter_map(|(p, &id)| Some((&**p, self.slot(id).entry.current()?)))
    }

    /// Whether another indexed note (other than `rel`) has the same file
    /// stem, compared case-insensitively. Works whether or not `rel` itself
    /// is indexed.
    pub fn is_stem_shared(&self, rel: &str) -> bool {
        let count = with_lower_stem(rel, |s| self.stem_counts.get(s).copied().unwrap_or(0));
        let threshold = usize::from(self.paths.contains_key(rel));
        count > threshold
    }

    fn entry(&self, root_rel: &str) -> Option<&Entry> {
        self.paths.get(root_rel).map(|&id| &*self.slot(id).entry)
    }

    fn slot(&self, id: NoteId) -> &Slot {
        self.slots[id as usize]
            .as_ref()
            .expect("an indexed note has a slot")
    }

    /// Files that were not indexed, sorted by path: read errors (`Io`) and
    /// binary files (`Unsupported`).
    pub fn skipped(&self) -> &[(String, Error)] {
        &self.skipped
    }

    /// The current parse of a note (overlay wins).
    pub fn document(&self, root_rel: &str) -> Option<&Document> {
        self.entry(root_rel).and_then(Entry::current)
    }

    /// Replace a note's content with unsaved editor text; adds the note if
    /// it is not indexed. Same-key edits patch already-built whole-root
    /// caches ([`policy`](Self::policy), [`backlinks`](Self::backlinks),
    /// [`vote`](Self::vote)) incrementally; adds and key-changing edits drop
    /// them.
    pub fn set_overlay(&mut self, root_rel: &str, text: &str) {
        let doc = parse_with(text, &self.options(root_rel));
        self.replace(root_rel, |e| e.overlay = Some(doc));
    }

    /// Drop the overlay: back to the disk parse, or gone if there is none.
    pub fn clear_overlay(&mut self, root_rel: &str) {
        self.replace(root_rel, |e| e.overlay = None);
    }

    /// Extra dirs code mentions ([`LinkKind::CodeMention`])
    /// resolve against: root-relative, `/`-separated, and may start with `..`
    /// (see [`outside_rel`](mdroots_resolve::ladder::outside_rel) to compute
    /// one from an absolute dir). A relative mention tries the linking
    /// note's dir, then these in order, then the root. Drops the cached
    /// [`policy`](Self::policy) and backlink index, like a content change.
    pub fn set_code_dirs(&mut self, dirs: Vec<String>) {
        self.caches = Caches::default();
        self.code_dirs = dirs;
    }

    /// The dirs set by [`set_code_dirs`](Self::set_code_dirs).
    pub fn code_dirs(&self) -> &[String] {
        &self.code_dirs
    }

    pub fn resolve_link(
        &self,
        from_root_rel: &str,
        link: &Link,
        allow_partial: bool,
    ) -> Resolution {
        let mut ctx = ResolveCtx::new(&self.env, self);
        ctx.allow_partial = allow_partial;
        ctx.root_abs = Some(&self.env.root);
        ctx.code_dirs = &self.code_dirs;
        ctx.docs_dir = self.conventions.docs_dir.as_deref();
        resolve(from_root_rel, link, &ctx)
    }

    /// Every link in the note, resolved without the Partial step.
    pub fn links(&self, root_rel: &str) -> Vec<(Link, Resolution)> {
        let Some(doc) = self.document(root_rel) else {
            return Vec::new();
        };
        doc.links()
            .map(|l| (l.clone(), self.resolve_link(root_rel, l, false)))
            .collect()
    }

    /// The root's [`DiagnosticPolicy`]: [`DiagnosticPolicy::for_store`],
    /// computed once per `lazy` flag, patched incrementally on same-key
    /// edits, and dropped on other content changes (see
    /// [`set_overlay`](Self::set_overlay)).
    pub fn policy(&self, lazy: bool) -> DiagnosticPolicy {
        self.caches.policy[usize::from(lazy)]
            .get_or_init(|| self.build_policy_cache(lazy))
            .policy
            .clone()
    }

    /// A [`DiagnosticPolicy`] for reporting diagnostics
    /// ([`DiagnosticPolicy::diagnostics`] /
    /// [`DiagnosticPolicy::diagnostic_for_link`]): avoids scanning the vault
    /// when the root's conventions pin broken-link severity (including
    /// `dead-link = "none"`), leaving `resolved_share` as `None`. Delegates to
    /// [`policy`](Self::policy) when severity depends on link resolution counts.
    pub fn reporting_policy(&self, lazy: bool) -> DiagnosticPolicy {
        DiagnosticPolicy::pinned_for_conventions(&self.conventions, lazy)
            .unwrap_or_else(|| self.policy(lazy))
    }

    fn build_policy_cache(&self, lazy: bool) -> PolicyCache {
        let mut per_note = vec![(0u32, 0u32); self.slots.len()];
        let (mut total, mut resolved) = (0u32, 0u32);
        for (rel, &id) in &self.paths {
            let (t, r) = policy_note_counts(self, rel, lazy);
            per_note[id as usize] = (t, r);
            total += t;
            resolved += r;
        }
        let policy = policy_from_counts(total, resolved, &self.conventions, lazy);
        PolicyCache {
            lazy,
            total,
            resolved,
            per_note,
            policy,
        }
    }

    fn backlinks_index(&self) -> &Backlinks {
        self.caches.backlinks.get_or_init(|| {
            self.build_backlinks_cancellable(None)
                .expect("uncancellable backlinks build cannot fail")
        })
    }

    /// Calls `f` for each backlink to `root_rel` as `(from_root_rel, from_doc, link)`,
    /// sorted by source path, then link order.
    pub fn visit_backlinks<'a>(
        &'a self,
        root_rel: &str,
        mut f: impl FnMut(&'a str, &'a Document, &'a Link),
    ) {
        let index = self.backlinks_index();
        let Some(refs) = self
            .paths
            .get(root_rel)
            .and_then(|&id| index.by_target.get(id as usize))
        else {
            return;
        };
        for &(from, elem_idx) in refs {
            let slot = self.slot(from);
            let Some(doc) = slot.entry.current() else {
                continue;
            };
            let Some(Element::Link(l)) = doc.elements().get(elem_idx) else {
                continue;
            };
            f(&slot.path, doc, l);
        }
    }

    /// Links from any note whose targets include `root_rel` (Resolved or
    /// Ambiguous), in referencing contexts only; sorted by source path,
    /// then link order. Answered from a reverse index of every note's
    /// links, built on first use, patched incrementally on same-key edits,
    /// and dropped on other content changes.
    pub fn backlinks(&self, root_rel: &str) -> Vec<(String, Link)> {
        self.backlinks_from(self.backlinks_index(), root_rel)
    }

    /// Like [`backlinks`](Self::backlinks), but checks `cancel` per note when
    /// the backlink index is cold. If cancelled mid-build, returns
    /// [`ErrorKind::Cancelled`] without populating the cache.
    pub fn backlinks_cancellable(
        &self,
        root_rel: &str,
        cancel: &Cancel,
    ) -> Result<Vec<(String, Link)>, Error> {
        cancel.check()?;
        let index = match self.caches.backlinks.get() {
            Some(index) => index,
            None => {
                let built = self.build_backlinks_cancellable(Some(cancel))?;
                let _ = self.caches.backlinks.set(built);
                self.caches
                    .backlinks
                    .get()
                    .expect("backlinks cache just populated")
            }
        };
        Ok(self.backlinks_from(index, root_rel))
    }

    fn backlinks_from(&self, index: &Backlinks, root_rel: &str) -> Vec<(String, Link)> {
        let refs = self
            .paths
            .get(root_rel)
            .and_then(|&id| index.by_target.get(id as usize));
        refs.into_iter()
            .flatten()
            .filter_map(|&(from, elem_idx)| {
                let slot = self.slot(from);
                let Element::Link(l) = slot.entry.current()?.elements().get(elem_idx)? else {
                    return None;
                };
                Some((slot.path.to_string(), l.clone()))
            })
            .collect()
    }

    /// Indexed notes that `root_rel` links to (deduplicated, no self-link),
    /// answered from the cached backlink index. Unsorted; callers wanting
    /// `Path` order must sort.
    pub fn graph_out(&self, root_rel: &str) -> Vec<&str> {
        let Some(&id) = self.paths.get(root_rel) else {
            return Vec::new();
        };
        let index = self.backlinks_index();
        index.out_edges[id as usize]
            .iter()
            .map(|&to| &*self.slot(to).path)
            .collect()
    }

    /// Indexed notes that link to `root_rel` (deduplicated, no self-link),
    /// answered from the cached backlink index. Unsorted by `Path`; callers
    /// wanting `Path` order must sort.
    pub fn graph_in(&self, root_rel: &str) -> Vec<&str> {
        let Some(&id) = self.paths.get(root_rel) else {
            return Vec::new();
        };
        let index = self.backlinks_index();
        index.in_edges[id as usize]
            .iter()
            .map(|&from| &*self.slot(from).path)
            .collect()
    }

    /// Indexed notes with no incoming non-self link, answered from the
    /// cached backlink index.
    pub fn graph_orphans(&self) -> Vec<&str> {
        let index = self.backlinks_index();
        self.paths
            .iter()
            .filter(|&(_, &id)| index.in_edges[id as usize].is_empty())
            .map(|(p, _)| &**p)
            .collect()
    }

    /// `(from, to)` pairs where `from` links to `to` (non-self) and `to`
    /// does not link back, answered from the cached backlink index.
    pub fn graph_missing_backlinks(&self) -> Vec<(&str, &str)> {
        let index = self.backlinks_index();
        let mut pairs = Vec::new();
        for (from, &a) in &self.paths {
            for &b in &index.out_edges[a as usize] {
                if index.out_edges[b as usize].binary_search(&a).is_err() {
                    pairs.push((&**from, &*self.slot(b).path));
                }
            }
        }
        pairs
    }

    /// Notes reachable from `root_rel` by a directed two-hop path
    /// (`root_rel → k → m` or `m → k → root_rel`), excluding `root_rel` and
    /// its direct neighbours in either direction, each paired with its count
    /// of distinct intermediaries `k` across both directions. Unsorted.
    pub fn graph_related(&self, root_rel: &str) -> Vec<(&str, usize)> {
        let Some(&start) = self.paths.get(root_rel) else {
            return Vec::new();
        };
        let index = self.backlinks_index();
        let start_out = &index.out_edges[start as usize];
        let start_in = &index.in_edges[start as usize];
        if start_out.is_empty() && start_in.is_empty() {
            return Vec::new();
        }
        let mut excluded: HashSet<NoteId> =
            HashSet::with_capacity(1 + start_out.len() + start_in.len());
        excluded.insert(start);
        excluded.extend(start_out.iter().copied());
        excluded.extend(start_in.iter().copied());

        let mut via: HashMap<NoteId, HashSet<NoteId>> = HashMap::new();
        for &k in start_out {
            for &m in &index.out_edges[k as usize] {
                if !excluded.contains(&m) {
                    via.entry(m).or_default().insert(k);
                }
            }
        }
        for &k in start_in {
            for &m in &index.in_edges[k as usize] {
                if !excluded.contains(&m) {
                    via.entry(m).or_default().insert(k);
                }
            }
        }
        via.into_iter()
            .map(|(m, ks)| (&*self.slot(m).path, ks.len()))
            .collect()
    }

    /// The root's convention [`Vote`](mdroots_resolve::dialect::Vote) over
    /// the current notes (overlays win; a lazy working set votes over what
    /// it holds): every note's headings and tags, and its links in
    /// referencing contexts that are not External (the
    /// [`DiagnosticPolicy::for_store`] filter), with the ladder step that
    /// resolved them. Computed on first use, patched incrementally on
    /// same-key edits, and dropped on other content changes.
    pub fn vote(&self) -> VoteResult {
        self.caches
            .vote
            .get_or_init(|| self.build_vote_cache())
            .result
            .clone()
    }

    fn note_vote(&self, rel: &str, doc: &Document) -> NoteVote {
        let mut nv = NoteVote {
            one_h1: doc.headings().filter(|h| h.level == 1).count() == 1,
            hash_tags: doc
                .tags()
                .filter(|t| t.syntax == TagSyntax::Hash)
                .map(|t| t.name.clone())
                .collect(),
            ..NoteVote::default()
        };
        nv.hash_tags.sort();
        nv.hash_tags.dedup();
        for l in doc.links().filter(|l| counts(l)) {
            if l.confidence != Confidence::Explicit {
                continue;
            }
            let r = self.resolve_link(rel, l, false);
            if r.status == LinkStatus::External {
                continue;
            }
            nv.explicit_links += 1;
            match l.kind {
                LinkKind::Wiki => nv.wiki += 1,
                LinkKind::Markdown => {
                    nv.markdown += 1;
                    if l.target().path().ends_with(".md") {
                        nv.md_suffix += 1;
                    }
                }
                _ => {}
            }
            // A bare wiki stem (`[[top]]`) that only resolved by joining the
            // root is still written stem-style: root-relative needs a slash.
            let step = match r.step {
                Some(ResolveStep::RootRelative)
                    if l.kind == LinkKind::Wiki && !l.target().path().contains('/') =>
                {
                    Some(ResolveStep::Stem)
                }
                s => s,
            };
            if let Some(step) = step {
                nv.resolved += 1;
                if let Some(i) = VOTE_STEP_ORDER.iter().position(|s| *s == step) {
                    nv.steps[i] += 1;
                }
            }
        }
        nv
    }

    fn build_vote_cache(&self) -> VoteCache {
        let mut cache = VoteCache {
            per_note: vec![NoteVote::default(); self.slots.len()],
            ..VoteCache::default()
        };
        for (rel, &id) in &self.paths {
            let Some(doc) = self.slot(id).entry.current() else {
                continue;
            };
            let nv = self.note_vote(rel, doc);
            cache.add_note(&nv);
            cache.per_note[id as usize] = nv;
        }
        cache.result = cache.compute_result();
        cache
    }

    /// Counted Resolved/Ambiguous outgoing backlink edges of `id` at `rel`,
    /// sorted by `(target_id, elem_idx)`.
    fn note_backlink_edges(&self, rel: &str, id: NoteId) -> Vec<(NoteId, usize)> {
        let Some(doc) = self.slot(id).entry.current() else {
            return Vec::new();
        };
        let mut edges = Vec::new();
        for (elem_idx, elem) in doc.elements().iter().enumerate() {
            let Element::Link(l) = elem else {
                continue;
            };
            if !counts(l) {
                continue;
            }
            let r = self.resolve_link(rel, l, false);
            if !matches!(r.status, LinkStatus::Resolved | LinkStatus::Ambiguous) {
                continue;
            }
            let mut targets = r.targets;
            targets.sort();
            targets.dedup();
            for t in targets {
                let to = self.paths.get(t.as_str());
                debug_assert!(to.is_some(), "backlink target {t} is not indexed");
                if let Some(&to) = to {
                    edges.push((to, elem_idx));
                }
            }
        }
        edges.sort_unstable();
        edges
    }

    /// Iterates sources in path order, so every `by_target` and `in_edges`
    /// bucket is sorted by source path (and `by_target` by link order within
    /// each source).
    fn build_backlinks_cancellable(&self, cancel: Option<&Cancel>) -> Result<Backlinks, Error> {
        let n = self.slots.len();
        let mut out = Backlinks {
            by_target: vec![Vec::new(); n],
            outgoing: vec![Vec::new(); n],
            out_edges: vec![Vec::new(); n],
            in_edges: vec![Vec::new(); n],
        };
        for (from, &id) in &self.paths {
            if let Some(cancel) = cancel {
                cancel.check()?;
            }
            let Some(doc) = self.slot(id).entry.current() else {
                continue;
            };
            let out_targets = &mut out.outgoing[id as usize];
            let outs = &mut out.out_edges[id as usize];
            for (elem_idx, elem) in doc.elements().iter().enumerate() {
                let Element::Link(l) = elem else {
                    continue;
                };
                if !counts(l) {
                    continue;
                }
                let r = self.resolve_link(from, l, false);
                if !matches!(r.status, LinkStatus::Resolved | LinkStatus::Ambiguous) {
                    continue;
                }
                let mut targets = r.targets;
                targets.sort();
                targets.dedup();
                for t in targets {
                    let to = self.paths.get(t.as_str());
                    debug_assert!(to.is_some(), "backlink target {t} is not indexed");
                    if let Some(&to) = to {
                        out.by_target[to as usize].push((id, elem_idx));
                        out_targets.push(to);
                        if to != id {
                            outs.push(to);
                        }
                    }
                }
            }
            out_targets.sort_unstable();
            out_targets.dedup();
            outs.sort_unstable();
            outs.dedup();
            outs.shrink_to_fit();
            for &to in outs.iter() {
                out.in_edges[to as usize].push(id);
            }
        }
        out.by_target.iter_mut().for_each(Vec::shrink_to_fit);
        out.outgoing.iter_mut().for_each(Vec::shrink_to_fit);
        out.in_edges.iter_mut().for_each(Vec::shrink_to_fit);
        Ok(out)
    }

    /// Whether `anchor` exists in the indexed note `target_root_rel`.
    /// Heading: a heading slug, org `:ID:` or `:CUSTOM_ID:` equal to the
    /// anchor (as written or percent-decoded), or a slug equal to the
    /// anchor's GitHub slug (`#Intro` finds "# Intro"). CustomId: `:CUSTOM_ID:`
    /// or `:ID:`. Block: an Obsidian `^id` token ending a line.
    pub fn check_anchor(&self, target_root_rel: &str, anchor: &Anchor) -> AnchorStatus {
        let Some(doc) = self.document(target_root_rel) else {
            return AnchorStatus::NotChecked;
        };
        let found = match anchor {
            Anchor::Heading(_) | Anchor::CustomId(_) => heading_index(doc, anchor).is_some(),
            Anchor::Block(b) => doc.has_block_id(b),
            _ => return AnchorStatus::NotChecked,
        };
        match found {
            true => AnchorStatus::Found,
            false => AnchorStatus::Missing,
        }
    }

    fn options(&self, root_rel: &str) -> ParseOptions {
        let c = &self.conventions;
        let mut o = ParseOptions::new(Dialect::detect_from_path(Path::new(root_rel)));
        o.hashtags = c.hashtags.unwrap_or(o.hashtags);
        o.colon_tags = c.colon_tags.unwrap_or(o.colon_tags);
        o.multiword_tags = c.multiword_tags.unwrap_or(o.multiword_tags);
        o
    }

    /// Validate, stat and (unless dataless and not forced) read a listed file.
    fn read_listed(&self, rel: &str, force: bool) -> Result<Document, Error> {
        if !valid_rel(rel) {
            return Err(invalid_path(rel));
        }
        let meta = self
            .env
            .fs
            .stat(&self.env.root.join(rel))
            .map_err(|e| Error::new(ErrorKind::Io, format!("{rel}: {e}")))?;
        if meta.dataless && !force {
            return Err(Error::new(
                ErrorKind::Unsupported,
                format!("{rel}: dataless: not downloaded"),
            ));
        }
        self.read_disk(rel)
    }

    fn read_disk(&self, rel: &str) -> Result<Document, Error> {
        let (bytes, _) = self
            .env
            .fs
            .read(&self.env.root.join(rel))
            .map_err(|e| Error::new(ErrorKind::Io, format!("{rel}: {e}")))?;
        self.parse_disk(rel, &bytes)
    }

    /// Parse a note's disk bytes; binary files are `Unsupported`.
    fn parse_disk(&self, rel: &str, bytes: &[u8]) -> Result<Document, Error> {
        parse_bytes(bytes, &self.options(rel))
            .ok_or_else(|| Error::new(ErrorKind::Unsupported, format!("{rel}: binary file")))
    }

    /// Apply `f` to the note's entry and update the index and caches. When
    /// the note was indexed before and after with unchanged [`doc_keys`],
    /// already-built whole-root caches are patched incrementally and unbuilt
    /// ones are left unbuilt; otherwise all caches are dropped. A note that
    /// ends with neither a disk parse nor an overlay is dropped and its slot
    /// freed for reuse.
    fn replace(&mut self, rel: &str, f: impl FnOnce(&mut Entry)) {
        let cs = self.env.case_sensitive;
        let found = self.paths.get(rel).copied();
        let mut fresh = Entry::default();
        let entry = match found {
            Some(id) => {
                let slot = self.slots[id as usize].as_mut();
                &mut *slot.expect("an indexed note has a slot").entry
            }
            None => &mut fresh,
        };
        let keys = |e: &Entry| e.current().map(|d| doc_keys(rel, d, cs));
        let old = keys(entry).unwrap_or_default();
        f(entry);
        let new = keys(entry).unwrap_or_default();
        let indexed = entry.current().is_some();

        if let Some(id) = found
            && indexed
            && old == new
        {
            self.patch_caches(id, rel);
            return;
        }

        self.caches = Caches::default();
        let id = match (found, indexed) {
            (Some(id), true) => id,
            (Some(id), false) => {
                self.paths.remove(rel);
                self.slots[id as usize] = None;
                self.free_ids.push(id);
                with_lower_stem(rel, |s| {
                    if let Some(c) = self.stem_counts.get_mut(s) {
                        *c -= 1;
                        if *c == 0 {
                            self.stem_counts.remove(s);
                        }
                    }
                });
                id
            }
            (None, true) => self.add_slot(rel, fresh),
            (None, false) => return,
        };
        for (kind, key) in old {
            let Some(postings) = self.index.get_mut(&kind) else {
                continue;
            };
            if let Some(ids) = postings.get_mut(key.as_str()) {
                ids.retain(|&n| n != id);
                if ids.is_empty() {
                    postings.remove(key.as_str());
                }
            }
        }
        // `doc_keys` lists each key once and the old ones are gone, so the
        // id is new to every bucket it joins.
        for (kind, key) in new {
            let postings = self.index.entry(kind).or_default();
            match postings.get_mut(key.as_str()) {
                Some(ids) => ids.push(id),
                None => {
                    postings.insert(key.into_boxed_str(), vec![id]);
                }
            }
        }
    }

    /// Incrementally patch whichever whole-root caches are already built for
    /// a same-key edit of `id` at `rel`. Unbuilt caches remain unbuilt.
    fn patch_caches(&mut self, id: NoteId, rel: &str) {
        if self.caches.backlinks.get().is_some() {
            let edges = self.note_backlink_edges(rel, id);
            let slots = &self.slots;
            let backlinks = self.caches.backlinks.get_mut().expect("checked");
            backlinks.patch(id, rel, edges, slots);
        }
        for lazy in [false, true] {
            let idx = usize::from(lazy);
            if self.caches.policy[idx].get().is_some() {
                let counts = policy_note_counts(self, rel, lazy);
                let conv = &self.conventions;
                let cache = self.caches.policy[idx].get_mut().expect("checked");
                cache.patch(id, counts, conv);
            }
        }
        if self.caches.vote.get().is_some() {
            let doc = self
                .slot(id)
                .entry
                .current()
                .expect("an indexed note has a document");
            let nv = self.note_vote(rel, doc);
            let cache = self.caches.vote.get_mut().expect("checked");
            cache.patch(id, nv);
        }
    }

    /// Index a new note in a free slot, or a new one.
    fn add_slot(&mut self, rel: &str, entry: Entry) -> NoteId {
        let path: Arc<str> = Arc::from(rel);
        let slot = Some(Slot {
            path: path.clone(),
            entry: Box::new(entry),
        });
        let id = match self.free_ids.pop() {
            Some(id) => {
                self.slots[id as usize] = slot;
                id
            }
            None => {
                let id = NoteId::try_from(self.slots.len()).expect("at most u32::MAX notes");
                self.slots.push(slot);
                id
            }
        };
        self.paths.insert(path, id);
        with_lower_stem(rel, |s| {
            if let Some(c) = self.stem_counts.get_mut(s) {
                *c += 1;
            } else {
                self.stem_counts.insert(Box::from(s), 1);
            }
        });
        id
    }

    /// The paths of `ids`, sorted.
    fn sorted_paths(&self, ids: impl IntoIterator<Item = NoteId>) -> Vec<String> {
        let mut out: Vec<String> = ids
            .into_iter()
            .map(|id| self.slot(id).path.to_string())
            .collect();
        out.sort();
        out.dedup();
        out
    }
}

/// The contexts that reference a note (backlinks, broken links, rename);
/// footnotes never do.
pub fn counts(l: &Link) -> bool {
    l.kind != LinkKind::Footnote
        && matches!(
            l.context,
            Context::Prose | Context::Heading | Context::Html | Context::Frontmatter
        )
}

/// The index (in [`Document::headings`] order) of the first heading
/// `anchor` names in `doc`: a heading anchor by slug, the slug of the
/// anchor, `{#id}`/`:ID:` or `:CUSTOM_ID:`; a custom-id anchor by the last
/// two. The anchor is tried as written and percent-decoded.
pub fn heading_index(doc: &Document, anchor: &Anchor) -> Option<usize> {
    let (a, by_slug) = match anchor {
        Anchor::Heading(a) => (a, true),
        Anchor::CustomId(a) => (a, false),
        _ => return None,
    };
    let idx = doc.heading_index();
    let dec = percent_decode(a);
    let forms = [a.as_str(), dec.as_str()];
    let forms = if dec == *a { &forms[..1] } else { &forms[..] };
    let mut best: Option<usize> = None;
    let mut consider = |cand: Option<usize>| {
        if let Some(i) = cand {
            best = Some(best.map_or(i, |b| b.min(i)));
        }
    };
    for &s in forms {
        if by_slug {
            consider(idx.by_slug(s));
            let g = slug::github(s);
            if g != s {
                consider(idx.by_slug(&g));
            }
        }
        consider(idx.by_id(s));
    }
    best
}

impl KeyLookup for MemStore {
    fn lookup(&self, kind: KeyKind, key: &str) -> Vec<String> {
        let ids = self.index.get(&kind).and_then(|p| p.get(key));
        self.sorted_paths(ids.into_iter().flatten().copied())
    }

    /// zk-style: notes whose stem contains `needle`; failing that, notes
    /// whose path contains it.
    fn partial(&self, needle: &str) -> Vec<String> {
        let having = |kind: KeyKind| -> Vec<String> {
            let ids = self.index.get(&kind).into_iter().flat_map(|p| {
                p.iter()
                    .filter(|(k, _)| k.contains(needle))
                    .flat_map(|(_, ids)| ids.iter().copied())
            });
            self.sorted_paths(ids)
        };
        let by_name = having(KeyKind::Stem);
        match by_name.is_empty() {
            true => having(KeyKind::Path),
            false => by_name,
        }
    }
}

fn invalid_path(rel: &str) -> Error {
    Error::new(ErrorKind::Unsupported, format!("{rel}: invalid path"))
}

/// Whether `rel` is a usable root-relative path: `/`-separated, with no
/// empty, `.` or `..` component (so not empty and not absolute).
pub fn valid_rel(rel: &str) -> bool {
    rel.split('/')
        .all(|c| !c.is_empty() && c != "." && c != "..")
}

/// File name of a root-relative `/`-separated path without its last extension.
fn rel_stem(rel: &str) -> &str {
    let name = rel.rsplit('/').next().unwrap_or(rel);
    name.rsplit_once('.').map_or(name, |(s, _)| s)
}

/// Invoke `f` with the lowercase stem of `rel`, avoiding heap allocation for
/// ASCII stems up to 256 bytes.
fn with_lower_stem<R>(rel: &str, f: impl FnOnce(&str) -> R) -> R {
    let s = rel_stem(rel);
    if s.is_ascii() {
        if !s.bytes().any(|b| b.is_ascii_uppercase()) {
            return f(s);
        }
        if s.len() <= 256 {
            let mut buf = [0u8; 256];
            for (dst, &src) in buf.iter_mut().zip(s.as_bytes()) {
                *dst = src.to_ascii_lowercase();
            }
            let lower = std::str::from_utf8(&buf[..s.len()]).expect("ASCII is valid UTF-8");
            return f(lower);
        }
        let lower = s.to_ascii_lowercase();
        return f(&lower);
    }
    let lower = s.to_lowercase();
    f(&lower)
}
