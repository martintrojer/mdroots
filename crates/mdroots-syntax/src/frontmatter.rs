//! Frontmatter blocks: parsing and the standard-key accessors
//! (docs/specs/index.md §Frontmatter).
//!
//! YAML and TOML follow ramble's approach (ported from
//! [ramble](https://github.com/martintrojer/ramble), MIT, same author,
//! commit 5f6e7ed2b798, then 04f915b, d5ff6fb, 065bdf7 and 01e1ef6): a
//! line scan supplies keys in
//! source order, the source text of each value, duplicate keys and
//! per-entry line ranges; the real parser (`saphyr`, `toml`) only decides
//! each value's shape. When the parser rejects the block the scan alone is
//! used and `Frontmatter::error` says why. Unfenced headers (Logseq,
//! MultiMarkdown, JSON) are read by small line or byte scanners.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::ops::Range;

use crate::line_index::floor_char_boundary;
use crate::model::{
    Confidence, Context, Element, Field, FieldValue, Frontmatter, FrontmatterFormat, Link,
    LinkKind, Tag, TagSyntax, Value,
};

/// Parse the frontmatter block at `range` (fences included, for YAML and
/// TOML) into its entries and the links and tags its values carry. The
/// fields are left to [`fields`], on first use.
pub(crate) fn parse_block(
    src: &str,
    range: Range<usize>,
    format: FrontmatterFormat,
) -> (Frontmatter, Vec<Element>) {
    let (fm, entries, text) = read_block(src, range, format, None);
    let elements = elements(&text, &fm, &entries);
    (fm, elements)
}

/// The fields of `fm`, a block of a document whose source is `src`: the
/// same read as [`parse_block`], keeping the fields.
pub(crate) fn fields(src: &str, fm: &Frontmatter) -> Box<[Field]> {
    if fm.format == FrontmatterFormat::OrgKeywords {
        return Frontmatter::entry_fields(fm.entries(), &fm.range).collect();
    }
    let mut fields = Vec::new();
    read_block(src, fm.range.clone(), fm.format, Some(&mut fields));
    fields.into_boxed_slice()
}

/// Read the block at `range`: the frontmatter and its entries, and the
/// fields into `fields` when given. The last value is the text the entry
/// ranges are to be searched in: `src`, or for TOML with comments a copy
/// with them blanked (see [`blank_toml_comments`]).
fn read_block<'a>(
    src: &'a str,
    range: Range<usize>,
    format: FrontmatterFormat,
    fields: Option<&mut Vec<Field>>,
) -> (Frontmatter, Vec<Entry>, Cow<'a, str>) {
    let range = clamp(src, range);
    let mut text = Cow::Borrowed(src);
    let mut entries: Vec<Entry> = Vec::new();
    let mut parsed_ok = true;
    let mut inner = range.clone();
    let error = match format {
        FrontmatterFormat::Yaml | FrontmatterFormat::Toml => {
            let kind = if format == FrontmatterFormat::Toml {
                FmKind::Toml
            } else {
                FmKind::Yaml
            };
            inner = body(src, &range);
            let parsed = parse(&src[inner.clone()], kind);
            parsed_ok = parsed.parsed;
            if let Some(fields) = fields {
                fields.extend(parsed.entries.iter().map(|e| to_field(e, &inner, None)));
            }
            if kind == FmKind::Toml {
                text = blank_toml_comments(src, &inner);
            }
            let mut ctx = Flatten::new(&text, inner.clone(), kind, &mut entries);
            ctx.run(parsed.entries);
            parsed.error.or_else(|| {
                (!parsed.parsed).then(|| "no `key: value` entries in the block".to_owned())
            })
        }
        FrontmatterFormat::Json => {
            let error = json::entries(src, range.clone(), &mut entries);
            // JSON `null` is a scalar as written in the fields.
            if let Some(fields) = fields {
                fields.extend(
                    entries
                        .iter()
                        .map(|e| Field::from_value(&e.key, &e.value, "null", e.src.clone())),
                );
            }
            let content = src[range.clone()]
                .trim()
                .trim_start_matches('{')
                .trim_end_matches('}');
            parsed_ok = !entries.is_empty() || content.trim().is_empty();
            error
        }
        FrontmatterFormat::Logseq => {
            line_entries(src, range.clone(), logseq_line, &mut entries, fields);
            None
        }
        // `fields` returns early for org and the parser builds its entries,
        // so `OrgKeywords` never gets here.
        FrontmatterFormat::MultiMarkdown | FrontmatterFormat::OrgKeywords => {
            line_entries(src, range.clone(), mmd_line, &mut entries, fields);
            None
        }
    };
    let fm = Frontmatter::from_entries(
        format,
        range,
        entries
            .iter()
            .map(|e| (e.key.clone(), e.value.clone()))
            .collect(),
        error,
    )
    .with_parsed(parsed_ok, inner);
    (fm, entries, text)
}

/// A parsed entry as a public field, ranges absolute. `parent` is the
/// enclosing field's range: a child the parser alone found (its `src` is
/// the whole parsed text) takes it; a top-level entry keeps the whole
/// inner block.
fn to_field(e: &FmEntry, inner: &Range<usize>, parent: Option<&Range<usize>>) -> Field {
    let whole = e.src == (0..inner.len());
    let range = match parent {
        Some(p) if whole => p.clone(),
        _ => inner.start + e.src.start..inner.start + e.src.end,
    };
    let value = match &e.value {
        FmValue::Scalar(s) => FieldValue::Scalar(s.clone()),
        FmValue::List(items) => FieldValue::List(items.clone()),
        FmValue::Map(children) => FieldValue::Map(
            children
                .iter()
                .map(|c| to_field(c, inner, Some(&range)))
                .collect(),
        ),
    };
    Field {
        key: e.key.clone(),
        value,
        range,
    }
}

/// Find an unfenced header at the top of `src` (after a BOM): Logseq
/// `key:: value` lines, a JSON object closed by a `}` line, or a
/// MultiMarkdown `Key: value` block followed by a blank line. The range
/// ends before the last line's newline, like a fenced block.
pub(crate) fn detect_unfenced(src: &str) -> Option<(Range<usize>, FrontmatterFormat)> {
    let base = if src.starts_with('\u{feff}') { 3 } else { 0 };
    let text = &src[base..];
    let shift = |end: usize| base..base + end;
    let run = |f: fn(&str) -> Option<(&str, &str)>| {
        iter_lines(text)
            .take_while(|(_, l)| f(l).is_some())
            .last()
            .map(|(at, l)| at + l.len())
    };
    if let Some(end) = run(logseq_line) {
        return Some((shift(end), FrontmatterFormat::Logseq));
    }
    if text.starts_with('{') {
        let close = iter_lines(text).find(|(_, l)| l.trim_end() == "}");
        return close.map(|(at, l)| (shift(at + l.len()), FrontmatterFormat::Json));
    }
    let end = run(mmd_line)?;
    let blank_follows = iter_lines(text)
        .find(|(at, _)| *at > end)
        .is_some_and(|(_, l)| l.trim().is_empty());
    blank_follows.then(|| (shift(end), FrontmatterFormat::MultiMarkdown))
}

// ---------------------------------------------------------------------------
// Standard keys (§4.2).

const TITLE: &[&str] = &["title", "linkTitle"];
const ALIASES: &[&str] = &["aliases", "alias"];
const ID: &[&str] = &["id", "uid", "zettel-id"];
const TAGS: &[&str] = &["tags", "tag", "keywords", "categories", "filetags"];
const SUMMARY: &[&str] = &["description", "summary", "abstract", "excerpt"];
const DATES: &[&str] = &[
    "date", "created", "updated", "modified", "lastmod", "week", "year",
];
const SITE_PATH: &[&str] = &["slug", "permalink", "url"];

/// `—`, `n/a`, `TBD`, an empty string and the like: no value (§4.1).
/// `{…}` (a map item of a list, whose children are not kept) is no value
/// either.
pub(crate) fn is_placeholder(s: &str) -> bool {
    let s = s.trim();
    matches!(s, "" | "—" | "–" | "-" | "~" | "{…}")
        || ["n/a", "tbd", "none", "null"]
            .iter()
            .any(|p| s.eq_ignore_ascii_case(p))
}

fn absent(v: &Value) -> bool {
    match v {
        Value::Str(s) => is_placeholder(s),
        Value::List(items) => items.iter().all(|i| is_placeholder(i)),
        _ => true,
    }
}

fn matches(key: &str, names: &[&str]) -> bool {
    names.iter().any(|n| key.eq_ignore_ascii_case(n))
}

/// Index of the entry that carries the meaning `names`: an exact standard
/// name (in `names` order) wins, else the first case-insensitive match.
/// Placeholder values count as absent.
fn standard(entries: &[(String, Value)], names: &[&str]) -> Option<usize> {
    let present = |i: &usize| !absent(&entries[*i].1);
    names
        .iter()
        .find_map(|n| {
            (0..entries.len())
                .filter(present)
                .find(|&i| entries[i].0 == *n)
        })
        .or_else(|| {
            (0..entries.len())
                .filter(present)
                .find(|&i| matches(&entries[i].0, names))
        })
}

/// A value's first non-placeholder string.
fn first_str(v: &Value) -> Option<&str> {
    match v {
        Value::Str(s) => Some(s.trim()),
        Value::List(items) => items.iter().map(|s| s.trim()).find(|s| !is_placeholder(s)),
        _ => None,
    }
    .filter(|s| !is_placeholder(s))
}

/// Tag names in a value, as slices of it: list items or a comma, space or
/// org `:a:b:` separated string; a leading `#` stripped.
fn tag_names(v: &Value) -> Vec<&str> {
    let items: Vec<&str> = match v {
        Value::Str(s) => s.split([',', ' ', '\t']).collect(),
        Value::List(items) => items.iter().map(String::as_str).collect(),
        _ => Vec::new(),
    };
    items
        .into_iter()
        .flat_map(|t| {
            let t = t.trim();
            let colon = t.len() > 1 && t.starts_with(':') && t.ends_with(':');
            let parts: Vec<&str> = if colon {
                t.split(':').collect()
            } else {
                vec![t]
            };
            parts
        })
        .map(|t| t.strip_prefix('#').unwrap_or(t).trim())
        .filter(|t| !is_placeholder(t))
        .collect()
}

impl Frontmatter {
    fn standard_value(&self, names: &[&str]) -> Option<&Value> {
        standard(self.entries(), names).map(|i| &self.entries()[i].1)
    }

    /// From `title` or `linkTitle` (org `#+TITLE` arrives as `title`).
    pub fn title(&self) -> Option<&str> {
        self.standard_value(TITLE).and_then(first_str)
    }

    /// From `aliases` or `alias`: a list or a comma-separated string.
    pub fn aliases(&self) -> Vec<&str> {
        let items: Vec<&str> = match self.standard_value(ALIASES) {
            Some(Value::Str(s)) => s.split(',').collect(),
            Some(Value::List(items)) => items.iter().map(String::as_str).collect(),
            _ => Vec::new(),
        };
        items
            .into_iter()
            .map(str::trim)
            .filter(|s| !is_placeholder(s))
            .collect()
    }

    /// From `id`, `uid` or `zettel-id`.
    pub fn id(&self) -> Option<&str> {
        self.standard_value(ID).and_then(first_str)
    }

    /// From `tags`, `tag`, `keywords`, `categories` or org `filetags`;
    /// leading `#` stripped.
    pub fn tags(&self) -> Vec<&str> {
        self.standard_value(TAGS).map(tag_names).unwrap_or_default()
    }

    /// From `description`, `summary`, `abstract` or `excerpt`.
    pub fn summary(&self) -> Option<&str> {
        self.standard_value(SUMMARY).and_then(first_str)
    }

    /// Every `date`, `created`, `updated`, `modified`, `lastmod`, `week`
    /// and `year` entry
    /// as `(key, value)`, as written and in document order.
    pub fn dates(&self) -> Vec<(&str, &str)> {
        self.entries()
            .iter()
            .filter(|(k, _)| matches(k, DATES))
            .filter_map(|(k, v)| Some((k.as_str(), first_str(v)?)))
            .collect()
    }

    /// From `slug`, `permalink` or `url`.
    pub fn site_path(&self) -> Option<&str> {
        self.standard_value(SITE_PATH).and_then(first_str)
    }

    /// Entries that lose a key collision (docs/specs/index.md §4.1): for
    /// each single-valued meaning (title, aliases, id, tags, summary, site
    /// path) with a winner, every other present entry whose key reads as
    /// the same meaning but is spelled differently. Exact duplicate keys
    /// and placeholder values are not collisions. Each is `(index in
    /// [`entries`](Self::entries), the winning key, the meaning)`, in
    /// source order.
    pub fn key_collisions(&self) -> Vec<(usize, String, &'static str)> {
        let entries = self.entries();
        let mut out = Vec::new();
        for (names, meaning) in [
            (TITLE, "title"),
            (ALIASES, "aliases"),
            (ID, "id"),
            (TAGS, "tags"),
            (SUMMARY, "summary"),
            (SITE_PATH, "site path"),
        ] {
            let Some(win) = standard(entries, names) else {
                continue;
            };
            let winner = &entries[win].0;
            for (i, (key, value)) in entries.iter().enumerate() {
                if matches(key, names) && key != winner && !absent(value) {
                    out.push((i, winner.clone(), meaning));
                }
            }
        }
        out.sort_by_key(|(i, ..)| *i);
        out
    }
}

// ---------------------------------------------------------------------------
// Links and tags from values (§4.1 comma-joined lists, §4.2 relations).

/// A flattened entry and the byte range in the document of its lines.
#[derive(Debug, Clone)]
struct Entry {
    key: String,
    value: Value,
    src: Range<usize>,
    /// False when the value's bytes could not be found: no links from it.
    located: bool,
}

const EXTENSIONS: &[&str] = &[
    "md", "markdown", "org", "png", "jpg", "jpeg", "gif", "svg", "pdf", "txt", "html", "htm",
];

fn elements(src: &str, fm: &Frontmatter, entries: &[Entry]) -> Vec<Element> {
    let mut out = Vec::new();
    let mut group = 0u32;
    let tag_entry = standard(fm.entries(), TAGS);
    for (i, e) in entries.iter().enumerate() {
        let span = clamp(src, e.src.clone());
        let from = if e.located {
            value_start(src, &span, fm.format)
        } else {
            span.start
        };
        if matches(&e.key, TAGS) {
            if tag_entry == Some(i) {
                tags(src, &span, from, &e.value, &mut out);
            }
            continue;
        }
        let strings: Vec<&str> = match &e.value {
            Value::Str(s) => vec![s.as_str()],
            Value::List(items) => items.iter().map(String::as_str).collect(),
            _ => continue,
        };
        if !e.located {
            continue;
        }
        if strings.iter().any(|s| s.contains("[[")) {
            wiki_links(src, from..span.end, &mut out);
            continue;
        }
        let mut cursor = from;
        for s in strings {
            let s = s.trim();
            if is_placeholder(s) {
                continue;
            }
            if s.contains("://") || s.starts_with("mailto:") {
                if !s.chars().any(char::is_whitespace) {
                    let Some(r) = locate(src, cursor..span.end, s) else {
                        continue;
                    };
                    cursor = r.end.max(cursor);
                    let mut l =
                        Link::new(LinkKind::Url, Context::Frontmatter, Confidence::External, s);
                    l.range = r.clone();
                    l.text_range = r;
                    out.push(Element::Link(l));
                }
                continue;
            }
            let Some(parts) = path_parts(s) else { continue };
            let shared = (parts.len() > 1).then(|| {
                group += 1;
                group - 1
            });
            let mut found = Vec::new();
            for part in parts.into_iter().filter(|p| !is_placeholder(p)) {
                let Some(r) = locate(src, cursor..span.end, part) else {
                    // One part not in the source: no links from this value.
                    found.clear();
                    break;
                };
                cursor = r.end.max(cursor);
                let mut l = Link::new(
                    LinkKind::BarePath,
                    Context::Frontmatter,
                    Confidence::Implicit,
                    part,
                );
                l.range = r.clone();
                l.text_range = r;
                l.set_group(shared);
                found.push(Element::Link(l));
            }
            out.extend(found);
        }
    }
    out
}

/// The parts of a path-like value: split on `, `, each non-placeholder
/// part without whitespace, containing `/` or ending in a known extension.
fn path_parts(s: &str) -> Option<Vec<&str>> {
    let parts: Vec<&str> = s.split(", ").map(str::trim).collect();
    let real: Vec<&&str> = parts.iter().filter(|p| !is_placeholder(p)).collect();
    let pathy = |p: &str| {
        !p.chars().any(char::is_whitespace)
            && (p.contains('/')
                || p.rsplit_once('.').is_some_and(|(stem, ext)| {
                    !stem.is_empty() && EXTENSIONS.iter().any(|e| ext.eq_ignore_ascii_case(e))
                }))
    };
    (!real.is_empty() && real.iter().all(|p| pathy(p))).then_some(parts)
}

fn tags(src: &str, span: &Range<usize>, from: usize, v: &Value, out: &mut Vec<Element>) {
    let line_end = src[span.clone()]
        .find(['\r', '\n'])
        .map_or(span.end, |i| span.start + i);
    let mut cursor = from;
    for name in tag_names(v) {
        let range = locate(src, cursor..span.end, name).unwrap_or(span.start..line_end);
        cursor = range.end.max(cursor);
        out.push(Element::Tag(Tag {
            name: name.to_owned(),
            syntax: TagSyntax::Frontmatter,
            range,
        }));
    }
}

/// `[[target]]` / `[[target|label]]` on one line within `within`.
fn wiki_links(src: &str, within: Range<usize>, out: &mut Vec<Element>) {
    let text = &src[within.clone()];
    let mut at = 0;
    while let Some(open) = text[at..].find("[[").map(|i| at + i) {
        let inner = open + 2;
        let Some(close) = text[inner..].find("]]").map(|i| inner + i) else {
            break;
        };
        let content = &text[inner..close];
        at = close + 2;
        if content.trim().is_empty() || content.contains(['\n', '[']) {
            at = inner;
            continue;
        }
        let (target, label) = match content.split_once('|') {
            Some((t, l)) => (t, Some(l)),
            None => (content, None),
        };
        let mut l = Link::new(
            LinkKind::Wiki,
            Context::Frontmatter,
            Confidence::Explicit,
            target,
        );
        let base = within.start;
        l.range = base + open..base + close + 2;
        l.text_range = match label {
            Some(lb) => base + close - lb.len()..base + close,
            None => base + inner..base + close,
        };
        l.set_label(label.map(Box::from));
        out.push(Element::Link(l));
    }
}

/// Where the value starts in an entry's span: just past its key separator,
/// else the span start. TOML: the first `=` outside a quoted key; other
/// formats: the first `:` or `=`.
fn value_start(src: &str, span: &Range<usize>, format: FrontmatterFormat) -> usize {
    let text = &src[span.clone()];
    let separator = if format == FrontmatterFormat::Toml {
        toml_assignment(text.lines().next().unwrap_or(""))
    } else {
        text.find([':', '='])
    };
    separator.map_or(span.start, |i| span.start + i + 1)
}

/// The first occurrence of `needle` in `src[within]` not glued to a word
/// character on either side, else the first occurrence at all.
fn locate(src: &str, within: Range<usize>, needle: &str) -> Option<Range<usize>> {
    let within = clamp(src, within);
    let hay = &src[within.clone()];
    if needle.is_empty() {
        return None;
    }
    let word = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || matches!(c, '_' | '-'));
    let mut first = None;
    for (i, _) in hay.match_indices(needle) {
        first.get_or_insert(i);
        let before = hay[..i].chars().next_back();
        let after = hay[i + needle.len()..].chars().next();
        if !word(before) && !word(after) {
            first = Some(i);
            break;
        }
    }
    first.map(|i| within.start + i..within.start + i + needle.len())
}

/// `range` cut to `src` and moved onto char boundaries.
fn clamp(src: &str, range: Range<usize>) -> Range<usize> {
    let end = floor_char_boundary(src, range.end);
    floor_char_boundary(src, range.start).min(end)..end
}

/// Lazy iterator over lines of `text` as `(offset, line without its line ending)`.
fn iter_lines(text: &str) -> impl Iterator<Item = (usize, &str)> {
    let mut at = 0;
    text.split_inclusive('\n').map(move |line| {
        let r = (at, line.trim_end_matches(['\n', '\r']));
        at += line.len();
        r
    })
}

// ---------------------------------------------------------------------------
// Line formats: Logseq, MultiMarkdown.

/// `key:: value` (the key has no whitespace).
fn logseq_line(line: &str) -> Option<(&str, &str)> {
    let (key, rest) = line.split_once("::")?;
    let ok = !key.is_empty()
        && !key.starts_with(['#', '-', '*'])
        && !key.chars().any(char::is_whitespace)
        && rest.chars().next().is_none_or(char::is_whitespace);
    ok.then(|| (key, rest.trim()))
}

/// `Key: value`, the key matching `[A-Za-z][\w -]*`.
fn mmd_line(line: &str) -> Option<(&str, &str)> {
    let (key, rest) = line.split_once(':')?;
    let mut cs = key.chars();
    let ok = cs.next().is_some_and(|c| c.is_ascii_alphabetic())
        && cs.all(|c| c.is_alphanumeric() || matches!(c, '_' | ' ' | '-'))
        && rest.chars().next().is_none_or(char::is_whitespace);
    ok.then(|| (key.trim_end(), rest.trim()))
}

fn line_entries(
    src: &str,
    range: Range<usize>,
    f: fn(&str) -> Option<(&str, &str)>,
    out: &mut Vec<Entry>,
    mut fields: Option<&mut Vec<Field>>,
) {
    for (at, line) in iter_lines(&src[range.clone()]) {
        if let Some((key, value)) = f(line) {
            let start = range.start + at;
            if let Some(fields) = fields.as_deref_mut() {
                fields.push(Field {
                    key: key.to_owned(),
                    value: FieldValue::Scalar(value.to_owned()),
                    range: start..start + line.len(),
                });
            }
            out.push(Entry {
                key: key.to_owned(),
                value: scalar_value(value),
                src: start..start + line.len(),
                located: true,
            });
        }
    }
}

fn scalar_value(s: &str) -> Value {
    match s {
        "" | "~" | "null" | "Null" | "NULL" => Value::Null,
        s => Value::Str(s.to_owned()),
    }
}

// ---------------------------------------------------------------------------
// YAML / TOML: the scan supplies keys and text, the parser the shapes.

/// Fallback `find_key` call count before building the lazy word/newline index.
const INDEX_THRESHOLD: usize = 8;

/// Characters that bound a key in `find_key` (lead delimiters, quotes,
/// separators). Keys free of these characters are exact maximal tokens in
/// `LazyIndex::words`.
fn is_key_delim(c: char) -> bool {
    c.is_whitespace() || matches!(c, '{' | ',' | '.' | '"' | '\'' | ':' | '=')
}

/// Lazily built word-position and newline index over a block's inner text.
struct LazyIndex<'a> {
    words: HashMap<&'a str, Vec<usize>>,
    newlines: Vec<usize>,
    first_line_start: usize,
}

impl<'a> LazyIndex<'a> {
    fn build(src: &'a str, inner: &Range<usize>) -> Self {
        let text = &src[inner.clone()];
        let mut words: HashMap<&'a str, Vec<usize>> = HashMap::new();
        let mut newlines = Vec::new();
        let mut token_start: Option<usize> = None;
        for (i, c) in text.char_indices() {
            if c == '\n' {
                newlines.push(inner.start + i);
            }
            if is_key_delim(c) {
                if let Some(start) = token_start.take() {
                    words
                        .entry(&text[start..i])
                        .or_default()
                        .push(inner.start + start);
                }
            } else if token_start.is_none() {
                token_start = Some(i);
            }
        }
        if let Some(start) = token_start {
            words
                .entry(&text[start..])
                .or_default()
                .push(inner.start + start);
        }
        let first_line_start = src[..inner.start].rfind('\n').map_or(0, |i| i + 1);
        Self {
            words,
            newlines,
            first_line_start,
        }
    }

    fn find_key(&self, src: &str, within: Range<usize>, key: &str) -> Option<(usize, usize)> {
        let positions = self.words.get(key)?;
        let start_idx = positions.partition_point(|&pos| pos < within.start);
        let hay = &src[within.clone()];
        for &abs_pos in &positions[start_idx..] {
            let rel = abs_pos - within.start;
            if rel + key.len() > hay.len() {
                break;
            }
            if let Some((start, end)) = check_key_at(hay, rel, key.len()) {
                return Some((within.start + start, within.start + end));
            }
        }
        None
    }

    fn entry_end(&self, src: &str, at: usize, limit: usize) -> usize {
        let mut idx = self.newlines.partition_point(|&nl| nl < at);
        let line_start = if idx > 0 {
            self.newlines[idx - 1] + 1
        } else {
            self.first_line_start
        };
        let indent = |l: &str| l.len() - l.trim_start_matches([' ', '\t']).len();
        let base = indent(&src[line_start..limit.max(line_start)]);
        let mut end = match self.newlines.get(idx) {
            Some(&nl) if nl < limit => {
                idx += 1;
                nl
            }
            _ => limit,
        };
        while end < limit {
            let next = end + 1;
            let line_end = match self.newlines.get(idx) {
                Some(&nl) if nl < limit => {
                    idx += 1;
                    nl
                }
                _ => limit,
            };
            let line = src[next..line_end].trim_end_matches('\r');
            if !line.trim().is_empty() && indent(line) <= base {
                break;
            }
            end = line_end;
        }
        end
    }
}

/// Shared lazy lookup state for locating parser-only entries inside `inner`.
struct Locator<'a> {
    src: &'a str,
    /// The block's text between its fences.
    inner: Range<usize>,
    kind: FmKind,
    /// Lazily precomputed TOML headers and assignments.
    toml_layout: Option<TomlLayout>,
    /// Number of fallback `find_key` lookups performed in this block.
    find_key_calls: usize,
    /// Lazily built word/newline index for blocks with many fallback lookups.
    index: Option<LazyIndex<'a>>,
}

impl<'a> Locator<'a> {
    /// The TOML layout of the block, `None` for YAML.
    fn toml(&mut self) -> Option<&TomlLayout> {
        (self.kind == FmKind::Toml).then(|| {
            &*self
                .toml_layout
                .get_or_insert_with(|| build_toml_layout(self.src, &self.inner))
        })
    }

    fn toml_header(&mut self, path: &[String]) -> Option<Range<usize>> {
        self.toml()?.headers.get(path).cloned()
    }

    fn toml_key(&mut self, path: &[String]) -> Option<TomlKey> {
        self.toml()?.keys.get(path).copied()
    }

    fn find_key(&mut self, within: Range<usize>, key: &str) -> Option<(usize, usize)> {
        if key.is_empty() {
            return None;
        }
        self.find_key_calls += 1;
        if self.find_key_calls >= INDEX_THRESHOLD && self.index.is_none() {
            self.index = Some(LazyIndex::build(self.src, &self.inner));
        }
        if let Some(idx) = &self.index
            && !key.chars().any(is_key_delim)
        {
            return idx.find_key(self.src, within, key);
        }
        find_key(self.src, within, key)
    }

    fn entry_end(&self, at: usize, limit: usize) -> usize {
        if let Some(idx) = &self.index {
            idx.entry_end(self.src, at, limit)
        } else {
            entry_end(self.src, at, limit)
        }
    }
}

/// Flattens parsed entries into `a.b` keys with byte ranges in the
/// document.
struct Flatten<'a, 'o> {
    loc: Locator<'a>,
    out: &'o mut Vec<Entry>,
    /// Current key path stack.
    path: Vec<String>,
    /// Lazily computed `within` span for each prefix `path[..d]`.
    /// `spans[0]` is `Some(Some(inner))`.
    spans: Vec<Option<Option<Range<usize>>>>,
}

impl<'a, 'o> Flatten<'a, 'o> {
    fn new(src: &'a str, inner: Range<usize>, kind: FmKind, out: &'o mut Vec<Entry>) -> Self {
        let root_span = inner.clone();
        Self {
            loc: Locator {
                src,
                inner,
                kind,
                toml_layout: None,
                find_key_calls: 0,
                index: None,
            },
            out,
            path: Vec::new(),
            spans: vec![Some(Some(root_span))],
        }
    }

    fn run(&mut self, entries: Vec<FmEntry>) {
        for e in entries {
            self.path.push(e.key);
            let scanned = self.loc.inner.start + e.src.start..self.loc.inner.start + e.src.end;
            let value = match e.value {
                _ if e.broken => Value::Null,
                FmValue::Map(children) if !children.is_empty() => {
                    self.spans.push(None);
                    self.run(children);
                    self.spans.pop();
                    self.path.pop();
                    continue;
                }
                FmValue::Map(_) => Value::Null,
                FmValue::List(items) => Value::List(items),
                FmValue::Scalar(s) if self.loc.kind == FmKind::Toml && s.is_empty() => {
                    Value::Str(s)
                }
                FmValue::Scalar(s) => scalar_value(&s),
            };
            // The scan located top-level entries and block-map children;
            // the parser's own entries (flow maps, TOML tables, dotted
            // keys) cover the whole block and are found by key path.
            let (src, located) = if scanned != self.loc.inner {
                // The scan ends a TOML array at its first unindented item.
                let end = self.loc.toml_key(&self.path).map_or(0, |k| k.end);
                (scanned.start..scanned.end.max(end), true)
            } else {
                match self.locate_leaf() {
                    Some(r) => (r, true),
                    None => (scanned, false),
                }
            };
            self.out.push(Entry {
                key: self.path.join("."),
                value,
                src,
                located,
            });
            self.path.pop();
        }
    }

    /// Lazily resolve the search span for `self.path[..depth]`.
    /// For TOML, a `[k1.….kj]` header or an assignment of exactly this path
    /// narrows directly to its section or value; otherwise we step
    /// `path[depth - 1]` inside the parent's span.
    fn resolve_span(&mut self, depth: usize) -> Option<Range<usize>> {
        if let Some(cached) = &self.spans[depth] {
            return cached.clone();
        }
        let resolved = if let Some(section) = self.loc.toml_header(&self.path[..depth]) {
            Some(section)
        } else if let Some(key) = self.loc.toml_key(&self.path[..depth]) {
            Some(key.value..key.end)
        } else if let Some(parent) = self.resolve_span(depth - 1) {
            let key = &self.path[depth - 1];
            self.loc.find_key(parent.clone(), key).map(|(ks, ke)| {
                let end = self.loc.entry_end(ks, parent.end);
                ke..end
            })
        } else {
            None
        };
        self.spans[depth] = Some(resolved.clone());
        resolved
    }

    fn locate_leaf(&mut self) -> Option<Range<usize>> {
        // A dotted key is found by its full path: its parents may be written
        // across several, non-adjacent lines.
        if let Some(key) = self.loc.toml_key(&self.path) {
            // From the `=`, so the key's own bytes are never searched.
            return Some(key.value - 1..key.end);
        }
        let depth = self.path.len() - 1;
        let parent = self.resolve_span(depth)?;
        let key = &self.path[depth];
        let (ks, _) = self.loc.find_key(parent.clone(), key)?;
        let end = self.loc.entry_end(ks, parent.end);
        Some(ks..end)
    }
}

/// Split a TOML dotted key (`a."b.c".d`) on dots outside quotes; quotes are
/// removed from each part and escapes in `"…"` parts decoded.
fn toml_key_path(h: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut chars = h.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (None, '"' | '\'') => quote = Some(c),
            (Some(q), c) if c == q => quote = None,
            (Some('"'), '\\') => cur.extend(toml_escape(&mut chars)),
            (None, '.') => parts.push(std::mem::take(&mut cur).trim().to_owned()),
            (_, c) => cur.push(c),
        }
    }
    parts.push(cur.trim().to_owned());
    parts
}

/// The character of the escape whose `\` was just read from `chars`.
fn toml_escape(chars: &mut std::str::Chars<'_>) -> Option<char> {
    let c = chars.next()?;
    let digits = match c {
        'b' => return Some('\u{8}'),
        't' => return Some('\t'),
        'n' => return Some('\n'),
        'f' => return Some('\u{c}'),
        'r' => return Some('\r'),
        'e' => return Some('\u{1b}'),
        'x' => 2,
        'u' => 4,
        'U' => 8,
        other => return Some(other),
    };
    let hex: String = chars.by_ref().take(digits).collect();
    u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32)
}

/// Where the headers and assignments of a TOML block are written; the first
/// occurrence of a path wins.
#[derive(Default)]
struct TomlLayout {
    /// `[k1.….kj]` sections: the lines up to the next header.
    headers: HashMap<Vec<String>, Range<usize>>,
    /// Assignments by full key path (section, then dotted key).
    keys: HashMap<Vec<String>, TomlKey>,
}

/// One `key = value` assignment: from after its `=` to the end of the value's
/// last line.
#[derive(Clone, Copy)]
struct TomlKey {
    value: usize,
    end: usize,
}

/// The lexical state carried across TOML lines: an open multiline string and
/// the depth of open arrays and inline tables.
#[derive(Default)]
struct TomlState {
    multiline: Option<u8>,
    depth: usize,
}

impl TomlState {
    /// Whether the next line starts a header or an assignment.
    fn top_level(&self) -> bool {
        self.multiline.is_none() && self.depth == 0
    }

    /// Read one line; returns where its comment starts, if it has one.
    fn advance(&mut self, line: &str) -> Option<usize> {
        let b = line.as_bytes();
        let mut i = 0;
        while i < b.len() {
            let c = b[i];
            if let Some(q) = self.multiline {
                if c == b'\\' && q == b'"' {
                    i += 2;
                } else if b[i..].starts_with(&[q; 3]) {
                    // Up to two more quotes may belong to the string.
                    i += b[i..].iter().take_while(|&&x| x == q).count();
                    self.multiline = None;
                } else {
                    i += 1;
                }
                continue;
            }
            match c {
                b'#' => return Some(i),
                b'"' | b'\'' if b[i..].starts_with(&[c; 3]) => {
                    self.multiline = Some(c);
                    i += 3;
                    continue;
                }
                b'"' | b'\'' => {
                    i += 1;
                    while i < b.len() && b[i] != c {
                        i += if c == b'"' && b[i] == b'\\' { 2 } else { 1 };
                    }
                }
                b'[' | b'{' => self.depth += 1,
                b']' | b'}' => self.depth = self.depth.saturating_sub(1),
                _ => {}
            }
            i += 1;
        }
        None
    }
}

/// `src`, or if the TOML block `inner` has comments, `src` up to the end of
/// the block with each comment byte replaced by a space: offsets are kept and
/// comments are never searched for keys, links or tags.
fn blank_toml_comments<'a>(src: &'a str, inner: &Range<usize>) -> Cow<'a, str> {
    let mut state = TomlState::default();
    let mut out = String::new();
    let mut copied = 0;
    for (at, line) in iter_lines(&src[inner.clone()]) {
        if let Some(hash) = state.advance(line) {
            out.push_str(&src[copied..inner.start + at + hash]);
            out.extend(std::iter::repeat_n(' ', line.len() - hash));
            copied = inner.start + at + line.len();
        }
    }
    if copied == 0 {
        return Cow::Borrowed(src);
    }
    out.push_str(&src[copied..inner.end]);
    Cow::Owned(out)
}

/// The byte offset of the first `=` of `line` outside quotes, before any
/// comment.
fn toml_assignment(line: &str) -> Option<usize> {
    find_unquoted(line, '=')
}

/// The byte offset of the first `target` of `line` outside quotes, before any
/// comment. Only `"…"` strings have escapes.
fn find_unquoted(line: &str, target: char) -> Option<usize> {
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for (i, c) in line.char_indices() {
        match (quote, c) {
            _ if escaped => escaped = false,
            (None, '"' | '\'') => quote = Some(c),
            (Some(q), c) if c == q => quote = None,
            (Some('"'), '\\') => escaped = true,
            (None, c) if c == target => return Some(i),
            (None, '#') => break,
            _ => {}
        }
    }
    None
}

/// Read the headers and assignments of `inner` in one pass. Lines inside
/// multiline strings and arrays are values, not headers or keys.
/// `[[array_of_tables]]` is not a header: it ends an open section, and its
/// keys have no path.
fn build_toml_layout(src: &str, inner: &Range<usize>) -> TomlLayout {
    let mut layout = TomlLayout::default();
    let mut state = TomlState::default();
    // The current table's path; `None` under `[[…]]`.
    let mut table: Option<Vec<String>> = Some(Vec::new());
    // The open section and where its body starts.
    let mut section: Option<(Vec<String>, usize)> = None;
    let mut pending: Option<(Vec<String>, TomlKey)> = None;

    for (rel_at, l) in iter_lines(&src[inner.clone()]) {
        let at = inner.start + rel_at;
        let t = l.trim_start();
        if state.top_level() {
            if t.starts_with('[') {
                if let Some((path, start)) = section.take() {
                    layout.headers.entry(path).or_insert(start.min(at)..at);
                }
                let t = t.trim_end();
                table = (!t.starts_with("[[")).then(|| {
                    let name = t.trim_start_matches('[');
                    toml_key_path(&name[..find_unquoted(name, ']').unwrap_or(name.len())])
                });
                if let Some(path) = &table {
                    let next = src[at..inner.end]
                        .find('\n')
                        .map_or(inner.end, |i| at + i + 1);
                    section = Some((path.clone(), next));
                }
                continue;
            }
            if let Some(table) = &table
                && let Some(eq) = toml_assignment(t)
            {
                let mut path = table.clone();
                path.extend(toml_key_path(&t[..eq]));
                let start = at + l.len() - t.len();
                let key = TomlKey {
                    value: start + eq + 1,
                    end: inner.end,
                };
                pending = Some((path, key));
            }
        }
        state.advance(l);
        if state.top_level()
            && let Some((path, mut key)) = pending.take()
        {
            key.end = at + l.len();
            layout.keys.entry(path).or_insert(key);
        }
    }

    if let Some((path, start)) = section {
        layout.headers.entry(path).or_insert(start..inner.end);
    }
    if let Some((path, key)) = pending {
        layout.keys.entry(path).or_insert(key);
    }
    layout
}

/// Check whether `hay[i..i + key_len]` is written as a key: after a line
/// start, whitespace, `{`, `,` or `.`, optionally quoted, and followed by
/// `:`, `=` or `.`. Returns relative `(start, end)` (quote included).
fn check_key_at(hay: &str, i: usize, key_len: usize) -> Option<(usize, usize)> {
    let before = hay[..i].chars().next_back();
    let quote = before.filter(|c| matches!(c, '"' | '\''));
    let (start, before) = match quote {
        Some(_) => (i - 1, hay[..i - 1].chars().next_back()),
        None => (i, before),
    };
    let mut after = &hay[i + key_len..];
    if let Some(q) = quote {
        after = after.strip_prefix(q)?;
    }
    let lead = before.is_none_or(|c| c.is_whitespace() || matches!(c, '{' | ',' | '.'));
    let sep = after
        .trim_start_matches([' ', '\t'])
        .starts_with([':', '=', '.']);
    (lead && sep).then(|| (start, hay.len() - after.len()))
}

/// The first `key` in `within` written as a key: after a line start,
/// whitespace, `{`, `,` or `.`, optionally quoted, and followed by `:`,
/// `=` or `.`. Returns the key's start (quote included) and end.
fn find_key(src: &str, within: Range<usize>, key: &str) -> Option<(usize, usize)> {
    let hay = &src[within.clone()];
    for (i, _) in hay.match_indices(key) {
        if let Some((start, end)) = check_key_at(hay, i, key.len()) {
            return Some((within.start + start, within.start + end));
        }
    }
    None
}

/// End of the entry whose key starts at `at`: its line, plus following
/// blank or more indented lines, capped at `limit`.
fn entry_end(src: &str, at: usize, limit: usize) -> usize {
    let line_start = src[..at].rfind('\n').map_or(0, |i| i + 1);
    let indent = |l: &str| l.len() - l.trim_start_matches([' ', '\t']).len();
    let base = indent(&src[line_start..limit.max(line_start)]);
    let mut end = src[at..limit].find('\n').map_or(limit, |i| at + i);
    while end < limit {
        let next = end + 1;
        let line_end = src[next..limit].find('\n').map_or(limit, |i| next + i);
        let line = src[next..line_end].trim_end_matches('\r');
        if !line.trim().is_empty() && indent(line) <= base {
            break;
        }
        end = line_end;
    }
    end
}

// The rest of this section is donated from ramble 5f6e7ed2b798
// src/frontmatter.rs (MIT, same author), with ramble's later fixes
// 04f915b (block scalars are text, parser text on one line), d5ff6fb
// (linear combine), 065bdf7 (nested list items from the parser) and
// 01e1ef6 (block-scalar list items are their text), adapted: maps carry their
// flattened children, parse errors are reported, deep nesting skips the
// parser.

/// Which delimiters the block used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FmKind {
    /// `---` ... `---`
    Yaml,
    /// `+++` ... `+++`
    Toml,
}

/// A top-level value as scanned or parsed.
#[derive(Debug, Clone, PartialEq, Eq)]
enum FmValue {
    /// The source text, surrounding quotes stripped.
    Scalar(String),
    List(Vec<String>),
    /// A nested map and its entries (empty when unknown).
    Map(Vec<FmEntry>),
}

/// One entry. `src` is the byte range in the parsed text of the lines it
/// came from (the whole text when it can't be located).
#[derive(Debug, Clone, PartialEq, Eq)]
struct FmEntry {
    key: String,
    value: FmValue,
    src: Range<usize>,
    /// The parser rejected the block and this entry's own lines too (see
    /// [`judge`]). Such an entry has no value for any consumer, but stays
    /// in the fields as written.
    broken: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct Parsed {
    /// In source order.
    entries: Vec<FmEntry>,
    /// False when no key could be extracted from a non-blank block.
    parsed: bool,
    /// Why the real parser rejected the block.
    error: Option<String>,
}

impl FmValue {
    /// Lists joined with `, `, maps as `{…}`.
    fn display(&self) -> String {
        match self {
            FmValue::Scalar(s) => s.clone(),
            FmValue::List(items) => items.join(", "),
            FmValue::Map(_) => "{…}".into(),
        }
    }
}

/// The text between the delimiter lines of the block at `range` in
/// `source` (the range covers the fences).
fn body(source: &str, range: &Range<usize>) -> Range<usize> {
    let block = source.get(range.clone()).unwrap_or("");
    let start = block.find('\n').map_or(block.len(), |i| i + 1);
    let end = block.rfind('\n').unwrap_or(0).max(start);
    range.start + start..range.start + end
}

/// Nesting beyond this skips the real parser (and stops map recursion).
const MAX_DEPTH: usize = 64;

/// Parse the text between the delimiters. Never fails.
fn parse(src: &str, kind: FmKind) -> Parsed {
    parse_at(src, kind, 0)
}

fn parse_at(src: &str, kind: FmKind, depth: usize) -> Parsed {
    let (mut scanned, nested) = scan(src);
    if depth < MAX_DEPTH {
        for e in &mut scanned {
            if let FmValue::Map(children) = &mut e.value {
                // Block-style children: the lines after the key line.
                let first = src[e.src.clone()].find('\n').map(|i| e.src.start + i + 1);
                if let Some(start) = first.filter(|&s| s < e.src.end) {
                    let child = parse_at(&src[start..e.src.end], kind, depth + 1);
                    *children = child
                        .entries
                        .into_iter()
                        .map(|c| shift_entry(c, start))
                        .collect();
                }
            }
        }
    }
    let real = if too_deep(src) {
        Err("frontmatter nesting too deep to parse".to_owned())
    } else {
        match kind {
            FmKind::Yaml => yaml_entries(src, src.len()),
            FmKind::Toml => toml_entries(src, src.len()),
        }
    };
    let (entries, error) = match real {
        Ok(real) => (
            combine(
                real.into_iter().map(|(k, v)| (k, one_line(v))).collect(),
                scanned.into_iter().map(unbroken).collect(),
                &nested,
                src,
                kind,
            ),
            None,
        ),
        Err(e) => (judge(src, kind, scanned), Some(e)),
    };
    let parsed = !entries.is_empty() || src.trim().is_empty();
    Parsed {
        entries,
        parsed,
        error,
    }
}

/// The entry and its children with `broken` cleared: the parser accepted
/// the block they are in.
fn unbroken(mut e: FmEntry) -> FmEntry {
    e.broken = false;
    if let FmValue::Map(children) = e.value {
        e.value = FmValue::Map(children.into_iter().map(unbroken).collect());
    }
    e
}

/// The scanned entries of a block the parser rejected, each judged on its
/// own. An entry with block-map children keeps them (the recursive
/// [`parse_at`] judged them). Any other entry counts only if the parser
/// accepts its own lines as a one-entry document ([`alone`]), its range
/// first extended over following lines that start with `]` or `}`; it
/// then takes its shape from that parse. An entry that does not count is
/// `broken`.
fn judge(src: &str, kind: FmKind, scanned: Vec<FmEntry>) -> Vec<FmEntry> {
    let starts: Vec<usize> = scanned.iter().map(|e| e.src.start).collect();
    let mut out = Vec::with_capacity(scanned.len());
    for (i, mut e) in scanned.into_iter().enumerate() {
        if matches!(&e.value, FmValue::Map(c) if !c.is_empty()) {
            out.push(e);
            continue;
        }
        let limit = starts.get(i + 1).copied().unwrap_or(src.len());
        e.src.end = extend_over_closers(src, e.src.end, limit);
        match alone(&src[e.src.clone()], kind, src.len()) {
            Some(real) => {
                let own = e.src.clone();
                // Keys the scan wrote differently (a TOML dotted key) come
                // from the parser, on the entry's own lines.
                out.extend(
                    combine(real, vec![e], &[false], src, kind)
                        .into_iter()
                        .map(|mut c| {
                            if c.src == (0..src.len()) {
                                c.src = own.clone();
                            }
                            c
                        }),
                );
            }
            None => {
                e.broken = true;
                out.push(e);
            }
        }
    }
    out
}

/// `end` moved past the following lines (before `limit`) that start with
/// `]` or `}`: a flow list or map closed at the key's indentation.
fn extend_over_closers(src: &str, end: usize, limit: usize) -> usize {
    let base = end;
    let mut end = end;
    // The first line is the (empty) rest of the entry's last line.
    for (at, line) in iter_lines(&src[base..limit.max(base)]).skip(1) {
        if !line.trim_start().starts_with([']', '}']) {
            break;
        }
        end = base + at + line.len();
    }
    end
}

/// The parser's entries for one entry's lines `text` on their own, `None`
/// unless it reads them as exactly one entry. The key line is moved to
/// column 0 and the other lines keep their relative indentation, the
/// least indented at 2 spaces (a leading tab counts as 2 spaces). YAML
/// gets one retry with each unquoted `#` that starts a flow item hidden
/// (Obsidian's `[#a, #b]`). `len` is the block's length (see
/// [`yaml_shape`]).
fn alone(text: &str, kind: FmKind, len: usize) -> Option<Vec<(String, FmValue)>> {
    let doc = reindent(text);
    if too_deep(&doc) {
        return None;
    }
    let real = match kind {
        FmKind::Toml => toml_entries(&doc, len).ok()?,
        FmKind::Yaml => match yaml_entries(&doc, len) {
            Ok(real) => real,
            Err(_) => {
                let (hid, mark) = hide_flow_hashes(&doc)?;
                yaml_entries(&hid, len)
                    .ok()?
                    .into_iter()
                    .map(|(k, v)| (k.replace(mark, "#"), unhide(v, mark)))
                    .collect()
            }
        },
    };
    (real.len() == 1).then(|| real.into_iter().map(|(k, v)| (k, one_line(v))).collect())
}

/// The first line trimmed; the rest shifted so the least indented is at
/// 2 spaces, leading tabs counted as 2 spaces each.
fn reindent(text: &str) -> String {
    let ls: Vec<_> = iter_lines(text).collect();
    let rest: Vec<(usize, &str)> = ls
        .iter()
        .skip(1)
        .map(|(_, l)| {
            let t = l.trim_start_matches([' ', '\t']);
            let lead = &l[..l.len() - t.len()];
            (lead.chars().map(|c| if c == '\t' { 2 } else { 1 }).sum(), t)
        })
        .collect();
    let min = rest
        .iter()
        .filter(|(_, t)| !t.is_empty())
        .map(|&(n, _)| n)
        .min()
        .unwrap_or(0);
    let mut out = ls.first().map_or("", |(_, l)| l.trim_start()).to_owned();
    for (n, t) in rest {
        out.push('\n');
        if !t.is_empty() {
            out.extend(std::iter::repeat_n(' ', n - min + 2));
            out.push_str(t);
        }
    }
    out.push('\n');
    out
}

/// `doc` with each unquoted `#` that starts a flow item (after `[`, `{`
/// or `,` and any whitespace) replaced by a mark, with the mark: the first
/// private-use character (valid in a YAML plain scalar) that `doc` does not
/// contain. `None` if there is no such `#`, or `doc` holds every
/// private-use character.
fn hide_flow_hashes(doc: &str) -> Option<(String, char)> {
    let mark = ('\u{E000}'..='\u{F8FF}').find(|&m| !doc.contains(m))?;
    let mut out = String::with_capacity(doc.len());
    let mut depth = 0usize;
    let mut quote: Option<char> = None;
    // At the start of a value or flow item: a quote opens a string here.
    let mut start = true;
    let mut prev = '\n';
    let mut hidden = false;
    let mut chars = doc.chars().peekable();
    while let Some(c) = chars.next() {
        match quote {
            Some('"') if c == '\\' => {
                out.push(c);
                out.extend(chars.next());
                continue;
            }
            Some('\'') if c == '\'' && chars.peek() == Some(&'\'') => {
                out.push(c);
                out.extend(chars.next());
                continue;
            }
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None => match c {
                '#' if depth > 0 && start => {
                    out.push(mark);
                    hidden = true;
                    start = false;
                    prev = mark;
                    continue;
                }
                // A comment: the rest of the line as is.
                '#' if prev.is_whitespace() => {
                    out.push(c);
                    while let Some(&n) = chars.peek().filter(|&&n| n != '\n') {
                        out.push(n);
                        chars.next();
                    }
                    start = false;
                    prev = c;
                    continue;
                }
                '"' | '\'' if start => quote = Some(c),
                '[' | '{' => depth += 1,
                ']' | '}' => depth = depth.saturating_sub(1),
                _ => {}
            },
        }
        out.push(c);
        start = quote.is_none()
            && (matches!(c, '[' | '{' | ',' | ':' | '\n') || (start && c.is_whitespace()));
        prev = c;
    }
    hidden.then_some((out, mark))
}

/// `v` with `mark` turned back into `#`.
fn unhide(v: FmValue, mark: char) -> FmValue {
    let back = |s: String| s.replace(mark, "#");
    match v {
        FmValue::Scalar(s) => FmValue::Scalar(back(s)),
        FmValue::List(items) => FmValue::List(items.into_iter().map(back).collect()),
        FmValue::Map(children) => FmValue::Map(
            children
                .into_iter()
                .map(|mut c| {
                    c.key = back(c.key);
                    c.value = unhide(c.value, mark);
                    c
                })
                .collect(),
        ),
    }
}

fn shift_entry(mut e: FmEntry, by: usize) -> FmEntry {
    e.src = e.src.start + by..e.src.end + by;
    if let FmValue::Map(children) = e.value {
        e.value = FmValue::Map(children.into_iter().map(|c| shift_entry(c, by)).collect());
    }
    e
}

/// Bracket nesting or indentation deep enough to risk the parsers' stacks.
fn too_deep(src: &str) -> bool {
    let mut depth = 0usize;
    for c in src.chars() {
        match c {
            '[' | '{' => {
                depth += 1;
                if depth > MAX_DEPTH {
                    return true;
                }
            }
            ']' | '}' => depth = depth.saturating_sub(1),
            '\n' => depth = 0,
            _ => {}
        }
    }
    src.lines()
        .any(|l| l.len() - l.trim_start().len() > 2 * MAX_DEPTH)
}

/// The parser's entries combined with the line scan's. When the scan
/// found the same top-level keys as the parser, keys, order and text come
/// from the source and the parser only decides each value's shape;
/// duplicate keys all show, in source order. Otherwise (TOML tables,
/// dotted keys, a flow mapping) the parser's entries are used, with the
/// scan's text and lines where a key matches.
fn combine(
    real: Vec<(String, FmValue)>,
    mut scanned: Vec<FmEntry>,
    nested: &[bool],
    src: &str,
    kind: FmKind,
) -> Vec<FmEntry> {
    let norm: Vec<String> = scanned
        .iter()
        .map(|e| match kind {
            FmKind::Yaml if !src[e.src.start..].trim_start().starts_with(['"', '\'']) => {
                yaml_key(&e.key)
            }
            _ => e.key.clone(),
        })
        .collect();
    // Parser keys are unique: index them once, so this stays linear.
    let (keys, shapes): (Vec<String>, Vec<FmValue>) = real.into_iter().unzip();
    let index: HashMap<&str, usize> = keys
        .iter()
        .enumerate()
        .map(|(i, k)| (k.as_str(), i))
        .collect();
    let in_scan: HashSet<&str> = norm.iter().map(String::as_str).collect();
    let covers = !scanned.is_empty()
        && norm.iter().all(|n| index.contains_key(n.as_str()))
        && keys.iter().all(|k| in_scan.contains(k.as_str()));
    if covers {
        let mut shapes: Vec<Option<FmValue>> = shapes.into_iter().map(Some).collect();
        // The last occurrence of a key is the one the parser kept.
        for (i, n) in norm.iter().enumerate().rev() {
            if let Some(shape) = shapes[index[n.as_str()]].take() {
                let value = std::mem::replace(&mut scanned[i].value, FmValue::Map(Vec::new()));
                scanned[i].value = pick(shape, value, nested[i]);
            }
        }
        return scanned;
    }
    let mut first: HashMap<&str, usize> = HashMap::new();
    for (i, n) in norm.iter().enumerate() {
        first.entry(n.as_str()).or_insert(i);
    }
    keys.iter()
        .zip(shapes)
        .map(|(key, shape)| {
            let found = first.get(key.as_str()).map(|&i| (i, &scanned[i]));
            FmEntry {
                value: match found {
                    Some((i, e)) => pick(shape, e.value.clone(), nested[i]),
                    None => shape,
                },
                src: found.map_or(0..src.len(), |(_, e)| e.src.clone()),
                key: key.clone(),
                broken: false,
            }
        })
        .collect()
}

/// Parser text on one line: line breaks and other control characters
/// become spaces, runs of whitespace one space, ends trimmed (map
/// children too).
fn one_line(v: FmValue) -> FmValue {
    let flat = |t: String| {
        t.split(|c: char| c.is_whitespace() || c.is_control())
            .filter(|w| !w.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
    };
    match v {
        FmValue::Scalar(t) => FmValue::Scalar(flat(t)),
        FmValue::List(items) => FmValue::List(items.into_iter().map(flat).collect()),
        FmValue::Map(children) => FmValue::Map(
            children
                .into_iter()
                .map(|mut c| {
                    c.value = one_line(c.value);
                    c
                })
                .collect(),
        ),
    }
}

#[cfg(test)]
thread_local! {
    /// Calls of the YAML parser from [`yaml_key`] (tests only).
    static KEY_LOADS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// An unquoted YAML key as the parser reads it (`1.10` -> `1.1`, `~` ->
/// empty), so source keys can be matched to parsed ones. Only a key that
/// could be a non-string scalar (a number, `~`, `null`, a boolean, a tag
/// or anchor) is loaded; any other key is a plain string as written.
fn yaml_key(key: &str) -> String {
    use saphyr::{LoadableYamlNode, Yaml};
    let lower = key.to_ascii_lowercase();
    let plain = key.starts_with(|c: char| c.is_alphabetic() || c == '_')
        && !matches!(lower.as_str(), "null" | "true" | "false" | ".inf" | ".nan");
    if plain {
        return key.to_string();
    }
    #[cfg(test)]
    KEY_LOADS.with(|n| n.set(n.get() + 1));
    Yaml::load_from_str(key)
        .ok()
        .and_then(|d| d.first().and_then(yaml_scalar))
        .unwrap_or_else(|| key.to_string())
}

/// The parser's shape, with the scan's text when the shapes agree.
/// Lists keep the scan's items only when the scan saw no nested list or
/// map item (`- - b`, `- src: a`) and the item counts agree.
fn pick(shape: FmValue, scanned: FmValue, nested: bool) -> FmValue {
    match (shape, scanned) {
        (FmValue::List(p), FmValue::List(t)) if nested || p.len() != t.len() => FmValue::List(p),
        (FmValue::Scalar(_), s @ FmValue::Scalar(_)) | (FmValue::List(_), s @ FmValue::List(_)) => {
            s
        }
        (FmValue::Map(p), FmValue::Map(s)) => FmValue::Map(if s.is_empty() { p } else { s }),
        (shape, _) => shape,
    }
}

// Real parsers: top-level keys and value shapes, `Err` unless a mapping.

/// `len` as in [`yaml_shape`].
fn yaml_entries(src: &str, len: usize) -> Result<Vec<(String, FmValue)>, String> {
    use saphyr::{LoadableYamlNode, Yaml};
    let docs = Yaml::load_from_str(src).map_err(|e| e.to_string())?;
    match docs.first() {
        Some(Yaml::Mapping(map)) => Ok(map
            .iter()
            .filter_map(|(k, v)| Some((yaml_scalar(k)?, yaml_shape(v, len))))
            .collect()),
        // Only comments or blank lines.
        None => Ok(Vec::new()),
        Some(_) => Err("frontmatter is not a mapping".to_owned()),
    }
}

fn yaml_scalar(y: &saphyr::Yaml) -> Option<String> {
    use saphyr::{Scalar, Yaml};
    match y {
        Yaml::Value(s) => Some(match s {
            Scalar::Null => String::new(),
            Scalar::Boolean(b) => b.to_string(),
            Scalar::Integer(i) => i.to_string(),
            Scalar::FloatingPoint(f) => f.to_string(),
            Scalar::String(s) => s.to_string(),
        }),
        Yaml::Representation(s, ..) => Some(s.to_string()),
        Yaml::Tagged(_, inner) => yaml_scalar(inner),
        _ => None,
    }
}

/// `len` is the block's length: parser-only children cover it all.
fn yaml_shape(y: &saphyr::Yaml, len: usize) -> FmValue {
    use saphyr::Yaml;
    match y {
        Yaml::Mapping(map) => FmValue::Map(
            map.iter()
                .filter_map(|(k, v)| {
                    Some(FmEntry {
                        key: yaml_scalar(k)?,
                        value: yaml_shape(v, len),
                        src: 0..len,
                        broken: false,
                    })
                })
                .collect(),
        ),
        Yaml::Sequence(items) => FmValue::List(
            items
                .iter()
                .map(|i| yaml_scalar(i).unwrap_or_else(|| yaml_shape(i, len).display()))
                .collect(),
        ),
        Yaml::Tagged(_, inner) => yaml_shape(inner, len),
        y => FmValue::Scalar(yaml_scalar(y).unwrap_or_default()),
    }
}

/// `len` as in [`yaml_shape`].
fn toml_entries(src: &str, len: usize) -> Result<Vec<(String, FmValue)>, String> {
    let table: toml::Table = src.parse().map_err(|e: toml::de::Error| e.to_string())?;
    Ok(table
        .into_iter()
        .map(|(k, v)| (k, toml_shape(&v, len)))
        .collect())
}

fn toml_shape(v: &toml::Value, len: usize) -> FmValue {
    match v {
        toml::Value::Table(t) => FmValue::Map(
            t.iter()
                .map(|(k, v)| FmEntry {
                    key: k.clone(),
                    value: toml_shape(v, len),
                    src: 0..len,
                    broken: false,
                })
                .collect(),
        ),
        toml::Value::Array(items) => FmValue::List(items.iter().map(toml_text).collect()),
        v => FmValue::Scalar(toml_text(v)),
    }
}

/// A string as is, a table as `{…}`, anything else as TOML writes it
/// (`1.0`, a nested array as `[1, 2]`), as ramble shows it.
fn toml_text(v: &toml::Value) -> String {
    match v {
        toml::Value::String(s) => s.clone(),
        toml::Value::Table(_) => "{…}".into(),
        v => v.to_string(),
    }
}

// Line scan.

/// An entry being collected.
struct Building {
    key: String,
    /// The inline value and folded continuation lines.
    parts: Vec<String>,
    items: Vec<String>,
    /// An item opened a nested list or map (`- - b`, `- k: v`).
    nested: bool,
    /// Indentation of a `- |` / `- >` item: more-indented lines are its
    /// text.
    item_block: Option<usize>,
    map: bool,
    /// After a `|` / `>` header: every more-indented line is text.
    block: bool,
    /// The last list item opened a quote its line does not close: the
    /// following lines continue it.
    open_item: bool,
    src: Range<usize>,
}

impl Building {
    fn finish(self) -> (FmEntry, bool) {
        let nested = self.nested;
        let value = if self.block {
            FmValue::Scalar(self.parts.join(" "))
        } else if self.map {
            FmValue::Map(Vec::new())
        } else if !self.items.is_empty() {
            FmValue::List(self.items)
        } else {
            let text = self.parts.join(" ");
            if text.starts_with('[') && text.ends_with(']') {
                FmValue::List(split_inline(&text[1..text.len() - 1]))
            } else if text.starts_with('{') {
                FmValue::Map(Vec::new())
            } else {
                FmValue::Scalar(unquote(&text).to_string())
            }
        };
        let entry = FmEntry {
            key: self.key,
            value,
            src: self.src,
            broken: false,
        };
        (entry, nested)
    }

    /// Add the `- item` line `t`, indented by `ind`.
    fn push_item(&mut self, t: &str, ind: usize) {
        let raw = t[1..].trim();
        if is_block_indicator(raw) {
            self.item_block = Some(ind);
            self.items.push(String::new());
            return;
        }
        self.item_block = None;
        self.nested |= is_item(raw) || split_entry(raw).is_some();
        self.open_item = raw.starts_with(['"', '\'']) && closing_quote(raw).is_none();
        self.items.push(unquote(raw).to_string());
    }

    /// Add a line `t` of the open quoted item, joined with a space; the
    /// item is unquoted once its quote closes.
    fn continue_item(&mut self, t: &str) {
        let last = self.items.last_mut().expect("an item was pushed");
        last.push(' ');
        last.push_str(t);
        if closing_quote(last) == Some(last.len()) {
            *last = unquote(last).to_string();
            self.open_item = false;
        }
    }

    /// Add a line of the `- |` item's text, joined with a space.
    fn push_item_text(&mut self, t: &str) {
        let last = self.items.last_mut().expect("a block item was pushed");
        if !last.is_empty() {
            last.push(' ');
        }
        last.push_str(t);
    }

    /// No value on the key line and nothing after it yet.
    fn empty(&self) -> bool {
        self.parts.is_empty() && self.items.is_empty()
    }
}

/// Walk the block line by line: `key: value` / `key = value` at the
/// smallest indentation starts an entry; more indented lines are list
/// items, nested keys (a map) or folded continuation. Each entry comes
/// with whether a list item of it opened a nested list or map.
fn scan(src: &str) -> (Vec<FmEntry>, Vec<bool>) {
    let lines: Vec<_> = iter_lines(src).collect();
    let indent = |t: &str| t.len() - t.trim_start_matches([' ', '\t']).len();
    let content = |t: &str| {
        let t = t.trim();
        !t.is_empty() && !t.starts_with('#')
    };
    let Some(base) = lines
        .iter()
        .filter(|(_, t)| content(t) && !is_item(t.trim()) && split_entry(t.trim()).is_some())
        .map(|(_, t)| indent(t))
        .min()
    else {
        return (Vec::new(), Vec::new());
    };

    let quoted = quoted_continuations(&lines, base);
    let mut out = Vec::new();
    let mut cur: Option<Building> = None;
    let start = |at: usize, t: &str, (k, v): (String, String)| {
        let block = is_block_indicator(&v);
        Building {
            key: k,
            parts: if v.is_empty() || block {
                Vec::new()
            } else {
                vec![v]
            },
            items: Vec::new(),
            nested: false,
            item_block: None,
            map: false,
            block,
            open_item: false,
            src: at..at + t.len(),
        }
    };
    for (n, &(at, line)) in lines.iter().enumerate() {
        if quoted.contains(&n)
            && let Some(c) = &mut cur
        {
            c.parts.push(line.trim().to_string());
            c.src.end = at + line.len();
            continue;
        }
        if !content(line) {
            continue;
        }
        let t = line.trim();
        let ind = indent(line);
        if ind <= base {
            match (ind == base).then(|| split_entry(t)).flatten() {
                Some(kv) if !is_item(t) => {
                    out.extend(cur.take().map(Building::finish));
                    cur = Some(start(at, line, kv));
                }
                // `key:` then `- item` at the same indentation.
                _ if is_item(t) && cur.as_ref().is_some_and(|c| c.parts.is_empty() && !c.map) => {
                    let c = cur.as_mut().expect("checked");
                    c.push_item(t, ind);
                    c.src.end = at + line.len();
                }
                _ => out.extend(cur.take().map(Building::finish)),
            }
            continue;
        }
        let Some(c) = &mut cur else { continue };
        if c.block {
            c.parts.push(t.to_string());
        } else if c.item_block.is_some_and(|i| ind > i) {
            c.push_item_text(t);
        } else if c.open_item && !is_item(t) {
            c.continue_item(t);
        } else if is_item(t) {
            c.push_item(t, ind);
        } else if let Some(kv) = split_entry(t).filter(|_| !c.parts.is_empty() && !c.map) {
            // Bad indentation: a key under a scalar starts its own entry.
            out.extend(cur.take().map(Building::finish));
            cur = Some(start(at, line, kv));
            continue;
        } else if split_entry(t).is_some() && (c.map || c.empty()) {
            c.map = true;
        } else if !c.map {
            c.parts.push(t.to_string());
        }
        c.src.end = at + line.len();
    }
    out.extend(cur.map(Building::finish));
    out.into_iter().unzip()
}

/// Indices of lines inside a quoted value that runs past its key line:
/// TOML `"""` / `'''` strings up to their closing fence, and YAML `"` /
/// `'` scalars continued on lines that don't look like a new entry. An
/// unclosed quote absorbs nothing.
fn quoted_continuations(lines: &[(usize, &str)], base: usize) -> HashSet<usize> {
    let mut out = HashSet::new();
    let indent = |t: &str| t.len() - t.trim_start_matches([' ', '\t']).len();
    let mut n = 0;
    while n < lines.len() {
        let line = lines[n].1;
        n += 1;
        let Some((_, v)) = split_entry(line.trim()).filter(|_| indent(line) == base) else {
            continue;
        };
        let fence = ["\"\"\"", "'''"].into_iter().find(|f| v.starts_with(f));
        let open = match fence {
            Some(f) => !v[3..].contains(f),
            None => v.starts_with(['"', '\'']) && closing_quote(&v).is_none(),
        };
        if !open {
            continue;
        }
        let close = lines[n..].iter().position(|(_, t)| match fence {
            Some(f) => t.contains(f),
            None => t.contains(&v[..1]),
        });
        let entry_before = |end: usize| {
            fence.is_none()
                && lines[n..n + end]
                    .iter()
                    .any(|(_, t)| indent(t) <= base && split_entry(t.trim()).is_some())
        };
        if let Some(end) = close.filter(|&e| !entry_before(e + 1)) {
            out.extend(n..=n + end);
            n += end + 1;
        }
    }
    out
}

fn is_item(t: &str) -> bool {
    t == "-" || t.starts_with("- ") || t.starts_with("-\t")
}

/// `|`, `>`, `|-`, `>+2` and the like: a YAML block scalar header.
fn is_block_indicator(v: &str) -> bool {
    let mut cs = v.chars();
    matches!(cs.next(), Some('|' | '>')) && cs.all(|c| matches!(c, '-' | '+' | '0'..='9'))
}

/// `key: value` or `key = value`: the key (quotes trimmed) and the value,
/// with an unquoted trailing ` # comment` removed. A `:` must be followed
/// by whitespace or the end of the line, so `http://` is not a key.
fn split_entry(t: &str) -> Option<(String, String)> {
    let (key, rest) = match t.chars().next() {
        Some(q @ ('"' | '\'')) => {
            let end = t[1..].find(q)? + 1;
            (&t[1..end], t[end + 1..].trim_start())
        }
        _ => {
            let i = t.char_indices().find_map(|(i, c)| {
                let next = t[i + c.len_utf8()..].chars().next();
                match c {
                    '=' => Some(i),
                    ':' if next.is_none_or(char::is_whitespace) => Some(i),
                    _ => None,
                }
            })?;
            (t[..i].trim(), &t[i..])
        }
    };
    let rest = rest.strip_prefix([':', '='])?;
    if key.is_empty() || key.starts_with(['#', '[', '{']) {
        return None;
    }
    let mut value = rest.trim();
    if let Some(end) = closing_quote(value) {
        let after = value[end..].trim_start();
        if after.is_empty() || after.starts_with('#') {
            value = &value[..end];
        }
    } else if let Some(i) = comment_start(value) {
        value = value[..i].trim_end();
    }
    Some((key.to_string(), value.to_string()))
}

/// Where an unquoted value's ` # comment` starts. A `#` inside `[...]` or
/// `{...}` (Obsidian's `tags: [#a, #b]`) is part of the value, and so is
/// everything after an unclosed bracket.
fn comment_start(v: &str) -> Option<usize> {
    let mut depth = 0usize;
    let mut quote = None;
    // A value that starts with `#` is kept (generous).
    let mut prev = '#';
    for (i, c) in v.char_indices() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'') if depth > 0 => quote = Some(c),
            (None, '[' | '{') => depth += 1,
            (None, ']' | '}') => depth = depth.saturating_sub(1),
            (None, '#') if depth == 0 && prev.is_whitespace() => return Some(i),
            _ => {}
        }
        prev = c;
    }
    None
}

/// For a value starting with a quote, the byte just past its closing
/// quote: `\"` is escaped inside `"`, `''` inside `'`.
fn closing_quote(v: &str) -> Option<usize> {
    let q = v.chars().next().filter(|c| matches!(c, '"' | '\''))?;
    let mut chars = v.char_indices().skip(1).peekable();
    while let Some((i, c)) = chars.next() {
        match c {
            '\\' if q == '"' => {
                chars.next();
            }
            c if c == q && q == '\'' && chars.peek().is_some_and(|&(_, n)| n == q) => {
                chars.next();
            }
            c if c == q => return Some(i + 1),
            _ => {}
        }
    }
    None
}

/// Strip one pair of surrounding quotes, or a TOML `"""` / `'''` pair
/// (and the space next to it).
fn unquote(s: &str) -> &str {
    for f in ["\"\"\"", "'''"] {
        if s.len() >= 6 && s.starts_with(f) && s.ends_with(f) {
            return s[3..s.len() - 3].trim();
        }
    }
    let b = s.as_bytes();
    if b.len() >= 2 && (b[0] == b'"' || b[0] == b'\'') && b[b.len() - 1] == b[0] {
        &s[1..s.len() - 1]
    } else {
        s
    }
}

/// Split `a, "b, c", d` on commas outside quotes; items unquoted, empty
/// items dropped.
fn split_inline(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut quote = None;
    let mut item = String::new();
    for c in s.chars() {
        match (quote, c) {
            (None, '"' | '\'') => quote = Some(c),
            (Some(q), c) if c == q => quote = None,
            (None, ',') => {
                out.push(std::mem::take(&mut item));
                continue;
            }
            _ => {}
        }
        item.push(c);
    }
    out.push(item);
    out.iter()
        .map(|i| unquote(i.trim()).to_string())
        .filter(|i| !i.is_empty())
        .collect()
}

// ---------------------------------------------------------------------------
// JSON: a top-level object of scalars, arrays of scalars and objects.

mod json {
    use super::{Entry, Value};
    use std::ops::Range;

    const MAX_DEPTH: usize = 32;

    /// Entries of the object at `range`; on a syntax error the entries
    /// read so far and the message.
    pub(super) fn entries(src: &str, range: Range<usize>, out: &mut Vec<Entry>) -> Option<String> {
        let mut p = P {
            s: &src[..range.end],
            at: range.start,
        };
        p.object("", 0, out).err()
    }

    struct P<'a> {
        s: &'a str,
        at: usize,
    }

    impl P<'_> {
        fn ws(&mut self) {
            let rest = &self.s[self.at..];
            self.at += rest.len() - rest.trim_start().len();
        }

        fn peek(&mut self) -> Option<char> {
            self.ws();
            self.s[self.at..].chars().next()
        }

        fn eat(&mut self, c: char) -> Result<(), String> {
            if self.peek() == Some(c) {
                self.at += 1;
                Ok(())
            } else {
                Err(format!("json: expected `{c}` at byte {}", self.at))
            }
        }

        fn object(
            &mut self,
            prefix: &str,
            depth: usize,
            out: &mut Vec<Entry>,
        ) -> Result<(), String> {
            if depth > MAX_DEPTH {
                return Err("json: nesting too deep".into());
            }
            self.eat('{')?;
            if self.peek() == Some('}') {
                self.at += 1;
                return Ok(());
            }
            loop {
                let start = {
                    self.ws();
                    self.at
                };
                let key = self.string()?;
                let key = if prefix.is_empty() {
                    key
                } else {
                    format!("{prefix}.{key}")
                };
                self.eat(':')?;
                match self.peek() {
                    Some('{') => self.object(&key, depth + 1, out)?,
                    Some('[') => {
                        let items = self.array(depth + 1)?;
                        out.push(Entry {
                            key,
                            value: Value::List(items),
                            src: start..self.at,
                            located: true,
                        });
                    }
                    _ => {
                        let (text, string) = self.scalar()?;
                        let value = match text.as_str() {
                            "null" if !string => Value::Null,
                            _ => Value::Str(text),
                        };
                        out.push(Entry {
                            key,
                            value,
                            src: start..self.at,
                            located: true,
                        });
                    }
                }
                match self.peek() {
                    Some(',') => self.at += 1,
                    _ => return self.eat('}'),
                }
            }
        }

        fn array(&mut self, depth: usize) -> Result<Vec<String>, String> {
            if depth > MAX_DEPTH {
                return Err("json: nesting too deep".into());
            }
            self.eat('[')?;
            let mut items = Vec::new();
            if self.peek() == Some(']') {
                self.at += 1;
                return Ok(items);
            }
            loop {
                match self.peek() {
                    Some('[') => items.push(self.array(depth + 1)?.join(", ")),
                    Some('{') => {
                        self.object("", depth + 1, &mut Vec::new())?;
                        items.push("{…}".into());
                    }
                    _ => items.push(self.scalar()?.0),
                }
                match self.peek() {
                    Some(',') => self.at += 1,
                    _ => return self.eat(']').map(|_| items),
                }
            }
        }

        /// A string (unescaped) or a literal as written; `true` if a string.
        fn scalar(&mut self) -> Result<(String, bool), String> {
            if self.peek() == Some('"') {
                return Ok((self.string()?, true));
            }
            let rest = &self.s[self.at..];
            let n = rest
                .find(|c: char| c.is_whitespace() || matches!(c, ',' | '}' | ']'))
                .unwrap_or(rest.len());
            if n == 0 {
                return Err(format!("json: expected a value at byte {}", self.at));
            }
            self.at += n;
            Ok((rest[..n].to_owned(), false))
        }

        fn string(&mut self) -> Result<String, String> {
            self.eat('"')?;
            let mut out = String::new();
            let mut chars = self.s[self.at..].char_indices();
            while let Some((i, c)) = chars.next() {
                match c {
                    '"' => {
                        self.at += i + 1;
                        return Ok(out);
                    }
                    '\\' => match chars.next().map(|(_, c)| c) {
                        Some('n') => out.push('\n'),
                        Some('t') => out.push('\t'),
                        Some('r') => out.push('\r'),
                        Some('b') => out.push('\u{8}'),
                        Some('f') => out.push('\u{c}'),
                        Some('u') => {
                            let hex4 = |chars: &mut std::str::CharIndices| {
                                let hex: String = (0..4)
                                    .filter_map(|_| chars.next())
                                    .map(|(_, c)| c)
                                    .collect();
                                u32::from_str_radix(&hex, 16).ok()
                            };
                            let mut u = hex4(&mut chars);
                            // A high surrogate takes a following `\u` low
                            // surrogate with it; unpaired, it stays U+FFFD and
                            // whatever follows is read on its own.
                            if let Some(hi @ 0xD800..=0xDBFF) = u {
                                let mut ahead = chars.clone();
                                if ahead.next().map(|(_, c)| c) == Some('\\')
                                    && ahead.next().map(|(_, c)| c) == Some('u')
                                    && let Some(lo @ 0xDC00..=0xDFFF) = hex4(&mut ahead)
                                {
                                    chars = ahead;
                                    u = Some(0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00));
                                }
                            }
                            out.push(u.and_then(char::from_u32).unwrap_or('\u{fffd}'));
                        }
                        Some(c) => out.push(c),
                        None => break,
                    },
                    c => out.push(c),
                }
            }
            Err("json: unterminated string".into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kv(fm: &Parsed) -> Vec<(&str, FmValue)> {
        fm.entries
            .iter()
            .map(|e| (e.key.as_str(), e.value.clone()))
            .collect()
    }

    /// Keys of a map value (`None` if not a map).
    fn map_keys(v: &FmValue) -> Option<Vec<&str>> {
        match v {
            FmValue::Map(c) => Some(c.iter().map(|e| e.key.as_str()).collect()),
            _ => None,
        }
    }

    fn is_map(v: &FmValue) -> bool {
        matches!(v, FmValue::Map(_))
    }

    fn s(v: &str) -> FmValue {
        FmValue::Scalar(v.into())
    }

    fn l(v: &[&str]) -> FmValue {
        FmValue::List(v.iter().map(|s| s.to_string()).collect())
    }

    /// Entries with maps replaced by a marker, for comparing.
    fn shapes(fm: &Parsed) -> Vec<(&str, FmValue)> {
        kv(fm)
            .into_iter()
            .map(|(k, v)| (k, if is_map(&v) { s("{map}") } else { v }))
            .collect()
    }

    #[test]
    fn valid_yaml_scalars_lists_maps_quotes_dates() {
        let src = "title: \"Hello: world\"\ndate: 2024-01-05\nversion: 1.10\n\
                   tags: [rust, 'tui']\nauthors:\n  - Ann\n  - Bob\n\
                   meta:\n  a: 1\n  b: 2\nempty:\nflag: yes\n";
        let fm = parse(src, FmKind::Yaml);
        assert!(fm.parsed);
        assert_eq!(fm.error, None);
        assert_eq!(
            shapes(&fm),
            [
                ("title", s("Hello: world")),
                ("date", s("2024-01-05")),
                ("version", s("1.10")),
                ("tags", l(&["rust", "tui"])),
                ("authors", l(&["Ann", "Bob"])),
                ("meta", s("{map}")),
                ("empty", s("")),
                ("flag", s("yes")),
            ]
        );
        assert_eq!(map_keys(&fm.entries[5].value), Some(vec!["a", "b"]));
        let authors = &fm.entries[4];
        assert_eq!(&src[authors.src.clone()], "authors:\n  - Ann\n  - Bob");
        let FmValue::Map(meta) = &fm.entries[5].value else {
            unreachable!()
        };
        assert_eq!(&src[meta[1].src.clone()], "  b: 2");
    }

    #[test]
    fn yaml_block_scalar_and_compact_list() {
        let src = "desc: >\n  one\n  two\ntags:\n- a\n- b\n";
        let fm = parse(src, FmKind::Yaml);
        assert_eq!(kv(&fm), [("desc", s("one two")), ("tags", l(&["a", "b"]))]);
    }

    #[test]
    fn broken_yaml_bad_indentation() {
        let fm = parse("title: X\n author: Y\ntags: [a]\n", FmKind::Yaml);
        assert!(fm.error.is_some());
        assert_eq!(
            kv(&fm),
            [("title", s("X")), ("author", s("Y")), ("tags", l(&["a"]))]
        );
    }

    #[test]
    fn broken_yaml_tab() {
        let fm = parse("tags:\n\t- a\n\t- b\ntitle: T\n", FmKind::Yaml);
        assert_eq!(kv(&fm), [("tags", l(&["a", "b"])), ("title", s("T"))]);
    }

    #[test]
    fn broken_yaml_unclosed_quote() {
        let fm = parse("title: \"Hello\nauthor: Ann\n", FmKind::Yaml);
        assert_eq!(kv(&fm), [("title", s("\"Hello")), ("author", s("Ann"))]);
    }

    #[test]
    fn reindent_and_hidden_hashes() {
        assert_eq!(
            reindent("  t: [\n\ta,\n\t  b\n]"),
            "t: [\n    a,\n      b\n  ]\n"
        );
        assert_eq!(reindent("t: x"), "t: x\n");
        assert_eq!(
            hide_flow_hashes("t: [#a, '#b', c#d] # e #f\n"),
            Some(("t: [\u{E000}a, '#b', c#d] # e #f\n".into(), '\u{E000}'))
        );
        assert_eq!(hide_flow_hashes("t: x # c\n"), None);
        assert_eq!(
            hide_flow_hashes("t: [\"x\\\"\", #a]\n"),
            Some(("t: [\"x\\\"\", \u{E000}a]\n".into(), '\u{E000}'))
        );
        // The mark skips a private-use character already in the text.
        assert_eq!(
            hide_flow_hashes("t: [#a, '\u{E000}']\n"),
            Some(("t: [\u{E001}a, '\u{E000}']\n".into(), '\u{E001}'))
        );
    }

    #[test]
    fn broken_flags() {
        // Only when the parser rejected the block, for the entries it
        // rejects alone; a valid block clears the flag.
        let fm = parse("tags: [a\nt: x\n", FmKind::Yaml);
        assert!(fm.error.is_some());
        let broken: Vec<bool> = fm.entries.iter().map(|e| e.broken).collect();
        assert_eq!(broken, [true, false]);
        let fm = parse("l:\n  - \"a\n  - b\nt: [x]\n", FmKind::Yaml);
        assert!(fm.error.is_some());
        let broken: Vec<bool> = fm.entries.iter().map(|e| e.broken).collect();
        assert_eq!(broken, [true, false]);
        let fm = parse("m:\n  k: [a\n", FmKind::Yaml);
        let FmValue::Map(children) = &fm.entries[0].value else {
            panic!("{fm:?}")
        };
        assert!(children[0].broken);
        let fm = parse("t: \"it's\"\nm:\n  k: v\n", FmKind::Yaml);
        assert_eq!(fm.error, None);
        assert!(fm.entries.iter().all(|e| !e.broken));
    }

    #[test]
    fn broken_yaml_duplicate_key() {
        let src = "a: 1\nb: 2\na: 3\n";
        let fm = parse(src, FmKind::Yaml);
        assert!(fm.parsed);
        assert_eq!(kv(&fm), [("a", s("1")), ("b", s("2")), ("a", s("3"))]);
        let lines: Vec<&str> = fm.entries.iter().map(|e| &src[e.src.clone()]).collect();
        assert_eq!(lines, ["a: 1", "b: 2", "a: 3"]);
    }

    #[test]
    fn non_string_yaml_keys_keep_their_source_text_and_lines() {
        let src = "1.10: y\n007: z\nnull: x\n~: n\ntags:\n  - a\n";
        let fm = parse(src, FmKind::Yaml);
        assert_eq!(
            kv(&fm),
            [
                ("1.10", s("y")),
                ("007", s("z")),
                ("null", s("x")),
                ("~", s("n")),
                ("tags", l(&["a"])),
            ]
        );
        let lines: Vec<&str> = fm.entries.iter().map(|e| &src[e.src.clone()]).collect();
        assert_eq!(
            lines,
            ["1.10: y", "007: z", "null: x", "~: n", "tags:\n  - a"]
        );
    }

    #[test]
    fn scalars_stay_as_written() {
        let fm = parse("a: 007\nb: 0x1F\nc: True\n", FmKind::Yaml);
        assert_eq!(
            kv(&fm),
            [("a", s("007")), ("b", s("0x1F")), ("c", s("True"))]
        );
    }

    #[test]
    fn toml_tables_and_dotted_keys_use_the_parser_keys() {
        let fm = parse("a.b = 1\n[t]\nk = 2\n", FmKind::Toml);
        let keys: Vec<_> = fm.entries.iter().map(|e| e.key.as_str()).collect();
        assert_eq!(keys, ["a", "t"]);
        assert_eq!(map_keys(&fm.entries[0].value), Some(vec!["b"]));
        assert_eq!(map_keys(&fm.entries[1].value), Some(vec!["k"]));
    }

    #[test]
    fn toml_front_matter() {
        let src = "title = \"T\"\ndate = 2024-01-05\ntags = [\"rust\", \"tui\"]\n\
                   nums = [\n  1,\n  2,\n]\n[extra]\nk = 1\n";
        let fm = parse(src, FmKind::Toml);
        assert_eq!(
            shapes(&fm),
            [
                ("title", s("T")),
                ("date", s("2024-01-05")),
                ("tags", l(&["rust", "tui"])),
                ("nums", l(&["1", "2"])),
                ("extra", s("{map}")),
            ]
        );
    }

    #[test]
    fn broken_toml_falls_back_to_key_value_lines() {
        let fm = parse("title = \"T\nauthor = Ann\nx = [1, 2\n", FmKind::Toml);
        assert!(fm.error.is_some());
        assert_eq!(
            kv(&fm),
            [("title", s("\"T")), ("author", s("Ann")), ("x", s("[1, 2"))]
        );
    }

    #[test]
    fn empty_block() {
        for kind in [FmKind::Yaml, FmKind::Toml] {
            let fm = parse("", kind);
            assert!(fm.parsed);
            assert!(fm.entries.is_empty());
            assert!(parse("\n  \n", kind).parsed);
        }
    }

    #[test]
    fn only_comments_or_stray_text_is_unparsed() {
        for src in ["# a comment\n# another\n", "just some text\nmore text\n"] {
            for kind in [FmKind::Yaml, FmKind::Toml] {
                let fm = parse(src, kind);
                assert!(!fm.parsed, "{src:?} {kind:?}");
                assert!(fm.entries.is_empty());
            }
        }
    }

    #[test]
    fn stray_lines_and_comments_are_skipped() {
        let fm = parse(
            "# c\ntitle: A # note\nstray text\nurl: http://x.y\n",
            FmKind::Yaml,
        );
        assert_eq!(kv(&fm), [("title", s("A")), ("url", s("http://x.y"))]);
    }

    #[test]
    fn quoted_keys_and_inline_list_with_quoted_commas() {
        let fm = parse("\"a: b\": 1\nt: [\"x, y\", z,]\n", FmKind::Yaml);
        assert_eq!(kv(&fm), [("a: b", s("1")), ("t", l(&["x, y", "z"]))]);
    }

    #[test]
    fn a_comment_after_a_quoted_value_is_dropped() {
        let fm = parse(
            "q: \"x\" # c\nc2: '#000' # trailing\ne: \"a\\\"b\" # c\n",
            FmKind::Yaml,
        );
        assert_eq!(
            kv(&fm),
            [("q", s("x")), ("c2", s("#000")), ("e", s("a\\\"b"))]
        );
        let fm = parse("s = 'x' # c\nt = \"#y\" # d\n", FmKind::Toml);
        assert_eq!(kv(&fm), [("s", s("x")), ("t", s("#y"))]);
        // Through the line scan alone (broken YAML), too.
        let fm = parse("q: 'x' # c\n bad: [\n", FmKind::Yaml);
        assert_eq!(kv(&fm)[0], ("q", s("x")));
        assert_eq!(closing_quote("'it''s' # x"), Some(7));
        assert_eq!(closing_quote("\"a\\\"b\" # x"), Some(6));
        assert_eq!(closing_quote("'open"), None);
    }

    #[test]
    fn multi_line_quoted_strings_are_joined_and_cover_all_their_lines() {
        let src = "multi = \"\"\"\nline1\nline2\"\"\"\nlit = '''\na\nb'''\nz = 1\n";
        let fm = parse(src, FmKind::Toml);
        assert_eq!(
            kv(&fm),
            [
                ("multi", s("line1 line2")),
                ("lit", s("a b")),
                ("z", s("1"))
            ]
        );
        assert_eq!(
            &src[fm.entries[0].src.clone()],
            "multi = \"\"\"\nline1\nline2\"\"\""
        );
        // A YAML double-quoted scalar continued on an unindented line.
        let src = "title: \"a\nb\"\nz: 1\n";
        let fm = parse(src, FmKind::Yaml);
        assert_eq!(kv(&fm), [("title", s("a b")), ("z", s("1"))]);
        assert_eq!(&src[fm.entries[0].src.clone()], "title: \"a\nb\"");
        // An indented continuation that looks like a key is still text.
        let fm = parse("title: \"a\n  k: v\"\nz: 1\n", FmKind::Yaml);
        assert_eq!(kv(&fm), [("title", s("a k: v")), ("z", s("1"))]);
        // Broken YAML keeps the scan's text.
        let fm = parse("title: \"open\nz: 1\n", FmKind::Yaml);
        assert_eq!(kv(&fm), [("title", s("\"open")), ("z", s("1"))]);
        // ... even when a later line has a quote.
        let fm = parse("title: \"open\nz: 1\nw: \"x\"\n", FmKind::Yaml);
        assert_eq!(
            kv(&fm),
            [("title", s("\"open")), ("z", s("1")), ("w", s("x"))]
        );
    }

    #[test]
    fn hashes_inside_an_inline_list_are_values() {
        let fm = parse("tags: [#a, #b] # c\nm: {k: #v}\nt: x #y\n", FmKind::Yaml);
        assert_eq!(
            shapes(&fm),
            [("tags", l(&["#a", "#b"])), ("m", s("{map}")), ("t", s("x")),]
        );
        // Unclosed bracket: generous, keep the rest.
        let fm = parse("tags: [#a, #b\n", FmKind::Yaml);
        assert_eq!(kv(&fm), [("tags", s("[#a, #b"))]);
        // A bracket inside a quoted item doesn't close the list.
        let fm = parse("t: [\"x ] #\", #y] # c\nh: #h\n", FmKind::Yaml);
        assert_eq!(kv(&fm), [("t", l(&["x ] #", "#y"])), ("h", s("#h"))]);
    }

    #[test]
    fn crlf_lines() {
        let src = "title: T\r\ntags:\r\n  - a\r\nz: 1\r\n";
        let fm = parse(src, FmKind::Yaml);
        assert_eq!(
            kv(&fm),
            [("title", s("T")), ("tags", l(&["a"])), ("z", s("1"))]
        );
        assert_eq!(&src[fm.entries[1].src.clone()], "tags:\r\n  - a");
        // Through the scan alone (a tab makes it invalid YAML).
        let fm = parse("a: x\r\n\tb: y\r\n", FmKind::Yaml);
        assert_eq!(kv(&fm), [("a", s("x")), ("b", s("y"))]);
    }

    #[test]
    fn tagged_yaml_values_take_the_inner_shape() {
        let fm = parse(
            "t: !!str 5\nl: !custom [a, b]\nm: !x {k: 1}\n",
            FmKind::Yaml,
        );
        assert_eq!(
            shapes(&fm),
            [
                ("t", s("!!str 5")),
                ("l", l(&["a", "b"])),
                ("m", s("{map}")),
            ]
        );
        assert_eq!(map_keys(&fm.entries[2].value), Some(vec!["k"]));
    }

    #[test]
    fn block_scalars_are_text_even_when_lines_look_like_keys_or_items() {
        for h in ["|", ">", "|-", ">+"] {
            let src = format!("desc: {h}\n  a: b\n  c\nlist: {h}\n  - a\n  - b\nz: 1\n");
            let fm = parse(&src, FmKind::Yaml);
            assert_eq!(
                kv(&fm),
                [("desc", s("a: b c")), ("list", s("- a - b")), ("z", s("1"))],
                "{h}"
            );
            assert_eq!(
                &src[fm.entries[0].src.clone()],
                "desc: |\n  a: b\n  c".replace('|', h)
            );
            // Scan only (a tab elsewhere makes the YAML invalid).
            let fm = parse(&format!("{src}\tbad\n"), FmKind::Yaml);
            assert_eq!(
                kv(&fm)[..2],
                [("desc", s("a: b c")), ("list", s("- a - b"))],
                "{h}"
            );
        }
        // Text that looks like a flow list or map, or is quoted, stays text.
        let fm = parse(
            "a: |\n  [x, y]\nb: >\n  {k: v}\nc: |\n  \"q\"\nd: [\n",
            FmKind::Yaml,
        );
        assert_eq!(
            kv(&fm),
            [
                ("a", s("[x, y]")),
                ("b", s("{k: v}")),
                ("c", s("\"q\"")),
                ("d", s("["))
            ]
        );
    }

    #[test]
    fn parser_scalar_text_never_has_line_breaks() {
        // The parser's text is used when the scan can't place the key.
        let fm = parse("{a: \"x\\ny\", b: 1}\n", FmKind::Yaml);
        assert_eq!(kv(&fm), [("a", s("x y")), ("b", s("1"))]);
        let fm = parse("a.b = \"x\\ny\"\n[t]\nk = \"p\\tq\"\n", FmKind::Toml);
        assert_eq!(map_keys(&fm.entries[0].value), Some(vec!["b"]));
        let FmValue::Map(a) = &fm.entries[0].value else {
            unreachable!()
        };
        assert_eq!(a[0].value, s("x y"));
        let FmValue::Map(t) = &fm.entries[1].value else {
            unreachable!()
        };
        assert_eq!(t[0].value, s("p q"));
        let fm = parse("x = \"\"\"\nl1\nl2\n\"\"\"\ny.z = 1\n", FmKind::Toml);
        assert_eq!(kv(&fm)[0], ("x", s("l1 l2")));
    }

    fn many_keys(n: usize) -> String {
        (0..n).map(|i| format!("key{i}: value {i}\n")).collect()
    }

    /// Fastest of three runs, so a busy machine doesn't fail the test.
    fn time(src: &str) -> std::time::Duration {
        (0..3)
            .map(|_| {
                let t = std::time::Instant::now();
                assert!(parse(src, FmKind::Yaml).parsed);
                t.elapsed()
            })
            .min()
            .unwrap()
    }

    #[test]
    fn parse_time_is_linear_in_the_number_of_keys() {
        let (small, big) = (many_keys(5_000), many_keys(20_000));
        let (ts, tb) = (time(&small), time(&big));
        // Linear: 4x the keys, about 4x the time; quadratic would be 16x.
        assert!(tb < ts * 8, "5k keys {ts:?}, 20k keys {tb:?}");
    }

    #[test]
    fn plain_keys_skip_the_per_key_yaml_load() {
        KEY_LOADS.with(|n| n.set(0));
        let fm = parse(&many_keys(1_000), FmKind::Yaml);
        assert_eq!(fm.entries.len(), 1_000);
        assert_eq!(KEY_LOADS.with(|n| n.get()), 0);
        let fm = parse("1.10: a\n~: b\nNull: c\ntrue: d\nx: e\n", FmKind::Yaml);
        assert_eq!(KEY_LOADS.with(|n| n.get()), 4);
        let keys: Vec<&str> = fm.entries.iter().map(|e| e.key.as_str()).collect();
        assert_eq!(keys, ["1.10", "~", "Null", "true", "x"]);
    }

    #[test]
    fn many_keys_with_duplicates_stay_in_source_order() {
        let mut src = many_keys(3_000);
        src.push_str("key7: again\nkey0: last\n");
        let fm = parse(&src, FmKind::Yaml);
        assert_eq!(fm.entries.len(), 3_002);
        let tail: Vec<_> = kv(&fm)[2_999..].to_vec();
        assert_eq!(
            tail,
            [
                ("key2999", s("value 2999")),
                ("key7", s("again")),
                ("key0", s("last"))
            ]
        );
        assert_eq!(kv(&fm)[0], ("key0", s("value 0")));
        assert_eq!(kv(&fm)[7], ("key7", s("value 7")));
    }

    #[test]
    fn nested_list_items_take_the_parser_items() {
        let fm = parse("l:\n  - a\n  - - b\n    - c\n", FmKind::Yaml);
        assert_eq!(kv(&fm), [("l", l(&["a", "b, c"]))]);
        let fm = parse(
            "resources:\n- src: a.jpg\n  title: A\n- src: b.jpg\n",
            FmKind::Yaml,
        );
        assert_eq!(kv(&fm), [("resources", l(&["{…}", "{…}"]))]);
        // One item, so the counts agree: the nesting alone decides.
        let fm = parse("r:\n- src: a.jpg\n  title: A\n", FmKind::Yaml);
        assert_eq!(kv(&fm), [("r", l(&["{…}"]))]);
        // A nested flow list: the scan splits it into more items.
        let fm = parse("l: [a, [b, c]]\n", FmKind::Yaml);
        assert_eq!(kv(&fm), [("l", l(&["a", "b, c"]))]);
        // Same items: the scan's text still wins.
        let fm = parse("l:\n  - '01'\n  - 1.10\n  - \"a: b\"\n", FmKind::Yaml);
        assert_eq!(kv(&fm), [("l", l(&["01", "1.10", "a: b"]))]);
    }

    #[test]
    fn block_scalar_list_items_are_their_text() {
        for h in ["|", ">", "|-"] {
            let one = format!("l:\n  - {h}\n    just text\n");
            assert_eq!(
                kv(&parse(&one, FmKind::Yaml)),
                [("l", l(&["just text"]))],
                "{h}"
            );
            let two = format!("l:\n  - {h}\n    a: b\n  - c\nz: 1\n");
            let fm = parse(&two, FmKind::Yaml);
            assert_eq!(kv(&fm), [("l", l(&["a: b", "c"])), ("z", s("1"))], "{h}");
            // Scan only (a tab elsewhere makes the YAML invalid).
            let fm = parse(&format!("{two}\tbad\n"), FmKind::Yaml);
            assert!(fm.error.is_some());
            assert_eq!(kv(&fm)[0], ("l", l(&["a: b", "c"])), "{h}");
        }
        // Compact list at the key's indentation; a block item ends at the
        // next item even when the text was two lines.
        let fm = parse("l:\n- |\n  x\n  y\n- z\n", FmKind::Yaml);
        assert_eq!(kv(&fm), [("l", l(&["x y", "z"]))]);
        let fm = parse("l:\n- |\n  x\n  y\n- z\n\tbad\n", FmKind::Yaml);
        assert_eq!(kv(&fm)[0], ("l", l(&["x y", "z"])));
    }

    #[test]
    fn body_strips_the_delimiter_lines() {
        let src = "---\na: 1\n---\n\n# H\n";
        let r = 0..src.find("---\n\n").unwrap() + 3;
        assert_eq!(&src[body(src, &r)], "a: 1");
        let src = "---\n---\n";
        assert_eq!(body(src, &(0..7)), 4..4);
    }

    fn collisions(src: &str) -> Vec<(usize, String, &'static str)> {
        let doc = crate::parse(src, crate::model::Dialect::Markdown);
        doc.frontmatter().expect("frontmatter").key_collisions()
    }

    #[test]
    fn key_collisions_are_losers_with_a_different_spelling() {
        let c = collisions("---\nTitle: A\ntitle: B\n---\n");
        assert_eq!(c, [(0, "title".to_string(), "title")]);
        let c = collisions("---\ntitle: A\nlinkTitle: B\ntags: [a]\nTags: [b]\n---\n");
        assert_eq!(
            c,
            [(1, "title".into(), "title"), (3, "tags".into(), "tags")]
        );
        // Exact duplicates, dates, placeholders and single keys: none.
        assert!(collisions("---\ntitle: A\ntitle: B\n---\n").is_empty());
        assert!(collisions("---\ndate: 1\nDate: 2\n---\n").is_empty());
        assert!(collisions("---\ntitle: A\nTitle: TBD\n---\n").is_empty());
        assert!(collisions("---\nTitle: A\n---\n").is_empty());
        // The loser's index is its entry's, whatever its spelling shares.
        let c = collisions("---\nTitle: TBD\nTitle: A\ntitle: B\n---\n");
        assert_eq!(c, [(1, "title".into(), "title")]);
    }

    #[test]
    fn org_filetags_and_title_map_to_standard_keys() {
        let fm = Frontmatter::from_entries(
            FrontmatterFormat::OrgKeywords,
            0..0,
            vec![
                ("title".into(), Value::Str("T".into())),
                ("filetags".into(), Value::Str(":a:b:".into())),
            ],
            None,
        );
        assert_eq!(fm.title(), Some("T"));
        assert_eq!(fm.tags(), ["a", "b"]);
    }

    /// A parsed document keeps no fields: they are built on first use,
    /// exact (no spare capacity), and the same on every call.
    #[test]
    fn fields_are_built_on_first_use() {
        use crate::model::Dialect;
        let header = |n: usize, sep: &str| -> String {
            (0..n)
                .map(|i| format!("k{i}{sep} v{i}\n"))
                .collect::<String>()
                + "\nbody\n"
        };
        for n in [1, 3, 5] {
            for (src, format) in [
                (header(n, "::"), FrontmatterFormat::Logseq),
                (header(n, ":"), FrontmatterFormat::MultiMarkdown),
                (
                    format!("---\n{}---\n", header(n, ":")),
                    FrontmatterFormat::Yaml,
                ),
            ] {
                let doc = crate::parse(&src, Dialect::Markdown);
                assert_eq!(doc.frontmatter().map(|f| f.format), Some(format), "{src:?}");
                assert!(doc.frontmatter_fields.get().is_none(), "{src:?}");
                let fields = doc.frontmatter_fields();
                assert_eq!(fields.len(), n, "{src:?}");
                assert!(fields.iter().all(|f| f.key.capacity() == f.key.len()));
                assert!(std::ptr::eq(fields, doc.frontmatter_fields()));
                assert_eq!(doc, crate::parse(&src, Dialect::Markdown));
            }
        }
        let doc = crate::parse("no header\n", Dialect::Markdown);
        assert!(doc.frontmatter_fields().is_empty());
    }

    /// 10,000 notes each hold one; fields no longer live in it.
    #[test]
    fn frontmatter_size() {
        assert!(
            size_of::<Frontmatter>() <= 88,
            "{}",
            size_of::<Frontmatter>()
        );
    }

    #[test]
    fn deep_nesting_does_not_reach_the_parser() {
        let src = format!("a: {}\n", "[".repeat(10_000));
        let fm = parse(&src, FmKind::Yaml);
        assert!(fm.error.is_some());
        let src: String = (0..500)
            .map(|i| format!("{}k{i}:\n", " ".repeat(i)))
            .collect();
        let fm = parse(&src, FmKind::Yaml);
        assert_eq!(
            fm.error.as_deref(),
            Some("frontmatter nesting too deep to parse")
        );
    }
}
