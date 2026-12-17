//! Lint suppression parsing.
//!
//! Recognised markers:
//! * `# raven: ignore` / `-next` / `-start` / `-end` / `-file` — Raven's
//!   primary suppression namespace (F2), optionally with a `[code]` selector.
//!   A `[code]` selector is enforced per rule: it parses to
//!   `LineSuppression::Codes` and `is_suppressed_code` matches against it, so
//!   `# raven: ignore[line-length]` suppresses only `line-length`.
//! * `# nolint` (or `# nolint: rule_a, rule_b`) — lintr-style line-level
//!   suppression on the same source line.
//! * `# nolint start` / `# nolint end` — lintr-style block suppression,
//!   inclusive of the start and end lines.
//! * `# @lsp-ignore` / `# @lsp-ignore-next` — permanent `@lsp-` aliases for
//!   `# raven: ignore` / `# raven: ignore-next`; they parse and behave
//!   identically (the `-next` form suppresses the *following* source line).
//!
//! The `# raven:` and `@lsp-` markers are classified by the shared grammar in
//! `cross_file::directive::classify_suppression_marker`, the same one the
//! analyzer track uses, so both tracks agree on which spellings count and
//! which lines they target (`-next`, block, and file forms must stand on their
//! own line). Only lintr's `# nolint` forms are parsed here.
//!
//! Same-line markers nested inside a commented-code line — `# x <- 1 # nolint`
//! — are also honoured via a parse-gated fallback (issue #242). The fallback
//! is motivated by and primarily benefits the `commented_code` rule, but is
//! deliberately rule-agnostic so suppression behaviour doesn't depend on
//! which lints happen to be enabled.
//!
//! Rule-name filters (the `: rule_a, rule_b` suffix on `# nolint`) are
//! enforced per rule — `# nolint: line_length` suppresses only the
//! `line_length` lint, leaving others in place. Both kebab-case and lintr
//! `snake_case` spellings are accepted.

use std::collections::{HashMap, HashSet};

use crate::cross_file::directive::{SuppressionKind, SuppressionMarker};
use crate::cross_file::types::LineSuppression;
use crate::linting::parse_gate::looks_like_code;

/// Pre-computed lint suppressions for a document: *what* each line suppresses
/// (blanket, or a set of codes). Code-scoped entries come from a `[code]`
/// selector (`# raven: ignore[line-length]`) or the lintr `# nolint: rule`
/// filter.
///
/// Storage is proportional to the markers, not to the lines they cover: a
/// block or file-wide marker is stored once as a line range with one code set,
/// and a lookup finds the range by binary search. Expanding each block onto
/// every line it covered stored N × M codes for an N-code marker over M lines,
/// and merging them per line was quadratic in N; a 3000-code block over 20,000
/// lines took minutes and gigabytes. A line's answer is the union of what
/// covers it, as before: its same-line and next-line markers, the block it
/// sits in, and the file-wide markers.
#[derive(Debug, Default)]
pub(crate) struct Suppressions {
    /// Same-line (`# nolint`, `# raven: ignore`) and next-line
    /// (`# raven: ignore-next`) markers, keyed by the line they target.
    lines: HashMap<u32, CodeFilter>,
    /// Block markers, sorted by `start` and disjoint: blocks don't nest (a
    /// start inside an open block is ignored), and each ends before the next
    /// one starts.
    blocks: Vec<BlockRange>,
    /// The union of every `# raven: ignore-file` marker; covers lines
    /// `0..line_count`.
    file: Option<CodeFilter>,
    /// The number of lines in the text (`str::lines`).
    line_count: u32,
}

/// A block suppression over the 0-based, inclusive lines `start..=end`.
#[derive(Debug)]
struct BlockRange {
    start: u32,
    end: u32,
    what: CodeFilter,
}

/// What a suppression covers: every rule, or the rules whose code (or one of
/// whose umbrella parents) is in a set of normalized codes. Answers as
/// [`LineSuppression::covers`] does for the same codes, without scanning the
/// list per lookup.
#[derive(Debug)]
enum CodeFilter {
    All,
    Codes(HashSet<String>),
}

impl CodeFilter {
    fn new(what: LineSuppression) -> Self {
        let mut filter = Self::Codes(HashSet::new());
        filter.add(what);
        filter
    }

    /// Union `what` into this filter; `All` is absorbing.
    fn add(&mut self, what: LineSuppression) {
        match (&mut *self, what) {
            (Self::All, _) => {}
            (slot, LineSuppression::All) => *slot = Self::All,
            (Self::Codes(set), LineSuppression::Codes(codes)) => set.extend(
                codes
                    .iter()
                    .map(|code| crate::diagnostic_code::normalize(code)),
            ),
        }
    }

    /// Does this filter cover the rule `rule_id`? Matches
    /// [`suppresses`](crate::diagnostic_code::suppresses): the code itself or
    /// one of its cascading parents must be listed.
    fn covers(&self, rule_id: &str) -> bool {
        let set = match self {
            Self::All => return true,
            Self::Codes(set) => set,
        };
        let mut code = crate::diagnostic_code::normalize(rule_id);
        loop {
            if set.contains(&code) {
                return true;
            }
            match crate::diagnostic_code::parent(&code) {
                Some(parent) => code = parent.to_string(),
                None => return false,
            }
        }
    }
}

impl Suppressions {
    /// The markers in the comments of `text`, whose tree is `root`. Unlike
    /// [`Self::from_text`], this doesn't read a marker spelled inside a
    /// multi-line string, and does read one after its closing quote.
    pub(crate) fn from_tree(text: &str, root: tree_sitter::Node<'_>) -> Self {
        Self::from_text(&crate::cross_file::directive::mask_multiline_strings(
            text, root,
        ))
    }

    /// Parse `# nolint` / `# raven:` / `# @lsp-ignore` markers out of `text`,
    /// line by line. Use [`Self::from_tree`] when the text has a tree.
    pub(crate) fn from_text(text: &str) -> Self {
        let mut out = Self::default();
        // The open block's start line and codes.
        let mut open_block: Option<(u32, LineSuppression)> = None;
        let mut line_count = 0u32;

        let add_line =
            |lines: &mut HashMap<u32, CodeFilter>, line: u32, what| match lines.get_mut(&line) {
                Some(existing) => existing.add(what),
                None => {
                    lines.insert(line, CodeFilter::new(what));
                }
            };

        for (idx, line) in text.lines().enumerate() {
            let line_no = idx as u32;
            line_count = line_no + 1;
            // A leading BOM is not part of the first line's text; strip it as
            // `parse_directives` does so line-anchored markers still match.
            let line = if idx == 0 {
                line.strip_prefix('\u{feff}').unwrap_or(line)
            } else {
                line
            };

            // Collapsing these inner `if`s into match guards would force a
            // wildcard arm and lose exhaustiveness over `NolintMarker` variants.
            #[allow(clippy::collapsible_match)]
            match find_marker(line) {
                Some(NolintMarker::Start(codes)) => {
                    if open_block.is_none() {
                        open_block = Some((line_no, codes));
                    }
                }
                Some(NolintMarker::End) => {
                    if let Some((start, codes)) = open_block.take() {
                        out.blocks.push(BlockRange {
                            start,
                            end: line_no,
                            what: CodeFilter::new(codes),
                        });
                    }
                }
                Some(NolintMarker::Line(codes)) => add_line(&mut out.lines, line_no, codes),
                Some(NolintMarker::NextLine(codes)) => add_line(&mut out.lines, line_no + 1, codes),
                Some(NolintMarker::File(codes)) => match &mut out.file {
                    Some(existing) => existing.add(codes),
                    None => out.file = Some(CodeFilter::new(codes)),
                },
                None => {}
            }
        }

        // Unterminated `nolint start` — treat as suppressing to EOF, matching
        // lintr's behavior so a missing `end` doesn't silently lose coverage.
        if let Some((start, codes)) = open_block {
            out.blocks.push(BlockRange {
                start,
                end: line_count - 1,
                what: CodeFilter::new(codes),
            });
        }
        out.line_count = line_count;
        out
    }

    /// The block covering `line`, if any.
    fn block_at(&self, line: u32) -> Option<&BlockRange> {
        let after = self.blocks.partition_point(|b| b.start <= line);
        let block = self.blocks[..after].last()?;
        (line <= block.end).then_some(block)
    }

    /// The file-wide markers, if any cover `line`.
    fn file_at(&self, line: u32) -> Option<&CodeFilter> {
        self.file.as_ref().filter(|_| line < self.line_count)
    }

    /// Is the given zero-indexed line suppressed for *any* rule? True when the
    /// line carries any suppression entry, blanket or code-scoped. Test-only
    /// helper; production code uses [`Suppressions::is_suppressed_code`].
    #[cfg(test)]
    pub(crate) fn is_suppressed(&self, line: u32) -> bool {
        self.lines.contains_key(&line)
            || self.block_at(line).is_some()
            || self.file_at(line).is_some()
    }

    /// Stored entries plus stored codes: what the representation costs.
    #[cfg(test)]
    fn storage_size(&self) -> usize {
        let size = |f: &CodeFilter| match f {
            CodeFilter::All => 1,
            CodeFilter::Codes(codes) => 1 + codes.len(),
        };
        self.lines.values().map(size).sum::<usize>()
            + self.blocks.iter().map(|b| size(&b.what)).sum::<usize>()
            + self.file.iter().map(size).sum::<usize>()
    }

    /// Is the given zero-indexed line suppressed for the lint rule `rule_id`
    /// (snake_case, e.g. `line_length`)? A blanket directive covers every rule;
    /// a code-scoped directive covers only rules whose code is
    /// [`suppresses`](crate::diagnostic_code::suppresses)-covered by one of its
    /// listed codes.
    pub(crate) fn is_suppressed_code(&self, line: u32, rule_id: &str) -> bool {
        self.lines.get(&line).is_some_and(|f| f.covers(rule_id))
            || self.block_at(line).is_some_and(|b| b.what.covers(rule_id))
            || self.file_at(line).is_some_and(|f| f.covers(rule_id))
    }
}

enum NolintMarker {
    Line(LineSuppression),
    Start(LineSuppression),
    End,
    /// `# raven: ignore-next` (alias `# @lsp-ignore-next`) — suppresses the
    /// line *after* the marker.
    NextLine(LineSuppression),
    /// `# raven: ignore-file` — suppresses every line in the file.
    File(LineSuppression),
}

/// Parse a lintr `: rule_a, rule_b` filter into a [`LineSuppression`]. `text` is
/// everything after the `nolint` keyword. Returns [`LineSuppression::All`] when
/// there is no `:` filter.
fn parse_colon_codes(text: &str) -> LineSuppression {
    let text = text.trim_start();
    match text.strip_prefix(':') {
        Some(rest) => codes_or_all(rest),
        None => LineSuppression::All,
    }
}

/// Split a comma-separated code body into a [`LineSuppression`], normalizing
/// each code to canonical kebab-case. Empty → [`LineSuppression::All`].
fn codes_or_all(body: &str) -> LineSuppression {
    let codes: Vec<String> = body
        .split(',')
        .map(crate::diagnostic_code::normalize)
        .filter(|c| !c.is_empty())
        .collect();
    if codes.is_empty() {
        LineSuppression::All
    } else {
        LineSuppression::Codes(codes)
    }
}

/// Scan a line for a `# nolint` marker (with optional `start`/`end` suffix).
///
/// Returns `None` if the marker doesn't appear, or if the `#` is inside a
/// string literal. String detection is intentionally simple — it tracks
/// single and double quotes within the same line. R lacks multi-line strings
/// in the common case, so this is good enough for an unobtrusive linter.
///
/// Falls back to [`find_inline_marker`] for the same-line-in-a-commented-code
/// shape (`# x <- 1 # nolint`).
fn find_marker(line: &str) -> Option<NolintMarker> {
    // `# raven:` / `@lsp-` markers share one grammar with the analyzer track,
    // so a spelling or position the analyzer rejects (e.g. a trailing
    // `x <- 1 # raven: ignore-next`) does not suppress lints either.
    let (hash_idx, outer_body) = first_hash_body(line)?;
    // Every `raven:` / `@lsp-` marker contains one of these literals; checking
    // them first keeps the regex grammar off ordinary comment lines (this scan
    // runs over every line of every linted file).
    if (outer_body.contains("raven:") || outer_body.contains("@lsp-"))
        && let Some(marker) =
            crate::cross_file::directive::classify_suppression_marker(line, Some(&line[hash_idx..]))
    {
        return Some(NolintMarker::from(marker));
    }
    lintr_marker(line).map(|(_, marker)| marker.into())
}

/// lintr's `# nolint` markers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LintrMarker {
    /// `# nolint` or `# nolint: rule_a, rule_b`: this line.
    Line(LineSuppression),
    /// `# nolint start`, with an optional rule filter.
    Start(LineSuppression),
    /// `# nolint end`.
    End,
}

impl From<LintrMarker> for NolintMarker {
    fn from(marker: LintrMarker) -> Self {
        match marker {
            LintrMarker::Line(what) => Self::Line(what),
            LintrMarker::Start(what) => Self::Start(what),
            LintrMarker::End => Self::End,
        }
    }
}

/// The lintr `# nolint` marker on `line`, as the lint track reads it, with
/// the byte offset of the `#` that opens the line's comment (for the nested
/// `# x <- 1 # nolint` shape, the outer one). The lint track tries
/// `# raven:` / `@lsp-` markers first, so a line holding one of those isn't
/// read for `nolint` there; callers check that first, as [`find_marker`] does.
pub(crate) fn lintr_marker(line: &str) -> Option<(usize, LintrMarker)> {
    let (hash_idx, outer_body) = first_hash_body(line)?;
    let marker = classify_nolint(outer_body).or_else(|| find_inline_marker(outer_body))?;
    Some((hash_idx, marker))
}

impl From<SuppressionMarker> for NolintMarker {
    fn from(marker: SuppressionMarker) -> Self {
        match marker.kind {
            SuppressionKind::SameLine => Self::Line(marker.what),
            SuppressionKind::NextLine => Self::NextLine(marker.what),
            SuppressionKind::BlockStart => Self::Start(marker.what),
            SuppressionKind::BlockEnd => Self::End,
            SuppressionKind::File => Self::File(marker.what),
        }
    }
}

/// Return the byte index of the first `#` outside any string literal and
/// the substring of `line` immediately after it. `None` if no such `#` exists.
fn first_hash_body(line: &str) -> Option<(usize, &str)> {
    let bytes = line.as_bytes();
    let mut i = 0;
    let mut in_single = false;
    let mut in_double = false;

    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' && (in_single || in_double) {
            i += 2;
            continue;
        }
        if !in_single && b == b'"' {
            in_double = !in_double;
        } else if !in_double && b == b'\'' {
            in_single = !in_single;
        } else if !in_single && !in_double && b == b'#' {
            return Some((i, &line[i + 1..]));
        }
        i += 1;
    }
    None
}

/// Fallback for the `# code-here # nolint` shape: a lintr marker nested inside
/// an outer commented-code line. Issue #242.
///
/// Pipeline:
/// 1. **Substring pre-filter** — return immediately unless the outer body
///    contains `nolint` as a literal substring. Short-circuits the vast
///    majority of prose comments before any parsing work.
/// 2. **Inner-`#` scan** — find the first `#` inside the outer body that is
///    not inside a string literal. The scan reuses the same single-/double-
///    quote bookkeeping as [`first_hash_body`].
/// 3. **Marker classify** — only treat the inner `#` as a marker if
///    [`classify_nolint`] recognises what follows it (`nolint`,
///    `nolint start`, `nolint end`, optionally with a rule filter).
/// 4. **Parse-gate** — require the prefix of the outer body (everything
///    between the outer `#` and the inner `#`) to parse as real R code. This
///    is the same gate `commented_code` uses; reusing it avoids accidentally
///    swallowing suppression-like text in prose comments.
///
/// The scan stops at the first inner `#`: a further-nested inner-inner marker
/// (`# foo # bar # nolint`) is intentionally not honoured.
///
/// `# raven: ignore` / `# @lsp-ignore` nested the same way never reach this
/// fallback: the shared marker grammar (see [`find_marker`]) already matches
/// their same-line form anywhere in the comment. Their `-next`, block, and
/// file forms must be standalone, so a nested one is not a marker.
fn find_inline_marker(body: &str) -> Option<LintrMarker> {
    if !body.contains("nolint") {
        return None;
    }

    let bytes = body.as_bytes();
    let mut i = 0;
    let mut in_single = false;
    let mut in_double = false;

    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' && (in_single || in_double) {
            i += 2;
            continue;
        }
        if !in_single && b == b'"' {
            in_double = !in_double;
        } else if !in_double && b == b'\'' {
            in_single = !in_single;
        } else if !in_single && !in_double && b == b'#' {
            // First candidate inner `#`. Classify what follows, parse-gate
            // the prefix, then commit — or give up.
            let marker = classify_nolint(&body[i + 1..])?;
            let prefix = &body[..i];
            let prefix_code = prefix.trim_start_matches(|c: char| c == '#' || c.is_whitespace());
            if looks_like_code(prefix_code) {
                return Some(marker);
            }
            return None;
        }
        i += 1;
    }
    None
}

/// Test-only re-export of [`first_hash_body`] so the cross-parser parity
/// property test in `cross_file::property_tests` can compare this scanner
/// against `directive::comment_region_outside_strings` directly. Kept in
/// lockstep by that test (see the parity doc comment on
/// `comment_region_outside_strings`).
#[cfg(test)]
pub(crate) fn first_hash_body_for_parity_test(line: &str) -> Option<(usize, &str)> {
    first_hash_body(line)
}

/// Classify a lintr `# nolint` marker (`nolint`, `nolint: rules`,
/// `nolint start[: rules]`, `nolint end`). `# raven:` / `@lsp-` markers are
/// classified by `cross_file::directive::classify_suppression_marker`.
fn classify_nolint(after_hash: &str) -> Option<LintrMarker> {
    // Strip an arbitrary run of leading whitespace and additional `#` chars
    // (people sometimes write `## nolint`).
    let trimmed = after_hash
        .trim_start_matches(|c: char| c == '#' || c.is_whitespace())
        .to_ascii_lowercase();
    let rest = matches_keyword(&trimmed, "nolint")?.trim_start();
    if let Some(after) = rest.strip_prefix("start") {
        // `# nolint start` or `# nolint start: rule_a, rule_b`.
        Some(LintrMarker::Start(parse_colon_codes(after)))
    } else if rest.starts_with("end") {
        Some(LintrMarker::End)
    } else {
        // Either bare `# nolint` or `# nolint: rule_a, rule_b`.
        Some(LintrMarker::Line(parse_colon_codes(rest)))
    }
}

/// Match `keyword` as a word in `haystack`: the keyword must appear as a
/// prefix and the next character (if any) must be a non-identifier byte. This
/// prevents `nolinter` or `@lsp-ignored` from matching `nolint` /
/// `@lsp-ignore` — mirroring the strictness of the directive parser at
/// `cross_file/directive.rs` for `# @lsp-ignore`.
///
/// `pub(crate)` so other rules that need a conservative "is this comment a
/// suppression/directive marker" test (e.g. the indentation rule's aligned-
/// comment exemption) can reuse the same boundary discipline instead of
/// re-approximating it and drifting out of sync with [`classify_nolint`].
pub(crate) fn matches_keyword<'a>(haystack: &'a str, keyword: &str) -> Option<&'a str> {
    let rest = haystack.strip_prefix(keyword)?;
    match rest.as_bytes().first() {
        // EOL, whitespace, colon, `-` (used by `@lsp-ignore-next` and
        // `# nolint:`), or `[` (the `[code]` selector). Anything else means we
        // matched the middle of an unrelated word.
        None => Some(rest),
        Some(b) => {
            let c = *b as char;
            if c.is_whitespace() || c == ':' || c == '-' || c == '[' {
                Some(rest)
            } else {
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `docs/directives.md`: the `-next`, block, and file forms must stand on
    /// their own line; a trailing one is silently ignored, on the lint track
    /// exactly as on the analyzer track.
    #[test]
    fn trailing_next_block_and_file_markers_do_not_suppress_lints() {
        for marker in [
            "# raven: ignore-next",
            "# @lsp-ignore-next",
            "# raven: ignore-start",
            "# raven: ignore-file",
        ] {
            let text = format!("x <- 1 {marker}\ny = 2\nz = 3\n");
            let s = Suppressions::from_text(&text);
            assert!(
                !s.is_suppressed(1) && !s.is_suppressed(2),
                "trailing {marker:?} must not suppress later lines"
            );
        }
    }

    #[test]
    fn first_line_marker_after_bom_still_suppresses() {
        let s = Suppressions::from_text("\u{feff}# raven: ignore-next\ny = 2\n");
        assert!(s.is_suppressed(1));
        let s = Suppressions::from_text("\u{feff}# raven: ignore-file\ny = 2\n");
        assert!(s.is_suppressed(1));
    }

    /// Spellings the analyzer rejects must not suppress lints either.
    #[test]
    fn non_canonical_next_spellings_do_not_suppress_lints() {
        for marker in [
            "# raven: ignore next",
            "# @lsp-ignore next",
            "# @lsp-ignore: next",
        ] {
            let s = Suppressions::from_text(&format!("{marker}\ny = 2\n"));
            assert!(!s.is_suppressed(1), "{marker:?} must not suppress line 1");
        }
    }

    fn from_tree(text: &str) -> Suppressions {
        let tree = crate::parser_pool::with_parser(|parser| parser.parse(text, None)).unwrap();
        Suppressions::from_tree(text, tree.root_node())
    }

    /// A block marker spelled inside a multi-line string doesn't close (or
    /// open) a block, whichever family it is (issue #886).
    #[test]
    fn markers_inside_multiline_strings_are_not_markers() {
        for (start, fake, end) in [
            ("# nolint start", "# nolint end", "# nolint end"),
            ("# nolint start", "# raven: ignore-end", "# nolint end"),
            (
                "# raven: ignore-start",
                "# nolint end",
                "# raven: ignore-end",
            ),
            (
                "# raven: ignore-start",
                "# raven: ignore-end",
                "# raven: ignore-end",
            ),
        ] {
            let text =
                format!("{start}\nx <- \"hello\n{fake}\nworld\"\nprint(T)\n{end}\nprint(T)\n");
            let s = from_tree(&text);
            for line in 0..=5 {
                assert!(s.is_suppressed(line), "{start:?}/{fake:?}: line {line}");
            }
            assert!(!s.is_suppressed(6), "{start:?}/{fake:?}");
            // The line-by-line reader alone ends the block inside the string.
            assert!(!Suppressions::from_text(&text).is_suppressed(4));
        }
        let s = from_tree("# NOLINT START\nx = \"\n# NOLINT END\n\"\ny = 1\n");
        assert!(
            s.is_suppressed(4),
            "uppercase markers are read the same way"
        );
        let s = from_tree("x <- \"\n# nolint start\n\"\ny = 1\n");
        assert!(!s.is_suppressed(3));
        let s = from_tree("x <- r\"(\n# nolint\n)\"\n");
        assert!(!s.is_suppressed(1));
    }

    /// A real comment after a multi-line string's closing quote is read, and
    /// a block marker there isn't on its own line.
    #[test]
    fn markers_after_a_multiline_strings_closing_quote() {
        let s = from_tree("x = \"a\nb\" # nolint\ny = 2\n");
        assert!(s.is_suppressed(1));
        assert!(!s.is_suppressed(0));
        assert!(!s.is_suppressed(2));
        let s = from_tree("x = \"a\nb\" # raven: ignore-start\ny = 2\n");
        assert!(!s.is_suppressed(2));
    }

    #[test]
    fn line_marker_suppresses_only_its_line() {
        let s = Suppressions::from_text("x = 1\ny = 2 # nolint\nz = 3\n");
        assert!(!s.is_suppressed(0));
        assert!(s.is_suppressed(1));
        assert!(!s.is_suppressed(2));
    }

    #[test]
    fn block_marker_suppresses_inclusive_range() {
        let s = Suppressions::from_text("a\n# nolint start\nb\nc\n# nolint end\nd\n");
        assert!(!s.is_suppressed(0));
        assert!(s.is_suppressed(1));
        assert!(s.is_suppressed(2));
        assert!(s.is_suppressed(3));
        assert!(s.is_suppressed(4));
        assert!(!s.is_suppressed(5));
    }

    #[test]
    fn unterminated_block_extends_to_eof() {
        let s = Suppressions::from_text("a\n# nolint start\nb\nc\n");
        assert!(!s.is_suppressed(0));
        assert!(s.is_suppressed(1));
        assert!(s.is_suppressed(2));
        assert!(s.is_suppressed(3));
    }

    #[test]
    fn marker_inside_string_does_not_suppress() {
        // `#` is inside a string literal — must not be parsed as a comment.
        let s = Suppressions::from_text("x <- \"# nolint\"\n");
        assert!(!s.is_suppressed(0));
    }

    #[test]
    fn rule_filter_suffix_is_recognized() {
        let s = Suppressions::from_text("x = 1 # nolint: line_length, no_tab\n");
        assert!(s.is_suppressed(0));
    }

    #[test]
    fn lsp_ignore_suppresses_current_line() {
        let s = Suppressions::from_text("x = 1 # @lsp-ignore\ny = 2\n");
        assert!(s.is_suppressed(0));
        assert!(!s.is_suppressed(1));
    }

    #[test]
    fn lsp_ignore_next_suppresses_following_line() {
        let s = Suppressions::from_text("# @lsp-ignore-next\nx = 1\ny = 2\n");
        assert!(!s.is_suppressed(0));
        assert!(s.is_suppressed(1));
        assert!(!s.is_suppressed(2));
    }

    #[test]
    fn typo_lsp_ignored_does_not_suppress() {
        // `@lsp-ignored` must not be parsed as `@lsp-ignore` — otherwise a
        // typo silently swallows the lint instead of producing it.
        let s = Suppressions::from_text("x = 1 # @lsp-ignored\n");
        assert!(!s.is_suppressed(0));
    }

    #[test]
    fn typo_nolinter_does_not_suppress() {
        let s = Suppressions::from_text("x = 1 # nolinter\n");
        assert!(!s.is_suppressed(0));
    }

    #[test]
    fn inline_nolint_in_commented_code_line_suppresses() {
        // The body of the outer comment is `x <- 1 # nolint`. The interior
        // `# nolint` should be treated as a marker because the prefix `x <- 1`
        // parses as real R code (issue #242).
        let s = Suppressions::from_text("# x <- 1 # nolint\n");
        assert!(s.is_suppressed(0));
    }

    #[test]
    fn inline_nolint_with_rule_filter_suppresses() {
        let s = Suppressions::from_text("# x <- 1 # nolint: commented_code\n");
        assert!(s.is_suppressed(0));
    }

    #[test]
    fn inline_nolint_start_end_brackets_block() {
        let src = "# x <- 1 # nolint start\n# y <- 2\n# z <- 3 # nolint end\n";
        let s = Suppressions::from_text(src);
        assert!(s.is_suppressed(0));
        assert!(s.is_suppressed(1));
        assert!(s.is_suppressed(2));
    }

    #[test]
    fn inline_lsp_ignore_in_commented_code_line_suppresses() {
        let s = Suppressions::from_text("# x <- 1 # @lsp-ignore\n");
        assert!(s.is_suppressed(0));
    }

    #[test]
    fn inline_marker_inside_string_literal_does_not_suppress() {
        // The interior `# nolint` is inside a string in the commented-out
        // code, so it must NOT be treated as a marker.
        let s = Suppressions::from_text("# x <- \"# nolint\"\n");
        assert!(!s.is_suppressed(0));
    }

    #[test]
    fn inline_marker_inside_prose_comment_does_not_suppress() {
        // The prefix `talking about nolint here` is prose, not code, so the
        // parse-gate should reject the fallback and leave the line unsuppressed.
        let s = Suppressions::from_text("# talking about nolint here # nolint\n");
        assert!(!s.is_suppressed(0));
    }

    #[test]
    fn prose_comment_mentioning_nolint_without_inner_hash_does_not_suppress() {
        let s = Suppressions::from_text("# this comment mentions nolint but no second hash\n");
        assert!(!s.is_suppressed(0));
    }

    // Issue #346: a raw leading U+FEFF (BOM) must not hide a first-line nolint
    // marker. This already holds because `first_hash_body` scans bytes for the
    // first `#` and skips the BOM's bytes, but the marker scan is column-0
    // sensitive in spirit, so guard it against regression.
    #[test]
    fn bom_prefixed_nolint_marker_on_first_line_suppresses() {
        let s = Suppressions::from_text("\u{FEFF}x = 1 # nolint\n");
        assert!(s.is_suppressed(0));
    }

    #[test]
    fn bom_prefixed_nolint_start_on_first_line_opens_block() {
        let s = Suppressions::from_text("\u{FEFF}# nolint start\nx = 1\n# nolint end\n");
        assert!(s.is_suppressed(0));
        assert!(s.is_suppressed(1));
        assert!(s.is_suppressed(2));
    }

    #[test]
    fn inline_lsp_ignore_next_is_not_honoured() {
        // `@lsp-ignore-next` semantically points at the *following* line.
        // Honouring it inline would silently suppress a neighbouring line
        // while leaving the user's commented-code line still flagged — worse
        // than not honouring it at all. The inline fallback is for same-line
        // markers only.
        let s = Suppressions::from_text("# x <- 1 # @lsp-ignore-next\ny <- 2\n");
        assert!(!s.is_suppressed(0));
        assert!(!s.is_suppressed(1));
    }

    // ---- F2: `# raven:` primary suppression namespace (lint track) ----

    #[test]
    fn raven_ignore_suppresses_current_line() {
        let s = Suppressions::from_text("x = 1 # raven: ignore\ny = 2\n");
        assert!(s.is_suppressed(0));
        assert!(!s.is_suppressed(1));
    }

    #[test]
    fn raven_ignore_with_code_selector_suppresses_line() {
        let s = Suppressions::from_text("x = 1 # raven: ignore[line-length]\n");
        assert!(s.is_suppressed(0));
    }

    #[test]
    fn raven_ignore_next_suppresses_following_line() {
        let s = Suppressions::from_text("# raven: ignore-next\nx = 1\ny = 2\n");
        assert!(!s.is_suppressed(0));
        assert!(s.is_suppressed(1));
        assert!(!s.is_suppressed(2));
    }

    #[test]
    fn raven_ignore_start_end_brackets_block() {
        let src = "a\n# raven: ignore-start\nb\nc\n# raven: ignore-end\nd\n";
        let s = Suppressions::from_text(src);
        assert!(!s.is_suppressed(0));
        assert!(s.is_suppressed(1));
        assert!(s.is_suppressed(2));
        assert!(s.is_suppressed(3));
        assert!(s.is_suppressed(4));
        assert!(!s.is_suppressed(5));
    }

    #[test]
    fn raven_ignore_file_suppresses_every_line() {
        let s = Suppressions::from_text("# raven: ignore-file\nx = 1\ny = 2\nz = 3\n");
        assert!(s.is_suppressed(0));
        assert!(s.is_suppressed(1));
        assert!(s.is_suppressed(2));
        assert!(s.is_suppressed(3));
    }

    #[test]
    fn raven_ignore_file_with_code_selector_suppresses_every_line() {
        let s = Suppressions::from_text("# raven: ignore-file[object-name]\nx = 1\n");
        assert!(s.is_suppressed(0));
        assert!(s.is_suppressed(1));
    }

    #[test]
    fn typo_ravenous_does_not_suppress() {
        let s = Suppressions::from_text("x = 1 # ravenous appetite\n");
        assert!(!s.is_suppressed(0));
    }

    /// CodeRabbit: a typo like `# raven: ignore-filed` must NOT prefix-match
    /// `file` and escalate to a whole-file suppression.
    #[test]
    fn typo_ignore_filed_does_not_suppress_file() {
        let s = Suppressions::from_text("# raven: ignore-filed\nx = 1\ny = 2\n");
        assert!(!s.is_suppressed(0));
        assert!(!s.is_suppressed(1));
        assert!(!s.is_suppressed(2));
    }

    /// An unterminated `[...` selector must be rejected, not treated as a
    /// blanket suppression.
    #[test]
    fn unterminated_bracket_selector_does_not_suppress() {
        let s = Suppressions::from_text("x = 1 # raven: ignore[object-name\n");
        assert!(!s.is_suppressed(0));
        let s2 = Suppressions::from_text("x = 1 # @lsp-ignore[object-name\n");
        assert!(!s2.is_suppressed(0));
    }

    /// An unknown action word is rejected rather than silently blanketing.
    #[test]
    fn unknown_raven_action_does_not_suppress() {
        let s = Suppressions::from_text("# raven: ignore-frobnicate\nx = 1\n");
        assert!(!s.is_suppressed(0));
        assert!(!s.is_suppressed(1));
    }

    #[test]
    fn raven_without_namespace_colon_does_not_suppress() {
        // A prose comment that happens to start with "raven" but is not a
        // `raven:` directive must not suppress.
        let s = Suppressions::from_text("x = 1 # raven is a static analyzer\n");
        assert!(!s.is_suppressed(0));
    }

    // ---- F2: per-code (`[code]`) lint suppression ----

    use crate::linting::rule_ids;

    #[test]
    fn code_selector_targets_only_the_named_rule() {
        let s = Suppressions::from_text("x = 1 # raven: ignore[line-length]\n");
        assert!(s.is_suppressed_code(0, rule_ids::LINE_LENGTH));
        assert!(!s.is_suppressed_code(0, rule_ids::OBJECT_NAME));
    }

    #[test]
    fn bare_ignore_blankets_all_rules() {
        let s = Suppressions::from_text("x = 1 # raven: ignore\n");
        assert!(s.is_suppressed_code(0, rule_ids::LINE_LENGTH));
        assert!(s.is_suppressed_code(0, rule_ids::OBJECT_NAME));
    }

    #[test]
    fn code_selector_accepts_snake_case_spelling() {
        // A user who writes the lintr snake_case rule id is honored.
        let s = Suppressions::from_text("x = 1 # raven: ignore[line_length]\n");
        assert!(s.is_suppressed_code(0, rule_ids::LINE_LENGTH));
    }

    #[test]
    fn nolint_rule_filter_is_now_honored_per_rule() {
        // The lintr `# nolint: rule` filter now targets that rule only.
        let s = Suppressions::from_text("x = 1 # nolint: line_length\n");
        assert!(s.is_suppressed_code(0, rule_ids::LINE_LENGTH));
        assert!(!s.is_suppressed_code(0, rule_ids::OBJECT_NAME));
    }

    #[test]
    fn nolint_bare_blankets_all_rules() {
        let s = Suppressions::from_text("x = 1 # nolint\n");
        assert!(s.is_suppressed_code(0, rule_ids::LINE_LENGTH));
        assert!(s.is_suppressed_code(0, rule_ids::OBJECT_NAME));
    }

    #[test]
    fn lsp_ignore_with_code_selector_targets_only_named_rule() {
        let s = Suppressions::from_text("x = 1 # @lsp-ignore[object-name]\n");
        assert!(s.is_suppressed_code(0, rule_ids::OBJECT_NAME));
        assert!(!s.is_suppressed_code(0, rule_ids::LINE_LENGTH));
    }

    #[test]
    fn raven_ignore_next_with_code_selector_targets_following_line() {
        let s = Suppressions::from_text("# raven: ignore-next[line-length]\nx = 1\n");
        assert!(s.is_suppressed_code(1, rule_ids::LINE_LENGTH));
        assert!(!s.is_suppressed_code(1, rule_ids::OBJECT_NAME));
    }

    #[test]
    fn multiple_codes_in_one_selector() {
        let s = Suppressions::from_text("x = 1 # raven: ignore[line-length, object-name]\n");
        assert!(s.is_suppressed_code(0, rule_ids::LINE_LENGTH));
        assert!(s.is_suppressed_code(0, rule_ids::OBJECT_NAME));
        assert!(!s.is_suppressed_code(0, rule_ids::NO_TAB));
    }

    // ---- Storage proportional to markers, not lines × codes ----

    /// A block or file marker stores its code list once, however many lines
    /// it covers. Expanding it onto every line stored N × M strings and
    /// merged each line twice, which took minutes and gigabytes for a 3000-code
    /// marker over 20,000 lines.
    #[test]
    fn long_code_lists_are_stored_once_per_marker() {
        let codes: Vec<String> = (0..300).map(|i| format!("c{i}")).collect();
        let codes = codes.join(",");
        let body = "x <- 1\n".repeat(2000);
        for text in [
            format!("# raven: ignore-start[{codes}]\n{body}# raven: ignore-end\n"),
            format!("# nolint start: {codes}\n{body}# nolint end\n"),
            format!("# nolint start: {codes}\n{body}"),
            format!("# raven: ignore-file[{codes}]\n{body}"),
        ] {
            let s = Suppressions::from_text(&text);
            assert!(
                s.storage_size() <= 2 * 300,
                "{}: storage {} for one 300-code marker",
                text.lines().next().unwrap().get(..30).unwrap(),
                s.storage_size()
            );
            assert!(s.is_suppressed_code(1000, "c299"));
            assert!(!s.is_suppressed_code(1000, rule_ids::LINE_LENGTH));
        }
    }

    // ---- Range representation answers exactly as the old expansion ----

    /// The pre-range expansion, kept as the oracle: every suppressed line maps
    /// to the union of what covers it.
    fn expanded(text: &str) -> HashMap<u32, LineSuppression> {
        let mut suppressed: HashMap<u32, LineSuppression> = HashMap::new();
        let mut in_block = false;
        let mut block_start: Option<u32> = None;
        let mut block_codes = LineSuppression::All;
        let mut file_level: Option<LineSuppression> = None;
        let insert = |map: &mut HashMap<u32, LineSuppression>, line: u32, what: LineSuppression| {
            map.entry(line)
                .and_modify(|e| e.merge(what.clone()))
                .or_insert(what);
        };
        for (idx, line) in text.lines().enumerate() {
            let line_no = idx as u32;
            let line = if idx == 0 {
                line.strip_prefix('\u{feff}').unwrap_or(line)
            } else {
                line
            };
            match find_marker(line) {
                Some(NolintMarker::Start(codes)) => {
                    if !in_block {
                        in_block = true;
                        block_start = Some(line_no);
                        block_codes = codes;
                    }
                }
                Some(NolintMarker::End) => {
                    if in_block {
                        let start = block_start.unwrap_or(line_no);
                        for l in start..=line_no {
                            insert(&mut suppressed, l, block_codes.clone());
                        }
                        in_block = false;
                        block_start = None;
                        block_codes = LineSuppression::All;
                    }
                }
                Some(NolintMarker::Line(codes)) => insert(&mut suppressed, line_no, codes),
                Some(NolintMarker::NextLine(codes)) => insert(&mut suppressed, line_no + 1, codes),
                Some(NolintMarker::File(codes)) => match &mut file_level {
                    Some(existing) => existing.merge(codes),
                    None => file_level = Some(codes),
                },
                None => {}
            }
            if in_block {
                insert(&mut suppressed, line_no, block_codes.clone());
            }
        }
        let total_lines = text.lines().count() as u32;
        if in_block && let Some(start) = block_start {
            for l in start..total_lines {
                insert(&mut suppressed, l, block_codes.clone());
            }
        }
        if let Some(codes) = file_level {
            for l in 0..total_lines {
                insert(&mut suppressed, l, codes.clone());
            }
        }
        suppressed
    }

    /// Codes a marker may list or a lookup may ask about: lint rules in both
    /// spellings, a cascading child and its umbrella, and unknown codes.
    const CODE_UNIVERSE: &[&str] = &[
        "line_length",
        "line-length",
        "NO_TAB",
        "object-name",
        "syntax-error",
        "unclosed-paren",
        "package-not-installed",
        "package-outside-active-library",
        "c1",
        "c2",
    ];

    fn assert_same_as_expanded(text: &str) {
        let s = Suppressions::from_text(text);
        let oracle = expanded(text);
        let total = text.lines().count() as u32;
        for line in 0..total + 3 {
            assert_eq!(
                s.is_suppressed(line),
                oracle.contains_key(&line),
                "line {line} of {text:?}"
            );
            for code in CODE_UNIVERSE {
                assert_eq!(
                    s.is_suppressed_code(line, code),
                    oracle.get(&line).is_some_and(|w| w.covers(Some(code))),
                    "line {line}, code {code:?} of {text:?}"
                );
            }
        }
    }

    #[test]
    fn ranges_answer_as_the_expansion_on_marker_mixes() {
        for text in [
            "",
            "x\n",
            "# nolint start\na\n# nolint start: c1\nb\n# nolint end\nc\n# nolint end\nd\n",
            "# raven: ignore-start[c1]\na\n# nolint end\nb\n# nolint start: line_length\nc\n",
            "a # nolint: c2\n# raven: ignore-next[no-tab]\n# raven: ignore-file[syntax-error]\n",
            "# raven: ignore-file[c1]\n# raven: ignore-file[c2]\n# raven: ignore-file\nx\n",
            "# raven: ignore-start[unclosed-paren]\na # nolint: package-not-installed\n\
             # raven: ignore-next[c1]\n# raven: ignore-end\nb\n# raven: ignore-next",
            "\u{feff}# nolint start: c1, C2\na\n# @lsp-ignore-next[object_name]\nb\n",
            "# nolint end\n# raven: ignore-end\na # raven: ignore[c1]\n# raven: ignore-next\n",
            "# x <- 1 # nolint start\n# y <- 2\n# z <- 3 # nolint end\nw\n",
        ] {
            assert_same_as_expanded(text);
        }
    }

    const MARKER_LINES: &[&str] = &[
        "x <- 1",
        "y = 2 # nolint",
        "y = 2 # nolint: line_length, c1",
        "# nolint start",
        "# nolint start: c2, no_tab",
        "# nolint end",
        "z # raven: ignore",
        "z # raven: ignore[package-not-installed]",
        "# raven: ignore-next",
        "# raven: ignore-next[c1]",
        "# @lsp-ignore-next[syntax-error]",
        "# raven: ignore-start",
        "# raven: ignore-start[unclosed-paren, c1]",
        "# raven: ignore-end",
        "# raven: ignore-file[c2]",
        "# raven: ignore-file[package-outside-active-library]",
        "# raven: ignore-file",
        "# x <- 1 # nolint: object_name",
    ];

    proptest::proptest! {
        #[test]
        fn ranges_answer_as_the_expansion(
            picks in proptest::collection::vec(0..MARKER_LINES.len(), 0..24),
            trailing_newline in proptest::bool::ANY,
        ) {
            let mut text = picks
                .iter()
                .map(|&i| MARKER_LINES[i])
                .collect::<Vec<_>>()
                .join("\n");
            if trailing_newline {
                text.push('\n');
            }
            assert_same_as_expanded(&text);
        }
    }

    #[test]
    fn block_with_code_selector_targets_only_named_rule() {
        let s = Suppressions::from_text(
            "# raven: ignore-start[line-length]\nx = 1\ny = 2\n# raven: ignore-end\n",
        );
        assert!(s.is_suppressed_code(1, rule_ids::LINE_LENGTH));
        assert!(!s.is_suppressed_code(1, rule_ids::OBJECT_NAME));
    }
}
