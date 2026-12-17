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
}
