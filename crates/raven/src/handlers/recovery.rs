//! A syntax error can keep the parser inside a call long after its closing
//! parenthesis. Read the following statements in a fresh program so the R
//! grammar itself decides where statements and arguments end.

use crate::{parser_pool, utf16};
use tower_lsp::lsp_types::{Diagnostic, Position};

/// Only disjoint slices, each visited once. A refused parse leaves the
/// original region reports in place. Bound the search as well as the number
/// of parsers, including on very large files with a fault on every line.
pub(super) fn reparse_tails(text: &str, diagnostics: &mut Vec<Diagnostic>) {
    const LIMIT: usize = 32;
    let mut faults = Vec::new();
    for d in diagnostics.iter() {
        let pos = d.range.start;
        if faults
            .last()
            .is_none_or(|last: &Position| last.line != pos.line)
        {
            faults.push(pos);
            if faults.len() > LIMIT {
                return;
            }
        }
    }
    faults.sort_unstable();
    let tokens = parser_pool::recovery_tokens(text);
    let mut covered = 0;
    let starts: Vec<_> = std::iter::once(0)
        .chain(text.match_indices('\n').map(|(i, _)| i + 1))
        .collect();
    let byte_at = |pos: Position| {
        let line = *starts.get(pos.line as usize)?;
        let content = text[line..].split('\n').next()?;
        Some(line + utf16::utf16_column_to_byte_offset(content, pos.character))
    };
    // A call missing its closing paren can absorb the following line
    // before the first ERROR. Confirm the fault independently before
    // moving the boundary back to the unclosed call.
    if let Some(first) = faults.first()
        && first.line > 0
        && let Some(&next) = starts.get(first.line as usize)
        && let Some(&previous) = starts.get(first.line as usize - 1)
        && let Some(&opener) = tokens
            .iter()
            .find(|&&at| at >= previous && at < next && text.as_bytes()[at] == b'(')
        && let Some(cut) = tail(text, &tokens, opener)
        && cut.missing_paren
        && cut.bytes.start == next
        && let Ok(tree) = parser_pool::parse_r(&text[previous..next])
        && tree.root_node().has_error()
    {
        let mut prefix = super::syntax_in_tree(tree.root_node(), &text[previous..next]);
        shift(&mut prefix, Position::new(first.line - 1, 0));
        if let Some(d) = prefix.first() {
            faults.insert(0, d.range.start);
            diagnostics.extend(prefix);
        }
    }
    // If recovery swallowed the block as well, its parent's remaining
    // statements are another disjoint suffix. Resume after the real brace.
    let mut faults = faults.into_iter();
    let mut parent = None;
    for _ in 0..LIMIT {
        let Some(fault) = parent.take().or_else(|| faults.next()) else {
            break;
        };
        let Some(byte) = byte_at(fault) else { continue };
        if byte < covered {
            continue;
        }
        let Some(cut) = tail(text, &tokens, byte) else {
            continue;
        };
        let slice = cut.bytes;
        covered = slice.end;
        if covered < text.len()
            && text[covered + 1..]
                .trim_start_matches([' ', '\t', '\r'])
                .starts_with(['\n', ';'])
        {
            parent = Some(position(text, covered + 1));
        }
        let source = &text[slice.clone()];
        if source.trim().is_empty() {
            continue;
        }
        let Ok(tree) = parser_pool::parse_r(source) else {
            continue;
        };
        // A second recovery that itself crosses lines is ambiguous.
        // Its parser may have consumed another statement as an argument.
        if tree.root_node().has_error() && crosses_lines(tree.root_node(), source) {
            continue;
        }
        let start = position(text, slice.start);
        let replace = if text.as_bytes()[slice.start - 1] == b';' && start.character > 0 {
            Position::new(start.line, start.character - 1)
        } else {
            start
        };
        let end = position(text, slice.end);
        diagnostics
            .retain(|d| d.range.start <= fault || d.range.start < replace || d.range.start >= end);
        let mut reports = super::syntax_in_tree(tree.root_node(), source);
        shift(&mut reports, start);
        diagnostics.extend(reports);
    }
}

/// Only row zero shares the separator's UTF-16 column offset. Retaining
/// the source bytes (including CRLF) preserves every subsequent column.
fn shift(reports: &mut [Diagnostic], start: Position) {
    for d in reports {
        for p in [&mut d.range.start, &mut d.range.end] {
            if p.line == 0 {
                p.character += start.character;
            }
            p.line += start.line;
        }
    }
}

fn position(text: &str, byte: usize) -> Position {
    let prefix = &text[..byte];
    Position::new(
        prefix.bytes().filter(|&b| b == b'\n').count() as u32,
        utf16::utf16_len(prefix.rsplit('\n').next().unwrap_or_default()),
    )
}

struct Cut {
    bytes: std::ops::Range<usize>,
    missing_paren: bool,
}

/// The first separator after the fault whose suffix balances on its own.
/// Find the enclosing block's end lexically, since an ERROR can swallow
/// its closing brace. Scan backwards to allow a missing opener's partner
/// on the faulty line without cutting before a later matching closer.
fn tail(text: &str, tokens: &[usize], fault: usize) -> Option<Cut> {
    let bytes = text.as_bytes();
    let from = tokens.partition_point(|&at| at < fault);
    let mut depth = 0;
    let mut until = tokens.len();
    for (i, &at) in tokens.iter().enumerate().skip(from) {
        match bytes[at] {
            b'{' => depth += 1,
            b'}' if depth == 0 => {
                until = i;
                break;
            }
            b'}' => depth -= 1,
            _ => {}
        }
    }
    let end = tokens.get(until).copied().unwrap_or(text.len());
    let mut needed = Vec::new();
    let mut cut = None;
    for &at in tokens[from..until].iter().rev() {
        match bytes[at] {
            b'\n' | b';' if needed.is_empty() => cut = Some(at + 1),
            b')' => needed.push(b'('),
            b']' => needed.push(b'['),
            b'}' => needed.push(b'{'),
            b'(' | b'[' | b'{' if needed.pop() != Some(bytes[at]) => break,
            _ => {}
        }
    }
    let start = cut?;
    // A balanced suffix is insufficient for a semicolon inside an
    // unclosed call. Verify the prefix reaches a statement-list scope.
    let mut open = Vec::new();
    for &at in tokens.iter().take_while(|&&at| at < start) {
        match bytes[at] {
            b'(' | b'[' | b'{' => open.push(at),
            b')' | b']' | b'}' => {
                let opener = open.pop()?;
                if !matches!(
                    (bytes[opener], bytes[at]),
                    (b'(', b')') | (b'[', b']') | (b'{', b'}')
                ) {
                    return None;
                }
            }
            _ => {}
        }
    }
    // A missing closing paren can still leave a standalone suffix, but
    // don't split a continued argument list at its opener or a comma.
    let mut missing_paren = false;
    if let Some(&at) = open.last()
        && bytes[at] == b'('
        && bytes[start - 1] == b'\n'
        && !text[at..start].trim_end().ends_with(['(', ','])
        && !text[at..start - 1].contains('\n')
    {
        let line = &text[utf16::line_start_at_byte(text, at)..at];
        let indent = |s: &str| s.len() - s.trim_start_matches([' ', '\t']).len();
        if indent(&text[start..]) > indent(line) {
            return None;
        }
        missing_paren = true;
        open.pop();
    }
    if let Some(&at) = open.last() {
        if bytes[at] != b'{' || at >= fault || end == text.len() && !text[start..end].contains('#')
        {
            return None;
        }
    } else if end != text.len() {
        return None;
    }
    Some(Cut {
        bytes: start..end,
        missing_paren,
    })
}

fn crosses_lines(node: tree_sitter::Node, text: &str) -> bool {
    if node.is_error() {
        return text.as_bytes()[node.byte_range()]
            .trim_ascii()
            .contains(&b'\n');
    }
    let mut cursor = node.walk();
    node.children(&mut cursor)
        .any(|child| child.has_error() && crosses_lines(child, text))
}
