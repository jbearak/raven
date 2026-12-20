//! The per-file document `raven parse` prints: the envelope (`schema_version`,
//! `raven_version`, `path`, `encoding`, `line_count`), the error document for a
//! file Raven can't read or decode, and the position unit every `range` uses.
//!
//! Positions are into the decoded text with any byte-order mark removed:
//! 0-based lines and a character offset in UTF-16 code units, end-exclusive.
//! `\n`, `\r\n` and a lone `\r` each end a line and are not part of the line's
//! characters (see [`LineIndex`]).

use std::path::Path;

use serde::Serialize;

use super::errors::ParseError;
use super::resolve::NameResolver;
use super::statements::{Comment, Statement, build_document_body};
use crate::cli::check::PackageData;

/// JSON schema version. Removing or renaming a field, changing a field's
/// type, or changing what a field or value means increments it; adding a
/// field, a node kind or an enum value doesn't.
pub const SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Position {
    pub(crate) line: u32,
    pub(crate) character: u32,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
pub(crate) struct Range {
    pub(crate) start: Position,
    pub(crate) end: Position,
}

/// One printed document: a parsed file, or the error document for a file Raven
/// couldn't read. A consumer tells them apart by the presence of `error`.
#[derive(Debug, Serialize)]
#[serde(untagged)]
pub(crate) enum Document {
    Parsed(Box<ParsedDocument>),
    Error(ErrorDocument),
}

impl Document {
    pub(crate) fn is_error(&self) -> bool {
        matches!(self, Document::Error(_))
    }
}

#[derive(Debug, Serialize)]
pub(crate) struct ParsedDocument {
    pub(crate) schema_version: u32,
    pub(crate) raven_version: &'static str,
    pub(crate) path: String,
    pub(crate) encoding: Encoding,
    /// Which sources of package export names the run had.
    pub(crate) package_data: PackageData,
    pub(crate) line_count: u32,
    pub(crate) statements: Vec<Statement>,
    /// Comments no statement or block owns: every comment in a file without
    /// statements, and own-line comments after the last top-level statement.
    pub(crate) comments: Vec<Comment>,
    /// What R's parser would reject or warn about, in source order.
    pub(crate) errors: Vec<ParseError>,
}

#[derive(Debug, Serialize)]
pub(crate) struct ErrorDocument {
    pub(crate) schema_version: u32,
    pub(crate) raven_version: &'static str,
    pub(crate) path: String,
    pub(crate) error: ErrorInfo,
}

#[derive(Debug, Serialize)]
pub(crate) struct ErrorInfo {
    pub(crate) message: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub(crate) struct Encoding {
    /// `UTF-8`, `UTF-16LE` or `UTF-16BE`.
    pub(crate) name: &'static str,
    /// A byte-order mark was present (and stripped).
    pub(crate) bom: bool,
    /// `lf`, `crlf`, `cr`, `mixed`, or `none` for a file without one.
    pub(crate) line_endings: &'static str,
}

pub(crate) fn error_document(path: String, message: String) -> Document {
    Document::Error(ErrorDocument {
        schema_version: SCHEMA_VERSION,
        raven_version: env!("CARGO_PKG_VERSION"),
        path,
        error: ErrorInfo { message },
    })
}

/// Read, decode and parse the file at `fs_path`, printed as `path`. A file that
/// can't be opened or isn't valid in its encoding gets the error document; no
/// replacement decoding. `names_for` gives the name resolver for the decoded
/// text.
pub(crate) fn document_for_file(
    fs_path: &Path,
    path: String,
    package_data: PackageData,
    names_for: &mut dyn FnMut(&str) -> Box<dyn NameResolver>,
) -> Document {
    let bytes = match crate::bounded_read::read_regular_file(fs_path) {
        Ok(bytes) => bytes,
        Err(e) => return error_document(path, e.to_string()),
    };
    let detected = crate::state::detect_source_encoding(&bytes);
    match crate::state::decode_source(bytes) {
        Ok(text) => {
            let names = names_for(&text);
            document_from_text(path, detected, &text, package_data, names.as_ref())
        }
        Err(e) => error_document(path, e.to_string()),
    }
}

/// The parsed document for already-decoded `text` (BOM removed).
pub(crate) fn document_from_text(
    path: String,
    detected: crate::state::SourceEncoding,
    text: &str,
    package_data: PackageData,
    names: &dyn NameResolver,
) -> Document {
    use crate::state::SourceEncoding as E;
    let (name, bom) = match detected {
        E::Utf8 => ("UTF-8", false),
        E::Utf8Bom => ("UTF-8", true),
        E::Utf16Le => ("UTF-16LE", true),
        E::Utf16Be => ("UTF-16BE", true),
    };
    let lines = LineIndex::new(text);
    let (statements, comments, errors) = build_document_body(text, &lines, names);
    Document::Parsed(Box::new(ParsedDocument {
        schema_version: SCHEMA_VERSION,
        raven_version: env!("CARGO_PKG_VERSION"),
        path,
        encoding: Encoding {
            name,
            bom,
            line_endings: line_endings(text),
        },
        package_data,
        line_count: lines.line_count(),
        statements,
        comments,
        errors,
    }))
}

/// `lf`, `crlf`, `cr`, `mixed` (more than one kind), or `none`.
fn line_endings(text: &str) -> &'static str {
    let (mut lf, mut crlf, mut cr) = (false, false, false);
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\r' if bytes.get(i + 1) == Some(&b'\n') => {
                crlf = true;
                i += 1;
            }
            b'\r' => cr = true,
            b'\n' => lf = true,
            _ => {}
        }
        i += 1;
    }
    match (lf, crlf, cr) {
        (false, false, false) => "none",
        (true, false, false) => "lf",
        (false, true, false) => "crlf",
        (false, false, true) => "cr",
        _ => "mixed",
    }
}

/// UTF-16 prefix lengths for out-of-order lookups in one decoded text.
/// Counting from the line start for every node is quadratic on a long line.
/// Mark the character boundary at or just before each multiple of STRIDE bytes
/// so either direction needs to scan at most one interval. ASCII needs no marks.
pub(super) struct Utf16Marks {
    marks: Vec<(usize, usize)>,
}

impl Utf16Marks {
    const STRIDE: usize = 256;

    pub(super) fn new(text: &str) -> Self {
        if text.is_ascii() {
            return Self { marks: Vec::new() };
        }
        let mut marks = vec![(0, 0)];
        for i in (Self::STRIDE..=text.len()).step_by(Self::STRIDE) {
            let byte = text.floor_char_boundary(i);
            let (prev, units) = marks[marks.len() - 1];
            marks.push((byte, units + text[prev..byte].encode_utf16().count()));
        }
        Self { marks }
    }

    fn prefix(&self, text: &str, offset: usize) -> usize {
        let (byte, units) = self.marks[offset / Self::STRIDE];
        units + text[byte..offset].encode_utf16().count()
    }

    pub(super) fn column(&self, text: &str, start: usize, offset: usize) -> u32 {
        let units = if self.marks.is_empty() {
            offset - start
        } else if offset - start <= Self::STRIDE {
            text[start..offset].encode_utf16().count()
        } else {
            self.prefix(text, offset) - self.prefix(text, start)
        };
        units as u32
    }

    /// First character boundary at or past the requested column, clamped
    /// to the line end. A column inside a surrogate pair rounds up.
    pub(super) fn offset(&self, text: &str, start: usize, end: usize, column: u32) -> usize {
        if column as usize >= end - start {
            return end;
        }
        if self.marks.is_empty() {
            return start + column as usize;
        }
        let target = self.prefix(text, start) + column as usize;
        // Limit the search to marks before the line end even for a column
        // beyond the line's UTF-16 width. Mark zero always qualifies.
        let last = self.marks[..=end / Self::STRIDE].partition_point(|&(_, units)| units <= target);
        let (byte, mut units) = self.marks[last - 1];
        for (delta, ch) in text[byte..end].char_indices() {
            if units >= target {
                return byte + delta;
            }
            units += ch.len_utf16();
        }
        end
    }
}

/// Line starts of a decoded text, for byte offset → [`Position`].
///
/// A line ends at `\n`, `\r\n`, or a lone `\r` (as R's own reader treats a
/// lone `\r`), and the ending is not part of the line's characters. Characters
/// are counted in UTF-16 code units.
pub(crate) struct LineIndex<'a> {
    text: &'a str,
    /// Byte offset where each line starts. Always has the first line's `0`.
    starts: Vec<usize>,
    utf16: Utf16Marks,
}

impl<'a> LineIndex<'a> {
    pub(crate) fn new(text: &'a str) -> Self {
        let bytes = text.as_bytes();
        let mut starts = vec![0];
        for (i, &b) in bytes.iter().enumerate() {
            match b {
                b'\n' => starts.push(i + 1),
                b'\r' if bytes.get(i + 1) != Some(&b'\n') => starts.push(i + 1),
                _ => {}
            }
        }
        LineIndex {
            text,
            starts,
            utf16: Utf16Marks::new(text),
        }
    }

    /// The line holding byte `offset` (a line ending belongs to its line).
    pub(crate) fn line_of(&self, offset: usize) -> usize {
        self.starts.partition_point(|&start| start <= offset) - 1
    }

    pub(crate) fn position(&self, offset: usize) -> Position {
        let line = self.line_of(offset);
        let start = self.starts[line];
        Position {
            line: line as u32,
            character: self.utf16.column(self.text, start, offset),
        }
    }

    pub(crate) fn range(&self, bytes: std::ops::Range<usize>) -> Range {
        Range {
            start: self.position(bytes.start),
            end: self.position(bytes.end),
        }
    }

    /// The byte offset of `position`: the inverse of [`Self::position`]. A
    /// character past the line's end clamps to it, and a line past the last
    /// to the text's end.
    pub(crate) fn offset(&self, position: Position) -> usize {
        let line = position.line as usize;
        let Some(&start) = self.starts.get(line) else {
            return self.text.len();
        };
        self.utf16
            .offset(self.text, start, self.line_end(line), position.character)
    }

    /// The byte offset where `line` starts.
    pub(crate) fn line_start(&self, line: usize) -> usize {
        self.starts[line]
    }

    /// The byte offset where `line`'s characters end, before its line ending.
    pub(crate) fn line_end(&self, line: usize) -> usize {
        let Some(&next) = self.starts.get(line + 1) else {
            return self.text.len();
        };
        if self.text[..next].ends_with("\r\n") {
            next - 2
        } else {
            next - 1
        }
    }

    /// The range of `line`'s characters, without its line ending.
    pub(crate) fn line_range(&self, line: usize) -> Range {
        self.range(self.line_start(line)..self.line_end(line))
    }

    /// The number of lines. A final line ending doesn't start another line,
    /// so `"a\nb\n"` and `"a\nb"` both have 2 and an empty file has 0.
    pub(crate) fn line_count(&self) -> u32 {
        let lines = if self.text.is_empty() {
            0
        } else if *self.starts.last().expect("line 0") == self.text.len() {
            self.starts.len() - 1
        } else {
            self.starts.len()
        };
        lines as u32
    }

    /// Whether the line holds nothing but whitespace.
    pub(crate) fn is_blank(&self, line: usize) -> bool {
        let start = self.starts[line];
        let end = self
            .starts
            .get(line + 1)
            .copied()
            .unwrap_or(self.text.len());
        self.text[start..end].trim().is_empty()
    }

    /// Whether any line strictly between `after` and `before` is blank.
    /// `after` is `None` for the start of the file, so line 0 counts.
    pub(crate) fn blank_between(&self, after: Option<usize>, before: usize) -> bool {
        let first = after.map_or(0, |line| line + 1);
        (first..before).any(|line| self.is_blank(line))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_index_positions_past_utf16_marks_match_a_full_count() {
        let text = format!(
            "{}\r\n{}\r{}\n",
            "é😀a".repeat(300),
            "x".repeat(700),
            "日b".repeat(200)
        );
        let lines = LineIndex::new(&text);
        for offset in text.char_indices().map(|(i, _)| i).chain([text.len()]) {
            let line = lines.line_of(offset);
            let prefix = &text[lines.line_start(line)..offset];
            assert_eq!(
                lines.position(offset),
                Position {
                    line: line as u32,
                    character: prefix.encode_utf16().count() as u32,
                },
                "byte {offset}"
            );
        }
    }

    #[test]
    fn line_index_offsets_match_counting_from_the_line_start() {
        let long = "aé€😀".repeat(200);
        let text = format!("{long}\n\r\n{long}\r\r{long}\r\nx\n\n{long}");
        let lines = LineIndex::new(&text);
        for (line, &start) in lines.starts.iter().enumerate() {
            let content = text[start..].split(['\r', '\n']).next().unwrap();
            let end = start + content.len();
            assert_eq!(lines.line_end(line), end);
            let at = |character| {
                lines.offset(Position {
                    line: line as u32,
                    character,
                })
            };
            let mut column = 0;
            assert_eq!(at(column), start);
            for (byte, ch) in content.char_indices() {
                // Both halves of a surrogate pair round up to the next boundary.
                for _ in 0..ch.len_utf16() {
                    column += 1;
                    assert_eq!(at(column), start + byte + ch.len_utf8(), "{line}:{column}");
                }
            }
            assert_eq!(at(column + 2), end);
            assert_eq!(at(u32::MAX), end);
        }
        assert_eq!(
            lines.offset(Position {
                line: u32::MAX,
                character: 0
            }),
            text.len()
        );
    }

    #[test]
    fn line_index_counts_utf16_units_and_every_line_ending() {
        let text = "größe\r\n😀x\ry\nz";
        let lines = LineIndex::new(text);
        // `ö` and `ß` are one UTF-16 unit each (two UTF-8 bytes); `😀` is two
        // units (four bytes).
        assert_eq!(
            lines.position("größe".len()),
            Position {
                line: 0,
                character: 5
            }
        );
        let x = text.find('x').unwrap();
        assert_eq!(
            lines.position(x),
            Position {
                line: 1,
                character: 2
            }
        );
        let y = text.find('y').unwrap();
        assert_eq!(
            lines.position(y),
            Position {
                line: 2,
                character: 0
            }
        );
        assert_eq!(lines.line_count(), 4);
        assert_eq!(line_endings(text), "mixed");
    }

    #[test]
    fn line_count_and_endings() {
        assert_eq!(LineIndex::new("").line_count(), 0);
        assert_eq!(LineIndex::new("a").line_count(), 1);
        assert_eq!(LineIndex::new("a\n").line_count(), 1);
        assert_eq!(LineIndex::new("a\n\n").line_count(), 2);
        assert_eq!(LineIndex::new("a\r\nb\r\n").line_count(), 2);
        assert_eq!(line_endings("a"), "none");
        assert_eq!(line_endings("a\nb\n"), "lf");
        assert_eq!(line_endings("a\r\nb\r\n"), "crlf");
        assert_eq!(line_endings("a\rb\r"), "cr");
    }
}
