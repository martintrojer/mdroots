//! Link-graph queries over a workspace: orphans, missing backlinks, related
//! notes and the notes one link away. An edge `a → b` is a link in `a` that
//! [`Workspace::backlinks`] reports for `b`: a link in prose, a heading,
//! HTML or frontmatter (not code, not a footnote) that resolves to the
//! indexed note `b`; an ambiguous link is an edge to every candidate.
//! Broken links and links to files that are not notes are no edges.
//! Self-links never count ([zk](https://github.com/zk-org/zk) counts them:
//! a note linking only to itself is an orphan here, not in zk).
//!
//! Queries read directly from the store's cached backlink and adjacency index
//! (built once on first use and dropped on any content change). They need
//! every note indexed: on a [`Freshness::Lazy`] root they are an
//! `Unsupported` error rather than a partial answer.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use mdroots_core::MemStore;

use crate::{Error, ErrorKind, Freshness, NoteSummary, Workspace};

impl Workspace {
    /// Reject link-graph queries on a lazy root.
    fn require_full_index(&self) -> Result<(), Error> {
        if self.freshness() == Freshness::Lazy {
            return Err(Error::new(
                ErrorKind::Unsupported,
                "link-graph queries need a full index (this root is lazy)",
            ));
        }
        Ok(())
    }

    /// The summaries of root-relative `rels`, sorted by [`PathBuf`], using
    /// an already-held store guard (no second lock, no full-workspace scan).
    fn summaries<'a>(
        &self,
        store: &MemStore,
        rels: impl IntoIterator<Item = &'a str>,
    ) -> Vec<NoteSummary> {
        let mut v: Vec<NoteSummary> = rels
            .into_iter()
            .filter_map(|rel| Some(self.note_summary(rel, store.document(rel)?)))
            .collect();
        v.sort_by(|a, b| a.path.cmp(&b.path));
        v
    }

    /// Notes no other note links to, sorted by path.
    pub fn orphans(&self) -> Result<Vec<NoteSummary>, Error> {
        self.require_full_index()?;
        let store = self.store();
        Ok(self.summaries(&store, store.graph_orphans()))
    }

    /// Root-relative paths of orphan notes (no other note links to them).
    pub(crate) fn orphan_rels(&self) -> Result<BTreeSet<String>, Error> {
        self.require_full_index()?;
        let store = self.store();
        Ok(store
            .graph_orphans()
            .into_iter()
            .map(str::to_owned)
            .collect())
    }

    /// Root-relative paths of notes missing at least one backlink.
    pub(crate) fn missing_backlink_target_rels(&self) -> Result<BTreeSet<String>, Error> {
        self.require_full_index()?;
        let store = self.store();
        Ok(store
            .graph_missing_backlinks()
            .into_iter()
            .map(|(_, b)| b.to_owned())
            .collect())
    }

    /// Root-relative paths of notes related to every path in `paths`.
    pub(crate) fn related_rels(&self, paths: &[PathBuf]) -> Result<BTreeSet<String>, Error> {
        self.require_full_index()?;
        let mut rels = Vec::with_capacity(paths.len());
        for p in paths {
            rels.push(self.rel(p)?);
        }
        let store = self.store();
        let mut all: Option<BTreeSet<String>> = None;
        for rel in &rels {
            let set: BTreeSet<String> = store
                .graph_related(rel)
                .into_iter()
                .map(|(p, _)| p.to_owned())
                .collect();
            all = Some(match all {
                Some(a) => a.intersection(&set).cloned().collect(),
                None => set,
            });
        }
        Ok(all.unwrap_or_default())
    }

    /// `(from, to)` pairs where `from` links to `to` but `to` does not link
    /// back, sorted by `from` then `to`.
    pub fn missing_backlinks(&self) -> Result<Vec<(PathBuf, PathBuf)>, Error> {
        self.require_full_index()?;
        let store = self.store();
        let mut pairs = store.graph_missing_backlinks();
        pairs.sort_unstable_by(|(a1, b1), (a2, b2)| {
            Path::new(a1)
                .cmp(Path::new(a2))
                .then_with(|| Path::new(b1).cmp(Path::new(b2)))
        });
        let root = self.abs("");
        Ok(pairs
            .into_iter()
            .map(|(a, b)| (root.join(a), root.join(b)))
            .collect())
    }

    /// Notes `m` at the end of a directed two-hop path `path → k → m` or at
    /// the start of one `m → k → path`, other than `path` and the notes
    /// linked with `path` either way, as `zk list --related` (zk 0.15.6:
    /// nothing further than two hops). Each comes with the number of
    /// distinct intermediaries `k`, highest first, then by path. Empty for
    /// a path inside the root that is not indexed.
    pub fn related(&self, path: &Path) -> Result<Vec<(NoteSummary, usize)>, Error> {
        let rel = self.rel(path)?;
        self.require_full_index()?;
        let store = self.store();
        let mut v: Vec<(NoteSummary, usize)> = store
            .graph_related(&rel)
            .into_iter()
            .filter_map(|(r, score)| Some((self.note_summary(r, store.document(r)?), score)))
            .collect();
        v.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.path.cmp(&b.0.path)));
        Ok(v)
    }

    /// The notes `path` links to (deduplicated, no self-link), sorted by
    /// path: `zk list --linked-by`.
    pub fn links_from(&self, path: &Path) -> Result<Vec<NoteSummary>, Error> {
        let rel = self.rel(path)?;
        self.require_full_index()?;
        let store = self.store();
        Ok(self.summaries(&store, store.graph_out(&rel)))
    }

    /// The notes linking to `path` (deduplicated, no self-link), sorted by
    /// path: `zk list --link-to`.
    pub fn links_to(&self, path: &Path) -> Result<Vec<NoteSummary>, Error> {
        let rel = self.rel(path)?;
        self.require_full_index()?;
        let store = self.store();
        Ok(self.summaries(&store, store.graph_in(&rel)))
    }
}
