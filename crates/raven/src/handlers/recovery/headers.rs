//! Verify a suspected parameter-list fault against the grammar before
//! replacing any of the reports from the body it swallowed.

use super::{before_token, expects_header_paren, follows_function, needs_operand};
use crate::{
    handlers::{self, byte_offset_to_position as position},
    parser_pool,
};
use tower_lsp::lsp_types::{Diagnostic, DiagnosticSeverity, NumberOrString, Range};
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
                let end = if at.line == start.line { at } else { end };
                return report(Range::new(start, end), "Unclosed `(`: missing matching `)`");
            }
        };
        report(Range::new(at, at), message)
    }
}

/// A brace at parameter depth can begin the body, or be part of a
/// default. A preceding operator or control header still needs its operand.
/// Decline paired faults, including nested ones.
fn candidate(root: Node, text: &str, tokens: &[usize]) -> Option<Header> {
    let bytes = text.as_bytes();
    let mut stack = Vec::new();
    let mut candidate = None;
    let mut record = |open, at, token| {
        if candidate.is_some() {
            return None;
        }
        candidate = Some(Header {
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
                if let Some(&(open, true, _)) = stack.last()
                    && let code = before_token(text, tokens, i)
                    && (code.len() == open + 1 || !needs_operand(code))
                    && body_after != Some(code.len())
                {
                    record(open, at, ')')?;
                    stack.pop();
                }
                stack.push((at, false, false));
            }
            b'(' => {
                let prefix = before_token(text, tokens, i);
                stack.push((at, follows_function(prefix), expects_header_paren(prefix)));
            }
            b'[' => stack.push((at, false, false)),
            b'}' if braces == 0 => return None,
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
                if !function {
                    continue;
                }
                if bytes[at] == b']' {
                    record(open, at, ')')?;
                } else if bytes[at] == b')' {
                    let code = before_token(text, tokens, i);
                    if needs_operand(code) && !code.ends_with(['(', ',']) {
                        record(open, at, '0')?;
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
/// Commit only after the entire tree is clean and the parameter span matches.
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
    let params = trial.named_descendant_for_byte_range(header.open, end)?;
    if params.kind() != "parameters" || params.byte_range() != (header.open..end) {
        return None;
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
            let operand = params.named_descendant_for_byte_range(header.at, header.at + 1)?;
            if trial_targets.iter().any(|t| t.bytes.contains(&header.at))
                || reports
                    .iter()
                    .any(|d| (d.range.start..d.range.end).contains(&at))
                || parser_pool::ancestors(operand)
                    .take_while(|&node| node != params)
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
