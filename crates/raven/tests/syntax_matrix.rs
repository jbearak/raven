//! Compare all severity-1 reports from one R-free check against an R-labelled corpus.
//! Generate the reference offline with scripts/syntax-matrix.py (see development.md).

use serde::Deserialize;
use std::{env, fs, path::PathBuf, process::Command};
use tower_lsp::lsp_types::{Diagnostic, DiagnosticSeverity};

// One-based UTF-16 start and exclusive end, followed by the exact message.
type Report = (u32, u32, u32, u32, String);

#[derive(Deserialize)]
struct Case {
    source: String,
    r_row: Option<u32>,
    faults: Vec<Fault>,
    baseline: Vec<Report>,
}

#[derive(Deserialize)]
struct Fault {
    kind: String,
    first: u32,
    last: u32,
    r_row: u32,
}

impl Fault {
    /// The isolated edit can make R stop outside its window. Include that
    /// single row, without accepting every intervening line or another edit's row.
    fn contains(&self, row: u32) -> bool {
        (self.first..=self.last).contains(&row) || row == self.r_row
    }
}

#[derive(Deserialize)]
struct Entry {
    path: PathBuf,
    diagnostic: Diagnostic,
}

fn check(cases: &[Case]) -> Vec<Vec<Report>> {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::write(root.join("raven.toml"), "packages.enabled = false\n").unwrap();
    for (i, case) in cases.iter().enumerate() {
        fs::write(root.join(format!("{i}.R")), &case.source).unwrap();
    }
    let output = Command::new(env!("CARGO_BIN_EXE_raven"))
        .current_dir(root)
        .env_clear()
        .env("HOME", root)
        .env("PATH", root)
        .args(["check", "--workspace", ".", "--format", "json", "."])
        .output()
        .unwrap();
    assert!(
        matches!(output.status.code(), Some(0 | 1)),
        "check failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let mut reports = vec![Vec::new(); cases.len()];
    for entry in serde_json::from_slice::<Vec<Entry>>(&output.stdout).unwrap() {
        let d = entry.diagnostic;
        if d.severity == Some(DiagnosticSeverity::ERROR) {
            let i: usize = entry
                .path
                .file_stem()
                .unwrap()
                .to_str()
                .unwrap()
                .parse()
                .unwrap();
            let (a, b) = (d.range.start, d.range.end);
            reports[i].push((
                a.line + 1,
                a.character + 1,
                b.line + 1,
                b.character + 1,
                d.message,
            ));
        }
    }
    reports
}

#[test]
fn syntax_diagnostics_retain_hits_without_new_valid_line_reports() {
    let path = env::var_os("RAVEN_SYNTAX_MATRIX")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("tests/fixtures/syntax_matrix.jsonl"));
    let cases: Vec<Case> = fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let mut faults = 0;
    let mut missed = 0;
    let mut lost = 0;
    let mut gained = 0;
    let mut off = 0;
    let mut off_rows = 0;
    let mut added = 0;
    let mut changed = 0;
    for (i, (case, mut actual)) in cases.iter().zip(check(&cases)).enumerate() {
        assert_eq!(
            case.r_row.is_none(),
            case.faults.is_empty(),
            "bad label for {i}.R"
        );
        actual.sort();
        if actual != case.baseline {
            changed += 1;
            eprintln!(
                "{i}.R {:?}\n  before {:?}\n  after  {:?}",
                case.source, case.baseline, actual
            );
        }
        // Count per edit, never net gains against losses in the same file.
        for (index, fault) in case.faults.iter().enumerate() {
            for other in &case.faults[..index] {
                assert!(
                    !(fault.first..=fault.last).any(|row| other.contains(row))
                        && !other.contains(fault.r_row),
                    "{i}.R overlapping acceptance rows for {} and {}",
                    fault.kind,
                    other.kind
                );
            }
            faults += 1;
            let hit = |reports: &[Report]| reports.iter().any(|d| fault.contains(d.0));
            match (hit(&case.baseline), hit(&actual)) {
                (true, false) => {
                    lost += 1;
                    missed += 1;
                    eprintln!(
                        "{i}.R lost {} on rows {}–{} or R row {}",
                        fault.kind, fault.first, fault.last, fault.r_row
                    );
                }
                (false, true) => gained += 1,
                (false, false) => missed += 1,
                (true, true) => {}
            }
        }
        // Match exact reports one-for-one. Removing one false positive cannot
        // pay for another elsewhere, even on an already flagged line.
        let mut remaining = case.baseline.clone();
        let mut last_off_row = None;
        for report in actual {
            if !case.faults.iter().any(|f| f.contains(report.0)) {
                off += 1;
                if last_off_row != Some(report.0) {
                    off_rows += 1;
                    last_off_row = Some(report.0);
                }
                if let Some(index) = remaining.iter().position(|r| *r == report) {
                    remaining.swap_remove(index);
                } else {
                    added += 1;
                    eprintln!("{i}.R new valid-line report {report:?}");
                }
            }
        }
    }
    eprintln!(
        "{} files, {faults} faults, {missed} missed, {lost} lost, {gained} gained, \
               {off} reports on {off_rows} valid lines, {added} added, {changed} files with exact changes",
        cases.len()
    );
    assert!(faults > 0 && cases.iter().any(|case| case.r_row.is_none()));
    assert_eq!(
        (lost, added),
        (0, 0),
        "(lost hits, added valid-line reports)"
    );
    if env::var("RAVEN_SYNTAX_MATRIX_ACCEPT_CHANGES").as_deref() != Ok("1") {
        assert_eq!(
            changed, 0,
            "files with changed diagnostics (see differences above)"
        );
    }
}
