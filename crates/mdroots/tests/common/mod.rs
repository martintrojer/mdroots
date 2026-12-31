//! Helpers shared by the facade's integration tests (in-memory trees). Each
//! test binary uses only some of them.
#![allow(dead_code)]

use std::io;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use mdroots::{FileSystem, NoEnumerator, Options, Workspace};
use mdroots_core::{FsKind, MemFs, Meta};
use mdroots_roots::probe::FakeProbe;

pub fn p(s: &str) -> PathBuf {
    PathBuf::from(s)
}

/// The same files in a `MemFs` and a `FakeProbe` (home `/h`).
pub fn both<'a>(files: impl IntoIterator<Item = &'a (&'a str, &'a str)>) -> (MemFs, FakeProbe) {
    let mut fs = MemFs::new();
    let mut probe = FakeProbe::new().home("/h");
    for (path, text) in files {
        fs = fs.with_file(path, text);
        probe = probe.file(path, text);
    }
    (fs, probe)
}

pub fn opts(fs: Arc<dyn FileSystem>, probe: Arc<dyn mdroots::Probe>) -> Options {
    Options::default()
        .fs(fs)
        .probe(probe)
        .enumerator(Arc::new(NoEnumerator))
}

/// [`both`], opened at `at`.
pub fn open(files: &[(&str, &str)], at: &str) -> Workspace {
    let (fs, probe) = both(files);
    Workspace::open_for(Path::new(at), opts(Arc::new(fs), Arc::new(probe))).unwrap()
}

/// The calls a [`HookedFs`] reports.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Op {
    Read,
    Stat,
    ReadDir,
}

/// A `MemFs` calling `hook` with its `state` before each read, stat and
/// `read_dir`. Derefs to the state.
pub struct HookedFs<S> {
    pub inner: MemFs,
    state: S,
    hook: fn(&S, Op, &Path),
}

impl<S> HookedFs<S> {
    pub fn new(inner: MemFs, state: S, hook: fn(&S, Op, &Path)) -> Arc<Self> {
        Arc::new(HookedFs { inner, state, hook })
    }
}

impl<S> Deref for HookedFs<S> {
    type Target = S;

    fn deref(&self) -> &S {
        &self.state
    }
}

impl<S: Send + Sync> FileSystem for HookedFs<S> {
    fn read(&self, p: &Path) -> io::Result<(Arc<[u8]>, Meta)> {
        (self.hook)(&self.state, Op::Read, p);
        self.inner.read(p)
    }
    fn stat(&self, p: &Path) -> io::Result<Meta> {
        (self.hook)(&self.state, Op::Stat, p);
        self.inner.stat(p)
    }
    fn read_dir(&self, p: &Path) -> io::Result<Vec<(String, Meta)>> {
        (self.hook)(&self.state, Op::ReadDir, p);
        self.inner.read_dir(p)
    }
    fn canonicalize(&self, p: &Path) -> io::Result<PathBuf> {
        self.inner.canonicalize(p)
    }
    fn case_sensitive(&self, d: &Path) -> bool {
        self.inner.case_sensitive(d)
    }
    fn fs_kind(&self, d: &Path) -> FsKind {
        self.inner.fs_kind(d)
    }
}
