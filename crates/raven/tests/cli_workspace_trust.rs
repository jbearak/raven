//! Exercise both project-controlled R entry points through the real CLI.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

fn assert_workspace_hooks(args: &[&str], env: Option<&str>, expected: bool) -> String {
    let repo = tempfile::tempdir().unwrap();
    let root = repo.path();
    fs::create_dir(root.join(".git")).unwrap();
    fs::create_dir(root.join("renv")).unwrap();
    fs::write(root.join("a.R"), "library(stats)\n").unwrap();
    fs::write(
        root.join("renv/activate.R"),
        "file.create(Sys.getenv('RENV_MARKER'))\n",
    )
    .unwrap();
    let wrapper = root.join("wrapper");
    fs::write(
        &wrapper,
        "#!/bin/sh\n: > \"$RPATH_MARKER\"\nexec R \"$@\"\n",
    )
    .unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(
        root.join("raven.toml"),
        format!("[packages]\nrPath = {:?}\n", wrapper),
    )
    .unwrap();

    let renv = root.join("renv.marker");
    let rpath = root.join("rpath.marker");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_raven"));
    cmd.current_dir(root)
        .args(args)
        .env_remove("RAVEN_UNTRUSTED")
        .env("RENV_MARKER", &renv)
        .env("RPATH_MARKER", &rpath);
    if let Some(value) = env {
        cmd.env("RAVEN_UNTRUSTED", value);
    }
    let output = cmd.output().unwrap();
    assert!(output.status.success(), "{args:?}: {output:?}");
    assert_eq!(
        (renv.exists(), rpath.exists()),
        (expected, expected),
        "{args:?} RAVEN_UNTRUSTED={env:?}: (renv/activate.R, packages.rPath)"
    );
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn untrusted_flag_skips_workspace_hooks() {
    assert_workspace_hooks(&["--untrusted", "check", "a.R"], None, false);
}

#[test]
fn untrusted_env_skips_workspace_hooks() {
    for value in ["1", "TRUE", "yEs"] {
        let stderr = assert_workspace_hooks(&["check", "a.R"], Some(value), false);
        assert!(!stderr.contains("RAVEN_UNTRUSTED"), "{stderr}");
    }
}

#[test]
fn unknown_untrusted_env_warns_once_and_skips_workspace_hooks() {
    let stderr = assert_workspace_hooks(&["check", "a.R"], Some("other"), false);
    assert_eq!(stderr.matches("RAVEN_UNTRUSTED").count(), 1, "{stderr}");
    assert!(
        stderr.contains("other") && stderr.contains("warning"),
        "{stderr}"
    );
}

fn r_available() -> bool {
    let available = Command::new("R")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    if !available {
        eprintln!("skipping: no R on PATH");
    }
    available
}

#[test]
fn trusted_check_runs_workspace_hooks() {
    if r_available() {
        assert_workspace_hooks(&["check", "a.R"], None, true);
        for value in ["0", "FALSE", "No", ""] {
            assert_workspace_hooks(&["check", "a.R"], Some(value), true);
        }
    }
}

#[test]
fn untrusted_workspace_commands_skip_hooks() {
    assert_workspace_hooks(&["graph", "--untrusted"], Some("0"), false);
    assert_workspace_hooks(&["parse", "a.R"], Some("true"), false);
    assert_workspace_hooks(
        &["packages", "fetch", "--missing-only", "--untrusted"],
        None,
        false,
    );
    if r_available() {
        assert_workspace_hooks(&["--untrusted", "freeze"], None, false);
    }
}

#[test]
fn untrusted_console_refuses_to_start_r() {
    let output = Command::new(env!("CARGO_BIN_EXE_raven"))
        .args(["console", "-e", "quit()"])
        .env("RAVEN_UNTRUSTED", "1")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stderr).contains("untrusted"));
}

#[test]
fn untrusted_rejects_values_before_dispatch() {
    for args in [
        &["console", "--untrusted=true", "--help"][..],
        &["check", "--untrusted=false"],
        &["--untrusted=", "--stdio"],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_raven"))
            .args(args)
            .env_remove("RAVEN_UNTRUSTED")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "{args:?}: {output:?}");
        assert!(String::from_utf8_lossy(&output.stderr).contains("--untrusted"));
    }
}

/// Tokens that live only in files outside the workspace.
const OUTSIDE_TOKENS: [&str; 3] = ["AKIAIOSFODNN7EXAMPLE", "SECRETDIRTOKEN", "EXPLICITTOKEN"];

/// A repository whose committed links lead out of it: a file link
/// (`leak.R`), a directory link (`sub/ext`), and a file link that is also
/// passed as an explicit path (`explicit.R`). Returns `(tempdir, workspace)`.
fn linked_out_workspace() -> (tempfile::TempDir, std::path::PathBuf) {
    use std::os::unix::fs::symlink;
    let temp = tempfile::tempdir().unwrap();
    let outside = temp.path().join("outside");
    let repo = temp.path().join("repo");
    fs::create_dir_all(outside.join("dir")).unwrap();
    fs::create_dir_all(repo.join("sub")).unwrap();
    fs::write(
        outside.join("credentials"),
        "[default]\naws_access_key_id = AKIAIOSFODNN7EXAMPLE\n",
    )
    .unwrap();
    fs::write(outside.join("dir/inner.R"), "y = SECRETDIRTOKEN\n").unwrap();
    fs::write(outside.join("explicit.R"), "w = EXPLICITTOKEN\n").unwrap();
    symlink("../outside/credentials", repo.join("leak.R")).unwrap();
    symlink("../../outside/dir", repo.join("sub/ext")).unwrap();
    symlink("../outside/explicit.R", repo.join("explicit.R")).unwrap();
    fs::write(repo.join("main.R"), "x <- 1\n").unwrap();
    (temp, repo)
}

fn run_in(dir: &std::path::Path, args: &[&str]) -> (String, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_raven"))
        .current_dir(dir)
        .args(args)
        .env_remove("RAVEN_UNTRUSTED")
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    assert_ne!(output.status.code(), Some(2), "{args:?}: {output:?}");
    (
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

/// Asserts that no outside token reached either stream and that one note
/// names each refused link (and none of their targets).
fn assert_links_refused(args: &[&str], stdout: &str, stderr: &str, links: &[&str]) {
    for token in OUTSIDE_TOKENS {
        assert!(
            !stdout.contains(token) && !stderr.contains(token),
            "{args:?} leaked {token}:\n{stdout}\n{stderr}"
        );
    }
    assert!(
        !stdout.contains("outside the workspace"),
        "{args:?}: {stdout}"
    );
    assert_eq!(
        stderr.matches("outside the workspace").count(),
        1,
        "{args:?}: {stderr}"
    );
    for link in links {
        assert!(
            stderr.contains(link),
            "{args:?} should name {link}: {stderr}"
        );
    }
    assert!(!stderr.contains("credentials"), "{args:?}: {stderr}");
}

#[test]
fn untrusted_check_skips_links_out_of_workspace() {
    let (_temp, repo) = linked_out_workspace();
    for format in ["text", "json", "sarif"] {
        let args = ["--untrusted", "check", "--no-config", "--format", format];
        let (stdout, stderr) = run_in(&repo, &args);
        assert_links_refused(
            &args,
            &stdout,
            &stderr,
            &["leak.R", "sub/ext", "explicit.R"],
        );
        assert!(!stdout.contains("leak.R"), "{format}: {stdout}");
    }
    // Explicit paths are contained too, file and directory alike.
    let args = [
        "--untrusted",
        "check",
        "--no-config",
        "explicit.R",
        "sub/ext",
        "main.R",
    ];
    let (stdout, stderr) = run_in(&repo, &args);
    assert_links_refused(&args, &stdout, &stderr, &["explicit.R", "sub/ext"]);
}

#[test]
fn trusted_check_follows_links_out_of_workspace() {
    let (_temp, repo) = linked_out_workspace();
    let (stdout, stderr) = run_in(&repo, &["check", "--no-config"]);
    for token in OUTSIDE_TOKENS {
        assert!(stdout.contains(token), "{token}: {stdout}");
    }
    assert!(!stderr.contains("outside the workspace"), "{stderr}");
}

#[test]
fn untrusted_lint_skips_links_out_of_workspace() {
    let (_temp, repo) = linked_out_workspace();
    // Every outside file uses `=` assignment, which `raven lint` reports.
    let args = ["--untrusted", "lint", "--no-config", "."];
    let (stdout, stderr) = run_in(&repo, &args);
    assert_links_refused(
        &args,
        &stdout,
        &stderr,
        &["leak.R", "sub/ext", "explicit.R"],
    );
    assert!(stdout.contains("0 issues"), "{stdout}");

    let args = [
        "--untrusted",
        "lint",
        "--no-config",
        "explicit.R",
        "sub/ext",
    ];
    let (stdout, stderr) = run_in(&repo, &args);
    assert_links_refused(&args, &stdout, &stderr, &["explicit.R", "sub/ext"]);

    let (stdout, _) = run_in(&repo, &["lint", "--no-config", "."]);
    for file in ["leak.R", "explicit.R", "sub/ext/inner.R"] {
        assert!(stdout.contains(file), "{file}: {stdout}");
    }
}

#[test]
fn untrusted_parse_skips_links_out_of_workspace() {
    let (_temp, repo) = linked_out_workspace();
    let args = ["--untrusted", "parse", "--no-config"];
    let (stdout, stderr) = run_in(&repo, &args);
    assert_links_refused(
        &args,
        &stdout,
        &stderr,
        &["leak.R", "sub/ext", "explicit.R"],
    );
    assert!(stdout.contains("\"path\":\"main.R\""), "{stdout}");

    // A named file still gets its document, an error one, so the output
    // lines up with the request.
    let output = Command::new(env!("CARGO_BIN_EXE_raven"))
        .current_dir(&repo)
        .args(["--untrusted", "parse", "--no-config", "explicit.R"])
        .env_remove("RAVEN_UNTRUSTED")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    assert!(!stdout.contains("EXPLICITTOKEN"), "{stdout}");
    assert!(stdout.contains("outside the workspace"), "{stdout}");
}

/// An explicit `--config` in a subdirectory moves lint's root there, but the
/// working directory stays readable: refusing it would pass CI with 0 issues.
#[test]
fn untrusted_lint_with_nested_config_still_lints_working_directory() {
    let temp = tempfile::tempdir().unwrap();
    fs::create_dir(temp.path().join("sub")).unwrap();
    fs::write(
        temp.path().join("sub/raven.toml"),
        "[linting]\nenabled = true\n",
    )
    .unwrap();
    fs::write(temp.path().join("a.R"), "x = 1\n").unwrap();
    let args = ["--untrusted", "lint", "--config", "sub/raven.toml", "."];
    let (stdout, stderr) = run_in(temp.path(), &args);
    assert!(stdout.contains("a.R"), "{stdout}");
    assert!(!stderr.contains("outside the workspace"), "{stderr}");
}
