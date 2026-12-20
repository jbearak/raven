//! Verify one suspected header or delimiter fault against the grammar before
//! replacing any of the reports from the body it swallowed.

use super::{HeaderKind, before_token, follows_keyword, header_kind, needs_operand, skip_trivia};
use crate::{
    handlers::{self, DelimiterKind, byte_offset_to_position as position},
    parser_pool,
};
use tower_lsp::lsp_types::{Diagnostic, DiagnosticSeverity, NumberOrString, Range};
use tree_sitter::Node;

/// Original byte offsets. A missing closer goes at the body brace.
/// A comma or placeholder operand is inserted before an existing closer.
struct Header {
    kind: HeaderKind,
    open: usize,
    close: usize,
    at: usize,
    token: &'static str,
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
        text.as_bytes()[self.at] == b']' && self.token == ")"
    }

    fn diagnostic(&self, text: &str, tokens: &[usize]) -> Diagnostic {
        let position = |at| position(text, at);
        let at = position(self.at);
        if self.replaces(text) {
            return report(Range::new(at, position(self.at + 1)), MISMATCHED_PAREN);
        }
        let start = position(self.open);
        let message = match self.token {
            "," => "Missing comma between parameters",
            "0" => "Missing default expression",
            _ => {
                // The scanner knows whether a hash on this line is inside
                // a string that started on an earlier line.
                let index = tokens.partition_point(|&at| at < self.at);
                let end = position(before_token(text, tokens, index).len());
                if end.line > start.line {
                    return report(Range::new(at, at), "Missing )");
                }
                // The unclosed loop diagnostic includes the unexpected
                // brace when it is on the opener's line.
                let end = match (at.line == start.line, self.kind) {
                    (false, _) => end,
                    (true, HeaderKind::Loop) => position(self.at + 1),
                    (true, _) => at,
                };
                return report(Range::new(start, end), "Unclosed `(`: missing matching `)`");
            }
        };
        report(Range::new(at, at), message)
    }
}

enum Repair {
    Header(Header),
    Condition {
        at: usize,
        close: usize,
    },
    Missing {
        kind: DelimiterKind,
        open: usize,
        at: usize,
    },
    HalfBracket {
        open: usize,
        at: usize,
    },
    Extra {
        kind: DelimiterKind,
        at: usize,
    },
    ArgumentComma {
        open: usize,
        at: usize,
    },
}

impl Repair {
    // Original byte offset, removed ASCII bytes and replacement.
    fn edit(&self, text: &str) -> (usize, usize, &'static str) {
        match *self {
            Self::Header(ref h) => (h.at, usize::from(h.replaces(text)), h.token),
            Self::Condition { at, .. } => (at, 0, "("),
            Self::Missing { kind, at, .. } => (at, 0, kind.closer_str()),
            Self::HalfBracket { at, .. } => (at, 1, "]]"),
            Self::Extra { kind, at } => (at, kind.closer_str().len(), ""),
            Self::ArgumentComma { at, .. } => (at, 0, ","),
        }
    }

    fn diagnostic(&self, text: &str, tokens: &[usize]) -> Diagnostic {
        let (at, width, _) = self.edit(text);
        let pos = |byte| position(text, byte);
        let range = Range::new(pos(at), pos(at + width));
        match *self {
            Self::Header(ref h) => h.diagnostic(text, tokens),
            Self::Condition { .. } => report(range, "Missing opening `(`"),
            Self::Missing { kind, open, .. } => {
                let left = kind.opener_str();
                let right = kind.closer_str();
                report(
                    Range::new(pos(open), pos(open + left.len())),
                    &format!("Unclosed `{left}`: missing matching `{right}`"),
                )
            }
            Self::HalfBracket { .. } => report(
                range,
                "Mismatched brackets: `[[` opened here; close with `]]` not `]`.",
            ),
            Self::Extra { kind, .. } => {
                report(range, &format!("Missing opening `{}`", kind.opener_str()))
            }
            Self::ArgumentComma { .. } => report(range, "Missing comma between arguments"),
        }
    }

    /// Require the predicted delimiters on the same grammar node. A clean
    /// parse alone can attach the inserted token to a different expression.
    fn verify(&self, trial: Node) -> Option<()> {
        let pair = |open, end, kinds: &[&str]| {
            let node = trial.named_descendant_for_byte_range(open, end)?;
            (kinds.contains(&node.kind())
                && node.child_by_field_name("open")?.start_byte() == open
                && node.child_by_field_name("close")?.end_byte() == end)
                .then_some(())
        };
        match *self {
            Self::Header(ref h) => {
                let end = h.close + 1 + usize::from(h.token != ")");
                match h.kind {
                    HeaderKind::Function => {
                        let node = trial.named_descendant_for_byte_range(h.open, end)?;
                        (node.kind() == "parameters" && node.byte_range() == (h.open..end))
                            .then_some(())
                    }
                    HeaderKind::Loop => pair(h.open, end, &["for_statement", "while_statement"]),
                    HeaderKind::If => pair(h.open, end, &["if_statement"]),
                }
            }
            Self::Condition { at, close } => {
                pair(at, close + 2, &["if_statement", "while_statement"])
            }
            Self::Missing { kind, open, at } => {
                let name = if kind == DelimiterKind::Brace {
                    "braced_expression"
                } else {
                    "arguments"
                };
                pair(open, at + kind.closer_str().len(), &[name])
            }
            Self::ArgumentComma { open, at } => {
                let node = trial.named_descendant_for_byte_range(open, at + 1)?;
                (node.kind() == "arguments" && node.start_byte() == open).then_some(())
            }
            Self::HalfBracket { open, at } => pair(open, at + 2, &["arguments"]),
            Self::Extra { .. } => Some(()),
        }
    }
}

/// R expects an opening parenthesis immediately after the keyword. Only
/// consider it when the closing parenthesis has no matching opener.
fn condition(text: &str, close: usize) -> Option<Repair> {
    let line = text[..close].rsplit('\n').next()?.trim_start();
    let prefix = line.strip_prefix('}').unwrap_or(line).trim_start();
    let prefix = prefix
        .strip_prefix("else")
        .and_then(|s| s.strip_prefix(char::is_whitespace))
        .unwrap_or(prefix)
        .trim_start();
    let rest = prefix
        .strip_prefix("if")
        .or_else(|| prefix.strip_prefix("while"))?;
    let expr = rest.trim_start();
    (rest.starts_with(char::is_whitespace) && !expr.is_empty() && !expr.starts_with('(')).then_some(
        Repair::Condition {
            at: close - expr.len(),
            close,
        },
    )
}

/// Close a complete callback body at the opposing brace. For a simple
/// call or subscript, R can instead stop at the first token of the next
/// statement. Don't split a possible continuation or a multi-argument
/// list where the next argument's owner is uncertain.
fn closing_point(
    text: &str,
    tokens: &[usize],
    open: usize,
    index: usize,
    kind: DelimiterKind,
) -> Option<usize> {
    let code = before_token(text, tokens, index);
    if kind == DelimiterKind::Paren && code.ends_with('}') {
        return Some(code.len());
    }
    let close = tokens[index];
    let line_end = text[open..close].find('\n').map_or(close, |n| open + n);
    let boundary = tokens.partition_point(|&p| p < line_end);
    // A newline in a quoted string isn't a scanner token.
    if tokens[boundary] != line_end {
        return None;
    }
    let prefix = before_token(text, tokens, boundary);
    if prefix.len() <= open
        || needs_operand(prefix)
        || prefix[open..].contains(',')
        || skip_trivia(&text[prefix.len()..close]).starts_with(['+', '-', '~', '?', '(', '['])
    {
        return None;
    }
    Some(prefix.len())
}

/// Save only the first unmatched closer, along with the surrounding
/// delimiters. The rest of the scan determines the brace balance.
struct Conflict {
    index: usize,
    open: Option<usize>,
    parent: Option<usize>,
    inside_call: bool,
    last_block: Option<(usize, usize)>,
    early: Option<usize>,
}

impl Conflict {
    fn repair(self, text: &str, tokens: &[usize], braces: isize) -> Option<Repair> {
        use DelimiterKind::*;
        let bytes = text.as_bytes();
        let at = tokens[self.index];
        let close = bytes[at];
        if close == b')'
            && let Some(repair) = condition(text, at)
        {
            return Some(repair);
        }
        let open = self.open?;
        let parent = self.parent.map(|p| bytes[p]);
        match (bytes[open], close) {
            (b'{', b')' | b']') => {
                if braces == 1 && close == b')' && parent == Some(b'(') {
                    // The call ends in `})`, but the brace closed a nested
                    // block. Insert immediately before that brace.
                    let (inner, end) = self.last_block?;
                    if end + 1 == at && inner > open {
                        return Some(Repair::Missing {
                            kind: Brace,
                            open: inner,
                            at: end,
                        });
                    }
                }
                // Inside a callback the enclosing call still needs its own
                // closer. Outside it, a missing opener in a multiline call
                // can look just like an extra closer. Keep the original
                // unless the preceding call itself ends in a block.
                if parent != Some(b'(') && !text[..at].trim_end().ends_with("})") {
                    return None;
                }
                // `local{...})` can be missing the call opener. Do not
                // detach a block from the call that may own it.
                if text[..at].trim_end().ends_with('}') {
                    return None;
                }
                let kind = if close == b')' {
                    Paren
                } else if text[at..].starts_with("]]") {
                    DoubleBracket
                } else {
                    Bracket
                };
                // In `f(x), y = 1)` at block depth R stops at the
                // comma. Only the closer before it can own that fault.
                let early = self
                    .early
                    .filter(|&p| close == b')' && p > open && !text[p..at].contains(['\n', ';']));
                Some(Repair::Extra {
                    kind,
                    at: early.unwrap_or(at),
                })
            }
            (b'(', b'}') if braces == -1 && text[..at].trim_end().ends_with('}') => {
                Some(Repair::Extra { kind: Brace, at })
            }
            (b'(', b'}') | (b'[', b'}' | b')' | b']') => {
                let kind = if bytes[open] == b'(' {
                    Paren
                } else if text[open..].starts_with("[[") {
                    DoubleBracket
                } else {
                    Bracket
                };
                if close == b']' {
                    // A partial `]]` can swallow the rest of a callback.
                    // Leave standalone bracket classification to the
                    // ordinary collector.
                    return self.inside_call.then_some(Repair::HalfBracket { open, at });
                }
                let end = closing_point(text, tokens, open, self.index, kind)?;
                Some(Repair::Missing {
                    kind,
                    open,
                    at: end,
                })
            }
            _ => None,
        }
    }
}

/// A run of malformed statements separated by semicolons can fit on
/// one fault row. Avoid a second whole-file parse for a closer in such
/// files. Count only real separators, never those in strings or comments.
const MAX_SEPARATORS_PER_LINE: usize = 1024;

/// Scan once for a body brace at header depth. Skip blocks that supply a
/// default, sequence or condition, including bodies of nested control forms.
/// Only a function can have an empty header. After `in` a sequence must follow.
/// Decline paired faults, including nested ones.
fn candidate(root: Node, text: &str, tokens: &[usize]) -> Option<Repair> {
    let bytes = text.as_bytes();
    let mut stack = Vec::new();
    let mut candidate = None;
    let mut record = |kind, open, at, token| {
        if candidate.is_some() {
            return None;
        }
        candidate = Some(Header {
            kind,
            open,
            close: at,
            at,
            token,
        });
        Some(())
    };
    let mut body_after = None;
    let mut braces = 0isize;
    let mut conflict = None;
    let mut last_block = None;
    let mut early = None;
    let mut comma = None;
    let mut has_formals = false;
    let mut separators = 0;
    let mut dense = false;
    for (i, &at) in tokens.iter().enumerate() {
        match bytes[at] {
            b'\n' => separators = 0,
            b';' => {
                separators += 1;
                dense |= separators > MAX_SEPARATORS_PER_LINE;
            }
            b'{' => {
                braces += 1;
                if let Some(&(open, Some(kind))) = stack.last()
                    && let code = before_token(text, tokens, i)
                    && (kind == HeaderKind::Function && code.len() == open + 1
                        || !needs_operand(code)
                            && (kind != HeaderKind::Loop || !follows_keyword(code, "in")))
                    && body_after != Some(code.len())
                {
                    record(kind, open, at, ")")?;
                    stack.pop();
                }
                if let Some(&(open, None)) = stack.last()
                    && bytes[open] == b'('
                    && let prefix = before_token(text, tokens, i)
                    && prefix.ends_with(['"', '\''])
                {
                    comma = Some(Repair::ArgumentComma {
                        open,
                        at: prefix.len(),
                    });
                }
                stack.push((at, None));
            }
            b'(' => {
                let prefix = before_token(text, tokens, i);
                stack.push((at, header_kind(prefix)));
            }
            b'[' => stack.push((at, None)),
            b')' | b']' | b'}' => {
                if bytes[at] == b'}' {
                    braces -= 1;
                }
                let frame = stack.pop();
                // The scanner emits a single token for a matched double
                // bracket, but also emits a lone `]` after `[[`.
                if conflict.is_none()
                    && !frame.is_some_and(|(open, _)| match bytes[open] {
                        b'(' => bytes[at] == b')',
                        b'{' => bytes[at] == b'}',
                        _ => {
                            bytes[at] == b']'
                                && (!text[open..].starts_with("[[") || text[at..].starts_with("]]"))
                        }
                    })
                {
                    conflict = Some(Conflict {
                        index: i,
                        open: frame.map(|(p, _)| p),
                        inside_call: stack
                            .iter()
                            .any(|&(p, kind)| bytes[p] == b'(' && kind.is_none()),
                        parent: stack.last().map(|&(p, _)| p),
                        last_block,
                        early,
                    });
                }
                let Some((open, header)) = frame else {
                    continue;
                };
                if bytes[open] == b'{' && bytes[at] == b'}' {
                    last_block = Some((open, at));
                }
                if bytes[open] != b'(' {
                    continue;
                }
                if bytes[at] == b')'
                    && text[at + 1..].trim_start().starts_with(',')
                    && stack.last().is_some_and(|&(p, _)| bytes[p] == b'{')
                {
                    early = Some(at);
                }
                body_after = header.map(|_| at + 1);
                if header != Some(HeaderKind::Function) {
                    continue;
                }
                if bytes[at] == b']' {
                    record(HeaderKind::Function, open, at, ")")?;
                } else if bytes[at] == b')' {
                    let code = before_token(text, tokens, i);
                    if needs_operand(code) && !code.ends_with(['(', ',']) {
                        record(HeaderKind::Function, open, at, "0")?;
                    } else {
                        has_formals = true;
                    }
                }
            }
            _ => {}
        }
    }
    if braces == 0
        && has_formals
        && candidate.is_none()
        && let Some(error) = handlers::find_innermost_error(root)
        && let Some(params) = error.parent()
        && params.kind() == "parameters"
        && error.end_byte() < params.end_byte() - 1
    {
        candidate = Some(Header {
            kind: HeaderKind::Function,
            open: params.start_byte(),
            close: params.end_byte() - 1,
            at: error.end_byte(),
            token: ",",
        });
    }
    // Preserve the existing function and loop trials even on dense input.
    if let Some(header) = candidate {
        return (braces == 0 && (!dense || header.kind != HeaderKind::If))
            .then_some(Repair::Header(header));
    }
    if dense {
        return None;
    }
    if let Some(conflict) = conflict {
        return conflict.repair(text, tokens, braces);
    }
    comma
}

/// One scan and at most one whole-file parse, even for a dense cluster
/// followed by a long suffix. Never recurse or compare dirty trees. Only
/// remap the normal collectors after a clean trial with a verified span.
/// Edits are ASCII on a single line, so the byte and UTF-16 deltas agree.
pub(super) fn confirm(
    root: Node,
    text: &str,
    tokens: &[usize],
    targets: &mut Option<(&mut Vec<handlers::AssignmentTarget>, bool)>,
) -> Option<Vec<Diagnostic>> {
    let repair = candidate(root, text, tokens)?;
    let (offset, removed, insert) = repair.edit(text);
    let mut source = text.to_owned();
    source.replace_range(offset..offset + removed, insert);
    let tree = parser_pool::parse_r(&source).ok()?;
    let trial = tree.root_node();
    if trial.has_error() {
        return None;
    }
    repair.verify(trial)?;
    let mut reports = handlers::syntax_in_tree(trial, &source);
    let mut trial_targets = Vec::new();
    let data = targets.as_ref().is_some_and(|(_, data)| *data);
    handlers::collect_invalid_assignment_targets(trial, &source, data, &mut trial_targets);

    let at = position(text, offset);
    // Reject reports covering inserted text or spanning the join left by
    // a deletion. A syntax-only caller must check targets here too.
    let mut end = at;
    end.character += insert.len() as u32;
    if trial_targets
        .iter()
        .any(|t| t.bytes.start < offset + insert.len() && t.bytes.end > offset)
        || reports
            .iter()
            .any(|d| d.range.start < end && d.range.end > at)
    {
        return None;
    }
    // A comparison report highlights only the operator. Check whether
    // its expression contains the synthetic operand.
    if insert == "0" {
        let operand = trial.named_descendant_for_byte_range(offset, offset + 1)?;
        if parser_pool::ancestors(operand)
            .take_while(|ancestor| ancestor.kind() != "parameters")
            .any(|node| handlers::chained_comparison(node).is_some())
        {
            return None;
        }
    }
    for d in &mut reports {
        if d.range.start >= end {
            for p in [&mut d.range.start, &mut d.range.end] {
                if p.line == at.line {
                    p.character = p.character - insert.len() as u32 + removed as u32;
                }
            }
        }
    }
    for target in &mut trial_targets {
        if target.bytes.start >= offset + insert.len() {
            target.bytes.start = target.bytes.start - insert.len() + removed;
            target.bytes.end = target.bytes.end - insert.len() + removed;
        }
    }
    reports.insert(0, repair.diagnostic(text, tokens));
    if let Some((targets, _)) = targets {
        **targets = trial_targets;
    }
    Some(reports)
}

#[cfg(test)]
mod tests;
