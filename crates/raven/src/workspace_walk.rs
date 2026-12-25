//! Directory checks shared by workspace discovery and package/source scans.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use walkdir::{DirEntry, WalkDir};

#[cfg(target_os = "macos")]
const DATA_ROOT: &str = "/System/Volumes/Data";

/// macOS can preserve the Data spelling of either absolute path.
#[cfg(target_os = "macos")]
fn volume_relative(path: &Path) -> &Path {
    path.strip_prefix(DATA_ROOT)
        .or_else(|_| path.strip_prefix("/"))
        .unwrap_or(path)
}

/// A filesystem root on another drive or share may
/// have no relationship to the workspace, so check its parent separately.
fn allows_directory(workspace: &Path, target: &Path) -> bool {
    if target.parent().is_none() {
        return false;
    }
    if workspace.starts_with(target) {
        return false;
    }
    #[cfg(target_os = "macos")]
    if volume_relative(workspace).starts_with(volume_relative(target)) {
        return false;
    }
    true
}

type DirectoryId = (u64, u64);

#[derive(Eq, Hash, PartialEq)]
enum DirectoryKey {
    Id(DirectoryId),
    Canonical(PathBuf),
}

fn directory_id_from_parts(device: u64, index: u64) -> Option<DirectoryId> {
    // Some network and virtual filesystems return zero for every directory.
    (index != 0).then_some((device, index))
}

#[cfg(unix)]
fn directory_id(path: &Path) -> Option<DirectoryId> {
    metadata_id(&path.metadata().ok()?)
}

#[cfg(unix)]
fn metadata_id(metadata: &std::fs::Metadata) -> Option<DirectoryId> {
    use std::os::unix::fs::MetadataExt;

    directory_id_from_parts(metadata.dev(), metadata.ino())
}

#[cfg(windows)]
fn directory_id(path: &Path) -> Option<DirectoryId> {
    let handle = winapi_util::Handle::from_path_any(path).ok()?;
    let info = winapi_util::file::information(&handle).ok()?;
    directory_id_from_parts(info.volume_serial_number(), info.file_index())
}

/// Some volumes allow directory reads but cannot canonicalize paths.
/// `absolute` alone can leave `..` components on Unix.
fn normalized_absolute(path: &Path) -> std::io::Result<PathBuf> {
    let absolute = std::path::absolute(path)?;
    crate::cross_file::path_resolve::normalize_path_public(&absolute)
        .ok_or_else(|| std::io::ErrorKind::InvalidInput.into())
}

/// Only a canonical workspace can be compared with a resolved link target.
/// The lexical fallback still lets us scan ordinary directories.
pub(crate) enum ScanRoot {
    Canonical {
        path: PathBuf,
        // Bind mounts and firmlinks can give an ancestor another canonical
        // path. Keep the path checks even when metadata is unavailable.
        ancestor_ids: Vec<DirectoryId>,
    },
    Lexical(PathBuf),
}

impl ScanRoot {
    fn resolve(dir: &Path, canonical: std::io::Result<PathBuf>) -> std::io::Result<Self> {
        canonical
            .map(|path| {
                let ancestors = path.ancestors();
                // The Data mount has a different inode from /, and a walk
                // through a link to /System/Volumes hides its path prefix.
                #[cfg(target_os = "macos")]
                let ancestors = ancestors.chain([Path::new(DATA_ROOT)]);
                Self::Canonical {
                    ancestor_ids: ancestors.filter_map(directory_id).collect(),
                    path,
                }
            })
            .or_else(|_| normalized_absolute(dir).map(Self::Lexical))
    }

    pub(crate) fn path(&self) -> &Path {
        match self {
            Self::Canonical { path, .. } | Self::Lexical(path) => path,
        }
    }

    fn aliases_ancestor(&self, id: Option<DirectoryId>) -> bool {
        matches!(self, Self::Canonical { ancestor_ids, .. }
            if id.is_some_and(|id| ancestor_ids.contains(&id)))
    }

    fn allows_target(&self, target: &Path, id: Option<DirectoryId>) -> bool {
        allows_directory(self.path(), target) && !self.aliases_ancestor(id)
    }

    pub(crate) fn allows_child(
        &self,
        entry: &std::fs::DirEntry,
        target: &Path,
        _metadata: &std::fs::Metadata,
    ) -> bool {
        match self {
            Self::Canonical { .. } => {
                #[cfg(unix)]
                let id = metadata_id(_metadata);
                #[cfg(windows)]
                let id = directory_id(target);
                self.allows_target(target, id)
            }
            // DirEntry::file_type does not follow links.
            Self::Lexical(_) => entry.file_type().is_ok_and(|kind| kind.is_dir()),
        }
    }

    fn allowed_link_target(&self, link: &Path) -> std::io::Result<Option<DirectoryKey>> {
        match self {
            Self::Canonical { .. } => {
                let target = link.canonicalize()?;
                let id = directory_id(&target);
                Ok(self
                    .allows_target(&target, id)
                    .then(|| id.map_or(DirectoryKey::Canonical(target), DirectoryKey::Id)))
            }
            Self::Lexical(_) => Ok(None),
        }
    }
}

/// `stat` a directory entry a discovery walk met, following links. Both walks
/// ([`crate::state`]'s file walk and the `.gitignore` pass in
/// [`crate::discovery`]) go through here, so tests can count the calls.
pub(crate) fn examine_entry(path: &Path) -> std::io::Result<std::fs::Metadata> {
    #[cfg(any(test, feature = "test-support"))]
    EXAMINED_ENTRIES.with(|count| count.set(count.get() + 1));
    std::fs::metadata(path)
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    /// [`examine_entry`] calls on this thread. The walks are serial, so a test
    /// reads the difference across a call.
    pub(crate) static EXAMINED_ENTRIES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Whether the directory listing alone shows that `entry` is a regular file.
/// A walk passes over such a file without [`examine_entry`] when it wouldn't
/// read it: a data folder can hold hundreds of thousands, and on a network
/// drive each `stat` is a round trip.
///
/// `false` means "examine it", which covers links, special files, and an entry
/// whose type can't be read. Where the filesystem doesn't report types, `std`
/// falls back to an `lstat`, so the answer still holds, at the old cost.
///
/// A name without an extension is always examined, because a listing can be
/// wrong: Linux's SMB client lists a link as a regular file on a share mounted
/// with `mfsymlinks`. A link to a directory must still be followed, and its
/// name seldom has an extension, while a data file's nearly always does.
pub(crate) fn is_listed_file(entry: &std::fs::DirEntry) -> bool {
    Path::new(&entry.file_name()).extension().is_some()
        && entry.file_type().is_ok_and(|kind| kind.is_file())
}

/// Restricted Mode keeps discovery to the files it would read anyway. A
/// walk reads no file whose canonical path lies outside every root, whether
/// a file link or a directory link on its path led there; and a link that
/// stays inside a root is followed only to a target the walk would read
/// itself. A repository can commit `leak.R -> ../../.aws/credentials`, or
/// `leak.R -> .git/config` (which holds a CI checkout's token), and
/// diagnostics quote what they parse, so following either would print a
/// file the repository does not own. Trusted walks follow every link (a
/// monorepo `shared.R -> ../shared/x.R`).
///
/// Roots and targets are compared canonically, so `/var` and `/private/var`
/// spellings of one root agree. Each refused path is recorded, as reached
/// rather than as resolved, for the caller's note.
#[derive(Debug, Default)]
pub(crate) struct LinkContainment {
    roots: Vec<PathBuf>,
    refused: Vec<PathBuf>,
}

impl LinkContainment {
    /// Containment for a [`WorkspaceTrust::Restricted`] walk of `roots`;
    /// `None` when trusted. A root that can't be canonicalized is kept as its
    /// normalized absolute path.
    ///
    /// [`WorkspaceTrust::Restricted`]: crate::workspace_trust::WorkspaceTrust::Restricted
    pub(crate) fn for_trust(
        trust: crate::workspace_trust::WorkspaceTrust,
        roots: impl IntoIterator<Item = PathBuf>,
    ) -> Option<Self> {
        (!trust.is_trusted()).then(|| Self::new(roots))
    }

    fn new(roots: impl IntoIterator<Item = PathBuf>) -> Self {
        Self {
            roots: roots
                .into_iter()
                .filter_map(|root| {
                    root.canonicalize()
                        .or_else(|_| normalized_absolute(&root))
                        .ok()
                })
                .collect(),
            refused: Vec::new(),
        }
    }

    /// Whether a canonical path lies inside a root. Enough for a path that
    /// no link led to: a walk start, or a path the operator spelled.
    pub(crate) fn contains(&self, canonical: &Path) -> bool {
        self.roots.iter().any(|root| canonical.starts_with(root))
    }

    /// Whether a link's canonical target is one the walk reaches itself:
    /// inside a root, under no directory it prunes by name (counted from that
    /// root, so a hidden root such as a `.tmpXXXX` directory is fine), and,
    /// for a file, with an extension some walk collects (R, R Markdown,
    /// Quarto, Stan, JAGS). The walk's `.gitignore` and `[workspace].exclude`
    /// filters are checked by [`Self::admit_link`] and [`Self::admit_named`],
    /// which have the exclusions.
    pub(crate) fn admits_link_target(&self, canonical: &Path) -> bool {
        let is_dir = canonical.is_dir();
        self.reaches(canonical, is_dir)
            && (is_dir || {
                use crate::cli::shared::{is_chunk_file, is_jags_file, is_r_file, is_stan_file};
                is_r_file(canonical)
                    || is_chunk_file(canonical)
                    || is_jags_file(canonical)
                    || is_stan_file(canonical)
            })
    }

    /// Inside a root with no pruned directory on the way. `is_dir` counts the
    /// last component as a directory too.
    fn reaches(&self, canonical: &Path, is_dir: bool) -> bool {
        self.roots.iter().any(|root| {
            canonical.strip_prefix(root).is_ok_and(|relative| {
                let directories = if is_dir {
                    relative
                } else {
                    relative.parent().unwrap_or(Path::new(""))
                };
                !directories.components().any(|component| {
                    component
                        .as_os_str()
                        .to_str()
                        .is_some_and(crate::state::should_skip_directory)
                })
            })
        })
    }

    /// Whether a link's target passes [`Self::admits_link_target`] and isn't
    /// dropped by `exclusions` (`.gitignore` only when `gitignore`, as in a
    /// discovery walk), so `leak.R -> private/s.R` and `d -> private` are
    /// refused when `private/` is ignored.
    fn admits_link_target_with(
        &self,
        canonical: &Path,
        exclusions: Option<&crate::config_file::CompiledWorkspaceExclusions>,
        gitignore: bool,
    ) -> bool {
        self.admits_link_target(canonical)
            && !exclusions.is_some_and(|exclusions| {
                if canonical.is_dir() {
                    exclusions.can_prune_directory(canonical)
                        || (gitignore && exclusions.is_gitignored(canonical, true))
                } else {
                    exclusions.is_excluded_path(canonical)
                        || (gitignore && exclusions.is_gitignored(canonical, false))
                }
            })
    }

    /// A file or directory link a walk met: whether the walk may follow it
    /// (see [`Self::admits_link_target_with`]), recording it when not. A link
    /// that can't be resolved (a dangling link) is refused without a record:
    /// there is nothing to read.
    pub(crate) fn admit_link(
        &mut self,
        link: &Path,
        exclusions: Option<&crate::config_file::CompiledWorkspaceExclusions>,
        gitignore: bool,
    ) -> bool {
        let Ok(canonical) = link.canonicalize() else {
            return false;
        };
        let admit = self.admits_link_target_with(&canonical, exclusions, gitignore);
        if !admit {
            self.refuse(link);
        }
        admit
    }

    /// Whether a path named on the command line may be read, recording it
    /// when not. It must resolve inside a root. When a link below a root is
    /// on its way (`leak.R`, `gitdir/`, `gitdir/x.R`), its target must also be
    /// one the walk would follow a link to; a path spelled into a hidden
    /// directory with no link is the operator's choice. A path that doesn't
    /// resolve is admitted, for the caller to report as missing.
    pub(crate) fn admit_named(
        &mut self,
        named: &Path,
        exclusions: Option<&crate::config_file::CompiledWorkspaceExclusions>,
    ) -> bool {
        let admit = self.admits_named(named, exclusions);
        if !admit {
            self.refuse(named);
        }
        admit
    }

    /// [`Self::admit_named`] without the record.
    pub(crate) fn admits_named(
        &self,
        named: &Path,
        exclusions: Option<&crate::config_file::CompiledWorkspaceExclusions>,
    ) -> bool {
        // Dropping a trailing slash keeps `gitdir/` from reading as the
        // directory the link leads to.
        let spelled: PathBuf = named.components().collect();
        let Ok(canonical) = spelled.canonicalize() else {
            return true;
        };
        self.contains(&canonical)
            && (!self.linked_below_root(&spelled)
                || self.admits_link_target_with(&canonical, exclusions, true))
    }

    /// Whether some component of `path` is a link inside a root. A link above
    /// the roots (macOS's `/var`, a linked home) is how the operator reaches
    /// the workspace, not one the repository committed.
    fn linked_below_root(&self, path: &Path) -> bool {
        path.ancestors().any(|ancestor| {
            ancestor
                .symlink_metadata()
                .is_ok_and(|metadata| metadata.file_type().is_symlink())
                && ancestor
                    .parent()
                    .and_then(|parent| parent.canonicalize().ok())
                    .is_some_and(|parent| self.contains(&parent))
        })
    }

    /// Record `path` as refused.
    pub(crate) fn refuse(&mut self, path: &Path) {
        self.refused.push(path.to_owned());
    }

    /// The refused paths, in walk order.
    pub(crate) fn into_refused(self) -> Vec<PathBuf> {
        self.refused
    }
}

/// Restricted Mode's rule for a discovered `raven.toml` or `.lintr`: one that
/// is a link is read only when its target is the same kind of config file
/// (`raven.toml` to `raven.toml`, `.lintr` to `.lintr`), lies inside the
/// folder that holds the link, and is under no
/// directory the walk prunes, so `.lintr -> .git/config`, `.lintr -> .env`,
/// or `raven.toml -> ../../secrets` can't put the target's text into a
/// warning.
pub(crate) fn admits_config_file(path: &Path) -> bool {
    if !path
        .symlink_metadata()
        .is_ok_and(|metadata| metadata.file_type().is_symlink())
    {
        return true;
    }
    let (Some(folder), Ok(canonical)) = (path.parent(), path.canonicalize()) else {
        return false;
    };
    let kind = crate::config_file::ConfigFileKind::from_path(path);
    kind.is_some()
        && crate::config_file::ConfigFileKind::from_path(&canonical) == kind
        && LinkContainment::new([folder.to_owned()]).reaches(&canonical, false)
}

pub(crate) fn scan_root(dir: &Path) -> std::io::Result<ScanRoot> {
    ScanRoot::resolve(dir, dir.canonicalize())
}

/// A walk may start at the workspace itself, even at a filesystem root.
/// Otherwise reject roots and strict ancestors, including `tar_source("..")`.
/// WalkDir follows its starting link even with `follow_links(false)`. Check
/// intermediate links under the workspace too (e.g. `tests/testthat`).
fn checked_workspace(
    workspace: &Path,
    dir: &Path,
    canonicalize: impl Fn(&Path) -> std::io::Result<PathBuf>,
) -> std::io::Result<Option<ScanRoot>> {
    let root = ScanRoot::resolve(workspace, canonicalize(workspace))?;
    // Use like spellings for this comparison only. Keep the canonical root for links.
    // Metadata may still be available when canonicalization fails. Use the
    // original directory for identity even if the path comparison is lexical.
    let allows_start = |base: &Path, start: &Path| {
        start == base
            || (allows_directory(base, start) && !root.aliases_ancestor(directory_id(dir)))
    };
    let allowed = match (&root, canonicalize(dir)) {
        (ScanRoot::Canonical { path, .. }, Ok(start)) => allows_start(path, &start),
        (ScanRoot::Lexical(base), _) => allows_start(base, &normalized_absolute(dir)?),
        (ScanRoot::Canonical { .. }, Err(_)) => {
            allows_start(&normalized_absolute(workspace)?, &normalized_absolute(dir)?)
        }
    };
    if !allowed {
        return Ok(None);
    }
    for path in dir
        .ancestors()
        .take_while(|p| *p != workspace && (p.starts_with(workspace) || *p == dir))
    {
        if path.is_symlink() && root.allowed_link_target(path)?.is_none() {
            return Ok(None);
        }
    }
    Ok(Some(root))
}

pub(crate) fn walk(
    workspace: &Path,
    dir: &Path,
    follow_links: bool,
    keep: impl FnMut(&DirEntry) -> bool,
) -> impl Iterator<Item = walkdir::Result<DirEntry>> {
    try_walk(workspace, dir, follow_links, keep)
        .into_iter()
        .flatten()
}

/// A deliberately pruned start yields an empty walk. A failed start check
/// must leave the package watcher's previously recorded inputs intact.
pub(crate) fn try_walk(
    workspace: &Path,
    dir: &Path,
    follow_links: bool,
    keep: impl FnMut(&DirEntry) -> bool,
) -> std::io::Result<impl Iterator<Item = walkdir::Result<DirEntry>>> {
    let mut walk = WalkDir::new(dir).follow_links(follow_links);
    // When nested paths converge, choose the same spelling on every walk.
    if follow_links {
        walk = walk.sort_by_file_name();
    }
    Ok(checked_workspace(workspace, dir, Path::canonicalize)?
        .map(|root| walk_from(root, walk, keep))
        .into_iter()
        .flatten()
        .flatten())
}

/// Charge each result, including errors and pruned entries. WalkDir reads and
/// sorts a directory *before* yielding it. For accepted directories we charge
/// the children as they arrive. For pruned directories they never arrive, so
/// charge the sort comparisons instead (at least n - 1 for n readable entries).
/// The comparison count depends on the order `read_dir` returns entries, so a
/// tree right at the limit can pass on one filesystem and fail on another; the
/// editor and the CLI on one machine always agree.
/// The sorter must be Send + Sync + 'static even though the walk is synchronous.
pub(crate) fn try_walk_counted(
    workspace: &Path,
    dir: &Path,
    keep: impl FnMut(&DirEntry) -> bool,
) -> std::io::Result<impl Iterator<Item = (usize, Option<walkdir::Result<DirEntry>>)>> {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let comparisons = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&comparisons);
    let walk = WalkDir::new(dir).follow_links(true).sort_by(move |a, b| {
        counter.fetch_add(1, Ordering::Relaxed);
        a.file_name().cmp(b.file_name())
    });
    Ok(checked_workspace(workspace, dir, Path::canonicalize)?
        .map(|root| walk_from(root, walk, keep))
        .into_iter()
        .flatten()
        .map(move |entry| {
            let sorted = comparisons.swap(0, Ordering::Relaxed);
            let cost = if matches!(entry, Some(Ok(_))) {
                1
            } else {
                1 + sorted
            };
            (cost, entry)
        }))
}

/// WalkDir detects loops only along the current path. Visit each directory
/// at most once per outermost link to bound cross-linked siblings while keeping
/// plain paths and independent aliases for source membership and exclusions.
fn walk_from(
    root: ScanRoot,
    walk: WalkDir,
    mut keep: impl FnMut(&DirEntry) -> bool,
) -> impl Iterator<Item = Option<walkdir::Result<DirEntry>>> {
    let mut visited = HashSet::new();
    let mut link_depth = None;
    let mut walk = walk.into_iter();
    let mut accept = move |entry: &DirEntry| {
        if !keep(entry) {
            return false;
        }
        if entry.depth() == 0 || !entry.file_type().is_dir() {
            return true;
        }
        // WalkDir is depth-first. Track the outermost link below the
        // start, which itself may have a noncanonical spelling.
        if link_depth.is_some_and(|depth| entry.depth() <= depth) {
            link_depth = None;
            visited.clear();
        }
        if entry.path_is_symlink() {
            link_depth.get_or_insert(entry.depth());
            return root
                .allowed_link_target(entry.path())
                .ok()
                .flatten()
                .is_some_and(|target| visited.insert(target));
        }
        // Bind mounts and the macOS Data mount look like plain directories.
        let id = directory_id(entry.path());
        if root.aliases_ancestor(id) {
            return false;
        }
        if link_depth.is_none() {
            return true;
        }
        match id {
            Some(id) => visited.insert(DirectoryKey::Id(id)),
            // Without either key we cannot bound revisits under a link.
            None => entry
                .path()
                .canonicalize()
                .is_ok_and(|path| visited.insert(DirectoryKey::Canonical(path))),
        }
    };
    // WalkDir's filter_entry hides rejected entries from the caller.
    std::iter::from_fn(move || {
        let result = walk.next()?;
        if let Ok(entry) = &result
            && !accept(entry)
        {
            if entry.file_type().is_dir() {
                walk.skip_current_dir();
            }
            return Some(None);
        }
        Some(Some(result))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A link inside a root is admitted only to a target the walk reads
    /// itself; components are counted from the root, so a hidden root (a
    /// `.tmpXXXX` tempdir) doesn't refuse everything.
    #[cfg(unix)]
    #[test]
    fn link_targets_must_be_files_the_walk_reads() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::Builder::new()
            .prefix(".hidden")
            .tempdir()
            .unwrap();
        let root = temp.path().canonicalize().unwrap();
        for dir in [".git", "R", "node_modules"] {
            std::fs::create_dir(root.join(dir)).unwrap();
        }
        for file in [
            ".git/config",
            ".git/x.R",
            "R/a.R",
            "R/notes.txt",
            "node_modules/m.R",
        ] {
            std::fs::write(root.join(file), "").unwrap();
        }
        let containment = LinkContainment::new([root.clone()]);
        assert!(containment.admits_link_target(&root.join("R/a.R")));
        assert!(containment.admits_link_target(&root.join("R")));
        for refused in [
            ".git/config",
            ".git/x.R",
            ".git",
            "R/notes.txt",
            "node_modules/m.R",
        ] {
            assert!(
                !containment.admits_link_target(&root.join(refused)),
                "{refused}"
            );
        }

        // A config link is held to its folder and the pruned directories,
        // but not to an R extension.
        std::fs::create_dir(root.join("conf")).unwrap();
        std::fs::write(root.join("conf/raven.toml"), "").unwrap();
        symlink("conf/raven.toml", root.join("raven.toml")).unwrap();
        symlink(".git/config", root.join(".lintr")).unwrap();
        symlink("../outside.toml", root.join("R/raven.toml")).unwrap();
        std::fs::write(root.join("outside.toml"), "").unwrap();
        assert!(admits_config_file(&root.join("raven.toml")));
        assert!(!admits_config_file(&root.join(".lintr")));
        assert!(!admits_config_file(&root.join("R/raven.toml")));
        assert!(admits_config_file(&root.join("conf/raven.toml")));
    }

    #[test]
    fn zero_directory_index_is_unavailable() {
        assert_eq!(directory_id_from_parts(7, 0), None);
        assert_eq!(directory_id_from_parts(0, 42), Some((0, 42)));
    }

    #[cfg(unix)]
    #[test]
    fn follow_links_skips_unidentifiable_directory_under_link() {
        let temp = tempfile::tempdir().unwrap();
        let scripts = temp.path().join("R");
        std::fs::create_dir(&scripts).unwrap();
        std::fs::create_dir_all(temp.path().join("shared/child")).unwrap();
        std::os::unix::fs::symlink("../shared", scripts.join("link")).unwrap();

        let entries: Vec<_> = walk(temp.path(), &scripts, true, |entry| {
            // Make both the identity and canonical path unavailable after readdir.
            if entry.file_name() == "child" {
                std::fs::remove_dir(entry.path()).unwrap();
            }
            true
        })
        .map(|entry| entry.unwrap().into_path())
        .collect();
        assert_eq!(entries, [scripts.clone(), scripts.join("link")]);
    }

    #[cfg(unix)]
    #[test]
    fn follow_links_bounds_mesh_visits_and_keeps_plain_paths() {
        const N: usize = 5;
        let temp = tempfile::tempdir().unwrap();
        let scripts = temp.path().join("R");
        for i in 1..=N {
            let dir = scripts.join(format!("d{i}"));
            std::fs::create_dir_all(&dir).unwrap();
            for j in 1..=N {
                if i != j {
                    std::os::unix::fs::symlink(format!("../d{j}"), dir.join(format!("l{j}")))
                        .unwrap();
                }
            }
        }

        let mut visits = std::collections::HashMap::new();
        let mut plain = HashSet::new();
        for entry in walk(temp.path(), &scripts, true, |_| true) {
            match entry {
                Ok(entry) => {
                    let target = entry.path().canonicalize().unwrap();
                    *visits.entry(target).or_insert(0) += 1;
                    if entry.depth() == 1 {
                        plain.insert(entry.into_path());
                    }
                }
                // WalkDir reports links back to the current path as loops.
                Err(error) => assert!(error.loop_ancestor().is_some(), "{error}"),
            }
        }
        assert_eq!(visits.len(), N + 1);
        // One plain visit plus at most one per outermost link.
        let bound = 1 + N * (N - 1);
        assert!(visits.values().all(|&count| count <= bound), "{visits:?}");
        assert_eq!(plain.len(), N);
    }

    #[test]
    fn follow_links_prunes_plain_directory_with_ancestor_identity() {
        let temp = tempfile::tempdir().unwrap();
        let alias = temp.path().join("mount");
        let sibling = temp.path().join("local");
        std::fs::create_dir_all(alias.join("nested")).unwrap();
        std::fs::create_dir(&sibling).unwrap();
        // Model a bind mount without requiring mount privileges.
        let root = ScanRoot::Canonical {
            path: temp.path().to_owned(),
            ancestor_ids: vec![directory_id(&alias).unwrap()],
        };
        let paths: Vec<_> = walk_from(
            root,
            WalkDir::new(temp.path())
                .follow_links(true)
                .sort_by_file_name(),
            |_| true,
        )
        .flatten()
        .map(|entry| entry.unwrap().into_path())
        .collect();
        assert_eq!(paths, [temp.path(), &sibling]);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn follow_links_prunes_data_mount_below_volumes() {
        let volumes = Path::new("/System/Volumes");
        if !volumes.join("Data").is_dir() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let link = temp.path().join("sys");
        std::os::unix::fs::symlink(volumes, &link).unwrap();
        for start in [link.as_path(), volumes] {
            // Stop at the mount itself even if pruning regresses.
            let mut entries = walk(temp.path(), start, true, |entry| {
                entry.depth() == 0 || entry.file_name() == "Data"
            });
            assert_eq!(entries.next().unwrap().unwrap().path(), start);
            assert!(entries.next().is_none());
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn scan_bound_normalizes_data_workspace_and_target() {
        let workspace = Path::new("/System/Volumes/Data/Users/me/project");
        assert!(allows_directory(
            workspace,
            Path::new("/System/Volumes/Data/System")
        ));
        assert!(!allows_directory(workspace, Path::new("/Users/me")));
        // The literal spelling of an ancestor still counts after normalizing.
        assert!(!allows_directory(workspace, Path::new("/System/Volumes")));
        assert!(!allows_directory(workspace, Path::new("/System")));
    }

    #[cfg(unix)]
    #[test]
    fn scan_bound_rejects_ancestor_identity_under_another_spelling() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let workspace = base.join("project/ws");
        std::fs::create_dir_all(&workspace).unwrap();
        symlink(&base, base.join("alias")).unwrap();
        let ancestor = base.join("alias/project");
        symlink(&ancestor, workspace.join("up")).unwrap();
        let entry = std::fs::read_dir(&workspace)
            .unwrap()
            .next()
            .unwrap()
            .unwrap();
        // Preserve the alternate spelling as a bind mount would. A real
        // canonicalize would remove the symlink used to simulate it.
        assert!(!scan_root(&workspace).unwrap().allows_child(
            &entry,
            &ancestor,
            &entry.path().metadata().unwrap()
        ));
        for start in [ancestor.clone(), ancestor.join("ws")] {
            assert!(
                checked_workspace(&workspace, &start, |path| Ok(path.to_owned()))
                    .unwrap()
                    .is_none()
            );
            assert!(
                checked_workspace(&workspace, &start, canonicalize_except(&start))
                    .unwrap()
                    .is_none()
            );
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn scan_bound_rejects_data_volume_and_firmlink_prefixes() {
        let workspace = Path::new("/Users/me/project");
        let data = Path::new("/System/Volumes/Data");
        assert!(!allows_directory(workspace, data));
        assert!(!allows_directory(workspace, &data.join("Users/me")));
        assert!(!allows_directory(workspace, &data.join("Users/me/project")));
        assert!(allows_directory(workspace, &data.join("Users/other")));
        assert!(allows_directory(
            workspace,
            Path::new("/System/Volumes/Database")
        ));
        assert!(allows_directory(workspace, Path::new("/Volumes/External")));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn scan_bound_rejects_firmlinked_ancestor_and_data_root() {
        let data = Path::new("/System/Volumes/Data");
        if !data.join("private/tmp").is_dir() {
            return;
        }
        let temp = tempfile::tempdir_in("/private/tmp").unwrap();
        let workspace = temp.path().join("ws");
        std::fs::create_dir(&workspace).unwrap();
        let ancestor = data.join(temp.path().strip_prefix("/").unwrap());
        let root = scan_root(&workspace).unwrap();
        for target in [ancestor.as_path(), data] {
            let link = workspace.join("up");
            std::os::unix::fs::symlink(target, &link).unwrap();
            assert!(root.allowed_link_target(&link).unwrap().is_none());
            assert!(
                checked_workspace(&workspace, target, Path::canonicalize)
                    .unwrap()
                    .is_none()
            );
            std::fs::remove_file(link).unwrap();
        }
    }

    #[test]
    fn scan_bound_rejects_filesystem_root_start() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().ancestors().last().unwrap();
        // Ask for only the starting entry, even on regression.
        assert!(walk(temp.path(), root, true, |_| true).next().is_none());
    }

    #[test]
    fn scan_bound_allows_workspace_at_filesystem_root() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().ancestors().last().unwrap();
        assert!(
            checked_workspace(root, root, Path::canonicalize)
                .unwrap()
                .is_some()
        );
        assert!(!allows_directory(root, root));
    }

    #[test]
    fn scan_bound_falls_back_to_normalized_absolute_paths() {
        let temp = tempfile::tempdir().unwrap();
        // Missing paths force canonicalization to fail without volume-specific setup.
        let workspace = temp.path().join("missing");
        let child = workspace.join("scripts");
        assert_eq!(
            checked_workspace(&workspace, &child, Path::canonicalize)
                .unwrap()
                .unwrap()
                .path(),
            workspace
        );
        assert!(
            checked_workspace(&workspace, &child.join("../.."), Path::canonicalize)
                .unwrap()
                .is_none()
        );
        assert!(matches!(
            walk(temp.path(), &child, false, |_| true).next(),
            Some(Err(_))
        ));
    }

    #[cfg(unix)]
    fn canonicalize_except(unresolved: &Path) -> impl Fn(&Path) -> std::io::Result<PathBuf> + Copy {
        move |path| {
            if path == unresolved {
                Err(std::io::ErrorKind::PermissionDenied.into())
            } else {
                path.canonicalize()
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn scan_bound_skips_directory_links_without_canonical_workspace() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("workspace");
        let start = workspace.join("scripts");
        let external = temp.path().join("external");
        std::fs::create_dir_all(start.join("local")).unwrap();
        std::fs::create_dir_all(external.join("nested")).unwrap();
        std::os::unix::fs::symlink(&external, start.join("link")).unwrap();
        let resolve = canonicalize_except(&workspace);
        let root = checked_workspace(&workspace, &start, resolve)
            .unwrap()
            .unwrap();
        for entry in std::fs::read_dir(&start).unwrap() {
            let entry = entry.unwrap();
            assert_eq!(
                root.allows_child(
                    &entry,
                    &entry.path().canonicalize().unwrap(),
                    &entry.path().metadata().unwrap()
                ),
                entry.file_name() == "local"
            );
        }
        let entries: Vec<_> = walk_from(
            root,
            WalkDir::new(&start).follow_links(true).sort_by_file_name(),
            |_| true,
        )
        .flatten()
        .map(|entry| entry.unwrap().into_path())
        .collect();
        assert!(entries.contains(&start.join("local")));
        assert!(!entries.contains(&start.join("link")));
        assert!(
            checked_workspace(&workspace, &start.join("link/nested"), resolve)
                .unwrap()
                .is_none()
        );
    }

    #[cfg(unix)]
    #[test]
    fn scan_bound_keeps_canonical_workspace_when_start_fails() {
        let temp = tempfile::tempdir().unwrap();
        let alias = temp.path().join("alias");
        std::os::unix::fs::symlink(".", &alias).unwrap();
        let start = alias.join("scripts");
        std::fs::create_dir(&start).unwrap();
        let root = checked_workspace(&alias, &start, canonicalize_except(&start))
            .unwrap()
            .unwrap();
        assert!(
            matches!(root, ScanRoot::Canonical { path, .. } if path == temp.path().canonicalize().unwrap())
        );
    }

    #[cfg(unix)]
    #[test]
    fn scan_bound_compares_canonical_paths_across_aliases() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("project/ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let alias = temp.path().join("alias");
        std::os::unix::fs::symlink("project", &alias).unwrap();
        let root = alias.join("ws");
        assert!(walk(&root, &workspace, true, |_| true).next().is_some());
        assert!(
            walk(&root, workspace.parent().unwrap(), true, |_| true)
                .next()
                .is_none()
        );
    }
}
