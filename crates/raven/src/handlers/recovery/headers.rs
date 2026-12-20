//! Verify one suspected header or delimiter fault against the grammar before
//! replacing any of the reports from the body it swallowed.

use super::{HeaderKind, before_token, follows_keyword, header_kind, needs_operand, skip_trivia};
use crate::{
    handlers::{self, DelimiterKind, byte_offset_to_position as position},
    parser_pool,
};
use tower_lsp::lsp_types::{Diagnostic, DiagnosticSeverity, NumberOrString, Range};
use tree_sitter::Node;

/// Original byte offsets. An `if` condition can end before the body brace.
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
    /// Highlight the lone half of the closer. In a callback with
    /// `  x <- a[[b[1]]` on line 2 followed by `  print(x)`, this points
    /// to 2:15. R rejects the following expression at 3:3.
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

/// Only an unmatched closer triggers this search. A missing opener has
/// just one grammatical slot, immediately after the keyword. For a missing
/// condition closer, [`insertions`] tries the outer and nested boundaries.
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

/// Bound the total whole-file work, including unsuccessful alternatives.
/// Never choose a winner from a truncated set.
const MAX_TRIALS: usize = 12;

fn bounded(repairs: impl Iterator<Item = Repair>) -> Option<Vec<Repair>> {
    let choices: Vec<_> = repairs.take(MAX_TRIALS + 1).collect();
    (1..=MAX_TRIALS).contains(&choices.len()).then_some(choices)
}

/// Walk from the unmatched opener to the conflict. A closer can also
/// belong to a nested opener of the same kind, shifting the remaining
/// closers out one level. A different delimiter blocks that shift.
/// An `if` body can also start before the brace, as in `if (f)(x)`.
/// A lone half of `]]` may instead be the last byte of a complete
/// closer if a nested single subscript takes the inserted `]`.
fn insertions(
    text: &str,
    open: usize,
    end: usize,
    kind: DelimiterKind,
    header: Option<Header>,
) -> Option<Vec<Repair>> {
    let mut choices = Vec::new();
    let mut stack = Vec::new();
    let mut blocked = 0;
    let mut operand = false;
    let half = kind == DelimiterKind::Bracket && text[open..].starts_with("[[");
    let token = kind.closer_str();
    parser_pool::scan_recovery_code(&text[open..end], |offset, byte| {
        if choices.len() > MAX_TRIALS {
            return;
        }
        let at = open + offset;
        if blocked == 0
            && let Some(&owner) = stack.last()
        {
            // In a callback, try every block whose brace may have
            // closed its parent, and the boundary before a later argument.
            let candidate = if kind == DelimiterKind::Brace {
                byte == b'}' || (byte == b',' && owner == open)
            } else if half && text[owner..].starts_with("[[") {
                // Only the final lone bracket can complete a double one.
                false
            } else {
                operand && !parser_pool::word_byte(byte) && !text[at..].starts_with(token)
            };
            if candidate {
                choices.push(if header.is_some() && owner == open {
                    Repair::Header(Header {
                        kind: HeaderKind::If,
                        open,
                        at,
                        close: at,
                        token: ")",
                    })
                } else {
                    Repair::Missing {
                        kind,
                        open: owner,
                        at,
                    }
                });
            }
        }
        match byte {
            b'(' | b'[' | b'{' => {
                let matches = byte == text.as_bytes()[open]
                    && (byte != b'['
                        || half
                        || text[at..].starts_with("[[") == (kind == DelimiterKind::DoubleBracket));
                if blocked == 0 && matches {
                    stack.push(at);
                } else {
                    blocked += 1;
                }
            }
            b')' | b']' | b'}' if blocked > 0 => blocked -= 1,
            b')' | b']' | b'}' => {
                stack.pop();
            }
            _ => {}
        }
        operand = parser_pool::word_byte(byte) || b")]}\"'`,".contains(&byte);
        // Empty calls and subscripts can also precede an operator,
        // e.g. both x[-1] and x[]-1 parse. Don't split a word or number.
        if matches!(byte, b'(' | b'[') && blocked == 0 {
            let after = at + kind.opener_str().len();
            operand = text[after..end]
                .trim_start_matches([' ', '\t', '\r'])
                .starts_with(['+', '-', '~', '?', '(', '[', '#', '\n']);
        }
    });
    if let Some(h) = header {
        choices.push(Repair::Header(h));
    } else if half {
        choices.push(Repair::HalfBracket { open, at: end });
    } else if operand && kind != DelimiterKind::Brace {
        choices.push(Repair::Missing {
            kind,
            open,
            at: end,
        });
    }
    bounded(choices.into_iter())
}

/// Save only the first unmatched closer, along with the surrounding
/// delimiters. The rest of the scan determines the brace balance.
struct Conflict {
    index: usize,
    open: Option<usize>,
    parent: Option<usize>,
    inside_call: bool,
}

impl Conflict {
    fn repairs(self, text: &str, tokens: &[usize], braces: isize) -> Option<Vec<Repair>> {
        use DelimiterKind::*;
        let bytes = text.as_bytes();
        let at = tokens[self.index];
        let close = bytes[at];
        if close == b')'
            && let Some(repair) = condition(text, at)
        {
            return Some(vec![repair]);
        }
        let open = self.open?;
        let parent = self.parent.map(|p| bytes[p]);
        let first = tokens.partition_point(|&p| p <= open);
        let region = &tokens[first..=self.index];
        let extra = |kind: DelimiterKind| {
            let token = kind.closer_str();
            // Deleting any copy in a run like `))` yields identical input.
            // Keep the last copy, where the unmatched closer occurs.
            bounded(
                region
                    .iter()
                    .copied()
                    .filter(|&p| {
                        text[p..].starts_with(token) && !text[p + token.len()..].starts_with(token)
                    })
                    .map(|at| Repair::Extra { kind, at }),
            )
        };
        match (bytes[open], close) {
            (b'{', b')' | b']') => {
                if braces == 1 && close == b')' && parent == Some(b'(') {
                    // Hold the callback's `})` fixed. Any nested block at
                    // call depth could have consumed the next outer brace.
                    if !text[..at].ends_with('}') {
                        return None;
                    }
                    return insertions(text, open, at, Brace, None);
                }
                // A block detached from its call can instead be missing
                // the call opener. Keep that case on the ordinary path.
                if parent != Some(b'(') && !text[..at].trim_end().ends_with("})")
                    || text[..at].trim_end().ends_with('}')
                {
                    return None;
                }
                extra(if close == b')' {
                    Paren
                } else if text[at..].starts_with("]]") {
                    DoubleBracket
                } else {
                    Bracket
                })
            }
            (b'(', b'}') if braces == -1 && text[..at].trim_end().ends_with('}') => extra(Brace),
            (b'(', b'}') | (b'[', b'}' | b')' | b']') => {
                let kind = if bytes[open] == b'(' {
                    Paren
                } else if text[open..].starts_with("[[") {
                    DoubleBracket
                } else {
                    Bracket
                };
                if close == b']' {
                    // R allows trivia between the halves of `]]`. The
                    // grammar requires adjacent bytes, so it cannot try
                    // closing an outer subscript after a split pair.
                    if !self.inside_call || skip_trivia(&text[at + 1..]).starts_with(']') {
                        return None;
                    }
                    return insertions(text, open, at, Bracket, None);
                }
                insertions(text, open, at, kind, None)
            }
            _ => None,
        }
    }
}

/// Scan once for a body brace at header depth. Skip blocks that supply a
/// default, sequence or condition, including bodies of nested control forms.
/// Only a function can have an empty header. After `in` a sequence must follow.
/// Decline paired faults, including nested ones.
fn candidates(root: Node, text: &str, tokens: &[usize]) -> Option<Vec<Repair>> {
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
    let mut commas = Vec::new();
    let mut has_formals = false;
    for (i, &at) in tokens.iter().enumerate() {
        match bytes[at] {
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
                    && commas.len() <= MAX_TRIALS
                {
                    commas.push(Repair::ArgumentComma {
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
                    });
                }
                let Some((open, header)) = frame else {
                    continue;
                };
                if bytes[open] != b'(' {
                    continue;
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
    if let Some(header) = candidate {
        if braces != 0 {
            return None;
        }
        // Function and loop headers use main's established body-brace
        // repair. Only the new if-condition repair competes with calls.
        if header.kind == HeaderKind::If {
            // The body brace represents the final boundary, including
            // any intervening whitespace and comments.
            let index = tokens.partition_point(|&at| at < header.at);
            return insertions(
                text,
                header.open,
                before_token(text, tokens, index).len(),
                DelimiterKind::Paren,
                Some(header),
            );
        }
        return Some(vec![Repair::Header(header)]);
    }
    if let Some(conflict) = conflict {
        return conflict.repairs(text, tokens, braces);
    }
    bounded(commas.into_iter())
}

/// Require one observable result across all clean repairs. A clean tree
/// can still contain juxtaposed expressions on the edit row. Reports on
/// other rows survive if every trial agrees on their original positions.
/// A refused parse or an unverifiable clean edit leaves agreement unknown.
pub(super) fn confirm(
    root: Node,
    text: &str,
    tokens: &[usize],
    targets: &mut Option<(&mut Vec<handlers::AssignmentTarget>, bool)>,
) -> Option<Vec<Diagnostic>> {
    let data = targets.as_ref().is_some_and(|(_, data)| *data);
    let mut clean = None;
    for repair in candidates(root, text, tokens)? {
        let edit @ (offset, removed, insert) = repair.edit(text);
        let mut source = text.to_owned();
        source.replace_range(offset..offset + removed, insert);
        let tree = parser_pool::parse_r(&source).ok()?;
        let trial = tree.root_node();
        if trial.has_error() {
            continue;
        }
        let mut reports = handlers::syntax_in_tree(trial, &source);
        let at = position(text, offset);
        // Existing function and loop repairs have a fixed boundary.
        // Preserve independent errors in their same-line bodies.
        if !matches!(&repair, Repair::Header(h) if h.kind != HeaderKind::If)
            && reports.iter().any(|d| d.range.start.line == at.line)
        {
            continue;
        }
        repair.verify(trial)?;
        let mut trial_targets = Vec::new();
        handlers::collect_invalid_assignment_targets(trial, &source, data, &mut trial_targets);
        remap(edit, at, trial, &mut reports, &mut trial_targets)?;
        reports.insert(0, repair.diagnostic(text, tokens));
        let result = (reports, trial_targets);
        if clean.as_ref().is_some_and(|previous| *previous != result) {
            return None;
        }
        clean = Some(result);
    }
    let (reports, trial_targets) = clean?;
    if let Some((targets, _)) = targets {
        **targets = trial_targets;
    }
    Some(reports)
}

/// Edits are ASCII on a single line, so the byte and UTF-16 deltas agree.
fn remap(
    edit: (usize, usize, &str),
    at: tower_lsp::lsp_types::Position,
    trial: Node,
    reports: &mut [Diagnostic],
    trial_targets: &mut [handlers::AssignmentTarget],
) -> Option<()> {
    let (offset, removed, insert) = edit;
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
    for d in reports {
        if d.range.start >= end {
            for p in [&mut d.range.start, &mut d.range.end] {
                if p.line == at.line {
                    p.character = p.character - insert.len() as u32 + removed as u32;
                }
            }
        }
    }
    for target in trial_targets {
        if target.bytes.start >= offset + insert.len() {
            target.bytes.start = target.bytes.start - insert.len() + removed;
            target.bytes.end = target.bytes.end - insert.len() + removed;
        }
    }
    Some(())
}

#[cfg(test)]
mod tests;
