//! Verify a suspected function or loop header fault against the grammar before
//! replacing any of the reports from the body it swallowed.

use super::{HeaderKind, before_token, follows_keyword, header_kind, needs_operand};
use crate::{
    handlers::{self, byte_offset_to_position as position},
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

    fn diagnostic(&self, text: &str, tokens: &[usize]) -> Diagnostic {
        let position = |at| position(text, at);
        let at = position(self.at);
        if self.replaces(text) {
            return report(Range::new(at, position(self.at + 1)), MISMATCHED_PAREN);
        }
        let start = position(self.open);
        let message = match self.token {
            ',' => "Missing comma between parameters",
            '0' => "Missing default expression",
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

/// Scan once for a body brace at header depth. Skip blocks that supply a
/// default, sequence or condition, including bodies of nested control forms.
/// Only a function can have an empty header. After `in` a sequence must follow.
/// Decline paired faults, including nested ones.
fn candidate(root: Node, text: &str, tokens: &[usize]) -> Option<Header> {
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
    let mut braces = 0usize;
    let mut has_formals = false;
    for (i, &at) in tokens.iter().enumerate() {
        match bytes[at] {
            b'{' => {
                braces += 1;
                if let Some(&(open, Some(kind))) = stack.last()
                    && kind != HeaderKind::If
                    && let code = before_token(text, tokens, i)
                    && (kind == HeaderKind::Function && code.len() == open + 1
                        || !needs_operand(code)
                            && (kind != HeaderKind::Loop || !follows_keyword(code, "in")))
                    && body_after != Some(code.len())
                {
                    record(kind, open, at, ')')?;
                    stack.pop();
                }
                stack.push((at, None));
            }
            b'(' => {
                let prefix = before_token(text, tokens, i);
                stack.push((at, header_kind(prefix)));
            }
            b'[' => stack.push((at, None)),
            b'}' if braces == 0 => return None,
            b')' | b']' | b'}' => {
                if bytes[at] == b'}' {
                    braces -= 1;
                }
                let Some((open, header)) = stack.pop() else {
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
                    record(HeaderKind::Function, open, at, ')')?;
                } else if bytes[at] == b')' {
                    let code = before_token(text, tokens, i);
                    if needs_operand(code) && !code.ends_with(['(', ',']) {
                        record(HeaderKind::Function, open, at, '0')?;
                    } else {
                        has_formals = true;
                    }
                }
            }
            _ => {}
        }
    }
    if braces != 0 {
        return None;
    }
    if has_formals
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
            token: ',',
        });
    }
    candidate
}

/// Try a single header edit. A parser error anywhere disables juxtaposition
/// checks and can change assignment targets even outside the error node.
/// Commit only after the entire tree is clean and the header span matches.
/// The inserted ASCII token shifts one UTF-16 column and one byte, never rows.
pub(super) fn confirm(
    root: Node,
    text: &str,
    tokens: &[usize],
    targets: &mut Option<(&mut Vec<handlers::AssignmentTarget>, bool)>,
) -> Option<Vec<Diagnostic>> {
    let header = candidate(root, text, tokens)?;
    let mut source = text.to_owned();
    let insert = !header.replaces(text);
    if insert {
        source.insert(header.at, header.token);
    } else {
        source.replace_range(header.at..header.at + 1, ")");
    }
    let tree = parser_pool::parse_r(&source).ok()?;
    let trial = tree.root_node();
    if trial.has_error() {
        return None;
    }
    // An inserted comma or default precedes the original closing paren.
    let end = header.close + 1 + usize::from(header.token != ')');
    let node = trial.named_descendant_for_byte_range(header.open, end)?;
    // A loop has no separate parameter node. Both delimiters must belong
    // to this statement, even for a sequence containing another loop.
    match (header.kind, node.kind()) {
        (HeaderKind::Function, "parameters") if node.byte_range() == (header.open..end) => {}
        (HeaderKind::Loop, "for_statement" | "while_statement")
            if node.child_by_field_name("open")?.start_byte() == header.open
                && node.child_by_field_name("close")?.end_byte() == end => {}
        _ => return None,
    }

    let mut reports = handlers::syntax_in_tree(trial, &source);
    let mut trial_targets = Vec::new();
    let placeholder = header.token == '0';
    // Even syntax-only callers must reject a repair that assigns to the
    // synthetic operand. Leave first-pass targets intact until we commit.
    if placeholder || targets.is_some() {
        let data = targets.as_ref().is_some_and(|(_, data)| *data);
        handlers::collect_invalid_assignment_targets(trial, &source, data, &mut trial_targets);
    }
    if insert {
        let at = position(text, header.at);
        if placeholder {
            // A comparison report highlights only the operator. Check
            // whether its expression contains the synthetic operand.
            let operand = node.named_descendant_for_byte_range(header.at, header.at + 1)?;
            if trial_targets.iter().any(|t| t.bytes.contains(&header.at))
                || reports
                    .iter()
                    .any(|d| (d.range.start..d.range.end).contains(&at))
                || parser_pool::ancestors(operand)
                    .take_while(|&ancestor| ancestor != node)
                    .any(|node| handlers::chained_comparison(node).is_some())
            {
                return None;
            }
        }
        for d in &mut reports {
            for p in [&mut d.range.start, &mut d.range.end] {
                if p.line == at.line && p.character > at.character {
                    p.character -= 1;
                }
            }
        }
        for target in &mut trial_targets {
            target.bytes.start -= usize::from(target.bytes.start > header.at);
            target.bytes.end -= usize::from(target.bytes.end > header.at);
        }
    }
    reports.insert(0, header.diagnostic(text, tokens));
    if let Some((targets, _)) = targets {
        **targets = trial_targets;
    }
    Some(reports)
}

#[cfg(test)]
mod tests;
