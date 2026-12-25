//! Memoized child scopes a parent walk has already merged.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

use super::{ParentPrefix, ScopeAtPosition};

/// The forward-child memo entries whose symbols already reached the
/// [`ParentPrefix`] that one parent walk is building, linked to the enclosing
/// walks.
///
/// Every caller of a hub that `source()`s the hub gets the same memoized scope
/// back. Copying that scope into each caller's frame, and from there into the
/// prefix, made one walk cost callers times hub symbols.
///
/// # Why a frame may leave names out
///
/// An ordinary parent walk is first-wins: once a name is in the prefix, no
/// later parent changes its binding, and nothing removes it. So a frame of
/// the walk can leave out a name the prefix already holds, as long as nothing
/// but that name's own entry depends on it. That holds because:
///
/// - The frame's scope goes nowhere but into the prefixes of the enclosing
///   walks. Forward children receive the frame's packages, never its symbols,
///   and start their own chain of walks. The standalone cache never stores a
///   frame of a parent walk.
/// - Every event that touches symbols (definitions, `rm()`, declarations,
///   fallback projection, source batches) acts on each name by itself. None
///   of them changes packages, attached environments or another name.
///
/// Names are left out only once they are seen in the prefix. A name that a
/// filter dropped on the way (a caller's own binding, a removal, a
/// declaration-only caller) stays in the remainder and is merged again.
///
/// The files of a settled entry can be left out as well: `chain` is read by
/// first occurrence and `visible_positions` merges by maximum. Package state,
/// attached environments and removals are always merged. Later `source()` calls
/// in the frame receive the packages, and a later attach replaces bindings in
/// an attached environment, so neither is first-wins.
///
/// Skipping these merges resolves the same frames in the same order, so it
/// spends the same depth and cyclic work budget.
///
/// Not used for execution-order creator queries, where a later parent can
/// remove a name from the prefix.
#[derive(Default)]
pub(super) struct MergedExports<'a> {
    outer: Option<&'a MergedExports<'a>>,
    /// What is left to merge of each settled entry, keyed by its address.
    settled: RefCell<HashMap<usize, Settled>>,
    /// Entries merged since the last [`Self::settle`].
    pending: RefCell<Vec<Arc<ScopeAtPosition>>>,
}

struct Settled {
    /// Keeps the entry alive, so that its address stays unique.
    _export: Arc<ScopeAtPosition>,
    rest: Arc<ScopeAtPosition>,
}

impl<'a> MergedExports<'a> {
    pub(super) fn within(outer: Option<&'a MergedExports<'a>>) -> Self {
        Self {
            outer,
            ..Self::default()
        }
    }

    /// The part of `export` that a frame of this walk still has to merge:
    /// `export` itself until this walk or an enclosing one has settled it.
    pub(super) fn remaining(&self, export: &Arc<ScopeAtPosition>) -> Arc<ScopeAtPosition> {
        #[cfg(test)]
        if tests::KEEP_FULL_EXPORTS.get() {
            return export.clone();
        }
        let key = Arc::as_ptr(export) as usize;
        let mut walk = Some(self);
        while let Some(exports) = walk {
            if let Some(settled) = exports.settled.borrow().get(&key) {
                return settled.rest.clone();
            }
            walk = exports.outer;
        }
        self.pending.borrow_mut().push(export.clone());
        export.clone()
    }

    /// Record that `prefix` now holds what the last parent's frame merged. The
    /// enclosing walk records the same entries once its own frame, which this
    /// walk's prefix flows into, has been merged.
    pub(super) fn settle(&self, prefix: &ParentPrefix) {
        for export in self.pending.borrow_mut().drain(..) {
            if let Some(outer) = self.outer {
                outer.pending.borrow_mut().push(export.clone());
            }
            self.settled
                .borrow_mut()
                .entry(Arc::as_ptr(&export) as usize)
                .or_insert_with(|| Settled {
                    rest: Arc::new(rest_of(&export, prefix)),
                    _export: export,
                });
        }
    }
}

/// `export` without the names `prefix` holds and without its files.
fn rest_of(export: &ScopeAtPosition, prefix: &ParentPrefix) -> ScopeAtPosition {
    // Destructure so that a new field must be classified here.
    let ScopeAtPosition {
        symbols,
        contributions_deferred,
        named_search_path,
        removed_names,
        chain: _,
        parent_prefix_symbol_names,
        visible_positions: _,
        depth_exceeded,
        inherited_packages,
        loaded_packages,
        attached_packages,
        targets_only_loaded_packages,
        targets_only_attached_packages,
        package_origins,
        namespace_import_aliases,
    } = export;
    ScopeAtPosition {
        symbols: symbols
            .iter()
            .filter(|(name, _)| {
                // The forward merge drops inherited and projected names.
                !prefix.symbols.contains_key(*name)
                    && !parent_prefix_symbol_names.contains(*name)
                    && !named_search_path.is_projected(name)
            })
            .map(|(name, symbol)| (name.clone(), symbol.clone()))
            .collect(),
        chain: Vec::new(),
        visible_positions: HashMap::new(),
        parent_prefix_symbol_names: Default::default(),
        contributions_deferred: *contributions_deferred,
        named_search_path: named_search_path.clone(),
        removed_names: removed_names.clone(),
        depth_exceeded: depth_exceeded.clone(),
        inherited_packages: inherited_packages.clone(),
        loaded_packages: loaded_packages.clone(),
        attached_packages: attached_packages.clone(),
        targets_only_loaded_packages: targets_only_loaded_packages.clone(),
        targets_only_attached_packages: targets_only_attached_packages.clone(),
        package_origins: package_origins.clone(),
        namespace_import_aliases: namespace_import_aliases.clone(),
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::collections::HashSet;
    use std::fmt::Write;

    use proptest::prelude::*;
    use tower_lsp::lsp_types::Url;

    use super::*;
    use crate::cross_file::config::BackwardDependencyMode;
    use crate::cross_file::dependency::DependencyGraph;
    use crate::cross_file::scope::{
        ParentPrefixCache, ScopeArtifacts, ScopeStream, ScopedSymbol, SymbolKind,
        compute_artifacts_with_metadata, extend_visible_positions, scope_at_position_with_graph,
        scope_at_position_with_graph_cached, take_entries_copied,
    };
    use crate::cross_file::types::CrossFileMetadata;

    thread_local! {
        /// Makes [`MergedExports::remaining`] return every entry whole, which
        /// is what each caller merged before entries were trimmed.
        pub(super) static KEEP_FULL_EXPORTS: Cell<bool> = const { Cell::new(false) };
    }

    /// Run `resolve` with whole entries, then with trimmed ones. Returns both
    /// results and the entries each copied.
    fn whole_and_trimmed<T>(mut resolve: impl FnMut() -> T) -> [(T, u64); 2] {
        [true, false].map(|whole| {
            KEEP_FULL_EXPORTS.set(whole);
            take_entries_copied();
            let result = resolve();
            KEEP_FULL_EXPORTS.set(false);
            (result, take_entries_copied())
        })
    }

    /// More cases for a longer hunt: `PROPTEST_CASES=5000 cargo test ...`.
    fn config(cases: u32) -> ProptestConfig {
        let mut config = ProptestConfig::with_cases(cases);
        config.failure_persistence = None;
        if let Some(cases) = std::env::var("PROPTEST_CASES")
            .ok()
            .and_then(|v| v.parse().ok())
        {
            config.cases = cases;
        }
        config
    }

    fn first_seen(chain: &[Url]) -> Vec<Url> {
        let mut seen = HashSet::new();
        chain
            .iter()
            .filter(|uri| seen.insert(*uri))
            .cloned()
            .collect()
    }

    // ---- The structure alone, against plain first-wins maps ----

    #[derive(Debug, Clone)]
    enum Op {
        Define(u8),
        Remove(u8),
        /// Merge an export's symbols and files.
        Source(usize),
        /// Merge only its files, as a `sys.source()` into its own environment.
        SourceElsewhere(usize),
    }

    /// One caller: its own callers, then its timeline.
    #[derive(Debug, Clone)]
    struct Frame {
        callers: Vec<Frame>,
        ops: Vec<Op>,
        /// A name the prefix filters from this frame.
        filtered: u8,
        declarations_only: bool,
    }

    const NAMES: u8 = 12;
    const EXPORTS: usize = 4;

    fn frame() -> impl Strategy<Value = Frame> {
        let op = prop_oneof![
            2 => (0..NAMES).prop_map(Op::Define),
            1 => (0..NAMES).prop_map(Op::Remove),
            4 => (0..EXPORTS).prop_map(Op::Source),
            1 => (0..EXPORTS).prop_map(Op::SourceElsewhere),
        ];
        let ops = prop::collection::vec(op, 0..6);
        let parts = (ops, 0..NAMES * 2, prop::bool::weighted(0.15));
        let leaf = parts.prop_map(|(ops, filtered, declarations_only)| Frame {
            callers: Vec::new(),
            ops,
            filtered,
            declarations_only,
        });
        leaf.prop_recursive(3, 40, 5, |inner| {
            (inner.clone(), prop::collection::vec(inner, 0..5))
                .prop_map(|(frame, callers)| Frame { callers, ..frame })
        })
    }

    fn symbol(name: u8, file: &str, line: u32) -> (Arc<str>, ScopedSymbol) {
        let name: Arc<str> = Arc::from(format!("v{name}"));
        let symbol = ScopedSymbol {
            name: name.clone(),
            kind: SymbolKind::Variable,
            source_uri: Url::parse(&format!("file:///{file}.R")).unwrap(),
            defined_line: line,
            defined_column: 0,
            defined_end_column: 1,
            signature: None,
            is_declared: line.is_multiple_of(3),
        };
        (name, symbol)
    }

    fn export(index: usize, names: &[u8]) -> Arc<ScopeAtPosition> {
        let file = format!("hub{index}");
        let uri = Url::parse(&format!("file:///{file}.R")).unwrap();
        Arc::new(ScopeAtPosition {
            symbols: names
                .iter()
                .map(|&name| symbol(name, &file, u32::from(name)))
                .collect(),
            chain: vec![uri.clone(), Url::parse("file:///config.R").unwrap()],
            visible_positions: HashMap::from([(uri, (u32::MAX, 0))]),
            ..Default::default()
        })
    }

    fn walk(
        frames: &[Frame],
        outer: Option<&MergedExports<'_>>,
        exports: &[Arc<ScopeAtPosition>],
        line: &mut u32,
    ) -> ParentPrefix {
        let mut prefix = ParentPrefix::default();
        let merged = MergedExports::within(outer);
        for frame in frames {
            *line += 1;
            let own = format!("caller{line}");
            let mut scope = walk(&frame.callers, Some(&merged), exports, line);
            for op in &frame.ops {
                match op {
                    Op::Define(name) => {
                        let (name, symbol) = symbol(*name, &own, *line);
                        scope.symbols.insert(name, symbol);
                    }
                    Op::Remove(name) => {
                        scope.symbols.remove(format!("v{name}").as_str());
                    }
                    Op::Source(index) | Op::SourceElsewhere(index) => {
                        let export = merged.remaining(&exports[*index]);
                        if matches!(op, Op::Source(_)) {
                            for (name, symbol) in &export.symbols {
                                let slot = scope.symbols.entry(name.clone());
                                slot.or_insert_with(|| symbol.clone());
                            }
                        }
                        scope.chain.extend(export.chain.iter().cloned());
                        extend_visible_positions(
                            &mut scope.visible_positions,
                            &export.visible_positions,
                        );
                    }
                }
            }
            for (name, symbol) in scope.symbols {
                let filtered = name.as_ref() == format!("v{}", frame.filtered);
                if !filtered && (!frame.declarations_only || symbol.is_declared) {
                    prefix.symbols.entry(name).or_insert(symbol);
                }
            }
            prefix.chain.extend(scope.chain);
            extend_visible_positions(&mut prefix.visible_positions, &scope.visible_positions);
            merged.settle(&prefix);
        }
        prefix
    }

    proptest! {
        #![proptest_config(config(256))]

        #[test]
        fn trimmed_walks_match_plain_first_wins_maps(
            frames in prop::collection::vec(frame(), 1..7),
            exports in prop::collection::vec(prop::collection::vec(0..NAMES, 0..10), EXPORTS),
        ) {
            let exports: Vec<_> =
                exports.iter().enumerate().map(|(i, names)| export(i, names)).collect();
            let [(whole, _), (trimmed, _)] =
                whole_and_trimmed(|| walk(&frames, None, &exports, &mut 0));
            prop_assert_eq!(whole.symbols, trimmed.symbols);
            prop_assert_eq!(first_seen(&whole.chain), first_seen(&trimmed.chain));
            prop_assert_eq!(whole.visible_positions, trimmed.visible_positions);
        }
    }

    // ---- The resolver, against itself with whole entries ----

    /// One R statement, picked by `kind`, on file `f`, name `v` and package `p`.
    fn statement(kind: u8, f: usize, v: u8, line: usize) -> String {
        let p = ["splines", "stats4", "pacman"][usize::from(v) % 3];
        match kind {
            0..=11 => format!("source(\"f{f}.R\")"),
            12 => format!("source(\"f{f}.R\", local = TRUE)"),
            13 => format!("local({{\n  source(\"f{f}.R\", local = TRUE)\n  v{v}\n}})"),
            14 => format!("g{line} <- function() {{\n  source(\"f{f}.R\")\n  v{v}\n}}"),
            15 => format!("sys.source(\"f{f}.R\", envir = new.env())"),
            16 => format!("sys.source(\"f{f}.R\", envir = globalenv())"),
            17 => format!("if (interactive()) source(\"f{f}.R\")"),
            18 => format!("for (i in 1:2) source(\"f{f}.R\")"),
            19 => format!("targets::tar_source(\"f{f}.R\")"),
            20..=24 => format!("v{v} <- {line}"),
            25 => format!("v{v} <- function(a, b = {line}) a"),
            26 => format!("local({{\n  v{v} <<- {line}\n}})"),
            27 | 28 => format!("rm(v{v})"),
            29 => format!("rm(v{v}, envir = .GlobalEnv)"),
            30 => "rm(list = ls())".to_owned(),
            31 | 32 => format!("library({p})"),
            33 => format!("if (require({p})) print(v{v})"),
            34 => format!("loadNamespace(\"{p}\")"),
            35 => "p_load(grid)".to_owned(),
            36 => format!("h{line} <- function() {{\n  library({p})\n  v{v}\n}}"),
            37 => format!("import::from({p}, v{v}, .into = \"env{}\")", v % 2),
            38 => format!("import::here(v{v}, .from = {p})"),
            39 => format!("box::use(v{v} = {p})"),
            40 => format!("if (exists(\"v{v}\")) print(v{v})"),
            41 => format!("# raven: var v{v}"),
            42 => format!("# raven: func v{v}"),
            43 => format!("shiny::observe({{\n  library({p})\n  v{v}\n}})"),
            44 => format!("k{line} <- function(v{v}) {{\n  v{v}\n}}"),
            _ => format!("print(v{v})"),
        }
    }

    const STATEMENT_KINDS: u8 = 46;

    /// A header choice, then `(kind, file, name)` statements.
    type File = (u8, Vec<(u8, u8, u8)>);

    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Shape {
        /// Every file but the last three sources the last one (a hub) and then
        /// the one before it (the leaf whose parent walk meets the hub again
        /// and again), each in a random way.
        Hub,
        /// Files source higher-numbered files.
        Acyclic,
        /// Files source any file.
        Cyclic,
    }

    #[derive(Debug, Clone)]
    struct Project {
        files: Vec<File>,
        shape: Shape,
        max_depth: usize,
    }

    fn project() -> impl Strategy<Value = Project> {
        let statements = prop::collection::vec((0..STATEMENT_KINDS, any::<u8>(), 0..7u8), 1..9);
        prop_oneof![4 => Just(Shape::Hub), 3 => Just(Shape::Acyclic), 1 => Just(Shape::Cyclic)]
            .prop_flat_map(move |shape| {
                let cyclic = shape == Shape::Cyclic;
                let files = if cyclic { 3..5usize } else { 6..10 };
                let depth = prop_oneof![Just(4usize), Just(5), Just(if cyclic { 6 } else { 20 })];
                let files = prop::collection::vec((any::<u8>(), statements.clone()), files);
                (files, depth).prop_map(move |(files, max_depth)| Project {
                    files,
                    shape,
                    max_depth,
                })
            })
    }

    impl Project {
        fn sources(&self) -> Vec<String> {
            let count = self.files.len();
            let file = |i: usize, (header, statements): &File| {
                let mut code = match header {
                    0..=19 => "# raven: standalone\n".to_owned(),
                    20..=49 => {
                        format!("# raven: sourced-by f{}.R\n", usize::from(*header) % count)
                    }
                    _ => String::new(),
                };
                let calls_hub = self.shape == Shape::Hub && i + 3 < count;
                let (hub, leaf) = (count - 1, count - 2);
                if calls_hub {
                    writeln!(code, "{}", statement(header % 20, hub, 0, 90)).unwrap();
                }
                for (line, &(kind, target, name)) in statements.iter().enumerate() {
                    let target = usize::from(target);
                    let target = if self.shape == Shape::Cyclic {
                        target % count
                    } else if i + 1 < count {
                        // Biased to the last files, which become hubs.
                        (i + 1 + target % (count - i - 1)).max(count.saturating_sub(target % 4 + 1))
                    } else if kind < 20 {
                        writeln!(code, "v{name} <- {line}").unwrap();
                        continue;
                    } else {
                        0
                    };
                    writeln!(code, "{}", statement(kind, target, name, line)).unwrap();
                }
                if calls_hub {
                    writeln!(code, "{}", statement(header / 20, leaf, 1, 91)).unwrap();
                }
                code
            };
            self.files
                .iter()
                .enumerate()
                .map(|(i, f)| file(i, f))
                .collect()
        }
    }

    type Resolved = Vec<(String, String)>;

    /// Every file's scope at the start, inside each kind of body, and at EOF,
    /// through each entry point.
    fn resolve_everywhere(
        sources: &[(Url, String)],
        artifacts: &HashMap<Url, Arc<ScopeArtifacts>>,
        metadata: &HashMap<Url, Arc<CrossFileMetadata>>,
        graph: &DependencyGraph,
        root: &Url,
        max_depth: usize,
    ) -> Resolved {
        let get_artifacts = |uri: &Url| artifacts.get(uri).cloned();
        let get_metadata = |uri: &Url| metadata.get(uri).cloned();
        let base = HashSet::from(["print".to_owned()]);
        let mode = BackwardDependencyMode::Auto;
        let mut out = Resolved::new();
        let mut record = |label: String, mut scope: ScopeAtPosition| {
            scope.chain = first_seen(&scope.chain);
            if label.starts_with("stream") {
                // A stream walks its direct sources in hash order.
                scope.chain.sort_unstable();
                scope.depth_exceeded.sort_unstable();
            }
            out.push((label, scope.equivalence_fingerprint()));
        };
        for (uri, code) in sources {
            let mut positions = vec![(0, 0), (u32::MAX, u32::MAX)];
            // Lines indented by two sit inside a function or local() body.
            let inside = |line: &&str| line.starts_with("  ");
            positions.extend(
                (0..)
                    .zip(code.lines())
                    .filter(|(_, l)| inside(l))
                    .map(|(n, _)| (n, 3)),
            );
            let point_cache = &mut ParentPrefixCache::new();
            let stream_cache = RefCell::new(ParentPrefixCache::new());
            for (line, column) in positions {
                let at = format!("{uri} {line}:{column}");
                let point = scope_at_position_with_graph(
                    uri,
                    line,
                    column,
                    &get_artifacts,
                    &get_metadata,
                    graph,
                    Some(root),
                    max_depth,
                    &base,
                    true,
                    mode,
                    &|| false,
                    None,
                    None,
                );
                record(format!("point {at}"), point);
                let cached = scope_at_position_with_graph_cached(
                    uri,
                    line,
                    column,
                    &get_artifacts,
                    &get_metadata,
                    graph,
                    Some(root),
                    max_depth,
                    &base,
                    true,
                    mode,
                    &|| false,
                    point_cache,
                    None,
                    None,
                );
                record(format!("cached {at}"), cached);
                let mut stream = ScopeStream::new(
                    uri,
                    &get_artifacts,
                    &get_metadata,
                    graph,
                    Some(root),
                    max_depth,
                    &base,
                    true,
                    mode,
                    &|| false,
                    &stream_cache,
                    None,
                    None,
                )
                .unwrap();
                stream.advance_to(line, column);
                record(format!("stream {at}"), stream.snapshot());
            }
        }
        out
    }

    /// Resolve `sources` (written to disk, which batches and path resolution
    /// read) both ways. Returns the entries each way copied.
    fn assert_trimming_changes_nothing(sources: &[String], max_depth: usize) -> [u64; 2] {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path().canonicalize().unwrap();
        let root = Url::from_directory_path(&dir).unwrap();
        let sources: Vec<(Url, String)> = sources
            .iter()
            .enumerate()
            .map(|(i, code)| {
                std::fs::write(dir.join(format!("f{i}.R")), code).unwrap();
                (root.join(&format!("f{i}.R")).unwrap(), code.clone())
            })
            .collect();
        let contents: HashMap<_, _> = sources.iter().cloned().collect();
        let (mut artifacts, mut metadata) = (HashMap::new(), HashMap::new());
        let mut graph = DependencyGraph::new();
        for (uri, code) in &sources {
            let tree = crate::parser_pool::with_parser(|p| p.parse(code, None)).unwrap();
            let mut meta = crate::cross_file::extract_metadata_with_tree(code, Some(&tree));
            crate::cross_file::enrich_selective_import_resolutions(&mut meta, uri, Some(&root));
            crate::cross_file::tar_source::finalize_tar_source_requests(
                &mut meta,
                uri,
                Some(&root),
            );
            let file = compute_artifacts_with_metadata(uri, &tree, code, Some(&meta));
            graph.update_file(uri, &meta, Some(&root), |parent| {
                contents.get(parent).cloned()
            });
            artifacts.insert(uri.clone(), Arc::new(file));
            metadata.insert(uri.clone(), Arc::new(meta));
        }
        let [(whole, whole_copied), (trimmed, trimmed_copied)] = whole_and_trimmed(|| {
            resolve_everywhere(&sources, &artifacts, &metadata, &graph, &root, max_depth)
        });
        for ((label, whole), (_, trimmed)) in whole.iter().zip(&trimmed) {
            assert_eq!(whole, trimmed, "{label} in {:#?}", contents);
        }
        [whole_copied, trimmed_copied]
    }

    /// Random projects over every statement that can touch a frame's symbols.
    #[test]
    fn trimming_changes_no_resolved_scope() {
        let mut copied = [0u64; 2];
        let mut trimmed_projects = 0;
        let mut runner = proptest::test_runner::TestRunner::new(config(64));
        let copied_cell = RefCell::new((&mut copied, &mut trimmed_projects));
        runner
            .run(&project(), |project| {
                let [whole, trimmed] =
                    assert_trimming_changes_nothing(&project.sources(), project.max_depth);
                let mut totals = copied_cell.borrow_mut();
                totals.0[0] += whole;
                totals.0[1] += trimmed;
                *totals.1 += u32::from(trimmed < whole);
                Ok(())
            })
            .unwrap();
        // Otherwise the comparison above compared a walk with itself.
        assert!(
            trimmed_projects >= 10,
            "only {trimmed_projects} projects trimmed anything"
        );
        assert!(copied[1] < copied[0], "{copied:?}");
    }

    /// The shapes most likely to defeat first-wins, without waiting for a
    /// random project to find them. `f0.R` is the leaf every caller sources
    /// after the hub `f1.R`; the third caller on is trimmed.
    #[test]
    fn later_callers_that_change_hub_names_keep_their_effect() {
        // The leaf's last caller also sources `f7.R`, whose `p_load()` works
        // only while the hub's `pacman` is attached.
        let hub = "v0 <- 1\nv1 <- function(a) a\nimport::from(stats4, v5, .into = \"env\")\n\
                   library(splines)\nlibrary(pacman)\n";
        let plain = "source(\"f1.R\")\nsource(\"f0.R\")\n";
        let callers = [
            "source(\"f1.R\")\nrm(v0)\nsource(\"f0.R\")\n",
            "v0 <- 9\nsource(\"f1.R\")\nsource(\"f0.R\")\n",
            "source(\"f1.R\")\nv1 <- 3\nrm(v1)\nv2 <- 4\nsource(\"f0.R\")\n",
            "sys.source(\"f1.R\", envir = new.env())\nsource(\"f0.R\")\n",
            "source(\"f1.R\")\nsys.source(\"f0.R\", envir = new.env())\n",
            "local({\n  source(\"f1.R\", local = TRUE)\n  source(\"f0.R\", local = TRUE)\n})\n",
            "h <- function() {\n  source(\"f1.R\")\n  source(\"f0.R\")\n}\n",
            "import::from(splines, v0, v5, .into = \"env\")\nsource(\"f1.R\")\nsource(\"f0.R\")\n",
            "source(\"f1.R\")\nsource(\"f7.R\")\nsource(\"f0.R\")\n",
            "library(stats4)\nsource(\"f1.R\")\nsource(\"f0.R\")\n",
            "source(\"f1.R\")\ntargets::tar_source(\"f0.R\")\n",
            "targets::tar_source(\"f1.R\")\nsource(\"f0.R\")\n",
        ];
        for caller in callers {
            // What the walk holds of the hub before `caller`: all of it, all but
            // two names, or none of its names and packages.
            for first in [
                plain,
                "source(\"f1.R\")\nrm(v0, v1)\nsource(\"f0.R\")\n",
                "source(\"f1.R\")\nsys.source(\"f0.R\", envir = new.env())\n",
            ] {
                let leaf = "f <- function() {\n  v0\n}\nv0\n";
                let files = [
                    leaf,
                    hub,
                    first,
                    first,
                    first,
                    caller,
                    caller,
                    "p_load(grid)\n",
                    caller,
                ];
                let files = files.map(str::to_owned);
                for depth in [3, 4, 20] {
                    assert_trimming_changes_nothing(&files, depth);
                }
            }
        }
    }
}
