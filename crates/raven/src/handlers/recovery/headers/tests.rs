//! Compare the complete ordered reports and raw assignment targets before
//! suppression. Include clean trials that still have Raven-only diagnostics.

use super::*;
use crate::handlers::recovery::{fault_rows, reparse_tails};
use tower_lsp::lsp_types::Position;

#[derive(Debug, PartialEq)]
enum Trial {
    None,
    Dirty,
    Ambiguous,
    Clean,
}

fn check(text: &str) -> Trial {
    let tree = parser_pool::parse_r(text).unwrap();
    let root = tree.root_node();
    let tokens = parser_pool::recovery_tokens(text);
    let mut targets = Vec::new();
    handlers::collect_invalid_assignment_targets(root, text, false, &mut targets);
    let reports = handlers::syntax_with_recovery(root, text, Some((&mut targets, false)));

    let mut expected = handlers::syntax_in_tree(root, text);
    let mut expected_targets = Vec::new();
    let mut kind = Trial::None;
    if root.has_error()
        && let Some(repairs) = candidates(root, text, &tokens)
    {
        kind = Trial::Dirty;
        let mut excluded = Vec::new();
        let mut clean = repairs.into_iter().filter_map(|repair| {
            let mut fixed = text.to_owned();
            let (offset, width, token) = repair.edit(text);
            let later = repair.later_operand().map(|site| {
                fixed.insert(site, '0');
                (site, position(text, site))
            });
            fixed.replace_range(offset..offset + width, token);
            let repaired = parser_pool::parse_r(&fixed).unwrap();
            let trial = repaired.root_node();
            if trial.has_error() {
                return None;
            }
            // P2. Run the normal collectors on the repaired document, then
            // undo the edit on both endpoints of each report and target.
            let mut expected = handlers::r_syntax_diagnostics(trial, &fixed);
            let at = position(text, offset);
            if !matches!(&repair, Repair::Header(h) if h.kind != HeaderKind::If)
                && expected.iter().any(|d| {
                    d.range.start.line == at.line
                        || later.is_some_and(|(_, p)| d.range.start.line == p.line)
                })
            {
                if repair.verify(trial).is_some() {
                    excluded.push(repair.identity());
                }
                return None;
            }
            let mut expected_targets = Vec::new();
            handlers::collect_invalid_assignment_targets(
                trial,
                &fixed,
                false,
                &mut expected_targets,
            );
            if width != token.len() {
                for d in &mut expected {
                    let after = d.range.start >= at;
                    for p in [&mut d.range.start, &mut d.range.end] {
                        if p.line == at.line && after {
                            p.character = (p.character as usize + width - token.len()) as u32;
                        }
                    }
                }
                for target in &mut expected_targets {
                    let after = target.bytes.start >= offset;
                    for byte in [&mut target.bytes.start, &mut target.bytes.end] {
                        if after {
                            *byte = *byte + width - token.len();
                        }
                    }
                }
            }
            if let Some((site, pos)) = later {
                for d in &mut expected {
                    for p in [&mut d.range.start, &mut d.range.end] {
                        if p.line == pos.line && p.character > pos.character {
                            p.character -= 1;
                        }
                    }
                }
                for t in &mut expected_targets {
                    if t.bytes.start > site {
                        t.bytes.start -= 1;
                        t.bytes.end -= 1;
                    }
                }
                expected.push(report(Range::new(pos, pos), "Missing operand"));
            }
            expected.insert(0, repair.diagnostic(text, &tokens));
            Some((expected, expected_targets, repair.identity()))
        });
        if let Some(first) = clean.next() {
            if clean.all(|result| result == first) && excluded.iter().all(|key| *key == first.2) {
                (expected, expected_targets, _) = first;
                kind = Trial::Clean;
            } else {
                kind = Trial::Ambiguous;
            }
        }
    }
    if kind != Trial::Clean {
        // P1. Bypass single-edit confirmation altogether. Valid headers also
        // take this path when the scanner proposes no edit.
        handlers::collect_invalid_assignment_targets(root, text, false, &mut expected_targets);
        if root.has_error()
            && let Some(faults) = fault_rows(&expected)
        {
            reparse_tails(
                root,
                text,
                &tokens,
                faults,
                &mut expected,
                Some((&mut expected_targets, false)),
            );
        }
    }
    for d in &reports {
        assert!(d.range.start <= d.range.end, "{text}: {d:?}");
    }
    assert_eq!(reports, expected, "{kind:?} trial\n{text}");
    assert_eq!(targets, expected_targets, "{kind:?} trial\n{text}");
    kind
}

#[test]
fn header_trial_properties() {
    // A stride coprime to both grid sizes samples every axis.
    // The operand scan also tries x <- * 1 between malformed
    // parameters and a missing argument comma. All such trials are dirty.
    assert_eq!(sweep(37), (24, 361 + 1));
    // Include actual assignment targets on both paths and a same-line
    // insertion before a non-BMP character and a juxtaposition report.
    assert_eq!(
        check("f <- function(x {\n  mean(x\n  TRUE <- 1\n}\ny <- 1\n"),
        Trial::Dirty
    );
    assert_eq!(
        check("f <- function(x { \"😀\"; TRUE <- 1; a b }"),
        Trial::Clean
    );
}

#[test]
#[ignore = "Full header trial sweep, 21,696 inputs"]
fn all_header_trial_properties() {
    assert_eq!(sweep(1), (768, 13_440 + 36));
}

fn sweep(stride: usize) -> (usize, usize) {
    let mut n = 0usize;
    let mut clean = 0;
    let mut dirty = 0;
    let mut visit = |text: String| {
        if n.is_multiple_of(stride) {
            match check(&text) {
                Trial::Clean => clean += 1,
                Trial::Dirty => dirty += 1,
                Trial::None => {}
                Trial::Ambiguous => panic!("ambiguous header {text}"),
            }
        }
        n += 1;
    };
    broken_headers(&mut visit);
    assert_eq!(n, 17_664);
    let mut controls = 0usize;
    valid_headers(|text| {
        if controls.is_multiple_of(stride) {
            assert_eq!(check(&text), Trial::None, "{text}");
        }
        controls += 1;
    });
    assert_eq!(controls, 4_032);
    (clean, dirty)
}

fn broken_headers(mut visit: impl FnMut(String)) {
    const DIRECT: &[(&str, &str)] = &[
        ("a b", "q <- foo(x y)"),
        ("x <- 1 y <- 2", "q <- foo(x y)"),
        ("q <- foo(x y)", "x <- 1 y <- 2"),
        ("q <- foo(x y)", "a b"),
        ("q <- foo(x y)", "1 2"),
        ("q <- foo(x y)", "x y"),
        ("x <- 1 + * 2", "print(x)"),
        ("x <-", "}"),
        ("mean(x", "print(x)"),
        ("x[1", "print(x)"),
        ("x[[1", "print(x)"),
        ("if (x) {", "print(x)"),
        ("mean(x", "print(x))"),
        ("x[1", "q <- x[2]]"),
        ("x[[1", "y <- z]]"),
        ("x <- \"abc", "print(x)"),
        ("else 1", "print(x)"),
        ("x <- \"abc", "x <- \"abc"),
        ("print(x))", "print(x)"),
        ("print(x)", "x <-"),
        ("x <- 1 +", "}"),
        ("a b", "print(x)"),
        ("x[1", "y <- z]"),
        ("foo(x]", "print(x)"),
    ];
    const AFTER_PRINT: &[(&str, &str)] = &[
        ("a b", "q <- foo(x y)"),
        ("x <- 1 y <- 2", "q <- foo(x y)"),
        ("x <- 0x", "q <- foo(x y)"),
        ("x <- 0x1.p", "q <- foo(x y)"),
        ("x <- 1; a b", "q <- foo(x y)"),
        ("x <- * 1", "q <- foo(x y)"),
        ("w <- 1 +", "q <- foo(x y)"),
        ("x[1", "q <- foo(x y)"),
        ("x[[1", "q <- foo(x y)"),
        ("mean(x", "q <- foo(x y)"),
        ("if (x) {", "q <- foo(x y)"),
        ("} else {", "q <- foo(x y)"),
        ("else 1", "q <- foo(x y)"),
        ("x <- \"abc", "q <- foo(x y)"),
        ("print(x))", "q <- foo(x y)"),
        ("1 + 2 y <- z", "q <- foo(x y)"),
        ("mean(x", "q <- foo(x))"),
        ("mean(x", "y <- z)"),
        ("x[[1", "y <- foo(z)]]"),
        ("x[1", "x[y]]"),
        ("x <- \"abc", "x <- \"abc"),
        ("q <- foo(x y)", "1 + 2 y <- z"),
    ];
    for kw in ["function", "\\"] {
        for h in ["(x {", "(x] {", "(x, y = 1 + ) {", "(x y) {"] {
            for (prefix, bodies) in [("", DIRECT), ("  print(x)\n", AFTER_PRINT)] {
                for (first, second) in bodies {
                    for gap in ["", "\n", "  # comment\n"] {
                        let body = format!("{prefix}  {first}\n{gap}  {second}\n");
                        for (start, nested, end) in [
                            ("f <- ", "", "}"),
                            ("f <- function(fn = ", "", "}) { fn(1) }"),
                            ("outer <- function() {\n  f <- ", "", "}\n}"),
                            ("f <- function(x, fn = ", " x }) {", "}"),
                        ] {
                            for later in ["print(x)\n", "if (x) {\n  mean(x\n}\n"] {
                                let code = format!("{start}{kw}{h}{nested}\n{body}{end}\n{later}");
                                visit(code.replace('\n', "\r\n"));
                                visit(code);
                            }
                        }
                    }
                }
            }
        }
    }
}

fn valid_headers(mut visit: impl FnMut(String)) {
    for kw in ["function", "\\"] {
        for args in [
            "(x)",
            "(x,\n  y = list(a = \"😀\", b = f(3)))",
            "(x, fn = \\(x) {x}, f = function(y) { y })",
            "(x, f = if (TRUE) {1} else # xyz\n {2})",
            "(x, g = 1 + {2}, a = # function\n { 3 })",
            "(x, y = x |> f(), z = ~x + y)",
            "(\n x, # test\n y = function # test\n(a) # function\n { a }\n)",
        ] {
            for sep in ["", " # note\n", "\n"] {
                for body in [
                    "{ x }",
                    "{\n if (x) { x }\n else { for (i in x) { while (i) break } }\n repeat { break }\n x\n}",
                    "{\n function(z) { x + z }\n}",
                    "x + 1",
                ] {
                    let function = format!("{kw}{sep}{args}{sep}{body}");
                    for wrap in [
                        "g <- @",
                        "methods <- list(fn = @, other = function(a) a)",
                        "Cls <- R6::R6Class(\"Test\", public = list(fn = @))",
                    ] {
                        let code = wrap.replace('@', &function) + "\n";
                        for fault in ["z <- 1 + * 2\n", "w <- foo(1 2)\n"] {
                            for text in [format!("{fault}{code}"), format!("{code}{fault}")] {
                                visit(text.replace('\n', "\r\n"));
                                visit(text);
                            }
                        }
                    }
                }
            }
        }
    }
}

fn assert_declined(text: &str) {
    let tree = parser_pool::parse_r(text).unwrap();
    let root = tree.root_node();
    assert!(root.has_error());
    let tokens = parser_pool::recovery_tokens(text);
    let repair = candidates(root, text, &tokens).unwrap().pop().unwrap();
    let mut fixed = text.to_owned();
    let (offset, width, token) = repair.edit(text);
    fixed.replace_range(offset..offset + width, token);
    assert!(
        !parser_pool::parse_r(&fixed)
            .unwrap()
            .root_node()
            .has_error()
    );

    let first_pass = || {
        let mut targets = Vec::new();
        handlers::collect_invalid_assignment_targets(root, text, false, &mut targets);
        targets
    };
    let mut targets = first_pass();
    let reports = confirm(root, text, &tokens, &mut Some((&mut targets, false)));
    assert!(reports.is_none(), "{text}: {reports:?}, {targets:?}");
    assert_eq!(targets, first_pass());
    assert!(confirm(root, text, &tokens, &mut None).is_none(), "{text}");
}

#[test]
fn declines_reports_on_a_default_placeholder() {
    for default in ["1 ->", "1 -> -", "y ->", "y ->>", "1 < 2 <", "1 < 2 < -"] {
        assert_declined(&format!("f <- function(x = {default} ) {{ x }}"));
    }
    assert_declined("TRUE <- 1\nf <- function(x = 1 < 2 < # comment\n ) { x }");
    assert_eq!(check("f <- function(x = 1 + ) { 1 < x < 3 }"), Trial::Clean);
}

#[test]
fn declines_a_call_mistaken_for_a_parameter_list() {
    // A combining accent continues an identifier in the grammar, but
    // looks like a word boundary to the scanner's keyword check.
    assert_declined("a\u{301}function(x]");
}

#[test]
fn header_range_ignores_a_hash_in_a_multiline_string() {
    let text = "x <- \"a\n#b\"; f <- function(x { x }\n";
    let tree = parser_pool::parse_r(text).unwrap();
    let reports = handlers::r_syntax_diagnostics(tree.root_node(), text);
    assert_eq!(
        reports[0].range,
        Range::new(Position::new(1, 18), Position::new(1, 21))
    );
}

#[test]
fn loop_header_trial_properties() {
    let mut clean = 0;
    let mut dirty = 0;
    for header in [
        "for (i in seq_len(nrow(xs))",
        "for (i in # while\n {1:3} + {2}",
        "for (i in repeat { break }",
        "for (i in while (ok) { next }",
        "for (i in for (j in xs) { print(j) }",
        "for (i in if (ok) { xs } else { ys }",
        "while (index < length(xs)",
        "while # for\n (ok(\"in\", \"😀\")",
    ] {
        for gap in [" ", " # repeat\n "] {
            for body in [
                "next",
                "\"😀\"; TRUE <- 1; a b",
                "if (ok) { break } else { a < b < c }",
                "q <- foo(x y)",
                "mean(x\n TRUE <- 1",
            ] {
                for later in ["print(i)", "z <- 1 + * 2"] {
                    let text = format!("{header}{gap}{{ {body} }}\n{later}\n");
                    for code in [&text, &text.replace('\n', "\r\n")] {
                        match check(code) {
                            Trial::Clean => clean += 1,
                            Trial::Dirty => dirty += 1,
                            Trial::Ambiguous | Trial::None => panic!("no loop trial for {code}"),
                        }
                    }
                }
            }
        }
    }
    assert_eq!((clean, dirty), (96, 224));
    // Valid loops with braces in the sequence or condition propose nothing.
    for valid in [
        "for (i in {1:3}) print(i)\nz <- 1 + * 2\n",
        "while ({ ok }) { break }\nz <- 1 + * 2\n",
        "repeat {}\nz <- 1 + * 2\n",
        "for (i in if (ok) { xs } else { ys }) { next }\nz <- 1 + * 2\n",
        "for (i in for (j in xs) { print(j) }) { next }\nz <- 1 + * 2\n",
        "for (i in seq_along(x)) {\n  if (i %in% y) { next }\n}\nz <- 1 + * 2\n",
    ] {
        for code in [valid.to_owned(), valid.replace('\n', "\r\n")] {
            assert_eq!(check(&code), Trial::None, "{code}");
        }
    }
}

#[test]
fn closer_trial_properties() {
    let mut clean = 0;
    let mut dirty = 0;
    let mut skipped = 0;
    for fault in [
        "if (ok) { print(x)",
        "local({ print(x) }",
        "if (ok) { x\n  } else if ready) { y }",
        "print(x))",
        "print(x)]",
        "print(x)]]",
        "x[[1]",
        "x[[1",
        "x[1",
        "print(x",
        "if ok) { x }",
        "while ok) { break }",
        "if (ok { x }",
        "data.frame(x), y = 1)",
        "test_that(\"title\" { x })",
    ] {
        for tail in [
            "print(x)",
            "\"😀\"; TRUE <- 1; a b",
            "a < b < c",
            "z <- * 2",
        ] {
            for eol in ["\n", "\r\n"] {
                let text = format!("observe({{\n  {fault}\n  {tail}\n}})\n").replace('\n', eol);
                match check(&text) {
                    Trial::Clean => clean += 1,
                    Trial::Dirty => dirty += 1,
                    Trial::None => skipped += 1,
                    Trial::Ambiguous => panic!("ambiguous trial for {text}"),
                }
            }
        }
    }
    assert_eq!((clean, dirty, skipped), (80, 28, 12));

    // Exercise the edit line as well as later lines. Both byte and UTF-16
    // endpoints must map through a two-byte insertion or deletion.
    for fault in ["x[[1", "print(x)]]", "print(x))", "if (ok { x }"] {
        let code = format!("observe({{ {fault} }})");
        for (tail, expected) in [
            ("\"😀\"; TRUE <- 1", Trial::Clean),
            ("\"😀\"; TRUE <- 1; a b", Trial::Dirty),
            ("z <- * 2", Trial::Dirty),
        ] {
            assert_eq!(check(&format!("{code}; {tail}")), expected, "{code}");
        }
    }
    let dense = "z <- * 2; ".repeat(1025);
    for code in [
        format!("{dense}\nobserve({{ print(x)) }})"),
        format!("while x) {{ break }}; {dense}"),
    ] {
        assert_eq!(check(&code), Trial::Dirty);
    }

    // Removing the closer would join the two halves of an invalid target.
    assert_declined("observe({ 1)2 <- x })");
    assert_eq!(check("observe({ f(x) } })"), Trial::Ambiguous);
    for ambiguous in [
        "observe({ local{ x }) })",
        "if (ok) { stopsprintf(\n x\n )) }",
    ] {
        assert_eq!(check(ambiguous), Trial::None, "{ambiguous}");
    }
}

#[test]
fn ambiguous_closer_positions_keep_original_reports() {
    for code in [
        "observe({ f(a, g(\n  {p q}, b,\n  c) })\n",
        "f(x[1\n <- 1)",
        "f(x[[1\n <- 1)",
        "f(x[y[[i]\n ] + z)",
        "f(x[[y[i + z]]\n + 1)",
        "if (a) { x } else if (f(x)\n { x <- 2 }\n",
        "res <- lapply(xs, function(x) {\n  for (i in x) {\n    if (i > 0) {\n      print(i)\n  }\n})",
        "observe({ if (a) { if (b) { go() } })",
        "local({ for (i in x) { if (i) { go() } })",
    ] {
        for text in [code.to_owned(), code.replace('\n', "\r\n")] {
            let tree = parser_pool::parse_r(&text).unwrap();
            let tokens = parser_pool::recovery_tokens(&text);
            assert!(tree.root_node().has_error());
            assert!(
                confirm(tree.root_node(), &text, &tokens, &mut None).is_none(),
                "{text}"
            );
        }
    }
}

// Balanced ASCII sources without delimiters in strings or comments. Compute
// the expected position from the intact pair, independently of the scanner,
// the proposed edit and the repair's diagnostic.
#[test]
fn closer_positions_from_deletions() {
    let mut accepted = 0;
    let mut paired = 0;
    let mut cases = 0;

    for base in [
        "res <- lapply(xs, function(x) {\n  for (i in x) {\n    if (i > 0) {\n      print(i)\n    }\n  }\n})\n",
        "server <- function(input) {\n  observe({\n    if (a) {\n      if (b) {\n        go(x[1])\n      }\n    }\n  })\n}\n",
        "local({\n  ids <- seq_along(xs) + 1\n  for (i in ids) {\n    if (ok(i) && ready) {\n      print(xs[i])\n    }\n  }\n})\n",
        "f <- function(x) {\n  tryCatch({\n    if (ok) {\n      log(x)\n    } else if (ready) {\n      g(x)\n    }\n  }, error = function(e) {\n    print(e)\n  })\n}\n",
        "observe({\n  while (ready) {\n    y <- f(x[1\n      + z])\n    print(y)\n  }\n})\n",
        "local({\n  lapply(xs, function(x) {\n    y <- f(x[1\n      <- 1])\n    print(y)\n  })\n})\n",
    ] {
        assert!(!parser_pool::parse_r(base).unwrap().root_node().has_error());
        for (deleted, expected) in deletion_positions(base) {
            let mut code = base.to_owned();
            code.remove(deleted);
            let prefix = &code[..expected];
            let want = Position::new(
                prefix.matches('\n').count() as u32,
                prefix.rsplit('\n').next().unwrap().len() as u32,
            );
            for tail in ["", "a b\n", "z <- * 2\n", "a < b < c\n", "TRUE <- 1\n"] {
                for eol in ["\n", "\r\n"] {
                    let text = format!("{code}{tail}").replace('\n', eol);
                    cases += 1;
                    let tree = parser_pool::parse_r(&text).unwrap();
                    let root = tree.root_node();
                    if root.has_error()
                        && let Some(reports) =
                            confirm(root, &text, &parser_pool::recovery_tokens(&text), &mut None)
                    {
                        accepted += 1;
                        assert_eq!(reports[0].range.start, want, "{text}");
                        if tail == "z <- * 2\n" {
                            // Only the final print(e) in the handler can
                            // share a repair with the independent operand.
                            paired += 1;
                            assert!(code.contains("print(e\n"));
                            assert_eq!(reports[1].range.start, Position::new(11, 5), "{text}");
                        }
                    }
                }
            }
        }
    }
    assert_eq!((cases, accepted, paired), (1120, 298, 2));
}

fn deletion_positions(base: &str) -> Vec<(usize, usize)> {
    let mut stack = Vec::new();
    let mut positions = Vec::new();
    for (close, byte) in base.bytes().enumerate() {
        match byte {
            b'(' | b'[' | b'{' => stack.push(close),
            b')' | b']' | b'}' => {
                let open = stack.pop().unwrap();
                positions.push((close, open));
                // Report an absent condition opener at its insertion point.
                // Otherwise the now-stray closer shifted left by one byte.
                let condition = base[..open].ends_with("if ") || base[..open].ends_with("while ");
                positions.push((open, if condition { open } else { close - 1 }));
            }
            _ => {}
        }
    }
    positions
}

#[test]
fn declines_instead_of_truncating_the_search() {
    let code = |n| format!("observe({{ {}print(x)) }})", "f(x); ".repeat(n));
    assert_eq!(check(&code(MAX_TRIALS - 1)), Trial::Clean);
    assert_eq!(check(&code(MAX_TRIALS)), Trial::None);
    // Keep the many-trial performance case at the cap with no clean edit.
    let dirty = format!("{}\nz <- * 2\nq <- 1\n", code(MAX_TRIALS - 1));
    let tree = parser_pool::parse_r(&dirty).unwrap();
    let tokens = parser_pool::recovery_tokens(&dirty);
    assert_eq!(
        candidates(tree.root_node(), &dirty, &tokens).unwrap().len(),
        MAX_TRIALS
    );
    assert_eq!(check(&dirty), Trial::Dirty);

    // Count the eligible parses in the agreeing performance case.
    // The three boundaries immediately after a plus sign stay dirty.
    let agreeing = format!("observe({{ f(x\n{} }})\n", " + y\n".repeat(3));
    let tree = parser_pool::parse_r(&agreeing).unwrap();
    let tokens = parser_pool::recovery_tokens(&agreeing);
    let choices = candidates(tree.root_node(), &agreeing, &tokens).unwrap();
    assert_eq!(choices.len(), MAX_TRIALS);
    let mut eligible = 0;
    for repair in choices {
        let mut fixed = agreeing.clone();
        let (at, _, token) = repair.edit(&agreeing);
        fixed.insert_str(at, token);
        let tree = parser_pool::parse_r(&fixed).unwrap();
        let root = tree.root_node();
        if !root.has_error() && handlers::syntax_in_tree(root, &fixed).is_empty() {
            eligible += 1;
        }
    }
    assert_eq!(eligible, 9);
    assert_eq!(check(&agreeing), Trial::Clean);
    assert_eq!(check(&agreeing.replacen('x', "x + y", 1)), Trial::None);
}

#[test]
fn all_argument_comma_sites_share_the_trial_limit() {
    let source = |n| "f(\"a\" { x })\n".repeat(n);
    let count = |text: &str| {
        let tree = parser_pool::parse_r(text).unwrap();
        candidates(tree.root_node(), text, &parser_pool::recovery_tokens(text))
            .map(|choices| choices.len())
    };
    for gap in ["\n", "\r\n"] {
        let text = format!("f(\"a\" {{ x }},{gap}  \"b\" {{ y }})");
        assert_eq!(count(&text), Some(2));
        assert_eq!(check(&text), Trial::Dirty);
    }
    assert_eq!(count(&source(MAX_TRIALS)), Some(MAX_TRIALS));
    assert_eq!(count(&source(MAX_TRIALS + 1)), None);
}

#[test]
fn agreeing_closer_positions_confirm() {
    for code in [
        "f(x[-1\n)",
        "observe({ f(x\n + y\n })",
        "observe({ f(x # comment\n + y\n })",
        "observe({ y <- f(g(x)\n print(y)\n })",
        "observe({ x <- a[b[1]\n })",
    ] {
        for text in [code.to_owned(), code.replace('\n', "\r\n")] {
            assert_eq!(check(&text), Trial::Clean, "{text}");
        }
    }
}

#[test]
fn empty_arguments_can_take_the_closer_before_a_comma() {
    for eol in ["\n", "\r\n"] {
        assert_declined(&format!("f(a[{eol}  b[, i] + k)"));
        assert_declined(&format!("observe({{ f({eol}  g(, i) + k }})"));
    }
}

#[test]
fn an_edit_row_error_cannot_hide_a_different_opener() {
    for eol in ["\n", "\r\n"] {
        // A smaller version of the multiline case above fits the cap.
        let code = "observe({ f(g({p q}, b,\n  c) })\n".replace('\n', eol);
        assert_eq!(check(&code), Trial::Ambiguous);
        assert_declined(&code);
    }
}

#[test]
fn adjacent_single_brackets_still_allow_single_bracket_repairs() {
    // Two scanner entries, even though the closing bytes are adjacent.
    let source = |n| format!("observe({{ {}x] }})", "a[b[1]]; ".repeat(n));
    assert_eq!(check(&source(MAX_TRIALS - 1)), Trial::Clean);
    assert_eq!(check(&source(MAX_TRIALS)), Trial::None);
}

#[test]
fn single_bracket_repairs_cannot_cross_double_brackets() {
    for code in [
        "f(a[\n  b[[x[i + z]]] + k)",
        "f(a[\n b[[x[i + z] ]]+ k)",
        "f(a[\n b[[i]])",
        "f(a[b[[1]] + k)",
        "observe({ a[[1]]; x] })",
    ] {
        for eol in ["\n", "\r\n"] {
            assert_eq!(check(&code.replace('\n', eol)), Trial::None, "{code}");
        }
    }
}

#[test]
fn operator_interiors_do_not_consume_trials() {
    for op in [
        "<-", "<<-", "->", "->>", ":=", "==", "!=", "<=", ">=", "&&", "||", "|>", "::", ":::",
        "**", "%op%",
    ] {
        let code = format!("(a{op}b");
        let repairs = insertions(&code, 0, code.len(), DelimiterKind::Paren, false, None).unwrap();
        let positions: Vec<_> = repairs.iter().map(|r| r.edit(&code).0).collect();
        assert_eq!(positions, [1, 2, 2 + op.len(), code.len()], "{op}");
    }
}

#[test]
fn operand_trial_properties() {
    let mut clean = 0;
    let mut dirty = 0;
    for eol in ["\n", "\r\n"] {
        for fault in ["x <- * 1", "a + * b", "a * / b", "(a + )"] {
            for (later, expected) in [
                ("x y", Trial::Clean),
                ("x <- 1 y <- 2", Trial::Clean),
                ("z <- 1 + * 2", Trial::Dirty),
                ("f(x y)", Trial::Dirty),
                ("x[1 2]", Trial::Dirty),
            ] {
                let code =
                    format!("list({fault},\n  function() {{\n    {later}\n    TRUE <- 1\n  }})\n")
                        .replace('\n', eol);
                let tree = parser_pool::parse_r(&code).unwrap();
                let tokens = parser_pool::recovery_tokens(&code);
                let repairs = candidates(tree.root_node(), &code, &tokens);
                assert!(
                    matches!(repairs.as_deref(), Some([Repair::Operand { .. }])),
                    "{code}"
                );
                let trial = check(&code);
                assert_eq!(trial, expected, "{code}");
                match trial {
                    Trial::Clean => clean += 1,
                    Trial::Dirty => dirty += 1,
                    other => panic!("{other:?}: {code}"),
                }
            }
        }
    }
    assert_eq!((clean, dirty), (16, 24));
}

#[test]
fn operand_trials_decline_multiple_sites_before_parsing() {
    for n in [2, 12, 13] {
        let text = "x <- * 1; ".repeat(n);
        assert_eq!(check(&text), Trial::None, "{n} sites");
    }
}

#[test]
fn operand_confirmation_falls_back_with_an_independent_parse_error() {
    for (source, expected) in [
        ("list(x <- * 1,\n  { a b })\n", Trial::Clean),
        ("list(x <- * 1,\n  { f(x y) })\n", Trial::Dirty),
        ("list(x <- * 1,\n  { z <- * 2 })\n", Trial::None),
        ("list(x <- * 1, { a b })\n", Trial::Dirty),
    ] {
        assert_eq!(check(source), expected, "{source}");
    }
}

#[test]
fn handler_trial_properties() {
    let mut clean = 0;
    let mut dirty = 0;
    for eol in ["\n", "\r\n"] {
        for comment in ["", " # )"] {
            let source = format!(
                "tryCatch(f(), error = function(e) {{\n  message(\"😀\", f, \":\", conditionMessage(e){comment}\n  NULL\n}})\n"
            );
            for (tail, expected) in [
                ("TRUE <- x; a b", Trial::Clean),
                ("z <- * 2; TRUE <- 1\na b", Trial::Clean),
                ("z <- * 2\nf(1 2)", Trial::Dirty),
                ("z <- * 2; a b", Trial::Dirty),
            ] {
                let text = format!("{source}{tail}\n").replace('\n', eol);
                let result = check(&text);
                assert_eq!(result, expected, "{text}");
                if result == Trial::Clean {
                    clean += 1
                } else {
                    dirty += 1
                }
            }
            // The same handler confirms above. An otherwise silent pair
            // vetoes it, and two later gaps preclude a trial altogether.
            for tail in ["y <- 2x", "z <- * 2\nw <- * 2"] {
                let text = format!("{source}{tail}").replace('\n', eol);
                let tree = parser_pool::parse_r(&text).unwrap();
                let tokens = parser_pool::recovery_tokens(&text);
                assert!(confirm(tree.root_node(), &text, &tokens, &mut None).is_none());
            }
            let count = |extra: &str| {
                let text = source
                    .replace(", f,", &format!(", f{extra},"))
                    .replace('\n', eol);
                let tree = parser_pool::parse_r(&text).unwrap();
                candidates(
                    tree.root_node(),
                    &text,
                    &parser_pool::recovery_tokens(&text),
                )
                .map(|v| v.len())
            };
            assert_eq!(count(" + x"), Some(MAX_TRIALS));
            assert_eq!(count(" + x + y"), None);
        }
    }
    assert_eq!((clean, dirty), (8, 8));

    // Skip only block-level commas. A comma in g(, i) remains a
    // possible boundary and can name g as a competing opener.
    let handler = "tryCatch(x, error = function(e) {\n  f(g(, i) + k\n  NULL\n})";
    let tree = parser_pool::parse_r(handler).unwrap();
    let tokens = parser_pool::recovery_tokens(handler);
    let choices = candidates(tree.root_node(), handler, &tokens).unwrap();
    assert!(
        choices
            .iter()
            .any(|r| r.edit(handler).0 == handler.find(", i").unwrap())
    );
}

#[test]
fn declined_handler_matches_disabled_handler() {
    let output = |text: &str| {
        let tree = parser_pool::parse_r(text).unwrap();
        let root = tree.root_node();
        assert!(root.has_error());
        let mut targets = Vec::new();
        handlers::collect_invalid_assignment_targets(root, text, false, &mut targets);
        let reports = handlers::syntax_with_recovery(root, text, Some((&mut targets, false)));
        (serde_json::to_string(&reports).unwrap(), targets)
    };
    for eol in ["\n", "\r\n"] {
        for header in ["function(e)", "\\(e)"] {
            for call in [
                "message(x",
                "message(a, b",
                "message(sprintf(fmt, x)",
                "message(a + b + c + d + e + f + g",
            ] {
                // A silent pair vetoes a clean trial. An independent parse
                // error leaves trials dirty, and two gaps prevent a trial.
                for tail in [
                    "a b\nx <- 2x",
                    "z <- * 2\nx <- 2x",
                    "f(1 2)",
                    "z <- * 2\nw <- * 2",
                ] {
                    let text = format!(
                        "tryCatch(x, error = {header} {{\n  {call}\n  NULL\n}})\n{tail}\nTRUE <- 1\n"
                    ).replace('\n', eol);
                    // An equal-width callee disables only the handler search
                    // while preserving every byte and UTF-16 offset.
                    let ordinary = text.replacen("tryCatch", "tryOther", 1);
                    assert_eq!(output(&text), output(&ordinary), "{text}");
                }
            }
        }
    }
}

#[test]
fn stranded_else_trial_properties() {
    let mut clean = 0;
    let mut dirty = 0;
    for gap in [" ", "\n", " # comment\r\n"] {
        for tail in ["a b", "TRUE <- x", "z <- * 2", "f(1 2)"] {
            let text = format!("{{ if (x) {{\n f(x))\n}}{gap}else y }}\n{tail}\n");
            match check(&text) {
                Trial::Clean => clean += 1,
                Trial::Dirty => dirty += 1,
                outcome => panic!("{outcome:?} for {text}"),
            }
        }
    }
    assert_eq!((clean, dirty), (6, 6));
}
