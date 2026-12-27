//! File-level scope contributions shared by point and streaming resolution.
//!
//! Preparation classifies the canonical query path once and borrows the applicable
//! name/package groups. Every lookup and materialization consumes that selection;
//! callers never repeat package-layout or preamble-order rules. Function-body
//! queries can see later peer preamble definitions, but package attachments always
//! describe the environment before the queried file executes. Own-file entries
//! are excluded because the ordinary timeline owns their position and hoisting.
//!
//! Membership indexes are lazy and retained for a stream. They borrow names from
//! the contribution snapshot, whose lifetime covers the stream, so indexing does
//! not copy name bytes or allocate an `Arc` per name. Point queries iterate the
//! borrowed groups directly, avoiding an extra name set when building a scope.

use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::Path;
use std::sync::Arc;

use tower_lsp::lsp_types::Url;

use super::{PACKAGE_INTERNAL_URI, ScopeAtPosition, ScopedSymbol, SymbolKind};
use crate::package_state::{self, PackageScopeContribution, RFileKind};

use super::evaluation::ScopePhase;

/// R installs this binding in the namespace, not the attached package environment.
/// Keep it separate from package internals exposed by `load_all(export_all=TRUE)`.
static NAMESPACE_RUNTIME_SYMBOLS: std::sync::LazyLock<BTreeSet<String>> =
    std::sync::LazyLock::new(|| BTreeSet::from([".packageName".to_owned()]));

/// Prepared contributions for one canonical query file, independent of cursor position.
#[derive(Default)]
pub(super) struct ScopeContributions<'a> {
    r6: Option<&'a super::r6::PackageClasses>,
    r6_omitted_parent_context: Option<&'a HashSet<Url>>,
    r6_graph_context_truncated: bool,
    immediate_groups: Vec<&'a BTreeSet<String>>,
    /// The package's `R/` top-level names, when the queried file is one of
    /// those sources: its global environment is the namespace they live in.
    /// See [`Self::symbol_for_past_own_binding`].
    own_namespace_names: Option<&'a BTreeSet<String>>,
    imported_names: Option<&'a BTreeMap<String, BTreeSet<String>>>,
    deferred_helper_groups: Vec<&'a BTreeSet<String>>,
    attachment_groups: Vec<&'a BTreeSet<String>>,
    remove_load_all: bool,
    immediate_names: OnceCell<HashSet<&'a str>>,
    deferred_names: OnceCell<HashSet<&'a str>>,
    symbol_uri: OnceCell<Url>,
}

impl<'a> ScopeContributions<'a> {
    /// Select contributions using the canonical package URI, not the client's alias.
    pub(super) fn new(uri: &Url, contribution: Option<&'a PackageScopeContribution>) -> Self {
        let mut selected = Self::default();
        let Some(contrib) = contribution else {
            return selected;
        };
        selected.r6_graph_context_truncated = contrib.r6_graph_context_truncated;
        let Ok(path) = uri.to_file_path() else {
            return selected;
        };

        // Script workspaces have no package root but can still have a profile.
        if rprofile_prelude_applies(&path, contrib) {
            selected.immediate_groups.push(&contrib.rprofile_symbols);
            selected
                .attachment_groups
                .push(&contrib.rprofile_attached_packages);
        }
        // testthat preambles apply in script mode too, so they are selected
        // against their own root before the package-only contributions.
        selected.select_test_preambles(&path, contrib);
        let Some(root) = contrib.workspace_root.as_ref() else {
            return selected;
        };
        selected.remove_load_all = !path.starts_with(root);
        if package_state::is_package_workspace_r_file(&path, root) {
            selected.immediate_groups.push(&contrib.dataset_symbols);
        }
        let kind = package_state::is_r_source_path(&path, root);
        if is_evaluated_in_namespace(&path, root, kind) {
            selected.immediate_groups.push(&NAMESPACE_RUNTIME_SYMBOLS);
        }
        if kind == Some(RFileKind::Source) {
            selected.own_namespace_names = Some(contrib.r_internal_symbols.as_ref());
        }
        if kind.is_some() || package_state::is_dev_context_path(&path, root) {
            selected.r6 = Some(&contrib.r6);
            selected.r6_omitted_parent_context = Some(&contrib.r6_omitted_parent_context);
            selected.immediate_groups.extend([
                contrib.r_internal_symbols.as_ref(),
                contrib.sysdata_symbols.as_ref(),
                contrib.onload_symbols.as_ref(),
            ]);
            selected.imported_names = Some(&contrib.imported_symbols);
        }
        selected
    }

    /// Select testthat's implicit attach and the peer preamble groups for a
    /// test file, against `test_preamble_root` (known in script mode too).
    fn select_test_preambles(&mut self, path: &Path, contrib: &'a PackageScopeContribution) {
        let Some(root) = contrib.test_preamble_root() else {
            return;
        };
        let kind = package_state::is_r_source_path(path, root);
        let Some(is_preamble) = test_preamble_context(path, root, kind) else {
            return;
        };
        self.attachment_groups.push(&contrib.test_attached_packages);
        for (peer, names) in contrib.test_helper_symbols.iter() {
            match preamble_phase(peer, path, is_preamble) {
                Some(ScopePhase::Immediate) => self.immediate_groups.push(names),
                Some(ScopePhase::Deferred) => self.deferred_helper_groups.push(names),
                None => {}
            }
        }
        for (peer, packages) in contrib.test_helper_attached_packages.iter() {
            if preamble_phase(peer, path, is_preamble) == Some(ScopePhase::Immediate) {
                self.attachment_groups.push(packages);
            }
        }
    }

    /// Class lookup uses exactly the same package-context gate as internal names.
    pub(super) fn r6_classes(&self) -> Option<&'a super::r6::PackageClasses> {
        self.r6
    }

    pub(super) fn r6_context_incomplete(&self, uri: &Url) -> bool {
        self.r6_graph_context_truncated
            || self
                .r6_omitted_parent_context
                .is_some_and(|uris| uris.contains(uri))
    }

    /// Iterate strict names without allocating the stream's membership index.
    fn immediate_symbols(&self) -> impl Iterator<Item = &'a String> + '_ {
        self.immediate_groups
            .iter()
            .flat_map(|&names| names.iter())
            .chain(
                self.imported_names
                    .into_iter()
                    .flat_map(|names| names.keys()),
            )
    }

    /// Iterate only definitions that require the completed preamble environment.
    fn deferred_symbols(&self) -> impl Iterator<Item = &'a String> + '_ {
        self.deferred_helper_groups
            .iter()
            .flat_map(|&names| names.iter())
    }

    /// Seed prerequisites before evaluating conditional loaders on the timeline.
    pub(super) fn seed_attached_packages(&self, attached: &mut HashSet<String>) {
        attached.extend(
            self.attachment_groups
                .iter()
                .flat_map(|names| names.iter())
                .cloned(),
        );
    }

    /// Test membership with at most one index build per phase in a stream.
    pub(super) fn contains(&self, name: &str, phase: ScopePhase) -> bool {
        let immediate = self
            .immediate_names
            .get_or_init(|| self.immediate_symbols().map(String::as_str).collect());
        immediate.contains(name)
            || (phase == ScopePhase::Deferred
                && self
                    .deferred_names
                    .get_or_init(|| {
                        self.deferred_symbols()
                            .filter(|name| !immediate.contains(name.as_str()))
                            .map(String::as_str)
                            .collect()
                    })
                    .contains(name))
    }

    /// Return the same synthetic binding used by full scope materialization.
    pub(super) fn symbol_for(&self, name: &str, phase: ScopePhase) -> Option<ScopedSymbol> {
        self.contains(name, phase)
            .then(|| self.synthetic_symbol(Arc::from(name)))
    }

    /// [`Self::symbol_for`] for a function lookup that passed over the queried
    /// file's own top-level binding of `name` because it isn't a function.
    ///
    /// In a package `R/` file that binding is the namespace's, and the
    /// name-only `R/` contribution lists it, so the contribution would hand
    /// back the binding just passed over. It counts here only when something
    /// outside the namespace's own sources provides the name: a NAMESPACE
    /// import, or another group. A second `R/` file binding the same name
    /// can't be told apart, since the contribution carries no file; one
    /// namespace holds one value, and the skipped binding is taken as it.
    pub(super) fn symbol_for_past_own_binding(
        &self,
        name: &str,
        phase: ScopePhase,
    ) -> Option<ScopedSymbol> {
        let Some(own) = self.own_namespace_names.filter(|own| own.contains(name)) else {
            return self.symbol_for(name, phase);
        };
        let elsewhere = self
            .immediate_groups
            .iter()
            .any(|&group| !std::ptr::eq(group, own) && group.contains(name))
            || self
                .imported_names
                .is_some_and(|imports| imports.contains_key(name))
            || (phase == ScopePhase::Deferred
                && self
                    .deferred_helper_groups
                    .iter()
                    .any(|group| group.contains(name)));
        elsewhere.then(|| self.synthetic_symbol(Arc::from(name)))
    }

    /// Materialize after timeline evaluation, preserving local and sourced bindings.
    ///
    /// Contributions retain their existing fallback after `rm()`. Full namespace
    /// imports remain the package library's responsibility. The load-all gate
    /// filters loaded/inherited packages only; attachment projection is unchanged.
    pub(super) fn apply(&self, scope: &mut ScopeAtPosition, phase: ScopePhase) {
        scope.contributions_deferred = phase.is_deferred();
        if self.remove_load_all {
            scope
                .loaded_packages
                .remove(crate::package_library::LOAD_ALL_SENTINEL);
            scope
                .inherited_packages
                .remove(crate::package_library::LOAD_ALL_SENTINEL);
        }
        let deferred = (phase == ScopePhase::Deferred).then(|| self.deferred_symbols());
        for name in self
            .immediate_symbols()
            .chain(deferred.into_iter().flatten())
        {
            let name: Arc<str> = Arc::from(name.as_str());
            scope
                .symbols
                .entry(name.clone())
                .or_insert_with(|| self.synthetic_symbol(name));
        }
        self.seed_attached_packages(&mut scope.inherited_packages);
        self.seed_attached_packages(&mut scope.attached_packages);
    }

    /// Contribution facts carry names, not source locations or function signatures.
    fn synthetic_symbol(&self, name: Arc<str>) -> ScopedSymbol {
        ScopedSymbol {
            defined_end_column: crate::utf16::utf16_len(&name),
            name,
            kind: SymbolKind::Variable,
            source_uri: self
                .symbol_uri
                .get_or_init(|| Url::parse(PACKAGE_INTERNAL_URI).unwrap())
                .clone(),
            defined_line: 0,
            defined_column: 0,
            signature: None,
            is_declared: false,
        }
    }
}

/// testthat evaluates package tests in a child of the namespace. Other test
/// frameworks and dev-context scripts only get the existing package contribution
/// approximation, not what is certain only inside the namespace.
fn is_evaluated_in_namespace(path: &Path, root: &Path, kind: Option<RFileKind>) -> bool {
    kind == Some(RFileKind::Source)
        || (kind == Some(RFileKind::Test) && path.starts_with(root.join("tests").join("testthat")))
}

/// What a file of the package under development sees ahead of R's default
/// packages, for a name that those export too.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum NamespaceBinding<'a> {
    /// Defined in the package's own code.
    Own,
    /// Named by `importFrom()`, for each of these packages.
    ImportedFrom(&'a BTreeSet<String>),
    /// Not found by name. These packages are imported whole.
    PerhapsFrom(&'a BTreeSet<String>),
}

/// `None` for a file that isn't evaluated in the package's namespace. There, as
/// in a vignette, R looks in the attached packages first.
pub(crate) fn namespace_binding<'a>(
    uri: &Url,
    contribution: &'a PackageScopeContribution,
    name: &str,
) -> Option<NamespaceBinding<'a>> {
    let root = contribution.workspace_root.as_ref()?;
    let path = uri.to_file_path().ok()?;
    if !is_evaluated_in_namespace(&path, root, package_state::is_r_source_path(&path, root)) {
        return None;
    }
    let own = [
        &contribution.r_internal_symbols,
        &contribution.onload_symbols,
    ];
    Some(if own.iter().any(|names| names.contains(name)) {
        NamespaceBinding::Own
    } else if let Some(packages) = contribution.imported_symbols.get(name) {
        NamespaceBinding::ImportedFrom(packages)
    } else {
        NamespaceBinding::PerhapsFrom(&contribution.full_imports)
    })
}

/// Candidate origins for an already-resolved synthetic helper binding, newest
/// first. Shares the contribution selector's directory, own-file, source-order,
/// and hoisting gates. Names remain location-free on diagnostic hot paths;
/// interactive consumers recover provenance only for the requested name.
pub(crate) fn test_helper_sources_for_symbol<'a>(
    uri: &Url,
    deferred: bool,
    contribution: &'a PackageScopeContribution,
    name: &'a str,
) -> impl Iterator<Item = &'a Path> {
    let context = uri.to_file_path().ok().and_then(|path| {
        let root = contribution.test_preamble_root()?;
        let is_preamble =
            test_preamble_context(&path, root, package_state::is_r_source_path(&path, root))?;
        Some((path, is_preamble))
    });
    contribution
        .test_helper_symbols
        .iter()
        .rev()
        .filter_map(move |(peer, names)| {
            let (path, is_preamble) = context.as_ref()?;
            let phase = preamble_phase(peer, path, *is_preamble)?;
            (names.contains(name) && (phase == ScopePhase::Immediate || deferred))
                .then_some(peer.as_path())
        })
}

/// Classify a query using the same package-layout gate for visibility and origin.
fn test_preamble_context(path: &Path, root: &Path, kind: Option<RFileKind>) -> Option<bool> {
    (kind == Some(RFileKind::Test) && package_state::is_testthat_or_testit_test(path, root)).then(
        || {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(package_state::is_test_preamble_filename)
        },
    )
}

/// Classify a peer by testthat's same-directory, byte-lexicographic source order.
/// Own entries never lend; tests see all peers immediately, while a preamble sees
/// later helpers/setups only through a deferred symbol lookup.
fn preamble_phase(peer: &Path, query: &Path, query_is_preamble: bool) -> Option<ScopePhase> {
    if peer == query || peer.parent() != query.parent() {
        None
    } else {
        Some(ScopePhase::from_deferred(query_is_preamble && peer > query))
    }
}

/// Whether a profile applies, including script mode without a package root.
/// Package-mode withholding uses the profile root, matching profile discovery.
pub(crate) fn rprofile_prelude_applies(path: &Path, contrib: &PackageScopeContribution) -> bool {
    let Some(root) = contrib.rprofile_root.as_ref() else {
        return false;
    };
    path.starts_with(root)
        && !(contrib.workspace_root.is_some()
            && package_state::rprofile_withheld_in_package_mode(path, root))
}
