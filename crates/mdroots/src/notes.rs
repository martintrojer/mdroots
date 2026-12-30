//! Read-only note queries for editors: outline, fuzzy note search, preview
//! and current text.

use std::collections::{BTreeMap, HashMap};
use std::ops::Range;
use std::path::{Path, PathBuf};

use mdroots_core::memstore::{counts, heading_index};
use mdroots_core::{Error, ErrorKind, MemStore};
use mdroots_resolve::ladder::LinkStatus;
use mdroots_syntax::{Document, Heading, Link, LinkKind, Value};

use crate::workspace::{Backlink, NoteSummary, Workspace, title};

/// What a hover or picker shows for a note.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq)]
pub struct Preview {
    /// Frontmatter title, else the first level-1 heading, else the file stem.
    pub title: String,
    /// Frontmatter entries in document order; lists joined with `", "`,
    /// null as `""`.
    pub frontmatter: Vec<(String, String)>,
    /// The first lines after the frontmatter, leading blank lines dropped.
    pub excerpt: String,
}

impl Workspace {
    /// The note's headings in source order (overlay wins). Empty for a path
    /// inside the root that is not indexed.
    pub fn outline(&self, path: &Path) -> Result<Vec<Heading>, Error> {
        let rel = self.rel(path)?;
        let store = self.store();
        Ok(store
            .document(&rel)
            .map(|d| d.headings().cloned().collect())
            .unwrap_or_default())
    }

    /// Notes whose title, file stem or a frontmatter alias contains `query`
    /// as a case-insensitive subsequence, best first: an exact match, then a
    /// prefix, a substring, and a subsequence with fewer gaps; ties by path.
    /// An empty query lists every note by path. At most `limit` results.
    pub fn search_notes(&self, query: &str, limit: usize) -> Vec<NoteSummary> {
        let notes = self.notes();
        if query.chars().flat_map(char::to_lowercase).next().is_none() {
            return notes.into_iter().take(limit).collect();
        }
        let ranked = self.search_scored(&self.store(), query);
        let mut by_path: HashMap<_, _> = notes.into_iter().map(|n| (n.path.clone(), n)).collect();
        ranked
            .into_iter()
            .filter_map(|(rel, _)| by_path.remove(&self.abs(&rel)))
            .take(limit)
            .collect()
    }

    /// The ranking behind [`search_notes`](Self::search_notes) over one
    /// read of the store: root-relative paths with their score (lower is
    /// better: 0 exact, 1 prefix, 2 substring, 3 subsequence; then gaps),
    /// best first, ties by path. Empty for an empty query.
    pub(crate) fn search_scored(
        &self,
        store: &MemStore,
        query: &str,
    ) -> Vec<(String, (u8, usize))> {
        let q: Vec<char> = query.chars().flat_map(char::to_lowercase).collect();
        if q.is_empty() {
            return Vec::new();
        }
        let mut scored: Vec<((u8, usize), PathBuf, String)> = store
            .files()
            .filter_map(|rel| {
                let doc = store.document(rel)?;
                let score = candidates(rel, doc, &title(rel, doc))
                    .iter()
                    .filter_map(|c| score(&q, c))
                    .min()?;
                Some((score, self.abs(rel), rel.to_owned()))
            })
            .collect();
        scored.sort_by(|(a, x, _), (b, y, _)| a.cmp(b).then_with(|| x.cmp(y)));
        scored.into_iter().map(|(s, _, rel)| (rel, s)).collect()
    }

    /// Title, frontmatter and the first `max_lines` lines of the note's
    /// current text. `Unsupported` for a note that is not indexed.
    pub fn preview(&self, path: &Path, max_lines: usize) -> Result<Preview, Error> {
        let rel = self.rel(path)?;
        let store = self.store();
        let doc = store.document(&rel).ok_or_else(|| not_indexed(&rel))?;
        let (frontmatter, body_start) = match doc.frontmatter() {
            Some(f) => (
                f.entries()
                    .iter()
                    .map(|(k, v)| (k.clone(), display(v)))
                    .collect(),
                f.range.end,
            ),
            None => (Vec::new(), 0),
        };
        let body = doc.source().get(body_start..).unwrap_or_default();
        let excerpt = body
            .lines()
            .skip_while(|l| l.trim().is_empty())
            .take(max_lines)
            .collect::<Vec<_>>()
            .join("\n");
        Ok(Preview {
            title: title(&rel, doc),
            frontmatter,
            excerpt,
        })
    }

    /// Byte range of the note's frontmatter block, from its opening
    /// delimiter to the end of its closing one (overlay wins). `None` when
    /// it has none or is not indexed.
    pub fn frontmatter_range(&self, path: &Path) -> Result<Option<Range<usize>>, Error> {
        let rel = self.rel(path)?;
        let store = self.store();
        Ok(store
            .document(&rel)
            .and_then(|d| d.frontmatter())
            .map(|f| f.range.clone()))
    }

    /// For each heading of the note (by index in [`outline`](Self::outline))
    /// that links from other notes name by anchor, the number of such
    /// links; headings without any are left out. A link names the first
    /// heading its anchor matches, as in [`goto`](Self::goto).
    pub fn anchor_backlinks(&self, path: &Path) -> Result<Vec<(usize, usize)>, Error> {
        let mut counts: BTreeMap<usize, usize> = BTreeMap::new();
        for (i, _) in self.anchored(path)? {
            *counts.entry(i).or_default() += 1;
        }
        Ok(counts.into_iter().collect())
    }

    /// The links from other notes naming heading `heading` (an index in
    /// [`outline`](Self::outline)) by anchor, sorted by source path.
    pub fn heading_backlinks(&self, path: &Path, heading: usize) -> Result<Vec<Backlink>, Error> {
        Ok(self
            .anchored(path)?
            .into_iter()
            .filter(|(i, _)| *i == heading)
            .map(|(_, b)| b)
            .collect())
    }

    /// Backlinks from other notes with an anchor naming a heading of the
    /// note, with that heading's index.
    fn anchored(&self, path: &Path) -> Result<Vec<(usize, Backlink)>, Error> {
        let rel = self.rel(path)?;
        let store = self.store();
        let Some(doc) = store.document(&rel) else {
            return Ok(Vec::new());
        };
        Ok(store
            .backlinks(&rel)
            .into_iter()
            .filter(|(from, _)| *from != rel)
            .filter_map(|(from, l)| {
                let i = heading_index(doc, l.target().anchor()?)?;
                Some((i, self.backlink(&store, from, &l)?))
            })
            .collect())
    }

    /// The links of the note that go where the one at byte `offset` goes:
    /// counting links (prose, heading, HTML, frontmatter; not code or
    /// footnotes) with the same best target and the same anchor as written
    /// (both absent or equal), the one at `offset` included, in source
    /// order. A link with no resolved target (broken, external) groups with
    /// nothing, so a cursor on one gives `[]`. With no link at `offset`
    /// but inside a heading, the links of this note whose target is this
    /// note and whose anchor names that heading (matched as
    /// [`goto`](Self::goto) matches). Otherwise `[]`.
    pub fn same_target_links(
        &self,
        path: &Path,
        offset: usize,
    ) -> Result<Vec<Range<usize>>, Error> {
        let rel = self.rel(path)?;
        let store = self.store();
        let Some(doc) = store.document(&rel) else {
            return Ok(Vec::new());
        };
        // Counting links with a resolved best target (root-relative).
        let links: Vec<_> = store
            .links(&rel)
            .into_iter()
            .filter(|(l, _)| counts(l))
            .filter_map(|(l, r)| match r.status {
                LinkStatus::Resolved | LinkStatus::Ambiguous | LinkStatus::Unindexed => {
                    let t = r.targets.into_iter().next()?;
                    Some((l, t))
                }
                _ => None,
            })
            .collect();
        if let Some((here, target)) = links.iter().find(|(l, _)| l.range.contains(&offset)) {
            let anchor = raw_anchor(here);
            return Ok(links
                .iter()
                .filter(|(l, t)| t == target && raw_anchor(l) == anchor)
                .map(|(l, _)| l.range.clone())
                .collect());
        }
        if doc.links().any(|l| l.range.contains(&offset)) {
            return Ok(Vec::new());
        }
        let Some(h) = doc.headings().position(|h| h.range.contains(&offset)) else {
            return Ok(Vec::new());
        };
        Ok(links
            .iter()
            .filter(|(l, t)| {
                *t == rel
                    && l.target()
                        .anchor()
                        .is_some_and(|a| heading_index(doc, a) == Some(h))
            })
            .map(|(l, _)| l.range.clone())
            .collect())
    }

    /// Where an editor can show a note's title next to a bare wiki link:
    /// for each counting wiki link (as in
    /// [`same_target_links`](Self::same_target_links)) overlapping the byte
    /// range `range` whose written path has no `/` and no label, resolved
    /// to one note (not ambiguous, not broken) whose title differs
    /// case-insensitively from the written stem, the byte offset of the
    /// link's end and the title, in source order. The stem is the written
    /// path without a note extension (`md`, `markdown`, `org`, any case); a
    /// link with no stem (`[[#heading]]`) gets none.
    pub fn link_titles(
        &self,
        path: &Path,
        range: Range<usize>,
    ) -> Result<Vec<(usize, String)>, Error> {
        let rel = self.rel(path)?;
        let store = self.store();
        let Some(doc) = store.document(&rel) else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        for l in doc.links() {
            if l.range.start >= range.end
                || l.range.end <= range.start
                || l.kind != LinkKind::Wiki
                || !counts(l)
                || l.label().is_some()
            {
                continue;
            }
            let written = l.target().path();
            if written.contains('/') {
                continue;
            }
            let stem = strip_note_extension(written);
            if stem.is_empty() {
                continue;
            }
            let r = store.resolve_link(&rel, l, false);
            if r.status != LinkStatus::Resolved {
                continue;
            }
            let [target] = r.targets.as_slice() else {
                continue;
            };
            let Some(target_doc) = store.document(target) else {
                continue;
            };
            let t = title(target, target_doc);
            if t.to_lowercase() != stem.to_lowercase() {
                out.push((l.range.end, t));
            }
        }
        Ok(out)
    }

    /// The tag at byte `offset` of the note, frontmatter tags included: its
    /// name as written and its byte range. Read from the stored document
    /// (the root's tag syntaxes, as [`notes_with_tag`](Self::notes_with_tag)
    /// sees it). `None` off a tag or for a note that is not indexed.
    pub fn tag_at(
        &self,
        path: &Path,
        offset: usize,
    ) -> Result<Option<(String, Range<usize>)>, Error> {
        let rel = self.rel(path)?;
        let store = self.store();
        Ok(store
            .document(&rel)
            .and_then(|d| d.tags().find(|t| t.range.contains(&offset)))
            .map(|t| (t.name.clone(), t.range.clone())))
    }

    /// The note's current text (the overlay wins). `Unsupported` for a note
    /// that is not indexed.
    pub fn text(&self, path: &Path) -> Result<String, Error> {
        let rel = self.rel(path)?;
        let store = self.store();
        let doc = store.document(&rel).ok_or_else(|| not_indexed(&rel))?;
        Ok(doc.source().to_owned())
    }
}

/// The text after the first `#` of the link's target as written.
fn raw_anchor(l: &Link) -> Option<&str> {
    l.target()
        .raw()
        .split_once('#')
        .map(|(_, a)| a)
        .filter(|a| !a.is_empty())
}

/// `name` without a trailing note extension, in any case.
fn strip_note_extension(name: &str) -> &str {
    let Some((stem, ext)) = name.rsplit_once('.') else {
        return name;
    };
    match ["md", "markdown", "org"]
        .iter()
        .any(|e| e.eq_ignore_ascii_case(ext))
    {
        true => stem,
        false => name,
    }
}

fn not_indexed(rel: &str) -> Error {
    Error::new(ErrorKind::Unsupported, format!("{rel}: not indexed"))
}

fn display(v: &Value) -> String {
    match v {
        Value::Str(s) => s.clone(),
        Value::List(items) => items.join(", "),
        _ => String::new(),
    }
}

/// The names a note is searched by: title, file stem and aliases.
fn candidates(rel: &str, doc: &Document, title: &str) -> Vec<String> {
    let stem = Path::new(rel)
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut v = vec![title.to_owned(), stem];
    if let Some(f) = doc.frontmatter() {
        v.extend(f.aliases().into_iter().map(str::to_owned));
    }
    v
}

/// Lower is better (shared with fixes): (0 exact | 1 prefix | 2 substring | 3 subsequence,
/// gaps). `None` when `q` (lowercase) is not a subsequence of `name`.
pub(crate) fn score(q: &[char], name: &str) -> Option<(u8, usize)> {
    let n: Vec<char> = name.chars().flat_map(char::to_lowercase).collect();
    if n == q {
        return Some((0, 0));
    }
    if n.starts_with(q) {
        return Some((1, 0));
    }
    if n.windows(q.len()).any(|w| w == q) {
        return Some((2, 0));
    }
    // Greedy subsequence match; a gap is a run of skipped chars between
    // two matched ones.
    let mut gaps = 0;
    let mut qi = 0;
    let mut last: Option<usize> = None;
    for (i, c) in n.iter().enumerate() {
        if qi < q.len() && *c == q[qi] {
            if last.is_some_and(|l| i > l + 1) {
                gaps += 1;
            }
            last = Some(i);
            qi += 1;
        }
    }
    (qi == q.len()).then_some((3, gaps))
}

#[cfg(test)]
mod tests {
    use super::score;

    fn s(q: &str, n: &str) -> Option<(u8, usize)> {
        score(&q.chars().collect::<Vec<_>>(), n)
    }

    #[test]
    fn score_tiers() {
        assert_eq!(s("ab", "AB"), Some((0, 0)));
        assert_eq!(s("ab", "abc"), Some((1, 0)));
        assert_eq!(s("bc", "abcd"), Some((2, 0)));
        assert_eq!(s("ac", "abc"), Some((3, 1)));
        assert_eq!(s("ace", "abcde"), Some((3, 2)));
        assert_eq!(s("x", "abc"), None);
    }
}
