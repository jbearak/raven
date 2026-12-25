//! The real handlers behind [`crate::message_queue`]: a backlog must leave the
//! same state, answers and diagnostics as handling one message at a time.

use super::*;
use crate::message_queue::MessageQueue;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Mutex as StdMutex;
use std::time::Duration;

type Published = Arc<StdMutex<BTreeMap<String, Vec<Vec<String>>>>>;

/// A started server, and the diagnostics it publishes: per file, the messages of
/// each publication in order.
async fn server(root: &Path) -> (LspService<Backend>, Backend, Published) {
    let (mut service, socket) = LspService::new(Backend::new);
    let published = Published::default();
    let sink = Arc::clone(&published);
    let (mut requests, mut responses) = socket.split();
    tokio::spawn(async move {
        while let Some(request) = requests.next().await {
            if let Some(id) = request.id().cloned() {
                let _ = responses
                    .send(JsonRpcResponse::from_ok(id, Value::Null))
                    .await;
            } else if request.method() == "textDocument/publishDiagnostics" {
                let params = request.params().unwrap();
                let mut messages: Vec<_> = params["diagnostics"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|d| format!("{} {}", d["range"]["start"], d["message"]))
                    .collect();
                messages.sort();
                let uri = params["uri"].as_str().unwrap().to_string();
                sink.lock().unwrap().entry(uri).or_default().push(messages);
            }
        }
    });
    let root = Url::from_file_path(root).unwrap();
    let initialize = JsonRpcRequest::build("initialize")
        .params(json!({
            "capabilities": {},
            "workspaceFolders": [{"uri": root, "name": "w"}],
            "initializationOptions": {
                "crossFile": {"indexWorkspace": false},
                "packages": {"enabled": true, "watchLibraryPaths": false},
            },
        }))
        .id(0)
        .finish();
    assert!(service.call(initialize).await.unwrap().unwrap().is_ok());
    let backend = service.inner().clone();
    // Undefined names are reported only once these are ready.
    {
        let library = crate::package_library::PackageLibrary::new_empty();
        let mut state = backend.state.write().await;
        state.package_library_build_outcome_for_test = Some((Arc::new(library), true));
        state.workspace_scan_complete = true;
    }
    (service, backend, published)
}

struct Script {
    messages: Vec<JsonRpcRequest>,
    next_id: i64,
}

impl Script {
    fn notify(&mut self, method: &'static str, params: Value) {
        self.messages
            .push(JsonRpcRequest::build(method).params(params).finish());
    }

    fn open(&mut self, uri: &Url, text: &str) {
        let document = json!({"uri": uri, "languageId": "r", "version": 1, "text": text});
        self.notify("textDocument/didOpen", json!({ "textDocument": document }));
    }

    /// Append `text` to line `line`, which has `width` UTF-16 units.
    fn append(&mut self, uri: &Url, version: i32, (line, width): (u32, u32), text: &str) {
        let at = json!({"line": line, "character": width});
        let changes = json!([{"range": {"start": at, "end": at}, "text": text}]);
        self.notify(
            "textDocument/didChange",
            json!({"textDocument": {"uri": uri, "version": version}, "contentChanges": changes}),
        );
    }

    fn symbols(&mut self, uri: &Url) -> i64 {
        self.next_id += 1;
        let request = JsonRpcRequest::build("textDocument/documentSymbol")
            .params(json!({"textDocument": {"uri": uri}}))
            .id(self.next_id)
            .finish();
        self.messages.push(request);
        self.next_id
    }
}

/// Wait until no diagnostics are scheduled or running.
async fn settle(name: &str, backend: &Backend, uris: &[Url]) {
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    let mut quiet = 0;
    while quiet < 5 {
        let state = backend.state.read().await;
        let revalidation = &state.cross_file_revalidation;
        let scheduled = uris
            .iter()
            .any(|uri| revalidation.has_pending_for_test(uri));
        let working = scheduled || !backend.routing_tasks.tracker.is_empty();
        drop(state);
        quiet = if working { 0 } else { quiet + 1 };
        assert!(
            std::time::Instant::now() < deadline,
            "{name}: still working"
        );
        tokio::time::sleep(Duration::from_millis(60)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn a_backlog_ends_like_one_message_at_a_time() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let uri = |name: &str| Url::from_file_path(root.join(name)).unwrap();
    std::fs::write(root.join("helper.R"), "one <- 1\r\n").unwrap();
    std::fs::write(root.join("main.R"), "source(\"helper.R\")\n").unwrap();
    let (main, helper, other) = (uri("main.R"), uri("helper.R"), uri("other.R"));

    let mut script = Script {
        messages: Vec::new(),
        next_id: 0,
    };
    script.open(&main, "source(\"helper.R\")\nprint(one + three)\n");
    script.open(&helper, "one <- 1\r\n");
    script.open(&other, "x <- '🎉'\n");
    // Typing in main.R, with a live request and two cancelled ones on the way.
    let mut version = 1;
    let mut live = Vec::new();
    let mut cancelled = Vec::new();
    for i in 0..12 {
        version += 1;
        script.append(
            &main,
            version,
            (2 + i, 0),
            &format!("typed_{i} <- 'é🎉'\r\n"),
        );
        match i {
            4 => live.push(script.symbols(&main)),
            2 | 7 => cancelled.push(script.symbols(&main)),
            _ => {}
        }
    }
    // helper.R gains `three`, one key at a time, which main.R depends on.
    for (i, (column, key)) in [(0, "three"), (5, " <-"), (8, " 3"), (10, "\r\n")]
        .into_iter()
        .enumerate()
    {
        script.append(&helper, 2 + i as i32, (1, column), key);
    }
    // main.R is closed and reopened at a version it has already had, and edited.
    script.notify(
        "textDocument/didClose",
        json!({"textDocument": {"uri": main}}),
    );
    script.append(&main, version + 1, (0, 0), "lost: the file is closed");
    script.open(&main, "source(\"helper.R\")\nprint(one + three)\n");
    for i in 0..6 {
        script.append(&main, 2 + i, (2, 5 * i as u32), &format!("u{i} ; "));
    }
    live.push(script.symbols(&main));
    // other.R is closed right behind its own edits.
    script.append(&other, 2, (0, 9), " ; undefined_name");
    script.append(&other, 3, (0, 26), "_2");
    script.notify(
        "textDocument/didClose",
        json!({"textDocument": {"uri": other}}),
    );
    let uris = [main.clone(), helper.clone(), other.clone()];

    let (mut strict, strict_backend, strict_published) = server(&root).await;
    let mut strict_answers = BTreeMap::new();
    for message in script.messages.clone() {
        let id = message.id().map(|id| id.to_string());
        let answer = strict.call(message).await.unwrap();
        if let Some(id) = id {
            strict_answers.insert(id, answer);
        }
    }
    settle("strict", &strict_backend, &uris).await;

    let (queued, queued_backend, queued_published) = server(&root).await;
    let queue = MessageQueue::new(usize::MAX);
    let mut service = queue.service();
    // Everything arrives before the first handler starts: the longest backlog.
    let mut answers = Vec::new();
    for message in script.messages.clone() {
        let id = message.id().map(|id| id.to_string());
        let answer = service.call(message);
        if let Some(id) = id {
            answers.push((id, answer));
        }
    }
    for id in &cancelled {
        let cancel = JsonRpcRequest::build("$/cancelRequest").params(json!({ "id": id }));
        let _ = service.call(cancel.finish()).await;
    }
    let handlers = tokio::spawn(queue.run(queued));
    for (id, answer) in answers {
        let answer = answer.await.unwrap();
        if cancelled
            .iter()
            .any(|cancelled| cancelled.to_string() == id)
        {
            let answer = answer.unwrap();
            assert_eq!(answer.error().unwrap(), &JsonRpcError::request_cancelled());
        } else {
            assert!(answer.as_ref().unwrap().is_ok());
            assert_eq!(answer, strict_answers[&id], "request {id}");
        }
    }
    assert_eq!(live.len() + cancelled.len(), strict_answers.len());
    // A request behind everything else: when it is answered, the backlog is done.
    let last = JsonRpcRequest::build("textDocument/documentSymbol")
        .params(json!({"textDocument": {"uri": main}}))
        .id("last");
    assert!(service.call(last.finish()).await.unwrap().unwrap().is_ok());
    settle("queued", &queued_backend, &uris).await;

    let strict_state = strict_backend.state.read().await;
    let queued_state = queued_backend.state.read().await;
    for uri in &uris {
        let view = |state: &WorldState| {
            let document = state.documents.get(uri)?;
            Some((document.text(), document.version, document.revision))
        };
        assert_eq!(view(&queued_state), view(&strict_state), "{uri}");
        for state in [&strict_state, &queued_state] {
            let gate = &state.diagnostics_gate;
            match view(state) {
                // Something is published, and nothing older can follow it.
                Some((_, version, _)) => {
                    let version = version.unwrap();
                    assert!(gate.current_epoch(uri).is_some());
                    assert!(!gate.can_publish(uri, version - 1), "{uri}");
                    assert!(gate.can_publish(uri, version + 1));
                }
                None => assert!(gate.current_epoch(uri).is_none(), "{uri}: closed"),
            }
        }
        // An edit marks its dependents for a forced publication, and the next edit
        // can cancel the pass that would have consumed the mark. Versions that were
        // merged away must not add any.
        let owed = |state: &WorldState| state.diagnostics_gate.force_republish_count_for_test(uri);
        assert!(owed(&queued_state) <= owed(&strict_state), "{uri}");
    }
    let last = |published: &Published| -> BTreeMap<String, Vec<String>> {
        let published = published.lock().unwrap();
        published
            .iter()
            .map(|(uri, all)| (uri.clone(), all.last().unwrap().clone()))
            .collect()
    };
    let (strict_last, queued_last) = (last(&strict_published), last(&queued_published));
    assert!(strict_last[main.as_str()].iter().any(|m| m.contains("u5")));
    assert!(
        !strict_last[main.as_str()]
            .iter()
            .any(|m| m.contains("three"))
    );
    for uri in [&main, &helper] {
        let uri = uri.as_str();
        assert_eq!(queued_last[uri], strict_last[uri], "{uri}");
    }
    // A closed file ends with its problems cleared, if it ever had any.
    for last in [strict_last, queued_last] {
        assert!(last.get(other.as_str()).is_none_or(Vec::is_empty));
    }
    drop(service);
    handlers.await.unwrap();
}
