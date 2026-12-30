//! The request handlers: goto, references, hover, symbols, document links,
//! completion, rename, folding ranges, code lenses and the extract-note code action
//! (docs/specs/library.md §3.6). Each works on one document's
//! current text (the overlay wins) and returns LSP types; the server
//! serializes them.

use std::collections::{BTreeSet, HashMap};
use std::ops::Range;
use std::path::{Path, PathBuf};

use lsp_types::{
    CodeAction, CodeActionKind, CodeLens, Command, CompletionItem, CompletionItemKind,
    CompletionList, CompletionTextEdit, CreateFile, CreateFileOptions, DocumentChangeOperation,
    DocumentChanges, DocumentHighlight, DocumentHighlightKind, DocumentLink, DocumentSymbol,
    FoldingRange, FoldingRangeKind, Hover, HoverContents, InlayHint, InlayHintLabel, Location,
    MarkupContent, MarkupKind, OneOf, OptionalVersionedTextDocumentIdentifier, Position,
    PrepareRenameResponse, RenameFile, ResourceOp, SymbolInformation, SymbolKind, TextDocumentEdit,
};
use mdroots::syntax::{Heading, LineIndex, PositionEncoding};
use mdroots::{
    Cancel, ErrorKind, FileSystem, FixKind, LinkStatus, Workspace, markdown_destination,
};

use serde_json::{Value, json};

use crate::diagnostics::{self, Setting};
use crate::{position, uri};

/// Notes offered after `[[` (and the cap on `](` paths).
const NOTE_LIMIT: usize = 50;
/// Notes returned by `workspace/symbol`.
pub(crate) const SYMBOL_LIMIT: usize = 100;
/// Titles listed when hovering a tag.
const TAG_HOVER_NOTES: usize = 10;
/// Lines of a note shown on hover.
const PREVIEW_LINES: usize = 10;

/// Why a request failed.
pub(crate) enum Fail {
    Lib(mdroots::Error),
    /// Bad arguments from the client (`InvalidParams`).
    Params(String),
    /// A well-formed request the server cannot serve (`RequestFailed`).
    Failed(String),
}

impl From<mdroots::Error> for Fail {
    fn from(e: mdroots::Error) -> Fail {
        Fail::Lib(e)
    }
}

/// One document a request is about.
pub(crate) struct Ctx<'a> {
    pub ws: &'a Workspace,
    pub path: PathBuf,
    pub text: String,
    pub index: LineIndex,
    pub enc: PositionEncoding,
}

impl<'a> Ctx<'a> {
    /// `None` when the note is not indexed in `ws`. `path` is made
    /// canonical, as the workspace's paths are.
    pub(crate) fn new(ws: &'a Workspace, path: PathBuf, enc: PositionEncoding) -> Option<Ctx<'a>> {
        let text = ws.text(&path).ok()?;
        let path = std::fs::canonicalize(&path).unwrap_or(path);
        Some(Ctx {
            ws,
            index: LineIndex::new(&text),
            path,
            text,
            enc,
        })
    }

    pub(crate) fn offset(&self, pos: Position) -> usize {
        position::offset(&self.index, &self.text, pos, self.enc)
    }

    fn range(&self, r: Range<usize>) -> lsp_types::Range {
        position::range(&self.index, &self.text, r, self.enc)
    }

    /// 0-based line of byte `off`.
    fn line(&self, off: usize) -> u32 {
        self.index
            .line_col(&self.text, off, PositionEncoding::Utf8)
            .0
    }

    /// 0-based line of the last byte before `end` (`end` itself when 0).
    fn last_line(&self, end: usize) -> u32 {
        self.line(end.saturating_sub(1))
    }
}

/// Texts and line indexes of the files locations point into, read once
/// each.
struct Texts<'a> {
    ws: &'a Workspace,
    enc: PositionEncoding,
    seen: HashMap<PathBuf, Option<(String, LineIndex)>>,
}

impl<'a> Texts<'a> {
    fn new(ws: &'a Workspace, enc: PositionEncoding) -> Texts<'a> {
        Texts {
            ws,
            enc,
            seen: HashMap::new(),
        }
    }

    /// `r` in `path` as an LSP range; the file's start when it is not an
    /// indexed note.
    fn range(&mut self, path: &Path, r: Range<usize>) -> lsp_types::Range {
        let ws = self.ws;
        let idx = self.seen.entry(path.to_path_buf()).or_insert_with(|| {
            ws.text(path).ok().map(|t| {
                let i = LineIndex::new(&t);
                (t, i)
            })
        });
        match idx {
            Some((t, i)) => position::range(i, t, r, self.enc),
            None => lsp_types::Range::default(),
        }
    }
}

fn location(path: &Path, range: lsp_types::Range) -> Option<Location> {
    Some(Location {
        uri: uri::from_path(path)?,
        range,
    })
}

fn at_line(line: u32) -> lsp_types::Range {
    let p = Position { line, character: 0 };
    lsp_types::Range { start: p, end: p }
}

/// `r` without its trailing line break.
fn trim_line(text: &str, r: &Range<usize>) -> Range<usize> {
    let s = text.get(r.clone()).unwrap_or_default();
    r.start..r.start + s.trim_end_matches(['\n', '\r']).len()
}

pub(crate) fn definition(c: &Ctx, pos: Position) -> Result<Vec<Location>, Fail> {
    let Some(g) = c.ws.goto(&c.path, c.offset(pos))? else {
        return Ok(Vec::new());
    };
    let mut texts = Texts::new(c.ws, c.enc);
    let mut out = Vec::new();
    for (i, t) in g.targets.iter().enumerate() {
        let range = match (&g.heading, g.line) {
            (_, Some(n)) => at_line(n.saturating_sub(1)),
            (Some(h), None) if i == 0 => {
                let text = c.ws.text(t).unwrap_or_default();
                texts.range(t, trim_line(&text, h))
            }
            _ => at_line(0),
        };
        out.extend(location(t, range));
    }
    Ok(out)
}

/// Links to `note` as locations; `skip_self` drops links from the note
/// itself and keeps one per (file, line).
fn backlink_locations(c: &Ctx, note: &Path, skip_self: bool) -> Result<Vec<Location>, Fail> {
    let mut texts = Texts::new(c.ws, c.enc);
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for b in c.ws.backlinks(note)? {
        if skip_self && (b.from == note || !seen.insert((b.from.clone(), b.line))) {
            continue;
        }
        let range = texts.range(&b.from, b.range.clone());
        out.extend(location(&b.from, range));
    }
    Ok(out)
}

pub(crate) fn references(c: &Ctx, pos: Position) -> Result<Vec<Location>, Fail> {
    let off = c.offset(pos);
    if let Some((name, _)) = c.ws.tag_at(&c.path, off)? {
        // Every note carrying the tag, at line 0.
        return Ok(c
            .ws
            .notes_with_tag(&name)
            .iter()
            .filter_map(|n| location(&n.path, at_line(0)))
            .collect());
    }
    let on_link =
        c.ws.document_links(&c.path)?
            .iter()
            .any(|l| l.range.contains(&off));
    let note = match c.ws.goto(&c.path, off)? {
        Some(g) => g.targets[0].clone(),
        // A link without a target (broken, external) has no references.
        None if on_link => return Ok(Vec::new()),
        None => c.path.clone(),
    };
    backlink_locations(c, &note, false)
}

/// `mdroots.backlinks`: links to the current note from other notes.
pub(crate) fn backlinks(c: &Ctx) -> Result<Vec<Location>, Fail> {
    backlink_locations(c, &c.path, true)
}

/// `mdroots.anchorLinks`: links from other notes to the heading of this
/// note whose slug is `slug`.
pub(crate) fn anchor_links(c: &Ctx, slug: &str) -> Result<Vec<Location>, Fail> {
    let Some(i) = c.ws.outline(&c.path)?.iter().position(|h| &*h.slug == slug) else {
        return Ok(Vec::new());
    };
    let mut texts = Texts::new(c.ws, c.enc);
    let mut out = Vec::new();
    for b in c.ws.heading_backlinks(&c.path, i)? {
        let range = texts.range(&b.from, b.range.clone());
        out.extend(location(&b.from, range));
    }
    Ok(out)
}

/// Locations of notes, `(path, 0-based line, message)` each, as the
/// `mdroots.*` list commands answer them: `[{uri, range, message?}]` in
/// input order (the client must not re-sort). An item whose path has no
/// `file:` URI is left out.
pub(crate) fn note_locations(
    items: impl IntoIterator<Item = (PathBuf, u32, Option<String>)>,
) -> Value {
    Value::Array(
        items
            .into_iter()
            .filter_map(|(path, line, message)| {
                let mut v = json!({ "uri": uri::from_path(&path)?, "range": at_line(line) });
                if let Some(m) = message {
                    v["message"] = Value::String(m);
                }
                Some(v)
            })
            .collect(),
    )
}

/// A link-graph command's library error: the client shows it and the
/// request fails.
pub(crate) fn graph_fail(e: mdroots::Error) -> Fail {
    match e.kind() {
        ErrorKind::Cancelled => Fail::Lib(e),
        _ => Fail::Failed(e.message().to_owned()),
    }
}

/// `mdroots.orphans`: notes nothing links to, by path.
pub(crate) fn orphans(c: &Ctx) -> Result<Value, Fail> {
    let v = c.ws.orphans().map_err(graph_fail)?;
    Ok(note_locations(v.into_iter().map(|n| (n.path, 0, None))))
}

/// `mdroots.missingBacklinks`: one entry per `from → to` where `to` does
/// not link back.
pub(crate) fn missing_backlinks(c: &Ctx) -> Result<Value, Fail> {
    let root = c.ws.root().path;
    let v = c.ws.missing_backlinks().map_err(graph_fail)?;
    Ok(note_locations(v.into_iter().map(|(from, to)| {
        let to = to.strip_prefix(&root).unwrap_or(&to);
        let msg = format!("→ {}", to.to_string_lossy().replace('\\', "/"));
        (from, 0, Some(msg))
    })))
}

/// `mdroots.related`: notes two links away, most intermediaries first.
pub(crate) fn related(c: &Ctx) -> Result<Value, Fail> {
    let v = c.ws.related(&c.path).map_err(graph_fail)?;
    Ok(note_locations(
        v.into_iter()
            .map(|(n, k)| (n.path, 0, Some(format!("{k} via")))),
    ))
}

/// `mdroots.search`: full-text hits at their line, the snippet as message.
pub(crate) fn search(c: &Ctx, query: &str, limit: usize, cancel: &Cancel) -> Result<Value, Fail> {
    let v = c.ws.full_text(query, limit, cancel)?;
    Ok(note_locations(
        v.into_iter().map(|h| (h.path, h.line, Some(h.snippet))),
    ))
}

/// `mdroots.tags`: `[{name, count}]`.
pub(crate) fn tags(c: &Ctx) -> Value {
    Value::Array(
        c.ws.tags()
            .into_iter()
            .map(|(name, count)| json!({ "name": name, "count": count }))
            .collect(),
    )
}

/// `mdroots.linkTo`: the link text to `target` written in this note.
pub(crate) fn link_to(c: &Ctx, target: &Path, label: Option<&str>) -> Result<Value, Fail> {
    Ok(Value::String(c.ws.link_to(&c.path, target, label)?))
}

/// One range per heading section (to the line before the next heading of
/// the same or a higher level, or the end), then the frontmatter block as
/// a region; ranges of one line are left out. Lines only, so the encoding
/// does not matter.
pub(crate) fn folding_ranges(c: &Ctx) -> Result<Vec<FoldingRange>, Fail> {
    let hs = c.ws.outline(&c.path)?;
    let fold = |start: u32, end: u32, kind: Option<FoldingRangeKind>| {
        (end > start).then_some(FoldingRange {
            start_line: start,
            end_line: end,
            kind,
            ..Default::default()
        })
    };
    let mut out = Vec::new();
    for (i, h) in hs.iter().enumerate() {
        let end = hs[i + 1..]
            .iter()
            .find(|n| n.level <= h.level)
            .map_or(c.text.len(), |n| n.range.start);
        out.extend(fold(c.line(h.range.start), c.last_line(end), None));
    }
    if let Some(r) = c.ws.frontmatter_range(&c.path)? {
        let (start, end) = (c.line(r.start), c.last_line(r.end));
        out.extend(fold(start, end, Some(FoldingRangeKind::Region)));
    }
    Ok(out)
}

/// `n` with `one` or `many`: "1 link", "2 links".
fn count(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// Resolved lenses: "N backlinks" on the title (the first level-1
/// heading, else line 0), running `mdroots.backlinks`; "N links" on every
/// other heading links name by anchor, running `mdroots.anchorLinks`.
/// None for a count of 0.
pub(crate) fn code_lenses(c: &Ctx) -> Result<Vec<CodeLens>, Fail> {
    let Some(uri) = uri::from_path(&c.path) else {
        return Ok(Vec::new());
    };
    let hs = c.ws.outline(&c.path)?;
    let title = hs.iter().position(|h| h.level == 1);
    let lens = |line: u32, title: String, command: &str, arg: serde_json::Value| CodeLens {
        range: at_line(line),
        command: Some(Command {
            title,
            command: command.to_owned(),
            arguments: Some(vec![serde_json::json!(uri.as_str()), arg]),
        }),
        data: None,
    };
    let mut out = Vec::new();
    let n = backlinks(c)?.len();
    if n > 0 {
        let line = title.map_or(0, |i| c.line(hs[i].range.start));
        let pos = Position { line, character: 0 };
        let t = count(n, "backlink", "backlinks");
        out.push(lens(line, t, "mdroots.backlinks", serde_json::json!(pos)));
    }
    for (i, n) in c.ws.anchor_backlinks(&c.path)? {
        let Some(h) = hs.get(i).filter(|_| Some(i) != title) else {
            continue;
        };
        let t = count(n, "link", "links");
        let line = c.line(h.range.start);
        out.push(lens(
            line,
            t,
            "mdroots.anchorLinks",
            serde_json::json!(h.slug),
        ));
    }
    Ok(out)
}

pub(crate) fn hover(c: &Ctx, pos: Position) -> Result<Option<Hover>, Fail> {
    let off = c.offset(pos);
    if let Some((name, range)) = c.ws.tag_at(&c.path, off)? {
        let notes = c.ws.notes_with_tag(&name);
        let mut value = format!("**#{name}**: {}", count(notes.len(), "note", "notes"));
        for n in notes.iter().take(TAG_HOVER_NOTES) {
            value.push_str(&format!("\n- {}", n.title));
        }
        return Ok(Some(Hover {
            contents: HoverContents::Markup(MarkupContent {
                kind: MarkupKind::Markdown,
                value,
            }),
            range: Some(c.range(range)),
        }));
    }
    let Some(link) =
        c.ws.document_links(&c.path)?
            .into_iter()
            .find(|l| l.range.contains(&off))
    else {
        return Ok(None);
    };
    let value = match c.ws.goto(&c.path, off)? {
        Some(g) => match c.ws.preview(&g.targets[0], PREVIEW_LINES) {
            Ok(p) => format!("**{}**\n\n{}", p.title, p.excerpt),
            Err(_) => format!("`{}`", g.targets[0].display()),
        },
        None if link.status == LinkStatus::Broken => "broken link".to_owned(),
        None => return Ok(None),
    };
    Ok(Some(Hover {
        contents: HoverContents::Markup(MarkupContent {
            kind: MarkupKind::Markdown,
            value,
        }),
        range: Some(c.range(link.range)),
    }))
}

/// `textDocument/documentHighlight`: the links of this note going where
/// the one under the cursor goes; on a heading, the in-note links to it.
pub(crate) fn document_highlights(c: &Ctx, pos: Position) -> Result<Vec<DocumentHighlight>, Fail> {
    Ok(c.ws
        .same_target_links(&c.path, c.offset(pos))?
        .into_iter()
        .map(|r| DocumentHighlight {
            range: c.range(r),
            kind: Some(DocumentHighlightKind::TEXT),
        })
        .collect())
}

/// `textDocument/inlayHint`: ` <title>` after the links `link_titles`
/// names in `range`.
pub(crate) fn inlay_hints(c: &Ctx, range: Range<usize>) -> Result<Vec<InlayHint>, Fail> {
    Ok(c.ws
        .link_titles(&c.path, range)?
        .into_iter()
        .map(|(end, title)| InlayHint {
            position: c.range(end..end).start,
            label: InlayHintLabel::String(format!(" {title}")),
            kind: None,
            text_edits: None,
            tooltip: None,
            padding_left: Some(true),
            padding_right: None,
            data: None,
        })
        .collect())
}

/// One link per link of the note with a target path (resolved,
/// ambiguous: the best target, unindexed): its whole range, and the
/// target's `file:` URI with `#anchor` as written, or `#L<line>` for a code
/// mention with a line (the [VS Code](https://code.visualstudio.com)
/// convention). Broken links (diagnostics report them) and external URLs
/// have no target path, so no link.
pub(crate) fn document_links(c: &Ctx, cancel: &Cancel) -> Result<Vec<DocumentLink>, Fail> {
    let mut out = Vec::new();
    for l in c.ws.document_links(&c.path)? {
        cancel.check()?;
        let Some(t) = &l.target else { continue };
        let fragment = match l.line {
            Some(n) => Some(format!("L{n}")),
            None => l.anchor.clone(),
        };
        let Some(target) = uri::with_fragment(t, fragment.as_deref()) else {
            continue;
        };
        out.push(DocumentLink {
            range: c.range(l.range),
            target: Some(target),
            tooltip: None,
            data: None,
        });
    }
    Ok(out)
}

/// Headings nested by level; a heading's range runs to the next heading
/// of the same or a higher level, or the end of the text.
pub(crate) fn document_symbols(c: &Ctx) -> Result<Vec<DocumentSymbol>, Fail> {
    let hs = c.ws.outline(&c.path)?;
    let mut i = 0;
    Ok(nest(c, &hs, &mut i, 0))
}

/// Symbols for `hs[*i..]` while their level is deeper than `parent`.
fn nest(c: &Ctx, hs: &[Heading], i: &mut usize, parent: u8) -> Vec<DocumentSymbol> {
    let mut out = Vec::new();
    while let Some(h) = hs.get(*i) {
        if h.level <= parent {
            break;
        }
        *i += 1;
        let end = hs[*i..]
            .iter()
            .find(|n| n.level <= h.level)
            .map_or(c.text.len(), |n| n.range.start);
        let children = nest(c, hs, i, h.level);
        let name = match h.text.trim().is_empty() {
            true => "#".repeat(h.level as usize),
            false => h.text.to_string(),
        };
        #[allow(deprecated)] // `deprecated` is a required field in lsp-types 0.97
        out.push(DocumentSymbol {
            name,
            detail: None,
            kind: SymbolKind::STRING,
            tags: None,
            deprecated: None,
            range: c.range(h.range.start..end),
            selection_range: c.range(trim_line(&c.text, &h.range)),
            children: (!children.is_empty()).then_some(children),
        });
    }
    out
}

/// Notes matching `query` in every open workspace, as file symbols.
pub(crate) fn workspace_symbols(wss: &[Workspace], query: &str) -> Vec<SymbolInformation> {
    let mut out = Vec::new();
    for ws in wss {
        let remaining = SYMBOL_LIMIT.saturating_sub(out.len());
        if remaining == 0 {
            break;
        }
        for (path, title) in ws.search_note_titles(query, remaining) {
            let Some(uri) = uri::from_path(&path) else {
                continue;
            };
            #[allow(deprecated)] // `deprecated` is a required field in lsp-types 0.97
            out.push(SymbolInformation {
                name: title,
                kind: SymbolKind::FILE,
                tags: None,
                deprecated: None,
                location: Location {
                    uri,
                    range: at_line(0),
                },
                container_name: None,
            });
        }
    }
    out.truncate(SYMBOL_LIMIT);
    out
}

/// What the text before the cursor asks to complete.
#[derive(Debug, PartialEq)]
enum Want<'a> {
    /// `[[typed`: notes.
    Notes(&'a str),
    /// `[[note#typed` (`note` empty: this note): headings.
    Headings(&'a str),
    /// `](typed`: relative paths.
    Paths,
    /// `#typed` after a blank: tags.
    Tags,
    Nothing,
}

/// The completion context of `line` (the text from line start to cursor)
/// and the byte offset in `line` where the typed part starts.
fn want(line: &str) -> (Want<'_>, usize) {
    if let Some(open) = line.rfind("[[") {
        let inner = &line[open + 2..];
        if !inner.contains("]]") {
            if inner.contains('|') {
                return (Want::Nothing, line.len());
            }
            return match inner.find('#') {
                Some(h) => (Want::Headings(&inner[..h]), open + 2 + h + 1),
                None => (Want::Notes(inner), open + 2),
            };
        }
    }
    if let Some(open) = line.rfind("](") {
        let inner = &line[open + 2..];
        if !inner.contains([')', ' ', '#']) {
            return (Want::Paths, open + 2);
        }
    }
    let typed = line
        .char_indices()
        .rev()
        .take_while(|(_, c)| c.is_alphanumeric() || matches!(c, '_' | '-' | '/'))
        .last()
        .map_or(line.len(), |(i, _)| i);
    if let Some(before) = line[..typed].strip_suffix('#') {
        // A `#` first on the line starts a heading (spec §3.6): no popup.
        // Same tag-start rule as the parser: after whitespace or `(`.
        let tag_pos =
            before.ends_with(|c: char| c.is_whitespace() || c == '(') && !before.trim().is_empty();
        if tag_pos {
            return (Want::Tags, typed);
        }
    }
    (Want::Nothing, line.len())
}

pub(crate) fn completion(c: &Ctx, pos: Position) -> Result<CompletionList, Fail> {
    let off = c.offset(pos);
    let line_start = c.text[..off].rfind('\n').map_or(0, |i| i + 1);
    let line = &c.text[line_start..off];
    let (w, at) = want(line);
    let edit_range = c.range(line_start + at..off);
    let item = |label: String, new_text: String, kind, detail: Option<String>| CompletionItem {
        label,
        kind: Some(kind),
        detail,
        text_edit: Some(CompletionTextEdit::Edit(lsp_types::TextEdit {
            range: edit_range,
            new_text,
        })),
        ..Default::default()
    };
    let mut incomplete = false;
    let items = match w {
        Want::Notes(typed) => {
            // The stem, or a path when the stem is shared or would resolve
            // to another note from here: what link_to writes.
            match c.ws.search_wiki_targets(&c.path, typed, NOTE_LIMIT) {
                Ok(notes) => {
                    incomplete = notes.len() == NOTE_LIMIT;
                    notes
                        .into_iter()
                        .map(|(path, title, text)| {
                            item(
                                file_stem(&path),
                                text,
                                CompletionItemKind::FILE,
                                Some(title),
                            )
                        })
                        .collect()
                }
                Err(_) => {
                    let notes = c.ws.search_note_titles(typed, NOTE_LIMIT);
                    incomplete = notes.len() == NOTE_LIMIT;
                    notes
                        .into_iter()
                        .map(|(path, title)| {
                            let stem = file_stem(&path);
                            item(stem.clone(), stem, CompletionItemKind::FILE, Some(title))
                        })
                        .collect()
                }
            }
        }
        Want::Headings(note) => {
            let target = match note.trim().is_empty() {
                true => Some(c.path.clone()),
                false => {
                    c.ws.resolve(&c.path, &format!("[[{note}]]"))
                        .ok()
                        .and_then(|r| r.targets.into_iter().next())
                }
            };
            let hs = match target {
                Some(t) => c.ws.outline(&t).unwrap_or_default(),
                None => Vec::new(),
            };
            // The first H1 is the note's title, not a section.
            let title = hs.iter().position(|h| h.level == 1);
            hs.into_iter()
                .enumerate()
                .filter(|(i, _)| Some(*i) != title)
                .map(|(_, h)| {
                    let t = h.text.into_string();
                    item(t.clone(), t, CompletionItemKind::REFERENCE, None)
                })
                .collect()
        }
        Want::Paths => {
            let (paths, has_more) =
                c.ws.complete_relative_paths(&c.path, &line[at..], NOTE_LIMIT)?;
            incomplete = has_more;
            // The label is the path; the inserted destination is encoded.
            paths
                .into_iter()
                .map(|(p, title)| {
                    let dest = markdown_destination(&p);
                    item(p, dest, CompletionItemKind::FILE, Some(title))
                })
                .collect()
        }
        // The partial tag being typed is a tag of the overlay too: drop it
        // when this note is its only carrier. Tags group case-insensitively
        // (one label per tag), so compare lowercase.
        Want::Tags => {
            let typed = line[at..].to_lowercase();
            c.ws.tags()
                .into_iter()
                .filter(|(t, n)| !(*n == 1 && t.to_lowercase() == typed))
                .map(|(t, n)| {
                    let detail = format!("{n} note{}", if n == 1 { "" } else { "s" });
                    item(t.clone(), t, CompletionItemKind::KEYWORD, Some(detail))
                })
                .collect()
        }
        Want::Nothing => Vec::new(),
    };
    Ok(CompletionList {
        is_incomplete: incomplete,
        items,
    })
}

fn file_stem(p: &Path) -> String {
    p.file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// The note a rename at `pos` renames and the range it covers: a link to
/// another (or this) indexed note, or this note's first level-1 heading.
fn rename_target(c: &Ctx, pos: Position) -> Result<Option<(PathBuf, Range<usize>)>, Fail> {
    let off = c.offset(pos);
    if let Some(link) =
        c.ws.document_links(&c.path)?
            .into_iter()
            .find(|l| l.range.contains(&off))
    {
        let Some(g) = c.ws.goto(&c.path, off)? else {
            return Ok(None);
        };
        let t = g.targets[0].clone();
        // An in-document anchor names a heading, not the note.
        if (t == c.path && g.heading.is_some()) || c.ws.text(&t).is_err() {
            return Ok(None);
        }
        return Ok(Some((t, link.range)));
    }
    let h1 = c.ws.outline(&c.path)?.into_iter().find(|h| h.level == 1);
    Ok(h1.and_then(|h| {
        let r = trim_line(&c.text, &h.range);
        (r.start <= off && off <= r.end).then(|| (c.path.clone(), r))
    }))
}

pub(crate) fn prepare_rename(
    c: &Ctx,
    pos: Position,
) -> Result<Option<PrepareRenameResponse>, Fail> {
    Ok(
        rename_target(c, pos)?.map(|(t, r)| PrepareRenameResponse::RangeWithPlaceholder {
            range: c.range(r),
            placeholder: file_stem(&t),
        }),
    )
}

pub(crate) fn rename(
    c: &Ctx,
    pos: Position,
    new_name: &str,
    cancel: &Cancel,
) -> Result<Option<lsp_types::WorkspaceEdit>, Fail> {
    let bad = new_name.trim().is_empty()
        || new_name.contains(['/', '\\'])
        || new_name
            .rsplit_once('.')
            .is_some_and(|(s, e)| !s.is_empty() && !e.is_empty());
    if bad {
        return Err(Fail::Params(format!(
            "new name must be a file stem without directory or extension: {new_name:?}"
        )));
    }
    let Some((old, _)) = rename_target(c, pos)? else {
        return Ok(None);
    };
    let mut name = new_name.to_owned();
    if let Some(ext) = old.extension() {
        name.push('.');
        name.push_str(&ext.to_string_lossy());
    }
    let new = old.with_file_name(name);
    rename_file(c.ws, &old, &new, c.enc, cancel).map(Some)
}

/// The LSP edit renaming `old` to `new`: a text edit per linking file
/// (unversioned), then the file rename.
pub(crate) fn rename_file(
    ws: &Workspace,
    old: &Path,
    new: &Path,
    enc: PositionEncoding,
    cancel: &Cancel,
) -> Result<lsp_types::WorkspaceEdit, Fail> {
    let e = ws.rename_note(old, new, cancel)?;
    lsp_edit(ws, enc, &e)
        .ok_or_else(|| Fail::Failed("a path in the edit is not a valid file URI".to_owned()))
}

/// `e` as an LSP `WorkspaceEdit` of `documentChanges`, in the library's
/// order: per created file a `CreateFile` (`overwrite: false`,
/// `ignoreIfExists: false`) and a `TextDocumentEdit` inserting its content,
/// then a `TextDocumentEdit` per edited file (unversioned; ranges from the
/// text `ws` holds), then the `RenameFile`. `None` when a path has no URI.
pub(crate) fn lsp_edit(
    ws: &Workspace,
    enc: PositionEncoding,
    e: &mdroots::WorkspaceEdit,
) -> Option<lsp_types::WorkspaceEdit> {
    lsp_edit_with(&mut Texts::new(ws, enc), e)
}

fn lsp_edit_with(
    texts: &mut Texts<'_>,
    e: &mdroots::WorkspaceEdit,
) -> Option<lsp_types::WorkspaceEdit> {
    let mut ops = Vec::new();
    let unversioned = |uri| OptionalVersionedTextDocumentIdentifier { uri, version: None };
    for (path, content) in &e.create {
        let uri = uri::from_path(path)?;
        ops.push(DocumentChangeOperation::Op(ResourceOp::Create(
            CreateFile {
                uri: uri.clone(),
                options: Some(CreateFileOptions {
                    overwrite: Some(false),
                    ignore_if_exists: Some(false),
                }),
                annotation_id: None,
            },
        )));
        ops.push(DocumentChangeOperation::Edit(TextDocumentEdit {
            text_document: unversioned(uri),
            edits: vec![OneOf::Left(lsp_types::TextEdit {
                range: lsp_types::Range::default(),
                new_text: content.clone(),
            })],
        }));
    }
    for (path, edits) in &e.edits {
        let uri = uri::from_path(path)?;
        let edits = edits
            .iter()
            .map(|t| {
                OneOf::Left(lsp_types::TextEdit {
                    range: texts.range(path, t.range.clone()),
                    new_text: t.new_text.clone(),
                })
            })
            .collect();
        ops.push(DocumentChangeOperation::Edit(TextDocumentEdit {
            text_document: unversioned(uri),
            edits,
        }));
    }
    if let Some((from, to)) = &e.rename {
        ops.push(DocumentChangeOperation::Op(ResourceOp::Rename(
            RenameFile {
                old_uri: uri::from_path(from)?,
                new_uri: uri::from_path(to)?,
                options: None,
                annotation_id: None,
            },
        )));
    }
    Some(lsp_types::WorkspaceEdit {
        document_changes: Some(DocumentChanges::Operations(ops)),
        ..Default::default()
    })
}

/// `path` made canonical through `fs` as far as it exists: the longest
/// existing ancestor canonicalized, the rest appended (a rename's new path
/// does not exist yet).
fn canonical(fs: &dyn FileSystem, path: &Path) -> PathBuf {
    let mut rest = Vec::new();
    let mut cur = path;
    loop {
        if fs.stat(cur).is_ok()
            && let Ok(c) = fs.canonicalize(cur)
        {
            return rest.iter().rev().fold(c, |p, n| p.join(n));
        }
        match (cur.parent(), cur.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name);
                cur = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
}

/// `workspace/willRenameFiles`: the link edits for the moves `files`
/// (`(old, new)` paths, not yet moved). Each open workspace in `wss` whose
/// root contains an old path, or, for a folder, lies under it, gets that
/// pair; one `Workspace::rename_notes` call per workspace plans its pairs
/// together (a pair that lands outside its root is skipped by the library).
/// Never opens a root. `None` when no edit results; no `RenameFile` ops.
pub(crate) fn will_rename_files(
    wss: &[Workspace],
    files: &[(PathBuf, PathBuf)],
    enc: PositionEncoding,
    cancel: &Cancel,
) -> Result<Option<lsp_types::WorkspaceEdit>, Fail> {
    let mut ops = Vec::new();
    for ws in wss {
        let root = ws.root().path;
        let fs = ws.fs();
        let pairs: Vec<(PathBuf, PathBuf)> = files
            .iter()
            .filter_map(|(o, n)| {
                let old = canonical(fs, o);
                let dir = fs.stat(&old).is_ok_and(|m| m.is_dir);
                (old.starts_with(&root) || (dir && root.starts_with(&old)))
                    .then(|| (old, canonical(fs, n)))
            })
            .collect();
        if pairs.is_empty() {
            continue;
        }
        let e = ws.rename_notes(&pairs, cancel)?;
        if let Some(we) = lsp_edit(ws, enc, &e)
            && let Some(DocumentChanges::Operations(o)) = we.document_changes
        {
            ops.extend(o);
        }
    }
    Ok((!ops.is_empty()).then(|| lsp_types::WorkspaceEdit {
        document_changes: Some(DocumentChanges::Operations(ops)),
        ..Default::default()
    }))
}

/// The code action kind of extract-note.
pub(crate) const EXTRACT_KIND: CodeActionKind = CodeActionKind::new("refactor.extract.note");
/// The code action kind of a link conversion.
pub(crate) const CONVERT_KIND: CodeActionKind = CodeActionKind::new("refactor.rewrite.link");
/// The code action kind of a link selection.
pub(crate) const SELECTION_KIND: CodeActionKind =
    CodeActionKind::new("refactor.rewrite.linkSelection");

/// Whether a client asking for `only` (`context.only`; `None` for any
/// kind) wants `kind`: it equals an entry or starts with `<entry>.`.
pub(crate) fn wants(only: Option<&[String]>, kind: &CodeActionKind) -> bool {
    only.is_none_or(|only| {
        only.iter()
            .any(|k| kind.as_str() == k || kind.as_str().starts_with(&format!("{k}.")))
    })
}

/// `textDocument/codeAction`: the actions for `range` in a note, fixes
/// first, in library order (`Workspace::fixes`; an empty range is the
/// cursor), then extract note (non-empty selection only, see
/// `Workspace::extract_note`). Nothing is written here. A quick fix always
/// carries its diagnostic, severity from `setting` (also when `setting`
/// turns publishing off). The extract-note name is checked against the disk
/// on every request, because [Neovim](https://neovim.io) truncates an
/// existing file when it applies a `CreateFile`, whatever its options say.
pub(crate) fn code_actions(
    c: &Ctx,
    range: lsp_types::Range,
    only: Option<&[String]>,
    setting: Setting,
    cancel: &Cancel,
) -> Result<Vec<CodeAction>, Fail> {
    let (start, end) = (c.offset(range.start), c.offset(range.end));
    let (start, end) = (start.min(end), start.max(end));
    let mut out = Vec::new();
    let fixes = [CodeActionKind::QUICKFIX, CONVERT_KIND, SELECTION_KIND]
        .iter()
        .any(|k| wants(only, k));
    if fixes {
        let root = c.ws.root().path;
        let mut texts = Texts::new(c.ws, c.enc);
        for f in c.ws.fixes(&c.path, start..end, cancel)? {
            let (kind, diagnostics) = match &f.kind {
                FixKind::QuickFix(d) => {
                    let mut d = d.clone();
                    d.severity = setting.severity_of(&d);
                    let d = diagnostics::to_lsp(&d, &c.index, &c.text, c.enc, &root);
                    (CodeActionKind::QUICKFIX, Some(vec![d]))
                }
                FixKind::ConvertLink => (CONVERT_KIND, None),
                FixKind::LinkSelection => (SELECTION_KIND, None),
                _ => continue,
            };
            if !wants(only, &kind) {
                continue;
            }
            let Some(edit) = lsp_edit_with(&mut texts, &f.edit) else {
                continue;
            };
            out.push(CodeAction {
                title: f.title,
                kind: Some(kind),
                diagnostics,
                edit: Some(edit),
                is_preferred: f.preferred.then_some(true),
                ..Default::default()
            });
        }
    }
    if start < end && wants(only, &EXTRACT_KIND) {
        out.extend(extract_action(c, start..end, cancel)?);
    }
    Ok(out)
}

/// The extract-note action for the non-empty selection `sel`, if any.
fn extract_action(c: &Ctx, sel: Range<usize>, cancel: &Cancel) -> Result<Option<CodeAction>, Fail> {
    let e = match c.ws.extract_note(&c.path, sel, cancel) {
        Ok(e) => e,
        Err(e) if e.kind() == ErrorKind::Unsupported => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let name = e
        .create
        .first()
        .and_then(|(p, _)| p.file_name())
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    Ok(lsp_edit(c.ws, c.enc, &e).map(|edit| CodeAction {
        title: format!("Extract to new note: {name}"),
        kind: Some(EXTRACT_KIND),
        edit: Some(edit),
        ..Default::default()
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completion_contexts() {
        assert_eq!(want("see [[no"), (Want::Notes("no"), 6));
        assert_eq!(want("see [[#Us"), (Want::Headings(""), 7));
        assert_eq!(want("[[note#"), (Want::Headings("note"), 7));
        assert_eq!(want("[[a|b").0, Want::Nothing);
        assert_eq!(want("[[a]] x").0, Want::Nothing);
        assert_eq!(want("[t](../a"), (Want::Paths, 4));
        assert_eq!(want("[t](a.md) x").0, Want::Nothing);
        assert_eq!(want("text #pro"), (Want::Tags, 6));
        assert_eq!(want("text #"), (Want::Tags, 6));
        assert_eq!(want("Try (#pr"), (Want::Tags, 6));
        // A `#` first on the line (after blanks) is a heading.
        assert_eq!(want("#").0, Want::Nothing);
        assert_eq!(want("  #pro").0, Want::Nothing);
        assert_eq!(want("## x").0, Want::Nothing);
        assert_eq!(want("a#b").0, Want::Nothing);
    }

    #[test]
    fn tag_completion_offers_one_spelling() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        std::fs::create_dir(root.join(".git")).unwrap();
        std::fs::write(root.join("a.md"), "# A\n#Rust\n").unwrap();
        std::fs::write(root.join("b.md"), "# B\n#rust\n").unwrap();
        std::fs::write(root.join("c.md"), "# C\n#rust #Solo\n").unwrap();
        let typing = root.join("d.md");
        std::fs::write(&typing, "# D\n#New\ntext #SOLO #NEW").unwrap();
        let opts = mdroots::Options::default()
            .fs(std::sync::Arc::new(mdroots::StdFs))
            .probe(std::sync::Arc::new(mdroots::StdProbe))
            .enumerator(std::sync::Arc::new(mdroots::NoEnumerator))
            .index(mdroots::IndexMode::Memory);
        let ws = Workspace::open_for(&typing, opts).unwrap();
        let c = Ctx::new(&ws, typing, PositionEncoding::Utf8).unwrap();
        let labels = |line: u32, col: u32| -> Vec<(String, Option<String>)> {
            let Ok(list) = completion(&c, Position::new(line, col)) else {
                panic!("completion failed");
            };
            list.items
                .into_iter()
                .map(|i| (i.label, i.detail))
                .collect()
        };
        // `#SOLO` and `#Solo` group; `Solo` has two notes. `New` (label of
        // `#New`/`#NEW`) is carried by this note alone: typing `#NEW` drops it.
        assert_eq!(
            labels(2, 15),
            [
                ("rust".to_owned(), Some("3 notes".to_owned())),
                ("Solo".to_owned(), Some("2 notes".to_owned())),
            ]
        );
    }

    #[test]
    fn relative_paths() {
        let r = |a: &str, b: &str| mdroots::relative_path(Path::new(a), Path::new(b));
        assert_eq!(r("/v/notes", "/v/concepts/b.md"), "../concepts/b.md");
        assert_eq!(r("/v", "/v/a.md"), "a.md");
        assert_eq!(r("/v/notes/../concepts", "/v/a.md"), "../a.md");
    }
}
