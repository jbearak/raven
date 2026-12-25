//! What a workspace scan transaction may keep of each index entry's artifacts.

use super::*;
use crate::test_utils::artifact_computations::ArtifactComputations;
use std::path::Path;

fn write(root: &Path, name: &str, text: &str) -> Url {
    let path = root.join(name);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, text).unwrap();
    Url::from_file_path(path).unwrap()
}

fn state_for(folder: &Path) -> Arc<RwLock<WorldState>> {
    let mut state = WorldState::new();
    state.workspace_folders = vec![Url::from_file_path(folder).unwrap()];
    Arc::new(RwLock::new(state))
}

/// Analyze `text` the way a closed file is indexed outside a scan.
fn entry(
    uri: &Url,
    text: &str,
    kind: crate::chunks::ChunkKind,
) -> crate::workspace_index::IndexEntry {
    let document = crate::state::Document::new_with_kind(
        text,
        None,
        crate::file_type::file_type_from_uri(uri),
        kind,
    );
    let metadata = document.cross_file_metadata();
    crate::workspace_index::IndexEntry {
        contents: document.contents.clone(),
        tree: document.tree.clone(),
        loaded_packages: document.loaded_packages.clone(),
        data_packages: document.data_packages.clone(),
        snapshot: crate::cross_file::file_cache::FileSnapshot {
            mtime: std::time::SystemTime::UNIX_EPOCH,
            size: text.len() as u64,
            content_hash: None,
        },
        artifacts: Arc::new(document.cross_file_artifacts(uri, &metadata)),
        metadata: Arc::new(metadata),
        indexed_at_version: 0,
    }
}

/// Assert that the committed entry holds what analyzing its text as `kind`,
/// with its committed metadata, gives. Returns its exported names.
fn assert_current(state: &WorldState, uri: &Url, kind: crate::chunks::ChunkKind) -> Vec<String> {
    let entry = state.workspace_index.get(uri).unwrap();
    let document = crate::state::Document::new_with_kind(
        &entry.contents.to_string(),
        None,
        crate::file_type::file_type_from_uri(uri),
        kind,
    );
    let expected = document.cross_file_artifacts(uri, &entry.metadata);
    let shape = |artifacts: &crate::cross_file::scope::ScopeArtifacts| {
        (
            artifacts.interface_hash,
            format!("{:?}", artifacts.timeline),
        )
    };
    assert_eq!(shape(&entry.artifacts), shape(&expected), "{uri}");
    let mut names: Vec<_> = crate::cross_file::scope::live_top_level_exports(&entry.artifacts)
        .into_iter()
        .collect();
    names.sort_unstable();
    names
}

/// The scan computed the artifacts from the metadata the derivations start
/// from, so both derivations keep them.
#[tokio::test]
async fn an_editor_scan_computes_each_files_artifacts_once() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let mut uris = Vec::new();
    for i in 0..20 {
        let text = format!("source(\"s{}.R\")\nv{i} <- 1\n", i + 1);
        uris.push(write(&root, &format!("s{i}.R"), &text));
    }
    let state = state_for(&root);
    let computed = ArtifactComputations::watch(&root);
    run_workspace_scan_transaction(&state)
        .await
        .expect_committed();
    let counts = computed.counts();
    assert_eq!(counts.len(), uris.len());
    assert!(counts.values().all(|count| *count == 1), "{counts:?}");
    let state = state.read().await;
    for (i, uri) in uris.iter().enumerate() {
        let names = assert_current(&state, uri, crate::chunks::ChunkKind::R);
        assert_eq!(names, [format!("v{i}")]);
    }
}

/// The scan does not read a file outside the workspace, so its entry stays as
/// it was indexed. Its metadata may have been replaced since then without its
/// artifacts, which must not survive the rescan beside it.
#[tokio::test]
async fn a_scan_refreshes_a_retained_entry_whose_metadata_was_replaced() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let main = write(&root, "ws/main.R", "source(\"../shared/helper.R\")\n");
    let text = "# raven: source other.R\nhelper <- 1\n";
    let helper = write(&root, "shared/helper.R", text);
    let state = state_for(&root.join("ws"));
    {
        let state = state.write().await;
        state.workspace_index.install_complete(
            helper.clone(),
            entry(&helper, text, crate::chunks::ChunkKind::R),
            crate::workspace_index::ClosedProvenance::Dynamic,
        );
        let mut metadata = (*state.workspace_index.get_metadata(&helper).unwrap()).clone();
        metadata.sources[0].path = "moved.R".to_string();
        assert!(
            state
                .workspace_index
                .replace_complete_metadata(&helper, Arc::new(metadata))
        );
    }
    run_workspace_scan_transaction(&state)
        .await
        .expect_committed();
    let state = state.read().await;
    assert_eq!(
        state.workspace_index.provenance(&helper),
        Some(crate::workspace_index::ClosedProvenance::Dynamic),
        "the scan must not have read the file itself"
    );
    let metadata = state.workspace_index.get_metadata(&helper).unwrap();
    assert_eq!(metadata.sources[0].path, "moved.R");
    assert_eq!(
        assert_current(&state, &helper, crate::chunks::ChunkKind::R),
        ["helper"]
    );
    assert_current(&state, &main, crate::chunks::ChunkKind::R);
}

/// A report's index entry holds its raw text and a tree of its R chunks. The
/// tree's offsets fit only the masked text, which has none of the prose.
#[tokio::test]
async fn a_scan_analyzes_a_retained_report_by_its_chunks() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    write(&root, "main.R", "x <- 1\n");
    let text = "Prélude éééé éééé.\n\n```{r}\nchunk_symbol <- function(a) a + 1\n```\n";
    let report = write(&root, "report.Rmd", text);
    let state = state_for(&root);
    state.write().await.workspace_index.install_complete(
        report.clone(),
        entry(&report, text, crate::chunks::ChunkKind::Rmd),
        crate::workspace_index::ClosedProvenance::Dynamic,
    );
    run_workspace_scan_transaction(&state)
        .await
        .expect_committed();
    let state = state.read().await;
    assert_eq!(
        assert_current(&state, &report, crate::chunks::ChunkKind::Rmd),
        ["chunk_symbol"]
    );
}

/// The editor last called `report.R` R Markdown, so the scan parses its
/// chunks. Its parent passes a directory down, which changes its metadata and
/// recomputes its artifacts during the derivation.
#[tokio::test]
async fn a_derivation_analyzes_a_file_the_editor_called_a_report_by_its_chunks() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    write(
        &root,
        "main.R",
        "# raven: cd data\nsource(\"../report.R\")\n",
    );
    write(&root, "data/helper.R", "h <- 1\n");
    let report = write(
        &root,
        "report.R",
        "Prélude éééé éééé.\n\n```{r}\nsource(\"helper.R\")\nchunk_symbol <- 1\n```\n",
    );
    let state = state_for(&root);
    state
        .write()
        .await
        .record_editor_chunk_kind_override(&report, crate::chunks::ChunkKind::Rmd);
    run_workspace_scan_transaction(&state)
        .await
        .expect_committed();
    let state = state.read().await;
    let metadata = state.workspace_index.get_metadata(&report).unwrap();
    assert!(metadata.inherited_working_directory.is_some());
    assert_eq!(
        assert_current(&state, &report, crate::chunks::ChunkKind::Rmd),
        ["chunk_symbol"]
    );
}
