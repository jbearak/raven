/// Number of UTF-16 code units in `s` — the width unit LSP uses for
/// `Position.character` / column offsets.
pub fn utf16_len(s: &str) -> u32 {
    s.chars().map(|c| c.len_utf16() as u32).sum()
}

/// Convert a UTF-16 column offset (from LSP Position.character) to a byte
/// offset within the given line. Tree-sitter Points expect byte offsets, not
/// UTF-16 code units.
///
/// Fast path: for ASCII-only lines, UTF-16 column equals byte offset directly.
pub fn utf16_column_to_byte_offset(line: &str, utf16_col: u32) -> usize {
    let col = utf16_col as usize;
    if col <= line.len() && line.as_bytes()[..col].is_ascii() {
        return col;
    }
    let mut utf16_count = 0;
    for (byte_idx, ch) in line.char_indices() {
        if utf16_count == utf16_col as usize {
            return byte_idx;
        }
        utf16_count += ch.len_utf16();
    }
    line.len()
}

/// Strip a single leading U+FEFF (byte-order mark) from `s` for the purpose of
/// a raw-text *scan anchor*, returning the remainder borrowed from `s`.
///
/// Why this exists: tree-sitter-r treats U+FEFF as whitespace (`extras`), so a
/// BOM-prefixed first line parses cleanly. But Rust's `\s` / `str::trim` follow
/// Unicode `White_Space`, which **excludes** U+FEFF (removed in Unicode 6.3), so
/// our column-0 raw-text scanners (directive headers, line-length measurement)
/// would otherwise fail to recognise or mis-measure a first-line construct
/// preceded by a raw BOM. Open documents deliberately keep the BOM verbatim to
/// stay position-aligned with the client (see `decode_source` in `state.rs`), so
/// these scanners skip it only at the scan anchor — reported positions are
/// unaffected. Stripping is idempotent-safe: only one leading BOM is removed.
///
/// Apply this to the **first line** of a document only; a U+FEFF anywhere else
/// is a deprecated zero-width no-break space, not a BOM, and is left untouched.
pub fn strip_leading_bom_for_scan(s: &str) -> &str {
    s.strip_prefix('\u{FEFF}').unwrap_or(s)
}

/// Split `text` into lines for a column-0 raw-text scan, with a leading U+FEFF
/// stripped from the first line via [`strip_leading_bom_for_scan`].
///
/// Use this for line scanners that anchor at column 0 and report only line
/// numbers (not byte/column offsets within line 0) — e.g. chunk/section
/// detectors. Scanners that map raw line text back to tree-sitter byte offsets
/// must NOT use this: they need the BOM kept so offsets stay aligned (see
/// `commented_code::collect`). Issue #346.
pub fn lines_for_column0_scan(text: &str) -> Vec<&str> {
    let mut lines: Vec<&str> = text.lines().collect();
    if let Some(first) = lines.first_mut() {
        *first = strip_leading_bom_for_scan(first);
    }
    lines
}

/// Convert a byte offset (e.g. tree-sitter `Point.column`) to a UTF-16 column
/// offset within the given line, suitable for an LSP `Position.character`.
///
/// Fast path: for ASCII-only prefixes (the common case in R code), byte offset
/// equals UTF-16 column directly, avoiding the per-character iteration.
pub fn byte_offset_to_utf16_column(line: &str, byte_offset: usize) -> u32 {
    let prefix_len = byte_offset.min(line.len());
    if line.as_bytes()[..prefix_len].is_ascii() {
        return prefix_len as u32;
    }
    let mut utf16_count: u32 = 0;
    for (byte_idx, ch) in line.char_indices() {
        if byte_idx >= byte_offset {
            return utf16_count;
        }
        utf16_count += ch.len_utf16() as u32;
    }
    utf16_count
}

/// The line of `text` that holds byte offset `byte`, exactly as
/// `text.lines().nth(row)` returns it, where `row` counts the `\n`s before
/// `byte`.
///
/// Use it instead of `lines().nth(row)` wherever a byte offset on the line is
/// at hand (a tree-sitter node's `start_byte()` / `end_byte()` sits on its
/// `start_position().row` / `end_position().row`). `lines().nth(row)` walks
/// every earlier line, so a per-node call makes a pass over a file quadratic;
/// this scans only the line itself.
///
/// Matches `str::lines` in every edge case: a `\r\n` ending loses its `\r`, a
/// bare `\r` ending the unterminated last line is kept, and the empty "line"
/// after a trailing `\n`, an offset past the end, and row 0 of `""` are
/// `None`. `byte` need not be a char boundary.
pub fn line_at_byte(text: &str, byte: usize) -> Option<&str> {
    let bytes = text.as_bytes();
    let before = bytes.get(..byte)?;
    let start = memchr::memrchr(b'\n', before).map_or(0, |i| i + 1);
    match memchr::memchr(b'\n', &bytes[byte..]) {
        Some(offset) => {
            // Both ends sit next to a `\n`, so they are char boundaries.
            let line = &text[start..byte + offset];
            Some(line.strip_suffix('\r').unwrap_or(line))
        }
        None if start == text.len() => None,
        None => Some(&text[start..]),
    }
}

/// `text.lines().nth(row)`, found by walking from `anchor_byte`, a byte offset
/// known to sit on row `anchor_row` (a tree-sitter node's `start_byte()` and
/// `start_position().row`). Costs the distance between the two rows rather
/// than everything before `row`, so use it for rows inside or near a node
/// when only the row is known.
pub fn line_at_row_near(
    text: &str,
    anchor_byte: usize,
    anchor_row: usize,
    row: usize,
) -> Option<&str> {
    let bytes = text.as_bytes();
    let mut start = line_start_at_byte(text, anchor_byte);
    if row >= anchor_row {
        for _ in anchor_row..row {
            start += memchr::memchr(b'\n', bytes.get(start..)?)? + 1;
        }
    } else {
        for _ in row..anchor_row {
            // `start - 1` is the `\n` ending the previous line.
            start =
                memchr::memrchr(b'\n', bytes.get(..start.checked_sub(1)?)?).map_or(0, |i| i + 1);
        }
    }
    line_at_byte(text, start)
}

/// Byte offset at which the line holding byte offset `byte` starts: one past
/// the last `\n` before `byte`, or 0. A `byte` past the end is clamped to
/// `text.len()`. Scans only that line, unlike counting rows from the start.
pub fn line_start_at_byte(text: &str, byte: usize) -> usize {
    let before = &text.as_bytes()[..byte.min(text.len())];
    memchr::memrchr(b'\n', before).map_or(0, |i| i + 1)
}

/// The UTF-16 column of a char boundary on a line. A later conversion on the
/// same line counts only the bytes between the two offsets, in either
/// direction.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ColumnAnchor {
    byte: usize,
    column: u32,
}

impl ColumnAnchor {
    /// `byte_offset_to_utf16_column(line, byte_offset)`, counted from
    /// `self`, which must be an anchor on `line` (the default anchor, at byte
    /// 0, is on every line). Returns the anchor at the answer.
    ///
    /// An offset inside a char rounds up to the char's end, because
    /// `byte_offset_to_utf16_column` counts every char that starts before
    /// the offset; an offset past the end is clamped to `line.len()`.
    pub(crate) fn seek(self, line: &str, byte_offset: usize) -> ColumnAnchor {
        let target = line.ceil_char_boundary(byte_offset.min(line.len()));
        let column = if target >= self.byte {
            self.column + span_utf16_len(&line[self.byte..target])
        } else {
            self.column - span_utf16_len(&line[target..self.byte])
        };
        ColumnAnchor {
            byte: target,
            column,
        }
    }

    /// The UTF-16 column of this anchor.
    pub(crate) fn column(self) -> u32 {
        self.column
    }
}

/// [`utf16_len`] with a fast path for ASCII.
fn span_utf16_len(s: &str) -> u32 {
    if s.is_ascii() {
        s.len() as u32
    } else {
        utf16_len(s)
    }
}

/// Whether `a` and `b` are the same slice of memory, not just equal text.
fn same_slice(a: &str, b: &str) -> bool {
    std::ptr::eq(a.as_ptr(), b.as_ptr()) && a.len() == b.len()
}

/// Byte-offset-to-UTF-16 conversions over one text, for a pass that makes
/// many of them in roughly source order, such as one per syntax error.
///
/// [`line_at_byte`] and [`byte_offset_to_utf16_column`] each scan the line
/// from its first byte, so a pass that calls them once per error is
/// quadratic when the errors share one long line: a 400 KB line of
/// mis-decoded text took 78 seconds. The cursor keeps the bounds of the last
/// line it looked up and the column of the last offset it converted, so a
/// conversion costs the distance from the previous one on the same line.
///
/// Every method returns exactly what the free function of the same name
/// returns. Lines are matched by address, so `column` and `width` take only
/// slices that live as long as the cursor.
#[derive(Debug)]
pub(crate) struct Utf16Cursor<'a> {
    text: &'a str,
    /// The first byte of the last line looked up and the end of its content:
    /// its `\n`, or `text.len()` for an unterminated last line. Offsets from
    /// the first byte through the end are on that line.
    bounds: Option<(usize, usize)>,
    /// The line `anchor` is on.
    anchor_line: &'a str,
    anchor: ColumnAnchor,
    /// The line whose full UTF-16 width is `width`.
    width_line: &'a str,
    width: u32,
}

impl<'a> Utf16Cursor<'a> {
    pub(crate) fn new(text: &'a str) -> Self {
        Utf16Cursor {
            text,
            bounds: None,
            anchor_line: "",
            anchor: ColumnAnchor::default(),
            width_line: "",
            width: 0,
        }
    }

    /// The text this cursor converts offsets in.
    pub(crate) fn text(&self) -> &'a str {
        self.text
    }

    /// The first byte and the end of the line holding `byte`, as described
    /// on `bounds`; `None` where [`line_at_byte`] returns `None`.
    fn bounds(&mut self, byte: usize) -> Option<(usize, usize)> {
        if let Some((start, end)) = self.bounds
            && start <= byte
            && byte <= end
        {
            return self.bounds;
        }
        let bytes = self.text.as_bytes();
        let before = bytes.get(..byte)?;
        let start = memchr::memrchr(b'\n', before).map_or(0, |i| i + 1);
        let end = match memchr::memchr(b'\n', &bytes[byte..]) {
            Some(offset) => byte + offset,
            None if start == bytes.len() => return None,
            None => bytes.len(),
        };
        self.bounds = Some((start, end));
        self.bounds
    }

    /// [`line_at_byte`] for this cursor's text.
    pub(crate) fn line_at_byte(&mut self, byte: usize) -> Option<&'a str> {
        let (start, end) = self.bounds(byte)?;
        let line = &self.text[start..end];
        // Only a line ending in `\n` loses a final `\r`, as in `lines()`.
        Some(if end < self.text.len() {
            line.strip_suffix('\r').unwrap_or(line)
        } else {
            line
        })
    }

    /// [`line_start_at_byte`] for this cursor's text.
    pub(crate) fn line_start_at_byte(&mut self, byte: usize) -> usize {
        match self.bounds(byte) {
            Some((start, _)) => start,
            None => line_start_at_byte(self.text, byte),
        }
    }

    /// The line holding `byte` up to, but not including, its `\n`: unlike
    /// [`Self::line_at_byte`], a `\r` before the `\n` is kept. Empty where
    /// `line_at_byte` returns `None`.
    pub(crate) fn raw_line_at_byte(&mut self, byte: usize) -> &'a str {
        match self.bounds(byte) {
            Some((start, end)) => &self.text[start..end],
            None => "",
        }
    }

    /// [`byte_offset_to_utf16_column`] for a slice of text that lives as
    /// long as the cursor.
    pub(crate) fn column(&mut self, line: &'a str, byte_offset: usize) -> u32 {
        if !same_slice(line, self.anchor_line) {
            self.anchor_line = line;
            self.anchor = ColumnAnchor::default();
        }
        self.anchor = self.anchor.seek(line, byte_offset);
        self.anchor.column()
    }

    /// The UTF-16 column of `byte` on its line:
    /// `byte_offset_to_utf16_column(line_at_byte(text, byte).unwrap_or(""),
    /// byte - line_start_at_byte(text, byte))`.
    pub(crate) fn column_at_byte(&mut self, byte: usize) -> u32 {
        let Some((start, _)) = self.bounds(byte) else {
            return 0;
        };
        match self.line_at_byte(byte) {
            Some(line) => self.column(line, byte - start),
            None => 0,
        }
    }

    /// [`utf16_len`] of a slice of text that lives as long as the cursor,
    /// computed once per slice.
    pub(crate) fn width(&mut self, line: &'a str) -> u32 {
        if !same_slice(line, self.width_line) {
            self.width_line = line;
            self.width = utf16_len(line);
        }
        self.width
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every string up to `max_len` characters drawn from `alphabet`.
    fn all_strings(alphabet: &[char], max_len: usize) -> Vec<String> {
        let mut out = vec![String::new()];
        let mut frontier = vec![String::new()];
        for _ in 0..max_len {
            let mut next = Vec::new();
            for s in &frontier {
                for &c in alphabet {
                    let mut t = s.clone();
                    t.push(c);
                    next.push(t);
                }
            }
            out.extend(next.iter().cloned());
            frontier = next;
        }
        out
    }

    /// Exhaustive oracle: for every byte offset of every short string over
    /// LF, CR, a BOM, a two-byte char, and ASCII, `line_at_byte` equals
    /// `lines().nth(row)` for that offset's row, and `line_start_at_byte`
    /// is that row's first byte. Covers CRLF, bare CR (mid-text and ending
    /// the last line), a trailing newline, an empty last line, empty text, and
    /// offsets inside multi-byte chars and past the end.
    #[test]
    fn line_at_byte_matches_lines_nth_for_every_offset() {
        for text in all_strings(&['a', 'é', '\u{FEFF}', '\r', '\n'], 6) {
            for byte in 0..=text.len() + 2 {
                let expected = if byte > text.len() {
                    None
                } else {
                    let row = text.as_bytes()[..byte]
                        .iter()
                        .filter(|&&b| b == b'\n')
                        .count();
                    text.lines().nth(row)
                };
                assert_eq!(
                    line_at_byte(&text, byte),
                    expected,
                    "text {text:?}, byte {byte}"
                );
                let clamped = byte.min(text.len());
                let row_start = text.as_bytes()[..clamped]
                    .iter()
                    .rposition(|&b| b == b'\n')
                    .map_or(0, |i| i + 1);
                assert_eq!(
                    line_start_at_byte(&text, byte),
                    row_start,
                    "text {text:?}, byte {byte}"
                );
            }
        }
    }

    /// `line_at_row_near` equals `lines().nth(row)` from every anchor, for
    /// rows before, at, and past the anchor's row and past the end.
    #[test]
    fn line_at_row_near_matches_lines_nth_from_every_anchor() {
        for text in all_strings(&['a', 'é', '\r', '\n'], 6) {
            for anchor_byte in 0..=text.len() {
                let anchor_row = text.as_bytes()[..anchor_byte]
                    .iter()
                    .filter(|&&b| b == b'\n')
                    .count();
                for row in 0..anchor_row + 4 {
                    assert_eq!(
                        line_at_row_near(&text, anchor_byte, anchor_row, row),
                        text.lines().nth(row),
                        "text {text:?}, anchor {anchor_byte}, row {row}"
                    );
                }
            }
        }
    }

    #[test]
    fn line_at_byte_edge_cases() {
        // CRLF endings lose the CR; the unterminated last line keeps a bare CR.
        assert_eq!(line_at_byte("ab\r\ncd\r", 1), Some("ab"));
        assert_eq!(line_at_byte("ab\r\ncd\r", 5), Some("cd\r"));
        // The phantom line after a trailing newline, and empty text.
        assert_eq!(line_at_byte("ab\n", 3), None);
        assert_eq!(line_at_byte("", 0), None);
        // An empty line between two newlines is a real line.
        assert_eq!(line_at_byte("a\n\nb", 2), Some(""));
        // A leading BOM stays on the first line, as `lines()` keeps it.
        assert_eq!(line_at_byte("\u{FEFF}x\ny", 3), Some("\u{FEFF}x"));
        // Past the end.
        assert_eq!(line_at_byte("ab", 3), None);
    }

    #[test]
    fn strip_leading_bom_removes_one_leading_feff() {
        assert_eq!(strip_leading_bom_for_scan("\u{FEFF}# x"), "# x");
    }

    #[test]
    fn strip_leading_bom_leaves_bomless_input_untouched() {
        assert_eq!(strip_leading_bom_for_scan("# x"), "# x");
    }

    #[test]
    fn strip_leading_bom_removes_only_the_first_bom() {
        // A second U+FEFF is a zero-width no-break space, not a BOM; keep it.
        assert_eq!(strip_leading_bom_for_scan("\u{FEFF}\u{FEFF}x"), "\u{FEFF}x");
    }

    #[test]
    fn strip_leading_bom_ignores_a_non_leading_feff() {
        assert_eq!(strip_leading_bom_for_scan("x\u{FEFF}"), "x\u{FEFF}");
    }

    #[test]
    fn lines_for_column0_scan_strips_only_the_first_line_bom() {
        // First line loses its BOM; a later U+FEFF (a ZWNBSP) is preserved.
        assert_eq!(
            lines_for_column0_scan("\u{FEFF}a\nb\n\u{FEFF}c"),
            vec!["a", "b", "\u{FEFF}c"]
        );
    }

    #[test]
    fn lines_for_column0_scan_handles_empty_and_bomless_input() {
        assert_eq!(lines_for_column0_scan(""), Vec::<&str>::new());
        assert_eq!(lines_for_column0_scan("a\nb"), vec!["a", "b"]);
    }

    /// Exhaustive oracle: on every short text over LF, CR, ASCII, a two-byte
    /// char, and an astral char (two UTF-16 units), every pair of successive
    /// queries to one cursor (forward, backward, inside a char, past the end,
    /// on another line) answers as the free functions do.
    #[test]
    fn utf16_cursor_matches_free_functions_for_every_query_pair() {
        for text in all_strings(&['a', 'é', '\u{1F600}', '\r', '\n'], 5) {
            let text = text.as_str();
            let offsets = 0..=text.len() + 1;
            for first in offsets.clone() {
                for second in offsets.clone() {
                    let mut cursor = Utf16Cursor::new(text);
                    for byte in [first, second] {
                        let line = line_at_byte(text, byte);
                        assert_eq!(cursor.line_at_byte(byte), line, "{text:?} {byte}");
                        assert_eq!(
                            cursor.line_start_at_byte(byte),
                            line_start_at_byte(text, byte)
                        );
                        if byte <= text.len() {
                            let start = line_start_at_byte(text, byte);
                            let raw_end =
                                text[start..].find('\n').map_or(text.len(), |i| start + i);
                            assert_eq!(cursor.raw_line_at_byte(byte), &text[start..raw_end]);
                            assert_eq!(
                                cursor.column_at_byte(byte),
                                byte_offset_to_utf16_column(line.unwrap_or(""), byte - start),
                                "{text:?} {first} {second}"
                            );
                        }
                    }
                }
            }
            for line in text.split('\n') {
                let mut cursor = Utf16Cursor::new(text);
                for first in 0..=line.len() + 1 {
                    for second in 0..=line.len() + 1 {
                        assert_eq!(
                            cursor.column(line, first),
                            byte_offset_to_utf16_column(line, first)
                        );
                        assert_eq!(
                            cursor.column(line, second),
                            byte_offset_to_utf16_column(line, second),
                            "{line:?} {first} {second}"
                        );
                        assert_eq!(cursor.width(line), utf16_len(line));
                    }
                }
            }
        }
    }
}
