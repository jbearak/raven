//! An ERROR can swallow independent statements. Try one header,
//! delimiter or operand repair, then check balanced suffixes on failure.
//! All other analysis keeps the original tree.

use crate::{parser_pool, utf16};
use tower_lsp::lsp_types::{Diagnostic, Position, Range};
use tree_sitter::Node;

mod headers;

const LIMIT: usize = 32;

pub(super) fn recover(
    root: Node,
    text: &str,
    diagnostics: &mut Vec<Diagnostic>,
    mut targets: Option<(&mut Vec<super::AssignmentTarget>, bool)>,
) {
    let Some(faults) = fault_rows(diagnostics) else {
        return;
    };
    let tokens = parser_pool::recovery_tokens(text);
    if let Some(reports) = headers::confirm(root, text, &tokens, &mut targets) {
        *diagnostics = reports;
        return;
    }
    reparse_tails(root, text, &tokens, faults, diagnostics, targets);
}

/// Try at most 32 cuts on files with at most 32 distinct fault rows.
/// Charge overlapping suffixes against twice the input length, even on a
/// refused parse. Only a successful, local parse can replace diagnostics.
/// A second fault can schedule another cut, never another recovery pass.
/// At most three single-line checks are independent of that budget: a
/// preceding call, a later MISSING token and a split at a semicolon.
fn reparse_tails(
    root: Node,
    text: &str,
    tokens: &[usize],
    mut faults: std::collections::BTreeMap<u32, Position>,
    diagnostics: &mut Vec<Diagnostic>,
    mut targets: Option<(&mut Vec<super::AssignmentTarget>, bool)>,
) {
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

    let mut paired = None;
    match block_faults(root, text, tokens, diagnostics, position) {
        Some(BlockFaults::Paired { range, close }) => {
            // The apparent unclosed brace stays until its own suffix
            // succeeds, possibly on a retry after a full conditional.
            faults.clear();
            faults.insert(range.start.line, range.start);
            let mut report = diagnostics[0].clone();
            report.range = range;
            report.message = "R code could not be parsed here".into();
            paired = Some((report, close));
        }
        Some(BlockFaults::Separate(reports)) => {
            let Some(rows) = fault_rows(&reports) else {
                return;
            };
            *diagnostics = reports;
            faults = rows;
        }
        None => {}
    }
    check_call_lines(
        root,
        text,
        tokens,
        &starts,
        diagnostics,
        &mut faults,
        position,
    );
    let mut faults = faults.into_values();
    let mut covered = 0;
    let mut budget = text.len().saturating_mul(2);
    let mut retry = None;
    let mut resume = None;
    let mut checked_prefix = false;
    let mut remaining = LIMIT;
    while remaining > 0 {
        remaining -= 1;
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
        let Some(cut) = tail(text, tokens, byte, Purpose::Statements) else {
            continue;
        };
        let slice = cut.bytes;
        // The outer program can resume after the real block closer, which
        // may have a comment after it on its line.
        if slice.end > covered
            && slice.end < text.len()
            && text[slice.end + 1..]
                .trim_start_matches([' ', '\t', '\r'])
                .starts_with(['\n', ';', '#'])
        {
            resume = Some(position(slice.end + 1));
        }
        let source = &text[slice.clone()];
        if source.len() > budget || source.trim().is_empty() {
            continue;
        }
        budget -= source.len();
        // A newline before else is legal inside a block. In other cases
        // adding braces can hide an incomplete statement at the end.
        let wrap = cut.alternative.is_some();
        let wrapped;
        let source = if wrap {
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
        let replacement = tree.root_node();
        if crosses_lines(replacement, source) {
            // A complete conditional inside the wrapper can still be
            // followed by a separate fault. Skip the whole statement,
            // including any assignment, and undo the opening brace.
            if let Some(at) = cut.alternative
                && let Some(block) = replacement.named_child(0)
                && let offset = at - slice.start + 1
                && let Some(stmt) = block.named_children(&mut block.walk()).find(|n| {
                    !n.has_error()
                        && n.start_byte() < offset
                        && n.end_byte() > offset + 4
                        && n.end_byte() <= slice.len() + 1
                })
            {
                retry = Some(position(slice.start + stmt.end_byte() - 1));
            }
            continue;
        }
        if paired
            .as_ref()
            .is_some_and(|(_, close)| *close == slice.end)
            && let Some((report, _)) = paired.take()
        {
            diagnostics.retain(|d| {
                !d.message.starts_with("Unclosed `") || d.range.start >= report.range.start
            });
            diagnostics.push(report);
        }
        covered = covered.max(slice.end);
        let start = position(slice.start);
        let end = position(slice.end);
        // A semicolon swallowed as an argument can have its own ERROR.
        let replace = position(if text.as_bytes()[slice.start - 1] == b';' {
            slice.start - 1
        } else {
            slice.start
        });
        let limit = if wrap && slice.end < text.len() {
            Position::new(end.line, end.character + 1)
        } else {
            end
        };
        // A semicolon misread inside a call can leave both halves of
        // the same pair reported as stray. Confirm the isolated prefix.
        if replace < start
            && !nested
            && !checked_prefix
            && cut.block.is_none()
            && fault.line == start.line
            && diagnostics
                .iter()
                .any(|d| d.range.start == fault && d.message.starts_with("Unclosed `(`"))
            && diagnostics.iter().any(|d| {
                d.range.start > fault
                    && d.range.start < replace
                    && d.message == "Missing opening `(`"
            })
        {
            checked_prefix = true;
            let prefix = &text[starts[start.line as usize]..slice.start - 1];
            if let Ok(tree) = parser_pool::parse_r(prefix)
                && tree.root_node().has_error()
                && let mut isolated = super::syntax_in_tree(tree.root_node(), prefix)
                && isolated.len() == 1
            {
                shift(&mut isolated, Position::new(start.line, 0), 0);
                diagnostics
                    .retain(|d| d.range.start.line != start.line || d.range.start >= replace);
                diagnostics.extend(isolated);
            }
        }
        diagnostics.retain(|d| {
            d.range.start <= fault
                || d.range.start < replace
                || d.range.start >= limit
                || (cut.outer_unclosed && d.range.start == end)
        });
        let mut reports = super::syntax_in_tree(replacement, source);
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
        let clean_end = if replacement.has_error() {
            retry
                .and_then(|p| starts.get(p.line as usize))
                .copied()
                .unwrap_or(slice.start)
        } else {
            slice.end
        };
        // Juxtaposition needs a clean tree. Confirm the complete lines
        // before the next fault independently, charging the same budgets.
        // Keep the retry at the parser fault, past any newly found pair.
        if replacement.has_error()
            && clean_end > slice.start
            && remaining > 0
            && let prefix = &text[slice.start..clean_end]
            && prefix.len() <= budget
        {
            remaining -= 1;
            budget -= prefix.len();
            if let Ok(tree) = parser_pool::parse_r(prefix) {
                // Like a clean suffix, the prefix reports what it would report
                // alone: a fault earlier on its first row is not evidence
                // against the statement after the cut.
                let mut found = Vec::new();
                super::juxtaposition::collect_juxtaposed_expression_errors(
                    tree.root_node(),
                    prefix,
                    0,
                    &mut found,
                );
                shift(&mut found, start, 0);
                diagnostics.extend(found);
            }
        }
        if clean_end > slice.start
            && let Some((targets, data_file)) = &mut targets
        {
            // The parser can even join `1` and a following `L <-` across
            // the cut into a single integer literal used as a target.
            targets.retain(|d| d.bytes.end <= slice.start || d.bytes.start >= clean_end);
            let mut recovered = Vec::new();
            super::collect_invalid_assignment_targets(
                replacement,
                source,
                *data_file && cut.block.is_none(),
                &mut recovered,
            );
            let offset = slice.start - usize::from(wrap);
            for mut target in recovered {
                target.bytes.start += offset;
                target.bytes.end += offset;
                target.start_row += start.line;
                target.end_row += start.line;
                if target.bytes.start < clean_end {
                    targets.push(target);
                }
            }
        }
        diagnostics.extend(reports);
    }
}

fn check_call_lines(
    root: Node,
    text: &str,
    tokens: &[usize],
    starts: &[usize],
    diagnostics: &mut Vec<Diagnostic>,
    faults: &mut std::collections::BTreeMap<u32, Position>,
    position: impl Fn(usize) -> Position,
) {
    // A missing call closer can put the first ERROR on the next
    // statement. Check at most one preceding line, including its EOL.
    if let Some((&row, _)) = faults.first_key_value()
        && row > 0
        && let Some(&next) = starts.get(row as usize)
        && let previous = starts[row as usize - 1]
        && let Some(&opener) = tokens
            .iter()
            .find(|&&i| i >= previous && i < next && text.as_bytes()[i] == b'(')
        && let Some(cut) = tail(text, tokens, opener, Purpose::CheckCall)
        && cut.missing_paren.is_some()
        && cut.bytes.start == next
        && let Ok(tree) = parser_pool::parse_r(&text[previous..next])
        && tree.root_node().has_error()
    {
        let mut prefix = super::syntax_in_tree(tree.root_node(), &text[previous..next]);
        shift(&mut prefix, Position::new(row - 1, 0), 0);
        if let Some(d) = prefix.first() {
            faults.insert(row - 1, d.range.start);
            diagnostics.extend(prefix);
        }
    }
    // A later call can have a MISSING closer inside the same ERROR.
    // Check at most one such line. Both parses and the delimiter scan
    // must identify the same opener before adding a new report.
    if let Some(missing) = super::find_first_missing_descendant(root)
        && missing.kind() == ")"
        && let Some(args) = missing.parent()
        && args.kind() == "arguments"
        && let row = args.start_position().row
        && row == missing.start_position().row
        && faults
            .first_key_value()
            .is_some_and(|(&first, _)| first < row as u32)
        && !faults.contains_key(&(row as u32))
        && let Some(cut) = tail(text, tokens, args.start_byte(), Purpose::CheckCall)
        && cut.missing_paren == Some(args.start_byte())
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
            faults.insert(start.line, start);
        }
    }
}

/// Stop at the first excess row, even for a dense recovery tree.
fn fault_rows(diagnostics: &[Diagnostic]) -> Option<std::collections::BTreeMap<u32, Position>> {
    let mut faults = std::collections::BTreeMap::new();
    for d in diagnostics {
        let pos = d.range.start;
        let first = faults.entry(pos.line).or_insert(pos);
        *first = pos.min(*first);
        if faults.len() > LIMIT {
            return None;
        }
    }
    (!faults.is_empty()).then_some(faults)
}

enum BlockFaults {
    Separate(Vec<Diagnostic>),
    Paired { range: Range, close: usize },
}

/// On 0.26 a function or callback can become one ERROR, even though the
/// grammar still identifies separate body statements. Read those existing
/// nodes only when a later, independently identifiable fault took over
/// the sole report for the block.
fn block_faults(
    root: Node,
    text: &str,
    tokens: &[usize],
    diagnostics: &[Diagnostic],
    position: impl Fn(usize) -> Position,
) -> Option<BlockFaults> {
    let first = diagnostics.first()?;
    let error = root
        .named_children(&mut root.walk())
        .find(|n| n.is_error() && n.start_position().row < n.end_position().row)?;
    let body = error
        .children_by_field_name("body", &mut error.walk())
        .find(Node::has_error)?;
    let mut reports = Vec::new();
    if first.message == "Unclosed string literal"
        && diagnostics.len() == 1
        && let Some(quote) = error
            .children(&mut error.walk())
            .find(|n| super::is_string_quote_kind(n.kind()))
        && quote.start_position().row > body.end_position().row
        && first.range.start.line == body.start_position().row as u32
    {
        super::collect_syntax_errors(body, text, &mut reports);
        // A stray quote can hide the first newline after the body and
        // pair with a later string's opener. A newline inside that string
        // then looks like code, so only the first newline is evidence.
        let newline = body.end_byte() + text[body.end_byte()..].find('\n')?;
        if tokens.binary_search(&newline).is_ok() {
            let mut string = first.clone();
            string.range.start = position(quote.start_byte());
            string.range.end = position(quote.end_byte());
            reports.push(string);
        } else if reports.len() != 1 {
            // A missing opening quote can expose string contents as code,
            // even a whole nested call. Without a unique body error, keep
            // the original string report.
            return None;
        }
    } else if diagnostics.len() <= 2
        && diagnostics.iter().all(|d| {
            d.message.starts_with("Unclosed `")
                && d.range.start.line < body.start_position().row as u32
        })
        && let Some(cut) = tail(text, tokens, body.start_byte(), Purpose::Statements)
        && let Some(brace) = cut.block
        && cut.bytes.end < error.end_byte()
        && diagnostics.iter().any(|d| d.range.start == position(brace))
        && matches!(
            (
                diagnostics.len(),
                text[cut.bytes.end..error.end_byte()].trim()
            ),
            (1, "}") | (2, "})")
        )
        && let range = super::minimize_error_range(error, &mut utf16::Utf16Cursor::new(text))
        && range.start.line == body.start_position().row as u32
    {
        return Some(BlockFaults::Paired {
            range,
            close: cut.bytes.end,
        });
    } else if diagnostics.len() == 1
        && let Some(missing) = super::find_first_missing_descendant(error)
        && missing.kind() == ")"
        && position(missing.start_byte()) == first.range.start
        && let Some(args) = missing.parent()
        && args.kind() == "arguments"
        && let Some(cut) = tail(text, tokens, args.start_byte(), Purpose::CheckCall)
        && cut.missing_paren == Some(args.start_byte())
    {
        if body.end_byte() < args.start_byte() {
            super::collect_syntax_errors(body, text, &mut reports);
        }
        super::collect_syntax_errors(missing, text, &mut reports);
    } else {
        return None;
    }
    Some(BlockFaults::Separate(reports))
}

/// An ERROR spanning multiple lines of code may itself have swallowed
/// another statement. Walk only erroneous subtrees, without recursion.
fn crosses_lines(root: Node, source: &str) -> bool {
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if node.is_error() {
            if source.as_bytes()[node.byte_range()]
                .trim_ascii()
                .contains(&b'\n')
            {
                return true;
            }
        } else if node.has_error() {
            stack.extend(node.children(&mut node.walk()).filter(Node::has_error));
        }
    }
    false
}

fn follows_keyword(prefix: &str, keyword: &str) -> bool {
    prefix
        .trim_end()
        .strip_suffix(keyword)
        .is_some_and(|s| !s.ends_with(|c: char| c.is_alphanumeric() || matches!(c, '_' | '.')))
}

fn follows_function(prefix: &str) -> bool {
    prefix.trim_end().ends_with('\\') || follows_keyword(prefix, "function")
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HeaderKind {
    Function,
    Loop,
    If,
}

/// These forms need both a parenthesized header and a body after it.
fn header_kind(prefix: &str) -> Option<HeaderKind> {
    if follows_function(prefix) {
        Some(HeaderKind::Function)
    } else if follows_keyword(prefix, "while") || follows_keyword(prefix, "for") {
        Some(HeaderKind::Loop)
    } else if follows_keyword(prefix, "if") {
        Some(HeaderKind::If)
    } else {
        None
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

/// Skip whitespace and whole comments without interpreting hashes in strings.
fn before_token<'a>(text: &'a str, tokens: &[usize], index: usize) -> &'a str {
    trim_trivia(&text[..tokens[index]], &tokens[..index])
}

fn trim_trivia<'a>(text: &'a str, tokens: &[usize]) -> &'a str {
    let mut prefix = text.trim_end();
    for &at in tokens.iter().rev() {
        match text.as_bytes()[at] {
            b'\n' if at >= prefix.len() => {}
            b'#' if !prefix[at..].contains('\n') => prefix = text[..at].trim_end(),
            _ => break,
        }
    }
    prefix
}

fn needs_operand(code: &str) -> bool {
    code.ends_with(|c| "+-*/^:~$@=<>!&|?%([{,".contains(c))
        || header_kind(code).is_some()
        || follows_keyword(code, "else")
        || follows_keyword(code, "repeat")
}

/// Return the code before the matching opener of a trailing `)`.
/// Only balanced suffix boundaries are checked, so the walks over successive
/// headers don't overlap. Scanner tokens distinguish comments from quoted `#`.
fn before_parens<'a>(text: &'a str, tokens: &[usize]) -> Option<&'a str> {
    let mut depth = 0;
    for (index, &at) in tokens.iter().enumerate().rev() {
        match text.as_bytes()[at] {
            b')' => depth += 1,
            b'(' if depth == 1 => {
                return Some(before_token(text, tokens, index));
            }
            b'(' => depth -= 1,
            _ => {}
        }
    }
    None
}

/// An operator, open argument list, control keyword or header
/// still needs an operand or body. Skip blank and comment
/// lines too, keeping the next candidate past the continuation.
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
    code.is_empty()
        || needs_operand(code)
        || (code.ends_with(')')
            && before_parens(text, &tokens[..index])
                .and_then(header_kind)
                .is_some())
}

enum Purpose {
    // A continuation cannot start a new statement, but can help locate
    // the opening line of a call whose last argument spans several lines.
    CheckCall,
    Statements,
}

struct Cut {
    missing_paren: Option<usize>,
    bytes: std::ops::Range<usize>,
    outer_unclosed: bool,
    block: Option<usize>,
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
            // Never reparse a backslash infix operator as a new error.
            // A balanced suffix after the operator is still independent.
            b'%' => break,
            // An else inside another block already has its real braces.
            b'e' if needed.is_empty() => alternative = Some(at),
            b'\n' | b';' if needed.is_empty() => {
                if matches!(purpose, Purpose::Statements) {
                    if bytes[at] == b'\n' && continued(text, tokens, index) {
                        continue;
                    }
                    // A suffix starting with else would lose its condition.
                    // Keep the later balanced cut after the alternative.
                    if alternative.is_some_and(|alt| only_trivia(&text[at + 1..alt])) {
                        continue;
                    }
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
    // Call checks consider every newline, even in a run of comments.
    // Check only the final candidate to avoid rescanning that run.
    if matches!(purpose, Purpose::CheckCall)
        && alternative.is_some_and(|at| only_trivia(&text[start..at]))
    {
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
    let mut missing_paren = None;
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
        missing_paren = open.pop();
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
        && matches!(open.as_slice(), [.., paren, _] if bytes[*paren] == b'(' && !follows_function(&text[..*paren]))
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
        missing_paren,
        outer_unclosed,
        bytes: start..end,
        block: open.last().copied(),
        alternative: alternative.filter(|_| !open.is_empty()),
    })
}
