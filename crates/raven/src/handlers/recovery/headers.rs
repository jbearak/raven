//! Verify a suspected parameter-list fault against the grammar before
//! replacing any of the reports from the body it swallowed.

use super::{before_token, expects_header_paren, follows_function, needs_operand};
use crate::{
    handlers::{self, byte_offset_to_position as position},
    parser_pool, utf16,
};
use std::collections::BTreeSet;
use tower_lsp::lsp_types::{Diagnostic, DiagnosticSeverity, NumberOrString, Position, Range};
use tree_sitter::Node;

/// Original byte offsets. A missing closer goes at the body brace.
/// A comma or placeholder operand is inserted before an existing closer.
struct Header {
    open: usize,
    close: usize,
    at: usize,
    token: char,
}

fn report(range: Range, message: &str) -> Diagnostic {
    Diagnostic {
        range,
        message: message.into(),
        severity: Some(DiagnosticSeverity::ERROR),
        code: Some(NumberOrString::String(
            crate::diagnostic_code::SYNTAX_ERROR.into(),
        )),
        ..Default::default()
    }
}

const MISMATCHED_PAREN: &str = "Mismatched brackets: `(` opened here; close with `)` not `]`.";

impl Header {
    fn replaces(&self, text: &str) -> bool {
        text.as_bytes()[self.at] == b']' && self.token == ')'
    }

    fn diagnostic(
        &self,
        text: &str,
        tokens: &[usize],
        position: impl Fn(usize) -> Position,
    ) -> Diagnostic {
        let at = position(self.at);
        if self.replaces(text) {
            return report(Range::new(at, position(self.at + 1)), MISMATCHED_PAREN);
        }
        let start = position(self.open);
        let index = tokens.partition_point(|&at| at < self.at);
        let message = match self.token {
            ',' => "Missing comma between parameters",
            '0' => "Missing default expression",
            // Only the parameters count, not trivia before the body.
            _ if position(before_token(text, tokens, index).len()).line > start.line => "Missing )",
            _ => {
                let first = text[utf16::line_start_at_byte(text, self.open)..]
                    .lines()
                    .next()
                    .unwrap();
                let end =
                    Position::new(start.line, handlers::end_of_meaningful_content(first)).min(at);
                return report(Range::new(start, end), "Unclosed `(`: missing matching `)`");
            }
        };
        report(Range::new(at, at), message)
    }
}

/// A brace at parameter depth can begin the body, or be part of a
/// default. A preceding operator or control header still needs its operand.
/// Remember the innermost list first, including inside another default.
fn candidates(root: Node, text: &str, tokens: &[usize]) -> Vec<Header> {
    let bytes = text.as_bytes();
    let mut stack = Vec::new();
    let mut headers = Vec::new();
    let mut body_after = None;
    let mut braces = 0usize;
    let mut has_formals = false;
    for (i, &at) in tokens.iter().enumerate() {
        match bytes[at] {
            b'{' => {
                braces += 1;
                if headers.len() < 2
                    && let Some(&(open, true, _)) = stack.last()
                    && let code = before_token(text, tokens, i)
                    && (code.len() == open + 1 || !needs_operand(code))
                    && body_after != Some(code.len())
                {
                    headers.push(Header {
                        open,
                        close: at,
                        at,
                        token: ')',
                    });
                    stack.pop();
                }
                stack.push((at, false, false));
            }
            b'(' => {
                let prefix = before_token(text, tokens, i);
                stack.push((at, follows_function(prefix), expects_header_paren(prefix)));
            }
            b'[' => stack.push((at, false, false)),
            b'}' if braces == 0 => return Vec::new(),
            b')' | b']' | b'}' => {
                if bytes[at] == b'}' {
                    braces -= 1;
                }
                let Some((open, function, header)) = stack.pop() else {
                    continue;
                };
                if bytes[open] != b'(' {
                    continue;
                }
                body_after = header.then_some(at + 1);
                if !function || headers.len() == 2 {
                    continue;
                }
                if bytes[at] == b']' {
                    headers.push(Header {
                        open,
                        close: at,
                        at,
                        token: ')',
                    });
                } else if bytes[at] == b')' {
                    let code = before_token(text, tokens, i);
                    if needs_operand(code) && !code.ends_with(['(', ',']) {
                        headers.push(Header {
                            open,
                            close: at,
                            at,
                            token: '0',
                        });
                    } else {
                        has_formals = true;
                    }
                }
            }
            _ => {}
        }
    }
    if braces != 0 {
        headers.clear();
    } else if has_formals
        && headers.is_empty()
        && let Some(error) = handlers::find_innermost_error(root)
        && let Some(params) = error.parent()
        && params.kind() == "parameters"
        && error.end_byte() < params.end_byte() - 1
    {
        headers.push(Header {
            open: params.start_byte(),
            close: params.end_byte() - 1,
            at: error.end_byte(),
            token: ',',
        });
    }
    headers
}

/// At most two header edits, in source order. Check that each new closer
/// belongs to precisely the expected parameters, including nested lists.
/// At most three parses: one header trial and two secondary checks.
/// None starts recovery again.
/// The header trial, never a speculative secondary edit, supplies
/// assignment targets. Undo insertions left to right in original
/// coordinates. Neither the inserted bytes nor replacements add rows.
pub(super) fn confirm(
    root: Node,
    text: &str,
    tokens: &[usize],
    original: &[Diagnostic],
    mut independent: BTreeSet<Position>,
    position: impl Fn(usize) -> Position,
    targets: &mut Option<(&mut Vec<handlers::AssignmentTarget>, bool)>,
) -> Option<Vec<Diagnostic>> {
    let headers = candidates(root, text, tokens);
    if headers.is_empty() {
        return None;
    }
    let mut source = text.to_owned();
    let mut insertions = Vec::new();
    for header in &headers {
        let at = header.at + insertions.len();
        if header.replaces(text) {
            source.replace_range(at..at + 1, ")");
        } else {
            source.insert(at, header.token);
            insertions.push(header.at);
        }
    }
    let tree = parser_pool::parse_r(&source).ok()?;
    let trial = tree.root_node();
    let mut definition = None;
    for h in &headers {
        let start = h.open + insertions.partition_point(|&at| at < h.open);
        let end = h.close
            + 1
            + insertions.partition_point(|&at| at < h.close || (at == h.close && h.token != ')'));
        let params = trial.named_descendant_for_byte_range(start, end)?;
        if params.kind() != "parameters"
            || params.has_error()
            || params.byte_range() != (start..end)
        {
            return None;
        }
        definition = params.parent();
    }
    let mut reports = handlers::syntax_in_tree(trial, &source);
    if trial.has_error() {
        if headers.iter().any(|h| h.token == ',') {
            return None;
        }
        confirm_remaining(trial, &source, &mut reports, definition?, original)?;
    }
    let mut result: Vec<_> = headers
        .iter()
        .map(|h| h.diagnostic(text, tokens, &position))
        .collect();
    for &at in &insertions {
        let pos = position(at);
        for d in &mut reports {
            for p in [&mut d.range.start, &mut d.range.end] {
                if p.line == pos.line && p.character > pos.character {
                    p.character -= 1;
                }
            }
        }
    }
    let spans: Vec<_> = headers
        .iter()
        .map(|h| position(h.open)..=position(h.close))
        .collect();
    if !independent.is_empty() {
        for d in &reports {
            independent.remove(&d.range.start);
        }
        result.extend(
            original
                .iter()
                .filter(|d| {
                    independent.contains(&d.range.start)
                        && !spans.iter().any(|span| span.contains(&d.range.start))
                })
                .cloned(),
        );
    }
    result.extend(reports);
    // Compare the final rows, including reports from clean suffixes, before
    // committing either diagnostics or assignment targets. Header edits
    // shift columns but never rows. Bound the comparison like the first pass.
    let mut missing = super::fault_rows(original)?;
    let mut same_rows = true;
    for d in &result {
        same_rows &= missing.remove(&d.range.start.line).is_some();
    }
    same_rows &= missing.is_empty();
    missing.retain(|row, _| {
        !spans
            .iter()
            .any(|s| (s.start().line..=s.end().line).contains(row))
    });
    for (row, line) in source.lines().enumerate() {
        if missing.is_empty() {
            break;
        }
        if missing.remove(&(row as u32)).is_some() && !cascade(trial, row, line, original) {
            return None;
        }
    }
    if !missing.is_empty() {
        return None;
    }
    if let Some((targets, data)) = targets {
        targets.clear();
        handlers::collect_invalid_assignment_targets(trial, &source, *data, targets);
        for &at in &insertions {
            for target in targets.iter_mut() {
                target.bytes.start -= usize::from(target.bytes.start > at);
                target.bytes.end -= usize::from(target.bytes.end > at);
            }
        }
    }
    // Keep an existing header report only when it names the same fault
    // at the confirmed delimiter. A body brace can share the header row.
    if same_rows
        && result[..headers.len()].iter().all(|header| {
            original
                .iter()
                .any(|d| d.range.start == header.range.start && d.message == header.message)
        })
    {
        return None;
    }
    Some(result)
}

/// A bad header can strand balanced block delimiters or put a missing
/// token inside a complete expression. Require the trial grammar to
/// account for the whole line. A sequence can contain juxtaposed
/// statements (checked only on a clean tree), and a multiline string
/// can swallow another broken line.
fn cascade(root: Node, row: usize, line: &str, original: &[Diagnostic]) -> bool {
    let code = line.trim();
    let start = tree_sitter::Point::new(row, line.len() - line.trim_start().len());
    let end = tree_sitter::Point::new(row, start.column + code.len());
    let Some(node) = root.named_descendant_for_point_range(start, end) else {
        return false;
    };
    if code.starts_with('}') && code.trim_end_matches(['}', ')']).is_empty() {
        return true;
    }
    if !node.has_error() && !node.is_error() {
        return match node.kind() {
            "program" | "braced_expression" => {
                !root.has_error()
                    && root
                        .descendant_for_point_range(start, start)
                        .is_some_and(|first| first.start_position() == start)
            }
            "string" | "string_content" => false,
            _ => true,
        };
    }
    // The trial can still have a separately confirmed fault inside
    // a block or argument list. Its boundaries are not body statements.
    if code.ends_with(['{', '(']) {
        return original
            .iter()
            .filter(|d| d.range.start.line as usize == row)
            .all(|d| d.message.starts_with("Unclosed `"));
    }
    // A named argument can end on the line after a confirmed missing
    // comma. A positional expression here could be a separate statement.
    node.kind() == "arguments"
        && node
            .named_children(&mut node.walk())
            .any(|n| n.child_by_field_name("name").is_some() && n.end_position().row == row)
}

/// The first delimiter that cannot close its lexical partner. A missing
/// call closer is often visible only at the end of the enclosing block.
fn conflict(text: &str) -> Option<(Option<usize>, usize)> {
    let mut stack = Vec::new();
    for at in parser_pool::recovery_tokens(text) {
        match text.as_bytes()[at] {
            b'(' | b'[' | b'{' => stack.push(at),
            close @ (b')' | b']' | b'}') => {
                let open = stack.pop();
                if !matches!(
                    (open.map(|i| text.as_bytes()[i]), close),
                    (Some(b'('), b')') | (Some(b'['), b']') | (Some(b'{'), b'}')
                ) {
                    return Some((open, at));
                }
            }
            _ => {}
        }
    }
    None
}

/// A second edit is evidence only. Require a clean parse including
/// Raven's own syntax checks. Never run recovery on a trial.
fn clean(text: &str) -> Option<bool> {
    let tree = parser_pool::parse_r(text).ok()?;
    let root = tree.root_node();
    Some(!root.has_error() && handlers::syntax_in_tree(root, text).is_empty())
}

fn confirm_remaining(
    root: Node,
    text: &str,
    reports: &mut Vec<Diagnostic>,
    definition: Node,
    original: &[Diagnostic],
) -> Option<()> {
    let Some((open, close)) = conflict(text) else {
        return confirm_comma(root, text, reports);
    };
    let wrong = text.as_bytes()[close];
    if wrong == b'}' {
        return confirm_call(root, text, reports, open?, close);
    }
    let first = reports.first()?;
    let mut fixed = text.to_owned();
    let at = position(text, close);
    if open.is_none_or(|i| text.as_bytes()[i] == b'{') {
        // After a block the missing token could instead be a call
        // opener before that block, as in local{ ... }).
        if text[..close].trim_end_matches([' ', '\t']).ends_with('}') {
            return None;
        }
        fixed.remove(close);
        if clean(&fixed)? {
            let message = if wrong == b')' {
                "Missing opening `(`"
            } else {
                "Missing opening `[`"
            };
            *reports = vec![report(Range::new(at, position(text, close + 1)), message)];
            return Some(());
        }
        // A later malformed statement can strand its paired brace.
        // Keep both diagnostics on the statement itself.
        if definition.kind() == "function_definition"
            && !definition.has_error()
            && definition.end_position().row < at.line as usize
            && first.range.start.line == at.line
            && first.range.start < at
            && original.iter().any(|d| d.range.start == at)
            && reports.iter().any(|d| d.range.start == at)
            && reports
                .iter()
                .all(|d| d.range.start.line == at.line || d.message == "Missing opening `{`")
            && original
                .iter()
                .all(|d| d.range.start.line <= at.line || d.message == "Missing opening `{`")
        {
            reports.retain(|d| d.range.start.line == at.line);
            return Some(());
        }
        return None;
    }
    let open = open?;
    if position(text, open).line != at.line {
        return None;
    }
    let expected = if wrong == b')' { "]" } else { ")" };
    fixed.replace_range(close..close + 1, expected);
    if first.range.start == at && clean(&fixed)? {
        reports.truncate(1);
        if wrong == b']' {
            reports[0].message = MISMATCHED_PAREN.into();
        }
        return Some(());
    }
    if wrong != b')' {
        return None;
    }
    fixed.insert(close + 1, wrong as char);
    clean(&fixed)?.then_some(())?;
    let start = position(text, open);
    *reports = vec![report(
        Range::new(start, at),
        "Unclosed `[`: missing matching `]`",
    )];
    Some(())
}

/// Check the precise argument list, allowing a single unchanged
/// earlier error. A continued argument belongs to its opener, while
/// a new argument can carry the diagnostic at its own end.
fn confirm_call(
    root: Node,
    text: &str,
    reports: &mut Vec<Diagnostic>,
    open: usize,
    close: usize,
) -> Option<()> {
    let first = reports.first()?;
    let mut fixed = text.to_owned();
    let start = position(text, open);
    let missing = handlers::find_first_missing_descendant(root)
        .filter(|n| n.kind() == ")" && n.start_byte() > open && n.start_byte() < close);
    let eol = open + text[open..].lines().next()?.trim_end().len();
    let end = if needs_operand(text[..eol].trim_end()) {
        missing?.start_byte()
    } else {
        eol
    };
    fixed.insert(end, ')');
    let tree = parser_pool::parse_r(&fixed).ok()?;
    let trial = tree.root_node();
    let args = trial.named_descendant_for_byte_range(open, end + 1)?;
    if args.kind() != "arguments" || args.byte_range() != (open..end + 1) || args.has_error() {
        return None;
    }
    let earlier = handlers::syntax_in_tree(trial, &fixed);
    if earlier.len() > 1
        || earlier
            .first()
            .is_some_and(|d| d.range.start.line >= start.line || d != first)
    {
        return None;
    }
    let stop = position(text, end);
    let fault = if earlier.is_empty()
        && first.range.start == stop
        && (start.line == stop.line
            || args
                .named_children(&mut args.walk())
                .any(|n| n.kind() == "argument" && n.start_position().row == stop.line as usize))
    {
        report(Range::new(stop, stop), "Missing )")
    } else {
        report(
            Range::new(start, position(text, eol)),
            "Unclosed `(`: missing matching `)`",
        )
    };
    *reports = earlier;
    reports.push(fault);
    Some(())
}

/// The parser may mark the last argument before a missing comma or
/// the first one after it. Try just one boundary, including across CRLF.
fn confirm_comma(root: Node, text: &str, reports: &mut [Diagnostic]) -> Option<()> {
    if reports.len() != 1 || super::crosses_lines(root, text) {
        return None;
    }
    let mut error = root;
    while !error.is_error() {
        error = error.children(&mut error.walk()).find(Node::has_error)?;
    }
    let line = utf16::line_start_at_byte(text, error.start_byte());
    let before = text[..error.start_byte()].trim_end();
    let after = &text[error.end_byte()..];
    let boundary = if before.len() < line
        && (!after
            .trim_start_matches([' ', '\t', '\r'])
            .starts_with('\n')
            || after.trim_start().starts_with(','))
    {
        before.len()
    } else {
        error.end_byte()
    };
    let at = position(text, boundary);
    let mut fixed = text.to_owned();
    fixed.insert(boundary, ',');
    clean(&fixed)?.then_some(())?;
    if text[boundary..]
        .trim_start_matches([' ', '\t', '\r'])
        .starts_with('\n')
    {
        reports[0] = report(Range::new(at, at), "Missing comma between arguments");
    }
    Some(())
}
