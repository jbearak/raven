//! Workspace Trust: what Raven may run on behalf of a workspace it has not
//! been told to trust.
//!
//! VS Code's Restricted Mode opens a repository without trusting it. The
//! extension reports that state in the client-only `workspaceTrusted`
//! initialization option, and the server reads it **once**, at `initialize`
//! (see [`WorkspaceTrust::from_initialization_options`]). It is never re-read
//! from a later `workspace/didChangeConfiguration` payload, so a settings push
//! that omits the field cannot loosen an established restriction; the extension
//! restarts the server when the user grants trust. A project `raven.toml` can
//! never set it, because it is read from the client layer only. An absent or
//! malformed field means trusted.
//!
//! Workspace commands default to trusted. `--untrusted` or `RAVEN_UNTRUSTED=1`
//! selects Restricted Mode before project settings are merged. This includes
//! `raven --stdio`: the client cannot lift a startup restriction.
//!
//! In [`WorkspaceTrust::Restricted`] mode Raven must not execute
//! workspace-controlled code, and its workspace walks must not follow links
//! to files they wouldn't read on their own (below). Each site that could
//! execute code checks the mode:
//!
//! - Project-layer `packages.rPath` and `packages.additionalLibraryPaths` are
//!   dropped before the merge (`config_file::merged_settings`), so a repository
//!   cannot pick the R binary or the libraries R loads. The client's values,
//!   which VS Code itself limits to user settings in Restricted Mode, apply.
//! - The package-library build never sources `renv/activate.R`, and every R
//!   process it starts, including executable discovery (`which`/`where R`) and
//!   the `R --version` probe, runs in a private directory from
//!   `private_working_dir` rather than the workspace
//!   (`package_library::build_library_inner`). This also covers freeze and
//!   fetch with `--missing-only`, and the background reading of function
//!   arguments (`signature_cache`), which uses the library's own R.
//! - `raven console` refuses to start before R discovery (`console::main`),
//!   since both embedded and plain R can execute workspace code.
//! - Help lookups, in the long-lived process (`help::process`) or one-shot,
//!   run R with `--vanilla` in a fresh private directory, so the
//!   workspace `.Rprofile` and `.Renviron` are not loaded (`help::HelpRuntime`).
//! - The `R/sysdata.rda` fallback, which can ask R to deserialize a workspace
//!   file, is skipped (`backend::sysdata_r_fallback_needed`).
//!
//! It also neither reads nor writes R's answers in the user's cache directory
//! (`r_subprocess::RSubprocess::answer_cache`), which all workspaces share.
//!
//! Static analysis still parses the workspace, `.lintr`, `.Rprofile`, and
//! `.raven/packages.json` without running them, but a restricted walk follows
//! a link only to a file it would read on its own. A repository can commit
//! `leak.R -> ../../.aws/credentials` or `leak.R -> .git/config`, and
//! diagnostics quote the names they parse, so a CI log would print the file.
//! Each walk takes a `workspace_walk::LinkContainment`, which skips any file
//! or directory whose canonical path is outside the roots, whether a file
//! link or a directory link on its path led there, and any link whose target
//! inside a root is under a directory the walk prunes by name, lacks an
//! extension the walks collect, or is dropped by the walk's
//! `.gitignore`/`[workspace].exclude` filters
//! (`workspace_walk::LinkContainment::admit_link`):
//!
//! - The workspace scan (`state::scan_workspace_reporting`), shared by the
//!   language server's startup scan and the CLI's index. Its roots are the
//!   workspace folders, so links between folders stay readable.
//! - `raven check`'s report walk and named paths
//!   (`cli::check::collect_report_targets_with_exclusions`), `raven lint`'s walk
//!   and named paths (rooted at the working directory, plus an explicit
//!   `--config`'s directory, never a discovered one's), and `raven parse`'s
//!   requested files. A named path that resolves outside the workspace is
//!   skipped too, link or not; one with a link on its way (`leak.R`,
//!   `gitdir/x.R`) is held to the link rule; a path spelled into a hidden
//!   directory with no link is not
//!   (`workspace_walk::LinkContainment::admit_named`). The CLI names each
//!   skipped path, never its target, in one stderr note (`raven graph` too);
//!   `raven parse` also gives a skipped named file its error document.
//! - CLI config discovery (`config_file::DiscoveryOptions::with_link_containment`):
//!   a discovered `raven.toml` or `.lintr` that links out of its folder, into
//!   a pruned directory, or to a file not itself named `raven.toml` or
//!   `.lintr` is treated as absent and named in the same note
//!   (`workspace_walk::admits_config_file`). The
//!   language server doesn't set this; its config warnings go to its log.
//!
//! A link that stays inside the workspace can still lead to a file the walk
//! skips. `raven graph` omits rows whose call site or directive is in a file
//! `admit_named` would refuse (`cli::graph::Quotable`). A
//! named path is admitted as spelled, before `raven parse` collapses its
//! `..`. Trusted walks follow every link, as monorepo layouts need.
//!
//! Restricted Mode also keeps source paths inside the workspace folders, so
//! hover, definition, completion, `raven check`, and `raven graph` cannot
//! reveal the contents or existence of files outside them. Each site that
//! could read, list, or probe outside checks the boundary
//! (`source_boundary`):
//!
//! - Path resolution (`path_resolve::resolve_path_rich`, through
//!   `PathContext::source_boundary`) for `source()`, forward and backward
//!   directives, `tar_source()`, and `import::from()`: a target outside is
//!   never read or returned. `source()` paths and directives report it as
//!   `unresolved-source-path` ("not read in restricted mode"); an
//!   `import::from()` module is `import-module-not-found`, and a
//!   `tar_source()` directory adds nothing.
//! - `box::use()` (`box_use::path::resolve_local_module`): an outside base
//!   is skipped unless the spec names a workspace folder below it. An outside
//!   module component also yields `box-module-not-found`. Rhino root discovery
//!   (`box_use::path::rhino_root`) stops at the workspace folder, and no
//!   outside box search root is watched (`Backend::refresh_box_path_watches`).
//! - Shiny application discovery (`cross_file::shiny`,
//!   `candidate_application_root`) ignores outside roots, such as the parent
//!   of a workspace folder named `R`, and outside entry files and helpers.
//! - Path completion (`file_path_intellisense`,
//!   `resolve_completion_base_directories`) drops an outside directory before
//!   listing it.
//! - The on-demand loaders (`Backend::index_file_on_demand` and its
//!   inherited-working-directory variant, and
//!   `WorldState::index_cross_package_resolved_files`) read a stored URI as
//!   is, so they refuse a closed file outside the state's current folders and
//!   library paths (`WorldState::restricted_read_refused`). So does the disk
//!   refresh of an indexed file (`resync_file_from_disk` in `backend.rs`),
//!   since a link can take the place of a folder above it. A closed file
//!   keeps what it resolved before a folder was removed.
//!
//! The normalized path must be inside a workspace folder before any probe.
//! For `source()`, directives, `tar_source()`, `import::from()`, and `box::use()`,
//! the real location must also be inside a workspace folder. Links within
//! or between folders work. Links outside are refused like other outside paths.
//! Without a workspace folder there is no boundary. Each `WorldState` (a
//! server or a CLI run) records its folders and trust in a
//! `WorkspaceFolderRegistration` through
//! `WorldState::register_workspace_folders`, at `initialize`, on
//! `workspace/didChangeWorkspaceFolders`, and in the CLI's workspace setup
//! (`cli::check::build_indexed_state_reporting`). A folder change replaces the
//! record, and in a restricted workspace also drops closed files in a removed
//! folder and re-resolves open buffers, so a removed folder counts as outside.
//! Each site above finds its owner from the workspace root its caller passes
//! (the server's first folder), so a file in no folder (an open buffer in a
//! removed folder, or one opened from outside every folder) is confined like
//! the rest.
//!
//! `source(system.file(...))` is not confined: it reads an installed package,
//! which Restricted Mode reads statically anyway (NAMESPACE, DESCRIPTION),
//! from library paths the workspace cannot choose.

/// Whether the workspace is trusted to influence code Raven executes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WorkspaceTrust {
    /// Historical behavior: Raven may activate the project's renv library, honor
    /// `raven.toml` executable paths, and run R in the workspace directory.
    #[default]
    Trusted,
    /// Restricted Mode. See the module docs for what changes.
    Restricted,
}

impl WorkspaceTrust {
    /// Read the client-only `workspaceTrusted` initialization option.
    ///
    /// Only an explicit `false` restricts. Absent or non-boolean values mean
    /// [`WorkspaceTrust::Trusted`].
    pub fn from_initialization_options(options: &serde_json::Value) -> Self {
        match options.get("workspaceTrusted").and_then(|v| v.as_bool()) {
            Some(false) => Self::Restricted,
            _ => Self::Trusted,
        }
    }

    /// `true` for [`WorkspaceTrust::Trusted`].
    pub fn is_trusted(self) -> bool {
        self == Self::Trusted
    }
}

/// One registration's folders: a language server's workspace folders, or a
/// CLI run's workspace, with whether it is restricted.
struct FolderEntry {
    id: u64,
    restricted: bool,
    folders: Vec<std::path::PathBuf>,
}

/// Every live [`WorkspaceFolderRegistration`] in this process.
///
/// Path resolution builds its contexts from a bare workspace root and file,
/// far from the `WorldState` that knows the trust mode, so it finds the
/// boundary here by path (see [`source_boundary`]). A process normally holds
/// one entry; in-process tests hold one per live server or state.
static FOLDER_REGISTRY: std::sync::RwLock<Vec<FolderEntry>> = std::sync::RwLock::new(Vec::new());

/// Whether [`FOLDER_REGISTRY`] has a restricted entry with a folder, so
/// trusted processes skip the lock.
static ANY_RESTRICTED_FOLDER: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

static NEXT_REGISTRATION_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn update_registry(f: impl FnOnce(&mut Vec<FolderEntry>)) {
    let mut registry = FOLDER_REGISTRY
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    f(&mut registry);
    let any_restricted = registry
        .iter()
        .any(|entry| entry.restricted && !entry.folders.is_empty());
    ANY_RESTRICTED_FOLDER.store(any_restricted, std::sync::atomic::Ordering::Release);
}

/// One owner's entry in the process's folder registry: each `WorldState`
/// (a language server, or a CLI run) holds one. [`Self::replace`] records
/// the owner's current folders and trust, replacing what it recorded before,
/// so a folder removed by `workspace/didChangeWorkspaceFolders` stops
/// counting as inside. Dropping the registration removes the entry.
///
/// Trusted owners register too, so that a file under a trusted server's own
/// workspace root is judged by that server, not by a restricted server in
/// the same process whose folders overlap.
pub(crate) struct WorkspaceFolderRegistration {
    id: u64,
}

impl WorkspaceFolderRegistration {
    /// A registration with no entry yet.
    pub(crate) fn new() -> Self {
        Self {
            id: NEXT_REGISTRATION_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        }
    }

    /// Record `folders` (their `file:` paths) under `trust`, replacing this
    /// owner's previous entry. Call wherever the owner's folders become known
    /// or change: `initialize`, `workspace/didChangeWorkspaceFolders`, and the
    /// CLI's workspace setup.
    pub(crate) fn replace<'a>(
        &self,
        trust: WorkspaceTrust,
        folders: impl IntoIterator<Item = &'a tower_lsp::lsp_types::Url>,
    ) {
        let paths = folder_paths(folders);
        update_registry(|registry| {
            registry.retain(|entry| entry.id != self.id);
            registry.push(FolderEntry {
                id: self.id,
                restricted: !trust.is_trusted(),
                folders: paths,
            });
        });
    }
}

impl Default for WorkspaceFolderRegistration {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for WorkspaceFolderRegistration {
    fn drop(&mut self) {
        update_registry(|registry| registry.retain(|entry| entry.id != self.id));
    }
}

/// The `file:` paths of `folders`, without duplicates.
fn folder_paths<'a>(
    folders: impl IntoIterator<Item = &'a tower_lsp::lsp_types::Url>,
) -> Vec<std::path::PathBuf> {
    let mut paths = Vec::new();
    for folder in folders {
        if let Ok(path) = folder.to_file_path()
            && !paths.contains(&path)
        {
            paths.push(path);
        }
    }
    paths
}

/// Whether an owner with `trust` and `folders` must not read the closed file
/// `path` on demand: the owner is restricted and has a folder, and `path`
/// lies in none of its folders (as written and after resolving links, see
/// [`SourceBoundary::contains`]) and in no library path in `lib_paths`.
///
/// Path resolution already refuses such targets, but a closed file keeps the
/// URIs it resolved before a folder was removed (`tar_source()` members,
/// `box::use()` modules), and on-demand loaders read those URIs as stored.
/// The library paths stay readable because a `source(system.file())` target
/// lies there. They are tested as written: Restricted Mode never lets the
/// workspace choose a library path, and a library may hold packages that are
/// links into a store elsewhere (Nix, Guix).
pub(crate) fn restricted_read_refused(
    trust: WorkspaceTrust,
    folders: &[tower_lsp::lsp_types::Url],
    lib_paths: &[std::path::PathBuf],
    path: &std::path::Path,
) -> bool {
    if trust.is_trusted() {
        return false;
    }
    let folders = folder_paths(folders);
    !folders.is_empty()
        && !SourceBoundary::new(folders).contains(path)
        && !lexically_inside(lib_paths, path)
}

/// Whether `path`, as written, lies in one of `folders`. A path with a `..`
/// component is never inside: resolve it first.
fn lexically_inside(folders: &[std::path::PathBuf], path: &std::path::Path) -> bool {
    !path
        .components()
        .any(|component| component == std::path::Component::ParentDir)
        && folders.iter().any(|folder| path.starts_with(folder))
}

/// The folders a source target must stay inside, for a context whose
/// Restricted Mode confinement applies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SourceBoundary {
    folders: Vec<std::path::PathBuf>,
    canonical_folders: Vec<std::path::PathBuf>,
}

impl SourceBoundary {
    fn new(folders: Vec<std::path::PathBuf>) -> Self {
        let canonical_folders = folders
            .iter()
            .map(|folder| folder.canonicalize().unwrap_or_else(|_| folder.clone()))
            .collect();
        Self {
            folders,
            canonical_folders,
        }
    }

    /// Both the normalized path and its real location must lie in a folder,
    /// though a link can cross between folders. Reject unresolved `..` before
    /// touching disk. Check the longest existing ancestor so a missing name
    /// below a link out of the workspace gets the same refusal as an existing
    /// one. A dangling link is judged by where it points, so creating its
    /// target doesn't change the answer: an internal link to a file not yet
    /// written stays inside (and watchable), and one pointing out is refused
    /// whether or not its target exists. A target this can't place (a `..`
    /// after a dangling link, see `resolve_link_target`) is refused until it
    /// resolves. Any other lookup error, such as a link loop, cannot prove
    /// containment.
    pub(crate) fn contains(&self, path: &std::path::Path) -> bool {
        lexically_inside(&self.folders, path) && self.real_location_inside(path)
    }

    /// Whether the real location of `path`'s longest existing ancestor lies
    /// in a canonical folder, following dangling links through their targets.
    fn real_location_inside(&self, path: &std::path::Path) -> bool {
        use std::io::ErrorKind;
        // About the kernel's own limit on links in one lookup.
        const MAX_DANGLING_LINKS: usize = 40;

        let mut path = path.to_path_buf();
        'links: for _ in 0..=MAX_DANGLING_LINKS {
            // Names below the current ancestor, innermost first.
            let mut missing = Vec::new();
            let mut current = path.as_path();
            loop {
                match current.canonicalize() {
                    Ok(real) => {
                        return self
                            .canonical_folders
                            .iter()
                            .any(|folder| real.starts_with(folder));
                    }
                    Err(error) if error.kind() == ErrorKind::NotFound => {}
                    Err(_) => return false,
                }
                match current.symlink_metadata() {
                    // A genuinely absent name: its parent decides.
                    Err(error) if error.kind() == ErrorKind::NotFound => {
                        let (Some(parent), Some(name)) = (current.parent(), current.file_name())
                        else {
                            return false;
                        };
                        missing.push(name.to_os_string());
                        current = parent;
                    }
                    // A dangling link: continue from where it points.
                    Ok(metadata) if metadata.file_type().is_symlink() => {
                        let (Ok(target), Some(parent)) =
                            (std::fs::read_link(current), current.parent())
                        else {
                            return false;
                        };
                        let Some(mut next) = resolve_link_target(parent, &target) else {
                            return false;
                        };
                        for name in missing.iter().rev() {
                            next.push(name);
                        }
                        path = next;
                        continue 'links;
                    }
                    _ => return false,
                }
            }
        }
        false
    }
}

/// Where a link in `parent` whose target is `target` points, resolving each
/// existing component (links included) before a later `..` applies to it, as
/// the OS does. A `..` after a missing name pops it, which is where it will
/// lead once that name exists as a plain directory (not a link). `None` when
/// a `..` follows a link that doesn't resolve or any other lookup error,
/// since no lexical answer is sure to match. A rooted
/// target keeps its drive or UNC prefix (Windows), or the link's own when it
/// has none; a drive-relative target such as `D:x` is refused, since it
/// depends on a per-drive working directory.
fn resolve_link_target(
    parent: &std::path::Path,
    target: &std::path::Path,
) -> Option<std::path::PathBuf> {
    use std::path::{Component, PathBuf};

    let mut current = parent
        .canonicalize()
        .unwrap_or_else(|_| parent.to_path_buf());
    let mut components = target.components().peekable();
    if let Some(Component::Prefix(prefix)) = components.peek().copied() {
        if !target.has_root() {
            return None;
        }
        current = PathBuf::from(prefix.as_os_str());
        components.next();
    }
    for component in components {
        match component {
            Component::Prefix(_) => return None,
            Component::RootDir => {
                let mut rooted = match current.components().next() {
                    Some(Component::Prefix(prefix)) => PathBuf::from(prefix.as_os_str()),
                    _ => PathBuf::new(),
                };
                rooted.push(component.as_os_str());
                current = rooted;
            }
            Component::CurDir => {}
            Component::ParentDir => {
                match current.canonicalize() {
                    Ok(real) => current = real,
                    Err(error)
                        if error.kind() == std::io::ErrorKind::NotFound
                            && current
                                .symlink_metadata()
                                .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) => {}
                    Err(_) => return None,
                }
                current.pop();
            }
            Component::Normal(name) => {
                current.push(name);
                if let Ok(real) = current.canonicalize() {
                    current = real;
                }
            }
        }
    }
    Some(current)
}

/// The boundary for resolving source targets from `file` against
/// `workspace_root`, or `None` when nothing confines them.
///
/// The owners are the registrations that list `workspace_root` as a folder,
/// or, when none does (or there is no root), those with a folder containing
/// `file` (if there is one: an untitled buffer has none), so a caller that
/// passes no root or a different one still fails closed. If any owner is restricted, the boundary is the folders of the
/// restricted owners; otherwise there is none. Two owners can only tie when
/// two in-process servers share a folder, and then restriction wins.
pub(crate) fn source_boundary(
    workspace_root: Option<&std::path::Path>,
    file: Option<&std::path::Path>,
) -> Option<SourceBoundary> {
    if !ANY_RESTRICTED_FOLDER.load(std::sync::atomic::Ordering::Acquire) {
        return None;
    }
    let registry = FOLDER_REGISTRY
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let lists_root = |entry: &&FolderEntry| {
        workspace_root.is_some_and(|root| entry.folders.iter().any(|folder| folder == root))
    };
    let contains_file = |entry: &&FolderEntry| {
        file.is_some_and(|file| entry.folders.iter().any(|folder| file.starts_with(folder)))
    };
    let owners: Vec<&FolderEntry> = if registry.iter().any(|entry| lists_root(&entry)) {
        registry.iter().filter(lists_root).collect()
    } else {
        registry.iter().filter(contains_file).collect()
    };
    let folders: Vec<_> = owners
        .into_iter()
        .filter(|entry| entry.restricted)
        .flat_map(|entry| entry.folders.iter().cloned())
        .collect();
    drop(registry);
    (!folders.is_empty()).then(|| SourceBoundary::new(folders))
}

/// [`source_boundary`] for a resolver handed the importing file and the
/// owning server's workspace root as a URL (box modules, Shiny application
/// roots, Rhino root discovery). Pass the root wherever the caller has it:
/// without it, a file in no registered folder (an open buffer in a removed
/// folder, or one opened from outside every folder) has no owner and is not
/// confined. `file` is `None` for an untitled buffer, which the root alone
/// confines.
pub(crate) fn source_boundary_for_file(
    workspace_root: Option<&tower_lsp::lsp_types::Url>,
    file: Option<&std::path::Path>,
) -> Option<SourceBoundary> {
    let root = workspace_root.and_then(|root| root.to_file_path().ok());
    source_boundary(root.as_deref(), file)
}

/// Create a fresh, owner-only directory for an R process started on behalf of
/// a restricted workspace.
///
/// R reads `.Rprofile`, `.Renviron`, and `.RData` from its working directory
/// unless told otherwise, and resolves relative library and `PATH` entries
/// against it. A new directory that only the current user can enter contains
/// none of those. It is removed when the returned guard drops, so callers must
/// keep the guard alive until the child exits. Callers that cannot create one
/// must skip the spawn rather than fall back to the inherited directory.
pub(crate) fn private_working_dir() -> std::io::Result<tempfile::TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix("raven-r-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    builder.tempdir()
}

/// `true` when `dir` is a directory with no entries.
#[cfg(test)]
pub(crate) fn is_empty_dir(dir: &std::path::Path) -> bool {
    std::fs::read_dir(dir).is_ok_and(|mut entries| entries.next().is_none())
}

/// A fake `R` for tests: a shell script that appends `"<cwd>|<args>"` to a log
/// for every invocation, answers `--version` like R, and otherwise prints
/// `stdout_line`. Returns `(script, log)`.
#[cfg(all(test, unix))]
pub(crate) fn recording_fake_r(
    dir: &std::path::Path,
    stdout_line: &str,
) -> (std::path::PathBuf, std::path::PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let log = dir.join("calls.log");
    let script = dir.join("R");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nprintf '%s|%s\\n' \"$(pwd -P)\" \"$*\" >> '{}'\n\
             if [ \"$1\" = --version ]; then echo 'R version 4.5.0' >&2; exit 0; fi\n\
             echo '{}'\n",
            log.display(),
            stdout_line
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    (script, log)
}

/// Split a [`recording_fake_r`] log into `(cwd, args)` calls. Arguments may
/// span lines (multi-line `-e` code), so calls are split on the `"<cwd>|"`
/// prefixes of the directories the test expects.
#[cfg(all(test, unix))]
pub(crate) fn fake_r_calls(log: &std::path::Path) -> Vec<(String, String)> {
    let text = std::fs::read_to_string(log).unwrap_or_default();
    let mut calls: Vec<(String, String)> = Vec::new();
    for line in text.lines() {
        match line.split_once('|') {
            Some((cwd, args)) if cwd.starts_with('/') && !cwd.contains(' ') => {
                calls.push((cwd.to_string(), args.to_string()))
            }
            _ => {
                if let Some(last) = calls.last_mut() {
                    last.1.push('\n');
                    last.1.push_str(line);
                }
            }
        }
    }
    calls
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn url(path: &std::path::Path) -> tower_lsp::lsp_types::Url {
        tower_lsp::lsp_types::Url::from_file_path(path).unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn source_boundary_checks_link_targets_in_all_workspace_folders() {
        use std::fs;
        use std::os::unix::fs::symlink;

        let tree = tempfile::tempdir().unwrap();
        let ws = tree.path().join("ws");
        let ext = tree.path().join("ext");
        let opened = tree.path().join("opened");
        fs::create_dir_all(ws.join("real")).unwrap();
        fs::create_dir(&ext).unwrap();
        fs::write(ext.join("helper.R"), "").unwrap();
        fs::write(ws.join("real/local.R"), "").unwrap();
        symlink("../ext", ws.join("linked")).unwrap();
        symlink("../ext/helper.R", ws.join("file.R")).unwrap();
        symlink("../ext/missing.R", ws.join("dangling.R")).unwrap();
        symlink("real", ws.join("alias")).unwrap();
        symlink("ws", &opened).unwrap();

        let registration = WorkspaceFolderRegistration::new();
        registration.replace(WorkspaceTrust::Restricted, [&url(&ws)]);
        let boundary = source_boundary(Some(&ws), None).unwrap();
        assert!(!boundary.contains(&ws.join("linked/helper.R")));
        assert!(!boundary.contains(&ws.join("linked/missing.R")));
        assert!(!boundary.contains(&ws.join("file.R")));
        assert!(!boundary.contains(&ws.join("dangling.R")));
        // A dangling link is judged by its target: inside stays inside (so a
        // file not yet written remains watchable), and a chain that ends
        // outside is refused before and after its target exists.
        symlink("real/later.R", ws.join("pending.R")).unwrap();
        symlink("dangling.R", ws.join("chain.R")).unwrap();
        assert!(boundary.contains(&ws.join("pending.R")));
        assert!(!boundary.contains(&ws.join("chain.R")));
        fs::write(ext.join("missing.R"), "").unwrap();
        assert!(!boundary.contains(&ws.join("chain.R")));
        fs::remove_file(ext.join("missing.R")).unwrap();
        // A `..` after a link in the target applies to the link's target.
        fs::create_dir_all(ws.join("real/nested")).unwrap();
        fs::create_dir_all(ws.join("real/generated")).unwrap();
        fs::write(ws.join("generated"), "").unwrap();
        symlink("real/nested", ws.join("nested-alias")).unwrap();
        symlink("nested-alias/../generated/later.R", ws.join("climb.R")).unwrap();
        assert!(boundary.contains(&ws.join("climb.R")));
        fs::write(ws.join("real/generated/later.R"), "").unwrap();
        assert!(boundary.contains(&ws.join("climb.R")));
        // And a `..` after a link out stays outside, even when the same name
        // exists inside the workspace.
        fs::create_dir(ext.join("d")).unwrap();
        fs::write(ws.join("later.R"), "").unwrap();
        symlink(ext.join("d"), ws.join("out-dir")).unwrap();
        symlink("out-dir/../later.R", ws.join("escape.R")).unwrap();
        assert!(!boundary.contains(&ws.join("escape.R")));
        fs::write(ext.join("later.R"), "").unwrap();
        assert!(!boundary.contains(&ws.join("escape.R")));
        symlink("loop-b.R", ws.join("loop-a.R")).unwrap();
        symlink("loop-a.R", ws.join("loop-b.R")).unwrap();
        assert!(!boundary.contains(&ws.join("loop-a.R")));
        assert!(boundary.contains(&ws.join("alias/local.R")));
        assert!(boundary.contains(&ws.join("alias/missing.R")));

        // A library may hold a package that links into a store elsewhere, as
        // Nix and Guix profiles do; the workspace never chooses the library.
        let library = tree.path().join("library");
        fs::create_dir_all(ext.join("store/pkg")).unwrap();
        fs::write(ext.join("store/pkg/x.R"), "").unwrap();
        fs::create_dir(&library).unwrap();
        symlink(ext.join("store/pkg"), library.join("pkg")).unwrap();
        assert!(!restricted_read_refused(
            WorkspaceTrust::Restricted,
            &[url(&ws)],
            std::slice::from_ref(&library),
            &library.join("pkg/x.R"),
        ));

        // A library root can itself be a symlink, as with Homebrew R.
        assert!(!restricted_read_refused(
            WorkspaceTrust::Restricted,
            &[url(&ext)],
            std::slice::from_ref(&opened),
            &opened.join("real/local.R"),
        ));

        registration.replace(WorkspaceTrust::Restricted, [&url(&opened), &url(&ext)]);
        let boundary = source_boundary(Some(&opened), None).unwrap();
        assert!(boundary.contains(&opened.join("real/local.R")));
        assert!(boundary.contains(&opened.join("linked/helper.R")));
        assert!(!boundary.contains(&ws.join("real/local.R")));
    }

    #[cfg(unix)]
    #[test]
    fn link_target_absolute_path_replaces_the_parent() {
        let parent = tempfile::tempdir().unwrap();
        assert_eq!(
            resolve_link_target(parent.path(), std::path::Path::new("/raven-missing/x.R")),
            Some(std::path::PathBuf::from("/raven-missing/x.R"))
        );
    }

    /// A rooted Windows target keeps its drive, or the link's drive when it
    /// names none, and a drive-relative target is refused.
    #[cfg(windows)]
    #[test]
    fn link_target_keeps_drive_prefix() {
        use std::path::{Path, PathBuf};

        let parent = Path::new(r"Q:\raven-missing\ws");
        assert_eq!(
            resolve_link_target(parent, Path::new(r"R:\ws\later.R")),
            Some(PathBuf::from(r"R:\ws\later.R"))
        );
        assert_eq!(
            resolve_link_target(parent, Path::new(r"\ws\later.R")),
            Some(PathBuf::from(r"Q:\ws\later.R"))
        );
        assert_eq!(resolve_link_target(parent, Path::new(r"R:later.R")), None);
    }

    /// A registration replaces its own folders: a folder it no longer lists
    /// is outside, and dropping it lifts its boundary.
    #[test]
    fn a_registration_replaces_its_folders_and_drops_them() {
        let tree = tempfile::tempdir().unwrap();
        let (a, b) = (tree.path().join("a"), tree.path().join("b"));
        std::fs::create_dir(&a).unwrap();
        std::fs::create_dir(&b).unwrap();
        let file = a.join("main.R");
        let registration = WorkspaceFolderRegistration::new();
        registration.replace(WorkspaceTrust::Restricted, [&url(&a), &url(&b)]);
        let boundary = source_boundary(Some(&a), Some(&file)).unwrap();
        assert!(boundary.contains(&b.join("x.R")));

        registration.replace(WorkspaceTrust::Restricted, [&url(&a)]);
        let boundary = source_boundary(Some(&a), Some(&file)).unwrap();
        assert!(boundary.contains(&a.join("x.R")));
        assert!(!boundary.contains(&b.join("x.R")), "removed folder");
        assert!(!boundary.contains(&a.join("../b/x.R")), "unresolved `..`");

        drop(registration);
        assert_eq!(source_boundary(Some(&a), Some(&file)), None);
    }

    /// Each registration's folders bound only the files it owns, so in-process
    /// servers neither lend each other folders nor confine a trusted one,
    /// whichever way their folders nest. Only an identical folder ties, and
    /// then the restriction wins.
    #[test]
    fn registrations_do_not_affect_each_other() {
        let tree = tempfile::tempdir().unwrap();
        let (restricted, trusted) = (tree.path().join("r"), tree.path().join("t"));
        let r = WorkspaceFolderRegistration::new();
        r.replace(WorkspaceTrust::Restricted, [&url(&restricted)]);
        let t = WorkspaceFolderRegistration::new();
        t.replace(WorkspaceTrust::Trusted, [&url(&trusted)]);

        // Disjoint: the restricted server is not lent the trusted folder,
        // and the trusted server is not confined.
        let boundary =
            source_boundary(Some(&restricted), Some(&restricted.join("main.R"))).unwrap();
        assert!(!boundary.contains(&trusted.join("x.R")));
        assert_eq!(
            source_boundary(Some(&trusted), Some(&trusted.join("main.R"))),
            None
        );

        // Nested, trusted outside: a trusted server whose root contains the
        // restricted folder judges its own files, even inside that folder.
        t.replace(WorkspaceTrust::Trusted, [&url(tree.path())]);
        assert_eq!(
            source_boundary(Some(tree.path()), Some(&restricted.join("main.R"))),
            None
        );
        assert!(source_boundary(Some(&restricted), Some(&restricted.join("main.R"))).is_some());

        // Nested, trusted inside: the trusted server's own root wins there.
        let inner = restricted.join("inner");
        r.replace(WorkspaceTrust::Restricted, [&url(&restricted)]);
        t.replace(WorkspaceTrust::Trusted, [&url(&inner)]);
        assert_eq!(
            source_boundary(Some(&inner), Some(&inner.join("main.R"))),
            None
        );

        // No root (or an unregistered one): judged by the file, fail closed.
        assert!(source_boundary(None, Some(&restricted.join("main.R"))).is_some());
        assert!(source_boundary(Some(tree.path()), Some(&restricted.join("x.R"))).is_some());

        // Identical folder: restriction wins.
        t.replace(WorkspaceTrust::Trusted, [&url(&restricted)]);
        assert!(source_boundary(Some(&restricted), Some(&restricted.join("main.R"))).is_some());
    }

    #[test]
    fn only_explicit_false_restricts() {
        assert_eq!(
            WorkspaceTrust::from_initialization_options(&json!({ "workspaceTrusted": false })),
            WorkspaceTrust::Restricted
        );
        for trusted in [
            json!({ "workspaceTrusted": true }),
            json!({}),
            serde_json::Value::Null,
            json!({ "workspaceTrusted": "no" }),
            json!({ "packages": { "workspaceTrusted": false } }),
        ] {
            assert_eq!(
                WorkspaceTrust::from_initialization_options(&trusted),
                WorkspaceTrust::Trusted,
                "{trusted}"
            );
        }
    }

    #[test]
    fn private_working_dir_is_fresh_empty_and_owner_only() {
        let dir = private_working_dir().unwrap();
        assert!(is_empty_dir(dir.path()));
        assert_ne!(dir.path(), std::env::current_dir().unwrap());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.path()).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700);
        }
        let path = dir.path().to_path_buf();
        drop(dir);
        assert!(!path.exists());
    }
}
