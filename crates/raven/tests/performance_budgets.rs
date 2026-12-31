//! Time-budget regression tests for Raven.
//!
//! These tests assert that key operations complete within wall-clock thresholds.
//! They are gated behind `#[cfg(not(debug_assertions))]` because debug-mode
//! timings are not meaningful.
//!
//! Run with: `cargo test --release -p raven --features test-support --test performance_budgets`
//!
//! CI adaptation: when the `CI` environment variable is set, thresholds are
//! multiplied by a relaxation factor (default 3×, configurable via
//! `RAVEN_PERF_CI_FACTOR`).

// Only compile in release mode — debug timings are meaningless.
#![cfg(not(debug_assertions))]

use std::sync::Arc;
use std::time::{Duration, Instant};

// ---------------------------------------------------------------------------
// Harness helpers
// ---------------------------------------------------------------------------

/// Run `f` three times and return the median duration.
///
/// Using the median (rather than the mean) reduces the impact of outliers
/// caused by OS scheduling jitter, page faults on first access, etc.
fn median_of_3<F: FnMut()>(mut f: F) -> Duration {
    let mut times = [Duration::ZERO; 3];
    for t in &mut times {
        let start = Instant::now();
        f();
        *t = start.elapsed();
    }
    times.sort();
    times[1]
}

/// Compute the CI relaxation factor from explicit env var values.
///
/// - When `ci` is `Some(non-empty)`, returns the parsed `factor` (default **3.0**).
/// - Otherwise returns **1.0** (no relaxation).
fn ci_factor_from(ci: Option<&str>, factor: Option<&str>) -> f64 {
    let is_ci = ci.map(|v| !v.is_empty()).unwrap_or(false);

    if is_ci {
        factor
            .and_then(|v| v.parse::<f64>().ok())
            .filter(|&f| f >= 1.0)
            .unwrap_or(3.0)
    } else {
        1.0
    }
}

/// Return the CI relaxation factor for time-budget thresholds.
///
/// - When `CI` is set (to any non-empty value), returns the value of
///   `RAVEN_PERF_CI_FACTOR` (default **3.0**).
/// - Otherwise returns **1.0** (no relaxation).
fn ci_factor() -> f64 {
    ci_factor_from(
        std::env::var("CI").ok().as_deref(),
        std::env::var("RAVEN_PERF_CI_FACTOR").ok().as_deref(),
    )
}

/// Assert that `measured` is within `budget_ms × ci_factor()`.
///
/// Panics with a descriptive message that includes:
/// - the label identifying the operation,
/// - the measured time,
/// - the effective threshold,
/// - whether CI relaxation was applied.
fn assert_within_budget(label: &str, measured: Duration, budget_ms: u64) {
    let factor = ci_factor();
    let threshold = Duration::from_secs_f64(budget_ms as f64 * factor / 1000.0);
    let ci_note = if factor > 1.0 {
        format!(" (CI relaxation {factor:.1}× applied)")
    } else {
        String::new()
    };

    assert!(
        measured <= threshold,
        "Time budget exceeded for '{label}': \
         measured {measured:.1?}, threshold {threshold:.1?} \
         (base {budget_ms}ms × {factor:.1}){ci_note}",
    );
}

// ---------------------------------------------------------------------------
// Harness self-tests
// ---------------------------------------------------------------------------

#[test]
fn median_of_3_calls_f_exactly_3_times() {
    let mut count = 0u32;
    let _ = median_of_3(|| {
        count += 1;
    });
    assert_eq!(count, 3, "median_of_3 should call f exactly 3 times");
}

#[test]
fn median_of_3_returns_middle_duration() {
    // We can't control exact wall-clock durations, but we can verify the
    // sort-and-pick-middle logic by checking that the result is bounded
    // between the fastest and slowest of three no-op calls.
    let result = median_of_3(|| {
        // no-op — all three durations should be very close to zero
    });
    // The median of three near-zero durations should itself be near zero.
    assert!(
        result < Duration::from_millis(50),
        "median of three no-ops should be < 50ms, got {result:?}"
    );
}

#[test]
fn ci_factor_is_1_when_ci_unset() {
    let factor = ci_factor_from(None, None);
    assert!(
        (factor - 1.0).abs() < f64::EPSILON,
        "ci_factor should be 1.0 when CI is unset, got {factor}"
    );
}

#[test]
fn ci_factor_is_3_when_ci_set_without_custom_factor() {
    let factor = ci_factor_from(Some("true"), None);
    assert!(
        (factor - 3.0).abs() < f64::EPSILON,
        "ci_factor should be 3.0 when CI is set without custom factor, got {factor}"
    );
}

#[test]
fn ci_factor_uses_custom_value() {
    let factor = ci_factor_from(Some("true"), Some("5.0"));
    assert!(
        (factor - 5.0).abs() < f64::EPSILON,
        "ci_factor should use custom value, got {factor}"
    );
}

#[test]
fn ci_factor_ignores_invalid_custom_value() {
    let factor = ci_factor_from(Some("true"), Some("not_a_number"));
    assert!(
        (factor - 3.0).abs() < f64::EPSILON,
        "ci_factor should fall back to 3.0 for invalid value, got {factor}"
    );
}

#[test]
fn ci_factor_rejects_factor_below_1() {
    let factor = ci_factor_from(Some("true"), Some("0.5"));
    assert!(
        (factor - 3.0).abs() < f64::EPSILON,
        "ci_factor should reject factor < 1.0, got {factor}"
    );
}

#[test]
fn assert_within_budget_passes_for_fast_op() {
    let measured = Duration::from_micros(100);
    // Should not panic: 100µs is well within 5ms.
    assert_within_budget("trivial_op", measured, 5);
}

#[test]
#[should_panic(expected = "Time budget exceeded")]
fn assert_within_budget_panics_for_slow_op() {
    let measured = Duration::from_secs(1);
    // 1s is way over a 5ms budget.
    assert_within_budget("slow_op", measured, 5);
}

#[test]
fn assert_within_budget_message_includes_details() {
    let measured = Duration::from_millis(100);
    let result = std::panic::catch_unwind(|| {
        assert_within_budget("test_op", measured, 1);
    });
    let err = result.expect_err("should have panicked");
    let msg = err
        .downcast_ref::<String>()
        .map(|s| s.as_str())
        .unwrap_or("");
    assert!(msg.contains("test_op"), "message should contain label");
    assert!(
        msg.contains("threshold"),
        "message should contain 'threshold'"
    );
    assert!(
        msg.contains("base 1ms"),
        "message should contain base budget"
    );
}

// ---------------------------------------------------------------------------
// Time-budget tests for real operations
// Requirements: 2.1
// ---------------------------------------------------------------------------

use std::collections::{HashMap, HashSet};
use std::fmt::Write;
use tower_lsp::lsp_types::{Position, Range, TextDocumentContentChangeEvent};
use tree_sitter::Parser;
use url::Url;

use raven::test_utils::fixture_workspace::{FixtureConfig, create_fixture_workspace};
use raven::{
    file_type::FileType,
    handlers::{DiagCancelToken, diagnostics},
    state::{Document, WorldState},
};

/// Create a tree-sitter parser configured for R.
fn make_r_parser() -> Parser {
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_r::LANGUAGE.into())
        .expect("Failed to set R language for tree-sitter");
    parser
}

/// Generate a synthetic R file of approximately `target_bytes` size.
fn generate_r_code_of_size(target_bytes: usize) -> String {
    let mut content = String::new();
    let mut func_idx = 0;

    // Each function block is roughly 120 bytes
    while content.len() < target_bytes {
        writeln!(
            content,
            r#"func_{} <- function(x, y = {}) {{
    result <- x + y * {}
    if (is.na(result)) {{
        return(NULL)
    }}
    result
}}
"#,
            func_idx,
            func_idx + 1,
            func_idx + 1
        )
        .unwrap();
        func_idx += 1;
    }

    // Trim to approximate target size (don't cut mid-line)
    if content.len() > target_bytes {
        // Find the last newline before target_bytes
        if let Some(pos) = content[..target_bytes].rfind('\n') {
            content.truncate(pos + 1);
        }
    }

    content
}

fn generate_stan_code_of_size(target_bytes: usize, malformed: bool) -> String {
    if malformed {
        let mut content = String::new();
        let mut index = 0usize;
        while content.len() + 40 < target_bytes {
            content.push_str(&format!("model {{ print({index}); target += ; }}\n"));
            index += 1;
        }
        return content;
    }

    let mut content = String::from("parameters { real theta; }\nmodel {\n");
    let statement = "  target += normal_lpdf(theta | 0, 1);\n";
    while content.len() + statement.len() + 2 < target_bytes {
        content.push_str(statement);
    }
    content.push_str("}\n");
    content
}

fn analyze_stan(code: &str) -> usize {
    let uri = Url::parse("untitled:stan-performance-budget").unwrap();
    let mut state = WorldState::new();
    state.cross_file_config.stan_diagnostics_enabled = true;
    state.open_document_with_language_id(uri.clone(), code, Some(1), Some("stan"));
    diagnostics(&state, &uri, &DiagCancelToken::never()).len()
}

fn generate_stan_semantic_errors_of_size(target_bytes: usize) -> String {
    let mut content = String::from("model {\n");
    let mut index = 0usize;
    while content.len() + 40 < target_bytes {
        writeln!(content, "  target += missing_{index};").unwrap();
        index += 1;
    }
    content.push_str("}\n");
    content
}

#[test]
fn budget_stan_parse_and_diagnostics_100kb_valid() {
    let code = generate_stan_code_of_size(100 * 1024, false);
    let _ = analyze_stan(&code);
    let elapsed = median_of_3(|| assert_eq!(analyze_stan(&code), 0));
    assert_within_budget("stan_parse_and_diagnostics_100kb_valid", elapsed, 250);
}

#[test]
fn budget_stan_parse_and_diagnostics_100kb_malformed_is_capped() {
    let code = generate_stan_code_of_size(100 * 1024, true);
    let first_count = analyze_stan(&code);
    assert_eq!(first_count, 500, "Stan syntax findings must honor the cap");
    let elapsed = median_of_3(|| assert_eq!(analyze_stan(&code), 500));
    assert_within_budget("stan_parse_and_diagnostics_100kb_malformed", elapsed, 250);
}

#[test]
fn budget_stan_parse_and_semantic_diagnostics_100kb_is_capped() {
    let code = generate_stan_semantic_errors_of_size(100 * 1024);
    let first_count = analyze_stan(&code);
    assert_eq!(
        first_count, 500,
        "Stan semantic findings must honor their fixed cap"
    );
    let elapsed = median_of_3(|| assert_eq!(analyze_stan(&code), 500));
    assert_within_budget("stan_parse_and_semantic_diagnostics_100kb", elapsed, 250);
}

#[test]
fn stan_document_constructor_uses_the_stan_grammar() {
    let document = Document::new_with_file_type("model {}\n", None, FileType::Stan);
    assert_eq!(document.tree.unwrap().root_node().kind(), "program");
}

fn generate_jags_code_of_size(target_bytes: usize, malformed: bool) -> String {
    let mut content = String::from("model {\n");
    let statement = if malformed {
        "  theta <- * 1\n"
    } else {
        "  theta <- 1 + 2\n"
    };
    while content.len() + statement.len() + 2 < target_bytes {
        content.push_str(statement);
    }
    content.push_str("}\n");
    content
}

fn analyze_jags(code: &str) -> usize {
    let uri = Url::parse("untitled:jags-performance-budget").unwrap();
    let mut state = WorldState::new();
    state.cross_file_config.jags_diagnostics_enabled = true;
    state.open_document_with_language_id(uri.clone(), code, Some(1), Some("jags"));
    diagnostics(&state, &uri, &DiagCancelToken::never()).len()
}

#[test]
fn budget_jags_parse_and_diagnostics_100kb_valid() {
    let code = generate_jags_code_of_size(100 * 1024, false);
    let _ = analyze_jags(&code);
    let elapsed = median_of_3(|| assert_eq!(analyze_jags(&code), 0));
    assert_within_budget("jags_parse_and_diagnostics_100kb_valid", elapsed, 250);
}

#[test]
fn budget_jags_parse_and_diagnostics_100kb_malformed_is_capped() {
    let code = generate_jags_code_of_size(100 * 1024, true);
    let first_count = analyze_jags(&code);
    assert_eq!(first_count, 500, "JAGS syntax findings must honor the cap");
    let elapsed = median_of_3(|| assert_eq!(analyze_jags(&code), 500));
    assert_within_budget("jags_parse_and_diagnostics_100kb_malformed", elapsed, 250);
}

#[test]
fn budget_jags_incremental_one_line_edit_100kb() {
    let code = generate_jags_code_of_size(100 * 1024, false);
    let target_line = (code.lines().count() / 2) as u32;
    let mut document = Document::new_with_file_type(&code, None, FileType::Jags);
    let mut replacement = "3";
    let elapsed = median_of_3(|| {
        document.apply_change(TextDocumentContentChangeEvent {
            range: Some(Range::new(
                Position::new(target_line, 15),
                Position::new(target_line, 16),
            )),
            range_length: None,
            text: replacement.to_string(),
        });
        replacement = if replacement == "3" { "2" } else { "3" };
    });
    assert_eq!(document.tree.unwrap().root_node().kind(), "program");
    assert_within_budget("jags_incremental_one_line_edit_100kb", elapsed, 50);
}

#[test]
fn jags_document_constructor_uses_the_jags_grammar() {
    let document = Document::new_with_file_type("model {}\n", None, FileType::Jags);
    assert_eq!(document.tree.unwrap().root_node().kind(), "program");
}

// ---------------------------------------------------------------------------
// Tree-sitter parsing budgets
// Requirements: 2.1 — 1KB < 5ms, 10KB < 25ms, 100KB < 250ms
// ---------------------------------------------------------------------------

#[test]
fn budget_tree_sitter_parse_1kb() {
    let code = generate_r_code_of_size(1_024);
    assert!(
        code.len() >= 900,
        "Generated code should be approximately 1KB, got {} bytes",
        code.len()
    );

    let mut parser = make_r_parser();

    // Warm up the parser
    let _ = parser.parse(&code, None);

    let elapsed = median_of_3(|| {
        let _ = parser.parse(&code, None).expect("parse failed");
    });

    assert_within_budget("tree_sitter_parse_1kb", elapsed, 5);
}

#[test]
fn budget_tree_sitter_parse_10kb() {
    let code = generate_r_code_of_size(10_240);
    assert!(
        code.len() >= 9_000,
        "Generated code should be approximately 10KB, got {} bytes",
        code.len()
    );

    let mut parser = make_r_parser();

    // Warm up the parser
    let _ = parser.parse(&code, None);

    let elapsed = median_of_3(|| {
        let _ = parser.parse(&code, None).expect("parse failed");
    });

    assert_within_budget("tree_sitter_parse_10kb", elapsed, 25);
}

#[test]
fn budget_tree_sitter_parse_100kb() {
    let code = generate_r_code_of_size(102_400);
    assert!(
        code.len() >= 90_000,
        "Generated code should be approximately 100KB, got {} bytes",
        code.len()
    );

    let mut parser = make_r_parser();

    // Warm up the parser
    let _ = parser.parse(&code, None);

    let elapsed = median_of_3(|| {
        let _ = parser.parse(&code, None).expect("parse failed");
    });

    assert_within_budget("tree_sitter_parse_100kb", elapsed, 250);
}

/// 1,000 closed raw strings, each with its own number of dashes, then 40
/// with no terminator, then 7.4 MB of `)`: 8.4 MB in all. The raw-string
/// pre-scan used to search backwards from the end once for each kind of
/// terminator, so every `)` was tried 1,000 times, and refusing the file
/// took 13 seconds. It is linear now. The file is refused, so this times the
/// pre-scans, with nothing parsed.
#[test]
fn budget_raw_string_prescan_8mb_many_terminator_kinds() {
    let mut code = String::new();
    for dashes in 0..1000 {
        let dashes = "-".repeat(dashes);
        writeln!(code, "r\"{dashes}(x){dashes}\"").unwrap();
    }
    code.push_str(&"r\"{\n".repeat(40));
    code.push_str(&")".repeat(7_400_000));
    assert!(code.len() > 8_000_000, "{}", code.len());

    let elapsed = median_of_3(|| {
        let document = Document::new_with_file_type(&code, None, FileType::R);
        assert!(document.tree.is_none(), "the file should be refused");
    });

    assert_within_budget("raw_string_prescan_8mb", elapsed, 1000);
}

/// 1,000 raw strings with no terminator, each with its own number of
/// dashes, then 7.4 MB of `)`. The bracket pre-scan used to search from each
/// to the end once per kind of terminator, so every `)` was tried 1,000
/// times. It now looks up where each kind last starts, so the file is
/// refused in one pass over it.
#[test]
fn budget_raw_string_prescan_8mb_many_unterminated_kinds() {
    let mut code = String::new();
    for dashes in 0..1000 {
        writeln!(code, "r\"{}(\"", "-".repeat(dashes)).unwrap();
    }
    code.push_str(&")".repeat(7_400_000));
    assert!(code.len() > 7_900_000, "{}", code.len());

    let elapsed = median_of_3(|| {
        let document = Document::new_with_file_type(&code, None, FileType::R);
        assert!(document.tree.is_none(), "the file should be refused");
    });

    assert_within_budget("raw_string_prescan_8mb_unterminated", elapsed, 1000);
}

/// `rТШ` repeated, 1.6 MB. `Т` (U+0422) and `Ш` (U+0428) are letters, and
/// also open a raw string, as the scanner keeps only their low byte, so every
/// `r` is an opener. Each walked back over the letters before it to the start
/// of the file to read the word it ends: 400 KB took 16 seconds to pre-scan.
/// The walk now stops after 256 characters and counts the opener.
#[test]
fn budget_raw_string_prescan_long_non_ascii_word() {
    let code = "r\u{422}\u{428}".repeat(320_000);
    assert_eq!(code.len(), 1_600_000);

    let elapsed = median_of_3(|| {
        let document = Document::new_with_file_type(&code, None, FileType::R);
        assert!(document.tree.is_none(), "the file should be refused");
    });

    assert_within_budget("raw_string_prescan_long_non_ascii_word", elapsed, 1000);
}

// ---------------------------------------------------------------------------
// Metadata extraction budget
// Requirements: 2.1 — single file < 2ms
// ---------------------------------------------------------------------------

#[test]
fn budget_metadata_extraction_single_file() {
    // Use a realistic R file with directives, source() calls, and library() calls
    let code = r#"# @lsp-cd: /some/path
# @lsp-sourced-by: ../parent.R

library(dplyr)
library(ggplot2)

source("utils.R")
source("data/loader.R", local = TRUE)
sys.source("helpers.R", envir = new.env())

my_function <- function(x) {
    y <- x + 1
    return(y)
}

another_func <- function(a, b, c) {
    result <- a * b + c
    if (is.null(result)) {
        return(NA)
    }
    result
}

data <- data.frame(x = 1:100, y = rnorm(100))
"#;

    // Warm up
    let _ = raven::cross_file::extract_metadata(code);

    let elapsed = median_of_3(|| {
        let _ = raven::cross_file::extract_metadata(code);
    });

    assert_within_budget("metadata_extraction_single_file", elapsed, 2);
}

// ---------------------------------------------------------------------------
// Scope resolution budget helpers
// ---------------------------------------------------------------------------

fn assert_scope_resolution_budget_50_file_workspace(
    mode: raven::cross_file::config::BackwardDependencyMode,
    label: &str,
    budget_ms: u64,
) {
    let config = FixtureConfig::medium(); // 50 files, 10 funcs, depth 10
    let workspace = create_fixture_workspace(&config);
    let workspace_path = workspace.path();
    let folder_url = Url::from_file_path(workspace_path).unwrap();

    let mut artifacts_map: HashMap<Url, Arc<raven::cross_file::ScopeArtifacts>> = HashMap::new();
    let mut metadata_map: HashMap<Url, Arc<raven::cross_file::types::CrossFileMetadata>> =
        HashMap::new();

    let mut entries: Vec<_> = std::fs::read_dir(workspace_path)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().map(|ext| ext == "R").unwrap_or(false))
        .collect();
    entries.sort_by_key(|e| e.path());

    for entry in &entries {
        let path = entry.path();
        let content = std::fs::read_to_string(&path).unwrap();
        let uri = Url::from_file_path(&path).unwrap();

        let meta = raven::cross_file::extract_metadata(&content);
        let tree = raven::parser_pool::with_parser(|parser| parser.parse(&content, None));
        if let Some(tree) = tree {
            let arts = raven::cross_file::compute_artifacts(&uri, &tree, &content);
            artifacts_map.insert(uri.clone(), Arc::new(arts));
        }
        metadata_map.insert(uri, Arc::new(meta));
    }

    // Build dependency graph — graph construction is the same regardless of mode.
    // Auto mode changes which backward edges the scope resolution traversal follows.
    let mut graph = raven::cross_file::DependencyGraph::new();
    for (uri, meta) in &metadata_map {
        graph.update_file(uri, meta, Some(&folder_url), |_| None);
    }

    let uri = Url::from_file_path(workspace_path.join("file_0.R")).unwrap();
    let base_exports: HashSet<String> = HashSet::new();
    let never_cancel = || false;

    // Warm up
    let _ = raven::cross_file::scope_at_position_with_graph(
        &uri,
        u32::MAX,
        u32::MAX,
        &|u| artifacts_map.get(u).cloned(),
        &|u| metadata_map.get(u).cloned(),
        &graph,
        Some(&folder_url),
        20,
        &base_exports,
        true,
        mode,
        &never_cancel,
        None,
        None,
    );

    let elapsed = median_of_3(|| {
        let _ = raven::cross_file::scope_at_position_with_graph(
            &uri,
            u32::MAX,
            u32::MAX,
            &|u| artifacts_map.get(u).cloned(),
            &|u| metadata_map.get(u).cloned(),
            &graph,
            Some(&folder_url),
            20,
            &base_exports,
            true,
            mode,
            &never_cancel,
            None,
            None,
        );
    });

    assert_within_budget(label, elapsed, budget_ms);
}

// ---------------------------------------------------------------------------
// Scope resolution budget
// Requirements: 2.1 — 50-file workspace < 50ms
// ---------------------------------------------------------------------------

#[test]
fn budget_scope_resolution_50_file_workspace() {
    assert_scope_resolution_budget_50_file_workspace(
        raven::cross_file::config::BackwardDependencyMode::Explicit,
        "scope_resolution_50_files",
        50,
    );
}

// ---------------------------------------------------------------------------
// Scope resolution budget (auto backward dependency mode)
// Requirements: 2.1 — 50-file workspace with auto backward deps < 75ms
// ---------------------------------------------------------------------------

#[test]
fn budget_scope_resolution_50_file_workspace_auto() {
    assert_scope_resolution_budget_50_file_workspace(
        raven::cross_file::config::BackwardDependencyMode::Auto,
        "scope_resolution_50_files_auto",
        75,
    );
}

/// Entries copied per caller while resolving `leaf.R`, which `callers` scripts
/// source after a hub that exports `exports` functions.
fn hub_entries_copied_per_caller(callers: usize, exports: usize) -> f64 {
    use raven::cross_file::{self, DependencyGraph};

    let root = Url::parse("file:///project/").unwrap();
    let hub = (0..exports).map(|i| format!("fn_{i} <- function(x) x\n"));
    let mut files = vec![
        (
            "leaf.R".to_owned(),
            "use <- function() fn_0(1)\n".to_owned(),
        ),
        ("hub.R".to_owned(), hub.collect()),
    ];
    files.extend((0..callers).map(|i| {
        let code = format!("source(\"hub.R\")\nout_{i} <- fn_0({i})\nsource(\"leaf.R\")\n");
        (format!("run_{i:04}.R"), code)
    }));
    let (mut artifacts, mut metadata) = (HashMap::new(), HashMap::new());
    let mut graph = DependencyGraph::new();
    for (name, code) in &files {
        let uri = root.join(name).unwrap();
        let tree = raven::parser_pool::with_parser(|parser| parser.parse(code, None)).unwrap();
        let meta = Arc::new(cross_file::extract_metadata(code));
        graph.update_file(&uri, &meta, Some(&root), |_| None);
        let file = cross_file::compute_artifacts(&uri, &tree, code);
        artifacts.insert(uri.clone(), Arc::new(file));
        metadata.insert(uri, meta);
    }
    cross_file::take_entries_copied();
    let scope = cross_file::scope_at_position_with_graph(
        &root.join("leaf.R").unwrap(),
        0,
        20,
        &|uri| artifacts.get(uri).cloned(),
        &|uri| metadata.get(uri).cloned(),
        &graph,
        Some(&root),
        20,
        &HashSet::new(),
        true,
        cross_file::config::BackwardDependencyMode::Auto,
        &|| false,
        None,
        None,
    );
    let copied = cross_file::take_entries_copied();
    // The walk reached the hub and every caller.
    assert!(
        scope
            .symbols
            .contains_key(format!("fn_{}", exports - 1).as_str())
    );
    assert!(
        scope
            .symbols
            .contains_key(format!("out_{}", callers - 1).as_str())
    );
    copied as f64 / callers as f64
}

/// The parent walk of a shared file visits every script that sources it. What
/// one script costs must not grow with what their common hub exports, or more
/// than logarithmically with the number of scripts. This counts copied map
/// entries, not time.
#[test]
fn hub_callers_copy_few_entries() {
    for (callers, exports) in [(100, 200), (800, 200), (800, 20)] {
        let per_caller = hub_entries_copied_per_caller(callers, exports);
        println!("{callers} callers, {exports} exports: {per_caller:.1} entries per caller");
        assert!(
            per_caller < 40.0,
            "{callers} callers of a hub with {exports} exports copied {per_caller:.1} entries each"
        );
    }
}

// Source fan-out (issue #978). Measure one open document, as on didOpen.
// Cancel a runaway walk so a regression in the cyclic case can't exhaust
// the test runner before it gets to the time assertion.
fn check_source_fanout(label: &str, budget_ms: u64, files: Vec<String>) -> Vec<String> {
    let workspace = tempfile::tempdir().unwrap();
    let root = Url::from_directory_path(workspace.path().canonicalize().unwrap()).unwrap();
    let mut state = WorldState::new();
    state.workspace_scan_complete = true;
    state.workspace_folders.push(root.clone());
    for (i, code) in files.iter().enumerate() {
        let uri = root.join(&format!("f{i}.R")).unwrap();
        state.open_document(uri.clone(), code, None);
        state.cross_file_graph.update_file(
            &uri,
            &raven::cross_file::extract_metadata(code),
            Some(&root),
            |_| None,
        );
    }
    let uri = root.join("f0.R").unwrap();
    let deadline = Duration::from_millis(budget_ms).mul_f64(ci_factor());
    let token = tokio_util::sync::CancellationToken::new();
    let cancel = DiagCancelToken::from_token(token.clone());
    let (elapsed, result) = std::thread::scope(|threads| {
        let (done, wait) = std::sync::mpsc::channel::<()>();
        threads.spawn(move || {
            if wait.recv_timeout(deadline) == Err(std::sync::mpsc::RecvTimeoutError::Timeout) {
                token.cancel();
            }
        });
        let start = Instant::now();
        let result = raven::handlers::diagnostics_via_snapshot_scope_counts(&state, &uri, &cancel);
        let elapsed = start.elapsed();
        drop(done);
        (elapsed, result)
    });
    assert_within_budget(label, elapsed, budget_ms);
    let (found, counts) = result.expect("diagnostics should finish before cancellation");
    assert!(counts.full <= 1, "kept {} full scopes", counts.full);
    found.into_iter().map(|d| d.message).collect()
}

/// Completion and signature help used to start one R process per function, and
/// one per keystroke for a function R could not find. However many functions
/// are asked for, the arguments of all loaded packages now take one process.
#[cfg(unix)]
#[test]
fn budget_one_r_process_for_the_arguments_of_all_packages() {
    use raven::package_library::build_package_library_tier1_only;
    use raven::signature_cache::{ArgumentLookup, SignatureCache};
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let lib = dir.path().join("lib");
    let packages: Vec<String> = (0..20).map(|i| format!("pkg{i}")).collect();
    let mut answer = String::new();
    for package in &packages {
        std::fs::create_dir_all(lib.join(package)).unwrap();
        let description = format!("Package: {package}\nVersion: 1.0\n");
        std::fs::write(lib.join(package).join("DESCRIPTION"), description).unwrap();
        answer.push_str(&format!("\u{1}P\t{package}\n"));
        for function in 0..50 {
            answer.push_str(&format!("\u{1}F\tf{function}\nx\t\n"));
        }
        answer.push_str(&format!("\u{1}E\t{package}\t\n"));
    }
    let (r, runs, answers) = (
        dir.path().join("R"),
        dir.path().join("runs"),
        dir.path().join("answer"),
    );
    std::fs::write(&answers, answer).unwrap();
    let script = format!(
        "#!/bin/sh\n[ \"$1\" = --version ] && exit 0\necho run >> '{}'\ncat '{}'\n",
        runs.display(),
        answers.display()
    );
    std::fs::write(&r, script).unwrap();
    std::fs::set_permissions(&r, std::fs::Permissions::from_mode(0o755)).unwrap();

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let library = build_package_library_tier1_only(Some(r), &[lib], None, Default::default())
            .await
            .library;
        let _ = std::fs::remove_file(&runs);
        let cache = SignatureCache::new(500);
        cache.fetch(&library, packages.iter().cloned());
        let start = Instant::now();
        for package in &packages {
            for function in 0..51 {
                // The last name doesn't exist: it must not start R either.
                let name = format!("f{function}");
                loop {
                    match cache.lookup(&library, package, &name, false) {
                        ArgumentLookup::Pending => {
                            assert!(start.elapsed() < Duration::from_secs(30), "{package}");
                            tokio::time::sleep(Duration::from_millis(5)).await;
                        }
                        ArgumentLookup::Found(_) => break assert!(function < 50, "{name}"),
                        ArgumentLookup::Missing => break assert_eq!(function, 50, "{name}"),
                    }
                }
            }
        }
    });
    let runs = std::fs::read_to_string(&runs).unwrap();
    assert_eq!(runs.lines().count(), 1, "R processes for 1,020 lookups");
}

#[test]
fn budget_source_fanout_1500_missing() {
    let mut code: String = (0..1500)
        .map(|i| format!("source(\"nope{i}.R\")\n"))
        .collect();
    code.push_str("unknown_after_sources\n");
    let messages = check_source_fanout("1500 missing sources", 750, vec![code]);
    assert!(
        messages
            .iter()
            .any(|m| m == "unknown_after_sources is not defined")
    );
}

#[test]
fn budget_source_fanout_1000_children() {
    let mut code = String::from("x1000\n");
    for i in 1..=1000 {
        writeln!(code, "source(\"f{i}.R\")").unwrap();
    }
    code.push_str("x1 + x1000\n");
    let mut files = vec![code];
    files.extend((1..=1000).map(|i| format!("x{i} <- 1\n")));
    let messages = check_source_fanout("1000 sourced children", 750, files);
    assert!(messages.iter().any(|m| m.contains("sourced on line 1001")));
    assert_eq!(
        messages
            .iter()
            .filter(|m| m.ends_with("is not defined") && m.starts_with('x'))
            .count(),
        1
    );
}

#[test]
fn budget_source_fanout_mixed_children() {
    let mut code: String = (1..=1200)
        .map(|i| format!("source(\"f{i}.R\")\n"))
        .collect();
    code.push_str("x1() + x1200\n");
    let mut files = vec![code, "x1 <- function() 1\n".into()];
    files.extend((2..=1200).map(|i| format!("x{i} <- 1\n")));
    let messages = check_source_fanout("function and value leaves", 750, files);
    assert!(messages.is_empty(), "{messages:?}");
}

/// A walk that spends the whole cyclic work budget stops after 1.1 to 1.8
/// seconds in a release build by design, so these runs get more room.
const EXHAUSTING_BUDGET_MS: u64 = 2000;

fn check_mutual_bindings(n: usize) {
    let files = (0..n)
        .map(|i| {
            let mut code = format!("v{i} <- {i}\n");
            for j in 0..n {
                if i != j {
                    writeln!(code, "source(\"f{j}.R\")").unwrap();
                }
            }
            // Keep the local use and force a real cross-file lookup too.
            writeln!(code, "w{i} <- v{i} + v{}", (i + 1) % n).unwrap();
            code
        })
        .collect();
    let messages = on_analysis_stack(|| {
        check_source_fanout("mutual sources with bindings", EXHAUSTING_BUDGET_MS, files)
    });
    assert!(
        messages
            .iter()
            .any(|m| m.starts_with("Circular dependency:"))
    );
    assert!(!messages.iter().any(|m| m.contains("v0 is not defined")));
    assert!(!messages.iter().any(|m| m.contains("v1 is not defined")));
}

/// The `raven` binary for budget tests that run the CLI. CI's Time-Budget
/// job runs this test binary on a machine without the build tree, so it
/// passes the downloaded release binary in `RAVEN_BIN`.
fn raven_bin() -> std::ffi::OsString {
    std::env::var_os("RAVEN_BIN").unwrap_or_else(|| env!("CARGO_BIN_EXE_raven").into())
}

/// Time the whole JSON Lines command. Count the statements and diagnostics
/// outside the timer so a refused parse cannot pass by doing less work.
fn parse_repeated(label: &str, source: &str, count: usize, errors: usize, budget_ms: u64) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("raven.toml"),
        "[packages]\nenabled = false\n",
    )
    .unwrap();
    std::fs::write(dir.path().join("a.R"), source.repeat(count)).unwrap();
    let start = Instant::now();
    let output = std::process::Command::new(raven_bin())
        .current_dir(dir.path())
        .args(["parse", "a.R"])
        .output()
        .unwrap();
    let elapsed = start.elapsed();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json = std::str::from_utf8(&output.stdout).unwrap();
    // There are no comments, so only statements carry blank_line_before.
    assert_eq!(json.matches("\"blank_line_before\":").count(), count);
    assert_eq!(json.matches("\"message\":").count(), errors);
    assert_within_budget(label, elapsed, budget_ms);
}

#[test]
fn budget_parse_one_line_statements() {
    parse_repeated("one_line_statements", "1; ", 80_000, 0, 1500);
}

#[test]
fn budget_parse_one_line_calls() {
    parse_repeated("one_line_calls", "f(x); ", 32_000, 0, 1800);
}

#[test]
fn budget_parse_one_line_astral_literals() {
    parse_repeated("one_line_astral_literals", "\"😀\"; ", 40_000, 0, 1400);
}

#[test]
fn budget_parse_one_line_errors() {
    parse_repeated("one_line_errors", "z <- * 2; ", 24_000, 24_000, 2200);
}

#[test]
fn budget_parse_many_error_lines() {
    parse_repeated("many_error_lines", "z <- * 2\n", 40_000, 40_000, 2800);
}

#[test]
fn budget_source_fanout_selective_cycle() {
    // The import closes a dependency cycle without lending scope. Every
    // level used to resolve both copies of the entire remaining subtree.
    let dir = tempfile::tempdir().unwrap();
    for i in 0..20 {
        let next = i + 1;
        let code = format!("source(\"f{next}.R\")\n").repeat(2) + "print(leaf)\n";
        std::fs::write(dir.path().join(format!("f{i}.R")), code).unwrap();
    }
    std::fs::write(
        dir.path().join("f20.R"),
        "leaf <- 1\nreader <- function() import::from(\"f0.R\", leaf)\n",
    )
    .unwrap();

    // With a cutoff, the leaf is out of reach. Repeated calls at the
    // same depth must still share work without hiding that diagnostic.
    for (depth, missing) in [(64, false), (20, true)] {
        std::fs::write(
            dir.path().join("raven.toml"),
            format!("[packages]\nenabled = false\n[crossFile]\nmaxChainDepth = {depth}\n"),
        )
        .unwrap();
        let start = Instant::now();
        let output = std::process::Command::new(raven_bin())
            .current_dir(dir.path())
            .args(["check", "--no-color", "f0.R"])
            .output()
            .unwrap();
        assert_within_budget(
            &format!("duplicate sources in a selective cycle at depth {depth}"),
            start.elapsed(),
            750,
        );
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(stdout.contains("Circular dependency:"), "{stdout}");
        assert_eq!(stdout.contains("leaf is not defined"), missing, "{stdout}");
        assert!(!stdout.contains("cyclic source()"), "{stdout}");
    }
}

fn check_fanout_file(root: &std::path::Path, file: &str, label: &str, truncated: bool) {
    std::fs::write(
        root.join("raven.toml"),
        "[packages]\nenabled = false\n[crossFile]\nmaxChainDepth = 64\n",
    )
    .unwrap();
    let start = Instant::now();
    let output = std::process::Command::new(raven_bin())
        .current_dir(root)
        .args(["check", "--workspace", ".", "--no-color", file])
        .output()
        .unwrap();
    let budget_ms = if truncated {
        EXHAUSTING_BUDGET_MS
    } else {
        1500
    };
    assert_within_budget(label, start.elapsed(), budget_ms);
    assert!(matches!(output.status.code(), Some(0 | 1)), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_eq!(stdout.contains("cyclic source()"), truncated, "{stdout}");
    assert!(!stdout.contains("leaf is not defined"), "{stdout}");
    assert_eq!(
        stdout.contains("missing_probe is not defined"),
        !truncated,
        "{stdout}"
    );
}

/// Each `local=T` has to rule out bindings in unrelated functions. Climbing
/// with repeated `parent()` calls made this sum cubic in the number of calls.
fn check_source_shadow_chain(scopes: usize) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("b.R"), "leaf <- 1\n").unwrap();
    let mut code = String::new();
    for i in 0..scopes {
        writeln!(code, "g{i} <- function() {{ T <- FALSE }}").unwrap();
    }
    code.push('1');
    code.push_str(&" + source(\"b.R\",local=T)".repeat(1000));
    // Only the standalone source lends scope. Verify analysis reached it.
    code.push_str("\nsource(\"b.R\",local=T)\nprint(leaf + missing_probe)\n");
    std::fs::write(dir.path().join("a.R"), code).unwrap();
    check_fanout_file(
        dir.path(),
        "a.R",
        &format!("1000 chained sources with T bound in {scopes} unrelated functions"),
        false,
    );
}

#[test]
fn budget_source_shadow_chain_one_scope() {
    check_source_shadow_chain(1);
}

#[test]
fn budget_source_shadow_chain_many_scopes() {
    check_source_shadow_chain(40);
}

#[test]
fn budget_source_fanout_after_cyclic_cutoff() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    // Read the first branch's competing definitions to keep its walk
    // order-sensitive and exhaust the budget. The independent second branch
    // doubles at each level if completed results stop entering the memo.
    for i in 0..8 {
        let mut code = String::new();
        for j in 0..8 {
            if i != j {
                writeln!(code, "source(\"m{j}.R\")").unwrap();
            }
        }
        writeln!(code, "shared <- {i}").unwrap();
        std::fs::write(root.join(format!("m{i}.R")), code).unwrap();
    }
    std::fs::write(
        root.join("f0.R"),
        "source(\"m0.R\")\nsource(\"f1.R\")\nprint(shared + leaf + missing_probe)\n",
    )
    .unwrap();
    for i in 1..21 {
        let code = format!("source(\"f{}.R\")\n", i + 1).repeat(2);
        std::fs::write(root.join(format!("f{i}.R")), code).unwrap();
    }
    std::fs::write(root.join("f21.R"), "leaf <- 1\n").unwrap();
    check_fanout_file(
        root,
        "f0.R",
        "duplicate sources after a cyclic cutoff",
        true,
    );
}

/// A targets-style project: `scripts` files under `big/`, each defining a
/// function and calling the previous script's, and `drivers` scripts in their
/// own directories that each `tar_source()` all of `big/`. The middle script
/// also calls the next one at top level, which runs before it is defined.
fn tar_source_project(scripts: usize, drivers: usize) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir(root.join("big")).unwrap();
    for i in 1..=scripts {
        let mut code = format!("f{i} <- function(a) a\n");
        if i > 1 {
            writeln!(code, "v{i} <- f{}(1)", i - 1).unwrap();
        }
        if i == scripts / 2 {
            writeln!(code, "early <- f{}(1)", i + 1).unwrap();
        }
        std::fs::write(root.join(format!("big/s{i:04}.R")), code).unwrap();
    }
    for k in 1..=drivers {
        std::fs::create_dir(root.join(format!("drv{k}"))).unwrap();
        std::fs::write(
            root.join(format!("drv{k}/run.R")),
            format!("targets::tar_source(\"../big\")\nx <- f{scripts}(v2)\n"),
        )
        .unwrap();
    }
    std::fs::write(root.join("raven.toml"), "[packages]\nenabled = false\n").unwrap();
    dir
}

/// Check `target` in `root` within `budget_ms` and return stdout.
fn check_tar_source_project(
    root: &std::path::Path,
    target: &str,
    label: &str,
    budget_ms: u64,
) -> String {
    let start = Instant::now();
    let output = std::process::Command::new(raven_bin())
        .current_dir(root)
        .args(["check", "--no-color", target])
        .output()
        .unwrap();
    assert_within_budget(label, start.elapsed(), budget_ms);
    assert!(matches!(output.status.code(), Some(0 | 1)), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

// Each member's query re-runs the batch up to its own ordinal. Copying every
// earlier sibling's bindings into each member made `raven check .` cubic in
// the script count: 49 seconds for 1,000 scripts.
#[test]
fn budget_tar_source_1000_scripts_one_driver() {
    let dir = tar_source_project(1000, 1);
    let stdout = check_tar_source_project(dir.path(), ".", "tar_source() of 1,000 scripts", 4000);
    assert!(
        stdout.contains("big/s0500.R:3:10 warning: f501 is not defined"),
        "{stdout}"
    );
    assert!(stdout.contains("1 issues"), "{stdout}");
}

// With 20 drivers, opening the last member re-ran its 999 predecessors once
// per driver: 13 seconds.
#[test]
fn budget_tar_source_1000_scripts_20_drivers_last_member() {
    let dir = tar_source_project(1000, 20);
    let stdout = check_tar_source_project(
        dir.path(),
        "big/s1000.R",
        "last of 1,000 scripts tar_source()d by 20 drivers",
        1500,
    );
    assert!(stdout.contains("0 issues"), "{stdout}");
}

// 54 seconds before: every member query paid the batch once per driver.
#[test]
fn budget_tar_source_400_scripts_20_drivers() {
    let dir = tar_source_project(400, 20);
    let stdout = check_tar_source_project(
        dir.path(),
        ".",
        "400 scripts tar_source()d by 20 drivers",
        4000,
    );
    assert!(
        stdout.contains("big/s0200.R:3:10 warning: f201 is not defined"),
        "{stdout}"
    );
    assert!(stdout.contains("1 issues"), "{stdout}");
}

/// A targets project whose `R/` holds `scripts` files that each `source()`
/// one helper, `R/utils.R`, before defining a function that uses it. The
/// middle script reads an undefined name. `helper` is the helper's code.
fn shared_helper_project(scripts: usize, helper: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir(root.join("R")).unwrap();
    std::fs::write(root.join("R/utils.R"), helper).unwrap();
    for i in 1..=scripts {
        let mut code = format!("source(\"R/utils.R\")\nf{i} <- function(x) helper(x)\n");
        if i == scripts / 2 {
            code.push_str("bad <- undefined_thing\n");
        }
        std::fs::write(root.join(format!("R/s{i:04}.R")), code).unwrap();
    }
    std::fs::write(root.join("_targets.R"), "targets::tar_source()\n").unwrap();
    std::fs::write(root.join("raven.toml"), "[packages]\nenabled = false\n").unwrap();
    dir
}

const SHARED_HELPER: &str = "helper <- function(x) x + 1\n";

// Each script's `source()` re-resolved the helper, whose parent walk re-ran
// the batch up to every script, re-resolving each earlier script and listing
// R/ for every `source()` path. 100 seconds before.
#[test]
fn budget_tar_source_50_scripts_sourcing_one_helper() {
    let dir = shared_helper_project(50, SHARED_HELPER);
    let stdout = check_tar_source_project(
        dir.path(),
        ".",
        "50 tar_source() scripts sourcing one helper",
        8000,
    );
    assert!(
        stdout.contains("R/s0025.R:3:8 warning: undefined_thing is not defined"),
        "{stdout}"
    );
    assert!(stdout.contains("1 issues"), "{stdout}");
}

// The same with a helper that attaches packages. 100 seconds before.
#[test]
fn budget_tar_source_50_scripts_sourcing_one_package_helper() {
    let dir = shared_helper_project(
        50,
        "library(stats)\nlibrary(utils)\nhelper <- function(x) median(x)\n",
    );
    let stdout = check_tar_source_project(
        dir.path(),
        ".",
        "50 tar_source() scripts sourcing one package helper",
        8000,
    );
    assert!(
        stdout.contains("R/s0025.R:3:8 warning: undefined_thing is not defined"),
        "{stdout}"
    );
    assert!(stdout.contains("1 issues"), "{stdout}");
}

// Opening the last of 100 such scripts took 70 to 110 seconds.
#[test]
fn budget_tar_source_100_scripts_sourcing_one_helper_last_member() {
    let dir = shared_helper_project(100, SHARED_HELPER);
    let stdout = check_tar_source_project(
        dir.path(),
        "R/s0100.R",
        "last of 100 tar_source() scripts sourcing one helper",
        6000,
    );
    assert!(stdout.contains("0 issues"), "{stdout}");
}

// Every step sources one shared config, and an unrelated cycle sits beside
// them. Parent walks reach each step with a different visited map, so
// none of these repeats hit the memo, but main still finishes quickly.
fn shared_config_steps(
    steps: usize,
    probe_step: usize,
    setup: &str,
    files: &[(String, String)],
) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut run_all = String::new();
    for i in 1..=steps {
        writeln!(run_all, "source(\"step{i}.R\")").unwrap();
        let mut code = format!("source(\"setup.R\")\ns{i} <- cfg\n");
        if i == probe_step {
            code.push_str("print(missing_probe)\n");
        }
        std::fs::write(root.join(format!("step{i}.R")), code).unwrap();
    }
    run_all.push_str("source(\"cyc_a.R\")\n");
    std::fs::write(root.join("run_all.R"), run_all).unwrap();
    std::fs::write(root.join("setup.R"), format!("cfg <- 1\n{setup}")).unwrap();
    std::fs::write(root.join("cyc_a.R"), "a <- 1\nsource(\"cyc_b.R\")\n").unwrap();
    std::fs::write(root.join("cyc_b.R"), "b <- 1\nsource(\"cyc_a.R\")\n").unwrap();
    for (name, code) in files {
        std::fs::write(root.join(name), code).unwrap();
    }
    dir
}

#[test]
fn budget_source_fanout_shared_config_beside_cycle() {
    let dir = shared_config_steps(100, 98, "", &[]);
    check_fanout_file(
        dir.path(),
        "step98.R",
        "100 steps sharing a config beside a cycle",
        false,
    );
}

#[test]
fn budget_source_fanout_shared_helpers_beside_cycle() {
    let mut setup = String::new();
    let mut helpers = Vec::new();
    for chain in 0..20 {
        writeln!(setup, "source(\"c{chain}_0.R\")").unwrap();
        for link in 0..5 {
            let mut code = format!("v{chain}_{link} <- 1\n");
            if link < 4 {
                writeln!(code, "source(\"c{chain}_{}.R\")", link + 1).unwrap();
            }
            helpers.push((format!("c{chain}_{link}.R"), code));
        }
    }
    let dir = shared_config_steps(40, 30, &setup, &helpers);
    check_fanout_file(
        dir.path(),
        "step30.R",
        "40 steps sharing 100 helpers beside a cycle",
        false,
    );
}

#[test]
fn budget_source_fanout_guarded_cycle_beside_shared_config() {
    // The guarded cycle lends scope, so its own frames are charged.
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut main = String::from("source(\"utils.R\")\n");
    for i in 1..=40 {
        writeln!(main, "source(\"s{i}.R\")").unwrap();
        let previous = if i == 1 {
            String::new()
        } else {
            format!("out_{} + ", i - 1)
        };
        let mut code = format!("source(\"config.R\")\nout_{i} <- {previous}cfg + h1()\n");
        if i == 20 {
            code.push_str("print(missing_probe)\n");
        }
        std::fs::write(root.join(format!("s{i}.R")), code).unwrap();
    }
    main.push_str("print(out_40)\n");
    for (name, code) in [
        ("main.R", main.as_str()),
        (
            "utils.R",
            "UTILS_LOADED <- TRUE\nif (!exists(\"h1\")) source(\"h1.R\")\n",
        ),
        (
            "h1.R",
            "if (!exists(\"UTILS_LOADED\")) source(\"utils.R\")\nh1 <- function() 1\n",
        ),
        ("config.R", "cfg <- 1\n"),
    ] {
        std::fs::write(root.join(name), code).unwrap();
    }
    check_fanout_file(root, "s20.R", "guarded cycle beside 40 steps", false);
}

#[test]
fn budget_source_fanout_grouped_helpers_beside_cycle() {
    // main.R sources four group files, then an unrelated cycle. Each group
    // sources its helper and five steps, and each step sources the shared
    // config and its group's helper.
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut main = String::new();
    for group in 0..4 {
        writeln!(main, "source(\"group{group}.R\")").unwrap();
        let mut code = format!("source(\"helper{group}.R\")\n");
        for i in group * 5 + 1..=group * 5 + 5 {
            writeln!(code, "source(\"step{i}.R\")").unwrap();
            let mut step = format!(
                "source(\"config.R\")\nsource(\"helper{group}.R\")\ns{i} <- cfg + h{group}\n"
            );
            if i == 19 {
                step.push_str("print(missing_probe)\n");
            }
            std::fs::write(root.join(format!("step{i}.R")), step).unwrap();
        }
        std::fs::write(root.join(format!("group{group}.R")), code).unwrap();
        std::fs::write(
            root.join(format!("helper{group}.R")),
            format!("h{group} <- 1\n"),
        )
        .unwrap();
    }
    main.push_str("source(\"cyc_a.R\")\n");
    for (name, code) in [
        ("main.R", main.as_str()),
        ("config.R", "cfg <- 1\n"),
        ("cyc_a.R", "a <- 1\nsource(\"cyc_b.R\")\n"),
        ("cyc_b.R", "b <- 1\nsource(\"cyc_a.R\")\n"),
    ] {
        std::fs::write(root.join(name), code).unwrap();
    }
    check_fanout_file(root, "step19.R", "20 grouped steps beside a cycle", false);
}

// main.R sources each step. Every step sources utils.R and a config, and
// utils.R loads each helper behind an exists() guard that sources utils.R
// back. Each step's parent walk re-enters main.R at every later step, so
// the cyclic work grows with steps times helpers. On main these sizes
// finish in under a second. Probes sit in main.R and in the middle step.
fn guarded_helper_steps(steps: usize, helpers: usize, prelude: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let write = |name: &str, code: &str| std::fs::write(dir.path().join(name), code).unwrap();
    let mut utils = format!("{prelude}UTILS_LOADED <- TRUE\n");
    for h in 1..=helpers {
        writeln!(utils, "if (!exists(\"h{h}\")) source(\"h{h}.R\")").unwrap();
        write(
            &format!("h{h}.R"),
            &format!(
                "if (!exists(\"UTILS_LOADED\")) source(\"utils.R\")\nh{h} <- function() {h}\n"
            ),
        );
    }
    write("utils.R", &utils);
    write("cfg.R", "cfg <- 1\n");
    let mut main = String::new();
    for k in 0..steps {
        writeln!(main, "source(\"s{k}.R\")").unwrap();
        let mut code = format!(
            "source(\"utils.R\")\nsource(\"cfg.R\")\ns{k} <- h{}() + cfg\n",
            k % helpers + 1
        );
        if k == steps / 2 {
            code.push_str("print(missing_probe)\n");
        }
        write(&format!("s{k}.R"), &code);
    }
    writeln!(main, "print(s{} + missing_probe)", steps - 1).unwrap();
    write("main.R", &main);
    dir
}

fn check_guarded_helpers(steps: usize, helpers: usize, prelude: &str) {
    let dir = guarded_helper_steps(steps, helpers, prelude);
    for file in ["main.R".to_owned(), format!("s{}.R", steps / 2)] {
        check_fanout_file(
            dir.path(),
            &file,
            &format!("{steps} steps with {helpers} guarded helpers, {file}"),
            false,
        );
    }
}

#[test]
fn budget_source_fanout_guarded_helpers_10_steps() {
    check_guarded_helpers(10, 4, "");
}

#[test]
fn budget_source_fanout_guarded_helpers_with_library_10_steps() {
    check_guarded_helpers(10, 4, "library(stats)\n");
}

#[test]
fn budget_source_fanout_guarded_helpers_with_library_12_steps_16_helpers() {
    check_guarded_helpers(12, 16, "library(stats)\n");
}

/// Code inside helper bodies that the walk never enters must not spend the
/// cyclic budget as if each line were walked.
#[test]
fn budget_source_fanout_guarded_helpers_with_long_bodies() {
    let helpers = 10;
    let dir = guarded_helper_steps(12, helpers, "library(stats)\n");
    for h in 1..=helpers {
        let mut code =
            format!("if (!exists(\"UTILS_LOADED\")) source(\"utils.R\")\nh{h} <- function() {{\n");
        for j in 0..1000 {
            writeln!(code, "  a{j} <- {j}").unwrap();
        }
        writeln!(code, "  {h}\n}}").unwrap();
        std::fs::write(dir.path().join(format!("h{h}.R")), code).unwrap();
    }
    check_fanout_file(
        dir.path(),
        "s6.R",
        "guarded helpers with long bodies",
        false,
    );
}

/// A local `source()` inside a helper body the walk skips is never followed,
/// so it must not cost what a followed `source()` does.
#[test]
fn budget_source_fanout_guarded_helpers_with_skipped_local_sources() {
    let helpers = 20;
    let dir = guarded_helper_steps(14, helpers, "library(stats)\n");
    for j in 0..60 {
        std::fs::write(dir.path().join(format!("c{j}.R")), format!("c{j} <- {j}\n")).unwrap();
    }
    for h in 1..=helpers {
        let mut code =
            format!("if (!exists(\"UTILS_LOADED\")) source(\"utils.R\")\nh{h} <- function() {{\n");
        for j in 0..60 {
            writeln!(code, "  source(\"c{j}.R\", local = TRUE)").unwrap();
        }
        writeln!(code, "  {h}\n}}").unwrap();
        std::fs::write(dir.path().join(format!("h{h}.R")), code).unwrap();
    }
    check_fanout_file(
        dir.path(),
        "s7.R",
        "guarded helpers with skipped local sources",
        false,
    );
}

/// A closure nested in a helper body the walk skips is skipped with it.
#[test]
fn budget_source_fanout_guarded_helpers_with_skipped_closures() {
    let helpers = 20;
    let dir = guarded_helper_steps(14, helpers, "library(stats)\n");
    for h in 1..=helpers {
        let mut code =
            format!("if (!exists(\"UTILS_LOADED\")) source(\"utils.R\")\nh{h} <- function() {{\n");
        for j in 0..240 {
            writeln!(code, "  x{j} <- function() {{{j}}}").unwrap();
        }
        writeln!(code, "  {h}\n}}").unwrap();
        std::fs::write(dir.path().join(format!("h{h}.R")), code).unwrap();
    }
    check_fanout_file(
        dir.path(),
        "s7.R",
        "guarded helpers with skipped closures",
        false,
    );
}

#[test]
fn budget_source_fanout_ring_of_long_files() {
    // Each visit to a 300-line file costs more than a visit to a short one,
    // so the cycle still stops quickly. A flat frame count large enough for
    // the guarded helpers above took seconds here.
    let dir = tempfile::tempdir().unwrap();
    for i in 0..20 {
        let mut code = format!("source(\"f{}.R\")\n", (i + 1) % 20).repeat(2);
        // Read the competing binding before the local definition.
        writeln!(code, "shared <- shared + {i}").unwrap();
        for j in 0..150 {
            writeln!(code, "pad{i}_{j} <- {j}\nuse{i}_{j} <- pad{i}_{j} + 1").unwrap();
        }
        code.push_str("print(missing_probe)\n");
        std::fs::write(dir.path().join(format!("f{i}.R")), code).unwrap();
    }
    check_fanout_file(dir.path(), "f0.R", "ring of 20 files of 300 lines", true);
}

#[test]
fn budget_source_fanout_ring_of_long_function_bodies() {
    // A visit skips the body of a function it doesn't enter, but still
    // classifies each event there, so that work counts toward the budget too.
    let dir = tempfile::tempdir().unwrap();
    for i in 0..20 {
        let mut code = format!("source(\"f{}.R\")\n", (i + 1) % 20).repeat(2);
        writeln!(code, "x{i} <- 1\nprint(f)\nf <- function() {{").unwrap();
        for j in 0..5000 {
            writeln!(code, "  a{j} <- {j}").unwrap();
        }
        code.push_str("  1\n}\nprint(missing_probe)\n");
        std::fs::write(dir.path().join(format!("f{i}.R")), code).unwrap();
    }
    check_fanout_file(
        dir.path(),
        "f0.R",
        "ring of 20 files with 5,000-line function bodies",
        true,
    );
}

// Unlike duplicate sibling calls, each path through this lattice reaches
// the same child with different visited ancestors.
fn source_lattice(bottom: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let level = |i| format!("source(\"a{i}_0.R\")\nsource(\"a{i}_1.R\")\n");
    std::fs::write(
        root.join("f0.R"),
        level(1) + "print(leaf + missing_probe)\n",
    )
    .unwrap();
    for i in 1..=14 {
        for j in 0..2 {
            let code = if i == 14 {
                format!("leaf <- 1\n{bottom}")
            } else {
                level(i + 1) + &format!("x{i}_{j} <- 1\nprint(leaf)\n")
            };
            std::fs::write(root.join(format!("a{i}_{j}.R")), code).unwrap();
        }
    }
    dir
}

#[test]
fn budget_source_fanout_acyclic_lattice() {
    let dir = source_lattice("");
    check_fanout_file(dir.path(), "f0.R", "acyclic lattice", false);
}

#[test]
fn budget_source_fanout_10_mutual_bindings() {
    check_mutual_bindings(10);
}

#[test]
fn budget_source_fanout_50_mutual_bindings() {
    check_mutual_bindings(50);
}

#[test]
fn budget_source_fanout_50_mutual() {
    let files = (0..50)
        .map(|i| {
            (0..50)
                .filter(|&j| i != j)
                .map(|j| format!("source(\"f{j}.R\")\n"))
                .collect()
        })
        .collect();
    let messages =
        on_analysis_stack(|| check_source_fanout("50 mutually sourcing files", 750, files));
    assert!(
        messages
            .iter()
            .any(|m| m.starts_with("Circular dependency:"))
    );
}

// ---------------------------------------------------------------------------
// Single-file completion budget
// Requirements: 2.1 — single-file completion < 20ms
// ---------------------------------------------------------------------------

#[test]
fn budget_single_file_completion() {
    use raven::state::{WorldState, scan_workspace};
    use tower_lsp::lsp_types::Position;

    // Create a small fixture workspace for realistic completion context
    let config = FixtureConfig::small(); // 10 files, 5 funcs, depth 3
    let workspace = create_fixture_workspace(&config);
    let workspace_path = workspace.path();

    // Build a fully-populated WorldState (same pattern as lsp_operations bench)
    let mut state = WorldState::new();
    let folder_url = Url::from_file_path(workspace_path).unwrap();
    state.workspace_folders.push(folder_url.clone());

    // Open every .R file as a document
    let mut entries: Vec<_> = std::fs::read_dir(workspace_path)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().map(|ext| ext == "R").unwrap_or(false))
        .collect();
    entries.sort_by_key(|e| e.path());

    for entry in &entries {
        let path = entry.path();
        let content = std::fs::read_to_string(&path).unwrap();
        let uri = Url::from_file_path(&path).unwrap();
        state.open_document(uri, &content, None);
    }

    // Run workspace scan and apply index (populates cross-file state)
    let entries = scan_workspace(&[folder_url], 20);
    state.apply_workspace_index(entries);

    let uri = Url::from_file_path(workspace_path.join("file_0.R")).unwrap();
    // Position inside the first function body (line 5, col 4 — on `result`)
    let pos = Position::new(5, 4);

    // Warm up
    let _ = raven::handlers::completion(&state, &uri, pos, None);

    let elapsed = median_of_3(|| {
        let _ = raven::handlers::completion(&state, &uri, pos, None);
    });

    assert_within_budget("single_file_completion", elapsed, 20);
}

/// Indexing a package used to compute each file's scope artifacts three times:
/// in the scan's parallel pass, again in its serial loop, and again for the
/// package's facts. The editor's graph derivation added two more.
#[test]
fn budget_package_index_computes_artifacts_once() {
    use raven::package_state::*;
    use raven::state::{WorldState, scan_workspace};
    use raven::test_utils::artifact_computations::ArtifactComputations;
    use tower_lsp::lsp_types::Url;

    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("R")).unwrap();
    let mut state = WorldState::new();
    state.package_inputs.workspace_root = Some(dir.path().to_path_buf());
    state.package_inputs.description = Some(DescriptionInput {
        text: "Package: pkg\n".into(),
    });
    for i in 0..40 {
        let path = dir.path().join(format!("R/f{i}.R"));
        let text = format!("#' @export\nf{i} <- function(x) f{}(x)\n", (i + 1) % 40);
        std::fs::write(&path, &text).unwrap();
        let input = RFileInput {
            kind: RFileKind::Source,
            content_digest: ContentDigest::of(&text),
            text: text.into(),
        };
        state.package_inputs.r_files.insert(path, input);
    }
    let computed = ArtifactComputations::watch(dir.path());
    let folder = Url::from_file_path(dir.path()).unwrap();
    state.apply_workspace_index(scan_workspace(&[folder], 20));
    state.apply_package_event(&PackageInputDelta::Initial);
    let counts = computed.counts();
    assert_eq!(counts.len(), 40);
    assert!(counts.values().all(|count| *count == 1), "{counts:?}");
}

// ---------------------------------------------------------------------------
// derive_package_state budget
// Requirements: 2.11 — single-file delta in 500-file workspace < 50ms median
// ---------------------------------------------------------------------------

#[test]
fn derive_package_state_500_file_keystroke_budget() {
    use raven::cross_file::config::PackageMode;
    use raven::package_state::*;
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::Instant;

    let root: PathBuf = "/work/pkg".into();
    let mut inputs = PackageInputs {
        workspace_root: Some(root.clone()),
        package_mode: PackageMode::Auto,
        description: Some(DescriptionInput {
            text: "Package: foo\n".into(),
        }),
        namespace: None,
        r_files: BTreeMap::new(),
        dataset_names: BTreeSet::new(),
        sysdata_names: BTreeSet::new(),
        model_rprofile: false,
        rprofile_symbols: BTreeSet::new(),
        rprofile_attached_packages: BTreeSet::new(),
        rprofile_sourced_files: BTreeSet::new(),
        preamble_sourced_symbols: BTreeMap::new(),
        preamble_sourced_attached_packages: BTreeMap::new(),
        preamble_sourced_files: BTreeSet::new(),
        preamble_sourced_files_by_preamble: BTreeMap::new(),
    };
    for i in 0..500 {
        let p = root.join("R").join(format!("file_{}.R", i));
        let text: Arc<str> = format!("fn_{} <- function() {}\n", i, i).into();
        let digest = ContentDigest::of(&text);
        inputs.r_files.insert(
            p,
            RFileInput {
                kind: RFileKind::Source,
                text,
                content_digest: digest,
            },
        );
    }
    let s0 = derive_package_state(
        &PackageState::default(),
        &inputs,
        &PackageInputDelta::Initial,
    );

    // Single-file delta: change file_42
    let p = root.join("R").join("file_42.R");
    let new_text: Arc<str> = "fn_42 <- function() 99\n".into();
    let new_digest = ContentDigest::of(&new_text);
    inputs.r_files.insert(
        p.clone(),
        RFileInput {
            kind: RFileKind::Source,
            text: new_text,
            content_digest: new_digest,
        },
    );

    // Warm-up: JIT/cache priming so the first measured iteration doesn't
    // dominate the max sample.
    let _ = derive_package_state(
        &s0,
        &inputs,
        &PackageInputDelta::RFileChanged {
            path: p.clone(),
            kind: RFileKind::Source,
        },
    );

    let mut times = Vec::with_capacity(20);
    for _ in 0..20 {
        let start = Instant::now();
        let _s = derive_package_state(
            &s0,
            &inputs,
            &PackageInputDelta::RFileChanged {
                path: p.clone(),
                kind: RFileKind::Source,
            },
        );
        times.push(start.elapsed());
    }
    times.sort();
    let median = times[times.len() / 2];
    // With only 20 samples, (len * 99 / 100) always picks the last element,
    // so report it as `max` rather than misleadingly labeling it `p99`.
    let max = times.last().cloned().unwrap();
    eprintln!(
        "derive_package_state 500-file: median={:?} max={:?}",
        median, max
    );
    // Generous budget; tighten later. The point of the test is to catch
    // pathological regressions. Use assert_within_budget so CI relaxation
    // (RAVEN_PERF_CI_FACTOR) applies uniformly with the rest of the file.
    assert_within_budget("derive_package_state_500_file_keystroke_median", median, 50);
    assert_within_budget("derive_package_state_500_file_keystroke_max", max, 200);
}

// ---------------------------------------------------------------------------
// Deep nesting budget (issue #882)
// ---------------------------------------------------------------------------

/// Diagnostics for a 2000-term sum, a tree 2000 levels deep. Each identifier's
/// checks climb its ancestors. Written as repeated `Node::parent` calls, that
/// climb was quadratic in depth and this took over a minute; with one root
/// descent per climb (`parser_pool::ancestors`) it takes about a second.
#[test]
fn budget_diagnostics_2000_term_chain() {
    let terms: Vec<String> = (0..2000).map(|i| format!("term{i}")).collect();
    let code = format!("z <- {}\n", terms.join(" + "));
    // A tree this deep needs the analysis stack; a test thread has 2 MiB.
    let elapsed = std::thread::Builder::new()
        .stack_size(raven::analysis_stack::stack_size())
        .spawn(move || {
            let mut state = WorldState::new();
            let uri = Url::parse("file:///chain.R").unwrap();
            state.open_document(uri.clone(), &code, None);
            // Undefined-variable diagnostics wait for the workspace scan.
            state.workspace_scan_complete = true;
            let start = Instant::now();
            let found = diagnostics(&state, &uri, &DiagCancelToken::never());
            let elapsed = start.elapsed();
            assert_eq!(found.len(), 2000, "one undefined-variable per term");
            elapsed
        })
        .unwrap()
        .join()
        .unwrap();
    assert_within_budget("diagnostics_2000_term_chain", elapsed, 5000);
}

/// `raven check` on 1,000 nested lambdas, `\(a0) a0 + \(a1) a1 + ...`, which
/// open no brackets for the pre-scan to refuse. For every usage the Reference
/// Class check asks about the surroundings of each enclosing function. With a
/// `Node::parent` root descent per question that was cubic and took 46
/// seconds; reading the parents from the usage's lineage takes about one. The
/// undefined name at the bottom must still be reported, so the usages are
/// really checked.
#[test]
fn budget_check_1000_nested_lambdas() {
    let lambdas: String = (0..1000).map(|i| format!("\\(a{i}) a{i} + ")).collect();
    let code = format!("f <- {lambdas}zz\n");
    let (elapsed, report) = check_one_file("lambdas.R", &code);
    assert!(
        report.contains("warning: zz is not defined [undefined-variable]"),
        "{report}"
    );
    assert_within_budget("check_1000_nested_lambdas", elapsed, 5000);
}

/// The package vector triggers binding collection. Climbing to the enclosing
/// function for each assignment and unknown RHS effect made this chain
/// quadratic. Check the innermost use so refusing the tree cannot pass.
#[test]
fn budget_check_4000_nested_package_bindings() {
    let code = format!(
        "libs <- c(\"dplyr\")\nsapply(libs, library, character.only = TRUE)\n{}zz\n",
        "x <- ".repeat(4000)
    );
    let (elapsed, report) = check_one_file("bindings.R", &code);
    assert!(
        report.contains("bindings.R:3:20001 warning: zz is not defined"),
        "{report}"
    );
    assert_within_budget("check_4000_nested_package_bindings", elapsed, 1000);
}

/// Restarting the descent from `bquote` for each evaluated operand makes
/// this sum quadratic. The deepest operand must bind `y` and the trailing
/// use of `zz` must still be diagnosed. The clock is the same sum with plain
/// operands, which are never visited as evaluated parts: about 7x on a
/// linear walk, 36x when each operand restarts the descent. The ratio is
/// checked without the CI relaxation (this size is near the nesting limit,
/// so a larger input would not be analysed at all).
#[test]
fn budget_check_7000_bquote_operands() {
    let sum = |operand: &str| {
        format!(
            "libs <- c(\"dplyr\")\nsapply(libs, library, character.only = TRUE)\nbase::bquote(.(y <- 1){})\ny + zz\n",
            operand.repeat(6999)
        )
    };
    let (unquoted, plain) = (sum(" + .(x)"), sum(" + x"));
    let mut times = [Vec::new(), Vec::new()];
    for _ in 0..3 {
        let (elapsed, report) = check_one_file("captures.R", &unquoted);
        assert!(!report.contains("y is not defined"), "{report}");
        assert!(
            report.contains("captures.R:4:5 warning: zz is not defined"),
            "{report}"
        );
        times[0].push(elapsed);
        times[1].push(check_one_file("captures.R", &plain).0);
    }
    for samples in &mut times {
        samples.sort();
    }
    let (unquoted, plain) = (times[0][1], times[1][1]);
    assert!(
        unquoted <= plain.mul_f64(15.0),
        "check_7000_bquote_operands: {unquoted:.1?} with unquoted operands, \
         more than 15x the {plain:.1?} with plain ones",
    );
}

/// `raven check` on 600 nested braced functions, each binding a local, the
/// same climb as `budget_check_1000_nested_lambdas` in another shape. It took
/// 23 seconds.
#[test]
fn budget_check_600_nested_functions() {
    let opened: String = (0..600)
        .map(|i| format!("f{i} <- function(a{i}) {{ v{i} <- a{i}\n"))
        .collect();
    let code = format!("{opened}zz\n{}", "}\n".repeat(600));
    let (elapsed, report) = check_one_file("functions.R", &code);
    assert!(
        report.contains("functions.R:601:1 warning: zz is not defined"),
        "{report}"
    );
    assert_within_budget("check_600_nested_functions", elapsed, 5000);
}

// ---------------------------------------------------------------------------
// Deep pipeline indentation budgets (issue #906)
// ---------------------------------------------------------------------------

/// `r <- x |>` followed by `steps` lines of `  f() |>`: one pipeline step per
/// line, which parses as a tree `steps` levels deep whose every level starts on
/// the assignment's row.
fn pipeline_one_step_per_line(steps: usize) -> String {
    format!(
        "x <- 1\nf <- function(v) v\nr <- x{}\n",
        " |>\n  f()".repeat(steps)
    )
}

/// Run `f` on a thread with the analysis stack. A tree this deep overflows a
/// test thread's 2 MiB.
fn on_analysis_stack<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    std::thread::Builder::new()
        .stack_size(raven::analysis_stack::stack_size())
        .spawn(f)
        .unwrap()
        .join()
        .unwrap()
}

/// The library walk checks even ordinary calls for top-level package
/// effects. Climbing from each call in a left-nested sum makes that
/// quadratic. Put a real load at the deepest point and time the walk alone.
#[test]
fn budget_library_walk_2000_calls() {
    let elapsed = on_analysis_stack(|| {
        let code = format!("library(stats){}\n", " + f(1)".repeat(2000));
        let tree = make_r_parser().parse(&code, None).unwrap();
        assert!(!tree.root_node().has_error());
        median_of_3(|| {
            let calls = raven::cross_file::source_detect::detect_library_calls(&tree, &code);
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].package, "stats");
        })
    });
    assert_within_budget("library_walk_2000_calls", elapsed, 8);
}

/// A source call at each depth of a sum used to trigger several root
/// descents per call. Keep lines short to isolate the walk from UTF-16 costs.
#[test]
fn budget_source_walk_2000_calls() {
    let elapsed = on_analysis_stack(|| {
        let code = format!("1{}\n", " +\nsource(\"b.R\", local = TRUE)".repeat(2000));
        let tree = make_r_parser().parse(&code, None).unwrap();
        assert!(!tree.root_node().has_error());
        median_of_3(|| {
            let calls = raven::cross_file::source_detect::detect_source_calls(&tree, &code);
            assert_eq!(calls.len(), 2000);
            assert!(calls.iter().all(|call| call.path == "b.R"
                && call.locality == raven::cross_file::SourceLocality::CurrentFrame
                && !call.is_function_scoped));
        })
    });
    assert_within_budget("source_walk_2000_calls", elapsed, 12);
}

/// Enter on the first continuation line of a 2100-step pipeline. Every
/// operator of the chain starts on the assignment's row, so the indentation
/// change collector visits all 2100 for a request about rows 2 and 3. It used
/// to climb to the root from each of them with repeated `Node::parent` calls,
/// which is cubic in the number of steps: this took 30 seconds and held up
/// every later request. It now skips the operators whose change begins below
/// the requested rows and takes about 2 ms. Without the skip it takes about
/// 260 ms even with single-descent climbs, so the budget sits between the two.
#[test]
fn budget_enter_in_2100_step_pipeline() {
    use raven::indentation::{IndentationConfig, on_type_indentation};

    let source = pipeline_one_step_per_line(2100);
    let elapsed = on_analysis_stack(move || {
        let tree = make_r_parser().parse(&source, None).unwrap();
        let config = IndentationConfig::default();
        let enter = || on_type_indentation(&tree, &source, Position::new(3, 0), &config);
        // The column under `x`, the start of the chain. A request that gave up
        // would be fast too, so the answer is part of the budget.
        assert_eq!(enter(), Some(5));
        median_of_3(|| assert_eq!(enter(), Some(5)))
    });
    assert_within_budget("enter_in_2100_step_pipeline", elapsed, 50);
}

/// The lint pass over the same pipeline. It collects the indentation change of
/// every operator, so it runs the two ancestor climbs 2100 times each. With
/// repeated `Node::parent` calls that took 30 seconds; with one root descent
/// per climb (`parser_pool::ancestors`) it takes about 0.3 seconds.
#[test]
fn budget_lint_2100_step_pipeline() {
    use raven::linting::{LintConfig, run_lints};

    // The last step sits at column 3, which neither continuation style accepts.
    // A pass that skipped the pipeline would be fast too, so the one diagnostic
    // it must report is part of the budget.
    let mut source = pipeline_one_step_per_line(2100);
    assert!(source.ends_with("\n  f()\n"));
    source.insert(source.len() - "  f()\n".len(), ' ');
    let elapsed = on_analysis_stack(move || {
        let tree = make_r_parser().parse(&source, None).unwrap();
        let mut config = LintConfig::default();
        config.enabled = true;
        let start = Instant::now();
        let found = run_lints(&source, tree.root_node(), &config);
        let elapsed = start.elapsed();
        let found: Vec<(u32, &str)> = found
            .iter()
            .map(|diagnostic| (diagnostic.range.start.line, diagnostic.message.as_str()))
            .collect();
        assert_eq!(
            found,
            [(2102, "Indentation should be 2 or 5 spaces, not 3.")]
        );
        elapsed
    });
    assert_within_budget("lint_2100_step_pipeline", elapsed, 5000);
}

/// Declarations are comments, and two passes cost time for each comment in
/// proportion to the file: looking up the comment's line by scanning from the
/// top, and the `box` export scan walking up from each comment through all
/// those above it. About 21 seconds for 50,000 `var` lines (and 25 to 60 for
/// 50,000 `source` lines, which take the same passes), under one now.
#[test]
fn budget_50000_var_directives() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("raven.toml"),
        "[packages]\nenabled = false\n",
    )
    .unwrap();
    let mut code = String::new();
    for i in 0..50_000 {
        writeln!(code, "# raven: var v{i}").unwrap();
    }
    code.push_str("print(v49999)\nprint(undeclared)\n");
    std::fs::write(dir.path().join("main.R"), code).unwrap();
    let start = Instant::now();
    let output = std::process::Command::new(raven_bin())
        .current_dir(dir.path())
        .args(["check", "--no-color", "."])
        .output()
        .unwrap();
    assert_within_budget("50000 var directives", start.elapsed(), 3_000);
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(!stdout.contains("v49999"), "{stdout}");
    assert!(stdout.contains("undeclared is not defined"), "{stdout}");
}

/// Forward directives, each checked for a missing file and a case mismatch:
/// to one file, to a case-mismatched spelling of it, to distinct missing
/// files, and with a `line=N` call site that has no call. About 2.5 seconds
/// for 5,000 of each, and twice that for twice as many.
#[test]
fn budget_20000_forward_directives() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("raven.toml"),
        "[packages]\nenabled = false\n",
    )
    .unwrap();
    std::fs::write(dir.path().join("s.R"), "s <- 1\n").unwrap();
    let mut code = String::new();
    for i in 0..5_000 {
        writeln!(code, "# raven: source s.R").unwrap();
        writeln!(code, "# raven: source S.R").unwrap();
        writeln!(code, "# raven: source m{i}.R").unwrap();
        writeln!(code, "# raven: source s.R line={}", i + 1).unwrap();
    }
    code.push_str("print(s)\nprint(undeclared)\n");
    std::fs::write(dir.path().join("main.R"), code).unwrap();
    let start = Instant::now();
    let output = std::process::Command::new(raven_bin())
        .current_dir(dir.path())
        .args(["check", "--no-color", "."])
        .output()
        .unwrap();
    assert_within_budget("20000 forward directives", start.elapsed(), 10_000);
    let stdout = String::from_utf8(output.stdout).unwrap();
    let count = |code: &str| stdout.lines().filter(|line| line.ends_with(code)).count();
    assert_eq!(
        count("[source-path-case-mismatch]"),
        5_000,
        "{stdout:.2000}"
    );
    assert_eq!(count("[unresolved-source-path]"), 5_000, "{stdout:.2000}");
    assert!(
        stdout.contains("undeclared is not defined"),
        "{stdout:.2000}"
    );
}

/// A temporary directory holding `p.R` and `s.R`, with the URIs of its
/// `main.R` and of the directory itself.
fn directive_graph_workspace() -> (
    tempfile::TempDir,
    tower_lsp::lsp_types::Url,
    tower_lsp::lsp_types::Url,
) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("p.R"), "p <- 1\n").unwrap();
    std::fs::write(dir.path().join("s.R"), "s <- 1\n").unwrap();
    let uri = tower_lsp::lsp_types::Url::from_file_path(dir.path().join("main.R")).unwrap();
    let root = tower_lsp::lsp_types::Url::from_directory_path(dir.path()).unwrap();
    (dir, uri, root)
}

/// Each backward directive is a graph edge into the file. Updating the file
/// again (as `raven check` does after indexing) removed each old edge with
/// its own pass over all of them: minutes for 50,000, about a second now.
#[test]
fn budget_graph_reupdate_50000_sourced_by_directives() {
    use raven::cross_file::{BackwardDirective, CallSiteSpec, CrossFileMetadata, DependencyGraph};

    let (_dir, uri, root) = directive_graph_workspace();
    let meta = CrossFileMetadata {
        sourced_by: (0..50_000)
            .map(|line| BackwardDirective {
                path: "p.R".to_owned(),
                call_site: CallSiteSpec::Line(line + 1),
                directive_line: line,
            })
            .collect(),
        ..Default::default()
    };
    let mut graph = DependencyGraph::new();
    let start = Instant::now();
    graph.update_file(&uri, &meta, Some(&root), |_| None);
    graph.update_file(&uri, &meta, Some(&root), |_| None);
    assert_within_budget("50000 sourced-by directives, twice", start.elapsed(), 6_000);
    assert_eq!(graph.get_dependents(&uri).len(), 50_000);
}

/// A backward directive without `line=` finds its call site by reading the
/// parent. Repeated directives naming one parent read and scanned it once
/// each: about 30 seconds for 20,000 of them and a 20,000-line parent, and
/// once in all now.
#[test]
fn budget_graph_update_20000_inferred_sourced_by_directives() {
    use raven::cross_file::{BackwardDirective, CallSiteSpec, CrossFileMetadata, DependencyGraph};

    let (_dir, uri, root) = directive_graph_workspace();
    let meta = CrossFileMetadata {
        sourced_by: (0..20_000)
            .map(|line| BackwardDirective {
                path: "p.R".to_owned(),
                call_site: CallSiteSpec::Default,
                directive_line: line,
            })
            .collect(),
        ..Default::default()
    };
    let mut parent = "x <- 1\n".repeat(20_000);
    parent.push_str("source(\"main.R\")\n");
    let mut graph = DependencyGraph::new();
    let start = Instant::now();
    graph.update_file(&uri, &meta, Some(&root), |_| Some(parent.clone()));
    assert_within_budget(
        "20000 inferred sourced-by directives",
        start.elapsed(),
        2_000,
    );
    // The directives repeat one relationship, so one edge stays, at the call.
    let dependents = graph.get_dependents(&uri);
    assert_eq!(dependents.len(), 1);
    assert_eq!(dependents[0].call_site_line, Some(20_000));
}

/// Each `source()` call compared itself with every directive naming the same
/// file, cloning both URLs per comparison: about 30 seconds for one graph
/// update of 50,000 directives and 10,000 calls, about one now.
/// Measured on the graph alone, since checking the file also costs time for
/// each call that this doesn't cover.
#[test]
fn budget_graph_update_50000_directives_and_10000_calls_to_one_file() {
    use raven::cross_file::{CrossFileMetadata, DependencyGraph, ForwardSource};

    let (_dir, uri, root) = directive_graph_workspace();
    let source = |line: u32, is_directive: bool| ForwardSource {
        path: "s.R".to_owned(),
        line,
        is_directive,
        ..Default::default()
    };
    let meta = CrossFileMetadata {
        sources: (0..50_000)
            .map(|line| source(line, true))
            .chain((50_000..60_000).map(|line| source(line, false)))
            .collect(),
        ..Default::default()
    };
    let mut graph = DependencyGraph::new();
    let start = Instant::now();
    graph.update_file(&uri, &meta, Some(&root), |_| None);
    assert_within_budget("50000 directives and 10000 calls", start.elapsed(), 6_000);
    // A directive covers only a call at its own site, so every edge stays.
    assert_eq!(graph.get_dependencies(&uri).len(), 60_000);
}

/// The missing-file and case-mismatch checks compared every `source()` call
/// with every `line=N` directive in the file: about 20 seconds for 40,000 of
/// each (so over a minute for 80,000), about 5 for 80,000 now that each call
/// is looked up by line. Measured on the diagnostics alone, since checking
/// the file also costs time for each call that this doesn't cover.
#[test]
fn budget_source_path_diagnostics_80000_calls_and_line_directives() {
    use raven::cross_file::{CaseMismatchSeverity, CrossFileMetadata, ForwardSource};

    let (dir, uri, root) = directive_graph_workspace();
    std::fs::write(dir.path().join("t.R"), "t <- 1\n").unwrap();
    let source = |path: &str, line: u32, is_directive: bool| ForwardSource {
        path: path.to_owned(),
        line,
        is_directive,
        explicit_line: is_directive,
        ..Default::default()
    };
    // Directive `i` names `s.R` at call `i`'s line and the call sources
    // `t.R`, so no directive covers a call.
    let meta = CrossFileMetadata {
        sources: (0..80_000)
            .map(|line| source("s.R", line, true))
            .chain((0..80_000).map(|line| source("t.R", line, false)))
            .collect(),
        ..Default::default()
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let start = Instant::now();
    let diagnostics = runtime.block_on(raven::handlers::diagnostics_async_standalone(
        &uri,
        Vec::new(),
        &meta,
        Some(&root),
        Some(tower_lsp::lsp_types::DiagnosticSeverity::WARNING),
        CaseMismatchSeverity::Auto,
        u32::MAX,
    ));
    assert_within_budget("80000 calls and line=N directives", start.elapsed(), 12_000);
    assert!(diagnostics.is_empty(), "{:?}", diagnostics.first());
}

/// An open buffer the project excludes keeps its edges to the files it
/// sources, marked so they lend it nothing. Marking each edge scanned all of
/// the target's incoming edges: about 25 seconds for 20,000 directives naming
/// one helper, milliseconds now.
#[test]
fn budget_excluded_buffer_with_20000_directives_to_one_helper() {
    use raven::cross_file::{CrossFileMetadata, DependencyGraph, ForwardSource};

    let (dir, uri, root) = directive_graph_workspace();
    let meta = CrossFileMetadata {
        sources: (0..20_000)
            .map(|line| ForwardSource {
                path: "s.R".to_owned(),
                line,
                is_directive: true,
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    };
    let mut graph = DependencyGraph::new();
    graph.update_file(&uri, &meta, Some(&root), |_| None);
    let start = Instant::now();
    assert!(graph.make_forward_edges_non_lending_for_test(&uri));
    assert_within_budget("excluded buffer, 20000 directives", start.elapsed(), 1_000);
    let helper = tower_lsp::lsp_types::Url::from_file_path(dir.path().join("s.R")).unwrap();
    let dependents = graph.get_dependents(&helper);
    assert_eq!(dependents.len(), 20_000);
    assert!(dependents.iter().all(|edge| edge.non_lending));
}

// ---------------------------------------------------------------------------
// Per-node line lookups
// ---------------------------------------------------------------------------

/// `raven check` on a file `name` holding `code`, in a workspace of its own
/// with package loading off, so the time does not depend on whether R is
/// installed. Returns the elapsed time and the text report.
fn check_one_file(name: &str, code: &str) -> (Duration, String) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join(name), code).unwrap();
    std::fs::write(
        dir.path().join("raven.toml"),
        "[packages]\nenabled = false\n",
    )
    .unwrap();
    let start = Instant::now();
    let output = std::process::Command::new(raven_bin())
        .current_dir(dir.path())
        .args(["check", "--no-color", name])
        .output()
        .unwrap();
    let elapsed = start.elapsed();
    assert!(matches!(output.status.code(), Some(0 | 1)), "{output:?}");
    (elapsed, String::from_utf8(output.stdout).unwrap())
}

/// One more byte of comment used to trigger two more parses in the disk
/// fallback. Use the same workload at the full-index limit as the clock: the
/// ratio is checked without the CI relaxation.
#[test]
fn budget_check_oversized_scan() {
    let limit = raven::workspace_index::WorkspaceIndexConfig::default().max_file_size_bytes;
    let row = "x <- 1234567890  # hello world\n";
    let mut code = row.repeat((limit - 32) / row.len()) + "y <- missing_value\n#";
    code.push_str(&" ".repeat(limit - code.len()));
    let mut times = [Vec::new(), Vec::new()];
    for _ in 0..3 {
        let (before, report) = check_one_file("wide.R", &code);
        let (after, oversized) = check_one_file("wide.R", &format!("{code} "));
        assert!(report.contains("missing_value is not defined"), "{report}");
        assert_eq!(oversized, report);
        times[0].push(before);
        times[1].push(after);
    }
    for samples in &mut times {
        samples.sort();
    }
    // Both medians come from the same machine, so compare them directly; the
    // CI relaxation would let the 1.6x disk-fallback regression through.
    let (at_limit, oversized) = (times[0][1], times[1][1]);
    assert!(
        oversized <= at_limit.mul_f64(1.4),
        "check_oversized_scan: one byte over the limit took {oversized:.1?}, \
         more than 1.4x the {at_limit:.1?} at the limit",
    );
}

/// 100,000 comment lines. Classifying each comment for `# raven: ignore`
/// looked its line up with `lines().nth(row)`, and the `#' @export` check for
/// box modules scanned back over every earlier comment, so `raven check` took
/// 46 seconds. Each comment's line now comes from its own byte offset, and it
/// takes about a second. The
/// trailing `# raven: ignore` must still suppress its line, so the comments
/// are really classified.
#[test]
fn budget_check_100000_comment_lines() {
    let code = "# c\n".repeat(100_000) + "y <- yy # raven: ignore\nz <- zz\n";
    let (elapsed, report) = check_one_file("comments.R", &code);
    assert!(!report.contains("yy is not defined"), "{report}");
    assert!(
        report.contains("comments.R:100002:6 warning: zz is not defined"),
        "{report}"
    );
    assert_within_budget("check_100000_comment_lines", elapsed, 8000);
}

/// 40,000 `library()` calls. Each call's attach position looked its line up
/// with `lines().nth(row)` on every metadata pass, so `raven check` took 67
/// seconds (17 to 30 at 20,000 calls). It now takes about 2.
#[test]
fn budget_check_40000_library_calls() {
    let code = "library(zzz)\n".repeat(40_000) + "z <- zz\n";
    let (elapsed, report) = check_one_file("libraries.R", &code);
    assert!(
        report.contains("libraries.R:40001:6 warning: zz is not defined"),
        "{report}"
    );
    assert_within_budget("check_40000_library_calls", elapsed, 8000);
}

/// True when `R` is on `PATH`; otherwise says why the test is skipped.
fn r_available() -> bool {
    let available = std::process::Command::new("R")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    if !available {
        eprintln!("skipping: no R on PATH");
    }
    available
}

/// A package whose NAMESPACE imports 20,000 packages that aren't installed,
/// with package loading on. The prefetch caches an entry for each package,
/// and each insert copied the whole per-package cache and then the whole
/// combined cache, so `raven check` took 14 seconds (30 at 30,000). A
/// prefetch now publishes each cache once per dependency level, and the
/// check takes about 5 seconds, nearly all of it in R. The imports are in
/// NAMESPACE rather than `library()` calls because many attached packages
/// also slow the per-call diagnostics, which this test isn't about.
#[test]
fn budget_check_20000_uninstalled_imported_packages() {
    if !r_available() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::write(root.join("DESCRIPTION"), "Package: foo\nVersion: 1.0\n").unwrap();
    let namespace: String = (0..20_000).map(|i| format!("import(pkg{i})\n")).collect();
    std::fs::write(root.join("NAMESPACE"), namespace).unwrap();
    std::fs::create_dir(root.join("R")).unwrap();
    std::fs::write(
        root.join("R/a.R"),
        "library(notinstalledzz)\nf <- function() zz\n",
    )
    .unwrap();
    std::fs::write(root.join("raven.toml"), "[packages]\nenabled = true\n").unwrap();
    let start = Instant::now();
    let output = std::process::Command::new(raven_bin())
        .current_dir(root)
        .args(["check", "--no-color", "R/a.R"])
        .output()
        .unwrap();
    let elapsed = start.elapsed();
    assert!(matches!(output.status.code(), Some(0 | 1)), "{output:?}");
    let report =
        String::from_utf8(output.stdout).unwrap() + &String::from_utf8(output.stderr).unwrap();
    assert!(
        report.contains("R/a.R:2:17 warning: zz is not defined"),
        "{report}"
    );
    // Package loading was on: the attached package was looked up.
    assert!(
        report.contains("couldn't load exported symbols for notinstalledzz."),
        "{report}"
    );
    assert_within_budget("check_20000_uninstalled_imported_packages", elapsed, 10000);
}

/// `c0,c1,…` — a suppression code list of `n` codes that match no rule.
fn long_code_list(n: usize) -> String {
    (0..n)
        .map(|i| format!("c{i}"))
        .collect::<Vec<_>>()
        .join(",")
}

/// A block suppression with a long code list over many lines. Each line used
/// to hold its own copy of the list, merged twice with a linear membership
/// test, which is quadratic in the list length: 3000 codes over 20,000 lines
/// took two minutes and 2.6 GB. Blocks are now stored once as ranges.
#[test]
fn budget_lint_long_suppression_code_lists() {
    use raven::linting::{LintConfig, run_lints};

    // The listed `trailing_whitespace` must still suppress inside the block,
    // and the unlisted `assignment_operator` must still be reported, so a pass
    // that dropped the marker or the lints is not fast for the wrong reason.
    // (`line_length` covers the long marker line itself.)
    let codes = long_code_list(2000) + ",trailing_whitespace,line_length";
    let body = "x <- 1\n".repeat(10_000);
    for (start, end) in [
        (format!("# nolint start: {codes}"), "# nolint end"),
        (
            format!("# raven: ignore-start[{codes}]"),
            "# raven: ignore-end",
        ),
    ] {
        let source = format!("{start}\n{body}y = 2 \n{end}\nz = 3 \n");
        let label = format!("lint_long_suppression_code_list ({end})");
        let elapsed = on_analysis_stack(move || {
            let tree = make_r_parser().parse(&source, None).unwrap();
            let mut config = LintConfig::default();
            config.enabled = true;
            let start = Instant::now();
            let found = run_lints(&source, tree.root_node(), &config);
            let elapsed = start.elapsed();
            let mut found: Vec<(u32, String)> = found
                .iter()
                .map(|d| {
                    let code = match &d.code {
                        Some(tower_lsp::lsp_types::NumberOrString::String(s)) => s.clone(),
                        other => format!("{other:?}"),
                    };
                    (d.range.start.line, code)
                })
                .collect();
            found.sort();
            assert_eq!(
                found,
                [
                    (10_001, "assignment_operator".to_string()),
                    (10_003, "assignment_operator".to_string()),
                    (10_003, "trailing_whitespace".to_string()),
                ]
            );
            elapsed
        });
        assert_within_budget(&label, elapsed, 1000);
    }
}

/// `raven check` reads lint suppressions even with linting off (for the
/// unused-suppression sweep), so the same quadratic expansion slowed it too.
/// Each analyzer finding is also tested against every listed code; that test
/// allocated per code, so 20,000 findings under a 3000-code marker took 20 s.
/// Many `ignore-file` markers used to be merged one at a time, each merge
/// hashing every code accumulated so far: quadratic in the marker count.
#[test]
fn budget_check_long_suppression_code_list() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("raven.toml"),
        "[packages]\nenabled = false\n",
    )
    .unwrap();
    let codes = long_code_list(3000);
    let findings: String = (0..10_000).map(|i| format!("print(u{i})\n")).collect();
    let cases = [
        (
            "a block over quiet lines",
            format!(
                "# raven: ignore-start[{codes},undefined-variable]\n{}print(missing_a)\n\
                 # raven: ignore-end\nprint(missing_b)\n",
                "x <- 1\n".repeat(10_000)
            ),
            1,
            "missing_b",
        ),
        (
            "a block over a finding per line",
            format!("# raven: ignore-start[{codes}]\n{findings}# raven: ignore-end\n"),
            10_000,
            "",
        ),
        (
            "a file marker over a finding per line",
            format!("# raven: ignore-file[{codes},undefined-variable]\n{findings}print(u0)\n"),
            0,
            "",
        ),
        (
            "many file markers",
            // 20,000 markers of 9-20 distinct codes each: every merge takes
            // the long-list path, and none lists `undefined-variable`.
            (0..20_000)
                .map(|i| {
                    let codes: Vec<String> = (0..9 + i % 12).map(|k| format!("m{i}x{k}")).collect();
                    format!("# raven: ignore-file[{}]\n", codes.join(","))
                })
                .collect::<String>()
                + "print(missing_c)\n",
            1,
            "missing_c",
        ),
    ];
    for (label, code, reported, missing) in cases {
        std::fs::write(dir.path().join("long.R"), code).unwrap();
        let start = Instant::now();
        let output = std::process::Command::new(raven_bin())
            .current_dir(dir.path())
            .args(["check", "--no-color", "long.R"])
            .output()
            .unwrap();
        assert_within_budget(
            &format!("check_long_suppression_code_list ({label})"),
            start.elapsed(),
            2500,
        );
        // A crash prints nothing, which would pass a count of zero: check the
        // exit status (1 when a warning is reported) and the summary line.
        assert_eq!(
            output.status.code(),
            Some(i32::from(reported > 0)),
            "{label}: {output:?}"
        );
        let stdout = String::from_utf8(output.stdout).unwrap();
        let summary = format!("{reported} issues (0 errors, {reported} warnings,");
        assert!(
            stdout
                .lines()
                .last()
                .is_some_and(|l| l.starts_with(&summary)),
            "{label}: {stdout}"
        );
        let undefined: Vec<&str> = stdout
            .lines()
            .filter(|l| l.contains("is not defined"))
            .collect();
        assert_eq!(undefined.len(), reported, "{label}: {stdout}");
        if reported == 1 {
            assert!(undefined[0].contains(&format!("{missing} is")), "{stdout}");
        }
    }
}

/// Write `main.R` sourcing `n` distinct files in one directory, `lib/`. When
/// `case_mismatched`, each file is stored as `lib/F{i}.R` but sourced as
/// `lib/f{i}.R`, so every call resolves through the case-lenient path. With
/// `cd`, `main.R` starts with `# raven: cd .`, so it proposes a working
/// directory to every file it sources and each call is resolved for that too.
fn source_one_directory(n: usize, case_mismatched: bool, cd: bool) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let lib = dir.path().join("lib");
    std::fs::create_dir(&lib).unwrap();
    let mut main = String::new();
    if cd {
        main.push_str("# raven: cd .\n");
    }
    for i in 1..=n {
        let stored = if case_mismatched {
            format!("F{i}.R")
        } else {
            format!("f{i}.R")
        };
        std::fs::write(lib.join(stored), format!("f{i} <- function() {i}\n")).unwrap();
        writeln!(main, "source(\"lib/f{i}.R\")").unwrap();
    }
    writeln!(main, "f1() + f{n}()").unwrap();
    std::fs::write(dir.path().join("main.R"), main).unwrap();
    // A case mismatch is information on a case-insensitive host and a
    // warning on a case-sensitive one; pin it so the exit status is 0 on both.
    std::fs::write(
        dir.path().join("raven.toml"),
        "[packages]\nenabled = false\n[crossFile]\ncaseMismatchSeverity = \"information\"\n",
    )
    .unwrap();
    dir
}

/// Check `main.R` from [`source_one_directory`]. Each resolution used to read
/// the whole target directory, so `n` sources cost `n²` directory entries.
fn check_source_one_directory(n: usize, case_mismatched: bool, cd: bool, label: &str) -> String {
    let dir = source_one_directory(n, case_mismatched, cd);
    let start = Instant::now();
    let output = std::process::Command::new(raven_bin())
        .current_dir(dir.path())
        .args(["check", "--no-color", "main.R"])
        .output()
        .unwrap();
    assert_within_budget(label, start.elapsed(), 2500);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(!stdout.contains("is not defined"), "{stdout}");
    assert!(!stdout.contains("unresolved-source-path"), "{stdout}");
    stdout
}

#[test]
fn budget_source_5000_present_files_in_one_directory() {
    let stdout = check_source_one_directory(5000, false, false, "5000 sources into one directory");
    assert!(stdout.ends_with("0 issues (0 errors, 0 warnings, 0 infos, 0 hints, 0 notes)\n"));
}

#[test]
fn budget_source_5000_case_mismatched_files_in_one_directory() {
    let stdout = check_source_one_directory(
        5000,
        true,
        false,
        "5000 case-mismatched sources into one directory",
    );
    let mismatches = stdout
        .lines()
        .filter(|l| l.ends_with("[source-path-case-mismatch]"))
        .count();
    assert_eq!(mismatches, 5000, "{stdout}");
}

/// A parent under `# raven: cd` proposes its directory to every file it
/// sources, which resolves each of its calls once more (`parent_wd_proposals`).
#[test]
fn budget_source_5000_case_mismatched_files_in_one_directory_under_cd() {
    let stdout = check_source_one_directory(
        5000,
        true,
        true,
        "5000 case-mismatched sources into one directory under cd",
    );
    let mismatches = stdout
        .lines()
        .filter(|l| l.ends_with("[source-path-case-mismatch]"))
        .count();
    assert_eq!(mismatches, 5000, "{stdout}");
}

// ---------------------------------------------------------------------------
// Many syntax errors
// ---------------------------------------------------------------------------

/// Runs `raven check` on `contents`, saved as `file` in a fresh directory
/// with package loading off (so the time does not depend on whether R is
/// installed), and returns the exit status, the report, and the time taken.
///
/// `raven check` runs as a child that is killed after `20 s × ci_factor()`,
/// so a regression fails within the budget rather than holding CI for
/// minutes.
fn check_with_deadline(
    label: &str,
    file: &str,
    contents: &str,
) -> (std::process::ExitStatus, String, Duration) {
    check_with_config_and_deadline(
        label,
        file,
        contents,
        "[packages]\nenabled = false\n",
        Duration::from_secs(20),
    )
}

/// [`check_with_deadline`] with `config` as the `raven.toml` and the child
/// killed after `deadline × ci_factor()`.
fn check_with_config_and_deadline(
    label: &str,
    file: &str,
    contents: &str,
    config: &str,
    deadline: Duration,
) -> (std::process::ExitStatus, String, Duration) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join(file), contents).unwrap();
    std::fs::write(dir.path().join("raven.toml"), config).unwrap();
    let report_path = dir.path().join("report.txt");
    let deadline = deadline.mul_f64(ci_factor());
    let start = Instant::now();
    let mut child = std::process::Command::new(raven_bin())
        .current_dir(dir.path())
        .args([
            "check",
            "--config",
            "raven.toml",
            "--color",
            "never",
            "--quiet",
            file,
        ])
        .stdout(std::fs::File::create(&report_path).unwrap())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if start.elapsed() > deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("Time budget exceeded for {label}: still running after {deadline:?}");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let elapsed = start.elapsed();
    (
        status,
        std::fs::read_to_string(&report_path).unwrap(),
        elapsed,
    )
}

/// The 800 broken lists form one wide ERROR node on tree-sitter 0.26.
/// Time only the data-package walk so scope lookups in other passes cannot
/// mask a return to indexed child access. The prefix checks visit order
/// across siblings and inside a nested call on the same recovered tree.
#[test]
fn budget_data_packages_wide_recovery_node() {
    let code = String::from(
        "data(a, package = 'first')\n\
         list(utils::data(b, package = 'second'), data(c, package = 'third'))\n",
    ) + &"x <- list(if (a {source(\"b.R\")}), 2)\n".repeat(800);
    let tree = make_r_parser().parse(&code, None);
    let root = tree.as_ref().unwrap().root_node();
    assert!(root.is_error() && root.child_count() > 7_000);
    let elapsed = median_of_3(|| {
        let packages = raven::test_utils::extract_data_packages(&tree, &code);
        assert_eq!(packages, ["first", "second", "third"]);
    });
    assert_within_budget("data_packages_wide_recovery_node", elapsed, 30);
}

/// Moving one closing parenthesis per line turns 800 lists into a single
/// wide ERROR node. Compare the CLI walk on both trees without CI relaxation.
#[test]
fn budget_referenced_packages_wide_recovery_node() {
    let prefix = "pkgA::f\nlibrary(pkgB)\nrequireNamespace(\"pkgC\")\n";
    let clean = prefix.to_owned() + &"x <- list(if (a) {source(\"b.R\")}, 2)\n".repeat(800);
    let wide = prefix.to_owned() + &"x <- list(if (a {source(\"b.R\")}), 2)\n".repeat(800);
    let mut parser = make_r_parser();
    let clean_tree = parser.parse(&clean, None).unwrap();
    let wide_tree = parser.parse(&wide, None).unwrap();
    assert!(!clean_tree.root_node().has_error());
    let root = wide_tree.root_node();
    assert!(root.is_error() && root.child_count() > 7_000);

    let expected = std::collections::BTreeSet::from(["pkgA", "pkgB", "pkgC"].map(String::from));
    let measure = |tree: &tree_sitter::Tree, code: &str| {
        median_of_3(|| {
            let packages = raven::test_utils::collect_referenced_packages(tree, code);
            assert_eq!(packages, expected);
        })
    };
    let clean = measure(&clean_tree, &clean);
    let wide = measure(&wide_tree, &wide);
    // On an Apple Silicon laptop the wide walk took about 0.66x the clean
    // walk with a cursor and about 42x with indexed children. Leave room for scheduling noise on CI.
    assert!(
        wide <= clean * 3,
        "referenced packages: wide recovery node took {wide:?}, more than 3x the clean walk ({clean:?})",
    );
}

/// `raven packages fetch` used to build the whole cross-file index to list
/// package names: 4 seconds and 266 MB for 1,000 scripts, before its first
/// request. Only a bare `p_load()` needs it, and one build settles them all.
#[test]
fn budget_fetch_package_names_builds_no_index() {
    let dir = tempfile::tempdir().unwrap();
    let write = |name: &str, text: &str| std::fs::write(dir.path().join(name), text).unwrap();
    write("config.R", "library(pacman)\n");
    for i in 0..50 {
        let text = format!("source(\"config.R\")\nlibrary(pkg{i})\n");
        write(&format!("script{i}.R"), &text);
    }
    let (names, index_builds) = raven::test_utils::fetch_package_names(dir.path());
    assert_eq!((names.len(), index_builds), (51, 0));

    for i in 0..5 {
        let text = format!("source(\"config.R\")\np_load(bare{i})\n");
        write(&format!("bare{i}.R"), &text);
    }
    let (names, index_builds) = raven::test_utils::fetch_package_names(dir.path());
    assert_eq!((names.len(), index_builds), (56, 1));
}

/// Each ignored target on a long non-ASCII line used to rescan the line
/// twice for each endpoint, both in the original tree and after recovery.
#[test]
fn budget_check_suppressed_assignment_targets() {
    let measure = |n: usize| {
        let source = format!("f(1 2)\n{}# raven: ignore\n", r#""é" <- 1; "#.repeat(n));
        median_of_3(|| {
            let (status, report, _) =
                check_with_deadline("suppressed_targets", "targets.R", &source);
            assert_eq!(status.code(), Some(1));
            assert_eq!(report.matches("[syntax-error]").count(), 1);
            assert!(!report.contains("[assign-to-string-literal]"));
        })
    };
    let small = measure(8_000);
    let large = measure(24_000);
    assert!(
        large < small * 5 + Duration::from_millis(150),
        "{small:?} -> {large:?}"
    );
}

/// A cluster on one line stays under the distinct-row limit. Every
/// header has a long suffix, but only a bounded number may reach the
/// parser. Also exercise successful confirmation with the same long tail.
#[test]
fn budget_check_broken_function_headers() {
    let measure = |n: usize| {
        let header =
            "f <- function(x, y {\n  z <- 1\n  if (is.null(x)) {\n    return(NULL)\n  }\n  x\n}\n";
        let tail = "q <- 1\n".repeat(20 * n);
        let cluster = "g <- function(a { a }; ".repeat(n);
        let single = format!("{header}{tail}");
        let many = format!("{header}{cluster}\n{tail}");
        median_of_3(|| {
            for (source, expected) in [(&single, 1), (&many, 2 * n + 3)] {
                let (status, report, _) =
                    check_with_deadline("broken_headers", "headers.R", source);
                assert_eq!(status.code(), Some(1));
                assert!(report.contains("headers.R:1:14 error: Unclosed `(`"));
                assert_eq!(report.matches("[syntax-error]").count(), expected);
            }
        })
    };
    // Each missing paren counts toward the 1,024-level nesting limit.
    let small = measure(500);
    let large = measure(1_000);
    assert!(
        large < small * 3 + Duration::from_millis(150),
        "{small:?} -> {large:?}"
    );
    assert_within_budget("check_broken_function_headers", large, 5_000);
}

/// Keep many broken headers on one row, below the fault-row gate. The
/// parser can refuse long runs of assignments after a missing loop closer,
/// so grow the tail in bytes as well as statements. A single repair must
/// expose the invalid target, while the cluster must retain its first pass.
/// The header scan stops at the cluster's second header, so doubling the
/// cluster mostly times the reparse; `single`'s tail is what times the scan.
#[test]
fn budget_check_broken_loop_headers() {
    let measure = |n: usize| {
        let header = "for (i in 1:3 { TRUE <- 2 }\n";
        let tail = format!("q <- 1 # {}\n", "long tail ".repeat(20)).repeat(2 * n);
        let cluster = "while (ok { break }; ".repeat(n);
        let single = format!("{header}{tail}");
        let many = format!("{header}{cluster}\n{tail}");
        median_of_3(|| {
            let check = |source: &str, expected| {
                let (status, report, _) = check_with_deadline("broken_loops", "loops.R", source);
                assert_eq!(status.code(), Some(1));
                assert_eq!(report.matches("[syntax-error]").count(), expected);
                report
            };
            let report = check(&single, 1);
            assert!(report.contains("loops.R:1:5 error: Unclosed `(`"));
            assert!(report.contains("loops.R:1:17 error:"));
            check(&many, 2 * n + 1);
        })
    };
    let small = measure(500);
    let large = measure(1_000);
    assert!(
        large < small * 3 + Duration::from_millis(150),
        "{small:?} -> {large:?}"
    );
    assert_within_budget("check_broken_loop_headers", large, 5_000);
}

/// A clean block tail exposes an adjacent pair. The following cluster
/// of errors has many overlapping suffixes, each with a long valid tail.
/// Doubling both must not quadruple the cost of rechecking statements.
#[test]
fn budget_check_overlapping_statement_tails() {
    let measure = |n: usize| {
        let source = format!(
            "f <- function() {{\n  x <- 1 + * 2\n  a b\n}}\n{}\n{}",
            "z <- * 2; ".repeat(n),
            "q <- 1\n".repeat(n),
        );
        median_of_3(|| {
            let (status, report, _) = check_with_deadline("statement_tails", "tails.R", &source);
            assert_eq!(status.code(), Some(1));
            assert!(report.contains("tails.R:3:5 error: Unexpected expression"));
            assert_eq!(report.matches("[syntax-error]").count(), n + 2);
        })
    };
    let small = measure(8_000);
    let large = measure(16_000);
    assert!(
        large < small * 3 + Duration::from_millis(150),
        "{small:?} -> {large:?}"
    );
    assert_within_budget("check_overlapping_statement_tails", large, 5_000);
}

/// 1 MB of `)\n`: 500,000 lines, each a stray closer and so a syntax error.
/// The root has one child per line, so any per-error step that walks the
/// file or the root's children makes the pass quadratic in the number of
/// errors. Before the byte-offset line lookups, `raven check` took 4 seconds
/// at 20,000 lines and 40 at 80,000; at this size it would take about 25
/// minutes. Every error must still be reported.
#[test]
fn budget_check_500000_stray_closers() {
    const LINES: usize = 500_000;
    let (status, report, elapsed) = check_with_deadline(
        "check_500000_stray_closers",
        "closers.R",
        &")\n".repeat(LINES),
    );
    assert_eq!(status.code(), Some(1), "syntax errors fail the check");
    let stray = report
        .lines()
        .filter(|line| line.ends_with("error: Missing opening `(` [syntax-error]"))
        .count();
    assert_eq!(stray, LINES, "one diagnostic per line");
    assert!(
        report.contains("closers.R:500000:1 error: Missing opening `(` [syntax-error]"),
        "the last line's error is on its own row"
    );
    assert_within_budget("check_500000_stray_closers", elapsed, 10_000);
}

/// 400 KB of mis-decoded text on one line: `rÐ¢Ð¨` (UTF-8 read as Latin-1
/// and saved again) 44,444 times, which R parses as two syntax errors and
/// two undefined names per copy. Each error's UTF-16 column used to be
/// counted from the start of the line, so the line's errors were quadratic:
/// `raven check` took 78 seconds. Every error must still be reported, at its
/// UTF-16 column.
#[test]
fn budget_check_one_long_line_of_syntax_errors() {
    const COPIES: usize = 44_444;
    let (status, report, elapsed) = check_with_deadline(
        "check_one_long_line_of_syntax_errors",
        "mojibake.R",
        &("rÐ¢Ð¨".repeat(COPIES) + "\n"),
    );
    assert_eq!(status.code(), Some(1), "syntax errors fail the check");
    let errors = report
        .lines()
        .filter(|line| line.ends_with("error: R code could not be parsed here [syntax-error]"))
        .count();
    assert_eq!(errors, 2 * COPIES, "two syntax errors per copy");
    // The last error is the last copy's `¨`, at 0-based UTF-16 column
    // 5 × 44,443 + 4; the report counts from 1.
    assert!(
        report.contains(&format!(
            "mojibake.R:1:{} error: R code could not be parsed here [syntax-error]",
            5 * (COPIES - 1) + 5
        )),
        "the last error is at its UTF-16 column"
    );
    assert_within_budget("check_one_long_line_of_syntax_errors", elapsed, 10_000);
}

// ---------------------------------------------------------------------------
// Lint findings
// ---------------------------------------------------------------------------

/// 80,000 lines of `c(1 ,2)`, two `commas` findings per line, with linting
/// turned on by `raven.toml` as a committed project config would. Each lint
/// finding looked its line up with `lines().nth(row)`, so lint time was
/// findings × file length: `raven check` took about 100 seconds. The rules
/// now share one line lookup per pass (`linting::lint_text`) and it takes
/// about 8, of which about 6 is analysis that runs with linting off. Every
/// finding must still be reported, at its column.
#[test]
fn budget_check_lint_80000_comma_lines() {
    const LINES: usize = 80_000;
    let (status, report, elapsed) = check_with_config_and_deadline(
        "check_lint_80000_comma_lines",
        "commas.R",
        &"c(1 ,2)\n".repeat(LINES),
        "[packages]\nenabled = false\n[linting]\nenabled = true\n",
        Duration::from_secs(60),
    );
    assert!(matches!(status.code(), Some(0 | 1)), "{status:?}");
    let commas = report.lines().filter(|l| l.ends_with("[commas]")).count();
    assert_eq!(commas, 2 * LINES, "two comma findings per line");
    assert!(
        report.contains(&format!(
            "commas.R:{LINES}:5 info: Missing space after `,`. [commas]"
        )),
        "the last line's finding is on its own row"
    );
    assert_within_budget("check_lint_80000_comma_lines", elapsed, 30_000);
}

// ---------------------------------------------------------------------------
// Diagnostic checks per identifier
// ---------------------------------------------------------------------------

/// CPU time the calling thread has used. Load on the machine delays a thread
/// without adding to its CPU time, so a ratio of two CPU times holds steadier
/// than a ratio of wall times.
#[cfg(unix)]
fn thread_cpu_time() -> Duration {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `now` is a valid, writable timespec for the call to fill in.
    let status = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut now) };
    assert_eq!(status, 0, "clock_gettime(CLOCK_THREAD_CPUTIME_ID) failed");
    Duration::new(now.tv_sec as u64, now.tv_nsec as u32)
}

/// Wall time since the first call, where there is no thread CPU clock.
#[cfg(not(unix))]
fn thread_cpu_time() -> Duration {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    START.get_or_init(Instant::now).elapsed()
}

/// Thread CPU time `f` takes.
fn cpu_time_of<F: FnOnce()>(f: F) -> Duration {
    let start = thread_cpu_time();
    f();
    thread_cpu_time().saturating_sub(start)
}

fn identifier_nodes(tree: &tree_sitter::Tree) -> Vec<tree_sitter::Node<'_>> {
    let mut identifiers = Vec::new();
    let mut cursor = tree.walk();
    'walk: loop {
        if cursor.node().kind() == "identifier" {
            identifiers.push(cursor.node());
        }
        if cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                break 'walk;
            }
        }
    }
    identifiers
}

/// Measure the use-before-source pass on a generated function with sums of
/// input variables. Each use precedes the source, so both collection and
/// default attribution run. Only the probe needs a provider lookup.
/// As below, compare against one parent lookup per identifier on the same
/// input, with the other diagnostics subtracted from each round. On arm64
/// macOS the median ratio fell from 8.1 to 4.6 with one shared lineage.
/// The ratio already accounts for machine speed, so CI uses the same limit.
#[test]
fn budget_use_before_source_per_identifier() {
    let inputs = (0..32).map(|i| format!("x{i}")).collect::<Vec<_>>();
    let mut code = format!("f <- function({}) {{\n", inputs.join(", "));
    let sum = inputs.join(" + ");
    for i in 0..500 {
        writeln!(code, "score{i} <- {sum}").unwrap();
    }
    code.push_str("}\nprobe\nsource(\"b.R\")\n");
    let tree = make_r_parser().parse(&code, None).unwrap();
    let identifiers = identifier_nodes(&tree);
    assert_eq!(identifiers.len(), 16_535);

    let dir = tempfile::tempdir().unwrap();
    let root = Url::from_directory_path(dir.path().canonicalize().unwrap()).unwrap();
    let uri = root.join("a.R").unwrap();
    let mut state = WorldState::new();
    state.workspace_scan_complete = true;
    state.workspace_folders.push(root.clone());
    state.cross_file_config.undefined_variable_severity = None;
    for (file, text) in [("a.R", code.as_str()), ("b.R", "probe <- 1\n")] {
        let url = root.join(file).unwrap();
        state.open_document(url.clone(), text, None);
        state.cross_file_graph.update_file(
            &url,
            &raven::cross_file::extract_metadata(text),
            Some(&root),
            |_| None,
        );
    }
    let measure = |state: &mut WorldState, enabled: bool| {
        state.cross_file_config.out_of_scope_severity =
            enabled.then_some(tower_lsp::lsp_types::DiagnosticSeverity::WARNING);
        cpu_time_of(|| {
            let found = diagnostics(state, &uri, &DiagCancelToken::never());
            assert_eq!(
                found.iter().any(|d| d.message.contains("used before")),
                enabled,
                "{found:?}"
            );
        })
    };
    measure(&mut state, true);
    let mut ratios = Vec::new();
    for _ in 0..7 {
        let with = measure(&mut state, true);
        let without = measure(&mut state, false);
        let yardstick = cpu_time_of(|| {
            for id in &identifiers {
                std::hint::black_box(id.parent());
            }
        });
        ratios.push(with.saturating_sub(without).as_secs_f64() / yardstick.as_secs_f64());
    }
    ratios.sort_by(f64::total_cmp);
    assert!(
        ratios[ratios.len() / 2] <= 6.0,
        "use-before-source cost relative to one parent lookup per identifier (limit 6): {ratios:.2?}"
    );
}

/// The undefined-variable pass over 20,000 lines of `x => 1`, an error-heavy
/// file where every line holds one free identifier. Measured against a
/// yardstick taken on the same tree in the same thread (one `Node::parent`
/// call per identifier), so the speed of the machine cancels out.
///
/// Each identifier's checks used to find its parent or an enclosing construct
/// for themselves, and every `Node::parent` call is a descent from the root:
/// about eighteen descents per identifier, which made the pass cost about 27
/// yardsticks. The checks now share one chain of ancestors per identifier
/// (`parser_pool::Lineage`), and the pass costs about 12 (11–15 per round on
/// arm64 macOS).
///
/// The limit of 22 leaves room for other machines while staying below the old
/// cost. It was set from macOS measurements only; recalibrate it from the
/// ubuntu-latest Time-Budget CI run, whose failure message prints every round.
#[test]
fn budget_undefined_variables_per_identifier() {
    let lines = 20_000;
    let code = "x => 1\n".repeat(lines);
    let uri = Url::parse("file:///arrows.R").unwrap();
    let mut state = WorldState::new();
    state.open_document(uri.clone(), &code, None);
    // Undefined-variable diagnostics wait for the workspace scan.
    state.workspace_scan_complete = true;
    let undefined_count = |state: &WorldState| {
        diagnostics(state, &uri, &DiagCancelToken::never())
            .iter()
            .filter(|d| d.message == "x is not defined")
            .count()
    };
    let tree = make_r_parser().parse(&code, None).unwrap();
    let identifiers = identifier_nodes(&tree);
    assert_eq!(identifiers.len(), lines);

    let severity = state.cross_file_config.undefined_variable_severity;
    assert_eq!(undefined_count(&state), lines);
    // Each round takes all three measurements back to back, so they run under
    // the same conditions (on a machine with fast and slow cores, most likely
    // on the same kind of core); the median round sets the ratio.
    let mut ratios = Vec::new();
    for _ in 0..7 {
        state.cross_file_config.undefined_variable_severity = severity;
        let with = cpu_time_of(|| assert_eq!(undefined_count(&state), lines));
        state.cross_file_config.undefined_variable_severity = None;
        let without = cpu_time_of(|| assert_eq!(undefined_count(&state), 0));
        let yardstick = cpu_time_of(|| {
            for identifier in &identifiers {
                std::hint::black_box(identifier.parent());
            }
        });
        ratios.push(with.saturating_sub(without).as_secs_f64() / yardstick.as_secs_f64());
    }
    ratios.sort_by(f64::total_cmp);
    let ratio = ratios[ratios.len() / 2];
    assert!(
        ratio <= 22.0,
        "the undefined-variable pass took {ratio:.1} times as long as one \
         Node::parent call per identifier (limit 22; rounds: {ratios:.1?})"
    );
}

// ---------------------------------------------------------------------------
// Shiny discovery in a large R/ directory
// ---------------------------------------------------------------------------

/// Peak resident set size of the reaped child, in bytes.
#[cfg(unix)]
fn child_peak_rss_bytes(usage: &libc::rusage) -> u64 {
    let max_rss = usage.ru_maxrss as u64;
    // macOS reports bytes; Linux reports kilobytes.
    if cfg!(target_os = "macos") {
        max_rss
    } else {
        max_rss * 1024
    }
}

/// Run `raven check R/f0.R` in a workspace whose `R/` directory holds `n`
/// one-line files (and, with `app`, an `app.R` that makes `R/` a Shiny helper
/// directory). Returns the wall time and, on Unix, the child's peak RSS.
///
/// Shiny discovery runs for every file in an `R/` directory. Each run used to
/// list and stat the whole directory and keep every entry as a watch path, so
/// 4,000 files took about 30 s and 8 GB. The child is killed after
/// `60 s × ci_factor()` so a regression fails without holding CI.
fn check_large_shiny_helper_directory(n: usize, app: bool) -> (Duration, Option<u64>) {
    let dir = tempfile::tempdir().unwrap();
    let helpers = dir.path().join("R");
    std::fs::create_dir(&helpers).unwrap();
    for i in 0..n {
        std::fs::write(helpers.join(format!("f{i}.R")), format!("v{i} <- 1\n")).unwrap();
    }
    if app {
        std::fs::write(dir.path().join("app.R"), "x <- 1\n").unwrap();
    }
    std::fs::write(
        dir.path().join("raven.toml"),
        "[packages]\nenabled = false\n",
    )
    .unwrap();
    let report_path = dir.path().join("report.txt");
    let deadline = Duration::from_secs_f64(60.0 * ci_factor());
    let start = Instant::now();
    // On Unix, `wait4` below reaps the child (to read its peak RSS), which
    // clippy cannot see.
    #[cfg_attr(unix, allow(clippy::zombie_processes))]
    let mut child = std::process::Command::new(raven_bin())
        .current_dir(dir.path())
        .args(["check", "--no-color", "R/f0.R"])
        .stdout(std::fs::File::create(&report_path).unwrap())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    #[cfg(unix)]
    let (status, peak_rss) = loop {
        let mut raw_status = 0;
        // SAFETY: an all-zero rusage is a valid value for wait4 to overwrite.
        let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
        // SAFETY: `child.id()` is our unreaped child; both out-pointers are
        // valid and writable for the call.
        let reaped = unsafe {
            libc::wait4(
                child.id() as libc::pid_t,
                &mut raw_status,
                libc::WNOHANG,
                &mut usage,
            )
        };
        assert!(reaped >= 0, "wait4 failed");
        if reaped > 0 {
            assert!(
                libc::WIFEXITED(raw_status),
                "raven check did not exit normally: {raw_status}"
            );
            break (
                libc::WEXITSTATUS(raw_status),
                Some(child_peak_rss_bytes(&usage)),
            );
        }
        if start.elapsed() > deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("raven check on {n} files in R/ (app: {app}) still running after {deadline:?}");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    #[cfg(not(unix))]
    let (status, peak_rss) = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break (status.code().unwrap(), None);
        }
        if start.elapsed() > deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("raven check on {n} files in R/ (app: {app}) still running after {deadline:?}");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let elapsed = start.elapsed();
    let report = std::fs::read_to_string(&report_path).unwrap();
    assert_eq!(status, 0, "{report}");
    assert!(
        report.ends_with("0 issues (0 errors, 0 warnings, 0 infos, 0 hints, 0 notes)\n"),
        "{report}"
    );
    (elapsed, peak_rss)
}

/// Peak memory limit for checking one file of a 4,000-file `R/` directory,
/// which peaks near 75 MB.
const LARGE_SHINY_HELPER_DIRECTORY_RSS_LIMIT: u64 = 512 * 1024 * 1024;

fn assert_large_shiny_helper_directory_budget(app: bool) {
    let label = if app {
        "4000 files in R/ beside app.R"
    } else {
        "4000 files in R/"
    };
    let (elapsed, peak_rss) = check_large_shiny_helper_directory(4000, app);
    if let Some(peak_rss) = peak_rss {
        assert!(
            peak_rss <= LARGE_SHINY_HELPER_DIRECTORY_RSS_LIMIT,
            "Memory budget exceeded for '{label}': peak RSS {} MB, limit {} MB",
            peak_rss / (1024 * 1024),
            LARGE_SHINY_HELPER_DIRECTORY_RSS_LIMIT / (1024 * 1024),
        );
    }
    // About 1 s on an M-series Mac; main took 30–45 s and 8 GB.
    assert_within_budget(label, elapsed, 6000);
}

#[test]
fn budget_check_4000_files_in_r_directory() {
    assert_large_shiny_helper_directory_budget(false);
}

/// With `app.R`, `R/` is a helper directory over the 256-helper cap, so the
/// batch fails closed; reaching that answer must not cost a full listing per
/// file.
#[test]
fn budget_check_4000_files_in_shiny_helper_directory() {
    assert_large_shiny_helper_directory_budget(true);
}

// ---------------------------------------------------------------------------
// Many source files under a directory with many other entries
// ---------------------------------------------------------------------------

/// Entries beside the source directory in the large-root fixtures.
const LARGE_ROOT_ENTRIES: usize = 20_000;
/// Source files in the large-root fixtures: more than the index's 1,000-file
/// full tier, so `raven check` opens most of them from disk.
const LARGE_ROOT_SOURCE_FILES: usize = 3_000;

/// Run `raven <args>` in a workspace whose root holds [`LARGE_ROOT_ENTRIES`]
/// empty data files and a `source_dir` of [`LARGE_ROOT_SOURCE_FILES`]
/// one-line R files. Asserts it succeeds within `budget_ms` and returns its
/// stdout.
///
/// Each file of an `R/` directory runs Shiny discovery, which read the whole
/// root once per file, and each file `raven check` opens from disk resolved
/// its case aliases by reading every directory from the root down, so both
/// cost time proportional to files times root entries: 3,000 files beside
/// 20,000 entries took 28 s for `raven graph` and 54–73 s for `raven check`
/// on an M-series Mac, and now take about 1 s. The child is killed after
/// `60 s × ci_factor()` so a regression fails without holding CI.
fn run_beside_large_root(source_dir: &str, args: &[&str], label: &str, budget_ms: u64) -> String {
    let dir = tempfile::tempdir().unwrap();
    for i in 0..LARGE_ROOT_ENTRIES {
        std::fs::File::create(dir.path().join(format!("data_{i:06}.txt"))).unwrap();
    }
    let sources = dir.path().join(source_dir);
    std::fs::create_dir(&sources).unwrap();
    for i in 0..LARGE_ROOT_SOURCE_FILES {
        std::fs::write(sources.join(format!("f{i:05}.R")), format!("v{i} <- 1\n")).unwrap();
    }
    std::fs::write(
        dir.path().join("raven.toml"),
        "[packages]\nenabled = false\n",
    )
    .unwrap();
    let report_path = dir.path().join("report.txt");
    let deadline = Duration::from_secs_f64(60.0 * ci_factor());
    let start = Instant::now();
    let mut child = std::process::Command::new(raven_bin())
        .current_dir(dir.path())
        .args(args)
        .stdout(std::fs::File::create(&report_path).unwrap())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if start.elapsed() > deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("'{label}' still running after {deadline:?}");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let elapsed = start.elapsed();
    let report = std::fs::read_to_string(&report_path).unwrap();
    assert!(status.success(), "{status:?}: {report}");
    assert_within_budget(label, elapsed, budget_ms);
    report
}

#[test]
fn budget_graph_r_directory_beside_20000_entries() {
    let report = run_beside_large_root(
        "R",
        &["graph", "--workspace", ".", "--format", "json"],
        "raven graph: 3000 files in R/ beside 20000 entries",
        2500,
    );
    assert!(report.contains("\"R/f02999.R\""), "{report}");
}

#[test]
fn budget_check_r_directory_beside_20000_entries() {
    let report = run_beside_large_root(
        "R",
        &["check", "--no-color"],
        "raven check: 3000 files in R/ beside 20000 entries",
        3000,
    );
    assert!(
        report.ends_with("0 issues (0 errors, 0 warnings, 0 infos, 0 hints, 0 notes)\n"),
        "{report}"
    );
}

/// Without Shiny discovery (`lib/` is not an `R/` directory), only the case
/// aliases of each file opened from disk read the root.
#[test]
fn budget_check_lib_directory_beside_20000_entries() {
    let report = run_beside_large_root(
        "lib",
        &["check", "--no-color"],
        "raven check: 3000 files in lib/ beside 20000 entries",
        3000,
    );
    assert!(
        report.ends_with("0 issues (0 errors, 0 warnings, 0 infos, 0 hints, 0 notes)\n"),
        "{report}"
    );
}

// ---------------------------------------------------------------------------
// Find references
// ---------------------------------------------------------------------------

/// Find references for a name used in one of 200 files, against a yardstick of
/// one bare cursor walk over all 200 trees.
///
/// It used to visit every node of every indexed file and compare kinds as
/// strings, about 3 times the yardstick, and the server answers nothing else
/// meanwhile. It now searches each file's text and visits only the nodes that
/// contain the name, a few hundredths of the yardstick.
#[test]
fn budget_references_visit_only_files_with_the_name() {
    use raven::handlers::references;

    let dir = tempfile::tempdir().unwrap();
    let folder = Url::from_file_path(dir.path()).unwrap();
    let body = "g <- function(a, b = 2) {\n  h(a + 1, b)[[\"k\"]] <- c(a, b)\n}\n".repeat(200);
    for i in 0..200 {
        std::fs::write(dir.path().join(format!("f{i}.R")), &body).unwrap();
    }
    std::fs::write(dir.path().join("f7.R"), format!("{body}needle(1)\n")).unwrap();
    let mut state = WorldState::new();
    state.workspace_folders.push(folder.clone());
    state.apply_workspace_index(raven::state::scan_workspace(&[folder], 20));
    let main = Url::from_file_path(dir.path().join("main.R")).unwrap();
    state.open_document(main.clone(), "needle <- 1\n", None);

    let tree = make_r_parser().parse(&body, None).unwrap();
    let walk_every_node = || {
        let mut cursor = tree.walk();
        let mut nodes = 0;
        'walk: loop {
            nodes += 1;
            if cursor.goto_first_child() {
                continue;
            }
            while !cursor.goto_next_sibling() {
                if !cursor.goto_parent() {
                    break 'walk nodes;
                }
            }
        }
    };
    // Each round times both back to back, so they run under the same
    // conditions; the median round sets the ratio.
    let mut ratios = Vec::new();
    for _ in 0..7 {
        let request = cpu_time_of(|| {
            let found = references(&state, &main, Position::new(0, 1)).expect("references");
            assert_eq!(found.len(), 2);
        });
        let yardstick = cpu_time_of(|| {
            for _ in 0..200 {
                assert_eq!(
                    std::hint::black_box(walk_every_node()),
                    tree.root_node().descendant_count()
                );
            }
        });
        ratios.push(request.as_secs_f64() / yardstick.as_secs_f64());
    }
    ratios.sort_by(f64::total_cmp);
    let ratio = ratios[ratios.len() / 2];
    assert!(
        ratio <= 0.5,
        "find references took {ratio:.2} times as long as a cursor walk over every \
         node in the workspace (limit 0.5; rounds: {ratios:.2?})"
    );
}

// ---------------------------------------------------------------------------
// Document symbols
// ---------------------------------------------------------------------------

/// Time one `textDocument/documentSymbol` request for `code`, opened as `name`
/// (the extension picks R, JAGS, or Stan). Returns the elapsed time, the
/// number of root symbols, and the number of symbols in the whole tree.
///
/// One timed run, not `median_of_3`: before the outline nesting was made
/// near-linear, these shapes took tens of seconds each.
fn time_document_symbol(name: &str, code: &str) -> (Duration, usize, usize) {
    use raven::handlers::document_symbol;
    use tower_lsp::lsp_types::{DocumentSymbol, DocumentSymbolResponse};

    fn count(symbols: &[DocumentSymbol]) -> usize {
        symbols
            .iter()
            .map(|s| 1 + s.children.as_deref().map_or(0, count))
            .sum()
    }

    let uri = Url::parse(&format!("file:///{name}")).unwrap();
    let mut state = WorldState::new();
    state.symbol_config.hierarchical_document_symbol_support = true;
    state.open_document(uri.clone(), code, None);
    let start = Instant::now();
    let response = document_symbol(&state, &uri);
    let elapsed = start.elapsed();
    let Some(DocumentSymbolResponse::Nested(roots)) = response else {
        panic!("expected a nested documentSymbol response for {name}");
    };
    (elapsed, roots.len(), count(&roots))
}

/// 40,000 one-line assignments. Each symbol was checked against every
/// earlier root, and cloned once per root it was checked against, so the
/// outline took 14 to 21 seconds (0.9 at 10,000, 3.5 at 20,000). It now takes
/// about 0.05.
#[test]
fn budget_document_symbol_40000_assignments() {
    let code: String = (0..40_000).map(|i| format!("v{i} <- {i}\n")).collect();
    let (elapsed, roots, total) = time_document_symbol("assignments.R", &code);
    assert_eq!((roots, total), (40_000, 40_000));
    assert_within_budget("document_symbol_40000_assignments", elapsed, 2000);
}

/// 100,001 assignments to the same name, the longest of the shapes the
/// root scan was quadratic in: 80 to 110 seconds. It now takes about 0.2.
#[test]
fn budget_document_symbol_100000_reassignments() {
    let code = "x <- 0\n".to_string() + &"x <- x + 1\n".repeat(100_000);
    let (elapsed, roots, total) = time_document_symbol("reassignments.R", &code);
    assert_eq!((roots, total), (100_001, 100_001));
    assert_within_budget("document_symbol_100000_reassignments", elapsed, 2000);
}

/// 20,000 functions, each with one local. The function-nesting pass also
/// checked every symbol against every function: 16 to 20 seconds. It now
/// takes about 0.1.
#[test]
fn budget_document_symbol_20000_functions() {
    let code: String = (0..20_000)
        .map(|i| format!("x{i} <- function(a, b = {i}) {{\n  y <- a + b\n  y * 2\n}}\n"))
        .collect();
    let (elapsed, roots, total) = time_document_symbol("functions.R", &code);
    assert_eq!((roots, total), (20_000, 40_000));
    assert_within_budget("document_symbol_20000_functions", elapsed, 2000);
}

/// 30,000 roxygen-documented functions: 18 to 21 seconds. It now takes about
/// 0.1.
#[test]
fn budget_document_symbol_30000_roxygen_functions() {
    let code: String = (0..30_000)
        .map(|i| {
            format!(
                "#' Title {i}\n#' @param a thing\n#' @export\nf{i} <- function(a) {{\n  a + {i}\n}}\n\n"
            )
        })
        .collect();
    let (elapsed, roots, total) = time_document_symbol("roxygen.R", &code);
    assert_eq!((roots, total), (30_000, 30_000));
    assert_within_budget("document_symbol_30000_roxygen_functions", elapsed, 2000);
}

/// 50,000 `# Section ----` dividers, each with one assignment. Clamping each
/// section to an enclosing function or loop scanned every symbol per section,
/// on top of the quadratic nesting: 28 to 36 seconds. It now takes about 0.2.
#[test]
fn budget_document_symbol_50000_sections() {
    let code: String = (0..50_000)
        .map(|i| format!("# Section {i} ----\nv{i} <- {i}\n"))
        .collect();
    let (elapsed, roots, total) = time_document_symbol("sections.R", &code);
    assert_eq!((roots, total), (50_000, 100_000));
    assert_within_budget("document_symbol_50000_sections", elapsed, 2000);
}

/// A JAGS model with 20,000 `for` loops: 34 to 40 seconds. Besides the
/// nesting, each relation's range and each loop's header looked their lines
/// up from the top of the file. It now takes about 0.1.
#[test]
fn budget_document_symbol_jags_20000_loops() {
    let body: String = (0..20_000)
        .map(|k| format!("  for (i{k} in 1:N) {{\n    y{k}[i{k}] ~ dnorm(mu, tau)\n  }}\n"))
        .collect();
    let code = format!("model {{\n{body}}}\n");
    let (elapsed, roots, total) = time_document_symbol("loops.jags", &code);
    assert_eq!((roots, total), (1, 40_001));
    assert_within_budget("document_symbol_jags_20000_loops", elapsed, 2000);
}

/// A Stan file with 20,000 `functions` blocks: 19 seconds. Besides the
/// nesting, block detection counted the lines before each block from the top
/// of the file. It now takes about 0.1.
#[test]
fn budget_document_symbol_stan_20000_blocks() {
    let code: String = (0..20_000)
        .map(|k| format!("functions {{\n  real f{k}(real x) {{\n    return x;\n  }}\n}}\n"))
        .collect();
    let (elapsed, roots, total) = time_document_symbol("blocks.stan", &code);
    assert_eq!((roots, total), (20_000, 60_000));
    assert_within_budget("document_symbol_stan_20000_blocks", elapsed, 2000);
}

// ---------------------------------------------------------------------------
// Adversarial project configs
// ---------------------------------------------------------------------------

/// Peak memory and wall time of one `raven check .` run in `dir`.
#[cfg(unix)]
struct CheckCost {
    exit_code: Option<i32>,
    peak_rss_bytes: u64,
    wall: Duration,
}

/// Run `raven check .` in `dir` and measure that child's own peak RSS with
/// `wait4`. `getrusage(RUSAGE_CHILDREN)` would mix in other tests' children.
#[cfg(unix)]
// `wait4` below reaps the child; clippy only recognizes `Child::wait`.
#[allow(clippy::zombie_processes)]
fn raven_check_cost(dir: &std::path::Path) -> CheckCost {
    use std::process::{Command, Stdio};

    let started = Instant::now();
    let child = Command::new(raven_bin())
        .args(["check", "."])
        .current_dir(dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let pid = child.id() as libc::pid_t;
    let mut status = 0;
    // SAFETY: `rusage` is plain data, fully written by a successful `wait4`.
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    // SAFETY: `pid` is our own unreaped child; both out-pointers are valid.
    let reaped = unsafe { libc::wait4(pid, &mut status, 0, &mut usage) };
    assert_eq!(
        reaped,
        pid,
        "wait4 failed: {}",
        std::io::Error::last_os_error()
    );
    let wall = started.elapsed();
    // `ru_maxrss` is bytes on macOS and KiB on Linux.
    let scale = if cfg!(target_os = "macos") { 1 } else { 1024 };
    let exit_code = libc::WIFEXITED(status).then(|| libc::WEXITSTATUS(status));
    CheckCost {
        exit_code,
        peak_rss_bytes: usage.ru_maxrss as u64 * scale,
        wall,
    }
}

/// One adversarial-config scenario for [`assert_config_is_cheap`].
#[cfg(unix)]
struct ConfigCase<'a> {
    label: &'a str,
    /// `raven.toml` or `.lintr`.
    config_name: &'a str,
    config_text: &'a str,
    /// R files in the project, one top-level assignment each.
    r_files: usize,
    exit_code: i32,
    /// Allowed peak-RSS growth over the same project with an empty config.
    rss_margin_mib: u64,
}

/// `raven check` on the case's project exits with `exit_code`, peaks within
/// `rss_margin_mib` of the same project with an empty `raven.toml`, and adds at
/// most 5 s of wall time to it. Memory is the main signal: the time check is
/// loose because both runs share the machine with the rest of this binary.
#[cfg(unix)]
fn assert_config_is_cheap(case: ConfigCase<'_>) {
    let project = |name: &str, text: &str| {
        let dir = tempfile::TempDir::new().unwrap();
        for i in 0..case.r_files {
            let sub = dir.path().join(format!("R/sub{}", i % 50));
            std::fs::create_dir_all(&sub).unwrap();
            std::fs::write(sub.join(format!("f{i}.R")), format!("v{i} <- {i}\n")).unwrap();
        }
        std::fs::write(dir.path().join(name), text).unwrap();
        dir
    };
    let label = case.label;
    let baseline_dir = project("raven.toml", "");
    let adversarial_dir = project(case.config_name, case.config_text);
    let baseline = raven_check_cost(baseline_dir.path());
    let adversarial = raven_check_cost(adversarial_dir.path());
    assert_eq!(baseline.exit_code, Some(0), "baseline raven check");
    assert_eq!(
        adversarial.exit_code,
        Some(case.exit_code),
        "'{label}': raven check"
    );
    let mib = |bytes: u64| bytes / (1024 * 1024);
    assert!(
        adversarial.peak_rss_bytes <= baseline.peak_rss_bytes + case.rss_margin_mib * 1024 * 1024,
        "'{label}': peak RSS {} MiB, baseline {} MiB, margin {} MiB",
        mib(adversarial.peak_rss_bytes),
        mib(baseline.peak_rss_bytes),
        case.rss_margin_mib,
    );
    assert_within_budget(
        &format!("{label} (over baseline)"),
        adversarial.wall.saturating_sub(baseline.wall),
        5_000,
    );
}

#[cfg(unix)]
fn workspace_exclude_toml(patterns: impl IntoIterator<Item = String>) -> String {
    let mut text = String::from("[workspace]\nexclude = [");
    for pattern in patterns {
        let _ = write!(text, "\"{pattern}\",");
    }
    text.push_str("]\n");
    text
}

/// A committed `raven.toml` listing 100,000 `[workspace].exclude` globs took
/// about 3.4 GB in `raven check` (9 GB in the language server), one compiled
/// matcher per glob. The file is over the config size cap, so Raven refuses
/// it without parsing, as it does a malformed config (exit 2).
#[cfg(unix)]
#[test]
fn budget_raven_check_100k_workspace_excludes() {
    let toml = workspace_exclude_toml((0..100_000).map(|i| format!("**/a{i}/**")));
    assert!(toml.len() > 1024 * 1024);
    assert_config_is_cheap(ConfigCase {
        label: "100k workspace.exclude",
        config_name: "raven.toml",
        config_text: &toml,
        r_files: 1,
        exit_code: 2,
        rss_margin_mib: 100,
    });
}

/// The same attack under the size cap: 60,000 globs in 0.9 MB (2 GB before).
/// Only the first 1,000 are compiled, into shared glob sets.
#[cfg(unix)]
#[test]
fn budget_raven_check_60k_workspace_excludes_under_size_cap() {
    let toml = workspace_exclude_toml((0..60_000).map(|i| format!("**/a{i}/**")));
    assert!(toml.len() < 1024 * 1024);
    assert_config_is_cheap(ConfigCase {
        label: "60k workspace.exclude",
        config_name: "raven.toml",
        config_text: &toml,
        r_files: 1,
        exit_code: 0,
        rss_margin_mib: 100,
    });
}

/// A `.lintr` with 50,000 `exclusions:` entries became one lint override
/// with 100,000 compiled matchers (0.76 GB).
#[cfg(unix)]
#[test]
fn budget_raven_check_50k_lintr_exclusions() {
    let mut lintr = String::from("linters: linters_with_defaults()\nexclusions: list(");
    for i in 0..50_000 {
        let _ = write!(lintr, "\"R/f{i}.R\",");
    }
    lintr.push_str("\"R/last.R\")\n");
    assert_config_is_cheap(ConfigCase {
        label: "50k .lintr exclusions",
        config_name: ".lintr",
        config_text: &lintr,
        r_files: 1,
        exit_code: 0,
        rss_margin_mib: 100,
    });
}

/// At the cap, the pattern list used to be copied into every file's
/// cross-file metadata: 1,000 short globs and 3,000 files took 265 MB more
/// than no config. The trailing `!` rule, entry 1,000 and so within the
/// cap, sends every path through the last-match search.
#[cfg(unix)]
#[test]
fn budget_raven_check_1000_excludes_3000_files() {
    let toml = workspace_exclude_toml(
        (0..999)
            .map(|i| format!("d{i}/*.R"))
            .chain(["!keep.R".to_string()]),
    );
    assert_config_is_cheap(ConfigCase {
        label: "1,000 excludes x 3,000 files",
        config_name: "raven.toml",
        config_text: &toml,
        r_files: 3_000,
        exit_code: 0,
        rss_margin_mib: 100,
    });
}

/// The worst shape found within the caps: 1,000 globs of about 900 bytes,
/// too large for one glob set, so compilation splits them. With per-file
/// copies this took 9.3 GB on 3,000 files; compiling stays well under 1 GB.
#[cfg(unix)]
#[test]
fn budget_raven_check_1000_large_excludes_3000_files() {
    let toml =
        workspace_exclude_toml((0..1_000).map(|i| format!("**/x{i}{}/**", "[a-z]?".repeat(148))));
    assert!(toml.len() < 1024 * 1024);
    assert_config_is_cheap(ConfigCase {
        label: "1,000 large excludes x 3,000 files",
        config_name: "raven.toml",
        config_text: &toml,
        r_files: 3_000,
        exit_code: 0,
        rss_margin_mib: 768,
    });
}

/// At the cap, every path is still tested against every exclusion rule. With
/// one matcher per rule that was 1,000 regex searches per path: 250 ms here,
/// against about 6 ms with the rules in shared glob sets.
#[test]
fn budget_workspace_exclusions_1000_rules_3000_paths() {
    let root = std::path::PathBuf::from("/workspace");
    let patterns: Vec<String> = (0..1_000).map(|i| format!("**/a{i}/**")).collect();
    let paths: Vec<std::path::PathBuf> = (0..3_000)
        .map(|i| root.join(format!("R/sub{}/f{i}.R", i % 50)))
        .collect();
    let settings = serde_json::json!({ "workspace": { "exclude": patterns } });
    let measured = median_of_3(|| {
        let exclusions =
            raven::config_file::compile_workspace_exclusions(&settings, [root.clone()]);
        let mut excluded = 0;
        for path in &paths {
            if exclusions.is_excluded_path(path)
                || path
                    .parent()
                    .is_some_and(|dir| exclusions.can_prune_directory(dir))
            {
                excluded += 1;
            }
        }
        assert_eq!(excluded, 0);
    });
    assert_within_budget("1,000 exclusion rules x 3,000 paths", measured, 40);
}

/// Compiling the worst shape within the caps (see
/// `budget_raven_check_1000_large_excludes_3000_files`) and matching paths
/// against it, with a negation forcing the last-match search.
#[test]
fn budget_workspace_exclusions_1000_large_rules_3000_paths() {
    let root = std::path::PathBuf::from("/workspace");
    let mut patterns: Vec<String> = (0..999)
        .map(|i| format!("**/x{i}{}/**", "[a-z]?".repeat(148)))
        .collect();
    patterns.push("!keep.R".to_string());
    let paths: Vec<std::path::PathBuf> = (0..3_000)
        .map(|i| root.join(format!("R/sub{}/f{i}.R", i % 50)))
        .collect();
    let settings = serde_json::json!({ "workspace": { "exclude": patterns } });
    let measured = median_of_3(|| {
        let exclusions =
            raven::config_file::compile_workspace_exclusions(&settings, [root.clone()]);
        let excluded = paths
            .iter()
            .filter(|path| exclusions.is_excluded_path(path))
            .count();
        assert_eq!(excluded, 0);
    });
    assert_within_budget("1,000 large exclusion rules x 3,000 paths", measured, 300);
}

// ---------------------------------------------------------------------------
// Per-call and per-identifier scans of lists that grow with the file
// ---------------------------------------------------------------------------

/// 80,000 `library()` calls of distinct packages, then a dplyr verb. Every
/// bare call looked its callee up in each attached package's NSE policy
/// tables in turn, so each `library()` call scanned every package attached so
/// far: `raven check` took 5 seconds at 20,000 packages, 14 at 40,000, and
/// over 30 at this size. Only the attached packages that have a policy table
/// are scanned now, and it takes about 4 seconds. dplyr, attached last, must
/// still mask `masked_col`.
#[test]
fn budget_check_80000_distinct_library_calls() {
    const PACKAGES: usize = 80_000;
    let code = (0..PACKAGES)
        .map(|i| format!("library(pkg{i})\n"))
        .collect::<String>()
        + "library(dplyr)\nd <- data.frame()\nfilter(d, masked_col > 1)\nz <- zz\n";
    let (_, report, elapsed) =
        check_with_deadline("check_80000_distinct_library_calls", "libraries.R", &code);
    assert!(!report.contains("masked_col"), "{report}");
    assert!(
        report.contains(&format!(
            "libraries.R:{}:6 warning: zz is not defined",
            PACKAGES + 4
        )),
        "{report}"
    );
    assert_within_budget("check_80000_distinct_library_calls", elapsed, 10_000);
}

/// One function with 20,000 formals, each defaulting to the one before it
/// (`a1 = a0`, `a2 = a1`, …). Each default's identifier was checked against
/// the function's formals by scanning the parameter list, so `raven check`
/// took 44 seconds. The formals are now looked up in a set built once per
/// parameter list, and it takes under a second. A default naming a formal is
/// still not a free variable, and one naming nothing is still reported.
#[test]
fn budget_check_20000_chained_default_parameters() {
    const FORMALS: usize = 20_000;
    let formals = (1..FORMALS)
        .map(|i| format!(", a{i} = a{}", i - 1))
        .collect::<String>();
    let code = format!("f <- function(a0 = 1{formals}, b = missing_default) NULL\nz <- zz\n");
    let (_, report, elapsed) = check_with_deadline(
        "check_20000_chained_default_parameters",
        "defaults.R",
        &code,
    );
    let undefined: Vec<&str> = report
        .lines()
        .filter(|line| line.contains("is not defined"))
        .collect();
    assert_eq!(undefined.len(), 2, "{report}");
    assert!(undefined[0].ends_with("missing_default is not defined [undefined-variable]"));
    assert!(undefined[1].ends_with("zz is not defined [undefined-variable]"));
    assert_within_budget("check_20000_chained_default_parameters", elapsed, 8000);
}

// ---------------------------------------------------------------------------
// Package lookups repeated for every name or every package
// ---------------------------------------------------------------------------

/// 1,000 `library()` calls of packages that aren't installed, then 1,000
/// uses of an undefined name, with eight library paths. Each use asked every
/// attached package whether an installation hidden by an active renv library
/// exports the name, and each question looked the package up in every library
/// path before checking whether there was a renv project at all, so
/// `raven check` took two minutes at 8,000 of each. The question is now
/// answered from memory, and the library paths are read only when the renv
/// overlay says the package exports the name. Every use must still be
/// reported.
#[test]
fn budget_undefined_names_with_1000_attached_missing_packages() {
    const PACKAGES: usize = 1_000;
    let libraries: Vec<_> = (0..8).map(|_| tempfile::tempdir().unwrap()).collect();
    let workspace = tempfile::tempdir().unwrap();
    let root = Url::from_directory_path(workspace.path().canonicalize().unwrap()).unwrap();
    let mut code: String = (0..PACKAGES)
        .map(|i| format!("library(pkg{i})\n"))
        .collect();
    code.push_str("d <- data.frame(a = 1)\n");
    for i in 0..PACKAGES {
        writeln!(code, "x{i} <- mutate(d, y = 1)").unwrap();
    }

    let mut state = WorldState::new();
    state.workspace_scan_complete = true;
    state.workspace_folders.push(root.clone());
    let mut package_library = raven::package_library::PackageLibrary::new_empty();
    package_library.set_lib_paths(
        libraries
            .iter()
            .map(|library| library.path().to_path_buf())
            .collect(),
    );
    state.package_library = Arc::new(package_library);
    state.package_library_ready = true;
    let uri = root.join("a.R").unwrap();
    state.open_document(uri.clone(), &code, None);

    let start = Instant::now();
    let found = diagnostics(&state, &uri, &DiagCancelToken::never());
    let elapsed = start.elapsed();
    let undefined = found
        .iter()
        .filter(|d| d.message == "mutate is not defined")
        .count();
    assert_eq!(undefined, PACKAGES);
    assert_within_budget(
        "undefined names with 1000 attached missing packages",
        elapsed,
        2000,
    );
}

/// Whether `R` on `PATH` runs, for budget tests that need it.
fn r_on_path() -> bool {
    let ok = std::process::Command::new("R")
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    if !ok {
        eprintln!("skipping: no R on PATH");
    }
    ok
}

/// 400 `library()` calls of distinct 7,900-character names. Each name was
/// queried through R, and a name that long fills a query batch alone, so
/// every call started its own R process: `raven check` took two minutes at
/// 800 calls. No package can have such a name, since a directory entry holds
/// at most 255 bytes, so it is now rejected before R is asked. Needs R.
#[test]
fn budget_check_400_overlong_package_names() {
    if !r_on_path() {
        return;
    }
    let long = "a".repeat(7_900);
    let code = (0..400)
        .map(|i| format!("library({long}{i:04})\n"))
        .collect::<String>()
        + "z <- zz\n";
    let (status, report, elapsed) = check_with_config_and_deadline(
        "check_400_overlong_package_names",
        "names.R",
        &code,
        "[packages]\nenabled = true\n",
        Duration::from_secs(120),
    );
    assert_eq!(status.code(), Some(1), "{report}");
    assert!(
        report.contains("names.R:401:6 warning: zz is not defined"),
        "{report}"
    );
    assert_within_budget("check_400_overlong_package_names", elapsed, 5000);
}

/// A cluster on one line stays below the fault-row gate. Exercise the
/// twelve-trial cap both with an independent operator error and with
/// nine agreeing clean parses. Every trial reads a growing valid tail.
#[test]
fn budget_check_broken_closers() {
    let measure = |n: usize| {
        let first = "observe({ print(x)) })\n";
        let tail = format!("q <- 1 # {}\n", "long tail ".repeat(20)).repeat(2 * n);
        let cluster = "print(x)); ".repeat(n);
        let single = format!("{first}{tail}");
        let many = format!("{first}{cluster}\n{tail}");
        let dozen = format!(
            "observe({{ {}print(x)) }})\nz <- * 2\n{tail}",
            "f(x); ".repeat(11)
        );
        let agreeing = format!("observe({{ f(x\n{} }})\n{tail}", " + y\n".repeat(3));
        median_of_3(|| {
            for (source, expected, column) in [
                (&single, 1, 19),
                (&many, 3, 19),
                (&dozen, 3, 85),
                (&agreeing, 1, 12),
            ] {
                let (status, report, _) =
                    check_with_deadline("broken_closers", "closers.R", source);
                assert_eq!(status.code(), Some(1));
                assert_eq!(report.matches("[syntax-error]").count(), expected);
                assert!(report.contains(&format!("closers.R:1:{column} error:")));
            }
        })
    };
    let small = measure(500);
    let large = measure(1_000);
    assert!(large < small * 3, "{small:?} -> {large:?}");
    assert_within_budget("check_broken_closers", large, 5_000);
}

/// Exercise one successful operand insertion and a cluster of independent
/// sites that must skip trial parsing. Both read a growing valid tail.
#[test]
fn budget_check_missing_operands() {
    let measure = |n: usize| {
        let tail = format!("q <- 1 # {}\n", "long tail ".repeat(20)).repeat(2 * n);
        let single = format!("list(x <- * 1,\n  {{ a b }})\n{tail}");
        let cluster = format!("{}\n{tail}", "x <- * 1; ".repeat(n));
        median_of_3(|| {
            for (source, expected) in [(&single, 2), (&cluster, n)] {
                let (status, report, _) =
                    check_with_deadline("missing_operands", "operand.R", source);
                assert_eq!(status.code(), Some(1));
                assert_eq!(report.matches("[syntax-error]").count(), expected);
                if expected == 2 {
                    assert!(report.contains("operand.R:2:7 error: Unexpected expression"));
                }
            }
        })
    };
    let small = measure(500);
    let large = measure(1_000);
    assert!(
        large < small * 3 + Duration::from_millis(150),
        "{small:?} -> {large:?}"
    );
    assert_within_budget("check_missing_operands", large, 5_000);
}

/// A missing call closer and a later operand share a single trial tree.
/// Double both a cluster of operand faults and a long, valid tail. The dirty
/// case declines all twelve handler trials and falls back to the ordinary
/// closer search, so it times the 24-parse worst case.
#[test]
fn budget_check_broken_handlers() {
    let measure = |n: usize| {
        let handler = "tryCatch(f(), error = function(e) {\n  message(\"log\", f, \":\", conditionMessage(e)\n  NULL\n})\n";
        let tail = format!("q <- 1 # {}\n", "long tail ".repeat(20)).repeat(2 * n);
        let single = format!("{handler}z <- * 2\n{tail}");
        let cluster = format!("{handler}{}\n{tail}", "z <- * 2; ".repeat(n));
        let branch = format!("f <- function(x) {{ if (x) {{\n  f(x))\n}} else 2 }}\n{tail}");
        let many = branch.replace("  f(x))", &format!("  {}f(x))", "f(x); ".repeat(n)));
        // Twelve handler boundaries, all dirty because of `f(1 2)`, then the
        // ordinary closer search: the 24-parse worst case.
        let dirty = format!(
            "tryCatch(x, error = function(e) {{\n  message(-x + y + z + w\n  NULL\n}})\nf(1 2)\n{tail}"
        );
        median_of_3(|| {
            for (source, expected) in [
                (&single, 2),
                (&cluster, 1),
                (&branch, 1),
                (&many, 3),
                (&dirty, 2),
            ] {
                let (status, report, _) =
                    check_with_deadline("broken_handlers", "handler.R", source);
                assert_eq!(status.code(), Some(1));
                assert_eq!(report.matches("[syntax-error]").count(), expected);
                if source == &branch {
                    assert!(report.contains("handler.R:2:7 error: Missing opening"));
                }
                if source == &single {
                    assert!(report.contains("handler.R:2:10 error: Unclosed"));
                    assert!(report.contains("handler.R:5:6 error: Missing operand"));
                }
            }
        })
    };
    let small = measure(500);
    let large = measure(1_000);
    assert!(
        large < small * 3 + Duration::from_millis(150),
        "{small:?} -> {large:?}"
    );
    assert_within_budget("check_broken_handlers", large, 5_000);
}

/// The workspace scan must not `stat` the data files beside the scripts: a
/// project can hold hundreds of thousands, and on a network drive each call is
/// a round trip. Counts the calls, from both the file walk and the
/// `.gitignore` pass, rather than timing them.
#[test]
fn budget_workspace_scan_stats_do_not_grow_with_data_files() {
    let examined = |data_files: usize| {
        let temp = tempfile::tempdir().unwrap();
        for folder in 0..4 {
            let folder = temp.path().join(format!("folder{folder}"));
            std::fs::create_dir(&folder).unwrap();
            for index in 0..5 {
                std::fs::write(folder.join(format!("script{index}.R")), "x <- 1\n").unwrap();
            }
            for index in 0..data_files {
                std::fs::write(folder.join(format!("table{index}.csv")), "").unwrap();
            }
        }
        let root = Url::from_file_path(temp.path()).unwrap();
        let (entries, examined) = raven::state::scan_workspace_counting_stats(&[root], 20);
        assert_eq!(entries.len(), 20);
        examined
    };
    // The file walk examines each folder, each script, and at most one data
    // file per folder; the `.gitignore` pass examines each folder.
    for data_files in [0, 1_000] {
        let count = examined(data_files);
        assert!((28..=32).contains(&count), "{data_files}: {count} stats");
    }
}

/// Edits that queue up behind a slow handler must cost one more pass, not one each:
/// a pass over a 100 KB file takes about as long as three fast keystrokes.
#[test]
fn queued_edits_to_one_document_take_one_pass() {
    let passes = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(raven::test_utils::edit_passes_for_backlog_for_test(200));
    assert_eq!(passes, 1);
}
