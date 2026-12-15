//! Directory checks shared by workspace discovery and package/source scans.

use std::path::{Path, PathBuf};
use walkdir::{DirEntry, WalkDir};

/// Both paths must be canonical. A root on another drive or share may
/// have no relationship to the workspace, so check its parent separately.
pub(crate) fn allows_directory(workspace: &Path, target: &Path) -> bool {
    target.parent().is_some() && !workspace.starts_with(target)
}

/// A walk can start at the workspace itself but never at a filesystem root
/// or a strict ancestor, even for a plain relative path like `tar_source("..")`.
/// WalkDir follows its starting link even with `follow_links(false)`. Check
/// intermediate links under the workspace too (e.g. `tests/testthat`).
fn checked_workspace(workspace: &Path, dir: &Path) -> Option<PathBuf> {
    let root = workspace.canonicalize().ok()?;
    let start = dir.canonicalize().ok()?;
    if start.parent().is_none() || (start != root && root.starts_with(&start)) {
        return None;
    }
    for path in dir
        .ancestors()
        .take_while(|p| *p != workspace && (p.starts_with(workspace) || *p == dir))
    {
        if path.is_symlink() && !allows_directory(&root, &path.canonicalize().ok()?) {
            return None;
        }
    }
    Some(root)
}

pub(crate) fn walk(
    workspace: &Path,
    dir: &Path,
    follow_links: bool,
    mut keep: impl FnMut(&DirEntry) -> bool,
) -> impl Iterator<Item = walkdir::Result<DirEntry>> {
    checked_workspace(workspace, dir)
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
        .flatten()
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
    fn scan_bound_requires_canonical_workspace_and_start() {
        let temp = tempfile::tempdir().unwrap();
        let missing = temp.path().join("missing");
        for (workspace, dir) in [
            (missing.as_path(), temp.path()),
            (temp.path(), missing.as_path()),
        ] {
            assert!(walk(workspace, dir, false, |_| true).next().is_none());
        }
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
