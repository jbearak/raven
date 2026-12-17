//! Undefined-variable findings on a file that mixes valid and broken R,
//! compared with a recorded report.
//!
//! `fixtures/undefined_variable_golden/mixed.R` holds one block per check the
//! usage collector runs on an identifier (assignment targets, labels, defaults,
//! namespace and member access, box / import / targets declarations,
//! destructuring, pipe pronouns, formulas, `.Internal`, replacement functions,
//! reference classes) and per check on a usage after collection, followed by
//! broken lines whose identifiers sit next to ERROR nodes. `mixed.expected` is
//! the report's undefined-variable lines and NSE-hint directives as Raven
//! printed them before those checks started sharing one chain of ancestors per
//! identifier (`parser_pool::Lineage`); any difference is a behavior change.

use std::path::Path;
use std::process::Command;

fn raven_bin() -> std::ffi::OsString {
    std::env::var_os("RAVEN_BIN").unwrap_or_else(|| env!("CARGO_BIN_EXE_raven").into())
}

#[test]
fn undefined_variable_findings_match_the_recorded_report() {
    let fixtures =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/undefined_variable_golden");
    let read = |name: &str| {
        std::fs::read_to_string(fixtures.join(name))
            .unwrap()
            .replace("\r\n", "\n")
    };
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("mixed.R"), read("mixed.R")).unwrap();
    // Package loading off, so the report does not depend on what R has installed.
    std::fs::write(
        dir.path().join("raven.toml"),
        "[packages]\nenabled = false\n",
    )
    .unwrap();
    let output = Command::new(raven_bin())
        .current_dir(dir.path())
        .args(["check", "--no-color", "mixed.R"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let report = String::from_utf8(output.stdout).unwrap();
    let findings: String = report
        .lines()
        .filter(|line| line.contains("[undefined-variable]") || line.starts_with("  # raven: "))
        .map(|line| format!("{line}\n"))
        .collect();
    assert_eq!(findings, read("mixed.expected"), "full report:\n{report}");
}
