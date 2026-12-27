//! A workspace index computes each file's scope artifacts once, from the
//! metadata and text the file ends up with.

use super::*;
use crate::test_utils::artifact_computations::ArtifactComputations;

/// Files that the scan's later stages change: a working directory inherited
/// through `sourced-by`, one passed down by a parent, a `tar_source()` batch,
/// and a script that `import::from()` names.
fn write_project(root: &Path) {
    for (name, text) in [
        (
            "main.R",
            "# raven: cd lib\nsource(\"../scripts/child.R\")\n",
        ),
        ("scripts/child.R", "source(\"util.R\")\nchild <- 1\n"),
        ("lib/util.R", "f <- function() 1\n"),
        (
            "scripts/back.R",
            "# raven: sourced-by ../main.R\nsource(\"util.R\")\nback <- 1\n",
        ),
        ("_targets.R", "library(targets)\ntar_source(\"tar\")\n"),
        ("tar/steps.R", "step <- function() 2\n"),
        (
            "imports.R",
            "import::from(\"lib/util.R\", f)\nimported <- f()\n",
        ),
        ("model.stan", "parameters { real mu; }\n"),
    ] {
        let path = root.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
}

fn context(root: &Url) -> WorkspaceGraphDerivationContext {
    WorkspaceGraphDerivationContext {
        reuse_unchanged_artifacts: true,
        workspace_root: Some(root.clone()),
        max_depth: 20,
        exclusions: Default::default(),
        system_file_workspace_name: None,
        system_file_workspace_root: None,
        system_file_library_paths: Vec::new(),
    }
}

/// `entry` holds what analyzing its text with its metadata gives now.
fn assert_artifacts_are_current(uri: &Url, entry: &crate::workspace_index::IndexEntry) {
    let document = Document::new_with_uri(&entry.contents.to_string(), None, uri);
    let expected = document.cross_file_artifacts(uri, &entry.metadata);
    assert_eq!(
        (
            entry.artifacts.interface_hash,
            format!("{:?}", entry.artifacts.timeline)
        ),
        (expected.interface_hash, format!("{:?}", expected.timeline)),
        "{uri}"
    );
}

#[test]
fn a_scan_computes_each_files_artifacts_once() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    write_project(&root);
    let root_uri = Url::from_directory_path(&root).unwrap();

    let computed = ArtifactComputations::watch(&root);
    let mut entries = scan_workspace(std::slice::from_ref(&root_uri), 20);
    let r_files = [
        "_targets.R",
        "imports.R",
        "lib/util.R",
        "main.R",
        "scripts/back.R",
        "scripts/child.R",
        "tar/steps.R",
    ];
    let once = r_files.map(|file| (file.to_string(), 1));
    assert_eq!(computed.counts(), std::collections::BTreeMap::from(once));
    assert_eq!(entries.len(), r_files.len() + 1);
    for (uri, entry) in &entries {
        assert_artifacts_are_current(uri, entry);
    }

    // Afterwards only two files change: `child.R` takes `main.R`'s directory
    // and passes it on to `util.R`.
    let recomputed = ArtifactComputations::watch(&root);
    derive_workspace_dependency_graph(&mut entries, None, &[], &context(&root_uri), false);
    let twice = ["lib/util.R", "scripts/child.R"].map(|file| (file.to_string(), 1));
    assert_eq!(recomputed.counts(), std::collections::BTreeMap::from(twice));
    for (uri, entry) in &entries {
        assert_artifacts_are_current(uri, entry);
    }
    // Nothing is left for a second derivation to do.
    let recomputed = ArtifactComputations::watch(&root);
    derive_workspace_dependency_graph(&mut entries, None, &[], &context(&root_uri), false);
    assert!(recomputed.counts().is_empty());
}

/// A module indexed after the scan, because the path that names it resolves
/// only from an inherited directory, has artifacts like a scanned file.
#[test]
fn a_module_admitted_by_the_derivation_gets_artifacts() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    for (name, text) in [
        ("W/main.R", "# raven: cd ../lib\nsource(\"../W/child.R\")\n"),
        ("W/child.R", "import::from(\"x.R\", .all = TRUE)\n"),
        ("lib/x.R", "import::from(\"y.R\", .all = TRUE)\nx <- 1\n"),
        ("lib/y.R", "y <- function() 1\n"),
    ] {
        fs::create_dir_all(root.join(name).parent().unwrap()).unwrap();
        fs::write(root.join(name), text).unwrap();
    }
    let workspace = Url::from_directory_path(root.join("W")).unwrap();
    let computed = ArtifactComputations::watch(&root);
    let mut entries = scan_workspace(std::slice::from_ref(&workspace), 20);
    assert_eq!(entries.len(), 2);
    let box_context = crate::box_use::search_path::SearchPathContext::new(
        &Default::default(),
        &Default::default(),
        None,
    );
    let (_, _, mut admitted) = derive_workspace_graph_admitting_modules(
        &mut entries,
        &[],
        &context(&workspace),
        false,
        &box_context,
        None,
    );
    admitted.sort_unstable_by(|a, b| a.as_str().cmp(b.as_str()));
    let modules = ["lib/x.R", "lib/y.R"].map(|file| Url::from_file_path(root.join(file)).unwrap());
    assert_eq!(admitted, modules);
    let counts = computed.counts();
    assert_eq!((counts["lib/x.R"], counts["lib/y.R"]), (1, 1));
    for (uri, name) in modules.iter().zip(["x", "y"]) {
        let artifacts = &entries[uri].artifacts;
        assert!(artifacts.exported_interface.contains_key(name), "{uri}");
        assert_artifacts_are_current(uri, &entries[uri]);
    }
}

/// A tree's length tells which text it was parsed from, for any kind of text.
#[test]
fn a_tree_is_paired_with_the_text_it_was_parsed_from() {
    let report = "Prélude éééé.\n\n```{r}\nx <- 1\n```\n\nFin.\n";
    for raw in [
        "",
        "\n\n  \n",
        "x <- 1",
        "x <- 1\n\n\n",
        "\r\nx <- 1\r\n",
        "f <- function( {\n",
        "é <- \"ü\"\n# 終わり",
        report,
        "no chunks at all\n",
        "```{r}\nx <- 1\n```",
    ] {
        for kind in [ChunkKind::R, ChunkKind::Rmd] {
            let document = Document::new_with_kind(raw, None, FileType::R, kind);
            let tree = document.tree.as_ref().unwrap();
            assert_eq!(
                text_parsed_into(tree, raw.to_string()),
                document.analysis_text(),
                "{kind:?} {raw:?}"
            );
        }
    }
}
