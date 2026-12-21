//! Verify proposed repairs against a clean whole-file parse. A handler
//! closer can share a trial with one later operand. Never use reports or
//! targets from different trial trees, or start recovery on a trial.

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
                let end = position(super::trim_trivia(&text[..self.at], &tokens[..index]).len());
                if end.line > start.line {
                    return report(Range::new(at, at), "Missing )");
                }
                // The unclosed loop diagnostic includes the unexpected
                // brace when it is on the opener's line.
                let end = match (at.line == start.line, self.kind) {
                    (false, _) | (_, HeaderKind::If) => end,
                    (true, HeaderKind::Loop) => position(self.at + 1),
                    (true, _) => at,
                };
                return report(Range::new(start, end), "Unclosed `(`: missing matching `)`");
            }
        };
        report(Range::new(at, at), message)
    }
}

/// A call inside a braced tryCatch handler. All offsets precede either
/// insertion. The optional operand is strictly after the handler.
#[derive(Clone, Copy)]
struct Handler {
    arguments: usize,
    body: usize,
    close: usize,
    operand: Option<usize>,
}

/// A closing parenthesis before a block can also belong to an `if`
/// inside the handler or to the protected expression itself. Only a
/// function supplied directly as a named handler gets special trials.
fn handler_body(text: &str, tokens: &[usize], body: usize) -> bool {
    let index = tokens.partition_point(|&at| at < body);
    if !before_token(text, tokens, index).ends_with(')') {
        return false;
    }
    let Some(prefix) = super::before_parens(text, &tokens[..index]) else {
        return false;
    };
    let Some(binding) = prefix
        .strip_suffix("function")
        .or_else(|| prefix.strip_suffix('\\'))
    else {
        return false;
    };
    let code_before = |end| {
        super::trim_trivia(
            &text[..end],
            &tokens[..tokens.partition_point(|&at| at < end)],
        )
    };
    let Some(name) = code_before(binding.len()).strip_suffix('=') else {
        return false;
    };
    let tag = code_before(name.len()).trim_end_matches(['`', '"', '\'']);
    !name.ends_with(['=', '!', '<', '>'])
        && !follows_keyword(tag, "expr")
        && !follows_keyword(tag, "finally")
}

const HANDLER_CLOSER: &str = ") ";

enum Repair {
    Operand {
        at: usize,
    },
    Header(Header),
    Condition {
        at: usize,
        close: usize,
    },
    Missing {
        handler: Option<Handler>,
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
        consequence: Option<(usize, usize)>,
        kind: DelimiterKind,
        at: usize,
    },
    ArgumentComma {
        open: usize,
        at: usize,
    },
}

impl Repair {
    fn later_operand(&self) -> Option<usize> {
        match self {
            Self::Missing {
                handler: Some(h), ..
            } => h.operand,
            _ => None,
        }
    }

    /// Candidates for one fault share the delimiter kind. An excluded
    /// trial can identify its opener even when its condition ends early.
    /// For an absent opener, identify the edit by its own location.
    fn identity(&self) -> (std::mem::Discriminant<Self>, usize) {
        let open = match *self {
            Self::Header(ref h) => h.open,
            Self::Missing { open, .. }
            | Self::HalfBracket { open, .. }
            | Self::ArgumentComma { open, .. } => open,
            Self::Condition { at, .. } | Self::Extra { at, .. } | Self::Operand { at } => at,
        };
        (std::mem::discriminant(self), open)
    }

    // Original byte offset, removed ASCII bytes and replacement.
    fn edit(&self, text: &str) -> (usize, usize, &'static str) {
        match *self {
            Self::Header(ref h) => (h.at, usize::from(h.replaces(text)), h.token),
            Self::Condition { at, .. } => (at, 0, "("),
            Self::Operand { at } => (at, 0, "0"),
            // Separate the closer from the next token. Otherwise inserting
            // before NULL creates a silent gapless pair instead of an
            // edit-row juxtaposition that disqualifies this boundary.
            Self::Missing {
                handler: Some(_),
                at,
                ..
            } => (at, 0, HANDLER_CLOSER),
            Self::Missing { kind, at, .. } => (at, 0, kind.closer_str()),
            Self::HalfBracket { at, .. } => (at, 1, "]]"),
            Self::Extra { kind, at, .. } => (at, kind.closer_str().len(), ""),
            Self::ArgumentComma { at, .. } => (at, 0, ","),
        }
    }

    fn diagnostic(&self, text: &str, tokens: &[usize]) -> Diagnostic {
        let (at, width, _) = self.edit(text);
        let pos = |byte| position(text, byte);
        let range = Range::new(pos(at), pos(at + width));
        match *self {
            Self::Header(ref h) => h.diagnostic(text, tokens),
            Self::Operand { .. } => report(range, "Missing operand"),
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
        let binary_operand = |at| {
            let operand = trial.named_descendant_for_byte_range(at, at + 1)?;
            (operand.byte_range() == (at..at + 1) && operand.parent()?.kind() == "binary_operator")
                .then_some(())
        };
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
            Self::Missing {
                handler,
                kind,
                open,
                at,
            } => {
                if let Some(h) = handler {
                    let end = h.close + 1 + HANDLER_CLOSER.len();
                    pair(h.body, end, &["braced_expression"])?;
                    let body = trial.named_descendant_for_byte_range(h.body, end)?;
                    let mut parents = parser_pool::ancestors(body);
                    if parents.next()?.kind() != "function_definition"
                        || parents.next()?.kind() != "argument"
                    {
                        return None;
                    }
                    let arguments = parents.next()?;
                    if arguments.kind() != "arguments" || arguments.start_byte() != h.arguments {
                        return None;
                    }
                    if let Some(at) = h.operand {
                        let site = at + HANDLER_CLOSER.len();
                        if site < arguments.end_byte() {
                            return None;
                        }
                        binary_operand(site)?;
                    }
                }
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
            Self::Operand { at } => binary_operand(at),
            Self::Extra {
                consequence: Some((open, keyword)),
                ..
            } => {
                // Deleting one byte before the brace shifts the else token.
                let start = keyword - 1;
                let branch = trial.named_descendant_for_byte_range(open, start + 4)?;
                (branch.kind() == "if_statement"
                    && branch.child_by_field_name("consequence")?.start_byte() == open
                    && branch
                        .children(&mut branch.walk())
                        .any(|child| child.kind() == "else" && child.start_byte() == start))
                .then_some(())
            }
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

/// Bound each complete set of alternatives. Only a declined handler can
/// have a second set (ordinary closers). Never choose from a truncated set.
const MAX_TRIALS: usize = 12;

fn bounded(repairs: impl Iterator<Item = Repair>) -> Option<Vec<Repair>> {
    let choices: Vec<_> = repairs.take(MAX_TRIALS + 1).collect();
    (1..=MAX_TRIALS).contains(&choices.len()).then_some(choices)
}

/// Try the same closer at every token boundary from the unmatched opener
/// through the conflict. Track the immediate owner even inside unlike
/// delimiters. An insertion there can shift several later closers.
/// Adjacent identical copies produce the same source. Use the last copy,
/// as for removals, so the edit still names the unmatched opener.
fn insertions(
    text: &str,
    open: usize,
    end: usize,
    kind: DelimiterKind,
    is_condition: bool,
    handler: Option<Handler>,
) -> Option<Vec<Repair>> {
    let repair = |owner, at| {
        if is_condition && owner == open {
            Repair::Header(Header {
                kind: HeaderKind::If,
                open,
                at,
                close: at,
                token: ")",
            })
        } else if at == end && kind == DelimiterKind::Bracket && text[open..].starts_with("[[") {
            Repair::HalfBracket { open, at }
        } else {
            Repair::Missing {
                handler,
                kind,
                open: owner,
                at,
            }
        }
    };
    let mut choices = Vec::new();
    let mut stack = Vec::new();
    parser_pool::scan_recovery_boundaries(&text[open..end], |offset, byte| {
        if choices.len() >= MAX_TRIALS {
            return; // The conflict itself still needs one slot.
        }
        let at = open + offset;
        if let Some(&owner) = stack.last()
            && byte != kind.closer_str().as_bytes()[0]
            // Closing the outer call here would leave a comma directly
            // in the block. A nested call can hand it to the outer call.
            && !(handler.is_some() && owner == open && byte == b',')
        {
            choices.push(repair(owner, at));
        }
        match byte {
            b'(' | b'[' | b'{' => stack.push(at),
            b')' | b']' | b'}' => {
                stack.pop();
            }
            _ => {}
        }
    });
    choices.push(repair(open, end));
    (choices.len() <= MAX_TRIALS).then_some(choices)
}

/// Save only the first unmatched closer, along with the surrounding
/// delimiters. The rest of the scan determines the brace balance.
struct Conflict {
    index: usize,
    open: Option<usize>,
    parent: Option<usize>,
    grandparent: Option<usize>,
    inside_call: bool,
}

impl Conflict {
    /// A single bracket edit cannot cross a double bracket token. R can
    /// split `]]` into `] ]` or accept `b[][i]` after insertion inside
    /// `b[[i]`. Tree-sitter treats the pairs as units and can miss such
    /// competing repairs. The opener and fault themselves are excluded.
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
        let extra = |kind: DelimiterKind, consequence| {
            // Removing the same width anywhere in a run gives identical
            // text. Visit its first scanner token and report the last
            // copy, even when the scanner grouped two brackets as one.
            let width = kind.closer_str().len();
            bounded(region.iter().copied().filter_map(|start| {
                if bytes[start] != close || bytes[start - 1] == close {
                    return None;
                }
                let run = bytes[start..at + width]
                    .iter()
                    .take_while(|&&byte| byte == close)
                    .count();
                Some(Repair::Extra {
                    consequence,
                    kind,
                    at: start + run.checked_sub(width)?,
                })
            }))
        };
        let repairs = match (bytes[open], close) {
            (b'{', b')' | b']') => {
                if braces == 1 && close == b')' && parent == Some(b'(') {
                    // Only infer a missing block closer in a callback
                    // whose final brace is followed by the call closer.
                    if !text[..at].ends_with('}') {
                        return None;
                    }
                    return insertions(text, open, at, Brace, false, None);
                }
                // A repeated call closer just before a consequence ends
                // can strand its else. Try every removal in the block.
                // A lone closer could instead be missing an opener.
                if parent == Some(b'{')
                    && close == b')'
                    && text[..at].ends_with(')')
                    && let Some(rest) = skip_trivia(&text[at + 1..]).strip_prefix('}')
                    && let tail = skip_trivia(rest)
                    && tail.starts_with("else")
                {
                    return extra(Paren, Some((open, text.len() - tail.len())));
                }
                // A block detached from its call can instead be missing
                // the call opener. Keep that case on the ordinary path.
                if parent != Some(b'(') && !text[..at].trim_end().ends_with("})")
                    || text[..at].trim_end().ends_with('}')
                {
                    return None;
                }
                extra(
                    if close == b')' {
                        Paren
                    } else if text[at..].starts_with("]]") {
                        DoubleBracket
                    } else {
                        Bracket
                    },
                    None,
                )
            }
            (b'(', b'}') if braces == -1 && text[..at].trim_end().ends_with('}') => {
                extra(Brace, None)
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
                    // R allows trivia between the halves of `]]`. The
                    // grammar requires adjacent bytes, so it cannot try
                    // closing an outer subscript after a split pair.
                    if !self.inside_call || skip_trivia(&text[at + 1..]).starts_with(']') {
                        return None;
                    }
                    insertions(text, open, at, Bracket, false, None)
                } else {
                    let mut handler = None;
                    if kind == Paren
                        && let Some(body) = self.parent
                        && bytes[body] == b'{'
                        && let Some(arguments) = self.grandparent
                        && bytes[arguments] == b'('
                        && follows_keyword(&text[..arguments], "tryCatch")
                        && handler_body(text, tokens, body)
                    {
                        let sites = operand_sites(text);
                        let operand = match sites.as_slice() {
                            &[site]
                                if site > at
                                    && text[at..site].contains('\n')
                                    && text[..site].trim_end().ends_with("<-") =>
                            {
                                Some(site)
                            }
                            [] if text[open..at].trim_end().contains('\n') => None,
                            _ => return insertions(text, open, at, kind, false, None),
                        };
                        handler = Some(Handler {
                            arguments,
                            body,
                            close: at,
                            operand,
                        });
                    }
                    insertions(text, open, at, kind, false, handler)
                }
            }
            _ => None,
        }?;
        if matches!(
            repairs.first()?,
            Repair::Missing { kind: Bracket, .. }
                | Repair::Extra { kind: Bracket, .. }
                | Repair::HalfBracket { .. }
        ) && region.windows(2).any(|pair| {
            let start = pair[0];
            // Adjacent single closers have separate scanner entries.
            pair[1] > start + 1 && matches!(&bytes[start..start + 2], b"[[" | b"]]")
        }) {
            return None;
        }
        Some(repairs)
    }
}

/// Scan once for a body brace at header depth. Skip blocks that supply a
/// default, sequence or condition, including bodies of nested control forms.
/// Only a function can have an empty header. After `in` a sequence must follow.
/// Decline competing header faults, including nested ones.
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
                        grandparent: stack.iter().rev().nth(1).map(|&(p, _)| p),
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
            return insertions(
                text,
                header.open,
                header.at,
                DelimiterKind::Paren,
                true,
                None,
            );
        }
        return Some(vec![Repair::Header(header)]);
    }
    if let Some(conflict) = conflict {
        return conflict.repairs(text, tokens, braces);
    }
    if !commas.is_empty() {
        return bounded(commas.into_iter());
    }
    if !stack.is_empty() {
        return None;
    }
    let [at] = *operand_sites(text).as_slice() else {
        return None;
    };
    Some(vec![Repair::Operand { at }])
}

/// Find up to two missing operands in parenthesized or subscript
/// expressions. Ordinary suffix recovery handles free-standing
/// arithmetic, where either operator could be stray. An assignment arrow
/// always requires a right-hand side. A semicolon also fixes the end of
/// an incomplete expression. Both apply outside parentheses and brackets.
///
/// A scanner boundary never splits a string, comment or compound operator.
/// The whitespace scans are disjoint. Each site is an independent fault,
/// so a second site rules out a clean single edit before any trial parse.
fn operand_sites(text: &str) -> Vec<usize> {
    let mut choices = Vec::new();
    let mut stack = Vec::new();
    parser_pool::scan_recovery_boundaries(text, |at, byte| {
        if choices.len() > 1 {
            return;
        }
        if matches!(byte, b'*' | b'/' | b')' | b']' | b';') {
            let before = text[..at].trim_end_matches([' ', '\t']);
            if before.ends_with("<-")
                || (matches!(stack.last(), Some(b'(' | b'[')) || byte == b';')
                    && before.ends_with(['+', '-', '*', '/', '^'])
            {
                choices.push(at);
            }
        }
        match byte {
            b'(' | b'[' | b'{' => stack.push(byte),
            b')' | b']' | b'}' => {
                stack.pop();
            }
            _ => {}
        }
    });
    choices
}

/// Handler trials take priority but never displace ordinary recovery on
/// failure. The final insertion names the original conflict, even when
/// earlier boundaries belong to nested calls. Rebuild the ordinary set
/// from that conflict so its commas, edits and trial limit are unchanged.
/// If even the smaller handler set exceeds the limit, both sets decline.
pub(super) fn confirm(
    root: Node,
    text: &str,
    tokens: &[usize],
    targets: &mut Option<(&mut Vec<handlers::AssignmentTarget>, bool)>,
) -> Option<Vec<Diagnostic>> {
    let repairs = candidates(root, text, tokens)?;
    confirm_trials(&repairs, text, tokens, targets).or_else(|| {
        let Repair::Missing {
            handler: Some(_),
            open,
            at,
            kind,
        } = *repairs.last()?
        else {
            return None;
        };
        let ordinary = insertions(text, open, at, kind, false, None)?;
        confirm_trials(&ordinary, text, tokens, targets)
    })
}

/// Require one observable result across all clean repairs. A handler with
/// one later assignment gap tests both insertions in the same parse at
/// each boundary. The gap is fixed before counting candidates, so it
/// neither multiplies the search nor starts another recovery pass.
///
/// A clean tree can contain juxtaposed expressions on an edit row. Reports on
/// other rows survive if every eligible trial agrees on their original
/// positions. Even a trial excluded by its edit row must identify the
/// same opener and repair kind if its delimiters can be verified.
/// A refused parse or an unverifiable clean edit leaves agreement unknown.
fn confirm_trials(
    repairs: &[Repair],
    text: &str,
    tokens: &[usize],
    targets: &mut Option<(&mut Vec<handlers::AssignmentTarget>, bool)>,
) -> Option<Vec<Diagnostic>> {
    let data = targets.as_ref().is_some_and(|(_, data)| *data);
    let mut clean = None;
    let mut identity = None;
    for repair in repairs {
        let edit @ (offset, removed, insert) = repair.edit(text);
        let mut source = text.to_owned();
        let operand = repair.later_operand();
        if let Some(site) = operand {
            source.insert(site, '0');
        }
        source.replace_range(offset..offset + removed, insert);
        let tree = parser_pool::parse_r(&source).ok()?;
        let trial = tree.root_node();
        if trial.has_error() {
            continue;
        }
        if matches!(
            repair,
            Repair::Operand { .. }
                | Repair::Extra {
                    consequence: Some(_),
                    ..
                }
                | Repair::Missing {
                    handler: Some(_),
                    ..
                }
        ) && handlers::juxtaposition::has_unreported_no_gap_pair(trial, &source)
        {
            return None;
        }
        let mut reports = handlers::syntax_in_tree(trial, &source);
        let at = position(text, offset);
        // A verified edit can identify a different opener even when
        // juxtaposition or another report on its row rules it out.
        let later = operand.map(|site| (site, position(text, site)));
        let excluded = !matches!(repair, Repair::Header(h) if h.kind != HeaderKind::If)
            && reports.iter().any(|d| {
                d.range.start.line == at.line
                    || later.is_some_and(|(_, p)| d.range.start.line == p.line)
            });
        let verified = repair.verify(trial);
        if excluded && verified.is_none() {
            continue;
        }
        verified?;
        let key = repair.identity();
        if identity
            .replace(key)
            .is_some_and(|previous| previous != key)
        {
            return None;
        }
        if excluded {
            continue;
        }
        let mut trial_targets = Vec::new();
        handlers::collect_invalid_assignment_targets(trial, &source, data, &mut trial_targets);
        // Undo the later insertion first, in trial byte coordinates.
        // Its UTF-16 column is unchanged by the earlier line's edit.
        if let Some((site, pos)) = later {
            remap(
                (site + insert.len(), 0, "0"),
                pos,
                trial,
                &mut reports,
                &mut trial_targets,
            )?;
            reports.push(Repair::Operand { at: site }.diagnostic(text, tokens));
        }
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
