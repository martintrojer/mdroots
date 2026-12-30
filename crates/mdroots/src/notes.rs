//! Read-only note queries for editors: outline, fuzzy note search, preview
//! and current text.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::{BTreeMap, BinaryHeap, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};

use mdroots_core::memstore::{counts, heading_index};
use mdroots_core::{Error, ErrorKind, MemStore};
use mdroots_resolve::ladder::LinkStatus;
use mdroots_syntax::{Document, Heading, Link, LinkKind, PositionEncoding, Value};

use crate::links::{markdown_destination, needs_md_encoding, wiki_target};
use crate::workspace::{Backlink, NoteSummary, Workspace, title, title_str};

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
        if limit == 0 {
            return Vec::new();
        }
        let store = self.store();
        select_notes(&store, query, limit)
            .into_iter()
            .map(|(rel, doc)| self.note_summary(rel, doc))
            .collect()
    }

    /// Lightweight version of [`search_notes`](Self::search_notes) returning
    /// only `(path, title)` without statting files or collecting tags.
    pub fn search_note_titles(&self, query: &str, limit: usize) -> Vec<(PathBuf, String)> {
        if limit == 0 {
            return Vec::new();
        }
        let store = self.store();
        select_notes(&store, query, limit)
            .into_iter()
            .map(|(rel, doc)| (self.abs(rel), title(rel, doc)))
            .collect()
    }

    /// Like [`search_note_titles`](Self::search_note_titles), also computing
    /// each winner's [`wiki_target`](Self::wiki_target) from `from` under a
    /// single read of the store without statting files.
    pub fn search_wiki_targets(
        &self,
        from: &Path,
        query: &str,
        limit: usize,
    ) -> Result<Vec<(PathBuf, String, String)>, Error> {
        let from_rel = self.rel(from)?;
        if limit == 0 {
            return Ok(Vec::new());
        }
        let store = self.store();
        Ok(select_notes(&store, query, limit)
            .into_iter()
            .map(|(rel, doc)| {
                let target = wiki_target(&store, &from_rel, rel, true);
                (self.abs(rel), title(rel, doc), target)
            })
            .collect())
    }

    /// Relative paths from `from`'s directory to other indexed notes whose
    /// relative path or [`markdown_destination`] contains `query`
    /// (case-insensitively), in path order, capped at `limit`, without
    /// statting files. Returns `(matches, has_more)` where each entry is
    /// `(relative_path, title)` and `has_more` is `true` when more than
    /// `limit` notes matched.
    pub fn complete_relative_paths(
        &self,
        from: &Path,
        query: &str,
        limit: usize,
    ) -> Result<(Vec<(String, String)>, bool), Error> {
        let from_rel = self.rel(from)?;
        let from_parts: Vec<&str> = match from_rel.rsplit_once('/') {
            Some((dir, _)) => dir.split('/').collect(),
            None => Vec::new(),
        };
        let store = self.store();
        let cap = limit.min(store.len());
        let mut heap: BinaryHeap<PathOrd<'_>> = BinaryHeap::with_capacity(cap);
        let has_more = if query.is_empty() {
            let total = store.len() - usize::from(store.document(&from_rel).is_some());
            if limit > 0 {
                for rel in store.files() {
                    if rel == from_rel {
                        continue;
                    }
                    if heap.len() < limit {
                        heap.push(PathOrd(rel));
                    } else {
                        let max_rel = heap.peek().expect("limit > 0 and heap is full").0;
                        if past_path_bound(max_rel, rel) {
                            break;
                        }
                        if Path::new(rel) < Path::new(max_rel) {
                            heap.pop();
                            heap.push(PathOrd(rel));
                        }
                    }
                }
            }
            total > limit
        } else {
            let q_lower = query.to_lowercase();
            let q_ascii = q_lower.is_ascii().then_some(q_lower.as_bytes());
            let mut match_count = 0usize;
            for rel in store.files() {
                if rel == from_rel {
                    continue;
                }
                if limit > 0
                    && match_count > limit
                    && let Some(max_rel) = heap.peek().map(|p| p.0)
                {
                    if past_path_bound(max_rel, rel) {
                        break;
                    }
                    if Path::new(rel) >= Path::new(max_rel) {
                        continue;
                    }
                }
                let p: Cow<'_, str> = match from_parts.is_empty() {
                    true => Cow::Borrowed(rel),
                    false => Cow::Owned(rel_from(&from_parts, rel)),
                };
                let matched = contains_ci(&p, &q_lower, q_ascii)
                    || (needs_md_encoding(&p)
                        && contains_ci(&markdown_destination(&p), &q_lower, q_ascii));
                if !matched {
                    continue;
                }
                match_count += 1;
                if limit == 0 {
                    break;
                }
                if heap.len() < limit {
                    heap.push(PathOrd(rel));
                } else if Path::new(rel) < Path::new(heap.peek().expect("heap is full").0) {
                    heap.pop();
                    heap.push(PathOrd(rel));
                }
            }
            match_count > limit
        };

        let out = heap
            .into_sorted_vec()
            .into_iter()
            .filter_map(|PathOrd(rel)| {
                let doc = store.document(rel)?;
                Some((rel_from(&from_parts, rel), title(rel, doc)))
            })
            .collect();
        Ok((out, has_more))
    }

    /// Top `limit` matches behind [`search_notes`](Self::search_notes) over
    /// one read of the store: root-relative paths with their score (lower is
    /// better: 0 exact, 1 prefix, 2 substring, 3 subsequence; then gaps),
    /// best first, ties by `Path` order. Empty for an empty query or
    /// `limit == 0`.
    pub(crate) fn search_scored_top<'a>(
        &self,
        store: &'a MemStore,
        query: &str,
        limit: usize,
    ) -> Vec<(&'a str, (u8, usize))> {
        search_scored_top(store, query, limit)
            .into_iter()
            .map(|(rel, _, s)| (rel, s))
            .collect()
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

    /// Title backlink count (distinct `(from, line)` pairs from other notes)
    /// and per-heading anchor backlink counts (not deduplicated by line, from
    /// other notes; headings without any are left out), computed in one pass
    /// without cloning source texts or allocating [`Backlink`] values.
    pub fn backlink_counts(&self, path: &Path) -> Result<(usize, Vec<(usize, usize)>), Error> {
        let rel = self.rel(path)?;
        let store = self.store();
        let Some(doc) = store.document(&rel) else {
            return Ok((0, Vec::new()));
        };
        let mut title_count = 0usize;
        let mut anchor_counts: BTreeMap<usize, usize> = BTreeMap::new();
        let mut cur_from: Option<&str> = None;
        let mut seen_lines: HashSet<u32> = HashSet::new();
        store.visit_backlinks(&rel, |from, from_doc, l| {
            if from == rel {
                return;
            }
            if cur_from != Some(from) {
                cur_from = Some(from);
                seen_lines.clear();
            }
            let (line, _) = from_doc.line_index().line_col(
                from_doc.source(),
                l.range.start,
                PositionEncoding::Utf8,
            );
            if seen_lines.insert(line) {
                title_count += 1;
            }
            if let Some(a) = l.target().anchor()
                && let Some(i) = heading_index(doc, a)
            {
                *anchor_counts.entry(i).or_default() += 1;
            }
        });
        Ok((title_count, anchor_counts.into_iter().collect()))
    }

    /// For each heading of the note (by index in [`outline`](Self::outline))
    /// that links from other notes name by anchor, the number of such
    /// links; headings without any are left out. A link names the first
    /// heading its anchor matches, as in [`goto`](Self::goto).
    pub fn anchor_backlinks(&self, path: &Path) -> Result<Vec<(usize, usize)>, Error> {
        let rel = self.rel(path)?;
        let store = self.store();
        let Some(doc) = store.document(&rel) else {
            return Ok(Vec::new());
        };
        let mut counts: BTreeMap<usize, usize> = BTreeMap::new();
        store.visit_backlinks(&rel, |from, _, l| {
            if from == rel {
                return;
            }
            if let Some(a) = l.target().anchor()
                && let Some(i) = heading_index(doc, a)
            {
                *counts.entry(i).or_default() += 1;
            }
        });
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
        let mut cached = None;
        Ok(store
            .backlinks(&rel)
            .into_iter()
            .filter(|(from, _)| *from != rel)
            .filter_map(|(from, l)| {
                let i = heading_index(doc, l.target().anchor()?)?;
                Some((i, self.backlink(&store, from, &l, &mut cached)?))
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
        let on_link = doc.links().any(|l| l.range.contains(&offset));
        let heading = (!on_link)
            .then(|| doc.headings().position(|h| h.range.contains(&offset)))
            .flatten();
        if !on_link && heading.is_none() {
            return Ok(Vec::new());
        }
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
        if on_link {
            return Ok(Vec::new());
        }
        let Some(h) = heading else {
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

#[derive(Clone, Copy, Eq, PartialEq)]
struct PathOrd<'a>(&'a str);

impl Ord for PathOrd<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        Path::new(self.0).cmp(Path::new(other.0))
    }
}

impl PartialOrd for PathOrd<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Whether `rel` (and every later key in `&str` order) is guaranteed to be
/// strictly greater than `max_rel` in `Path` order.
fn past_path_bound(max_rel: &str, rel: &str) -> bool {
    if rel <= max_rel {
        return false;
    }
    let k = max_rel
        .bytes()
        .position(|b| b < b'/')
        .unwrap_or(max_rel.len());
    !rel.starts_with(&max_rel[..k])
}

struct ScoredItem<'a> {
    score: (u8, usize),
    rel: &'a str,
    doc: &'a Document,
}

impl PartialEq for ScoredItem<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.score == other.score && self.rel == other.rel
    }
}

impl Eq for ScoredItem<'_> {}

impl Ord for ScoredItem<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.score
            .cmp(&other.score)
            .then_with(|| Path::new(self.rel).cmp(Path::new(other.rel)))
    }
}

impl PartialOrd for ScoredItem<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Top `limit` notes matching `query` (or in `Path` order when `query` is
/// empty), without statting files or allocating `PathBuf`/`String`.
fn select_notes<'a>(
    store: &'a MemStore,
    query: &str,
    limit: usize,
) -> Vec<(&'a str, &'a Document)> {
    if limit == 0 {
        return Vec::new();
    }
    if query.is_empty() {
        let cap = limit.min(store.len());
        let mut heap: BinaryHeap<PathOrd<'a>> = BinaryHeap::with_capacity(cap);
        for rel in store.files() {
            if heap.len() < limit {
                heap.push(PathOrd(rel));
            } else {
                let max_rel = heap.peek().expect("limit > 0 and heap is full").0;
                if past_path_bound(max_rel, rel) {
                    break;
                }
                if Path::new(rel) < Path::new(max_rel) {
                    heap.pop();
                    heap.push(PathOrd(rel));
                }
            }
        }
        return heap
            .into_sorted_vec()
            .into_iter()
            .filter_map(|PathOrd(rel)| Some((rel, store.document(rel)?)))
            .collect();
    }
    search_scored_top(store, query, limit)
        .into_iter()
        .map(|(rel, doc, _)| (rel, doc))
        .collect()
}

fn search_scored_top<'a>(
    store: &'a MemStore,
    query: &str,
    limit: usize,
) -> Vec<(&'a str, &'a Document, (u8, usize))> {
    if query.is_empty() || limit == 0 {
        return Vec::new();
    }
    let q = Query::new(query);
    if q.chars.is_empty() {
        return Vec::new();
    }
    let cap = limit.min(store.len());
    let mut heap: BinaryHeap<ScoredItem<'a>> = BinaryHeap::with_capacity(cap);
    let mut buf = Vec::new();
    for (rel, doc) in store.documents() {
        let Some(s) = best_score(rel, doc, &q, &mut buf) else {
            continue;
        };
        let item = ScoredItem { score: s, rel, doc };
        if heap.len() < limit {
            heap.push(item);
        } else if item < *heap.peek().expect("limit > 0 and heap is full") {
            heap.pop();
            heap.push(item);
        }
    }
    heap.into_sorted_vec()
        .into_iter()
        .map(|i| (i.rel, i.doc, i.score))
        .collect()
}

/// Precomputed lowercase query for [`best_score`]: ASCII bytes for the
/// zero-allocation fast path, plus Unicode chars for non-ASCII inputs.
struct Query {
    ascii: Option<Vec<u8>>,
    chars: Vec<char>,
}

impl Query {
    fn new(query: &str) -> Self {
        let ascii = query
            .is_ascii()
            .then(|| query.bytes().map(|b| b.to_ascii_lowercase()).collect());
        let chars = query.chars().flat_map(char::to_lowercase).collect();
        Query { ascii, chars }
    }

    fn score(&self, name: &str, buf: &mut Vec<char>) -> Option<(u8, usize)> {
        if let Some(qb) = &self.ascii
            && name.is_ascii()
        {
            return score_ascii(qb, name.as_bytes());
        }
        score_unicode(&self.chars, name, buf)
    }
}

/// Best score of `rel`/`doc` across its title, file stem, and frontmatter
/// aliases, without allocating candidate strings.
fn best_score(rel: &str, doc: &Document, q: &Query, buf: &mut Vec<char>) -> Option<(u8, usize)> {
    let t = title_str(rel, doc);
    let mut best = q.score(t, buf);
    if best == Some((0, 0)) {
        return best;
    }
    let stem = Path::new(rel)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    if stem != t
        && let Some(s) = q.score(stem, buf)
    {
        best = Some(best.map_or(s, |b| b.min(s)));
        if best == Some((0, 0)) {
            return best;
        }
    }
    if let Some(f) = doc.frontmatter() {
        for alias in f.aliases() {
            if let Some(s) = q.score(alias, buf) {
                best = Some(best.map_or(s, |b| b.min(s)));
                if best == Some((0, 0)) {
                    return best;
                }
            }
        }
    }
    best
}

/// Zero-allocation ASCII fast path for [`score`]. `qb` is lowercase ASCII
/// and non-empty.
fn score_ascii(qb: &[u8], nb: &[u8]) -> Option<(u8, usize)> {
    if nb.len() < qb.len() {
        return None;
    }
    if nb[..qb.len()]
        .iter()
        .zip(qb)
        .all(|(a, b)| a.to_ascii_lowercase() == *b)
    {
        return Some((u8::from(nb.len() != qb.len()), 0));
    }
    // Single greedy subsequence pass rejects non-matches immediately and
    // detects contiguous substrings with no earlier match of `qb[0]`.
    let mut gaps = 0usize;
    let mut qi = 0usize;
    let mut last: Option<usize> = None;
    let mut first_hit = 0usize;
    for (i, &b) in nb.iter().enumerate() {
        if b.to_ascii_lowercase() == qb[qi] {
            if qi == 0 {
                first_hit = i;
            }
            if last.is_some_and(|l| i > l + 1) {
                gaps += 1;
            }
            last = Some(i);
            qi += 1;
            if qi == qb.len() {
                break;
            }
        }
    }
    if qi < qb.len() {
        return None;
    }
    if gaps == 0 {
        return Some((2, 0));
    }
    if nb[first_hit + 1..]
        .windows(qb.len())
        .any(|w| w.iter().zip(qb).all(|(a, b)| a.to_ascii_lowercase() == *b))
    {
        return Some((2, 0));
    }
    Some((3, gaps))
}

fn score_unicode(q: &[char], name: &str, buf: &mut Vec<char>) -> Option<(u8, usize)> {
    buf.clear();
    buf.extend(name.chars().flat_map(char::to_lowercase));
    let n = buf.as_slice();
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

/// Lower is better (shared with fixes): (0 exact | 1 prefix | 2 substring | 3 subsequence,
/// gaps). `None` when `q` (lowercase) is not a subsequence of `name`.
pub(crate) fn score(q: &[char], name: &str) -> Option<(u8, usize)> {
    let mut buf = Vec::new();
    score_unicode(q, name, &mut buf)
}

/// Case-insensitive substring check (`q_lower` is already lowercase).
fn contains_ci(haystack: &str, q_lower: &str, q_ascii: Option<&[u8]>) -> bool {
    if let Some(qb) = q_ascii
        && haystack.is_ascii()
    {
        if qb.is_empty() {
            return true;
        }
        return haystack
            .as_bytes()
            .windows(qb.len())
            .any(|w| w.iter().zip(qb).all(|(a, b)| a.to_ascii_lowercase() == *b));
    }
    haystack.to_lowercase().contains(q_lower)
}

/// Relative path from a root-relative directory (`from_parts`, already
/// split on `/`) to a clean root-relative file path `to_rel`.
fn rel_from(from_parts: &[&str], to_rel: &str) -> String {
    if from_parts.is_empty() {
        return to_rel.to_owned();
    }
    let mut to_iter = to_rel.split('/');
    let mut common = 0usize;
    let mut first_diff = None;
    for &fp in from_parts {
        match to_iter.next() {
            Some(tp) if tp == fp => common += 1,
            other => {
                first_diff = other;
                break;
            }
        }
    }
    let up = from_parts.len() - common;
    let mut out = String::with_capacity(up * 3 + to_rel.len());
    for i in 0..up {
        if i > 0 {
            out.push('/');
        }
        out.push_str("..");
    }
    let append = |out: &mut String, seg: &str| {
        if !out.is_empty() {
            out.push('/');
        }
        out.push_str(seg);
    };
    if let Some(seg) = first_diff {
        append(&mut out, seg);
    }
    for seg in to_iter {
        append(&mut out, seg);
    }
    out
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{Query, past_path_bound, score};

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

    #[test]
    fn ascii_fast_path_matches_unicode_score() {
        let queries = ["a", "ab", "abc", "note-005", "Note 12", "pln", "xyz"];
        let names = [
            "",
            "a",
            "A",
            "ab",
            "AB",
            "abc",
            "xab",
            "a_ab",
            "a_b_ab",
            "a_b_c",
            "note-005",
            "note-0050",
            "my-note-005",
            "n-o-t-e-0-0-5",
            "Note 12",
            "Note 123",
            "My Note 12",
            "N_o_t_e_1_2",
            "planning",
            "p-l-a-n",
            "Café",
        ];
        let mut buf = Vec::new();
        for q in queries {
            let query = Query::new(q);
            let q_chars: Vec<char> = q.chars().flat_map(char::to_lowercase).collect();
            for name in names {
                assert_eq!(
                    query.score(name, &mut buf),
                    score(&q_chars, name),
                    "q={q:?} name={name:?}"
                );
            }
        }
    }

    #[test]
    fn past_path_bound_never_skips_smaller_path() {
        let mut paths = [
            "a!b.md",
            "a-b.md",
            "a.md",
            "a/b-c.md",
            "a/b.md",
            "a/b/c.md",
            "a/c.md",
            "a0.md",
            "ab/c.md",
            "b.md",
            "dir00/note-00001.md",
            "dir00/note-00050.md",
            "dir00/note/x.md",
            "dir01/note-00001.md",
        ];
        paths.sort();
        for (i, &max_rel) in paths.iter().enumerate() {
            for &rel in &paths[i + 1..] {
                if past_path_bound(max_rel, rel) {
                    assert!(
                        Path::new(rel) > Path::new(max_rel),
                        "bound tripped early: max_rel={max_rel:?} rel={rel:?}"
                    );
                }
            }
        }
    }
}
