//! R's library directories, remembered between Raven runs.
//!
//! `.libPaths()` is the one thing Raven needs from R at every start that no file
//! holds: R works it out while it starts. This module keeps the answer in the
//! user's cache (`r_answer_cache`) and decides when it still holds.
//!
//! # What the answer depends on
//!
//! Raven asks `R --vanilla`. Such an R (checked with 4.6) reads four files that
//! can change its library paths, and no site or project file:
//!
//! - its launcher, the shell script `bin/R`;
//! - `etc/ldpaths`, which the launcher sources;
//! - `etc/Renviron`, which sets `R_LIBS_USER` and `R_LIBS_SITE` when the
//!   environment doesn't;
//! - `library/base/R/Rprofile`, the system profile, which passes `R_LIBS`,
//!   `R_LIBS_USER` and `R_LIBS_SITE` to `.libPaths()`.
//!
//! `.libPaths()` then keeps the directories that exist.
//!
//! # Why a remembered answer can be believed
//!
//! - **It was explained.** R also reports the three variables as they were after
//!   startup, and Raven repeats what `.libPaths()` does with them
//!   ([`existing_directories`]). Unless that gives R's own answer, something else
//!   took part, such as an edited system profile, and nothing is kept.
//! - **Its inputs are unchanged.** The entry holds a digest of those files, of the
//!   R version and executable, and of the environment variables involved
//!   ([`startup_stamp`]).
//! - **The directories are unchanged.** Each lookup repeats the same computation,
//!   so a library directory that appears, disappears or moves is noticed.
//! - **It came from R's own launcher.** A version manager's shim or a wrapper
//!   script can pick another R by working directory, so an `R` that isn't a copy
//!   of the launcher in R's home directory is asked every time.
//!
//! An renv project is never answered from here, since its library paths come from
//! running the project's own code. Neither is a restricted workspace, and nothing
//! is kept on Windows, where R starts differently and this wasn't checked.

use crate::r_answer_cache::{AnswerCache, Stamp};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// Prints `.libPaths()`, one per line, then what it was computed from. Values are
/// hex-encoded because a path can hold any character.
pub(crate) const REPORTING_CODE: &str = r#"cat(.libPaths(), sep="\n")
local({
  report <- function(key, value) cat("\n", key, " ", paste(as.character(charToRaw(value)), collapse=""), sep="")
  cat("\n__RAVEN_R_STARTUP__")
  report("home", R.home())
  report("etc", R.home("etc"))
  for (path in .libPaths()) report("path", path)
  for (name in c("R_LIBS", "R_LIBS_USER", "R_LIBS_SITE")) report(name, Sys.getenv(name))
  cat("\n__RAVEN_END__\n")
})"#;
const REPORT_START: &str = "__RAVEN_R_STARTUP__";
const REPORT_END: &str = "__RAVEN_END__";

/// Environment variables that take part whatever the startup files say.
const ENVIRONMENT: [&str; 6] = [
    "HOME",
    "R_ARCH",
    "R_HOME",
    "R_LIBS",
    "R_LIBS_SITE",
    "R_LIBS_USER",
];

/// A startup file must be at least this much older than the question, so that an
/// edit made while R was starting can't be mistaken for what R read. Two seconds
/// is the coarsest timestamp of the file systems R runs on.
const SETTLED: Duration = Duration::from_secs(2);

/// What R was started from, as [`REPORTING_CODE`] prints it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StartupReport {
    home: PathBuf,
    etc: PathBuf,
    paths: Vec<PathBuf>,
    /// `R_LIBS`, `R_LIBS_USER` and `R_LIBS_SITE` after startup.
    r_libs: String,
    r_libs_user: String,
    r_libs_site: String,
}

impl StartupReport {
    /// Split R's output into the part before the report, which is the plain list
    /// of paths, and the report. The report is `None` when it isn't there or is
    /// incomplete.
    pub(crate) fn split_from(output: &str) -> (&str, Option<Self>) {
        let Some((before, report)) = output.split_once(REPORT_START) else {
            return (output, None);
        };
        (before, Self::parse(report))
    }

    fn parse(report: &str) -> Option<Self> {
        let (report, _) = report.split_once(REPORT_END)?;
        let mut paths = Vec::new();
        let mut values = std::collections::HashMap::new();
        for line in report.lines().filter(|line| !line.is_empty()) {
            let (key, hex) = line.split_once(' ')?;
            let value = decode_hex(hex)?;
            if key == "path" {
                paths.push(PathBuf::from(value));
            } else if values.insert(key, value).is_some() {
                return None;
            }
        }
        Some(Self {
            home: PathBuf::from(values.remove("home")?),
            etc: PathBuf::from(values.remove("etc")?),
            paths,
            r_libs: values.remove("R_LIBS")?,
            r_libs_user: values.remove("R_LIBS_USER")?,
            r_libs_site: values.remove("R_LIBS_SITE")?,
        })
    }

    /// Every directory R considered, in order, whether or not it exists. `None`
    /// when one is spelled in a way that Raven doesn't expand as R does.
    fn candidates(&self, home_dir: &Path) -> Option<Vec<PathBuf>> {
        let mut candidates = Vec::new();
        for list in [&self.r_libs, &self.r_libs_user, &self.r_libs_site] {
            if list == "NULL" {
                continue;
            }
            for entry in list.split(':').filter(|entry| !entry.is_empty()) {
                // R expands these as file name patterns.
                if entry.contains(['*', '?', '[', '\\']) {
                    return None;
                }
                let path = match entry.strip_prefix("~/") {
                    Some(rest) => home_dir.join(rest),
                    None => PathBuf::from(entry),
                };
                // A relative path depends on the working directory.
                if !path.is_absolute() {
                    return None;
                }
                candidates.push(path);
            }
        }
        candidates.push(self.home.join("library"));
        Some(candidates)
    }
}

fn decode_hex(hex: &str) -> Option<String> {
    if !hex.len().is_multiple_of(2) || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let bytes = (0..hex.len())
        .step_by(2)
        .map(|start| u8::from_str_radix(&hex[start..start + 2], 16).ok())
        .collect::<Option<Vec<u8>>>()?;
    String::from_utf8(bytes).ok()
}

/// What `.libPaths()` makes of `candidates`: those that are directories now, with
/// links resolved, each once.
fn existing_directories(candidates: &[PathBuf]) -> Vec<PathBuf> {
    let mut directories = Vec::new();
    for candidate in candidates.iter().filter(|candidate| candidate.is_dir()) {
        if let Ok(directory) = std::fs::canonicalize(candidate)
            && !directories.contains(&directory)
        {
            directories.push(directory);
        }
    }
    directories
}

/// "What does `.libPaths()` return for this R, started by this environment?"
#[derive(Debug, Clone)]
pub(crate) struct LibraryPathsQuestion {
    /// The launcher, canonical.
    r_path: PathBuf,
    environment: Environment,
    file_name: String,
    identity: String,
}

/// The environment variables a question depends on, read once.
type Environment = Vec<(String, Option<OsString>)>;

/// What is kept for a question.
#[derive(Debug, Serialize, Deserialize)]
struct RememberedPaths {
    startup: String,
    home: PathBuf,
    etc: PathBuf,
    candidates: Vec<PathBuf>,
    paths: Vec<PathBuf>,
}

impl LibraryPathsQuestion {
    /// `None` when the answer can't be remembered here.
    pub(crate) fn new(r_path: &Path) -> Option<Self> {
        // With `R_TESTS` set, the system profile runs the file it names.
        let runs_a_test_file = std::env::var_os("R_TESTS").is_some_and(|file| !file.is_empty());
        if !cfg!(unix) || runs_a_test_file {
            return None;
        }
        let environment = read_environment(ENVIRONMENT);
        Self::with_environment(r_path, environment)
    }

    fn with_environment(r_path: &Path, environment: Environment) -> Option<Self> {
        let r_path = std::fs::canonicalize(r_path).ok()?;
        let mut identity = Stamp::new();
        identity.path(&r_path);
        add_environment(&mut identity, &environment);
        let identity = identity.finish();
        let question = Self {
            file_name: AnswerCache::library_paths_file(&identity),
            r_path,
            environment,
            identity,
        };
        question.home_dir()?;
        Some(question)
    }

    fn home_dir(&self) -> Option<PathBuf> {
        let (_, home) = self.environment.iter().find(|(name, _)| name == "HOME")?;
        let home = PathBuf::from(home.as_ref()?);
        home.is_absolute().then_some(home)
    }

    /// The remembered paths, if everything they depend on is as it was.
    pub(crate) fn remembered_answer(&self, cache: &AnswerCache) -> Option<Vec<PathBuf>> {
        let entry: RememberedPaths = cache.load(&self.file_name, &self.identity)?;
        let unchanged = !entry.paths.is_empty()
            && startup_stamp(&self.r_path, &entry.home, &entry.etc).as_ref()
                == Some(&entry.startup)
            && existing_directories(&entry.candidates) == entry.paths;
        unchanged.then_some(entry.paths)
    }

    /// Remember `paths`, Raven's reading of the list R printed, if the report
    /// explains them. `asked_at` is when R was about to be started.
    pub(crate) fn remember(
        &self,
        cache: &AnswerCache,
        report: &StartupReport,
        paths: &[PathBuf],
        asked_at: SystemTime,
    ) {
        if let Some(entry) = self.settle(report, paths, asked_at) {
            cache.store(&self.file_name, &self.identity, &entry);
        }
    }

    fn settle(
        &self,
        report: &StartupReport,
        paths: &[PathBuf],
        asked_at: SystemTime,
    ) -> Option<RememberedPaths> {
        let candidates = report.candidates(&self.home_dir()?)?;
        if paths.is_empty()
            || paths != report.paths
            || existing_directories(&candidates) != report.paths
            || !is_rs_own_launcher(&self.r_path, &report.home)
        {
            return None;
        }
        let latest = asked_at.checked_sub(SETTLED)?;
        for file in startup_files(&self.r_path, &report.home, &report.etc) {
            // A missing file is part of the stamp; a file made since is caught there.
            if let Ok(metadata) = std::fs::metadata(&file)
                && metadata.modified().ok()? > latest
            {
                return None;
            }
        }
        Some(RememberedPaths {
            startup: startup_stamp(&self.r_path, &report.home, &report.etc)?,
            home: report.home.clone(),
            etc: report.etc.clone(),
            candidates,
            paths: paths.to_vec(),
        })
    }
}

/// Whether `r_path` is the launcher in R's home directory or a copy of it, which
/// is what `make install` puts in `/usr/local/bin`.
fn is_rs_own_launcher(r_path: &Path, home: &Path) -> bool {
    let read = |path: &Path| crate::bounded_read::read_regular_file(path).ok();
    let own = read(&home.join("bin").join("R"));
    own.is_some() && own == read(r_path)
}

/// The files R reads or runs before it knows its library paths.
fn startup_files(r_path: &Path, home: &Path, etc: &Path) -> [PathBuf; 5] {
    let base = home.join("library").join("base");
    [
        r_path.to_path_buf(),
        etc.join("ldpaths"),
        etc.join("Renviron"),
        base.join("R").join("Rprofile"),
        base.join("DESCRIPTION"),
    ]
}

/// A digest of [`startup_files`], of R's executable, and of the environment
/// variables that `etc/Renviron` uses for the library paths. `None` when a file
/// can't be read, or when a shell script sets library paths itself, since which
/// variables it looks at isn't known.
fn startup_stamp(r_path: &Path, home: &Path, etc: &Path) -> Option<String> {
    let mut stamp = Stamp::new();
    for file in startup_files(r_path, home, etc) {
        stamp.contents(&file)?;
    }
    for script in [r_path, &etc.join("ldpaths")] {
        if let Ok(text) = crate::bounded_read::read_regular_file(script)
            && memchr::memmem::find(&text, b"R_LIBS").is_some()
        {
            return None;
        }
    }
    // With several architectures, `etc` and `bin/exec` have a directory for each.
    let architecture = etc.strip_prefix(home.join("etc")).ok()?;
    let executable = home.join("bin").join("exec").join(architecture).join("R");
    stamp.size_and_time(&executable)?.then_some(())?;
    stamp.size_and_time(&home.join("library").join("base").join("R").join("base.rdb"))?;
    if let Ok(text) = crate::bounded_read::read_regular_to_string(&etc.join("Renviron")) {
        add_environment(
            &mut stamp,
            &read_environment(variables_behind_libraries(&text)),
        );
    }
    Some(stamp.finish())
}

/// The variables an `Renviron` file consults, directly or through others it sets,
/// to give the library variables their values.
///
/// Its lines are `NAME=value`, where a value can hold `${OTHER-default}`. Most set
/// things like `PAGER` and `EDITOR`; those differ between a terminal and an
/// editor, and would keep the two from sharing an entry.
fn variables_behind_libraries(renviron: &str) -> BTreeSet<String> {
    let is_name = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let mut wanted: BTreeSet<String> = ["R_LIBS", "R_LIBS_USER", "R_LIBS_SITE"]
        .map(str::to_owned)
        .into();
    loop {
        let before = wanted.len();
        for line in renviron.lines() {
            let Some((name, value)) = line.split_once('=') else {
                continue;
            };
            let name = name.trim();
            if !wanted.contains(name.strip_prefix("export ").unwrap_or(name).trim()) {
                continue;
            }
            for reference in value.split("${").skip(1) {
                let end = reference.find(|c| !is_name(c)).unwrap_or(reference.len());
                wanted.insert(reference[..end].to_owned());
            }
        }
        if wanted.len() == before {
            return wanted;
        }
    }
}

fn read_environment(names: impl IntoIterator<Item = impl Into<String>>) -> Environment {
    names
        .into_iter()
        .map(|name| {
            let name = name.into();
            // `var_os` panics on an empty name.
            let value = (!name.is_empty())
                .then(|| std::env::var_os(&name))
                .flatten();
            (name, value)
        })
        .collect()
}

fn add_environment(stamp: &mut Stamp, environment: &Environment) {
    for (name, value) in environment {
        stamp.text(name);
        stamp.optional(value.as_deref());
    }
}

/// Whether an earlier run got an answer from this very R, so it needn't be started
/// to learn that it works.
pub(crate) fn known_to_run(r_path: &Path) -> bool {
    AnswerCache::for_user().is_some_and(|cache| {
        LibraryPathsQuestion::new(r_path)
            .is_some_and(|question| question.remembered_answer(&cache).is_some())
    })
}

#[cfg(all(test, unix))]
#[path = "r_library_paths_tests.rs"]
mod tests;
