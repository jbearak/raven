//! Tests for `r_answer_cache`, and the guard other tests use to turn it on.

use super::*;
use crate::r_metadata::tests::copy_of;

/// Turns the cache on for this thread, in `dir`, until dropped.
pub(crate) struct TestCacheDir;

impl TestCacheDir {
    pub(crate) fn set(dir: &Path) -> Self {
        TEST_CACHE_DIR.with(|cell| cell.replace(Some(dir.to_path_buf())));
        TestCacheDir
    }
}

impl Drop for TestCacheDir {
    fn drop(&mut self) {
        TEST_CACHE_DIR.with(|cell| cell.replace(None));
    }
}

/// An installed package, an R executable, and an empty cache.
struct Setup {
    _library: tempfile::TempDir,
    tools: tempfile::TempDir,
    package: PathBuf,
    r: PathBuf,
    cache: AnswerCache,
}

fn setup() -> Setup {
    let (library, package) = copy_of("rvloads");
    let tools = tempfile::tempdir().unwrap();
    let r = tools.path().join("R");
    std::fs::write(&r, "R 4.6").unwrap();
    let cache = AnswerCache {
        dir: tools.path().join("cache"),
    };
    Setup {
        _library: library,
        tools,
        package,
        r,
        cache,
    }
}

impl Setup {
    fn question(&self) -> ExportsQuestion {
        ExportsQuestion::new("rvloads", &self.package, &self.r).unwrap()
    }
    fn answer(&self) -> Option<Vec<String>> {
        self.question().remembered_answer(&self.cache)
    }
    fn entry(&self) -> PathBuf {
        self.cache.dir.join(self.question().file_name)
    }
}

fn exports() -> Vec<String> {
    vec!["written".to_owned(), "made_on_load".to_owned()]
}

#[test]
fn an_answer_is_remembered() {
    let setup = setup();
    assert_eq!(setup.answer(), None);
    setup
        .question()
        .remember(&setup.cache, &setup.package, &exports());
    assert_eq!(setup.answer(), Some(exports()));
}

/// Append to a file, or create it.
fn change(path: &Path) {
    use std::io::Write;
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(path)
        .unwrap();
    file.write_all(b"\n").unwrap();
}

/// Set a file's modification time without changing its contents.
fn touch(path: &Path) {
    let file = std::fs::File::options().append(true).open(path).unwrap();
    let time = file.metadata().unwrap().modified().unwrap();
    file.set_modified(time + std::time::Duration::from_secs(2))
        .unwrap();
}

#[test]
fn a_reinstalled_package_or_r_is_asked_about_again() {
    type Change = (&'static str, fn(&Setup));
    let changes: &[Change] = &[
        ("DESCRIPTION", |s| change(&s.package.join("DESCRIPTION"))),
        ("NAMESPACE", |s| change(&s.package.join("NAMESPACE"))),
        ("namespace data", |s| {
            change(&s.package.join("Meta/nsInfo.rds"))
        }),
        ("code index", |s| change(&s.package.join("R/rvloads.rdx"))),
        ("code rebuilt, same size", |s| {
            touch(&s.package.join("R/rvloads.rdb"))
        }),
        ("sysdata added", |s| {
            change(&s.package.join("R/sysdata.rdb"))
        }),
        ("library added", |s| {
            change(&s.package.join("libs/rvloads.so"))
        }),
        ("Windows library added", |s| {
            change(&s.package.join("libs/x64/rvloads.dll"))
        }),
        ("R updated", |s| change(&s.r)),
        ("R rebuilt, same size", |s| touch(&s.r)),
    ];
    for (what, apply) in changes {
        let setup = setup();
        setup
            .question()
            .remember(&setup.cache, &setup.package, &exports());
        assert!(setup.answer().is_some());
        apply(&setup);
        assert_eq!(setup.answer(), None, "{what}");
        // The new answer replaces the old entry instead of adding one.
        setup
            .question()
            .remember(&setup.cache, &setup.package, &exports());
        assert!(setup.answer().is_some(), "{what}");
        assert_eq!(std::fs::read_dir(&setup.cache.dir).unwrap().count(), 1);
    }
}

#[test]
fn doubtful_answers_are_not_kept() {
    let setup = setup();
    let question = setup.question();
    // A failed load.
    question.remember(&setup.cache, &setup.package, &[]);
    // R loaded another copy.
    let (_other_library, other) = copy_of("rvloads");
    question.remember(&setup.cache, &other, &exports());
    question.remember(&setup.cache, Path::new(""), &exports());
    // Names that depend on the session's locale.
    for name in ["caf\u{e9}", "caf<U+00E9>"] {
        question.remember(&setup.cache, &setup.package, &[name.to_owned()]);
    }
    // The package was replaced while R was working.
    change(&setup.package.join("DESCRIPTION"));
    question.remember(&setup.cache, &setup.package, &exports());
    assert!(!setup.cache.dir.exists());
}

#[test]
fn a_damaged_entry_counts_as_absent() {
    let setup = setup();
    setup
        .question()
        .remember(&setup.cache, &setup.package, &exports());
    let entry = setup.entry();
    let good = std::fs::read(&entry).unwrap();
    for length in 0..good.len() {
        std::fs::write(&entry, &good[..length]).unwrap();
        assert_eq!(setup.answer(), None, "truncated to {length}");
    }
    for index in 0..good.len() {
        let mut bytes = good.clone();
        bytes[index] ^= 1 << (index % 8);
        std::fs::write(&entry, &bytes).unwrap();
        assert_eq!(setup.answer(), None, "flipped byte {index}");
    }
    std::fs::remove_file(&entry).unwrap();
    std::fs::create_dir(&entry).unwrap();
    assert_eq!(setup.answer(), None, "a directory");
    std::fs::remove_dir(&entry).unwrap();
    std::fs::write(&entry, &good).unwrap();
    assert_eq!(setup.answer(), Some(exports()));
}

#[test]
fn processes_that_share_the_cache_never_see_a_partial_entry() {
    let setup = setup();
    let question = setup.question();
    let answers = [vec!["a".repeat(20_000)], vec!["b".repeat(50_000)]];
    question.remember(&setup.cache, &setup.package, &answers[0]);
    std::thread::scope(|scope| {
        for answer in &answers {
            scope.spawn(|| {
                for _ in 0..50 {
                    question.remember(&setup.cache, &setup.package, answer);
                }
            });
        }
        for _ in 0..2 {
            scope.spawn(|| {
                for _ in 0..200 {
                    let found = question.remembered_answer(&setup.cache);
                    assert!(found.is_some_and(|found| answers.contains(&found)));
                }
            });
        }
    });
    let files = std::fs::read_dir(&setup.cache.dir).unwrap().count();
    assert_eq!(files, 1, "temporary files were left behind");
}

#[test]
fn an_unwritable_cache_is_ignored() {
    let setup = setup();
    std::fs::write(&setup.cache.dir, "a file where the directory should be").unwrap();
    setup
        .question()
        .remember(&setup.cache, &setup.package, &exports());
    assert_eq!(setup.answer(), None);
}

#[test]
fn only_the_oldest_entries_of_ours_are_pruned() {
    let setup = setup();
    let dir = &setup.cache.dir;
    std::fs::create_dir(dir).unwrap();
    for (age, name) in [
        "notes.txt",
        ".tmp-dead",
        "exports-old",
        "exports-mid",
        "exports-new",
    ]
    .iter()
    .enumerate()
    {
        let file = std::fs::File::create(dir.join(name)).unwrap();
        let time = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000 + age as u64);
        file.set_modified(time).unwrap();
    }
    setup.cache.prune(2).unwrap();
    let mut left: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    left.sort();
    assert_eq!(left, ["exports-mid", "exports-new", "notes.txt"]);
}

#[test]
fn a_refresh_forgets_everything_unless_the_workspace_is_restricted() {
    let setup = setup();
    let _dir = TestCacheDir::set(&setup.cache.dir);
    setup
        .question()
        .remember(&setup.cache, &setup.package, &exports());
    AnswerCache::clear_for_user(WorkspaceTrust::Restricted);
    assert_eq!(setup.answer(), Some(exports()));
    AnswerCache::clear_for_user(WorkspaceTrust::Trusted);
    assert_eq!(setup.answer(), None);
}

#[cfg(unix)]
#[test]
fn the_cache_is_private_to_its_user() {
    use std::os::unix::fs::PermissionsExt;
    let setup = setup();
    setup
        .question()
        .remember(&setup.cache, &setup.package, &exports());
    let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&setup.cache.dir), 0o700);
    assert_eq!(mode(&setup.entry()), 0o600);
    drop(setup.tools);
}

/// Without a test's own directory the developer's cache stays out of reach.
#[test]
fn tests_do_not_use_the_real_cache() {
    if std::env::var_os("RAVEN_CACHE_DIR").is_none() {
        assert!(AnswerCache::for_user().is_none());
    }
}
