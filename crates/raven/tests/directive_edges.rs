//! The graph and diagnostics Raven builds for files whose `# raven:`
//! directives repeat, conflict with `source()` calls, and name one another.
//!
//! The expected output was recorded from the code before directive edges were
//! indexed by relationship (rather than compared pairwise) and removed in one
//! pass per list; any difference is a behavior change.

use std::path::Path;
use std::process::Command;

const FILES: &[(&str, &str)] = &[
    (
        "raven.toml",
        r#"[packages]
enabled = false
"#,
    ),
    (
        "main.R",
        r#"# raven: source a.R
# raven: source a.R
# raven: source b.R line=6
# raven: source c.R line=eof
# raven: source sub/s.R
source("b.R")
source("a.R")
source("a.R")
source("c.R")
source("c.R")
source("d.R"); source("d.R")
# raven: sourced-by parent.R
# raven: sourced-by parent.R line=3
# raven: sourced-by parent2.R match="main"
# raven: sourced-by parent.R
# raven: sourced-by main.R
# raven: run e.R
# raven: include f.R
source("sub/s.R")
# raven: var zz
# raven: ignore-next
undefined_thing
y <- missing_one # raven: ignore
print(zz)
"#,
    ),
    (
        "e.R",
        "e <- 1\r\nsource(\"a.R\")\r\n# raven: ignore-next\r\nbad1\r\nbad2 # raven: ignore\r\nbad3\r\n",
    ),
    (
        "a.R",
        r#"a <- 1
"#,
    ),
    (
        "b.R",
        r#"b <- 1
"#,
    ),
    (
        "c.R",
        r#"c <- 1
"#,
    ),
    (
        "d.R",
        r#"d <- 1
"#,
    ),
    (
        "f.R",
        r#"f <- 1
"#,
    ),
    (
        "sub/s.R",
        r#"s <- 1
"#,
    ),
    (
        "parent.R",
        r#"p <- 1
q <- 2
source("main.R")
source("child.R")
source("main.R")
"#,
    ),
    (
        "parent2.R",
        r#"x <- 1
source("main.R") # main
"#,
    ),
    (
        "child.R",
        r#"# raven: sourced-by main.R
# raven: sourced-by parent.R
# raven: sourced-by parent.R
# raven: sourced-by nowhere.R
# raven: sourced-by child.R
print(main_thing)
"#,
    ),
];

fn workspace() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for (name, contents) in FILES {
        let path = dir.path().join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    }
    dir
}

fn run(root: &Path, args: &[&str]) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_raven"))
        .current_dir(root)
        .args(args)
        .output()
        .unwrap();
    assert!(matches!(output.status.code(), Some(0 | 1)), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn repeated_and_conflicting_directives_keep_their_edges() {
    let dir = workspace();
    assert_eq!(
        run(dir.path(), &["graph"]),
        r#"child.R:- -> child.R (source, backward_directive)
e.R:2:1 -> a.R (source, call, global)
main.R:1:1 -> a.R (source, directive, global)
main.R:2:1 -> a.R (source, directive, global)
main.R:5:1 -> sub/s.R (source, directive, global)
main.R:6:1 -> b.R (source, directive, global)
main.R:7:1 -> a.R (source, call, global)
main.R:8:1 -> a.R (source, call, global)
main.R:9:1 -> c.R (source, call, global)
main.R:10:1 -> c.R (source, call, global)
main.R:11:1 -> d.R (source, call, global)
main.R:11:16 -> d.R (source, call, global)
main.R:17:1 -> e.R (source, directive, global)
main.R:18:1 -> f.R (source, directive, global)
main.R:19:1 -> sub/s.R (source, call, global)
main.R:- -> child.R (source, backward_directive)
main.R:- -> c.R (source, directive, global)
nowhere.R:- -> child.R (source, backward_directive, missing)
parent.R:3:1 -> main.R (source, call, global)
parent.R:4:1 -> child.R (source, backward_directive)
parent.R:4:1 -> child.R (source, call, global)
parent.R:5:1 -> main.R (source, call, global)
parent2.R:2:1 -> main.R (source, call, global)

Dropped:
child.R:3:1 parent.R (duplicate)
main.R:6:1 b.R (superseded)

23 edge(s), 2 dropped, 12 file(s)
"#
    );
}

/// The same files without the `line=eof` directive, so the output matches the
/// diagnostics recorded before this change. No redundant-directive hint
/// appears: each directive here comes before its `source()` call, and a
/// directive is redundant only after one.
#[test]
fn repeated_and_conflicting_directives_keep_their_diagnostics() {
    let dir = workspace();
    let main = dir.path().join("main.R");
    let code = std::fs::read_to_string(&main).unwrap();
    let code = code.replace("# raven: source c.R line=eof", "# c.R is sourced below");
    std::fs::write(&main, code).unwrap();

    let expected = r#"child.R:1:1 error: Circular dependency: child.R sources this file []
child.R:4:1 warning: Parent file not found: 'nowhere.R' [unresolved-source-path]
child.R:6:7 warning: main_thing is not defined [undefined-variable]
e.R:6:1 warning: bad3 is not defined [undefined-variable]
4 issues (1 errors, 3 warnings, 0 infos, 0 hints, 0 notes)
"#;
    assert_eq!(run(dir.path(), &["check", "--no-color", "."]), expected);
    // One file checked alone is indexed, then updated again from disk.
    for file in ["main.R", "child.R"] {
        let expected: String = expected
            .lines()
            .filter(|line| line.starts_with(file))
            .map(|line| format!("{line}\n"))
            .collect();
        let stdout = run(dir.path(), &["check", "--no-color", file]);
        assert!(stdout.starts_with(&expected), "{file}: {stdout}");
    }
}
