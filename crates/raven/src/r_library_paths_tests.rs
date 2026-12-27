//! Tests for `r_library_paths`. `FakeR` is a directory laid out like R's home, with
//! a launcher that computes its library paths from the files a real one reads.

use super::*;
use std::time::Duration;

/// An R home whose launcher can be run, and an environment to ask it from.
struct FakeR {
    dir: tempfile::TempDir,
    cache: AnswerCache,
    environment: Environment,
}

impl FakeR {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        // The macOS temporary directory is reached through a link.
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let fake = Self {
            cache: AnswerCache::in_directory(&root.join("cache")),
            environment: vec![("HOME".to_owned(), Some(root.join("user").into()))],
            dir,
        };
        for directory in [
            "home/bin/exec",
            "home/etc",
            "home/library/base/R",
            "home/site-library",
            "user/library",
            "other",
        ] {
            std::fs::create_dir_all(fake.path(directory)).unwrap();
        }
        for (file, text) in [
            ("home/bin/R", "#!/bin/sh\n. etc/ldpaths\nexec R\n"),
            ("home/bin/exec/R", "machine code"),
            ("home/etc/ldpaths", ": ${JAVA_HOME=}\n"),
            (
                "home/etc/Renviron",
                "PAGER=${PAGER-less}\nR_LIBS_USER=${R_LIBS_USER:-'%U'}\n",
            ),
            ("home/library/base/DESCRIPTION", "Version: 4.6.2\n"),
            ("home/library/base/R/Rprofile", ".libPaths(...)\n"),
        ] {
            fake.write(file, text);
        }
        fake
    }

    fn path(&self, name: &str) -> PathBuf {
        std::fs::canonicalize(self.dir.path()).unwrap().join(name)
    }

    /// Write a file and date it well before now.
    fn write(&self, name: &str, text: &str) {
        std::fs::write(self.path(name), text).unwrap();
        self.date(name, Duration::from_secs(3_600));
    }

    fn date(&self, name: &str, age: Duration) {
        let file = std::fs::File::options()
            .append(true)
            .open(self.path(name))
            .unwrap();
        file.set_modified(SystemTime::now() - age).unwrap();
    }

    fn question(&self) -> LibraryPathsQuestion {
        LibraryPathsQuestion::with_environment(&self.path("home/bin/R"), self.environment.clone())
            .unwrap()
    }

    /// What R reports with a user library and a site library.
    fn report(&self) -> StartupReport {
        StartupReport {
            home: self.path("home"),
            etc: self.path("home/etc"),
            paths: vec![
                self.path("user/library"),
                self.path("home/site-library"),
                self.path("home/library"),
            ],
            r_libs: String::new(),
            r_libs_user: "~/library".to_owned(),
            r_libs_site: self.path("home/site-library").display().to_string(),
        }
    }

    fn remember(&self, report: &StartupReport) {
        self.question()
            .remember(&self.cache, report, &report.paths, SystemTime::now());
    }

    fn answer(&self) -> Option<Vec<PathBuf>> {
        self.question().remembered_answer(&self.cache)
    }
}

#[test]
fn library_paths_are_remembered() {
    let r = FakeR::new();
    assert_eq!(r.answer(), None);
    r.remember(&r.report());
    assert_eq!(r.answer(), Some(r.report().paths));
}

/// Each input that can change R's answer, changed after it was remembered.
#[test]
fn a_changed_input_is_noticed() {
    type Change = (&'static str, fn(&mut FakeR));
    let changes: &[Change] = &[
        ("launcher edited", |r| {
            r.write("home/bin/R", "#!/bin/sh\nexec R2\n")
        }),
        ("executable rebuilt", |r| {
            r.date("home/bin/exec/R", Duration::from_secs(1_800))
        }),
        ("executable gone", |r| {
            std::fs::remove_file(r.path("home/bin/exec/R")).unwrap()
        }),
        ("R upgraded in place", |r| {
            r.write("home/library/base/DESCRIPTION", "Version: 4.7.0\n")
        }),
        ("ldpaths edited", |r| {
            r.write("home/etc/ldpaths", ": ${JAVA_HOME=/j}\n")
        }),
        ("Renviron edited", |r| {
            r.write("home/etc/Renviron", "R_LIBS_USER='/elsewhere'\n")
        }),
        ("Renviron removed", |r| {
            std::fs::remove_file(r.path("home/etc/Renviron")).unwrap()
        }),
        ("system profile edited", |r| {
            r.write("home/library/base/R/Rprofile", ".libPaths('/elsewhere')\n")
        }),
        ("user library deleted", |r| {
            std::fs::remove_dir(r.path("user/library")).unwrap()
        }),
        ("site library replaced by a file", |r| {
            std::fs::remove_dir(r.path("home/site-library")).unwrap();
            r.write("home/site-library", "");
        }),
        ("R_LIBS set", |r| {
            r.environment
                .push(("R_LIBS".to_owned(), Some(r.path("other").into())))
        }),
        ("another user", |r| {
            r.environment[0].1 = Some(r.path("other").into())
        }),
    ];
    for (what, change) in changes {
        let mut r = FakeR::new();
        r.remember(&r.report());
        assert!(r.answer().is_some(), "{what}");
        change(&mut r);
        assert_eq!(r.answer(), None, "{what}");
    }
}

#[test]
fn a_library_that_appears_is_noticed() {
    let r = FakeR::new();
    std::fs::remove_dir(r.path("user/library")).unwrap();
    let mut report = r.report();
    report.paths.remove(0);
    r.remember(&report);
    assert_eq!(r.answer(), Some(report.paths));
    // As `install.packages()` does the first time.
    std::fs::create_dir(r.path("user/library")).unwrap();
    assert_eq!(r.answer(), None);
}

#[test]
fn a_library_link_that_moves_is_noticed() {
    let r = FakeR::new();
    let link = r.path("home/site-library");
    let relink = |target: &str| {
        let _ = std::fs::remove_dir(&link);
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(r.path(target), &link).unwrap();
    };
    relink("other");
    let mut report = r.report();
    report.paths[1] = r.path("other");
    r.remember(&report);
    assert_eq!(r.answer(), Some(report.paths));
    relink("user");
    assert_eq!(r.answer(), None);
}

/// Changes that leave the answer as it was don't cost another start of R.
#[test]
fn an_unrelated_change_is_not_a_miss() {
    let r = FakeR::new();
    r.remember(&r.report());
    std::fs::create_dir(r.path("user/library/newpackage")).unwrap();
    std::fs::create_dir(r.path("home/etc/more")).unwrap();
    r.write("home/etc/Renviron.site", "R_LIBS_USER=/elsewhere\n");
    r.write("home/etc/Rprofile.site", ".libPaths('/elsewhere')\n");
    assert_eq!(r.answer(), Some(r.report().paths));
}

/// Answers that the report doesn't account for aren't kept.
#[test]
fn an_answer_with_another_origin_is_not_kept() {
    type Change = (&'static str, fn(&FakeR, &mut StartupReport));
    let changes: &[Change] = &[
        ("a path from an edited profile", |r, report| {
            report.paths.insert(0, r.path("other"))
        }),
        ("a path left out", |_, report| drop(report.paths.remove(0))),
        ("another order", |_, report| report.paths.swap(0, 1)),
        ("relative", |_, report| report.r_libs = "library".to_owned()),
        ("a pattern", |r, report| {
            report.r_libs = format!("{}/us?r", r.path("").display())
        }),
        ("another user's directory", |_, report| {
            report.r_libs = "~someone/library".to_owned()
        }),
        ("a shell script that sets library paths", |r, _| {
            r.write("home/etc/ldpaths", "export R_LIBS=$SOMETHING\n")
        }),
        ("a wrapper in place of R's launcher", |r, report| {
            std::fs::create_dir_all(r.path("real/bin")).unwrap();
            r.write("real/bin/R", "#!/bin/sh\nthe real launcher\n");
            report.home = r.path("real");
        }),
        ("a startup file edited while R started", |r, _| {
            r.date("home/etc/Renviron", Duration::ZERO)
        }),
        ("no version to compare", |r, _| {
            std::fs::remove_dir_all(r.path("home/bin/exec")).unwrap()
        }),
    ];
    for (what, change) in changes {
        let r = FakeR::new();
        let mut report = r.report();
        change(&r, &mut report);
        r.remember(&report);
        assert_eq!(r.answer(), None, "{what}");
        assert!(!r.path("cache").exists(), "{what}");
    }
    // What Raven read from R's plain list must be what the report says.
    let r = FakeR::new();
    let report = r.report();
    let read = &report.paths[1..];
    r.question()
        .remember(&r.cache, &report, read, SystemTime::now());
    assert_eq!(r.answer(), None);
}

#[test]
fn a_copy_of_the_launcher_counts_as_rs_own() {
    let r = FakeR::new();
    let launcher = std::fs::read_to_string(r.path("home/bin/R")).unwrap();
    r.write("other/R", &launcher);
    let question =
        LibraryPathsQuestion::with_environment(&r.path("other/R"), r.environment.clone()).unwrap();
    let report = r.report();
    question.remember(&r.cache, &report, &report.paths, SystemTime::now());
    assert_eq!(
        question.remembered_answer(&r.cache).as_ref(),
        Some(&report.paths)
    );
    // A script of someone's own that ends up starting the same R.
    r.write("other/R", "#!/bin/sh\nexec \"$(choose-an-r)\" \"$@\"\n");
    question.remember(&r.cache, &report, &report.paths, SystemTime::now());
    assert_eq!(question.remembered_answer(&r.cache), None);
}

#[test]
fn environments_have_entries_of_their_own() {
    let mut r = FakeR::new();
    r.remember(&r.report());
    let other = r.path("other");
    r.environment
        .push(("R_LIBS".to_owned(), Some(other.clone().into())));
    let mut report = r.report();
    report.r_libs = other.display().to_string();
    report.paths.insert(0, other);
    r.remember(&report);
    assert_eq!(r.answer(), Some(report.paths));
    r.environment.pop();
    assert_eq!(r.answer(), Some(r.report().paths));
}

#[test]
fn only_variables_that_lead_to_libraries_matter() {
    let renviron = "\
EDITOR=${EDITOR-${VISUAL-vi}}
R_LIBS_SITE=${R_LIBS_SITE-${SITE_ROOT}/library:/usr/lib}
export SITE_ROOT = ${MOUNT:-/srv}
# R_LIBS=${COMMENTED}
R_LIBS_USER=${}
";
    let variables = variables_behind_libraries(renviron);
    let expected = [
        "",
        "MOUNT",
        "R_LIBS",
        "R_LIBS_SITE",
        "R_LIBS_USER",
        "SITE_ROOT",
    ];
    assert!(variables.iter().eq(expected.iter()), "{variables:?}");
    // An empty name is looked up without a panic.
    assert_eq!(read_environment(variables).len(), 6);
}

#[test]
fn reports_are_parsed_or_ignored() {
    let hex = |text: &str| -> String { text.bytes().map(|b| format!("{b:02x}")).collect() };
    let lines: Vec<String> = [
        ("home", "/r"),
        ("etc", "/r/etc"),
        ("path", "/r/library"),
        ("path", "/odd\npath \u{e9}"),
        ("R_LIBS", ""),
        ("R_LIBS_USER", "~/x"),
        ("R_LIBS_SITE", "NULL"),
    ]
    .iter()
    .map(|(key, value)| format!("{key} {}", hex(value)))
    .collect();
    let output = |lines: &[String]| {
        format!(
            "/r/library\n{REPORT_START}\n{}\n{REPORT_END}\n",
            lines.join("\n")
        )
    };

    let whole = output(&lines);
    let (plain, report) = StartupReport::split_from(&whole);
    assert_eq!(plain, "/r/library\n");
    let report = report.unwrap();
    assert_eq!(report.paths[1], Path::new("/odd\npath \u{e9}"));
    assert_eq!(report.r_libs_user, "~/x");

    for missing in [0, 1, 4, 5, 6] {
        let mut lines = lines.clone();
        lines.remove(missing);
        assert_eq!(StartupReport::split_from(&output(&lines)).1, None);
    }
    for bad in [
        "home 2f", "path 2", "path zz", "path +1", "path ff", "nothing",
    ] {
        let mut lines = lines.clone();
        lines.push(bad.to_owned());
        assert_eq!(StartupReport::split_from(&output(&lines)).1, None, "{bad}");
    }
    let end = whole.find(REPORT_END).unwrap();
    assert_eq!(StartupReport::split_from(&whole[..end]).1, None);
    assert_eq!(
        StartupReport::split_from("/r/library\n"),
        ("/r/library\n", None)
    );
}

/// The real R explains its own answer, and answering from memory gives the same
/// paths as asking it.
#[tokio::test]
async fn the_installed_r_is_remembered_correctly() {
    use crate::r_subprocess::RSubprocess;
    let Some(r) = RSubprocess::new(None) else {
        eprintln!("skipped: no R");
        return;
    };
    let asked_at = SystemTime::now();
    let plain = r
        .execute_r_code("cat(.libPaths(), sep = '\\n')")
        .await
        .unwrap();
    let output = r.execute_r_code(REPORTING_CODE).await.unwrap();
    let (before, report) = StartupReport::split_from(&output);
    assert_eq!(before.trim_end(), plain.trim_end());
    let report = report.expect("R printed no usable report");
    let paths: Vec<PathBuf> = plain.lines().map(PathBuf::from).collect();
    assert_eq!(report.paths, paths);

    let dir = tempfile::tempdir().unwrap();
    let cache = AnswerCache::in_directory(dir.path());
    let Some(question) = LibraryPathsQuestion::new(r.r_path()) else {
        eprintln!("skipped: HOME or R_TESTS rules out remembering");
        return;
    };
    question.remember(&cache, &report, &paths, asked_at);
    match question.remembered_answer(&cache) {
        Some(remembered) => assert_eq!(remembered, paths),
        // A wrapper or a customized R: correct, but never reused.
        None => eprintln!("this R isn't one whose library paths can be remembered"),
    }
}
