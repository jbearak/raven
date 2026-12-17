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
//!   fetch with `--missing-only`.
//! - `raven console` refuses to start before R discovery (`console::main`),
//!   since both embedded and plain R can execute workspace code.
//! - Help lookups run R with `--vanilla` in a fresh private directory, so the
//!   workspace `.Rprofile` and `.Renviron` are not loaded (`help::HelpRuntime`).
//! - The `R/sysdata.rda` fallback, which asks R to deserialize a workspace
//!   file, is skipped (`backend::sysdata_r_fallback_needed`).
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
//! Files reached through `source()`, `# raven: source`, `import::from()`, and
//! `box::use()` are still read: only the names they define reach another
//! file's diagnostics, never their text. `raven graph` leaves out the rows
//! whose call site or directive is in a file `admit_named` would refuse, so a
//! path an outside module spells isn't printed (`cli::graph::Quotable`); a
//! `# raven: cd` in such a file still reaches the resolved paths of a
//! workspace file that names it with `# raven: sourced-by`. A
//! named path is admitted as spelled, before `raven parse` collapses its
//! `..`. Trusted walks follow every link, as monorepo layouts need.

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
