//! Reading files that a project folder ships.
//!
//! Anything under an opened workspace may be committed by someone else: an R
//! script, `DESCRIPTION`, `raven.toml`, `.raven/packages.json`. A plain
//! `fs::read` of such a path trusts it to be an ordinary file of ordinary size.
//! A committed symlink to `/dev/zero` makes that read run until memory runs out;
//! a FIFO named `evil.R` makes the `open` itself block forever.
//!
//! The rule every reader of project files follows, through this module:
//!
//! - **Regular files only.** The path is `stat`ed (following symlinks) and
//!   anything that isn't a regular file is refused before it is opened, since
//!   opening some devices has side effects. A symlink to a regular file is fine.
//! - **The open can't block.** On Unix the file is opened with `O_NONBLOCK` and
//!   `O_NOCTTY`, and the opened handle is `fstat`ed again, so a path swapped to
//!   a FIFO or device between the `stat` and the `open` is refused instead of
//!   hanging. `O_NONBLOCK` has no effect on reads from a regular file.
//! - **Reads are capped.** At most [`MAX_UNTRUSTED_FILE_BYTES`] bytes are read
//!   (through `take(cap + 1)`, so a file that grows during the read is still
//!   bounded); a larger file is an `ErrorKind::FileTooLarge` error.
//!
//! Callers keep their own error policy: the workspace scan skips a refused
//! file, `raven check` reports it.

use std::fs::{File, Metadata};
use std::io::{self, Read};
use std::path::Path;

/// Upper bound on the bytes Raven reads from one project file: source files,
/// package metadata, config. Far above any real R script or
/// `.raven/packages.json`; it exists so a hostile file can't exhaust memory.
/// The workspace index has its own, much smaller cap on which files it keeps a
/// full parsed entry for (`WorkspaceIndexConfig::max_file_size_bytes`).
pub(crate) const MAX_UNTRUSTED_FILE_BYTES: u64 = 64 * 1024 * 1024;

fn not_regular(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("{} is not a regular file", path.display()),
    )
}

/// Open `path` for reading only if it is a regular file (after following
/// symlinks), without blocking on a FIFO. Returns the handle and the handle's
/// own metadata, which describes the file actually opened.
pub(crate) fn open_regular_file(path: &Path) -> io::Result<(File, Metadata)> {
    if !std::fs::metadata(path)?.is_file() {
        return Err(not_regular(path));
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY);
    }
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || !is_disk_handle(&file) {
        return Err(not_regular(path));
    }
    Ok((file, metadata))
}

/// On Windows, `Metadata::is_file` only says "not a directory or symlink"; a
/// path can still name a pipe or character device. Require a disk file.
#[cfg(windows)]
fn is_disk_handle(file: &File) -> bool {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{FILE_TYPE_DISK, GetFileType};
    // SAFETY: the handle is owned by `file` and stays open for the call.
    unsafe { GetFileType(file.as_raw_handle() as _) == FILE_TYPE_DISK }
}

#[cfg(not(windows))]
fn is_disk_handle(_file: &File) -> bool {
    true
}

/// Read at most `cap` bytes from `file`. More than `cap` bytes is an
/// `ErrorKind::FileTooLarge` error. `size_hint` (usually the file's metadata
/// length) only pre-sizes the buffer.
pub(crate) fn read_capped(mut file: &File, size_hint: u64, cap: u64) -> io::Result<Vec<u8>> {
    if size_hint > cap {
        return Err(too_large(cap));
    }
    let mut bytes = Vec::with_capacity(usize::try_from(size_hint.min(cap)).unwrap_or(0));
    (&mut file)
        .take(cap.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > cap {
        return Err(too_large(cap));
    }
    Ok(bytes)
}

fn too_large(cap: u64) -> io::Error {
    io::Error::new(
        io::ErrorKind::FileTooLarge,
        format!("file is larger than {cap} bytes"),
    )
}

/// Read a project file's bytes: regular files only, capped at
/// [`MAX_UNTRUSTED_FILE_BYTES`].
pub(crate) fn read_regular_file(path: &Path) -> io::Result<Vec<u8>> {
    read_regular_file_with_cap(path, MAX_UNTRUSTED_FILE_BYTES)
}

/// [`read_regular_file`] with an explicit cap, so tests can exercise the limit
/// with small files.
pub(crate) fn read_regular_file_with_cap(path: &Path, cap: u64) -> io::Result<Vec<u8>> {
    let (file, metadata) = open_regular_file(path)?;
    read_capped(&file, metadata.len(), cap)
}

/// [`read_regular_file`] off the async runtime, for async callers.
pub(crate) async fn read_regular_file_async(path: &Path) -> io::Result<Vec<u8>> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || read_regular_file(&path))
        .await
        .unwrap_or_else(|error| Err(io::Error::other(error)))
}

/// Read a project file as strict UTF-8 text, like `fs::read_to_string`, with
/// the same limits as [`read_regular_file`].
pub(crate) fn read_regular_to_string(path: &Path) -> io::Result<String> {
    read_regular_to_string_with_metadata(path).map(|(text, _)| text)
}

/// Return metadata from the same handle as the text so permission checks
/// cannot accidentally inspect a replacement file at the same path.
pub(crate) fn read_regular_to_string_with_metadata(path: &Path) -> io::Result<(String, Metadata)> {
    read_regular_to_string_with_metadata_capped(path, MAX_UNTRUSTED_FILE_BYTES)
}

/// [`read_regular_to_string_with_metadata`] with a cap below
/// [`MAX_UNTRUSTED_FILE_BYTES`], for files that are never legitimately large
/// (project config).
pub(crate) fn read_regular_to_string_with_metadata_capped(
    path: &Path,
    cap: u64,
) -> io::Result<(String, Metadata)> {
    let (file, metadata) = open_regular_file(path)?;
    let bytes = read_capped(&file, metadata.len(), cap)?;
    let text = String::from_utf8(bytes)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    Ok((text, metadata))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::time::Duration;

    /// Run `f` on a helper thread and fail (instead of hanging the suite) if it
    /// doesn't return within a few seconds. A regression that blocks on a FIFO
    /// leaks the thread, which is acceptable in a failing test.
    pub(crate) fn within_seconds<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(f());
        });
        rx.recv_timeout(Duration::from_secs(5))
            .expect("read did not return within 5 s (blocked on a special file?)")
    }

    #[test]
    fn reads_a_regular_file_and_a_symlink_to_one() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("a.R");
        std::fs::write(&file, "x <- 1\n").unwrap();
        assert_eq!(read_regular_file(&file).unwrap(), b"x <- 1\n");
        #[cfg(unix)]
        {
            let link = tmp.path().join("b.R");
            std::os::unix::fs::symlink(&file, &link).unwrap();
            assert_eq!(read_regular_to_string(&link).unwrap(), "x <- 1\n");
        }
    }

    #[test]
    fn refuses_a_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let error = read_regular_file(tmp.path()).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn refuses_a_file_over_the_cap() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("big.R");
        std::fs::write(&file, vec![b'x'; 11]).unwrap();
        assert_eq!(read_regular_file_with_cap(&file, 11).unwrap().len(), 11);
        let error = read_regular_file_with_cap(&file, 10).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::FileTooLarge);
    }

    /// A file that grows after its size was taken is still cut off at the cap.
    #[test]
    fn a_file_growing_past_the_cap_during_the_read_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("grow.R");
        std::fs::write(&path, b"12345").unwrap();
        let (file, metadata) = open_regular_file(&path).unwrap();
        assert_eq!(metadata.len(), 5);
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .and_then(|mut f| io::Write::write_all(&mut f, &[b'x'; 20]))
            .unwrap();
        let error = read_capped(&file, metadata.len(), 10).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::FileTooLarge);
    }

    #[test]
    fn a_known_oversized_file_is_refused_before_reading() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("big.R");
        std::fs::write(&path, b"").unwrap();
        let (file, _) = open_regular_file(&path).unwrap();
        // The hint alone decides: nothing is read from the (empty) file.
        let error = read_capped(&file, 11, 10).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::FileTooLarge);
    }

    #[cfg(unix)]
    #[test]
    fn refuses_a_symlink_to_dev_zero_without_reading_it() {
        let tmp = tempfile::tempdir().unwrap();
        let link = tmp.path().join("lib.R");
        std::os::unix::fs::symlink("/dev/zero", &link).unwrap();
        let error = within_seconds(move || read_regular_file(&link).unwrap_err());
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }

    #[cfg(unix)]
    #[test]
    fn refuses_a_fifo_without_blocking() {
        let tmp = tempfile::tempdir().unwrap();
        let fifo = tmp.path().join("evil.R");
        make_fifo(&fifo);
        let error = within_seconds(move || read_regular_file(&fifo).unwrap_err());
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }

    /// Create a FIFO at `path` (test helper shared with other modules' tests).
    #[cfg(unix)]
    pub(crate) fn make_fifo(path: &Path) {
        use std::os::unix::ffi::OsStrExt;
        let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: `c_path` is a valid NUL-terminated path for the call's duration.
        let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o644) };
        assert_eq!(rc, 0, "mkfifo failed: {}", io::Error::last_os_error());
    }
}
