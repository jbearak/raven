//! A syntax error can keep the parser inside a call long after its closing
//! parenthesis. Read the following statements in a fresh program so the R
//! grammar itself decides where statements and arguments end.

use crate::{parser_pool, utf16};
use std::collections::HashSet;
use tower_lsp::lsp_types::{Diagnostic, Position, Range};

/// Bound both the number of attempts and the total bytes parsed, since a
/// second fault inside a replacement can start a shorter overlapping parse.
/// A refused parse leaves the original region reports in place.
pub(super) fn reparse_tails(
    root: tree_sitter::Node,
    text: &str,
    diagnostics: &mut Vec<Diagnostic>,
    recovered_rows: std::ops::Range<u32>,
    mut targets: Option<(&mut Vec<Diagnostic>, bool)>,
) {
    const LIMIT: usize = 32;
    // Extra reports from the leading statements of one ERROR share
    // its first suffix. Retrying each would exhaust the byte budget.
    let mut faults: Vec<_> = diagnostics
        .iter()
        .map(|d| d.range.start)
        .filter(|p| !recovered_rows.contains(&p.line))
        .collect();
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
    // All whole-file repairs share this budget, including confirmations.
    let mut parses = 6;
    if let Some(mismatch) = inner_mismatch(root, text, &tokens, &mut parses, &mut targets) {
        diagnostics.clear();
        diagnostics.push(mismatch);
        return;
    }
    let headers = broken_headers(text, &tokens);
    // Either candidate may be a legal block in a default. Only try both
    // together if neither edit alone explains the recovery. Only a
    // sole candidate may rely on preserving independent later faults.
    let sole_candidate_faults = (headers.len() == 1).then_some(faults.as_slice());
    for edits in headers
        .iter()
        .map(std::slice::from_ref)
        .chain((headers.len() == 2).then_some(headers.as_slice()))
    {
        let Some(mut repaired) = confirm_headers(
            root,
            text,
            edits,
            sole_candidate_faults,
            position,
            &mut parses,
            &mut targets,
        ) else {
            continue;
        };
        let mut reports: Vec<_> = edits
            .iter()
            .map(|header| {
                header.report(text, position, diagnostics, edits[0].opener > header.opener)
            })
            .collect();
        reports.append(&mut repaired);
        *diagnostics = reports;
        return;
    }
    if parses > 0 {
        let repaired = if diagnostics.iter().any(|d| {
            d.message.starts_with("Unclosed `{`")
                || d.message.starts_with("Mismatched brackets: `{`")
        }) {
            confirm_block_mismatch(root, text, &tokens, diagnostics, &mut parses, &mut targets)
        } else {
            confirm_condition(root, text, &tokens, &mut parses, &mut targets)
        };
        if let Some(reports) = repaired {
            *diagnostics = reports;
            return;
        }
    }
    // A call missing its closing paren can absorb the following line
    // before the first ERROR. Confirm the fault independently before
    // moving the boundary back to the unclosed call.
    let missing_call = super::find_first_missing_descendant(root).and_then(|token| {
        let args = token.parent()?;
        (token.kind() == ")" && args.kind() == "arguments").then_some((token, args))
    });
    if let Some(first) = faults.first()
        && first.line > 0
        && let Some(&next) = starts.get(first.line as usize)
        && let Some(&previous) = starts.get(first.line as usize - 1)
        && let Some(&opener) = tokens
            .iter()
            .find(|&&at| at >= previous && at < next && text.as_bytes()[at] == b'(')
        && let Some(cut) = tail(text, &tokens, opener, Purpose::ConfirmOpener)
        && cut.missing_paren
        && cut.bytes.start == next
        && let Ok(tree) = parser_pool::parse_r(&text[previous..next])
        && tree.root_node().has_error()
    {
        let mut prefix = super::syntax_in_tree(tree.root_node(), &text[previous..next]);
        shift(&mut prefix, Position::new(first.line - 1, 0), 0);
        if let Some(d) = prefix.first() {
            // The parser can insert the missing call closer at the end of
            // the continued argument. Move just that report, without
            // reparsing a suffix that could split an if from its else.
            if let Some((token, args)) = missing_call
                && position(token.start_byte()) == *first
                && position(args.start_byte()) == d.range.start
            {
                diagnostics.retain(|report| report.range.start != *first);
            }
            faults.insert(0, d.range.start);
            diagnostics.extend(prefix);
        }
    }
    // A MISSING closer in a later statement inside the same ERROR
    // is invisible to the delimiter scan. Require an unclosed call both
    // in the original text and in an independent parse of its line.
    if let Some((missing, args)) = missing_call
        && args.start_position().row == missing.start_position().row
        && let row = args.start_position().row
        && faults[0].line < row as u32
        && !faults.iter().any(|p| p.line == row as u32)
        && let Some(cut) = tail(text, &tokens, args.start_byte(), Purpose::ConfirmOpener)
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
        // A missing `in` can put the end of a for header and its body
        // opener in one ERROR leaf. Start the suffix search inside that
        // block so the first cut can recover the body as well.
        let byte = if text.as_bytes().get(byte) == Some(&b')')
            && let Some((keyword, _)) = text[starts[fault.line as usize]..byte].split_once('(')
            && keyword.trim() == "for"
            && let Some(error) = root.descendant_for_byte_range(byte, byte + 1)
            && error.is_error()
            && error.child_count() == 0
            && text[error.byte_range()].ends_with('{')
        {
            error.end_byte()
        } else {
            byte
        };
        let Some(cut) = tail(text, &tokens, byte, Purpose::ReplaceSuffix) else {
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
            d.range.start <= fault
                || d.range.start < replace
                || d.range.start >= limit
                || (cut.outer_unclosed && d.range.start == end)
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

/// An inner wrong closer or a missing comma before a block can make the
/// parser borrow the enclosing call's closing parenthesis. Replace the
/// outer reports only if a single edit clears every error.
fn inner_mismatch(
    root: tree_sitter::Node,
    text: &str,
    tokens: &[usize],
    parses: &mut usize,
    targets: &mut Option<(&mut Vec<Diagnostic>, bool)>,
) -> Option<Diagnostic> {
    let outer = super::first_nested_error_with_children(root)?;
    // A missing comma can put the first identifier of the block in
    // the same ERROR as the opening brace.
    let (fixed, report) = if text.as_bytes().get(outer.start_byte()) == Some(&b'{')
        && let Some(previous) = outer.prev_named_sibling()
        && previous.kind() == "string"
    {
        if error_outside_statement(root, text, tokens, outer.start_byte()) {
            return None;
        }
        let at = previous.end_byte();
        let mut fixed = text.to_owned();
        fixed.insert(at, ',');
        let pos = report_position(text, at);
        (
            fixed,
            Diagnostic {
                message: "Missing comma between arguments".to_owned(),
                ..super::recovery_diagnostic(Range::new(pos, pos))
            },
        )
    } else {
        wrong_inner_closer(outer, text)?
    };
    *parses = parses.checked_sub(1)?;
    let tree = clean_parse(&fixed)?;
    if let Some((targets, data_file)) = targets {
        targets.clear();
        super::collect_invalid_assignment_targets(tree.root_node(), &fixed, *data_file, targets);
        if fixed.len() > text.len() {
            undo_insertion(targets, report.range.start);
        }
    }
    Some(report)
}

fn wrong_inner_closer(outer: tree_sitter::Node, text: &str) -> Option<(String, Diagnostic)> {
    let error = super::first_nested_error_with_children(outer)?;
    let wrong = &text[error.byte_range()];
    if !matches!(wrong, "]" | ")") {
        return None;
    }
    let args = error.parent()?;
    if args.kind() != "arguments" {
        return None;
    }
    let close = match (text.as_bytes()[args.start_byte()], wrong) {
        (b'(', "]") => ")",
        (b'[', ")") => "]",
        _ => return None,
    };
    let mismatch =
        super::detect_mismatched_bracket(args, text, &mut utf16::Utf16Cursor::new(text))?;
    let mut fixed = text.to_owned();
    fixed.replace_range(error.byte_range(), close);
    Some((
        fixed,
        Diagnostic {
            message: mismatch.message,
            ..super::recovery_diagnostic(mismatch.range)
        },
    ))
}

fn clean_parse(text: &str) -> Option<tree_sitter::Tree> {
    let tree = parser_pool::parse_r(text).ok()?;
    let root = tree.root_node();
    (!root.has_error() && super::syntax_in_tree(root, text).is_empty()).then_some(tree)
}

/// First conflicting pair outside quoted text, comments and operators.
/// A mismatched block boundary can reveal an extra or missing call
/// closer even when the parser reports only enclosing openers.
fn first_mismatch(text: &str, tokens: &[usize]) -> Option<(usize, usize)> {
    let (open, close) = first_conflict(text, tokens, false)?;
    Some((open?, close))
}

/// Only the subscript repair needs to distinguish a lone `]` from
/// `]]`. Other repairs must be able to see past a reported subscript.
fn first_conflict(
    text: &str,
    tokens: &[usize],
    check_width: bool,
) -> Option<(Option<usize>, usize)> {
    let bytes = text.as_bytes();
    let mut stack = Vec::new();
    for &at in tokens {
        match bytes[at] {
            b'(' | b'[' | b'{' => stack.push(at),
            b')' | b']' | b'}' => {
                let Some(open) = stack.pop() else {
                    return Some((None, at));
                };
                // The scanner emits one token for each double bracket.
                // A lone ] still leaves its [[ open at the block boundary.
                if check_width
                    && bytes[at] == b']'
                    && text[open..].starts_with("[[")
                    && !text[at..].starts_with("]]")
                {
                    stack.push(open);
                    continue;
                }
                if !matches!(
                    (bytes[open], bytes[at]),
                    (b'(', b')') | (b'[', b']') | (b'{', b'}')
                ) {
                    return Some((Some(open), at));
                }
            }
            _ => {}
        }
    }
    None
}

/// A clean-parse trial cannot fix an independent ERROR. The original
/// tree can wrap both faults together, so bound the statement lexically.
/// Ignore the stray closer at `at` but include any arguments and closers
/// after a callback body. Those can be stranded by the same fault.
fn error_outside_statement(
    root: tree_sitter::Node,
    text: &str,
    tokens: &[usize],
    at: usize,
) -> bool {
    fn outside(node: tree_sitter::Node, start: usize, end: usize) -> bool {
        // A missing token at EOF can be the block's own stranded closer.
        if node.is_error() && (node.end_byte() <= start || node.start_byte() >= end) {
            return true;
        }
        if node.start_byte() >= start && node.end_byte() <= end {
            return false;
        }
        node.children(&mut node.walk())
            .any(|child| child.has_error() && outside(child, start, end))
    }
    let mut depth = 0usize;
    let mut start = 0;
    for (index, &i) in tokens.iter().enumerate() {
        match text.as_bytes()[i] {
            b'{' | b'(' | b'[' => depth += 1,
            b'}' | b')' | b']' if i != at => depth = depth.saturating_sub(1),
            sep @ (b';' | b'\n')
                if depth == 0 && (sep == b';' || !continued(text, tokens, index)) =>
            {
                if i > at {
                    return outside(root, start, i + 1);
                }
                start = i + 1;
            }
            _ => {}
        }
    }
    outside(root, start, text.len())
}

fn condition_opener(prefix: &str, close: usize, allow_if: bool) -> Option<usize> {
    let line = prefix.trim_start();
    let rest = line
        .strip_prefix("while")
        .or_else(|| line.strip_prefix("if").filter(|_| allow_if))
        .or_else(|| {
            let prefix = line.strip_prefix('}').unwrap_or(line).trim_start();
            let rest = prefix
                .strip_prefix("else")?
                .strip_prefix(char::is_whitespace)?;
            rest.trim_start().strip_prefix("if")
        })?;
    let condition = rest.trim_start();
    (rest.starts_with(char::is_whitespace) && !condition.starts_with('('))
        .then_some(close - condition.len())
}

/// A missing condition opener may strand only closers, even at program
/// scope. Without a block diagnostic require a clean single insertion.
fn confirm_condition(
    root: tree_sitter::Node,
    text: &str,
    tokens: &[usize],
    parses: &mut usize,
    targets: &mut Option<(&mut Vec<Diagnostic>, bool)>,
) -> Option<Vec<Diagnostic>> {
    let (open, close) = first_conflict(text, tokens, false)?;
    if text.as_bytes()[close] != b')' || open.is_some_and(|at| text.as_bytes()[at] != b'{') {
        return None;
    }
    let prefix = &text[utf16::line_start_at_byte(text, close)..close];
    let at = condition_opener(prefix, close, false)?;
    if error_outside_statement(root, text, tokens, close) {
        return None;
    }
    *parses = parses.checked_sub(1)?;
    let mut fixed = text.to_owned();
    fixed.insert(at, '(');
    let tree = clean_parse(&fixed)?;
    let pos = report_position(text, at);
    if let Some((targets, data_file)) = targets {
        targets.clear();
        super::collect_invalid_assignment_targets(tree.root_node(), &fixed, *data_file, targets);
        undo_insertion(targets, pos);
    }
    Some(vec![Diagnostic {
        message: "Missing opening `(`".to_owned(),
        ..super::recovery_diagnostic(Range::new(pos, pos))
    }])
}

/// The scanner distinguishes a trailing comment from a quoted hash.
/// A callback body cannot end on the opening line, so try the end of
/// the complete block instead. Both cases require exact argument bounds.
fn call_end(text: &str, tokens: &[usize], open: usize, close: usize) -> Option<usize> {
    let start = tokens.partition_point(|&i| i <= open);
    let until = tokens.partition_point(|&i| i < close);
    let end = tokens[start..until]
        .iter()
        .copied()
        .find(|&i| matches!(text.as_bytes()[i], b'#' | b'\n'))?;
    let line = text[..end].trim_end();
    if line.ends_with('{') {
        let prefix = before_block(text, &tokens[..until], close);
        return prefix.ends_with('}').then_some(prefix.len());
    }
    // Closing at a comma could turn the next argument into a statement.
    (!line.ends_with(['(', ','])).then_some(line.len())
}

/// An unbraced handler can lose its parameter closer, leaving the
/// enclosing call open instead. Require a parameter followed by an
/// ERROR that swallowed the block boundary, as in function(e NA_real_).
fn swallowed_body(root: tree_sitter::Node, open: usize, close: usize) -> Option<(usize, usize)> {
    let token = root.named_descendant_for_byte_range(close, close + 1)?;
    let params = parser_pool::ancestors(token)
        .find(|n| n.kind() == "parameters" && n.start_byte() > open)?;
    let error = params
        .named_children(&mut params.walk())
        .find(|n| n.is_error() && n.byte_range().contains(&close))?;
    let param = error.prev_named_sibling()?;
    (param.kind() == "parameter").then_some((params.start_byte(), param.end_byte()))
}

/// A missing opener can merge two names (`stop(sprintf(` becomes
/// `stopsprintf(`). If the closer is already reported, keep the other
/// evidence of a possible missing opener.
fn unreported_multiline_closer(
    root: tree_sitter::Node,
    text: &str,
    close: usize,
    original: &[Diagnostic],
) -> bool {
    // The parsed call may end immediately before the stray closer
    // or at the end of the preceding line.
    let before = text[..close].trim_end_matches([' ', '\t']);
    let end = before
        .strip_suffix('\n')
        .unwrap_or(before)
        .trim_end_matches([' ', '\t', '\r']);
    if !end.ends_with(')') {
        return false;
    }
    let call_end = end.len();
    let pos = report_position(text, close);
    !original.iter().any(|d| d.range.start == pos)
        && root
            .named_descendant_for_byte_range(call_end - 1, call_end)
            .and_then(|args| args.parent())
            .is_some_and(|call| {
                call.kind() == "call"
                    && call.end_byte() == call_end
                    && call.start_position().row < call.end_position().row
            })
}

/// A stray closer inside a callback or a call left open at its end
/// can strand all the enclosing delimiters. Check the first conflict
/// in one parse. A second such call can hide the whole program in an
/// ERROR, so try closing both together only if that clears all errors.
fn confirm_block_mismatch(
    original_root: tree_sitter::Node,
    text: &str,
    tokens: &[usize],
    original: &[Diagnostic],
    parses: &mut usize,
    targets: &mut Option<(&mut Vec<Diagnostic>, bool)>,
) -> Option<Vec<Diagnostic>> {
    // Correcting a subscript that already has a report can hide
    // independent brace faults. In that case use the ordinary scan
    // so the subscript cannot mask a later callback mismatch.
    let subscript = first_conflict(text, tokens, true).and_then(|(open, close)| {
        let open = open?;
        if text.as_bytes()[open] != b'[' || text.as_bytes()[close] != b'}' {
            return None;
        }
        let row = report_position(text, open).line;
        (!original.iter().any(|d| d.range.start.line == row)).then_some((open, close))
    });
    let (open, close) = subscript.or_else(|| first_mismatch(text, tokens))?;
    let mut fixed = text.to_owned();
    // Insertions are undone in original coordinates. The nodes we
    // verify must match the exact ranges in the repaired text.
    let mut inserted = Vec::new();
    let mut lists = Vec::new();
    let mut require_clean = false;
    let mut report = match (text.as_bytes()[open], text.as_bytes()[close]) {
        (b'(', b'}') => {
            if let Some((paren, at)) = swallowed_body(original_root, open, close) {
                fixed.insert(at, ')');
                inserted.push(at);
                lists.push(("parameters", paren..at + 1));
                unclosed_list(text, paren)
            } else {
                let at = call_end(text, tokens, open, close)?;
                fixed.insert(at, ')');
                inserted.push(at);
                lists.push(("arguments", open..at + 1));
                let later = parser_pool::recovery_tokens(&fixed);
                if let Some((next, end)) = first_mismatch(&fixed, &later)
                    && next > close
                    && fixed.as_bytes()[next] == b'('
                    && fixed.as_bytes()[end] == b'}'
                    && let Some(second) = call_end(&fixed, &later, next, end)
                {
                    fixed.insert(second, ')');
                    inserted.push(second - 1);
                    lists.push(("arguments", next..second + 1));
                }
                unclosed_list(text, open)
            }
        }
        (b'[', b'}') if subscript.is_some() => {
            let at = call_end(text, tokens, open, close)?;
            fixed.insert(at, ']');
            inserted.push(at);
            lists.push(("arguments", open..at + 1));
            unclosed_list(text, open)
        }
        (b'{', wrong @ (b')' | b']')) => {
            let prefix = &text[utf16::line_start_at_byte(text, close)..close];
            let at = if wrong == b')'
                && let Some(at) = condition_opener(prefix, close, true)
            {
                fixed.insert(at, '(');
                inserted.push(at);
                at
            } else if wrong == b')' && prefix.trim() == "}" {
                // A nested block may have borrowed the enclosing
                // block's brace immediately before the call closer.
                *parses = parses.checked_sub(1)?;
                return missing_inner_brace(text, open, close, targets);
            } else {
                // For `))` or a lone `)`, require the preceding parenthesis
                // to end a parsed multiline call.
                let prefix = prefix.trim();
                if prefix.chars().all(|c| ")]}".contains(c)) {
                    let multiline_call = matches!(prefix, "" | ")")
                        && unreported_multiline_closer(original_root, text, close, original);
                    if wrong != b')'
                        || (prefix != "})" && !multiline_call)
                        || error_outside_statement(original_root, text, tokens, close)
                    {
                        return None;
                    }
                    require_clean = true;
                }
                // A space preserves positions and token boundaries.
                fixed.replace_range(close..close + 1, " ");
                close
            };
            let start = report_position(text, at);
            let end = report_position(text, at + usize::from(at == close));
            let opener = if wrong == b')' { '(' } else { '[' };
            Diagnostic {
                message: format!("Missing opening `{opener}`"),
                ..super::recovery_diagnostic(Range::new(start, end))
            }
        }
        _ => return None,
    };
    *parses = parses.checked_sub(1)?;
    let mut tree = parser_pool::parse_r(&fixed).ok()?;
    for (kind, range) in &lists {
        repaired_list(&tree, kind, range.clone())?;
    }
    let root = tree.root_node();
    let mut reports = super::syntax_in_tree(root, &fixed);
    if root.has_error() || !reports.is_empty() {
        if require_clean || lists.len() > 1 || !braces_balance(text, tokens) {
            return None;
        }
        if independent_statement(root, &fixed, open, close, original, &mut reports).is_none() {
            // Only a deletion preserves all the scanner's byte offsets.
            if !inserted.is_empty() || text.as_bytes()[close] != b')' {
                return None;
            }
            if let Some(at) = early_call_closer(text, tokens, close) {
                if error_outside_statement(original_root, text, tokens, close) {
                    return None;
                }
                *parses = parses.checked_sub(1)?;
                fixed.replace_range(close..close + 1, ")");
                fixed.replace_range(at..at + 1, " ");
                tree = clean_parse(&fixed)?;
                report.range = Range::new(report_position(text, at), report_position(text, at + 1));
                reports.clear();
            } else {
                let [later] = reports.as_slice() else {
                    return None;
                };
                if !original.iter().any(|d| d == later) {
                    return None;
                }
                *parses = parses.checked_sub(1)?;
                tree = separate_mismatch(&mut fixed, tokens, open, close, later)?;
            }
        }
    }
    let root = tree.root_node();
    let restore = |ds: &mut [Diagnostic]| {
        for &at in &inserted {
            undo_insertion(ds, report_position(text, at));
        }
    };
    restore(&mut reports);
    if let Some((targets, data_file)) = targets {
        targets.clear();
        super::collect_invalid_assignment_targets(root, &fixed, *data_file, targets);
        restore(targets);
    }
    reports.push(report);
    if let Some((_, second)) = lists.get(1) {
        // The first inserted parenthesis shifted this opener by one byte.
        reports.push(unclosed_list(text, second.start - 1));
    }
    Some(reports)
}

/// The last parenthesis can be correct when an earlier one closed the
/// call before its next argument. Try only the last such boundary.
fn early_call_closer(text: &str, tokens: &[usize], close: usize) -> Option<usize> {
    let end = tokens.partition_point(|&at| at < close);
    let mut depth = 0usize;
    for &at in tokens[..end].iter().rev() {
        match text.as_bytes()[at] {
            b'\n' | b';' => break,
            b')' if depth == 0 && text[at + 1..close].trim_start().starts_with(',') => {
                return Some(at);
            }
            b')' | b']' | b'}' => depth += 1,
            b'(' | b'[' | b'{' => depth = depth.checked_sub(1)?,
            _ => {}
        }
    }
    None
}

/// Even after deleting a stray closer, a later mismatch can leave the
/// whole callback in one ERROR. Verify that correcting that same mismatch
/// gives two distinct statements in the original block.
fn separate_mismatch(
    fixed: &mut String,
    tokens: &[usize],
    open: usize,
    close: usize,
    later: &Diagnostic,
) -> Option<tree_sitter::Tree> {
    let (start, end) = first_mismatch(fixed, tokens)?;
    if start <= close
        || later.range.start != report_position(fixed, end)
        || !later.message.starts_with("Mismatched brackets")
    {
        return None;
    }
    let replacement = match (fixed.as_bytes()[start], fixed.as_bytes()[end]) {
        (b'(', b']') => ")",
        (b'[', b')') => "]",
        _ => return None,
    };
    fixed.replace_range(end..end + 1, replacement);
    let tree = clean_parse(fixed)?;
    let block = tree
        .root_node()
        .named_descendant_for_byte_range(open, end + 1)?;
    let statement_end = fixed[..close].trim_end_matches([' ', '\t']).len();
    if block.kind() != "braced_expression"
        || block.start_byte() != open
        || !block
            .named_children(&mut block.walk())
            .any(|n| n.end_byte() == statement_end)
    {
        return None;
    }
    Some(tree)
}

/// Require the entire statement, including any assignment on its first
/// line. Outside it only independent parser errors may remain. Never
/// replace a previously reported row with an error on another row.
/// The caller has checked lexical brace balance.
fn independent_statement(
    root: tree_sitter::Node,
    fixed: &str,
    open: usize,
    close: usize,
    original: &[Diagnostic],
    reports: &mut Vec<Diagnostic>,
) -> Option<()> {
    reports.retain(|d| d.message != "Missing opening `{`");
    let stmt = root
        .named_children(&mut root.walk())
        .find(|n| !n.has_error() && n.start_byte() <= open && n.end_byte() > close)?;
    let rows = stmt.start_position().row as u32..=stmt.end_position().row as u32;
    // The limit on distinct fault rows does not bound the number of
    // reports on each row. Index them once for the preservation check.
    let repaired_rows: HashSet<_> = reports.iter().map(|d| d.range.start.line).collect();
    if root.kind() != "program"
        || reports.is_empty()
        || !fixed[stmt.start_byte() - stmt.start_position().column..stmt.start_byte()]
            .trim()
            .is_empty()
        || reports.iter().any(|d| {
            rows.contains(&d.range.start.line) || d.message != "R code could not be parsed here"
        })
        || original.iter().any(|d| {
            !rows.contains(&d.range.start.line) && !repaired_rows.contains(&d.range.start.line)
        })
    {
        return None;
    }
    Some(())
}

fn braces_balance(text: &str, tokens: &[usize]) -> bool {
    let mut depth = 0;
    for &at in tokens {
        match text.as_bytes()[at] {
            b'{' => depth += 1,
            b'}' => depth -= 1,
            _ => {}
        }
        if depth < 0 {
            return false;
        }
    }
    depth == 0
}

/// Only move the report from a call's block to a nested block
/// when the real closer aligns with the outer block and a second
/// brace makes the entire file parse cleanly.
fn missing_inner_brace(
    text: &str,
    open: usize,
    close: usize,
    targets: &mut Option<(&mut Vec<Diagnostic>, bool)>,
) -> Option<Vec<Diagnostic>> {
    let at = text[..close].trim_end().len() - 1;
    let indent = |byte| {
        let line = &text[utf16::line_start_at_byte(text, byte)..byte];
        line.len() - line.trim_start().len()
    };
    if indent(open) != indent(at) {
        return None;
    }
    let mut fixed = text.to_owned();
    fixed.insert(at, '}');
    let tree = clean_parse(&fixed)?;
    let block = tree
        .root_node()
        .named_descendant_for_byte_range(at, at + 1)?;
    let inner = block.start_byte();
    if block.kind() != "braced_expression" || indent(inner) <= indent(open) {
        return None;
    }
    if let Some((targets, data_file)) = targets {
        targets.clear();
        super::collect_invalid_assignment_targets(tree.root_node(), &fixed, *data_file, targets);
        undo_insertion(targets, report_position(text, at));
    }
    let range = Range::new(
        report_position(text, inner),
        report_position(text, inner + 1),
    );
    Some(vec![Diagnostic {
        message: "Unclosed `{`: missing matching `}`".to_owned(),
        ..super::recovery_diagnostic(range)
    }])
}

/// The inserted parenthesis must close this argument or parameter
/// list, even if a different insertion would also produce valid R.
fn repaired_list<'tree>(
    tree: &'tree tree_sitter::Tree,
    kind: &str,
    range: std::ops::Range<usize>,
) -> Option<tree_sitter::Node<'tree>> {
    let list = tree
        .root_node()
        .named_descendant_for_byte_range(range.start, range.end)?;
    (list.kind() == kind && list.byte_range() == range && !list.has_error()).then_some(list)
}

fn follows_keyword(prefix: &str, keyword: &str) -> bool {
    prefix
        .trim_end()
        .strip_suffix(keyword)
        .is_some_and(|s| !s.ends_with(|c: char| c.is_alphanumeric() || matches!(c, '_' | '.')))
}

fn function_paren(text: &str, at: usize) -> bool {
    let prefix = &text[..at];
    prefix.trim_end().ends_with('\\') || follows_keyword(prefix, "function")
}

struct Header {
    opener: usize,
    /// Insert before a body brace, or replace a wrong parameter closer.
    at: usize,
}

impl Header {
    fn report(
        &self,
        text: &str,
        position: impl Fn(usize) -> Position,
        diagnostics: &[Diagnostic],
        nested_repair: bool,
    ) -> Diagnostic {
        let at = position(self.at);
        if text.as_bytes()[self.at] == b']' {
            return Diagnostic {
                message: "Mismatched brackets: `(` opened here; close with `)` not `]`.".to_owned(),
                ..super::recovery_diagnostic(Range::new(at, position(self.at + 1)))
            };
        }
        // Keep the delimiter scan's range, including its same-line tie breaking.
        let start = position(self.opener);
        let message = "Unclosed `(`: missing matching `)`";
        if let Some(report) = diagnostics
            .iter()
            .find(|d| d.range.start == start && d.message == message)
        {
            return report.clone();
        }
        // Keep a report on the last parameter's line if the parser flagged
        // the brace there. A nested repair can hide both endpoints.
        // A brace on its own line is outside the header.
        if at.line != start.line
            && !text[utf16::line_start_at_byte(text, self.at)..self.at]
                .trim()
                .is_empty()
            && (diagnostics.iter().any(|d| d.range.start == at)
                || (nested_repair && !diagnostics.iter().any(|d| d.range.start.line == start.line)))
        {
            return Diagnostic {
                message: "Missing )".to_owned(),
                ..super::recovery_diagnostic(Range::new(at, at))
            };
        }
        let line = text[utf16::line_start_at_byte(text, self.opener)..]
            .lines()
            .next()
            .unwrap_or("");
        let end = Position::new(start.line, super::end_of_meaningful_content(line)).min(at);
        Diagnostic {
            message: message.to_owned(),
            ..super::recovery_diagnostic(Range::new(start, end))
        }
    }
}

/// Skip comments using the scanner's offsets so a hash inside a quoted
/// default never hides the end of the expression.
fn before_block<'a>(text: &'a str, tokens: &[usize], brace: usize) -> &'a str {
    let mut prefix = text[..brace].trim_end();
    for &at in tokens.iter().rev() {
        match text.as_bytes()[at] {
            b'\n' if at >= prefix.len() => {}
            b'#' if !prefix[at..].contains('\n') => prefix = text[..at].trim_end(),
            _ => break,
        }
    }
    prefix
}

/// Look for a body opening directly in a parameter list or `for` header.
/// Skip blocks in defaults and loop sequences, including nested loop bodies.
/// A call like `list()` can itself finish the final default. Keep a
/// second candidate in case the first block was part of an expression.
fn broken_headers(text: &str, tokens: &[usize]) -> Vec<Header> {
    let bytes = text.as_bytes();
    let mut open = Vec::new();
    let mut candidates = Vec::new();
    let mut body_after = None;
    for (index, &at) in tokens.iter().enumerate() {
        match bytes[at] {
            b'{' => {
                if candidates.len() < 2
                    && let Some(&paren) = open.last()
                    && bytes[paren] == b'('
                    && (function_paren(text, paren) || follows_keyword(&text[..paren], "for"))
                    && let prefix = before_block(text, &tokens[..index], at)
                    && !ends_with_operator(prefix)
                    && !follows_keyword(prefix, "else")
                    && !follows_keyword(prefix, "in")
                    && !follows_keyword(prefix, "repeat")
                    && !body_after.is_some_and(|end| only_trivia(&text[end..at]))
                {
                    // The next broken header can enclose this one when
                    // the inner function is itself a parameter default.
                    open.pop();
                    candidates.push(Header { opener: paren, at });
                }
                open.push(at);
            }
            b'(' | b'[' => open.push(at),
            b')' | b']' | b'}' => {
                body_after = open.pop().and_then(|start| {
                    if bytes[start] != b'(' {
                        return None;
                    }
                    let function = function_paren(text, start);
                    if function && bytes[at] == b']' && candidates.len() < 2 {
                        candidates.push(Header { opener: start, at });
                        return Some(at + 1);
                    }
                    (bytes[at] == b')'
                        && (function
                            || ["if", "while", "for"]
                                .iter()
                                .any(|keyword| follows_keyword(&text[..start], keyword))))
                    .then_some(at + 1)
                });
            }
            _ => {}
        }
    }
    // A broken block can move its fault to a later, balanced block.
    if !candidates.is_empty() && !braces_balance(text, tokens) {
        candidates.clear();
    }
    candidates
}

/// Count the rows where the grammar recovered, including errors hidden
/// inside a larger ERROR. Break ties by error count when a body fault
/// shares the header line.
fn fault_rows(root: tree_sitter::Node) -> (usize, usize) {
    fn visit(node: tree_sitter::Node, last: &mut Option<usize>, count: &mut (usize, usize)) {
        if node.is_error() || node.is_missing() {
            let row = node.start_position().row;
            count.0 += usize::from(last.replace(row) != Some(row));
            count.1 += 1;
        }
        let mut cursor = node.walk();
        for child in node.children(&mut cursor).filter(|n| n.has_error()) {
            visit(child, last, count);
        }
    }
    let mut count = (0, 0);
    visit(root, &mut None, &mut count);
    count
}

/// A broken header can borrow the body's first call closer and strand
/// balanced brackets throughout the body. Check that the insertion closes
/// this parameter list. An independently verified second edit can
/// explain even a tie in fault counts, as when two errors balance.
fn confirm_headers(
    original: tree_sitter::Node,
    text: &str,
    edits: &[Header],
    original_faults: Option<&[Position]>,
    position: impl Fn(usize) -> Position,
    parses: &mut usize,
    targets: &mut Option<(&mut Vec<Diagnostic>, bool)>,
) -> Option<Vec<Diagnostic>> {
    *parses = parses.checked_sub(1)?;
    let mut repaired = text.to_owned();
    let mut inserted = Vec::new();
    for &Header { at, .. } in edits {
        let byte = at + inserted.len();
        if text.as_bytes()[at] == b']' {
            repaired.replace_range(byte..byte + 1, ")");
        } else {
            repaired.insert(byte, ')');
            inserted.push(at);
        }
    }
    let tree = parser_pool::parse_r(&repaired).ok()?;
    let root = tree.root_node();
    let mut definition = None;
    for &Header { opener, at } in edits {
        let offset = |byte| byte + inserted.partition_point(|&i| i < byte);
        let range = offset(opener)..offset(at) + 1;
        // A for header has no parameters node. Only accept a single
        // insertion that closes this loop and clears every parser error.
        // Raven can still reject expressions the grammar accepts.
        if follows_keyword(&text[..opener], "for") {
            let stmt = root.named_descendant_for_byte_range(range.start, range.end)?;
            if !(edits.len() == 1
                && !root.has_error()
                && stmt.kind() == "for_statement"
                && stmt.child_by_field_name("open")?.start_byte() == opener
                && stmt.child_by_field_name("close")?.start_byte() == at)
            {
                return None;
            }
            let mut reports = super::syntax_in_tree(root, &repaired);
            undo_insertion(&mut reports, position(at));
            if let Some((targets, data_file)) = targets {
                targets.clear();
                super::collect_invalid_assignment_targets(root, &repaired, *data_file, targets);
                undo_insertion(targets, position(at));
            }
            return Some(reports);
        }
        let params = repaired_list(&tree, "parameters", range)?;
        if original_faults.is_some() {
            definition = params.parent();
        }
    }
    let restore = |reports: &mut [Diagnostic]| {
        // Undo insertions from left to right in original coordinates.
        for &at in &inserted {
            undo_insertion(reports, position(at));
        }
    };
    let mut reports = super::syntax_in_tree(root, &repaired);
    if let Some(report) = reports.first_mut() {
        let header = edits[0].opener;
        if confirm_remaining_fault(root, &repaired, report, parses, header) {
            // A mismatched outer pair may have a wrong opener instead. A
            // replacement inside it gives no evidence for moving that error.
            if inserted.len() != edits.len()
                && report.message.starts_with("Mismatched brackets")
                && let Some((open, close)) =
                    first_mismatch(&repaired, &parser_pool::recovery_tokens(&repaired))
                && open < header
                && close > header
            {
                return None;
            }
            // Even an extra closer can strand the real block closer.
            reports.truncate(1);
        } else if inserted.len() != edits.len() {
            // A replacement must clear every error, alone or with one confirmed edit.
            return None;
        } else if definition
            .zip(original_faults)
            .is_some_and(|(function, faults)| {
                independent_fault(root, &repaired, function, faults, &reports)
            })
        {
            // broken_headers verified lexical brace balance, and the
            // insertion did not change it. Recovery can strand a real
            // block closer after a malformed condition.
            reports.retain(|d| d.message != "Missing opening `{`");
        } else if definition.is_some_and(|f| {
            !f.has_error() && f.end_position().row < reports[0].range.start.line as usize
        }) && reports.len() > 1
            // A repaired header can expose a broken call in a later
            // statement, with an independent error between them.
            && let Some(mut remaining) = confirm_block_mismatch(
                root,
                &repaired,
                &parser_pool::recovery_tokens(&repaired),
                &reports,
                parses,
                targets,
            )
        {
            restore(&mut remaining);
            if let Some((targets, _)) = targets {
                restore(targets);
            }
            return Some(remaining);
        } else {
            // Without independent confirmation, require a localized
            // improvement. A multiline default may itself lack a closer.
            let remaining = fault_rows(root);
            if reports.len() > 1
                || remaining.0 > 1
                || remaining >= fault_rows(original)
                || (root.has_error()
                    && edits.iter().any(|edit| {
                        let header = text[edit.opener..edit.at].trim_end();
                        header.ends_with(')') && header.contains('\n')
                    }))
                || crosses_lines(root, &repaired)
            {
                return None;
            }
        }
    } else if root.has_error() {
        return None;
    }
    restore(&mut reports);
    if let Some((targets, data_file)) = targets {
        targets.clear();
        super::collect_invalid_assignment_targets(root, &repaired, *data_file, targets);
        restore(targets);
    }
    Some(reports)
}

/// A later malformed statement such as `if x) {...}` can itself have
/// multiple reports. Accept an otherwise clean definition only if no
/// subsequent fault row disappears. Require a parser error on the
/// later statement itself. Delimiter reports alone can be fallout
/// from a swallowed call, which still needs suffix recovery.
fn independent_fault(
    root: tree_sitter::Node,
    text: &str,
    function: tree_sitter::Node,
    faults: &[Position],
    reports: &[Diagnostic],
) -> bool {
    let start = function.start_position().row as u32;
    let end = function.end_position().row as u32;
    let first = reports[0].range.start.line;
    if function.kind() != "function_definition"
        || function.has_error()
        || !(start..=end).contains(&faults[0].line)
        || reports[0].message != "R code could not be parsed here"
        || reports
            .iter()
            .any(|d| d.range.start.line <= end || d.message.starts_with("Unclosed"))
        || faults
            .iter()
            .any(|p| p.line > end && !reports.iter().any(|d| d.range.start.line == p.line))
    {
        return false;
    }
    if reports.iter().all(|d| d.range.start.line == first) {
        return true;
    }
    // A fault in the middle of a statement can strand its enclosing
    // delimiters. For multiple rows, require an error on the first token
    // (as in `if x)`), and either existing reports on the other rows
    // or a new statement at program scope.
    let Some(line) = text.lines().nth(first as usize) else {
        return false;
    };
    let start = Position::new(
        first,
        utf16::utf16_len(line) - utf16::utf16_len(line.trim_start()),
    );
    if !reports.iter().any(|d| d.range.start == start) {
        return false;
    }
    reports
        .iter()
        .all(|d| d.range.start.line == first || faults.iter().any(|p| p.line == d.range.start.line))
        || root
            .named_children(&mut root.walk())
            .find(|n| n.has_error())
            .is_some_and(|n| {
                n.start_position().row as u32 == first && n.start_byte() > function.end_byte()
            })
}

/// Verify a single additional repair, without starting suffix recovery
/// recursively. A missing comma may be reported on the next argument,
/// or at the start of a multiline argument instead of its end.
fn confirm_remaining_fault(
    root: tree_sitter::Node,
    text: &str,
    report: &mut Diagnostic,
    parses: &mut usize,
    header: usize,
) -> bool {
    let mut confirm = |fixed: &str| {
        *parses = parses.checked_sub(1)?;
        clean_parse(fixed)
    };
    let line_start = text
        .split_inclusive('\n')
        .take(report.range.start.line as usize)
        .map(str::len)
        .sum::<usize>();
    let line = text[line_start..].split('\n').next().unwrap_or("");
    let at = utf16::utf16_column_to_byte_offset(line, report.range.start.character);
    let byte = line_start + at;
    // A stray closer inside a balanced block can strand both the block
    // and its enclosing call. Check the actual closer against the grammar.
    let candidate = if byte < header
        && report.message.starts_with("Unclosed")
        && let Some((open, extra)) = first_mismatch(text, &parser_pool::recovery_tokens(text))
        && open > byte
        && text.as_bytes()[open] == b'{'
    {
        extra
    } else {
        byte
    };
    if let Some(&wrong @ (b')' | b']')) = text.as_bytes().get(candidate) {
        let mut fixed = text.to_owned();
        // The scan requires balanced braces. A closer against a block
        // is extra, whereas a call or subset may need the other closer.
        let mismatch = report.message.starts_with("Mismatched brackets")
            && !report.message.starts_with("Mismatched brackets: `{`");
        if mismatch {
            fixed.replace_range(
                candidate..candidate + 1,
                if wrong == b')' { "]" } else { ")" },
            );
        } else {
            fixed.remove(candidate);
        }
        if confirm(&fixed).is_none() {
            return false;
        }
        if candidate != byte {
            report.range.start = report_position(text, candidate);
        }
        // The parser can include the following body brace in the ERROR.
        report.range.end = Position::new(report.range.start.line, report.range.start.character + 1);
        if !mismatch {
            let open = if wrong == b')' { '(' } else { '[' };
            report.message = format!("Missing opening `{open}`");
        }
        return true;
    }
    if report.message.starts_with("Unclosed") {
        let end = line.trim_end();
        let (offset, close) = match line.as_bytes().get(at) {
            Some(b'(') => (end.len(), ')'),
            Some(b'[') => (end.strip_suffix(')').unwrap_or(end).len(), ']'),
            _ => return false,
        };
        let mut fixed = text.to_owned();
        fixed.insert(line_start + offset, close);
        return confirm(&fixed).is_some();
    }
    if let Some(byte) = comma_boundary(root, text) {
        let mut fixed = text.to_owned();
        fixed.insert(byte, ',');
        if confirm(&fixed).is_some() {
            let start = report_position(text, byte);
            report.range = Range::new(start, start);
            report.message = "Missing comma between arguments".to_owned();
            return true;
        }
    }
    // A missing call closer can also be reported at line end. Avoid
    // moving an earlier unclosed call onto a continuation line.
    if report.message == "R code could not be parsed here"
        && at == line.trim_end().len()
        && let Some((open, close)) = first_mismatch(text, &parser_pool::recovery_tokens(text))
        && text.as_bytes()[open] == b'('
        && text.as_bytes()[close] == b'}'
        && open < byte
        && byte < close
    {
        let mut fixed = text.to_owned();
        fixed.insert(byte, ')');
        if let Some(tree) = confirm(&fixed)
            && let Some(args) = repaired_list(&tree, "arguments", open..byte + 1)
        {
            if open >= line_start {
                report.range.end = report.range.start;
                report.message = "Missing )".to_owned();
            } else if !args
                .named_children(&mut args.walk())
                .any(|n| n.kind() == "argument" && n.start_byte() >= line_start)
            {
                // Keep a report on a new argument, but anchor a continued
                // argument at the call it left open.
                *report = unclosed_list(text, open);
            }
            return true;
        }
    }
    false
}

fn unclosed_list(text: &str, open: usize) -> Diagnostic {
    let start = report_position(text, open);
    let line = utf16::line_at_byte(text, open).unwrap_or_default();
    let end = Position::new(start.line, utf16::utf16_len(line.trim_end()));
    let (left, right) = match &text.as_bytes()[open..] {
        [b'[', b'[', ..] => ("[[", "]]"),
        [b'[', ..] => ("[", "]"),
        _ => ("(", ")"),
    };
    Diagnostic {
        message: format!("Unclosed `{left}`: missing matching `{right}`"),
        ..super::recovery_diagnostic(Range::new(start, end))
    }
}

fn undo_insertion(reports: &mut [Diagnostic], pos: Position) {
    for d in reports {
        for p in [&mut d.range.start, &mut d.range.end] {
            if p.line == pos.line && p.character > pos.character {
                p.character -= 1;
            }
        }
    }
}

fn report_position(text: &str, byte: usize) -> Position {
    Position::new(
        text[..byte].matches('\n').count() as u32,
        utf16::utf16_len(&text[utf16::line_start_at_byte(text, byte)..byte]),
    )
}

/// R accepts empty arguments. If a comma already follows the argument,
/// prefer the boundary before it even when a second comma could parse.
fn comma_boundary(root: tree_sitter::Node, text: &str) -> Option<usize> {
    let error = super::first_nested_error_with_children(root)?;
    let line = error.start_byte() - error.start_position().column;
    let after = &text[error.end_byte()..];
    let starts_line = line > 0 && text[line..error.start_byte()].trim().is_empty();
    let ends_line = error.start_position().row != error.end_position().row
        || after
            .trim_start_matches([' ', '\t', '\r'])
            .starts_with('\n');
    if starts_line && (!ends_line || skip_trivia(after).starts_with(',')) {
        Some(text[..line].trim_end().len())
    } else {
        ends_line.then_some(error.end_byte())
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
fn only_trivia(source: &str) -> bool {
    skip_trivia(source).is_empty()
}

fn skip_trivia(mut source: &str) -> &str {
    loop {
        source = source.trim_start();
        if !source.starts_with('#') {
            return source;
        }
        let Some((_, rest)) = source.split_once('\n') else {
            return "";
        };
        source = rest;
    }
}

/// A newline after a binary operator continues a consequence. Skipping
/// blank and comment lines keeps the next candidate past the continuation.
/// The scanner emits no tokens between a real comment and its newline.
fn continued(text: &str, tokens: &[usize], index: usize) -> bool {
    let newline = tokens[index];
    let line = utf16::line_start_at_byte(text, newline);
    let end = tokens[..index]
        .last()
        .copied()
        .filter(|&at| text.as_bytes()[at] == b'#')
        .unwrap_or(newline);
    let code = text[line..end].trim_end();
    code.is_empty() || ends_with_operator(code)
}

fn ends_with_operator(code: &str) -> bool {
    code.ends_with(|c| "+-*/^:~$@=<>!&|?%".contains(c))
}

enum Purpose {
    ConfirmOpener,
    ReplaceSuffix,
}

struct Cut {
    bytes: std::ops::Range<usize>,
    missing_paren: bool,
    outer_unclosed: bool,
    in_block: bool,
    /// First line-initial else that needs an enclosing block in this slice.
    alternative: Option<usize>,
}

/// The first separator after the fault whose suffix balances on its own.
/// Find the enclosing block's end lexically, since an ERROR can swallow
/// its closing brace. Scan backwards to allow a missing opener's partner
/// on the faulty line without cutting before a later matching closer.
fn tail(text: &str, tokens: &[usize], fault: usize, purpose: Purpose) -> Option<Cut> {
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
    for index in (from..until).rev() {
        let at = tokens[index];
        match bytes[at] {
            // An else inside another block already has its real braces.
            b'e' if needed.is_empty() => alternative = Some(at),
            b'\n' | b';' if needed.is_empty() => {
                if matches!(purpose, Purpose::ReplaceSuffix)
                    && alternative.is_some()
                    && bytes[at] == b'\n'
                    && continued(text, tokens, index)
                {
                    continue;
                }
                cut = Some((at + 1, alternative));
            }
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
    // A wrapper supplies only the block. Its closing brace can still
    // carry a report for a missing parenthesis outside that block.
    let outer_unclosed = alternative.is_some()
        && matches!(open.as_slice(), [.., paren, _] if bytes[*paren] == b'(' && !function_paren(text, *paren))
        && {
            let mut depth = 0usize;
            !tokens.iter().skip(until + 1).any(|&at| {
                match bytes[at] {
                    b'(' => depth += 1,
                    b')' if depth == 0 => return true,
                    b')' => depth -= 1,
                    _ => {}
                }
                false
            })
        };
    Some(Cut {
        outer_unclosed,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_skips_the_condition_trial_with_an_independent_error() {
        for separator in ["\n", "; "] {
            let text = &format!(
                "f <- function(x) {{\n  while x > 1) {{\n    x <- x - 1\n  }}\n  x\n}}{separator}z <- * 2; z <- * 2;\n"
            );
            let mut parses = 6;
            let tree = parser_pool::parse_r(text).unwrap();
            assert!(
                confirm_condition(
                    tree.root_node(),
                    text,
                    &parser_pool::recovery_tokens(text),
                    &mut parses,
                    &mut None
                )
                .is_none()
            );
            assert_eq!(parses, 6);
        }
    }

    #[test]
    fn recovery_skips_the_comma_trial_with_an_independent_error() {
        let text = r#"test_that("parse_dates handles mixed formats" {
  x <- c("2024-01-02", "02/01/2024", NA)
  expect_true(is.na(x[3]))
})
z <- * 2; z <- * 2;
"#;
        let tree = parser_pool::parse_r(text).unwrap();
        let root = tree.root_node();
        let mut parses = 6;
        assert!(
            inner_mismatch(
                root,
                text,
                &parser_pool::recovery_tokens(text),
                &mut parses,
                &mut None
            )
            .is_none()
        );
        assert_eq!(parses, 6);
    }

    fn remaining_block_trials(text: &str) -> usize {
        let tree = parser_pool::parse_r(text).unwrap();
        let root = tree.root_node();
        let mut parses = 6;
        let reports = super::super::syntax_in_tree(root, text);
        assert!(
            confirm_block_mismatch(
                root,
                text,
                &parser_pool::recovery_tokens(text),
                &reports,
                &mut parses,
                &mut None,
            )
            .is_none()
        );
        parses
    }

    #[test]
    fn recovery_skips_the_nested_trial_with_an_independent_error() {
        let text = r#"f <- function(xs) {
  lapply(xs, function(x) {
    local({
      print(x)
    }))
  })
}
z <- * 2; z <- * 2;
"#;
        assert_eq!(remaining_block_trials(text), 6);
    }

    #[test]
    fn recovery_skips_the_early_trial_with_an_independent_error() {
        let text = r#"server <- function(input, output, session) {
  output$stats <- renderTable({
    data.frame(stat = c("mean", "sd")), value = c(mean(mtcars[[input$var]]), sd(mtcars[[input$var]])))
  })
}
z <- * 2; z <- * 2;
"#;
        // The first deletion can still preserve independent errors.
        assert_eq!(remaining_block_trials(text), 5);
    }
}
