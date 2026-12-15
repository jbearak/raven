//! Bounds shared by recursive workspace discovery and package/source scans.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use walkdir::{DirEntry, WalkDir};

/// Count all entries before filtering, so a large tree of non-R files is
/// bounded too. This leaves room for large monorepos after vendor pruning.
pub(crate) const MAX_ENTRIES: usize = 250_000;

/// The ignore snapshot, index and CLI target walks have independent budgets
/// but share warnings for one discovery generation.
#[derive(Debug, Default)]
pub(crate) struct WalkWarnings {
    skipped: Mutex<HashSet<PathBuf>>,
    limited: AtomicBool,
}

impl WalkWarnings {
    pub(crate) fn budget(&self) -> WalkBudget<'_> {
        WalkBudget::new(self, MAX_ENTRIES)
    }
}

pub(crate) struct WalkBudget<'a> {
    warnings: &'a WalkWarnings,
    limit: usize,
    visited: usize,
    pub(crate) truncated: bool,
}

impl<'a> WalkBudget<'a> {
    pub(crate) fn new(warnings: &'a WalkWarnings, limit: usize) -> Self {
        Self {
            warnings,
            limit,
            visited: 0,
            truncated: false,
        }
    }

    pub(crate) fn visit(&mut self, directory: &Path) -> bool {
        if self.visited < self.limit {
            self.visited += 1;
            return true;
        }
        self.truncated = true;
        if !self.warnings.limited.swap(true, Ordering::Relaxed) {
            log::warn!(target: "raven::workspace_walk::limit",
                "Workspace scan stopped after {} directory entries at {}. Results may be incomplete. Exclude large directories with [workspace].exclude.",
                self.limit, directory.display());
        }
        false
    }

    /// Both paths are canonical. Checking the target's parent separately
    /// catches filesystem roots on other drives or shares.
    pub(crate) fn allows(&self, root: &Path, path: &Path, target: &Path) -> bool {
        if target.parent().is_some() && !root.starts_with(target) {
            return true;
        }
        if log::log_enabled!(log::Level::Warn)
            && self
                .warnings
                .skipped
                .lock()
                .unwrap()
                .insert(path.to_owned())
        {
            log::warn!(
                "Skipping directory link {} -> {} (workspace root, ancestor or filesystem root)",
                path.display(),
                target.display()
            );
        }
        false
    }

    /// WalkDir follows its starting link even with follow_links(false).
    /// Check the components under the workspace too (e.g. tests/testthat).
    /// Count before pruning, and stop the iterator even if every entry is
    /// rejected by the caller's predicate.
    pub(crate) fn walk(
        &mut self,
        workspace: &Path,
        dir: &Path,
        follow_links: bool,
        mut keep: impl FnMut(&DirEntry) -> bool,
    ) -> impl Iterator<Item = walkdir::Result<DirEntry>> {
        let root = workspace
            .canonicalize()
            .unwrap_or_else(|_| workspace.to_owned());
        let allowed = !self.truncated
            && dir
                .ancestors()
                .take_while(|p| *p != workspace && (p.starts_with(workspace) || *p == dir))
                .all(|p| {
                    !p.is_symlink()
                        || p.canonicalize()
                            .is_ok_and(|target| self.allows(&root, p, &target))
                });
        let mut entries = WalkDir::new(dir).follow_links(follow_links).into_iter();
        std::iter::from_fn(move || {
            while allowed && !self.truncated {
                let item = entries.next()?;
                if !self.visit(dir) {
                    break;
                }
                let Ok(entry) = &item else { return Some(item) };
                if keep(entry)
                    && !(follow_links
                        && entry.depth() > 0
                        && entry.file_type().is_dir()
                        && entry.path_is_symlink()
                        && !entry
                            .path()
                            .canonicalize()
                            .is_ok_and(|target| self.allows(&root, entry.path(), &target)))
                {
                    return Some(item);
                }
                if entry.file_type().is_dir() {
                    entries.skip_current_dir();
                }
            }
            None
        })
    }
}
