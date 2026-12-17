//! `line=eof` on a directive is stored as the `u32::MAX` line sentinel. No
//! diagnostic may carry that sentinel as its position or print it as a line
//! number: `raven check` once printed such findings at `file:0:1` and, in a
//! debug build, panicked on `line + 1`. Every fixture is synthetic and runs
//! through the (debug) `raven check` binary, so a panic fails the test.

use std::path::Path;
use std::process::Command;

fn write(root: &Path, relative: &str, text: &str) {
    let path = root.join(relative);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// One reported diagnostic: `(path, 0-based start line, message)`.
type Row = (String, u64, String);

/// Run `raven check` in JSON and text form over `root`. Asserts that both
/// complete, that every diagnostic starts on a line inside its file, and that
/// the text output shows no line 0. Returns the JSON diagnostics.
fn check(root: &Path) -> Vec<Row> {
    let run = |format: &str| {
        let output = Command::new(env!("CARGO_BIN_EXE_raven"))
            .args(["check", "--max-severity", "off", "--no-color"])
            .arg("--workspace")
            .arg(root)
            .args(["--format", format])
            .output()
            .unwrap();
        assert!(
            matches!(output.status.code(), Some(0 | 1)),
            "raven check --format {format} did not complete cleanly.\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        String::from_utf8(output.stdout).unwrap()
    };

    // `path:line:col level: ...`: line and column are 1-based and small.
    let text = run("text");
    let findings = text.lines().filter(|row| {
        row.split_once(':')
            .is_some_and(|(path, _)| path.ends_with(".R") && !path.contains(' '))
    });
    for row in findings {
        let position = row.split(' ').next().unwrap();
        let mut fields = position.split(':').skip(1);
        let mut number = || fields.next().unwrap().parse::<u64>().unwrap();
        let (line, col) = (number(), number());
        assert!(
            (1..100).contains(&line) && (1..1000).contains(&col),
            "a finding is printed outside the file:\n{text}"
        );
    }

    let json: serde_json::Value = serde_json::from_str(&run("json")).unwrap();
    let mut rows: Vec<Row> = json
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            let path = row["path"].as_str().unwrap().to_owned();
            let diagnostic = &row["diagnostic"];
            let line = diagnostic["range"]["start"]["line"].as_u64().unwrap();
            let lines = std::fs::read_to_string(root.join(&path))
                .unwrap()
                .bytes()
                .filter(|&b| b == b'\n')
                .count() as u64
                + 1;
            let character = diagnostic["range"]["start"]["character"].as_u64().unwrap();
            assert!(
                line < lines.max(1) && character < 1000,
                "{path}: diagnostic starts on line {line}, past the file's {lines} lines: {diagnostic}"
            );
            let message = diagnostic["message"].as_str().unwrap().to_owned();
            assert!(
                !message.contains("line 0") && !message.contains("4294967"),
                "{path}: message names the EOF sentinel as a line: {message}"
            );
            (path, line, message)
        })
        .collect();
    rows.sort();
    rows
}

fn redundant(rows: &[Row]) -> Vec<&Row> {
    rows.iter()
        .filter(|(_, _, message)| message.starts_with("Redundant source directive"))
        .collect()
}

/// A directive with `line=` is not redundant with a `source()` call of the
/// same file: the redundant-directive hint covers only directives without
/// `line=`. Without `line=`, the hint still fires on the directive's line.
#[test]
fn redundant_hint_only_for_directives_without_line() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "x.R", "f <- function() 1\n");
    write(
        dir.path(),
        "eof.R",
        "source(\"x.R\")\n# raven: source x.R line=eof\nf()\n",
    );
    write(
        dir.path(),
        "line.R",
        "source(\"x.R\")\n# raven: source x.R line=3\nf()\ny <- 1\n",
    );
    write(
        dir.path(),
        "plain.R",
        "source(\"x.R\")\n# raven: source x.R\nf()\n",
    );

    let rows = check(dir.path());
    let hints = redundant(&rows);
    assert_eq!(hints.len(), 1, "{rows:?}");
    assert_eq!((hints[0].0.as_str(), hints[0].1), ("plain.R", 1));
}

/// A plain directive is redundant only with a `source()` call of its own
/// target: a `line=N` directive to that file whose call site lands on the
/// plain directive's line does not make it redundant.
#[test]
fn redundant_hint_matches_the_directive_target() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "x.R", "f <- function() 1\n");
    write(dir.path(), "y.R", "g <- function() 2\n");
    write(
        dir.path(),
        "mixed.R",
        "source(\"x.R\")\n# raven: source y.R\n# raven: source x.R line=2\n",
    );

    let rows = check(dir.path());
    assert_eq!(redundant(&rows), Vec::<&Row>::new(), "{rows:?}");
}

/// A `box::use()` import of the same file is not a `source()` call, so a plain
/// directive after it is not redundant.
#[test]
fn redundant_hint_ignores_box_use_imports() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "x.R", "f <- function() 1\n");
    write(
        dir.path(),
        "main.R",
        "box::use(./x[f])\n# raven: source x.R\nf()\n",
    );

    let rows = check(dir.path());
    assert_eq!(redundant(&rows), Vec::<&Row>::new(), "{rows:?}");
}

/// In R Markdown, a `line=N` directive may target the closing fence of the
/// last chunk even with no trailing newline: masking blanks that line, but it
/// is still in the document, so the finding sits on it.
#[test]
fn rmd_directive_may_target_a_closing_fence_without_newline() {
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        "doc.Rmd",
        "```{r}\n# raven: source nothere.R line=3\n```",
    );

    let rows = check(dir.path());
    let found: Vec<_> = rows
        .iter()
        .filter(|(p, _, message)| p == "doc.Rmd" && message.contains("nothere.R"))
        .collect();
    assert_eq!(found.len(), 1, "{rows:?}");
    assert_eq!(found[0].1, 2, "{rows:?}");
}

/// A `line=N` directive whose call site is past the file's last line reports
/// a missing target on the directive's own line.
#[test]
fn past_eof_directive_path_findings_sit_on_the_directive() {
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        "huge.R",
        "# raven: source nothere.R line=4294967295\n",
    );
    write(
        dir.path(),
        "past.R",
        "x <- 1\n# raven: source nothere.R line=99\n",
    );

    let rows = check(dir.path());
    for (path, line) in [("huge.R", 0), ("past.R", 1)] {
        let found: Vec<_> = rows
            .iter()
            .filter(|(p, _, message)| p == path && message.contains("nothere.R"))
            .collect();
        assert_eq!(found.len(), 1, "{path}: {rows:?}");
        assert_eq!(found[0].1, line, "{path}: {rows:?}");
    }
}

/// A missing or case-mismatched `line=eof` directive target is reported on
/// the directive's own line.
#[test]
fn eof_directive_path_findings_sit_on_the_directive() {
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        "missing.R",
        "x <- 1\n# raven: source nothere.R line=eof\ny <- 2\n",
    );
    write(dir.path(), "Helpers.R", "h <- 1\n");
    write(
        dir.path(),
        "case.R",
        "x <- 1\n# raven: source helpers.R line=eof\ny <- 2\n",
    );

    let rows = check(dir.path());
    let missing: Vec<_> = rows
        .iter()
        .filter(|(path, _, message)| path == "missing.R" && message.contains("nothere.R"))
        .collect();
    assert_eq!(missing.len(), 1, "{rows:?}");
    assert_eq!(missing[0].1, 1, "{rows:?}");

    let case: Vec<_> = rows
        .iter()
        .filter(|(path, _, message)| path == "case.R" && message.starts_with("Case mismatch"))
        .collect();
    // A case-sensitive host that finds no single match reports a missing
    // file instead; either way the finding is on the directive's line.
    for row in rows.iter().filter(|(path, _, _)| path == "case.R") {
        assert_eq!(row.1, 1, "{rows:?}");
    }
    assert!(case.len() <= 1, "{rows:?}");
}

/// A use before a `line=eof` directive is reported as sourced at the end of
/// the file, not on a line number.
#[test]
fn use_before_an_eof_directive_names_the_end_of_file() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "x.R", "f <- function() 1\n");
    write(dir.path(), "main.R", "# raven: source x.R line=eof\nf()\n");

    let rows = check(dir.path());
    assert!(
        rows.iter().any(|(path, line, message)| path == "main.R"
            && *line == 1
            && message == "'f' is used before it's available (sourced at end of file)"),
        "{rows:?}"
    );
}

/// A cycle closed by a `line=eof` directive, forward or backward, names the
/// closing file without a line number. A backward `line=N` edge (whose column
/// is the end-of-line sentinel) is reported at the start of its line.
#[test]
fn cycle_through_an_eof_directive() {
    for (a, b, message) in [
        (
            "# raven: source b.R line=eof\nx <- 1\n",
            "source(\"a.R\")\n",
            Some("Circular dependency: a.R sources this file"),
        ),
        (
            "# raven: sourced-by b.R line=eof\nsource(\"b.R\")\nx <- 1\n",
            "y <- 1\nsource(\"a.R\")\n",
            Some("Circular dependency: b.R sources this file"),
        ),
        (
            "# raven: sourced-by b.R line=1\nsource(\"b.R\")\n",
            "y <- 1\n",
            None,
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "a.R", a);
        write(dir.path(), "b.R", b);
        let rows = check(dir.path());
        let cycles = rows
            .iter()
            .filter(|(_, _, m)| m.starts_with("Circular dependency"))
            .count();
        assert_eq!(cycles, 2, "{rows:?}");
        if let Some(message) = message {
            assert!(rows.iter().any(|(_, _, m)| m == message), "{rows:?}");
        }
    }
}

/// A chain cut off at a `line=eof` directive, forward or backward, reports the
/// depth limit inside the file.
#[test]
fn depth_limit_at_an_eof_directive() {
    for main in [
        "# raven: source b.R line=eof\nx <- 1\n",
        "# raven: sourced-by b.R line=eof\nx <- 1\n",
    ] {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "raven.toml", "[crossFile]\nmaxChainDepth = 1\n");
        write(dir.path(), "a.R", main);
        write(dir.path(), "b.R", "source(\"c.R\")\n");
        write(dir.path(), "c.R", "z <- 1\n");
        let rows = check(dir.path());
        assert!(
            rows.iter().any(|(path, line, message)| path == "a.R"
                && *line == 1
                && message.starts_with("Maximum chain depth")),
            "main: {main:?}: {rows:?}"
        );
    }
}

/// A `line=N` directive may name the empty line after a final newline. The
/// cycle it closes is reported on that line, not one line earlier.
#[test]
fn cycle_at_the_line_after_a_final_newline() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "a.R", "# raven: source b.R line=3\nx <- 1\n");
    write(dir.path(), "b.R", "source(\"a.R\")\n");
    let rows = check(dir.path());
    assert!(
        rows.iter()
            .any(|(p, line, m)| p == "a.R" && *line == 2 && m.starts_with("Circular dependency")),
        "{rows:?}"
    );
}
