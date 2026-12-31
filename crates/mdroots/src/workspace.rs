//! [`Workspace`]: one root, discovered and indexed in memory.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::Range;
use std::path::{Component, Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use mdroots_core::fs::clean_path;
use mdroots_core::memstore::counts;
use mdroots_core::walk::is_hidden_or_temp as is_temp;
pub(crate) use mdroots_core::walk::is_note;
use mdroots_core::{Cancel, Diagnostic, Error, ErrorKind, FileSystem, MemStore};
use mdroots_resolve::ResolveStep;
use mdroots_resolve::dialect::{Setting, explain};
use mdroots_resolve::ladder::{LinkStatus, outside_rel};
use mdroots_resolve::normalize::{normalize, percent_decode};
use mdroots_roots::discover::{DiscoverOptions, Enumerator, discover};
use mdroots_roots::probe::Probe;
use mdroots_roots::registry::{DiscoverLock, Registry, VerdictSource, lookup_valid_for};
use mdroots_roots::{MemRegistry, RootMode};
use mdroots_syntax::{
    Confidence, Context, Dialect, Document, Link, LinkKind, ParseOptions, PositionEncoding, parse,
    parse_bytes,
};

use crate::indexing::{self, CacheCtx, IndexState, Listing};
use crate::rename::link_path;
use crate::watch;

/// Most entries a lazy working set takes from the opened file's directory.
const WORKING_SET_CAP: usize = 2_000;

/// The canonical path of `path`, which must be a file.
fn checked_file(fs: &dyn FileSystem, path: &Path) -> Result<PathBuf, Error> {
    let file = fs.canonicalize(path)?;
    if !fs.stat(&file)?.is_file {
        return Err(Error::new(
            ErrorKind::Io,
            format!("not a file: {}", file.display()),
        ));
    }
    Ok(file)
}

/// The directories of the relative links in `file` that climb (`..`), for
/// [`DiscoverOptions::link_dirs`] (docs/specs/roots.md §2 step 2; other
/// relative links stay below the file's own directory). Empty when the file
/// is unreadable or binary.
fn link_dirs(fs: &dyn FileSystem, file: &Path) -> Vec<PathBuf> {
    let Some(dir) = file.parent() else {
        return Vec::new();
    };
    let opts = ParseOptions::new(Dialect::detect_from_path(file));
    let Some(doc) = fs
        .read(file)
        .ok()
        .and_then(|(bytes, _)| parse_bytes(&bytes, &opts))
    else {
        return Vec::new();
    };
    doc.links()
        .filter(|l| l.confidence == Confidence::Explicit && counts(l))
        .filter_map(|l| {
            let n = normalize(l, true);
            if n.rooted || n.home || n.id_ref || n.is_external() {
                return None;
            }
            // Decode and unify separators as `normalize` does (its key
            // drops the extension, so it does not name the file on disk).
            let mut path = percent_decode(link_path(l)).replace('\\', "/");
            if n.scheme.is_some()
                && path
                    .get(..5)
                    .is_some_and(|p| p.eq_ignore_ascii_case("file:"))
            {
                path.drain(..5);
                if let Some(rest) = path.strip_prefix("//") {
                    path = rest.strip_prefix("localhost").unwrap_or(rest).to_owned();
                }
            }
            let target = PathBuf::from(path);
            if !target.components().any(|c| c == Component::ParentDir) {
                return None;
            }
            let target = clean_path(&dir.join(target));
            match fs.stat(&target).is_ok_and(|m| m.is_dir) {
                true => Some(target),
                false => target.parent().map(Path::to_path_buf),
            }
        })
        .collect()
}

/// The text after the first `#` of the link's target as written.
pub(crate) fn raw_anchor(l: &Link) -> Option<&str> {
    l.target()
        .raw()
        .split_once('#')
        .map(|(_, a)| a)
        .filter(|a| !a.is_empty())
}

/// Where a workspace keeps its index.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum IndexMode {
    /// A per-root [SQLite](https://sqlite.org) DB in the cache dir: the
    /// [`Options::cache_dir`] if set; else in memory when `fs` or `probe`
    /// was set (in-memory trees); else the user's cache dir
    /// (docs/specs/roots.md §5), or memory if none is usable.
    #[default]
    Auto,
    /// In memory only; the cache dir is never touched.
    Memory,
}

/// How to open a [`Workspace`]. `fs` and `probe` are set together or not at
/// all (then [`StdFs`](mdroots_core::StdFs) and
/// [`StdProbe`](mdroots_roots::probe::StdProbe)).
#[derive(Clone, Default)]
pub struct Options {
    workspace_folders: Vec<PathBuf>,
    enumerator: Option<Arc<dyn Enumerator>>,
    cancel: Cancel,
    fs: Option<Arc<dyn FileSystem>>,
    probe: Option<Arc<dyn Probe>>,
    index: IndexMode,
    cache_dir: Option<PathBuf>,
    watch: bool,
    code_dirs: Vec<PathBuf>,
    /// The cache a [`Workspaces`](crate::Workspaces) shares with its
    /// workspaces: `Some(None)` is a resolved in-memory index.
    shared: Option<Option<CacheCtx>>,
}

impl Options {
    /// Editor workspace folders, absolute: they bound the marker climb.
    pub fn workspace_folders(mut self, v: Vec<PathBuf>) -> Self {
        self.workspace_folders = v;
        self
    }

    /// Lists the markdown of a virtual checkout (vcs-enumerated mode).
    /// Default [`SlFiles`](mdroots_roots::SlFiles) (runs
    /// [Sapling](https://sapling-scm.com/)); [`NoEnumerator`](crate::NoEnumerator)
    /// turns enumeration off.
    pub fn enumerator(mut self, e: Arc<dyn Enumerator>) -> Self {
        self.enumerator = Some(e);
        self
    }

    /// Checked during discovery and indexing.
    pub fn cancel(mut self, c: Cancel) -> Self {
        self.cancel = c;
        self
    }

    pub fn fs(mut self, fs: Arc<dyn FileSystem>) -> Self {
        self.fs = Some(fs);
        self
    }

    pub fn probe(mut self, p: Arc<dyn Probe>) -> Self {
        self.probe = Some(p);
        self
    }

    /// Where the index lives; default [`IndexMode::Auto`].
    pub fn index(mut self, m: IndexMode) -> Self {
        self.index = m;
        self
    }

    /// The cache dir to use instead of the user's (tests use a temp dir).
    /// Created if missing. Ignored with [`IndexMode::Memory`].
    pub fn cache_dir(mut self, p: PathBuf) -> Self {
        self.cache_dir = Some(p);
        self
    }

    /// Watch the root for changes on disk (default off). Only a workspace
    /// that is the reconciler of a DB-backed marker, VCS or loose root on a
    /// local filesystem watches; see [`Workspace::watching`]. The
    /// [notify](https://crates.io/crates/notify) watcher and its thread
    /// stop when the last clone of the workspace drops.
    pub fn watch(mut self, on: bool) -> Self {
        self.watch = on;
        self
    }

    /// Extra dirs, absolute, that code mentions
    /// ([`LinkKind::CodeMention`]) resolve against: a relative mention tries
    /// the linking note's dir, then these in order, then the root. Each is
    /// canonicalized when a workspace opens; non-absolute dirs and dirs that
    /// cannot be canonicalized are ignored, duplicates dropped (first kept).
    /// A hit outside the root is a [`LinkStatus::Unindexed`] target.
    pub fn code_dirs(mut self, dirs: Vec<PathBuf>) -> Self {
        self.code_dirs = dirs;
        self
    }

    /// [`code_dirs`](Self::code_dirs), canonical and deduplicated.
    fn canonical_code_dirs(&self, fs: &dyn FileSystem) -> Vec<PathBuf> {
        let mut out: Vec<PathBuf> = Vec::new();
        for d in self.code_dirs.iter().filter(|d| d.is_absolute()) {
            if let Ok(c) = fs.canonicalize(d)
                && !out.contains(&c)
            {
                out.push(c);
            }
        }
        out
    }

    pub(crate) fn index_mode(&self) -> IndexMode {
        self.index
    }

    pub(crate) fn explicit_cache_dir(&self) -> Option<&Path> {
        self.cache_dir.as_deref()
    }

    pub(crate) fn has_explicit_io(&self) -> bool {
        self.fs.is_some() || self.probe.is_some()
    }

    /// Resolve the cache once, for every workspace opened with the result.
    pub(crate) fn with_shared_cache(mut self) -> Self {
        if self.shared.is_none() {
            self.shared = Some(CacheCtx::for_options(&self));
        }
        self
    }

    fn cache(&self) -> Option<CacheCtx> {
        match &self.shared {
            Some(c) => c.clone(),
            None => CacheCtx::for_options(self),
        }
    }

    pub(crate) fn io(&self) -> Result<Io, Error> {
        match (&self.fs, &self.probe) {
            (Some(fs), Some(p)) => Ok((fs.clone(), p.clone())),
            (None, None) => default_io(),
            _ => Err(Error::new(
                ErrorKind::Unsupported,
                "fs and probe must both be set",
            )),
        }
    }

    fn enumerator_or_default(&self) -> Arc<dyn Enumerator> {
        self.enumerator
            .clone()
            .unwrap_or_else(|| Arc::new(mdroots_roots::SlFiles))
    }
}

/// The filesystem and probe a workspace reads through.
pub(crate) type Io = (Arc<dyn FileSystem>, Arc<dyn Probe>);

#[cfg(unix)]
fn default_io() -> Result<Io, Error> {
    Ok((
        Arc::new(mdroots_core::StdFs),
        Arc::new(mdroots_roots::probe::StdProbe),
    ))
}

#[cfg(not(unix))]
fn default_io() -> Result<Io, Error> {
    Err(Error::new(
        ErrorKind::Unsupported,
        "no default filesystem on this platform: set fs and probe",
    ))
}

/// The root a workspace serves and why it was chosen.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct RootInfo {
    /// Canonical, absolute.
    pub path: PathBuf,
    pub mode: RootMode,
    /// One line, as discovery explains it.
    pub reason: String,
    pub nested_roots: Vec<PathBuf>,
}

/// Whether the index covers the whole root.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Freshness {
    /// Every note of the root is indexed.
    Fresh,
    /// A working set only (lazy and single-file roots).
    Lazy,
}

/// The outcome of [`Workspace::resolve`].
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct Resolution {
    /// Absolute, best first; may lie outside the root.
    pub targets: Vec<PathBuf>,
    pub step: Option<ResolveStep>,
    pub status: LinkStatus,
    /// Found by the Partial step only.
    pub hint: bool,
}

/// A link to a note, seen from the note it is in.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct Backlink {
    /// The note containing the link, absolute.
    pub from: PathBuf,
    /// Frontmatter title, else the first level-1 heading, else the file stem.
    pub from_title: String,
    /// Byte range of the link in `from`.
    pub range: Range<usize>,
    /// 0-based line of `range.start`.
    pub line: u32,
    pub in_code: bool,
}

#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct NoteSummary {
    pub path: PathBuf,
    pub title: String,
    /// Tag names, deduplicated, in document order.
    pub tags: Vec<String>,
    /// The file's modification time on disk; `None` when unknown (an
    /// overlay-only note, a failed stat, or a filesystem without times).
    pub modified: Option<SystemTime>,
    /// When the note was created: its frontmatter `date`
    /// ([zk](https://github.com/zk-org/zk)'s creation key), else `created`,
    /// when either parses as `YYYY-MM-DD`, `YYYY-MM-DD[T ]HH:MM[:SS]` or
    /// RFC 3339 (a time without an offset is UTC); else the file's birth time
    /// ([`FileSystem::created`]). `None` when neither is known. Birth times
    /// do not survive a copy or a `git clone` ([Git](https://git-scm.com)),
    /// which is why the frontmatter wins.
    pub created: Option<SystemTime>,
}

/// One link of a document, resolved.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct DocLink {
    pub range: Range<usize>,
    pub text_range: Range<usize>,
    pub kind: LinkKind,
    pub context: Context,
    /// The best target, absolute, when Resolved, Ambiguous or Unindexed.
    pub target: Option<PathBuf>,
    /// The text after the first `#` of the target as written (`^b` for a
    /// block anchor); `None` when there is none or it is empty.
    pub anchor: Option<String>,
    /// Line of a code mention `path:LINE`.
    pub line: Option<u32>,
    pub status: LinkStatus,
}

pub(crate) struct Inner {
    fs: Arc<dyn FileSystem>,
    probe: Arc<dyn Probe>,
    enumerator: Arc<dyn Enumerator>,
    root: RootInfo,
    freshness: Freshness,
    /// A single-file or lazy-without-root workspace: only its opened file
    /// belongs to it (see [`Workspaces`](crate::Workspaces)).
    single: bool,
    /// How [`Workspace::refresh`] re-lists the root.
    listing: Listing,
    /// The file the workspace was opened for, root-relative (empty for
    /// [`Workspace::open_at`]).
    opened: String,
    /// The persistent index; `None` in memory mode.
    index: Mutex<Option<IndexState>>,
    /// [`Options::code_dirs`], canonical; re-applied after a refresh
    /// rebuilds the store.
    code_dirs: Vec<PathBuf>,
    /// Editor overlays by root-relative path, re-applied after a refresh
    /// rebuilds the store.
    overlays: Mutex<BTreeMap<String, String>>,
    store: RwLock<MemStore>,
    /// [`Options::watch`] was set.
    want_watch: bool,
    /// The running watcher; dropping it closes the watch thread's channel.
    watcher: Mutex<Option<notify::RecommendedWatcher>>,
    /// Receivers of [`Workspace::subscribe`].
    subscribers: Mutex<Vec<Sender<Vec<PathBuf>>>>,
}

/// What [`Workspace::new`] assembles.
struct Parts {
    fs: Arc<dyn FileSystem>,
    probe: Arc<dyn Probe>,
    enumerator: Arc<dyn Enumerator>,
    root: RootInfo,
    freshness: Freshness,
    single: bool,
    listing: Listing,
    opened: String,
    index: Option<IndexState>,
    store: MemStore,
    watch: bool,
    code_dirs: Vec<PathBuf>,
}

/// One root, served from memory and, unless in memory mode, cached in a
/// per-root DB that one process (the reconciler) writes and the others
/// (peers) read. Cheap to clone; `Send + Sync`.
///
/// All work is synchronous: unless [`Options::watch`] is set there is no
/// background thread, so a short-lived process leaves nothing running
/// (docs/specs/index.md §1.5). Changes on disk are picked up by
/// [`Workspace::refresh`], [`Workspace::refresh_paths`], or the watcher.
#[derive(Clone)]
pub struct Workspace {
    inner: Arc<Inner>,
}

const _: () = {
    const fn assert<T: Clone + Send + Sync>() {}
    assert::<Workspace>();
};

impl Workspace {
    /// Discover the root of the existing file `path` and index it: the
    /// whole root, or for lazy and single-file decisions a working set (the
    /// file's directory, one level; or the file alone). The opened file is
    /// indexed unless it is binary or unreadable: read when it has no cache
    /// row or is dataless, otherwise taken from the cache if unchanged.
    ///
    /// With a cache (see [`IndexMode`]) discovery runs under the cache's
    /// `discover.lock` with the persistent registry, and a registered root
    /// is served from its DB: the reconciler (first process) re-lists and
    /// writes it, a peer reads the DB and re-reads only changed files. A
    /// single-file or rootless workspace, or a root without a registry row,
    /// stays in memory.
    pub fn open_for(path: &Path, opts: Options) -> Result<Workspace, Error> {
        let (fs, probe) = opts.io()?;
        let cancel = &opts.cancel;
        cancel.check()?;
        let file = checked_file(&*fs, path)?;
        let mut dopts = DiscoverOptions {
            workspace_folders: opts.workspace_folders.clone(),
            now_ms: now_ms(),
            ..Default::default()
        };
        let enumerator = opts.enumerator_or_default();
        let cache = opts.cache();
        let (d, root_id) = match &cache {
            Some(c) => {
                // A root discovery takes as recorded needs no links (a peer
                // re-reads only changed files); a stale row, or a verdict
                // that may be retried, is rediscovered and does. The note is
                // read before `discover.lock`, so a slow read never stalls
                // other processes' discovery.
                let recorded =
                    lookup_valid_for(&*c.registry(), &*probe, &file, &dopts.workspace_folders)
                        .is_some_and(|r| {
                            !matches!(
                                r.verdict_source,
                                VerdictSource::Rate | VerdictSource::Budget
                            )
                        });
                if !recorded {
                    dopts.link_dirs = link_dirs(&*fs, &file);
                }
                let _lock = DiscoverLock::acquire(&c.dir)?;
                let mut reg = c.registry();
                let d = discover(&*probe, &mut *reg, &*enumerator, &file, &dopts, cancel);
                let id = d.root.as_deref().and_then(|r| {
                    reg.lookup(r)
                        .filter(|rec| rec.path == r)
                        .map(|rec| rec.root_id)
                });
                (d, id)
            }
            None => {
                let mut reg = MemRegistry::new();
                dopts.link_dirs = link_dirs(&*fs, &file);
                let d = discover(&*probe, &mut reg, &*enumerator, &file, &dopts, cancel);
                (d, None)
            }
        };
        // Discovery reports cancellation as a lazy decision.
        cancel.check()?;
        let parent = file.parent().map(Path::to_path_buf).unwrap_or_default();
        let name = file
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let in_root = d.root.as_deref().and_then(|r| {
            file.strip_prefix(r)
                .ok()
                .map(|rel| (r.to_path_buf(), slash(rel)))
        });
        let (root, listing, opened, freshness, single) = match (d.mode, in_root) {
            (RootMode::Lazy, Some((root, rel))) => {
                let l = Listing::WorkingSet {
                    dir: parent,
                    name: name.clone(),
                };
                (root, l, rel, Freshness::Lazy, false)
            }
            (RootMode::Lazy | RootMode::SingleFile, _) | (_, None) => {
                (parent, Listing::Single, name, Freshness::Lazy, true)
            }
            (mode, Some((root, rel))) => (root, Listing::Root(mode), rel, Freshness::Fresh, false),
        };
        let index = match (&cache, root_id) {
            (Some(c), Some(id)) if !single => Some(c.open_index(&id, dopts.now_ms)?),
            _ => None,
        };
        let (index, store) = match index {
            Some(mut ix) => {
                let io = indexing::Io {
                    fs: &*fs,
                    probe: &*probe,
                    enumerator: &*enumerator,
                    root: &root,
                };
                let found =
                    indexing::sync(&io, &mut ix, &listing, &opened, Some(d.md), &[], cancel)?;
                let store = MemStore::from_contents(fs.clone(), root, found, cancel)?;
                (Some(ix), store)
            }
            None => {
                let files = match &listing {
                    Listing::WorkingSet { dir, name } => {
                        working_set(&*fs, &root, dir, name, &opened)
                    }
                    Listing::Single => vec![opened.clone()],
                    _ => {
                        let mut files = d.md;
                        files.push(opened.clone());
                        files
                    }
                };
                let store = MemStore::open_files(
                    fs.clone(),
                    root,
                    files,
                    std::slice::from_ref(&opened),
                    cancel,
                )?;
                (None, store)
            }
        };
        let info = RootInfo {
            path: store.root().to_path_buf(),
            mode: d.mode,
            reason: d.reason,
            nested_roots: d.nested_roots,
        };
        let code_dirs = opts.canonical_code_dirs(&*fs);
        let ws = Workspace::new(Parts {
            fs,
            probe,
            enumerator,
            root: info,
            freshness,
            single,
            listing,
            opened,
            index,
            store,
            watch: opts.watch,
            code_dirs,
        });
        ws.maybe_watch();
        // Housekeeping on this thread, after the workspace is ready; a cheap
        // registry read when GC is not due. Only over the real filesystem:
        // GC checks root paths on disk, which an explicit fs may not mirror.
        if let Some(c) = cache.as_ref().filter(|_| !opts.has_explicit_io()) {
            c.maybe_gc(now_ms());
        }
        Ok(ws)
    }

    /// Index the existing file `path` alone, without discovery: no cache
    /// dir, registry or discovery lock is touched, and nothing is cached.
    /// The root is the file's directory, the mode
    /// [`RootMode::SingleFile`], freshness [`Freshness::Lazy`]. Cheap enough
    /// to serve a file at once while [`Workspace::open_for`] runs elsewhere.
    pub fn open_single(path: &Path, opts: Options) -> Result<Workspace, Error> {
        let (fs, probe) = opts.io()?;
        opts.cancel.check()?;
        let file = checked_file(&*fs, path)?;
        let parent = file.parent().map(Path::to_path_buf).unwrap_or_default();
        let name = file
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let store = MemStore::open_files(
            fs.clone(),
            parent,
            vec![name.clone()],
            std::slice::from_ref(&name),
            &opts.cancel,
        )?;
        let info = RootInfo {
            path: store.root().to_path_buf(),
            mode: RootMode::SingleFile,
            reason: "single-file: opened without discovery".to_owned(),
            nested_roots: Vec::new(),
        };
        let code_dirs = opts.canonical_code_dirs(&*fs);
        Ok(Workspace::new(Parts {
            fs,
            probe,
            enumerator: opts.enumerator_or_default(),
            root: info,
            freshness: Freshness::Lazy,
            single: true,
            listing: Listing::Single,
            opened: name,
            index: None,
            store,
            watch: false,
            code_dirs,
        }))
    }

    /// Index the directory `root` as a root, without discovery. Always in
    /// memory: only discovered roots are cached.
    pub fn open_at(root: &Path, opts: Options) -> Result<Workspace, Error> {
        let (fs, probe) = opts.io()?;
        let root = fs.canonicalize(root)?;
        let store = MemStore::open(fs.clone(), root, &opts.cancel)?;
        let path = store.root().to_path_buf();
        let info = RootInfo {
            reason: format!("opened at {}", path.display()),
            path,
            mode: RootMode::Marker,
            nested_roots: Vec::new(),
        };
        let code_dirs = opts.canonical_code_dirs(&*fs);
        Ok(Workspace::new(Parts {
            fs,
            probe,
            enumerator: opts.enumerator_or_default(),
            root: info,
            freshness: Freshness::Fresh,
            single: false,
            listing: Listing::Walk,
            opened: String::new(),
            index: None,
            store,
            watch: false,
            code_dirs,
        }))
    }

    /// Open the notebook containing the directory `dir`: the root found
    /// the way [`open_for`](Self::open_for) finds it for a note, so `dir`
    /// may be a subdirectory of a notebook (as `zk` treats a path argument
    /// as a filter inside the notebook). Discovery starts from the first
    /// note under `dir` (breadth first, by name, hidden entries skipped);
    /// when there is none, or the root found does not contain `dir` (the
    /// note sits in a nested root, or is opened alone), `dir` itself is
    /// opened with [`open_at`](Self::open_at). The result's root always
    /// contains `dir`.
    pub fn open_dir(dir: &Path, opts: Options) -> Result<Workspace, Error> {
        let (fs, _) = opts.io()?;
        opts.cancel.check()?;
        let dir = fs.canonicalize(dir)?;
        if !fs.stat(&dir)?.is_dir {
            return Err(Error::new(
                ErrorKind::Io,
                format!("not a directory: {}", dir.display()),
            ));
        }
        if let Some(note) = first_note(&*fs, &dir, &opts.cancel)? {
            let ws = Workspace::open_for(&note, opts.clone())?;
            if !ws.is_single() && dir.starts_with(&ws.root().path) {
                return Ok(ws);
            }
        }
        Workspace::open_at(&dir, opts)
    }

    fn new(mut p: Parts) -> Self {
        set_code_dirs(&mut p.store, &p.code_dirs);
        Workspace {
            inner: Arc::new(Inner {
                fs: p.fs,
                probe: p.probe,
                enumerator: p.enumerator,
                root: p.root,
                freshness: p.freshness,
                single: p.single,
                listing: p.listing,
                opened: p.opened,
                code_dirs: p.code_dirs,
                index: Mutex::new(p.index),
                overlays: Mutex::default(),
                store: RwLock::new(p.store),
                want_watch: p.watch,
                watcher: Mutex::default(),
                subscribers: Mutex::default(),
            }),
        }
    }

    pub(crate) fn from_inner(inner: Arc<Inner>) -> Self {
        Workspace { inner }
    }

    /// Start the watcher if [`Options::watch`] asked for it, it is not
    /// running, and [`watch::watch_eligible`] holds now. A root notify
    /// cannot watch is simply not watched.
    fn maybe_watch(&self) {
        let i = &*self.inner;
        if !i.want_watch || !matches!(i.listing, Listing::Root(_)) {
            return;
        }
        let mut watcher = i.watcher.lock().unwrap_or_else(|e| e.into_inner());
        if watcher.is_some() {
            return;
        }
        let (role, has_db) = {
            let index = self.index();
            (index.as_ref().map(|ix| ix.locks.role()), index.is_some())
        };
        let root = i.root.path.as_path();
        let Some(class) = watch::fs_class(&*i.probe, root) else {
            return;
        };
        if watch::watch_eligible(i.root.mode, role, has_db, &class) {
            *watcher = watch::start(Arc::downgrade(&self.inner), root);
        }
    }

    /// Whether a native watcher is running for the root (see
    /// [`Options::watch`]).
    pub fn watching(&self) -> bool {
        self.inner
            .watcher
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    /// A channel of the absolute paths each watcher-driven refresh changed
    /// (a lost-events rescan sends every indexed note). Explicit
    /// [`refresh`](Self::refresh) and [`refresh_paths`](Self::refresh_paths)
    /// calls send nothing: their caller already knows.
    pub fn subscribe(&self) -> Receiver<Vec<PathBuf>> {
        let (tx, rx) = std::sync::mpsc::channel();
        self.subscribers().push(tx);
        rx
    }

    /// Send `paths` to every subscriber, dropping closed ones.
    pub(crate) fn notify_subscribers(&self, paths: Vec<PathBuf>) {
        if paths.is_empty() {
            return;
        }
        self.subscribers()
            .retain(|tx| tx.send(paths.clone()).is_ok());
    }

    fn subscribers(&self) -> MutexGuard<'_, Vec<Sender<Vec<PathBuf>>>> {
        self.inner
            .subscribers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// This process's role for the root's DB; `None` in memory mode.
    pub fn role(&self) -> Option<mdroots_index::Role> {
        self.index().as_ref().map(|ix| ix.locks.role())
    }

    /// The root's DB file; `None` in memory mode.
    pub fn cache(&self) -> Option<PathBuf> {
        self.index().as_ref().map(|ix| ix.db_path.clone())
    }

    /// Pick up changes on disk, synchronously. A peer first tries to become
    /// the reconciler (the previous one may have exited). The reconciler
    /// re-lists the root (or the lazy working set) and writes what changed
    /// to the DB; a peer re-reads the DB and re-reads changed files without
    /// writing. In memory mode the root is re-listed and re-read. Overlays
    /// survive. The root is stamped as seen (at most hourly), and a process
    /// whose DB file the registry no longer names (another process rebuilt
    /// a corrupt one) reopens the new file first.
    pub fn refresh(&self, cancel: &Cancel) -> Result<(), Error> {
        cancel.check()?;
        let i = &*self.inner;
        let root = i.root.path.as_path();
        let io = indexing::Io {
            fs: &*i.fs,
            probe: &*i.probe,
            enumerator: &*i.enumerator,
            root,
        };
        // Lock order: index, overlays, store; the index is held until the
        // new store is in place, so point refreshes cannot interleave.
        let mut index = self.index();
        let mut store = match index.as_mut() {
            Some(ix) => {
                ix.revalidate(now_ms())?;
                let current: Vec<String> = self.store().files().map(str::to_owned).collect();
                let found = indexing::sync(&io, ix, &i.listing, &i.opened, None, &current, cancel)?;
                MemStore::from_contents(i.fs.clone(), root.to_path_buf(), found, cancel)?
            }
            None => {
                let mut files = i
                    .listing
                    .list(&io, &i.opened, cancel)
                    .unwrap_or_else(|| self.store().files().map(str::to_owned).collect());
                cancel.check()?;
                let force: Vec<String> = match i.opened.is_empty() {
                    true => Vec::new(),
                    false => {
                        files.push(i.opened.clone());
                        vec![i.opened.clone()]
                    }
                };
                MemStore::open_files(i.fs.clone(), root.to_path_buf(), files, &force, cancel)?
            }
        };
        set_code_dirs(&mut store, &i.code_dirs);
        let overlays = self.overlays();
        for (rel, text) in overlays.iter() {
            store.set_overlay(rel, text);
        }
        *self.store_mut() = store;
        drop(overlays);
        drop(index);
        // A peer that was promoted may watch now.
        self.maybe_watch();
        Ok(())
    }

    /// Pick up changes to just `paths` (absolute; outside the root they are
    /// ignored), synchronously: a note is re-read, added or dropped; an
    /// existing directory adds the notes under it (hidden and pruned dirs
    /// skipped) and re-checks the indexed ones; a gone path drops every
    /// indexed note at or under it. The reconciler writes the changes to
    /// the DB (a peer first tries to become it, as in
    /// [`refresh`](Self::refresh)). The store is updated in place, overlays
    /// survive. A single-file workspace only re-checks its file, a lazy one
    /// its working-set directory and indexed notes. Returns the absolute
    /// paths whose content changed, sorted; when the root's DB file was
    /// replaced (a corruption rebuild), a full [`refresh`](Self::refresh)
    /// runs instead and every indexed note is returned.
    pub fn refresh_paths(&self, paths: &[PathBuf], cancel: &Cancel) -> Result<Vec<PathBuf>, Error> {
        cancel.check()?;
        let i = &*self.inner;
        let root = i.root.path.as_path();
        let mut index = self.index();
        let candidates = self.candidates(paths, cancel)?;
        if candidates.is_empty() {
            return Ok(Vec::new());
        }
        if let Some(ix) = index.as_mut()
            && ix.revalidate(now_ms())?
        {
            // A new DB file (a rebuild, or a peer following one): patching
            // a few paths is not enough, re-read everything.
            drop(index);
            self.refresh(cancel)?;
            return Ok(self.files());
        }
        let listed: Vec<String> = candidates.iter().cloned().collect();
        let contents = match index.as_mut() {
            Some(ix) => {
                const POINT_LOOKUP_LIMIT: usize = 1024;
                let rows: Vec<_> = if listed.len() <= POINT_LOOKUP_LIMIT {
                    ix.db.rows_for_paths(&listed)?
                } else {
                    ix.db
                        .rows()?
                        .into_iter()
                        .filter(|r| candidates.contains(&r.path))
                        .collect()
                };
                let db = match ix.locks.role() {
                    mdroots_index::Role::Reconciler => Some(&mut ix.db),
                    mdroots_index::Role::Peer => None,
                };
                mdroots_index::reconcile(db, &rows, &*i.fs, root, Some(&listed), &[], cancel)?.0
            }
            None => {
                mdroots_index::reconcile(None, &[], &*i.fs, root, Some(&listed), &[], cancel)?.0
            }
        };
        let mut found: BTreeMap<String, Arc<[u8]>> = contents.into_iter().collect();
        let changes: Vec<(String, Option<Arc<[u8]>>)> = listed
            .into_iter()
            .filter_map(|rel| match found.remove(&rel) {
                Some(bytes) => Some((rel, Some(bytes))),
                // Still a file (dataless, unreadable): leave it as it is.
                None if i.fs.stat(&root.join(&rel)).is_ok_and(|m| m.is_file) => None,
                None => Some((rel, None)),
            })
            .collect();
        // Overlays live in the store's entries and survive apply_contents.
        let changed = self.store_mut().apply_contents(changes);
        Ok(changed.iter().map(|rel| self.abs(rel)).collect())
    }

    /// The root-relative notes `paths` ask [`refresh_paths`](Self::refresh_paths)
    /// to re-check.
    fn candidates(&self, paths: &[PathBuf], cancel: &Cancel) -> Result<BTreeSet<String>, Error> {
        let i = &*self.inner;
        let root = i.root.path.as_path();
        let store = self.store();
        let mut out = BTreeSet::new();
        for p in paths {
            cancel.check()?;
            let Ok(rel) = p.strip_prefix(root) else {
                continue;
            };
            if i.root.nested_roots.iter().any(|n| p.starts_with(n)) {
                continue;
            }
            // The root itself is a directory like any other.
            let rel = slash(rel);
            let prefix = match rel.is_empty() {
                true => String::new(),
                false => format!("{rel}/"),
            };
            let indexed_under = || {
                store
                    .files()
                    .filter(|f| *f == rel || f.starts_with(&prefix))
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            };
            match i.fs.stat(p) {
                Ok(m) if m.is_dir => {
                    let found = mdroots_core::walk_md(&*i.fs, p, cancel).unwrap_or_default();
                    out.extend(found.into_iter().map(|f| format!("{prefix}{f}")));
                    out.extend(indexed_under());
                }
                Ok(m) if m.is_file => {
                    let name = rel.rsplit('/').next().unwrap_or_default();
                    if is_note(name) {
                        out.insert(rel);
                    }
                }
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => out.extend(indexed_under()),
                Err(_) => {}
            }
        }
        out.retain(|rel| {
            !rel.split('/')
                .any(|c| c.starts_with('.') || mdroots_roots::pruned_dir(c))
                && !i
                    .root
                    .nested_roots
                    .iter()
                    .any(|n| root.join(rel).starts_with(n))
                && match &i.listing {
                    Listing::Single => *rel == i.opened,
                    Listing::WorkingSet { dir, .. } => {
                        store.document(rel).is_some()
                            || root.join(rel).parent() == Some(dir.as_path())
                    }
                    Listing::Root(_) | Listing::Walk => true,
                }
        });
        Ok(out)
    }

    pub fn root(&self) -> RootInfo {
        self.inner.root.clone()
    }

    pub fn freshness(&self) -> Freshness {
        self.inner.freshness
    }

    /// Indexed notes, absolute, sorted.
    pub fn files(&self) -> Vec<PathBuf> {
        let mut v: Vec<PathBuf> = self.store().files().map(|f| self.abs(f)).collect();
        v.sort();
        v
    }

    /// Every indexed note, sorted by path.
    pub fn notes(&self) -> Vec<NoteSummary> {
        self.notes_where(|_| true)
    }

    /// The notes carrying `tag`, compared case-insensitively, sorted by
    /// path like [`notes`](Self::notes). Empty when none match.
    pub fn notes_with_tag(&self, tag: &str) -> Vec<NoteSummary> {
        let want = tag.to_lowercase();
        self.notes_where(|doc| doc.tags().any(|t| t.name.to_lowercase() == want))
    }

    fn notes_where(&self, keep: impl Fn(&Document) -> bool) -> Vec<NoteSummary> {
        let store = self.store();
        let mut v: Vec<NoteSummary> = store
            .documents()
            .filter(|(_, doc)| keep(doc))
            .map(|(rel, doc)| self.note_summary(rel, doc))
            .collect();
        v.sort_by(|a, b| a.path.cmp(&b.path));
        v
    }

    /// Build a full [`NoteSummary`] for an indexed note, statting disk for
    /// modification and creation times.
    pub(crate) fn note_summary(&self, rel: &str, doc: &Document) -> NoteSummary {
        let path = self.abs(rel);
        NoteSummary {
            modified: self.modified(&path),
            created: fm_created(doc).or_else(|| self.inner.fs.created(&path)),
            title: title(rel, doc),
            tags: tag_names(doc),
            path,
        }
    }

    /// `path`'s modification time on disk; `None` when the stat fails or
    /// the filesystem reports no time (exactly zero, as in-memory
    /// filesystems do). Times before the epoch are kept.
    pub(crate) fn modified(&self, path: &Path) -> Option<SystemTime> {
        let ns = self.inner.fs.stat(path).ok()?.mtime_ns;
        if ns == 0 {
            return None;
        }
        let secs = u64::try_from(ns.unsigned_abs() / 1_000_000_000).ok()?;
        let nanos = (ns.unsigned_abs() % 1_000_000_000) as u32;
        let d = Duration::new(secs, nanos);
        if ns > 0 {
            UNIX_EPOCH.checked_add(d)
        } else {
            UNIX_EPOCH.checked_sub(d)
        }
    }

    /// Each tag with the number of notes carrying it. Tags differing only
    /// in case are one tag (as [`notes_with_tag`](Self::notes_with_tag)
    /// matches them): its label is the spelling most notes use (on a tie,
    /// the one met first in path order) and a note counts once. Sorted by
    /// lowercase name.
    pub fn tags(&self) -> Vec<(String, usize)> {
        self.tags_under(&[])
    }

    /// [`tags`](Self::tags) over the notes at or under any of `paths`
    /// (absolute; canonicalized where they exist); every note when `paths`
    /// is empty. `mdroots tags PATH` lists a subdirectory's tags with it.
    pub fn tags_under(&self, paths: &[PathBuf]) -> Vec<(String, usize)> {
        let within: Vec<PathBuf> = paths
            .iter()
            .map(|p| self.inner.fs.canonicalize(p).unwrap_or_else(|_| p.clone()))
            .collect();
        let store = self.store();
        struct Spelling {
            name: String,
            count: usize,
            last_note: usize,
        }
        struct Group {
            count: usize,
            last_note: usize,
            spellings: Vec<Spelling>,
        }
        // Lowercase name -> note count and spellings in first-seen path order.
        let mut groups: HashMap<String, Group> = HashMap::new();
        let mut key_buf = String::new();
        for (idx, rel) in store.files().enumerate() {
            let Some(doc) = store.document(rel) else {
                continue;
            };
            if !within.is_empty() {
                let path = self.abs(rel);
                if !within.iter().any(|w| path.starts_with(w)) {
                    continue;
                }
            }
            let note_id = idx + 1;
            for tag in doc.tags() {
                let raw = tag.name.as_str();
                let key: Cow<'_, str> = if raw.is_ascii() {
                    if raw.bytes().all(|b| !b.is_ascii_uppercase()) {
                        Cow::Borrowed(raw)
                    } else {
                        key_buf.clear();
                        key_buf.push_str(raw);
                        key_buf.make_ascii_lowercase();
                        Cow::Borrowed(key_buf.as_str())
                    }
                } else {
                    Cow::Owned(raw.to_lowercase())
                };
                let g = match groups.get_mut(key.as_ref()) {
                    Some(g) => g,
                    None => groups.entry(key.into_owned()).or_insert_with(|| Group {
                        count: 0,
                        last_note: 0,
                        spellings: Vec::new(),
                    }),
                };
                if g.last_note != note_id {
                    g.last_note = note_id;
                    g.count += 1;
                }
                match g.spellings.iter_mut().find(|s| s.name == raw) {
                    Some(s) => {
                        if s.last_note != note_id {
                            s.last_note = note_id;
                            s.count += 1;
                        }
                    }
                    None => g.spellings.push(Spelling {
                        name: raw.to_owned(),
                        count: 1,
                        last_note: note_id,
                    }),
                }
            }
        }
        let mut out: Vec<(String, String, usize)> = groups
            .into_iter()
            .map(|(key, g)| {
                // max_by_key keeps the last maximum: reverse for the first.
                let label = g
                    .spellings
                    .into_iter()
                    .rev()
                    .max_by_key(|s| s.count)
                    .map(|s| s.name)
                    .unwrap_or_default();
                (key, label, g.count)
            })
            .collect();
        out.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        out.into_iter().map(|(_, label, n)| (label, n)).collect()
    }

    /// The root's effective settings (link style, tag syntaxes, broken-link
    /// severity, docs dir) and where each came from: a tool config, a
    /// marker's default, the convention vote or mdroots' default
    /// ([`explain`](mdroots_resolve::dialect::explain)). `mdroots roots`
    /// prints them.
    pub fn settings(&self) -> Vec<Setting> {
        let store = self.store();
        let mut vote = store.vote();
        let mut out = explain(store.conventions(), &vote);
        // Severity comes from the counts diagnostics use, not the vote's:
        // those also count links to unindexed files on disk as resolved.
        let lazy = self.inner.freshness == Freshness::Lazy;
        let share = store.reporting_policy(lazy).resolved_share;
        vote.explicit_links = share.is_some().into();
        vote.resolved_share = share.unwrap_or(1.0) as f32;
        let severity = explain(store.conventions(), &vote)
            .into_iter()
            .find(|s| s.name == "broken links");
        if let Some(severity) = severity {
            for row in out.iter_mut().filter(|r| r.name == severity.name) {
                *row = severity.clone();
            }
        }
        out
    }

    /// Resolve the first link in `link_text` (e.g. `[[note]]`), written in
    /// `from`, with goto semantics (the Partial step is allowed).
    pub fn resolve(&self, from: &Path, link_text: &str) -> Result<Resolution, Error> {
        let rel = self.rel(from)?;
        let doc = parse(link_text, Dialect::detect_from_path(Path::new(&rel)));
        let link = doc
            .links()
            .next()
            .ok_or_else(|| Error::new(ErrorKind::Unsupported, "not a link"))?;
        let r = self.store().resolve_link(&rel, link, true);
        Ok(Resolution {
            targets: r.targets.iter().map(|t| self.abs(t)).collect(),
            step: r.step,
            status: r.status,
            hint: r.hint,
        })
    }

    /// Every link of the note, in source order. Empty for a path inside
    /// the root that is not indexed.
    pub fn document_links(&self, path: &Path) -> Result<Vec<DocLink>, Error> {
        let rel = self.rel(path)?;
        let store = self.store();
        Ok(store
            .links(&rel)
            .into_iter()
            .map(|(l, r)| self.doc_link(l, r))
            .collect())
    }

    /// The first link of the note in source order whose byte range contains
    /// `offset`, resolved without the Partial step (matching
    /// [`document_links`](Self::document_links)). `None` when no link covers
    /// `offset` or the path is not indexed.
    pub fn link_at(&self, path: &Path, offset: usize) -> Result<Option<DocLink>, Error> {
        let rel = self.rel(path)?;
        let store = self.store();
        let Some(doc) = store.document(&rel) else {
            return Ok(None);
        };
        let Some(l) = doc.links().find(|l| l.range.contains(&offset)) else {
            return Ok(None);
        };
        let r = store.resolve_link(&rel, l, false);
        Ok(Some(self.doc_link(l.clone(), r)))
    }

    fn doc_link(&self, l: Link, r: mdroots_resolve::ladder::Resolution) -> DocLink {
        let target = match r.status {
            LinkStatus::Resolved | LinkStatus::Ambiguous | LinkStatus::Unindexed => {
                r.targets.first().map(|t| self.abs(t))
            }
            _ => None,
        };
        let anchor = raw_anchor(&l).map(str::to_owned);
        DocLink {
            line: l.target().line(),
            range: l.range,
            text_range: l.text_range,
            kind: l.kind,
            context: l.context,
            target,
            anchor,
            status: r.status,
        }
    }

    /// Links to the note from indexed notes, sorted by source path,
    /// including the note's own links to itself (`[[self]]`, `[x](#sec)`:
    /// LSP references want them; `mdroots backlinks` drops them). Empty
    /// for a path inside the root that is not indexed.
    pub fn backlinks(&self, path: &Path) -> Result<Vec<Backlink>, Error> {
        let rel = self.rel(path)?;
        let store = self.store();
        if store.document(&rel).is_none() {
            return Ok(Vec::new());
        }
        let mut cached = None;
        Ok(store
            .backlinks(&rel)
            .into_iter()
            .filter_map(|(from, l)| self.backlink(&store, from, &l, &mut cached))
            .collect())
    }

    /// `l`, a link in `from` (root-relative), as a [`Backlink`], reusing
    /// `cached` `(from, title)` across consecutive links from the same note.
    pub(crate) fn backlink(
        &self,
        store: &MemStore,
        from: String,
        l: &Link,
        cached: &mut Option<(String, String)>,
    ) -> Option<Backlink> {
        let doc = store.document(&from)?;
        let (line, _) =
            doc.line_index()
                .line_col(doc.source(), l.range.start, PositionEncoding::Utf8);
        let from_title = match cached {
            Some((prev, t)) if *prev == from => t.clone(),
            _ => {
                let t = title(&from, doc);
                *cached = Some((from.clone(), t.clone()));
                t
            }
        };
        Some(Backlink {
            from: self.abs(&from),
            from_title,
            range: l.range.clone(),
            line,
            in_code: matches!(l.context, Context::CodeBlock | Context::InlineCode),
        })
    }

    /// The note's diagnostics under the root's
    /// [`DiagnosticPolicy`](mdroots_core::DiagnosticPolicy)
    /// (computed once, kept until the next content change or refresh).
    /// Empty for a path inside the root that is not indexed.
    pub fn diagnostics(&self, path: &Path, cancel: &Cancel) -> Result<Vec<Diagnostic>, Error> {
        cancel.check()?;
        let rel = self.rel(path)?;
        let store = self.store();
        if store.document(&rel).is_none() {
            return Ok(Vec::new());
        }
        let policy = store.reporting_policy(self.inner.freshness == Freshness::Lazy);
        Ok(policy.diagnostics(&store, &rel))
    }

    /// Unsaved editor text for a note inside the root; adds it to the index
    /// if it is not indexed.
    pub fn set_overlay(&self, path: &Path, text: &str) -> Result<(), Error> {
        let rel = self.rel(path)?;
        let mut overlays = self.overlays();
        self.store_mut().set_overlay(&rel, text);
        overlays.insert(rel, text.to_owned());
        Ok(())
    }

    pub fn clear_overlay(&self, path: &Path) -> Result<(), Error> {
        let rel = self.rel(path)?;
        let mut overlays = self.overlays();
        self.store_mut().clear_overlay(&rel);
        overlays.remove(&rel);
        Ok(())
    }

    /// 0-based (line, column) of byte `offset` in the note's current text
    /// (the overlay wins). `Unsupported` for a note that is not indexed.
    pub fn line_col(
        &self,
        path: &Path,
        offset: usize,
        enc: PositionEncoding,
    ) -> Result<(u32, u32), Error> {
        let rel = self.rel(path)?;
        let store = self.store();
        let doc = store
            .document(&rel)
            .ok_or_else(|| Error::new(ErrorKind::Unsupported, format!("{rel}: not indexed")))?;
        Ok(doc.line_index().line_col(doc.source(), offset, enc))
    }

    /// 0-based `(line, column)` for each byte offset in `offsets`, in the
    /// note's current text (the overlay wins). `Unsupported` for a note that
    /// is not indexed.
    pub fn line_cols(
        &self,
        path: &Path,
        offsets: &[usize],
        enc: PositionEncoding,
    ) -> Result<Vec<(u32, u32)>, Error> {
        let rel = self.rel(path)?;
        let store = self.store();
        let doc = store
            .document(&rel)
            .ok_or_else(|| Error::new(ErrorKind::Unsupported, format!("{rel}: not indexed")))?;
        let index = doc.line_index();
        let src = doc.source();
        Ok(offsets
            .iter()
            .map(|&off| index.line_col(src, off, enc))
            .collect())
    }

    /// Whether only the opened file belongs to this workspace.
    pub(crate) fn is_single(&self) -> bool {
        self.inner.single
    }

    /// The `FileSystem` this workspace reads through (the embedder's, or `StdFs`).
    pub fn fs(&self) -> &dyn FileSystem {
        &*self.inner.fs
    }

    pub(crate) fn fs_arc(&self) -> Arc<dyn FileSystem> {
        self.inner.fs.clone()
    }

    pub(crate) fn store(&self) -> RwLockReadGuard<'_, MemStore> {
        self.inner.store.read().unwrap_or_else(|e| e.into_inner())
    }

    fn store_mut(&self) -> RwLockWriteGuard<'_, MemStore> {
        self.inner.store.write().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn index(&self) -> MutexGuard<'_, Option<IndexState>> {
        self.inner.index.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Lock order: the index (when taken), overlays, then the store.
    pub(crate) fn overlays(&self) -> MutexGuard<'_, BTreeMap<String, String>> {
        self.inner
            .overlays
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// `p` canonicalized and made root-relative (`/`-separated).
    pub(crate) fn rel(&self, p: &Path) -> Result<String, Error> {
        let canon = self.inner.fs.canonicalize(p)?;
        let rel = canon
            .strip_prefix(&self.inner.root.path)
            .map_err(|_| Error::new(ErrorKind::Unsupported, "outside root"))?;
        if rel.as_os_str().is_empty() {
            return Err(Error::new(ErrorKind::Unsupported, "the root is not a note"));
        }
        Ok(slash(rel))
    }

    /// A root-relative path (possibly `../`-relative) as a clean absolute
    /// path.
    pub(crate) fn abs(&self, rel: &str) -> PathBuf {
        clean_path(&self.inner.root.path.join(rel))
    }
}

/// The lazy working set: the opened file plus the notes of its directory
/// (one level, no hidden, editor-temp or dataless entries, the first
/// [`WORKING_SET_CAP`] by name, opened file included), root-relative. An unreadable directory
/// leaves the opened file alone.
pub(crate) fn working_set(
    fs: &dyn FileSystem,
    root: &Path,
    dir: &Path,
    name: &str,
    opened: &str,
) -> Vec<String> {
    let dir_rel = dir.strip_prefix(root).map(slash).unwrap_or_default();
    let mut out: Vec<String> = fs
        .read_dir(dir)
        .unwrap_or_default()
        .into_iter()
        .filter(|(n, m)| n != name && m.is_file && !m.dataless && is_note(n) && !is_temp(n))
        .take(WORKING_SET_CAP - 1) // room for the opened file
        .map(|(n, _)| match dir_rel.is_empty() {
            true => n,
            false => format!("{dir_rel}/{n}"),
        })
        .collect();
    out.push(opened.to_owned());
    out
}

pub(crate) fn title_str<'a>(rel: &'a str, doc: &'a Document) -> &'a str {
    doc.frontmatter()
        .and_then(|f| f.title())
        .or_else(|| doc.headings().find(|h| h.level == 1).map(|h| &*h.text))
        .unwrap_or_else(|| {
            Path::new(rel)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("")
        })
}

pub(crate) fn title(rel: &str, doc: &Document) -> String {
    title_str(rel, doc).to_owned()
}

/// The first note under `dir`, breadth first, entries by name, hidden
/// entries skipped; at most [`WORKING_SET_CAP`] directories are listed.
fn first_note(fs: &dyn FileSystem, dir: &Path, cancel: &Cancel) -> Result<Option<PathBuf>, Error> {
    let mut queue = std::collections::VecDeque::from([dir.to_path_buf()]);
    let mut listed = 0;
    while let Some(d) = queue.pop_front() {
        cancel.check()?;
        listed += 1;
        if listed > WORKING_SET_CAP {
            break;
        }
        let Ok(entries) = fs.read_dir(&d) else {
            continue;
        };
        let mut subdirs = Vec::new();
        for (name, m) in entries {
            if is_temp(&name) {
                continue;
            }
            if m.is_file && is_note(&name) {
                return Ok(Some(d.join(name)));
            }
            if m.is_dir {
                subdirs.push(d.join(name));
            }
        }
        queue.extend(subdirs);
    }
    Ok(None)
}

/// The creation time in the frontmatter: `date`, else `created`.
pub(crate) fn fm_created(doc: &Document) -> Option<SystemTime> {
    let fm = doc.frontmatter()?;
    ["date", "created"].iter().find_map(|k| match fm.get(k)? {
        mdroots_syntax::Value::Str(s) => parse_fm_date(s),
        _ => None,
    })
}

/// A frontmatter date: `YYYY-MM-DD`, `YYYY-MM-DD[T ]HH:MM[:SS[.frac]]`,
/// optionally followed by `Z` or `±HH:MM` (RFC 3339). A time without an
/// offset is UTC. Surrounding quotes and blanks are ignored. The absolute
/// forms of [`crate::query::parse_date`] that name at least a day.
pub(crate) fn parse_fm_date(s: &str) -> Option<SystemTime> {
    let s = s.trim().trim_matches(|c| c == '"' || c == '\'');
    if s.len() < 10 {
        return None;
    }
    crate::query::parse_absolute(s)
}

pub(crate) fn tag_names(doc: &Document) -> Vec<String> {
    let mut seen = BTreeSet::new();
    doc.tags()
        .filter(|t| seen.insert(t.name.clone()))
        .map(|t| t.name.clone())
        .collect()
}

/// `p`'s components joined with `/`.
pub(crate) fn slash(p: &Path) -> String {
    p.components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

/// Hand `dirs` (absolute) to the store, root-relative.
fn set_code_dirs(store: &mut MemStore, dirs: &[PathBuf]) {
    let root = store.root().to_path_buf();
    let rel = dirs
        .iter()
        .filter_map(|d| outside_rel(Some(&root), d))
        .collect();
    store.set_code_dirs(rel);
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_default()
}
