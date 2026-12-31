//! Byte offset <-> line/column conversion in UTF-8, UTF-16 or UTF-32 units.
//!
//! Lines are split on `'\n'` only: a trailing `'\r'` is part of the line,
//! as LSP counts it.

/// The unit a column counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PositionEncoding {
    /// UTF-8 code units (bytes).
    Utf8,
    /// UTF-16 code units (the LSP default).
    Utf16,
    /// Unicode code points.
    Utf32,
}

impl PositionEncoding {
    fn width(self, c: char) -> u32 {
        match self {
            PositionEncoding::Utf8 => c.len_utf8() as u32,
            PositionEncoding::Utf16 => c.len_utf16() as u32,
            PositionEncoding::Utf32 => 1,
        }
    }
}

/// Lines longer than this many bytes get periodic `(utf16, utf32)` column
/// checkpoints so `line_col` stays O(1) even on huge single-line files.
const CHECKPOINT_STRIDE: usize = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct LineCheckpoint {
    /// Byte offset in the document (char boundary, strictly inside a long line).
    byte: usize,
    /// Cumulative UTF-16 code units from the line start to `byte`.
    utf16: u32,
    /// Cumulative UTF-32 code points from the line start to `byte`.
    utf32: u32,
}

/// Precomputed line starts of one text. The text itself is not kept:
/// [`line_col`](Self::line_col) and [`offset`](Self::offset) take it again,
/// and it must be the text the index was built from.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LineIndex {
    /// Byte offset of the start of each line; `starts[0] == 0`.
    starts: Vec<usize>,
    /// Sorted by `byte`; empty (no allocation) when every line is at most
    /// `CHECKPOINT_STRIDE` bytes.
    checkpoints: Vec<LineCheckpoint>,
}

impl LineIndex {
    pub fn new(text: &str) -> Self {
        let starts: Vec<usize> = std::iter::once(0)
            .chain(text.match_indices('\n').map(|(i, _)| i + 1))
            .collect();
        let mut checkpoints = Vec::new();
        for (i, &start) in starts.iter().enumerate() {
            let end = starts.get(i + 1).map_or(text.len(), |&next| next - 1);
            if end - start <= CHECKPOINT_STRIDE {
                continue;
            }
            let mut utf16 = 0u32;
            let mut next_mark = CHECKPOINT_STRIDE;
            for (utf32, (rel_byte, c)) in text[start..end].char_indices().enumerate() {
                if rel_byte >= next_mark {
                    checkpoints.push(LineCheckpoint {
                        byte: start + rel_byte,
                        utf16,
                        utf32: utf32 as u32,
                    });
                    next_mark = rel_byte + CHECKPOINT_STRIDE;
                }
                utf16 += c.len_utf16() as u32;
            }
        }
        LineIndex {
            starts,
            checkpoints,
        }
    }

    /// Zero-based (line, column) of `offset`. The offset is clamped to the
    /// text length and rounded down to a char boundary.
    pub fn line_col(&self, text: &str, offset: usize, enc: PositionEncoding) -> (u32, u32) {
        let b = floor_char_boundary(text, offset);
        let line = self.starts.partition_point(|&s| s <= b) - 1;
        let start = self.starts[line];
        if enc == PositionEncoding::Utf8 {
            return (line as u32, (b - start) as u32);
        }
        let (mut scan_from, mut col) = (start, 0u32);
        if b - start > CHECKPOINT_STRIDE && !self.checkpoints.is_empty() {
            let idx = self.checkpoints.partition_point(|cp| cp.byte <= b);
            if idx > 0 {
                let cp = self.checkpoints[idx - 1];
                if cp.byte > start {
                    scan_from = cp.byte;
                    col = match enc {
                        PositionEncoding::Utf16 => cp.utf16,
                        PositionEncoding::Utf32 => cp.utf32,
                        PositionEncoding::Utf8 => unreachable!(),
                    };
                }
            }
        }
        for c in text[scan_from..b].chars() {
            col += enc.width(c);
        }
        (line as u32, col)
    }

    /// Byte offset of (`line`, `col`). A column inside a code point rounds
    /// down to its start; past the end of the line clamps to the line end
    /// (before its `'\n'`); a line past the end gives `text.len()`.
    pub fn offset(&self, text: &str, line: u32, col: u32, enc: PositionEncoding) -> usize {
        let Some(&start) = self.starts.get(line as usize) else {
            return text.len();
        };
        let end = self
            .starts
            .get(line as usize + 1)
            .map_or(text.len(), |&next| next - 1);
        let mut units = 0u32;
        for (i, c) in text[start..end].char_indices() {
            let next = units + enc.width(c);
            if next > col {
                return start + i;
            }
            units = next;
        }
        end
    }
}

pub(crate) fn floor_char_boundary(s: &str, byte: usize) -> usize {
    let mut b = byte.min(s.len());
    while !s.is_char_boundary(b) {
        b -= 1;
    }
    b
}
