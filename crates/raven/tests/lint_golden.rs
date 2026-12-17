//! Every lint rule's findings on a mixed corpus, compared with a recorded
//! report.
//!
//! The corpus puts findings where a line lookup or a UTF-16 column can go
//! wrong: CRLF and LF line endings, a byte-order mark, tabs, astral and other
//! non-ASCII characters before a finding, several findings on one line,
//! multi-line strings (`quotes`, and `object_name` / `object_length` on a
//! string assignment target), a call split across lines
//! (`function_left_parentheses`), `# nolint` and `# raven:` markers, a file
//! without a final newline, and a last line that ends in a bare `\r`.
//!
//! `fixtures/lint_golden/expected.txt` is the full range, severity, code and
//! message of each finding from `run_lints`, `run_lints_raw` and
//! `run_semantic_checks`, as Raven reported them before the rules shared one
//! line lookup per pass. Any difference is a behavior change. Run with
//! `RAVEN_BLESS_LINT_GOLDEN=1` to rewrite the file after an intended change.

use std::fmt::Write as _;
use std::path::Path;

use raven::linting::{LintConfig, rule_ids, run_lints, run_lints_raw, run_semantic_checks};
use tower_lsp::lsp_types::{Diagnostic, DiagnosticSeverity, NumberOrString};
use tree_sitter::Parser;

/// Lines that between them trip every lint rule, written with `\n` endings.
const BODY: &str = concat!(
    "x = 1\n",
    "y <- c(1 ,2)\n",
    "s <- 'single'\n",
    "f(T, F)\n",
    "if (a = 1) b\n",
    "if (x & y) z\n",
    "w <- a & b | c\n",
    "v <- x == NA\n",
    "u <- z %in% NA\n",
    "aVeryLongIdentifierNameThatIsDefinitelyTooLongForTheRule <- 1\n",
    "camelCase <- 2\n",
    "f (x)\n",
    "g <- function (x) x\n",
    "foo # note\n",
    "(x)\n",
    "h <- function\n",
    "(x) x\n",
    "h( a )\n",
    "k[ 1 ]\n",
    "m <- a+b\n",
    "x <- 1; y <- 2\n",
    "\tx <- 1\n",
    "\tz = c(1 ,2)\n",
    "trailing <- 1   \n",
    "# x <- f(1)\n",
    "q <- \"this line is much longer than eighty characters because it keeps going and going on\"\n",
    // Astral and other non-ASCII characters before findings on one line.
    "e <- \"😀é\"; t = T; c(1 ,2);c(3 ,4);a+b\n",
    "😀 <- 'ab😀c'; d = c( 1 ,'é' )\n",
    // Multi-line strings: quotes, and a string assignment target.
    "p <- 'multi\n",
    "😀 line'\n",
    "'thisIsAVeryLongStringTargetNameOver\n",
    "😀ThirtyCharactersLong' <- 1\n",
    // An ASCII string target whose second line is longer than its first, so
    // the end column is measured on the end line.
    "'shortFirst\n",
    "andAMuchLongerSecondLineThanTheFirst' <- 1\n",
    // Suppression markers.
    "x = 1 # nolint\n",
    "y = 2 # nolint: assignment_operator\n",
    "# nolint start\n",
    "z = c(1 ,2)\n",
    "# nolint end\n",
    "# raven: ignore-next\n",
    "zz = T\n",
    "yy = 'q' # raven: ignore\n",
    "if (TRUE) {\n",
    "   bad_indent <- 1\n",
    "}\n",
    "if (p | q || r & s) 1\n",
    "while (n = 0) n\n",
);

/// The documents the corpus is checked as.
fn cases() -> Vec<(&'static str, String)> {
    let lf = format!("\u{FEFF}{BODY}\n\n");
    let crlf = lf.replace('\n', "\r\n");
    // No final newline, and a last line that ends in a bare `\r`, which
    // `str::lines` keeps on the line.
    let no_newline = format!("{BODY}last = 'z' ; ww = T\r");
    let crlf_no_newline = format!("{}tail = c(1 ,2)", BODY.replace('\n', "\r\n"));
    vec![
        ("lf", lf),
        ("crlf", crlf),
        ("no_final_newline", no_newline),
        ("crlf_no_final_newline", crlf_no_newline),
    ]
}

fn code_of(diagnostic: &Diagnostic) -> String {
    match &diagnostic.code {
        Some(NumberOrString::String(code)) => code.clone(),
        other => format!("{other:?}"),
    }
}

fn render(report: &mut String, case: &str, entry: &str, found: &[Diagnostic]) {
    for d in found {
        let r = d.range;
        writeln!(
            report,
            "{case} {entry} {}:{}-{}:{} {:?} {} {}",
            r.start.line,
            r.start.character,
            r.end.line,
            r.end.character,
            d.severity,
            code_of(d),
            d.message.escape_debug(),
        )
        .unwrap();
    }
}

/// The report for every case and entry point, and the codes it holds.
fn report() -> (String, Vec<String>) {
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_r::LANGUAGE.into())
        .unwrap();
    let mut config = LintConfig::default();
    config.enabled = true;
    let mut report = String::new();
    let mut codes = Vec::new();
    for (case, text) in cases() {
        let tree = parser.parse(&text, None).unwrap();
        let root = tree.root_node();
        let entries = [
            ("lints", run_lints(&text, root, &config)),
            ("lints_raw", run_lints_raw(&text, root, &config)),
            (
                "semantic",
                run_semantic_checks(
                    &text,
                    root,
                    Some(DiagnosticSeverity::WARNING),
                    Some(DiagnosticSeverity::ERROR),
                ),
            ),
        ];
        for (entry, found) in &entries {
            render(&mut report, case, entry, found);
            codes.extend(found.iter().map(code_of));
        }
    }
    (report, codes)
}

#[test]
fn lint_findings_match_the_recorded_report() {
    // Large files are analyzed on a big stack in production; the corpus is
    // small, but run it the same way.
    let (report, codes) = std::thread::Builder::new()
        .stack_size(64 * 1024 * 1024)
        .spawn(report)
        .unwrap()
        .join()
        .unwrap();

    // Each rule must fire, or "unchanged" would say nothing about it.
    for id in [
        rule_ids::LINE_LENGTH,
        rule_ids::TRAILING_WHITESPACE,
        rule_ids::NO_TAB,
        rule_ids::TRAILING_BLANK_LINES,
        rule_ids::ASSIGNMENT_OPERATOR,
        rule_ids::OBJECT_NAME,
        rule_ids::INFIX_SPACES,
        rule_ids::COMMENTED_CODE,
        rule_ids::QUOTES,
        rule_ids::COMMAS,
        rule_ids::T_AND_F_SYMBOL,
        rule_ids::SEMICOLON,
        rule_ids::EQUALS_NA,
        rule_ids::OBJECT_LENGTH,
        rule_ids::VECTOR_LOGIC,
        rule_ids::FUNCTION_LEFT_PARENTHESES,
        rule_ids::SPACES_INSIDE,
        rule_ids::INDENTATION,
        rule_ids::MIXED_LOGICAL,
        rule_ids::CONDITION_ASSIGNMENT,
    ] {
        assert!(codes.iter().any(|c| c == id), "no {id} finding:\n{report}");
    }

    let expected_path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/lint_golden/expected.txt");
    if std::env::var_os("RAVEN_BLESS_LINT_GOLDEN").is_some() {
        std::fs::create_dir_all(expected_path.parent().unwrap()).unwrap();
        std::fs::write(&expected_path, &report).unwrap();
        return;
    }
    let expected = std::fs::read_to_string(&expected_path)
        .unwrap()
        .replace("\r\n", "\n");
    assert_eq!(report, expected, "lint findings changed");
}
