//! Tests for `r_metadata`, on packages installed by R (`tests/fixtures/r_metadata`)
//! and, where R is available, on the machine's own library.

use super::*;
use std::path::PathBuf;

fn fixture_library() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/r_metadata/library")
}

/// A copy of a fixture package that a test may change.
pub(crate) fn copy_of(package: &str) -> (tempfile::TempDir, PathBuf) {
    fn copy(from: &Path, to: &Path) {
        std::fs::create_dir_all(to).unwrap();
        for entry in std::fs::read_dir(from).unwrap() {
            let entry = entry.unwrap();
            let target = to.join(entry.file_name());
            if entry.path().is_dir() {
                copy(&entry.path(), &target);
            } else {
                std::fs::write(target, std::fs::read(entry.path()).unwrap()).unwrap();
            }
        }
    }
    let library = tempfile::tempdir().unwrap();
    let to = library.path().join(package);
    copy(&fixture_library().join(package), &to);
    (library, to)
}

fn exports_of(package: &str) -> Option<(Vec<String>, Completeness)> {
    installed_exports(package, &fixture_library().join(package))
}

#[test]
fn a_plain_package_is_read_completely() {
    let (exports, completeness) = exports_of("rvplain").unwrap();
    assert_eq!(completeness, Completeness::Complete);
    assert_eq!(
        exports,
        [
            "%op%",
            ".shown1",
            "assign<-",
            "internal_object",
            "listed",
            "matched"
        ]
    );
}

#[test]
fn load_hooks_and_s4_metadata_make_the_list_uncertain() {
    let (exports, completeness) = exports_of("rvloads").unwrap();
    assert_eq!(completeness, Completeness::MayMissLoadTimeNames);
    assert_eq!(exports, ["written"]);
    let (exports, completeness) = exports_of("rvclasses").unwrap();
    assert_eq!(completeness, Completeness::MayMissLoadTimeNames);
    assert!(exports.contains(&"area".to_owned()));
}

#[test]
fn datasets_come_from_the_index() {
    let items = dataset_items(&fixture_library().join("rvplain")).unwrap();
    assert_eq!(items, ["first (pair)", "second (pair)", "single"]);
    // No index: the package has no datasets, or R must be asked.
    assert_eq!(dataset_items(&fixture_library().join("rvloads")), None);
}

#[test]
fn saved_symbols_leave_out_hidden_names() {
    let file = fixture_library().join("../values-bzip2.rda");
    let symbols = saved_object_symbols(&std::fs::read(file).unwrap()).unwrap();
    assert!(symbols.contains("odd name"));
    assert!(symbols.contains("compiled"));
    assert!(!symbols.contains(".dotted"));
}

/// Every way a package can differ from what the reader understands ends in "ask
/// R", not in a shorter list.
#[test]
fn an_unfamiliar_package_is_left_to_r() {
    type Damage = (&'static str, fn(&Path));
    let damage: &[Damage] = &[
        ("no namespace file", |dir| {
            std::fs::remove_file(dir.join("Meta/nsInfo.rds")).unwrap()
        }),
        ("damaged namespace file", |dir| {
            std::fs::write(dir.join("Meta/nsInfo.rds"), b"X\n").unwrap()
        }),
        ("code but no index", |dir| {
            std::fs::remove_file(dir.join("R/rvplain.rdx")).unwrap()
        }),
        ("source in place of the loader", |dir| {
            std::fs::write(dir.join("R/rvplain"), b"extra <- 1\n").unwrap()
        }),
        ("loader that does something else as well", |dir| {
            let mut code = std::fs::read(dir.join("R/rvplain")).unwrap();
            code.extend(b"extra <- 1\n");
            std::fs::write(dir.join("R/rvplain"), code).unwrap()
        }),
        ("damaged sysdata index", |dir| {
            std::fs::write(dir.join("R/sysdata.rdx"), b"junk").unwrap()
        }),
        ("directory in place of an index", |dir| {
            std::fs::remove_file(dir.join("R/sysdata.rdx")).unwrap();
            std::fs::create_dir(dir.join("R/sysdata.rdx")).unwrap();
        }),
    ];
    for (what, change) in damage {
        let (_library, dir) = copy_of("rvplain");
        assert!(installed_exports("rvplain", &dir).is_some());
        change(&dir);
        assert_eq!(installed_exports("rvplain", &dir), None, "{what}");
    }
}

#[test]
fn a_package_without_r_code_exports_only_what_it_lists() {
    let (_library, dir) = copy_of("rvplain");
    std::fs::remove_dir_all(dir.join("R")).unwrap();
    assert_eq!(
        installed_exports("rvplain", &dir),
        Some((vec!["listed".to_owned()], Completeness::Complete))
    );
}

fn string_vector(names: Vec<Option<String>>, values: &[&str]) -> Value {
    Value {
        data: Data::Strings(values.iter().map(|value| Some(value.to_string())).collect()),
        names,
        dim: Vec::new(),
    }
}

/// `nsInfo.rds` of a package with one `useDynLib()` directive.
fn namespace_with_library(alias: &str, registers: bool, symbols: &[&str]) -> Value {
    let named = |items: Vec<(&str, Value)>| Value {
        names: items.iter().map(|item| Some(item.0.to_owned())).collect(),
        data: Data::List(items.into_iter().map(|item| item.1).collect()),
        dim: Vec::new(),
    };
    let directive = named(vec![
        (
            "useRegistration",
            Value {
                data: Data::Integers(vec![i32::from(registers)]),
                ..Value::default()
            },
        ),
        (
            "symbolNames",
            string_vector(
                symbols
                    .iter()
                    .map(|symbol| Some(symbol.to_string()))
                    .collect(),
                symbols,
            ),
        ),
    ]);
    named(vec![
        (
            "dynlibs",
            string_vector(vec![Some(alias.to_owned())], &["lib"]),
        ),
        ("nativeRoutines", named(vec![("lib", directive)])),
    ])
}

#[test]
fn native_routines_are_listed_or_reported_as_unknown() {
    let listed = native_symbols(&namespace_with_library("", false, &["C_one", "C_two"])).unwrap();
    assert_eq!(listed.names, ["C_one", "C_two"]);
    assert!(!listed.registers_unlisted);
    let registered = native_symbols(&namespace_with_library("dll", true, &[])).unwrap();
    assert_eq!(registered.names, ["dll"]);
    assert!(registered.registers_unlisted);
}

#[test]
fn patterns_match_as_r_matches_them() {
    let cases: &[(&str, &[&str], &[&str])] = &[
        ("^[^\\.]", &["a", "%x"], &[".a", "\\x"]),
        ("^[^\\.\\_]", &["a", "%x%"], &[".a", "_a"]),
        ("^[[:alpha:]]+", &["abc", "Z"], &["1a", ".a", "_"]),
        (
            "^\\.__[CT]__",
            &[".__C__x", ".__T__y"],
            &["__C__x", ".__M__x"],
        ),
        ("\\.exact$", &["test.exact"], &["testexact", "test.exact2"]),
        ("^tcl[[:alnum:]]*($|<-)", &["tcl", "tclvalue<-"], &["tcl.x"]),
        ("^%", &["%in%"], &["in"]),
        ("a|^b", &["xa", "bx"], &["xb"]),
        ("^x-?y$", &["xy", "x-y"], &["x--y"]),
        // Inside brackets TRE has no escapes, no `&&` and no nesting.
        ("^[a&&b]+$", &["a&b"], &["c"]),
        ("^[]x]+$", &["]x"], &["y"]),
        ("^[a-]$", &["a", "-"], &["b"]),
        ("^[[a]$", &["[", "a"], &["b"]),
        ("^[+--]$", &["+", ",", "-"], &["."]),
        ("^[\\d]$", &["\\", "d"], &["1"]),
    ];
    for (pattern, matching, other) in cases {
        let regex = translate_pattern(pattern).unwrap_or_else(|| panic!("refused {pattern}"));
        for name in *matching {
            assert!(regex.is_match(name), "{pattern} should match {name}");
        }
        for name in *other {
            assert!(!regex.is_match(name), "{pattern} should not match {name}");
        }
    }
}

#[test]
fn unusual_patterns_are_left_to_r() {
    for pattern in [
        "*",
        "a**",
        "a{2}",
        "\\w+",
        "\\<a",
        "\\bx",
        "a\\",
        "[a",
        "[",
        "a]",
        "(?i)a",
        "(a",
        "a)",
        "[[.a.]]",
        "[[=a=]]",
        "[[:word:]]",
        "[[:alpha:]",
        "[b-a]",
        "caf\u{e9}",
        "[\u{e9}]",
    ] {
        assert!(translate_pattern(pattern).is_none(), "{pattern}");
    }
}

/// Ask R itself about every installed package whose answer this module reads.
///
/// `RAVEN_R_PARITY_ALL=1` also loads every `exportPattern()` package; without it
/// only R's own packages and all dataset indexes are compared, which needs one
/// short R process.
#[tokio::test]
async fn readers_agree_with_r_about_the_installed_library() {
    use crate::r_subprocess::RSubprocess;
    use std::collections::BTreeSet;

    let Some(r) = RSubprocess::new(None) else {
        eprintln!("skipped: no R");
        return;
    };
    let every_package = std::env::var_os("RAVEN_R_PARITY_ALL").is_some_and(|value| value == "1");
    let code = r#"
      emit <- function(kind, pkg, dir, items) writeLines(c(paste0("\001", kind), pkg, dir, items))
      for (pkg in unique(.packages(all.available = TRUE))) {
        dir <- find.package(pkg)
        if (file.exists(file.path(dir, "Meta", "data.rds")))
          emit("D", pkg, dir, data(package = pkg)$results[, "Item"])
        info <- file.path(dir, "Meta", "nsInfo.rds")
        base <- identical(packageDescription(pkg, fields = "Priority"), "base")
        if (pkg == "base" || (length(readRDS(info)$exportPatterns) && (base || EVERY))) {
          ex <- tryCatch(getNamespaceExports(asNamespace(pkg)), error = function(e) NULL)
          if (!is.null(ex)) emit("E", pkg, dir, ex)
        }
      }"#
    .replace("EVERY", if every_package { "TRUE" } else { "FALSE" });
    let timeout = std::time::Duration::from_secs(if every_package { 170 } else { 60 });
    let output = r.execute_r_code_with_timeout(&code, timeout).await.unwrap();

    let mut compared = (0, 0);
    let mut left_to_r = Vec::new();
    let mut failures = Vec::new();
    for record in output.split('\u{1}').skip(1) {
        let mut lines = record.lines();
        let (kind, package, dir) = (
            lines.next().unwrap(),
            lines.next().unwrap(),
            Path::new(lines.next().unwrap()),
        );
        let expected: BTreeSet<String> = lines.map(str::to_owned).collect();
        let printed_exactly = |name: &String| name.is_ascii() && !name.contains("<U+");
        if !expected.iter().all(printed_exactly) {
            left_to_r.push(package.to_owned());
            continue;
        }
        let found = if kind == "D" {
            compared.0 += 1;
            dataset_items(dir)
        } else {
            match installed_exports(package, dir) {
                Some((exports, Completeness::Complete)) => Some(exports),
                Some((exports, Completeness::MayMissLoadTimeNames)) => {
                    // Whatever is listed must still be right.
                    let wrong: Vec<_> = exports.iter().filter(|e| !expected.contains(*e)).collect();
                    let recorded =
                        crate::package_db::embedded_base::exports_matching_installed(package, dir);
                    if recorded.is_none() {
                        left_to_r.push(package.to_owned());
                    }
                    if !wrong.is_empty() && !exports.iter().any(|e| e.starts_with(".__C__")) {
                        failures.push(format!("{package}: files list {wrong:?}, R doesn't"));
                    }
                    recorded.map(|recorded| {
                        let recorded = recorded.iter().map(|name| name.to_string());
                        exports.into_iter().chain(recorded).collect()
                    })
                }
                None => {
                    left_to_r.push(package.to_owned());
                    None
                }
            }
            .inspect(|_| compared.1 += 1)
        };
        let Some(found) = found else {
            if kind == "D" {
                failures.push(format!("{package}: dataset index not read"));
            }
            continue;
        };
        let found: BTreeSet<String> = found.into_iter().collect();
        if found != expected {
            failures.push(format!(
                "{kind} {package}: only R {:?}; only Raven {:?}",
                expected.difference(&found).collect::<Vec<_>>(),
                found.difference(&expected).collect::<Vec<_>>(),
            ));
        }
    }
    eprintln!(
        "agreed on {} dataset indexes and {} export lists; left to R: {left_to_r:?}",
        compared.0, compared.1
    );
    // A small library, such as CI's, can hold no package whose exports the files
    // settle: base packages go to R when its version isn't the embedded table's.
    assert!(compared.0 > 0, "no dataset index compared");
    assert!(compared.1 > 0 || !every_package, "no export list compared");
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
