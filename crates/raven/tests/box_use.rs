//! End-to-end `raven check` coverage for static `box::use()` imports.
//!
//! These fixtures verify that the CLI consumes the same selective-import scope,
//! export privacy, path diagnostics, and revalidation-ready metadata as the LSP.

use std::process::Command;

fn raven_binary() -> std::path::PathBuf {
    let mut path = std::env::current_exe().unwrap();
    path.pop();
    path.pop();
    path.push("raven");
    path
}

fn run_check(workspace: &std::path::Path) -> String {
    run_check_with_env(workspace, None)
}

fn run_check_with_env(workspace: &std::path::Path, box_path: Option<&std::path::Path>) -> String {
    let mut command = Command::new(raven_binary());
    command.env_remove("R_BOX_PATH");
    if let Some(path) = box_path {
        command.env("R_BOX_PATH", path);
    }
    let output = command
        .args(["check", "--workspace"])
        .arg(workspace)
        .args(["--max-severity", "off", "--no-color"])
        .output()
        .expect("failed to execute raven check");
    let code = output.status.code();
    assert!(
        matches!(code, Some(0) | Some(1)),
        "raven check did not complete cleanly (exit {code:?}).\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    String::from_utf8_lossy(&output.stdout).to_string()
}

#[test]
fn static_search_inputs_resolve_external_modules_and_reexports() {
    for input in ["config", "environment", "profile"] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project");
        let shared = dir.path().join("shared");
        std::fs::create_dir_all(root.join("scripts")).unwrap();
        std::fs::create_dir_all(shared.join("org/api")).unwrap();
        std::fs::write(
            shared.join("org/math.R"),
            "box::export(add)\nadd <- function(x, y) x + y\n",
        )
        .unwrap();
        std::fs::write(
            shared.join("org/api/__init__.R"),
            "#' @export\nbox::use(org/math[sum_values = add])\n",
        )
        .unwrap();
        std::fs::write(root.join("scripts/main.R"), "box::use(org/api[sum_values], org/math)\nsum_values(1, 2)\nmath$add(1, 2)\nbox::use(org/math[missing])\n").unwrap();
        std::fs::write(
            root.join("raven.toml"),
            "[packages]\nenabled=false\nrprofilePrelude=false\n",
        )
        .unwrap();
        std::fs::create_dir_all(root.join("tests/testthat")).unwrap();
        std::fs::write(
            root.join("tests/testthat/test-module.R"),
            "box::use(org/math)\nmath$add(1, 2)\n",
        )
        .unwrap();
        match input {
            "config" => std::fs::write(root.join("raven.toml"), "[box]\nsearchPaths = ['../shared']\n[packages]\nenabled=false\nrprofilePrelude=false\n").unwrap(),
            "profile" => std::fs::write(root.join(".Rprofile"), "options(box.path='../shared')\n").unwrap(),
            _ => {}
        }
        let output =
            run_check_with_env(&root, (input == "environment").then_some(shared.as_path()));
        assert!(
            !output.contains("box-module-not-found"),
            "{input}: {output}"
        );
        assert!(
            !output.contains("sum_values is not defined"),
            "{input}: {output}"
        );
        assert!(!output.contains("math is not defined"), "{input}: {output}");
        assert!(
            output.contains("box-export-not-found"),
            "{input}: external module exports must be loaded: {output}"
        );
    }
}

#[test]
fn static_local_imports_resolve_and_preserve_privacy() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("mod.r"),
        "box::export(public)\npublic <- function() 1\nprivate <- function() 2\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("main.R"),
        "box::use(./mod, ./mod[attached = public])\n\
         value <- mod$public() + attached()\n\
         leaked <- private()\n\
         mod$typo()\n",
    )
    .unwrap();

    let output = run_check(dir.path());
    assert!(
        !output.contains("mod is not defined")
            && !output.contains("public is not defined")
            && !output.contains("attached is not defined"),
        "static box namespace and attached bindings must resolve in raven check:\n{output}"
    );
    assert!(
        output.contains("private is not defined"),
        "a non-exported module binding must not leak into the importer:\n{output}"
    );
    assert!(
        output.contains(
            "main.R:4:5 warning: 'typo' is not exported by box import 'mod' [box-export-not-found]"
        ),
        "{output}"
    );
}

#[test]
fn a_sourced_file_that_may_rebind_a_module_name_ends_member_checks() {
    let dir = tempfile::tempdir().unwrap();
    let write = |name: &str, code: &str| std::fs::write(dir.path().join(name), code).unwrap();
    write("births.R", "#' @export\nload <- function() 1\n");
    write("data.R", "births <- list(year = 1)\n");
    write(
        "main.R",
        "box::use(./births)\nf <- function() births$year\nbirths$typo\nsource('data.R')\nbirths$year\n",
    );
    write("setup.R", "if (test) box::use(births = ./data)\n");
    write(
        "maybe.R",
        "box::use(./births)\nsource('setup.R')\nbirths$year\n",
    );
    // Importing the same module again changes nothing.
    write("helper.R", "box::use(./births)\n");
    write("nested.R", "source('helper.R')\n");
    write(
        "same.R",
        "box::use(./births)\nsource('nested.R')\nbirths$typo\n",
    );

    let output = run_check(dir.path());
    let mut found: Vec<_> = output
        .lines()
        .filter(|line| line.contains("box-export-not-found"))
        .filter_map(|line| line.split(" warning").next())
        .collect();
    found.sort_unstable();
    assert_eq!(found, ["main.R:3:8", "same.R:3:8"], "{output}");
}

#[test]
fn missing_module_and_complete_export_absence_are_reported() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("mod.r"),
        "box::export(public)\npublic <- 1\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("main.R"),
        "box::use(./mod[missing])\nbox::use(./absent)\n",
    )
    .unwrap();

    let output = run_check(dir.path());
    assert!(
        output.contains("box-export-not-found"),
        "a name absent from a complete export set must be reported:\n{output}"
    );
    assert!(
        output.contains("box-module-not-found"),
        "an unresolved static local module must be reported:\n{output}"
    );
}

/// Writes `files` to a new workspace and runs `raven check` on it.
fn check_files(files: &[(&str, &str)]) -> String {
    let dir = tempfile::tempdir().unwrap();
    for (name, code) in files {
        std::fs::write(dir.path().join(name), code).unwrap();
    }
    run_check(dir.path())
}

#[test]
fn only_box_modules_may_import_each_other() {
    let boxed = check_files(&[
        (
            "a.R",
            "box::use(./b)\n#' @export\nf <- function() b$g()\n#' @export\nk <- function() 1\n",
        ),
        ("b.R", "box::use(./a)\n#' @export\ng <- function() a$k()\n"),
    ]);
    assert!(boxed.contains("0 issues"), "{boxed}");

    let sourced = check_files(&[("main.R", "source('b.R')\n"), ("b.R", "box::use(./main)\n")]);
    assert!(sourced.contains("0 issues"), "{sourced}");

    // R stops here: the import package doesn't allow it.
    let imported = check_files(&[
        ("a.R", "import::from('b.R', g)\nf <- function() g()\n"),
        ("b.R", "import::from('a.R', f)\ng <- function() f()\n"),
    ]);
    assert_eq!(
        imported.matches("Circular dependency").count(),
        2,
        "{imported}"
    );
}

#[test]
fn an_import_raven_cannot_find_still_binds_its_names() {
    let output = check_files(&[(
        "main.R",
        "box::use(./absent, m = ./absent2[f, g = h])
absent$go(m$x, f(), g())
load <- function(file) {
  eval(bquote(box::use(module = ./.(as.name(file)))))
  module$go()
}
h()
module
box::use(dplyr::filter[aa])
aa()
",
    )]);
    let undefined: Vec<_> = output
        .lines()
        .filter(|line| line.contains("undefined-variable"))
        .collect();
    // `h` is a name inside absent2, `module` is local to `load`, and box rejects
    // the last import.
    assert_eq!(undefined.len(), 3, "{output}");
    assert!(undefined[0].starts_with("main.R:7:1 "), "{output}");
    assert!(undefined[1].starts_with("main.R:8:1 "), "{output}");
    assert!(undefined[2].starts_with("main.R:10:1 "), "{output}");
    assert_eq!(
        output.matches("box-module-not-found").count(),
        2,
        "{output}"
    );
}

#[test]
fn a_module_without_markers_exports_imported_modules_but_not_attached_names() {
    let output = check_files(&[
        ("real.R", "go <- function() 1\n"),
        (
            "mod.R",
            "box::use(app/dep[far], r = ./real[go], gone = ./real)
own <- function() far() + go()
work <- function() { far <- far(); far }
rm(gone)
",
        ),
        (
            "main.R",
            "box::use(./mod[...])\nown()\nr$go()\ndep$far()\ngo()\nfar()\ngone$go()\n",
        ),
    ]);
    // An attach list binds no namespace, so `dep` isn't there either.
    for (line, name) in [(4, "dep"), (5, "go"), (6, "far"), (7, "gone")] {
        let expected = format!("main.R:{line}:1 warning: {name} is not defined");
        assert!(output.contains(&expected), "{output}");
    }
    assert_eq!(output.matches("undefined-variable").count(), 4, "{output}");

    let output = check_files(&[
        ("mod.R", "box::use(app/dep)\n"),
        ("main.R", "box::use(./mod[...])\ndep$go()\n"),
    ]);
    assert!(output.contains("0 issues"), "{output}");
}

#[test]
fn a_missing_module_is_not_reported_where_box_looks_elsewhere() {
    let changed = "box::set_script_path(tempfile())\n";
    for (before, reported) in [
        (changed, false),
        ("box::set_script_path('scripts/main.R')\n", false),
        ("box::set_script_path(\"main.R\")\n", true),
        ("box::set_script_path('./helper.R')\n", true),
        ("box::set_script_path()\n", true),
        ("box::set_script_path(NULL)\n", true),
        // Only the function itself looks elsewhere.
        ("f <- function(x) box::set_script_path(x)\n", true),
        (
            "box::set_script_path('lib/x.R')\nbox::set_script_path(NULL)\n",
            true,
        ),
    ] {
        let code = format!("{before}box::use(./absent)\nabsent$go()\n");
        let output = check_files(&[("main.R", &code)]);
        assert_eq!(
            output.contains("box-module-not-found"),
            reported,
            "{before}: {output}"
        );
        assert!(!output.contains("undefined-variable"), "{before}: {output}");
    }

    for silent in [
        // The reset runs when the function ends.
        "f <- function(x) {
  box::set_script_path(x)
  on.exit(box::set_script_path(NULL))
  box::use(./absent)
}
"
        .to_string(),
        // The function may run after the call below it.
        format!("f <- function() box::use(./absent)\n{changed}"),
    ] {
        let output = check_files(&[("main.R", &silent)]);
        assert!(output.contains("0 issues"), "{output}");
    }

    // From the workspace root, "main.R" is another file than this one.
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("tests")).unwrap();
    std::fs::write(
        dir.path().join("tests/main.R"),
        "box::set_script_path('main.R')\nbox::use(./absent)\n",
    )
    .unwrap();
    let output = run_check(dir.path());
    assert!(output.contains("0 issues"), "{output}");

    let output = check_files(&[("main.R", &format!("box::use(./absent)\n{changed}"))]);
    assert!(output.contains("box-module-not-found"), "{output}");
}

#[test]
fn an_imported_function_keeps_its_own_argument_rules() {
    // stats has a filter() too, which reads its arguments as ordinary values.
    let output = check_files(&[
        (
            "main.R",
            "box::use(dplyr[filter, keep = filter], stats[quantile])
d <- data.frame(year = 1)
filter(d, year > 2)
d |> keep(is.na(year))
wrap <- function(d, ...) filter(d, ...)
wrap(d, year > 2)
filter(missing_data, year > 2)
quantile(missing_values)
",
        ),
        (
            "all.R",
            "box::use(dplyr[...])\nd <- data.frame(year = 1)\nfilter(d, year > 2)\n",
        ),
        (
            "from.R",
            "import::from(dplyr, filter)\nd <- data.frame(year = 1)\nfilter(d, year > 2)\n",
        ),
        (
            // Each import counts only in its own function.
            "inside.R",
            "library(dplyr)
filter(data.frame(year = 1), year > 2)
smooth <- function(x) {
  box::use(stats[filter])
  filter(x, missing_weights)
}
",
        ),
        (
            "outside.R",
            "recent <- function(d) {
  box::use(dplyr[filter])
  filter(d, year > 2)
}
smooth <- function(x) filter(x, missing_kernel)
",
        ),
        (
            "both.R",
            "box::use(dplyr[..., lag], stats[filter])\nfilter(missing_series, 1)\nlag(missing_lag)\n",
        ),
        (
            // `[...]` follows the same order, and leaves out a renamed function.
            "rest.R",
            "box::use(stats[filter])
recent <- function(d) {
  box::use(dplyr[...])
  filter(d, year > 2)
}
smooth <- function(x) {
  box::use(dplyr[..., keep = filter])
  keep(x, year > 2)
  filter(x, missing_rest)
}
",
        ),
        (
            // An import counts from where it runs, and only in its local() block.
            "order.R",
            "library(dplyr)
d <- data.frame(year = 1)
filter(d, year > 2)
local({
  box::use(stats[filter])
  filter(d, missing_block)
})
recent <- function(d) filter(d, year > 2)
filter(d, year > 2)
",
        ),
        (
            // tidylog wraps dplyr's functions, and Raven has no rules for it.
            "wrapped.R",
            "library(dplyr)
box::use(tidylog[filter, keep = mutate])
data.frame(year = 1) |> filter(year > 2)
",
        ),
        (
            // library() attaches dplyr in front of the import.
            "masked.R",
            "box::use(stats[...])
library(dplyr)
filter(data.frame(year = 1), year > 2)
",
        ),
        (
            "parameter.R",
            "box::use(dplyr[...])
smooth <- function(x, filter = stats::filter) filter(x, missing_shadowed)
",
        ),
        (
            // plyr passes the condition on to subset(), and so does a renamed ddply().
            "forwarded.R",
            "box::use(plyr[ddply, by_group = ddply, summarise])
ddply(mtcars, 'cyl', subset, mpg == max(mpg))
by_group(mtcars, 'cyl', summarise, best = max(mpg))
ddply(mtcars, 'cyl', head, n = missing_rows)
",
        ),
        (
            // R looks for a function, so a flag of that name hides nothing.
            "flag.R",
            "box::use(dplyr[filter])
recent <- function(d, filter = NULL) {
  if (is.null(filter)) return(d)
  filter(d, year %in% filter)
}
chosen <- function(d, input) {
  filter <- input$filter
  filter(d, year == filter)
}
",
        ),
        (
            "default.R",
            "recent <- function(d, rows = filter(d, year > 2)) {
  box::use(dplyr[filter])
  rows
}
",
        ),
        (
            "later.R",
            "filter(missing_early, 1)
recent <- function(d) filter(d, year > 2)
box::use(dplyr[filter])
",
        ),
    ]);
    for expected in [
        "inside.R:5:13 warning: missing_weights",
        "outside.R:5:33 warning: missing_kernel",
        "both.R:3:5 warning: missing_lag",
        "both.R:2:8 warning: missing_series",
        "rest.R:9:13 warning: missing_rest",
        "order.R:6:13 warning: missing_block",
        "later.R:1:8 warning: missing_early",
        "parameter.R:2:57 warning: missing_shadowed",
        "forwarded.R:4:32 warning: missing_rows",
        "main.R:7:8 warning: missing_data",
        "main.R:8:10 warning: missing_values",
    ] {
        assert!(output.contains(expected), "{expected}: {output}");
    }
    let count = output.matches("[undefined-variable]").count();
    assert_eq!(count, 11, "{output}");
}

#[test]
fn a_closure_can_use_what_its_enclosing_function_imports_later() {
    let output = check_files(&[(
        "main.R",
        "f <- function(x, change = str_to_upper, twice = function(y) str_dup(y, 2)) {
  helper <- function(x) `my title`(x)
  too_early <- str_trim(x)
  box::use(stringr[str_to_upper, str_dup, `my title` = str_to_title, str_trim])
  helper(twice(change(too_early)))
}
g <- function(x, change = str_squish) {
  x <- change(x)
  box::use(stringr[str_squish])
  x
}
h <- function(x, change = str_squish) {
  if (missing(change)) box::use(stringr[str_squish])
  change(x)
}
",
    )]);
    for expected in [
        "main.R:3:16 warning: str_trim",
        "main.R:7:27 warning: str_squish",
    ] {
        assert!(output.contains(expected), "{expected}: {output}");
    }
    assert_eq!(output.matches("undefined-variable").count(), 2, "{output}");
}

#[test]
fn rhino_qualified_imports_and_reexports_work_from_nested_files() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("apps/demo");
    std::fs::create_dir_all(root.join("app/logic/greetings")).unwrap();
    std::fs::create_dir_all(root.join("app/view")).unwrap();
    std::fs::write(root.join("rhino.yml"), "").unwrap();
    std::fs::write(
        root.join("app/logic/say_hello.R"),
        "box::export(say_hello)\nsay_hello <- function(name) name\nprivate <- 1\n",
    )
    .unwrap();
    std::fs::write(
        root.join("app/logic/greetings/__init__.R"),
        "#' @export\nbox::use(app/logic/say_hello[greet = say_hello])\n",
    )
    .unwrap();
    std::fs::write(root.join("app/view/hello.R"),
        "box::use(\n  app/logic/say_hello,\n  app/logic/greetings[greet],\n)\nsay_hello$say_hello('world')\ngreet('world')\nprivate\n").unwrap();
    let output = run_check(dir.path());
    for unexpected in [
        "say_hello is not defined",
        "greet is not defined",
        "app is not defined",
        "logic is not defined",
        "box-module-not-found",
        "box-export-not-found",
    ] {
        assert!(!output.contains(unexpected), "{unexpected}:\n{output}");
    }
    assert!(output.contains("private is not defined"), "{output}");
    std::fs::write(
        root.join("app/view/broken.R"),
        "box::use(app/logic/absent, app/logic/say_hello[private])\n",
    )
    .unwrap();
    let output = run_check(dir.path());
    assert!(output.contains("box-module-not-found"), "{output}");
    assert!(output.contains("box-export-not-found"), "{output}");
}

#[test]
fn markers_that_may_not_take_effect_leave_the_default_exports_in_place() {
    let dir = tempfile::tempdir().unwrap();
    let write = |name: &str, code: &str| std::fs::write(dir.path().join(name), code).unwrap();
    write(
        "generics.R",
        "#' @export\nsetGeneric(\"area\", function(x) standardGeneric(\"area\"))\n#' @export\nsetGeneric(\".area\", function(x) standardGeneric(\".area\"))\n",
    );
    write(
        "maybe.R",
        "box::use(./generics[area])\n.trace <- function() 1\nrun <- function() 2\nif (debug) box::export(.trace, area)\n",
    );
    write(
        "main.R",
        "box::use(./maybe[...], m = ./maybe)\narea(1)\nrun()\n.trace()\nm$.trace()\nm$run()\n",
    );
    write(
        "main_generics.R",
        "box::use(./generics[...], g = ./generics)\narea(1)\ng$.area(1)\n",
    );

    let output = run_check(dir.path());
    assert!(
        !output.contains("main"),
        "every name is an export: {output}"
    );
}

#[test]
fn box_module_cannot_read_package_siblings_without_a_namespace() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir(root.join("R")).unwrap();
    std::fs::create_dir(root.join("tests")).unwrap();
    let write = |path: &str, text: &str| std::fs::write(root.join(path), text).unwrap();
    write("DESCRIPTION", "Package: demo\nVersion: 1.0\n");
    write("R/read.R", "restore_labels <- function() 1\n");
    write(
        "R/pool.R",
        "#' @export
pool <- function(x) restore_labels() + quantile(x)
score <- function(x, label = restore_labels) {
  stopifnot(missing(label) || is.function(label))
  box::use(./read[restore_labels])
  label(x)
}
",
    );
    write("tests/run.R", "box::use(../R/pool)\nrestore_labels()\n");
    let output = run_check(root);
    assert!(output.contains("restore_labels is not defined in this box module; import the file that defines it with box::use()"), "{output}");
    assert!(
        output.contains("quantile is not defined in this box module"),
        "{output}"
    );
    assert_eq!(
        output.matches("[undefined-variable]").count(),
        2,
        "{output}"
    );

    // Nothing imports this file, so it may be a script, which sees stats. It
    // can't see the rest of R/ either way.
    write(
        "R/alone.R",
        "box::use(./read)\nquantile(1)\nrestore_labels()\nread$restore_labels()\n#' @export\na <- 1\n",
    );
    // Without marked exports it may be a file that a closed report sources.
    write(
        "R/sourced.R",
        "box::use(tools)\nclean <- function() restore_labels()\n",
    );
    let output = run_check(root);
    let alone: Vec<_> = output
        .lines()
        .filter(|line| line.starts_with("R/alone.R"))
        .collect();
    assert_eq!(alone.len(), 1, "{output}");
    assert!(
        alone[0].contains(":3:1 warning: restore_labels is not defined in this box module"),
        "{output}"
    );

    write("NAMESPACE", "");
    let output = run_check(root);
    assert!(!output.contains("[undefined-variable]"), "{output}");
}

#[test]
fn box_module_sees_base_and_real_bindings_but_not_default_attaches() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let write = |path: &str, text: &str| std::fs::write(root.join(path), text).unwrap();
    write(
        "main.R",
        "box::use(./mod, ./all, ./attached, ./names)\nquantile(mtcars)\n",
    );
    write(
        "mod.R",
        r#"box::use(stats[median, q = quantile], utils[tail])
# raven: var iris
# raven: func setClass
is <- function(x) x
f <- function(x, head) {
    list(mean(x), median(x), tail(x), q(x), head(x), is(x), iris, setClass())
}
loadNamespace("stats")
quantile(1)
head(1)
mtcars
`quantile`(1)
sd(1) # raven: expect[undefined-variable]
ordinary_typo
"#,
    );
    write("all.R", "box::use(stats[...])\nquantile(1)\n");
    write("attached.R", "library(stats)\nquantile(1)\n");
    write("helper.R", "quantile <- function(x) x\n");
    write(
        "names.R",
        "box::use(stats[head = median])\nsource('helper.R')\nhead(quantile(1))\n",
    );
    let output = run_check(root);
    for (name, owner) in [
        ("quantile", "stats"),
        ("head", "utils"),
        ("mtcars", "datasets"),
    ] {
        assert!(output.contains(&format!("{name} is not defined in this box module; use {owner}::{name} or import it with box::use()")), "{output}");
    }
    assert!(
        output.contains("`quantile` is not defined in this box module"),
        "{output}"
    );
    assert!(
        output.contains("ordinary_typo is not defined [undefined-variable]"),
        "{output}"
    );
    assert!(!output.contains("unused-suppression"), "{output}");
    assert_eq!(
        output.matches("[undefined-variable]").count(),
        5,
        "{output}"
    );
}

#[test]
fn box_module_code_that_may_see_the_search_path_is_not_reported() {
    let output = check_files(&[
        ("main.R", "box::use(./mod)\n"),
        (
            "mod.R",
            "run <- function(x, agg = median, spread = function(y) mad(y)) {
  stopifnot(missing(agg) || is.function(agg))
  centre <- function(y) weighted.mean(y)
  box::use(utils[...])
  box::use(stats[..., middle = median])
  box::use(stats[median])
  agg(x) + spread(x) + centre(x)
}
any <- function(x, agg = quantile, other = medain) {
  if (missing(agg)) box::use(stats[...])
  agg(other(x))
}
wrong <- function(x, agg = var) {
  box::use(utils[...])
  agg(x)
}
load('inputs.rda')
# raven: var df
# raven: func sd
sd(df)
if (is.null(box::name( ))) {
  print(head(rnorm(5)))
}
if (sys.nframe() == 0L) print(head(1:5))
tail(1)
first <- function(x, end = start + 1, other = mad) {
  start <- min(x)
  other(x[x <= end])
}
later <- function(x) {
  too_early <- cor(x)
  box::use(stats[..., spread = IQR])
  too_early + IQR(x)
}
",
        ),
    ]);
    for expected in [
        "mod.R:9:44 warning: medain is not defined",
        "mod.R:13:28 warning: var is not defined",
        "mod.R:25:1 warning: tail is not defined",
        "mod.R:26:47 warning: mad is not defined",
        "mod.R:31:16 warning: cor is not defined",
        "mod.R:33:15 warning: IQR is not defined",
    ] {
        assert!(output.contains(expected), "{expected}: {output}");
    }
    assert_eq!(output.matches("undefined-variable").count(), 6, "{output}");

    // testthat sources its helpers, even one that shares a module's name, but not
    // a fixture.
    let dir = tempfile::tempdir().unwrap();
    let tests = dir.path().join("tests/testthat");
    std::fs::create_dir_all(tests.join("fixtures")).unwrap();
    std::fs::write(tests.join("helpers.R"), "first <- function(x) head(x, 2)\n").unwrap();
    for module in ["fixtures/model.R", "made.R"] {
        std::fs::write(tests.join(module), "fit <- function(x) median(x)\n").unwrap();
    }
    std::fs::write(
        tests.join("test-a.R"),
        "box::set_script_path('../../x.R')\nbox::use(./helpers, ./made, ./fixtures/model)\n",
    )
    .unwrap();
    let output = run_check(dir.path());
    for module in ["fixtures/model.R", "made.R"] {
        let expected = format!("{module}:1:20 warning: median is not defined");
        assert!(output.contains(&expected), "{expected}: {output}");
    }
    assert_eq!(output.matches("undefined-variable").count(), 2, "{output}");
}

#[test]
fn only_box_imports_isolate_modules_including_nested_rhino_and_init_modules() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("app/logic/api")).unwrap();
    let write = |path: &str, text: &str| std::fs::write(root.join(path), text).unwrap();
    write("rhino.yml", "");
    write(".Rprofile", "from_profile <- 1\n");
    write(
        "main.R",
        "box::use(app/logic/api, ./both)\nsource('both.R')\nimport::from('script.R', value)\n",
    );
    write(
        "app/logic/api/__init__.R",
        "box::use(app/logic/x)\nsetClass('foo')\n",
    );
    write("app/logic/x.R", "is(1)\nfrom_profile\n");
    for path in ["both.R", "script.R"] {
        write(path, "value <- quantile(1)\n");
    }
    let output = run_check(root);
    assert!(
        output.contains("setClass is not defined in this box module"),
        "{output}"
    );
    assert!(
        output.contains("is is not defined in this box module"),
        "{output}"
    );
    assert!(
        output.contains("from_profile is not defined [undefined-variable]"),
        "{output}"
    );
    assert_eq!(
        output.matches("[undefined-variable]").count(),
        3,
        "{output}"
    );
}
