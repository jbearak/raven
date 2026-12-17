//! Many config globs matched through a few shared `GlobSet`s.
//!
//! A `GlobMatcher` owns a compiled regex plus its search cache, tens of KB
//! once it has matched anything, so one matcher per glob let a committed
//! `raven.toml` or `.lintr` with tens of thousands of globs take gigabytes.
//! A `GlobSet` compiles its globs together and answers one query in a single
//! pass.
//!
//! `GlobSet::build` fails when the combined regex passes globset's NFA size
//! limit (10 MiB). [`GlobGroups::build`] first cuts the list into runs of at
//! most `GROUP_GLOB_BYTES` of glob text, far above any ordinary config, so a
//! huge list rarely attempts a doomed build. A run that still fails is split
//! in half and each half retried, so only a glob too large to compile on its
//! own is dropped. Never compile config globs with `Glob::compile_matcher`: it
//! panics on such a glob.

use std::path::Path;

use globset::{Candidate, Glob, GlobSet, GlobSetBuilder};

/// Glob text per `GlobSet` before [`GlobGroups::build`] starts another set.
/// 1,000 globs of 900 bytes compiled in 150 ms this way, against 480 ms when
/// built as one list and halved after each failed build.
const GROUP_GLOB_BYTES: usize = 128 * 1024;

/// Globs compiled into as few `GlobSet`s as globset's size limit allows.
///
/// Each glob carries an index chosen by the caller, and the queries answer in
/// those indices. Indices must be given in ascending order.
#[derive(Debug, Clone, Default)]
pub(crate) struct GlobGroups {
    groups: Vec<Group>,
}

/// One built `GlobSet`. `indices[i]` is the caller's index for the set's
/// glob `i`; indices ascend within a group and from one group to the next.
#[derive(Debug, Clone)]
struct Group {
    set: GlobSet,
    indices: Vec<usize>,
}

impl GlobGroups {
    /// Compile `globs`, each paired with its caller index (ascending).
    /// Returns the groups and the indices of globs too large to compile.
    pub(crate) fn build(globs: Vec<(usize, Glob)>) -> (Self, Vec<usize>) {
        Self::build_in_runs(globs, GROUP_GLOB_BYTES)
    }

    fn build_in_runs(globs: Vec<(usize, Glob)>, max_run_bytes: usize) -> (Self, Vec<usize>) {
        debug_assert!(globs.windows(2).all(|pair| pair[0].0 < pair[1].0));
        let mut groups = Vec::new();
        let mut rejected = Vec::new();
        let mut start = 0;
        let mut run_bytes = 0;
        for (end, (_, glob)) in globs.iter().enumerate() {
            run_bytes += glob.glob().len();
            if run_bytes > max_run_bytes && end > start {
                build_into(&globs[start..end], &mut groups, &mut rejected);
                start = end;
                run_bytes = glob.glob().len();
            }
        }
        build_into(&globs[start..], &mut groups, &mut rejected);
        (Self { groups }, rejected)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.groups.is_empty()
    }

    /// Whether any glob matches `path`.
    pub(crate) fn is_match(&self, path: &Path) -> bool {
        if self.groups.is_empty() {
            return false;
        }
        let candidate = Candidate::new(path);
        self.groups
            .iter()
            .any(|group| group.set.is_match_candidate(&candidate))
    }

    /// The highest caller index whose glob matches `path`.
    pub(crate) fn last_match(&self, path: &Path) -> Option<usize> {
        if self.groups.is_empty() {
            return None;
        }
        let candidate = Candidate::new(path);
        let mut matches = Vec::new();
        self.groups.iter().rev().find_map(|group| {
            group.set.matches_candidate_into(&candidate, &mut matches);
            // `matches_candidate_into` leaves the set's indices ascending.
            matches.last().map(|&local| group.indices[local])
        })
    }
}

fn build_into(globs: &[(usize, Glob)], groups: &mut Vec<Group>, rejected: &mut Vec<usize>) {
    if globs.is_empty() {
        return;
    }
    let mut builder = GlobSetBuilder::new();
    for (_, glob) in globs {
        builder.add(glob.clone());
    }
    match builder.build() {
        Ok(set) => groups.push(Group {
            set,
            indices: globs.iter().map(|(index, _)| *index).collect(),
        }),
        Err(_) if globs.len() > 1 => {
            let (left, right) = globs.split_at(globs.len() / 2);
            build_into(left, groups, rejected);
            build_into(right, groups, rejected);
        }
        Err(_) => rejected.push(globs[0].0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn globs(patterns: &[&str]) -> Vec<(usize, Glob)> {
        patterns
            .iter()
            .enumerate()
            .map(|(index, pattern)| (index, Glob::new(pattern).unwrap()))
            .collect()
    }

    #[test]
    fn empty_groups_match_nothing() {
        let (groups, rejected) = GlobGroups::build(Vec::new());
        assert!(groups.is_empty());
        assert!(rejected.is_empty());
        assert!(!groups.is_match(Path::new("a.R")));
        assert_eq!(groups.last_match(Path::new("a.R")), None);
    }

    #[test]
    fn last_match_reports_the_callers_highest_index() {
        let globs = vec![
            (2, Glob::new("**/*.R").unwrap()),
            (5, Glob::new("R/*.R").unwrap()),
            (9, Glob::new("tests/**").unwrap()),
        ];
        let (groups, _) = GlobGroups::build(globs);
        assert_eq!(groups.last_match(Path::new("R/a.R")), Some(5));
        assert_eq!(groups.last_match(Path::new("x.R")), Some(2));
        assert_eq!(groups.last_match(Path::new("tests/a.R")), Some(9));
        assert_eq!(groups.last_match(Path::new("x.csv")), None);
    }

    #[test]
    fn literal_and_wildcard_globs_share_a_set() {
        let (groups, _) = GlobGroups::build(globs(&["NAMESPACE", "*.Rmd", "R/**"]));
        assert_eq!(groups.groups.len(), 1);
        assert!(groups.is_match(Path::new("NAMESPACE")));
        assert!(groups.is_match(Path::new("doc.Rmd")));
        assert!(!groups.is_match(Path::new("DESCRIPTION")));
    }

    /// Globs that fit globset's size limit one by one but not together are
    /// split into several sets; queries still see all of them in order. One
    /// unbounded run forces the halving fallback rather than the byte runs.
    #[test]
    fn globs_too_large_together_are_split_into_several_sets() {
        let body = "?".repeat(60_000);
        let patterns: Vec<String> = (0..4).map(|i| format!("d{i}/{body}")).collect();
        let patterns: Vec<&str> = patterns.iter().map(String::as_str).collect();
        let (groups, rejected) = GlobGroups::build_in_runs(globs(&patterns), usize::MAX);
        assert!(rejected.is_empty());
        assert!(groups.groups.len() > 1, "expected a split");
        for i in 0..4 {
            let path = format!("d{i}/{}", "x".repeat(60_000));
            assert_eq!(groups.last_match(Path::new(&path)), Some(i));
            assert!(groups.is_match(Path::new(&path)));
        }
        assert!(!groups.is_match(Path::new("d0/x")));
    }

    #[test]
    fn long_lists_are_cut_into_runs_by_glob_text() {
        let patterns: Vec<String> = (0..300)
            .map(|i| format!("d{i}/{}", "x".repeat(1_000)))
            .collect();
        let patterns: Vec<&str> = patterns.iter().map(String::as_str).collect();
        let (groups, rejected) = GlobGroups::build(globs(&patterns));
        assert!(rejected.is_empty());
        assert_eq!(groups.groups.len(), 3, "300 KB of globs in 128 KiB runs");
        for i in [0, 150, 299] {
            let path = format!("d{i}/{}", "x".repeat(1_000));
            assert_eq!(groups.last_match(Path::new(&path)), Some(i));
        }
    }

    #[test]
    fn a_glob_too_large_on_its_own_is_rejected() {
        let huge = "?".repeat(300_000);
        let (groups, rejected) = GlobGroups::build(globs(&["R/**", &huge, "tests/**"]));
        assert_eq!(rejected, vec![1]);
        assert_eq!(groups.last_match(Path::new("R/a.R")), Some(0));
        assert_eq!(groups.last_match(Path::new("tests/a.R")), Some(2));
    }
}
