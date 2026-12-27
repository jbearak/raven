//! R's answers, remembered on disk between Raven runs.
//!
//! Some questions only R can answer: which names a package exports when loading
//! it creates objects no file lists (see `r_metadata`), and where R looks for
//! packages (see `r_library_paths`). An answer stays right until the package is
//! installed again or R's setup changes, and asking costs up to seconds. This
//! module keeps such answers in the user's cache directory.
//!
//! # When an entry is used
//!
//! - An entry carries a **stamp** of everything its answer is tied to. A lookup
//!   computes the stamp afresh and ignores an entry whose stamp differs, so
//!   nothing has to notice an update and delete entries. See [`ExportsQuestion`]
//!   for what a package's stamp covers, and `r_library_paths` for the library
//!   paths' checks.
//! - An unreadable, truncated or altered entry fails its checksum and counts as
//!   absent. So does one written by a Raven with another [`FORMAT`].
//! - Writers create a temporary file and rename it over the entry, so a reader in
//!   another process sees the old entry or the new one, never a mixture. When two
//!   write at once the last one wins, and both hold a correct answer.
//!
//! # Workspace trust
//!
//! A restricted workspace (see [`crate::workspace_trust`]) neither reads nor
//! writes this cache: [`crate::r_subprocess::RSubprocess::answer_cache`], where
//! queries get it, returns `None` there. So no entry can come from files in an
//! untrusted folder, and none is believed about them.

use crate::workspace_trust::WorkspaceTrust;
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::ffi::OsString;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Bump when the layout or meaning of an entry changes.
const FORMAT: u32 = 1;
/// Largest entry read back. `raster`'s is 8 KB.
const MAX_ENTRY_BYTES: u64 = 4 * 1024 * 1024;
/// Entries kept. Each installed copy of a package has at most one, and so has each
/// R with each setting of its library variables, so a few dozen are normal. The
/// oldest are deleted beyond this.
const MAX_ENTRIES: usize = 512;
/// Largest package file whose contents go into a stamp.
const MAX_STAMPED_BYTES: u64 = 16 * 1024 * 1024;
/// Most shared-library files one package may have before it isn't cached.
const MAX_LIBRARY_FILES: usize = 1_000;

const TEMPORARY_PREFIX: &str = ".tmp-";
const EXPORTS_PREFIX: &str = "exports-";
const LIBRARY_PATHS_PREFIX: &str = "libpaths-";

/// The directory that holds the entries.
#[derive(Debug, Clone)]
pub(crate) struct AnswerCache {
    dir: PathBuf,
}

impl AnswerCache {
    /// The current user's cache: `$RAVEN_CACHE_DIR` if set, else
    /// `$XDG_CACHE_HOME/raven` or `~/.cache/raven`, or `%LOCALAPPDATA%\Raven\cache`
    /// on Windows. `None` when there is no such directory, and when
    /// `RAVEN_CACHE_DIR` is set to nothing or to a relative path, which turns the
    /// cache off.
    ///
    /// Test builds use the cache only when `RAVEN_CACHE_DIR` asks for it, so a
    /// test run neither depends on nor changes the developer's own.
    pub(crate) fn for_user() -> Option<Self> {
        #[cfg(test)]
        if let Some(dir) = TEST_CACHE_DIR.with(|cell| cell.borrow().clone()) {
            return Some(Self { dir });
        }
        let base = match std::env::var_os("RAVEN_CACHE_DIR") {
            Some(chosen) => absolute(Some(chosen))?,
            None if cfg!(any(test, feature = "test-support")) => return None,
            None => default_cache_dir()?,
        };
        Some(Self {
            dir: base.join("r-answers"),
        })
    }

    #[cfg(test)]
    pub(crate) fn in_directory(dir: &Path) -> Self {
        Self {
            dir: dir.to_path_buf(),
        }
    }

    /// The file that holds the answer to a library-path question.
    pub(crate) fn library_paths_file(identity: &str) -> String {
        format!("{LIBRARY_PATHS_PREFIX}{identity}")
    }

    /// Forget every answer, for `raven.refreshPackages`: the user's way out if an
    /// entry is ever wrong. A restricted workspace leaves the cache alone.
    pub(crate) fn clear_for_user(trust: WorkspaceTrust) {
        if trust.is_trusted()
            && let Some(cache) = Self::for_user()
        {
            let _ = cache.prune(0);
        }
    }

    pub(crate) fn load<T: DeserializeOwned>(&self, file_name: &str, stamp: &str) -> Option<T> {
        let path = self.dir.join(file_name);
        let bytes = crate::bounded_read::read_regular_file_with_cap(&path, MAX_ENTRY_BYTES).ok()?;
        // Line 1 is the checksum of the rest, line 2 the stamp, then the answer.
        let (checksum, body) = split_line(&bytes)?;
        if checksum != blake3::hash(body).to_hex().as_bytes() {
            return None;
        }
        let (entry_stamp, answer) = split_line(body)?;
        if entry_stamp != stamp.as_bytes() {
            return None;
        }
        serde_json::from_slice(answer).ok()
    }

    /// Write an entry. A failure (a read-only or full disk) costs only the reuse.
    pub(crate) fn store<T: Serialize>(&self, file_name: &str, stamp: &str, answer: &T) {
        if let Err(error) = self.try_store(file_name, stamp, answer) {
            log::trace!("Could not write R answer cache entry {file_name}: {error}");
        }
    }

    fn try_store<T: Serialize>(&self, file_name: &str, stamp: &str, answer: &T) -> io::Result<()> {
        let mut body = format!("{stamp}\n").into_bytes();
        serde_json::to_writer(&mut body, answer)?;
        if body.len() as u64 > MAX_ENTRY_BYTES / 2 {
            return Ok(());
        }
        create_private_dir(&self.dir)?;
        let mut file = tempfile::Builder::new()
            .prefix(TEMPORARY_PREFIX)
            .tempfile_in(&self.dir)?;
        writeln!(file, "{}", blake3::hash(&body).to_hex())?;
        file.write_all(&body)?;
        file.persist(self.dir.join(file_name))
            .map_err(|error| error.error)?;
        self.prune(MAX_ENTRIES)
    }

    /// Delete the oldest files this module wrote until `keep` are left. Leftover
    /// temporary files of killed processes count, and go as they age. Any other
    /// file in the directory is left alone.
    fn prune(&self, keep: usize) -> io::Result<()> {
        let mut files: Vec<(SystemTime, PathBuf)> = std::fs::read_dir(&self.dir)?
            .flatten()
            .filter(|entry| {
                entry.file_name().to_str().is_some_and(|name| {
                    [TEMPORARY_PREFIX, EXPORTS_PREFIX, LIBRARY_PATHS_PREFIX]
                        .iter()
                        .any(|prefix| name.starts_with(prefix))
                })
            })
            .filter_map(|entry| Some((entry.metadata().ok()?.modified().ok()?, entry.path())))
            .collect();
        if files.len() > keep {
            files.sort();
            for (_, path) in &files[..files.len() - keep] {
                let _ = std::fs::remove_file(path);
            }
        }
        Ok(())
    }
}

fn split_line(bytes: &[u8]) -> Option<(&[u8], &[u8])> {
    let end = memchr::memchr(b'\n', bytes)?;
    Some((&bytes[..end], &bytes[end + 1..]))
}

fn absolute(value: Option<OsString>) -> Option<PathBuf> {
    value.map(PathBuf::from).filter(|path| path.is_absolute())
}

#[cfg(windows)]
fn default_cache_dir() -> Option<PathBuf> {
    absolute(std::env::var_os("LOCALAPPDATA")).map(|dir| dir.join("Raven").join("cache"))
}

#[cfg(not(windows))]
fn default_cache_dir() -> Option<PathBuf> {
    absolute(std::env::var_os("XDG_CACHE_HOME"))
        .or_else(|| absolute(std::env::var_os("HOME")).map(|home| home.join(".cache")))
        .map(|dir| dir.join("raven"))
}

/// Create a directory, and any missing parents, that only this user can open.
fn create_private_dir(dir: &Path) -> io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)
}

/// "What does this installed copy of a package export, once R has loaded it?"
///
/// The stamp covers the contents of `DESCRIPTION` (its `Built` field holds the
/// time of installation), `NAMESPACE`, `Meta/nsInfo.rds`, the package's code stub
/// and its lazy-load indexes; the size and modification time of the lazy-load
/// data and of every shared library; and the path, size and modification time of
/// the R executable. Installing or updating the package, or R, changes it.
///
/// The answer can depend on one thing the stamp doesn't cover: an `.onLoad` that
/// creates an exported object only when some other package or setting is present.
#[derive(Debug, Clone)]
pub(crate) struct ExportsQuestion {
    name: String,
    /// The package directory, canonical.
    dir: PathBuf,
    r_path: PathBuf,
    file_name: String,
    stamp: String,
}

impl ExportsQuestion {
    pub(crate) fn new(name: &str, pkg_dir: &Path, r_path: &Path) -> Option<Self> {
        let dir = std::fs::canonicalize(pkg_dir).ok()?;
        let r_path = std::fs::canonicalize(r_path).ok()?;
        let mut identity = Stamp::new();
        identity.text(name);
        identity.path(&dir);
        identity.path(&r_path);
        Some(Self {
            file_name: format!("{EXPORTS_PREFIX}{}", identity.finish()),
            stamp: exports_stamp(name, &dir, &r_path)?,
            name: name.to_owned(),
            dir,
            r_path,
        })
    }

    pub(crate) fn remembered_answer(&self, cache: &AnswerCache) -> Option<Vec<String>> {
        cache.load(&self.file_name, &self.stamp)
    }

    /// Remember `exports`, which R reported after loading the package from
    /// `loaded_from`.
    ///
    /// Nothing is kept unless that is the copy the question is about (R may find
    /// another one first, for example outside a project's renv library), the
    /// package still looks as it did before R was asked, and the answer isn't
    /// empty (R reports a failed load that way). Names R may have rewritten for
    /// the session's locale aren't kept either.
    pub(crate) fn remember(&self, cache: &AnswerCache, loaded_from: &Path, exports: &[String]) {
        let printed_exactly = |name: &String| name.is_ascii() && !name.contains("<U+");
        if exports.is_empty()
            || !exports.iter().all(printed_exactly)
            || std::fs::canonicalize(loaded_from).ok().as_ref() != Some(&self.dir)
            || exports_stamp(&self.name, &self.dir, &self.r_path).as_ref() != Some(&self.stamp)
        {
            return;
        }
        cache.store(&self.file_name, &self.stamp, &exports);
    }
}

fn exports_stamp(name: &str, dir: &Path, r_path: &Path) -> Option<String> {
    let mut stamp = Stamp::new();
    let code_dir = dir.join("R");
    // Without a DESCRIPTION this isn't an installed package.
    stamp.contents(&dir.join("DESCRIPTION"))?.then_some(())?;
    stamp.contents(&dir.join("NAMESPACE"))?;
    stamp.contents(&dir.join("Meta").join("nsInfo.rds"))?;
    stamp.contents(&code_dir.join(name))?;
    stamp.contents(&code_dir.join(format!("{name}.rdx")))?;
    stamp.contents(&code_dir.join("sysdata.rdx"))?;
    stamp.size_and_time(&code_dir.join(format!("{name}.rdb")))?;
    stamp.size_and_time(&code_dir.join("sysdata.rdb"))?;
    for library in shared_library_files(&dir.join("libs"))? {
        stamp.path(&library);
        stamp.size_and_time(&library)?;
    }
    stamp.size_and_time(r_path)?.then_some(())?;
    Some(stamp.finish())
}

/// Files in a package's `libs` directory and, for Windows, its architecture
/// subdirectories. Empty when there is no such directory.
fn shared_library_files(libs: &Path) -> Option<Vec<PathBuf>> {
    let mut files = Vec::new();
    let mut directories = vec![(libs.to_path_buf(), 0)];
    while let Some((directory, depth)) = directories.pop() {
        let entries = match std::fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => return None,
        };
        for entry in entries {
            let path = entry.ok()?.path();
            if !path.is_dir() {
                files.push(path);
            } else if depth == 0 {
                directories.push((path, 1));
            }
            if files.len() > MAX_LIBRARY_FILES {
                return None;
            }
        }
    }
    files.sort();
    Some(files)
}

/// A digest of labelled facts, for telling whether anything has changed. Each is preceded by its kind and length, so two
/// different sequences of facts can't produce the same bytes.
pub(crate) struct Stamp(blake3::Hasher);

impl Stamp {
    pub(crate) fn new() -> Self {
        let mut stamp = Stamp(blake3::Hasher::new());
        stamp.fact(b'v', &FORMAT.to_le_bytes());
        stamp
    }

    fn fact(&mut self, kind: u8, bytes: &[u8]) {
        self.0.update(&[kind]);
        self.0.update(&(bytes.len() as u64).to_le_bytes());
        self.0.update(bytes);
    }

    pub(crate) fn text(&mut self, text: &str) {
        self.fact(b't', text.as_bytes());
    }

    pub(crate) fn path(&mut self, path: &Path) {
        self.fact(b'p', path.as_os_str().as_encoded_bytes());
    }

    /// Add a value, or the fact that there is none.
    pub(crate) fn optional(&mut self, value: Option<&std::ffi::OsStr>) {
        match value {
            Some(value) => self.fact(b'o', value.as_encoded_bytes()),
            None => self.fact(b'0', b""),
        }
    }

    /// Add a file's contents, or the fact that it doesn't exist. Returns whether
    /// it exists, or `None` when it can't be read.
    pub(crate) fn contents(&mut self, path: &Path) -> Option<bool> {
        match crate::bounded_read::read_regular_file_with_cap(path, MAX_STAMPED_BYTES) {
            Ok(bytes) => {
                self.fact(b'c', &bytes);
                Some(true)
            }
            Err(error) => self.missing(&error),
        }
    }

    /// Add a file's size and modification time, or the fact that it doesn't
    /// exist. Returns as [`Self::contents`] does.
    pub(crate) fn size_and_time(&mut self, path: &Path) -> Option<bool> {
        match std::fs::metadata(path) {
            Ok(metadata) => {
                let modified = metadata
                    .modified()
                    .ok()?
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .ok()?;
                self.fact(b's', &metadata.len().to_le_bytes());
                self.fact(b'm', &modified.as_nanos().to_le_bytes());
                Some(true)
            }
            Err(error) => self.missing(&error),
        }
    }

    fn missing(&mut self, error: &io::Error) -> Option<bool> {
        (error.kind() == io::ErrorKind::NotFound).then(|| {
            self.fact(b'0', b"");
            false
        })
    }

    pub(crate) fn finish(self) -> String {
        self.0.finalize().to_hex().to_string()
    }
}

#[cfg(test)]
thread_local! {
    static TEST_CACHE_DIR: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
#[path = "r_answer_cache_tests.rs"]
pub(crate) mod tests;
