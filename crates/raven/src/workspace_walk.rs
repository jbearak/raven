//! Directory checks shared by workspace discovery and package/source scans.

use std::path::{Path, PathBuf};
use walkdir::{DirEntry, WalkDir};

/// A filesystem root on another drive or share may
/// have no relationship to the workspace, so check its parent separately.
pub(crate) fn allows_directory(workspace: &Path, target: &Path) -> bool {
    target.parent().is_some() && !workspace.starts_with(target)
}

/// Some volumes allow directory reads but cannot canonicalize paths.
/// `absolute` alone can leave `..` components on Unix.
fn normalized_absolute(path: &Path) -> std::io::Result<PathBuf> {
    let absolute = std::path::absolute(path)?;
    crate::cross_file::path_resolve::normalize_path_public(&absolute)
        .ok_or_else(|| std::io::ErrorKind::InvalidInput.into())
}

pub(crate) fn scan_root(dir: &Path) -> std::io::Result<PathBuf> {
    dir.canonicalize().or_else(|_| normalized_absolute(dir))
}

/// A walk may start at the workspace itself, even at a filesystem root.
/// Otherwise reject roots and strict ancestors, including `tar_source("..")`.
/// WalkDir follows its starting link even with `follow_links(false)`. Check
/// intermediate links under the workspace too (e.g. `tests/testthat`).
fn checked_workspace(workspace: &Path, dir: &Path) -> std::io::Result<Option<PathBuf>> {
    // Compare like spellings even if only one path can be canonicalized.
    let (root, start) = match (workspace.canonicalize(), dir.canonicalize()) {
        (Ok(root), Ok(start)) => (root, start),
        _ => (normalized_absolute(workspace)?, normalized_absolute(dir)?),
    };
    if start != root && !allows_directory(&root, &start) {
        return Ok(None);
    }
    for path in dir
        .ancestors()
        .take_while(|p| *p != workspace && (p.starts_with(workspace) || *p == dir))
    {
        if path.is_symlink() && !allows_directory(&root, &path.canonicalize()?) {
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
    mut keep: impl FnMut(&DirEntry) -> bool,
) -> std::io::Result<impl Iterator<Item = walkdir::Result<DirEntry>>> {
    Ok(checked_workspace(workspace, dir)?
        .map(|root| {
            WalkDir::new(dir)
                .follow_links(follow_links)
                .into_iter()
                .filter_entry(move |entry| {
                    keep(entry)
                        && (!follow_links
                            || entry.depth() == 0
                            || !entry.file_type().is_dir()
                            || !entry.path_is_symlink()
                            || entry
                                .path()
                                .canonicalize()
                                .is_ok_and(|target| allows_directory(&root, &target)))
                })
        })
        .into_iter()
        .flatten())
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert!(checked_workspace(root, root).unwrap().is_some());
        assert!(!allows_directory(root, root));
    }

    #[test]
    fn scan_bound_falls_back_to_normalized_absolute_paths() {
        let temp = tempfile::tempdir().unwrap();
        // Missing paths force canonicalization to fail without volume-specific setup.
        let workspace = temp.path().join("missing");
        let child = workspace.join("scripts");
        assert_eq!(
            checked_workspace(&workspace, &child).unwrap(),
            Some(workspace.clone())
        );
        assert!(
            checked_workspace(&workspace, &child.join("../.."))
                .unwrap()
                .is_none()
        );
        assert!(matches!(
            walk(temp.path(), &child, false, |_| true).next(),
            Some(Err(_))
        ));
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
