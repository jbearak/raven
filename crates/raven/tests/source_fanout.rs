//! Cyclic scope budgets and source-order diagnostics (#978).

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

fn check(root: &std::path::Path) -> String {
    check_files(root, &["."])
}

fn check_files(root: &std::path::Path, args: &[&str]) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_raven"))
        .current_dir(root)
        .args(["check", "--no-color", "--workspace", "."])
        .args(args)
        .output()
        .unwrap();
    assert!(matches!(output.status.code(), Some(0 | 1)), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

fn check_cycle(root: &std::path::Path, expected: usize, truncated: bool) {
    let stdout = check(root);
    assert_eq!(
        stdout.matches("Circular dependency:").count(),
        expected,
        "{stdout}"
    );
    assert!(!stdout.contains("[undefined-variable]"), "{stdout}");
    assert_eq!(stdout.contains("cyclic source()"), truncated, "{stdout}");
}

#[test]
fn guarded_cycle_keeps_call_positions_and_working_directory() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir(root.join("sub")).unwrap();
    for (file, code) in [
        (
            "a.R",
            "# raven: cd sub\nearly <- from_b\nif (!exists('helper_b')) source('b.R')\n\
             late <- from_b + helper_b(1) + from_c\nbad <- never_defined\n",
        ),
        ("b.R", "wrong_directory <- 3\n"),
        (
            "sub/b.R",
            "source('../a.R')\nsource('c.R')\nfrom_b <- 1\nhelper_b <- function(x) x\n",
        ),
        ("sub/c.R", "from_c <- 2\n"),
    ] {
        std::fs::write(root.join(file), code).unwrap();
    }
    let stdout = check_files(root, &["a.R"]);
    assert!(
        stdout.contains("'from_b' is used before it's available (sourced on line 3)"),
        "{stdout}"
    );
    assert!(stdout.contains("never_defined is not defined"), "{stdout}");
    assert!(!stdout.contains("a.R:4:"), "{stdout}");
    assert!(!stdout.contains("cyclic source()"), "{stdout}");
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

fn mutual_sources(count: usize) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for i in 0..count {
        let mut code = format!("v{i} <- {i}\n");
        for j in 0..count {
            if i != j {
                writeln!(code, "source(\"f{j}.R\")").unwrap();
            }
        }
        // Cutoff tests read this competing binding in the caller so the
        // winning provider is observable outside the cycle.
        writeln!(code, "shared <- v{i}").unwrap();
        std::fs::write(dir.path().join(format!("f{i}.R")), code).unwrap();
    }
    dir
}

#[test]
fn depth_limited_cycle_with_only_local_uses_needs_no_budget_note() {
    let dir = mutual_sources(10);
    std::fs::write(
        dir.path().join("raven.toml"),
        "[crossFile]\nmaxChainDepth = 4\n",
    )
    .unwrap();
    check_cycle(dir.path(), 10, false);
}

#[test]
fn cyclic_cutoff_still_follows_later_acyclic_sources() {
    let dir = mutual_sources(10);
    std::fs::write(
        dir.path().join("main.R"),
        "source(\"f0.R\")\nsource(\"end.R\")\nprint(after_cycle + shared)\n",
    )
    .unwrap();
    std::fs::write(dir.path().join("end.R"), "source(\"tail.R\")\n").unwrap();
    std::fs::write(dir.path().join("tail.R"), "after_cycle <- 1\n").unwrap();
    check_cycle(dir.path(), 10, true);
}

#[test]
fn late_cutoff_withholds_earlier_undefined_findings_only() {
    let dir = mutual_sources(10);
    // Target reads produce an undefined-variable finding before the scope walk.
    std::fs::write(
        dir.path().join("_targets.R"),
        "source(\"f0.R\")\nprint(unresolved_name + shared)\ntargets::tar_read(missing_target)\n\
         list(targets::tar_target(known_target, 1))\nsource(\"absent.R\")\n",
    )
    .unwrap();
    let stdout = check(dir.path());
    assert!(stdout.contains("cyclic source()"), "{stdout}");
    assert!(stdout.contains("[unresolved-source-path]"), "{stdout}");
    assert!(!stdout.contains("[undefined-variable]"), "{stdout}");
}

fn mutual_sources_with_empty_library(count: usize) -> tempfile::TempDir {
    let dir = mutual_sources(count);
    let root = dir.path();
    // Give Raven a known, empty library even on machines without R.
    std::fs::create_dir(root.join("lib")).unwrap();
    std::fs::write(
        root.join("raven.toml"),
        format!(
            "[packages]\nadditionalLibraryPaths = [{:?}]\nrPath = {:?}\n",
            root.join("lib"),
            root.join("no-such-R")
        ),
    )
    .unwrap();
    dir
}

fn conditional_loader_cycle() -> tempfile::TempDir {
    let dir = mutual_sources_with_empty_library(7);
    let root = dir.path();
    std::fs::write(root.join("g.R"), "source(\"g.R\")\nlibrary(shiny)\n").unwrap();
    std::fs::write(
        root.join("main.R"),
        format!(
            "# raven: ignore-file[undefined-variable]\n{}source(\"g.R\")\n\
             reactive({{library(pacman)}}) # raven: ignore[package-not-installed]\n\
             p_load(zzzzNonexistentPackage)\n",
            "source(\"f0.R\")\n".repeat(3)
        ),
    )
    .unwrap();
    dir
}

#[test]
fn truncated_loader_cannot_report_a_missing_package() {
    let dir = conditional_loader_cycle();
    std::fs::write(dir.path().join("other.R"), "library(zzzzControlPackage)\n").unwrap();
    let stdout = check_files(dir.path(), &["--report-uninstalled", "main.R", "other.R"]);
    assert!(stdout.contains("cyclic source()"), "{stdout}");
    assert!(stdout.contains("other.R:1:1 warning:"), "{stdout}");
    assert_eq!(
        stdout.matches("[package-not-installed]").count(),
        1,
        "{stdout}"
    );
}

#[test]
fn truncated_loader_cannot_affect_another_files_metadata_warning() {
    let dir = conditional_loader_cycle();
    std::fs::write(
        dir.path().join("other.R"),
        "library(zzzzControlPackage)\nunknown_b\n",
    )
    .unwrap();
    let stdout = check_files(dir.path(), &["--report-uninstalled", "main.R", "other.R"]);
    assert!(stdout.contains("unknown_b is not defined"), "{stdout}");
    assert!(stdout.contains("cyclic source()"), "{stdout}");
    let (_, warning) = stdout
        .split_once("couldn't load exported symbols for ")
        .unwrap_or_else(|| panic!("{stdout}"));
    assert!(warning.contains("zzzzControlPackage"), "{stdout}");
    assert!(!stdout.contains("zzzzNonexistentPackage"), "{stdout}");
}

#[test]
fn conditional_package_probes_share_one_file_budget() {
    let dir = mutual_sources_with_empty_library(6);
    std::fs::write(dir.path().join("other.R"), "unknown_b\n").unwrap();
    let check_loads = |n| {
        let code = "library(pacman)\nsource(\"f0.R\")\n".to_owned()
            + &"p_load(zzzzFirstPackage)\n".repeat(n)
            + "p_load(zzzzLastPackage)\n";
        std::fs::write(dir.path().join("main.R"), code).unwrap();
        check_files(dir.path(), &["--report-uninstalled", "main.R", "other.R"])
    };
    let short = check_loads(1);
    assert!(
        short.contains("'zzzzLastPackage' [package-not-installed]"),
        "{short}"
    );
    assert!(!short.contains("cyclic source()"), "{short}");
    let long = check_loads(60);
    assert!(long.contains("cyclic source()"), "{long}");
    assert!(long.contains("zzzzFirstPackage"), "{long}");
    assert!(!long.contains("zzzzLastPackage"), "{long}");
}

#[test]
fn truncated_cycle_cannot_hide_a_leaf_and_blame_the_caller() {
    let dir = tempfile::tempdir().unwrap();
    // f2 is outside the cycle. Reaching lv0 in leaf0 requires crossing it.
    for (name, code) in [
        (
            "f0",
            "source(\"leaf0.R\")\nsource(\"f1.R\")\nsource(\"f1.R\")",
        ),
        (
            "f1",
            "source(\"f3.R\")\nsource(\"f9.R\")\nsource(\"f7.R\", local = TRUE)",
        ),
        (
            "f2",
            "source(\"leaf1.R\")\nsource(\"f4.R\")\nif (!exists(\"v2\")) source(\"f5.R\")\nprint(v3 + lv0)\nsource(\"leaf2.R\")\nsource(\"f0.R\")",
        ),
        ("f3", "source(\"f9.R\")\nsource(\"f5.R\")"),
        ("f4", "source(\"f7.R\")\nsource(\"leaf0.R\")"),
        (
            "f5",
            "source(\"leaf0.R\")\nsource(\"f6.R\")\nlibrary(tools)\nif (!exists(\"v3\")) source(\"f9.R\")\nif (!exists(\"v3\")) source(\"f0.R\")\nsource(\"f8.R\")",
        ),
        ("f6", "source(\"leaf2.R\")"),
        (
            "f7",
            "source(\"leaf0.R\")\nsource(\"leaf1.R\")\nsource(\"f3.R\")",
        ),
        (
            "f8",
            "source(\"leaf1.R\")\nsource(\"f4.R\")\nsource(\"f3.R\")",
        ),
        ("f9", "source(\"leaf2.R\")"),
        ("leaf0", "lv0 <- 0\nsource(\"leaf1.R\")"),
        ("leaf1", "library(grid)\nsource(\"leaf2.R\")"),
        ("leaf2", "library(splines)"),
    ] {
        // Unrelated definitions make each visit costly enough to exhaust
        // the budget, which this graph's short files alone don't.
        let mut code = format!("{code}\n");
        if name.starts_with('f') {
            for i in 0..600 {
                writeln!(code, "pad_{name}_{i} <- {i}").unwrap();
            }
        }
        std::fs::write(dir.path().join(format!("{name}.R")), code).unwrap();
    }
    check_cycle(dir.path(), 7, true);
}

#[test]
fn cyclic_helpers_resolve_without_blaming_later_sources() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("config.R"), "cfg <- list(n = 1)\n").unwrap();
    let names = ["load", "clean", "model", "plot", "report", "utils"];
    for (i, name) in names.iter().enumerate() {
        let next = names[(i + 1) % names.len()];
        let mut code =
            format!("source(\"config.R\")\n{name}_data <- function(x) {next}_data(x) + {i}\n");
        for other in names {
            if other != *name {
                writeln!(code, "source(\"{other}.R\")").unwrap();
            }
        }
        std::fs::write(dir.path().join(format!("{name}.R")), code).unwrap();
    }
    check_cycle(dir.path(), 6, false);
}

#[test]
fn selective_module_cycle_does_not_spend_scope_budget() {
    let dir = tempfile::tempdir().unwrap();
    let write = |name: &str, code: &str| std::fs::write(dir.path().join(name), code).unwrap();
    write("main.R", "source(\"a.R\")\nprint(final_val)\n");
    write(
        "a.R",
        &("source(\"b.R\")\n".repeat(20) + "source(\"late.R\")\n"),
    );
    write("b.R", &"source(\"c.R\")\n".repeat(20));
    write("c.R", &"source(\"d.R\")\n".repeat(20));
    write("d.R", "external_reader <- function() {box::use(./a)}\n");
    write("late.R", "source(\"d.R\")\nfinal_val <- 2\n");
    // The dependency check still reports a cycle for each of the five files.
    check_cycle(dir.path(), 5, false);
}

#[test]
fn provenance_queries_share_one_file_budget() {
    let dir = mutual_sources(6);
    std::fs::write(dir.path().join("tail.R"), "future_export <- 2\n").unwrap();
    let main = dir.path().join("main.R");
    let mut code =
        String::from("source(\"f0.R\")\nprint(future_export + shared)\nsource(\"tail.R\")\n");
    std::fs::write(&main, &code).unwrap();
    let single = check(dir.path());
    assert!(single.contains("used before it's available"), "{single}");
    assert!(!single.contains("cyclic source()"), "{single}");

    // Each pre-call query fits on its own. Together they exhaust the budget.
    code.push_str(&"source(\"tail.R\")\n".repeat(30));
    code.push_str("another_missing # raven: expect[undefined-variable]\n");
    std::fs::write(main, code).unwrap();
    std::fs::write(dir.path().join("other.R"), "unrelated_missing\n").unwrap();
    let stdout = check(dir.path());
    assert!(stdout.contains("cyclic source()"), "{stdout}");
    assert!(!stdout.contains("future_export"), "{stdout}");
    assert!(!stdout.contains("[unused-suppression]"), "{stdout}");
    assert!(
        stdout.contains("unrelated_missing is not defined"),
        "{stdout}"
    );
}

#[test]
fn same_line_local_use_needs_no_budget_note() {
    let dir = mutual_sources(10);
    let mut code = String::new();
    for j in 1..10 {
        writeln!(code, "source(\"f{j}.R\")").unwrap();
    }
    code.push_str("v0 <- 0; w0 <- v0\n");
    std::fs::write(dir.path().join("f0.R"), code).unwrap();
    check_cycle(dir.path(), 10, false);
}
