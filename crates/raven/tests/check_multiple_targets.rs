//! `raven check` with several targets reports each target's own diagnostics,
//! whatever the other targets load while they are checked.

use std::process::Command;
use tempfile::TempDir;

fn raven_binary() -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_BIN_EXE_raven"))
}

/// Checking `a.Rmd` installs `renv/driver.R` as a `tar_source()` provider
/// (`renv/` is skipped by the scan). The later `renv/driver.R` target must
/// still be checked, not skipped as if the parallel phase had handled it
/// (issue #1062).
#[test]
fn a_provider_installed_by_an_earlier_target_is_still_checked() {
    let temp = TempDir::new().unwrap();
    let root = temp.path();
    std::fs::create_dir_all(root.join("renv")).unwrap();
    std::fs::write(
        root.join("a.Rmd"),
        "```{r}\ntargets::tar_source(\"renv/driver.R\")\n```\n",
    )
    .unwrap();
    std::fs::write(root.join("renv/driver.R"), "x <- undefined_thing\n").unwrap();

    let output = Command::new(raven_binary())
        .args([
            "check",
            "--workspace",
            root.to_str().unwrap(),
            "--no-color",
            "a.Rmd",
            "renv/driver.R",
        ])
        .env("RUST_LOG", "error")
        .output()
        .expect("run raven check");
    let stdout = String::from_utf8(output.stdout).unwrap().replace('\\', "/");
    assert!(
        stdout.contains("renv/driver.R:1:6 warning: undefined_thing is not defined"),
        "{stdout}"
    );
    assert_eq!(output.status.code(), Some(1), "{stdout}");
}

fn check(root: &std::path::Path, targets: &[&str]) -> (String, Option<i32>) {
    let output = Command::new(raven_binary())
        .args(["check", "--workspace", root.to_str().unwrap(), "--no-color"])
        .args(targets)
        .env("RUST_LOG", "error")
        .output()
        .expect("run raven check");
    let stdout = String::from_utf8(output.stdout).unwrap().replace('\\', "/");
    (stdout, output.status.code())
}

/// Checking the provider as a target of its own must leave the edges an
/// earlier target gave it in place for later targets.
#[test]
fn checking_a_materialized_provider_keeps_its_edges_for_later_targets() {
    edges_survive_checking_the_provider("");
}

/// An oversized provider keeps only its artifacts in the index.
#[test]
fn checking_an_oversized_materialized_provider_keeps_its_edges() {
    edges_survive_checking_the_provider(&format!("# {}\n", "x".repeat(600_000)));
}

fn edges_survive_checking_the_provider(driver_padding: &str) {
    let temp = TempDir::new().unwrap();
    let root = temp.path();
    for dir in ["renv", "runtime"] {
        std::fs::create_dir_all(root.join(dir)).unwrap();
    }
    std::fs::write(
        root.join("a.Rmd"),
        "```{r}\n# raven: cd runtime\ntargets::tar_source(\"../renv/driver.R\", change_directory = FALSE)\n```\n",
    )
    .unwrap();
    std::fs::write(
        root.join("renv/driver.R"),
        format!("source(\"config.R\")\n{driver_padding}"),
    )
    .unwrap();
    std::fs::write(
        root.join("runtime/config.R"),
        "runtime_f <- function() 42\n",
    )
    .unwrap();
    std::fs::write(root.join("renv/config.R"), "other_f <- function() 17\n").unwrap();
    std::fs::write(
        root.join("z.Rmd"),
        "```{r}\n# raven: cd runtime\nsource(\"../renv/driver.R\")\nother_f()\n```\n",
    )
    .unwrap();

    let (baseline, code) = check(root, &["a.Rmd", "z.Rmd"]);
    assert!(baseline.contains("other_f is not defined"), "{baseline}");
    assert_eq!(code, Some(1), "{baseline}");

    let (stdout, code) = check(root, &["a.Rmd", "renv/driver.R", "z.Rmd"]);
    assert!(
        stdout.contains("z.Rmd:4:1 warning: other_f is not defined"),
        "{stdout}"
    );
    assert_eq!(code, Some(1), "{stdout}");
}

/// Reopening the provider must not drop the cached text a later target's
/// backward directive reads from it.
#[test]
fn checking_a_materialized_provider_keeps_its_text_for_later_targets() {
    let temp = TempDir::new().unwrap();
    let root = temp.path();
    std::fs::create_dir_all(root.join("renv")).unwrap();
    std::fs::write(
        root.join("a.Rmd"),
        "```{r}\ntargets::tar_source(\"renv/driver.R\")\n```\n",
    )
    .unwrap();
    std::fs::write(
        root.join("renv/driver.R"),
        "early <- 1\nrmarkdown::render(\"../z.Rmd\")\nlate <- 2\n",
    )
    .unwrap();
    std::fs::write(
        root.join("z.Rmd"),
        "```{r}\n# raven: sourced-by renv/driver.R match=\"render(\"\nearly + late\n```\n",
    )
    .unwrap();

    let (baseline, code) = check(root, &["a.Rmd", "z.Rmd"]);
    assert!(baseline.contains("late is not defined"), "{baseline}");
    assert_eq!(code, Some(1), "{baseline}");

    let (stdout, code) = check(root, &["a.Rmd", "renv/driver.R", "z.Rmd"]);
    assert!(stdout.contains("late is not defined"), "{stdout}");
    assert_eq!(code, Some(1), "{stdout}");
}

/// Two providers checked as targets: reopening the first must not drop the
/// text the second's backward directive infers its call site from.
#[test]
fn checking_one_provider_keeps_its_text_for_another_provider() {
    let temp = TempDir::new().unwrap();
    let root = temp.path();
    std::fs::create_dir_all(root.join("renv")).unwrap();
    std::fs::write(
        root.join("a.Rmd"),
        "```{r}\ntargets::tar_source(\"renv/driver.R\")\n```\n",
    )
    .unwrap();
    std::fs::write(
        root.join("renv/driver.R"),
        "y <- 1\nsource(\"renv/zchild.R\")\nz <- 2\n",
    )
    .unwrap();
    std::fs::write(
        root.join("renv/zchild.R"),
        "# raven: sourced-by driver.R\nprint(y)\nprint(z)\n",
    )
    .unwrap();

    let (baseline, _) = check(root, &["a.Rmd", "renv/zchild.R"]);
    assert!(
        baseline.contains("renv/zchild.R:3:7 warning: z is not defined"),
        "{baseline}"
    );

    let (stdout, code) = check(root, &["a.Rmd", "renv/driver.R", "renv/zchild.R"]);
    assert!(
        stdout.contains("renv/zchild.R:3:7 warning: z is not defined"),
        "{stdout}"
    );
    assert_eq!(code, Some(1), "{stdout}");
}

/// An oversized file from the scan keeps only artifacts too, but it is not a
/// provider, so ordinary targets keep their order around it.
#[test]
fn an_oversized_scanned_target_is_not_deferred() {
    let temp = TempDir::new().unwrap();
    let root = temp.path();
    std::fs::create_dir_all(root.join("renv")).unwrap();
    std::fs::write(
        root.join("a.R"),
        format!("source(\"renv/driver.R\")\n# {}\n", "x".repeat(600_000)),
    )
    .unwrap();
    std::fs::write(
        root.join("renv/driver.R"),
        "early <- 1\nrmarkdown::render(\"../z.Rmd\")\nlate <- 2\n",
    )
    .unwrap();
    std::fs::write(
        root.join("z.Rmd"),
        "```{r}\n# raven: sourced-by renv/driver.R match=\"render(\"\nearly\n```\n",
    )
    .unwrap();

    let (stdout, code) = check(root, &["a.R", "z.Rmd"]);
    assert!(!stdout.contains("early is not defined"), "{stdout}");
    assert_eq!(code, Some(0), "{stdout}");
}
