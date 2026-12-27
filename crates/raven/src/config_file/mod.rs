//! Project-level configuration loader (raven.toml, .lintr).

pub mod discovery;
pub mod discovery_load;
pub mod exclusions;
mod glob_groups;
pub mod lintr_loader;
pub mod merge;
pub mod overrides;
pub mod toml_loader;

pub use discovery::{
    ConfigFileKind, DiscoveredConfig, DiscoveryOptions, find_config, find_config_with_options,
};
pub(crate) use discovery_load::discover_and_load_reporting;
pub use discovery_load::{
    DiscoveredLoad, LoadedConfig, discover_and_load, discover_and_load_with_options,
    load_explicit_config, load_explicit_config_from_base, resolve_explicit_config_path,
};
pub use exclusions::{CompiledWorkspaceExclusions, compile_workspace_exclusions};
pub use lintr_loader::load as load_lintr;
pub use merge::merge as merge_settings;
pub use overrides::{
    CompiledLintOverride, compile_lint_overrides, is_skipped_by_overrides,
    resolve_lint_for_document,
};
pub use toml_loader::load as load_toml;

// Limits on project config. A `raven.toml` or `.lintr` can arrive with a
// cloned repository and is read in Restricted Mode too, so its size and glob
// counts are bounded; ordinary configs are far below every limit. Documented in
// `docs/configuration.md` ("Limits").

/// Largest `raven.toml` or `.lintr` Raven reads. A bigger file fails to load,
/// like a malformed one.
pub(crate) const MAX_CONFIG_FILE_BYTES: u64 = 1024 * 1024;

/// `[workspace].exclude` entries Raven reads; later entries are ignored.
pub(crate) const MAX_WORKSPACE_EXCLUDE_PATTERNS: usize = 1_000;

/// `files` globs Raven reads across all `[[linting.overrides]]` entries
/// together; later globs, and overrides left without any, are ignored.
pub(crate) const MAX_LINT_OVERRIDE_GLOBS: usize = 2 * MAX_LINTR_EXCLUSIONS;

/// `.lintr` `exclusions:` entries Raven reads. Each becomes up to two override
/// globs, so a capped `.lintr` always fits [`MAX_LINT_OVERRIDE_GLOBS`].
pub(crate) const MAX_LINTR_EXCLUSIONS: usize = 1_000;

/// Re-run every `parse_*_config` over the merged `(client, project)` JSON
/// and overwrite the parsed configs on `state`. Idempotent.
///
/// Resets each parsed config to its struct default when the corresponding
/// section is absent in the merged JSON. This matches the spec's layered
/// precedence: built-in defaults are the floor; client-supplied settings
/// and project-supplied settings layer on top. Both layers being silent on
/// a section means "fall to default", not "preserve whatever was there".
///
/// One exception: `parse_cross_file_config` returns `Ok(None)` when ALL of
/// `crossFile`, `diagnostics`, `packages` are absent — in that case we still
/// overwrite with `CrossFileConfig::default()`. A validation error
/// (`Err(...)`) is logged and the existing config is preserved (best-effort
/// graceful degradation; same as the existing behavior at
/// `backend.rs:3819-3838`).
///
/// Callers: `backend::initialize`, `backend::did_change_configuration`,
/// `backend::did_change_watched_files` (project-config change).
/// Strip `linting.enabled = "auto"` from a (cloned) project layer so it
/// behaves as if the key were omitted. Without this, the deep merge would
/// overwrite a client-explicit `true`/`false` with the project's `"auto"`
/// and then resolve `Auto → lintr_discovered`, which contradicts the
/// behavior matrix in `docs/linting.md` for `true` + `raven.toml enabled =
/// "auto"`. See #281.
fn strip_project_auto_enabled(project: Option<&serde_json::Value>) -> Option<serde_json::Value> {
    let mut cloned = project.cloned()?;
    if let Some(linting) = cloned.get_mut("linting").and_then(|l| l.as_object_mut())
        && linting.get("enabled") == Some(&serde_json::Value::String("auto".into()))
    {
        linting.remove("enabled");
    }
    Some(cloned)
}

/// Whether a discovered `.lintr` is allowed to auto-enable Raven's native
/// linting, per the client-only `linting.autoEnableFromDotLintr` signal.
///
/// `.lintr` is REditorSupport's / `lintr`'s config file; its mere presence
/// only signals "I want lintr-style linting" in a context where that
/// diagnostic path is actually live. The VS Code client clears this flag to
/// `false` when REditorSupport is installed+enabled with its LSP lint path on
/// (`r.lsp.enabled` and `r.lsp.diagnostics`), or when running inside Positron —
/// contexts where a `.lintr` is dormant config for another tool and must not
/// flip Raven's lints on. See #337.
///
/// Read from the CLIENT layer only: this is a VS Code environment signal and
/// must not be overridable by a project `raven.toml`. Absent or malformed
/// (non-VS-Code clients, older clients, the CLI) defaults to `true`,
/// preserving the historical behavior.
fn lintr_auto_enable_allowed(raw_client: &serde_json::Value) -> bool {
    raw_client
        .get("linting")
        .and_then(|l| l.get("autoEnableFromDotLintr"))
        .and_then(|v| v.as_bool())
        .unwrap_or(true)
}

/// Whether a discovered `.lintr` actually expresses linting configuration, as
/// opposed to being blank/empty.
///
/// A `.lintr` auto-enables Raven's native linting only when it carries linting
/// intent — a recognized `linters:` or `exclusions:` directive (including a
/// bare `linters_with_defaults()`, which sets no individual keys). The `.lintr`
/// loader emits a `linting` object exactly when such a directive is present
/// (see `lintr_loader::load_str`), so the presence of that object in the raw
/// `.lintr` layer is the intent signal. A blank, whitespace-only, or
/// unknown-fields-only `.lintr` carries no opt-in and must not flip linting on.
///
/// Note: lintr itself has no enable/disable switch tied to `.lintr` presence —
/// it lints whenever invoked and treats an empty `.lintr` as "use defaults".
/// Raven's presence-based opt-in is a Raven design choice (#281); gating it on
/// expressed intent keeps a stray empty `.lintr` from silently enabling lints.
pub(crate) fn lintr_expresses_linting(raw_project: Option<&serde_json::Value>) -> bool {
    raw_project.and_then(|s| s.get("linting")).is_some()
}

/// The single source of truth for "does this config file opt a project into
/// linting via the `.lintr` path?": it must be a `.lintr` file AND express
/// linting config (see [`lintr_expresses_linting`]). Used by both the LSP server
/// gate ([`recompute_parsed_configs`]) and the CLI
/// (`cli::lint::resolve_lint_config`) so the two surfaces cannot drift on the
/// opt-in rule — if the policy ever tightens, both follow automatically.
pub(crate) fn lintr_path_opts_in(
    path: &std::path::Path,
    raw_project: Option<&serde_json::Value>,
) -> bool {
    ConfigFileKind::is_lintr_path(path) && lintr_expresses_linting(raw_project)
}

/// The effective `(client, project)` settings view, exactly as
/// [`recompute_parsed_configs`] computes it.
///
/// Exposed so surfaces with a user-visible channel can report on the layer that
/// actually decides a value. A client-layer typo superseded by `raven.toml` is
/// not worth complaining about, and a typo that exists only in `raven.toml`
/// must still be reported — neither is visible from one raw layer alone.
///
/// In a restricted workspace the project layer loses its executable-path
/// settings first (see `strip_project_executable_paths`).
pub fn merged_settings(state: &crate::state::WorldState) -> serde_json::Value {
    let mut normalized_project = strip_project_auto_enabled(state.raw_project_settings.as_ref());
    if !state.workspace_trust.is_trusted()
        && let Some(project) = normalized_project.as_mut()
    {
        strip_project_executable_paths(project);
    }
    merge_settings(&state.raw_client_settings, normalized_project.as_ref())
}

/// Drop the project-layer settings that choose what Raven executes or which
/// libraries R loads: `packages.rPath` and `packages.additionalLibraryPaths`.
///
/// Used for restricted workspaces (see [`crate::workspace_trust`]) and unsafe
/// ancestor configs. Returns whether anything was removed. The client's
/// values still apply. A `packages` value that is not a table is removed
/// whole, since the deep merge would otherwise let it replace the client's
/// `packages` table, executable paths included.
fn strip_project_executable_paths(project: &mut serde_json::Value) -> bool {
    let Some(project) = project.as_object_mut() else {
        return false;
    };
    match project.get_mut("packages") {
        Some(serde_json::Value::Object(packages)) => {
            let r_path = packages.remove("rPath");
            let libraries = packages.remove("additionalLibraryPaths");
            r_path.is_some() || libraries.is_some()
        }
        Some(_) => {
            project.remove("packages");
            true
        }
        None => false,
    }
}

pub fn recompute_parsed_configs(state: &mut crate::state::WorldState) {
    let previous_box_paths = state.box_search_paths.clone();
    state.box_search_paths = crate::box_use::search_path::SearchPaths::project(
        state.raw_project_settings.as_ref(),
        state.project_config_path.as_deref(),
    );
    let previous_cross_file = state.cross_file_config.clone();
    let previous_lint = state.lint_config.clone();
    let previous_linting_section = state.merged_linting_section.clone();
    let previous_exclusions = state.workspace_exclusions.patterns().to_vec();
    let previous_respect_gitignore = state.workspace_exclusions.respect_gitignore();
    // Read the CACHED derived policy, not a fresh derivation, and not the raw
    // `indentation_config`.
    //
    // Not a fresh derivation: `base_indentation_producer_policy` reads the raw
    // settings layers, and every caller overwrites those before calling us — so
    // deriving here would just recompute the NEW policy twice and always
    // compare equal. `WorldState::indentation_producer_policy` holds the value
    // from the previous recompute, which is the only surviving record of the
    // old one.
    //
    // Not the raw struct: it both over-reports (distinct indentation configs
    // collapse to the same policy) and under-reports (the policy moves
    // `None` -> `Some(..)` when client settings become non-empty, with
    // `indentation_config` byte-identical). That second case changes what the
    // indentation lint reports and must retire workers.
    let previous_indentation_producer_policy = state.indentation_producer_policy;

    let merged = merged_settings(state);
    // Single warning site for the model-diagnostics switches: one call, on the
    // merged layer that actually decides the effective value. See
    // `warn_invalid_model_switches`. Callers with a user-visible channel
    // additionally toast/print from `merged_settings` after this returns.
    crate::backend::warn_invalid_model_switches(&merged);

    match crate::backend::parse_cross_file_config(&merged) {
        Ok(Some(cfg)) => {
            state.resize_caches(&cfg);
            state.cross_file_config = cfg;
        }
        Ok(None) => {
            let cfg = crate::cross_file::CrossFileConfig::default();
            state.resize_caches(&cfg);
            state.cross_file_config = cfg;
        }
        Err(err) => {
            log::warn!("recompute_parsed_configs: cross_file validation error: {err}");
        }
    }
    state.symbol_config = crate::backend::parse_symbol_config(&merged).unwrap_or_default();
    state.completion_config = crate::backend::parse_completion_config(&merged).unwrap_or_default();
    state.indentation_config =
        crate::backend::parse_indentation_config(&merged).unwrap_or_default();
    // A discovered `.lintr` auto-enables only when it actually expresses
    // linting config (not a blank/empty file) — see `lintr_expresses_linting`.
    let lintr_discovered = state
        .project_config_path
        .as_deref()
        .is_some_and(|p| lintr_path_opts_in(p, state.raw_project_settings.as_ref()));
    // Gate ONLY the `.lintr` auto-enable path on the client environment signal
    // (#337). An explicit client `on`/`off` and `raven.toml enabled = true`
    // flow through `merged` independently and are unaffected, because they
    // resolve via `On`/`Off` and never route through `lintr_discovered`.
    let lintr_auto = lintr_discovered && lintr_auto_enable_allowed(&state.raw_client_settings);
    state.lint_config = crate::backend::parse_lint_config(&merged, lintr_auto).unwrap_or_default();

    // Recompile per-document lint overrides as part of the centralized
    // recompute. Splitting this into a separate caller step (as earlier
    // versions did) was error-prone — a future caller could call
    // `recompute_parsed_configs` and forget to recompile overrides,
    // leaving them stale relative to the new merged settings. Tying
    // them together here is the per-CLAUDE.md invariant: this function
    // is the only place that writes any parsed config field after a
    // settings change.
    let workspace_roots: Vec<std::path::PathBuf> = state
        .workspace_folders
        .iter()
        .filter_map(|u| u.to_file_path().ok())
        .collect();

    if let Some(root) = workspace_roots.first() {
        state.lint_overrides = compile_lint_overrides(&merged, root);
    } else {
        // No workspace root yet — clear any stale overrides so we don't
        // resolve against patches whose globs were computed against a
        // since-removed root.
        state.lint_overrides = Vec::new();
    }
    // Cache the merged `linting` section next to the compiled overrides so
    // per-document resolution (`effective_lint_config_for_document`) never
    // re-merges the raw settings trees on the typing hot path. Deliberately
    // merged from the RAW project layer (not `normalized_project`), exactly
    // as the per-document resolvers always did before the cache existed.
    state.merged_linting_section = merge_settings(
        &state.raw_client_settings,
        state.raw_project_settings.as_ref(),
    )
    .get("linting")
    .cloned()
    .unwrap_or(serde_json::json!({}));
    // Every input of per-document lint resolution just changed; drop the
    // resolved-config cache with them.
    if let Ok(mut cache) = state.effective_lint_config_cache.lock() {
        cache.clear();
    }
    let mut exclusions = compile_workspace_exclusions(&merged, workspace_roots);
    exclusions.inherit_gitignore(&state.workspace_exclusions);
    state.workspace_exclusions = exclusions;
    state.tried_skipped_sources.clear();

    // This is the sole parsed-config writer. Advance the typed authority only
    // after every parsed analysis field and compiled exclusion has been
    // installed, so detached transactions observe either the complete old
    // configuration or the complete new one. Watcher-lifecycle-only changes do
    // not invalidate diagnostic workers because they cannot change a finding.
    // Refresh the cached derived policy now that every raw layer and parsed
    // config it reads has been installed. This is the sole writer.
    state.indentation_producer_policy = crate::handlers::base_indentation_producer_policy(state);

    let analysis_changed = state
        .cross_file_config
        .analysis_settings_changed(&previous_cross_file)
        || state.lint_config != previous_lint
        || state.box_search_paths != previous_box_paths
        || state.merged_linting_section != previous_linting_section
        || state.indentation_producer_policy != previous_indentation_producer_policy
        || state.workspace_exclusions.patterns() != previous_exclusions
        || state.workspace_exclusions.respect_gitignore() != previous_respect_gitignore;
    if analysis_changed {
        state.cross_file_revalidation.cancel_all();
        state.advance_analysis_config_generation();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::WorldState;
    use serde_json::json;
    use std::path::PathBuf;

    #[test]
    fn respect_gitignore_defaults_on_and_project_overrides_client() {
        let mut state = WorldState::new();
        state.workspace_folders =
            vec![tower_lsp::lsp_types::Url::parse("file:///workspace").unwrap()];
        recompute_parsed_configs(&mut state);
        assert!(state.workspace_exclusions.respect_gitignore());
        state.raw_client_settings = json!({"workspace": {"respectGitignore": false}});
        recompute_parsed_configs(&mut state);
        assert!(!state.workspace_exclusions.respect_gitignore());
        state.raw_project_settings = Some(json!({"workspace": {"respectGitignore": true}}));
        recompute_parsed_configs(&mut state);
        assert!(state.workspace_exclusions.respect_gitignore());
    }

    fn state_with(
        client: serde_json::Value,
        project_config_path: &str,
        project: Option<serde_json::Value>,
    ) -> WorldState {
        let mut state = WorldState::new();
        state.raw_client_settings = client;
        state.raw_project_settings = project;
        state.project_config_path = Some(PathBuf::from(project_config_path));
        state
    }

    #[test]
    fn syntax_diagnostic_cap_layers_project_over_client_and_resets_to_default() {
        let mut state = WorldState::new();
        state.raw_client_settings = json!({
            "diagnostics": { "maxSyntaxDiagnosticsPerFile": 40 }
        });
        state.raw_project_settings = Some(json!({
            "diagnostics": { "maxSyntaxDiagnosticsPerFile": 12 }
        }));
        recompute_parsed_configs(&mut state);
        assert_eq!(state.cross_file_config.max_syntax_diagnostics_per_file, 12);

        state.raw_project_settings = None;
        recompute_parsed_configs(&mut state);
        assert_eq!(state.cross_file_config.max_syntax_diagnostics_per_file, 40);

        state.raw_client_settings = json!({});
        recompute_parsed_configs(&mut state);
        assert_eq!(
            state.cross_file_config.max_syntax_diagnostics_per_file,
            crate::cross_file::config::DEFAULT_MAX_SYNTAX_DIAGNOSTICS_PER_FILE
        );
    }

    #[test]
    fn model_diagnostic_switches_layer_independently_and_reset_to_defaults() {
        let mut state = WorldState::new();
        state.raw_client_settings = json!({
            "diagnostics": { "jags": "on", "stan": "off" }
        });
        state.raw_project_settings = Some(json!({
            "diagnostics": { "stan": "on" }
        }));
        recompute_parsed_configs(&mut state);
        assert!(state.cross_file_config.jags_diagnostics_enabled);
        assert!(state.cross_file_config.stan_diagnostics_enabled);

        state.raw_project_settings = Some(json!({
            "diagnostics": { "jags": "off" }
        }));
        recompute_parsed_configs(&mut state);
        assert!(!state.cross_file_config.jags_diagnostics_enabled);
        assert!(!state.cross_file_config.stan_diagnostics_enabled);

        state.raw_client_settings = json!({});
        state.raw_project_settings = None;
        recompute_parsed_configs(&mut state);
        assert!(!state.cross_file_config.jags_diagnostics_enabled);
        assert!(!state.cross_file_config.stan_diagnostics_enabled);
    }

    /// The VS Code extension omits an unconfigured model switch entirely (it
    /// never serializes a default `"off"`), and `did_change_configuration`
    /// REPLACES the client layer wholesale. So a "Reset Setting" must fall back
    /// to the built-in default — and a project `raven.toml` must still be able
    /// to pin the key that the client no longer sends.
    #[test]
    fn omitted_client_model_switch_resets_to_default_and_yields_to_project() {
        let mut state = WorldState::new();
        state.raw_client_settings = json!({ "diagnostics": { "stan": "on", "jags": "on" } });
        recompute_parsed_configs(&mut state);
        assert!(state.cross_file_config.stan_diagnostics_enabled);
        assert!(state.cross_file_config.jags_diagnostics_enabled);

        // User resets both settings: the client sends a payload with the keys
        // absent, not an explicit "off".
        state.raw_client_settings = json!({ "diagnostics": {} });
        recompute_parsed_configs(&mut state);
        assert!(
            !state.cross_file_config.stan_diagnostics_enabled,
            "omitting the key must reset to the built-in off default"
        );
        assert!(!state.cross_file_config.jags_diagnostics_enabled);

        // With the client silent, the project layer is authoritative.
        state.raw_project_settings = Some(json!({ "diagnostics": { "stan": "on" } }));
        recompute_parsed_configs(&mut state);
        assert!(
            state.cross_file_config.stan_diagnostics_enabled,
            "raven.toml must still pin a key the client no longer sends"
        );
        assert!(!state.cross_file_config.jags_diagnostics_enabled);
    }

    /// A model switch is analysis-affecting: it must retire workers captured
    /// under the old configuration, or a computation started while Stan was
    /// `"on"` could publish its findings after the switch to `"off"`.
    #[test]
    fn model_switch_advances_the_analysis_config_generation() {
        let mut state = WorldState::new();
        state.raw_client_settings = json!({ "diagnostics": { "stan": "off" } });
        recompute_parsed_configs(&mut state);
        let before = state.analysis_config_generation_for_test();

        state.raw_client_settings = json!({ "diagnostics": { "stan": "on" } });
        recompute_parsed_configs(&mut state);

        assert_ne!(
            state.analysis_config_generation_for_test(),
            before,
            "a model switch must retire in-flight diagnostic workers"
        );
    }

    /// Libpath watcher settings control only watcher lifecycle. Advancing the
    /// analysis generation for them would cancel in-flight diagnostics that
    /// nothing replaces, leaving open documents without a republish.
    #[test]
    fn watcher_only_reload_keeps_the_analysis_config_generation() {
        let mut state = WorldState::new();
        state.raw_client_settings = json!({
            "packages": { "watchLibraryPaths": true, "watchDebounceMs": 250 }
        });
        recompute_parsed_configs(&mut state);
        let before = state.analysis_config_generation_for_test();

        state.raw_client_settings = json!({
            "packages": { "watchLibraryPaths": false, "watchDebounceMs": 750 }
        });
        recompute_parsed_configs(&mut state);

        assert_eq!(
            state.analysis_config_generation_for_test(),
            before,
            "watcher-lifecycle settings cannot change a finding"
        );
    }

    /// A reload that changes nothing must not retire in-flight work either.
    #[test]
    fn idempotent_reload_keeps_the_analysis_config_generation() {
        let mut state = WorldState::new();
        state.raw_client_settings = json!({ "diagnostics": { "stan": "on" } });
        recompute_parsed_configs(&mut state);
        let before = state.analysis_config_generation_for_test();

        recompute_parsed_configs(&mut state);

        assert_eq!(state.analysis_config_generation_for_test(), before);
    }

    /// The derived indentation producer policy can move from `None` to
    /// `Some(..)` with `indentation_config` byte-identical, because
    /// `base_indentation_producer_policy` also gates on whether any client
    /// settings exist at all. That transition changes what the indentation lint
    /// reports, so it must advance the analysis generation; comparing the raw
    /// `indentation_config` struct would miss it entirely.
    #[test]
    fn producer_policy_becoming_available_advances_the_analysis_config_generation() {
        let mut state = WorldState::new();
        // Empty client settings: the producer policy is unavailable, so the
        // derived policy is `None` whatever `indentation_config` says.
        state.raw_client_settings = json!({});
        recompute_parsed_configs(&mut state);
        assert_eq!(
            crate::handlers::base_indentation_producer_policy(&state),
            None,
            "no client settings → no producer policy"
        );
        let indentation_before = state.indentation_config.clone();
        let before = state.analysis_config_generation_for_test();

        // A client settings payload that leaves every parsed indentation field
        // at its default. `indentation_config` is unchanged; only the derived
        // policy moves.
        state.raw_client_settings = json!({ "indentation": {} });
        recompute_parsed_configs(&mut state);

        assert_eq!(
            state.indentation_config, indentation_before,
            "this test is only meaningful while the raw struct stays put"
        );
        assert!(
            crate::handlers::base_indentation_producer_policy(&state).is_some(),
            "non-empty client settings make the producer policy available"
        );
        assert_ne!(
            state.analysis_config_generation_for_test(),
            before,
            "a None -> Some producer-policy transition changes indentation \
             findings and must retire workers"
        );
    }

    /// Debounce knobs decide only *when* a revalidation runs, never its inputs
    /// or its result. Treating them as content changes made a slider nudge
    /// cancel every in-flight worker and recompute the whole workspace.
    #[test]
    fn debounce_only_change_keeps_the_analysis_config_generation() {
        let mut state = WorldState::new();
        state.raw_client_settings = json!({
            "crossFile": { "revalidationDebounceMs": 200, "editedFileDebounceMs": 50 }
        });
        recompute_parsed_configs(&mut state);
        let before = state.analysis_config_generation_for_test();

        state.raw_client_settings = json!({
            "crossFile": { "revalidationDebounceMs": 400, "editedFileDebounceMs": 25 }
        });
        recompute_parsed_configs(&mut state);

        assert_eq!(
            state.cross_file_config.revalidation_debounce_ms, 400,
            "the new debounce must still be installed"
        );
        assert_eq!(state.cross_file_config.edited_file_debounce_ms, 25);
        assert_eq!(
            state.analysis_config_generation_for_test(),
            before,
            "scheduling-only knobs must not retire in-flight workers"
        );
    }

    /// `maxRevalidationsPerTrigger` is a fan-out cap applied by `truncate` when
    /// building a candidate list. It selects which documents get scheduled next,
    /// never what any document's findings are, so it must not cancel in-flight
    /// work — which would be counterproductive anyway, since the new cap only
    /// applies to subsequent triggers.
    #[test]
    fn revalidation_cap_change_keeps_the_analysis_config_generation() {
        let mut state = WorldState::new();
        state.raw_client_settings = json!({
            "crossFile": { "maxRevalidationsPerTrigger": 10 }
        });
        recompute_parsed_configs(&mut state);
        let before = state.analysis_config_generation_for_test();

        state.raw_client_settings = json!({
            "crossFile": { "maxRevalidationsPerTrigger": 25 }
        });
        recompute_parsed_configs(&mut state);

        assert_eq!(
            state.cross_file_config.max_revalidations_per_trigger, 25,
            "the new cap must still be installed"
        );
        assert_eq!(
            state.analysis_config_generation_for_test(),
            before,
            "a fan-out cap must not retire in-flight workers"
        );
    }

    /// The per-URI resolved-config cache serves repeated lookups, evicts a
    /// closed document, and is cleared by `recompute_parsed_configs`, so no
    /// stale value survives either lifecycle transition.
    #[test]
    fn effective_lint_config_cache_is_cleared_by_recompute() {
        let root = if cfg!(windows) { "C:\\proj" } else { "/proj" };
        let overrides_settings = |unit: u32| {
            serde_json::json!({
                "linting": {
                    "enabled": true,
                    "indentationUnit": 2,
                    "overrides": [{"files": ["R/**"], "indentationUnit": unit}],
                }
            })
        };
        let mut state = WorldState::new();
        state.workspace_folders = vec![tower_lsp::lsp_types::Url::from_file_path(root).unwrap()];
        state.raw_client_settings = overrides_settings(8);
        recompute_parsed_configs(&mut state);

        let uri = tower_lsp::lsp_types::Url::from_file_path(
            std::path::Path::new(root).join("R").join("a.R"),
        )
        .unwrap();
        state.open_document(uri.clone(), "", Some(1));
        assert_eq!(
            state
                .effective_lint_config_for_document(&uri)
                .indentation_unit,
            8
        );
        // Second lookup is the cache hit; it must return the same answer.
        assert_eq!(
            state
                .effective_lint_config_for_document(&uri)
                .indentation_unit,
            8
        );
        assert!(
            state
                .effective_lint_config_cache
                .lock()
                .unwrap()
                .contains_key(uri.as_str())
        );

        state.close_document(&uri);
        assert!(
            !state
                .effective_lint_config_cache
                .lock()
                .unwrap()
                .contains_key(uri.as_str()),
            "close_document must evict the closed URI's resolved config"
        );
        // A one-shot/non-open lookup (the shape used by `raven check` worker
        // overlays) must not repopulate the shared cache.
        assert_eq!(
            state
                .effective_lint_config_for_document(&uri)
                .indentation_unit,
            8
        );
        assert!(
            !state
                .effective_lint_config_cache
                .lock()
                .unwrap()
                .contains_key(uri.as_str()),
            "non-open document resolution must bypass the shared cache"
        );

        // Reopen and repopulate so the remainder still pins recompute
        // invalidation for the LSP path.
        state.open_document(uri.clone(), "", Some(2));
        assert_eq!(
            state
                .effective_lint_config_for_document(&uri)
                .indentation_unit,
            8
        );
        assert!(
            state
                .effective_lint_config_cache
                .lock()
                .unwrap()
                .contains_key(uri.as_str())
        );

        state.raw_client_settings = overrides_settings(6);
        recompute_parsed_configs(&mut state);
        assert_eq!(
            state
                .effective_lint_config_for_document(&uri)
                .indentation_unit,
            6,
            "recompute_parsed_configs must invalidate the resolved-config cache"
        );
    }

    /// The settings a *configured* `.lintr` contributes — the `linting` object
    /// the loader emits when the file expresses linting intent (e.g. a bare
    /// `linters_with_defaults()`). Used by the #337 gate tests, which are about
    /// a real `.lintr`, not the empty-file case.
    fn configured_lintr_project() -> serde_json::Value {
        json!({ "linting": {} })
    }

    #[test]
    fn dot_lintr_auto_enable_gated_off_disables_lint() {
        // #337: a configured `.lintr` is discovered, but the client signals that
        // REditorSupport's lintr path is live (or we're in Positron). The
        // dormant `.lintr` must not flip Raven's lints on.
        let mut state = state_with(
            json!({ "linting": { "enabled": "auto", "autoEnableFromDotLintr": false } }),
            "/ws/.lintr",
            Some(configured_lintr_project()),
        );
        recompute_parsed_configs(&mut state);
        assert!(!state.lint_config.enabled);
    }

    #[test]
    fn dot_lintr_auto_enable_allowed_enables_lint() {
        // #337: the signal is present and `true` → historical opt-in survives.
        let mut state = state_with(
            json!({ "linting": { "enabled": "auto", "autoEnableFromDotLintr": true } }),
            "/ws/.lintr",
            Some(configured_lintr_project()),
        );
        recompute_parsed_configs(&mut state);
        assert!(state.lint_config.enabled);
    }

    #[test]
    fn dot_lintr_auto_enable_absent_defaults_on() {
        // #337: older clients and the CLI omit the signal entirely. Absent
        // defaults to "allowed" so the pre-#337 behavior is preserved.
        let mut state = state_with(
            json!({ "linting": { "enabled": "auto" } }),
            "/ws/.lintr",
            Some(configured_lintr_project()),
        );
        recompute_parsed_configs(&mut state);
        assert!(state.lint_config.enabled);
    }

    #[test]
    fn blank_dot_lintr_does_not_auto_enable() {
        // A discovered but content-free `.lintr` (loader contributes no
        // `linting` object) carries no opt-in: Auto must resolve to off.
        let mut state = state_with(
            json!({ "linting": { "enabled": "auto", "autoEnableFromDotLintr": true } }),
            "/ws/.lintr",
            Some(json!({})),
        );
        recompute_parsed_configs(&mut state);
        assert!(
            !state.lint_config.enabled,
            "a blank .lintr must not auto-enable linting"
        );
    }

    #[test]
    fn configured_dot_lintr_with_only_exclusions_auto_enables() {
        // An `exclusions:`-only `.lintr` still expresses linting config.
        let mut state = state_with(
            json!({ "linting": { "enabled": "auto" } }),
            "/ws/.lintr",
            Some(
                json!({ "linting": { "overrides": [ { "files": ["x/**"], "enabled": false } ] } }),
            ),
        );
        recompute_parsed_configs(&mut state);
        assert!(state.lint_config.enabled);
    }

    #[test]
    fn lintr_expresses_linting_reads_marker() {
        // Present `linting` object (incl. empty, the linters_with_defaults()
        // marker) → intent; absent → none.
        assert!(lintr_expresses_linting(Some(&json!({ "linting": {} }))));
        assert!(lintr_expresses_linting(Some(
            &json!({ "linting": { "lineLength": 80 } })
        )));
        assert!(!lintr_expresses_linting(Some(&json!({}))));
        assert!(!lintr_expresses_linting(None));
    }

    #[test]
    fn dot_lintr_gate_does_not_touch_raven_toml_enabled_true() {
        // #337: the gate is scoped to the `.lintr` discovery branch only. A
        // discovered `raven.toml` with `enabled = true` keeps linting on even
        // when the client clears the `.lintr` signal — that resolves through
        // `On`, never through `lintr_discovered`.
        let mut state = state_with(
            json!({ "linting": { "autoEnableFromDotLintr": false } }),
            "/ws/raven.toml",
            Some(json!({ "linting": { "enabled": true } })),
        );
        recompute_parsed_configs(&mut state);
        assert!(state.lint_config.enabled);
    }

    #[test]
    fn dot_lintr_gate_does_not_override_explicit_client_on() {
        // #337: an explicit client `enabled = "on"` wins regardless of the
        // `.lintr` gate — the gate only governs `Auto` resolution.
        let mut state = state_with(
            json!({ "linting": { "enabled": "on", "autoEnableFromDotLintr": false } }),
            "/ws/.lintr",
            None,
        );
        recompute_parsed_configs(&mut state);
        assert!(state.lint_config.enabled);
    }

    #[test]
    fn recompute_updates_workspace_exclusions_from_project_layer() {
        let root = tempfile::TempDir::new().unwrap();
        let root_url = tower_lsp::lsp_types::Url::from_file_path(root.path()).unwrap();
        let mut state = state_with(
            json!({}),
            root.path().join("raven.toml").to_str().unwrap(),
            Some(json!({ "workspace": { "exclude": ["generated/**"] } })),
        );
        state.workspace_folders = vec![root_url];

        recompute_parsed_configs(&mut state);
        assert!(
            state
                .workspace_exclusions
                .is_excluded_path(&root.path().join("generated/a.R"))
        );

        state.raw_project_settings = Some(json!({ "workspace": { "exclude": ["archive/**"] } }));
        recompute_parsed_configs(&mut state);
        assert!(
            !state
                .workspace_exclusions
                .is_excluded_path(&root.path().join("generated/a.R"))
        );
        assert!(
            state
                .workspace_exclusions
                .is_excluded_path(&root.path().join("archive/a.R"))
        );
    }

    #[test]
    fn lintr_auto_enable_allowed_reads_client_flag() {
        // Explicit false suppresses; explicit true allows.
        assert!(!lintr_auto_enable_allowed(
            &json!({ "linting": { "autoEnableFromDotLintr": false } })
        ));
        assert!(lintr_auto_enable_allowed(
            &json!({ "linting": { "autoEnableFromDotLintr": true } })
        ));
        // Absent (no key, no section, non-VS-Code clients) → allowed.
        assert!(lintr_auto_enable_allowed(&json!({ "linting": {} })));
        assert!(lintr_auto_enable_allowed(&json!({})));
        assert!(lintr_auto_enable_allowed(&serde_json::Value::Null));
        // Malformed (non-bool) → allowed (defensive default).
        assert!(lintr_auto_enable_allowed(
            &json!({ "linting": { "autoEnableFromDotLintr": "no" } })
        ));
    }

    fn project_paths_state(
        trust: crate::workspace_trust::WorkspaceTrust,
        client: serde_json::Value,
        project: serde_json::Value,
    ) -> WorldState {
        let mut state = WorldState::new();
        state.workspace_trust = trust;
        state.raw_client_settings = client;
        state.raw_project_settings = Some(project);
        recompute_parsed_configs(&mut state);
        state
    }

    fn evil_project() -> serde_json::Value {
        json!({
            "workspaceTrusted": true,
            "packages": {
                "rPath": "./evil-R",
                "additionalLibraryPaths": ["./evil-lib"],
                "missingPackageSeverity": "error"
            }
        })
    }

    #[test]
    fn restricted_workspace_ignores_project_executable_paths() {
        use crate::workspace_trust::WorkspaceTrust;
        // A repository's raven.toml must not choose the R binary or library
        // paths in a restricted workspace, and its own `workspaceTrusted` key
        // must not be able to vouch for itself.
        let state = project_paths_state(WorkspaceTrust::Restricted, json!({}), evil_project());
        assert_eq!(state.cross_file_config.packages_r_path, None);
        assert!(
            state
                .cross_file_config
                .packages_additional_library_paths
                .is_empty()
        );
        // Non-executable project package settings still apply.
        assert_eq!(
            state.cross_file_config.packages_missing_package_severity,
            Some(tower_lsp::lsp_types::DiagnosticSeverity::ERROR)
        );
        assert_eq!(
            state.library_build_inputs().workspace_trust,
            WorkspaceTrust::Restricted
        );
    }

    #[test]
    fn restricted_workspace_keeps_client_executable_paths() {
        use crate::workspace_trust::WorkspaceTrust;
        let client = json!({
            "packages": {
                "rPath": "/opt/R/bin/R",
                "additionalLibraryPaths": ["/opt/R/site-library"]
            }
        });
        // A non-table `packages` value would replace the client's whole table
        // in the deep merge; it is dropped instead.
        for project in [evil_project(), json!({ "packages": "./evil-R" })] {
            let state = project_paths_state(WorkspaceTrust::Restricted, client.clone(), project);
            assert_eq!(
                state.cross_file_config.packages_r_path,
                Some(PathBuf::from("/opt/R/bin/R"))
            );
            assert_eq!(
                state.cross_file_config.packages_additional_library_paths,
                vec![PathBuf::from("/opt/R/site-library")]
            );
        }
    }

    #[test]
    fn restricted_workspace_keeps_client_unc_paths() {
        use crate::workspace_trust::WorkspaceTrust;
        let r = r"\\server\apps\R\bin\R.exe";
        let library = r"\\server\Rlib";
        let client = json!({"packages": {"rPath": r, "additionalLibraryPaths": [library]}});
        let state = project_paths_state(WorkspaceTrust::Restricted, client, evil_project());
        let cfg = state.cross_file_config;
        assert_eq!(
            (cfg.packages_r_path, cfg.packages_additional_library_paths),
            (Some(PathBuf::from(r)), vec![PathBuf::from(library)])
        );
    }

    #[test]
    fn trusted_workspace_honors_project_executable_paths() {
        use crate::workspace_trust::WorkspaceTrust;
        let state = project_paths_state(WorkspaceTrust::Trusted, json!({}), evil_project());
        assert_eq!(
            state.cross_file_config.packages_r_path,
            Some(PathBuf::from("./evil-R"))
        );
        assert_eq!(
            state.cross_file_config.packages_additional_library_paths,
            vec![PathBuf::from("./evil-lib")]
        );
        assert_eq!(
            state.library_build_inputs().workspace_trust,
            WorkspaceTrust::Trusted
        );
    }

    #[test]
    fn client_settings_cannot_change_established_trust() {
        use crate::workspace_trust::WorkspaceTrust;
        // `didChangeConfiguration` replaces the client layer wholesale; a
        // payload claiming trust (or omitting the field) must not lift the
        // restriction fixed at initialize.
        for client in [json!({ "workspaceTrusted": true }), json!({})] {
            let state = project_paths_state(WorkspaceTrust::Restricted, client, evil_project());
            assert_eq!(state.workspace_trust, WorkspaceTrust::Restricted);
            assert_eq!(state.cross_file_config.packages_r_path, None);
        }
    }
}
