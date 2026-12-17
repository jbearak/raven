//! End-to-end tests that the human-readable CLI output never writes a terminal
//! control character taken from the repository.
//!
//! An R identifier, a `source()` path, a file name, or a config key can hold
//! ESC, BEL, or a C1 control. Written raw to a terminal they set the window
//! title (OSC 0), plant a hyperlink (OSC 8), clear the screen (CSI 2J) and so
//! hide later findings. The `text` renderers write each such character as a
//! visible `\u{..}` escape, while Raven's own severity colors stay intact and
//! `json` keeps the exact string (JSON escapes it itself).
//!
//! Run with: `cargo test -p raven --test cli_text_control_chars`

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use tempfile::TempDir;

fn raven_binary() -> PathBuf {
    let mut path = std::env::current_exe().unwrap();
    path.pop(); // remove test binary name
    path.pop(); // remove `deps`
    path.push("raven");
    path
}

/// The control characters the tests plant. None may reach text output raw.
const RAW_CONTROLS: [char; 4] = ['\u{1b}', '\u{7}', '\u{9b}', '\r'];

/// `main.R` uses backquoted identifiers that hold an OSC 0 title sequence, a
/// CSI clear-screen, and a C1 CSI, plus a `source()` path that holds an OSC 8
/// hyperlink. Each yields a finding whose message echoes the bytes.
fn workspace() -> TempDir {
    let dir = TempDir::new().unwrap();
    std::fs::write(
        dir.path().join("main.R"),
        "x <- `foo\u{1b}]0;PWNED-TITLE\u{7}bar`\n\
         source(\"a\u{1b}]8;;http://evil/\u{1b}\\\\b.R\")\n\
         y <- `\u{1b}[2Jclear`\n\
         z <- `c1\u{9b}x`\n\
         w <- `cr\rhidden`\n",
    )
    .unwrap();
    dir
}

fn run(workspace: &Path, args: &[&str]) -> Output {
    Command::new(raven_binary())
        .current_dir(workspace)
        .args(args)
        .env("RUST_LOG", "error")
        .env_remove("NO_COLOR")
        .env_remove("FORCE_COLOR")
        .output()
        .expect("run raven")
}

fn stdout(out: &Output) -> String {
    String::from_utf8(out.stdout.clone()).expect("stdout is UTF-8")
}

fn stderr(out: &Output) -> String {
    String::from_utf8(out.stderr.clone()).expect("stderr is UTF-8")
}

fn assert_no_raw_controls(stream: &str, text: &str) {
    for c in RAW_CONTROLS {
        assert!(
            !text.contains(c),
            "{stream} holds a raw {:?}:\n{}",
            c,
            text.escape_debug()
        );
    }
}

#[test]
fn check_text_escapes_controls_in_messages() {
    let ws = workspace();
    let out = run(
        ws.path(),
        &["check", "--no-config", "--color", "never", "."],
    );
    let text = stdout(&out);
    assert_no_raw_controls("stdout", &text);
    for expected in [
        "`foo\\u{1b}]0;PWNED-TITLE\\u{7}bar` is not defined",
        "'a\\u{1b}]8;;http://evil/\\u{1b}\\\\b.R'",
        "`\\u{1b}[2Jclear` is not defined",
        "`c1\\u{9b}x` is not defined",
        "`cr\\u{d}hidden` is not defined",
    ] {
        assert!(text.contains(expected), "missing {expected:?} in:\n{text}");
    }
}

#[test]
fn check_text_keeps_raven_colors_and_escapes_payload() {
    let ws = workspace();
    let out = run(
        ws.path(),
        &["check", "--no-config", "--color", "always", "."],
    );
    let text = stdout(&out);
    let line = text
        .lines()
        .find(|line| line.contains("PWNED-TITLE"))
        .unwrap_or_else(|| panic!("no PWNED-TITLE finding in:\n{}", text.escape_debug()));
    assert!(
        line.contains("\u{1b}[33mwarning\u{1b}[0m"),
        "Raven's own color span is gone: {}",
        line.escape_debug()
    );
    assert!(
        line.contains("`foo\\u{1b}]0;PWNED-TITLE\\u{7}bar`"),
        "payload not escaped: {}",
        line.escape_debug()
    );
    // The only ESC bytes left are Raven's own color spans.
    let without_colors = text
        .replace("\u{1b}[33m", "")
        .replace("\u{1b}[31m", "")
        .replace("\u{1b}[36m", "")
        .replace("\u{1b}[1m", "")
        .replace("\u{1b}[0m", "");
    assert_no_raw_controls("stdout without Raven's colors", &without_colors);
}

#[test]
fn check_json_keeps_exact_strings() {
    let ws = workspace();
    let out = run(
        ws.path(),
        &["check", "--no-config", "--format", "json", "."],
    );
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json output");
    let messages: Vec<String> = doc
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["diagnostic"]["message"].as_str().unwrap().to_string())
        .collect();
    assert!(
        messages.contains(&"`foo\u{1b}]0;PWNED-TITLE\u{7}bar` is not defined".to_string()),
        "{messages:?}"
    );
    assert!(
        messages.contains(&"`\u{1b}[2Jclear` is not defined".to_string()),
        "{messages:?}"
    );
    // serde_json writes C0 controls as `\u00XX`, so the raw document holds
    // no ESC or BEL.
    assert!(!out.stdout.contains(&0x1b) && !out.stdout.contains(&0x07));
}

#[cfg(unix)]
#[test]
fn check_and_lint_text_escape_controls_in_file_names() {
    let ws = TempDir::new().unwrap();
    std::fs::write(ws.path().join("b\u{1b}[31m.R"), "q <- undefined_thing;\n").unwrap();
    std::fs::write(ws.path().join("raven.toml"), "[linting]\nenabled = true\n").unwrap();

    let check = run(ws.path(), &["check", "--color", "never", "."]);
    let text = stdout(&check);
    assert_no_raw_controls("check stdout", &text);
    assert!(
        text.contains("b\\u{1b}[31m.R:1:6 warning: undefined_thing is not defined"),
        "{text}"
    );

    let lint = run(ws.path(), &["lint", "--color", "never", "."]);
    let text = stdout(&lint);
    assert_no_raw_controls("lint stdout", &text);
    assert!(text.contains("b\\u{1b}[31m.R:1:"), "{text}");
}

#[test]
fn lint_escapes_controls_in_config_warnings() {
    let ws = TempDir::new().unwrap();
    std::fs::write(
        ws.path().join(".lintr"),
        "linters: linters_with_defaults()\n\u{1b}[2Jbad: 1\n",
    )
    .unwrap();
    std::fs::write(ws.path().join("a.R"), "x <- 1\n").unwrap();
    let out = run(ws.path(), &["lint", "--color", "never", "."]);
    let err = stderr(&out);
    assert_no_raw_controls("lint stderr", &err);
    assert!(
        err.contains("unknown field '\\u{1b}[2Jbad'"),
        "{}",
        err.escape_debug()
    );
}

#[test]
fn graph_text_escapes_controls() {
    let ws = workspace();
    let out = run(ws.path(), &["graph", "--no-config"]);
    let text = stdout(&out);
    assert_no_raw_controls("graph stdout", &text);
    // The graph prints the target as a normalized path (`http:/evil/`).
    assert!(text.contains("a\\u{1b}]8;;http:"), "{text}");
    assert!(text.contains("evil/\\u{1b}\\\\b.R"), "{text}");
}
