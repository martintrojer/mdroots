//! The key model shared by the ladder, the stores and the differential
//! tool: every key a document can be found by, normalised like link targets.

use mdroots_syntax::{Dialect, Document, slug};
use unicode_normalization::UnicodeNormalization;

use crate::normalize::key_of;

/// Which index a key lives in.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum KeyKind {
    /// Root-relative path without `.md`/`.markdown`/`.org`.
    Path,
    /// File name without extension.
    Stem,
    /// Frontmatter `id`, org `:ID:`, or a 12-14 digit file name prefix.
    Id,
    /// GitHub slug of the frontmatter title or the first H1.
    TitleSlug,
    Alias,
    /// Frontmatter `slug`/`permalink`/`url` without surrounding `/`.
    SitePath,
}

/// The ladder step that resolved a link (docs/specs/index.md §2.4).
/// Defined here so the ladder and the dialect vote can both use it.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ResolveStep {
    FileRelative,
    RootRelative,
    SiteRooted,
    Stem,
    Id,
    Title,
    Alias,
    DialectTransform,
    Partial,
}

/// Normalised-key lookups, implemented by stores.
pub trait KeyLookup {
    /// Root-relative file paths (with extension) having `key` of `kind`, sorted.
    fn lookup(&self, kind: KeyKind, key: &str) -> Vec<String>;
    /// zk-style partial match: file name contains `needle`, then path
    /// contains it; sorted.
    fn partial(&self, needle: &str) -> Vec<String>;
}

/// Every key `doc` at `root_rel_path` can be found by. Path, Stem, Id,
/// Alias and SitePath use the link-target rules (decode, NFC, case-fold
/// when `!case_sensitive`); TitleSlug is `slug::github` of the NFC form.
/// Org heading `:ID:`s are Id keys of the file. No I/O.
/// Duplicates are removed; order is by kind, then first appearance.
pub fn doc_keys(
    root_rel_path: &str,
    doc: &Document,
    case_sensitive: bool,
) -> Vec<(KeyKind, String)> {
    let fm = doc.frontmatter();
    let mut out: Vec<(KeyKind, String)> = Vec::new();
    let mut push = |kind: KeyKind, key: String| {
        if !key.is_empty() && !out.iter().any(|(k, v)| *k == kind && *v == key) {
            out.push((kind, key));
        }
    };
    let key = |s: &str| key_of(s, case_sensitive).0;

    let (path, _) = key_of(root_rel_path, case_sensitive);
    let stem = path.rsplit('/').next().unwrap_or("").to_owned();
    push(KeyKind::Path, path);
    push(KeyKind::Stem, stem);

    // Markdown `{#id}` attributes are anchors, not document ids.
    let heading_ids = (doc.dialect() == Dialect::Org)
        .then(|| doc.headings().filter_map(|h| h.id()))
        .into_iter()
        .flatten();
    for id in fm.and_then(|f| f.id()).into_iter().chain(heading_ids) {
        push(KeyKind::Id, key(id));
    }
    let file_name = root_rel_path
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(root_rel_path);
    if let Some(id) = id_prefix(file_name) {
        push(KeyKind::Id, id.to_owned());
    }
    let title = fm.and_then(|f| f.title());
    let h1 = doc.headings().find(|h| h.level == 1).map(|h| &*h.text);
    for title in [title, h1].into_iter().flatten() {
        push(KeyKind::TitleSlug, title_slug(title));
    }
    for alias in fm.map(|f| f.aliases()).unwrap_or_default() {
        push(KeyKind::Alias, key(alias));
    }
    if let Some(site) = fm.and_then(|f| f.site_path()) {
        push(KeyKind::SitePath, key(site.trim_matches('/')));
    }
    out
}

/// The TitleSlug key of a title or link text: `slug::github` of its NFC
/// form, so composed and decomposed spellings meet.
pub(crate) fn title_slug(s: &str) -> String {
    slug::github(&s.nfc().collect::<String>())
}

/// A leading run of 12-14 ASCII digits ended by a non-digit or the end
/// (`202101011200 title.md` → `202101011200`).
fn id_prefix(file_name: &str) -> Option<&str> {
    let n = file_name.bytes().take_while(u8::is_ascii_digit).count();
    (12..=14).contains(&n).then(|| &file_name[..n])
}
