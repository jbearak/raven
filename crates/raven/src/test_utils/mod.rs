pub mod fixture_workspace;
pub mod standalone_hub;

pub use crate::message_queue::edit_passes_for_backlog_for_test;

/// Time package extraction on a pre-parsed tree independently of other document passes.
pub fn extract_data_packages(tree: &Option<tree_sitter::Tree>, text: &str) -> Vec<String> {
    crate::state::extract_data_packages(tree, text)
}

/// Run the CLI's whole per-file package collection on a pre-parsed tree, so
/// timings exclude workspace indexing and parsing.
pub fn collect_referenced_packages(
    tree: &tree_sitter::Tree,
    text: &str,
) -> std::collections::BTreeSet<String> {
    let mut names = std::collections::BTreeSet::new();
    crate::cli::packages::collect_referenced_packages(tree, text, &mut names);
    names
}

/// True when the host filesystem distinguishes directory entries by case
/// (Linux/CI). Used to gate tests whose fixtures can only be constructed on a
/// case-sensitive filesystem — two entries differing only by case cannot coexist
/// on a case-insensitive one (macOS, typical Windows). Issue #530 / #535.
pub fn host_is_case_sensitive() -> bool {
    let dir = tempfile::tempdir().expect("create temp dir for case-sensitivity probe");
    std::fs::write(dir.path().join("caseprobe"), "").expect("write case probe");
    // If the upper-cased name does NOT resolve to the same file, the FS is
    // case-sensitive.
    !dir.path().join("CASEPROBE").exists()
}
