//! Compiled project-level workspace exclusions.
//!
//! These exclusions are intentionally separate from lint overrides: they remove
//! files from workspace discovery/indexing and default CLI discovery, not just
//! lint diagnostics.

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use globset::{Glob, GlobBuilder};
use serde_json::Value;
use tower_lsp::lsp_types::Url;

use super::glob_groups::GlobGroups;

/// Compiled `[workspace].exclude` matcher.
///
/// Patterns are evaluated in order against paths relative to the containing
/// workspace root; the last matching pattern wins. A leading `!` negates a
/// pattern and re-includes matching paths. Directory pruning is disabled
/// whenever any negated pattern is present, so a re-included descendant is never
/// skipped by an ancestor-directory prune.
///
/// All rules share a few glob sets (see `GlobGroups`) instead of one matcher
/// each, and only the first `MAX_WORKSPACE_EXCLUDE_PATTERNS` entries are read,
/// so a hostile list costs bounded memory and per-path time. The compiled
/// rules sit behind an `Arc`: snapshots clone this policy once per opened
/// file, and a deep copy per clone made a 1,000-glob list cost hundreds of MB
/// on a few thousand files.
#[derive(Debug, Clone, Default)]
pub struct CompiledWorkspaceExclusions {
    roots: Vec<PathBuf>,
    rules: Arc<ExclusionRules>,
    respect_gitignore: bool,
    gitignore: Arc<crate::discovery::GitignoreSnapshot>,
}

/// The compiled pattern list, shared by every clone of one policy.
#[derive(Debug, Default)]
struct ExclusionRules {
    patterns: Arc<[String]>,
    /// Rule globs, indexed like `negated`.
    globs: GlobGroups,
    /// Whether rule `i` is a `!` re-include.
    negated: Vec<bool>,
    /// Directory-prune globs of the positive directory rules. Consulted only
    /// when `has_negation` is false.
    prune: GlobGroups,
    has_negation: bool,
}

impl PartialEq for CompiledWorkspaceExclusions {
    fn eq(&self, other: &Self) -> bool {
        self.same_discovery_inputs(other) && self.discovery_revision() == other.discovery_revision()
    }
}
impl Eq for CompiledWorkspaceExclusions {}

impl CompiledWorkspaceExclusions {
    pub fn respect_gitignore(&self) -> bool {
        self.respect_gitignore
    }

    /// Discovery-only rule evaluation. Never use this for explicit source
    /// edges or to mark graph edges non-lending.
    pub fn is_gitignored(&self, path: &Path, directory: bool) -> bool {
        self.respect_gitignore && self.gitignore.is_ignored(path, directory)
    }

    pub fn is_gitignored_uri(&self, uri: &Url) -> bool {
        uri.to_file_path()
            .ok()
            .is_some_and(|path| self.is_gitignored(&path, false))
    }

    pub(crate) fn is_automatic_discovery_uri(&self, uri: &Url) -> bool {
        let Ok(path) = uri.to_file_path() else {
            return false;
        };
        let relative = self.gitignore.relative_workspace_path(&path).or_else(|| {
            self.roots
                .iter()
                .filter_map(|root| path.strip_prefix(root).ok())
                .min_by_key(|relative| relative.components().count())
        });
        let Some(relative) = relative else {
            return false;
        };
        !relative.parent().is_some_and(|parent| {
            parent.components().any(|component| {
                component
                    .as_os_str()
                    .to_str()
                    .is_some_and(crate::state::should_skip_directory)
            })
        }) && !self.is_gitignored(&path, false)
            && !self.is_excluded_path(&path)
    }

    /// An explicitly requested directory outside the workspace has its own
    /// bounded Git context. Project exclusions stay rooted in the workspace.
    pub(crate) fn for_discovery_directory<'a>(&'a self, directory: &Path) -> Cow<'a, Self> {
        if !self.respect_gitignore || self.gitignore.relative_workspace_path(directory).is_some() {
            return Cow::Borrowed(self);
        }
        let mut policy = self.clone();
        policy.gitignore = Arc::new(crate::discovery::GitignoreSnapshot::build_with_pruning(
            &[directory.to_path_buf()],
            |_| false,
        ));
        Cow::Owned(policy)
    }

    pub(crate) fn discovery_revision(&self) -> u64 {
        self.gitignore.revision()
    }

    pub(crate) fn ancestor_ignore_files(&self) -> &[PathBuf] {
        &self.gitignore.ancestor_files
    }

    pub(crate) fn gitignore_event_affects_discovery(&self, path: &Path) -> bool {
        self.respect_gitignore
            && path.file_name().is_some_and(|name| name == ".gitignore")
            && self.gitignore.watches(path)
            && !path
                .parent()
                .is_some_and(|parent| self.can_prune_directory(parent))
    }

    /// Read ignore files once for a new immutable discovery generation. Call
    /// off state locks, then install through the state's policy-swap seam.
    pub fn refresh_gitignore(&mut self) {
        self.gitignore = self.build_gitignore_snapshot(&self.roots);
    }

    /// Build ignore rules for a requested scan directory without moving the
    /// configuration-relative `workspace.exclude` anchor. This performs I/O;
    /// callers must keep it outside state locks.
    pub(crate) fn refresh_gitignore_for_directory(&mut self, directory: &Path) {
        self.gitignore = self.build_gitignore_snapshot(&[directory.to_path_buf()]);
    }

    fn build_gitignore_snapshot(
        &self,
        roots: &[PathBuf],
    ) -> Arc<crate::discovery::GitignoreSnapshot> {
        Arc::new(if self.respect_gitignore {
            crate::discovery::GitignoreSnapshot::build_with_pruning(roots, |path| {
                self.can_prune_directory(path)
            })
        } else {
            crate::discovery::GitignoreSnapshot::default()
        })
    }

    pub(crate) fn inherit_gitignore(&mut self, previous: &Self) {
        if self.roots == previous.roots {
            self.gitignore = previous.gitignore.clone();
        }
    }

    pub(crate) fn install_gitignore(&mut self, refreshed: &Self) {
        self.gitignore = refreshed.gitignore.clone();
    }

    pub(crate) fn same_discovery_inputs(&self, other: &Self) -> bool {
        self.roots == other.roots
            && self.respect_gitignore == other.respect_gitignore
            && self.rules.patterns == other.rules.patterns
    }

    pub fn is_empty(&self) -> bool {
        self.rules.globs.is_empty()
    }

    pub fn patterns(&self) -> &[String] {
        &self.rules.patterns
    }

    /// The pattern list as a shared handle, for authority stamps that keep
    /// it to compare later. Copying the list into each per-document stamp
    /// made a long list cost memory per open file.
    pub(crate) fn shared_patterns(&self) -> Arc<[String]> {
        Arc::clone(&self.rules.patterns)
    }

    pub fn has_negation(&self) -> bool {
        self.rules.has_negation
    }

    /// Returns true when `path` is excluded by the last matching rule.
    pub fn is_excluded_path(&self, path: &Path) -> bool {
        if self.is_empty() {
            return false;
        }
        let Some(rel) = self.relative_path(path) else {
            return false;
        };
        if rel.as_ref().as_os_str().is_empty() {
            return false;
        }

        let rules = &self.rules;
        if !rules.has_negation {
            return rules.globs.is_match(rel.as_ref());
        }
        rules
            .globs
            .last_match(rel.as_ref())
            .is_some_and(|index| !rules.negated[index])
    }

    pub fn is_excluded_uri(&self, uri: &Url) -> bool {
        if self.is_empty() {
            return false;
        }
        uri.to_file_path()
            .ok()
            .is_some_and(|path| self.is_excluded_path(&path))
    }

    /// Returns true when a directory can be pruned before walking descendants.
    ///
    /// This is deliberately stricter than [`Self::is_excluded_path`]: a file
    /// pattern that matches the directory path itself does not prove every child
    /// is excluded. Only directory-glob patterns normalized to `dir/**` (or a
    /// wildcard equivalent such as `**/generated/**`) produce prune matchers.
    /// Any negated rule disables pruning globally.
    pub fn can_prune_directory(&self, dir: &Path) -> bool {
        if self.is_empty() || self.rules.has_negation {
            return false;
        }
        let Some(rel) = self.relative_path(dir) else {
            return false;
        };
        if rel.as_ref().as_os_str().is_empty() {
            return false;
        }
        self.rules.prune.is_match(rel.as_ref())
    }

    /// The nearest configured folder, keeping its original spelling even if
    /// the caller reached it through a different alias.
    pub(crate) fn containing_root(&self, path: &Path) -> Option<&Path> {
        self.root_and_relative_path(path).map(|(root, _)| root)
    }

    fn relative_path<'a>(&self, path: &'a Path) -> Option<Cow<'a, Path>> {
        self.root_and_relative_path(path).map(|(_, rel)| rel)
    }

    /// Prefer the lexical match from the workspace walk. Watched paths and
    /// source callers may use a different spelling, so try canonical paths
    /// only when no lexical root matches. Index and graph keys stay unchanged.
    fn root_and_relative_path<'a>(&self, path: &'a Path) -> Option<(&Path, Cow<'a, Path>)> {
        if let Some(root) = self
            .roots
            .iter()
            .filter(|root| path.starts_with(root))
            .max_by_key(|root| root.components().count())
        {
            return Some((root, Cow::Borrowed(path.strip_prefix(root).ok()?)));
        }

        if self.roots.is_empty() {
            return None;
        }
        let canonical_path = canonicalize_existing_or_parent(path)?;
        self.roots
            .iter()
            .filter_map(|root| {
                let canonical_root = root.canonicalize().ok()?;
                let rel = canonical_path.strip_prefix(&canonical_root).ok()?;
                Some((root.as_path(), rel.to_path_buf()))
            })
            .min_by_key(|(_, rel)| rel.components().count())
            .map(|(root, rel)| (root, Cow::Owned(rel)))
    }
}

fn canonicalize_existing_or_parent(path: &Path) -> Option<PathBuf> {
    path.canonicalize()
        .ok()
        .or_else(|| match (path.parent(), path.file_name()) {
            (Some(parent), Some(name)) => {
                parent.canonicalize().ok().map(|parent| parent.join(name))
            }
            _ => None,
        })
}

/// Build compiled workspace exclusions from `[workspace].exclude`.
///
/// `roots` are the workspace roots against which project-relative patterns are
/// matched. Invalid globs, globs too large to compile, and entries past
/// `MAX_WORKSPACE_EXCLUDE_PATTERNS` are skipped with a logged warning. The
/// `raven.toml` loader truncates the list first and reports it to the user;
/// this cap bounds any other settings layer.
pub fn compile_workspace_exclusions(
    merged: &Value,
    roots: impl IntoIterator<Item = PathBuf>,
) -> CompiledWorkspaceExclusions {
    let roots: Vec<PathBuf> = roots.into_iter().collect();
    if roots.is_empty() {
        return CompiledWorkspaceExclusions::default();
    }

    let arr = merged
        .get("workspace")
        .and_then(|v| v.get("exclude"))
        .and_then(|v| v.as_array());

    let mut patterns = Vec::new();
    let mut rule_globs = Vec::new();
    let mut negated_flags = Vec::new();
    let mut prune_globs = Vec::new();
    let mut has_negation = false;

    let arr = arr.map(Vec::as_slice).unwrap_or_default();
    if arr.len() > super::MAX_WORKSPACE_EXCLUDE_PATTERNS {
        log::warn!(
            "workspace.exclude has {} entries; using the first {}",
            arr.len(),
            super::MAX_WORKSPACE_EXCLUDE_PATTERNS
        );
    }
    for raw in arr.iter().take(super::MAX_WORKSPACE_EXCLUDE_PATTERNS) {
        let Some(raw) = raw.as_str() else {
            log::warn!("raven.toml: workspace.exclude entries must be strings; skipping {raw:?}");
            continue;
        };
        let Some((negated, pattern)) = normalize_pattern(raw) else {
            continue;
        };
        let glob = match workspace_glob(&pattern) {
            Ok(glob) => glob,
            Err(err) => {
                log::warn!("raven.toml: invalid workspace.exclude glob {raw:?}: {err}");
                continue;
            }
        };
        let index = negated_flags.len();
        if !negated {
            prune_globs.extend(prune_globs_for(&pattern).map(|glob| (index, glob)));
        }
        has_negation |= negated;
        patterns.push(if negated {
            format!("!{pattern}")
        } else {
            pattern.clone()
        });
        rule_globs.push((index, glob));
        negated_flags.push(negated);
    }

    let (globs, rejected) = GlobGroups::build(rule_globs);
    for index in &rejected {
        log::warn!(
            "workspace.exclude glob {:?} is too large to compile; skipping it",
            patterns[*index]
        );
    }
    // Any negation turns pruning off, so its globs would never be consulted.
    // Otherwise drop those of a rejected rule, and number the rest afresh:
    // pruning asks only whether any glob matches.
    let prune_globs = if has_negation {
        Vec::new()
    } else {
        prune_globs
            .into_iter()
            .filter(|(index, _)| !rejected.contains(index))
            .map(|(_, glob)| glob)
            .enumerate()
            .collect()
    };
    let (prune, _) = GlobGroups::build(prune_globs);

    CompiledWorkspaceExclusions {
        roots,
        rules: Arc::new(ExclusionRules {
            patterns: patterns.into(),
            globs,
            negated: negated_flags,
            prune,
            has_negation,
        }),
        respect_gitignore: merged
            .get("workspace")
            .and_then(|value| value.get("respectGitignore"))
            .and_then(Value::as_bool)
            .unwrap_or(true),
        gitignore: Arc::default(),
    }
}

fn normalize_pattern(raw: &str) -> Option<(bool, String)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (negated, body) = match trimmed.strip_prefix('!') {
        Some(rest) => (true, rest.trim()),
        None => (false, trimmed),
    };
    if body.is_empty() {
        return None;
    }
    let body = body.strip_prefix("./").unwrap_or(body);
    let pattern = if body.ends_with('/') {
        format!("{body}**")
    } else {
        body.to_string()
    };
    Some((negated, pattern))
}

fn workspace_glob(pattern: &str) -> Result<Glob, globset::Error> {
    GlobBuilder::new(pattern).literal_separator(true).build()
}

/// Globs matching the directories a positive `dir/**` rule excludes whole:
/// `dir` itself and, for `**/dir/**`, a top-level `dir`.
fn prune_globs_for(pattern: &str) -> impl Iterator<Item = Glob> {
    let prefix = pattern
        .strip_suffix("/**")
        .filter(|prefix| !prefix.is_empty());
    let stripped = prefix
        .and_then(|prefix| prefix.strip_prefix("**/"))
        .filter(|stripped| !stripped.is_empty());
    [prefix, stripped]
        .into_iter()
        .flatten()
        .filter_map(|prefix| workspace_glob(prefix).ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use globset::GlobMatcher;
    use serde_json::json;

    #[test]
    fn empty_exclusions_do_not_exclude_file_uri() {
        let cfg = CompiledWorkspaceExclusions::default();
        let uri = Url::from_file_path(std::env::temp_dir().join("anything.R")).unwrap();

        assert!(cfg.is_empty());
        assert!(!cfg.is_excluded_uri(&uri));
    }

    #[test]
    fn last_match_wins_with_negation() {
        let root = PathBuf::from("/workspace");
        let cfg = compile_workspace_exclusions(
            &json!({ "workspace": { "exclude": ["generated/**", "!generated/keep.R"] } }),
            vec![root.clone()],
        );

        assert!(cfg.is_excluded_path(&root.join("generated/drop.R")));
        assert!(!cfg.is_excluded_path(&root.join("generated/keep.R")));
        assert!(cfg.has_negation());
        assert!(
            !cfg.can_prune_directory(&root.join("generated")),
            "negated re-includes disable directory pruning"
        );
    }

    #[test]
    fn directory_glob_prunes_without_negation() {
        let root = PathBuf::from("/workspace");
        let cfg = compile_workspace_exclusions(
            &json!({ "workspace": { "exclude": ["generated/**"] } }),
            vec![root.clone()],
        );

        assert!(cfg.can_prune_directory(&root.join("generated")));
        assert!(cfg.is_excluded_path(&root.join("generated/drop.R")));
        assert!(!cfg.is_excluded_path(&root.join("other/generated/drop.R")));
    }

    #[test]
    fn single_star_does_not_cross_directory_separator() {
        let root = PathBuf::from("/workspace");
        let cfg = compile_workspace_exclusions(
            &json!({ "workspace": { "exclude": ["generated/*"] } }),
            vec![root.clone()],
        );

        assert!(cfg.is_excluded_path(&root.join("generated/file.R")));
        assert!(
            !cfg.is_excluded_path(&root.join("generated/nested/file.R")),
            "single-star globs must not match through '/'"
        );
    }

    #[test]
    fn double_star_crosses_directory_separator() {
        let root = PathBuf::from("/workspace");
        let cfg = compile_workspace_exclusions(
            &json!({ "workspace": { "exclude": ["generated/**"] } }),
            vec![root.clone()],
        );

        assert!(cfg.is_excluded_path(&root.join("generated/file.R")));
        assert!(cfg.is_excluded_path(&root.join("generated/nested/file.R")));
    }

    #[test]
    fn recursive_directory_glob_prunes_any_matching_directory() {
        let root = PathBuf::from("/workspace");
        let cfg = compile_workspace_exclusions(
            &json!({ "workspace": { "exclude": ["**/generated/**"] } }),
            vec![root.clone()],
        );

        assert!(cfg.can_prune_directory(&root.join("generated")));
        assert!(cfg.can_prune_directory(&root.join("pkg/generated")));
        assert!(cfg.is_excluded_path(&root.join("pkg/generated/file.R")));
    }

    #[cfg(unix)]
    #[test]
    fn symlink_spelled_watched_path_uses_canonical_fallback() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::TempDir::new().unwrap();
        let real_root = tmp.path().join("real");
        let link_root = tmp.path().join("link");
        std::fs::create_dir_all(real_root.join("generated")).unwrap();
        symlink(&real_root, &link_root).unwrap();

        let excluded = real_root.join("generated/drop.R");
        std::fs::write(&excluded, "drop <- 1\n").unwrap();
        let missing = real_root.join("generated/missing.R");
        let cfg = compile_workspace_exclusions(
            &json!({ "workspace": { "exclude": ["generated/**"] } }),
            vec![link_root.clone()],
        );

        assert_eq!(cfg.containing_root(&excluded), Some(link_root.as_path()));
        assert_eq!(cfg.containing_root(&missing), Some(link_root.as_path()));
        assert!(cfg.is_excluded_path(&excluded));
        assert!(cfg.is_excluded_path(&missing));
    }

    /// The per-rule loop this module used before rules shared glob sets,
    /// kept as the reference for [`matching_is_unchanged_on_ordinary_patterns`].
    fn oracle(patterns: &[Value], rel: &str) -> (bool, bool) {
        let mut rules = Vec::new();
        for raw in patterns {
            let Some(raw) = raw.as_str() else { continue };
            let Some((negated, pattern)) = normalize_pattern(raw) else {
                continue;
            };
            let Ok(glob) = workspace_glob(&pattern) else {
                continue;
            };
            let prune: Vec<GlobMatcher> = if negated {
                Vec::new()
            } else {
                pattern
                    .strip_suffix("/**")
                    .filter(|prefix| !prefix.is_empty())
                    .map(|prefix| {
                        let mut matchers = Vec::new();
                        if let Ok(glob) = workspace_glob(prefix) {
                            matchers.push(glob.compile_matcher());
                        }
                        if let Some(stripped) = prefix.strip_prefix("**/")
                            && !stripped.is_empty()
                            && let Ok(glob) = workspace_glob(stripped)
                        {
                            matchers.push(glob.compile_matcher());
                        }
                        matchers
                    })
                    .unwrap_or_default()
            };
            rules.push((negated, glob.compile_matcher(), prune));
        }
        let path = Path::new(rel);
        let mut excluded = false;
        for (negated, matcher, _) in &rules {
            if matcher.is_match(path) {
                excluded = !negated;
            }
        }
        let has_negation = rules.iter().any(|(negated, _, _)| *negated);
        let prunable = !rules.is_empty()
            && !has_negation
            && rules
                .iter()
                .any(|(_, _, prune)| prune.iter().any(|m| m.is_match(path)));
        (excluded, prunable)
    }

    #[test]
    fn matching_is_unchanged_on_ordinary_patterns() {
        let lists: Vec<Vec<Value>> = vec![
            vec![json!("generated/**")],
            vec![json!("generated/")],
            vec![json!("./generated/")],
            vec![json!("**/cache/**"), json!("*.log")],
            vec![json!("generated/**"), json!("!generated/keep.R")],
            vec![
                json!("generated/**"),
                json!("!generated/keep.R"),
                json!("generated/keep.R"),
            ],
            vec![json!("!keep.R"), json!("**")],
            vec![json!("R/?.R"), json!("[ab]*.R"), json!("{x,y}/**")],
            vec![json!("data/*"), json!("data/[")],
            vec![json!(""), json!(3), json!("!"), json!("  docs/** ")],
            vec![
                json!("a[/**"),
                json!("archive/**"),
                json!("!archive/keep/**"),
            ],
            vec![
                json!("NAMESPACE"),
                json!("**/*.Rcheck/**"),
                json!("tests/testthat/_snaps/"),
            ],
            vec![json!("**/generated"), json!("pkg/*/generated/**")],
        ];
        let paths = [
            "generated",
            "generated/drop.R",
            "generated/keep.R",
            "generated/nested/file.R",
            "other/generated/drop.R",
            "cache",
            "pkg/cache",
            "pkg/cache/x.R",
            "run.log",
            "logs/run.log",
            "keep.R",
            "R/a.R",
            "R/ab.R",
            "a.R",
            "b/x.R",
            "x/1.R",
            "y",
            "data/x.csv",
            "data/sub/x.csv",
            "docs/index.R",
            "archive",
            "archive/old.R",
            "archive/keep/k.R",
            "NAMESPACE",
            "pkg.Rcheck/x.R",
            "tests/testthat/_snaps/a.md",
            "pkg/generated",
            "pkg/sub/generated/x.R",
            "pkg/sub/deeper/generated/x.R",
        ];
        let root = PathBuf::from("/workspace");
        for list in &lists {
            let cfg = compile_workspace_exclusions(
                &json!({ "workspace": { "exclude": list } }),
                vec![root.clone()],
            );
            for rel in paths {
                let (excluded, prunable) = oracle(list, rel);
                let path = root.join(rel);
                assert_eq!(
                    cfg.is_excluded_path(&path),
                    excluded,
                    "is_excluded_path({rel}) for {list:?}"
                );
                assert_eq!(
                    cfg.can_prune_directory(&path),
                    prunable,
                    "can_prune_directory({rel}) for {list:?}"
                );
            }
        }
    }

    #[test]
    fn workspace_exclude_compiles_first_1000_entries() {
        let patterns: Vec<String> = (0..1_001).map(|i| format!("d{i}/**")).collect();
        let root = PathBuf::from("/workspace");
        let cfg = compile_workspace_exclusions(
            &json!({ "workspace": { "exclude": patterns } }),
            vec![root.clone()],
        );
        assert!(cfg.is_excluded_path(&root.join("d999/x.R")));
        assert!(!cfg.is_excluded_path(&root.join("d1000/x.R")));
        assert_eq!(cfg.patterns().len(), 1_000);
    }

    /// One glob too large for globset's regex size limit used to panic in
    /// `Glob::compile_matcher`. It is skipped; the other rules still apply.
    #[test]
    fn oversized_glob_is_skipped_without_panicking() {
        let huge = format!("**/{}/**", "?".repeat(300_000));
        let root = PathBuf::from("/workspace");
        let cfg = compile_workspace_exclusions(
            &json!({ "workspace": { "exclude": ["generated/**", huge, "archive/**"] } }),
            vec![root.clone()],
        );
        assert!(cfg.is_excluded_path(&root.join("generated/x.R")));
        assert!(cfg.is_excluded_path(&root.join("archive/x.R")));
        assert!(!cfg.is_excluded_path(&root.join("R/x.R")));
        assert!(cfg.can_prune_directory(&root.join("archive")));
    }
}
