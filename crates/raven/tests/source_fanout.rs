//! A small source cycle must not cut off unrelated parent prefixes (#978).

use std::fmt::Write;
use std::process::Command;

fn check_steps(count: usize, prelude: &str, step_source: &str, term: &str, files: &[(&str, &str)]) {
    let dir = tempfile::tempdir().unwrap();
    let write = |name: &str, code: &str| std::fs::write(dir.path().join(name), code).unwrap();
    for (name, code) in files {
        write(name, code);
    }
    let mut main = prelude.to_owned();
    for i in 1..=count {
        writeln!(main, "source(\"s{i}.R\")").unwrap();
        let previous = if i == 1 {
            String::new()
        } else {
            format!("out_{} + ", i - 1)
        };
        write(
            &format!("s{i}.R"),
            &format!("source(\"{step_source}\")\nout_{i} <- {previous}{term}\n"),
        );
    }
    writeln!(main, "print(out_{count})").unwrap();
    write("main.R", &main);

    check_cycle(dir.path(), 2, false);
}

fn check_cycle(root: &std::path::Path, expected: usize, truncated: bool) {
    let output = Command::new(env!("CARGO_BIN_EXE_raven"))
        .current_dir(root)
        .args(["check", ".", "--no-color"])
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_eq!(
        stdout.matches("Circular dependency:").count(),
        expected,
        "{stdout}"
    );
    assert!(!stdout.contains("[undefined-variable]"), "{stdout}");
    assert_eq!(stdout.contains("cyclic source()"), truncated, "{stdout}");
}

#[test]
fn guarded_cycle_beside_shared_config() {
    check_steps(
        30,
        "source(\"utils.R\")\n",
        "config.R",
        "cfg + h1()",
        &[
            (
                "utils.R",
                "UTILS_LOADED <- TRUE\nif (!exists(\"h1\")) source(\"h1.R\")\n",
            ),
            (
                "h1.R",
                "if (!exists(\"UTILS_LOADED\")) source(\"utils.R\")\nh1 <- function() 1\n",
            ),
            ("config.R", "cfg <- 1\n"),
        ],
    );
}

#[test]
fn cyclic_hub_shared_by_forty_steps() {
    check_steps(
        40,
        "",
        "utils.R",
        "h1()",
        &[
            ("utils.R", "source(\"h1.R\")\n"),
            ("h1.R", "source(\"utils.R\")\nh1 <- function() 1\n"),
        ],
    );
}

fn mutual_sources() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for i in 0..10 {
        let mut code = format!("v{i} <- {i}\n");
        for j in 0..10 {
            if i != j {
                writeln!(code, "source(\"f{j}.R\")").unwrap();
            }
        }
        writeln!(code, "w{i} <- v{i}").unwrap();
        std::fs::write(dir.path().join(format!("f{i}.R")), code).unwrap();
    }
    dir
}

#[test]
fn depth_limited_cycle_with_only_local_uses_needs_no_budget_note() {
    let dir = mutual_sources();
    std::fs::write(
        dir.path().join("raven.toml"),
        "[crossFile]\nmaxChainDepth = 4\n",
    )
    .unwrap();
    check_cycle(dir.path(), 10, false);
}

#[test]
fn cyclic_cutoff_still_follows_later_acyclic_sources() {
    let dir = mutual_sources();
    std::fs::write(
        dir.path().join("main.R"),
        "source(\"f0.R\")\nsource(\"end.R\")\nprint(after_cycle)\n",
    )
    .unwrap();
    std::fs::write(dir.path().join("end.R"), "source(\"tail.R\")\n").unwrap();
    std::fs::write(dir.path().join("tail.R"), "after_cycle <- 1\n").unwrap();
    check_cycle(dir.path(), 10, true);
}
