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

/// Tokens that live only in files inside the workspace that no walk reads.
const UNWALKED_TOKENS: [&str; 4] = [
    "SEKRETGITTOKEN",
    "SEKRETENVTOKEN",
    "SEKRETIGNOREDTOKEN",
    "SEKRETDIRTOKEN",
];

/// A repository whose committed links stay inside it but lead to files the
/// walk never reads: `.git/config` (a pruned directory), `.env` (no R
/// extension), a gitignored `secrets.R`, and a directory link into `.git`.
/// `alias.R` links to an ordinary R file. Returns `(tempdir, workspace)`.
fn linked_in_workspace() -> (tempfile::TempDir, std::path::PathBuf) {
    use std::os::unix::fs::symlink;
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir_all(repo.join(".git")).unwrap();
    fs::create_dir_all(repo.join("R")).unwrap();
    fs::write(repo.join(".git/config"), "token = SEKRETGITTOKEN\n").unwrap();
    fs::write(repo.join(".git/stash.R"), "z = SEKRETDIRTOKEN\n").unwrap();
    fs::write(repo.join(".env"), "API_TOKEN=SEKRETENVTOKEN\n").unwrap();
    fs::write(repo.join(".gitignore"), "secrets.R\n").unwrap();
    fs::write(repo.join("secrets.R"), "s = SEKRETIGNOREDTOKEN\n").unwrap();
    fs::write(repo.join("R/real.R"), "v = UNDEFINEDALIAS\n").unwrap();
    symlink(".git/config", repo.join("leak.R")).unwrap();
    symlink(".env", repo.join("env.R")).unwrap();
    symlink("secrets.R", repo.join("ignored.R")).unwrap();
    symlink(".git", repo.join("gitdir")).unwrap();
    symlink("R/real.R", repo.join("alias.R")).unwrap();
    fs::write(repo.join("main.R"), "x <- 1\n").unwrap();
    (temp, repo)
}

fn assert_unwalked_refused(args: &[&str], stdout: &str, stderr: &str, links: &[&str]) {
    for token in UNWALKED_TOKENS {
        assert!(
            !stdout.contains(token) && !stderr.contains(token),
            "{args:?} leaked {token}:\n{stdout}\n{stderr}"
        );
    }
    assert_eq!(
        stderr.matches("untrusted mode skipped").count(),
        1,
        "{args:?}: {stderr}"
    );
    for link in links {
        assert!(
            stderr.contains(link),
            "{args:?} should name {link}: {stderr}"
        );
    }
}

/// A link that stays inside the workspace is read only when the walk would
/// read its target itself.
#[test]
fn untrusted_runs_skip_links_to_files_the_walk_skips() {
    let (_temp, repo) = linked_in_workspace();
    let all = ["leak.R", "env.R", "ignored.R", "gitdir"];
    let args = ["--untrusted", "check", "--no-config"];
    let (stdout, stderr) = run_in(&repo, &args);
    assert_unwalked_refused(&args, &stdout, &stderr, &all);
    assert!(stdout.contains("UNDEFINEDALIAS"), "{stdout}");

    let args = ["--untrusted", "check", "--no-config", "leak.R", "env.R"];
    let (stdout, stderr) = run_in(&repo, &args);
    assert_unwalked_refused(&args, &stdout, &stderr, &["leak.R", "env.R"]);

    let args = ["--untrusted", "lint", "--no-config", "."];
    let (stdout, stderr) = run_in(&repo, &args);
    assert_unwalked_refused(&args, &stdout, &stderr, &all);
    assert!(stdout.contains("alias.R"), "{stdout}");

    let args = ["--untrusted", "parse", "--no-config"];
    let (stdout, stderr) = run_in(&repo, &args);
    assert_unwalked_refused(&args, &stdout, &stderr, &all);
    assert!(stdout.contains("\"path\":\"alias.R\""), "{stdout}");

    // The fixture is meaningful: a trusted run reads every link.
    let (stdout, _) = run_in(&repo, &["check", "--no-config"]);
    for token in ["SEKRETGITTOKEN", "SEKRETENVTOKEN", "SEKRETIGNOREDTOKEN"] {
        assert!(stdout.contains(token), "{token}: {stdout}");
    }
}

/// A file the operator names inside a hidden directory is still checked: only
/// a link is held to what the walk reads.
#[test]
fn untrusted_check_reads_a_named_file_in_a_hidden_directory() {
    let temp = tempfile::tempdir().unwrap();
    fs::create_dir(temp.path().join(".github")).unwrap();
    fs::write(temp.path().join(".github/x.R"), "q <- NAMEDHIDDEN\n").unwrap();
    let args = ["--untrusted", "check", "--no-config", ".github/x.R"];
    let (stdout, stderr) = run_in(temp.path(), &args);
    assert!(stdout.contains("NAMEDHIDDEN"), "{stdout}");
    assert!(!stderr.contains("untrusted mode skipped"), "{stderr}");
}

/// A config that `raven lint` found by searching upward doesn't widen what it
/// reads: the working directory alone bounds it.
#[test]
fn untrusted_lint_with_discovered_ancestor_config_stays_in_working_directory() {
    use std::os::unix::fs::symlink;
    let temp = tempfile::tempdir().unwrap();
    let parent = temp.path().join("parent");
    let repo = parent.join("repo");
    fs::create_dir_all(parent.join("private")).unwrap();
    fs::create_dir_all(&repo).unwrap();
    fs::write(parent.join("raven.toml"), "[linting]\nenabled = true\n").unwrap();
    fs::write(parent.join("private/secret.R"), "s = 1\n").unwrap();
    symlink("../private/secret.R", repo.join("leak.R")).unwrap();
    fs::write(repo.join("main.R"), "x <- 1\n").unwrap();
    let args = ["--untrusted", "lint", "."];
    let (stdout, stderr) = run_in(&repo, &args);
    assert!(!stdout.contains("leak.R"), "{stdout}");
    assert!(
        stderr.contains("untrusted mode skipped") && stderr.contains("leak.R"),
        "{stderr}"
    );
}

/// A named file outside the workspace that the index walk never meets is
/// still named in the stderr note, beside its error document.
#[test]
fn untrusted_parse_notes_a_named_outside_file() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir_all(temp.path().join("outside")).unwrap();
    fs::create_dir_all(&repo).unwrap();
    fs::write(temp.path().join("outside/x.R"), "w <- 1\n").unwrap();
    fs::write(repo.join("main.R"), "x <- 1\n").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_raven"))
        .current_dir(&repo)
        .args(["--untrusted", "parse", "--no-config", "../outside/x.R"])
        .env_remove("RAVEN_UNTRUSTED")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    assert!(
        stderr.contains("untrusted mode skipped") && stderr.contains("x.R"),
        "{stderr}"
    );
}

#[test]
fn untrusted_graph_notes_skipped_links() {
    let (_temp, repo) = linked_out_workspace();
    let args = ["--untrusted", "graph", "--no-config"];
    let (stdout, stderr) = run_in(&repo, &args);
    assert_links_refused(
        &args,
        &stdout,
        &stderr,
        &["leak.R", "sub/ext", "explicit.R"],
    );
}

/// A discovered `raven.toml` or `.lintr` that is a link out of the workspace
/// or into `.git` is ignored, with the same note, so its text can't reach a
/// warning.
#[test]
fn untrusted_runs_ignore_linked_config_files() {
    use std::os::unix::fs::symlink;
    let temp = tempfile::tempdir().unwrap();
    let lintr_repo = temp.path().join("lintr");
    let toml_repo = temp.path().join("toml");
    fs::create_dir_all(lintr_repo.join(".git")).unwrap();
    fs::create_dir_all(&toml_repo).unwrap();
    fs::write(
        lintr_repo.join(".git/config"),
        "SEKRETLINTRTOKEN: x\nlinters: linters_with_defaults()\n",
    )
    .unwrap();
    symlink(".git/config", lintr_repo.join(".lintr")).unwrap();
    fs::write(temp.path().join("conf.toml"), "SEKRETTOMLTOKEN = 1\n").unwrap();
    symlink("../conf.toml", toml_repo.join("raven.toml")).unwrap();
    for (repo, token, link) in [
        (&lintr_repo, "SEKRETLINTRTOKEN", ".lintr"),
        (&toml_repo, "SEKRETTOMLTOKEN", "raven.toml"),
    ] {
        fs::write(repo.join("main.R"), "x <- 1\n").unwrap();
        for args in [
            &["--untrusted", "check"][..],
            &["--untrusted", "lint", "."],
            &["--untrusted", "parse"],
            &["--untrusted", "graph"],
        ] {
            let (stdout, stderr) = run_in(repo, args);
            assert!(
                !stdout.contains(token) && !stderr.contains(token),
                "{args:?} leaked {token}:\n{stdout}\n{stderr}"
            );
            assert!(
                stderr.contains("untrusted mode skipped") && stderr.contains(link),
                "{args:?}: {stderr}"
            );
        }
        // The fixture is meaningful: a trusted run reads the linked config.
        let (stdout, stderr) = run_in(repo, &["check"]);
        assert!(
            stdout.contains(token) || stderr.contains(token),
            "{token}: {stdout}\n{stderr}"
        );
    }
}

/// A link into a directory that `.gitignore` or `[workspace].exclude` drops
/// is refused like a link into `.git`, whether it names a file there or the
/// directory, and a named path is held to the link rule even through a
/// directory link or with a trailing slash.
#[test]
fn untrusted_runs_skip_links_into_excluded_directories() {
    use std::os::unix::fs::symlink;
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    for dir in [".git", "private", "vault"] {
        fs::create_dir_all(repo.join(dir)).unwrap();
    }
    fs::write(repo.join(".gitignore"), "private/\n").unwrap();
    fs::write(
        repo.join("raven.toml"),
        "[packages]\nenabled = false\n[workspace]\nexclude = [\"vault/**\"]\n",
    )
    .unwrap();
    fs::write(repo.join("private/s.R"), "s = SEKRETPRIVATE\n").unwrap();
    fs::write(repo.join("vault/v.R"), "v = SEKRETVAULT\n").unwrap();
    fs::write(repo.join(".git/stash.R"), "z = SEKRETDIRTOKEN\n").unwrap();
    symlink("private/s.R", repo.join("leak.R")).unwrap();
    symlink("private", repo.join("pdir")).unwrap();
    symlink("vault/v.R", repo.join("vleak.R")).unwrap();
    symlink("vault", repo.join("vdir")).unwrap();
    symlink(".git", repo.join("gitdir")).unwrap();
    fs::write(repo.join("main.R"), "x <- 1\n").unwrap();
    let tokens = ["SEKRETPRIVATE", "SEKRETVAULT", "SEKRETDIRTOKEN"];
    let check = |args: &[&str], links: &[&str]| {
        let (stdout, stderr) = run_in(&repo, args);
        for token in tokens {
            assert!(
                !stdout.contains(token) && !stderr.contains(token),
                "{args:?} leaked {token}:\n{stdout}\n{stderr}"
            );
        }
        for link in links {
            assert!(
                stderr.contains("untrusted mode skipped") && stderr.contains(link),
                "{args:?} should name {link}: {stderr}"
            );
        }
    };
    let walked = ["leak.R", "pdir", "vleak.R", "vdir", "gitdir"];
    check(&["--untrusted", "check"], &walked);
    check(&["--untrusted", "lint", "."], &walked);
    check(&["--untrusted", "parse"], &walked);
    let named = ["gitdir/", "gitdir/stash.R", "pdir/s.R", "vdir"];
    check(
        &[
            "--untrusted",
            "check",
            named[0],
            named[1],
            named[2],
            named[3],
        ],
        &named,
    );
    check(
        &[
            "--untrusted",
            "lint",
            named[0],
            named[1],
            named[2],
            named[3],
        ],
        &named,
    );
    check(
        &["--untrusted", "parse", "gitdir", "gitdir/stash.R"],
        &["gitdir"],
    );
}

/// A discovered config link must name a config file: `.lintr -> notes.txt`
/// in the same folder is ignored too.
#[test]
fn untrusted_runs_ignore_config_links_to_other_files() {
    use std::os::unix::fs::symlink;
    let temp = tempfile::tempdir().unwrap();
    fs::write(temp.path().join("notes.txt"), "SEKRETNOTES: x\n").unwrap();
    symlink("notes.txt", temp.path().join(".lintr")).unwrap();
    fs::write(temp.path().join("main.R"), "x <- 1\n").unwrap();
    let (stdout, stderr) = run_in(temp.path(), &["--untrusted", "check"]);
    assert!(
        !stdout.contains("SEKRETNOTES") && !stderr.contains("SEKRETNOTES"),
        "{stdout}\n{stderr}"
    );
    assert!(stderr.contains(".lintr"), "{stderr}");
}

/// A config link must point at the same kind of config file: `raven.toml ->
/// .lintr` is treated as absent rather than parsed as TOML.
#[test]
fn untrusted_runs_ignore_config_links_to_the_other_kind() {
    use std::os::unix::fs::symlink;
    let temp = tempfile::tempdir().unwrap();
    fs::write(
        temp.path().join(".lintr"),
        "linters: linters_with_defaults()\n",
    )
    .unwrap();
    symlink(".lintr", temp.path().join("raven.toml")).unwrap();
    fs::write(temp.path().join("main.R"), "x <- 1\n").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_raven"))
        .current_dir(temp.path())
        .args(["--untrusted", "check"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert!(stderr.contains("raven.toml"), "{stderr}");
}

/// The note names links the repository chose, so a control character in a
/// name is escaped like any other repository text on stderr.
#[test]
fn untrusted_note_escapes_control_characters_in_link_names() {
    use std::os::unix::fs::symlink;
    let (_temp, repo) = linked_out_workspace();
    symlink("../outside/credentials", repo.join("evil\u{1b}[2J.R")).unwrap();
    for args in [
        &["--untrusted", "check", "--no-config"][..],
        &["--untrusted", "lint", "--no-config", "."],
        &["--untrusted", "parse", "--no-config"],
        &["--untrusted", "graph", "--no-config"],
    ] {
        let (_, stderr) = run_in(&repo, args);
        assert!(
            stderr.contains("untrusted mode skipped"),
            "{args:?}: {stderr}"
        );
        assert!(!stderr.contains('\u{1b}'), "{args:?}: {stderr:?}");
    }
}

/// A `..` after a link is resolved through the link: with
/// `hop -> .git/nested`, `hop/../secret.R` opens `.git/secret.R`, a file the
/// operator reached by way of a committed link. Admission must see the link
/// before the `..` is collapsed. Naming `.git/secret.R` directly, with no link
/// on the way, is still the operator's choice.
#[test]
fn untrusted_runs_refuse_a_dot_dot_past_a_link() {
    use std::os::unix::fs::symlink;
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path();
    fs::create_dir_all(repo.join(".git/nested")).unwrap();
    fs::write(repo.join(".git/secret.R"), "s <- DOTDOTSECRET\n").unwrap();
    fs::write(repo.join("main.R"), "x <- 1\n").unwrap();
    symlink(".git/nested", repo.join("hop")).unwrap();
    for args in [
        &["--untrusted", "parse", "--no-config", "hop/../secret.R"][..],
        &["--untrusted", "parse", "--no-config", "hop/.."],
        &["--untrusted", "check", "--no-config", "hop/../secret.R"],
        &["--untrusted", "check", "--no-config", "hop/.."],
        &["--untrusted", "lint", "--no-config", "hop/../secret.R"],
    ] {
        let (stdout, stderr) = run_in(repo, args);
        assert!(
            !stdout.contains("DOTDOTSECRET") && !stderr.contains("DOTDOTSECRET"),
            "{args:?} leaked:\n{stdout}\n{stderr}"
        );
        assert!(
            stderr.contains("untrusted mode skipped") && stderr.contains("hop/.."),
            "{args:?}: {stderr}"
        );
    }
    let (stdout, _) = run_in(
        repo,
        &["--untrusted", "parse", "--no-config", ".git/secret.R"],
    );
    assert!(stdout.contains("DOTDOTSECRET"), "{stdout}");
}

/// A directory link to a folder the walk prunes (`deps -> node_modules`) or
/// to the workspace's parent (`up -> ..`) is refused by containment, so the
/// note names it, rather than being dropped silently by the walk's other
/// checks.
#[test]
fn untrusted_note_names_links_to_pruned_and_ancestor_directories() {
    use std::os::unix::fs::symlink;
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir_all(repo.join("node_modules")).unwrap();
    fs::write(repo.join("node_modules/m.R"), "m <- 1\n").unwrap();
    fs::write(repo.join("main.R"), "x <- 1\n").unwrap();
    symlink("node_modules", repo.join("deps")).unwrap();
    symlink("..", repo.join("up")).unwrap();
    for command in ["check", "parse", "graph"] {
        let args = ["--untrusted", command, "--no-config"];
        let (_, stderr) = run_in(&repo, &args);
        assert_eq!(
            stderr.matches("untrusted mode skipped").count(),
            1,
            "{args:?}: {stderr}"
        );
        assert!(
            stderr.contains("skipped 2 paths") && stderr.contains(": deps, up"),
            "{args:?} should name deps and up: {stderr}"
        );
    }
}

/// An `import::from()` module outside the workspace, reached by a relative
/// path, an absolute path, or a committed link, has its own `source()` calls
/// as its text: `raven graph` must not print their paths in either format.
/// A restricted run refuses all three paths.
#[test]
fn untrusted_graph_leaves_out_what_an_outside_module_sources() {
    use std::os::unix::fs::symlink;
    let temp = tempfile::tempdir().unwrap();
    let outside = temp.path().join("outside");
    let repo = temp.path().join("repo");
    fs::create_dir_all(&outside).unwrap();
    fs::create_dir_all(&repo).unwrap();
    for (module, marker) in [
        ("relative.R", "SECRETPATHREL"),
        ("absolute.R", "SECRETPATHABS"),
        ("linked.R", "SECRETPATHLINK"),
    ] {
        fs::write(
            outside.join(module),
            format!(
                "# raven: cd {marker}DIR\nsource(\"{marker}.R\")\n# raven: sourced-by {marker}BY.R\nf_{} <- function() 1\n",
                module.trim_end_matches(".R")
            ),
        )
        .unwrap();
    }
    symlink("../outside/linked.R", repo.join("linked.R")).unwrap();
    fs::write(
        repo.join("main.R"),
        format!(
            "import::from(\"../outside/relative.R\", f_relative)\n\
             import::from(\"{}\", f_absolute)\n\
             import::from(\"linked.R\", f_linked)\n",
            outside.join("absolute.R").display()
        ),
    )
    .unwrap();
    let markers = ["SECRETPATHREL", "SECRETPATHABS", "SECRETPATHLINK"];
    for format in ["text", "json"] {
        let args = ["--untrusted", "graph", "--no-config", "--format", format];
        let (stdout, stderr) = run_in(&repo, &args);
        for marker in markers {
            assert!(
                !stdout.contains(marker) && !stderr.contains(marker),
                "{args:?} leaked {marker}:\n{stdout}\n{stderr}"
            );
        }
        assert!(!stdout.contains("linked.R"), "{args:?}: {stdout}");
        assert!(!stdout.contains("relative.R"), "{args:?}: {stdout}");
    }
    // The fixture is meaningful: a trusted graph prints each module's calls.
    let (stdout, _) = run_in(&repo, &["graph", "--no-config", "--format", "json"]);
    for marker in markers {
        assert!(stdout.contains(marker), "{marker}: {stdout}");
    }
}

/// Run `raven <args>` in `ws/` of a tree with workspace files `ws_files` and
/// files `outside` in the sibling `out/` directory.
fn run_with_outside_files(
    ws_files: &[(&str, &str)],
    outside: &[(&str, &str)],
    args: &[&str],
) -> String {
    let tree = tempfile::tempdir().unwrap();
    let ws = tree.path().join("ws");
    fs::create_dir_all(&ws).unwrap();
    fs::create_dir_all(tree.path().join("out")).unwrap();
    fs::write(ws.join("raven.toml"), "[packages]\nenabled = false\n").unwrap();
    for (name, text) in ws_files {
        fs::write(ws.join(name), text).unwrap();
    }
    for (name, text) in outside {
        let path = tree.path().join("out").join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    let output = Command::new(env!("CARGO_BIN_EXE_raven"))
        .current_dir(&ws)
        .args(args)
        .env_remove("RAVEN_UNTRUSTED")
        .output()
        .unwrap();
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// Run `raven <args>` in `ws/` of a tree where `ws/main.R` sources
/// `../out/secret.R`, a file outside the workspace that defines `token`.
fn run_in_outside_source_workspace(args: &[&str]) -> String {
    run_with_outside_files(
        &[("main.R", "source(\"../out/secret.R\")\nprint(token)\n")],
        &[("secret.R", "token <- \"s3cr3t-value-123\"\n")],
        args,
    )
}

/// An untrusted run does not read a `source()` target that `..` takes outside
/// the workspace: its names stay undefined and the graph has no edge to it.
#[test]
fn untrusted_runs_do_not_read_sources_outside_the_workspace() {
    let check = run_in_outside_source_workspace(&["--untrusted", "check", "main.R"]);
    assert!(check.contains("token is not defined"), "{check}");
    assert!(
        check.contains("Path is outside workspace and is not read in restricted mode"),
        "{check}"
    );
    let graph = run_in_outside_source_workspace(&["--untrusted", "graph"]);
    assert!(!graph.contains("-> "), "{graph}");
    assert!(graph.contains("0 edge(s), 1 dropped"), "{graph}");
}

fn linked_source_workspace() -> (tempfile::TempDir, std::path::PathBuf) {
    use std::os::unix::fs::symlink;

    let tree = tempfile::tempdir().unwrap();
    let ws = tree.path().join("ws");
    let ext = tree.path().join("ext");
    fs::create_dir(&ws).unwrap();
    fs::create_dir(&ext).unwrap();
    fs::write(ext.join("helper.R"), "helper_fn <- function() 1\n").unwrap();
    symlink("../ext", ws.join("linked")).unwrap();
    (tree, ws)
}

#[test]
fn untrusted_check_refuses_sources_linked_outside_the_workspace() {
    let (tree, ws) = linked_source_workspace();
    fs::write(
        ws.join("main.R"),
        "source(\"linked/helper.R\")\nhelper_fn()\n",
    )
    .unwrap();

    let args = [
        "--untrusted",
        "check",
        "--no-config",
        "--format",
        "json",
        "--max-severity",
        "off",
    ];
    let (restricted, _) = run_in(&ws, &args);
    assert!(
        restricted.contains("unresolved-source-path"),
        "{restricted}"
    );
    assert!(
        restricted.contains("not read in restricted mode"),
        "{restricted}"
    );
    assert!(
        restricted.contains("helper_fn is not defined"),
        "{restricted}"
    );

    let (default_run, _) = run_in(&ws, &args[1..]);
    assert_eq!(default_run.trim(), "[]");

    // Even case correction must not reveal whether the outside file exists.
    fs::write(ws.join("case.R"), "source(\"LINKED/helper.R\")\n").unwrap();
    let (present, _) = run_in(&ws, &args);
    fs::remove_file(tree.path().join("ext/helper.R")).unwrap();
    let (missing, _) = run_in(&ws, &args);
    assert_eq!(missing, present);
}

/// The box base, tar_source directory, and Shiny root are all inside.
#[test]
fn untrusted_graph_skips_outside_links_in_box_tar_source_and_shiny() {
    let (_tree, ws) = linked_source_workspace();
    fs::create_dir(ws.join("R")).unwrap();
    std::os::unix::fs::symlink("../../ext/helper.R", ws.join("R/from_out.R")).unwrap();
    fs::write(
        ws.join("app.R"),
        "box::use(./linked/helper[helper_fn])\ntargets::tar_source(\"R\")\n",
    )
    .unwrap();

    let args = ["--untrusted", "graph", "--no-config"];
    let (restricted, _) = run_in(&ws, &args);
    assert!(!restricted.contains("-> "), "{restricted}");
    let (default_run, _) = run_in(&ws, &args[1..]);
    assert!(default_run.contains("(shiny,"), "{default_run}");
    assert!(default_run.contains("-> linked/helper.R"), "{default_run}");
    assert!(default_run.contains("-> R/from_out.R"), "{default_run}");
}

/// Trusted runs keep following `..` out of the workspace (a monorepo's
/// `../shared`), with the outside-workspace warning.
#[test]
fn trusted_runs_still_read_sources_outside_the_workspace() {
    let check = run_in_outside_source_workspace(&["check", "main.R"]);
    assert!(!check.contains("token is not defined"), "{check}");
    assert!(check.contains("Path is outside workspace: "), "{check}");
    assert!(!check.contains("not read"), "{check}");
    let graph = run_in_outside_source_workspace(&["graph"]);
    assert!(
        graph.contains("-> ") && graph.contains("secret.R"),
        "{graph}"
    );
}

/// A source directive, `tar_source()`, `box::use()`, `import::from()`, and
/// `# raven: sourced-by` reach outside files by other routes; an untrusted
/// run reads none of them.
#[test]
fn untrusted_runs_do_not_read_modules_or_parents_outside_the_workspace() {
    let ws_files = [
        (
            "main.R",
            "# raven: source ../out/b.R\nb()\ntargets::tar_source(\"../out/R\")\ntarget_helper()\n\
             box::use(../out/mod[...])\nf()\nimport::from(\"../out/imp.R\", g)\ng()\n",
        ),
        ("child.R", "# raven: sourced-by ../out/parent.R\nh()\n"),
    ];
    let outside = [
        ("b.R", "b <- function() 0\n"),
        ("R/t.R", "target_helper <- function() 0\n"),
        ("mod.R", "#' @export\nf <- function() 1\n"),
        ("imp.R", "g <- function() 2\n"),
        ("parent.R", "h <- function() 3\nsource(\"../ws/child.R\")\n"),
    ];
    let baseline_graph = run_with_outside_files(&ws_files, &outside, &["graph"]);
    assert_eq!(baseline_graph.matches("-> ").count(), 5, "{baseline_graph}");
    let graph = run_with_outside_files(&ws_files, &outside, &["--untrusted", "graph"]);
    assert!(!graph.contains("-> "), "{graph}");
    let check = run_with_outside_files(&ws_files, &outside, &["--untrusted", "check"]);
    for name in ["b", "target_helper", "f", "g", "h"] {
        assert!(
            check.contains(&format!(" {name} is not defined")),
            "{check}"
        );
    }
    for message in [
        "File '../out/b.R' referenced by source directive is outside workspace \
         and is not read in restricted mode",
        "Path is outside workspace and is not read in restricted mode: '../out/parent.R'",
    ] {
        assert!(check.contains(message), "{check}");
    }
}
