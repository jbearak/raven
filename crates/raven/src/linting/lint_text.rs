//! The document text a lint pass reads, with the line lookups its rules make
//! once per finding.
//!
//! A rule that reports a node needs the text of the node's line, to turn the
//! node's byte column into the UTF-16 column LSP expects. Looking the line up
//! with `text.lines().nth(row)` walks every earlier line, so a file with a
//! finding on each line linted in time proportional to findings × file
//! length: 80,000 lines of `c(1 ,2)` took about 90 seconds of `raven check`.
//! [`LintText`] finds the line from a byte offset on it instead, and counts
//! UTF-16 columns from the previous conversion on the same line, so a pass
//! costs the file's length plus its findings, even when the findings share
//! one long line.
//!
//! `run_lints_with` and `run_semantic_checks_with` build one per pass and
//! hand it to every rule that reports nodes.

use std::cell::RefCell;

use crate::utf16::Utf16Cursor;

/// A lint pass's document text and its line and column lookups.
///
/// Every lookup returns what the `text.lines().nth(row)` form it replaces
/// returned, where `row` is the row of the byte offset passed in. A
/// tree-sitter node's `start_byte()` sits on `start_position().row` and its
/// `end_byte()` on `end_position().row`.
pub(crate) struct LintText<'a> {
    text: &'a str,
    cursor: RefCell<Utf16Cursor<'a>>,
}

impl<'a> LintText<'a> {
    pub(crate) fn new(text: &'a str) -> Self {
        LintText {
            text,
            cursor: RefCell::new(Utf16Cursor::new(text)),
        }
    }

    /// The whole document.
    pub(crate) fn text(&self) -> &'a str {
        self.text
    }

    /// `text.lines().nth(row)` for the row holding byte offset `byte`.
    pub(crate) fn line_at(&self, byte: usize) -> Option<&'a str> {
        self.cursor.borrow_mut().line_at_byte(byte)
    }

    /// `byte_offset_to_utf16_column(text.lines().nth(row).unwrap_or(""),
    /// byte_column)` for the row holding byte offset `byte`. `byte_column`
    /// is a byte offset within that line, such as a node position's
    /// `column`; it need not be `byte`'s own column.
    pub(crate) fn column(&self, byte: usize, byte_column: usize) -> u32 {
        let mut cursor = self.cursor.borrow_mut();
        let line = cursor.line_at_byte(byte).unwrap_or("");
        cursor.column(line, byte_column)
    }

    /// `byte_offset_to_utf16_column(line, byte_column)` for a `line` sliced
    /// from this text, such as one that keeps its `\r`.
    pub(crate) fn column_on(&self, line: &'a str, byte_column: usize) -> u32 {
        self.cursor.borrow_mut().column(line, byte_column)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::utf16::byte_offset_to_utf16_column;

    /// Texts covering each line ending `str::lines` treats specially.
    const TEXTS: &[&str] = &[
        "",
        "\n",
        "\r",
        "\r\n",
        "a",
        "a\n",
        "a\r",
        "a\r\n",
        "a\nb",
        "a\r\nb\r",
        "a\r\nb\r\n",
        "\n\na\n\n",
        "x\r\r\ny\rz",
        "\u{FEFF}é😀 = 1\r\n\t😀b  <- 'é'\nlast\r",
    ];

    /// The row holding `byte`: the `\n`s before it.
    fn row_of(text: &str, byte: usize) -> usize {
        text.as_bytes()[..byte]
            .iter()
            .filter(|&&b| b == b'\n')
            .count()
    }

    #[test]
    fn line_at_matches_lines_nth_for_every_offset() {
        for text in TEXTS {
            let lint_text = LintText::new(text);
            for byte in 0..=text.len() {
                assert_eq!(
                    lint_text.line_at(byte),
                    text.lines().nth(row_of(text, byte)),
                    "text {text:?}, byte {byte}"
                );
            }
        }
    }

    #[test]
    fn column_matches_lines_nth_for_every_offset_and_column() {
        for text in TEXTS {
            let lint_text = LintText::new(text);
            // Forward, then backward, so the cursor both advances and
            // rewinds on a line.
            let offsets: Vec<usize> = (0..=text.len()).chain((0..=text.len()).rev()).collect();
            for &byte in &offsets {
                let line = text.lines().nth(row_of(text, byte)).unwrap_or("");
                for byte_column in 0..=line.len() + 2 {
                    assert_eq!(
                        lint_text.column(byte, byte_column),
                        byte_offset_to_utf16_column(line, byte_column),
                        "text {text:?}, byte {byte}, column {byte_column}"
                    );
                }
            }
        }
    }

    #[test]
    fn column_on_a_raw_line_keeps_its_carriage_return() {
        let text = "é\r\n😀\r";
        let lint_text = LintText::new(text);
        for line in [&text[..3], &text[4..]] {
            for byte_column in 0..=line.len() + 1 {
                assert_eq!(
                    lint_text.column_on(line, byte_column),
                    byte_offset_to_utf16_column(line, byte_column),
                    "line {line:?}, column {byte_column}"
                );
            }
        }
    }
}
