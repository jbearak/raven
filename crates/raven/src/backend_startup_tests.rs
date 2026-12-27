//! No undefined-variable finding may be published before the package data that
//! could withdraw it is loaded, in any order the loads finish, and none may be
//! withheld for good (see `crate::startup_package_data`).

use super::*;
use std::collections::BTreeSet;
use std::path::Path;
use std::time::Duration;

const BOUND: Duration = Duration::from_secs(20);

/// A package with `import(provider)`. `zz_missing` is its one real finding.
const PACKAGE_FILE: &str = "\
use_imports <- function() {
  provided_fn(provided_value, pi)
}
zz_missing
";

/// Every publish so far: the document and its messages.
type Published = Arc<std::sync::Mutex<Vec<(Url, BTreeSet<String>)>>>;

struct Startup {
    service: tower_lsp::LspService<Backend>,
    published: Published,
    root: tempfile::TempDir,
}

fn write(root: &Path, name: &str, text: &str) -> Url {
    let path = root.join(name);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, text).unwrap();
    Url::from_file_path(path).unwrap()
}

impl Startup {
    async fn new(files: &[(&str, &str)]) -> Self {
        use futures_util::{SinkExt, StreamExt};

        let root = tempfile::tempdir().unwrap();
        for (name, text) in files {
            write(&root.path().join("work"), name, text);
        }
        let (service, socket) = tower_lsp::LspService::new(Backend::new);
        let published = Published::default();
        let (mut requests, mut responses) = socket.split();
        let log = Arc::clone(&published);
        tokio::spawn(async move {
            while let Some(request) = requests.next().await {
                if request.method() == "textDocument/publishDiagnostics" {
                    let params: PublishDiagnosticsParams =
                        serde_json::from_value(request.params().unwrap().clone()).unwrap();
                    let messages = params.diagnostics.into_iter().map(|d| d.message).collect();
                    log.lock().unwrap().push((params.uri, messages));
                }
                if let Some(id) = request.id().cloned() {
                    let response =
                        tower_lsp::jsonrpc::Response::from_ok(id, serde_json::Value::Null);
                    let _ = responses.send(response).await;
                }
            }
        });
        let startup = Self {
            service,
            published,
            root,
        };
        // `initialized` sends to the client only after a served `initialize`.
        let request = tower_lsp::jsonrpc::Request::build("initialize")
            .id(1)
            .params(
                serde_json::to_value(InitializeParams {
                    workspace_folders: Some(vec![WorkspaceFolder {
                        uri: Url::from_file_path(startup.work()).unwrap(),
                        name: "work".into(),
                    }]),
                    initialization_options: Some(serde_json::json!({
                        "packages": { "watchLibraryPaths": false }
                    })),
                    ..Default::default()
                })
                .unwrap(),
            )
            .finish();
        let mut startup = startup;
        {
            use tower::ServiceExt;
            let response = startup
                .service
                .ready()
                .await
                .unwrap()
                .call(request)
                .await
                .unwrap();
            assert!(response.is_some_and(|response| response.is_ok()));
        }
        let mut state = startup.backend().state.write().await;
        state.cross_file_config.revalidation_debounce_ms = 0;
        // R is never started: every library here is built by the test.
        state.package_library_build_outcome_for_test = Some((startup.library(None), true));
        drop(state);
        startup
    }

    fn backend(&self) -> &Backend {
        self.service.inner()
    }

    fn work(&self) -> std::path::PathBuf {
        self.root.path().join("work")
    }

    fn uri(&self, name: &str) -> Url {
        Url::from_file_path(self.work().join(name)).unwrap()
    }

    /// A library with one installed package, `provider`.
    fn library(
        &self,
        r: Option<crate::r_subprocess::RSubprocess>,
    ) -> Arc<crate::package_library::PackageLibrary> {
        let lib = self.root.path().join("library");
        write(
            &lib,
            "provider/DESCRIPTION",
            "Package: provider\nVersion: 1.0\nBuilt: R 4.5.0; ; 2026-01-01; unix\n",
        );
        write(
            &lib,
            "provider/NAMESPACE",
            "export(provided_fn)\nexport(provided_value)\n",
        );
        let mut library = crate::package_library::PackageLibrary::with_subprocess(r);
        library.set_lib_paths(vec![lib]);
        library.set_base_exports(crate::package_db::embedded_base::load().0);
        Arc::new(library)
    }

    async fn open(&self, name: &str) -> Url {
        let uri = self.uri(name);
        let text = std::fs::read_to_string(self.work().join(name)).unwrap();
        self.backend()
            .did_open(DidOpenTextDocumentParams {
                text_document: TextDocumentItem {
                    uri: uri.clone(),
                    language_id: "r".into(),
                    version: 1,
                    text,
                },
            })
            .await;
        uri
    }

    async fn until(&self, what: &str, holds: impl Fn(&WorldState) -> bool) {
        tokio::time::timeout(BOUND, async {
            while !holds(&*self.backend().state.read().await) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting until {what}"));
    }

    fn published(&self, uri: &Url) -> Vec<BTreeSet<String>> {
        let published = self.published.lock().unwrap();
        let of_uri = published.iter().filter(|(of, _)| of == uri);
        of_uri.map(|(_, messages)| messages.clone()).collect()
    }

    /// Publish `uri` from the current state, whatever was published before.
    async fn publish_now(&self, uri: &Url) {
        let before = self.published(uri).len();
        {
            let state = self.backend().state.read().await;
            state.diagnostics_gate.mark_force_republish(uri);
        }
        self.backend().publish_diagnostics(uri).await;
        tokio::time::timeout(BOUND, async {
            while self.published(uri).len() == before {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the publish reaches the client");
    }

    /// Wait for the settled result of `uri` and check that no earlier publish
    /// contained anything else.
    async fn settles_on_only(&self, uri: &Url, expected: &str) {
        let expected = BTreeSet::from([expected.to_string()]);
        let _ = tokio::time::timeout(BOUND, async {
            while self.published(uri).last() != Some(&expected) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        let published = self.published(uri);
        assert_eq!(published.last(), Some(&expected), "all: {published:?}");
        for messages in &published {
            assert!(
                messages.is_subset(&expected),
                "a finding was published and withdrawn: {published:?}"
            );
        }
    }
}

const PACKAGE: &[(&str, &str)] = &[
    ("DESCRIPTION", "Package: demo\nVersion: 1.0\n"),
    ("NAMESPACE", "import(provider)\n"),
    ("R/a.R", PACKAGE_FILE),
];

/// The package seed lands while R is still answering, which is what a slow R
/// causes. The library is what knows the names behind `import(provider)`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn imports_are_not_reported_before_the_library_is_in() {
    let startup = Startup::new(PACKAGE).await;
    let library = {
        let state = startup.backend().state.read().await;
        state
            .package_init_pre_commit_test_pause
            .arm(Url::parse("raven-test://package-library-init").unwrap())
    };
    startup.backend().initialized(InitializedParams {}).await;
    let uri = startup.open("R/a.R").await;
    startup
        .until("the package seed is installed", |state| {
            state.workspace_scan_complete
                && !state
                    .package_state
                    .scope_contribution()
                    .full_imports
                    .is_empty()
        })
        .await;
    assert!(!startup.backend().state.read().await.package_library_ready);
    startup.publish_now(&uri).await;

    library.release();
    startup
        .settles_on_only(&uri, "zz_missing is not defined")
        .await;
}

/// The library lands first, which is what a fast R causes. Its commit
/// republishes the document before the seed has said what is imported.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn imports_are_not_reported_before_the_package_seed_is_in() {
    let startup = Startup::new(PACKAGE).await;
    let scan = {
        let state = startup.backend().state.read().await;
        state
            .workspace_scan_pre_commit_test_pause
            .arm(Url::parse(WORKSPACE_SCAN_PRE_COMMIT_PAUSE_URI).unwrap())
    };
    startup.backend().initialized(InitializedParams {}).await;
    let uri = startup.open("R/a.R").await;
    startup
        .until("the library is ready", |state| state.package_library_ready)
        .await;
    // The scan commit sets this before the seed is even computed.
    startup
        .backend()
        .state
        .write()
        .await
        .workspace_scan_complete = true;
    startup.publish_now(&uri).await;

    scan.release();
    startup
        .settles_on_only(&uri, "zz_missing is not defined")
        .await;
}

/// The scan reads a folder that is deleted before the scan is installed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_folder_deleted_during_the_startup_scan_is_not_indexed() {
    let startup = Startup::new(&[("main.R", "x <- 1\n"), ("utils/a.R", "a <- 1\n")]).await;
    let pause = {
        let state = startup.backend().state.read().await;
        state
            .workspace_scan_pre_commit_test_pause
            .arm(Url::parse(WORKSPACE_SCAN_PRE_COMMIT_PAUSE_URI).unwrap())
    };
    startup.backend().initialized(InitializedParams {}).await;
    tokio::time::timeout(BOUND, pause.wait_arrived())
        .await
        .expect("the scan reaches its commit");
    std::fs::remove_dir_all(startup.work().join("utils")).unwrap();
    let uris = vec![startup.uri("utils")];
    startup
        .backend()
        .handle_paths_changed(PathsChangedParams { uris })
        .await;
    pause.release();

    let (main, gone) = (startup.uri("main.R"), startup.uri("utils/a.R"));
    startup
        .until("the scan is in without the deleted folder", |state| {
            state.workspace_scan_complete
                && state.workspace_index.contains_artifacts(&main)
                && !state.workspace_index.contains_artifacts(&gone)
        })
        .await;
}

/// Some editors push settings right after startup. A setting that needs a new
/// scan supersedes the startup scan, which must not take the package seed with
/// it: without one, every import stays unknown for the whole session.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_settings_push_that_supersedes_the_scan_keeps_the_package_seed() {
    let startup = Startup::new(PACKAGE).await;
    let scan = {
        let state = startup.backend().state.read().await;
        state
            .workspace_scan_pre_commit_test_pause
            .arm(Url::parse(WORKSPACE_SCAN_PRE_COMMIT_PAUSE_URI).unwrap())
    };
    startup.backend().initialized(InitializedParams {}).await;
    tokio::time::timeout(BOUND, scan.wait_arrived())
        .await
        .expect("the startup scan is under way");
    startup
        .backend()
        .did_change_configuration(DidChangeConfigurationParams {
            settings: serde_json::json!({
                "packages": { "watchLibraryPaths": false },
                "crossFile": { "maxChainDepth": 19, "revalidationDebounceMs": 0 }
            }),
        })
        .await;
    let uri = startup.open("R/a.R").await;
    scan.release();
    startup
        .settles_on_only(&uri, "zz_missing is not defined")
        .await;
}

/// `R/sysdata.rda` names come from an R call that needs both the seed and the
/// library. When the seed is the last of the two, it has to start the call.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sysdata_names_load_when_the_library_is_in_first() {
    use std::os::unix::fs::PermissionsExt;

    let startup = Startup::new(&[
        ("DESCRIPTION", "Package: demo\nVersion: 1.0\n"),
        ("NAMESPACE", "import(provider)\n"),
        ("R/sysdata.rda", "names come from the fake R below"),
        ("R/a.R", "f <- function() internal_table\nzz_missing\n"),
    ])
    .await;
    let r = startup.root.path().join("R");
    std::fs::write(&r, "#!/bin/sh\necho internal_table\n").unwrap();
    std::fs::set_permissions(&r, std::fs::Permissions::from_mode(0o755)).unwrap();
    let r = crate::r_subprocess::RSubprocess::new_for_test(r);
    let scan = {
        let mut state = startup.backend().state.write().await;
        state.package_library_build_outcome_for_test = Some((startup.library(Some(r)), true));
        state
            .workspace_scan_pre_commit_test_pause
            .arm(Url::parse(WORKSPACE_SCAN_PRE_COMMIT_PAUSE_URI).unwrap())
    };
    startup.backend().initialized(InitializedParams {}).await;
    let uri = startup.open("R/a.R").await;
    startup
        .until("the library build is over", |state| {
            state.package_library_ready
                && !startup
                    .backend()
                    .startup_package_build_active
                    .load(Ordering::Acquire)
        })
        .await;

    scan.release();
    startup
        .settles_on_only(&uri, "zz_missing is not defined")
        .await;
}

/// With package support off no library ever comes, so nothing asks R for the
/// names in `R/sysdata.rda`, and findings must not wait for them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sysdata_names_are_not_awaited_with_package_support_off() {
    let startup = Startup::new(&[
        ("DESCRIPTION", "Package: demo\nVersion: 1.0\n"),
        ("R/sysdata.rda", "only R could name what is in here"),
        ("R/a.R", "zz_missing\n"),
    ])
    .await;
    let mut state = startup.backend().state.write().await;
    state.cross_file_config.packages_enabled = false;
    drop(state);
    startup.backend().initialized(InitializedParams {}).await;
    let uri = startup.open("R/a.R").await;
    startup
        .settles_on_only(&uri, "zz_missing is not defined")
        .await;
}

/// A library build that loses its commit races is rebuilt by the reconcile
/// coordinator after a backoff. The wait ends with that later commit, not with
/// the startup build task.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_library_that_keeps_losing_commit_races_still_ends_the_wait() {
    let startup = Startup::new(PACKAGE).await;
    let library = startup.root.path().join("library");
    {
        let mut state = startup.backend().state.write().await;
        // Every retry builds a library again, here without R.
        state.package_library_build_outcome_for_test = None;
        state.cross_file_config.packages_r_path = Some("/definitely/missing/R".into());
        state.cross_file_config.packages_additional_library_paths = vec![library];
        // More than one whole build can spend, so the coordinator backs off.
        state.library_routing_test_reject_remaining = 12;
    }
    startup.backend().initialized(InitializedParams {}).await;
    let uri = startup.open("R/a.R").await;
    startup
        .settles_on_only(&uri, "zz_missing is not defined")
        .await;
    let state = startup.backend().state.read().await;
    assert_eq!(state.library_routing_test_reject_remaining, 0);
    assert!(state.library_routing_test_commit_attempts > 12);
}

/// Tests that need the withholding itself, not just its effect.
mod withholding {
    use super::*;

    /// A started server that has scanned `files` but still awaits everything,
    /// with no task running that would finish it.
    async fn waiting(files: &[(&str, &str)]) -> Startup {
        let startup = Startup::new(files).await;
        // Keeps `did_open` from building a library on demand.
        startup
            .backend()
            .startup_package_build_active
            .store(true, Ordering::Release);
        let mut state = startup.backend().state.write().await;
        state.workspace_scan_complete = true;
        state.startup_package_data.begin(true, true);
        drop(state);
        startup
    }

    async fn diagnostics(startup: &Startup, uri: &Url) -> Vec<Diagnostic> {
        let state = startup.backend().state.read().await;
        let snapshot = handlers::DiagnosticsSnapshot::build(&state, uri).unwrap();
        handlers::diagnostics_from_snapshot(&snapshot, uri, &handlers::DiagCancelToken::never())
            .unwrap()
    }

    async fn check(startup: &Startup, uri: &Url) -> BTreeSet<String> {
        let diagnostics = diagnostics(startup, uri).await;
        diagnostics.into_iter().map(|d| d.message).collect()
    }

    async fn check_lines(startup: &Startup, uri: &Url) -> Vec<u32> {
        let diagnostics = diagnostics(startup, uri).await;
        let mut lines: Vec<_> = diagnostics.iter().map(|d| d.range.start.line).collect();
        lines.sort_unstable();
        lines
    }

    async fn finish(startup: &Startup, load: StartupLoad) {
        let mut state = startup.backend().state.write().await;
        state.finish_startup_load(load);
    }

    /// R answers late or never, but nothing in this file depends on it: the
    /// embedded base table knows `pi` and `mtcars`.
    #[tokio::test]
    async fn a_file_without_packages_is_checked_before_r_answers() {
        let startup = waiting(&[
            ("base.R", "pi\nhead(mtcars)\nzz_missing\n"),
            (
                "attaches.R",
                "library(provider)\nprovided_value\nzz_missing\n",
            ),
            ("qualified.R", "provider::provided_fn(zz_missing)\n"),
            ("hub.R", "source(\"attaches.R\")\nprovided_value\n"),
        ])
        .await;
        finish(&startup, StartupLoad::PackageInputs).await;
        let base = startup.open("base.R").await;
        assert_eq!(
            check(&startup, &base).await,
            BTreeSet::from(["zz_missing is not defined".to_string()])
        );
        for name in ["attaches.R", "qualified.R", "hub.R"] {
            let uri = startup.open(name).await;
            assert_eq!(check(&startup, &uri).await, BTreeSet::new(), "{name}");
        }
    }

    #[tokio::test]
    async fn other_findings_do_not_wait() {
        let startup = waiting(&[(
            "R/a.R",
            "source(\"no_such_file.R\")\nzz_missing\nf <- function( {\n",
        )])
        .await;
        let uri = startup.open("R/a.R").await;
        startup.publish_now(&uri).await;
        let published = startup.published(&uri).pop().unwrap();
        assert!(
            published.iter().any(|m| m.contains("no_such_file.R")),
            "{published:?}"
        );
        assert!(
            published.iter().any(|m| m.starts_with("Unclosed")),
            "{published:?}"
        );
        assert!(!published.iter().any(|m| m.contains("zz_missing")));
    }

    /// A withheld check says nothing about the comments that expect its
    /// findings, nor about those that expect a finding from the library.
    #[tokio::test]
    async fn a_withheld_check_does_not_make_its_suppressions_look_unused() {
        let startup = waiting(&[(
            "a.R",
            "library(provider) # raven: expect[package-not-installed]\n\
             zz_missing # raven: expect[undefined-variable]\n\
             1 # raven: expect[undefined-variable]\n",
        )])
        .await;
        let uri = startup.open("a.R").await;
        assert_eq!(check_lines(&startup, &uri).await, Vec::<u32>::new());

        finish(&startup, StartupLoad::PackageInputs).await;
        finish(&startup, StartupLoad::Library).await;
        assert_eq!(
            check_lines(&startup, &uri).await,
            [0, 2],
            "once the check runs, the two comments that match nothing are reported"
        );
    }

    /// A check that ran while withheld can finish after the release. If its
    /// empty result were published, it would also use up the republish marker,
    /// and the findings would be missing until the next edit.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_result_withheld_before_the_release_is_not_published_after_it() {
        let startup = waiting(&[("a.R", "zz_missing\n")]).await;
        let uri = startup.uri("a.R");
        let worker = {
            let state = startup.backend().state.read().await;
            state.diagnostics_test_pause.arm(uri.clone())
        };
        startup.open("a.R").await;
        tokio::time::timeout(BOUND, worker.wait_arrived())
            .await
            .expect("the withheld check has run");
        for load in [StartupLoad::PackageInputs, StartupLoad::Library] {
            finish(&startup, load).await;
        }
        worker.release();
        startup
            .settles_on_only(&uri, "zz_missing is not defined")
            .await;
        assert_eq!(startup.published(&uri).len(), 1, "the empty result is gone");
    }

    /// The recheck reaches every withheld document, however few a commit may
    /// republish, and runs even if no load ever finishes.
    #[tokio::test(start_paused = true)]
    async fn every_withheld_document_is_rechecked_when_nothing_ever_loads() {
        let names = ["a.R", "b.R", "c.R"];
        let startup = waiting(&names.map(|name| (name, "zz_missing\n"))).await;
        {
            let mut state = startup.backend().state.write().await;
            state.cross_file_config.max_revalidations_per_trigger = 1;
        }
        let (scan_task, scan_task_ended) = tokio::sync::oneshot::channel();
        let recheck = tokio::spawn(recheck_documents_as_startup_loads(
            PackageSeedTaskHandles::from_backend(startup.backend()),
            scan_task_ended,
        ));
        for name in names {
            startup.open(name).await;
        }

        // A scan can take longer than the limit; the wait starts at its end.
        tokio::time::sleep(STARTUP_LOAD_WAIT_LIMIT * 3).await;
        assert!(!recheck.is_finished());
        let ended = tokio::time::Instant::now();
        drop(scan_task);
        recheck.await.unwrap();
        assert!(ended.elapsed() >= STARTUP_LOAD_WAIT_LIMIT);
        assert!(ended.elapsed() < STARTUP_LOAD_WAIT_LIMIT + Duration::from_secs(1));
        for name in names {
            startup
                .settles_on_only(&startup.uri(name), "zz_missing is not defined")
                .await;
        }
    }

    /// A configuration change can supersede the startup scan and install the
    /// package seed itself.
    #[tokio::test(start_paused = true)]
    async fn a_seed_installed_by_another_owner_ends_the_wait() {
        let startup = waiting(&[("a.R", "zz_missing\n")]).await;
        finish(&startup, StartupLoad::Library).await;
        let (scan_task, scan_task_ended) = tokio::sync::oneshot::channel();
        drop(scan_task);
        let recheck = tokio::spawn(recheck_documents_as_startup_loads(
            PackageSeedTaskHandles::from_backend(startup.backend()),
            scan_task_ended,
        ));
        let uri = startup.open("a.R").await;
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert!(!recheck.is_finished());

        let installed = tokio::time::Instant::now();
        startup
            .backend()
            .state
            .write()
            .await
            .record_package_seed_installed();
        recheck.await.unwrap();
        assert!(installed.elapsed() < Duration::from_secs(1));
        startup
            .settles_on_only(&uri, "zz_missing is not defined")
            .await;
    }

    /// An R that never answers ends the library wait at the routing deadline.
    #[tokio::test(start_paused = true)]
    async fn an_unresponsive_r_stops_the_library_wait_after_its_deadline() {
        let startup = waiting(&[("a.R", "library(provider)\nzz_missing\n")]).await;
        finish(&startup, StartupLoad::PackageInputs).await;
        let _never_released = {
            let state = startup.backend().state.read().await;
            state
                .package_init_pre_commit_test_pause
                .arm(Url::parse("raven-test://package-library-init").unwrap())
        };
        let (_scan_task, scan_task_ended) = tokio::sync::oneshot::channel();
        tokio::spawn(recheck_documents_as_startup_loads(
            PackageSeedTaskHandles::from_backend(startup.backend()),
            scan_task_ended,
        ));
        let uri = startup.open("a.R").await;
        let started = tokio::time::Instant::now();
        startup
            .backend()
            .clone()
            .run_startup_package_library_build()
            .await;
        assert!(started.elapsed() < Duration::from_secs(31));
        assert!(!startup.backend().state.read().await.package_library_ready);
        startup
            .settles_on_only(&uri, "zz_missing is not defined")
            .await;
    }
}
