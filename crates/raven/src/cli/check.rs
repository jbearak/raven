//! `raven check` subcommand: index a workspace, then report the full diagnostic
//! set (syntax, semantic, style lints, cross-file, package, and
//! undefined-variable) for the requested files — the same diagnostics the
//! editor publishes, run headlessly for CI.
//!
//! Unlike `raven lint` (style rules only; no `WorldState`, no cross-file), this
//! builds a real `WorldState`, runs the same workspace scan the LSP server runs
//! on startup, auto-detects R to populate the package library, then drives the
//! shared diagnostic pipeline per reported file:
//! `DiagnosticsSnapshot::build` → `handlers::diagnostics_from_snapshot` →
//! `handlers::MissingFileChecks::apply` (the same three steps as the LSP
//! publish path — notably NOT the `handlers::diagnostics()` convenience
//! wrapper, which skips the async on-disk missing-file checks).
//!
//! The whole workspace is always indexed so cross-file resolution is accurate;
//! `PATHS` only filter which files have their diagnostics *reported*.

use std::path::{Path, PathBuf};

use tower_lsp::lsp_types::{Diagnostic, Url};

use crate::cli::shared::{
    ColorChoice, EXIT_LINT_FAILED, EXIT_OK, EXIT_OPERATOR_ERROR, OutputFormat, SeverityLevel,
    absolute_path, collect_check_target_paths_with_exclusions, encoding_diagnostic,
    eprintln_escaped, escape_controls, escape_controls_in_block, is_chunk_file, is_jags_file,
    is_r_file, is_stan_file, parse_color_choice, parse_output_format, parse_severity_level, render,
    resolve_color_from_env, untrusted_refused_note,
};
use crate::handlers::MissingFileChecks;
use crate::workspace_trust::WorkspaceTrust;

type BatchFailures = Vec<(Url, Vec<crate::cross_file::SourceBatchFailure>)>;

/// Source batches that failed closed, for the `raven check` text footer.
///
/// Collected from the diagnostic snapshots `raven check` actually computed,
/// the target's own metadata and every file in its snapshot, like the
/// editor's warning. A file's batches can expand differently per working
/// directory (issue #886), so each snapshot adds its own failures, and a
/// failure is kept once.
#[derive(Debug, Default)]
struct FailedBatches(std::collections::BTreeMap<Url, Vec<crate::cross_file::SourceBatchFailure>>);

impl FailedBatches {
    fn add(&mut self, failures: BatchFailures) {
        for (uri, failures) in failures {
            let recorded = self.0.entry(uri).or_default();
            for failure in failures {
                if !recorded.contains(&failure) {
                    recorded.push(failure);
                }
            }
        }
    }

    /// Each file's notes, sorted by source position.
    fn into_notes(
        self,
    ) -> std::collections::BTreeMap<Url, Vec<crate::cross_file::SourceBatchFailure>> {
        let mut notes = self.0;
        for failures in notes.values_mut() {
            failures.sort_by_key(|failure| (failure.line, failure.column));
        }
        notes
    }
}

#[derive(Debug, PartialEq, Clone)]
pub struct CheckArgs {
    /// Files / directories to report on. Empty means every supported R or
    /// standalone model file in the workspace. These filter only what is
    /// *reported*; the whole workspace is always indexed regardless.
    pub paths: Vec<PathBuf>,
    /// Workspace root to index. Defaults to the current directory.
    pub workspace: Option<PathBuf>,
    pub config_path: Option<PathBuf>,
    pub no_config: bool,
    pub format: OutputFormat,
    pub max_severity: SeverityLevel,
    pub quiet: bool,
    /// Color control for `text` output. `--no-color` parses to
    /// [`ColorChoice::Never`]; `--color auto|always|never` sets it directly.
    /// Resolved to on/off by [`resolve_color_from_env`] (TTY +
    /// `NO_COLOR`/`FORCE_COLOR`).
    pub color: ColorChoice,
    /// Enable the missing-package ("not installed") diagnostic. Disabled by
    /// default because `raven check` often runs in environments without package
    /// installation. Reports `library()` calls absent from the local library
    /// paths — NOT relative to Tier 2/Tier 3 metadata (see docs/diagnostics.md).
    pub report_uninstalled: bool,
}

pub fn parse_args(mut argv: impl Iterator<Item = String>) -> Result<CheckArgs, String> {
    let mut paths = Vec::new();
    let mut workspace = None;
    let mut config_path = None;
    let mut no_config = false;
    let mut format = OutputFormat::Text;
    let mut max_severity = SeverityLevel::Info;
    let mut quiet = false;
    // `--color` and `--no-color` write the same field; last-one-wins on conflict
    // (`--no-color --color always` ⇒ always), matching cargo/ripgrep.
    let mut color = ColorChoice::Auto;
    let mut report_uninstalled = false;

    while let Some(arg) = argv.next() {
        match arg.as_str() {
            "--workspace" => {
                workspace = Some(PathBuf::from(
                    argv.next().ok_or("--workspace needs a path")?,
                ));
            }
            "--config" => {
                config_path = Some(PathBuf::from(argv.next().ok_or("--config needs a path")?));
            }
            "--no-config" => no_config = true,
            "--format" => {
                let v = argv.next().ok_or("--format needs a value")?;
                format = parse_output_format(&v)?;
            }
            "--max-severity" => {
                let v = argv.next().ok_or("--max-severity needs a value")?;
                max_severity = parse_severity_level(&v)?;
            }
            "--quiet" => quiet = true,
            "--color" => {
                let v = argv.next().ok_or("--color needs a value")?;
                color = parse_color_choice(&v)?;
            }
            "--no-color" => color = ColorChoice::Never,
            "--report-uninstalled" => report_uninstalled = true,
            "--help" => return Err("HELP".into()),
            s if s.starts_with("--") => return Err(format!("unknown flag: {s}")),
            p => paths.push(PathBuf::from(p)),
        }
    }
    Ok(CheckArgs {
        paths,
        workspace,
        config_path,
        no_config,
        format,
        max_severity,
        quiet,
        color,
        report_uninstalled,
    })
}

pub fn print_help() {
    println!(
        "raven check {} — R and model diagnostics for CI

Usage: raven check [OPTIONS] [PATHS...]

Indexes the workspace, then reports diagnostics for the requested files (or
every R / R Markdown / Quarto / JAGS / Stan file in the workspace when no PATHS
are given): syntax errors, semantic checks, style lints, cross-file diagnostics
(missing source files, circular dependencies, out-of-scope usage),
missing-package warnings, and undefined-variable diagnostics. For .Rmd /
.Rmarkdown / .qmd the R code inside chunks is analyzed; prose and non-R chunks
are ignored. JAGS `.jags` / `.bugs` / `.bug` and Stan `.stan` files are always
discovered, but their diagnostics are opt-in: set `jags = \"on\"` and/or `stan =
\"on\"` under `[diagnostics]` in raven.toml. JAGS receives native syntax checks;
complete Stan programs also receive conservative undeclared-variable checks.
`--no-config` therefore leaves model diagnostics disabled.
Honors raven.toml / .lintr.

Options:
  --workspace DIR             Workspace root to index (default: current directory)
  --config PATH               Path to raven.toml or .lintr (default: search upward from
                              --workspace, skipping literal ~/.lintr unless passed here)
  --no-config                 Use built-in defaults; ignore raven.toml/.lintr
  --format text|json|sarif    Output format (default: text)
  --max-severity LEVEL        Highest severity that does NOT fail the build
                              (off, hint, info, warning, error; default: info)
  --quiet                     Suppress summary line in text output
  --color auto|always|never   When to colorize text output (default: auto —
                              color when stdout is a terminal). Honors NO_COLOR
                              and FORCE_COLOR under auto; json/sarif are never
                              colorized.
  --no-color                  Alias for --color never

R / packages:
  raven check auto-detects R on PATH to resolve installed-package exports and
  base R symbols. If R is not found and no offline package data is present
  (`raven packages update`/`freeze`), package symbol resolution is limited to
  base R (still covered by the embedded database) and a note is printed to
  stderr; all other diagnostics still run.

  --report-uninstalled        Report packages from library() calls that are not
                              present in the local library paths. Disabled by
                              default; useful when the environment DID install
                              packages (e.g. renv::restore()) and you want to
                              catch failures.

Exit codes:
  0   No diagnostic exceeded --max-severity
  1   A diagnostic exceeded --max-severity, or a usage error (unknown flag / bad option value)
  2   Operator error while running (config parse failure, unreadable path)
",
        env!("CARGO_PKG_VERSION")
    );
}

/// Open a report target that the workspace scan did NOT index (a path reached
/// through a different symlink alias, OR a chunk file — `.Rmd`/`.Rmarkdown`/
/// `.qmd` are deliberately outside the R-only workspace scan) into
/// `state.documents` and wire its outgoing edges into the dependency graph.
///
/// `text` is the already-decoded file contents (the caller owns the
/// `read_source` error handling). `path` is used only to classify the chunk
/// kind via its extension.
///
/// Workspace-scanned files get their edges from
/// `build_dependency_graph_from_workspace`, but a disk-fallback target was never
/// passed to `update_file`. Without this, `cached_neighborhood_subgraph(uri, …)`
/// returns an empty neighborhood, so a chunk `source("R/util.R")` wouldn't
/// resolve — producing false undefined-variable positives and losing
/// missing-file context. This mirrors `backend`'s did_open: extract masked
/// metadata for the path, enrich it with the inherited working directory,
/// resolve `system.file()` entries, finalize static `tar_source()` requests,
/// install one coherent open-document record (text + metadata + artifacts),
/// pre-collect parent content for any backward directives, then update the
/// graph. The masked extraction reads chunk-body `source()`/`library()` calls
/// only (never prose).
///
/// Single source of truth for both `run`'s report loop and the
/// `collect_diagnostics_blocking` test helper, so production and test exercise
/// identical disk-fallback behavior.
///
/// `prepared`, when given, must come from [`PreparedDiskOpen::read`] for `uri`
/// and the state's workspace folders; `None` reads the same here.
pub(crate) fn open_disk_fallback_target(
    state: &mut crate::state::WorldState,
    uri: &Url,
    path: &Path,
    text: &str,
    prepared: Option<PreparedDiskOpen>,
) {
    let _listings = crate::cross_file::path_resolve::DirListingScope::enter();
    let (aliases, scan) = prepared
        .map(|prepared| {
            if let Some((root, entries)) = prepared.shiny_application {
                crate::cross_file::shiny::seed_application_entries(&root, entries);
            }
            (Some(prepared.aliases), prepared.scan)
        })
        .unwrap_or_default();
    // Pass an honest language id so the Document classifies the chunk kind
    // correctly: "rmd" for `.Rmd`/`.Rmarkdown`/`.qmd` (the constructor reads
    // the URI to classify it as Rmd and masks the prose), "r" otherwise.
    // `file_type_from_language_id("rmd")` is `None`, so the `FileType` still
    // falls back to R via the URI — only the chunk masking differs.
    let is_jags = is_jags_file(path);
    let is_non_r = is_jags || is_stan_file(path);
    let language_id = if is_chunk_file(path) {
        "rmd"
    } else if is_jags {
        "jags"
    } else if is_non_r {
        "stan"
    } else {
        "r"
    };
    let workspace_root = state.workspace_folders.first().cloned();
    let max_chain_depth = state.cross_file_config.max_chain_depth;
    let mut meta = if let Some(entry) = &scan {
        // Only plain R files are retained, so the analysis text is the raw text.
        crate::cross_file::extract_metadata_with_tree(text, entry.tree.as_ref())
    } else if is_non_r {
        crate::cross_file::CrossFileMetadata::default()
    } else {
        crate::cross_file::extract_metadata_for_path(uri.path(), text)
    };
    if !is_non_r {
        crate::cross_file::enrich_metadata_with_inherited_wd(
            &mut meta,
            uri,
            workspace_root.as_ref(),
            |parent_uri| state.get_enriched_metadata(parent_uri),
            max_chain_depth,
        );

        // Resolve system.file() source entries into concrete paths.
        let ws = state.package_state.workspace();
        let ws_name = ws.map(|w| w.name.as_str());
        let ws_root = ws.map(|w| w.root.as_path());
        let lib_paths = state.package_library.lib_paths();
        crate::cross_file::resolve_system_file_sources(&mut meta, ws_name, ws_root, lib_paths);
        let _ = crate::cross_file::finalize_source_batches_and_imports(
            &mut meta,
            uri,
            workspace_root.as_ref(),
            &state.workspace_exclusions,
            &state.box_search_context(),
        );
    }
    let metadata = std::sync::Arc::new(meta.clone());
    match aliases {
        Some(aliases) => {
            let (document, artifacts) = if let Some(entry) = scan {
                let mut document = crate::state::document_from_workspace_entry(
                    uri,
                    &entry,
                    crate::chunks::classify_chunk_document(uri.path()),
                );
                document.version = Some(1);
                let artifacts = (*entry.metadata == meta).then_some(entry.artifacts);
                (document, artifacts)
            } else {
                (
                    crate::state::Document::new_with_language_id(
                        text,
                        Some(1),
                        uri,
                        Some(language_id),
                    ),
                    None,
                )
            };
            state.open_document_with_prepared_aliases(
                uri.clone(),
                document,
                metadata,
                aliases,
                artifacts,
            )
        }
        None => state.open_document_with_language_id_and_metadata(
            uri.clone(),
            text,
            Some(1),
            Some(language_id),
            metadata,
            None,
        ),
    };

    // Pre-collect parent content for any backward directives (`# raven: sourced-by`
    // with `match=`/inference call sites) before the mutable `update_file`
    // borrow, mirroring did_open. Forward `source()` edges — the only kind chunk
    // targets normally have — don't consult this closure, so it's empty in the
    // common case.
    let backward_path_ctx =
        crate::cross_file::path_resolve::PathContext::new(uri, workspace_root.as_ref());
    let parent_content: std::collections::HashMap<Url, String> = meta
        .sourced_by
        .iter()
        .filter_map(|d| {
            let ctx = backward_path_ctx.as_ref()?;
            let resolved = crate::cross_file::path_resolve::resolve_path(&d.path, ctx)?;
            let parent_uri = Url::from_file_path(resolved).ok()?;
            let content = state
                .documents
                .get(&parent_uri)
                .map(|doc| doc.text())
                .or_else(|| state.cross_file_file_cache.get(&parent_uri))?;
            Some((parent_uri, content))
        })
        .collect();
    let graph_meta = state.metadata_for_dependency_graph(uri, &meta, workspace_root.as_ref());
    state.cross_file_graph.update_file(
        uri,
        graph_meta.as_ref(),
        workspace_root.as_ref(),
        |parent_uri| parent_content.get(parent_uri).cloned(),
    );
}

/// Keep at most one parsed R file across full-index admission, outside the
/// index. The largest candidate wins, with a stable tie-break by URI.
struct OversizedScan {
    uri: Url,
    entry: crate::workspace_index::IndexEntry,
}

impl OversizedScan {
    /// Consume only at the matching report target's ordinary disk open. The
    /// scan record must still own both projections and the freshly decoded
    /// text must match exactly. Reuse the parse, then derive metadata and
    /// edges in disk-open order: the scan may have inherited a different
    /// working directory or seen different contextual providers. Only reuse
    /// scope artifacts if finalizing the metadata again yields the same value.
    fn validated_entry(
        self,
        state: &crate::state::WorldState,
        text: &str,
    ) -> Option<crate::workspace_index::IndexEntry> {
        let record = state.workspace_index.get_artifact_entry(&self.uri)?;
        if !std::sync::Arc::ptr_eq(&record.metadata, &self.entry.metadata)
            || !std::sync::Arc::ptr_eq(&record.artifacts, &self.entry.artifacts)
            || self.entry.contents != text
        {
            return None;
        }
        Some(self.entry)
    }
}

/// What opening a disk-fallback target reads from directory listings: its
/// case and symlink aliases, which read every directory from the workspace
/// root down to the file, and the Shiny application directory beside an
/// `R/*.R` or conventional file.
///
/// `raven check` opens these targets one at a time with an `.await` between
/// them, so no `DirListingScope` can span the opens. It reads them for all
/// targets first, under one scope, so a directory the targets share is read
/// once rather than once per file.
pub(crate) struct PreparedDiskOpen {
    /// Filled after the disk read for at most one matching plain R target.
    scan: Option<Box<crate::workspace_index::IndexEntry>>,
    aliases: Vec<Url>,
    shiny_application: Option<(PathBuf, crate::cross_file::shiny::ApplicationEntries)>,
}

impl PreparedDiskOpen {
    /// Read what opening `uri` would read. Hold a `DirListingScope` across
    /// the calls for a batch of files.
    pub(crate) fn read(uri: &Url, workspace_folders: &[Url]) -> Self {
        Self {
            scan: None,
            aliases: crate::state::WorldState::resolve_open_alias_candidates(
                uri,
                workspace_folders,
            ),
            shiny_application: crate::cross_file::shiny::prepare_application_entries(
                uri,
                workspace_folders.first(),
            ),
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct CliContextualProviderPlan {
    pub(crate) extras: std::collections::HashSet<Url>,
    pub(crate) divergence: bool,
    /// Providers this plan installed into the index (issue #1062), including
    /// an oversized one the index keeps only as artifacts.
    pub(crate) installed: Vec<Url>,
}

/// Materialize and select context-sensitive tar providers for one CLI target.
///
/// Workspace members reuse the consolidated index. Providers outside the scan
/// are parsed, enriched, finalized, and installed into that same index, then
/// the pure traversal is repeated so their own finalized forward closure can
/// be discovered. The returned extras supplement only snapshot content
/// collection; no occurrence node or alternate graph edge is created.
pub(crate) fn prepare_cli_contextual_providers(
    state: &mut crate::state::WorldState,
    uri: &Url,
) -> CliContextualProviderPlan {
    let workspace_root = state.workspace_folders.first().cloned();
    let max_depth = state.cross_file_config.max_forward_depth;
    let max_visited = state.cross_file_config.max_transitive_dependents_visited;

    let mut collected = crate::cross_file::tar_source::ContextualTarProviders::default();
    let mut installed = Vec::new();
    for _ in 0..max_depth.max(1) {
        let Some(root_metadata) = state.get_enriched_metadata(uri) else {
            break;
        };
        collected = crate::cross_file::tar_source::collect_contextual_tar_providers(
            uri,
            &root_metadata,
            workspace_root.as_ref(),
            max_depth,
            max_visited,
            &|provider_uri| state.get_enriched_metadata(provider_uri),
            &crate::cross_file::dependency::graph_prefix_lookup(&state.cross_file_graph, None),
        );
        let mut installed_any = false;
        let mut attempted = std::collections::HashSet::new();
        for execution in &collected.executions {
            if state.get_enriched_metadata(&execution.uri).is_some()
                || !attempted.insert(execution.uri.clone())
            {
                continue;
            }
            if materialize_cli_contextual_provider(state, execution, workspace_root.as_ref()) {
                installed_any = true;
                installed.push(execution.uri.clone());
            }
        }
        if !installed_any {
            break;
        }
    }

    if collected.providers.is_empty() {
        return CliContextualProviderPlan {
            extras: Default::default(),
            divergence: collected.divergence,
            installed,
        };
    }
    let neighborhood = state.cross_file_graph.collect_neighborhood(
        uri,
        state.cross_file_config.max_chain_depth,
        state.cross_file_config.max_transitive_dependents_visited,
    );
    CliContextualProviderPlan {
        extras: collected
            .providers
            .into_iter()
            .filter(|provider| !neighborhood.contains(provider))
            .collect(),
        divergence: collected.divergence,
        installed,
    }
}

/// Opening a target from disk replaces its graph edges with the ones its own
/// context gives and drops its cached text, and closing it restores neither.
/// When an earlier target installed it as a provider (issue #1062), other
/// providers checked after it still read both, so reinstall them from the
/// index: the edges from its metadata, which an oversized provider keeps
/// without a full entry, and the text when the full entry holds it.
fn restore_materialized_provider_state(state: &mut crate::state::WorldState, uri: &Url) {
    let Some(metadata) = state.workspace_index.get_metadata(uri) else {
        return;
    };
    let workspace_root = state.workspace_folders.first().cloned();
    let graph_metadata =
        state.metadata_for_dependency_graph(uri, &metadata, workspace_root.as_ref());
    state.cross_file_graph.update_file(
        uri,
        graph_metadata.as_ref(),
        workspace_root.as_ref(),
        |_| None,
    );
    if let Some(entry) = state.workspace_index.get(uri) {
        state.cross_file_file_cache.insert(
            uri.clone(),
            entry.snapshot.clone(),
            entry.contents.to_string(),
        );
    }
}

fn materialize_cli_contextual_provider(
    state: &mut crate::state::WorldState,
    execution: &crate::cross_file::tar_source::ContextualProviderExecution,
    workspace_root: Option<&Url>,
) -> bool {
    if state.is_project_excluded_uri(&execution.uri) {
        return false;
    }
    let Ok(path) = execution.uri.to_file_path() else {
        return false;
    };
    let Ok(content) = crate::state::read_source(&path) else {
        return false;
    };
    let Ok(fs_metadata) = std::fs::metadata(&path) else {
        return false;
    };
    let document = crate::state::Document::new_with_uri(&content, None, &execution.uri);
    let is_r = document.file_type == crate::file_type::FileType::R;
    let mut metadata = document.cross_file_metadata();
    if is_r {
        if metadata.working_directory.is_none()
            && metadata.inherited_working_directory.is_none()
            && let Some(inherited) = execution.context.inherited_working_directory.as_ref()
        {
            metadata.inherited_working_directory = Some(inherited.to_string_lossy().into_owned());
        }
        if metadata.working_directory.is_none() && metadata.inherited_working_directory.is_none() {
            crate::cross_file::enrich_metadata_with_inherited_wd(
                &mut metadata,
                &execution.uri,
                workspace_root,
                |candidate| state.get_enriched_metadata(candidate),
                state.cross_file_config.max_chain_depth,
            );
        }
        let workspace = state.package_state.workspace();
        crate::cross_file::resolve_system_file_sources(
            &mut metadata,
            workspace.map(|value| value.name.as_str()),
            workspace.map(|value| value.root.as_path()),
            state.package_library.lib_paths(),
        );
        let _ = crate::cross_file::finalize_source_batches_and_imports(
            &mut metadata,
            &execution.uri,
            workspace_root,
            &state.workspace_exclusions,
            &state.box_search_context(),
        );
    }
    let artifacts = std::sync::Arc::new(document.cross_file_artifacts(&execution.uri, &metadata));
    let snapshot =
        crate::cross_file::file_cache::FileSnapshot::with_content_hash(&fs_metadata, &content);
    let metadata = std::sync::Arc::new(metadata);
    let entry = crate::workspace_index::IndexEntry {
        contents: ropey::Rope::from_str(&content),
        tree: document.tree.clone(),
        loaded_packages: document.loaded_packages.clone(),
        data_packages: document.data_packages.clone(),
        snapshot: snapshot.clone(),
        metadata: metadata.clone(),
        artifacts,
        indexed_at_version: state.workspace_index.version(),
    };
    state
        .cross_file_file_cache
        .insert(execution.uri.clone(), snapshot, content);
    let (_, evicted) = state.workspace_index.install_complete_with_eviction(
        execution.uri.clone(),
        entry,
        crate::workspace_index::ClosedProvenance::Dynamic,
    );
    state.refresh_tar_source_watch_parents(std::iter::once(execution.uri.clone()).chain(evicted));
    let graph_metadata =
        state.metadata_for_dependency_graph(&execution.uri, &metadata, workspace_root);
    state.cross_file_graph.update_file(
        &execution.uri,
        graph_metadata.as_ref(),
        workspace_root,
        |_| None,
    );
    true
}

pub async fn run(args: CheckArgs, trust: WorkspaceTrust) -> i32 {
    let cwd = match std::env::current_dir() {
        Ok(p) => p,
        Err(e) => {
            eprintln_escaped!("raven check: cannot read current directory: {e}");
            return EXIT_OPERATOR_ERROR;
        }
    };
    run_with_cwd(args, &cwd, trust).await
}

async fn run_with_cwd(args: CheckArgs, cwd: &Path, trust: WorkspaceTrust) -> i32 {
    // Workspace root: --workspace (resolved against CWD if relative), else CWD,
    // canonicalized. One that isn't a directory would scan as an empty
    // workspace and report "0 issues", so it is an operator error.
    let (root, workspace_url) =
        match resolve_workspace_root("raven check", args.workspace.as_deref(), cwd) {
            Ok(resolved) => resolved,
            Err(code) => return code,
        };

    // Config, workspace scan, package mode, R detection, and `system.file()`
    // resolution: the setup `raven graph` shares (see `prepare_workspace`).
    let PreparedWorkspace {
        mut state,
        startup_notes,
        db_load_notes,
        shipped_db_load,
        scan,
        package_data: _,
        oversized,
    } = match prepare_workspace(WorkspaceSetup {
        trust,
        command: "raven check",
        retain_oversized: true,
        root: &root,
        workspace_url: &workspace_url,
        no_config: args.no_config,
        config_path: args.config_path.as_deref(),
        explicit_config_base: cwd,
        trace_graph: false,
    })
    .await
    {
        Ok(prepared) => prepared,
        Err(code) => return code,
    };
    for note in startup_notes {
        eprintln_escaped!("{note}");
    }

    // CI default: suppress generic missing-package diagnostics because CI
    // deliberately omits installation (spec §10.1). Actionable subtypes such
    // as "available outside this active renv project" remain enabled.
    // `--report-uninstalled` opts the generic diagnostic back in. Setup reads
    // no diagnostic setting, so applying it afterwards changes nothing there.
    if !args.report_uninstalled {
        state.cross_file_config.packages_report_generic_uninstalled = false;
    }

    // R fallback for sysdata: when the AST scan found nothing AND
    // R/sysdata.rda exists, load it via the R subprocess (see
    // `maybe_load_sysdata_fallback`).
    maybe_load_sysdata_fallback(&mut state).await;

    // Resolve which files to report diagnostics for. A named path that does not
    // exist is an operator error (exit 2), matching `raven lint`.
    let mut operator_error = false;
    let mut containment = crate::workspace_walk::LinkContainment::for_trust(trust, [root.clone()]);
    let targets = collect_report_targets_with_exclusions(
        &args.paths,
        &root,
        &state.workspace_exclusions,
        &mut operator_error,
        containment.as_mut(),
    );
    let index_limit_note = format_index_limit_note(&state, &scan);
    // One note for the whole run: the index walk and the report walk meet the
    // same links. A skipped path is not an operator error.
    if let Some(note) = untrusted_refused_note(
        "raven check",
        scan.refused
            .into_iter()
            .chain(containment.into_iter().flat_map(|c| c.into_refused())),
        &root,
    ) {
        eprintln_escaped!("{note}");
    }

    // Warm the package-export cache before computing diagnostics, matching the
    // editor's post-scan prefetch (see [`prefetch_reported_packages`]).
    prefetch_reported_packages(&state, &targets).await;
    state.alias_declarations = std::sync::Arc::new(read_alias_declarations(&state, &targets));

    let mut failed_batches = FailedBatches::default();
    let (all_diags, reported_loaded_packages, collect_operator_error) =
        collect_target_diagnostics(&mut state, &targets, oversized, &mut failed_batches).await;
    operator_error |= collect_operator_error;

    // Issue #483 (WI2b): report standalone-scope cache effectiveness at trace
    // level — proves cross-snapshot reuse on hub workspaces (and is a cheap
    // diagnosis hook). No-op unless `RUST_LOG=raven::cli=trace`.
    log::trace!(
        "standalone scope cache: {} hits, {} misses",
        state.standalone_scope_cache.hits(),
        state.standalone_scope_cache.misses()
    );

    let any_above_threshold = all_diags
        .iter()
        .any(|(_, d)| SeverityLevel::from_diag(d) > args.max_severity);

    let missing_export_metadata_packages =
        if should_check_missing_export_metadata(&state, &all_diags) {
            collect_missing_export_metadata_packages(&state, &reported_loaded_packages).await
        } else {
            Vec::new()
        };

    let use_color = resolve_color_from_env(args.color);
    render(args.format, &all_diags, &root, args.quiet, use_color);

    // Post-render context notes that annotate the diagnostics above:
    //   0. package-DB load notes (a present-but-unusable `names.db` /
    //      `.raven/packages.json`), surfaced from `maybe_init_r`. They lead the
    //      footer so the missing-export warning's "failed to load" wording reads
    //      naturally after the specific load error.
    //   1. the missing-export-metadata warning (some attached packages' symbols
    //      couldn't be loaded, so undefined-variable findings may be inaccurate);
    //   2. the index-limit note, when the workspace has more files than the
    //      index holds;
    //   3. the cross-file traversal-budget note (issue #473) — when a budget is
    //      hit the resolver silently stops following `source()` edges, so some
    //      "Undefined variable" warnings above may be false positives. The owned
    //      `state.cross_file_graph` accumulates these counters across every
    //      target's diagnostic pass, so reading them after the loop reflects the
    //      whole run. The editor surfaces the same via a throttled
    //      `window/showMessage`; `raven check` had no equivalent.
    //
    // All are emitted together so they share a stream and stay grouped:
    // `footer_stream` keeps them on the diagnostics' own stream (stdout for
    // `text`, where a merged terminal/CI consumer would otherwise interleave
    // them with the findings; stderr for json/sarif, which reserve stdout for
    // the machine document). See `footer_stream`.
    // The footer is a block Raven composes across several lines, so each
    // repository value in it (a path or package name in a load note, a package
    // name, an NSE callee or formal) is escaped where the note is built, `\n`
    // included; the block print below then keeps Raven's own line breaks.
    let mut footer: Vec<String> = db_load_notes
        .iter()
        .map(|note| escape_controls(note).into_owned())
        .collect();
    if !missing_export_metadata_packages.is_empty() {
        footer.push(format_missing_export_metadata_warning(
            &missing_export_metadata_packages,
            shipped_db_load,
        ));
    }
    footer.extend(index_limit_note);
    if let Some(note) = format_traversal_budget_note(&state) {
        footer.push(note);
    }
    if args.format == OutputFormat::Text {
        let quotable = super::graph::Quotable::new(trust, &root, &state.workspace_exclusions);
        for (uri, failures) in failed_batches.into_notes() {
            if quotable.admits(&uri) {
                let file = super::graph::display_path(&uri, &root);
                for failure in failures {
                    footer.push(escape_controls(&failure.note(&file)).into_owned());
                }
            }
        }
    }
    // The deduplicated NSE-discoverability footer is `text`-only. The hint is
    // never inline on a finding (json/sarif/editor all show the bare
    // "`x` is not defined"); it rides `Diagnostic.data` and surfaces only here,
    // once, aggregated and deduplicated. See `format_nse_hint_footer`.
    if args.format == OutputFormat::Text
        && let Some(note) = format_nse_hint_footer(&all_diags)
    {
        footer.push(note);
    }
    if !footer.is_empty() {
        // The notes carry no header and no per-line prefix: this is `raven
        // check`'s own contiguous output, so labeling it `raven check:` mid-stream
        // is redundant self-reference (cf. ESLint, which prints its trailing
        // summary unlabeled). A leading blank line separates the block from the
        // summary line `render` just wrote, and notes are joined by a blank line
        // so stacked notes read as distinct paragraphs rather than running
        // together. (The standalone degraded-environment startup note on stderr
        // keeps a `raven check: ` prefix — there it is a lone line that can
        // interleave with other programs' output, where the prefix earns its
        // place; see `degraded_env_note`.)
        let body = format!("\n{}", footer.join("\n\n"));
        match footer_stream(args.format) {
            FooterStream::Stdout => {
                use std::io::Write as _;
                // Lock + flush so the footer lands after the diagnostics already
                // written by `render` and is fully drained before process exit.
                let mut out = std::io::stdout().lock();
                let _ = writeln!(out, "{}", escape_controls_in_block(&body));
                let _ = out.flush();
            }
            FooterStream::Stderr => eprintln!("{}", escape_controls_in_block(&body)),
        }
    }

    // Operator error takes priority over a threshold breach: a half-read run
    // shouldn't masquerade as a clean (or merely failing) lint result.
    if operator_error {
        EXIT_OPERATOR_ERROR
    } else if any_above_threshold {
        EXIT_LINT_FAILED
    } else {
        EXIT_OK
    }
}

/// Build a fully-indexed `WorldState`: load project config, scan the workspace,
/// and derive package-mode scope. The R package library is initialized
/// separately (see [`maybe_init_r`]) since it depends on an external process.
///
/// This is the synchronous, single-owner counterpart to the LSP server's
/// startup (`backend::initialized`, "Task B"). The two intentionally differ
/// only in *wiring* — the server is async, takes write locks, and records perf;
/// the CLI owns `state` exclusively — while every piece of *logic* that could
/// drift is single-sourced through shared seams: config discovery+load
/// ([`crate::config_file::discover_and_load`]), the workspace scan
/// ([`crate::state::scan_workspace`] + [`crate::state::WorldState::apply_workspace_index`]),
/// package-input seeding ([`crate::backend::initialize_package_inputs_from_state_with_exclusions`]),
/// and the R package library ([`crate::package_library::build_package_library`]).
/// Keep new startup logic in those seams, not duplicated here.
#[cfg(test)]
fn build_indexed_state(
    root: &Path,
    workspace_url: &Url,
    no_config: bool,
    config_path: Option<&Path>,
    explicit_config_base: &Path,
) -> Result<crate::state::WorldState, i32> {
    let (state, _, notes, _) = build_indexed_state_reporting(&WorkspaceSetup {
        trust: WorkspaceTrust::Trusted,
        command: "raven check",
        retain_oversized: false,
        root,
        workspace_url,
        no_config,
        config_path,
        explicit_config_base,
        trace_graph: false,
    })?;
    for note in notes {
        eprintln_escaped!("{note}");
    }
    Ok(state)
}

/// The canonical workspace root and its URL for `--workspace` (relative to
/// `cwd`; default `cwd`), for `raven check`, `raven graph` and `raven parse`. A root that
/// isn't a directory would scan as an empty workspace, so it is an operator
/// error, printed as `{command}: ...`.
pub(crate) fn resolve_workspace_root(
    command: &str,
    workspace: Option<&Path>,
    cwd: &Path,
) -> Result<(PathBuf, Url), i32> {
    let abs_workspace = match workspace {
        Some(path) => absolute_path(cwd, path),
        None => cwd.to_path_buf(),
    };
    let root = std::fs::canonicalize(&abs_workspace).unwrap_or(abs_workspace);
    if !root.is_dir() {
        eprintln_escaped!(
            "{command}: workspace is not a directory: {}",
            root.display()
        );
        return Err(EXIT_OPERATOR_ERROR);
    }
    let Ok(workspace_url) = Url::from_file_path(&root) else {
        eprintln_escaped!("{command}: invalid workspace path: {}", root.display());
        return Err(EXIT_OPERATOR_ERROR);
    };
    Ok((root, workspace_url))
}

/// What [`prepare_workspace`] needs: the command name for messages, where the
/// workspace and config are, and whether the dependency graph keeps edge plans
/// (only `raven graph` turns that on).
pub(crate) struct WorkspaceSetup<'a> {
    pub(crate) trust: WorkspaceTrust,
    /// For messages, e.g. `"raven check"`.
    pub(crate) command: &'a str,
    /// Keep one scanned tree for `check`'s disk opens.
    pub(crate) retain_oversized: bool,
    /// The canonicalized workspace root.
    pub(crate) root: &'a Path,
    pub(crate) workspace_url: &'a Url,
    pub(crate) no_config: bool,
    pub(crate) config_path: Option<&'a Path>,
    /// Where a relative `--config` resolves from: the invocation directory.
    pub(crate) explicit_config_base: &'a Path,
    /// Keep each file's edge plan, set before the first graph build so the
    /// workspace build's plans are kept too.
    pub(crate) trace_graph: bool,
}

/// The workspace after [`prepare_workspace`].
pub(crate) struct PreparedWorkspace {
    pub(crate) state: crate::state::WorldState,
    /// One-line notes for stderr, already prefixed with the command name: a
    /// model switch that failed closed, and a degraded R environment.
    pub(crate) startup_notes: Vec<String>,
    /// Present-but-unusable package-DB notes (unprefixed), for `check`'s
    /// footer.
    pub(crate) db_load_notes: Vec<String>,
    /// Whether the shipped `names.db` loaded, for `check`'s
    /// missing-export-metadata warning.
    pub(crate) shipped_db_load: crate::package_library::ShippedDbLoad,
    /// What the workspace scan discovered beyond its index entries.
    pub(crate) scan: crate::state::WorkspaceScanReport,
    /// Which package data the run has, for `raven parse`'s `package_data`.
    pub(crate) package_data: PackageData,
    oversized: Option<OversizedScan>,
}

/// Which sources of package export names a run has: the input a consumer
/// needs to tell "unresolved because no database knows the package" from
/// "defined nowhere".
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub(crate) struct PackageData {
    /// Package awareness is on (`packages.enabled`, default true). When off,
    /// Raven looks for no R and loads no database.
    pub(crate) enabled: bool,
    /// An R installation was found, so installed packages are read from its
    /// library.
    pub(crate) r_found: bool,
    /// A non-empty names database (`names.db`, from `raven packages update`)
    /// loaded.
    pub(crate) names_db: bool,
    /// A non-empty frozen `.raven/packages.json` loaded.
    pub(crate) frozen: bool,
}

/// The setup `raven check` and `raven graph` share: load the project config,
/// scan the workspace and build the dependency graph, derive package mode,
/// detect R, then resolve `system.file()` sources (which patches the graph's
/// `system.file()` entries once library paths are known).
///
/// Config-load failures print `{command}: ...` to stderr and return
/// `Err(EXIT_OPERATOR_ERROR)`; config warnings print as before. Every other
/// note is returned, not printed.
pub(crate) async fn prepare_workspace(setup: WorkspaceSetup<'_>) -> Result<PreparedWorkspace, i32> {
    let (mut state, scan, mut startup_notes, oversized) = build_indexed_state_reporting(&setup)?;

    // Auto-detect R for installed-package / base-symbol awareness. Any failure
    // (R absent, init error, no library paths) degrades gracefully with a
    // one-line note. The returned verdict feeds `check`'s
    // missing-export-metadata warning; the load notes (present-but-unusable
    // package DB) ride its footer.
    let (shipped_db_load, db_load_notes, degraded_note, package_data) =
        init_r(&mut state, setup.root).await;
    if let Some(note) = degraded_note {
        startup_notes.push(format!("{}: {note}", setup.command));
    }

    // Resolve system.file() sources now that both package state AND library
    // paths are available (init_r populates lib_paths from R discovery and
    // additionalLibraryPaths).
    state.resolve_system_file_in_workspace_cli_compat(None);

    Ok(PreparedWorkspace {
        state,
        startup_notes,
        db_load_notes,
        shipped_db_load,
        scan,
        package_data,
        oversized,
    })
}

/// The config, scan, and package-mode half of [`prepare_workspace`].
fn build_indexed_state_reporting(
    setup: &WorkspaceSetup<'_>,
) -> Result<
    (
        crate::state::WorldState,
        crate::state::WorkspaceScanReport,
        Vec<String>,
        Option<OversizedScan>,
    ),
    i32,
> {
    let root = setup.root;
    let workspace_url = setup.workspace_url;
    let mut refused_configs = Vec::new();
    let (project_settings, project_config_path) = resolve_project_config_for(
        setup.command,
        setup.no_config,
        setup.config_path,
        root,
        setup.explicit_config_base,
        &crate::config_file::DiscoveryOptions::default().with_link_containment(setup.trust),
        &mut refused_configs,
    )?;

    let mut state = crate::state::WorldState::new();
    state.workspace_trust = setup.trust;
    // Before the first graph build (inside `apply_workspace_index` below), so
    // the workspace build's plans are kept.
    state.cross_file_graph.set_tracing(setup.trace_graph);
    state.workspace_folders = vec![workspace_url.clone()];
    state.register_workspace_folders();
    state.raw_project_settings = project_settings;
    state.project_config_path = project_config_path;
    // `recompute_parsed_configs` is the only writer of the parsed config fields.
    // It reads `project_config_path` to detect a discovered `.lintr` and gate
    // its auto-enable (which, for the CLI's empty client layer, defaults on).
    crate::config_file::recompute_parsed_configs(&mut state);
    state.workspace_exclusions.refresh_gitignore();

    // A model switch that fails closed is otherwise silent here: the recompute
    // logs it, but the CLI runs without a logger by default, so `stan = "On"`
    // in `raven.toml` reads exactly like the built-in "off" — an empty report
    // with no explanation. The caller puts it on stderr so it cannot be
    // mistaken for a clean run, and keeps it off stdout so `--format
    // json|sarif` output stays machine-parsable.
    let notes: Vec<String> = crate::backend::invalid_model_switch_messages(
        state
            .raw_project_settings
            .as_ref()
            .unwrap_or(&serde_json::Value::Null),
    )
    .into_iter()
    .map(|message| format!("{}: {message}", setup.command))
    .collect();

    // Index the workspace exactly as the LSP server does on startup. This is
    // rayon-parallel internally; there's no lock contention here since the CLI
    // owns `state` exclusively.
    let max_chain_depth = state.cross_file_config.max_chain_depth;
    let (mut entries, mut scan) = crate::state::scan_workspace_reporting(
        std::slice::from_ref(workspace_url),
        max_chain_depth,
        &state.workspace_exclusions,
        &state.box_search_context(),
        setup.trust,
    );
    // One note covers what the index walk and config discovery skipped.
    scan.refused.extend(refused_configs);
    // The scan gives a file a working directory only through its own backward
    // directives. Derive the ones parents pass on (`# raven: cd`, `chdir =
    // TRUE`) as the editor's workspace scan does, so a sourced file resolves
    // its own paths the same way in both. `apply_workspace_index` builds the
    // graph from the derived metadata.
    let (system_file_workspace_name, system_file_workspace_root, system_file_library_paths) =
        state.snapshot_system_file_inputs();
    // An `import::from()` path that resolves only from an inherited directory
    // can lead outside the scanned files; index those modules too.
    crate::state::derive_workspace_graph_admitting_modules(
        &mut entries,
        &[],
        &crate::state::WorkspaceGraphDerivationContext {
            // The scan computed each entry's artifacts from its final
            // metadata, so only entries the derivation changes (a directory
            // passed on, say) need them again.
            reuse_unchanged_artifacts: true,
            workspace_root: Some(workspace_url.clone()),
            max_depth: max_chain_depth,
            exclusions: state.workspace_exclusions.clone(),
            system_file_workspace_name,
            system_file_workspace_root,
            system_file_library_paths,
        },
        false,
        &state.box_search_context(),
        Some(&mut scan),
    );
    // A derivation that passes a directory down expands a file's batches
    // again from that directory, so report the failures of the expansion each
    // file ended with, not the scan's (issue #886).
    scan.failed_source_batches = entries
        .iter()
        .flat_map(|(uri, entry)| {
            entry
                .metadata
                .source_batch_failures
                .iter()
                .map(|failure| (uri.clone(), failure.clone()))
        })
        .collect();
    scan.failed_source_batches.sort_by(|(a, x), (b, y)| {
        (a.as_str(), x.line, x.column).cmp(&(b.as_str(), y.line, y.column))
    });
    // Preserve package text before bounded index admission can evict helpers.
    // Rope clones share their storage. Materialize and hash only evicted files
    // below; shared package hydration already supplies every resident file.
    let scanned_package_files: Vec<_> = entries
        .iter()
        .filter_map(|(uri, entry)| {
            let path = uri.to_file_path().ok()?;
            let kind = crate::package_state::is_r_source_path(&path, root)?;
            Some((uri.clone(), path, kind, entry.contents.clone()))
        })
        .collect();
    let limit = state.workspace_index.config().max_file_size_bytes;
    let oversized = if setup.retain_oversized && limit > 0 {
        entries
            .iter()
            .filter(|(uri, entry)| {
                entry.snapshot.size > limit as u64
                    && entry.tree.is_some()
                    && is_r_file(Path::new(uri.path()))
            })
            .max_by_key(|(uri, entry)| (entry.snapshot.size, uri.as_str()))
            .map(|(uri, entry)| OversizedScan {
                uri: uri.clone(),
                entry: entry.clone(),
            })
    } else {
        None
    };
    state.apply_workspace_index(entries);
    let evicted_package_inputs = scanned_package_files
        .into_iter()
        .filter(|(uri, ..)| !state.workspace_index.contains(uri))
        .map(|(_, path, kind, contents)| {
            (
                path,
                crate::backend::package_r_file_input_from_text(contents.to_string().into(), kind),
            )
        })
        .collect();

    // Derive package-mode scope (so `R/*.R` files in an R package see each
    // other's top-level definitions without explicit `source()`). This is
    // independent of the R subprocess — it's derived from the workspace files,
    // DESCRIPTION, and NAMESPACE. Combine the preserved evicted inputs with
    // hydration from the resident index so cache capacity cannot lose names.
    let desc_text: Option<std::sync::Arc<str>> =
        crate::bounded_read::read_regular_to_string(&root.join("DESCRIPTION"))
            .ok()
            .map(|t| t.into());
    let ns_text: Option<std::sync::Arc<str>> =
        crate::bounded_read::read_regular_to_string(&root.join("NAMESPACE"))
            .ok()
            .map(|t| t.into());
    let workspace_exclusions = state.workspace_exclusions.clone();
    crate::backend::initialize_package_inputs_from_state_with_exclusions(
        &mut state,
        root.to_path_buf(),
        desc_text,
        ns_text,
        evicted_package_inputs,
        // `raven check` is a single-pass batch with no concurrent writers, so
        // both `None`s let the helper scan `.Rprofile` and the testthat
        // preamble inline (no off-lock precompute needed for either). See
        // `initialize_package_inputs_from_state_with_exclusions`.
        None,
        None,
        &workspace_exclusions,
    );

    Ok((state, scan, notes, oversized))
}

/// Discover and load the project config at or above `search_start` (the search
/// itself is done by `find_config`). Explicit relative `--config` paths resolve
/// from `explicit_config_base`, i.e. the command invocation CWD, not the selected
/// workspace root. Returns `(settings, config_path)` to wire into the
/// `WorldState`. Prints warnings to stderr; returns `Err(EXIT_OPERATOR_ERROR)`
/// when a config that exists cannot be loaded.
#[cfg(test)]
fn resolve_project_config(
    no_config: bool,
    config_path: Option<&Path>,
    search_start: &Path,
    explicit_config_base: &Path,
) -> Result<(Option<serde_json::Value>, Option<PathBuf>), i32> {
    resolve_project_config_with_options(
        no_config,
        config_path,
        search_start,
        explicit_config_base,
        &crate::config_file::DiscoveryOptions::default(),
    )
}

#[cfg(test)]
fn resolve_project_config_with_options(
    no_config: bool,
    config_path: Option<&Path>,
    search_start: &Path,
    explicit_config_base: &Path,
    discovery_options: &crate::config_file::DiscoveryOptions,
) -> Result<(Option<serde_json::Value>, Option<PathBuf>), i32> {
    resolve_project_config_for(
        "raven check",
        no_config,
        config_path,
        search_start,
        explicit_config_base,
        discovery_options,
        &mut Vec::new(),
    )
}

/// Resolve the project config (`raven.toml` / `.lintr`), naming `command` in
/// its errors. A discovered config file that `discovery_options` skips
/// (`--untrusted`) is pushed onto `refused`.
fn resolve_project_config_for(
    command: &str,
    no_config: bool,
    config_path: Option<&Path>,
    search_start: &Path,
    explicit_config_base: &Path,
    discovery_options: &crate::config_file::DiscoveryOptions,
    refused: &mut Vec<PathBuf>,
) -> Result<(Option<serde_json::Value>, Option<PathBuf>), i32> {
    if no_config {
        return Ok((None, None));
    }
    // Every loader yields `settings` + `warnings`; emit the warnings and tag the
    // settings with the config path they came from.
    let loaded = |warnings: Vec<String>, settings: serde_json::Value, path: PathBuf| {
        for w in warnings {
            eprintln_escaped!("{w}");
        }
        Ok((Some(settings), Some(path)))
    };
    if let Some(explicit) = config_path {
        return match crate::config_file::load_explicit_config_from_base(
            explicit_config_base,
            explicit,
        ) {
            Some((explicit_abs, l)) => loaded(l.warnings, l.settings, explicit_abs),
            None => {
                eprintln_escaped!("{command}: failed to load --config {}", explicit.display());
                Err(EXIT_OPERATOR_ERROR)
            }
        };
    }
    // Discovery (raven.toml beats .lintr) and loading are shared with the LSP
    // server via `config_file::discover_and_load`, so the CLI and editor can't
    // drift on discovery precedence or which loader reads `.lintr`.
    let (load, skipped) =
        crate::config_file::discover_and_load_reporting(search_start, discovery_options);
    refused.extend(skipped);
    match load {
        crate::config_file::DiscoveredLoad::Loaded {
            path,
            settings,
            warnings,
        } => loaded(warnings, settings, path),
        crate::config_file::DiscoveredLoad::LoadFailed { path } => {
            eprintln_escaped!("{command}: failed to load {}", path.display());
            Err(EXIT_OPERATOR_ERROR)
        }
        crate::config_file::DiscoveredLoad::None => Ok((None, None)),
    }
}

/// Auto-detect R and store the resulting package library on `state`, so
/// installed-package exports and base R symbols are available.
///
/// The shared construction and classification rules — the `packages.enabled`
/// gate *before* any R discovery, `packages.rPath` selection, applying
/// `packages.additionalLibraryPaths` *after* discovery, and the readiness
/// predicate — all live in [`crate::package_library::build_package_library`];
/// see its doc comment for that contract. Routing through it is what keeps this
/// CLI path and the editor's startup paths from drifting.
///
/// This function owns only the *caller policy*: it always installs the returned
/// library, then uses `PackageLibraryOutcome::consumer_ready` for the diagnostic
/// readiness gate. The three R-related degradations print a one-line note to
/// stderr so CI shows what was missing — but only when no offline package data
/// loaded (`!has_providers()`): a degraded R build whose coverage is served by
/// an updated `names.db` or frozen `.raven/packages.json` is not actually
/// degraded for package symbols, so warning (and recommending `raven packages
/// update`, which already ran) would be a false alarm. `Disabled` (the user
/// turned package awareness off in `raven.toml`) is silent, matching the editor.
///
/// Returns `(shipped_db_load, load_notes)`:
/// - the build's [`crate::package_library::ShippedDbLoad`] verdict, so the caller can tailor the
///   missing-export-metadata warning (absent / loaded / present-but-failed)
///   without re-stat-ing disk — the build already knows whether the shipped
///   `names.db` actually loaded, which a bare `Path::exists()` cannot tell;
/// - the present-but-unusable package-DB load notes (unprefixed; the caller's
///   footer prints the notes blank-line-separated with no header). The caller folds these into the shared footer rather
///   than this function printing them, so they ride the diagnostics' own stream
///   (stdout for `text`) instead of being reorderable against the findings on
///   stderr. See `footer_stream`.
#[cfg(test)]
async fn maybe_init_r(
    state: &mut crate::state::WorldState,
    root: &Path,
) -> (crate::package_library::ShippedDbLoad, Vec<String>) {
    let (shipped_db_load, load_notes, degraded_note, _) = init_r(state, root).await;
    if let Some(note) = degraded_note {
        eprintln_escaped!("raven check: {note}");
    }
    (shipped_db_load, load_notes)
}

/// Initialize R and the package library, returning the degraded-environment
/// note (unprefixed) instead of printing it, and which package data loaded.
async fn init_r(
    state: &mut crate::state::WorldState,
    root: &Path,
) -> (
    crate::package_library::ShippedDbLoad,
    Vec<String>,
    Option<String>,
    PackageData,
) {
    // Snapshot config into locals before the call so the later `state`
    // mutation doesn't conflict with the borrow.
    let r_path = state.cross_file_config.packages_r_path.clone();
    let additional = state
        .cross_file_config
        .packages_additional_library_paths
        .clone();
    let enabled = state.cross_file_config.packages_enabled;

    let outcome = crate::package_library::build_package_library(
        r_path,
        &additional,
        Some(root.to_path_buf()),
        state.workspace_trust,
        enabled,
    )
    .await;

    // Present-but-unusable package-DB notes (e.g. a `.raven/packages.json` from a
    // newer Raven, or a corrupt/incompatible `names.db`) are build-time events
    // carried on the outcome. Return them to the caller rather than printing here
    // so they ride the shared footer on the diagnostics' own stream (stdout for
    // `text`); printing to stderr inline would let a merged CI consumer reorder
    // them relative to the findings. Extract before the status match below
    // partially moves `outcome`.
    // No `raven check: ` prefix: these ride the caller's shared footer, which
    // prints its notes blank-line-separated with no header.
    let load_notes: Vec<String> = outcome.load_notes.clone();

    // Always install the returned library: on a non-`Ready` status it may still
    // carry Tier 2/3 providers or bundled base exports, which are the whole
    // point of CI resolution without R. Dropping it here would send `raven
    // check` back to an empty library and lose the offline path.
    state.package_library_ready = outcome.consumer_ready();
    let status = outcome.status;
    let shipped_db_load = outcome.shipped_db_load;
    let package_data = PackageData {
        enabled,
        r_found: outcome.library.r_subprocess().is_some(),
        names_db: shipped_db_load == crate::package_library::ShippedDbLoad::Loaded,
        frozen: outcome.repo_db_loaded,
    };
    state.package_library = outcome.library;
    // A freshly built `PackageLibrary` starts with a `None` local-dev overlay, so
    // replacing `state.package_library` here drops the overlay that
    // `build_indexed_state`'s `apply_package_event(Initial)` installed. Rebuild it
    // from the (already-derived) package contribution, exactly as the LSP's
    // library-replacing paths do (see `refresh_local_dev_overlay`'s doc). Without
    // this, a `raven check` on a package whose in-root script calls
    // `devtools::load_all()` loses sentinel resolution and reports every package
    // internal as an undefined variable. Runs before `maybe_load_sysdata_fallback`,
    // which may refresh the overlay again after adding R-loaded sysdata names.
    state.refresh_local_dev_overlay();
    // The degraded-environment startup note's decision is factored into
    // `degraded_env_note` (pure, hence unit-testable without an R environment —
    // `RNotFound` is unreachable end-to-end on any machine with R installed,
    // because `get_fallback_lib_paths()` finds the framework library and the
    // build classifies `Ready`). `has_providers()` is the coverage gate: offline
    // Tier 2/3 data resolves package symbols without R, so the note is suppressed.
    let degraded_note = degraded_env_note(&status, state.package_library.has_providers());
    (shipped_db_load, load_notes, degraded_note, package_data)
}

/// Shared tail of the degraded-environment startup notes: the consequence
/// (coverage limited to base R, still covered by the embedded database) and the
/// remedy. Identical across all three causes because the limitation and fix
/// don't depend on *why* the live R library was unavailable.
const DEGRADED_ENV_NOTE_TAIL: &str = "package symbol resolution is limited to base R (covered by the embedded database). Run `raven packages update` for broad CRAN/Bioconductor coverage";

/// The degraded-environment startup note for a package-library build, or `None`
/// when no note should print. (The caller prefixes `raven check: ` and writes it
/// to stderr.)
///
/// `None` when the build is `Ready` (live R) or `Disabled` (package awareness
/// off) — neither is degraded — or when `has_offline_packages`: an updated
/// `names.db` or frozen `.raven/packages.json` resolves package symbols without
/// R, so the warning would be a false alarm (and would tell a CI that already
/// ran `raven packages update` to run it again). The gate is `has_providers()`,
/// NOT `consumer_ready()`/`base_exports()`: base-only coverage is exactly the
/// "limited to base R" case the note exists to flag. `build_package_library`
/// does not wire a zero-package provider (an empty `names.db` /
/// `.raven/packages.json`), so `has_providers()` means real package coverage
/// exists — not merely that an offline file was present.
fn degraded_env_note(
    status: &crate::package_library::PackageLibraryStatus,
    has_offline_packages: bool,
) -> Option<String> {
    use crate::package_library::PackageLibraryStatus::*;
    match status {
        Ready | Disabled => None,
        _ if has_offline_packages => None,
        RNotFound => Some(format!("R not found on PATH; {DEGRADED_ENV_NOTE_TAIL}")),
        InitFailed(e) => Some(format!(
            "R found but its package library failed to initialize ({e}); {DEGRADED_ENV_NOTE_TAIL}"
        )),
        NoLibraryPaths => Some(format!(
            "R found but no library paths were discovered; {DEGRADED_ENV_NOTE_TAIL}"
        )),
    }
}

/// `raven check`'s counterpart of the LSP startup's sysdata R fallback (the
/// "R fallback for sysdata" block in `backend.rs`): when the AST scan of
/// `data-raw/` found nothing but a binary `R/sysdata.rda` exists on disk
/// (e.g. r-lib/cli commits the `.rda` with no generating script), load it via
/// the package library's R subprocess so the package's own `R/` code can
/// reference its internal data objects without false undefined-variable
/// findings. The trigger predicate is shared
/// ([`crate::backend::sysdata_r_fallback_needed`]) so the two paths can't
/// drift. The names feed only package-mode scope (`contrib.sysdata_symbols`);
/// a user script that attaches the package still flags these objects —
/// `library(cli); emojis` remains a real R error.
///
/// Must run after [`init_r`] (needs the library's R subprocess) and
/// before diagnostics. Fail-soft: no R, no `.rda`, or a load failure leaves
/// the AST-scan result in place.
pub(crate) async fn maybe_load_sysdata_fallback(state: &mut crate::state::WorldState) {
    if !crate::backend::sysdata_r_fallback_needed(state) {
        return;
    }
    let Some(root) = state.package_inputs.workspace_root.clone() else {
        return;
    };
    let names = match state.package_library.r_subprocess() {
        Some(r) => crate::package_state::sysdata::load_sysdata_via_r(r, &root).await,
        None => return,
    };
    if !names.is_empty() {
        state.package_inputs.sysdata_names = names;
        state.apply_package_event(&crate::package_state::PackageInputDelta::DataDirChanged);
    }
}

/// Warm the package-export cache for the packages the reported files attach,
/// matching the editor's post-scan prefetch
/// ([`crate::backend::prefetch_packages_for_open_documents`]).
///
/// The undefined-variable check is synchronous and treats an installed-but-
/// uncached package as "pending", suppressing bare calls that could resolve to
/// it (`handlers.rs`). Without this warm-up `raven check` would under-report
/// undefined symbols from attached packages relative to the editor whenever R
/// (or a configured library path) makes the package installed-but-uncached.
///
/// Covers the directly-attached packages (`library()` / `require()`) of each
/// reported file. R-source targets read their already-parsed `loaded_packages`
/// from the workspace index (free). Chunk-bearing targets (`.Rmd`/
/// `.Rmarkdown`/`.qmd`) are never in the R-only scan, so they're read from disk
/// and masked here so a chunk `library()` call warms its package's exports too
/// — without this the undefined-variable check would conservatively suppress
/// bare calls to an installed-but-uncached package attached only inside a chunk,
/// under-reporting relative to the editor.
///
/// Also covers the packages a NAMESPACE names in package mode, in a
/// whole-package `import(pkg)` (`scope_contribution.full_imports`) or an
/// `importFrom(pkg, name)` (`scope_contribution.imported_symbols`), testthat itself for a
/// package that lists it (`scope_contribution.test_attached_packages`), and packages attached by testthat
/// preamble files in package and script mode
/// (`scope_contribution.test_helper_attached_packages`, issue #432). For both, the undefined-variable
/// check resolves call- and value-position uses of the package's exports via
/// `is_package_export`, which needs the cache warm; without this
/// the "pending" heuristic suppresses only call-position uses, so
/// value-position references (default args, bare identifiers) would emit
/// false "Undefined variable" diagnostics — an asymmetry the editor avoids.
/// (The helper-attach union is flat; the source-order gate that governs
/// visibility is irrelevant to warming.)
///
/// Cross-file *inherited* packages (attached in a `source()`d file) and
/// packages of non-chunk targets the scan did not index are not prefetched
/// here, so calls relying on those stay conservatively suppressed — a narrower
/// gap than before, noted in `docs/cli.md`. The exception is a `data(...,
/// package = "pkg")` package of a file a target sources or is sourced by:
/// nothing is suppressed while that one is uncached, so the dataset names
/// would be reported as undefined. No-op when the library isn't ready
/// (e.g. R absent with no configured library paths).
pub(crate) async fn prefetch_reported_packages(
    state: &crate::state::WorldState,
    targets: &[PathBuf],
) {
    if !state.package_library_ready {
        return;
    }
    let packages: Vec<String> = reported_packages_to_warm(state, targets)
        .into_iter()
        .filter(|p| crate::r_subprocess::is_valid_package_name(p))
        .collect();
    // `prefetch_packages` is a no-op on an empty slice, so no length guard here.
    state.package_library.prefetch_packages(&packages).await;
}

/// [`crate::state::WorldState::alias_declarations`] for a run over `targets`:
/// what each package that a target names with `pkg::`, and that
/// [`prefetch_reported_packages`] left uncached, declares on disk for its
/// functions.
///
/// A file can reach a package function through an alias,
/// `pick <- pkga::pick`, with nothing attaching pkga. The prefetch doesn't
/// load such a package (loading it would change how unrelated calls are
/// checked), so its `raven/nse.toml` was never read and the argument it
/// captures was reported (issue #900). The language server loads `pkg::`
/// packages and needs none of this, which is why the read lives here and
/// not in the diagnostics pass: there it would probe library paths on the
/// server's publishing path.
///
/// Empty when packages are disabled or the library isn't ready. Reads a
/// target's chunk file best-effort, as the prefetch does.
fn read_alias_declarations(
    state: &crate::state::WorldState,
    targets: &[PathBuf],
) -> std::collections::HashMap<String, crate::nse_declarations::DeclaredPolicies> {
    let mut declarations = std::collections::HashMap::new();
    if !state.cross_file_config.packages_enabled || !state.package_library_ready {
        return declarations;
    }
    let mut packages: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for path in targets {
        let Ok(uri) = Url::from_file_path(path) else {
            continue;
        };
        if let Some(entry) = state.workspace_index.get(&uri) {
            packages.extend(
                entry
                    .metadata
                    .namespace_references
                    .iter()
                    .map(|reference| reference.package.clone()),
            );
        } else if is_chunk_file(path)
            && let Ok(text) = crate::state::read_source(path)
        {
            let doc =
                crate::state::Document::new_with_language_id(&text, Some(1), &uri, Some("rmd"));
            packages.extend(
                crate::cross_file::extract_metadata(&doc.analysis_text())
                    .namespace_references
                    .into_iter()
                    .map(|reference| reference.package),
            );
        }
    }
    for package in packages {
        if crate::r_subprocess::is_valid_package_name(&package)
            && let Some(policies) = state.package_library.uncached_function_policies(&package)
        {
            declarations.insert(package, policies);
        }
    }
    declarations
}

/// Pure (R-free) computation of the package set [`prefetch_reported_packages`]
/// warms, before the validity filter and the async cache prefetch. Extracted so
/// the warming wiring is unit-testable without an R subprocess. Reads target
/// files from disk for chunk files (best-effort), but performs no R calls.
fn reported_packages_to_warm(
    state: &crate::state::WorldState,
    targets: &[PathBuf],
) -> std::collections::HashSet<String> {
    let mut packages: std::collections::HashSet<String> = std::collections::HashSet::new();
    let workspace_root = state.workspace_folders.first();
    let mut selective_roots = targets
        .iter()
        .filter_map(|path| Url::from_file_path(path).ok())
        .collect::<Vec<_>>();
    // Package mode: NAMESPACE `import(pkg)` puts every export of `pkg` in
    // scope for the package's own R files, so warm those exports too.
    packages.extend(
        state
            .package_state
            .scope_contribution()
            .full_imports
            .iter()
            .cloned(),
    );
    // `importFrom(pkg, name)` brings in one name, but what Raven knows about
    // it (that `pkg` exports it, and `pkg`'s own NSE and `[[operator]]`
    // declarations) is read from `pkg`'s cache entry all the same. The
    // packages are the map's values; its keys are the imported names.
    packages.extend(
        state
            .package_state
            .scope_contribution()
            .imported_symbols
            .values()
            .flatten()
            .cloned(),
    );
    packages.extend(
        state
            .package_state
            .scope_contribution()
            .rprofile_attached_packages
            .iter()
            .cloned(),
    );
    // testthat itself, attached for a package's test files. Until its exports are
    // loaded, the undefined-variable check stays silent about every unknown
    // function those files call.
    packages.extend(
        state
            .package_state
            .scope_contribution()
            .test_attached_packages
            .iter()
            .cloned(),
    );
    // Package and script mode: packages attached by testthat preamble files
    // (`helper*.R`/`setup*.R`) via `library()`/`require()` propagate to sibling
    // test files (issue #432), so warm their exports too — the undefined-
    // variable check resolves them via `is_package_export` reading the
    // (preamble-injected) `inherited_packages`, which needs the cache warm.
    // Warming is a union, so the source-order gate that governs *visibility*
    // (see `ScopeContributions`) is irrelevant here.
    for pkgs in state
        .package_state
        .scope_contribution()
        .test_helper_attached_packages
        .values()
    {
        packages.extend(pkgs.iter().cloned());
    }
    for path in targets {
        let Ok(uri) = Url::from_file_path(path) else {
            continue;
        };
        if let Some(entry) = state.workspace_index.get(&uri) {
            packages.extend(entry.loaded_packages.iter().cloned());
            // Conditional bare `p_load()` targets are deliberately absent
            // from `IndexEntry.loaded_packages`: flat extraction cannot prove
            // their attachment prerequisite. Warming metadata is permissive
            // and cannot attach a package, so include every validated
            // metadata-derived target here. Semantic scope still decides
            // whether its exports are visible, while an active target is no
            // longer diagnosed before its installed export metadata is ready.
            packages.extend(
                entry
                    .metadata
                    .library_calls
                    .iter()
                    .filter(|call| call.requires_attached.is_some())
                    .map(|call| call.package.clone()),
            );
            // Issue #429: warm packages named in `data(..., package = "pkg")`
            // so the diagnostics-time `data()` alias expansion can resolve the
            // dataset object names. Unlike `library()` these are not attached,
            // but their `data/` enumeration must be cached.
            packages.extend(entry.data_packages.iter().cloned());
            // Issue #662: static `box::use(package)` imports need the same
            // canonical package metadata warm-up as the LSP. They do not attach
            // the package; warming only makes the selective export boundary
            // available to diagnostics and scope resolution.
            packages.extend(entry.metadata.box_imports.iter().filter_map(
                |import| match &import.spec {
                    crate::box_use::BoxSpec::Package(package) => Some(package.clone()),
                    crate::box_use::BoxSpec::LocalModule { .. }
                    | crate::box_use::BoxSpec::SearchPathModule { .. }
                    | crate::box_use::BoxSpec::Unsupported(_) => None,
                },
            ));
            packages.extend(
                entry
                    .metadata
                    .import_calls
                    .iter()
                    .filter_map(crate::import_pkg::ImportCall::package_name)
                    .map(str::to_string),
            );
        } else if is_chunk_file(path) {
            // Chunk files are outside the R-only scan, so they have no index
            // entry. Read + construct a throwaway Document best-effort so its
            // masked `loaded_packages` (chunk-body `library()`/`require()` calls
            // only, never prose) drive the warm-up exactly as an indexed R
            // file's would. An unreadable / mis-encoded file just contributes no
            // packages — its read failure surfaces as a finding in the report
            // loop.
            if let Ok(text) = crate::state::read_source(path) {
                let doc =
                    crate::state::Document::new_with_language_id(&text, Some(1), &uri, Some("rmd"));
                packages.extend(doc.loaded_packages.iter().cloned());
                packages.extend(doc.data_packages.iter().cloned());
                let mut metadata = crate::cross_file::extract_metadata(&doc.analysis_text());
                crate::cross_file::enrich_selective_import_resolutions_with_context(
                    &mut metadata,
                    &uri,
                    workspace_root,
                    &state.box_search_context(),
                );
                selective_roots.extend(metadata.selective_import_requests(&uri).filter_map(
                    |request| match request.source {
                        crate::selective_import::ImportSource::LocalModule(module) => {
                            Some(module.uri)
                        }
                        crate::selective_import::ImportSource::Package(_) => None,
                    },
                ));
                packages.extend(
                    metadata
                        .library_calls
                        .iter()
                        .filter(|call| call.requires_attached.is_some())
                        .map(|call| call.package.clone()),
                );
                packages.extend(metadata.box_imports.iter().filter_map(
                    |import| match &import.spec {
                        crate::box_use::BoxSpec::Package(package) => Some(package.clone()),
                        crate::box_use::BoxSpec::LocalModule { .. }
                        | crate::box_use::BoxSpec::SearchPathModule { .. }
                        | crate::box_use::BoxSpec::Unsupported(_) => None,
                    },
                ));
                packages.extend(
                    metadata
                        .import_calls
                        .iter()
                        .filter_map(crate::import_pkg::ImportCall::package_name)
                        .map(str::to_string),
                );
            }
        }
    }

    // Issue #429 across files: a `data(x, package = "pkg")` call in a file a
    // target sources defines names the target reads, and expanding them needs
    // `pkg`'s `data/` listing cached. The walk is the one cross-file
    // collection uses, so it reaches every file whose `data()` calls a target
    // can see. Only `data_packages` is taken: packages those files *attach*
    // stay unwarmed here, as the doc comment on
    // [`prefetch_reported_packages`] records.
    let max_depth = state.cross_file_config.max_chain_depth;
    let max_visited = state.cross_file_config.max_transitive_dependents_visited;
    // Most workspaces call `data(..., package =)` nowhere: skip the walks.
    let any_data_package = state
        .workspace_index
        .any_entry(|entry| !entry.data_packages.is_empty());
    for path in targets.iter().filter(|_| any_data_package) {
        let Ok(uri) = Url::from_file_path(path) else {
            continue;
        };
        for member in state
            .cross_file_graph
            .revalidation_consistent_set_over_ordinary_source(&uri, max_depth, max_visited)
        {
            if let Some(entry) = state.workspace_index.get(&member) {
                packages.extend(entry.data_packages.iter().cloned());
            }
        }
    }

    // Report targets may import package-using local modules without naming those
    // packages themselves. Traverse only typed selective-module edges: ordinary
    // source() children keep their existing, separately documented warming rules.
    for module_uri in state
        .cross_file_graph
        .selective_module_closure(selective_roots)
    {
        let Some(metadata) = state.get_enriched_metadata(&module_uri) else {
            continue;
        };
        packages.extend(
            metadata
                .referenced_packages()
                .filter(|package| !crate::package_library::is_load_all_sentinel(package))
                .map(str::to_string),
        );
    }

    packages
}

/// Graph-aware conditional package targets active at their call sites in one
/// indexed file. Unlike the permissive warm set, this is suitable for
/// user-facing missing-metadata reporting. All probes for the file share
/// one budget. Only completed queries can establish an attachment.
fn active_conditional_packages_for_uri(state: &crate::state::WorldState, uri: &Url) -> Vec<String> {
    let metadata = state
        .documents
        .get_record(uri)
        .map(|record| record.metadata().clone())
        .or_else(|| state.workspace_index.get_metadata(uri));
    let Some(metadata) = metadata else {
        return Vec::new();
    };
    let get_artifacts = |target: &Url| {
        state
            .documents
            .get_record(target)
            .map(|record| record.artifacts().clone())
            .or_else(|| {
                state
                    .workspace_index
                    .get(target)
                    .map(|item| item.artifacts.clone())
            })
    };
    let get_metadata = |target: &Url| {
        state
            .documents
            .get_record(target)
            .map(|record| record.metadata().clone())
            .or_else(|| state.workspace_index.get_metadata(target))
    };
    let workspace_root = deepest_workspace_root(&state.workspace_folders, uri);
    let mut active = Vec::new();
    let mut attachment_cache = std::collections::HashMap::new();
    let mut prefix_cache = crate::cross_file::scope::ParentPrefixCache::new();
    prefix_cache.start_diagnostic_pass();
    let package_contribution = state.package_state.scope_contribution();
    let base_exports = if state.package_library_ready {
        state.package_library.base_exports().as_ref()
    } else {
        crate::handlers::empty_base_exports().as_ref()
    };
    for call in &metadata.library_calls {
        let Some(required) = call.requires_attached.as_deref() else {
            continue;
        };
        let (line, column) = crate::cross_file::source_detect::position_before_library_call(call);
        let attached_packages = attachment_cache.entry((line, column)).or_insert_with(|| {
            crate::cross_file::scope::scope_at_position_with_graph_cached(
                uri,
                line,
                column,
                &get_artifacts,
                &get_metadata,
                &state.cross_file_graph,
                workspace_root,
                state.cross_file_config.max_chain_depth,
                base_exports,
                state.cross_file_config.hoist_globals_in_functions,
                state.cross_file_config.backward_dependencies,
                &|| false,
                &mut prefix_cache,
                Some(package_contribution),
                None,
            )
            .attached_packages
        });
        if prefix_cache.truncated() {
            break;
        }
        if attached_packages.contains(required)
            && crate::r_subprocess::is_valid_package_name(&call.package)
        {
            active.push(call.package.clone());
        }
    }
    active
}

/// Select the most specific workspace folder containing `uri` by filesystem
/// path components, never by a raw URI-string prefix.
fn deepest_workspace_root<'a>(roots: &'a [Url], uri: &Url) -> Option<&'a Url> {
    let path = uri.to_file_path().ok()?;
    roots
        .iter()
        .filter_map(|root| root.to_file_path().ok().map(|root_path| (root, root_path)))
        .filter(|(_, root_path)| path.starts_with(root_path))
        .max_by_key(|(_, root_path)| root_path.components().count())
        .map(|(root, _)| root)
}

fn has_package_metadata_sensitive_undefined_diagnostic(
    all_diags: &[(PathBuf, Diagnostic)],
) -> bool {
    // Anchor on the stable rule code, not the (free-prose) message. The
    // `undefined-variable` code covers three variants and only the plain one
    // ("<name> is not defined") is resolvable by package export metadata. The
    // two position/ordering variants (forward reference, or a symbol sourced
    // later — the symbol exists, it is just not visible at the use site) are
    // tagged by the emitters via `Diagnostic.data`, so we exclude them on that
    // structured marker rather than parsing the message: the message prepends
    // the raw (possibly backtick-quoted) symbol name, so any substring test
    // could be spoofed by a pathological name. See the undefined-variable
    // emitters in handlers.rs and `UNDEFINED_VARIABLE_POSITION_VARIANT`.
    all_diags.iter().any(|(_, d)| {
        crate::diagnostic_code::diagnostic_has_code(
            &d.code,
            crate::diagnostic_code::UNDEFINED_VARIABLE,
        ) && !crate::diagnostic_code::is_undefined_variable_position_variant(&d.data)
    })
}

fn should_check_missing_export_metadata(
    state: &crate::state::WorldState,
    all_diags: &[(PathBuf, Diagnostic)],
) -> bool {
    state.cross_file_config.packages_enabled
        && has_package_metadata_sensitive_undefined_diagnostic(all_diags)
}

/// Caller must gate on [`should_check_missing_export_metadata`] (which already
/// requires `packages_enabled`); this only walks the reported packages.
async fn collect_missing_export_metadata_packages(
    state: &crate::state::WorldState,
    reported_loaded_packages: &std::collections::BTreeSet<String>,
) -> Vec<String> {
    let mut missing = Vec::new();
    for package in reported_loaded_packages
        .iter()
        .filter(|p| crate::r_subprocess::is_valid_package_name(p))
    {
        if state.package_library.export_metadata_missing(package).await {
            missing.push(package.clone());
        }
    }
    missing
}

/// Warn that some attached packages' exported symbols couldn't be loaded, so the
/// undefined-variable diagnostics above may be unreliable — then steer the user
/// to a fix. Leads with impact, then the obvious remedy (install the package),
/// then a database-specific fallback.
///
/// The fallback depends on the Tier 3 shipped database's actual load state
/// ([`crate::package_library::ShippedDbLoad`]) — a three-way signal, not a present/absent boolean. The
/// distinction matters because `p.exists()` ("a database file is on disk") does
/// NOT mean it loaded and was searched: a corrupt/unsupported file also exists.
///
/// - `Loaded` — the database loaded and was searched; the package genuinely
///   isn't in it, so it's likely private or off CRAN/Bioconductor → `freeze`.
/// - `Absent` — no database installed → `raven packages update` to download it
///   (or `freeze` a snapshot from a machine where the package is installed).
/// - `Failed` — a database file is present but corrupt/unsupported, so it was
///   never searched. `freeze` is the wrong advice here (the package may well be
///   in a working copy); steer to `raven packages update` to re-download a good
///   copy. The specific load error is printed separately as a load note.
fn format_missing_export_metadata_warning(
    packages: &[String],
    shipped_db_load: crate::package_library::ShippedDbLoad,
) -> String {
    use crate::package_library::ShippedDbLoad::*;

    let mut names = packages.to_vec();
    names.sort();
    names.dedup();
    let n = names.len();
    names.truncate(8);
    let names = names
        .iter()
        .map(|name| escape_controls(name))
        .collect::<Vec<_>>()
        .join(", ");

    // Count-aware nouns/pronouns so a single package reads naturally.
    let (noun, obj, inst) = if n == 1 {
        ("this package", "it", "it's")
    } else {
        ("these packages", "them", "they're")
    };

    let head = format!(
        "couldn't load exported symbols for {names}.\n\
         Some \"Undefined variable\" warnings above may be inaccurate as a result.\n\
         To fix: install {noun} in your R library."
    );

    match shipped_db_load {
        Loaded => format!(
            "{head}\n\
             Raven's package symbol database doesn't provide {obj} — {inst} likely private or not on CRAN/Bioconductor.\n\
             Capture {obj} with `raven packages freeze` on a machine where {inst} installed, and commit the result."
        ),
        Absent => format!(
            "{head}\n\
             In CI without R, run `raven packages update` before `raven check` to download Raven's package symbol database,\n\
             or commit a `raven packages freeze` snapshot made on a machine where {inst} installed."
        ),
        Failed => format!(
            "{head}\n\
             Raven's package symbol database is present but failed to load (corrupt or unsupported format), so it was not searched.\n\
             Run `raven packages update` to re-download a working database."
        ),
    }
}

/// Which stream the post-render context-note footer goes to.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum FooterStream {
    Stdout,
    Stderr,
}

/// Decide which stream the post-render context-note footer goes to, given the
/// output format. Pure (no I/O) so the routing rule is unit-testable without
/// spawning the binary or an R subprocess; the caller owns the footer `Vec` and
/// does the actual writing (no copy here).
///
/// The footer notes (package-DB load note, missing-export-metadata warning,
/// traversal-budget note) annotate the diagnostics, so for the human-readable
/// `text` format they MUST share the diagnostics' stream — stdout. stdout and
/// stderr are independent OS pipes that a merged consumer (a terminal, `2>&1`,
/// or GitHub Actions — which timestamps each line at *read* time across two
/// reader threads) reorders freely, so splitting a logically-grouped report
/// across both streams interleaves the notes with the findings they describe.
/// Same stream ⇒ a single reader preserves order. For the machine formats
/// (`json`/`sarif`) stdout carries the parsed document, so the footer goes to
/// stderr where it can't corrupt it.
fn footer_stream(format: OutputFormat) -> FooterStream {
    match format {
        OutputFormat::Text => FooterStream::Stdout,
        OutputFormat::Json | OutputFormat::Sarif => FooterStream::Stderr,
    }
}

/// Build the note for a workspace with more files than the index holds, or
/// `None` if all fit. The files that don't fit lose their `source()` links.
fn format_index_limit_note(
    state: &crate::state::WorldState,
    scan: &crate::state::WorkspaceScanReport,
) -> Option<String> {
    let files = scan.discovered.len().saturating_sub(scan.unprocessed.len());
    let limit = state.cross_file_config.cache_workspace_index_max_entries;
    (files > limit).then(|| {
        format!(
            "the workspace has {files} files, more than the index holds \
             (workspaceIndexMaxEntries = {limit}); source() links of the other {} are \
             missing, so some \"Undefined variable\" warnings above may be false \
             positives. Raise `crossFile.cache.workspaceIndexMaxEntries` in raven.toml to \
             analyze more files.",
            files - limit
        )
    })
}

/// Build the cross-file traversal-budget note for `raven check`, or `None` if
/// no traversal was truncated (issue #473).
///
/// The neighborhood's visited and depth limits can hide bindings during
/// graph discovery. A later cyclic scope cutoff skips the affected file's
/// undefined-variable and source-order checks.
fn format_traversal_budget_note(state: &crate::state::WorldState) -> Option<String> {
    let visited_trunc = state.cross_file_graph.visited_budget_truncations();
    let depth_trunc = state.cross_file_graph.depth_truncations();
    let frame_trunc = state.cross_file_graph.scope_frame_truncations();
    if visited_trunc == 0 && depth_trunc == 0 && frame_trunc == 0 {
        return None;
    }
    let mut lines = Vec::new();
    if visited_trunc > 0 {
        let max_visited = state.cross_file_config.max_transitive_dependents_visited;
        lines.push(format!(
            "a bounded cross-file neighborhood traversal was truncated \
             (maxTransitiveDependentsVisited = {max_visited}); some source() edges were \
             not followed, so some \"Undefined variable\" warnings above may be false \
             positives. Raise `crossFile.maxTransitiveDependentsVisited` in raven.toml to \
             analyze more files."
        ));
    }
    if depth_trunc > 0 {
        let max_chain_depth = state.cross_file_config.max_chain_depth;
        lines.push(format!(
            "a cross-file traversal hit the depth limit \
             (maxChainDepth = {max_chain_depth}); some deeply-nested source() edges were \
             not followed. Raise `crossFile.maxChainDepth` in raven.toml to analyze deeper \
             dependency chains."
        ));
    }
    if frame_trunc > 0 {
        lines.push(crate::cross_file::scope::cyclic_scope_budget_note());
    }
    // Blank line between the sub-notes so they read as distinct paragraphs
    // in the footer (which carries no header and no per-note prefix).
    Some(lines.join("\n\n"))
}

/// Stable, public docs links for the NSE footer. raven has no hosted docs site
/// — docs live in the repo and `README.md` points users to GitHub — so these
/// are the canonical URLs, mirroring how ShellCheck/Clippy point at hosted docs
/// rather than explaining the syntax inline.
const DIRECTIVES_DOCS_URL: &str = "https://github.com/jbearak/raven/blob/main/docs/directives.md";
const DIAGNOSTICS_DOCS_URL: &str = "https://github.com/jbearak/raven/blob/main/docs/diagnostics.md";

/// Build the reframed NSE-discoverability footer for `raven check`'s
/// human-readable `text` output, or `None` when no finding carries an NSE hint.
///
/// Each undefined-variable diagnostic whose flagged identifier sits inside a
/// call argument raven cannot analyze carries a structured `NseHint`
/// (`crate::diagnostic_code`); the hint is NOT in the diagnostic message (see
/// the emitter in `handlers.rs`). This is the *only* place the hint surfaces in
/// output, and it is framed carefully: these findings are *probably real*, so
/// the footer leads with the universal false-positive escape hatches (ignore /
/// expect, as any linter has) and presents the R-specific NSE cause as one
/// possibility — never as raven asserting the call *is* NSE. It still lists the
/// **deduplicated**, copy-pasteable per-function directives (sorted for
/// determinism; one suggestion per function however many findings it caused)
/// and links the docs for the semantics. The machine formats (`json`/`sarif`)
/// and the editor carry neither this footer nor an inline hint (the editor
/// shows just the bare "`x` is not defined"), so this is `text`-only.
fn format_nse_hint_footer(diags: &[(PathBuf, Diagnostic)]) -> Option<String> {
    let mut count = 0usize;
    let mut hints = Vec::new();
    for (_, d) in diags {
        if let Some(hint) = crate::diagnostic_code::undefined_variable_nse_hint(&d.data) {
            count += 1;
            // Escape the repository's callee and formal here, field by field:
            // a positional suggestion is two directives joined by Raven's own
            // `\n`, which must survive.
            hints.push(crate::diagnostic_code::NseHint {
                callee: escape_controls(&hint.callee).into_owned(),
                dir: escape_controls(&hint.dir).into_owned(),
                formal: hint.formal.map(|f| escape_controls(&f).into_owned()),
            });
        }
    }
    if count == 0 {
        return None;
    }
    // Aggregate per callee (named-formal directives first, positional pair last,
    // both sorted for determinism). Per-callee aggregation is load-bearing:
    // `# raven: nse` is last-declaration-wins, so one directive per formal would
    // leave only the last in effect — see `nse_footer_directives`.
    let suggestions = crate::diagnostic_code::nse_footer_directives(&hints);
    let has_positional = suggestions.iter().any(|s| s.starts_with("# raven: func"));

    // Number-agnostic lead clause without an awkward "warning(s)". "whose
    // source raven can't see" (not "cannot analyze") makes clear the cause is a
    // missing definition — a package export raven has no body for — not an
    // analysis error on code it does have.
    // Severity-neutral noun ("finding", not "warning"): `raven check` honors
    // `diagnostics.undefinedVariableSeverity`, so these may render as errors,
    // info, or hints above — the footer must not contradict the configured
    // severity.
    let (noun, verb, obj) = if count == 1 {
        (
            "finding",
            "sits",
            "a call to a package function whose source raven can't see",
        )
    } else {
        (
            "findings",
            "sit",
            "calls to package functions whose source raven can't see",
        )
    };
    let mut out = format!(
        "{count} undefined-variable {noun} above {verb} inside {obj}. If one is a \
         false positive, you can suppress it as with any \
         linter (`# raven: ignore`, `# nolint`, or `# raven: expect`). R has one extra cause: a \
         function that captures an argument via non-standard evaluation (NSE) — as \
         `dplyr::filter(df, col > 0)` treats `col` as a column, not a variable — makes a valid \
         name look undefined. Raven already recognizes NSE in many common packages (the \
         tidyverse and more) but not all, so these findings come from functions outside that \
         built-in coverage. If that is the case here, declare the function's NSE contract \
         instead of suppressing:\n"
    );
    for s in &suggestions {
        // A positional suggestion is two directives on separate lines (each
        // `# raven:` directive must own its line); indent every line so the
        // whole pair stays aligned under the footer.
        for line in s.lines() {
            out.push_str("\n  ");
            out.push_str(line);
        }
    }
    if has_positional {
        // Explain why some suggestions carry two directives: a positionally
        // passed argument has no name to key on, so raven needs the function's
        // formal list (`# raven: func`) before it can say which formal is NSE.
        out.push_str(
            "\n\nThe two-line `# raven: func …` / `# raven: nse …` pair is for an argument passed \
             positionally: raven needs the function's parameter list to know which formal the \
             argument is, so fill `<formals>` with the function's signature and `<nse-formals>` \
             with the captured ones. Keep them on separate lines — each `# raven:` directive must \
             be the only one on its line. When the argument is passed by name, naming that formal \
             (`# raven: nse fn(x)`) is enough.",
        );
    }
    out.push_str(&format!(
        "\n\nSee {DIRECTIVES_DOCS_URL} for these directives and {DIAGNOSTICS_DOCS_URL} for \
         handling false positives."
    ));
    Some(out)
}

/// Run the full diagnostic pipeline for one already-opened document. Returns an
/// empty vec when the snapshot can't be built (parse failure or document not
/// open). A malformed file is not an operator error here — its reportable
/// syntax errors are surfaced like any other diagnostic when the tree still
/// builds.
/// The synchronous half of a file's diagnostics: build the snapshot and run the
/// CPU-bound scope-resolution pass. Returns the pre-async findings plus the
/// inputs the async missing-file pass needs ([`MissingFileChecks`]). Split
/// out so `raven check` can run this — the expensive part — across files in
/// parallel (issue #479 WI3), then do the cheap async filesystem checks
/// afterward. `open_documents` is the worker's coherent one-entry store, while
/// `contextual_providers` adds only provider content that a URI-global graph
/// neighborhood cannot represent (see
/// [`crate::handlers::DiagnosticsSnapshot::build_with_open_documents_and_extra_providers`]).
fn compute_file_diagnostics_sync(
    state: &crate::state::WorldState,
    uri: &Url,
    open_documents: &impl crate::content_provider::OpenDocumentsView,
    contextual_providers: &CliContextualProviderPlan,
) -> Option<(Vec<Diagnostic>, MissingFileChecks, BatchFailures)> {
    // Gate before building the snapshot, not after. `diagnostics_from_snapshot`
    // applies the same per-language check and returns empty, but only once the
    // text has been cloned and the whole cross-file snapshot assembled — so a
    // repository of default-off Stan or JAGS files still paid full parse and
    // snapshot cost per file to produce nothing.
    if !state
        .cross_file_config
        .diagnostics_enabled_for_file_type(crate::file_type::file_type_from_uri(uri))
    {
        return None;
    }
    let snapshot =
        crate::handlers::DiagnosticsSnapshot::build_with_open_documents_and_extra_providers(
            state,
            uri,
            open_documents,
            &contextual_providers.extras,
            contextual_providers.divergence,
        )?;
    state.cross_file_graph.release_neighborhood(
        uri,
        state.cross_file_config.max_chain_depth,
        state.cross_file_config.max_transitive_dependents_visited,
    );
    let cancel = crate::handlers::DiagCancelToken::never();
    let sync_diags = crate::handlers::diagnostics_from_snapshot(&snapshot, uri, &cancel)?;
    let failures = std::iter::once((uri, &snapshot.directive_meta))
        .chain(
            snapshot
                .metadata_map
                .iter()
                .map(|(uri, metadata)| (uri, metadata.as_ref())),
        )
        .filter(|(_, metadata)| !metadata.source_batch_failures.is_empty())
        .map(|(uri, metadata)| (uri.clone(), metadata.source_batch_failures.clone()))
        .collect();
    Some((sync_diags, snapshot.missing_file_checks(), failures))
}

async fn compute_file_diagnostics(
    state: &mut crate::state::WorldState,
    uri: &Url,
    failed_batches: &mut FailedBatches,
    materialized: &mut std::collections::HashSet<Url>,
) -> Vec<Diagnostic> {
    let contextual_providers = prepare_cli_contextual_providers(state, uri);
    materialized.extend(contextual_providers.installed.iter().cloned());
    let Some((sync_diags, missing_file_checks, failures)) =
        compute_file_diagnostics_sync(state, uri, &state.documents, &contextual_providers)
    else {
        return Vec::new();
    };
    failed_batches.add(failures);
    missing_file_checks.apply(uri, sync_diags).await
}

/// Compute the sorted `(path, Diagnostic)` set for every report target (issue
/// #479 WI3). Returns the diagnostics, the union of attached loaded packages
/// (for the missing-export-metadata warning), and whether any per-target
/// operator error occurred (bad URL / unreadable disk-fallback target).
///
/// The CPU-bound diagnostic pass is parallelized across files: the graph/index
/// caches are `RwLock`/atomic and immutable after the scan, so per-file scope
/// resolution is safe to run concurrently. The one hazard (Codex review) is that
/// open documents outrank index content in the content provider, so sharing
/// `state.documents` across workers would make each worker treat the others'
/// targets as "open" and pull the wrong artifacts. We avoid that entirely:
/// `state.documents` stays empty during the parallel region, and each worker
/// passes a coherent one-entry store holding only its target. Context-sensitive
/// tar providers remain in the single finalized workspace index and are added
/// to snapshot collection without changing graph edges (see
/// `compute_file_diagnostics_sync` /
/// `DiagnosticsSnapshot::build_with_open_documents_and_extra_providers`).
/// This reproduces the
/// sequential "exactly one open target" semantics per task, so output is
/// byte-identical to a sequential run (asserted by
/// `parallel_collection_matches_sequential`). The async on-disk missing-file
/// checks (cheap I/O) and the rare disk-fallback targets (not in the workspace
/// index) are handled afterward on the async runtime.
///
/// Blocking-in-async note: the phase-1 `par_iter().collect()` is a synchronous,
/// CPU-bound rayon join that runs on rayon's own thread pool while blocking the
/// calling tokio worker until it returns. We deliberately do NOT wrap it in
/// `block_in_place`/`spawn_blocking`. `raven check`'s tokio runtime runs exactly
/// one root future (`cli::check::run`, awaited inline from `#[tokio::main]`) with
/// no sibling tasks competing for a worker in this region, so there is nothing
/// for `block_in_place` to migrate — it would be a runtime no-op here while
/// adding a panic-on-`current_thread`-runtime hazard. The process exits right
/// after the report loop. If `raven check` ever gains concurrent tokio tasks
/// around this call, revisit and wrap the rayon phase then.
async fn collect_target_diagnostics(
    state: &mut crate::state::WorldState,
    targets: &[PathBuf],
    oversized: Option<OversizedScan>,
    failed_batches: &mut FailedBatches,
) -> (
    Vec<(PathBuf, Diagnostic)>,
    std::collections::BTreeSet<String>,
    bool,
) {
    use rayon::prelude::*;

    struct SyncResult {
        path: PathBuf,
        uri: Url,
        sync_diags: Vec<Diagnostic>,
        missing_file_checks: MissingFileChecks,
        loaded_packages: Vec<String>,
        failures: BatchFailures,
    }

    let mut all_diags: Vec<(PathBuf, Diagnostic)> = Vec::new();
    let mut reported_loaded_packages = std::collections::BTreeSet::new();
    let mut operator_error = false;
    // Drop a non-target before starting any diagnostic work.
    let mut oversized = oversized.filter(|scan| {
        scan.uri
            .to_file_path()
            .is_ok_and(|path| targets.contains(&path))
    });
    // Providers installed while checking targets, from any target's plan.
    let mut materialized = std::collections::HashSet::new();
    let mut contextual_provider_plans = std::collections::HashMap::new();
    let mut active_conditional_packages = std::collections::HashMap::new();
    for path in targets {
        let Ok(uri) = Url::from_file_path(path) else {
            continue;
        };
        if state.workspace_index.contains(&uri) {
            let plan = prepare_cli_contextual_providers(state, &uri);
            materialized.extend(plan.installed.iter().cloned());
            contextual_provider_plans.insert(uri.clone(), plan);
            active_conditional_packages.insert(
                uri.clone(),
                active_conditional_packages_for_uri(state, &uri),
            );
        }
    }

    // Phase 1 (parallel, CPU-bound): indexed targets only. A target that is not
    // in the workspace index (disk-fallback) or whose path can't be a URL is
    // skipped here and handled sequentially below.
    // Fix the phase split now. Checking a disk-fallback target below can
    // install a provider into the index; a later target that provider
    // happens to be still needs its own diagnostics (issue #1062).
    let indexed_targets: std::collections::HashSet<Url> = targets
        .iter()
        .filter_map(|path| Url::from_file_path(path).ok())
        .filter(|uri| state.workspace_index.contains(uri))
        .collect();
    let sync_results: Vec<SyncResult> = targets
        .par_iter()
        .filter_map(|path| {
            let uri = Url::from_file_path(path).ok()?;
            if !indexed_targets.contains(&uri) {
                return None;
            }
            // Reuse the already-parsed `Document` from the scan (tree included),
            // exactly as the sequential path did — no disk re-read / re-parse.
            let entry = state.workspace_index.get(&uri)?;
            let doc = crate::state::document_from_workspace_entry(
                &uri,
                &entry,
                crate::chunks::classify_chunk_document(uri.path()),
            );
            let mut loaded_packages: Vec<String> = doc.loaded_packages.to_vec();
            if let Some(active) = active_conditional_packages.get(&uri) {
                loaded_packages.extend(active.iter().cloned());
            }
            let mut open_documents = crate::open_document_store::OpenDocumentStore::new();
            open_documents.open_prepared(
                uri.clone(),
                doc,
                entry.metadata.clone(),
                entry.artifacts.clone(),
                None,
            );
            let empty_plan = CliContextualProviderPlan::default();
            let contextual_providers = contextual_provider_plans.get(&uri).unwrap_or(&empty_plan);
            let (sync_diags, missing_file_checks, failures) =
                compute_file_diagnostics_sync(state, &uri, &open_documents, contextual_providers)?;
            Some(SyncResult {
                path: path.clone(),
                uri,
                sync_diags,
                missing_file_checks,
                loaded_packages,
                failures,
            })
        })
        .collect();

    // Phase 2 (async): finalize the parallel results with on-disk missing-file
    // checks and collect their attached packages. Order is irrelevant — the
    // whole `all_diags` set is sorted below.
    for r in sync_results {
        reported_loaded_packages.extend(r.loaded_packages);
        failed_batches.add(r.failures);
        let diags = r.missing_file_checks.apply(&r.uri, r.sync_diags).await;
        for d in diags {
            all_diags.push((r.path.clone(), d));
        }
    }

    // Phase 3 (sequential): targets not handled in phase 1 — a bad URL, or a
    // disk-fallback target the scan didn't index (e.g. a symlink-alias path, an
    // `.Rmd`/`.Rmarkdown`/`.qmd` chunk file outside the R-only scan, or a file
    // the bounded index (1,000 files by default) evicted, which in a large
    // workspace is most of them).
    // An oversized tree is consumed at its normal open and released at
    // close, without moving the target ahead of earlier disk opens.
    //
    // Read the directory listings each open needs for all fallback targets
    // first, under one pass (see `PreparedDiskOpen`). The pass must end before
    // the loop below awaits. The opens then see the listings as of this pass:
    // the same results as reading per open as long as the files don't change
    // on disk while `raven check` runs.
    let mut prepared_opens: std::collections::HashMap<Url, PreparedDiskOpen> = {
        let _listings = crate::cross_file::path_resolve::DirListingScope::enter();
        targets
            .iter()
            .filter_map(|path| Url::from_file_path(path).ok())
            .filter(|uri| {
                !indexed_targets.contains(uri)
                    && !state
                        .cross_file_config
                        .model_language_switched_off(crate::file_type::file_type_from_uri(uri))
            })
            .map(|uri| {
                let prepared = PreparedDiskOpen::read(&uri, &state.workspace_folders);
                (uri, prepared)
            })
            .collect()
    };
    // A target that an earlier target installed as a provider is checked
    // after every other target: reopening it from disk replaces graph edges
    // and cached text that the others may still read (issue #1062).
    let mut queue: std::collections::VecDeque<(&PathBuf, bool)> =
        targets.iter().map(|path| (path, false)).collect();
    while let Some((path, deferred)) = queue.pop_front() {
        let Ok(uri) = Url::from_file_path(path) else {
            eprintln_escaped!(
                "raven check: cannot convert path to URL: {}",
                path.display()
            );
            operator_error = true;
            continue;
        };
        if indexed_targets.contains(&uri) {
            continue; // already handled in the parallel phase
        }
        // Only providers a plan installed: scanned and system.file() entries
        // keep their order, oversized ones included.
        if !deferred && materialized.contains(&uri) {
            queue.push_back((path, true));
            continue;
        }
        // Apply the per-language gate BEFORE touching the file. A default-off
        // model target must produce nothing at all — not an encoding finding,
        // and not an operator error from an unreadable path. Reading first and
        // gating later let a disabled `.stan` file fail the run on a property
        // of a file whose diagnostics the user switched off.
        //
        // `model_language_switched_off`, NOT
        // `diagnostics_enabled_for_file_type`: the latter also folds in the
        // global master switch, which would make `diagnostics.enabled = false`
        // skip the read for R and Rmd targets too and exit 0 on an unreadable
        // path, against the documented exit-2 contract. The master switch
        // suppresses findings; it does not un-break a file the operator named.
        if state
            .cross_file_config
            .model_language_switched_off(crate::file_type::file_type_from_uri(&uri))
        {
            continue;
        }
        let scan = oversized.take_if(|scan| scan.uri == uri);
        let text = match crate::state::read_source(path) {
            Ok(t) => t,
            Err(crate::state::SourceReadError::Io(e)) => {
                eprintln_escaped!("raven check: cannot read {}: {e}", path.display());
                operator_error = true;
                continue;
            }
            // A mis-encoded file is a property of the code, like a syntax
            // error — not an operator error. Report it as a finding (see
            // `encoding_diagnostic`) and keep going, so the exit code
            // reflects findings rather than a half-read abort.
            Err(crate::state::SourceReadError::InvalidEncoding { offset, byte }) => {
                all_diags.push((path.clone(), encoding_diagnostic(offset, byte)));
                continue;
            }
        };
        let mut prepared = prepared_opens.remove(&uri);
        if let Some(open) = &mut prepared {
            open.scan = scan
                .and_then(|scan| scan.validated_entry(state, &text))
                .map(Box::new);
        }
        open_disk_fallback_target(state, &uri, path, &text, prepared);
        let mut loaded_packages = state
            .documents
            .get(&uri)
            .map(|doc| doc.loaded_packages.clone())
            .unwrap_or_default();
        loaded_packages.extend(active_conditional_packages_for_uri(state, &uri));
        reported_loaded_packages.extend(loaded_packages);
        let diags = compute_file_diagnostics(state, &uri, failed_batches, &mut materialized).await;
        state.close_document(&uri);
        if materialized.contains(&uri) {
            restore_materialized_provider_state(state, &uri);
        }
        for d in diags {
            all_diags.push((path.clone(), d));
        }
    }

    // Deterministic output regardless of the scan's parallel HashMap order.
    all_diags.sort_by(|(pa, da), (pb, db)| {
        pa.cmp(pb)
            .then(da.range.start.line.cmp(&db.range.start.line))
            .then(da.range.start.character.cmp(&db.range.start.character))
    });

    (all_diags, reported_loaded_packages, operator_error)
}

/// Resolve which files to report diagnostics for. Empty `paths` means every R
/// source, chunk-bearing document, and supported standalone JAGS or Stan model
/// under the workspace root. Explicit paths are taken as-is (files) or walked
/// (directories). The result is sorted and de-duplicated for stable output.
/// Chunk files are collected both as explicit args and while walking a
/// directory, so `raven check` diagnoses the R chunks inside them (issue #343).
///
/// Every resolved path is canonicalized so its file URI matches the canonical
/// `root` used to build the dependency graph. Without this, on platforms where
/// the workspace root resolves through a symlink (e.g. macOS `/var` →
/// `/private/var`), an explicitly-passed `/var/...` path would neither match
/// the graph's `/private/var/...` keys (silently breaking cross-file
/// resolution) nor pass the workspace-boundary check.
///
/// A named path that does not exist sets `*operator_error`, so the caller can
/// return exit code 2 — matching `raven lint`.
#[cfg(test)]
fn collect_report_targets(
    paths: &[PathBuf],
    root: &Path,
    operator_error: &mut bool,
) -> Vec<PathBuf> {
    let exclusions = crate::config_file::CompiledWorkspaceExclusions::default();
    collect_report_targets_with_exclusions(paths, root, &exclusions, operator_error, None)
}

/// With `containment` (`--untrusted`), a named path that resolves outside
/// the workspace is skipped and recorded, whether a link or a path the
/// operator spelled outside the root, and so is a named link to a file the
/// walk wouldn't read (see
/// [`crate::workspace_walk::LinkContainment::admit_named`]).
fn collect_report_targets_with_exclusions(
    paths: &[PathBuf],
    root: &Path,
    exclusions: &crate::config_file::CompiledWorkspaceExclusions,
    operator_error: &mut bool,
    mut containment: Option<&mut crate::workspace_walk::LinkContainment>,
) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if paths.is_empty() {
        collect_check_target_paths_with_exclusions(root, &mut out, exclusions, containment);
    } else {
        for p in paths {
            let named = absolute_path(root, p);
            let abs = std::fs::canonicalize(&named).unwrap_or_else(|_| named.clone());
            if let Some(containment) = containment.as_deref_mut()
                && !containment.admit_named(&named, Some(exclusions))
            {
                continue;
            }
            if abs.is_dir() {
                collect_check_target_paths_with_exclusions(
                    &abs,
                    &mut out,
                    exclusions,
                    containment.as_deref_mut(),
                );
            } else if abs.is_file() {
                if is_r_file(&abs)
                    || is_chunk_file(&abs)
                    || is_jags_file(&abs)
                    || is_stan_file(&abs)
                {
                    out.push(abs);
                }
                // Other file types: silently ignored, matching lint's walk.
            } else {
                eprintln_escaped!("raven check: path does not exist: {}", p.display());
                *operator_error = true;
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;
    use tower_lsp::lsp_types::DiagnosticSeverity;

    fn run_blocking(args: CheckArgs) -> i32 {
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(run(args, WorkspaceTrust::Trusted))
    }

    #[test]
    fn check_parses_once_across_the_full_index_limit() {
        // Keep the scan, parallel diagnostics and disk opens on the same
        // thread so the parser counter sees them all and no unrelated test.
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .stack_size(crate::analysis_stack::stack_size())
            .build()
            .unwrap();
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        fs::write(root.join("raven.toml"), "[packages]\nenabled = false\n").unwrap();
        let mut args = base_args(root);
        args.no_config = false;
        let limit = crate::workspace_index::WorkspaceIndexConfig::default().max_file_size_bytes;
        let counts = [limit - 1, limit, limit + 1].map(|size| {
            let prefix = "x <- 1\n#";
            let code = prefix.to_owned() + &" ".repeat(size - prefix.len());
            fs::write(root.join("file.R"), code).unwrap();
            pool.install(|| {
                use crate::parser_pool::PARSE_COUNT;
                PARSE_COUNT.set(0);
                assert_eq!(run_blocking(args.clone()), EXIT_OK);
                PARSE_COUNT.get()
            })
        });
        assert_eq!(counts, [1, 1, 1]);
    }

    #[tokio::test]
    async fn oversized_scan_matches_disk_opens() {
        use crate::parser_pool::PARSE_COUNT;
        use std::sync::Arc;

        let tmp = TempDir::new().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let url = Url::from_file_path(&root).unwrap();
        let target = root.join("_targets.R");
        let uri = Url::from_file_path(&target).unwrap();
        let other = root.join("other.R");
        let other_uri = Url::from_file_path(&other).unwrap();
        fs::write(root.join("raven.toml"), "[packages]\nenabled = false\n").unwrap();
        fs::create_dir(root.join("runtime")).unwrap();
        fs::write(root.join("child.R"), "source(\"config.R\")\n").unwrap();
        fs::write(root.join("config.R"), "a <- 1\n").unwrap();
        fs::write(root.join("runtime/config.R"), "b <- 1\n").unwrap();
        let padding =
            " ".repeat(crate::workspace_index::WorkspaceIndexConfig::default().max_file_size_bytes);
        fs::write(&other, format!("other_missing\n#{padding}")).unwrap();
        let code = format!(
            "# raven: cd runtime\n\
             targets::tar_source(\"../child.R\", change_directory = FALSE)\n\
             targets::tar_source(\"../child.R\", change_directory = TRUE)\n\
             a + b + old_missing\n#{padding}"
        );
        for case in [
            "both",
            "restricted",
            "non-target",
            "changed",
            "evicted",
            "metadata",
            "artifacts",
        ] {
            let mut results = Vec::new();
            let mut counts = Vec::new();
            for retain_oversized in [false, true] {
                fs::write(&target, &code).unwrap();
                let PreparedWorkspace {
                    mut state,
                    oversized,
                    ..
                } = prepare_workspace(WorkspaceSetup {
                    trust: if case == "restricted" {
                        WorkspaceTrust::Restricted
                    } else {
                        WorkspaceTrust::Trusted
                    },
                    command: "raven check",
                    retain_oversized,
                    root: &root,
                    workspace_url: &url,
                    no_config: false,
                    config_path: None,
                    explicit_config_base: &root,
                    trace_graph: false,
                })
                .await
                .unwrap();
                for key in [&uri, &other_uri] {
                    assert!(!state.workspace_index.contains(key));
                    assert!(state.workspace_index.contains_artifacts(key));
                }
                let mut targets = vec![other.clone()];
                match case {
                    "changed" => {
                        fs::write(&target, code.replace("old_missing", "new_missing")).unwrap()
                    }
                    "evicted" => {
                        assert!(state.workspace_index.invalidate(&uri));
                    }
                    "metadata" => {
                        let metadata = state.workspace_index.get_metadata(&uri).unwrap();
                        assert!(
                            state
                                .workspace_index
                                .replace_complete_metadata(&uri, Arc::new((*metadata).clone()))
                        );
                    }
                    "artifacts" => {
                        if let Some(scan) = &oversized {
                            let mut entry = scan.entry.clone();
                            entry.artifacts = Arc::new((*entry.artifacts).clone());
                            state
                                .workspace_index
                                .install_complete_preserving_provenance(uri.clone(), entry);
                        }
                    }
                    _ => {}
                }
                if case != "non-target" {
                    targets.insert(0, target.clone());
                }
                PARSE_COUNT.set(0);
                let result = collect_target_diagnostics(
                    &mut state,
                    &targets,
                    oversized,
                    &mut Default::default(),
                )
                .await;
                counts.push(PARSE_COUNT.get());
                assert!(!result.2);
                let messages: Vec<_> = result.0.iter().map(|(_, d)| d.message.as_str()).collect();
                assert!(
                    messages.contains(&"other_missing is not defined"),
                    "{case}: {messages:?}"
                );
                if case == "changed" {
                    assert!(
                        messages.contains(&"new_missing is not defined"),
                        "{messages:?}"
                    );
                }
                assert!(!state.workspace_index.contains(&uri));
                assert!(!state.workspace_index.contains(&other_uri));
                results.push(result);
            }
            assert_eq!(results[0], results[1], "{case}");
            let saved = if matches!(case, "both" | "restricted") {
                2
            } else {
                0
            };
            assert_eq!(counts[0], counts[1] + saved, "{case}: {counts:?}");
        }
    }

    // ---- disk-fallback opens prepared in one listing pass ------------------

    /// What `raven check` reads for many disk-fallback targets under one
    /// listing pass equals what each open reads on its own: a case-variant
    /// path, a symlink, an exact path, and a Shiny helper.
    #[test]
    fn prepared_disk_opens_match_reading_each_open() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("Sub")).unwrap();
        fs::create_dir_all(root.join("R")).unwrap();
        fs::write(root.join("Sub/File.R"), "x <- 1\n").unwrap();
        fs::write(root.join("R/h.R"), "h <- 1\n").unwrap();
        fs::write(root.join("app.R"), "a <- 1\n").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(root.join("Sub/File.R"), root.join("link.R")).unwrap();
        let targets = [
            "Sub/File.R",
            "sub/file.r",
            "R/h.R",
            #[cfg(unix)]
            "link.R",
        ];
        let folders = vec![Url::from_directory_path(root).unwrap()];
        let uris: Vec<Url> = targets
            .iter()
            .map(|target| Url::from_file_path(root.join(target)).unwrap())
            .collect();

        let each: Vec<_> = uris
            .iter()
            .map(|uri| {
                (
                    crate::state::WorldState::resolve_open_alias_candidates(uri, &folders),
                    crate::cross_file::shiny::prepare_application_entries(uri, folders.first()),
                )
            })
            .collect();
        let prepared: Vec<_> = {
            let _listings = crate::cross_file::path_resolve::DirListingScope::enter();
            uris.iter()
                .map(|uri| {
                    let prepared = PreparedDiskOpen::read(uri, &folders);
                    (prepared.aliases, prepared.shiny_application)
                })
                .collect()
        };
        assert_eq!(prepared, each);
        let case_variant_aliases = &each[1].0;
        assert_eq!(
            case_variant_aliases.first(),
            Some(&Url::from_file_path(root.join("Sub/File.R")).unwrap())
        );
        assert!(each[2].1.is_some(), "R/h.R is a Shiny candidate");
        #[cfg(unix)]
        assert!(
            !each[3].0.is_empty(),
            "the symlink has its target as an alias"
        );
    }

    // ---- degraded_env_note (startup-note decision) ------------------------
    //
    // End-to-end coverage is impossible on a machine with R installed:
    // `get_fallback_lib_paths()` finds the framework library, so the build
    // classifies `Ready` and `RNotFound`/`NoLibraryPaths` are never reached.
    // These pure-function tests pin the decision deterministically instead.
    use crate::package_library::PackageLibraryStatus as S;

    #[test]
    fn degraded_env_note_silent_when_ready_or_disabled() {
        // Live R / package awareness off: never degraded, regardless of providers.
        assert!(degraded_env_note(&S::Ready, false).is_none());
        assert!(degraded_env_note(&S::Ready, true).is_none());
        assert!(degraded_env_note(&S::Disabled, false).is_none());
    }

    #[test]
    fn degraded_env_note_suppressed_when_offline_packages_present() {
        // The user's CI report: R absent but `raven packages update`/`freeze`
        // already loaded offline coverage — the warning would be a false alarm,
        // and would tell CI to re-run the command it already ran.
        for status in [
            S::RNotFound,
            S::InitFailed("boom".into()),
            S::NoLibraryPaths,
        ] {
            assert!(
                degraded_env_note(&status, true).is_none(),
                "note must be suppressed for {status:?} when offline packages loaded"
            );
        }
    }

    #[test]
    fn degraded_env_note_fires_with_remedy_when_coverage_is_base_only() {
        // No offline data: coverage really is base-R-only, so each cause names
        // itself, the consequence (limited to base R), and the remedy.
        let r_not_found = degraded_env_note(&S::RNotFound, false).expect("note");
        assert!(r_not_found.starts_with("R not found on PATH;"));
        assert!(r_not_found.contains("limited to base R"));
        assert!(r_not_found.contains("raven packages update"));
        // No `raven check:` prefix — the caller adds it (footer notes don't).
        assert!(!r_not_found.starts_with("raven check:"));

        let init_failed = degraded_env_note(&S::InitFailed("xyz".into()), false).expect("note");
        assert!(
            init_failed.starts_with("R found but its package library failed to initialize (xyz);")
        );
        assert!(init_failed.contains("raven packages update"));

        let no_lib = degraded_env_note(&S::NoLibraryPaths, false).expect("note");
        assert!(no_lib.starts_with("R found but no library paths were discovered;"));
        assert!(no_lib.contains("raven packages update"));
    }

    fn run_with_cwd_blocking(args: CheckArgs, cwd: &Path) -> i32 {
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(run_with_cwd(args, cwd, WorkspaceTrust::Trusted))
    }

    fn base_args(workspace: &Path) -> CheckArgs {
        CheckArgs {
            paths: Vec::new(),
            workspace: Some(workspace.to_path_buf()),
            config_path: None,
            no_config: true,
            format: OutputFormat::Json,
            max_severity: SeverityLevel::Info,
            quiet: true,
            color: ColorChoice::Never,
            report_uninstalled: false,
        }
    }

    /// A `--workspace` that doesn't exist or is a file would scan as an empty
    /// workspace and pass a CI gate with "0 issues"; it is an operator error.
    #[test]
    fn workspace_that_is_not_a_directory_is_an_operator_error() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("script.R");
        fs::write(&file, "x <- 1\n").unwrap();
        for workspace in [dir.path().join("missing"), file] {
            assert_eq!(
                run_with_cwd_blocking(base_args(&workspace), dir.path()),
                EXIT_OPERATOR_ERROR,
                "{}",
                workspace.display()
            );
        }
    }

    fn model_diagnostic_args(workspace: &Path, settings: &str) -> CheckArgs {
        fs::write(
            workspace.join("raven.toml"),
            format!("[diagnostics]\n{settings}"),
        )
        .unwrap();
        let mut args = base_args(workspace);
        args.no_config = false;
        args
    }

    /// The pre-read gate must not swallow I/O errors when the GLOBAL switch is
    /// off. `diagnostics.enabled = false` suppresses findings; an unreadable
    /// path the operator explicitly named is still exit 2 (docs/cli.md).
    ///
    /// The target is an `.Rmd` so it takes the phase-3 disk-fallback path where
    /// the gate lives — the R-only workspace scan does not index it.
    #[cfg(unix)]
    #[test]
    fn unreadable_target_is_still_an_operator_error_when_diagnostics_are_off() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("unreadable.Rmd");
        fs::write(&path, "```{r}\nx <- 1\n```\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
        // Running as root defeats the permission bits entirely; skip rather
        // than assert something the environment cannot produce.
        if fs::read(&path).is_ok() {
            return;
        }

        let mut args = model_diagnostic_args(tmp.path(), "enabled = false\n");
        args.paths = vec![path.clone()];
        let code = run_blocking(args);

        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            code, 2,
            "an unreadable explicit target must stay an operator error even with diagnostics off"
        );
    }

    /// The complement, and the reason the gate exists: a default-off `.stan`
    /// target must produce nothing at all — not a finding, and not exit 2 from
    /// a path the user switched off.
    #[cfg(unix)]
    #[test]
    fn unreadable_default_off_stan_target_is_not_an_operator_error() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("unreadable.stan");
        fs::write(&path, "model { target += ; }\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::read(&path).is_ok() {
            return;
        }

        let mut args = base_args(tmp.path());
        args.paths = vec![path.clone()];
        let code = run_blocking(args);

        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            code, 0,
            "a switched-off model target must not fail the run on a property of a file \
             whose diagnostics the user disabled"
        );
    }

    #[test]
    fn parse_report_uninstalled_flag() {
        let args = parse_args(["--report-uninstalled".to_string()].into_iter()).unwrap();
        assert!(args.report_uninstalled);

        let default = parse_args(std::iter::empty()).unwrap();
        assert!(!default.report_uninstalled);
    }

    fn nse_diag(callee: &str, formal: Option<&str>) -> (PathBuf, Diagnostic) {
        // The hint rides `data` only — the message is clean (production no longer
        // appends an inline suffix), exactly as the footer builder reads it.
        let hint = crate::diagnostic_code::NseHint {
            callee: callee.to_string(),
            dir: callee.to_string(),
            formal: formal.map(str::to_string),
        };
        (
            PathBuf::from("main.R"),
            Diagnostic {
                message: format!("{callee}_arg is not defined"),
                code: Some(tower_lsp::lsp_types::NumberOrString::String(
                    crate::diagnostic_code::UNDEFINED_VARIABLE.to_string(),
                )),
                data: crate::diagnostic_code::undefined_variable_data(false, Some(&hint)),
                ..Default::default()
            },
        )
    }

    fn plain_undefined_diag() -> (PathBuf, Diagnostic) {
        (
            PathBuf::from("main.R"),
            Diagnostic {
                message: "z is not defined".into(),
                code: Some(tower_lsp::lsp_types::NumberOrString::String(
                    crate::diagnostic_code::UNDEFINED_VARIABLE.to_string(),
                )),
                ..Default::default()
            },
        )
    }

    #[test]
    fn nse_footer_is_none_without_any_hint() {
        assert!(super::format_nse_hint_footer(&[]).is_none());
        assert!(super::format_nse_hint_footer(&[plain_undefined_diag()]).is_none());
    }

    #[test]
    fn nse_footer_dedups_suggestions_but_counts_every_finding() {
        // Three findings: two on `aes(x = ...)` (one suggestion) and one
        // positional `facet_wrap(...)`. The count reflects all three findings;
        // the suggestions deduplicate to two, sorted deterministically.
        let diags = vec![
            nse_diag("aes", Some("x")),
            nse_diag("aes", Some("x")),
            nse_diag("facet_wrap", None),
            plain_undefined_diag(),
        ];
        let footer = super::format_nse_hint_footer(&diags).expect("footer present");

        assert!(
            footer.contains(
                "3 undefined-variable findings above sit inside calls to package functions whose source raven can't see"
            ),
            "count + plural lead clause: {footer}"
        );
        // The coverage-gap note explains why only some package calls are flagged.
        assert!(
            footer.contains("recognizes NSE in many common packages")
                && footer.contains("but not all"),
            "footer acknowledges built-in NSE coverage and its gaps: {footer}"
        );
        // Reframed: universal escape hatches first, NSE as one possibility.
        assert!(
            footer.contains("# raven: ignore")
                && footer.contains("# nolint")
                && footer.contains("# raven: expect"),
            "footer offers the universal suppression directives: {footer}"
        );
        assert!(
            footer.contains("non-standard evaluation (NSE)"),
            "footer names the R-specific NSE cause: {footer}"
        );
        // The deduplicated, copy-pasteable directives — exactly one `aes` line.
        assert_eq!(
            footer.matches("# raven: nse aes(x)").count(),
            1,
            "aes suggestion appears once despite two findings: {footer}"
        );
        assert!(
            footer.contains("# raven: func facet_wrap(<formals>)")
                && footer.contains("# raven: nse facet_wrap(<nse-formals>)"),
            "positional suggestion present (two directives, separate lines): {footer}"
        );
        // Named form first, positional (two-directive) form last.
        assert!(
            footer.find("# raven: nse aes(x)").unwrap()
                < footer.find("# raven: func facet_wrap").unwrap(),
            "named suggestion sorts before positional: {footer}"
        );
        // The positional case is explained (why it needs two directives).
        assert!(
            footer.contains("needs the function's parameter list"),
            "footer explains the positional two-directive form: {footer}"
        );
        // Both docs URLs are present (directives + handling false positives).
        assert!(
            footer.contains("https://github.com/jbearak/raven/blob/main/docs/directives.md")
                && footer
                    .contains("https://github.com/jbearak/raven/blob/main/docs/diagnostics.md"),
            "docs URLs present: {footer}"
        );
    }

    /// The footer is a block Raven composes, so its own line breaks stay, but
    /// a callee or formal from the repository is escaped field by field: a
    /// `\n` in it must not start a line (a `::error` workflow command).
    #[test]
    fn nse_footer_escapes_repository_callee_and_formal() {
        let footer = super::format_nse_hint_footer(&[
            nse_diag("evil\n::error::callee\u{1b}[2J", None),
            nse_diag("g", Some("x\n::error::formal")),
        ])
        .expect("footer present");
        assert!(
            !footer.lines().any(|line| line.starts_with("::")) && !footer.contains('\u{1b}'),
            "{}",
            footer.escape_debug()
        );
        assert!(
            footer.contains(
                "# raven: func evil\\u{a}::error::callee\\u{1b}[2J(<formals>)\n  \
                 # raven: nse evil\\u{a}::error::callee\\u{1b}[2J(<nse-formals>)"
            ),
            "{}",
            footer.escape_debug()
        );
        assert!(
            footer.contains("# raven: nse g(x\\u{a}::error::formal)"),
            "{}",
            footer.escape_debug()
        );
    }

    /// Package names from `library()` calls are escaped in the
    /// missing-export warning, which is part of the same block.
    #[test]
    fn missing_export_warning_escapes_package_names() {
        let warning = super::format_missing_export_metadata_warning(
            &["ok".to_string(), "bad\n::error::pkg\u{9b}".to_string()],
            crate::package_library::ShippedDbLoad::Absent,
        );
        assert!(
            !warning.lines().any(|line| line.starts_with("::")) && !warning.contains('\u{9b}'),
            "{}",
            warning.escape_debug()
        );
        assert!(
            warning.contains("bad\\u{a}::error::pkg\\u{9b}, ok"),
            "{}",
            warning.escape_debug()
        );
    }

    #[test]
    fn nse_footer_uses_singular_lead_clause_for_one_finding() {
        let footer =
            super::format_nse_hint_footer(&[nse_diag("aes", Some("x"))]).expect("footer present");
        assert!(
            footer.contains(
                "1 undefined-variable finding above sits inside a call to a package function whose source raven can't see"
            ),
            "singular lead clause: {footer}"
        );
        // No positional suggestion here, so the two-directive explanation is omitted.
        assert!(
            !footer.contains("needs the function's parameter list"),
            "named-only footer omits the positional explanation: {footer}"
        );
    }

    #[test]
    fn footer_goes_to_stdout_for_text_format() {
        // Text output is human-readable and shares the terminal/CI stream with
        // the diagnostics, so the context-note footer must ride the SAME stream
        // (stdout) — otherwise a merged consumer (GitHub Actions, `2>&1`)
        // interleaves it with the findings it annotates.
        assert_eq!(
            super::footer_stream(OutputFormat::Text),
            super::FooterStream::Stdout
        );
    }

    #[test]
    fn footer_goes_to_stderr_for_machine_formats() {
        // json/sarif reserve stdout for the machine document, so the footer
        // stays on stderr where it cannot corrupt the parsed output.
        for fmt in [OutputFormat::Json, OutputFormat::Sarif] {
            assert_eq!(super::footer_stream(fmt), super::FooterStream::Stderr);
        }
    }

    #[test]
    fn index_limit_note_reports_files_that_did_not_fit() {
        let mut state = crate::state::WorldState::new();
        let scan = crate::state::WorkspaceScanReport {
            discovered: (0..6).map(|i| format!("/ws/{i}.R").into()).collect(),
            unprocessed: vec!["/ws/0.R".into()],
            ..Default::default()
        };
        state.cross_file_config.cache_workspace_index_max_entries = 5;
        assert!(super::format_index_limit_note(&state, &scan).is_none());

        state.cross_file_config.cache_workspace_index_max_entries = 3;
        let note = super::format_index_limit_note(&state, &scan).unwrap();
        assert!(note.contains("has 5 files"), "{note}");
        assert!(note.contains("workspaceIndexMaxEntries = 3"), "{note}");
        assert!(note.contains("of the other 2 are"), "{note}");
    }

    #[test]
    fn traversal_budget_note_none_when_no_truncation() {
        let state = crate::state::WorldState::new();
        assert!(super::format_traversal_budget_note(&state).is_none());
    }

    #[test]
    fn traversal_budget_note_reports_cyclic_scope_truncation_from_snapshot() {
        let state = crate::state::WorldState::new();
        let snapshot = state.cross_file_graph.extract_subgraph(&Default::default());
        snapshot.clone().record_scope_frame_truncation();
        let note = super::format_traversal_budget_note(&state).unwrap();
        assert!(note.contains("cyclic source()"));
        assert!(note.contains("Some diagnostics were skipped"));
        assert!(note.contains("per file analysis"));
        assert!(note.contains("work budget"));
        assert!(!note.contains("maxChainDepth"));
    }

    #[test]
    fn traversal_budget_note_fires_on_visited_truncation() {
        use crate::cross_file::types::{CrossFileMetadata, ForwardSource};
        use url::Url;

        let mut state = crate::state::WorldState::new();
        state.cross_file_config.max_transitive_dependents_visited = 1;
        let root = Url::parse("file:///p").unwrap();
        let a = Url::parse("file:///p/a.R").unwrap();
        let meta = CrossFileMetadata {
            sources: vec![ForwardSource {
                path: "b.R".to_string(),
                line: 1,
                column: 0,
                ..Default::default()
            }],
            ..Default::default()
        };
        state
            .cross_file_graph
            .update_file(&a, &meta, Some(&root), |_| None);
        // A budget of 1 with an a -> b edge truncates the neighborhood walk.
        let _ = state.cross_file_graph.collect_neighborhood(&a, 64, 1);

        let note = super::format_traversal_budget_note(&state)
            .expect("a truncated traversal must produce a note");
        assert!(note.contains("maxTransitiveDependentsVisited = 1"));
        assert!(note.contains("may be false"));
    }

    #[test]
    fn formats_missing_metadata_warning_for_absent_tier3() {
        use crate::package_library::ShippedDbLoad;
        let msg = super::format_missing_export_metadata_warning(
            &["foo".into(), "bar".into()],
            ShippedDbLoad::Absent,
        );
        // Names are sorted, so order is deterministic.
        assert!(msg.contains("couldn't load exported symbols for bar, foo"));
        assert!(msg.contains("install these packages in your R library"));
        // Absent steers to `update` (then `freeze`) as the CI fallback.
        assert!(msg.contains("run `raven packages update` before `raven check`"));
        assert!(msg.contains("raven packages freeze"));
        assert!(!msg.contains("Tier"));
    }

    #[test]
    fn formats_missing_metadata_warning_absent_tier3_singular() {
        use crate::package_library::ShippedDbLoad;
        let msg =
            super::format_missing_export_metadata_warning(&["foo".into()], ShippedDbLoad::Absent);
        assert!(msg.contains("couldn't load exported symbols for foo"));
        assert!(msg.contains("install this package in your R library"));
        assert!(msg.contains("where it's installed"));
        assert!(!msg.contains("Tier"));
    }

    #[test]
    fn formats_missing_metadata_warning_for_present_tier3_miss() {
        use crate::package_library::ShippedDbLoad;
        let msg =
            super::format_missing_export_metadata_warning(&["foo".into()], ShippedDbLoad::Loaded);
        assert!(msg.contains("couldn't load exported symbols for foo"));
        // Singular wording for a single package.
        assert!(msg.contains("install this package in your R library"));
        assert!(msg.contains("Raven's package symbol database doesn't provide it"));
        assert!(msg.contains("raven packages freeze"));
        assert!(!msg.contains("Tier"));
    }

    #[test]
    fn formats_missing_metadata_warning_for_failed_tier3() {
        use crate::package_library::ShippedDbLoad;
        let msg =
            super::format_missing_export_metadata_warning(&["foo".into()], ShippedDbLoad::Failed);
        assert!(msg.contains("couldn't load exported symbols for foo"));
        // A present-but-unusable DB: explain that, and steer toward re-downloading
        // a good copy rather than freezing project metadata.
        assert!(msg.contains("present but failed to load"));
        assert!(msg.contains("Run `raven packages update` to re-download"));
        assert!(
            !msg.contains("raven packages freeze"),
            "freeze is wrong advice when the DB merely failed to load: {msg}"
        );
        // Self-contained: must not cross-reference the separately-emitted load
        // note by position. The load note and this footer can land on different
        // streams a CI consumer reorders, so "see the load note above" can't be
        // relied on; the load-note detail rides the same footer instead.
        // (The shared head's "Undefined variable warnings above" is fine — those
        // diagnostics share this footer's stream for `text`.)
        assert!(
            !msg.contains("load note above") && !msg.contains("see the load note"),
            "warning must not reference the load note by position: {msg}"
        );
    }

    #[test]
    fn missing_metadata_gate_respects_packages_disabled() {
        let mut state = crate::state::WorldState::new();
        state.cross_file_config.packages_enabled = false;
        let diags = vec![(
            PathBuf::from("main.R"),
            Diagnostic {
                message: "missing_fun is not defined".into(),
                code: Some(tower_lsp::lsp_types::NumberOrString::String(
                    crate::diagnostic_code::UNDEFINED_VARIABLE.to_string(),
                )),
                ..Default::default()
            },
        )];

        assert!(!super::should_check_missing_export_metadata(&state, &diags));
    }

    #[test]
    fn missing_metadata_gate_ignores_defined_later_diagnostics() {
        let mut state = crate::state::WorldState::new();
        state.cross_file_config.packages_enabled = true;
        let defined_later = vec![(
            PathBuf::from("main.R"),
            Diagnostic {
                message: "x is used before it is defined (defined on line 3)".into(),
                code: Some(tower_lsp::lsp_types::NumberOrString::String(
                    crate::diagnostic_code::UNDEFINED_VARIABLE.to_string(),
                )),
                // Emitters tag the position variants here; the gate keys on it.
                data: crate::diagnostic_code::undefined_variable_data(true, None),
                ..Default::default()
            },
        )];
        assert!(!super::should_check_missing_export_metadata(
            &state,
            &defined_later
        ));

        // The other position/ordering variant: a symbol defined in a sourced
        // file but used before the source() call. It carries the same
        // undefined-variable code and position-variant tag, and is not
        // package-metadata-sensitive either.
        let sourced_later = vec![(
            PathBuf::from("main.R"),
            Diagnostic {
                message: "'j' is used before it's available (sourced on line 5)".into(),
                code: Some(tower_lsp::lsp_types::NumberOrString::String(
                    crate::diagnostic_code::UNDEFINED_VARIABLE.to_string(),
                )),
                data: crate::diagnostic_code::undefined_variable_data(true, None),
                ..Default::default()
            },
        )];
        assert!(!super::should_check_missing_export_metadata(
            &state,
            &sourced_later
        ));

        let package_sensitive = vec![(
            PathBuf::from("main.R"),
            Diagnostic {
                message: "mutate is not defined".into(),
                code: Some(tower_lsp::lsp_types::NumberOrString::String(
                    crate::diagnostic_code::UNDEFINED_VARIABLE.to_string(),
                )),
                ..Default::default()
            },
        )];
        assert!(super::should_check_missing_export_metadata(
            &state,
            &package_sensitive
        ));
    }

    #[test]
    fn missing_metadata_gate_handles_backtick_name_containing_position_variant_text() {
        // A pathological but valid R non-syntactic name whose text embeds the
        // position-variant prose AND its parentheticals, e.g.
        // `is used before it is defined (defined on line 3)`. Its PLAIN
        // (genuinely-undefined) message would then read
        // "`is used before it is defined (defined on line 3)` is not defined".
        // A message-substring gate would misclassify it as a position variant
        // and skip the package-metadata check. Because the gate now keys on the
        // structured `data` tag (absent here — this is a genuine miss), the
        // symbol name cannot spoof it: this is correctly package-sensitive.
        let mut state = crate::state::WorldState::new();
        state.cross_file_config.packages_enabled = true;
        let plain_backtick = vec![(
            PathBuf::from("main.R"),
            Diagnostic {
                message: "`is used before it is defined (defined on line 3)` is not defined".into(),
                code: Some(tower_lsp::lsp_types::NumberOrString::String(
                    crate::diagnostic_code::UNDEFINED_VARIABLE.to_string(),
                )),
                // No position-variant tag → a genuine miss, package-sensitive.
                data: None,
                ..Default::default()
            },
        )];
        assert!(super::should_check_missing_export_metadata(
            &state,
            &plain_backtick
        ));
    }

    #[test]
    fn parse_defaults() {
        let args = parse_args(Vec::<String>::new().into_iter()).unwrap();
        assert!(args.paths.is_empty());
        assert_eq!(args.workspace, None);
        assert_eq!(args.format, OutputFormat::Text);
        assert_eq!(args.max_severity, SeverityLevel::Info);
        assert!(!args.no_config);
        assert_eq!(args.color, ColorChoice::Auto);
    }

    #[test]
    fn parse_color_and_no_color_alias() {
        let always = parse_args(["--color", "always"].iter().map(|s| s.to_string())).unwrap();
        assert_eq!(always.color, ColorChoice::Always);
        let never = parse_args(["--no-color"].iter().map(|s| s.to_string())).unwrap();
        assert_eq!(never.color, ColorChoice::Never);
        // Last-one-wins on conflict: `--no-color --color always` ⇒ always.
        let conflict = parse_args(
            ["--no-color", "--color", "always"]
                .iter()
                .map(|s| s.to_string()),
        )
        .unwrap();
        assert_eq!(conflict.color, ColorChoice::Always);
        // A bad --color value is a usage error.
        assert!(parse_args(["--color", "sometimes"].iter().map(|s| s.to_string())).is_err());
    }

    #[test]
    fn parse_workspace_and_paths() {
        let args = parse_args(
            ["--workspace", "/tmp/ws", "R/foo.R", "R/bar.R"]
                .iter()
                .map(|s| s.to_string()),
        )
        .unwrap();
        assert_eq!(args.workspace, Some(PathBuf::from("/tmp/ws")));
        assert_eq!(
            args.paths,
            vec![PathBuf::from("R/foo.R"), PathBuf::from("R/bar.R")]
        );
    }

    #[test]
    fn parse_format_and_severity() {
        let args = parse_args(
            ["--format", "sarif", "--max-severity", "error"]
                .iter()
                .map(|s| s.to_string()),
        )
        .unwrap();
        assert_eq!(args.format, OutputFormat::Sarif);
        assert_eq!(args.max_severity, SeverityLevel::Error);
    }

    #[test]
    fn parse_help_and_unknown_flag() {
        assert_eq!(
            parse_args(["--help"].iter().map(|s| s.to_string())).unwrap_err(),
            "HELP"
        );
        assert!(parse_args(["--bogus"].iter().map(|s| s.to_string())).is_err());
    }

    #[test]
    fn resolve_project_config_honors_explicit_lintr() {
        let tmp = TempDir::new().unwrap();
        let lintr = tmp.path().join(".lintr");
        fs::write(
            &lintr,
            "linters: linters_with_defaults(line_length_linter(120))\n",
        )
        .unwrap();

        let (settings, path) =
            resolve_project_config(false, Some(&lintr), tmp.path(), tmp.path()).unwrap();

        assert_eq!(path.as_deref(), Some(lintr.as_path()));
        assert_eq!(
            settings.unwrap()["linting"]["lineLength"],
            serde_json::json!(120)
        );
    }

    #[test]
    fn resolve_project_config_relative_explicit_lintr_loads_from_workspace() {
        let tmp = TempDir::new().unwrap();
        let config_dir = tmp.path().join("config");
        fs::create_dir(&config_dir).unwrap();
        fs::write(
            config_dir.join(".lintr"),
            "linters: linters_with_defaults(line_length_linter(120))\n",
        )
        .unwrap();

        let (settings, path) = resolve_project_config(
            false,
            Some(Path::new("config/.lintr")),
            tmp.path(),
            tmp.path(),
        )
        .unwrap();

        assert_eq!(path.as_deref(), Some(config_dir.join(".lintr").as_path()));
        assert_eq!(
            settings.unwrap()["linting"]["lineLength"],
            serde_json::json!(120)
        );
    }

    #[test]
    fn resolve_project_config_relative_explicit_lintr_loads_from_invocation_cwd() {
        let invocation = TempDir::new().unwrap();
        let workspace = TempDir::new().unwrap();
        let config_dir = invocation.path().join("config");
        fs::create_dir(&config_dir).unwrap();
        fs::write(
            config_dir.join(".lintr"),
            "linters: linters_with_defaults(line_length_linter(120))\n",
        )
        .unwrap();

        let (settings, path) = resolve_project_config_with_options(
            false,
            Some(Path::new("config/.lintr")),
            workspace.path(),
            invocation.path(),
            &crate::config_file::DiscoveryOptions::default(),
        )
        .unwrap();

        assert_eq!(path.as_deref(), Some(config_dir.join(".lintr").as_path()));
        assert_eq!(
            settings.unwrap()["linting"]["lineLength"],
            serde_json::json!(120)
        );
    }

    #[test]
    fn resolve_project_config_ignores_literal_home_lintr_by_default() {
        let home = TempDir::new().unwrap();
        let workspace = home.path().join("project");
        fs::create_dir(&workspace).unwrap();
        fs::write(
            home.path().join(".lintr"),
            "linters: linters_with_defaults(line_length_linter(120))\n",
        )
        .unwrap();
        let discovery_options =
            crate::config_file::DiscoveryOptions::default().with_home_dir(home.path());

        let (settings, path) = resolve_project_config_with_options(
            false,
            None,
            &workspace,
            &workspace,
            &discovery_options,
        )
        .unwrap();

        assert!(
            settings.is_none(),
            "CLI auto-discovery should ignore literal home .lintr by default"
        );
        assert!(path.is_none());
    }

    #[test]
    fn end_to_end_explicit_lintr_finds_line_length_violation() {
        let tmp = TempDir::new().unwrap();
        fs::write(
            tmp.path().join(".lintr"),
            "linters: linters_with_defaults(line_length_linter(20))\n",
        )
        .unwrap();
        fs::write(
            tmp.path().join("over.R"),
            "x <- \"this line is intentionally way more than twenty characters wide\"\n",
        )
        .unwrap();

        let mut args = base_args(tmp.path());
        args.no_config = false;
        args.config_path = Some(tmp.path().join(".lintr"));
        args.paths = vec![tmp.path().join("over.R")];
        args.max_severity = SeverityLevel::Off;

        assert_eq!(run_blocking(args), EXIT_LINT_FAILED);
    }

    #[test]
    fn end_to_end_relative_explicit_lintr_uses_invocation_cwd_not_workspace() {
        let invocation = TempDir::new().unwrap();
        let workspace = TempDir::new().unwrap();
        let config_dir = invocation.path().join("config");
        fs::create_dir(&config_dir).unwrap();
        fs::write(
            config_dir.join(".lintr"),
            "linters: linters_with_defaults(line_length_linter(20))\n",
        )
        .unwrap();
        let target = workspace.path().join("over.R");
        fs::write(
            &target,
            "x <- \"this line is intentionally way more than twenty characters wide\"\n",
        )
        .unwrap();

        let mut args = base_args(workspace.path());
        args.no_config = false;
        args.config_path = Some(PathBuf::from("config/.lintr"));
        args.paths = vec![target];
        args.max_severity = SeverityLevel::Off;

        assert_eq!(
            run_with_cwd_blocking(args, invocation.path()),
            EXIT_LINT_FAILED
        );
    }

    #[test]
    fn collect_targets_empty_walks_workspace() {
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join("a.R"), "x <- 1\n").unwrap();
        fs::create_dir(tmp.path().join("R")).unwrap();
        fs::write(tmp.path().join("R/b.r"), "y <- 2\n").unwrap();
        fs::write(tmp.path().join("notes.Rmd"), "prose\n").unwrap();
        fs::create_dir(tmp.path().join(".git")).unwrap();
        fs::write(tmp.path().join(".git/c.R"), "z <- 3\n").unwrap();

        let mut operator_error = false;
        let targets = collect_report_targets(&[], tmp.path(), &mut operator_error);
        // Two .R/.r files + the .Rmd (its R chunks are diagnosed, #343); .git
        // skipped.
        assert_eq!(targets.len(), 3, "got {targets:?}");
        assert!(targets.iter().all(|p| is_r_file(p) || is_chunk_file(p)));
        assert!(targets.iter().any(|p| is_chunk_file(p)));
        assert!(!operator_error);
    }

    #[test]
    fn collect_targets_empty_skips_project_excluded_files() {
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join("included.R"), "x <- 1\n").unwrap();
        fs::create_dir(tmp.path().join("generated")).unwrap();
        fs::write(tmp.path().join("generated/ignored.R"), "y <- 1\n").unwrap();
        let exclusions = crate::config_file::compile_workspace_exclusions(
            &serde_json::json!({ "workspace": { "exclude": ["generated/**"] } }),
            vec![tmp.path().to_path_buf()],
        );

        let mut operator_error = false;
        let targets = collect_report_targets_with_exclusions(
            &[],
            tmp.path(),
            &exclusions,
            &mut operator_error,
            None,
        );

        assert_eq!(targets.len(), 1, "got {targets:?}");
        assert!(targets[0].ends_with("included.R"), "got {targets:?}");
        assert!(!operator_error);
    }

    #[test]
    fn package_data_excluded_r_script_does_not_seed_dataset_scope() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        fs::write(root.join("DESCRIPTION"), "Package: pkg\n").unwrap();
        fs::write(
            root.join("raven.toml"),
            "[workspace]\nexclude = [\"data/**\"]\n[packages]\nenabled = false\n",
        )
        .unwrap();
        fs::create_dir(root.join("R")).unwrap();
        fs::create_dir(root.join("data")).unwrap();
        fs::write(
            root.join("data").join("excluded.R"),
            "excluded_dataset <- 1\n",
        )
        .unwrap();
        let target = root.join("R").join("use.R");
        fs::write(&target, "f <- function() excluded_dataset\n").unwrap();

        let mut args = base_args(root);
        args.no_config = false;
        args.paths = vec![target];
        let diags = collect_diagnostics_blocking(&args);

        assert!(
            has_undefined(&diags, "excluded_dataset"),
            "excluded data/*.R symbol must remain undefined; got {diags:?}"
        );
    }

    #[test]
    fn package_data_raw_excluded_script_does_not_seed_sysdata_scope() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        fs::write(root.join("DESCRIPTION"), "Package: pkg\n").unwrap();
        fs::write(
            root.join("raven.toml"),
            "[workspace]\nexclude = [\"data-raw/**\"]\n[packages]\nenabled = false\n",
        )
        .unwrap();
        fs::create_dir(root.join("R")).unwrap();
        fs::create_dir(root.join("data-raw")).unwrap();
        fs::write(
            root.join("data-raw").join("generate.R"),
            "usethis::use_data(excluded_sysdata, internal = TRUE)\n",
        )
        .unwrap();
        let target = root.join("R").join("use.R");
        fs::write(&target, "f <- function() excluded_sysdata\n").unwrap();

        let mut args = base_args(root);
        args.no_config = false;
        args.paths = vec![target];
        let diags = collect_diagnostics_blocking(&args);

        assert!(
            has_undefined(&diags, "excluded_sysdata"),
            "excluded data-raw/*.R sysdata symbol must remain undefined; got {diags:?}"
        );
    }

    #[test]
    fn walk_includes_rmd_rmarkdown_and_qmd() {
        // The empty-PATHS workspace walk collects chunk-bearing documents
        // alongside R sources, including mixed-case extensions
        // (is_chunk_file matches `.rmd`/`.rmarkdown`/`.qmd`
        // case-insensitively).
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join("a.R"), "x <- 1\n").unwrap();
        fs::write(tmp.path().join("report.Rmd"), "prose\n").unwrap();
        fs::write(tmp.path().join("notebook.Rmarkdown"), "prose\n").unwrap();
        fs::write(tmp.path().join(".Rmarkdown"), "prose\n").unwrap();
        fs::write(tmp.path().join("paper.qmd"), "prose\n").unwrap();
        fs::write(tmp.path().join("UPPER.RMD"), "prose\n").unwrap();
        fs::write(tmp.path().join("UPPER.RMARKDOWN"), "prose\n").unwrap();
        fs::write(tmp.path().join("UPPER.QMD"), "prose\n").unwrap();

        let mut operator_error = false;
        let targets = collect_report_targets(&[], tmp.path(), &mut operator_error);
        assert_eq!(targets.len(), 8, "got {targets:?}");
        let chunk_count = targets.iter().filter(|p| is_chunk_file(p)).count();
        assert_eq!(
            chunk_count, 7,
            "all seven chunk files collected; got {targets:?}"
        );
        assert!(!operator_error);
    }

    #[test]
    fn directory_walk_rmarkdown_chunk_syntax_error_exits_failed() {
        let tmp = TempDir::new().unwrap();
        let rmarkdown = tmp.path().join("report.Rmarkdown");
        fs::write(&rmarkdown, "# Title\n```{r}\nf <- function( {\n```\n").unwrap();

        let mut args = base_args(tmp.path());
        args.paths = vec![tmp.path().to_path_buf()];
        assert_eq!(run_blocking(args.clone()), EXIT_LINT_FAILED);

        let diags = collect_diagnostics_blocking(&args);
        let canonical_rmarkdown = std::fs::canonicalize(&rmarkdown).unwrap();
        assert!(
            diags.iter().any(|(path, d)| path == &canonical_rmarkdown
                && d.range.start.line == 2
                && d.severity == Some(tower_lsp::lsp_types::DiagnosticSeverity::ERROR)),
            "directory walk must analyze .Rmarkdown chunks at document coordinates; got {diags:?}"
        );
    }

    #[test]
    fn collect_targets_explicit_chunk_file_included() {
        let tmp = TempDir::new().unwrap();
        let rmd = tmp.path().join("report.Rmd");
        fs::write(&rmd, "prose\n").unwrap();
        let mut operator_error = false;
        let targets =
            collect_report_targets(std::slice::from_ref(&rmd), tmp.path(), &mut operator_error);
        // Targets are canonicalized so they match the canonical workspace root.
        assert_eq!(targets, vec![std::fs::canonicalize(&rmd).unwrap()]);
        assert!(!operator_error);
    }

    #[test]
    fn explicit_file_target_bypasses_project_exclusion() {
        let tmp = TempDir::new().unwrap();
        fs::write(
            tmp.path().join("raven.toml"),
            "[workspace]\nexclude = [\"generated/**\"]\n",
        )
        .unwrap();
        fs::create_dir(tmp.path().join("generated")).unwrap();
        let target = tmp.path().join("generated/explicit.R");
        fs::write(&target, "definitely_missing_symbol_559\n").unwrap();
        let canonical_target = std::fs::canonicalize(&target).unwrap();

        let mut args = base_args(tmp.path());
        args.no_config = false;
        args.paths = vec![target.clone()];

        let diags = collect_diagnostics_blocking(&args);
        assert!(
            diags.iter().any(|(path, diag)| path == &canonical_target
                && diag
                    .message
                    .contains("definitely_missing_symbol_559 is not defined")),
            "explicit excluded file must still be diagnosed; got {diags:?}"
        );
    }

    #[test]
    fn indentation_advice_requires_cli_producer_config() {
        let tmp = TempDir::new().unwrap();
        let target = tmp.path().join("main.R");
        fs::write(&target, "result <- foo() +\n          bar()\n").unwrap();

        let linting = r#"
[linting]
enabled = true
indentationUnit = 2
indentationSeverity = "information"
infixContinuationStyle = "indented"
"#;
        fs::write(
            tmp.path().join("raven.toml"),
            format!(
                "{linting}\n[indentation]\nenabled = true\ninfixContinuationStyle = \"aligned\"\n"
            ),
        )
        .unwrap();

        let mut args = base_args(tmp.path());
        args.no_config = false;
        args.paths = vec![target];
        let with_policy = collect_diagnostics_blocking(&args);
        let with_policy_message = with_policy
            .iter()
            .find(|(_, diagnostic)| {
                diagnostic.code
                    == Some(tower_lsp::lsp_types::NumberOrString::String(
                        crate::linting::rule_ids::INDENTATION.to_string(),
                    ))
            })
            .map(|(_, diagnostic)| diagnostic.message.as_str())
            .expect("configured indentation violation must be reported");
        assert!(
            with_policy_message.contains(
                "Column 10 matches `raven.indentation.infixContinuationStyle = \"aligned\"`"
            ),
            "explicit CLI producer policy must add advice: {with_policy_message}"
        );

        fs::write(tmp.path().join("raven.toml"), linting).unwrap();
        let without_policy = collect_diagnostics_blocking(&args);
        let without_policy_message = without_policy
            .iter()
            .find(|(_, diagnostic)| {
                diagnostic.code
                    == Some(tower_lsp::lsp_types::NumberOrString::String(
                        crate::linting::rule_ids::INDENTATION.to_string(),
                    ))
            })
            .map(|(_, diagnostic)| diagnostic.message.as_str())
            .expect("configured indentation violation must still be reported");
        assert_eq!(
            without_policy_message,
            "Indentation should be 2 spaces, not 10."
        );
    }

    #[test]
    fn collect_targets_nonexistent_flags_operator_error() {
        let tmp = TempDir::new().unwrap();
        let mut operator_error = false;
        let targets = collect_report_targets(
            &[PathBuf::from("no_such_file.R")],
            tmp.path(),
            &mut operator_error,
        );
        assert!(targets.is_empty());
        assert!(operator_error);
    }

    #[test]
    fn nonexistent_path_exits_operator_error() {
        let tmp = TempDir::new().unwrap();
        let mut args = base_args(tmp.path());
        args.paths = vec![tmp.path().join("missing.R")];
        assert_eq!(run_blocking(args), EXIT_OPERATOR_ERROR);
    }

    #[test]
    fn explicit_file_resolves_cross_file_scope() {
        // Regression: an explicitly-passed file must canonicalize so its URI
        // matches the canonical dependency-graph keys. Otherwise `add_one`
        // (defined in a sourced sibling) would be flagged undefined and the
        // sourced path would read as "outside workspace".
        let tmp = TempDir::new().unwrap();
        fs::create_dir(tmp.path().join("R")).unwrap();
        fs::write(
            tmp.path().join("R/helpers.R"),
            "add_one <- function(x) x + 1\n",
        )
        .unwrap();
        fs::write(
            tmp.path().join("R/main.R"),
            "source(\"helpers.R\")\nresult <- add_one(41)\n",
        )
        .unwrap();
        let mut args = base_args(tmp.path());
        args.paths = vec![tmp.path().join("R/main.R")];
        // A clean cross-file reference must not trip any diagnostic.
        assert_eq!(run_blocking(args), EXIT_OK);
    }
    #[test]
    fn namespace_only_package_root_does_not_get_package_internal_scope() {
        // Single-signal `Auto` activation (commit ecb8c19a; r-package-mode
        // architecture spec §6.1) requires a workspace-root DESCRIPTION with a
        // non-empty `Package:` field — R's own definition of a package.
        // NAMESPACE / R/ presence is NOT an activation heuristic (a NAMESPACE
        // without `Package:` is meaningless to R itself, and broadening
        // activation biases toward wrongly suppressing real diagnostics in
        // non-packages). So a NAMESPACE-only root runs in SCRIPT mode: R/*.R
        // files do not share a package-internal scope, and a sibling helper
        // referenced without an explicit source()/import reads as undefined —
        // exactly the Phase 5 behavior §6.1/§11.1 prescribes.
        let tmp = TempDir::new().unwrap();
        fs::create_dir(tmp.path().join("R")).unwrap();
        fs::write(tmp.path().join("NAMESPACE"), "export(helper_fn)\n").unwrap();
        fs::write(
            tmp.path().join("R/helper.R"),
            "helper_fn <- function(x) x + 1\n",
        )
        .unwrap();
        fs::write(tmp.path().join("R/main.R"), "result <- helper_fn(41)\n").unwrap();

        let args = base_args(tmp.path());
        let diags = collect_diagnostics_blocking(&args);
        assert!(
            diags
                .iter()
                .any(|(_, d)| d.message == "helper_fn is not defined"),
            "NAMESPACE-only root (no DESCRIPTION) must NOT activate package mode: \
             the cross-file helper must read as undefined in script mode. \
             Diagnostics: {:?}",
            diags
                .iter()
                .map(|(_, d)| d.message.clone())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn base_priority_attached_package_exports_resolve_in_check() {
        // `grid` is a base-priority package shipped with R but not attached by
        // default. `raven check` must still resolve its exports after an
        // explicit `library(grid)` call; otherwise package tests that use
        // grid helpers like `grid.ls()` produce false undefined-variable
        // diagnostics.
        let Some(_) = crate::r_subprocess::RSubprocess::new(None) else {
            return;
        };
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join("main.R"), "library(grid)\ngrid.ls()\n").unwrap();

        let args = base_args(tmp.path());
        let diags = collect_diagnostics_blocking(&args);
        assert!(
            !diags
                .iter()
                .any(|(_, d)| d.message == "grid.ls is not defined"),
            "`library(grid)` must make `grid.ls` available to `raven check`. Diagnostics: {:?}",
            diags
                .iter()
                .map(|(_, d)| d.message.clone())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn package_own_sysdata_objects_resolve_without_data_raw() {
        // A fetched/committed package source can ship a binary `R/sysdata.rda`
        // with no `data-raw/` generating script at all (e.g. r-lib/cli). The
        // AST scan then finds nothing, so `raven check` must fall back to
        // loading the .rda via the R subprocess — otherwise the package's own
        // R/ code referencing its internal data flags as undefined (issue #429
        // corpus: cli's `emojis`, `spinners`, readr's `date_symbols`).
        let Some(_) = crate::r_subprocess::RSubprocess::new(None) else {
            eprintln!(
                "skipping package_own_sysdata_objects_resolve_without_data_raw: R not available"
            );
            return;
        };
        let fixture_rda =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/sysdata_pkg/R/sysdata.rda");
        let tmp = TempDir::new().unwrap();
        fs::create_dir(tmp.path().join("R")).unwrap();
        fs::copy(&fixture_rda, tmp.path().join("R/sysdata.rda")).unwrap();
        // A real fetched package always ships a DESCRIPTION; `Auto` package mode
        // activates only on a DESCRIPTION `Package:` field (see
        // `effective_workspace`), so without this the directory is not a package
        // workspace and the sysdata contribution never reaches scope.
        fs::write(tmp.path().join("DESCRIPTION"), "Package: sysdatapkg\n").unwrap();
        fs::write(tmp.path().join("NAMESPACE"), "export(get_internal)\n").unwrap();
        fs::write(
            tmp.path().join("R/main.R"),
            "get_internal <- function() sysdata_var1\n",
        )
        .unwrap();

        let args = base_args(tmp.path());
        let diags = collect_diagnostics_blocking(&args);
        assert!(
            !diags
                .iter()
                .any(|(_, d)| d.message == "sysdata_var1 is not defined"),
            "a package's own R/ code must see its R/sysdata.rda objects via the \
             R fallback even with no data-raw/ script. Diagnostics: {:?}",
            diags
                .iter()
                .map(|(_, d)| d.message.clone())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn clean_file_exits_ok() {
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join("clean.R"), "x <- 1\ny <- x + 1\n").unwrap();
        assert_eq!(run_blocking(base_args(tmp.path())), EXIT_OK);
    }

    /// Issue #476 (bug B): on a case-insensitive filesystem (macOS/Windows) a
    /// `source("child.r")` whose on-disk entry is `child.R` must still resolve the
    /// child's symbols — the resolved edge target URI is case-corrected to match
    /// the workspace-index key. Gated on actual FS case-insensitivity so it is a
    /// no-op (and not a false failure) on case-sensitive filesystems, where the
    /// two names are genuinely different files.
    #[test]
    fn case_mismatched_source_resolves_on_case_insensitive_fs_476() {
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join("child.R"), "helper <- function() 1\n").unwrap();
        // Detect case-insensitivity: can we open the upper-case file via a
        // lower-case name?
        let case_insensitive = std::fs::metadata(tmp.path().join("child.r")).is_ok();
        if !case_insensitive {
            return; // case-sensitive FS: `child.r` is genuinely missing — skip.
        }
        fs::write(tmp.path().join("main.r"), "source(\"child.r\")\nhelper()\n").unwrap();

        let mut args = base_args(tmp.path());
        args.paths = vec![tmp.path().join("main.r")];
        let diags = collect_diagnostics_blocking(&args);
        assert!(
            !diags
                .iter()
                .any(|(_, d)| d.message == "helper is not defined"),
            "source(\"child.r\") must resolve on-disk child.R on a case-insensitive FS \
             (issue #476). Diagnostics: {:?}",
            diags
                .iter()
                .map(|(_, d)| d.message.clone())
                .collect::<Vec<_>>()
        );
        // Issue #530: the case-only mismatch now also surfaces a single
        // information-level `source-path-case-mismatch` at the source() call —
        // the portability signal that this breaks on a case-sensitive FS.
        let case_diags: Vec<_> = diags
            .iter()
            .filter(|(_, d)| {
                crate::diagnostic_code::diagnostic_has_code(
                    &d.code,
                    crate::diagnostic_code::SOURCE_PATH_CASE_MISMATCH,
                )
            })
            .collect();
        assert_eq!(
            case_diags.len(),
            1,
            "exactly one source-path-case-mismatch on a case-insensitive FS (issue #530): {:?}",
            case_diags
        );
        assert_eq!(
            case_diags[0].1.severity,
            Some(DiagnosticSeverity::INFORMATION),
            "case-insensitive FS regime is information severity under the default `auto` policy"
        );
        assert_eq!(
            case_diags[0].1.range.start.line, 0,
            "diagnostic must be anchored at the source() call (line 0), not drift elsewhere"
        );
    }

    /// Issue #530: on a case-SENSITIVE filesystem, `source("child.r")` when only
    /// `child.R` exists now RESOLVES the file into the graph (so `helper` is
    /// defined — no cascade of false undefined-variable warnings) and emits a
    /// single warning-level `source-path-case-mismatch` at the source() call.
    /// This deliberately overturns the earlier #476 "stays undefined" behavior:
    /// the cascade that dropped the file was exactly the bug #530 fixes. The
    /// converse (a genuine typo with no case-insensitive match, or an ambiguous
    /// 2+-match) still stays unresolved — covered by the resolver unit tests.
    /// Gated to case-sensitive filesystems; a no-op on macOS/Windows where the
    /// case-insensitive test above covers the information-level variant.
    #[test]
    fn case_mismatched_source_resolves_with_warning_on_case_sensitive_fs_530() {
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join("child.R"), "helper <- function() 1\n").unwrap();
        let case_insensitive = std::fs::metadata(tmp.path().join("child.r")).is_ok();
        if case_insensitive {
            return; // case-insensitive FS: child.r aliases child.R — covered above.
        }
        fs::write(tmp.path().join("main.r"), "source(\"child.r\")\nhelper()\n").unwrap();

        let mut args = base_args(tmp.path());
        args.paths = vec![tmp.path().join("main.r")];
        let diags = collect_diagnostics_blocking(&args);
        assert!(
            !diags
                .iter()
                .any(|(_, d)| d.message == "helper is not defined"),
            "issue #530: a single case-only match must resolve into the graph on a \
             case-sensitive FS — no undefined-variable cascade. Diagnostics: {:?}",
            diags
                .iter()
                .map(|(_, d)| d.message.clone())
                .collect::<Vec<_>>()
        );
        let case_diags: Vec<_> = diags
            .iter()
            .filter(|(_, d)| {
                crate::diagnostic_code::diagnostic_has_code(
                    &d.code,
                    crate::diagnostic_code::SOURCE_PATH_CASE_MISMATCH,
                )
            })
            .collect();
        assert_eq!(
            case_diags.len(),
            1,
            "exactly one source-path-case-mismatch on a case-sensitive FS (issue #530): {:?}",
            case_diags
        );
        assert_eq!(
            case_diags[0].1.severity,
            Some(DiagnosticSeverity::WARNING),
            "case-sensitive FS regime is warning severity under the default `auto` policy"
        );
        assert_eq!(
            case_diags[0].1.range.start.line, 0,
            "diagnostic must be anchored at the source() call (line 0), not drift elsewhere"
        );
    }

    /// Issue #476 (bug A): the WHOLE diagnostic pipeline must be deterministic, not
    /// just the graph-build order. Runs `collect_diagnostics_blocking` twice over a
    /// hub-and-spoke workspace (each run does an independent rayon scan + graph
    /// build + scope resolution) and asserts byte-identical diagnostic sets — so a
    /// future order-sensitivity introduced downstream of the graph sort (e.g. a
    /// HashMap in scope merging) is caught, not only backward-edge ordering.
    #[test]
    fn whole_pipeline_diagnostics_are_deterministic_476() {
        let tmp = TempDir::new().unwrap();
        // A shared helper hub plus several files that source it and a sibling that
        // (deliberately) references an undefined symbol, to give the run a stable
        // non-empty diagnostic set whose ordering/content could otherwise drift.
        fs::write(tmp.path().join("hub.r"), "shared <- function() 1\n").unwrap();
        for p in ["zeta.r", "alpha.r", "mike.r", "bravo.r"] {
            fs::write(
                tmp.path().join(p),
                "source(\"hub.r\")\nshared()\nnot_defined_here\n",
            )
            .unwrap();
        }

        let collect = || -> Vec<String> {
            let args = base_args(tmp.path());
            let mut v: Vec<String> = collect_diagnostics_blocking(&args)
                .into_iter()
                .map(|(p, d)| {
                    format!(
                        "{}:{}:{}",
                        p.file_name().and_then(|s| s.to_str()).unwrap_or(""),
                        d.range.start.line,
                        d.message
                    )
                })
                .collect();
            v.sort();
            v
        };

        let first = collect();
        let second = collect();
        assert_eq!(
            first, second,
            "whole-pipeline diagnostics must be identical run-to-run (issue #476 bug A)"
        );
        // Sanity: `shared` resolves (no false positive) while the genuine undefined
        // is reported — so the determinism assertion is over a meaningful set.
        assert!(
            !first.iter().any(|d| d.contains("shared is not defined")),
            "shared() should resolve via the hub. Got: {first:?}"
        );
        assert!(
            first
                .iter()
                .any(|d| d.contains("not_defined_here is not defined")),
            "the genuine undefined should be reported. Got: {first:?}"
        );
    }

    /// Issue #476 (bug C): a heavily-sourced hub's parent-prefix over-approximates
    /// the union over ALL its callers, so a symbol the hub itself produces via a
    /// forward `source()` can ALSO land in the hub's parent prefix. The
    /// identical-binding no-op then left that name flagged parent-prefix-only and
    /// the leak filter dropped it when the hub was itself forward-sourced. This
    /// reproduces the `getArray` miniature: `caller` defines `helper` then sources
    /// `hub`; `hub` forward-sources `defs` (which also defines `helper`); `user`
    /// sources `hub` and must see `helper`.
    #[test]
    fn hub_forward_sourced_symbol_resolves_when_also_in_parent_prefix_476() {
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join("defs.r"), "helper <- function() 1\n").unwrap();
        fs::write(tmp.path().join("hub.r"), "source(\"defs.r\")\n").unwrap();
        // A caller that sources `defs.r` itself BEFORE sourcing the hub. This seeds
        // `helper` into the hub's over-approximated parent prefix with the SAME
        // binding (`source_uri = defs.r`, same position) the hub's own forward
        // source produces — so the identical-binding no-op fires and (pre-fix)
        // leaves `helper` marked parent-prefix-only. This is the exact stale-marker
        // path the fix targets; a caller that defined its OWN `helper` would carry a
        // different `source_uri`, take the non-identical merge branch (which already
        // clears the marker), and resolve even without the fix.
        fs::write(
            tmp.path().join("caller.r"),
            "source(\"defs.r\")\nsource(\"hub.r\")\n",
        )
        .unwrap();
        // The file under test sources the hub and uses helper.
        fs::write(tmp.path().join("user.r"), "source(\"hub.r\")\nhelper()\n").unwrap();

        let mut args = base_args(tmp.path());
        args.paths = vec![tmp.path().join("user.r")];
        let diags = collect_diagnostics_blocking(&args);
        assert!(
            !diags
                .iter()
                .any(|(_, d)| d.message == "helper is not defined"),
            "a hub's genuinely forward-sourced symbol must resolve even when it also \
             appears in the hub's parent prefix (issue #476). Diagnostics: {:?}",
            diags
                .iter()
                .map(|(_, d)| d.message.clone())
                .collect::<Vec<_>>()
        );
    }

    /// Issue #476 (bug D): a TOP-LEVEL `source(child, local = TRUE)` evaluates the
    /// child in the caller's environment (`.GlobalEnv` at top level, R `?source`),
    /// so the child sees the parent's prior top-level bindings — including regular
    /// (non-declared) symbols. This reproduces the `getPhrase` miniature: `parent`
    /// sources `defs` (defining `helper`) then sources `use` with `local = TRUE`;
    /// `use` must see `helper`.
    #[test]
    fn top_level_local_true_child_inherits_parent_regular_symbols_476() {
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join("defs.r"), "helper <- function() 1\n").unwrap();
        fs::write(tmp.path().join("use.r"), "helper()\n").unwrap();
        fs::write(
            tmp.path().join("parent.r"),
            "source(\"defs.r\")\nsource(\"use.r\", local = TRUE)\n",
        )
        .unwrap();

        let mut args = base_args(tmp.path());
        args.paths = vec![tmp.path().join("use.r")];
        let diags = collect_diagnostics_blocking(&args);
        assert!(
            !diags
                .iter()
                .any(|(_, d)| d.message == "helper is not defined"),
            "a top-level source(local = TRUE) child must inherit the parent's prior \
             regular symbols (issue #476). Diagnostics: {:?}",
            diags
                .iter()
                .map(|(_, d)| d.message.clone())
                .collect::<Vec<_>>()
        );
    }

    /// Shared setup for the two diagnostics-collection test drivers below.
    /// Mirrors `run`'s indexing + R-init + target-collection prelude and returns
    /// the indexed `WorldState` and report targets. Factored out so the
    /// sequential and parallel drivers resolve from byte-identical state — the
    /// precondition that makes `parallel_collection_matches_sequential` a
    /// like-for-like comparison (drift between two copied preludes would
    /// silently weaken the equivalence assertion). R-independent: callers that
    /// want package awareness configure `additionalLibraryPaths`.
    async fn setup_check_state_and_targets(
        args: &CheckArgs,
    ) -> (crate::state::WorldState, Vec<PathBuf>) {
        let root = std::fs::canonicalize(args.workspace.as_ref().unwrap()).unwrap();
        let workspace_url = Url::from_file_path(&root).unwrap();
        let mut state = prepare_workspace(WorkspaceSetup {
            trust: WorkspaceTrust::Trusted,
            command: "raven check",
            retain_oversized: false,
            root: &root,
            workspace_url: &workspace_url,
            no_config: args.no_config,
            config_path: None,
            explicit_config_base: &root,
            trace_graph: false,
        })
        .await
        .unwrap_or_else(|code| panic!("setup failed with exit code {code}"))
        .state;
        if !args.report_uninstalled {
            state.cross_file_config.packages_report_generic_uninstalled = false;
        }
        maybe_load_sysdata_fallback(&mut state).await;
        let mut operator_error = false;
        let targets = collect_report_targets_with_exclusions(
            &args.paths,
            &root,
            &state.workspace_exclusions,
            &mut operator_error,
            None,
        );
        prefetch_reported_packages(&state, &targets).await;
        (state, targets)
    }

    /// Run `raven check` and capture the diagnostics it would compute, without
    /// the process-global stdout capture the renderer uses. Mirrors `run`'s
    /// indexing + report loop so a test can assert on the exact `(path,
    /// Diagnostic)` pairs (line/character) rather than just the exit code.
    fn collect_diagnostics_blocking(args: &CheckArgs) -> Vec<(PathBuf, Diagnostic)> {
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let (mut state, targets) = setup_check_state_and_targets(args).await;
            let mut all = Vec::new();
            for path in &targets {
                let uri = Url::from_file_path(path).unwrap();
                if let Some(entry) = state.workspace_index.get(&uri) {
                    let doc = crate::state::document_from_workspace_entry(
                        &uri,
                        &entry,
                        crate::chunks::classify_chunk_document(uri.path()),
                    );
                    state.documents.open_prepared(
                        uri.clone(),
                        doc,
                        entry.metadata.clone(),
                        entry.artifacts.clone(),
                        None,
                    );
                } else {
                    let text = crate::state::read_source(path).unwrap();
                    // Same disk-fallback path `run` uses, so production and test
                    // exercise identical behavior (including the backward-directive
                    // parent_content map).
                    super::open_disk_fallback_target(&mut state, &uri, path, &text, None);
                }
                let diags = compute_file_diagnostics(
                    &mut state,
                    &uri,
                    &mut FailedBatches::default(),
                    &mut std::collections::HashSet::new(),
                )
                .await;
                state.close_document(&uri);
                for d in diags {
                    all.push((path.clone(), d));
                }
            }
            all
        })
    }

    /// `raven graph` and `raven check` agree, by category, on the golden
    /// workspace with default severities: `unresolved-source-path` is
    /// reported at exactly the unguarded edges whose endpoint doesn't exist
    /// or lies outside the root, plus guarded edges whose endpoint exists
    /// outside the root, and `source-path-case-mismatch` at exactly the unguarded,
    /// non-`system.file()` edges whose case differs. Locations are the
    /// directive line for directives, else the call site.
    #[cfg(unix)]
    #[test]
    fn graph_edges_match_check_path_diagnostics_by_category() {
        use std::collections::BTreeSet;
        let (_tmp, ws) = crate::cli::graph::golden_workspace();
        let root = fs::canonicalize(&ws).unwrap();
        let mut args = base_args(&root);
        args.no_config = false;
        let diagnostics = collect_diagnostics_blocking(&args);
        let reported = |code: &str| -> BTreeSet<(String, u32)> {
            diagnostics
                .iter()
                .filter(|(_, d)| {
                    matches!(&d.code, Some(tower_lsp::lsp_types::NumberOrString::String(c)) if c == code)
                })
                .map(|(path, d)| {
                    let rel = path.strip_prefix(&root).unwrap().to_string_lossy().into_owned();
                    (rel, d.range.start.line)
                })
                .collect()
        };

        let report = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(crate::cli::graph::build_graph_report(
                &crate::cli::graph::GraphArgs {
                    workspace: Some(root.clone()),
                    config_path: None,
                    no_config: false,
                    format: crate::cli::graph::GraphFormat::Json,
                },
                &root,
                WorkspaceTrust::Trusted,
            ))
            .unwrap();
        let location = |edge: &crate::cli::graph::EdgeRow| -> (String, u32) {
            match &edge.directive {
                Some(directive) => (directive.file.clone(), directive.line),
                None => (
                    edge.caller.clone(),
                    edge.call_site.as_ref().unwrap().position.unwrap().line,
                ),
            }
        };
        let unguarded =
            |edge: &&crate::cli::graph::EdgeRow| edge.guarded_by_file_exists != Some(true);
        let unresolved: BTreeSet<(String, u32)> = report
            .edges
            .iter()
            .filter(|edge| {
                edge.resolution.as_ref().is_some_and(|r| {
                    if unguarded(edge) {
                        !r.exists || r.outside_root
                    } else {
                        r.exists && r.outside_root
                    }
                })
            })
            .map(location)
            .collect();
        let case_differs: BTreeSet<(String, u32)> = report
            .edges
            .iter()
            .filter(unguarded)
            .filter(|edge| edge.system_file.is_none())
            .filter(|edge| {
                edge.resolution.as_ref().is_some_and(|r| {
                    matches!(r.case, Some("filesystem_folds_case" | "raven_leniency"))
                })
            })
            .map(location)
            .collect();

        assert!(!unresolved.is_empty() && !case_differs.is_empty());
        assert_eq!(reported("unresolved-source-path"), unresolved);
        assert_eq!(reported("source-path-case-mismatch"), case_differs);
    }

    #[test]
    fn check_discovers_stan_and_reports_syntax_and_undefined_variables() {
        let tmp = TempDir::new().unwrap();
        let invalid = tmp.path().join("invalid.stan");
        let valid = tmp.path().join("valid.StAn");
        let semantic = tmp.path().join("semantic.stan");
        fs::write(&invalid, "data { int N }\nmodel {}\n").unwrap();
        fs::write(
            &valid,
            "parameters { real x; } model { x ~ normal(0, 1); }\n",
        )
        .unwrap();
        fs::write(&semantic, "model { target += unknown_value; }\n").unwrap();
        fs::write(
            tmp.path().join("helper.stanfunctions"),
            "functions { real helper(real x) { return x; } }\n",
        )
        .unwrap();

        let args = model_diagnostic_args(tmp.path(), "stan = \"on\"\n");
        let findings = collect_diagnostics_blocking(&args);
        assert!(!findings.is_empty());
        assert_eq!(findings.len(), 2, "{findings:#?}");
        assert!(findings.iter().any(|(path, diagnostic)| {
            path.ends_with("invalid.stan")
                && diagnostic.code
                    == Some(tower_lsp::lsp_types::NumberOrString::String(
                        "syntax-error".to_string(),
                    ))
        }));
        assert!(findings.iter().any(|(path, diagnostic)| {
            path.ends_with("semantic.stan")
                && diagnostic.code
                    == Some(tower_lsp::lsp_types::NumberOrString::String(
                        "undefined-variable".to_string(),
                    ))
                && diagnostic.message == "unknown_value is not defined"
        }));
        assert_eq!(run_blocking(args), EXIT_LINT_FAILED);
    }

    #[test]
    fn check_discovers_all_jags_dialect_extensions_case_insensitively() {
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join("invalid.JAGS"), "model { x <- * 1 }\n").unwrap();
        fs::write(tmp.path().join("invalid.BUGS"), "model { y <- * 1 }\n").unwrap();
        fs::write(tmp.path().join("invalid.BUG"), "model { z <- * 1 }\n").unwrap();
        fs::write(tmp.path().join("valid.jags"), "model { x <- 1 }\n").unwrap();
        fs::write(
            tmp.path().join("semantic-only.bugs"),
            "model { x <- unknown_identifier + 1 }\n",
        )
        .unwrap();
        fs::write(tmp.path().join("near-miss.bugx"), "model { w <- * 1 }\n").unwrap();

        let args = model_diagnostic_args(tmp.path(), "jags = \"on\"\n");
        let findings = collect_diagnostics_blocking(&args);
        assert!(!findings.is_empty());
        assert!(findings.iter().all(|(path, diagnostic)| {
            (path.ends_with("invalid.JAGS")
                || path.ends_with("invalid.BUGS")
                || path.ends_with("invalid.BUG"))
                && diagnostic.code
                    == Some(tower_lsp::lsp_types::NumberOrString::String(
                        "syntax-error".to_string(),
                    ))
        }));
        assert_eq!(run_blocking(args), EXIT_LINT_FAILED);
    }

    #[test]
    fn explicit_mixed_case_jags_uses_jags_disk_fallback() {
        let tmp = TempDir::new().unwrap();
        let model = tmp.path().join("model.JaGs");
        fs::write(&model, "model { x <- * 1 }\n").unwrap();
        let mut args = model_diagnostic_args(tmp.path(), "jags = \"on\"\n");
        args.paths = vec![model.clone()];
        let findings = collect_diagnostics_blocking(&args);
        assert!(!findings.is_empty());
        let expected = model.canonicalize().unwrap();
        assert!(
            findings
                .iter()
                .all(|(path, _)| path.canonicalize().unwrap() == expected)
        );
    }

    #[test]
    fn explicit_mixed_case_bugs_uses_jags_disk_fallback() {
        let tmp = TempDir::new().unwrap();
        let model = tmp.path().join("model.BuGs");
        fs::write(&model, "model { x <- * 1 }\n").unwrap();
        let mut args = model_diagnostic_args(tmp.path(), "jags = \"on\"\n");
        args.paths = vec![model.clone()];
        let findings = collect_diagnostics_blocking(&args);
        assert!(!findings.is_empty());
        let expected = model.canonicalize().unwrap();
        assert!(
            findings
                .iter()
                .all(|(path, _)| path.canonicalize().unwrap() == expected)
        );
    }

    #[test]
    fn explicit_mixed_case_bug_uses_jags_disk_fallback() {
        let tmp = TempDir::new().unwrap();
        let model = tmp.path().join("model.BuG");
        fs::write(&model, "model { x <- * 1 }\n").unwrap();
        let mut args = model_diagnostic_args(tmp.path(), "jags = \"on\"\n");
        args.paths = vec![model.clone()];
        let findings = collect_diagnostics_blocking(&args);
        assert!(!findings.is_empty());
        let expected = model.canonicalize().unwrap();
        assert!(
            findings
                .iter()
                .all(|(path, _)| path.canonicalize().unwrap() == expected)
        );
    }

    #[test]
    fn explicit_bug_near_miss_is_not_a_check_target() {
        let tmp = TempDir::new().unwrap();
        let model = tmp.path().join("unsupported.bugx");
        fs::write(&model, "model { x <- * 1 }\n").unwrap();
        let mut args = base_args(tmp.path());
        args.paths = vec![model];
        assert!(collect_diagnostics_blocking(&args).is_empty());
        assert_eq!(run_blocking(args), EXIT_OK);
    }

    #[test]
    fn jags_dialect_disk_fallbacks_strip_utf8_bom() {
        let tmp = TempDir::new().unwrap();
        for name in ["valid.jags", "valid.BUGS", "valid.BUG"] {
            let mut bytes = vec![0xef, 0xbb, 0xbf];
            bytes.extend_from_slice(b"model { x <- 1 }\n");
            fs::write(tmp.path().join(name), bytes).unwrap();
        }
        let args = model_diagnostic_args(tmp.path(), "jags = \"on\"\n");
        assert!(collect_diagnostics_blocking(&args).is_empty());
        assert_eq!(run_blocking(args), EXIT_OK);
    }

    #[test]
    fn explicit_mixed_case_stan_uses_stan_disk_fallback() {
        let tmp = TempDir::new().unwrap();
        let model = tmp.path().join("model.STAN");
        fs::write(&model, "model { target += ; }\n").unwrap();
        let mut args = model_diagnostic_args(tmp.path(), "stan = \"on\"\n");
        args.paths = vec![model.clone()];
        let findings = collect_diagnostics_blocking(&args);
        assert!(!findings.is_empty());
        let expected = model.canonicalize().unwrap();
        assert!(
            findings
                .iter()
                .all(|(path, _)| path.canonicalize().unwrap() == expected)
        );
    }

    #[test]
    fn stan_raven_path_directive_does_not_run_r_missing_file_phase() {
        let tmp = TempDir::new().unwrap();
        let model = tmp.path().join("model.stan");
        fs::write(&model, "# raven: source missing.R\nmodel {}\n").unwrap();
        let mut args = model_diagnostic_args(tmp.path(), "stan = \"on\"\n");
        args.paths = vec![model];
        assert!(collect_diagnostics_blocking(&args).is_empty());
        assert_eq!(run_blocking(args), EXIT_OK);
    }

    #[test]
    fn contextual_cli_materialization_keeps_stan_analysis_inert() {
        let tmp = TempDir::new().unwrap();
        let model = tmp.path().join("contextual.stan");
        fs::write(&model, "data { int N }\nmodel {}\n").unwrap();
        let uri = Url::from_file_path(&model).unwrap();
        let workspace_root = Url::from_directory_path(tmp.path()).unwrap();
        let execution = crate::cross_file::tar_source::ContextualProviderExecution {
            uri: uri.clone(),
            context: crate::cross_file::path_resolve::PathContext::forward_without_metadata(
                &uri,
                Some(&workspace_root),
            )
            .unwrap(),
            prefer_supplied_path_context: true,
            contextual: true,
        };
        let mut state = crate::state::WorldState::new();
        state.workspace_scan_complete = true;
        state.workspace_folders = vec![workspace_root.clone()];
        state.cross_file_config.stan_diagnostics_enabled = true;
        assert!(materialize_cli_contextual_provider(
            &mut state,
            &execution,
            Some(&workspace_root)
        ));

        let document = {
            let entry = state.workspace_index.get(&uri).unwrap();
            assert_eq!(entry.tree.as_ref().unwrap().root_node().kind(), "program");
            assert!(entry.metadata.sources.is_empty());
            assert!(entry.metadata.working_directory.is_none());
            assert!(entry.metadata.inherited_working_directory.is_none());
            assert!(entry.artifacts.exported_interface.is_empty());
            assert!(entry.loaded_packages.is_empty());
            assert!(entry.data_packages.is_empty());
            crate::state::document_from_workspace_entry(
                &uri,
                &entry,
                state.chunk_kind_for_closed_file(&uri),
            )
        };
        state.documents.insert(uri.clone(), document);
        assert!(
            !crate::handlers::diagnostics(&state, &uri, &crate::handlers::DiagCancelToken::never())
                .is_empty()
        );
    }

    /// Like `collect_diagnostics_blocking` but drives the REAL parallel
    /// collection path (`collect_target_diagnostics`, the rayon phase `run`
    /// uses), so a test can assert the parallel output equals the sequential
    /// reference. Shares `setup_check_state_and_targets` with the sequential
    /// driver so the two start from identical state.
    fn collect_diagnostics_parallel_blocking(args: &CheckArgs) -> Vec<(PathBuf, Diagnostic)> {
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let (mut state, targets) = setup_check_state_and_targets(args).await;
            let (all, _packages, _oe) =
                collect_target_diagnostics(&mut state, &targets, None, &mut Default::default())
                    .await;
            all
        })
    }

    /// A parent's `# raven: cd` reaches the files it sources, as R runs them:
    /// `main.R` works in `lib/`, so `child.R`'s `source("util.R")` and
    /// `import::from("util.R", ...)` both find `lib/util.R`. Check used to
    /// resolve the child from its own directory and report `f` as undefined in
    /// `main.R`, where the editor reported nothing.
    #[test]
    fn a_parents_working_directory_reaches_the_files_it_sources() {
        for child in ["source(\"util.R\")\n", "import::from(\"util.R\", f)\n"] {
            let tmp = TempDir::new().unwrap();
            let root = fs::canonicalize(tmp.path()).unwrap();
            fs::create_dir_all(root.join("lib")).unwrap();
            fs::create_dir_all(root.join("scripts")).unwrap();
            fs::write(
                root.join("main.R"),
                "# raven: cd lib\nsource(\"../scripts/child.R\")\nf()\n",
            )
            .unwrap();
            fs::write(root.join("scripts/child.R"), child).unwrap();
            fs::write(root.join("lib/util.R"), "f <- function() 1\n").unwrap();

            let diagnostics = collect_diagnostics_parallel_blocking(&base_args(&root));
            assert!(
                diagnostics.is_empty(),
                "{child:?}: {:?}",
                diagnostics
                    .iter()
                    .map(|(path, d)| (path, &d.message))
                    .collect::<Vec<_>>()
            );
        }
    }

    /// An `import::from(.all = TRUE)` script found only through an inherited
    /// working directory outside the workspace is indexed like any other
    /// module, so its exports bind instead of reading as undefined.
    #[test]
    fn an_inherited_directory_outside_the_workspace_indexes_its_import_modules() {
        let tmp = TempDir::new().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let workspace = root.join("W");
        fs::create_dir_all(&workspace).unwrap();
        fs::create_dir_all(root.join("shared")).unwrap();
        fs::write(
            workspace.join("main.R"),
            "# raven: cd ../shared\nsource(\"../W/child.R\")\n",
        )
        .unwrap();
        fs::write(
            workspace.join("child.R"),
            "import::from(\"x.R\", .all = TRUE)\nf()\nh()\n",
        )
        .unwrap();
        fs::write(root.join("shared/x.R"), "f <- function() 1\n").unwrap();

        let messages: Vec<_> = collect_diagnostics_parallel_blocking(&base_args(&workspace))
            .into_iter()
            .map(|(_, d)| d.message)
            .collect();
        assert_eq!(messages, vec!["h is not defined"], "{messages:?}");
    }

    /// Issue #479 WI3: the parallel per-file collection must be byte-identical to
    /// a sequential run. The fixture is a hub sourced by several spokes with
    /// cross-file `source()` references, so neighbor artifacts are resolved —
    /// exactly the data a cross-worker open-document leak would corrupt. The
    /// sequential reference opens one doc at a time into `state.documents`; the
    /// parallel path uses per-worker one-entry overlays.
    #[test]
    fn parallel_collection_matches_sequential() {
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join("hub.r"), "shared <- function() 1\n").unwrap();
        for p in ["a.r", "b.r", "c.r", "d.r"] {
            fs::write(
                tmp.path().join(p),
                "source(\"hub.r\")\nshared()\nbad_symbol\n",
            )
            .unwrap();
        }
        let args = base_args(tmp.path());

        let normalize = |mut v: Vec<(PathBuf, Diagnostic)>| {
            v.sort_by(|(pa, da), (pb, db)| {
                pa.cmp(pb)
                    .then(da.range.start.line.cmp(&db.range.start.line))
                    .then(da.range.start.character.cmp(&db.range.start.character))
                    .then(da.message.cmp(&db.message))
            });
            v.into_iter()
                .map(|(p, d)| (p, d.range.start.line, d.range.start.character, d.message))
                .collect::<Vec<_>>()
        };

        let seq = normalize(collect_diagnostics_blocking(&args));
        let par = normalize(collect_diagnostics_parallel_blocking(&args));
        assert_eq!(
            par, seq,
            "parallel collection must be byte-identical to the sequential reference"
        );
        // Sanity: the fixture actually exercises cross-file resolution — each
        // spoke flags `bad_symbol` (undefined), while `shared()` resolves through
        // the sourced hub and is NOT flagged.
        assert!(
            seq.iter().any(|(_, _, _, m)| m.contains("bad_symbol")),
            "fixture should produce undefined-variable diagnostics: {seq:?}"
        );
        assert!(
            !seq.iter().any(|(_, _, _, m)| m.contains("shared")),
            "shared() should resolve cross-file and not be flagged: {seq:?}"
        );
    }

    #[test]
    fn raven_check_tar_source_resolves_member_at_command_boundary() {
        let workspace = TempDir::new().unwrap();
        fs::create_dir_all(workspace.path().join("R")).unwrap();
        fs::write(
            workspace.path().join("R/functions.R"),
            "helper_fn <- function() 1\n",
        )
        .unwrap();
        let target = workspace.path().join("_targets.R");
        fs::write(&target, "targets::tar_source(\"R\")\nhelper_fn()\n").unwrap();

        let mut args = base_args(workspace.path());
        args.paths = vec![target];
        assert_eq!(
            run_blocking(args.clone()),
            EXIT_OK,
            "the real check command boundary must consume finalized tar artifacts"
        );
        let diagnostics = collect_diagnostics_blocking(&args);
        assert!(
            !diagnostics
                .iter()
                .any(|(_, diagnostic)| diagnostic.message == "helper_fn is not defined"),
            "tar member symbols must be visible to the report: {diagnostics:?}"
        );
    }

    #[test]
    fn raven_check_single_file_shiny_loads_helpers_but_not_global() {
        let workspace = TempDir::new().unwrap();
        fs::create_dir_all(workspace.path().join("R")).unwrap();
        fs::write(workspace.path().join("R/helper.R"), "helper_value <- 1\n").unwrap();
        fs::write(workspace.path().join("global.R"), "global_only <- 1\n").unwrap();
        let target = workspace.path().join("app.R");
        fs::write(&target, "helper_value\nglobal_only\n").unwrap();

        let mut args = base_args(workspace.path());
        args.paths = vec![target];
        let diagnostics = collect_diagnostics_blocking(&args);
        assert!(
            !diagnostics
                .iter()
                .any(|(_, diagnostic)| diagnostic.message == "helper_value is not defined"),
            "single-file helpers must be visible: {diagnostics:?}"
        );
        assert!(
            diagnostics
                .iter()
                .any(|(_, diagnostic)| diagnostic.message == "global_only is not defined"),
            "single-file mode must not implicitly load adjacent global.R: {diagnostics:?}"
        );
    }

    #[test]
    fn raven_check_legacy_shiny_wins_and_keeps_entries_isolated() {
        let workspace = TempDir::new().unwrap();
        fs::create_dir_all(workspace.path().join("R")).unwrap();
        fs::write(workspace.path().join("R/helper.R"), "helper_value <- 1\n").unwrap();
        fs::write(workspace.path().join("global.R"), "global_value <- 1\n").unwrap();
        fs::write(workspace.path().join("ui.R"), "ui_only <- 1\n").unwrap();
        fs::write(workspace.path().join("app.R"), "app_only <- 1\n").unwrap();
        let target = workspace.path().join("server.R");
        fs::write(&target, "helper_value\nglobal_value\nui_only\napp_only\n").unwrap();

        let mut args = base_args(workspace.path());
        args.paths = vec![target];
        let diagnostics = collect_diagnostics_blocking(&args);
        for visible in ["helper_value", "global_value"] {
            assert!(
                !diagnostics.iter().any(
                    |(_, diagnostic)| diagnostic.message == format!("{visible} is not defined")
                ),
                "legacy support/global binding {visible} must be visible: {diagnostics:?}"
            );
        }
        for isolated in ["ui_only", "app_only"] {
            assert!(
                diagnostics
                    .iter()
                    .any(|(_, diagnostic)| diagnostic.message
                        == format!("{isolated} is not defined")),
                "legacy mode must not borrow {isolated}: {diagnostics:?}"
            );
        }
    }

    #[test]
    fn raven_check_shiny_disable_marker_suppresses_helper_batch() {
        let workspace = TempDir::new().unwrap();
        fs::create_dir_all(workspace.path().join("R")).unwrap();
        fs::write(workspace.path().join("R/helper.R"), "helper_value <- 1\n").unwrap();
        fs::write(workspace.path().join("R/_DISABLE_AUTOLOAD.r"), "").unwrap();
        let target = workspace.path().join("app.R");
        fs::write(&target, "helper_value\n").unwrap();

        let mut args = base_args(workspace.path());
        args.paths = vec![target];
        let diagnostics = collect_diagnostics_blocking(&args);
        assert!(
            diagnostics
                .iter()
                .any(|(_, diagnostic)| diagnostic.message == "helper_value is not defined"),
            "the disable marker must remove implicit helper scope: {diagnostics:?}"
        );
    }

    #[test]
    fn raven_check_shiny_exclusions_apply_before_layout_selection() {
        let workspace = TempDir::new().unwrap();
        fs::create_dir_all(workspace.path().join("R")).unwrap();
        fs::write(
            workspace.path().join("raven.toml"),
            "[workspace]\nexclude = [\"server.R\", \"R/_disable_autoload.R\", \"R/excluded.R\"]\n",
        )
        .unwrap();
        fs::write(workspace.path().join("server.R"), "legacy_only <- 1\n").unwrap();
        fs::write(workspace.path().join("global.R"), "global_only <- 1\n").unwrap();
        fs::write(workspace.path().join("R/_disable_autoload.R"), "").unwrap();
        fs::write(workspace.path().join("R/included.R"), "included <- 1\n").unwrap();
        fs::write(workspace.path().join("R/excluded.R"), "excluded <- 1\n").unwrap();
        let target = workspace.path().join("app.R");
        fs::write(&target, "included\nexcluded\nglobal_only\nlegacy_only\n").unwrap();

        let mut args = base_args(workspace.path());
        args.no_config = false;
        args.paths = vec![target.clone()];
        let (state, _) = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(setup_check_state_and_targets(&args));
        let target_uri = Url::from_file_path(target.canonicalize().unwrap()).unwrap();
        assert!(
            !state.workspace_exclusions.is_excluded_uri(&target_uri),
            "app itself must remain included: {:?}",
            state.workspace_exclusions.patterns()
        );
        let server_uri =
            Url::from_file_path(workspace.path().join("server.R").canonicalize().unwrap()).unwrap();
        assert!(
            state.workspace_exclusions.is_excluded_uri(&server_uri),
            "server exclusion must compile: {:?}",
            state.workspace_exclusions.patterns()
        );
        let metadata = state
            .workspace_index
            .get_metadata(&target_uri)
            .expect("app metadata is indexed");
        assert!(
            metadata.sources.iter().any(|source| {
                source.source_batch_kind == Some(crate::cross_file::SourceBatchKind::Shiny)
                    && source.path.ends_with("included.R")
            }),
            "included helper must remain in finalized metadata: shiny={:?}, sources={:?}",
            metadata.shiny_application,
            metadata.sources
        );
        let diagnostics = collect_diagnostics_blocking(&args);
        assert!(
            !diagnostics
                .iter()
                .any(|(_, diagnostic)| diagnostic.message == "included is not defined"),
            "an excluded marker must not suppress included helpers: {diagnostics:?}"
        );
        for absent in ["excluded", "global_only", "legacy_only"] {
            assert!(
                diagnostics
                    .iter()
                    .any(|(_, diagnostic)| diagnostic.message == format!("{absent} is not defined")),
                "excluded server/helper selection must leave {absent} unavailable: {diagnostics:?}"
            );
        }
    }

    #[test]
    fn raven_check_materializes_external_tar_provider_in_consolidated_index() {
        let workspace = TempDir::new().unwrap();
        let external = TempDir::new().unwrap();
        fs::create_dir_all(external.path().join("R")).unwrap();
        fs::write(
            external.path().join("R/functions.R"),
            "external_helper <- function() 1\n",
        )
        .unwrap();
        let target = external.path().join("_targets.R");
        fs::write(&target, "targets::tar_source(\"R\")\nexternal_helper()\n").unwrap();

        let mut args = base_args(workspace.path());
        args.paths = vec![target];
        let diagnostics = collect_diagnostics_parallel_blocking(&args);
        assert!(
            !diagnostics
                .iter()
                .any(|(_, diagnostic)| diagnostic.message == "external_helper is not defined"),
            "a disk-fallback target must materialize its external provider before diagnostics: \
             {diagnostics:?}"
        );
    }

    #[test]
    fn raven_check_repeated_tar_child_preserves_each_occurrence_path_context() {
        let workspace = TempDir::new().unwrap();
        fs::create_dir_all(workspace.path().join("runtime")).unwrap();
        fs::write(workspace.path().join("child.R"), "source(\"config.R\")\n").unwrap();
        fs::write(
            workspace.path().join("runtime/config.R"),
            "runtime_symbol <- function() 1\n",
        )
        .unwrap();
        fs::write(
            workspace.path().join("config.R"),
            "root_symbol <- function() 1\n",
        )
        .unwrap();
        let target = workspace.path().join("_targets.R");
        fs::write(
            &target,
            "# raven: cd runtime\n\
             targets::tar_source(\"../child.R\", change_directory = FALSE)\n\
             targets::tar_source(\"../child.R\", change_directory = TRUE)\n\
             runtime_symbol()\n\
             root_symbol()\n",
        )
        .unwrap();

        let mut args = base_args(workspace.path());
        args.paths = vec![target];
        let diagnostics = collect_diagnostics_parallel_blocking(&args);
        assert!(
            !diagnostics.iter().any(|(_, diagnostic)| matches!(
                diagnostic.message.as_str(),
                "runtime_symbol is not defined" | "root_symbol is not defined"
            )),
            "both executions of one child must resolve nested sources against their own \
             effective PathContext: {diagnostics:?}"
        );
    }

    #[test]
    fn raven_check_discovers_repeated_tar_context_below_ordinary_source() {
        let workspace = TempDir::new().unwrap();
        fs::create_dir_all(workspace.path().join("runtime")).unwrap();
        fs::write(
            workspace.path().join("main.R"),
            "source(\"driver.R\")\nruntime_symbol()\nroot_symbol()\n",
        )
        .unwrap();
        fs::write(
            workspace.path().join("driver.R"),
            "# raven: cd runtime\n\
             targets::tar_source(\"../child.R\", change_directory = FALSE)\n\
             targets::tar_source(\"../child.R\", change_directory = TRUE)\n",
        )
        .unwrap();
        fs::write(workspace.path().join("child.R"), "source(\"config.R\")\n").unwrap();
        fs::write(
            workspace.path().join("runtime/config.R"),
            "runtime_symbol <- function() 1\n",
        )
        .unwrap();
        fs::write(
            workspace.path().join("config.R"),
            "root_symbol <- function() 1\n",
        )
        .unwrap();

        let mut args = base_args(workspace.path());
        args.paths = vec![workspace.path().join("main.R")];
        let diagnostics = collect_diagnostics_parallel_blocking(&args);
        assert!(
            !diagnostics.iter().any(|(_, diagnostic)| matches!(
                diagnostic.message.as_str(),
                "runtime_symbol is not defined" | "root_symbol is not defined"
            )),
            "graph-prefix traversal must discover the downstream tar batch: {diagnostics:?}"
        );
    }

    #[test]
    fn raven_check_graph_prefix_uses_uri_global_edge_before_tar_batch() {
        let workspace = TempDir::new().unwrap();
        fs::create_dir_all(workspace.path().join("wd1")).unwrap();
        fs::create_dir_all(workspace.path().join("wd2")).unwrap();
        fs::write(
            workspace.path().join("00_other.R"),
            "# raven: cd wd1\nsource(\"../a.R\", chdir = FALSE)\n",
        )
        .unwrap();
        fs::write(
            workspace.path().join("zz_main.R"),
            "# raven: cd wd2\n\
             source(\"../a.R\", chdir = FALSE)\n\
             wd1_symbol()\n\
             root_symbol()\n",
        )
        .unwrap();
        fs::write(workspace.path().join("a.R"), "source(\"driver.R\")\n").unwrap();
        fs::write(
            workspace.path().join("driver.R"),
            "# raven: cd wd1\n\
             targets::tar_source(\"../child.R\", change_directory = FALSE)\n\
             targets::tar_source(\"../child.R\", change_directory = TRUE)\n",
        )
        .unwrap();
        fs::write(
            workspace.path().join("wd2/driver.R"),
            "# lexical alternate with no tar batch\n",
        )
        .unwrap();
        fs::write(workspace.path().join("child.R"), "source(\"config.R\")\n").unwrap();
        fs::write(
            workspace.path().join("wd1/config.R"),
            "wd1_symbol <- function() 1\n",
        )
        .unwrap();
        fs::write(
            workspace.path().join("config.R"),
            "root_symbol <- function() 1\n",
        )
        .unwrap();

        let mut args = base_args(workspace.path());
        args.paths = vec![workspace.path().join("zz_main.R")];
        let diagnostics = collect_diagnostics_parallel_blocking(&args);
        assert!(
            !diagnostics.iter().any(|(_, diagnostic)| matches!(
                diagnostic.message.as_str(),
                "wd1_symbol is not defined" | "root_symbol is not defined"
            )),
            "the planner must follow scope's URI-global a.R -> driver.R edge, not the queried \
             caller's lexical wd2/driver.R alternate: {diagnostics:?}"
        );
    }

    #[test]
    fn raven_check_repeated_tar_context_survives_two_ordinary_source_hops() {
        let workspace = TempDir::new().unwrap();
        fs::create_dir_all(workspace.path().join("runtime")).unwrap();
        fs::create_dir_all(workspace.path().join("shared")).unwrap();
        fs::create_dir_all(workspace.path().join("common")).unwrap();
        fs::write(
            workspace.path().join("shared/child.R"),
            "source(\"../common/helper.R\")\n",
        )
        .unwrap();
        fs::write(
            workspace.path().join("common/helper.R"),
            "source(\"config.R\")\n",
        )
        .unwrap();
        fs::write(
            workspace.path().join("runtime/config.R"),
            "runtime_deep <- function() 1\n",
        )
        .unwrap();
        fs::write(
            workspace.path().join("shared/config.R"),
            "shared_deep <- function() 1\n",
        )
        .unwrap();
        let target = workspace.path().join("_targets.R");
        fs::write(
            &target,
            "# raven: cd runtime\n\
             targets::tar_source(\"../shared/child.R\", change_directory = FALSE)\n\
             targets::tar_source(\"../shared/child.R\", change_directory = TRUE)\n\
             runtime_deep()\n\
             shared_deep()\n",
        )
        .unwrap();

        let mut args = base_args(workspace.path());
        args.paths = vec![target];
        let diagnostics = collect_diagnostics_parallel_blocking(&args);
        assert!(
            !diagnostics.iter().any(|(_, diagnostic)| matches!(
                diagnostic.message.as_str(),
                "runtime_deep is not defined" | "shared_deep is not defined"
            )),
            "the occurrence PathContext must survive child -> helper -> config: {diagnostics:?}"
        );
    }

    #[test]
    fn explicit_rmd_chunk_syntax_error_exits_failed() {
        // A syntax error inside an R chunk of a `.Rmd` must be reported, and at
        // DOCUMENT coordinates (not chunk-relative): the masked text preserves
        // line geometry, so the error's line equals its physical line in the
        // file. Prose lines precede the chunk to make the offset non-trivial.
        let tmp = TempDir::new().unwrap();
        let rmd = tmp.path().join("report.Rmd");
        // Lines (0-based):
        //   0: "# Title"
        //   1: ""
        //   2: "Some prose."
        //   3: "```{r}"
        //   4: "f <- function( {"   <- hard syntax error here
        //   5: "```"
        fs::write(
            &rmd,
            "# Title\n\nSome prose.\n```{r}\nf <- function( {\n```\n",
        )
        .unwrap();
        let mut args = base_args(tmp.path());
        args.paths = vec![rmd.clone()];
        assert_eq!(run_blocking(args.clone()), EXIT_LINT_FAILED);

        // Assert the finding lands on the chunk body line (document line 4),
        // proving geometry-preserving masking.
        let diags = collect_diagnostics_blocking(&args);
        assert!(
            diags.iter().any(|(_, d)| d.range.start.line == 4
                && d.severity == Some(tower_lsp::lsp_types::DiagnosticSeverity::ERROR)),
            "syntax error expected at document line 4 (0-based); got {:?}",
            diags
                .iter()
                .map(|(_, d)| (d.range.start.line, d.message.clone()))
                .collect::<Vec<_>>()
        );
    }

    /// R-free coverage that the CLI warming wiring extends the warm set with a
    /// document's `data(..., package = "pkg")` packages (issue #429). Deleting
    /// either `doc.data_packages` extend in `reported_packages_to_warm`
    /// regresses this. Builds the workspace index (no R subprocess) and inspects
    /// the pure package-set computation directly.
    fn warm_set_for(root: &Path) -> std::collections::HashSet<String> {
        let canon = std::fs::canonicalize(root).unwrap();
        let workspace_url = Url::from_file_path(&canon).unwrap();
        let state = build_indexed_state(&canon, &workspace_url, true, None, &canon).unwrap();
        let mut operator_error = false;
        let targets = collect_report_targets(&[], &canon, &mut operator_error);
        reported_packages_to_warm(&state, &targets)
    }

    /// [`read_alias_declarations`] for the workspace at `root`, with `lib` as
    /// the only library path. R-free.
    fn alias_declarations_for(
        root: &Path,
        lib: &Path,
        library_ready: bool,
    ) -> std::collections::HashMap<String, crate::nse_declarations::DeclaredPolicies> {
        let canon = std::fs::canonicalize(root).unwrap();
        let workspace_url = Url::from_file_path(&canon).unwrap();
        let mut state = build_indexed_state(&canon, &workspace_url, true, None, &canon).unwrap();
        let mut library = crate::package_library::PackageLibrary::new_empty();
        library.set_lib_paths(vec![lib.to_path_buf()]);
        state.package_library = std::sync::Arc::new(library);
        state.package_library_ready = library_ready;
        state.cross_file_config.packages_enabled = true;
        let mut operator_error = false;
        let targets = collect_report_targets(&[], &canon, &mut operator_error);
        read_alias_declarations(&state, &targets)
    }

    /// An installed package `name` under `lib` that declares `pick`'s second
    /// argument captured, with this `NAMESPACE`.
    fn install_declaring_package(lib: &Path, name: &str, namespace: &str) {
        let dir = lib.join(name);
        fs::create_dir_all(dir.join("raven")).unwrap();
        fs::write(dir.join("DESCRIPTION"), format!("Package: {name}\n")).unwrap();
        fs::write(dir.join("NAMESPACE"), namespace).unwrap();
        fs::write(
            dir.join("raven").join("nse.toml"),
            "[[function]]\nname = \"pick\"\nformals = [\"data\", \"cond\"]\ncaptured = [\"cond\"]\n",
        )
        .unwrap();
    }

    /// Issue #900: `raven check` reads the declaration of a package a target
    /// names with `pkg::` and nothing attaches, from an R file and from a
    /// chunk file.
    #[test]
    fn alias_declarations_are_read_for_packages_named_with_double_colon() {
        let lib = TempDir::new().unwrap();
        install_declaring_package(lib.path(), "pkga", "export(pick)\n");
        install_declaring_package(lib.path(), "pkgc", "export(pick)\n");
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join("analysis.R"), "pick <- pkga::pick\n").unwrap();
        fs::write(
            tmp.path().join("report.Rmd"),
            "# Title\n\n```{r}\npick <- pkgc::pick\n```\n",
        )
        .unwrap();
        let declarations = alias_declarations_for(tmp.path(), lib.path(), true);
        for package in ["pkga", "pkgc"] {
            assert!(
                declarations
                    .get(package)
                    .is_some_and(|policies| policies.contains_key("pick")),
                "{package}: {declarations:?}"
            );
        }
    }

    /// A conditional or pattern export is no evidence that the package
    /// exports the name, so its declaration is not read; the run then
    /// reports what it reported before.
    #[test]
    fn alias_declarations_skip_a_namespace_that_is_not_authoritative() {
        let lib = TempDir::new().unwrap();
        install_declaring_package(
            lib.path(),
            "pkgcond",
            "export(keep)\nif (getRversion() < \"2.0.0\") {\n    export(pick)\n}\n",
        );
        install_declaring_package(
            lib.path(),
            "pkgpat",
            "exportPattern(\"^p\")\nexport(pick)\n",
        );
        let tmp = TempDir::new().unwrap();
        fs::write(
            tmp.path().join("analysis.R"),
            "a <- pkgcond::pick\nb <- pkgpat::pick\n",
        )
        .unwrap();
        let declarations = alias_declarations_for(tmp.path(), lib.path(), true);
        assert!(declarations.is_empty(), "{declarations:?}");
    }

    #[test]
    fn alias_declarations_are_not_read_before_the_library_is_ready() {
        let lib = TempDir::new().unwrap();
        install_declaring_package(lib.path(), "pkga", "export(pick)\n");
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join("analysis.R"), "pick <- pkga::pick\n").unwrap();
        let declarations = alias_declarations_for(tmp.path(), lib.path(), false);
        assert!(declarations.is_empty(), "{declarations:?}");
    }

    /// A test file calls testthat with no `library()` call. While testthat is
    /// uncached, every unknown function in the file goes unreported.
    #[test]
    fn warming_includes_testthat_for_a_package_that_lists_it() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("tests/testthat")).unwrap();
        std::fs::write(
            tmp.path().join("DESCRIPTION"),
            "Package: demo\nVersion: 0.0.1\nImports: testthat\n",
        )
        .unwrap();
        std::fs::write(
            tmp.path().join("tests/testthat/test-a.R"),
            "undefined_fn()\n",
        )
        .unwrap();
        assert!(warm_set_for(tmp.path()).contains("testthat"));
    }

    #[test]
    fn warming_includes_data_package_from_indexed_r_file() {
        let tmp = TempDir::new().unwrap();
        fs::write(
            tmp.path().join("analysis.R"),
            "data(api, package = \"survey\")\n",
        )
        .unwrap();
        let warm = warm_set_for(tmp.path());
        assert!(
            warm.contains("survey"),
            "data(api, package = \"survey\") in an indexed R file must contribute \
             `survey` to the warm set: {warm:?}"
        );
    }

    #[test]
    fn warming_includes_box_package_from_indexed_r_file() {
        let tmp = TempDir::new().unwrap();
        fs::write(
            tmp.path().join("analysis.R"),
            "box::use(syntheticBoxPackage)\n",
        )
        .unwrap();
        let warm = warm_set_for(tmp.path());
        assert!(
            warm.contains("syntheticBoxPackage"),
            "static box package imports must contribute to the CLI warm set: {warm:?}"
        );
    }

    #[test]
    fn targeted_warming_traverses_indexed_selective_modules() {
        let temp = TempDir::new().unwrap();
        let importer = temp.path().join("main.R");
        fs::write(&importer, "import::here('module.R', value)\n").unwrap();
        fs::write(
            temp.path().join("module.R"),
            "import::here(syntheticImportPackage, value)\n",
        )
        .unwrap();

        let canonical_root = std::fs::canonicalize(temp.path()).unwrap();
        let workspace_url = Url::from_file_path(&canonical_root).unwrap();
        let state =
            build_indexed_state(&canonical_root, &workspace_url, true, None, &canonical_root)
                .unwrap();
        let targets = vec![std::fs::canonicalize(importer).unwrap()];
        let warm = reported_packages_to_warm(&state, &targets);
        assert!(
            warm.contains("syntheticImportPackage"),
            "a package referenced only inside an indexed local module must warm: {warm:?}"
        );
    }

    #[test]
    fn targeted_warming_traverses_selective_modules_from_chunk_file() {
        let temp = TempDir::new().unwrap();
        let report = temp.path().join("report.Rmd");
        fs::write(
            &report,
            "# Report\n\n```{r}\nimport::here(value, .from = \"module.R\")\n```\n",
        )
        .unwrap();
        fs::write(
            temp.path().join("module.R"),
            "import::here(syntheticChunkImportPackage, value)\n",
        )
        .unwrap();

        let canonical_root = std::fs::canonicalize(temp.path()).unwrap();
        let workspace_url = Url::from_file_path(&canonical_root).unwrap();
        let state =
            build_indexed_state(&canonical_root, &workspace_url, true, None, &canonical_root)
                .unwrap();
        let targets = vec![std::fs::canonicalize(report).unwrap()];
        let warm = reported_packages_to_warm(&state, &targets);
        assert!(
            warm.contains("syntheticChunkImportPackage"),
            "a package referenced only inside a local module imported by an Rmd chunk must warm: \
             {warm:?}"
        );
    }

    #[test]
    fn warming_includes_conditional_p_load_target_from_indexed_r_file() {
        let tmp = TempDir::new().unwrap();
        fs::write(
            tmp.path().join("analysis.R"),
            "library(pacman)\np_load(syntheticPackage)\nexported_value\n",
        )
        .unwrap();
        let warm = warm_set_for(tmp.path());
        assert!(
            warm.contains("syntheticPackage"),
            "conditional p_load targets must be warmed without making them semantically active: \
             {warm:?}"
        );
    }

    #[test]
    fn warming_includes_rprofile_p_load_target() {
        let tmp = TempDir::new().unwrap();
        fs::write(
            tmp.path().join(".Rprofile"),
            "library(pacman)\np_load(profileSyntheticPackage)\n",
        )
        .unwrap();
        fs::write(tmp.path().join("analysis.R"), "profile_export\n").unwrap();
        let warm = warm_set_for(tmp.path());
        assert!(
            warm.contains("profileSyntheticPackage"),
            "Rprofile attachment contributions must participate in permissive CLI warming: \
             {warm:?}"
        );
    }

    #[test]
    fn conditional_p_load_reporting_remains_active_only() {
        let tmp = TempDir::new().unwrap();
        let active_path = tmp.path().join("active.R");
        let inactive_path = tmp.path().join("inactive.R");
        fs::write(
            &active_path,
            "library(pacman)\np_load(activeSyntheticPackage)\np_load(\"../bad\")\n",
        )
        .unwrap();
        fs::write(&inactive_path, "p_load(inactiveSyntheticPackage)\n").unwrap();
        let canon = std::fs::canonicalize(tmp.path()).unwrap();
        let workspace_url = Url::from_file_path(&canon).unwrap();
        let state = build_indexed_state(&canon, &workspace_url, true, None, &canon).unwrap();
        let active_uri = Url::from_file_path(std::fs::canonicalize(active_path).unwrap()).unwrap();
        let inactive_uri =
            Url::from_file_path(std::fs::canonicalize(inactive_path).unwrap()).unwrap();
        assert_eq!(
            active_conditional_packages_for_uri(&state, &active_uri),
            vec!["activeSyntheticPackage"]
        );
        assert!(
            active_conditional_packages_for_uri(&state, &inactive_uri).is_empty(),
            "permissive warming must not make an inactive conditional package report as loaded"
        );
    }

    #[test]
    fn workspace_root_selection_is_segment_aware_and_prefers_deepest_root() {
        let tmp = TempDir::new().unwrap();
        let foo = tmp.path().join("foo");
        let foobar = tmp.path().join("foobar");
        let nested = foo.join("nested");
        fs::create_dir_all(&nested).unwrap();
        fs::create_dir_all(&foobar).unwrap();
        let foo_uri = Url::from_file_path(&foo).unwrap();
        let foobar_uri = Url::from_file_path(&foobar).unwrap();
        let nested_uri = Url::from_file_path(&nested).unwrap();
        let roots = vec![foo_uri.clone(), foobar_uri.clone(), nested_uri.clone()];

        let nested_file = Url::from_file_path(nested.join("analysis.R")).unwrap();
        assert_eq!(
            deepest_workspace_root(&roots, &nested_file),
            Some(&nested_uri),
            "the most specific containing workspace must win"
        );

        let sibling_file = Url::from_file_path(foobar.join("analysis.R")).unwrap();
        assert_eq!(
            deepest_workspace_root(&roots, &sibling_file),
            Some(&foobar_uri),
            "a sibling whose name shares a raw prefix must not match foo"
        );
    }

    #[test]
    fn warming_includes_data_package_from_chunk_file() {
        // Chunk files are outside the R-only index, so the chunk-file branch of
        // `reported_packages_to_warm` reads them from disk and masks the body.
        let tmp = TempDir::new().unwrap();
        fs::write(
            tmp.path().join("report.Rmd"),
            "# Title\n\n```{r}\ndata(lung, package = \"survival\")\n```\n",
        )
        .unwrap();
        let warm = warm_set_for(tmp.path());
        assert!(
            warm.contains("survival"),
            "data(lung, package = \"survival\") in an Rmd chunk must contribute \
             `survival` to the warm set: {warm:?}"
        );
    }

    #[test]
    fn warming_includes_box_package_from_chunk_file() {
        let tmp = TempDir::new().unwrap();
        fs::write(
            tmp.path().join("report.qmd"),
            "# Report\n\n```{r}\nbox::use(chunkBoxPackage)\n```\n",
        )
        .unwrap();
        let warm = warm_set_for(tmp.path());
        assert!(
            warm.contains("chunkBoxPackage"),
            "static box imports in masked R chunks must be warmed: {warm:?}"
        );
    }

    #[test]
    fn warming_includes_conditional_p_load_target_from_chunk_file() {
        let tmp = TempDir::new().unwrap();
        fs::write(
            tmp.path().join("report.qmd"),
            "# Report\n\n```{r}\nlibrary(pacman)\np_load(chunkSyntheticPackage)\n```\n",
        )
        .unwrap();
        let warm = warm_set_for(tmp.path());
        assert!(
            warm.contains("chunkSyntheticPackage"),
            "conditional p_load targets in masked R chunks must be warmed: {warm:?}"
        );
    }

    #[test]
    fn chunk_conditional_p_load_reporting_remains_active_only() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("report.Rmd");
        fs::write(
            &path,
            "# Report\n\n```{r}\nlibrary(pacman)\np_load(chunkActivePackage)\n```\n",
        )
        .unwrap();
        let canon = std::fs::canonicalize(tmp.path()).unwrap();
        let workspace_url = Url::from_file_path(&canon).unwrap();
        let mut state = build_indexed_state(&canon, &workspace_url, true, None, &canon).unwrap();
        let uri = Url::from_file_path(std::fs::canonicalize(&path).unwrap()).unwrap();
        let text = crate::state::read_source(&path).unwrap();
        open_disk_fallback_target(&mut state, &uri, &path, &text, None);
        assert_eq!(
            active_conditional_packages_for_uri(&state, &uri),
            vec!["chunkActivePackage"]
        );
    }

    #[test]
    fn rmd_prose_only_exits_ok() {
        // A `.Rmd` with no R chunks — only prose and a python chunk whose body
        // is invalid R — must produce no findings: prose is masked out and the
        // python chunk is not an R chunk, so its body never reaches the R
        // parser.
        let tmp = TempDir::new().unwrap();
        let rmd = tmp.path().join("prose.Rmd");
        fs::write(
            &rmd,
            "# Heading\n\nJust prose, no R here.\n\n```{python}\nthis is ( not valid R\n```\n",
        )
        .unwrap();
        let mut args = base_args(tmp.path());
        args.paths = vec![rmd.clone()];
        assert_eq!(run_blocking(args.clone()), EXIT_OK);
        assert!(
            collect_diagnostics_blocking(&args).is_empty(),
            "prose-only / non-R-chunk Rmd must yield no findings"
        );
    }

    #[test]
    fn rmd_chunk_source_resolves_cross_file() {
        // A chunk that `source()`s a sibling R file and then calls a function
        // defined there must NOT flag that function as undefined — proving the
        // CLI wires the opened Rmd's `source()` edge into the dependency graph
        // (the did_open parity step). The reverse — the same call WITHOUT the
        // source() line — IS flagged, so the test can't pass vacuously.
        let tmp = TempDir::new().unwrap();
        fs::create_dir(tmp.path().join("R")).unwrap();
        fs::write(
            tmp.path().join("R/util.R"),
            "helper_fn <- function(x) x + 1\n",
        )
        .unwrap();

        // With source(): clean.
        let analysis = tmp.path().join("analysis.Rmd");
        fs::write(
            &analysis,
            "# Analysis\n```{r}\nsource(\"R/util.R\")\nresult <- helper_fn(41)\n```\n",
        )
        .unwrap();
        let mut args = base_args(tmp.path());
        args.paths = vec![analysis.clone()];
        let with_source = collect_diagnostics_blocking(&args);
        assert!(
            !with_source
                .iter()
                .any(|(_, d)| d.message.contains("helper_fn")),
            "helper_fn must resolve through the sourced sibling; got {:?}",
            with_source
                .iter()
                .map(|(_, d)| d.message.clone())
                .collect::<Vec<_>>()
        );

        // Without source(): helper_fn is undefined and flagged. (Guards against
        // a vacuous pass where nothing is checked at all.)
        let no_source = tmp.path().join("nosrc.Rmd");
        fs::write(
            &no_source,
            "# Analysis\n```{r}\nresult <- helper_fn(41)\n```\n",
        )
        .unwrap();
        let mut args2 = base_args(tmp.path());
        args2.paths = vec![no_source.clone()];
        let without_source = collect_diagnostics_blocking(&args2);
        assert!(
            without_source
                .iter()
                .any(|(_, d)| d.message.contains("helper_fn is not defined")),
            "without source(), helper_fn must be flagged undefined; got {:?}",
            without_source
                .iter()
                .map(|(_, d)| d.message.clone())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn rmd_params_respected_in_check() {
        // knitr/Quarto inject a `params` object into parameterized reports
        // whose frontmatter declares a top-level `params:` key. `raven check`
        // shares the snapshot diagnostic pipeline, so it must NOT flag `params`
        // as undefined for such a report. The use is a bare assignment RHS (not
        // a call argument) so the undefined-variable collector inspects it.
        let tmp = TempDir::new().unwrap();
        let rmd = tmp.path().join("report.Rmd");
        fs::write(
            &rmd,
            "---\ntitle: Report\nparams:\n  year: 2024\n---\n\n```{r}\nyr <- params$year\n```\n",
        )
        .unwrap();
        let mut args = base_args(tmp.path());
        args.paths = vec![rmd.clone()];
        assert_eq!(run_blocking(args.clone()), EXIT_OK);

        let diags = collect_diagnostics_blocking(&args);
        assert!(
            !diags
                .iter()
                .any(|(_, d)| d.message.contains("params is not defined")),
            "params must not be flagged when frontmatter declares it; got {:?}",
            diags
                .iter()
                .map(|(_, d)| d.message.clone())
                .collect::<Vec<_>>()
        );

        // Guard against a vacuous pass: the SAME chunk without `params:` in the
        // frontmatter MUST flag `params` as undefined.
        let rmd2 = tmp.path().join("noparams.Rmd");
        fs::write(
            &rmd2,
            "---\ntitle: Report\n---\n\n```{r}\nyr <- params$year\n```\n",
        )
        .unwrap();
        let mut args2 = base_args(tmp.path());
        args2.paths = vec![rmd2.clone()];
        let diags2 = collect_diagnostics_blocking(&args2);
        assert!(
            diags2
                .iter()
                .any(|(_, d)| d.message.contains("params is not defined")),
            "without a params: frontmatter, params must be flagged; got {:?}",
            diags2
                .iter()
                .map(|(_, d)| d.message.clone())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn rmd_missing_source_in_chunk_flagged() {
        // A chunk that source()s an absent file produces a missing-file
        // diagnostic (WARNING by default) at the chunk's document line.
        // Mirrors `missing_source_passes_when_threshold_raised`: it fails at the
        // default threshold and passes once --max-severity is raised to warning.
        let tmp = TempDir::new().unwrap();
        let rmd = tmp.path().join("main.Rmd");
        // Lines: 0 "# M", 1 "```{r}", 2 "source(\"nope.R\")", 3 "```"
        fs::write(&rmd, "# M\n```{r}\nsource(\"nope.R\")\n```\n").unwrap();
        let mut args = base_args(tmp.path());
        args.paths = vec![rmd.clone()];
        assert_eq!(run_blocking(args.clone()), EXIT_LINT_FAILED);

        // The missing-file finding lands on the chunk body line (document line 2).
        let diags = collect_diagnostics_blocking(&args);
        assert!(
            diags
                .iter()
                .any(|(_, d)| d.range.start.line == 2 && d.message.to_lowercase().contains("not")),
            "missing-source finding expected at document line 2; got {:?}",
            diags
                .iter()
                .map(|(_, d)| (d.range.start.line, d.message.clone()))
                .collect::<Vec<_>>()
        );

        // Raising the threshold to warning lets the WARNING-level missing-file
        // diagnostic pass, exactly like the plain-R case.
        let mut raised = args.clone();
        raised.max_severity = SeverityLevel::Warning;
        assert_eq!(run_blocking(raised), EXIT_OK);
    }

    #[test]
    fn syntax_error_exits_failed() {
        let tmp = TempDir::new().unwrap();
        // Unbalanced paren — a hard syntax error, always reported at ERROR.
        fs::write(tmp.path().join("broken.R"), "f <- function( {\n").unwrap();
        assert_eq!(run_blocking(base_args(tmp.path())), EXIT_LINT_FAILED);
    }

    /// Issue #433 acceptance criteria on the `raven check` surface: the
    /// tidy-eval wrapper repro produces no undefined-variable diagnostic,
    /// while a bare-symbol argument to a non-forwarding function still fails.
    ///
    /// The unqualified `filter` (no `library(dplyr)`) is deliberate — it is
    /// the issue's repro verbatim, and it pins the callee-blind embrace
    /// design: a bare `filter` resolves standard-eval through the builtin
    /// registry, so a covered-verb-position requirement would regress this.
    #[test]
    fn wrapper_mask_forwarding_passes_check() {
        let tmp = TempDir::new().unwrap();
        fs::write(
            tmp.path().join("wrapper.R"),
            "df <- data.frame(x = 1:5)\n\
             my_filter <- function(data, cond) filter(data, {{ cond }})\n\
             my_filter(df, x > 2)\n",
        )
        .unwrap();
        assert_eq!(run_blocking(base_args(tmp.path())), EXIT_OK);
    }

    #[test]
    fn non_forwarding_function_argument_fails_check() {
        let tmp = TempDir::new().unwrap();
        fs::write(
            tmp.path().join("plain.R"),
            "f <- function(x) x\nf(undefined_sym)\n",
        )
        .unwrap();
        assert_eq!(run_blocking(base_args(tmp.path())), EXIT_LINT_FAILED);
    }

    #[test]
    fn reports_undefined_symbol_from_attached_package() {
        // Regression (#8): editor/CI parity. When an installed package is
        // attached (`library(pkg)`), the editor prefetches its exports so a
        // bare call that ISN'T an export is flagged undefined. `raven check`
        // must do the same; without warming the cache the package reads as
        // "pending" and the call is suppressed, so the build would silently
        // pass over a real undefined symbol the editor flags.
        //
        // R-free: a fake installed package (a NAMESPACE with no exportPattern)
        // is parsed statically, and `additionalLibraryPaths` makes the library
        // `Ready` without R.
        let workspace = TempDir::new().unwrap();
        let libdir = TempDir::new().unwrap();
        let pkgdir = libdir.path().join("fakepkg");
        fs::create_dir_all(&pkgdir).unwrap();
        fs::write(
            pkgdir.join("DESCRIPTION"),
            "Package: fakepkg\nVersion: 1.0\n",
        )
        .unwrap();
        // Exports exactly one symbol; `fakepkg_missing` is deliberately absent.
        fs::write(pkgdir.join("NAMESPACE"), "export(real_export)\n").unwrap();
        fs::write(
            workspace.path().join("raven.toml"),
            format!(
                "[packages]\nadditionalLibraryPaths = [\"{}\"]\n",
                libdir.path().display()
            ),
        )
        .unwrap();
        fs::write(
            workspace.path().join("main.R"),
            "library(fakepkg)\nfakepkg_missing()\n",
        )
        .unwrap();

        let args = CheckArgs {
            paths: Vec::new(),
            workspace: Some(workspace.path().to_path_buf()),
            config_path: None,
            no_config: false,
            format: OutputFormat::Json,
            max_severity: SeverityLevel::Info,
            quiet: true,
            color: ColorChoice::Never,
            report_uninstalled: false,
        };
        assert_eq!(run_blocking(args), EXIT_LINT_FAILED);
    }

    #[test]
    fn namespace_full_import_export_resolves_in_value_position() {
        // Regression: in package mode, NAMESPACE `import(pkg)` whole-package
        // imports (`scope_contribution.full_imports`) must have their exports
        // prefetched just like per-file `library()` attaches. Without the
        // warm-up, call-position uses of an installed-but-uncached full
        // import are suppressed by the "pending" heuristic, but
        // value-position references (default args, bare identifiers) emit
        // false "Undefined variable" diagnostics — an asymmetry the editor
        // does not have once its cache is warm.
        //
        // R-free: a fake installed package (static NAMESPACE parse) made
        // `Ready` via `additionalLibraryPaths`, mirroring
        // `reports_undefined_symbol_from_attached_package`.
        let workspace = TempDir::new().unwrap();
        let libdir = TempDir::new().unwrap();
        let pkgdir = libdir.path().join("fakepkg");
        fs::create_dir_all(&pkgdir).unwrap();
        fs::write(
            pkgdir.join("DESCRIPTION"),
            "Package: fakepkg\nVersion: 1.0\n",
        )
        .unwrap();
        fs::write(pkgdir.join("NAMESPACE"), "export(real_export)\n").unwrap();

        // The workspace itself is a package whose NAMESPACE fully imports
        // fakepkg; R/uses.R references the export in VALUE position only.
        fs::write(
            workspace.path().join("DESCRIPTION"),
            "Package: testpkg\nVersion: 1.0\nImports: fakepkg\n",
        )
        .unwrap();
        fs::write(workspace.path().join("NAMESPACE"), "import(fakepkg)\n").unwrap();
        fs::create_dir_all(workspace.path().join("R")).unwrap();
        fs::write(
            workspace.path().join("R").join("uses.R"),
            "f <- function(x, .p = real_export) {\n  identical(x, real_export)\n}\n",
        )
        .unwrap();
        fs::write(
            workspace.path().join("raven.toml"),
            format!(
                "[packages]\nadditionalLibraryPaths = [\"{}\"]\n",
                libdir.path().display()
            ),
        )
        .unwrap();

        let args = CheckArgs {
            paths: Vec::new(),
            workspace: Some(workspace.path().to_path_buf()),
            config_path: None,
            no_config: false,
            format: OutputFormat::Json,
            max_severity: SeverityLevel::Info,
            quiet: true,
            color: ColorChoice::Never,
            report_uninstalled: false,
        };
        assert_eq!(
            run_blocking(args),
            EXIT_OK,
            "value-position references to a NAMESPACE full import must resolve \
             once its exports are prefetched"
        );
    }

    /// Runs `raven check` on a package workspace whose `R/f.R` uses a
    /// `:=` that only a fake installed `datakit` declares (through its
    /// `raven/nse.toml`), with `namespace` as the workspace's NAMESPACE.
    fn check_package_using_declared_operator(namespace: &str) -> i32 {
        let workspace = TempDir::new().unwrap();
        let libdir = TempDir::new().unwrap();
        let pkgdir = libdir.path().join("datakit");
        fs::create_dir_all(pkgdir.join("raven")).unwrap();
        fs::write(
            pkgdir.join("DESCRIPTION"),
            "Package: datakit\nVersion: 1.0\n",
        )
        .unwrap();
        fs::write(
            pkgdir.join("NAMESPACE"),
            "export(\":=\")\nexport(other_fn)\n",
        )
        .unwrap();
        fs::write(
            pkgdir.join("raven").join("nse.toml"),
            "schema = 1\n[[operator]]\nname = \":=\"\nform = \"subset-assign\"\n\
             masked_arguments = [\"by\"]\n",
        )
        .unwrap();

        fs::write(
            workspace.path().join("DESCRIPTION"),
            "Package: usesdk\nVersion: 1.0\nImports: datakit\n",
        )
        .unwrap();
        fs::write(workspace.path().join("NAMESPACE"), namespace).unwrap();
        fs::create_dir_all(workspace.path().join("R")).unwrap();
        fs::write(
            workspace.path().join("R").join("f.R"),
            "f <- function(d) {\n  d[age >= 40, older] := 1\n  d\n}\n",
        )
        .unwrap();
        fs::write(
            workspace.path().join("raven.toml"),
            format!(
                "[packages]\nadditionalLibraryPaths = [\"{}\"]\n",
                libdir.path().display()
            ),
        )
        .unwrap();

        run_blocking(CheckArgs {
            paths: Vec::new(),
            workspace: Some(workspace.path().to_path_buf()),
            config_path: None,
            no_config: false,
            format: OutputFormat::Json,
            max_severity: SeverityLevel::Info,
            quiet: true,
            color: ColorChoice::Never,
            report_uninstalled: false,
        })
    }

    #[test]
    fn namespace_import_from_operator_reaches_the_package_declaration() {
        // A package's `[[operator]]` declaration is read from the package
        // cache, so the packages a NAMESPACE names in `importFrom` must be
        // warmed like the ones it names in `import`. Without that the
        // operator's data-masked columns are reported as undefined.
        //
        // R-free: a fake installed package made `Ready` via
        // `additionalLibraryPaths`. The two controls show the fixture runs
        // the check: `import()` was already warmed, and an `importFrom` of
        // another name doesn't bring the operator in.
        assert_eq!(
            check_package_using_declared_operator("import(datakit)\nexport(f)\n"),
            EXIT_OK,
            "import(datakit)"
        );
        assert_eq!(
            check_package_using_declared_operator("importFrom(datakit, other_fn)\nexport(f)\n"),
            EXIT_LINT_FAILED,
            "importFrom of another name"
        );
        assert_eq!(
            check_package_using_declared_operator("importFrom(datakit, \":=\")\nexport(f)\n"),
            EXIT_OK,
            "importFrom(datakit, \":=\")"
        );
    }

    #[test]
    fn warming_includes_namespace_import_from_packages() {
        let tmp = TempDir::new().unwrap();
        fs::write(
            tmp.path().join("DESCRIPTION"),
            "Package: usesdk\nVersion: 1.0\nImports: syntheticImportFromPackage\n",
        )
        .unwrap();
        fs::write(
            tmp.path().join("NAMESPACE"),
            "importFrom(syntheticImportFromPackage, value)\n",
        )
        .unwrap();
        fs::create_dir_all(tmp.path().join("R")).unwrap();
        fs::write(tmp.path().join("R").join("f.R"), "f <- function() value\n").unwrap();
        let warm = warm_set_for(tmp.path());
        assert!(
            warm.contains("syntheticImportFromPackage"),
            "a NAMESPACE importFrom package must be in the CLI warm set: {warm:?}"
        );
    }

    #[test]
    fn targeted_warming_includes_data_package_of_sourced_file() {
        // `raven check main.R` resolves a `data()` alias defined in a file
        // main.R sources, so that file's `data(..., package =)` package must
        // be warmed even though the file isn't a named target.
        let temp = TempDir::new().unwrap();
        let main = temp.path().join("main.R");
        fs::write(&main, "source(\"child.R\")\nprint(api)\n").unwrap();
        fs::write(temp.path().join("child.R"), "source(\"grandchild.R\")\n").unwrap();
        fs::write(
            temp.path().join("grandchild.R"),
            "data(api, package = \"syntheticDataPackage\")\n",
        )
        .unwrap();
        fs::write(
            temp.path().join("unrelated.R"),
            "data(api, package = \"syntheticUnrelatedPackage\")\n",
        )
        .unwrap();

        let canonical_root = std::fs::canonicalize(temp.path()).unwrap();
        let workspace_url = Url::from_file_path(&canonical_root).unwrap();
        let state =
            build_indexed_state(&canonical_root, &workspace_url, true, None, &canonical_root)
                .unwrap();
        let targets = vec![std::fs::canonicalize(main).unwrap()];
        let warm = reported_packages_to_warm(&state, &targets);
        assert!(
            warm.contains("syntheticDataPackage"),
            "a data() package of a file the target sources must warm: {warm:?}"
        );
        assert!(
            !warm.contains("syntheticUnrelatedPackage"),
            "a file the target doesn't reach must not contribute: {warm:?}"
        );
    }

    #[test]
    fn nonindexed_explicit_file_uses_disk_fallback() {
        // Regression (#3): the report loop reuses the workspace index's parsed
        // Document when present, but a target the scan didn't index — here an
        // explicit file outside the (empty) workspace root — must still be read
        // from disk and reported. A syntax error proves the fallback branch ran.
        let workspace = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        let broken = outside.path().join("broken.R");
        fs::write(&broken, "g <- function( {\n").unwrap();
        let mut args = base_args(workspace.path());
        args.paths = vec![broken];
        assert_eq!(run_blocking(args), EXIT_LINT_FAILED);
    }

    #[test]
    fn non_utf8_file_is_reported_not_operator_error() {
        // A Latin-1 / Windows-1252 source file (here a bare 0xA0 non-breaking
        // space) is a property of the user's code, like a syntax error — not an
        // operator error. raven check reports it as a finding (exit 1) instead
        // of aborting the whole run (exit 2). The scan silently skips the
        // undecodable file; the report loop's disk fallback turns the encoding
        // failure into the diagnostic.
        let workspace = TempDir::new().unwrap();
        let mut bytes = b"x <- 1\n".to_vec();
        bytes.push(0xA0); // invalid UTF-8 start byte
        bytes.push(b'\n');
        fs::write(workspace.path().join("latin1.R"), bytes).unwrap();
        assert_eq!(run_blocking(base_args(workspace.path())), EXIT_LINT_FAILED);
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_dir_file_is_reported() {
        // Regression (#1): a .R file reachable only through a symlinked
        // directory must have its diagnostics reported, not silently skipped.
        // Before the fix, the report walk skipped the symlink while the
        // indexer followed it, so `raven check` exited clean over a real
        // syntax error the editor would flag.
        let workspace = TempDir::new().unwrap();
        let external = TempDir::new().unwrap();
        // A hard syntax error lives in a directory OUTSIDE the workspace root,
        // reachable only via a symlink inside the workspace.
        fs::write(external.path().join("broken.R"), "f <- function( {\n").unwrap();
        std::os::unix::fs::symlink(external.path(), workspace.path().join("linked")).unwrap();

        assert_eq!(run_blocking(base_args(workspace.path())), EXIT_LINT_FAILED);
    }

    #[test]
    fn missing_source_file_exits_failed() {
        // Demonstrates a cross-file diagnostic that `raven lint` cannot produce:
        // a `source()` of a file that does not exist (missing-file = WARNING by
        // default, which exceeds the default --max-severity of `info`).
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join("main.R"), "source(\"does_not_exist.R\")\n").unwrap();
        assert_eq!(run_blocking(base_args(tmp.path())), EXIT_LINT_FAILED);
    }

    #[test]
    fn missing_source_passes_when_threshold_raised() {
        // With --max-severity warning, a WARNING-level missing-file diagnostic
        // no longer fails the build.
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join("main.R"), "source(\"does_not_exist.R\")\n").unwrap();
        let mut args = base_args(tmp.path());
        args.max_severity = SeverityLevel::Warning;
        assert_eq!(run_blocking(args), EXIT_OK);
    }

    /// Regression: `raven check` must honor `packages.additionalLibraryPaths`
    /// from `raven.toml`, exactly as the language server does via
    /// `backend::rebuild_package_library`. The configured path must end up in
    /// the resulting `PackageLibrary`'s search paths. R-independent: the
    /// additional paths are applied after R discovery, so the assertion holds
    /// whether or not R is installed.
    #[tokio::test]
    async fn maybe_init_r_honors_additional_library_paths() {
        let workspace = TempDir::new().unwrap();
        let extra_lib = TempDir::new().unwrap();
        let mut state = crate::state::WorldState::new();
        state.cross_file_config.packages_additional_library_paths =
            vec![extra_lib.path().to_path_buf()];

        maybe_init_r(&mut state, workspace.path()).await;

        assert!(
            state
                .package_library
                .lib_paths()
                .iter()
                .any(|p| p == extra_lib.path()),
            "check must honor packages.additionalLibraryPaths; got {:?}",
            state.package_library.lib_paths()
        );
    }

    /// Regression: `raven check` must honor `packages.enabled = false`,
    /// matching the language server's `backend::rebuild_package_library`, which
    /// returns an empty library without spawning R when packages are disabled.
    /// With the gate, even a configured additional library path is left
    /// unapplied and the library stays not-ready — so a user who disabled
    /// package awareness in their editor doesn't get package diagnostics in CI.
    /// R-independent: the gate short-circuits before R discovery.
    #[tokio::test]
    async fn maybe_init_r_skips_when_packages_disabled() {
        let workspace = TempDir::new().unwrap();
        let extra_lib = TempDir::new().unwrap();
        let mut state = crate::state::WorldState::new();
        state.cross_file_config.packages_enabled = false;
        state.cross_file_config.packages_additional_library_paths =
            vec![extra_lib.path().to_path_buf()];

        maybe_init_r(&mut state, workspace.path()).await;

        assert!(
            !state.package_library_ready,
            "packages.enabled = false must leave the library not-ready"
        );
        assert!(
            state.package_library.lib_paths().is_empty(),
            "packages.enabled = false must not populate library paths; got {:?}",
            state.package_library.lib_paths()
        );
    }

    /// Regression: `raven check` must KEEP the Tier 2/3-carrying library even on a
    /// degraded status (e.g. R absent in CI), and mark it ready so the offline
    /// package-resolution path this PR adds actually runs. A synthetic Tier 3
    /// package — installable nowhere — must resolve through `maybe_init_r`'s
    /// installed library.
    #[tokio::test]
    async fn maybe_init_r_keeps_provider_library_when_r_absent() {
        use crate::package_db::binary_db::{ShippedDbProvenance, write_shipped_db};
        use crate::package_db::model::PackageRecord;

        let _env = crate::package_db::RAVEN_NAMES_DB_ENV_LOCK.lock().await;
        let pkg = "ravenfakecheckpkg";
        let sym = "ravenfakechecksym";
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("names.db");
        write_shipped_db(
            &db_path,
            &[PackageRecord {
                name: pkg.into(),
                version: "1.0.0".into(),
                exports: vec![sym.into()],
                depends: vec![],
                lazy_data: vec![],
            }],
            ShippedDbProvenance {
                source: "test".into(),
                snapshot_date: "2026-05-30".into(),
                package_count: 1,
                raven_version: "9.9.9".into(),
            },
        )
        .unwrap();

        let workspace = TempDir::new().unwrap();
        let _db_env = crate::package_db::NamesDbEnvGuard::set(&db_path);
        let mut state = crate::state::WorldState::new();
        maybe_init_r(&mut state, workspace.path()).await;

        // The Tier 3 provider survived (library not dropped) and is marked ready,
        // so prefetch + resolution can run even though R is irrelevant here.
        assert!(
            state.package_library_ready,
            "a library carrying Tier 3 providers must be marked ready"
        );
        state
            .package_library
            .prefetch_packages(&[pkg.to_string()])
            .await;
        assert!(
            state
                .package_library
                .is_symbol_from_loaded_packages(sym, &[pkg.to_string()]),
            "Tier 3 export must resolve through the check-installed library"
        );
        // The synthetic package is still not "installed" (Tier-1-only).
        assert!(!state.package_library.package_exists(pkg));
    }

    /// `maybe_init_r` swaps in a freshly built `PackageLibrary`, which starts
    /// with a `None` local-dev overlay. Like every other library-replacing path
    /// (see `refresh_local_dev_overlay`'s doc and backend.rs's four call sites),
    /// it MUST rebuild that overlay afterward. Without it, a `raven check` run on
    /// a package whose in-root script calls `devtools::load_all()` loses sentinel
    /// resolution and flags every package internal as an undefined variable.
    /// R-independent: the overlay is built from the workspace-derived
    /// contribution, not from R.
    #[tokio::test]
    async fn maybe_init_r_preserves_load_all_overlay() {
        use crate::package_library::LOAD_ALL_SENTINEL;

        let workspace = TempDir::new().unwrap();
        let root = workspace.path();
        fs::create_dir(root.join("R")).unwrap();
        fs::write(
            root.join("DESCRIPTION"),
            "Package: testpkg\nVersion: 0.1.0\n",
        )
        .unwrap();
        fs::write(root.join("NAMESPACE"), "export(exported_fn)\n").unwrap();
        // `my_internal` is non-exported, so outside `R/` it is reachable only via
        // the load_all() overlay.
        fs::write(
            root.join("R/internal.R"),
            "my_internal <- function() 1\nexported_fn <- function() my_internal()\n",
        )
        .unwrap();

        let workspace_url = Url::from_file_path(root).unwrap();
        let mut state = build_indexed_state(root, &workspace_url, true, None, root)
            .expect("build_indexed_state");

        // Precondition: build_indexed_state's `apply_package_event(Initial)`
        // populated the overlay, so the internal resolves under the sentinel.
        assert!(
            state
                .package_library
                .is_symbol_from_loaded_packages("my_internal", &[LOAD_ALL_SENTINEL.to_string()]),
            "precondition: build_indexed_state should populate the load_all overlay"
        );

        // Swapping in the R-built library must NOT silently drop the overlay.
        maybe_init_r(&mut state, root).await;

        assert!(
            state
                .package_library
                .is_symbol_from_loaded_packages("my_internal", &[LOAD_ALL_SENTINEL.to_string()]),
            "maybe_init_r must rebuild the load_all overlay after replacing the package \
             library; otherwise `raven check` flags load_all() internals as undefined"
        );
    }

    // ── .Rprofile prelude acceptance tests ──────────────────────────────────
    //
    // Cases 1-8, 10, 11 from the `.Rprofile` prelude spec.  Case 10 (raven
    // check parity) is inherently satisfied by using `collect_diagnostics_blocking`
    // throughout — this IS the `raven check` pipeline.  Case 9 (live update) is
    // a later task.  Case 3 (library() export resolution) is left as a
    // contribution-level comment below; end-to-end export resolution requires an
    // installed package in the harness, which is unavailable in CI.

    /// True if any diagnostic on any target is an "Undefined variable" for `name`.
    fn has_undefined(diags: &[(PathBuf, Diagnostic)], name: &str) -> bool {
        diags
            .iter()
            .any(|(_, d)| d.message == format!("{name} is not defined"))
    }

    fn args_for(root: &Path, target: &Path) -> CheckArgs {
        let mut a = base_args(root);
        a.paths = vec![target.to_path_buf()];
        a
    }

    // ── Case 1: resolution via .Rprofile source() ───────────────────────────

    #[test]
    fn acceptance_1_resolution_via_rprofile_source() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        fs::write(root.join("DESCRIPTION"), "Package: pkg\n").unwrap();
        fs::create_dir(root.join("R")).unwrap();
        fs::write(
            root.join("R").join("functions.r"),
            "r_bind <- function(...) 1\n",
        )
        .unwrap();
        fs::write(root.join(".Rprofile"), "source(\"R/functions.r\")\n").unwrap();
        fs::create_dir(root.join("scripts")).unwrap();
        let foo = root.join("scripts").join("foo.R");
        fs::write(&foo, "r_bind(1, 2)\n").unwrap();
        let diags = collect_diagnostics_blocking(&args_for(root, &foo));
        assert!(
            !has_undefined(&diags, "r_bind"),
            "prelude must resolve r_bind: {:?}",
            diags
        );
    }

    #[test]
    fn rprofile_excluded_sourced_helper_does_not_seed_prelude_scope() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        fs::write(root.join("DESCRIPTION"), "Package: pkg\n").unwrap();
        fs::write(
            root.join("raven.toml"),
            "[workspace]\nexclude = [\"helpers/**\"]\n[packages]\nenabled = false\n",
        )
        .unwrap();
        fs::create_dir(root.join("helpers")).unwrap();
        fs::write(
            root.join("helpers").join("setup.R"),
            "excluded_helper <- function() 1\n",
        )
        .unwrap();
        fs::write(root.join(".Rprofile"), "source(\"helpers/setup.R\")\n").unwrap();
        fs::create_dir(root.join("scripts")).unwrap();
        let foo = root.join("scripts").join("foo.R");
        fs::write(&foo, "excluded_helper()\n").unwrap();

        let mut args = args_for(root, &foo);
        args.no_config = false;
        let diags = collect_diagnostics_blocking(&args);

        assert!(
            has_undefined(&diags, "excluded_helper"),
            "excluded .Rprofile helper must not suppress undefined-variable: {:?}",
            diags
        );
    }

    // ── Case 2: resolution via .Rprofile assignment ─────────────────────────

    #[test]
    fn acceptance_2_resolution_via_rprofile_assignment() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        fs::write(root.join("DESCRIPTION"), "Package: pkg\n").unwrap();
        fs::write(root.join(".Rprofile"), "my_helper <- function() {}\n").unwrap();
        fs::create_dir(root.join("scripts")).unwrap();
        let foo = root.join("scripts").join("foo.R");
        fs::write(&foo, "my_helper()\n").unwrap();
        let diags = collect_diagnostics_blocking(&args_for(root, &foo));
        assert!(!has_undefined(&diags, "my_helper"), "{:?}", diags);
    }

    // ── Case 3: library() suppression — contribution-level only ─────────────
    //
    // End-to-end export resolution for `library(stringr)` → `str_to_sentence()`
    // requires `stringr` to be installed in the test environment's R library,
    // which is unavailable in CI.  The deterministic invariant — that `.Rprofile`
    // `library(pkg)` lines are captured and propagated to
    // `rprofile_attached_packages` — is covered by
    // `package_state::rprofile::tests::harvests_attached_packages` (scanner) and
    // `cross_file::scope::package_contribution_tests::rprofile_prelude_injects_into_scripts_in_package_mode`
    // (scope injection: asserts prelude adds attached packages to `inherited_packages`).
    // No end-to-end test is added here to avoid flakiness.

    // ── Case 11: conditional top-level assignment ────────────────────────────

    #[test]
    fn acceptance_11_conditional_top_level_assignment() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        fs::write(root.join("DESCRIPTION"), "Package: pkg\n").unwrap();
        fs::write(
            root.join(".Rprofile"),
            "if (interactive()) helper <- function() {}\n",
        )
        .unwrap();
        fs::create_dir(root.join("scripts")).unwrap();
        let foo = root.join("scripts").join("foo.R");
        fs::write(&foo, "helper()\n").unwrap();
        let diags = collect_diagnostics_blocking(&args_for(root, &foo));
        assert!(!has_undefined(&diags, "helper"), "{:?}", diags);
    }

    // ── Case 4: package-mode R/ excluded (prelude must NOT apply) ───────────

    #[test]
    fn acceptance_4_package_mode_excludes_r_dir() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        fs::write(root.join("DESCRIPTION"), "Package: pkg\n").unwrap();
        fs::write(root.join(".Rprofile"), "zz <- 1\n").unwrap();
        fs::create_dir(root.join("R")).unwrap();
        let uses = root.join("R").join("uses_zz.R");
        fs::write(&uses, "f <- function() zz\n").unwrap();
        let diags = collect_diagnostics_blocking(&args_for(root, &uses));
        assert!(
            has_undefined(&diags, "zz"),
            "namespace R/ must NOT get the prelude: {:?}",
            diags
        );
    }

    // ── Case 5: package-mode tests/ excluded (prelude must NOT apply) ────────

    #[test]
    fn acceptance_5_package_mode_excludes_tests() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        fs::write(root.join("DESCRIPTION"), "Package: pkg\n").unwrap();
        fs::write(root.join(".Rprofile"), "zz <- 1\n").unwrap();
        fs::create_dir_all(root.join("tests").join("testthat")).unwrap();
        let testf = root.join("tests").join("testthat").join("test-x.R");
        // Bare reference to avoid test_that() diagnostic interference.
        fs::write(&testf, "zz\n").unwrap();
        let diags = collect_diagnostics_blocking(&args_for(root, &testf));
        assert!(
            has_undefined(&diags, "zz"),
            "tests must NOT get the prelude: {:?}",
            diags
        );
    }

    // ── Case 4b applicability: data-raw/ applies, vignettes/ withholds ───────

    #[test]
    fn acceptance_applicability_data_raw_gets_prelude() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        fs::write(root.join("DESCRIPTION"), "Package: pkg\n").unwrap();
        fs::write(root.join(".Rprofile"), "zz <- 1\n").unwrap();
        fs::create_dir(root.join("data-raw")).unwrap();
        let prep = root.join("data-raw").join("prep.R");
        fs::write(&prep, "f <- function() zz\n").unwrap();
        let diags = collect_diagnostics_blocking(&args_for(root, &prep));
        assert!(
            !has_undefined(&diags, "zz"),
            "data-raw/ must get the prelude (dev-only, run from root): {:?}",
            diags
        );
    }

    #[test]
    fn acceptance_applicability_vignettes_withholds_prelude() {
        // vignettes/*.R is classified as a workspace R file by the harness, so
        // the full end-to-end diagnostic path runs and the prelude-withhold
        // assertion is meaningful.
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        fs::write(root.join("DESCRIPTION"), "Package: pkg\n").unwrap();
        fs::write(root.join(".Rprofile"), "zz <- 1\n").unwrap();
        fs::create_dir(root.join("vignettes")).unwrap();
        let vig = root.join("vignettes").join("intro.R");
        fs::write(&vig, "f <- function() zz\n").unwrap();
        let diags = collect_diagnostics_blocking(&args_for(root, &vig));
        assert!(
            has_undefined(&diags, "zz"),
            "vignettes/ must NOT get the prelude (rebuilt under R CMD check): {:?}",
            diags
        );
    }

    // ── Case 6: script-mode R/ included (prelude MUST apply) ─────────────────

    #[test]
    fn acceptance_6_script_mode_includes_r_dir() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        // NO DESCRIPTION → script mode.  R/ is ordinary scripts here.
        fs::write(root.join(".Rprofile"), "zz <- 1\n").unwrap();
        fs::create_dir(root.join("R")).unwrap();
        let uses = root.join("R").join("uses_zz.R");
        fs::write(&uses, "f <- function() zz\n").unwrap();
        let diags = collect_diagnostics_blocking(&args_for(root, &uses));
        assert!(
            !has_undefined(&diags, "zz"),
            "script-mode R/ must get the prelude: {:?}",
            diags
        );
    }

    // ── Case 7: renv no-op ────────────────────────────────────────────────────

    #[test]
    fn acceptance_7_renv_noop() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        fs::create_dir(root.join("renv")).unwrap();
        // `secret_from_renv` exists ONLY in renv/activate.R; if the prelude
        // wrongly harvested that file, referencing it would resolve and the
        // assertion below would fail. Using a name unique to activate.R makes
        // the test actually prove renv is skipped (not merely that some
        // genuinely-undefined name still flags).
        fs::write(
            root.join("renv").join("activate.R"),
            "secret_from_renv <- 1\n",
        )
        .unwrap();
        fs::write(root.join(".Rprofile"), "source(\"renv/activate.R\")\n").unwrap();
        fs::create_dir(root.join("scripts")).unwrap();
        let foo = root.join("scripts").join("foo.R");
        fs::write(&foo, "secret_from_renv\n").unwrap();
        let diags = collect_diagnostics_blocking(&args_for(root, &foo));
        assert!(
            has_undefined(&diags, "secret_from_renv"),
            "renv must be a no-op (activate.R not harvested): {:?}",
            diags
        );
    }

    // ── Case 8: no fabricated diagnostics ────────────────────────────────────

    #[test]
    fn acceptance_8_no_fabricated_diagnostics() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        fs::write(root.join("DESCRIPTION"), "Package: pkg\n").unwrap();
        fs::create_dir(root.join("scripts")).unwrap();
        let foo = root.join("scripts").join("foo.R");
        fs::write(&foo, "ok <- 1\nok\n").unwrap();
        // Baseline: no .Rprofile.
        let baseline = collect_diagnostics_blocking(&args_for(root, &foo));
        // Add a .Rprofile; the diagnostic set must not GAIN anything.
        fs::write(root.join(".Rprofile"), "helper <- function() 1\n").unwrap();
        let with_profile = collect_diagnostics_blocking(&args_for(root, &foo));
        assert!(
            with_profile.len() <= baseline.len(),
            "prelude is suppressive-only; must not add diagnostics. baseline={:?} with={:?}",
            baseline,
            with_profile
        );
    }

    // ── tar_source() batches: cheaper member paths match the full prefix ─────

    /// Diagnostics for every file, plus each file's scope at every line start
    /// and at EOF, for the workspace at `root`.
    fn tar_batch_observations(root: &Path) -> (Vec<(PathBuf, Diagnostic)>, Vec<String>) {
        let diagnostics = collect_diagnostics_parallel_blocking(&base_args(root));
        let scopes = tokio::runtime::Runtime::new().unwrap().block_on(async {
            let (mut state, targets) = setup_check_state_and_targets(&base_args(root)).await;
            let mut scopes = Vec::new();
            for path in &targets {
                let uri = Url::from_file_path(path).unwrap();
                if !state.workspace_index.contains(&uri) {
                    continue;
                }
                let plan = prepare_cli_contextual_providers(&mut state, &uri);
                let entry = state.workspace_index.get(&uri).unwrap();
                let doc = crate::state::document_from_workspace_entry(
                    &uri,
                    &entry,
                    crate::chunks::classify_chunk_document(uri.path()),
                );
                let lines = doc.text().lines().count() as u32;
                let mut open_documents = crate::open_document_store::OpenDocumentStore::new();
                open_documents.open_prepared(
                    uri.clone(),
                    doc,
                    entry.metadata.clone(),
                    entry.artifacts.clone(),
                    None,
                );
                let snapshot =
                    crate::handlers::DiagnosticsSnapshot::build_with_open_documents_and_extra_providers(
                        &state,
                        &uri,
                        &open_documents,
                        &plan.extras,
                        plan.divergence,
                    )
                    .unwrap();
                let cancel = crate::handlers::DiagCancelToken::never();
                for (line, column) in (0..lines)
                    .map(|line| (line, 0))
                    .chain([(lines, 0), (u32::MAX, u32::MAX)])
                {
                    let scope = snapshot.get_scope(&uri, line, column, &cancel);
                    scopes.push(format!(
                        "{}:{line}:{column}\n{}",
                        path.display(),
                        scope.equivalence_fingerprint()
                    ));
                }
            }
            scopes
        });
        (diagnostics, scopes)
    }

    /// Check `root` with every batch member forced to the full rolling prefix
    /// (how members resolved before `TarMemberInputs`) and normally; the two
    /// must agree on every diagnostic and every scope field. Returns how many
    /// members took a cheaper path and how many revisits were reused, so a
    /// caller can show the oracle ran.
    fn assert_tar_batch_paths_match_full_prefix(root: &Path) -> (usize, usize) {
        use crate::cross_file::scope::tar_member_oracle;
        let prefix = Url::from_directory_path(fs::canonicalize(root).unwrap())
            .unwrap()
            .to_string();
        tar_member_oracle::register(&prefix);
        let normal = tar_batch_observations(root);
        let cheaper = tar_member_oracle::non_full(&prefix);
        let reuses = tar_member_oracle::revisit_reuses(&prefix);
        let mismatches = tar_member_oracle::revisit_mismatches(&prefix);
        tar_member_oracle::set_force_full(&prefix, true);
        let full = tar_batch_observations(root);
        tar_member_oracle::unregister(&prefix);
        assert_eq!(mismatches, 0, "a reused revisit differs from a fresh one");
        assert_eq!(normal.0, full.0, "diagnostics differ from the full prefix");
        assert_eq!(normal.1.len(), full.1.len());
        for (normal, full) in normal.1.iter().zip(&full.1) {
            assert_eq!(normal, full, "scope differs from the full prefix");
        }
        (cheaper, reuses)
    }

    #[test]
    fn tar_batch_member_paths_match_full_prefix_on_mixed_targets_project() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        for dir in ["R/helpers", "R/sub", "drivers", "data"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        let files: &[(&str, &str)] = &[
            (
                "_targets.R",
                "pre_value <- 1\n\
                 targets::tar_source(\"R\")\n\
                 total <- c(f01(pre_value), v02, v03, g07(), f99(), v50)\n\
                 still_removed <- v01\n",
            ),
            (
                "drivers/run.R",
                "shadow <- \"driver\"\n\
                 v02 <- \"driver-v02\"\n\
                 library(tools)\n\
                 targets::tar_source(\"../R\")\n\
                 shadow\n\
                 toTitleCase(\"x\")\n",
            ),
            (
                "drivers/partial.R",
                "targets::tar_source(c(\"../R/01_fun.R\", \"../R/04_rm.R\", \"../R/99_last.R\"))\n\
                 f01(1)\n\
                 v02\n",
            ),
            (
                "R/01_fun.R",
                "f01 <- function(a) {\n  a + shadow_late\n}\nv01 <- f01(1)\n",
            ),
            (
                "R/02_uses_prev.R",
                "v02 <- f01(2)\nearly <- f99()\nseen_driver <- shadow\n",
            ),
            ("R/03_lib.R", "library(stats)\nv03 <- median(c(1, 2))\n"),
            (
                "R/03a_standalone.R",
                "# raven: standalone\nlibrary(tools)\nlibrary(stats)\nsa <- 1\n",
            ),
            (
                "R/03b_tools.R",
                "library(tools)\nv03b <- toTitleCase(\"a\")\n",
            ),
            (
                "R/12_stats_again.R",
                "library(stats)\nlibrary(tools)\nv12 <- sd(1)\n",
            ),
            ("R/04_rm.R", "tmp <- 1\nrm(tmp)\nrm(v01)\nafter_rm <- tmp\n"),
            ("R/05_src.R", "source(\"R/helpers/h.R\")\nv05 <- h1()\n"),
            ("R/helpers/h.R", "h1 <- function() v03\n"),
            (
                "R/06_decl.R",
                "# raven: var declared_thing\n# raven: var v03\nv06 <- declared_thing\n",
            ),
            (
                "R/07_fn_lib.R",
                "g07 <- function() {\n  library(utils)\n  head(v02)\n}\n",
            ),
            ("R/08_uses_removed.R", "x08 <- v01\ny08 <- tmp\n"),
            ("R/09_data.R", "data(mtcars)\nv09 <- mtcars\n"),
            (
                "R/10_options.R",
                "targets::tar_option_set(packages = \"utils\")\nv10 <- head(1)\n",
            ),
            ("R/11_value.R", "v11 <- v10 + v06 + v05\n"),
            ("R/99_last.R", "f99 <- function() v02 + v11\n"),
            ("R/sub/50_nested.R", "v50 <- v03 + f01(3)\nv02 <- v50\n"),
            ("data/notes.R", "not_a_member <- 1\n"),
        ];
        for (path, code) in files {
            fs::write(root.join(path), code).unwrap();
        }
        let (cheaper, _) = assert_tar_batch_paths_match_full_prefix(root);
        assert!(cheaper > 0, "no member took a cheaper path");
    }

    #[test]
    fn tar_batch_member_paths_match_full_prefix_with_shiny_list_files_and_cycle() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        for dir in ["app/R", "functions", "cyc"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        let files: &[(&str, &str)] = &[
            (
                "app/app.R",
                "helper_total <- a_helper() + b_helper()\nshinyApp(ui, server)\n",
            ),
            ("app/global.R", "global_value <- 1\nshared <- \"global\"\n"),
            (
                "app/R/a_helper.R",
                "a_helper <- function() global_value\nshared <- \"helper\"\n",
            ),
            (
                "app/R/b_helper.R",
                "rm(shared)\nb_helper <- function() shared\n",
            ),
            (
                "loop.R",
                "for (file in list.files(\"functions\", pattern = \"[.]R$\", full.names = TRUE)) {\n  source(file)\n}\nlf_one() + lf_two()\n",
            ),
            ("functions/one.R", "lf_one <- function() 1\n"),
            ("functions/two.R", "lf_two <- function() lf_one()\n"),
            (
                "cyc/driver.R",
                "targets::tar_source(\"members\")\nc_one + c_two\n",
            ),
            (
                "cyc/members/one.R",
                "c_one <- 1\nif (FALSE) source(\"cyc/driver.R\")\n",
            ),
            ("cyc/members/two.R", "c_two <- c_one + 1\n"),
        ];
        fs::create_dir_all(root.join("cyc/members")).unwrap();
        for (path, code) in files {
            fs::write(root.join(path), code).unwrap();
        }
        let (cheaper, _) = assert_tar_batch_paths_match_full_prefix(root);
        assert!(cheaper > 0, "no member took a cheaper path");
    }

    /// Scripts under `R/` that each `source()` one helper, run by
    /// `tar_source()`. `call` is the helper call each script makes.
    fn write_shared_helper_project(root: &Path, call: &str, helper: &str, scripts: usize) {
        fs::create_dir_all(root.join("R")).unwrap();
        fs::write(root.join("R/utils.R"), helper).unwrap();
        fs::write(root.join("R/other.R"), "other <- function() 1\n").unwrap();
        for i in 1..=scripts {
            let mut code = format!(
                "{call}\nf{i} <- function(x) helper(x) + f{}(x)\n",
                i.max(2) - 1
            );
            match i {
                2 => code.push_str("library(tools)\nlate <- toTitleCase(\"a\")\n"),
                3 => code.push_str("rm(f1)\nuses_removed <- f1\n"),
                4 => code.push_str("helper <- function(x) x\n"),
                5 => code.insert_str(0, "# raven: sourced-by ../_targets.R\n"),
                _ => {}
            }
            if i == scripts / 2 {
                code.push_str("bad <- undefined_thing\nearly <- f99()\n");
            }
            fs::write(root.join(format!("R/s{i:02}.R")), code).unwrap();
        }
        fs::write(
            root.join("_targets.R"),
            "library(targets)\ntar_source()\nlist(tar_target(a, f1(1) + late))\n",
        )
        .unwrap();
    }

    // Each script's `source()` of the helper walks the helper's parents, every
    // script, back into the batch, where all earlier scripts are revisits.
    // Reusing those revisits must not change any diagnostic or scope.
    #[test]
    fn tar_batch_shared_helper_revisits_match_full_prefix() {
        for (call, helper) in [
            (
                "source(\"R/utils.R\")",
                "helper <- function(x) x + 1\nhelper2 <- function(x) helper(x)\n",
            ),
            (
                "source(file.path(\"R\", \"utils.R\"))",
                "helper <- function(x) x + 1\n",
            ),
            (
                "source(\"R/utils.R\")",
                "library(stats)\nlibrary(utils)\nhelper <- function(x) median(x)\n",
            ),
            // The first helper's walk reaches revisits whose second helper is
            // not yet on the path; the second helper's walk reaches the same
            // revisits with it there.
            (
                "source(\"R/other.R\")\nsource(\"R/utils.R\")",
                "helper <- function(x) x + 1\n",
            ),
        ] {
            let tmp = TempDir::new().unwrap();
            write_shared_helper_project(tmp.path(), call, helper, 8);
            let (cheaper, reuses) = assert_tar_batch_paths_match_full_prefix(tmp.path());
            assert!(cheaper > 0, "{call}: no member took a cheaper path");
            assert!(reuses > 0, "{call}: no revisit was reused");
        }
    }
}
