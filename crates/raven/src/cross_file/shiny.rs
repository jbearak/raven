//! Filesystem enrichment for Shiny's implicit application loading conventions.
//!
//! Discovery is deliberately bounded to conventional candidate files and the
//! candidate application's direct children. Scope queries consume the finalized
//! topology from metadata and never inspect the filesystem.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use tower_lsp::lsp_types::Url;

use crate::config_file::exclusions::CompiledWorkspaceExclusions;
use crate::workspace_trust::SourceBoundary;

use super::types::{ShinyApplicationMetadata, ShinyApplicationMode, ShinyFileRole};

/// Bound implicit helper topology to the same limit as explicit list-files
/// source batches. An oversized directory fails closed as an empty helper batch.
///
/// Discovery runs once per file in an `R/` directory, so the listing stops as
/// soon as the batch exceeds this limit; a full listing per file made an
/// `R/` directory cost time quadratic in its size.
const MAX_SHINY_HELPERS: usize = 256;

#[derive(Debug, Clone, Default)]
pub(crate) struct ShinyExpansion {
    pub metadata: Option<ShinyApplicationMetadata>,
    /// Lexical application directory used for runtime relative-path semantics.
    pub application_working_directory: Option<PathBuf>,
    /// Exact selected `server.R` or `app.R` path used to bootstrap direct member opens.
    pub selected_entry: Option<PathBuf>,
    pub global: Option<PathBuf>,
    pub helpers: Vec<PathBuf>,
    /// The lexical and canonical application directories and their `R/`
    /// directories. Watch matching is recursive (`paths_overlap`), so these
    /// cover every conventional file and helper; listing each entry too would
    /// make every file in `R/` hold the whole directory.
    pub watch_paths: Vec<PathBuf>,
}

/// Discover the implicit Shiny topology relevant to `uri`.
///
/// Only conventional entry/global names and direct `R/*.[Rr]` candidates enter
/// this path. This keeps ordinary files filesystem-free during enrichment.
///
/// The cost per call is one scan of the application directory and, only when
/// it holds `server.R` or `app.R`, a scan of `R/` that stops past
/// [`MAX_SHINY_HELPERS`] helpers. Every file of an `R/` directory runs this, so
/// nothing here may grow with the size of `R/`. The application directory
/// holds whatever else sits beside `R/` (a data dump can be 100,000 files), so
/// its scan is shared by every call in one `DirListingScope`
/// ([`conventional_entries`]); a caller that runs this for many files holds a
/// scope across them.
pub(crate) fn discover_shiny_application(
    uri: &Url,
    exclusions: &CompiledWorkspaceExclusions,
    workspace_root: Option<&Url>,
) -> ShinyExpansion {
    if exclusions.is_excluded_uri(uri) {
        return ShinyExpansion::default();
    }
    let Some(path) = uri.to_file_path().ok() else {
        return ShinyExpansion::default();
    };
    let Some((application_root, boundary)) = candidate_application_root(&path, workspace_root)
    else {
        return ShinyExpansion::default();
    };

    let application_identity = canonical_identity_path(&application_root);
    let mut result = ShinyExpansion {
        watch_paths: vec![
            application_root.clone(),
            application_root.join("R"),
            application_identity.clone(),
            application_identity.join("R"),
        ],
        ..ShinyExpansion::default()
    };

    // A conventional file, the R directory, or an individual helper may
    // itself be a link outside an otherwise allowed application root.
    let allowed = |path: &Path| {
        boundary
            .as_ref()
            .is_none_or(|boundary| boundary.contains(path))
    };
    let root_entries = conventional_entries(&application_root)
        .into_iter()
        .filter(|entry| !exclusions.is_excluded_path(entry) && allowed(entry))
        .collect::<Vec<_>>();
    let server = select_case_insensitive_file(&root_entries, "server.R");
    let app = select_case_insensitive_file(&root_entries, "app.R");
    let mode = if server.is_some() {
        Some(ShinyApplicationMode::Legacy)
    } else if app.is_some() {
        Some(ShinyApplicationMode::SingleFile)
    } else {
        None
    };

    let ui = select_case_insensitive_file(&root_entries, "ui.R");
    let global = select_case_insensitive_file(&root_entries, "global.R");
    let helpers_dir = application_root.join("R");
    // Without an entry every file is a candidate and no helper is returned,
    // so `R/` is not read at all.
    let helpers =
        if mode.is_none() || exclusions.can_prune_directory(&helpers_dir) || !allowed(&helpers_dir)
        {
            Vec::new()
        } else {
            read_helpers(&helpers_dir, exclusions, allowed)
        };

    let role = match mode {
        Some(ShinyApplicationMode::Legacy) => {
            if server
                .as_ref()
                .is_some_and(|selected| paths_refer_to_same_file(selected, &path))
            {
                ShinyFileRole::ServerEntry
            } else if ui
                .as_ref()
                .is_some_and(|selected| paths_refer_to_same_file(selected, &path))
            {
                ShinyFileRole::UiEntry
            } else if global
                .as_ref()
                .is_some_and(|selected| paths_refer_to_same_file(selected, &path))
            {
                ShinyFileRole::LegacyGlobal
            } else if let Some(ordinal) = helpers
                .iter()
                .position(|helper| paths_refer_to_same_file(helper, &path))
            {
                ShinyFileRole::Helper {
                    ordinal: ordinal as u32,
                }
            } else {
                ShinyFileRole::Candidate
            }
        }
        Some(ShinyApplicationMode::SingleFile) => {
            if app
                .as_ref()
                .is_some_and(|selected| paths_refer_to_same_file(selected, &path))
            {
                ShinyFileRole::AppEntry
            } else if let Some(ordinal) = helpers
                .iter()
                .position(|helper| paths_refer_to_same_file(helper, &path))
            {
                ShinyFileRole::Helper {
                    ordinal: ordinal as u32,
                }
            } else {
                ShinyFileRole::Candidate
            }
        }
        None => ShinyFileRole::Candidate,
    };

    let active_entry = role.is_entry();
    let metadata = ShinyApplicationMetadata {
        application_root: application_root.to_string_lossy().into_owned(),
        application_identity: Some(application_identity.to_string_lossy().into_owned()),
        mode,
        role,
    };
    let active_participant = metadata.is_active_participant();
    result.metadata = Some(metadata);
    if active_participant {
        result.application_working_directory = Some(application_root);
        result.selected_entry = match mode {
            Some(ShinyApplicationMode::Legacy) => server.map(|path| canonical_identity_path(&path)),
            Some(ShinyApplicationMode::SingleFile) => {
                app.map(|path| canonical_identity_path(&path))
            }
            None => None,
        };
    }
    if active_entry {
        if mode == Some(ShinyApplicationMode::Legacy) {
            result.global = global.map(|path| canonical_identity_path(&path));
        }
        result.helpers = helpers
            .into_iter()
            .map(|path| canonical_identity_path(&path))
            .collect();
    }
    result.watch_paths.sort();
    result.watch_paths.dedup();
    result
}

/// Whether a filesystem event can change one file's implicit Shiny layout.
///
/// Shiny watches direct application children, but the generic source-batch watch
/// registry stores directory roots whose overlap test is recursive. Filtering at
/// owner selection prevents unrelated descendants (for example package `data/`
/// or `R/` changes before an application entry exists) from turning ordinary
/// watcher notifications into open source-batch transactions. Incomplete
/// candidates still react to `server.R` / `app.R` creation; once a mode exists,
/// direct helper and other conventional-file events can change active roles.
pub(crate) fn filesystem_event_affects_application(
    application: &ShinyApplicationMetadata,
    event_path: &Path,
) -> bool {
    let lexical_root = Path::new(&application.application_root);
    if filesystem_event_affects_root(application, event_path, lexical_root) {
        return true;
    }
    application
        .application_identity
        .as_deref()
        .map(Path::new)
        .is_some_and(|identity_root| {
            identity_root != lexical_root
                && filesystem_event_affects_root(application, event_path, identity_root)
        })
}

fn filesystem_event_affects_root(
    application: &ShinyApplicationMetadata,
    event_path: &Path,
    application_root: &Path,
) -> bool {
    let mut event_components = event_path.components();
    for root_component in application_root.components() {
        let Some(event_component) = event_components.next() else {
            return false;
        };
        if !super::tar_source::path_components_eq_ignore_ascii_case(event_component, root_component)
        {
            return false;
        }
    }
    let relative: Vec<_> = event_components.collect();
    match relative.as_slice() {
        [] => true,
        [name] => {
            let name = name.as_os_str();
            os_str_eq_ignore_ascii_case(name, OsStr::new("server.R"))
                || os_str_eq_ignore_ascii_case(name, OsStr::new("app.R"))
                || (application.mode.is_some()
                    && (os_str_eq_ignore_ascii_case(name, OsStr::new("ui.R"))
                        || os_str_eq_ignore_ascii_case(name, OsStr::new("global.R"))
                        || os_str_eq_ignore_ascii_case(name, OsStr::new("R"))))
        }
        [directory, name] => {
            application.mode.is_some()
                && os_str_eq_ignore_ascii_case(directory.as_os_str(), OsStr::new("R"))
                && Path::new(name.as_os_str())
                    .extension()
                    .is_some_and(|extension| {
                        os_str_eq_ignore_ascii_case(extension, OsStr::new("R"))
                    })
        }
        _ => false,
    }
}

fn canonical_identity_path(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

/// The application directory for `path` and the boundary for its members.
/// In a restricted workspace (found
/// from `workspace_root`, or else from `path`) a root outside the workspace
/// folders (the parent of a workspace folder named `R`) is ignored, so its
/// entry files are never read (see [`crate::workspace_trust`]).
fn candidate_application_root(
    path: &Path,
    workspace_root: Option<&Url>,
) -> Option<(PathBuf, Option<SourceBoundary>)> {
    let root = conventional_application_root(path)?;
    let boundary = crate::workspace_trust::source_boundary_for_file(workspace_root, Some(path));
    boundary
        .as_ref()
        .is_none_or(|boundary| boundary.contains(&root))
        .then_some((root, boundary))
}

fn conventional_application_root(path: &Path) -> Option<PathBuf> {
    let name = path.file_name()?;
    if ["app.R", "server.R", "ui.R", "global.R"]
        .iter()
        .any(|candidate| os_str_eq_ignore_ascii_case(name, OsStr::new(candidate)))
    {
        return path.parent().map(Path::to_path_buf);
    }

    let parent = path.parent()?;
    if parent.file_name() == Some(OsStr::new("R")) && has_r_extension(path) {
        return parent.parent().map(Path::to_path_buf);
    }
    None
}

thread_local! {
    /// [`read_conventional_entries`] results for the `DirListingScope` whose
    /// id is the tag; stale entries are dropped on the next call in a new
    /// scope.
    static CONVENTIONAL_ENTRIES: RefCell<(u64, HashMap<PathBuf, Vec<PathBuf>>)> =
        RefCell::new((0, HashMap::new()));
}

/// [`read_conventional_entries`], read once per directory while a
/// `DirListingScope` is open on this thread, like the case lookups' listings:
/// a file created or renamed during a scope is seen by the next one. Without a
/// scope every call scans again.
fn conventional_entries(directory: &Path) -> Vec<PathBuf> {
    let Some(scope) = super::path_resolve::dir_listing_scope_id() else {
        return read_conventional_entries(directory);
    };
    with_conventional_memo(scope, |memo| {
        memo.entry(directory.to_path_buf())
            .or_insert_with(|| read_conventional_entries(directory))
            .clone()
    })
}

/// Run `f` on [`CONVENTIONAL_ENTRIES`]'s memo for scope `scope`, emptying it
/// first if it belongs to an earlier scope.
fn with_conventional_memo<R>(
    scope: u64,
    f: impl FnOnce(&mut HashMap<PathBuf, Vec<PathBuf>>) -> R,
) -> R {
    CONVENTIONAL_ENTRIES.with(|cache| {
        let mut cache = cache.borrow_mut();
        let (tag, memo) = &mut *cache;
        if *tag != scope {
            *tag = scope;
            memo.clear();
        }
        f(memo)
    })
}

/// The application directory [`discover_shiny_application`] would read for
/// `uri`, with the entries it would read there, for a caller that opens many
/// files one at a time with `.await`s between them and so cannot hold one
/// `DirListingScope` across the opens. Read them all in one scope, then pass
/// each file's pair to [`seed_application_entries`] inside the scope that opens
/// it. `None` when `uri` is not a Shiny candidate.
pub(crate) fn prepare_application_entries(
    uri: &Url,
    workspace_root: Option<&Url>,
) -> Option<(PathBuf, ApplicationEntries)> {
    let path = uri.to_file_path().ok()?;
    let (root, _) = candidate_application_root(&path, workspace_root)?;
    let entries = conventional_entries(&root);
    Some((root, ApplicationEntries(entries)))
}

/// What [`prepare_application_entries`] read from one application directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ApplicationEntries(Vec<PathBuf>);

/// Make the open `DirListingScope` use `entries` for `root` instead of reading
/// the directory again. A no-op without a scope, or once the scope has read
/// `root` itself.
pub(crate) fn seed_application_entries(root: &Path, entries: ApplicationEntries) {
    let Some(scope) = super::path_resolve::dir_listing_scope_id() else {
        return;
    };
    with_conventional_memo(scope, |memo| {
        memo.entry(root.to_path_buf()).or_insert(entries.0);
    });
}

/// The direct entries of `directory` whose names match a conventional Shiny
/// file name ASCII-case-insensitively, in C-locale order. Selection reads only
/// these, so other entries are neither kept nor stat'ed. An unreadable
/// directory or entry yields nothing.
fn read_conventional_entries(directory: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return Vec::new();
    };
    let mut paths = Vec::new();
    for entry in entries {
        let Ok(entry) = entry else {
            return Vec::new();
        };
        let name = entry.file_name();
        if ["server.R", "app.R", "ui.R", "global.R"]
            .iter()
            .any(|conventional| os_str_eq_ignore_ascii_case(&name, OsStr::new(conventional)))
        {
            paths.push(entry.path());
        }
    }
    paths.sort_by_cached_key(|path| c_locale_file_name_key(path));
    paths
}

/// The helper batch in `helpers_dir`: its direct, visible, non-excluded
/// `*.[Rr]` regular files (symlinks followed) in C-locale order.
///
/// The batch is empty when the directory or one of its entries cannot be
/// read, when it holds a non-excluded `_disable_autoload.R` (any case, any
/// entry type), or when it has more than [`MAX_SHINY_HELPERS`] helpers. Each of
/// those empties the batch whatever else the directory holds, so the scan
/// stops at the first one it meets.
fn read_helpers(
    helpers_dir: &Path,
    exclusions: &CompiledWorkspaceExclusions,
    allowed: impl Fn(&Path) -> bool,
) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(helpers_dir) else {
        return Vec::new();
    };
    let mut helpers = Vec::new();
    // Listing types skip a `stat` per entry, but a directory that can be
    // listed and not searched (`r--`) lists regular files that `stat` cannot
    // reach. Probe one accepted entry so such a directory yields no helpers,
    // as a per-path `is_file()` gave before.
    let mut searchable = None;
    for entry in entries {
        let Ok(entry) = entry else {
            return Vec::new();
        };
        let path = entry.path();
        // `_disable_autoload.R` has an R extension too, so this test comes
        // first without hiding the marker.
        if !has_r_extension(&path) || exclusions.is_excluded_path(&path) {
            continue;
        }
        let name = entry.file_name();
        if os_str_eq_ignore_ascii_case(&name, OsStr::new("_disable_autoload.R")) {
            return Vec::new();
        }
        // Only the marker's name is read, so it counts whatever it is, even a
        // dangling or outside link. A helper must be allowed.
        if !allowed(&path) {
            continue;
        }
        if os_str_starts_with_ascii_dot(&name) || !is_regular_file(&entry, &path) {
            continue;
        }
        if !*searchable.get_or_insert_with(|| path.is_file()) {
            return Vec::new();
        }
        helpers.push(path);
        if helpers.len() > MAX_SHINY_HELPERS {
            log::warn!(
                "Shiny helper batch at {} has more than {} members; ignoring the batch",
                helpers_dir.display(),
                MAX_SHINY_HELPERS
            );
            return Vec::new();
        }
    }
    helpers.sort_by_cached_key(|path| c_locale_file_name_key(path));
    helpers
}

/// Whether `entry` is a regular file, following a symlink. The entry's own
/// type needs no `stat` on most filesystems; only a symlink is resolved.
fn is_regular_file(entry: &std::fs::DirEntry, path: &Path) -> bool {
    match entry.file_type() {
        Ok(file_type) if file_type.is_symlink() => path.is_file(),
        Ok(file_type) => file_type.is_file(),
        Err(_) => path.is_file(),
    }
}

/// Exact conventional spelling wins; otherwise one unique ASCII-case-insensitive
/// match is accepted. Ambiguous inexact matches fail closed.
fn select_case_insensitive_file(entries: &[PathBuf], expected: &str) -> Option<PathBuf> {
    if let Some(exact) = entries
        .iter()
        .find(|entry| entry.is_file() && entry.file_name() == Some(OsStr::new(expected)))
    {
        return Some(exact.clone());
    }
    let mut matches = entries.iter().filter(|entry| {
        entry.is_file()
            && entry
                .file_name()
                .is_some_and(|name| os_str_eq_ignore_ascii_case(name, OsStr::new(expected)))
    });
    let first = matches.next()?.clone();
    matches.next().is_none().then_some(first)
}

fn has_r_extension(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| os_str_eq_ignore_ascii_case(extension, OsStr::new("R")))
}

fn paths_refer_to_same_file(left: &Path, right: &Path) -> bool {
    left == right
        || left
            .canonicalize()
            .ok()
            .zip(right.canonicalize().ok())
            .is_some_and(|(left, right)| left == right)
}

#[cfg(unix)]
fn os_str_starts_with_ascii_dot(value: &OsStr) -> bool {
    use std::os::unix::ffi::OsStrExt;
    value.as_bytes().first() == Some(&b'.')
}

#[cfg(windows)]
fn os_str_starts_with_ascii_dot(value: &OsStr) -> bool {
    use std::os::windows::ffi::OsStrExt;
    value.encode_wide().next() == Some(u16::from(b'.'))
}

#[cfg(unix)]
fn os_str_eq_ignore_ascii_case(left: &OsStr, right: &OsStr) -> bool {
    use std::os::unix::ffi::OsStrExt;
    left.as_bytes().eq_ignore_ascii_case(right.as_bytes())
}

#[cfg(windows)]
fn os_str_eq_ignore_ascii_case(left: &OsStr, right: &OsStr) -> bool {
    use std::os::windows::ffi::OsStrExt;
    let left: Vec<_> = left.encode_wide().collect();
    let right: Vec<_> = right.encode_wide().collect();
    left.len() == right.len()
        && left.iter().zip(right.iter()).all(|(left, right)| {
            left == right
                || u8::try_from(*left)
                    .ok()
                    .zip(u8::try_from(*right).ok())
                    .is_some_and(|(left, right)| left.eq_ignore_ascii_case(&right))
        })
}

#[cfg(unix)]
fn c_locale_file_name_key(path: &Path) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    path.file_name()
        .map(OsStr::as_bytes)
        .unwrap_or_default()
        .to_vec()
}

#[cfg(windows)]
fn c_locale_file_name_key(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.file_name()
        .map(|name| name.encode_wide().collect())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cross_file::path_resolve::DirListingScope;
    use tempfile::TempDir;

    fn write(path: &Path) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "").unwrap();
    }

    fn uri(path: &Path) -> Url {
        Url::from_file_path(path).unwrap()
    }

    fn discover(uri: &Url) -> ShinyExpansion {
        discover_shiny_application(uri, &CompiledWorkspaceExclusions::default(), None)
    }

    fn exclusions(root: &Path, patterns: &[&str]) -> CompiledWorkspaceExclusions {
        crate::config_file::compile_workspace_exclusions(
            &serde_json::json!({ "workspace": { "exclude": patterns } }),
            vec![root.to_path_buf()],
        )
    }

    /// The disable marker counts even when the boundary refuses it (a
    /// dangling or outside link), because only its name is read.
    #[cfg(unix)]
    #[test]
    fn refused_disable_marker_still_disables_helpers() {
        let root = TempDir::new().unwrap();
        let helpers = root.path().join("R");
        write(&helpers.join("helper.R"));
        std::os::unix::fs::symlink("missing-marker", helpers.join("_disable_autoload.R")).unwrap();
        let allowed = |path: &Path| path.exists();
        assert!(
            read_helpers(&helpers, &CompiledWorkspaceExclusions::default(), allowed).is_empty()
        );
        std::fs::remove_file(helpers.join("_disable_autoload.R")).unwrap();
        assert_eq!(
            read_helpers(&helpers, &CompiledWorkspaceExclusions::default(), allowed),
            [helpers.join("helper.R")]
        );
    }

    #[test]
    fn incomplete_candidate_events_only_react_to_mode_selection() {
        let root = TempDir::new().unwrap();
        write(&root.path().join("R/candidate.R"));
        let expansion = discover(&uri(&root.path().join("R/candidate.R")));
        let application = expansion.metadata.as_ref().unwrap();
        assert_eq!(application.mode, None);

        assert!(filesystem_event_affects_application(
            application,
            &root.path().join("SERVER.r")
        ));
        assert!(filesystem_event_affects_application(
            application,
            &root.path().join("app.R")
        ));
        assert!(!filesystem_event_affects_application(
            application,
            &root.path().join("R/new.R")
        ));
        assert!(!filesystem_event_affects_application(
            application,
            &root.path().join("data/new.csv")
        ));
    }

    #[test]
    fn selected_mode_events_follow_direct_shiny_topology() {
        let root = TempDir::new().unwrap();
        write(&root.path().join("server.R"));
        write(&root.path().join("R/helper.R"));
        let expansion = discover(&uri(&root.path().join("server.R")));
        let application = expansion.metadata.as_ref().unwrap();

        assert!(filesystem_event_affects_application(
            application,
            &root.path().join("global.r")
        ));
        assert!(filesystem_event_affects_application(
            application,
            &root.path().join("R/new.R")
        ));
        assert!(filesystem_event_affects_application(
            application,
            &root.path().join("R/_DISABLE_AUTOLOAD.r")
        ));
        assert!(!filesystem_event_affects_application(
            application,
            &root.path().join("R/nested/new.R")
        ));
        assert!(!filesystem_event_affects_application(
            application,
            &root.path().join("data/new.csv")
        ));
    }

    #[test]
    fn filesystem_events_match_application_paths_ascii_case_insensitively() {
        let incomplete = ShinyApplicationMetadata {
            application_root: "/Workspace/MyApp".into(),
            application_identity: None,
            mode: None,
            role: ShinyFileRole::Candidate,
        };
        assert!(filesystem_event_affects_application(
            &incomplete,
            Path::new("/workspace/myapp/SERVER.r")
        ));

        let active = ShinyApplicationMetadata {
            mode: Some(ShinyApplicationMode::SingleFile),
            ..incomplete
        };
        assert!(filesystem_event_affects_application(
            &active,
            Path::new("/WORKSPACE/MYAPP/r/new.r")
        ));
        assert!(filesystem_event_affects_application(
            &active,
            Path::new("/workspace/myapp/GLOBAL.R")
        ));
    }

    #[cfg(windows)]
    #[test]
    fn filesystem_events_match_verbatim_canonical_windows_root() {
        let application = ShinyApplicationMetadata {
            application_root: r"C:\linked-app".into(),
            application_identity: Some(r"\\?\C:\real-app".into()),
            mode: Some(ShinyApplicationMode::SingleFile),
            role: ShinyFileRole::AppEntry,
        };
        assert!(filesystem_event_affects_application(
            &application,
            Path::new(r"c:\REAL-APP\r\helper.R")
        ));
    }

    /// A restricted workspace folder named `R` is not a Shiny helper
    /// directory of its parent, which lies outside: nothing there is read,
    /// and the outside `server.R` is not offered as the entry to open.
    #[test]
    fn restricted_workspace_folder_named_r_has_no_outside_application() {
        use crate::workspace_trust::{WorkspaceFolderRegistration, WorkspaceTrust};
        let root = TempDir::new().unwrap();
        let tree = root.path().canonicalize().unwrap();
        write(&tree.join("server.R"));
        write(&tree.join("global.R"));
        write(&tree.join("R/helper.R"));
        let helper = uri(&tree.join("R/helper.R"));
        let trusted = discover(&helper);
        assert!(trusted.selected_entry.is_some(), "trusted control");
        assert!(trusted.application_working_directory.is_some());

        let registration = WorkspaceFolderRegistration::new();
        registration.replace(WorkspaceTrust::Restricted, [&uri(&tree.join("R"))]);
        let expansion = discover(&helper);
        assert!(expansion.metadata.is_none(), "{expansion:?}");
        assert!(expansion.selected_entry.is_none());
        assert!(expansion.application_working_directory.is_none());
        assert!(expansion.watch_paths.is_empty());
        assert!(prepare_application_entries(&helper, None).is_none());

        // A helper in no workspace folder (an open buffer in a removed
        // folder) is confined through the owning server's root.
        registration.replace(WorkspaceTrust::Restricted, [&uri(&tree.join("ws"))]);
        let root = uri(&tree.join("ws"));
        let expansion = discover_shiny_application(
            &helper,
            &CompiledWorkspaceExclusions::default(),
            Some(&root),
        );
        assert!(expansion.application_working_directory.is_none());
        assert!(prepare_application_entries(&helper, Some(&root)).is_none());
        assert!(discover(&helper).application_working_directory.is_some());
    }

    #[test]
    fn legacy_mode_wins_and_orders_helpers() {
        let root = TempDir::new().unwrap();
        write(&root.path().join("app.R"));
        write(&root.path().join("server.r"));
        write(&root.path().join("global.R"));
        write(&root.path().join("R/b.r"));
        write(&root.path().join("R/A.R"));

        let expansion = discover(&uri(&root.path().join("server.r")));
        assert_eq!(
            expansion.metadata.as_ref().unwrap().mode,
            Some(ShinyApplicationMode::Legacy)
        );
        assert!(expansion.global.is_some());
        let names: Vec<_> = expansion
            .helpers
            .iter()
            .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["A.R", "b.r"]);
    }

    #[test]
    fn disable_marker_keeps_legacy_global_only() {
        let root = TempDir::new().unwrap();
        write(&root.path().join("server.R"));
        write(&root.path().join("global.R"));
        write(&root.path().join("R/helper.R"));
        write(&root.path().join("R/_DISABLE_AUTOLOAD.r"));

        let expansion = discover(&uri(&root.path().join("server.R")));
        assert!(expansion.global.is_some());
        assert!(expansion.helpers.is_empty());

        let disabled_helper = discover(&uri(&root.path().join("R/helper.R")));
        let metadata = disabled_helper.metadata.unwrap();
        assert_eq!(metadata.mode, Some(ShinyApplicationMode::Legacy));
        assert_eq!(metadata.role, ShinyFileRole::Candidate);
        assert!(!metadata.is_active_participant());
        assert!(disabled_helper.application_working_directory.is_none());
        assert!(disabled_helper.selected_entry.is_none());
    }

    #[test]
    fn single_file_ignores_adjacent_global() {
        let root = TempDir::new().unwrap();
        write(&root.path().join("APP.r"));
        write(&root.path().join("global.R"));

        let expansion = discover(&uri(&root.path().join("APP.r")));
        assert_eq!(
            expansion.metadata.as_ref().unwrap().mode,
            Some(ShinyApplicationMode::SingleFile)
        );
        assert!(expansion.global.is_none());

        let ignored_global = discover(&uri(&root.path().join("global.R")));
        assert_eq!(
            ignored_global.metadata.as_ref().unwrap().role,
            ShinyFileRole::Candidate
        );
        assert!(ignored_global.application_working_directory.is_none());
        assert!(ignored_global.selected_entry.is_none());
    }

    #[test]
    fn hidden_r_files_are_not_helpers() {
        let root = TempDir::new().unwrap();
        write(&root.path().join("app.R"));
        write(&root.path().join("R/.hidden.R"));
        write(&root.path().join("R/visible.R"));

        let expansion = discover(&uri(&root.path().join("app.R")));
        assert_eq!(
            expansion.helpers,
            [canonical_identity_path(&root.path().join("R/visible.R"))]
        );
    }

    #[test]
    fn oversized_helper_batch_fails_closed() {
        let root = TempDir::new().unwrap();
        write(&root.path().join("app.R"));
        for index in 0..=MAX_SHINY_HELPERS {
            write(&root.path().join("R").join(format!("helper-{index:03}.R")));
        }

        let expansion = discover(&uri(&root.path().join("app.R")));
        assert!(expansion.helpers.is_empty());

        let helper = discover(&uri(&root.path().join("R/helper-000.R")));
        let metadata = helper.metadata.unwrap();
        assert_eq!(metadata.mode, Some(ShinyApplicationMode::SingleFile));
        assert_eq!(metadata.role, ShinyFileRole::Candidate);
    }

    #[cfg(unix)]
    #[test]
    fn unsearchable_helper_directory_yields_no_helpers() {
        use std::os::unix::fs::PermissionsExt;
        // Root ignores directory permissions, so the case cannot be built.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let root = TempDir::new().unwrap();
        write(&root.path().join("app.R"));
        write(&root.path().join("R/a.R"));
        write(&root.path().join("R/b.R"));
        let helpers_dir = root.path().join("R");
        std::fs::set_permissions(&helpers_dir, std::fs::Permissions::from_mode(0o444)).unwrap();

        let expansion = discover(&uri(&root.path().join("app.R")));

        std::fs::set_permissions(&helpers_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(
            expansion.helpers.is_empty(),
            "a listable but unsearchable R/ must not lend helpers: {:?}",
            helper_names(&expansion)
        );
    }

    fn helper_names(expansion: &ShinyExpansion) -> Vec<String> {
        expansion
            .helpers
            .iter()
            .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn helper_batch_at_the_cap_keeps_every_helper_in_order() {
        let root = TempDir::new().unwrap();
        write(&root.path().join("app.R"));
        for index in 0..MAX_SHINY_HELPERS {
            write(&root.path().join("R").join(format!("helper-{index:03}.R")));
        }

        let expansion = discover(&uri(&root.path().join("app.R")));
        let names = helper_names(&expansion);
        assert_eq!(names.len(), MAX_SHINY_HELPERS);
        assert_eq!(names.first().map(String::as_str), Some("helper-000.R"));
        assert_eq!(names.last().map(String::as_str), Some("helper-255.R"));

        let last = discover(&uri(&root.path().join("R/helper-255.R")));
        assert_eq!(
            last.metadata.unwrap().role,
            ShinyFileRole::Helper { ordinal: 255 }
        );
    }

    /// Only entries that would be helpers count toward the cap: directories,
    /// hidden files, excluded files, and non-R files do not.
    #[test]
    fn helper_cap_counts_only_selected_helpers() {
        let root = TempDir::new().unwrap();
        write(&root.path().join("app.R"));
        for index in 0..MAX_SHINY_HELPERS {
            write(&root.path().join("R").join(format!("helper-{index:03}.R")));
        }
        std::fs::create_dir(root.path().join("R/directory.R")).unwrap();
        write(&root.path().join("R/.hidden.R"));
        write(&root.path().join("R/excluded.R"));
        write(&root.path().join("R/notes.txt"));
        let exclusions = exclusions(root.path(), &["R/excluded.R"]);

        let expansion =
            discover_shiny_application(&uri(&root.path().join("app.R")), &exclusions, None);
        assert_eq!(expansion.helpers.len(), MAX_SHINY_HELPERS);
        assert!(!helper_names(&expansion).iter().any(|name| {
            ["directory.R", ".hidden.R", "excluded.R", "notes.txt"].contains(&name.as_str())
        }));
    }

    /// Watch paths are the application and helper directories only. Watch
    /// matching is recursive, so they already cover every entry, and listing
    /// each entry made every `R/` file hold the whole directory.
    #[test]
    fn watch_paths_are_application_directories_only() {
        let root = TempDir::new().unwrap();
        write(&root.path().join("app.R"));
        write(&root.path().join("global.R"));
        write(&root.path().join("data.csv"));
        for name in ["a.R", "b.r", "notes.txt"] {
            write(&root.path().join("R").join(name));
        }
        let identity = canonical_identity_path(root.path());
        let mut expected = vec![
            root.path().to_path_buf(),
            root.path().join("R"),
            identity.clone(),
            identity.join("R"),
        ];
        expected.sort();
        expected.dedup();

        for file in ["app.R", "R/a.R"] {
            let expansion = discover(&uri(&root.path().join(file)));
            assert_eq!(expansion.watch_paths, expected, "{file}");
        }
    }

    #[test]
    fn only_direct_r_children_are_helpers() {
        let root = TempDir::new().unwrap();
        write(&root.path().join("app.R"));
        write(&root.path().join("R/top.R"));
        write(&root.path().join("R/nested/hidden.R"));

        let expansion = discover(&uri(&root.path().join("app.R")));
        assert_eq!(
            expansion.helpers,
            [canonical_identity_path(&root.path().join("R/top.R"))]
        );
    }

    #[test]
    fn exact_entry_spelling_wins_over_other_case_insensitive_matches() {
        let root = TempDir::new().unwrap();
        write(&root.path().join("server.R"));
        write(&root.path().join("SERVER.r"));
        write(&root.path().join("app.R"));

        let expansion = discover(&uri(&root.path().join("server.R")));
        let metadata = expansion.metadata.unwrap();
        assert_eq!(metadata.mode, Some(ShinyApplicationMode::Legacy));
        assert_eq!(metadata.role, ShinyFileRole::ServerEntry);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn ambiguous_inexact_server_candidates_fail_closed() {
        let root = TempDir::new().unwrap();
        write(&root.path().join("SERVER.r"));
        write(&root.path().join("SeRvEr.R"));
        write(&root.path().join("app.R"));

        let expansion = discover(&uri(&root.path().join("app.R")));
        assert_eq!(
            expansion.metadata.unwrap().mode,
            Some(ShinyApplicationMode::SingleFile)
        );
    }

    #[test]
    fn nested_application_selects_its_own_root() {
        let root = TempDir::new().unwrap();
        write(&root.path().join("app.R"));
        write(&root.path().join("R/outer.R"));
        write(&root.path().join("nested/server.R"));
        write(&root.path().join("nested/R/inner.R"));

        let expansion = discover(&uri(&root.path().join("nested/server.R")));
        let metadata = expansion.metadata.unwrap();
        assert_eq!(
            PathBuf::from(metadata.application_root),
            root.path().join("nested")
        );
        assert_eq!(metadata.mode, Some(ShinyApplicationMode::Legacy));
        assert_eq!(
            expansion.helpers,
            [canonical_identity_path(
                &root.path().join("nested/R/inner.R")
            )]
        );
    }

    #[test]
    fn incomplete_candidate_retains_watch_roots() {
        let root = TempDir::new().unwrap();
        write(&root.path().join("ui.R"));

        let expansion = discover(&uri(&root.path().join("ui.R")));
        let metadata = expansion.metadata.unwrap();
        assert_eq!(metadata.mode, None);
        assert_eq!(metadata.role, ShinyFileRole::Candidate);
        assert!(expansion.watch_paths.contains(&root.path().to_path_buf()));
        assert!(expansion.watch_paths.contains(&root.path().join("R")));
    }

    #[test]
    fn exclusions_apply_before_mode_marker_and_helper_selection() {
        let root = TempDir::new().unwrap();
        write(&root.path().join("server.R"));
        write(&root.path().join("app.R"));
        write(&root.path().join("R/_disable_autoload.R"));
        write(&root.path().join("R/a.R"));
        write(&root.path().join("R/b.R"));
        let exclusions = exclusions(root.path(), &["server.R", "R/_disable_autoload.R", "R/a.R"]);

        let expansion =
            discover_shiny_application(&uri(&root.path().join("app.R")), &exclusions, None);
        let metadata = expansion.metadata.unwrap();
        assert_eq!(metadata.mode, Some(ShinyApplicationMode::SingleFile));
        assert_eq!(metadata.role, ShinyFileRole::AppEntry);
        assert_eq!(
            expansion.helpers,
            [canonical_identity_path(&root.path().join("R/b.R"))]
        );
        assert_eq!(
            expansion.selected_entry,
            Some(canonical_identity_path(&root.path().join("app.R")))
        );
    }

    #[test]
    fn excluded_open_candidate_has_no_shiny_topology() {
        let root = TempDir::new().unwrap();
        write(&root.path().join("app.R"));
        let exclusions = exclusions(root.path(), &["app.R"]);

        let expansion =
            discover_shiny_application(&uri(&root.path().join("app.R")), &exclusions, None);
        assert!(expansion.metadata.is_none());
        assert!(expansion.watch_paths.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn symlink_alias_shares_identity_but_preserves_lexical_working_directory() {
        use std::os::unix::fs::symlink;

        let root = TempDir::new().unwrap();
        let real = root.path().join("real");
        let alias = root.path().join("alias");
        write(&real.join("app.R"));
        write(&real.join("R/helper.R"));
        symlink(&real, &alias).unwrap();

        let expansion = discover(&uri(&alias.join("app.R")));
        let metadata = expansion.metadata.unwrap();
        let canonical_real = canonical_identity_path(&real);
        assert_eq!(
            metadata.application_identity.as_deref(),
            Some(canonical_real.to_string_lossy().as_ref())
        );
        assert_eq!(expansion.application_working_directory, Some(alias.clone()));
        assert_eq!(expansion.selected_entry, Some(canonical_real.join("app.R")));
        assert_eq!(expansion.helpers, [canonical_real.join("R/helper.R")]);
        assert!(expansion.watch_paths.contains(&alias));
        assert!(expansion.watch_paths.contains(&canonical_real));
        assert!(expansion.watch_paths.contains(&root.path().join("alias/R")));
        assert!(expansion.watch_paths.contains(&canonical_real.join("R")));
    }

    // ---- The application directory read once per DirListingScope ----

    type Answer = (
        Option<ShinyApplicationMetadata>,
        Option<PathBuf>,
        Option<PathBuf>,
        Option<PathBuf>,
        Vec<PathBuf>,
        Vec<PathBuf>,
    );

    /// Everything discovery reports, for comparing runs.
    fn answer(expansion: ShinyExpansion) -> Answer {
        (
            expansion.metadata,
            expansion.application_working_directory,
            expansion.selected_entry,
            expansion.global,
            expansion.helpers,
            expansion.watch_paths,
        )
    }

    /// Application directories covering the selection rules (exact names, a
    /// single case variant, a directory with a conventional name, an excluded
    /// variant, no conventional file, an unreadable directory, and, on a
    /// case-sensitive host, an ambiguous pair), and the files to discover.
    fn selection_fixture(root: &Path) -> Vec<PathBuf> {
        for file in ["exact/server.R", "exact/ui.R", "exact/global.R"] {
            write(&root.join(file));
        }
        write(&root.join("variant/App.r"));
        std::fs::create_dir_all(root.join("directory/server.R")).unwrap();
        write(&root.join("directory/app.R"));
        write(&root.join("excluded/SERVER.R"));
        write(&root.join("excluded/app.R"));
        let mut applications = vec!["exact", "variant", "directory", "excluded", "none"];
        if crate::test_utils::host_is_case_sensitive() {
            for file in [
                "ambiguous/SERVER.r",
                "ambiguous/SeRvEr.R",
                "ambiguous/app.R",
            ] {
                write(&root.join(file));
            }
            applications.push("ambiguous");
        }
        let mut files = vec![
            root.join("exact/server.R"),
            root.join("exact/ui.R"),
            root.join("exact/global.R"),
            root.join("variant/App.r"),
            root.join("missing/R/h.R"),
        ];
        for application in applications {
            write(&root.join(application).join("R/h.R"));
            files.push(root.join(application).join("R/h.R"));
        }
        files
    }

    /// Discovery answers the same with no scope, inside one scope (where the
    /// application directory is read once), and with entries prepared in an
    /// earlier scope and seeded into the scope that discovers.
    #[test]
    fn discovery_does_not_depend_on_dir_listing_scope() {
        let root = TempDir::new().unwrap();
        let files = selection_fixture(root.path());
        let exclusions = exclusions(root.path(), &["excluded/SERVER.R"]);
        let discover_all = || -> Vec<Answer> {
            files
                .iter()
                .map(|file| answer(discover_shiny_application(&uri(file), &exclusions, None)))
                .collect()
        };
        let unscoped = discover_all();
        {
            let _scope = DirListingScope::enter();
            assert_eq!(discover_all(), unscoped);
            assert_eq!(discover_all(), unscoped);
        }
        let prepared: Vec<_> = {
            let _scope = DirListingScope::enter();
            files
                .iter()
                .map(|file| prepare_application_entries(&uri(file), None))
                .collect()
        };
        for ((file, prepared), unscoped) in files.iter().zip(prepared).zip(&unscoped) {
            let _scope = DirListingScope::enter();
            let (root, entries) = prepared.expect("every fixture file is a Shiny candidate");
            seed_application_entries(&root, entries);
            assert_eq!(
                &answer(discover_shiny_application(&uri(file), &exclusions, None)),
                unscoped,
                "{file:?}"
            );
        }
    }

    /// One scope reads the application directory once: a file created during
    /// it is seen by the next scope. Every file of `R/` runs discovery, so a
    /// read per file costs time proportional to files in `R/` times entries
    /// beside it.
    #[test]
    fn a_scope_reads_the_application_directory_once() {
        let root = TempDir::new().unwrap();
        let helper = uri(&root.path().join("R/h.R"));
        write(&root.path().join("R/h.R"));
        let mode = || discover(&helper).metadata.unwrap().mode;
        {
            let _scope = DirListingScope::enter();
            assert_eq!(mode(), None);
            write(&root.path().join("app.R"));
            assert_eq!(mode(), None);
        }
        assert_eq!(mode(), Some(ShinyApplicationMode::SingleFile));
    }

    /// Seeded entries stand in for reading the directory, and nothing is
    /// seeded without a scope.
    #[test]
    fn seeded_entries_replace_the_read_in_their_scope_only() {
        let root = TempDir::new().unwrap();
        let helper = uri(&root.path().join("R/h.R"));
        write(&root.path().join("R/h.R"));
        let (application, entries) = prepare_application_entries(&helper, None).unwrap();
        assert_eq!(application, root.path());
        write(&root.path().join("app.R"));
        let mode = || discover(&helper).metadata.unwrap().mode;
        seed_application_entries(&application, entries.clone());
        assert_eq!(mode(), Some(ShinyApplicationMode::SingleFile));
        {
            let _scope = DirListingScope::enter();
            seed_application_entries(&application, entries);
            assert_eq!(mode(), None);
        }
        let _scope = DirListingScope::enter();
        assert_eq!(mode(), Some(ShinyApplicationMode::SingleFile));
    }
}
