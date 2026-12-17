//! Shared "discover the nearest project config, then load it" seam.
//!
//! The LSP startup path, the watched-files reload, `raven check`, and
//! `raven lint` all need the same sequence: run [`crate::config_file::discovery::find_config`] from the
//! caller's active project root, then load whichever file it discovered
//! (`raven.toml` beats `.lintr`). Hand-reproducing that match in each site let
//! them drift — notably on which loader reads `.lintr`. [`discover_and_load`]
//! is the single implementation they share.

use std::path::{Path, PathBuf};

use serde_json::Value;

use super::{
    ConfigFileKind, DiscoveredConfig, DiscoveryOptions, load_lintr, strip_project_executable_paths,
    toml_loader,
};

/// Outcome of discovering and loading a project config from a directory.
///
/// Warnings are *returned*, not emitted, because each caller has its own sink
/// (`log::warn!` in the server, `eprintln!` in the CLI). A discovered-but-
/// unloadable file is [`LoadFailed`](DiscoveredLoad::LoadFailed), distinct from
/// [`None`](DiscoveredLoad::None), so a caller that treats a broken config as an
/// operator error (the CLI) can, while the server collapses both to "no project
/// layer".
#[derive(Debug)]
pub enum DiscoveredLoad {
    /// Neither `raven.toml` nor `.lintr` was found at or above the directory.
    None,
    /// A config file was discovered and parsed.
    Loaded {
        path: PathBuf,
        settings: Value,
        warnings: Vec<String>,
    },
    /// A config file was discovered but could not be read or parsed.
    LoadFailed { path: PathBuf },
}

pub struct LoadedConfig {
    pub settings: Value,
    pub warnings: Vec<String>,
}

pub fn resolve_explicit_config_path(base: &Path, explicit: &Path) -> PathBuf {
    let path = if explicit.is_absolute() {
        explicit.to_path_buf()
    } else {
        base.join(explicit)
    };
    crate::cross_file::normalize_path_public(&path).unwrap_or(path)
}

pub fn load_explicit_config(path: &Path) -> Option<LoadedConfig> {
    load_config_at_path(path, None)
}

pub fn load_explicit_config_from_base(
    base: &Path,
    explicit: &Path,
) -> Option<(PathBuf, LoadedConfig)> {
    let path = resolve_explicit_config_path(base, explicit);
    load_explicit_config(&path).map(|loaded| (path, loaded))
}

fn load_config_at_path(path: &Path, search_start: Option<&Path>) -> Option<LoadedConfig> {
    let kind = ConfigFileKind::from_path(path).unwrap_or(ConfigFileKind::RavenToml);
    match kind {
        ConfigFileKind::Lintr => load_lintr(path).map(|loaded| LoadedConfig {
            settings: loaded.settings,
            warnings: loaded.warnings,
        }),
        ConfigFileKind::RavenToml => {
            let (mut loaded, metadata) = toml_loader::load_with_metadata(path)?;
            if let Some(root) = search_start
                && let Some(dir) = path.parent()
                && dir != root
                && let Some(reason) = ancestor_path_rejection(&metadata)
                && strip_project_executable_paths(&mut loaded.settings)
            {
                let ignored = if loaded.settings.get("packages").is_some() {
                    "packages.rPath and packages.additionalLibraryPaths"
                } else {
                    "the entire packages value (expected a table)"
                };
                loaded.warnings.push(format!(
                    "{}: ignoring {ignored} because {reason}",
                    path.display()
                ));
            }
            Some(LoadedConfig {
                settings: loaded.settings,
                warnings: loaded.warnings,
            })
        }
    }
}

/// Check ownership and permissions on the same file handle used to read the
/// config, including when the discovered path is a symlink.
#[cfg(unix)]
fn ancestor_path_rejection(file: &std::fs::Metadata) -> Option<&'static str> {
    use std::os::unix::fs::MetadataExt;

    // SAFETY: geteuid has no preconditions and cannot fail.
    if file.uid() != 0 && file.uid() != unsafe { libc::geteuid() } {
        return Some("the ancestor config is owned by neither the current user nor root");
    }
    if file.mode() & 0o022 != 0 {
        return Some("the ancestor config is group- or world-writable");
    }
    None
}

#[cfg(not(unix))]
fn ancestor_path_rejection(_: &std::fs::Metadata) -> Option<&'static str> {
    None
}

/// Discover the nearest project config (`raven.toml` beats `.lintr`) at or above
/// `search_start` and load it. The single discovery+load seam shared by the LSP
/// startup path, the watched-files reload, `raven check`, and `raven lint`, so
/// they can't drift on discovery precedence or which loader reads each file.
pub fn discover_and_load(search_start: &Path) -> DiscoveredLoad {
    discover_and_load_with_options(search_start, &DiscoveryOptions::default())
}

pub fn discover_and_load_with_options(
    search_start: &Path,
    options: &DiscoveryOptions,
) -> DiscoveredLoad {
    discover_and_load_reporting(search_start, options).0
}

/// [`discover_and_load_with_options`], also returning each config file
/// discovery skipped under [`DiscoveryOptions::with_link_containment`].
pub(crate) fn discover_and_load_reporting(
    search_start: &Path,
    options: &DiscoveryOptions,
) -> (DiscoveredLoad, Vec<PathBuf>) {
    let (config, refused) = super::discovery::find_config_reporting(search_start, options);
    let load = match config {
        DiscoveredConfig::RavenToml(path) | DiscoveredConfig::Lintr(path) => {
            match load_config_at_path(&path, Some(search_start)) {
                Some(loaded) => DiscoveredLoad::Loaded {
                    path,
                    settings: loaded.settings,
                    warnings: loaded.warnings,
                },
                None => DiscoveredLoad::LoadFailed { path },
            }
        }
        DiscoveredConfig::None => DiscoveredLoad::None,
    };
    (load, refused)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn none_when_no_config() {
        let tmp = TempDir::new().unwrap();
        assert!(matches!(
            discover_and_load(tmp.path()),
            DiscoveredLoad::None
        ));
    }

    #[test]
    fn loaded_for_raven_toml() {
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join("raven.toml"), "[linting]\nenabled = true\n").unwrap();
        match discover_and_load(tmp.path()) {
            DiscoveredLoad::Loaded { path, settings, .. } => {
                assert_eq!(path, tmp.path().join("raven.toml"));
                assert!(settings.get("linting").is_some());
            }
            other => panic!("expected Loaded, got {other:?}"),
        }
    }

    #[test]
    fn loaded_for_lintr() {
        let tmp = TempDir::new().unwrap();
        fs::write(
            tmp.path().join(".lintr"),
            "linters: linters_with_defaults()\n",
        )
        .unwrap();
        assert!(matches!(
            discover_and_load(tmp.path()),
            DiscoveredLoad::Loaded { .. }
        ));
    }

    #[test]
    fn load_failed_for_malformed_raven_toml() {
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join("raven.toml"), "not valid = = toml [[[\n").unwrap();
        match discover_and_load(tmp.path()) {
            DiscoveredLoad::LoadFailed { path } => {
                assert_eq!(path, tmp.path().join("raven.toml"))
            }
            other => panic!("expected LoadFailed, got {other:?}"),
        }
    }

    #[cfg(unix)]
    mod ancestor_paths {
        use super::*;
        use std::os::unix::fs::PermissionsExt;

        fn project(file_mode: u32, dir_mode: u32) -> TempDir {
            let tmp = TempDir::new().unwrap();
            fs::create_dir(tmp.path().join("proj")).unwrap();
            let path = tmp.path().join("raven.toml");
            fs::write(
                &path,
                r#"[packages]
rPath = "/test/R"
additionalLibraryPaths = ["/test/lib"]
enabled = true
"#,
            )
            .unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(file_mode)).unwrap();
            fs::set_permissions(tmp.path(), fs::Permissions::from_mode(dir_mode)).unwrap();
            tmp
        }

        fn discover(root: &Path) -> LoadedConfig {
            let DiscoveredLoad::Loaded {
                settings, warnings, ..
            } = discover_and_load(root)
            else {
                panic!("expected a loaded config");
            };
            assert_eq!(settings["packages"]["enabled"], true);
            LoadedConfig { settings, warnings }
        }

        fn assert_paths_kept(loaded: LoadedConfig) {
            assert_eq!(loaded.settings["packages"]["rPath"], "/test/R");
            assert_eq!(
                loaded.settings["packages"]["additionalLibraryPaths"][0],
                "/test/lib"
            );
            assert!(loaded.warnings.is_empty());
        }

        #[test]
        fn writable_ancestor_drops_only_executable_paths() {
            for mode in [0o664, 0o646] {
                let tmp = project(mode, 0o755);
                let loaded = discover(&tmp.path().join("proj"));
                assert_eq!(
                    loaded.settings["packages"],
                    serde_json::json!({"enabled": true})
                );
                let warning = &loaded.warnings[0];
                assert!(warning.contains(&tmp.path().join("raven.toml").display().to_string()));
                assert!(warning.contains("packages.rPath"));
                assert!(warning.contains("packages.additionalLibraryPaths"));
                assert!(warning.contains("writable"));
            }
        }

        #[test]
        fn owned_ancestor_keeps_paths() {
            for mode in [0o755, 0o775, 0o1777] {
                let tmp = project(0o644, mode);
                assert_paths_kept(discover(&tmp.path().join("proj")));
            }
        }

        #[test]
        fn writable_ancestor_warns_when_dropping_non_table_packages() {
            let tmp = project(0o664, 0o755);
            fs::write(tmp.path().join("raven.toml"), "packages = false\n").unwrap();
            let DiscoveredLoad::Loaded {
                settings, warnings, ..
            } = discover_and_load(&tmp.path().join("proj"))
            else {
                panic!("expected a loaded config");
            };
            assert!(settings.get("packages").is_none());
            assert!(warnings[0].contains("ignoring the entire packages value"));
            assert!(warnings[0].contains("writable"));
        }

        #[test]
        fn workspace_and_explicit_config_keep_paths() {
            let tmp = project(0o666, 0o775);
            assert_paths_kept(discover(tmp.path()));
            assert_paths_kept(load_explicit_config(&tmp.path().join("raven.toml")).unwrap());
        }
    }
}
