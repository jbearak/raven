//! A syntax error can keep the parser inside a call long after its closing
//! parenthesis. Read the following statements in a fresh program so the R
//! grammar itself decides where statements and arguments end.

use crate::{parser_pool, utf16};
use tower_lsp::lsp_types::{Diagnostic, Position, Range};

/// Bound both the number of attempts and the total bytes parsed, since a
/// second fault inside a replacement can start a shorter overlapping parse.
/// A refused parse leaves the original region reports in place.
pub(super) fn reparse_tails(
    root: tree_sitter::Node,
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
    if let Some((opener, brace)) = broken_header(text, &tokens) {
        budget -= text.len();
        if confirm_header(text, brace, position(brace), &mut targets) {
            let start = position(opener);
            // Preserve the original opener range when the delimiter
            // scan found it, including its same-line tie breaking.
            let message = "Unclosed `(`: missing matching `)`";
            let report = diagnostics
                .iter()
                .find(|d| d.range.start == start && d.message == message)
                .cloned()
                .unwrap_or_else(|| {
                    let line = text[starts[start.line as usize]..]
                        .lines()
                        .next()
                        .unwrap_or("");
                    let end = Position::new(start.line, super::end_of_meaningful_content(line))
                        .min(position(brace));
                    Diagnostic {
                        message: message.to_owned(),
                        ..super::recovery_diagnostic(Range::new(start, end))
                    }
                });
            diagnostics.clear();
            diagnostics.push(report);
            return;
        }
    }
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
    // A MISSING closer in a later statement inside the same ERROR
    // is invisible to the delimiter scan. Require an unclosed call both
    // in the original text and in an independent parse of its line.
    if let Some(missing) = super::find_first_missing_descendant(root)
        && missing.kind() == ")"
        && let Some(args) = missing.parent()
        && args.kind() == "arguments"
        && args.start_position().row == missing.start_position().row
        && let row = args.start_position().row
        && faults[0].line < row as u32
        && !faults.iter().any(|p| p.line == row as u32)
        && let Some(cut) = tail(text, &tokens, args.start_byte())
        && cut.missing_paren
        && let line = &text[starts[row]..cut.bytes.start]
        && let Ok(tree) = parser_pool::parse_r(line)
        && tree.root_node().has_error()
    {
        let mut reports = super::syntax_in_tree(tree.root_node(), line);
        shift(&mut reports, Position::new(row as u32, 0), 0);
        let start = position(args.start_byte());
        if let Some(report) = reports
            .into_iter()
            .find(|d| d.range.start == start && d.message.starts_with("Unclosed `(`"))
        {
            diagnostics.push(report);
            faults.push(start);
            faults.sort_unstable();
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
        let wrap = cut.alternative.is_some();
        let wrapped;
        let source = if wrap {
            // Keep the real closing brace at its original offset.
            // At EOF a comment may have swallowed it.
            wrapped = if slice.end < text.len() {
                format!("{{{source}}}")
            } else {
                format!("{{{source}\n}}")
            };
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
            // A block-wide ERROR can contain a complete conditional
            // followed by an independent fault. Find the whole statement
            // containing the alternative (possibly an assignment). The
            // synthetic opening brace adds one byte to both offsets.
            if let Some(at) = cut.alternative
                && let Some(block) = tree.root_node().named_child(0)
                && let offset = at - slice.start + 1
                && let Some(stmt) = block.named_children(&mut block.walk()).find(|n| {
                    !n.has_error() && n.start_byte() < offset && n.end_byte() > offset + 4
                })
            {
                retry = Some(position(slice.start + stmt.end_byte() - 1));
            }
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
        let limit = if wrap && slice.end < text.len() {
            Position::new(end.line, end.character + 1)
        } else {
            end
        };
        diagnostics.retain(|d| {
            d.range.start <= fault || d.range.start < replace || d.range.start >= limit
        });
        let mut reports = super::syntax_in_tree(tree.root_node(), source);
        if wrap {
            reports.retain(|d| {
                d.range.start != Position::new(0, 0) && d.range.start.line <= end.line - start.line
            });
        }
        shift(&mut reports, start, u32::from(wrap));
        if wrap {
            for d in &mut reports {
                d.range.end = d.range.end.min(limit);
            }
        }
        retry = reports.iter().map(|d| d.range.start).min();
        let clean_end = if tree.root_node().has_error() {
            retry.map_or(start, |p| Position::new(p.line, 0))
        } else {
            end
        };
        if clean_end > start
            && let Some((targets, data_file)) = &mut targets
        {
            targets.retain(|d| d.range.start < start || d.range.start >= clean_end);
            let mut recovered = Vec::new();
            super::collect_invalid_assignment_targets(
                tree.root_node(),
                source,
                *data_file && !cut.in_block,
                &mut recovered,
            );
            shift(&mut recovered, start, u32::from(wrap));
            targets.extend(recovered.into_iter().filter(|d| d.range.start < clean_end));
        }
        diagnostics.extend(reports);
    }
}

/// Look for a body opening directly in a function's parameter list.
/// A braced default value also starts here, but follows an equals sign.
/// Only one candidate is tried, even in files with many functions.
fn broken_header(text: &str, tokens: &[usize]) -> Option<(usize, usize)> {
    let bytes = text.as_bytes();
    let mut open = Vec::new();
    for &at in tokens {
        match bytes[at] {
            b'{' if let Some(&paren) = open.last()
                && bytes[paren] == b'('
                && text[..paren]
                    .trim_end()
                    .strip_suffix("function")
                    .is_some_and(|s| {
                        !s.ends_with(|c: char| c.is_alphanumeric() || matches!(c, '_' | '.'))
                    })
                && !text[paren..at].trim_end().ends_with('=') =>
            {
                return Some((paren, at));
            }
            b'(' | b'[' | b'{' => open.push(at),
            b')' | b']' | b'}' => {
                open.pop()?;
            }
            _ => {}
        }
    }
    None
}

/// A broken header can borrow the body's first call closer and strand
/// balanced brackets throughout the body. Require one insertion to repair
/// the entire file before replacing any of its reports.
fn confirm_header(
    text: &str,
    brace: usize,
    inserted: Position,
    targets: &mut Option<(&mut Vec<Diagnostic>, bool)>,
) -> bool {
    let mut repaired = text.to_owned();
    repaired.insert(brace, ')');
    let Ok(tree) = parser_pool::parse_r(&repaired) else {
        return false;
    };
    let root = tree.root_node();
    if root.has_error() || !super::syntax_in_tree(root, &repaired).is_empty() {
        return false;
    }
    if let Some((targets, data_file)) = targets {
        targets.clear();
        super::collect_invalid_assignment_targets(root, &repaired, *data_file, targets);
        for d in targets.iter_mut() {
            for p in [&mut d.range.start, &mut d.range.end] {
                if p.line == inserted.line && p.character > inserted.character {
                    p.character -= 1;
                }
            }
        }
    }
    true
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
    /// First line-initial else that needs an enclosing block in this slice.
    alternative: Option<usize>,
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
    if alternative.is_some() && bytes[start - 1] == b'\n' {
        // A newline after a binary operator continues the consequence.
        // Ignore only a real comment, never a hash inside a string.
        let line = utf16::line_start_at_byte(text, start - 1);
        let end = tokens[tokens.partition_point(|&at| at < line)..]
            .iter()
            .copied()
            .find(|&at| matches!(bytes[at], b'#' | b'\n'))
            .unwrap_or(start - 1);
        if text[line..end]
            .trim_end()
            .ends_with(|c| "+-*/^:~$@=<>!&|?%".contains(c))
        {
            return None;
        }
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
        alternative: alternative.filter(|_| !open.is_empty()),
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
