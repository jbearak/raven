//! Exercise both project-controlled R entry points through the real CLI.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

fn assert_workspace_hooks(args: &[&str], env: Option<&str>, expected: bool) {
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
        "{args:?}: (renv/activate.R, packages.rPath)"
    );
}

#[test]
fn untrusted_flag_skips_workspace_hooks() {
    assert_workspace_hooks(&["--untrusted", "check", "a.R"], None, false);
}

#[test]
fn untrusted_env_skips_workspace_hooks() {
    assert_workspace_hooks(&["check", "a.R"], Some("1"), false);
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
        assert_workspace_hooks(&["check", "a.R"], Some("other"), true);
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
