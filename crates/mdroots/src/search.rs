//! Full-text search: [`Workspace::full_text`].
//!
//! A reconciler answers from the [FTS5](https://sqlite.org/fts5.html) table
//! of its DB (docs/specs/index.md §1.2). A peer (whose DB may lag behind the
//! text it serves), notes with an editor overlay, and memory mode use a
//! naive scan of the current text with the same rules: lowercase, tokens
//! are runs of letters and digits, every query term must appear (a term of
//! several tokens as a phrase), and the last term also matches as a prefix.
//! Both fold diacritics as FTS5's `unicode61 remove_diacritics 2`
//! tokenizer does (`cafe` finds `café` and `cafe\u{301}`; kana keep their
//! dakuten).

use std::collections::BTreeSet;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};

use mdroots_core::{Cancel, Error, ErrorKind};
use mdroots_index::Role;
use unicode_normalization::char::is_combining_mark;

use crate::workspace::Workspace;

/// Most characters of a [`Hit::snippet`].
const SNIPPET_CHARS: usize = 120;

/// One note matching a [`Workspace::full_text`] query.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq)]
pub struct Hit {
    /// Absolute.
    pub path: PathBuf,
    /// 0-based line of the first line containing the first query term in
    /// the note's current text; 0 if none does.
    pub line: u32,
    /// Matching text on one line: whitespace runs collapsed to one space,
    /// at most 120 characters.
    pub snippet: String,
}

impl Workspace {
    /// Notes containing every term of `query` (plain text, split on
    /// whitespace; terms without a letter or digit are dropped; the last
    /// term also matches as a prefix), case-insensitively. At most `limit`
    /// hits: the DB's, ranked, first; then the naive scan's by path (see
    /// the module docs). A query without terms finds nothing.
    pub fn full_text(&self, query: &str, limit: usize, cancel: &Cancel) -> Result<Vec<Hit>, Error> {
        cancel.check()?;
        let terms = Terms::new(query);
        if terms.0.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        // Lock order: the index guard is dropped before overlays and the
        // store are taken (overlays, then the store).
        let overlay_count = self.overlays().len();
        let db_hits = {
            let mut index = self.index();
            match index.as_mut() {
                Some(ix) if ix.locks.role() == Role::Reconciler => match ix.db.ensure_fts(cancel) {
                    Ok(()) if ix.db.fts_complete().unwrap_or(false) => ix
                        .db
                        .search(query, limit.saturating_add(overlay_count))
                        .ok(),
                    Err(e) if e.kind() == ErrorKind::Cancelled => return Err(e),
                    Ok(()) | Err(_) => None,
                },
                _ => None,
            }
        };
        let overlays = self.overlays();
        let store = self.store();
        let mut hits = Vec::new();
        let mut tok_buf = String::new();
        let mut scan: Vec<&str> = match db_hits {
            Some(db_hits) => {
                for (rel, snippet) in db_hits {
                    if overlays.contains_key(&rel) {
                        continue;
                    }
                    let Some(doc) = store.document(&rel) else {
                        continue;
                    };
                    let line = terms.first_line(doc.source(), &mut tok_buf);
                    hits.push(Hit {
                        path: self.abs(&rel),
                        line,
                        snippet: one_line(&snippet),
                    });
                    if hits.len() == limit {
                        return Ok(hits);
                    }
                }
                overlays.keys().map(String::as_str).collect()
            }
            // A peer or memory mode: every note.
            None => store.files().collect(),
        };
        // Sort candidate paths in `Path` order (matching `self.abs(rel)`) so
        // early stopping at `limit` returns the exact same prefix as sorting
        // all hits.
        scan.sort_by(|a, b| Path::new(a).cmp(Path::new(b)));
        let mut states = Vec::new();
        for rel in scan {
            cancel.check()?;
            let Some(doc) = store.document(rel) else {
                continue;
            };
            let text = doc.source();
            if !terms.matches(text, &mut tok_buf, &mut states) {
                continue;
            }
            let line = terms.first_line(text, &mut tok_buf);
            let snippet = text.lines().nth(line as usize).unwrap_or_default();
            hits.push(Hit {
                path: self.abs(rel),
                line,
                snippet: one_line(snippet),
            });
            if hits.len() == limit {
                break;
            }
        }
        Ok(hits)
    }

    /// Absolute paths of every note matching `query` (same rules as
    /// [`Workspace::full_text`], without snippets, line numbers, or ranking).
    pub fn matching_paths(&self, query: &str, cancel: &Cancel) -> Result<BTreeSet<PathBuf>, Error> {
        cancel.check()?;
        let terms = Terms::new(query);
        if terms.0.is_empty() {
            return Ok(BTreeSet::new());
        }
        // Lock order: the index guard is dropped before overlays and the
        // store are taken (overlays, then the store).
        let db_paths = {
            let mut index = self.index();
            match index.as_mut() {
                Some(ix) if ix.locks.role() == Role::Reconciler => match ix.db.ensure_fts(cancel) {
                    Ok(()) if ix.db.fts_complete().unwrap_or(false) => {
                        ix.db.search_paths(query, usize::MAX).ok()
                    }
                    Err(e) if e.kind() == ErrorKind::Cancelled => return Err(e),
                    Ok(()) | Err(_) => None,
                },
                _ => None,
            }
        };
        let overlays = self.overlays();
        let store = self.store();
        let mut out = BTreeSet::new();
        let scan: Vec<&str> = match db_paths {
            Some(db_paths) => {
                for rel in db_paths {
                    if overlays.contains_key(&rel) || store.document(&rel).is_none() {
                        continue;
                    }
                    out.insert(self.abs(&rel));
                }
                overlays.keys().map(String::as_str).collect()
            }
            // A peer or memory mode: every note.
            None => store.files().collect(),
        };
        let mut tok_buf = String::new();
        let mut states = Vec::new();
        for rel in scan {
            cancel.check()?;
            let Some(doc) = store.document(rel) else {
                continue;
            };
            if terms.matches(doc.source(), &mut tok_buf, &mut states) {
                out.insert(self.abs(rel));
            }
        }
        Ok(out)
    }
}

/// One query term as its lowercase tokens, with a KMP failure table over
/// `tokens[..tokens.len() - 1]` for streaming phrase matching.
struct Term {
    tokens: Vec<String>,
    lps: Vec<usize>,
    prefix: bool,
}

impl Term {
    fn new(tokens: Vec<String>, prefix: bool) -> Term {
        let lps = kmp_lps(&tokens);
        Term {
            tokens,
            lps,
            prefix,
        }
    }

    /// Advance `state` by one token; returns `true` when the term matches.
    #[inline]
    fn step(&self, state: &mut usize, tok: &str) -> bool {
        let n = self.tokens.len();
        if n == 1 {
            return self.matches_last(tok);
        }
        if *state == n - 1 {
            if self.matches_last(tok) {
                return true;
            }
            *state = self.lps[*state - 1];
        }
        while *state > 0 && tok != self.tokens[*state] {
            *state = self.lps[*state - 1];
        }
        if tok == self.tokens[*state] {
            *state += 1;
        }
        false
    }

    #[inline]
    fn matches_last(&self, tok: &str) -> bool {
        let last = self.tokens[self.tokens.len() - 1].as_str();
        if self.prefix {
            tok.starts_with(last)
        } else {
            tok == last
        }
    }
}

/// KMP longest-proper-prefix-suffix table over `phrase[..phrase.len() - 1]`.
fn kmp_lps(phrase: &[String]) -> Vec<usize> {
    let m = phrase.len().saturating_sub(1);
    let mut lps = vec![0; m];
    let mut len = 0;
    let mut i = 1;
    while i < m {
        if phrase[i] == phrase[len] {
            len += 1;
            lps[i] = len;
            i += 1;
        } else if len > 0 {
            len = lps[len - 1];
        } else {
            lps[i] = 0;
            i += 1;
        }
    }
    lps
}

/// The query's terms, each as its lowercase tokens.
struct Terms(Vec<Term>);

impl Terms {
    fn new(query: &str) -> Terms {
        let raw: Vec<Vec<String>> = query
            .split_whitespace()
            .map(tokens)
            .filter(|t| !t.is_empty())
            .collect();
        let last = raw.len().saturating_sub(1);
        Terms(
            raw.into_iter()
                .enumerate()
                .map(|(i, t)| Term::new(t, i == last))
                .collect(),
        )
    }

    /// Every term appears in `text`, streaming tokens without allocating.
    fn matches(&self, text: &str, tok_buf: &mut String, states: &mut Vec<usize>) -> bool {
        if let [only] = self.0.as_slice() {
            let mut state = 0;
            return stream_tokens(text, tok_buf, |tok| {
                if only.step(&mut state, tok) {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            })
            .is_break();
        }
        states.clear();
        states.resize(self.0.len(), 0);
        let mut remaining = self.0.len();
        stream_tokens(text, tok_buf, |tok| {
            for (term, state) in self.0.iter().zip(states.iter_mut()) {
                if *state == usize::MAX {
                    continue;
                }
                if term.step(state, tok) {
                    *state = usize::MAX;
                    remaining -= 1;
                    if remaining == 0 {
                        return ControlFlow::Break(());
                    }
                }
            }
            ControlFlow::Continue(())
        })
        .is_break()
    }

    /// The first line containing the first term, else 0.
    fn first_line(&self, text: &str, tok_buf: &mut String) -> u32 {
        let first = &self.0[0];
        text.lines()
            .position(|l| {
                let mut state = 0;
                stream_tokens(l, tok_buf, |tok| {
                    if first.step(&mut state, tok) {
                        ControlFlow::Break(())
                    } else {
                        ControlFlow::Continue(())
                    }
                })
                .is_break()
            })
            .map_or(0, |n| u32::try_from(n).unwrap_or(u32::MAX))
    }
}

/// Tokens as FTS5's `unicode61 remove_diacritics 2` makes them: runs of
/// letters and digits, lowercase. A diacritic ([`is_diacritic`]) is dropped
/// without ending the token; a letter whose decomposition is an ASCII
/// letter plus diacritics folds to that letter (`é` to `e`, but `ά` and
/// `ガ` stay); any other combining mark ends the token (`カ\u{3099}` is
/// `カ`).
fn tokens(s: &str) -> Vec<String> {
    let mut toks = Vec::new();
    let mut tok_buf = String::new();
    let _ = stream_tokens::<()>(s, &mut tok_buf, |t| {
        toks.push(t.to_owned());
        ControlFlow::Continue(())
    });
    toks
}

/// Stream tokens of `s` into `on_token` using a reusable `tok` buffer.
/// ASCII alphanumeric runs skip Unicode NFD folding; non-ASCII characters
/// always go through the full `is_diacritic` + `to_lowercase` + `fold` path.
fn stream_tokens<B>(
    s: &str,
    tok: &mut String,
    mut on_token: impl FnMut(&str) -> ControlFlow<B>,
) -> ControlFlow<B> {
    tok.clear();
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b < 0x80 {
            if b.is_ascii_alphanumeric() {
                if tok.is_empty() {
                    let start = i;
                    let mut all_lower = !b.is_ascii_uppercase();
                    i += 1;
                    while i < bytes.len() && bytes[i].is_ascii_alphanumeric() {
                        all_lower &= !bytes[i].is_ascii_uppercase();
                        i += 1;
                    }
                    // Emit directly only when the run ends at EOF or an ASCII
                    // separator; if a non-ASCII byte follows (e.g. combining
                    // diacritic or accented letter), keep accumulating in `tok`.
                    if i == bytes.len() || bytes[i] < 0x80 {
                        if all_lower {
                            on_token(&s[start..i])?;
                        } else {
                            for &x in &bytes[start..i] {
                                tok.push(x.to_ascii_lowercase() as char);
                            }
                            let cf = on_token(tok.as_str());
                            tok.clear();
                            cf?;
                        }
                        if i < bytes.len() {
                            i += 1;
                        }
                    } else {
                        for &x in &bytes[start..i] {
                            tok.push(x.to_ascii_lowercase() as char);
                        }
                    }
                } else {
                    tok.push(b.to_ascii_lowercase() as char);
                    i += 1;
                }
            } else {
                if !tok.is_empty() {
                    let cf = on_token(tok.as_str());
                    tok.clear();
                    cf?;
                }
                i += 1;
                while i < bytes.len() && bytes[i] < 0x80 && !bytes[i].is_ascii_alphanumeric() {
                    i += 1;
                }
            }
        } else {
            let c = s[i..].chars().next().unwrap();
            i += c.len_utf8();
            if is_diacritic(c) {
                continue;
            }
            if c.is_alphanumeric() && !is_combining_mark(c) {
                tok.extend(c.to_lowercase().filter(|c| !is_diacritic(*c)).map(fold));
            } else if !tok.is_empty() {
                let cf = on_token(tok.as_str());
                tok.clear();
                cf?;
            }
        }
    }
    if !tok.is_empty() {
        let cf = on_token(tok.as_str());
        tok.clear();
        cf?;
    }
    ControlFlow::Continue(())
}

/// `c` without its diacritics when it decomposes to an ASCII letter and
/// [`is_diacritic`] marks; else `c`.
fn fold(c: char) -> char {
    use unicode_normalization::UnicodeNormalization;
    let mut d = std::iter::once(c).nfd();
    match d.next() {
        Some(base) if base.is_ascii_alphabetic() && d.all(is_diacritic) => base,
        _ => c,
    }
}

/// The combining marks SQLite's `unicode61` tokenizer removes with
/// `remove_diacritics 2` (`sqlite3Fts5UnicodeIsdiacritic`).
fn is_diacritic(c: char) -> bool {
    matches!(
        c,
        '\u{300}'..='\u{304}'
            | '\u{306}'..='\u{30c}'
            | '\u{30f}'
            | '\u{311}'
            | '\u{31b}'
            | '\u{323}'..='\u{328}'
            | '\u{32d}'
            | '\u{32e}'
            | '\u{330}'
            | '\u{331}'
    )
}

/// `s` trimmed with whitespace runs collapsed to one space, at most
/// [`SNIPPET_CHARS`] characters.
fn one_line(s: &str) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(SNIPPET_CHARS)
        .collect()
}
