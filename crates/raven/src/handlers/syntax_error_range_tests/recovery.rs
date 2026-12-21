//! Recovery acceptance cases for the syntax diagnostic backports.
//! Run individual pending cases with `cargo test -p raven --lib NAME -- --ignored`.

use super::parse_r;
use crate::handlers::{r_syntax_diagnostics, syntax_and_assignment_diagnostics};
use tower_lsp::lsp_types::{Diagnostic, Position};

fn collect(code: &str) -> Vec<Diagnostic> {
    r_syntax_diagnostics(parse_r(code).root_node(), code)
}

/// In `if (a {1})` the condition runs into its body, but the brackets
/// balance. Report the broken line even when recovery leaves a missing
/// token several statements later.
#[test]
fn broken_condition_in_a_block_is_reported_on_its_line() {
    // Reduced from console/helpers.R, build_builtins.R and data-viewer-smoke.R.
    let helpers = r#"local({
    env$installed_packages <- function() {
        env$pkg_cache$pkgs
    }
x <- list(if (a {1}), 2)

    # Keep options(width) equal to the terminal width.
    env$last_width <- NULL
    env$set_width <- function(w) {
        if (!identical(getOption("width"), w)) options(width = w)
    }
})
"#;
    // Put the fault on either side of a statement in a nested tryCatch.
    let builtins = r#"for (pkg in packages) {
  tryCatch({
    funcs <- ls(paste0("package:", pkg), all.names = TRUE)
    x <- list(if (a {1}), 2)
    all_functions <- c(all_functions, funcs)
  }, error = function(e) {
    warning(paste("Could not load package:", pkg))
  })
}
"#;
    let try_catch = r#"for (pkg in packages) {
  tryCatch({
x <- list(if (a {1}), 2)
    funcs <- ls(paste0("package:", pkg), all.names = TRUE)
    all_functions <- c(all_functions, funcs)
  }, error = function(e) {
    warning(paste("Could not load package:", pkg))
  })
}
"#;
    let smoke = r#"if (requireNamespace("haven", quietly = TRUE)) {
  labelled_demo <- data.frame(
    id       = 1:6,
    sex      = haven::labelled(
      x <- list(if (a {1}), 2),
      c(1, 2, 1, 2, 1, 2),
      labels = c(Male = 1, Female = 2),
      label  = "Sex of the participant"
    )
  )
}
"#;
    let cases = [
        "f <- function() {\n    a <- 1\nx <- list(if (a {1}), 2)\n\n    env$w <- NULL\n    b <- 2\n}\n",
        "local({\n    a <- 1\n    x <- list(if (a {1}), 2)\n    b <- 2\n})\n",
        "f <- function() {\n    x <- list(if (a {1}), 2)\n    y <- 2\n}\n",
        "local({\n    f <- function() {\n        1\n    }\nx <- list(if (a {1}), 2)\n\n    # Keep\n    env$w <- NULL\n    env$g <- function(w) {\n        w\n    }\n})\n",
        "local({\nx <- list(if (a {1}), 2)\n    env$w <- NULL\n    g <- function(w) {\n        w\n    }\n})\n",
        "local({\n    x <- list(if (a {1}), 2)\n    w <- NULL\n    g <- function(w) w\n})\n",
        helpers,
        // At the top level the `if` runs on into the next line, and a
        // MISSING `)` for `list(` follows it.
        "x <- list(if (a {1}), 2)\ny <- 3\n",
        "out <- tryCatch(if (ok {1}), error = function(e) NA)\nz <- 1\n",
        builtins,
        try_catch,
        smoke,
        "add <- function(a, b) {\nx <- list(if (a {1}), 2)\n  result <- a + b\n  return(result)\n}\n",
    ];
    for code in cases {
        let broken_line = code
            .lines()
            .position(|line| line.contains(" {1})"))
            .unwrap() as u32;
        assert_fault_rows(code, &[broken_line + 1]);
    }
}

/// Only the call is broken. Recovery must leave the block closer alone.
#[test]
fn missing_paren_above_a_block_closer_is_reported_on_the_call_line() {
    let code = r#"# Utility functions for demopackage
validate_input <- function(x) {
  if (!is.numeric(x)) stop("x must be numeric"
  x
}
"#;
    assert_fault_rows(code, &[3]);
}

/// Several independently broken statements in one file, at the top
/// level and in a block. Where the brackets of the whole file or block
/// pair up, the syntax pass drops bracket reports there, and dropped one
/// report for all of the faults: each statement must still get one.
#[test]
#[ignore = "Backport PR 15b – independent parser faults need multiple edits and a wider scan for statement-level operators"]
fn each_broken_statement_in_a_paired_scope_is_reported() {
    // A call missing its commas, so recovery strands its `)`.
    let commas = "x <- list(a = 1\n b = 2\n c = 3)\n";
    let condition = "x <- list(if (a {1}), 2)\n";
    let operator = "a <- 1 + * 2\n";
    let indent =
        |code: &str| -> String { code.lines().map(|line| format!("  {line}\n")).collect() };
    let cases: Vec<Vec<&str>> = vec![
        vec![commas, commas],
        vec![operator, commas, commas],
        vec![commas, "q <- 1\n", commas, "r <- 2\n", commas],
        vec![commas, operator],
        vec![commas, "q <- 1\n", condition, "r <- 2\n"],
        vec![condition, "q <- 1\n", condition],
    ];
    for statements in &cases {
        for (head, tail) in [
            ("", ""),
            ("f <- function() {\n", "}\n"),
            ("local({\n", "})\n"),
            ("test_that(\"a\", {\n", "})\n"),
        ] {
            let mut code = head.to_string();
            // The rows of each broken statement.
            let mut broken = Vec::new();
            for statement in statements {
                let row = code.lines().count() as u32;
                let rows = statement.lines().count() as u32;
                if [commas, condition, operator].contains(statement) {
                    broken.push(row..row + rows);
                }
                if head.is_empty() {
                    code.push_str(statement);
                } else {
                    code.push_str(&indent(statement));
                }
            }
            code.push_str(tail);
            let diags = collect(&code);
            let found: Vec<_> = diags.iter().map(|d| (d.range, &d.message)).collect();
            if statements.as_slice() == [commas, operator] && !head.is_empty() {
                let rows: Vec<_> = diags.iter().map(|d| d.range.start.line).collect();
                assert_eq!(rows, [1, 4], "{code}\n{found:?}");
            }
            for rows in &broken {
                assert!(
                    diags.iter().any(|d| rows.contains(&d.range.start.line)),
                    "rows {rows:?} unreported:\n{code}\n{found:?}"
                );
            }
            for diag in &diags {
                assert!(
                    !diag.message.contains('`') || diag.message.contains("|>"),
                    "{code}\n{found:?}"
                );
            }
        }
    }
}

/// Exact one-based rows, including multiplicity, when recovery can choose
/// different tokens on the broken line.
#[track_caller]
fn assert_fault_rows(code: &str, expected: &[u32]) {
    let mut rows: Vec<_> = collect(code)
        .iter()
        .map(|d| d.range.start.line + 1)
        .collect();
    rows.sort_unstable();
    assert_eq!(rows, expected, "{code}");
}

#[track_caller]
fn assert_fault_starts(code: &str, expected: &[(u32, u32)]) {
    let mut actual: Vec<_> = collect(code)
        .iter()
        .map(|d| (d.range.start.line + 1, d.range.start.character + 1))
        .collect();
    actual.sort_unstable();
    assert_eq!(actual, expected, "{code}");
}

#[test]
fn recovery_keeps_continued_consequences_with_else() {
    for consequence in [
        "sum(1 2) +\n    z",
        "sum(1 2) +\n    # continued\n\n    z",
        "sum(1 2) |> # pipe\n    z()\n  # fallback",
    ] {
        assert_fault_starts(
            &format!("f <- function(x) {{\n  if (x) {consequence}\n  else 3\n}}"),
            &[(2, 14)],
        );
        assert_fault_starts(
            &format!("f <- function(x) {{\n  sum(1 2)\n  if (x) {consequence}\n  else 3\n}}"),
            &[(2, 7), (3, 14)],
        );
    }
}

#[test]
fn recovery_retries_after_a_complete_conditional() {
    for prefix in ["", "result <- "] {
        assert_fault_starts(
            &format!(
                "f <- function(x) {{\n  sum(1 2)\n  {prefix}if (x) 1\n  else 2\n  v <- (n + )\n}}"
            ),
            &[(2, 3), (5, 5)],
        );
    }
}

#[test]
fn recovery_retries_a_semicolon_after_a_complete_conditional() {
    assert_fault_starts(
        "f <- function(x) {\n  sum(1 2)\n  if (x) 1\n  else 2\n  q <- 1; y <- ;\n}",
        &[(2, 3), (5, 13)],
    );
}

#[test]
fn recovery_keeps_a_fault_at_the_end_of_a_wrapped_block() {
    assert_fault_starts(
        "f <- function(x) {\n  a <- 1 + * 2\n  if (x) 1\n  else 2\n  b <- 3 +\n}\n",
        &[(2, 10), (5, 11)],
    );
}

#[test]
#[ignore = "Backport PR 15b – independent parser faults need multiple edits and a wider scan for statement-level operators"]
fn recovery_preserves_the_earlier_lines_terminator() {
    let code = "f <- function(x) {\n  x <- 1 + * 2\n  m <- mean(x\n  return(m)\n}";
    for eol in ["\n", "\r\n"] {
        assert_fault_starts(&code.replace('\n', eol), &[(2, 10), (3, 12)]);
    }
}

#[test]
fn recovery_keeps_a_later_missing_call_closer() {
    assert_fault_starts(
        "f <- function(x) {\n  x <- 1 + * 2\n  m <- mean(x\n  print(m)\n  return(m)\n}",
        &[(2, 10), (3, 12)],
    );
}

#[test]
fn recovery_does_not_blame_a_balanced_body_for_a_broken_header() {
    let code =
        "f <- function(x, y {\n  z <- 1\n  if (is.null(x)) {\n    return(NULL)\n  }\n  x\n}\n";
    assert_fault_starts(code, &[(1, 14)]);
    assert_eq!(
        collect(code)[0].message,
        "Unclosed `(`: missing matching `)`"
    );
}

#[test]
#[ignore = "Backport PR 16b – independent header and argument faults"]
fn recovery_respects_lexical_braces_around_else() {
    let code = "go4 <- function(x, y = 3, ...  {\n  if (length(x) > y) {\n    x <- x[1]\n  }\n  else x <- 2\n  z <- c(1 2)\n  x\n}\n";
    assert_fault_starts(code, &[(1, 16), (6, 10)]);
    // An extra header closer leaves the ERROR inside the assignment
    // instead of making the whole statement an ERROR.
    let extra = "f <- function(x)) {\n  if (x) {\n    1\n  }\n  else 2\n  z <- c(1 2)\n}\n";
    for source in [code, extra] {
        let tree = parse_r(source);
        let mut reports = Vec::new();
        crate::handlers::collect_else_newline_errors(tree.root_node(), source, &mut reports);
        assert!(reports.is_empty(), "{source}");
    }
}

#[test]
#[ignore = "Backport PR 12b – paired headers and later faults"]
fn recovery_reports_an_extra_bracket_under_a_broken_header() {
    let code = "f <- function(x, y = NULL {\n  m <- x[1]]\n  if (is.null(x)) {\n    return(NULL)\n  }\n  x\n}\n";
    assert_fault_starts(code, &[(1, 14), (2, 12)]);
}

#[test]
#[ignore = "Backport PR 12b – paired headers and later faults"]
fn recovery_reports_a_missing_comma_under_a_broken_header() {
    let code =
        "f <- function(x, y {\n  z <- 1\n  if (is.null(x)) {\n    m <- foo(1 2)\n  }\n  x\n}\n";
    assert_fault_starts(code, &[(1, 14), (4, 14)]);
}

#[test]
#[ignore = "Backport PR 12b – paired headers and later faults"]
fn recovery_confirms_a_missing_separator_on_the_previous_line() {
    let code = "f <- function(x, y {\n  z <- foo(\"😀\"\n           y = y)\n}\n";
    for eol in ["\n", "\r\n"] {
        assert_fault_starts(&code.replace('\n', eol), &[(1, 14), (2, 16)]);
    }
}

#[test]
#[ignore = "Backport PR 12b – paired headers and later faults"]
fn recovery_confirms_a_second_missing_closer() {
    assert_fault_starts(
        "f <- function(x, y {\n  z <- c(1, 2\n  if (is.null(x)) {\n    return(NULL)\n  }\n  x\n}\n",
        &[(1, 14), (2, 9)],
    );
    assert_fault_starts(
        "h <- function(x, y {\n  z <- 1\n  if (is.null(x)) {\n    return(NULL)\n  }\n  x\n}\nk <- function(q) {\n  r <- mean(q[1:3)\n}\n",
        &[(1, 14), (9, 14)],
    );
}

#[test]
#[ignore = "Backport PR 12b – paired headers and later faults"]
fn recovery_keeps_a_missing_comma_after_a_multiline_default() {
    let code = "f <- function(x,\n  y = list() {\n  z <- foo(x\n           y = 2)\n  z\n}\n";
    assert_fault_rows(code, &[2, 3]);
}

#[test]
#[ignore = "Backport PR 12b – paired headers and later faults"]
fn recovery_confirms_a_mismatched_closer_before_else() {
    let code = "f <- function(x, y {\n  z <- x[1)\n  if (z) 1\n  else 2\n}\n";
    assert_fault_starts(code, &[(1, 14), (2, 11)]);
    assert!(
        collect(code)
            .iter()
            .any(|d| d.message.starts_with("Mismatched brackets"))
    );
}

#[test]
#[ignore = "Backport PR 12b – paired headers and later faults"]
fn recovery_confirms_an_extra_closer_before_a_loop_body() {
    let code = "f <- function(x, n = 10 {\n  for (i in 1:n)) {\n    x <- x + i\n  }\n  x\n}\n";
    assert_fault_starts(code, &[(1, 14), (2, 17)]);
    assert!(
        collect(code)
            .iter()
            .any(|d| d.message == "Missing opening `(`")
    );
}

#[test]
#[ignore = "Backport PR 12b – paired headers and later faults"]
fn recovery_confirms_an_extra_closer_without_fewer_fault_rows() {
    // Before and after inserting the header closer, the parser
    // recovers twice on one line. Only the line changes.
    assert_fault_starts("f <- function(x, y {}\n)\n", &[(1, 14), (2, 1)]);
}

#[test]
#[ignore = "Backport PR 12b – paired headers and later faults"]
fn recovery_recognizes_a_broken_lambda_header() {
    let code = "f <- \\(x, y {\n  z <- x[1)\n  if (z) 1\n  else 2\n}\n";
    assert_fault_starts(code, &[(1, 7), (2, 11)]);
}

#[test]
fn recovery_skips_a_lambda_default_before_a_broken_header() {
    let code = "g <- function(a, FUN = \\(v) { v + 1 }) {\n  FUN(a)\n}\nf <- function(x, y {\n  z <- 1\n  if (is.null(x)) {\n    return(NULL)\n  }\n  x\n}\n";
    assert_fault_starts(code, &[(4, 14)]);
}

#[test]
fn recovery_skips_a_conditional_default_before_a_broken_header() {
    let code = "g <- function(a, b = if (a) {1} else {2}) {\n  a + b\n}\nh <- function(x, y {\n  z <- 1\n  if (is.null(x)) {\n    return(NULL)\n  }\n  x\n}\n";
    assert_fault_starts(code, &[(4, 14)]);
}

#[test]
fn recovery_tries_another_header_after_a_braced_operand() {
    let code = "g <- function(a, b = 1 + {2}) {\n  a + b\n}\nh <- function(x, y {\n  z <- 1\n  if (is.null(x)) {\n    return(NULL)\n  }\n  x\n}\n";
    assert_fault_starts(code, &[(4, 14)]);
}

#[test]
#[ignore = "Backport PR 12b – paired headers and later faults"]
fn recovery_deletes_an_extra_closer_in_a_nested_block() {
    let code = "make <- function() {\n  function(x, n = 1 {\n    lapply(x, function(v) {\n      print(v))\n    })\n  }\n}\n";
    assert_fault_starts(code, &[(2, 11), (4, 15)]);
    assert!(
        collect(code)
            .iter()
            .any(|d| d.message == "Missing opening `(`")
    );
}

#[test]
fn recovery_keeps_a_chained_comparison_after_a_multiline_default() {
    let code = "f <- function(x,\n  y = list() {\n  1 < x < 3\n}\n";
    assert_fault_starts(code, &[(2, 14), (3, 9)]);
}

#[test]
fn recovery_corrects_a_nested_parameter_closer() {
    let code = "f <- function(x, g = function(x] { x }) {\n  for (i in x) {\n    if (is.numeric(i)) print(i)\n    else message(\"skip\")\n  }\n  x\n}\n";
    assert_fault_starts(code, &[(1, 32)]);
    assert!(collect(code)[0].message.starts_with("Mismatched brackets"));
}

const HEADER_BODY: &str = "{\n  z <- 1\n  if (is.null(x)) {\n    return(NULL)\n  }\n  x\n}\n";

#[test]
#[ignore = "Backport PR 12b – paired headers and later faults"]
fn recovery_confirms_two_broken_headers() {
    let code = format!("f <- function(x, y {HEADER_BODY}\ng <- function(x, w {HEADER_BODY}");
    assert_fault_starts(&code, &[(1, 14), (9, 14)]);
}

#[test]
#[ignore = "Backport PR 12b – paired headers and later faults"]
fn recovery_confirms_a_multiline_header_and_a_second_header() {
    let code = format!(
        "f <- function(x,\n              y = 2 {HEADER_BODY}\ng <- function(x, w {HEADER_BODY}"
    );
    assert_fault_rows(&code, &[2, 10]);
}

#[test]
#[ignore = "Backport PR 12b – paired headers and later faults"]
fn recovery_confirms_a_callback_header_and_a_second_header() {
    let code = format!(
        "out <- lapply(xs, function(x {{\n  if (x) {{\n    1\n  }}\n}})\ng <- function(x, w {HEADER_BODY}"
    );
    assert_fault_starts(&code, &[(1, 27), (6, 14)]);
}

#[test]
#[ignore = "Backport PR 12b – paired headers and later faults"]
fn recovery_confirms_an_extra_closer_after_two_headers() {
    let code = format!(
        "f <- function(x, y {HEADER_BODY}\ng <- function(x, w {{\n  z <- 1\n  if (is.null(x))) {{\n    return(NULL)\n  }}\n  x\n}}\n"
    );
    assert_fault_starts(&code, &[(1, 14), (9, 14), (11, 18)]);
}

#[test]
#[ignore = "Backport PR 12b – paired headers and later faults"]
fn recovery_distinguishes_nested_broken_headers() {
    let code = "f <- function(x,\n  g = function(y { y },\n  z = list() {\n  g(x)\n}\n";
    assert_fault_rows(code, &[2, 3]);
}

#[test]
fn recovery_keeps_a_report_at_a_multiline_body_boundary() {
    let code = "f <- function(x,\n  y = list() {\n  if (x) 1\n  else 2\n  a b\n}\n";
    assert_fault_starts(code, &[(2, 14), (5, 5)]);
    let header = &collect(code)[0];
    assert_eq!(header.message, "Missing )");
    assert_eq!(header.range.start, header.range.end);
}

#[test]
#[ignore = "Backport PR 12b – paired headers and later faults"]
fn recovery_confirms_a_missing_call_closer_at_line_end() {
    let code = r#"setMethod("scale_by", "Circle", function(shape, factor = 1, ... {
  shape@r <- shape@r * factor
  validObject(shape)
  shape
})

setMethod("show", "Shape", function(object) {
  cat("<", class(object), "> ", object@name, "\n", sep = "")
  cat("  area:", format(area(object, digits = 3), "\n")
  invisible(object)
})
"#;
    assert_fault_starts(code, &[(1, 41), (9, 56)]);
}

#[test]
#[ignore = "Backport PR 12b – paired headers and later faults"]
fn recovery_prefers_the_boundary_before_an_argument_followed_by_a_comma() {
    let code = "f <- function(x, y {\n  z <- foo(\n    mean(x)\n    x\n    , c = 3)\n  z\n}\n";
    assert_fault_starts(code, &[(1, 14), (3, 12)]);
}

#[test]
fn recovery_omits_a_paired_brace_after_a_broken_condition() {
    let code = r#"f <- function(x,
    fun = list() {
  print(x)
}
y <- 2
if ok) {
  print(x)
}
"#;
    assert_fault_starts(code, &[(2, 18), (6, 1)]);
}

const BROKEN_HANDLER: &str = r#"tables <- lapply(files, function(f) {
  tryCatch(read.csv(f), error = function(e) {
    message("skipping ", f, ": ", conditionMessage(e)
    NULL
  })
})
"#;

#[test]
fn recovery_closes_the_handler_call_before_its_comment() {
    let handler = BROKEN_HANDLER.replace("conditionMessage(e)", "conditionMessage(e) # log");
    let code = format!("{handler}sizes <- vapply(tables, nrow, integer(1))\nprint(sizes)\n");
    assert_fault_starts(&code, &[(3, 12)]);
}

#[test]
fn recovery_keeps_a_later_operator_fault_after_a_broken_handler() {
    let code = format!("{BROKEN_HANDLER}z <- * 2\n");
    assert_fault_starts(&code, &[(3, 12), (7, 6)]);
}

#[test]
fn try_catch_if_blocks_keep_ordinary_closer_recovery() {
    for (prefix, suffix) in [
        ("tryCatch(if (ok)", ", error = stop)"),
        ("tryCatch(x, error = function(e) if (verbose)", ")"),
        ("tryCatch(x, finally = if (ok)", ")"),
    ] {
        for eol in ["\n", "\r\n"] {
            let code = format!("{prefix} {{\n  message(x\n  NULL\n}}{suffix}\n").replace('\n', eol);
            assert_fault_starts(&code, &[(2, 10)]);
            assert_fault_starts(&format!("{code}a b{eol}"), &[(2, 10), (5, 3)]);
        }
    }
}

#[test]
fn declined_handler_keeps_ordinary_closer_recovery() {
    let code = "tryCatch(x, error = function(e) {\n  message(x\n  NULL\n})\na b\nx <- 2x\n";
    for eol in ["\n", "\r\n"] {
        assert_fault_starts(&code.replace('\n', eol), &[(2, 10), (5, 3)]);
    }
}

#[test]
fn try_catch_last_handler_statement_keeps_a_later_operand_fault() {
    for header in ["function(e)", "\\(e)"] {
        for eol in ["\n", "\r\n"] {
            let code = format!(
                "tryCatch(x, error = {header} {{\n  message(conditionMessage(e) # log\n}})\nz <- * 2\n"
            );
            assert_fault_starts(&code.replace('\n', eol), &[(2, 10), (4, 6)]);
        }
    }
}

#[test]
#[ignore = "Backport PR 16b – independent condition and handler faults"]
fn recovery_keeps_a_later_condition_fault_after_a_broken_handler() {
    let code = format!("{BROKEN_HANDLER}if x > 1) {{\n  print(x)\n}}\n");
    assert_fault_starts(&code, &[(3, 12), (7, 1), (7, 9)]);
}

const EXTRA_CLOSER: &str =
    "f <- function(xs) {\n  lapply(xs, function(x) {\n    print(x))\n  })\n}\n";

#[test]
fn recovery_finds_an_extra_closer_in_a_callback() {
    assert_fault_starts(EXTRA_CLOSER, &[(3, 13)]);
    assert_eq!(collect(EXTRA_CLOSER)[0].message, "Missing opening `(`");
}

#[test]
fn recovery_finds_an_extra_closer_after_a_nested_callback() {
    let code = r#"f <- function(xs) {
  lapply(xs, function(x) {
    local({
      print(x)
    }))
  })
}
"#;
    assert_fault_starts(code, &[(5, 7)]);
}

#[test]
#[ignore = "Backport PR 14b – paired faults leave a dirty trial"]
fn recovery_keeps_the_callback_fault_after_a_reported_subscript() {
    let code = r#"g <- function(y) {
  y[[1][[2]]
}
f <- function(xs) {
  lapply(xs, function(x) {
    print(x))
  })
}
"#;
    assert_fault_starts(code, &[(2, 6), (6, 13)]);
}

#[test]
fn recovery_reports_the_stray_closer_after_an_indented_callback() {
    let code = r#"f <- function(xs) {
  lapply(xs, function(x) { result <- print
      local({
        verbose()
      }))
  })
}
"#;
    assert_fault_starts(code, &[(5, 9)]);
}

#[test]
fn recovery_keeps_the_extra_closer_on_the_nested_callback() {
    let code = r#"run_queue <- function(paths) {
  lapply(paths, function(path) { key <- path
    local({
      task <- jobs[[key]]
      task(path)
    }))
  })
}
run_queue(c("in", "out"))
"#;
    assert_fault_starts(code, &[(6, 7)]);
}

#[test]
fn recovery_keeps_the_extra_closer_after_a_removed_wrapper() {
    let code = r#"f <- function(xs) {
  opts <- defaults
    local({
      g(x)
    }))
}
"#;
    assert_fault_starts(code, &[(5, 7)]);
}

const AMBIGUOUS_MULTILINE_CALL: &str = r#"draw_legend <- function(labs, palette) {
  Map(function(label, key) {
    fill <- palette[[key]]
    grid::grobTree(
      grid::rectGrob(gp = grid::gpar(fill = fill)),
      grid::textGrob(label)
    ))
  }, labs, names(labs))
}
grid::grid.draw(draw_legend(ids, cols)[[1]])
"#;

#[test]
#[ignore = "Backport PR 14b – several removals move an argument into a nested call"]
fn recovery_keeps_the_extra_closer_after_a_multiline_call() {
    let code = AMBIGUOUS_MULTILINE_CALL;
    assert_fault_starts(code, &[(7, 6)]);

    assert_detached_sprintf_fallback();
}

#[test]
fn fallback_for_ambiguous_multiline_call() {
    let code = AMBIGUOUS_MULTILINE_CALL;
    // Removing an earlier closer can also make textGrob an argument to rectGrob.
    assert_fault_starts(code, &[(7, 6), (8, 3), (8, 23), (9, 1)]);

    assert_detached_sprintf_fallback();
}

fn assert_detached_sprintf_fallback() {
    // Removing the opener between stop and sprintf also leaves
    // a complete call. Its closing line already has a diagnostic.
    let code = r#"if (ready) {
  stopsprintf(
    "expected %d",
    length(args)
  ))
}
topic <- args[1]
"#;
    assert_fault_starts(code, &[(1, 12), (5, 4), (6, 1)]);
}

const AMBIGUOUS_MULTILINE_IFELSE: &str = r#"coords <- function(d) {
  within(d, {
    lat <- deg + min / 60
    lon <- ifelse(
      west, -abs(lon),
      abs(lon))
    )
  })
}
xy <- coords(data)
plot(xy[["lon"]], xy[["lat"]])
"#;

#[test]
#[ignore = "Backport PR 14b – several removals move an argument into a nested call"]
fn recovery_keeps_the_lone_closer_after_multiline_ifelse() {
    let code = AMBIGUOUS_MULTILINE_IFELSE;
    assert_fault_starts(code, &[(7, 5)]);
}

#[test]
fn fallback_for_ambiguous_multiline_ifelse() {
    let code = AMBIGUOUS_MULTILINE_IFELSE;
    // Removing an earlier closer can also put the last argument inside abs.
    assert_fault_starts(code, &[(7, 5), (8, 3), (8, 4), (9, 1)]);
}

const AMBIGUOUS_MULTILINE_FILTER: &str = r#"extract <- function(json) {
  tryCatch({
    entry <- json[["tags"]]
    Filter(
      function(x) nzchar(x),
      unlist(entry))
    )
  }, error = function(e) {
    warning(e)
    character()
  })
}
extract(model)
"#;

#[test]
#[ignore = "Backport PR 14b – several removals move an argument into a nested call"]
fn recovery_keeps_the_lone_closer_after_multiline_filter() {
    let code = AMBIGUOUS_MULTILINE_FILTER;
    assert_fault_starts(code, &[(7, 5)]);
}

#[test]
fn fallback_for_ambiguous_multiline_filter() {
    let code = AMBIGUOUS_MULTILINE_FILTER;
    // Removing an earlier closer can also put unlist inside nzchar.
    assert_fault_starts(code, &[(7, 5), (8, 3), (11, 4), (12, 1)]);
}

#[test]
fn recovery_allows_later_arguments_after_a_nested_callback() {
    let code = r#"tryCatch({
  local({
    x
  }))
},
  error = stop
)
"#;
    assert_fault_starts(code, &[(4, 5)]);
}

#[test]
fn recovery_allows_later_arguments_after_an_early_closer() {
    let code = r#"withCallingHandlers({
  data.frame(a = c(1, 2)), b = 3)
},
  warning = on_warning
)
"#;
    assert_fault_starts(code, &[(2, 25)]);
}

#[test]
#[ignore = "Backport PR 14b – paired faults leave a dirty trial"]
fn recovery_allows_a_space_before_the_extra_callback_closer() {
    let code = r#"f <- function(xs) {
  lapply(xs, function(x) {
    print(sum(x)) )
    z <- log(t]
  })
}
"#;
    assert_fault_starts(code, &[(3, 19), (4, 15)]);
}

#[test]
fn recovery_does_not_treat_an_argument_comma_as_an_earlier_fault() {
    let code = r#"draw_legend <- function(labs, palette) {
  Map(function(label, key) {
    fill <- palette[[key]]
    grid::grobTree
      grid::rectGrob(gp = grid::gpar(fill = fill)),
      grid::textGrob(label)
    )
  }, labs, names(labs))
}
grid::grid.draw(draw_legend(ids, cols)[[1]]]
"#;
    assert_fault_starts(code, &[(10, 44)]);
}

#[test]
fn recovery_keeps_a_broken_condition_before_a_mismatched_call() {
    let code = "x <- list(if (a {1}), 2)\ntotals <- c(10, 20, 30]\n";
    assert_fault_rows(code, &[1, 2]);
}

// Each stray `*` is an independent error, even on the same line. The
// malformed subscript has several possible anchors on its own row.
#[track_caller]
fn assert_r6_faults(code: &str, subscript_row: u32, operators: &[(u32, u32)]) {
    let mut starts: Vec<_> = collect(code)
        .iter()
        .map(|d| (d.range.start.line + 1, d.range.start.character + 1))
        .collect();
    assert_eq!(
        starts
            .iter()
            .filter(|&&(row, _)| row == subscript_row)
            .count(),
        1,
        "expected one subscript report on row {subscript_row}: {code}\n{starts:?}"
    );
    starts.retain(|&(row, _)| row != subscript_row);
    starts.sort_unstable();
    assert_eq!(starts, operators, "{code}");
}

const BROKEN_R6: &str = r#"Queue <- R6::R6Class("Queue",
  public = list(
    pop = function() {
      head <- self$items[[1]
      self$items <- self$items[-1]
      head
    },
    size = function() length(self$items)
  )
)
"#;

#[test]
#[ignore = "Backport PR 14b – paired faults leave a dirty trial"]
fn recovery_keeps_both_operator_faults_before_a_mismatched_subscript() {
    let code = format!("z <- * 2\nw <- * 3\n{BROKEN_R6}");
    assert_r6_faults(&code, 6, &[(1, 6), (2, 6)]);
}

#[test]
#[ignore = "Backport PR 15b – independent parser faults need multiple edits and a wider scan for statement-level operators"]
fn recovery_preserves_the_suffix_after_earlier_operator_faults() {
    let code = format!("z <- * 2\nw <- * 3\n{BROKEN_R6}g <- function() {{\n  y <- *2\n}}\n");
    assert_r6_faults(&code, 6, &[(1, 6), (2, 6), (14, 8)]);
}

#[test]
#[ignore = "Backport PR 14b – paired faults leave a dirty trial"]
fn recovery_skips_valid_statements_and_comments_between_operator_faults() {
    for middle in ["ok <- 1", "# hi"] {
        let code = format!("z <- * 2\n{middle}\nw <- * 3\n{BROKEN_R6}");
        assert_r6_faults(&code, 7, &[(1, 6), (3, 6)]);
    }
    let code = format!("ok <- 1\nz <- * 2\nw <- * 3\n{BROKEN_R6}");
    assert_r6_faults(&code, 7, &[(2, 6), (3, 6)]);
}

#[test]
#[ignore = "Backport PR 14b – paired faults leave a dirty trial"]
fn recovery_skips_a_clean_multiline_assignment_between_operator_faults() {
    let code = format!("x <- * 1\na <- b +\n c\ny <- * 3\n{BROKEN_R6}");
    assert_r6_faults(&code, 8, &[(1, 6), (4, 6)]);
}

#[test]
#[ignore = "Backport PR 14b – paired faults leave a dirty trial"]
fn recovery_keeps_distinct_operator_faults_on_the_first_row() {
    let code = format!("x <- * 1; y <- * 3\n{BROKEN_R6}");
    assert_r6_faults(&code, 5, &[(1, 6), (1, 16)]);
}

#[test]
#[ignore = "Backport PR 14b – paired faults leave a dirty trial"]
fn recovery_keeps_distinct_operator_faults_in_the_first_call() {
    let code = format!("x <- list(* 1, * 2)\n{BROKEN_R6}");
    assert_r6_faults(&code, 5, &[(1, 11), (1, 16)]);
}

#[test]
#[ignore = "Backport PR 15b – independent parser faults need multiple edits and a wider scan for statement-level operators"]
fn recovery_keeps_operator_faults_without_blaming_a_later_separator() {
    let code = r#"f <- function(x) {
  x <- * 1
  a <- b +
   c
  y <- * 3
  x <- df[keep,
  a <- "🌿"; b <- paste0(a, " # ")
}
"#;
    assert_fault_starts(code, &[(2, 8), (5, 8), (6, 10)]);
}

#[test]
#[ignore = "Backport PR 15b – independent parser faults need multiple edits and a wider scan for statement-level operators"]
fn recovery_skips_a_clean_binary_expression_after_a_loose_subscript() {
    let code = r#"x <- * 1
a <- b +
 c
x <- df[keep,
a <- b; c <- d
a * b; b * c
g <- function(y) {
 z <- x[[1]
}
"#;
    assert_fault_starts(code, &[(1, 6), (4, 8), (8, 11)]);
}

#[test]
#[ignore = "Backport PR 15b – independent parser faults need multiple edits and a wider scan for statement-level operators"]
fn recovery_keeps_a_missing_comma_after_a_clean_isolated_child() {
    let code = r#"f <- function() {
x <- * 1
x <- foo(x,
a * b; c * d
q <- g(x y)
m <- v[[1]
}
"#;
    assert_fault_starts(code, &[(2, 6), (3, 9), (5, 8), (6, 10)]);
}

#[test]
#[ignore = "Backport PR 15b – independent parser faults need multiple edits and a wider scan for statement-level operators"]
fn recovery_keeps_a_missing_comma_past_a_subscript_separator() {
    let code = r#"f <- function(x) {
  x <- * 1
  x <- df[keep,
  ans <- 2; y <- sd(x na.rm = TRUE)
}
"#;
    assert_fault_starts(code, &[(2, 8), (3, 10), (4, 21)]);
}

#[test]
#[ignore = "Backport PR 14b – paired faults leave a dirty trial"]
fn recovery_keeps_a_broken_call_before_a_mismatched_subscript() {
    let code = format!("z <- * 2\nprint(* 3)\n{BROKEN_R6}");
    assert_r6_faults(&code, 6, &[(1, 6), (2, 7)]);
}

#[test]
fn recovery_finds_the_missing_else_if_opener_before_an_alternative() {
    let code = r#"server <- function(input) {
  observe({
    if (a) {
      1
    } else if isTRUE(b)) {
      2
    } else {
      3
    }
  })
}
"#;
    assert_fault_starts(code, &[(5, 15)]);
}

#[test]
fn recovery_confirms_a_missing_for_header_closer_before_a_nested_loop() {
    let code = r#"seed <- 1; n <- 20
links <- vector("list", n)
cost <- rep(
  Inf, n)
cost[seed] <- 0
for (i in seq_len(n) {
  src <- graph[[i]]
  for (j in src$to) {
    if (cost[j] > cost[i] + src$dist[j]) {
      links[[j]] <- i
      cost[j] <- cost[i] +
        src$dist[j]
    }
  }
}
print(cost)
"#;
    assert_fault_starts(code, &[(6, 5)]);
}

#[test]
fn recovery_keeps_r_syntax_errors_when_closing_a_for_header() {
    for (prefix, column) in [("a < b < c", 7), ("a == b == c", 8), ("g(x) h(y)", 6)] {
        let code = format!("{prefix}\nfor (i in 1:3 {{\n print(i)\n}}\n");
        assert_fault_starts(&code, &[(1, column), (2, 5)]);
    }
    assert_fault_starts(
        "if (a) { x }\nelse y\nfor (i in 1:3 {\n print(i)\n}\n",
        &[(2, 1), (3, 5)],
    );
    assert_fault_starts("for (i in xs { a < b < c }\n", &[(1, 5), (1, 22)]);
}

#[test]
fn recovery_skips_loop_bodies_in_for_sequences_before_a_broken_function() {
    for sequence in [
        "while (FALSE) { print(0) }",
        "repeat { break }",
        "for (j in xs) { print(j) }",
    ] {
        let loops = format!("for (i in {sequence}) {{ print(i) }}\n").repeat(2);
        let code = format!("{loops}f <- function(x {{\n  print(x)\n}}\n");
        assert_fault_starts(&code, &[(3, 14)]);
    }
}

#[test]
#[ignore = "Backport PR 13b – missing in with a second parser fault"]
fn recovery_keeps_a_missing_comma_in_a_loop_missing_in() {
    let code = r#"values <- numeric(50)
for (interval list(c(2, 10), c(15, 22))) {
  lo <- interval[1]; hi <- interval[2]
  for (k in lo:hi) {
    quantity <- runif(1, min = 0, max = 2)
    while (quantity > 1) {
      quantity <- quantity / 2
    }
    values[k] <- round(quantity 3)
  }
}
hist(values, breaks = 12)
"#;
    assert_fault_starts(code, &[(2, 38), (9, 24)]);
}

#[test]
fn recovery_finds_the_missing_while_opener_in_a_function() {
    let code = r#"f <- function(x) {
  while x > 1) {
    x <- x - 1
  }
  x
}
"#;
    assert_fault_starts(code, &[(2, 9)]);
}

#[test]
fn recovery_finds_the_missing_else_if_opener_at_top_level() {
    let code = r#"if (a) {
  1
} else if b > 2) {
  2
}
"#;
    assert_fault_starts(code, &[(3, 11)]);
}

#[test]
#[ignore = "Backport PR 14b – paired faults leave a dirty trial"]
fn recovery_keeps_a_mismatch_in_a_later_callback_statement() {
    let code = r#"f <- function(xs) {
  lapply(xs, function(x) {
    print(sum(x)))
    NULL
    z <- log(t]
  })
}
"#;
    assert_fault_starts(code, &[(3, 18), (5, 15)]);
}

#[test]
fn recovery_closes_a_double_bracket_in_a_method() {
    let code = r#"Queue <- R6::R6Class("Queue",
  public = list(
    pop = function() {
      head <- self$items[[1]
      self$items <- self$items[-1]
      head
    },
    size = function() length(self$items)
  )
)
q <- Queue$new(1, 2, 3)
while (q$size() > 0) {
  v <- q$pop()
  print(v)
}
"#;
    assert_fault_rows(code, &[4]);
}

#[test]
fn recovery_finds_the_early_call_closer_before_a_comma() {
    let code = r#"server <- function(input, output, session) {
  output$stats <- renderTable({
    data.frame(stat = c("mean", "sd")), value = c(mean(mtcars[[input$var]]), sd(mtcars[[input$var]])))
  })
}
"#;
    assert_fault_starts(code, &[(3, 38)]);
}

#[test]
fn recovery_finds_the_missing_comma_before_a_block() {
    let code = r#"test_that("parse_dates handles mixed formats" {
  x <- c("2024-01-02", "02/01/2024", NA)
  out <- parse_dates(x, formats = c("%Y-%m-%d", "%d/%m/%Y"))
  expect_equal(out[1], as.Date("2024-01-02"))
  expect_true(is.na(out[3]))
})
"#;
    assert_fault_starts(code, &[(1, 46)]);
}

#[test]
fn recovery_finds_the_missing_opener_after_else_if() {
    let code = r#"server <- function(input) {
  observe({
    if (a) {
      1
    } else if isTRUE(b)) {
      2
    }
  })
}
"#;
    assert_fault_starts(code, &[(5, 15)]);
}

#[test]
fn recovery_finds_the_missing_while_opener() {
    let code = r#"srv <- function(input) {
  observe({
    while x > 1) {
      x <- x - 1
    }
  })
}
"#;
    assert_fault_starts(code, &[(3, 11)]);
}

const UNCLOSED_FUNCTION_BODY: &str = r#"srv <- function(input) {
  observe({
    f <- function(x) {
      x + 1

  })
}
"#;

#[test]
#[ignore = "Backport PR 14b – more than twelve closer positions"]
fn recovery_finds_the_unclosed_function_body_in_a_callback() {
    let code = UNCLOSED_FUNCTION_BODY;
    assert_fault_starts(code, &[(3, 22)]);
}

#[test]
fn recovery_finds_a_stray_square_bracket_in_a_callback() {
    let code = EXTRA_CLOSER.replace("print(x))", "print(x)]");
    assert_fault_starts(&code, &[(3, 13)]);
    assert_eq!(collect(&code)[0].message, "Missing opening `[`");
}

#[test]
#[ignore = "Backport PR 14b – paired faults leave a dirty trial"]
fn recovery_keeps_an_operator_fault_after_a_stray_closer() {
    assert_fault_starts(&format!("{EXTRA_CLOSER}z <- * 2\n"), &[(3, 13), (6, 6)]);
}

#[test]
fn recovery_finds_an_extra_closer_in_a_calling_handler() {
    let code = r#"with_logging <- function(expr) {
  withCallingHandlers(
    expr,
    message = function(m) {
      invokeRestart("muffleMessage"))
    }
  )
}
"#;
    assert_fault_starts(code, &[(5, 37)]);
}

#[test]
fn recovery_finds_a_missing_condition_opener_inside_a_callback() {
    let code = r#"server <- function(input, output, session) {
  observe({
    x <- input$a
    if isTRUE(x)) {
      print(x)
    }
  })
}
"#;
    assert_fault_starts(code, &[(4, 8)]);
}

const UNCLOSED_CALLBACK_CALL: &str = r#"previewServer <- function(id, tbl) {
  moduleServer(id, function(input, output, session) {
    selected <- reactive({
      req(input$key)
      subset(tbl(), key == input$key)
    })
    observeEvent(input$refresh, {
      tryCatch({
        updateSelectInput(session, "key", choices = names(tbl()))
      }, error = function(e) {
        showNotification(conditionMessage(e), type = "error")
        invisible(NULL)
      })
    })
    output$table <- renderTable({
      head(selected(), n = input$count)
    })
    return(selected)
  }
}
previewServer("left", rows)
"#;

#[test]
#[ignore = "Backport PR 14b – more than twelve closer positions"]
fn recovery_closes_a_call_after_its_callback_body() {
    let code = UNCLOSED_CALLBACK_CALL;
    assert_fault_starts(code, &[(2, 15)]);
}

const UNCLOSED_CONDITION_BLOCK: &str = r#"filterServer <- function(id, data) {
  moduleServer(id, function(input, output, session) {
    reactive({
      d <- data()
      if (isTRUE(input$log)) {
        d$x <- log1p(d$x)

      d
    })
  })
}
"#;

#[test]
#[ignore = "Backport PR 14b – more than twelve closer positions"]
fn recovery_finds_the_unclosed_condition_block_inside_a_call() {
    let code = UNCLOSED_CONDITION_BLOCK;
    assert_fault_starts(code, &[(5, 30)]);
}

#[test]
fn fallback_for_callbacks_above_the_closer_trial_limit() {
    assert_fault_starts(UNCLOSED_FUNCTION_BODY, &[(1, 24), (6, 4), (7, 1)]);
    assert_fault_starts(UNCLOSED_CALLBACK_CALL, &[(1, 36), (2, 15)]);
    assert_fault_starts(
        UNCLOSED_CONDITION_BLOCK,
        &[(1, 36), (9, 6), (10, 3), (10, 4), (11, 1)],
    );
}

#[test]
#[ignore = "Backport PR 14b – paired faults leave a dirty trial"]
fn recovery_confirms_two_calls_in_separate_callbacks() {
    let code = r#"with_retry <- function(f, times = 3, wait = 0.5) {
  function(...) {
    for (i in seq_len(times)) {
      Sys.sleep(wait * 2^(i - 1)
    }
    stop("all retries failed: ", conditionMessage(last))
  }
}
pages <- lapply(1:5, function(p) {
  tryCatch(safe(url), error = function(e) {
    warning("page ", p, " skipped: ", conditionMessage(e)
    NULL
  })
})
"#;
    assert_fault_starts(code, &[(4, 16), (11, 12)]);
}

#[test]
#[ignore = "Backport PR 12b – paired headers and later faults"]
fn recovery_preserves_a_comma_fault_between_a_header_and_a_call() {
    let code = r#"log_event <- function(level, ... {
  cat(msg, "\n", file = stderr())
}
with_logging <- function(expr) {
      log_event("INFO" conditionMessage(m))
}
load_all <- function(dir) {
  names(tables <- basename(paths)
  Filter(Negate(is.null), tables)
}
"#;
    assert_fault_starts(code, &[(1, 22), (5, 17), (8, 8)]);
}

#[test]
#[ignore = "Backport PR 16b – multiple earlier faults and an unbraced handler"]
fn recovery_finds_a_broken_unbraced_handler_after_earlier_errors() {
    let code = r#"f <- function(level ...) {
  print(1 2)
}
summarise_tables <- function(tables) {
  out <- vapply(tables, function(t) {
    tryCatch(sum(t$value, na.rm = TRUE), error = function(e NA_real_)
  }, numeric(1))
  data.frame(file = names(out), total = unname(out))
}
"#;
    assert_fault_starts(code, &[(1, 15), (2, 9), (6, 58)]);
}

#[test]
fn recovery_drops_closed_enclosing_delimiters_around_a_handler() {
    let code = format!("{BROKEN_HANDLER}sizes <- vapply(tables, nrow, integer(1))\n");
    assert_fault_starts(&code, &[(3, 12)]);
}

#[test]
fn recovery_finds_the_hidden_call_fault_before_later_callbacks() {
    let code = r#"tables <- map(files, \(f) {
  tryCatch(read_one(f), error = function(e) {
    message("skipping ", f, ": ", conditionMessage(e)
    NULL
  })
})

tables <- compact(tables)
sizes <- map_int(tables, \(t) nrow(t))
combined <- reduce(tables, function(acc, t) {
  common <- intersect(names(acc), names(t))
  rbind(acc[common], t[common])
})
"#;
    assert_fault_starts(code, &[(3, 12)]);
}

#[test]
#[ignore = "Backport PR 12b – paired headers and later faults"]
fn recovery_confirms_a_body_fault_after_a_wrong_parameter_closer() {
    let code = "f <- function(x] {\n  print(round(x, 2)))\n}\n";
    assert_fault_starts(code, &[(1, 16), (2, 21)]);
}

#[test]
#[ignore = "Backport PR 12b – paired headers and later faults"]
fn recovery_skips_the_body_after_a_wrong_nested_parameter_closer() {
    let code = "f <- function(x, fun = function(y] { y }) {\n  lapply(x, function(z {\n    fun(z)\n  })\n}\n";
    assert_fault_starts(code, &[(1, 34), (2, 21)]);
}

#[test]
#[ignore = "Backport PR 12b – paired headers and later faults"]
fn recovery_marks_the_last_parameter_when_a_nested_error_hides_both_endpoints() {
    let code = "f <- function(\n    g = function(x] { x },\n    z = 2 {\n  g(z)\n}\n";
    assert_fault_starts(code, &[(2, 19), (3, 11)]);
}

#[test]
#[ignore = "Backport PR 12b – paired headers and later faults"]
fn recovery_skips_blank_lines_before_a_missing_comma() {
    let code = "f <- function(x {\n  list(\n    mean(x)\n\n    x\n    , na.rm = TRUE)\n}\n";
    assert_fault_starts(code, &[(1, 14), (3, 12)]);
}

#[test]
#[ignore = "Backport PR 12b – paired headers and later faults"]
fn recovery_finds_an_extra_closer_inside_a_map_callback() {
    let code = r#"summarise <- function(batches, prob = 0.95) {
  out <- purrr::map(batches, \(batch) {
    keep <- lapply(batch, function(xs {
      if (anyNA(xs)) {
        xs <- na.omit(xs)
      }
      quantile(xs, prob)
    })
    unlist(keep))
  })
  setNames(out, names(batches))
}
"#;
    assert_fault_starts(&code.replace('\n', "\r\n"), &[(3, 35), (9, 17)]);
}

#[test]
#[ignore = "Backport PR 12b – paired headers and later faults"]
fn recovery_ignores_a_balanced_call_on_a_continuation() {
    let code = "f <- function(x,\n  y = list() {\n  args <- c(list(file = x, sep = y,\n            names(x))\n  output <- do.call(f, args)\n  output\n}\n";
    assert_fault_starts(code, &[(2, 14), (3, 12)]);
}

#[test]
#[ignore = "Backport PR 12b – paired headers and later faults"]
fn recovery_ignores_a_quoted_paren_on_a_continuation() {
    let code = "f <- function(x,\n  y = list() {\n  args <- c(list(file = x, sep = y,\n            \"a(b\")\n  output <- do.call(f, args)\n  output\n}\n";
    assert_fault_starts(code, &[(2, 14), (3, 12)]);
}

#[test]
#[ignore = "Backport PR 12b – paired headers and later faults"]
fn recovery_keeps_later_if_errors_after_a_callback() {
    let code = "out <- lapply(xs, function(v {\n  y <- foo(v)\n  if (v) {\n    1\n  }\n  v\n})\nif isTRUE(z)) {\n  1\n}\n";
    assert_fault_starts(code, &[(1, 27), (8, 1), (8, 13)]);
}

#[test]
#[ignore = "Backport PR 12b – paired headers and later faults"]
fn recovery_keeps_later_if_errors_after_a_function() {
    let code = "f <- function(v {\n  y <- foo(v)\n  if (v) {\n    1\n  }\n  v\n}\nif isTRUE(z)) {\n  1\n}\n";
    assert_fault_starts(code, &[(1, 14), (8, 1), (8, 13)]);
}

#[test]
#[ignore = "Backport PR 12b – paired headers and later faults"]
fn recovery_keeps_if_errors_inside_a_later_function() {
    let code = "clean <- function(df, cols {\n  for (col in cols) {\n    df[[col]] <- trimws(df[[col]])\n  }\n  df\n}\n\nsummarise <- function(df) {\n  if nrow(df) == 0) {\n    return(NULL)\n  }\n  colMeans(df)\n}\n";
    assert_fault_starts(code, &[(1, 18), (9, 3), (9, 19)]);
}

#[test]
#[ignore = "Backport PR 13b – missing in with a second parser fault"]
fn recovery_keeps_a_later_for_error_after_a_function() {
    let code = "clean <- function(df, cols {\n  df[cols] <- lapply(df[cols], trimws)\n  df\n}\n\ntotal <- 0\nfor (i seq_along(xs)) {\n  total <- total + xs[[i]]\n}\n";
    assert_fault_starts(code, &[(1, 18), (7, 20)]);
}

#[test]
#[ignore = "Backport PR 12b – paired headers and later faults"]
fn recovery_keeps_a_missing_comma_in_the_first_of_two_functions() {
    let code = "f <- function(x, y {\n  z <- c(x y)\n  z\n}\n\ng <- function(a, b {\n  a + b\n}\n";
    assert_fault_starts(code, &[(1, 14), (2, 10), (6, 14)]);
}

#[test]
#[ignore = "Backport PR 12b – paired headers and later faults"]
fn recovery_keeps_a_missing_comma_in_the_second_of_two_functions() {
    let code = "f <- function(x, y {\n  z <- x + y\n  z\n}\n\ng <- function(a, b {\n  out <- c(a b)\n  out\n}\n";
    assert_fault_starts(code, &[(1, 14), (6, 14), (7, 12)]);
}

#[test]
fn recovery_skips_comments_after_a_default_equals() {
    let code = format!(
        "g0 <- function(a = # compute default\n  {{ 1 }}) {{ a }}\ng1 <- function(a = # compute default\n  {{ 1 }}) {{ a }}\nf <- function(x, y {HEADER_BODY}"
    );
    assert_fault_starts(&code, &[(5, 14)]);
}

#[test]
fn recovery_skips_comments_after_else_in_a_default() {
    let code = format!(
        "g0 <- function(a = if (TRUE) {{ 1 }} else # fallback\n  {{ 2 }}) {{ a }}\ng1 <- function(a = if (TRUE) {{ 1 }} else # fallback\n  {{ 2 }}) {{ a }}\nf <- function(x, y {HEADER_BODY}"
    );
    assert_fault_starts(&code, &[(5, 14)]);
}

#[test]
fn recovery_skips_multiple_braced_operands_in_defaults() {
    let code = format!(
        "g <- function(a, b = 1 + {{2}}, c = -{{3}}) {{\n  a\n}}\nh <- function(x, y {HEADER_BODY}"
    );
    assert_fault_starts(&code, &[(4, 14)]);
}

#[test]
#[ignore = "Backport PR 12b – paired headers and later faults"]
fn recovery_maps_a_body_fault_on_the_header_line() {
    let code = "f <- function(x, y { z <- foo(1 2)\n}\n";
    assert_fault_starts(code, &[(1, 14), (1, 31)]);
}

#[test]
fn recovery_finds_an_open_call_before_an_unrelated_else() {
    let code = "f <- function(x) {\n  d <- d |>\n    filter(z > 1 |>\n    arrange(z)\n  if (y) 3\n  else 4\n}\n";
    assert_fault_starts(code, &[(3, 11)]);
}

#[test]
fn recovery_retains_an_unclosed_call_around_a_wrapped_tail() {
    let code = "local({\n  f(y\n    print(a)\n    x)\n  if (x) 1\n  else 2\n}\n";
    assert_fault_starts(code, &[(4, 6), (7, 1)]);
}

#[test]
fn recovery_prefers_the_inner_mismatch_in_a_reactive() {
    let code = r#"server <- function(input, output, session) {
  selected <- reactive({
    req(input$group)
    dat <- records(]
    if (input$recent) dat |>
      filter(year >= input$start) |>
      arrange(desc(year))
    else if (input$sample) slice_head(dat, n = 20)
    else dat
  })
  output$view <- renderPlot({
    dat <- selected()
    p <- if (nrow(dat)) ggplot(dat, aes(day, value)) + # trend
      geom_point(alpha = 0.5) +
      geom_smooth(method = "lm")
    else ggplot()
    print(p)
  })
  observeEvent(input$reset, {
    updateSelectInput(session, "group", selected = "all")
  })
}
"#;
    assert_fault_starts(code, &[(4, 20)]);
    assert!(collect(code)[0].message.starts_with("Mismatched brackets"));
}

#[test]
fn recovery_skips_a_function_default_before_a_broken_header() {
    let code = r#"g <- function(a, FUN = function(v) { v + 1 }) {
  FUN(a)
}
h <- function(x, y {
  z <- 1
  if (is.null(x)) {
    return(NULL)
  }
  x
}
"#;
    assert_fault_starts(code, &[(4, 14)]);
}

#[test]
fn recovery_tries_the_separator_after_a_continuation() {
    let code = "f <- function(df) {\n  p <- ggplot(df aes(x)) +\n    geom_point()\n  if (a) p\n  else NULL\n  q <- (1 + )\n}\n";
    assert_fault_starts(code, &[(2, 15), (6, 5)]);
}

#[test]
fn recovery_reports_an_orphan_else_after_an_extra_closer() {
    assert_fault_starts("if (x) {\n  print(x)\n}}\nelse print(y)", &[(3, 2), (4, 1)]);
}

#[test]
fn recovery_preserves_block_context_for_else() {
    assert_fault_starts(
        "f <- function(x) {\n  y <- 1 + * 2\n  if (x) {\n    a <- 1\n  }\n  else {\n    a <- 2\n  }\n  a\n}",
        &[(2, 10)],
    );
    for (open, close) in [
        ("f <- function(x) {", "}"),
        ("local({", "})"),
        ("test_that(\"t\", {", "})"),
    ] {
        assert_fault_starts(
            &format!("{open}\n  sum(1 2)\n  if (x) {{ 1 }}\n  else {{ 2 }}\n{close}"),
            &[(2, 7)],
        );
    }
}

#[test]
fn recovery_does_not_separate_else_from_its_consequence() {
    for (open, close) in [("f <- function(x) {", "}"), ("test_that(\"t\", {", "})")] {
        for gap in ["\n", "\n  # comment\n\n"] {
            assert_fault_starts(
                &format!(
                    "{open}\n  if (x) {{\n    c(1, 2 3)\n    a <- 1\n  }}{gap}  else {{ 2 }}\n{close}"
                ),
                &[(3, 10)],
            );
            assert_fault_starts(
                &format!("{open}\n  if (x) y <- 1 + * 2{gap}  else z <- 3\n{close}"),
                &[(2, 17)],
            );
        }
    }
}

#[test]
fn recovery_keeps_the_if_header_with_a_braceless_consequence() {
    for comment in ["", " # body"] {
        assert_fault_starts(
            &format!("f <- function(x) {{\n  y <- * if (x){comment}\n    1\n  else 2\n}}"),
            &[(2, 8)],
        );
    }
}

#[test]
fn missing_quote_does_not_blame_a_later_string() {
    let code = r#"f <- function(data) {
  replacement <- "version="
  pattern <- paste0("^, replacement, ".*")
  keep <- data$name %in%
    names &
    data$repository != "local"
  keep
}
"#;
    assert_fault_starts(code, &[(3, 20)]);
}

#[test]
fn stray_quote_does_not_blame_a_later_string() {
    let code = r#"{
  print("hi"")
  "a;b"
}
"#;
    assert_fault_starts(code, &[(2, 8)]);
}

#[test]
fn missing_quote_in_nested_calls_keeps_one_fault() {
    let code = r#"{
  if (x) stop(paste(y, : distribution not found"))
  "a"
}
"#;
    assert_fault_starts(code, &[(2, 14)]);
}

#[test]
fn missing_opening_quote_does_not_report_string_contents_as_code() {
    let code = r#"f <- function() {
  message(Reading file (please wait)")
  x <- read.csv("data.csv")
}
"#;
    assert_fault_starts(code, &[(2, 37)]);
}

#[test]
fn missing_opening_quote_can_expose_an_apparent_missing_comma() {
    let code = r#"f <- function() {
  message(c('a' 'b'), '.csv'")
  message("ok")
}
"#;
    assert_fault_starts(code, &[(2, 29)]);
    assert_fault_starts(&code.replace("message(c(", "message(\"c("), &[]);
}

#[test]
fn missing_quote_before_multiline_sql_does_not_blame_a_later_comparison() {
    let code = r#"f <- function(con, data) {
  pattern <- paste0("^, x, ".*")
  query <- "SELECT name
    FROM packages"
  keep <- data$name != "local"
  keep
}
"#;
    assert_fault_starts(code, &[(2, 20)]);
}

#[test]
fn stray_quote_does_not_blame_a_multiline_glue_string() {
    let code = r#"g <- function(x) {
  message("done"")
  glue::glue("Hello {x},
    welcome back.")
}
"#;
    assert_fault_starts(code, &[(2, 10)]);
}

#[test]
fn stray_quote_does_not_blame_a_multiline_query() {
    let code = r#"f <- function() {
  print("hi"")
  query <- "SELECT name
FROM users"
}
"#;
    assert_fault_starts(code, &[(2, 8)]);
}

#[test]
fn missing_comma_in_a_nested_call_is_reported_after_fixing_the_quote() {
    let code = r#"f <- function() {
  x <- paste0(c("a" "b"), ".csv"")
  message("ok")
}
"#;
    assert_fault_starts(code, &[(2, 33)]);
    assert_fault_starts(&code.replace("\"\"", "\""), &[(2, 17)]);
}

#[test]
fn broken_call_keeps_a_later_unclosed_string() {
    for (body, faults) in [
        ("c(1 2)", [(2, 10), (3, 8)]),
        ("c(1 2, \"first\nsecond\")", [(2, 12), (4, 8)]),
        ("c(1 2) # a \" in a comment", [(2, 10), (3, 8)]),
        (
            "c(1 2)\n  sql <- \"SELECT name\nFROM users\"",
            [(2, 10), (5, 8)],
        ),
        (
            "c(1 2)\n  sql <- r\"(SELECT \"id\"\nFROM users)\"",
            [(2, 10), (5, 8)],
        ),
    ] {
        let code = format!("f <- function() {{\n  x <- {body}\n  y <- \"abc\n}}\n");
        assert_fault_starts(&code, &faults);
    }
}

#[test]
fn recovery_distinguishes_an_unclosed_string_from_a_comment_hiding_a_brace() {
    assert_fault_rows(
        "f <- function() {\n  x <- list(if (a {1}), 2)\n  x <- 1; y <- \"unterminated # }\n}\n",
        &[2, 3],
    );
}

#[test]
#[ignore = "Backport PR 16b – the clean condition repair leaves no outer brace error"]
fn recovery_does_not_report_else_after_a_stranded_block_closer() {
    assert_fault_starts(
        "f <- function(x) {\n  if (x) {\n    if (!x\n      y <- 2\n    y\n  }\n  else NULL\n}\n",
        &[(1, 18), (3, 8)],
    );
}

#[test]
fn recovery_shifts_both_endpoints_inside_a_synthetic_block() {
    let code =
        "f <- function(x) {\r\n  y <- 1 + * 2; z <- f(\"😀\" 2)\r\n  if (x) 1\r\n  else 2\r\n}\r\n";
    assert_fault_starts(code, &[(2, 10), (2, 24)]);
    let range = collect(code)[1].range;
    assert_eq!((range.end.line, range.end.character), (1, 27));
}

#[test]
fn recovery_keeps_an_earlier_fault_before_an_unclosed_call() {
    for (gap, row) in [("", 2), ("print(z)\n", 3)] {
        assert_fault_rows(
            &format!("x <- list(if (a {{1}}), 2)\n{gap}mean(x\n"),
            &[1, row],
        );
    }
}

#[test]
fn recovery_restarts_after_a_second_fault() {
    for (last, expected) in [
        ("1", &[(1, 8), (3, 9)][..]),
        (
            "ifelse(x > 0.5, \"hi\", \"lo\")",
            &[(1, 8), (3, 4), (3, 9), (3, 23)][..],
        ),
    ] {
        assert_fault_starts(
            &format!(
                "v <- 1 + * 2\nlst <- list(a = 1)\nlst[[\"d\"]  <- lst$a * 2\nx <- seq(0, 1, by = 0.1); y <- x^2; z <- cumsum(y)\nw <- {last}\n"
            ),
            expected,
        );
    }
}

#[test]
fn recovery_does_not_close_a_previous_subset_with_an_extraction_closer() {
    assert_fault_starts("x <- df[1\ny <- x[[1]\n", &[(1, 8), (2, 10)]);
}

#[test]
fn recovery_anchors_an_invalid_closer_before_a_valid_call() {
    assert_fault_starts("x <- (1 + )\nprint(z)\nprint(y)\n", &[(1, 11)]);
}

#[test]
fn diagnostics_after_a_fault_match_the_standalone_tail() {
    for fault in [
        "x <- list(if (a {1}), 2)",
        "x <- f(1",
        "x <- f(a = 1 b = 2)",
        "x <- 1 + * 2",
    ] {
        for first in [
            "L <- list()",
            "i <- integer(3)",
            "library(dplyr)",
            "n <- 10",
            "print(x)",
            "x <- f()",
        ] {
            for second in [
                "L[[1]] <- x",
                "i[1] <- 1L",
                "?filter",
                "??ggplot",
                "(1:n)^2",
                "1L:10L",
                "{ x <- 2; x }",
                "x <- 1 + * 2",
                "f(x y)",
                "x <-",
                "x <- 1 2",
                "x <- 1 < y < 2",
                "x <- \"😀\"; f(a b)",
            ] {
                for eol in ["\n", "\r\n"] {
                    for last in ["", "print(y)"] {
                        let tail = format!("{first}; {second}{eol}{last}");
                        let code = format!("{fault}{eol}{tail}");
                        let mut actual = collect(&code);
                        assert!(actual.iter().any(|d| d.range.start.line == 0), "{code}");
                        actual.retain(|d| d.range.start.line > 0);
                        for d in &mut actual {
                            d.range.start.line -= 1;
                            d.range.end.line -= 1;
                        }
                        assert_eq!(actual, collect(&tail), "{code}");
                    }
                }
            }
        }
    }
}

#[test]
fn separator_after_an_astral_string_shifts_both_endpoints() {
    let prefix = "x <- list(if (a {\"😀;\"}), 2);";
    let tail = " y <- f(1 2)\r\n";
    let mut expected = collect(tail);
    assert_eq!(expected.len(), 1);
    expected[0].range.start.character += crate::utf16::utf16_len(prefix);
    expected[0].range.end.character += crate::utf16::utf16_len(prefix);
    let actual = collect(&format!("{prefix}{tail}"));
    assert_eq!(actual[1..], expected);
}

#[test]
fn missing_commas_before_a_separator_survive_an_earlier_fault() {
    let fault = "x <- list(if (a {1}), 2)";
    for tail in [
        "on.exit(close(con) add = TRUE);",
        "x <- list(a = 1 b = 2); x",
        "df <- data.frame(x = 1 y = 2); df",
        "p <- ggplot(df, aes(x = a y = b)); p",
        "s <- switch(type, a = 1 b = 2); s",
    ] {
        let code = format!("{fault}\n{tail}\n");
        assert!(
            collect(&code).iter().any(|d| d.range.start.line == 1),
            "{code}"
        );
    }
    assert_eq!(collect(&format!("{fault}; y <- 1")).len(), 1);
}

/// A tail must leave the condition's own diagnostic in place. Its column
/// comes from the isolated condition, since recovery can anchor it at
/// different tokens. Check the independent faults and reject extra reports.
#[test]
fn semicolon_separated_statements_after_a_broken_condition() {
    let condition = "x <- list(if (a {1}), 2)";
    let isolated = collect(condition);
    assert_eq!(isolated.len(), 1);
    assert_eq!(isolated[0].range.start.line, 0);
    let check = |code: &str, expected_rows: &[u32]| {
        let diags = collect(code);
        let mut rows: Vec<_> = diags.iter().map(|d| d.range.start.line + 1).collect();
        rows.sort_unstable();
        assert_eq!(rows, expected_rows, "{code}\n{diags:?}");
        let (line, indent) = code
            .lines()
            .enumerate()
            .find_map(|(line, text)| text.find(condition).map(|indent| (line, indent)))
            .unwrap();
        let mut start = isolated[0].range.start;
        start.line += line as u32;
        start.character += indent as u32;
        assert!(
            diags.iter().any(|d| d.range.start == start),
            "{code}\n{diags:?}"
        );
    };
    // R rejects these tails, but Raven may accept them. Recovery must
    // preserve whatever the standalone parse reports, including ranges.
    for tail in [
        "q <- f(); y <- a$",
        "q <- a + b; y <- pkg::",
        "q <- f(); y <- df$TRUE",
        "q <- f(); y <- x@break",
        "q <- 1;; r <- 2",
        "q <- 1; y <- in; r <- 2",
        "q <- f(); x$",
        "q <- f(); x@",
        "q <- f(); x$1",
        "q <- f(); x$$a",
        "q <- f(); x$a$",
        "q <- f(); x$(a)",
        "q <- f(); x$ + 1",
    ] {
        let tail = format!("{tail}\n");
        let code = format!("{condition}\n{tail}");
        let (head, actual): (Vec<_>, Vec<_>) = collect(&code)
            .into_iter()
            .partition(|d| d.range.start.line == 0);
        assert_eq!(head.len(), 1, "{code}");
        assert_eq!(head[0].range.start, isolated[0].range.start, "{code}");
        let mut expected = collect(&tail);
        for d in &mut expected {
            d.range.start.line += 1;
            d.range.end.line += 1;
        }
        assert_eq!(actual, expected, "{code}");
    }
    // The extra closer can change where recovery anchors the condition.
    assert_fault_rows(&format!("{condition}\nq <- f(x)); y <- 2\n"), &[1, 2]);
    let cases: &[(&str, &[u32])] = &[
        ("z <- 1\n{ x <- 1; y <- 2 }", &[1]),
        ("z <- 1\nfor (i in 1:3) { s <- s + i }; print(s)", &[1]),
        (
            "z <- 1\nif (a) print(x) else print(y); x[is.na(x)] <- 0; print(x)",
            &[1],
        ),
        ("??ggplot", &[1]),
        ("f(); i$L <- 2", &[1]),
        ("k <- g(); L[1]", &[1]),
        ("q <- f(); y <- df[i, j]", &[1]),
        ("x <- 1; y <- \"unterminated", &[1, 2]),
        ("f <- function(x, y = 2 z) x; f(1)", &[1, 2]),
        ("x <- f(); y <- g(); z <- 1 2", &[1, 2]),
        ("library(dplyr); d$x <- a b", &[1, 2]),
        ("n <- 10; i <- 0", &[1]),
        ("f(); i", &[1]),
        ("f(); i <- i + 1", &[1]),
        ("s <- 0; i <- 1", &[1]),
        ("i <- 0; L <- list()", &[1]),
        ("x <- f(); i$a <- 1", &[1]),
        ("k <- g(); L <- list()", &[1]),
        ("x <- 1; i[1] <- 2", &[1]),
        ("for (i in 1:3) f(i); i", &[1]),
        ("for (j in 1:3) f(j); i <- 0", &[1]),
        ("q <- f(); y <- g(); i", &[1]),
        ("res <- f(); res; i", &[1]),
        ("while (c) { x }; i", &[1]),
        ("repeat { break }; i", &[1]),
        ("while (c) { x }; L", &[1]),
        ("q <- f(x); (y <- 2)", &[1]),
        ("q <- f(x); { a; b }", &[1]),
        ("q <- 1; { a; b }", &[1]),
        ("x <- 1; (y <- 2)", &[1]),
        ("n <- nrow(df); (n)", &[1]),
        ("print(x); (x)", &[1]),
        ("print(1); (function() 1)()", &[1]),
        ("x <- 5; -x", &[1]),
        ("a <- 1; +a", &[1]),
        ("z <- c(1, 2); -z[1]", &[1]),
        ("x <- 1; ~ x", &[1]),
        ("x <- 1; y <- 2; (z)", &[1]),
        ("1 -> a; 2 -> b", &[1]),
        ("while (i < 3) i <- i + 1; i", &[1]),
        (
            "z <- 1\nif (a) print(x) else print(y); d$x <- 1; print(d$x)",
            &[1],
        ),
        ("n <- 10; y <- rnorm(n)\nprint(y)", &[1]),
        ("n <- 10; y <- rnorm(n) # done\nprint(y)", &[1]),
        ("n <- 10; y <- rnorm(n)\r\nprint(y)", &[1]),
        ("n <- 10; y <- rnorm(n) # done\r\nprint(y)", &[1]),
        ("x <- f(); x$a, y", &[1, 2]),
        ("q <- f(); d$x <- 1, d$y <- 2", &[1, 2]),
        ("x <- 1, y <- 2", &[1, 2]),
        ("x <- 1; y <- 2,", &[1, 2]),
        ("x <- 1; y <- f(),", &[1, 2]),
        ("q <- f(); x$a::b", &[1, 2]),
        ("d <- read.csv(p); d$x <- NULL", &[1]),
        ("print(x); x$y <- 1", &[1]),
        ("fit <- lm(y ~ x); fit$coefficients", &[1]),
        ("p <- f(); p$a$b", &[1]),
        ("x <- f(); y@z", &[1]),
        ("q <- f(); x$a + 1", &[1]),
        ("q <- f(); x$a(1)", &[1]),
        ("q <- f(); x$a; y", &[1]),
        ("res <- f(x); res$value <- 1", &[1]),
        ("x <- y$b; y$a <- 2", &[1]),
        ("x <- \"s\"; y$a <- 2", &[1]),
        ("obj <- new_obj(); obj@slot <- 1", &[1]),
        ("q <- f(); x$\"a\"", &[1]),
        ("q <- f(); x$`for` <- 1", &[1]),
        ("x <- f(); y <- g(); z <- h();", &[1]),
        ("x <- f(); y <- g(); z <- h()", &[1]),
        ("q <- f(); r <- 1; s <- 2", &[1]),
        ("q <- f(); y <- x <<- 3", &[1]),
        ("q <- a + b; r <- f(); s <- g()", &[1]),
        ("q <- a + b; y <- a +", &[1, 2]),
        ("q <- f(); y <- a b", &[1, 2]),
        ("q <- a + b; y <- function(x)", &[1, 2]),
        ("q <- a + b; y <- if (x)", &[1, 2]),
        ("q <- a + b; y <- if (x) 1 else", &[1, 2]),
        ("q <- a + b; y <- repeat", &[1, 2]),
        ("q <- a + b; y <- (a + )", &[1, 2]),
        ("r <- 2; q <- a +", &[1, 2]),
        ("r <- 2; q <- ", &[1, 2]),
        ("q <- a + b; r <- 2", &[1]),
        ("q <- a + 1; r <- 2", &[1]),
        ("q <- a %in% b; r <- 2", &[1]),
        ("m <- y ~ x; r <- 2", &[1]),
        ("q <- function(x) x + 1; r <- 2", &[1]),
        ("y <- x; q <- f(1)", &[1]),
        ("n <- n + 1; print(n)", &[1]),
        ("1 -> q; r <- 2", &[1]),
        ("q <- 0x10; r <- 2", &[1]),
        ("q <- 0x1.fp-3; r <- 2", &[1]),
        ("q <- 1; y <- ;", &[1, 2]),
        ("q <- ;", &[1, 2]),
        ("q <- 1 +;", &[1, 2]),
        ("q <- 1; y <- x +; # hi", &[1, 2]),
        ("q <- -;", &[1, 2]),
        ("q <- !;", &[1, 2]),
        ("q <- a |> ;", &[1, 2]),
        ("q <- f(); y <- df$if", &[1, 2]),
        ("q <- f(); y <- x@for", &[1, 2]),
        ("q <- f(); y <- pkg::if", &[1, 2]),
        ("q <- f(); y <- else", &[1, 2]),
        ("q <- f(); y <- pkg::if()", &[1, 2]),
        ("q <- f(); y <- df$else", &[1, 2]),
        ("q <- a + b; r <- df$`else`", &[1]),
        ("q <- 1; r <- 2", &[1]),
        ("q <- 1; r <- 2\ns <- 3; t <- 4", &[1]),
        ("q <- 1; y <- x + * 2", &[1, 2]),
        ("q <- ; r <- 2", &[1, 2]),
        ("q <- 1 +; r <- 2", &[1, 2]),
        ("y <- ; q <- 1", &[1, 2]),
        ("y <- x == ; q <- 1", &[1, 2]),
        ("y <- x +; q <- 1", &[1, 2]),
        ("y <- x * ; q <- 1", &[1, 2]),
        ("q <- 1; y <- x * * 2; r <- 2", &[1, 2]),
        ("q <- 1; y <- function; r <- 2", &[1, 2]),
        ("y <- else; r <- 2", &[1, 2]),
        ("q <- f(); r <- 2", &[1]),
        ("q <- \"a\"; r <- 2", &[1]),
        ("q <- TRUE; r <- 2", &[1]),
        ("q <- FALSE; r <- 2", &[1]),
        ("q <- NULL; r <- 2", &[1]),
        ("q <- NA; r <- 2", &[1]),
        ("q <- foo; r <- 2", &[1]),
        ("x <- f(1); y <- g(2)", &[1]),
        ("x <- f(1); y <- g(2;3)", &[1, 2]),
        ("x <- f(1) +; y <- g(2)", &[1, 2]),
        ("q <- 1; y <- ; r <- 2", &[1, 2]),
        ("q <- 1; y <- bad +; r <- 2", &[1, 2]),
        ("library(a); library(b)", &[1]),
        ("f <- function(x) x; y", &[1]),
        ("q <- f(); y <- x + * 2", &[1, 2]),
    ];
    for &(tail, rows) in cases {
        let eol = if tail.contains('\r') { "\r\n" } else { "\n" };
        check(&format!("{condition}{eol}{tail}{eol}"), rows);
    }
    // The stray subscript can produce a second report on its closing
    // bracket even in isolation. Recovery must not add any more.
    for (tail, row) in [("x <- 1; y <- [1]", 2), ("z <- 1\nx <- 1; y <- [1]", 3)] {
        let code = format!("{condition}\n{tail}\n");
        let count = collect(&code).len();
        assert!((2..=1 + collect(tail).len()).contains(&count), "{code}");
        if count == 2 {
            check(&code, &[1, row]);
        } else {
            check(&code, &[1, row, row]);
        }
    }
    check(&format!("{condition}\nq <- f(); x$a b\n"), &[1, 2]);
    check(&format!("{condition}\r\nq <- 1 +; # c\r\n"), &[1, 2]);
    for (head, end) in [
        ("f <- function() {", "}"),
        ("local({", "})"),
        ("test_that(\"t\", {", "})"),
    ] {
        for tail in ["; r <- 2", "q <- 1; ; r <- 2", "q <- a; ;"] {
            let code = format!("{head}\n  {condition}\n  {tail}\n{end}\n");
            check(&code, &[2]);
        }
        let code = format!("{head}\n  {condition}\n  q <- 1; r <- f(1 2)\n{end}\n");
        check(&code, &[2, 3]);
        let code = format!("{head}\n  {condition}\n  q <- f(); g(2;3)\n{end}\n");
        check(&code, &[2, 3]);
        let code = format!("{head}\n  {condition}\n  q <- 1; y <- ;\n{end}\n");
        check(&code, &[2, 3]);
    }
    let commented = format!(
        "f <- function() {{\n  {condition}\n  d <- read.csv(p); d$x <- mean(x y) # missing comma }}\n"
    );
    assert_fault_rows(&commented, &[1, 2, 3]);
    for tail in [
        "x <- f(); d$x <- c(a 2)",
        "x <- f(); d$x <- c(1 z)",
        "d <- read.csv(p); d$x <- mean(x y)",
        "d <- read.csv(p); d$x <- sum(x, y z)",
        "d <- read.csv(p); d$x <- x[, i j]",
        "x <- f(); x$a, y",
        "x <- 1, y <- 2",
        "q <- f(); d$x <- 1, d$y <- 2",
        "x <- 1; y <- 2,",
        "x <- 1; y <- f(),",
        "d <- read.csv(p); d$x <- c(1, 2 3)",
        "d <- read.csv(p); d$x <- df[i j]",
        "library(dplyr); d$x <- a b",
        "x <- f(); y <- g(); z <- 1 2",
        "q <- f(); d$x$y <- 1 2",
    ] {
        let code = format!("f <- function() {{\n  {condition}\n  {tail}\n}}\n");
        check(&code, &[2, 3]);
    }
    let body = format!("f <- function() {{\n  {condition}\n  y <- x * ; q <- 1\n}}\n");
    check(&body, &[2, 3]);
}

/// A call missing its commas in one function, an operator typo in the
/// next, parsed whole, and a broken condition at the top level make the
/// file one ERROR whose brackets pair up. The typo pairs its own
/// brackets, like the ERRORs recovery leaves below a fault, but is in a
/// block opened after the first fault, so it is reported.
#[test]
#[ignore = "Backport PR 15b – independent parser faults need multiple edits and a wider scan for statement-level operators"]
fn typo_in_a_function_after_a_broken_one_is_reported() {
    let code = r#"# Function definitions and calls

add <- function(a, b) {
    x <- list(a = 1
     b = 2
     c = 3)
    a + b
}

multiply <- function(x, y) {
    a <- 1 + * 2
    x * y
}

# Function calls
result1 <- add(1, 2)
x <- list(if (a {1}), 2)
result2 <- add(3, 4)
result3 <- multiply(5, 6)
"#;
    let diags = collect(code);
    let found: Vec<_> = diags.iter().map(|d| (d.range, &d.message)).collect();
    let rows: Vec<u32> = diags.iter().map(|d| d.range.start.line).collect();
    for row in [3, 10, 16] {
        assert!(rows.contains(&row), "row {row}:\n{code}\n{found:?}");
    }
    assert_eq!(diags.len(), 3, "{code}\n{found:?}");
}

/// Recovery closes the first function with a MISSING brace after the
/// second function. Its operator typo must not hide the missing commas.
#[test]
#[ignore = "Backport PR 15b – independent parser faults need multiple edits and a wider scan for statement-level operators"]
fn typo_in_the_next_function_does_not_hide_missing_commas() {
    for (code, expected) in [
        (
            "f <- function() {\n  list(a = 1\n       b = 2\n       c = 3)\n}\n\ng <- function(x) {\n  x + * 2\n}\n",
            [1, 7],
        ),
        (
            "f <- function() {\n  x <- list(a = 1\n   b = 2\n   c = 3)\n}\ng <- function() {\n  a <- 1 + * 2\n}\n",
            [1, 6],
        ),
    ] {
        let diags = collect(code);
        let mut rows: Vec<_> = diags.iter().map(|d| d.range.start.line).collect();
        rows.sort_unstable();
        assert_eq!(rows, expected, "{code}\n{diags:?}");
    }
}

/// Report each fault beside a broken condition on its own line. The
/// recovered tree can group several faults under one error node.
#[test]
#[ignore = "Backport PR 15b – independent parser faults need multiple edits and a wider scan for statement-level operators"]
fn faults_beside_a_broken_condition_are_reported_on_their_own_lines() {
    let cases: [(&str, &[u32]); 4] = [
        // An operator typo below the condition at the top level.
        ("x <- list(if (a {1}), 2)\ny <- x + * 2\nq <- 1\n", &[0, 1]),
        // A typo above the condition in a function, then valid lines.
        (
            "f <- function() {\n  v <- sqrt(x + * 2)\n  x <- list(if (a {1}), 2)\n  q <- 1\n  r <- 2\n  plot(q, r)\n}\n",
            &[1, 2],
        ),
        // In `local({`: a condition missing its `)`, an extra `)` the
        // `if` takes as its own, and a call missing its commas. The
        // extra `)` goes unreported, as with tree-sitter 0.26.
        (
            "local({\n  s0 <- 0\n  if (n > 1 {\n    m <- 2\n  }\n  q <- 1\n  k <- h(1, 2))\n  print(q)\n  x <- list(a = 1\n    b = 2\n    c = 3)\n  r <- c(1, 2)\n})\ntail_ok <- 1\n",
            &[2, 8],
        ),
        // A call missing its commas, then an operator typo, in a
        // function.
        (
            "f <- function() {\n  x <- list(a = 1\n   b = 2\n   c = 3)\n  a <- 1 + * 2\n}\n",
            &[1, 4],
        ),
    ];
    for (code, expected) in cases {
        let diags = collect(code);
        let found: Vec<_> = diags.iter().map(|d| (d.range, &d.message)).collect();
        let rows: Vec<u32> = diags.iter().map(|d| d.range.start.line).collect();
        assert_eq!(rows, expected, "{code}\n{found:?}");
        for diag in &diags {
            assert_eq!(
                diag.message, "R code could not be parsed here",
                "{code}\n{found:?}"
            );
        }
    }
}

/// When a call or subset above `dev.off()` or `print(x)` lacks a closer,
/// the final brace still closes the function. Blame the broken line.
#[test]
fn missing_closer_above_a_call_and_block_closer_is_reported_on_its_line() {
    let opens = [
        "df[[\"name\"]",
        "df[\"name\"",
        "g(df",
        "g(df[1]",
        "df[[\"a\"]][[\"b\"]",
        "h(g(df)",
    ];
    let tails = [
        "  print(x)\n  dev.off()\n}\n",
        "  dev.off()\n  print(x)\n}\n",
        "  dev.off()\n}\n",
        "  print(x)\n}\n",
    ];
    for open in opens {
        for tail in tails {
            let code = format!("f <- function(df) {{\n  x <- {open}\n{tail}");
            let diags = collect(&code);
            let found: Vec<_> = diags.iter().map(|d| (d.range, &d.message)).collect();
            assert!(!diags.is_empty(), "{code}");
            for diag in &diags {
                assert_eq!(diag.range.start.line, 1, "{code}\n{found:?}");
                assert!(!diag.message.contains("`{`"), "{code}\n{found:?}");
            }
        }
    }
}

#[test]
fn statement_separators_inside_literals_and_operators_do_not_split_the_tail() {
    for value in [
        r#""x; } #""#,
        r#"r"---(x"; } #)---""#,
        "`x; } #`",
        "x %; } #% y",
    ] {
        let code = format!("x <- 1 + * 2\nv <- {value} # ; }}\na b\n");
        assert_fault_starts(&code, &[(1, 8), (3, 3)]);
    }
}

#[test]
fn an_open_call_in_a_handler_does_not_hide_the_outer_call() {
    let code = "answer <- tryCatch({
  build_queue(ls())
}, error = function(e) {
  log_result(conditionMessage(e)
  NULL
}
";
    assert_fault_starts(code, &[(1, 19), (4, 13)]);
}

#[test]
fn recovery_keeps_the_operand_before_an_inline_else() {
    for op in ["+", "<-", "|>", "~", "%op%"] {
        let rhs = if op == "|>" { "g()" } else { "3" };
        assert_fault_rows(&format!("if (ok) f(1 2) {op}\n {rhs} else 4"), &[1]);
    }
    assert_fault_rows("if (ok) f(1 2) + # sum\n # continued\n\n 3 else 4", &[1]);
}

#[test]
fn recovery_keeps_the_consequence_after_a_broken_if_header() {
    assert_fault_rows("if (f(1 2))\n 3 else 4", &[1]);
    assert_fault_rows("{ if (f(1 2))\n 3 else 4 }", &[1]);
}

#[test]
fn recovery_resumes_after_a_broken_if_condition() {
    for body in ["3 else 4", "3"] {
        assert_fault_starts(&format!("if (f(1 2))\n {body}\na b"), &[(1, 7), (3, 3)]);
    }
}

#[test]
fn recovery_keeps_comments_between_if_and_its_condition() {
    assert_fault_rows("if # comment\n (f(1 2))\n 3 else 4", &[2]);
}

#[test]
fn recovery_keeps_line_final_keywords_with_their_operands() {
    for (head, body) in [
        ("3 else if", "(ok) 4 else 5"),
        ("if (ok) 1 else", "2 else 3"),
        ("while", "(ok) 1 else 2"),
        ("for", "(x in xs) 1 else 2"),
        ("function", "(x) x else 2"),
        ("repeat", "break else 2"),
        ("\\", "(x) x else 2"),
    ] {
        for comment in [" # hi", ""] {
            assert_fault_starts(
                &format!("if (f(1 2))\n {head}{comment}\n {body}"),
                &[(1, 7)],
            );
        }
    }
}

#[test]
fn recovery_keeps_line_final_headers_with_their_bodies() {
    for header in [
        "function(x)",
        "\\(x)",
        "while (ok)",
        "for (x in xs)",
        "if (ok)",
    ] {
        for comment in ["", " # body follows"] {
            for eol in ["\n", "\r\n"] {
                let code = format!("if (f(1 2)){eol} {header}{comment}{eol} x else 2");
                assert_fault_starts(&code, &[(1, 7)]);
            }
        }
    }
}

#[test]
fn recovery_resumes_after_a_line_initial_else() {
    for eol in ["\n", "\r\n"] {
        let code = "{ if # hi\n (f(1 2))\n 3\n else 4\na b }".replace('\n', eol);
        assert_fault_starts(&code, &[(2, 5), (5, 3)]);
    }
}

#[test]
fn recovery_skips_semicolons_inside_backslash_infix_operators() {
    assert_fault_starts("f(1 %\\;% 2)\n1 %\\;% 2", &[(1, 2)]);
}

#[test]
fn recovery_reports_a_pair_after_a_cut_whatever_follows() {
    // The statement after `;` reports what it would alone, whether the rest
    // of the file parses or has another fault.
    for rest in ["", "\nk <- 1", "\nc d", "\nf(3 4)"] {
        let mut expected = vec![(1, 3), (1, 11)];
        if rest == "\nc d" || rest == "\nf(3 4)" {
            expected.push((2, 3));
        }
        assert_fault_starts(&format!("f(1 2); a b{rest}"), &expected);
    }
}

#[test]
fn recovery_checks_juxtaposition_between_parser_faults() {
    assert_fault_starts("f(1 2)\na b\nf(3 4)", &[(1, 3), (2, 3), (3, 3)]);
}

#[test]
fn recovery_does_not_amplify_a_backslash_infix_grammar_error() {
    for op in [r"%\%", r"%\\%"] {
        assert_fault_rows(&format!("f(1 {op} 2)\n1 {op} 2"), &[1]);
    }
}

#[test]
fn recovery_resumes_after_a_faulty_block() {
    // A comment may follow the closer on its line.
    for closer in ["}", "} # note", "}  #"] {
        assert_fault_starts(
            &format!("f <- function() {{\n  x <- 1 + * 2\n{closer}\ny <- 1 z <- 2\n"),
            &[(2, 10), (4, 8)],
        );
    }
}

#[test]
fn recovery_reads_a_raw_string_after_a_leading_bom() {
    // The parser skips a leading BOM, so the raw string right after it must
    // hide its quote from the recovery scan, as it does without one.
    let code = "r\"(a\"\n)\"\nf(1 2)\na b\n";
    assert_fault_starts(code, &[(3, 3), (4, 3)]);
    assert_fault_starts(&format!("\u{feff}{code}"), &[(3, 3), (4, 3)]);
}

#[test]
fn recovery_confirms_a_missing_default_operand() {
    for header in ["function(x, y = )", "\\(x, y = 1 + )"] {
        assert_fault_rows(&format!("f <- {header} {{\n  x\n}}\n"), &[1]);
    }
}

#[test]
fn recovery_confirms_a_missing_formal_separator() {
    assert_fault_starts("f <- function(x\n  y = 2) { x + y }\n", &[(1, 16)]);
}

#[test]
#[ignore = "Backport PR 12b – paired headers and later faults"]
fn recovery_keeps_independent_faults_between_a_header_and_an_unclosed_call() {
    for (statement, column) in [("x <- 1 y <- 2", 10), ("z <- 0x", 8)] {
        let code = format!(
            "f <- function(x {{\n  q <- foo(x y)\n  {statement}\n}}\nif (x) {{\n  mean(x\n}}\n"
        );
        assert_fault_starts(&code, &[(1, 14), (2, 12), (3, column), (6, 7)]);
    }
}

#[test]
fn recovery_reports_the_missing_parameter_closer_in_a_one_line_function() {
    let code = "f <- function(x { print(x) }";
    assert_fault_starts(code, &[(1, 14)]);
    assert_eq!(
        collect(code)[0].message,
        "Unclosed `(`: missing matching `)`"
    );
}

#[test]
fn recovery_reports_the_wrong_parameter_closer_in_a_one_line_function() {
    let code = "f <- function(x] { x }";
    assert_fault_starts(code, &[(1, 16)]);
    assert_eq!(
        collect(code)[0].message,
        "Mismatched brackets: `(` opened here; close with `)` not `]`."
    );
}

#[test]
fn recovery_marks_a_body_brace_on_its_own_line() {
    let code = "f <- function(x,\n  y = 1\n{\n  z <- 1\n  print(z)\n  x\n}\n";
    for eol in ["\n", "\r\n"] {
        let source = code.replace('\n', eol);
        assert_fault_starts(&source, &[(3, 1)]);
        assert_eq!(collect(&source)[0].message, "Missing )");
    }
}

#[test]
#[ignore = "Backport PR 12b – paired headers and later faults"]
fn recovery_confirms_a_missing_default_and_a_body_comma() {
    let code = "f <- function(x, y = 1 + ) {\n  print(x)\n  q <- foo(x y)\n}\n";
    assert_fault_starts(code, &[(1, 26), (3, 12)]);
    assert_eq!(collect(code)[0].message, "Missing default expression");
}

#[test]
#[ignore = "Backport PR 12b – paired headers and later faults"]
fn recovery_keeps_a_mismatch_before_a_broken_header() {
    let code = "a <- foo(x]\nf <- function(x {\n  print(x)\n}\n";
    assert_fault_starts(code, &[(1, 11), (2, 14)]);
    assert!(
        collect(code)
            .iter()
            .any(|d| d.message == "Mismatched brackets: `(` opened here; close with `)` not `]`.")
    );
}

#[test]
fn recovery_does_not_join_independently_reported_delimiters_with_a_comma() {
    for (first, second, closer) in [
        ("mean(x", "print(x))", 11),
        ("x[1", "q <- x[2]]", 12),
        ("x[[1", "y <- z]]", 9),
    ] {
        for gap in ["", "\n", "  # comment\n"] {
            let code = format!("f <- function(x {{\n  {first}\n{gap}  {second}\n}}\nprint(x)\n");
            let row = if gap.is_empty() { 3 } else { 4 };
            assert!(collect(&code).iter().any(|d| d.range.start.line + 1 == row
                && d.range.start.character + 1 == closer), "{code}");
        }
    }
}

#[test]
fn recovery_keeps_a_body_error_after_an_incomplete_default() {
    let code = "f <- function(x, y = 1 + ) {\n  x <- 1 y <- 2\n  q <- foo(x y)\n}\nif (x) {\n  mean(x\n}\n";
    assert!(collect(code).iter().any(|d| d.range.start.line == 1));
}

#[test]
fn recovery_keeps_a_body_fault_before_a_bad_call() {
    for (prefix, row, column) in [
        ("f <- function(x {\n  a b", 2, 4),
        (
            "f <- function(cb = function(x] { x }) {\n  print(x)\n  1 + 2 y <- z",
            3,
            8,
        ),
    ] {
        let code = format!("{prefix}\n  q <- foo(x y)\n}}\nif (x) {{\n  mean(x\n}}\n");
        assert!(
            collect(&code)
                .iter()
                .any(|d| d.range.start.line + 1 == row && d.range.start.character + 1 == column),
            "{code}"
        );
    }
}

#[test]
fn recovery_keeps_the_opener_across_trivia_before_the_body() {
    for gap in ["\n\n", " # note\n  # more\n", "\r\n\r\n"] {
        let code = format!("f <- function(x{gap}{{\n  x\n}}\n");
        assert_fault_starts(&code, &[(1, 14)]);
    }
}

#[test]
fn recovery_keeps_a_nested_body_fault_with_later_parse_errors() {
    let code =
        "f <- function(x {\n  list({ a() b() }, x)\n  q <- foo(x y)\n}\nif (x) {\n  mean(x\n}\n";
    assert!(
        collect(code)
            .iter()
            .any(|d| d.range.start == Position::new(1, 14))
    );
}

#[test]
fn recovery_keeps_both_body_faults_on_one_line() {
    let code = "f <- function(x {\n  a b; q <- foo(x y)\n}\nif (x) {\n  mean(x\n}\n";
    let reports = collect(code);
    for column in [3, 16] {
        assert!(
            reports
                .iter()
                .any(|d| d.range.start == Position::new(1, column)),
            "{reports:?}"
        );
    }
}

#[test]
fn recovery_does_not_join_a_number_with_a_later_assignment() {
    let code = "f <- function(x {\n  mean(1\n  L <- 2\n}\n";
    let (_, targets) =
        syntax_and_assignment_diagnostics(parse_r(code).root_node(), code, false, None);
    assert!(targets.is_empty(), "{targets:?}");
}

/// `in` before a body brace guards only loop headers. In a function header
/// it is an ordinary (if invalid) parameter, so the repair still applies.
#[test]
fn recovery_keeps_a_target_after_a_function_header_ending_in_in() {
    for code in [
        "f <- function(in {\n  TRUE <- 2\n}\n",
        "f <- function(in {\r\n  TRUE <- 2\r\n}\r\n",
    ] {
        let (_, targets) =
            syntax_and_assignment_diagnostics(parse_r(code).root_node(), code, false, None);
        assert_eq!(targets.len(), 1, "{code:?}: {targets:?}");
        assert_eq!(targets[0].range.start, Position::new(1, 2));
    }
}

#[test]
fn recovery_keeps_literal_targets_after_an_unclosed_call() {
    for assignment in ["TRUE <- 1", "\"total\" <- sum(x)", "NULL <- x"] {
        let code = format!("f <- function(x {{\n  mean(x\n  {assignment}\n}}\ny <- 1\n");
        let (_, targets) =
            syntax_and_assignment_diagnostics(parse_r(&code).root_node(), &code, false, None);
        let (_, expected) = syntax_and_assignment_diagnostics(
            parse_r(assignment).root_node(),
            assignment,
            false,
            None,
        );
        assert_eq!(targets.len(), 1, "{code}");
        assert_eq!(targets[0].range.start, Position::new(2, 2));
        assert_eq!(targets[0].message, expected[0].message);
    }
}

#[test]
fn recovery_drops_spurious_delimiters_in_a_callback() {
    assert_fault_starts("lapply(xs, function(x { print(1) })", &[(1, 20)]);
}

#[test]
fn recovery_drops_a_spurious_unclosed_body_brace() {
    assert_fault_starts("f <- function(x {\n  a()\n}\n", &[(1, 14)]);
}

#[test]
fn recovery_ignores_loop_keywords_in_comments_before_a_call() {
    for comment in ["note", "while", "for", "repeat", "waiting for"] {
        let code = format!("for (i in seq_along # {comment}\n  (xs) {{\n  print(i)\n}}\n");
        assert_fault_starts(&code, &[(2, 8)]);
    }
}

#[test]
fn an_excluded_call_boundary_can_name_the_same_if_opener() {
    for condition in ["!is.null(x)", "nchar(x) > 0", "f(x) == g(y)"] {
        for eol in ["\n", "\r\n"] {
            let code = format!("if ({condition} {{{eol}  y{eol}}}{eol}");
            assert_fault_starts(&code, &[(1, 4)]);
        }
    }
}

#[test]
fn missing_double_closer_after_a_nested_subscript() {
    for (code, start) in [
        ("f(x[[a[1] + 2)", (1, 4)),
        ("observe({ y <- x[[ids[i] })", (1, 17)),
        ("observe({\n  y <- x[[ids[i]\n})", (2, 9)),
        ("f(x[[a[1]\n  , 2)", (1, 4)),
    ] {
        for eol in ["\n", "\r\n"] {
            assert_fault_starts(&code.replace('\n', eol), &[start]);
        }
    }
}

#[test]
fn unclosed_if_range_ends_before_trailing_trivia() {
    for eol in ["\n", "\r\n"] {
        let code = format!("observe({{{eol} if (ok # why{eol} {{ y }}{eol}}})");
        assert_fault_starts(&code, &[(2, 5)]);
        assert_eq!(collect(&code)[0].range.end, Position::new(1, 7));
    }
}

#[test]
fn operand_faults_and_independent_expressions_survive_together() {
    for eol in ["\n", "\r\n"] {
        for (source, expected) in [
            ("list({x <- 1 + ; x},\n {a b})", [(1, 16), (2, 5)]),
            ("if (a + * b) {\n  x y\n}", [(1, 9), (2, 5)]),
            ("list(x <- * 1,\n  { a b })", [(1, 11), (2, 7)]),
            ("list((1 + ),\n  { a b })", [(1, 11), (2, 7)]),
            ("f <- function() {\n  a b\n  x <- * 1\n}", [(2, 5), (3, 8)]),
        ] {
            assert_fault_starts(&source.replace('\n', eol), &expected);
        }
    }
}

#[test]
fn operand_confirmation_preserves_an_earlier_no_gap_fault() {
    for eol in ["\n", "\r\n"] {
        for (earlier, expected) in [
            ("2x + 1", [(2, 9), (3, 5)]),
            ("a[1]x", [(2, 12), (3, 5)]),
            ("a[1]1", [(2, 12), (3, 5)]),
            // The collector reports malformed hex, so confirmation is safe.
            ("0x", [(2, 8), (3, 13)]),
        ] {
            let code = format!("f <- function(x) {{\n  y <- {earlier}\n  z <- (x + )\n}}")
                .replace('\n', eol);
            assert_fault_starts(&code, &expected);
            let (reports, _) =
                syntax_and_assignment_diagnostics(parse_r(&code).root_node(), &code, false, None);
            assert_eq!(reports, collect(&code));
        }
    }
}

#[test]
fn handler_repair_preserves_multiline_calls_and_orphan_else() {
    for eol in ["\n", "\r\n"] {
        let code =
            BROKEN_HANDLER.replace("read.csv(f)", "read.csv(\n    f,\n    header = TRUE\n  )");
        let fixed = code.replace("conditionMessage(e)", "conditionMessage(e))");
        assert_fault_starts(&fixed.replace('\n', eol), &[]);
        let source = format!("{code}if (ok) 1\nelse 2\nz <- * 2\n");
        assert_fault_starts(&source.replace('\n', eol), &[(6, 12), (11, 1), (12, 6)]);
    }
}

#[test]
fn extra_call_closer_before_else_keeps_real_orphans() {
    // Reduced from r24/1017. A clean orphan already has a parser-clean
    // tree and bypasses recovery's token scan.
    let orphan = "if (ok) 1\nelse 2\n";
    assert!(!parse_r(orphan).root_node().has_error());
    assert_fault_starts(orphan, &[(2, 1)]);
    for gap in [" ", "\n  ", " # }\r\n  "] {
        let source = format!(
            "f <- function(x) {{\n  if (x) {{\n    warning(\"{{\"))\n  }}{gap}else 1\n}}\n{orphan}"
        );
        let last = source.lines().count() as u32;
        assert_fault_starts(&source, &[(3, 17), (last, 1)]);
    }
}
