//! A syntax error can keep the parser inside a call long after its closing
//! parenthesis. Read the following statements in a fresh program so the R
//! grammar itself decides where statements and arguments end.

use crate::{parser_pool, utf16};
use tower_lsp::lsp_types::{Diagnostic, Position};

/// Bound both the number of attempts and the total bytes parsed, since a
/// second fault inside a replacement can start a shorter overlapping parse.
/// A refused parse leaves the original region reports in place.
pub(super) fn reparse_tails(
    text: &str,
    diagnostics: &mut Vec<Diagnostic>,
    mut targets: Option<(&mut Vec<Diagnostic>, bool)>,
) {
    const LIMIT: usize = 32;
    let mut faults: Vec<_> = diagnostics.iter().map(|d| d.range.start).collect();
    faults.sort_unstable();
    faults.dedup_by_key(|p| p.line);
    if faults.is_empty() || faults.len() > LIMIT {
        return;
    }
    let mut budget = text.len().saturating_mul(2);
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
    let position = |byte: usize| {
        let row = starts.partition_point(|&at| at <= byte) - 1;
        Position::new(row as u32, utf16::utf16_len(&text[starts[row]..byte]))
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
        shift(&mut prefix, Position::new(first.line - 1, 0), 0);
        if let Some(d) = prefix.first() {
            faults.insert(0, d.range.start);
            diagnostics.extend(prefix);
        }
    }
    let mut faults = faults.into_iter();
    let mut resume = None;
    let mut retry = None;
    for _ in 0..LIMIT {
        let nested = retry.is_some();
        let Some(fault) = retry
            .take()
            .or_else(|| resume.take())
            .or_else(|| faults.next())
        else {
            break;
        };
        let Some(byte) = byte_at(fault) else { continue };
        if !nested && byte < covered {
            continue;
        }
        let Some(cut) = tail(text, &tokens, byte) else {
            continue;
        };
        let slice = cut.bytes;
        // Recovery can also swallow the rest of the parent scope.
        if slice.end > covered
            && slice.end < text.len()
            && text[slice.end + 1..]
                .trim_start_matches([' ', '\t', '\r'])
                .starts_with(['\n', ';'])
        {
            resume = Some(position(slice.end + 1));
        }
        let source = &text[slice.clone()];
        if source.trim().is_empty() || source.len() > budget {
            continue;
        }
        budget -= source.len();
        // Only a newline before else needs the block grammar. Otherwise
        // an incomplete statement can swallow the synthetic closing brace.
        let wrap = cut.wrap;
        let wrapped;
        let source = if wrap {
            // Keep a trailing comment off the closing brace.
            wrapped = format!("{{{source}\n}}");
            &wrapped
        } else {
            source
        };
        let Ok(tree) = parser_pool::parse_r(source) else {
            continue;
        };
        // A second recovery that itself crosses lines is ambiguous.
        // Its parser may have consumed another statement as an argument.
        if tree.root_node().has_error() && crosses_lines(tree.root_node(), source) {
            continue;
        }
        // A refused replacement must not hide an independent later cut.
        covered = covered.max(slice.end);
        let start = position(slice.start);
        let replace = if text.as_bytes()[slice.start - 1] == b';' && start.character > 0 {
            Position::new(start.line, start.character - 1)
        } else {
            start
        };
        let end = position(slice.end);
        diagnostics
            .retain(|d| d.range.start <= fault || d.range.start < replace || d.range.start >= end);
        let mut reports = super::syntax_in_tree(tree.root_node(), source);
        if wrap {
            reports.retain(|d| {
                d.range.start != Position::new(0, 0) && d.range.start.line <= end.line - start.line
            });
        }
        shift(&mut reports, start, u32::from(wrap));
        if wrap {
            for d in &mut reports {
                d.range.end = d.range.end.min(end);
            }
        }
        retry = reports.iter().map(|d| d.range.start).min();
        if !tree.root_node().has_error()
            && let Some((targets, data_file)) = &mut targets
        {
            targets.retain(|d| d.range.start < start || d.range.start >= end);
            let first = targets.len();
            super::collect_invalid_assignment_targets(
                tree.root_node(),
                source,
                *data_file && !cut.in_block,
                targets,
            );
            shift(&mut targets[first..], start, u32::from(wrap));
        }
        diagnostics.extend(reports);
    }
}

/// Only row zero shares the separator's UTF-16 column offset. Retaining
/// the source bytes (including CRLF) preserves every subsequent column.
fn shift(reports: &mut [Diagnostic], start: Position, prefix: u32) {
    for d in reports {
        for p in [&mut d.range.start, &mut d.range.end] {
            if p.line == 0 {
                p.character = p.character.saturating_sub(prefix) + start.character;
            }
            p.line += start.line;
        }
    }
}

/// Text between tokens of one conditional can include whole comment lines.
fn only_trivia(mut source: &str) -> bool {
    loop {
        source = source.trim_start();
        if !source.starts_with('#') {
            return source.is_empty();
        }
        let Some((_, rest)) = source.split_once('\n') else {
            return true;
        };
        source = rest;
    }
}

struct Cut {
    bytes: std::ops::Range<usize>,
    missing_paren: bool,
    in_block: bool,
    wrap: bool,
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
    let mut alternative = None;
    for &at in tokens[from..until].iter().rev() {
        match bytes[at] {
            // An else inside another block already has its real braces.
            b'e' if needed.is_empty() => alternative = Some(at),
            b'\n' | b';' if needed.is_empty() => cut = Some((at + 1, alternative)),
            b')' => needed.push(b'('),
            b']' => needed.push(b'['),
            b'}' => needed.push(b'{'),
            b'(' | b'[' | b'{' if needed.pop() != Some(bytes[at]) => break,
            _ => {}
        }
    }
    let (start, alternative) = cut?;
    // This includes resuming at a closing brace in the parent scope.
    if alternative.is_some_and(|at| only_trivia(&text[start..at])) {
        return None;
    }
    // A balanced suffix is insufficient for a semicolon inside an
    // unclosed call. Verify the prefix reaches a statement-list scope.
    let mut open = Vec::new();
    for &at in tokens.iter().take_while(|&&at| at < start) {
        match bytes[at] {
            b'(' | b'[' | b'{' => open.push(at),
            b')' | b']' | b'}' => {
                let opener = open.pop()?;
                // The following line can be the consequence, with an
                // attached else after it. Keep the entire if together.
                if alternative.is_some()
                    && bytes[at] == b')'
                    && open.last().is_some_and(|&i| bytes[i] == b'{')
                    && only_trivia(&text[at + 1..start])
                    && text[..opener]
                        .trim_end()
                        .strip_suffix("if")
                        .is_some_and(|s| {
                            !s.ends_with(|c: char| c.is_alphanumeric() || matches!(c, '_' | '.'))
                        })
                {
                    return None;
                }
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
        if bytes[at] != b'{' || at >= fault {
            return None;
        }
        // At EOF an unclosed string can have consumed the real brace.
        // Only accept a missing block end when a comment hides a brace.
        if end == text.len()
            && !tokens[from..until].iter().any(|&i| {
                i >= start
                    && bytes[i] == b'#'
                    && text[i..]
                        .lines()
                        .next()
                        .is_some_and(|line| line.contains('}'))
            })
        {
            return None;
        }
    } else if end != text.len() {
        return None;
    }
    Some(Cut {
        bytes: start..end,
        missing_paren,
        in_block: !open.is_empty(),
        wrap: !open.is_empty() && alternative.is_some(),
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
