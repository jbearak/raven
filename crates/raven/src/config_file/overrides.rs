//! Compiled per-glob lint overrides and per-document `LintConfig` resolution.

use std::path::{Path, PathBuf};

use globset::Glob;
use serde_json::Value;
use tower_lsp::lsp_types::Url;

use crate::backend::parse_lint_config_from_section;
use crate::linting::LintConfig;

use super::glob_groups::GlobGroups;

/// A single `[[linting.overrides]]` entry, compiled.
#[derive(Debug, Clone)]
pub struct CompiledLintOverride {
    /// Project root the globs are anchored at.
    pub root: PathBuf,
    /// The `files = [...]` globs, compiled together. An override matches
    /// when any of its globs match a document's project-relative path.
    pub(crate) matcher: GlobGroups,
    /// The override's body, stored as a partial JSON object that can be
    /// applied as a patch on top of the base `[linting]` JSON.
    pub patch: Value,
}

impl CompiledLintOverride {
    fn matches(&self, relative_path: &Path) -> bool {
        self.matcher.is_match(relative_path)
    }
}

/// Build compiled overrides from the merged `[linting].overrides` array.
/// `root` is the directory containing `raven.toml`. Returns an empty vec if
/// no overrides are configured.
///
/// Reads at most `MAX_LINT_OVERRIDE_GLOBS` `files` entries across all
/// overrides; later entries, and overrides left without any, are skipped with
/// a logged warning. The `raven.toml` and `.lintr` loaders cap their lists
/// first and report it to the user; this cap bounds any other settings layer.
/// Globs too large to compile are skipped with a warning.
pub fn compile_lint_overrides(merged: &Value, root: &Path) -> Vec<CompiledLintOverride> {
    let Some(arr) = merged
        .get("linting")
        .and_then(|v| v.get("overrides"))
        .and_then(|v| v.as_array())
    else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut glob_budget = super::MAX_LINT_OVERRIDE_GLOBS;
    let mut warned_cap = false;
    for (idx, entry) in arr.iter().enumerate() {
        if glob_budget == 0 {
            if warned_cap {
                break;
            }
            log::warn!(
                "[[linting.overrides]] lists more than {} `files` globs in total; ignoring entry #{idx} and later",
                super::MAX_LINT_OVERRIDE_GLOBS
            );
            break;
        }
        let Some(obj) = entry.as_object() else {
            log::warn!(
                "raven.toml: [[linting.overrides]] entry #{} is not a table; skipping",
                idx
            );
            continue;
        };
        let Some(files) = obj.get("files").and_then(|v| v.as_array()) else {
            log::warn!(
                "raven.toml: [[linting.overrides]] entry #{} missing `files`; skipping",
                idx
            );
            continue;
        };
        if files.len() > glob_budget {
            warned_cap = true;
            log::warn!(
                "[[linting.overrides]] lists more than {} `files` globs in total; ignoring the rest",
                super::MAX_LINT_OVERRIDE_GLOBS
            );
        }
        let files = &files[..files.len().min(glob_budget)];
        glob_budget -= files.len();
        let mut globs = Vec::new();
        for (glob_idx, f) in files.iter().enumerate() {
            let Some(s) = f.as_str() else { continue };
            match Glob::new(s) {
                Ok(g) => globs.push((glob_idx, g)),
                Err(e) => log::warn!(
                    "raven.toml: [[linting.overrides]] entry #{} has invalid glob {:?}: {}",
                    idx,
                    s,
                    e
                ),
            }
        }
        let (matcher, rejected) = GlobGroups::build(globs);
        for glob_idx in rejected {
            log::warn!(
                "[[linting.overrides]] entry #{idx} glob #{glob_idx} is too large to compile; skipping it"
            );
        }
        if matcher.is_empty() {
            continue;
        }
        // Drop `files`; everything else is the patch.
        let mut patch = entry.clone();
        if let Value::Object(map) = &mut patch {
            map.remove("files");
        }
        out.push(CompiledLintOverride {
            root: root.to_path_buf(),
            matcher,
            patch,
        });
    }
    out
}

/// Resolve the effective `LintConfig` for a document. Walks `overrides` in
/// order, applying any whose glob matches `document_uri`'s project-relative
/// path. Returns the base `LintConfig` if no overrides match (or if the URI
/// can't be resolved to a project-relative path).
pub fn resolve_lint_for_document(
    base: &LintConfig,
    base_section: &Value,
    overrides: &[CompiledLintOverride],
    document_uri: &Url,
) -> LintConfig {
    if overrides.is_empty() {
        return base.clone();
    }
    let Some(file_path) = document_uri.to_file_path().ok() else {
        return base.clone();
    };
    let Some(root) = overrides.first().map(|o| o.root.as_path()) else {
        return base.clone();
    };
    let Ok(rel) = file_path.strip_prefix(root) else {
        return base.clone();
    };

    // Start with the base [linting] section JSON and layer matching overrides
    // on top, then re-parse. This keeps semantics identical to what the LSP
    // does at startup.
    let mut effective = base_section.clone();
    // Stamp the base's indentation_unit into the JSON so overrides that don't
    // explicitly set indentationUnit inherit the per-document value, not the
    // stale client placeholder that may be in the raw section.
    if let Some(map) = effective.as_object_mut() {
        map.insert(
            "indentationUnit".to_string(),
            serde_json::json!(base.indentation_unit),
        );
    }
    let mut matched_any = false;
    for ov in overrides {
        if ov.matches(rel) {
            matched_any = true;
            crate::config_file::merge::merge_into(&mut effective, &ov.patch);
        }
    }
    if !matched_any {
        return base.clone();
    }
    parse_lint_config_from_section(&effective, base.enabled).unwrap_or_else(|| base.clone())
}

/// Returns true if the override has `enabled = false` after applying patches;
/// callers (CLI) use this to short-circuit before parsing the file.
pub fn is_skipped_by_overrides(
    base_section: &Value,
    overrides: &[CompiledLintOverride],
    relative_path: &Path,
) -> bool {
    let mut effective = base_section.clone();
    let mut matched = false;
    for ov in overrides {
        if ov.matches(relative_path) {
            matched = true;
            crate::config_file::merge::merge_into(&mut effective, &ov.patch);
        }
    }
    if !matched {
        return false;
    }
    match effective.get("enabled") {
        Some(serde_json::Value::Bool(false)) => true,
        Some(serde_json::Value::String(s)) if s == "off" || s == "false" => true,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tower_lsp::lsp_types::Url;

    fn matcher(glob: &str) -> GlobGroups {
        GlobGroups::build(vec![(0, Glob::new(glob).unwrap())]).0
    }

    fn make_overrides(root: &Path, patches: Vec<(&str, Value)>) -> Vec<CompiledLintOverride> {
        patches
            .into_iter()
            .map(|(glob, patch)| CompiledLintOverride {
                root: root.to_path_buf(),
                matcher: matcher(glob),
                patch,
            })
            .collect()
    }

    #[test]
    fn no_overrides_returns_base() {
        let base = LintConfig::default();
        let section = json!({});
        let uri = Url::parse("file:///proj/R/foo.R").unwrap();
        let out = resolve_lint_for_document(&base, &section, &[], &uri);
        assert_eq!(out.line_length, base.line_length);
    }

    #[test]
    fn matching_glob_applies_patch() {
        let mut base = LintConfig::default();
        base.line_length = 80;
        let section = json!({ "lineLength": 80, "enabled": true });
        let root = PathBuf::from("/proj");
        let overrides = make_overrides(&root, vec![("tests/**/*.R", json!({ "lineLength": 120 }))]);
        let uri = Url::parse("file:///proj/tests/test-foo.R").unwrap();
        let out = resolve_lint_for_document(&base, &section, &overrides, &uri);
        assert_eq!(out.line_length, 120);
    }

    #[test]
    fn matching_glob_switches_infix_continuation_style() {
        let base = LintConfig::default();
        assert_eq!(
            base.infix_continuation_style,
            crate::linting::InfixContinuationStyle::Either
        );
        let section = json!({ "enabled": true });
        let root = PathBuf::from("/proj");
        let overrides = make_overrides(
            &root,
            vec![("R/**/*.R", json!({ "infixContinuationStyle": "indented" }))],
        );
        let uri = Url::parse("file:///proj/R/foo.R").unwrap();
        let out = resolve_lint_for_document(&base, &section, &overrides, &uri);
        assert_eq!(
            out.infix_continuation_style,
            crate::linting::InfixContinuationStyle::Indented,
            "the override must switch the style away from the Either base"
        );
    }

    #[test]
    fn non_matching_glob_returns_base() {
        let mut base = LintConfig::default();
        base.line_length = 80;
        let section = json!({ "lineLength": 80 });
        let root = PathBuf::from("/proj");
        let overrides = make_overrides(&root, vec![("tests/**/*.R", json!({ "lineLength": 120 }))]);
        let uri = Url::parse("file:///proj/R/foo.R").unwrap();
        let out = resolve_lint_for_document(&base, &section, &overrides, &uri);
        assert_eq!(out.line_length, 80);
    }

    #[test]
    fn later_override_wins_on_same_key() {
        let mut base = LintConfig::default();
        base.line_length = 80;
        let section = json!({ "lineLength": 80, "enabled": true });
        let root = PathBuf::from("/proj");
        let overrides = vec![
            CompiledLintOverride {
                root: root.clone(),
                matcher: matcher("R/**/*.R"),
                patch: json!({ "lineLength": 100 }),
            },
            CompiledLintOverride {
                root: root.clone(),
                matcher: matcher("R/legacy/**/*.R"),
                patch: json!({ "lineLength": 200 }),
            },
        ];
        let uri = Url::parse("file:///proj/R/legacy/old.R").unwrap();
        let out = resolve_lint_for_document(&base, &section, &overrides, &uri);
        assert_eq!(out.line_length, 200);
    }

    #[test]
    fn untitled_uri_falls_through_to_base() {
        let mut base = LintConfig::default();
        base.line_length = 80;
        let section = json!({ "lineLength": 80 });
        let root = PathBuf::from("/proj");
        let overrides = make_overrides(&root, vec![("**/*.R", json!({ "lineLength": 200 }))]);
        let uri = Url::parse("untitled:Untitled-1").unwrap();
        let out = resolve_lint_for_document(&base, &section, &overrides, &uri);
        assert_eq!(out.line_length, 80);
    }

    #[test]
    fn enabled_false_in_override_is_detected() {
        let section = json!({ "enabled": true });
        let root = PathBuf::from("/proj");
        let overrides = make_overrides(&root, vec![("R/legacy_*.R", json!({ "enabled": false }))]);
        assert!(is_skipped_by_overrides(
            &section,
            &overrides,
            Path::new("R/legacy_old.R")
        ));
        assert!(!is_skipped_by_overrides(
            &section,
            &overrides,
            Path::new("R/main.R")
        ));
    }

    #[test]
    fn enabled_string_off_in_override_is_detected() {
        // String forms ("off", "false") must skip files the same way the
        // boolean form does — tri-state vocabulary is uniform across the
        // master switch and per-glob overrides (#281).
        let section = json!({ "enabled": true });
        let root = PathBuf::from("/proj");
        let overrides = make_overrides(&root, vec![("vendor/**/*.R", json!({ "enabled": "off" }))]);
        assert!(is_skipped_by_overrides(
            &section,
            &overrides,
            Path::new("vendor/foo.R")
        ));

        let overrides = make_overrides(
            &root,
            vec![("vendor/**/*.R", json!({ "enabled": "false" }))],
        );
        assert!(is_skipped_by_overrides(
            &section,
            &overrides,
            Path::new("vendor/foo.R")
        ));
    }

    #[test]
    fn override_no_enabled_key_inherits_base_enabled() {
        // Override that only tweaks lineLength must not flip enabled —
        // the master switch is inherited from the resolved base (#281).
        let mut base = LintConfig::default();
        base.enabled = true;
        let root = PathBuf::from("/proj");
        let overrides = make_overrides(&root, vec![("**/*.R", json!({ "lineLength": 120 }))]);
        let uri = Url::parse("file:///proj/R/foo.R").unwrap();
        let effective = resolve_lint_for_document(&base, &json!({}), &overrides, &uri);
        assert!(
            effective.enabled,
            "override without enabled should inherit base"
        );
        assert_eq!(effective.line_length, 120);
    }

    #[test]
    fn override_auto_inherits_base_enabled() {
        // Per-glob `enabled = "auto"` means "don't override the master
        // switch"; it inherits whatever the base resolved to (#281).
        let mut base = LintConfig::default();
        base.enabled = true;
        let root = PathBuf::from("/proj");
        let overrides = make_overrides(&root, vec![("**/*.R", json!({ "enabled": "auto" }))]);
        let uri = Url::parse("file:///proj/x.R").unwrap();
        let effective = resolve_lint_for_document(&base, &json!({}), &overrides, &uri);
        assert!(effective.enabled, "override 'auto' should inherit base on");

        base.enabled = false;
        let effective = resolve_lint_for_document(&base, &json!({}), &overrides, &uri);
        assert!(
            !effective.enabled,
            "override 'auto' should inherit base off"
        );
    }

    #[test]
    fn override_preserves_per_document_indentation_unit() {
        // When the raw section has indentationUnit: 2 (the client placeholder)
        // but base.indentation_unit = 4 (per-document tab size from the editor),
        // an override that matches but doesn't set indentationUnit must not reset
        // it back to the stale section value.
        let mut base = LintConfig::default();
        base.indentation_unit = 4;
        let section = json!({ "indentationUnit": 2, "lineLength": 80, "enabled": true });
        let root = PathBuf::from("/proj");
        let overrides = make_overrides(&root, vec![("R/**/*.R", json!({ "lineLength": 120 }))]);
        let uri = Url::parse("file:///proj/R/foo.R").unwrap();
        let out = resolve_lint_for_document(&base, &section, &overrides, &uri);
        assert_eq!(
            out.indentation_unit, 4,
            "per-document indent unit must survive override re-parse"
        );
        assert_eq!(
            out.line_length, 120,
            "override line length must still apply"
        );
    }

    #[test]
    fn override_null_inherits_base_enabled() {
        // `enabled = null` is semantically equivalent to absent — it must
        // not flip the master switch (#281).
        let mut base = LintConfig::default();
        base.enabled = true;
        let root = PathBuf::from("/proj");
        let overrides = make_overrides(
            &root,
            vec![("**/*.R", json!({ "enabled": serde_json::Value::Null }))],
        );
        let uri = Url::parse("file:///proj/x.R").unwrap();
        let effective = resolve_lint_for_document(&base, &json!({}), &overrides, &uri);
        assert!(effective.enabled, "override null should inherit base");
    }

    fn disabled_override(files: Vec<String>) -> Value {
        json!({ "files": files, "enabled": false })
    }

    #[test]
    fn override_globs_compile_first_2000_in_total() {
        let first: Vec<String> = (0..1_500).map(|i| format!("a{i}/**")).collect();
        let second: Vec<String> = (0..1_000).map(|i| format!("b{i}/**")).collect();
        let settings = json!({ "linting": { "overrides": [
            disabled_override(first),
            disabled_override(second),
            disabled_override(vec!["c/**".into()]),
        ] } });
        let overrides = compile_lint_overrides(&settings, Path::new("/proj"));
        let section = json!({ "enabled": true });
        let skipped = |rel: &str| is_skipped_by_overrides(&section, &overrides, Path::new(rel));
        assert!(skipped("a1499/x.R"));
        assert!(skipped("b499/x.R"));
        assert!(!skipped("b500/x.R"));
        assert!(!skipped("c/x.R"));
    }

    #[test]
    fn oversized_override_glob_is_skipped_without_panicking() {
        let huge = format!("{}/**", "?".repeat(300_000));
        let settings = json!({ "linting": { "overrides": [
            disabled_override(vec!["vendor/**".into(), huge]),
        ] } });
        let overrides = compile_lint_overrides(&settings, Path::new("/proj"));
        let section = json!({ "enabled": true });
        assert!(is_skipped_by_overrides(
            &section,
            &overrides,
            Path::new("vendor/x.R")
        ));
        assert!(!is_skipped_by_overrides(
            &section,
            &overrides,
            Path::new("R/x.R")
        ));
    }

    /// Each override still matches exactly when one of its own globs does.
    #[test]
    fn override_matching_is_unchanged_on_ordinary_patterns() {
        let globs = [
            "tests/**/*.R",
            "R/legacy_*.R",
            "**/*.Rmd",
            "R/legacy.R",
            "R/legacy.R/**",
            "{a,b}/*.R",
            "data/[",
            "vendor/**",
            "*.R",
        ];
        let paths = [
            "tests/test-a.R",
            "tests/testthat/test-b.R",
            "R/legacy_old.R",
            "R/sub/legacy_old.R",
            "report.Rmd",
            "docs/report.Rmd",
            "R/legacy.R",
            "R/legacy.R/x.R",
            "a/x.R",
            "b/sub/x.R",
            "vendor/pkg/x.R",
            "main.R",
            "R/main.R",
        ];
        for split in 0..=globs.len() {
            let (first, second) = globs.split_at(split);
            let settings = json!({ "linting": { "overrides": [
                { "files": first, "lineLength": 100 },
                { "files": second, "enabled": false },
            ] } });
            let overrides = compile_lint_overrides(&settings, Path::new("/proj"));
            let section = json!({ "enabled": true, "lineLength": 80 });
            for rel in paths {
                let path = Path::new(rel);
                let expected = second
                    .iter()
                    .any(|g| Glob::new(g).is_ok_and(|g| g.compile_matcher().is_match(path)));
                assert_eq!(
                    is_skipped_by_overrides(&section, &overrides, path),
                    expected,
                    "{rel} against {second:?}"
                );
                let expected_length = if first
                    .iter()
                    .any(|g| Glob::new(g).is_ok_and(|g| g.compile_matcher().is_match(path)))
                {
                    100
                } else {
                    80
                };
                let mut base = LintConfig::default();
                base.line_length = 80;
                let uri = Url::from_file_path(Path::new("/proj").join(rel)).unwrap();
                assert_eq!(
                    resolve_lint_for_document(&base, &section, &overrides, &uri).line_length,
                    expected_length,
                    "{rel} against {first:?}"
                );
            }
        }
    }
}
