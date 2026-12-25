//! Tests for the message queue. The reference for every ordering property is the
//! same tower-lsp service fed the same messages strictly one at a time.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use proptest::prelude::*;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::task::JoinHandle;
use tower_lsp::lsp_types::*;
use tower_lsp::{Client, LanguageServer, LspService, jsonrpc};

use super::*;
use crate::state::Document;

const CANCELLED: i64 = -32800;

/// A language server that only keeps text, and answers a hover with it.
#[derive(Clone)]
struct TextServer {
    client: Client,
    shared: Arc<TextServerState>,
}

struct TextServerState {
    documents: Mutex<BTreeMap<Url, Document>>,
    /// Every handler that ran, in order.
    log: Mutex<Vec<String>>,
    /// Each handler takes one permit before it does anything.
    gate: Semaphore,
    running: AtomicUsize,
}

impl TextServer {
    fn service(permits: usize) -> (LspService<Self>, ClientSocket, Arc<TextServerState>) {
        let shared = Arc::new(TextServerState {
            documents: Mutex::default(),
            log: Mutex::default(),
            gate: Semaphore::new(permits),
            running: AtomicUsize::new(0),
        });
        let state = Arc::clone(&shared);
        let (service, socket) = LspService::new(|client| Self { client, shared });
        (service, socket, state)
    }

    async fn handle<T>(
        &self,
        entry: String,
        act: impl FnOnce(&mut BTreeMap<Url, Document>) -> T,
    ) -> T {
        assert_eq!(
            self.shared.running.fetch_add(1, Ordering::SeqCst),
            0,
            "two handlers ran at once"
        );
        self.shared.log.lock().unwrap().push(entry);
        self.shared.gate.acquire().await.unwrap().forget();
        tokio::task::yield_now().await;
        let result = act(&mut self.shared.documents.lock().unwrap());
        self.shared.running.fetch_sub(1, Ordering::SeqCst);
        result
    }
}

impl TextServerState {
    fn log(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }

    /// Text, version, and revision of every open document.
    fn documents(&self) -> Vec<(String, String, Option<i32>, u64)> {
        let documents = self.documents.lock().unwrap();
        documents
            .iter()
            .map(|(uri, doc)| (uri.to_string(), doc.text(), doc.version, doc.revision))
            .collect()
    }
}

#[tower_lsp::async_trait]
impl LanguageServer for TextServer {
    async fn initialize(&self, _: InitializeParams) -> jsonrpc::Result<InitializeResult> {
        Ok(InitializeResult::default())
    }

    async fn shutdown(&self) -> jsonrpc::Result<()> {
        self.handle("shutdown".into(), |_| ()).await;
        Ok(())
    }

    async fn did_open(&self, params: DidOpenTextDocumentParams) {
        let TextDocumentItem {
            uri, version, text, ..
        } = params.text_document;
        self.handle(format!("open {uri}"), |documents| {
            let document = Document::new_with_uri(&text, Some(version), &uri);
            documents.insert(uri, document);
        })
        .await;
    }

    async fn did_change(&self, params: DidChangeTextDocumentParams) {
        let VersionedTextDocumentIdentifier { uri, version } = params.text_document;
        self.handle(format!("change {uri}"), |documents| {
            if let Some(document) = documents.get_mut(&uri) {
                document.version = Some(version);
                document.apply_changes(params.content_changes);
            }
        })
        .await;
    }

    async fn did_save(&self, params: DidSaveTextDocumentParams) {
        self.handle(format!("save {}", params.text_document.uri), |_| ())
            .await;
    }

    async fn did_close(&self, params: DidCloseTextDocumentParams) {
        let uri = params.text_document.uri;
        self.handle(format!("close {uri}"), |documents| documents.remove(&uri))
            .await;
    }

    async fn hover(&self, params: HoverParams) -> jsonrpc::Result<Option<Hover>> {
        let uri = params.text_document_position_params.text_document.uri;
        let id = CURRENT_LSP_REQUEST_ID
            .try_with(|id| id.to_string())
            .unwrap_or_default();
        let view = self
            .handle(format!("hover {id}"), |documents| {
                documents
                    .get(&uri)
                    .map(|doc| format!("{:?} {}", doc.version, doc.text()))
            })
            .await;
        Ok(view.map(|view| Hover {
            contents: HoverContents::Scalar(MarkedString::String(view)),
            range: None,
        }))
    }

    /// Asks the client something and waits for the answer.
    async fn did_change_configuration(&self, _: DidChangeConfigurationParams) {
        self.shared.log.lock().unwrap().push("configuration".into());
        let answer = self
            .client
            .configuration(vec![ConfigurationItem::default()])
            .await;
        self.shared
            .log
            .lock()
            .unwrap()
            .push(format!("answered {}", answer.is_ok()));
    }

    async fn did_change_watched_files(&self, _: DidChangeWatchedFilesParams) {
        panic!("handler panic");
    }
}

fn notification(method: &'static str, params: Value) -> Request {
    Request::build(method).params(params).finish()
}

fn hover(id: impl Into<Id>, uri: &str) -> Request {
    Request::build("textDocument/hover")
        .params(json!({"textDocument": {"uri": uri}, "position": {"line": 0, "character": 0}}))
        .id(id)
        .finish()
}

fn open(uri: &str, version: i32, text: &str) -> Request {
    let document = json!({"uri": uri, "languageId": "r", "version": version, "text": text});
    notification("textDocument/didOpen", json!({ "textDocument": document }))
}

fn change(uri: &str, version: i32, changes: Value) -> Request {
    let document = json!({"uri": uri, "version": version});
    notification(
        "textDocument/didChange",
        json!({"textDocument": document, "contentChanges": changes}),
    )
}

/// Insert `text` at the start of the document.
fn prepend(uri: &str, version: i32, text: &str) -> Request {
    let start = json!({"line": 0, "character": 0});
    change(
        uri,
        version,
        json!([{"range": {"start": start, "end": start}, "text": text}]),
    )
}

fn cancel(id: Value) -> Request {
    notification("$/cancelRequest", json!({ "id": id }))
}

fn initialize() -> Request {
    Request::build("initialize")
        .params(json!({"capabilities": {}}))
        .id("init")
        .finish()
}

type Answer = JoinHandle<Option<Response>>;

/// The queue in front of a [`TextServer`], with a client that reads every reply.
struct Session {
    service: QueueService,
    queue: MessageQueue,
    handlers: JoinHandle<()>,
    state: Arc<TextServerState>,
    _socket: ClientSocket,
}

impl Session {
    async fn start(held_bytes_limit: usize) -> Self {
        let (inner, socket, state) = TextServer::service(0);
        let queue = MessageQueue::new(held_bytes_limit);
        let mut session = Self {
            service: queue.service(),
            handlers: tokio::spawn(queue.clone().run(inner)),
            queue,
            state,
            _socket: socket,
        };
        let answer = session.send(initialize());
        assert!(reply(answer).await.is_ok());
        session
    }

    fn send(&mut self, request: Request) -> Answer {
        let answer = self.service.call(request);
        tokio::spawn(async { answer.await.unwrap() })
    }

    /// Let `handlers` more handlers finish.
    async fn release(&self, handlers: usize) {
        self.state.gate.add_permits(handlers);
        settle().await;
    }

    async fn finish(&self) {
        self.release(Semaphore::MAX_PERMITS / 2).await;
        while !self.queue.0.messages.lock().unwrap().is_empty()
            || self.state.running.load(Ordering::SeqCst) != 0
        {
            assert!(!self.handlers.is_finished(), "a handler panicked");
            settle().await;
        }
    }
}

/// Let every other task on this single-threaded runtime run until it waits.
async fn settle() {
    for _ in 0..12 {
        tokio::task::yield_now().await;
    }
}

async fn reply(answer: Answer) -> Response {
    tokio::time::timeout(Duration::from_secs(20), answer)
        .await
        .expect("the request was answered")
        .unwrap()
        .expect("the request has a reply")
}

fn error_code(response: &Response) -> Option<i64> {
    response.error().map(|error| error.code.code())
}

fn hovered(response: &Response) -> String {
    response.result().expect("a result")["contents"]
        .as_str()
        .unwrap()
        .to_string()
}

const A: &str = "file:///w/a.R";
const B: &str = "file:///w/b.Rmd";

#[tokio::test]
async fn edits_behind_a_running_edit_become_one_pass() {
    let mut session = Session::start(HELD_BYTES_LIMIT).await;
    session.send(open(A, 1, "\n"));
    session.release(1).await;
    for version in 2..22 {
        session.send(prepend(A, version, &format!("{version} ")));
        settle().await;
    }
    session.finish().await;

    let edits = session
        .state
        .log()
        .iter()
        .filter(|e| e.starts_with("change"))
        .count();
    assert_eq!(edits, 2, "the first edit, then the other 19 in one pass");
    let expected: String = (2..22).rev().map(|v| format!("{v} ")).collect::<String>() + "\n";
    let revisions = 20;
    assert_eq!(
        session.state.documents(),
        [(A.to_string(), expected, Some(21), revisions)]
    );
}

#[tokio::test]
async fn a_live_request_keeps_its_place_and_a_cancelled_one_does_not_split_edits() {
    let mut session = Session::start(HELD_BYTES_LIMIT).await;
    session.send(open(A, 1, "."));
    settle().await; // now running, held at the gate
    session.send(prepend(A, 2, "a"));
    session.send(prepend(A, 3, "b"));
    let live = session.send(hover(1, A));
    session.send(prepend(A, 4, "c"));
    let dropped = session.send(hover("two", A));
    session.send(prepend(A, 5, "d"));
    session.send(cancel(json!("two")));

    // Answered at once, although the first message has not finished.
    let dropped = reply(dropped).await;
    assert_eq!(error_code(&dropped), Some(CANCELLED));
    assert_eq!(dropped.id(), &Id::from("two"));

    session.finish().await;
    assert_eq!(hovered(&reply(live).await), "Some(3) ba.");
    assert_eq!(session.state.documents()[0].1, "dcba.");
    let expected = ["open", "change", "hover 1", "change"];
    let log = session.state.log();
    assert_eq!(log.len(), expected.len(), "{log:?}");
    assert!(
        log.iter()
            .zip(expected)
            .all(|(entry, start)| entry.starts_with(start))
    );
}

#[tokio::test]
async fn other_messages_and_documents_split_edits() {
    let mut session = Session::start(HELD_BYTES_LIMIT).await;
    let save = notification("textDocument/didSave", json!({"textDocument": {"uri": A}}));
    let close = notification("textDocument/didClose", json!({"textDocument": {"uri": A}}));
    for message in [
        open(A, 1, "."),
        open(B, 1, "."),
        prepend(A, 2, "a"),
        prepend(B, 2, "b"),
        prepend(A, 3, "c"),
        save,
        prepend(A, 4, "d"),
        close,
        prepend(A, 5, "lost, as the document is closed"),
        open(A, 1, "new "),
        prepend(A, 2, "e"),
    ] {
        session.send(message);
    }
    session.finish().await;
    assert_eq!(session.state.log().len(), 11, "nothing merged");
    let texts: Vec<_> = session
        .state
        .documents()
        .into_iter()
        .map(|d| (d.1, d.2))
        .collect();
    assert_eq!(
        texts,
        [("enew ".to_string(), Some(2)), ("b.".to_string(), Some(2))]
    );
}

/// tower-lsp rejects a notification whose params do not parse. Merging one into
/// a good edit would make it reject both.
#[tokio::test]
async fn malformed_edits_do_not_take_good_ones_with_them() {
    let mut session = Session::start(HELD_BYTES_LIMIT).await;
    session.send(open(A, 1, "."));
    settle().await;
    let no_version = notification(
        "textDocument/didChange",
        json!({"textDocument": {"uri": A}, "contentChanges": [{"text": "bad"}]}),
    );
    let bad_changes = [json!("bad"), json!([{"text": 7}]), Value::Null];
    let mut version = 1;
    let mut good = |session: &mut Session, text: &str| {
        version += 1;
        session.send(prepend(A, version, text));
    };
    good(&mut session, "a");
    session.send(no_version);
    good(&mut session, "b");
    for changes in bad_changes {
        session.send(change(A, 99, changes));
        good(&mut session, "c");
    }
    // An edit sent as a request is an invalid request, not an edit.
    let (method, _, params) = prepend(A, 98, "bad").into_parts();
    let as_request = Request::build(method)
        .params(params.unwrap())
        .id(5)
        .finish();
    let as_request = session.send(as_request);
    good(&mut session, "d");
    session.finish().await;

    assert_eq!(error_code(&reply(as_request).await), Some(-32600));
    let (_, text, version_seen, _) = session.state.documents().remove(0);
    assert_eq!((text.as_str(), version_seen), ("dcccba.", Some(version)));
}

#[tokio::test]
async fn cancels_reach_only_requests_that_have_not_started() {
    let mut session = Session::start(HELD_BYTES_LIMIT).await;
    session.send(open(A, 1, "text"));
    session.release(1).await;

    let running = session.send(hover(1, A));
    settle().await;
    let same_id = [session.send(hover(1, A)), session.send(hover(1, A))];
    let number = session.send(hover(5, A));
    let string = session.send(hover("5", A));
    let large = session.send(hover(i64::from(i32::MAX) + 7, A));
    for id in [
        json!(1),
        json!(1),
        json!("5"),
        json!("unknown"),
        json!(404),
        json!(null),
    ] {
        session.send(cancel(id));
    }
    session.send(cancel(json!(i64::from(i32::MAX) + 7)));
    session.send(cancel(json!({"not": "an id"})));
    session.send(notification("$/cancelRequest", json!([])));
    session.send(Request::build("$/cancelRequest").finish());

    // Both queued requests that reuse the id are answered, once each.
    for answer in same_id.into_iter().chain([string, large]) {
        assert_eq!(error_code(&reply(answer).await), Some(CANCELLED));
    }
    session.finish().await;
    for answer in [running, number] {
        assert_eq!(hovered(&reply(answer).await), "Some(1) text");
    }
    // A cancel for a finished request, then the same id again.
    session.send(cancel(json!(5)));
    let again = session.send(hover(5, A));
    session.finish().await;
    assert_eq!(hovered(&reply(again).await), "Some(1) text");
}

/// tower-lsp changes its state when `shutdown` is called, so calling it before
/// its turn would reject the work queued ahead of it.
#[tokio::test]
async fn shutdown_waits_its_turn_and_cannot_be_cancelled() {
    let mut session = Session::start(HELD_BYTES_LIMIT).await;
    session.send(open(A, 1, "."));
    settle().await;
    session.send(prepend(A, 2, "a"));
    let before = session.send(hover(1, A));
    let shutdown = session.send(Request::build("shutdown").id(2).finish());
    session.send(cancel(json!(2)));
    let after = session.send(hover(3, A));
    session.finish().await;
    assert_eq!(hovered(&reply(before).await), "Some(2) a.");
    assert!(reply(shutdown).await.is_ok());
    assert_eq!(error_code(&reply(after).await), Some(-32600));
}

#[tokio::test]
async fn closing_the_queue_answers_requests_and_stops_the_handlers() {
    let exit = || Request::build("exit").finish();
    for how in ["exit", "end of input", "read error", "service dropped"] {
        let mut session = Session::start(HELD_BYTES_LIMIT).await;
        let running = session.send(hover(1, A));
        settle().await;
        let queued = session.send(hover(2, A));
        for version in 2..200 {
            session.send(prepend(A, version, "x"));
        }
        let mut byte = [0; 1];
        let Session {
            mut service,
            queue,
            handlers,
            state,
            ..
        } = session;
        match how {
            "exit" => {
                assert_eq!(service.call(exit()).await, Ok(None));
                // tower-lsp's loop now sees the end of input, not another read.
                let (_client, server) = tokio::io::duplex(16);
                assert_eq!(queue.input(server).read(&mut byte).await.unwrap(), 0);
                let late = service.call(hover(3, A)).await.unwrap().unwrap();
                assert_eq!(error_code(&late), Some(-32600));
            }
            "end of input" => {
                assert_eq!(
                    queue
                        .input(tokio::io::empty())
                        .read(&mut byte)
                        .await
                        .unwrap(),
                    0
                );
            }
            "read error" => {
                assert!(queue.input(BrokenInput).read(&mut byte).await.is_err());
            }
            _ => drop(service),
        }
        // The running handler never got its permit; it is dropped as it waits.
        tokio::time::timeout(Duration::from_secs(20), handlers)
            .await
            .expect(how)
            .unwrap();
        for answer in [running, queued] {
            assert_eq!(error_code(&reply(answer).await), Some(CANCELLED), "{how}");
        }
        assert_eq!(state.log(), ["hover 1"], "{how}: queued edits did not run");
        assert_eq!(queue.0.held.state.lock().unwrap().bytes, 0, "{how}");
    }
}

#[tokio::test]
async fn the_reader_waits_at_the_byte_limit() {
    let limit = 100_000;
    let message = "x".repeat(10_000);
    let mut session = Session::start(limit).await;
    let held = |session: &Session| session.queue.0.held.state.lock().unwrap().bytes;
    session.send(open(A, 1, "."));
    settle().await;

    let ready = |session: &mut Session| {
        let mut cx = Context::from_waker(Waker::noop());
        session.service.poll_ready(&mut cx).is_ready()
    };
    let mut version = 1;
    let mut answers = Vec::new();
    while ready(&mut session) {
        version += 1;
        session.send(prepend(A, version, &message));
        answers.push(session.send(hover(i64::from(version), A)));
        assert!(version < 100, "the flood was never stopped");
    }
    assert!(held(&session) < limit + 2 * message.len());

    // A reader parked at the limit is woken once handlers have caught up.
    let mut service = session.service;
    let reader = tokio::spawn(async move {
        std::future::poll_fn(|cx| service.poll_ready(cx))
            .await
            .unwrap();
        service
    });
    settle().await;
    assert!(!reader.is_finished());
    session.state.gate.add_permits(1000);
    session.service = reader.await.unwrap();
    session.finish().await;
    for answer in answers {
        assert!(reply(answer).await.is_ok());
    }
    assert_eq!(held(&session), 0);
    assert_eq!(
        session.state.documents()[0].1.len(),
        message.len() * (version as usize - 1) + 1
    );
}

/// tower-lsp polls its reader and writer in one task, which hides a missing wake.
#[tokio::test]
async fn an_owed_answer_wakes_a_reader_that_waits_at_the_limit() {
    let queue = MessageQueue::new(1);
    let mut service = queue.service();
    let _ = service.call(open(A, 1, ".")).await;
    let reader = tokio::spawn(async move {
        std::future::poll_fn(|cx| service.poll_ready(cx))
            .await
            .unwrap();
        service
    });
    settle().await;
    assert!(!reader.is_finished());
    queue.0.held.answer_is_owed(Id::Number(1));
    let mut service = tokio::time::timeout(Duration::from_secs(20), reader)
        .await
        .expect("the reader is woken")
        .unwrap();
    // It stops again once the client has answered.
    queue.0.held.answer_arrived(&Id::Number(1));
    let mut cx = Context::from_waker(Waker::noop());
    assert!(service.poll_ready(&mut cx).is_pending());
}

#[tokio::test]
async fn handlers_wait_while_the_client_reads_no_replies() {
    let mut session = Session::start(HELD_BYTES_LIMIT).await;
    session.state.gate.add_permits(1000);
    // Futures nobody polls, which is how tower-lsp treats them while its output
    // is blocked.
    let unread: Vec<_> = (0..50)
        .map(|id| session.service.call(hover(id, A)))
        .collect();
    settle().await;
    settle().await;
    assert!(session.state.log().len() <= UNSENT_REPLIES_LIMIT);
    for answer in unread {
        assert!(answer.await.unwrap().unwrap().is_ok());
    }
    assert_eq!(session.state.log().len(), 50);
}

/// The go-to-definition registry sits outside the queue, so that a newer request
/// still cancels an older one that is running or waiting.
#[tokio::test]
async fn a_newer_definition_request_cancels_older_ones() {
    use crate::backend::{RequestCancellationRegistry, RequestCancellationService};
    let registry = Arc::new(RequestCancellationRegistry::default());
    let queue = MessageQueue::new(HELD_BYTES_LIMIT);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let gate = Arc::new(Semaphore::new(0));
    let inner = {
        let (registry, seen, gate) = (registry.clone(), seen.clone(), gate.clone());
        tower::service_fn(move |request: Request| {
            let (registry, seen, gate) = (registry.clone(), seen.clone(), gate.clone());
            async move {
                let _ = gate.acquire().await.unwrap();
                let cancelled = registry.current_definition_is_cancelled_for_test();
                seen.lock().unwrap().push(cancelled);
                let id = request.id().unwrap().clone();
                Ok::<_, std::convert::Infallible>(Some(Response::from_ok(id, Value::Null)))
            }
        })
    };
    let _handlers = tokio::spawn(queue.clone().run(inner));
    let mut service = RequestCancellationService::new(queue.service(), registry);
    let answers: Vec<_> = (0..3)
        .map(|id| service.call(Request::build("textDocument/definition").id(id).finish()))
        .collect();
    settle().await;
    gate.add_permits(1);
    for answer in answers {
        assert!(answer.await.unwrap().unwrap().is_ok());
    }
    assert_eq!(*seen.lock().unwrap(), [Some(true), Some(true), Some(false)]);
}

// ---- The whole server loop, over in-memory pipes ----

struct BrokenInput;

impl AsyncRead for BrokenInput {
    fn poll_read(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        _: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Poll::Ready(Err(std::io::ErrorKind::ConnectionReset.into()))
    }
}

fn frame(message: &Value) -> Vec<u8> {
    let body = message.to_string();
    format!("Content-Length: {}\r\n\r\n{body}", body.len()).into_bytes()
}

fn frame_request(request: &Request) -> Vec<u8> {
    frame(&serde_json::to_value(request).unwrap())
}

/// Read one message.
async fn read_message(output: &mut (impl AsyncReadExt + Unpin)) -> Value {
    let mut header = Vec::new();
    while !header.ends_with(b"\r\n\r\n") {
        header.push(output.read_u8().await.expect("the server is still writing"));
    }
    let header = String::from_utf8(header).unwrap();
    let length = header.trim().rsplit(' ').next().unwrap().parse().unwrap();
    let mut body = vec![0; length];
    output.read_exact(&mut body).await.unwrap();
    serde_json::from_slice(&body).unwrap()
}

/// tower-lsp's own limit is off, so this fails if anything but the queue orders
/// messages. Also: a handler that waits for the client is not stuck behind the
/// messages the client sent before its answer. With tower-lsp's 100-message
/// channel in front of the handlers, this never finished.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_server_loop_keeps_order_and_reads_answers_behind_a_flood() {
    let (inner, socket, state) = TextServer::service(1_000_000);
    let (mut input, server_input) = tokio::io::duplex(1 << 16);
    let (server_output, mut output) = tokio::io::duplex(1 << 16);
    let server = tokio::spawn(serve(
        inner,
        |queue| queue,
        server_input,
        server_output,
        socket,
        HELD_BYTES_LIMIT,
    ));

    input
        .write_all(&frame_request(&initialize()))
        .await
        .unwrap();
    assert_eq!(read_message(&mut output).await["id"], "init");

    let ask = notification(
        "workspace/didChangeConfiguration",
        json!({"settings": null}),
    );
    input.write_all(&frame_request(&ask)).await.unwrap();
    let question = read_message(&mut output).await;
    assert_eq!(question["method"], "workspace/configuration");

    let count = 300;
    let writer = tokio::spawn(async move {
        input
            .write_all(&frame_request(&open(A, 1, "")))
            .await
            .unwrap();
        for i in 0..count {
            // Alternate documents and live requests, so nothing can merge.
            input
                .write_all(&frame_request(&prepend(A, i + 2, &format!("{i},"))))
                .await
                .unwrap();
            input
                .write_all(&frame_request(&hover(i64::from(i), A)))
                .await
                .unwrap();
        }
        let answer = json!({"jsonrpc": "2.0", "id": question["id"], "result": [null]});
        input.write_all(&frame(&answer)).await.unwrap();
        input
    });
    let mut expected = String::new();
    for i in 0..count {
        let message = tokio::time::timeout(Duration::from_secs(60), read_message(&mut output))
            .await
            .expect("the server answers");
        expected.insert_str(0, &format!("{i},"));
        let id = message["id"].as_i64().unwrap() as i32;
        let view = message["result"]["contents"].as_str().unwrap();
        // Replies may overtake each other on the way out; their content may not.
        assert!(
            view.starts_with(&format!("Some({}) {id},", id + 2)),
            "{id}: {view:.40}"
        );
        assert_eq!(view.matches(',').count() as i32, id + 1);
    }
    assert_eq!(state.documents()[0].1, expected);
    assert_eq!(state.log()[..2], ["configuration", "answered true"]);

    // The client leaves with work queued, and with its end of the pipe open.
    let mut input = writer.await.unwrap();
    input
        .write_all(&frame(&json!({"jsonrpc": "2.0", "method": "exit"})))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(20), server)
        .await
        .expect("exit ends it")
        .unwrap();
}

/// The reader stops at the byte limit, but not while a handler waits for the client:
/// the answer is behind what the client had already sent. Here the queue is over
/// the limit before the handler even asks.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_full_queue_does_not_block_an_answer_a_handler_waits_for() {
    let (inner, socket, state) = TextServer::service(0);
    // The pipes hold less than the flood, so the client gets stuck if the server
    // stops reading.
    let (mut input, server_input) = tokio::io::duplex(1 << 12);
    let (server_output, mut output) = tokio::io::duplex(1 << 16);
    let limit = 20 * MESSAGE_OVERHEAD;
    let server = tokio::spawn(serve(
        inner,
        |queue| queue,
        server_input,
        server_output,
        socket,
        limit,
    ));
    input
        .write_all(&frame_request(&initialize()))
        .await
        .unwrap();
    assert_eq!(read_message(&mut output).await["id"], "init");

    let ask = notification(
        "workspace/didChangeConfiguration",
        json!({"settings": null}),
    );
    let edits = 200;
    let mut writer = tokio::spawn(async move {
        // The handler of `open` holds the queue until the test releases it.
        for message in [open(A, 1, "."), ask] {
            input.write_all(&frame_request(&message)).await.unwrap();
        }
        for version in 0..edits {
            let edit = prepend(A, version + 2, "x");
            input.write_all(&frame_request(&edit)).await.unwrap();
        }
        input
    });
    let stuck = tokio::time::timeout(Duration::from_millis(500), &mut writer).await;
    assert!(stuck.is_err(), "nothing is owed, so the reader stops");

    state.gate.add_permits(1);
    let wait = Duration::from_secs(20);
    let question = tokio::time::timeout(wait, read_message(&mut output))
        .await
        .expect("the handler asks");
    assert_eq!(question["method"], "workspace/configuration");
    let mut input = tokio::time::timeout(wait, writer)
        .await
        .expect("the reader goes on past the limit")
        .unwrap();
    let answer = json!({"jsonrpc": "2.0", "id": question["id"], "result": [null]});
    input.write_all(&frame(&answer)).await.unwrap();
    state.gate.add_permits(1000);
    input.write_all(&frame_request(&hover(1, A))).await.unwrap();
    let last = tokio::time::timeout(wait, read_message(&mut output))
        .await
        .expect("the queue drains");
    let expected = format!("Some({}) {}.", edits + 1, "x".repeat(edits as usize));
    assert_eq!(last["result"]["contents"], expected);
    assert_eq!(state.log()[1..3], ["configuration", "answered true"]);
    drop(input);
    server.await.unwrap();
}

/// A client whose editor crashed is gone, not waiting: nothing queued may run.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_server_loop_ends_when_the_client_disconnects_with_a_full_queue() {
    let (inner, socket, state) = TextServer::service(0);
    let (mut input, server_input) = tokio::io::duplex(1 << 20);
    let (server_output, mut output) = tokio::io::duplex(1 << 16);
    tokio::spawn(async move { tokio::io::copy(&mut output, &mut tokio::io::sink()).await });
    let server = tokio::spawn(serve(
        inner,
        |queue| queue,
        server_input,
        server_output,
        socket,
        HELD_BYTES_LIMIT,
    ));
    input
        .write_all(&frame_request(&initialize()))
        .await
        .unwrap();
    for i in 0..1000 {
        input.write_all(&frame_request(&hover(i, A))).await.unwrap();
    }
    drop(input);
    tokio::time::timeout(Duration::from_secs(20), server)
        .await
        .expect("it ends")
        .unwrap();
    assert!(state.log().len() <= 1, "{:?}", state.log());
}

/// An editor that is killed closes both pipes while requests are queued. Their
/// replies can't be written, which must not look like a crash of the server.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_that_is_gone_ends_the_server_loop_without_a_panic() {
    for input_ends_too in [true, false] {
        let (inner, socket, _state) = TextServer::service(0);
        let (mut input, server_input) = tokio::io::duplex(1 << 20);
        let (server_output, mut output) = tokio::io::duplex(1 << 16);
        let server = tokio::spawn(serve(
            inner,
            |queue| queue,
            server_input,
            server_output,
            socket,
            HELD_BYTES_LIMIT,
        ));
        let mut messages = frame_request(&initialize());
        input.write_all(&messages).await.unwrap();
        assert_eq!(read_message(&mut output).await["id"], "init");
        messages.clear();
        for i in 0..40 {
            messages.extend(frame_request(&hover(i, A)));
        }
        // The first one runs until it is dropped; cancelling answers the others.
        for i in 1..40 {
            messages.extend(frame_request(&cancel(json!(i))));
        }
        drop(output);
        input.write_all(&messages).await.unwrap();
        if input_ends_too {
            drop(input);
        } else {
            // The next message shows that the client is gone.
            settle().await;
            let _ = input.write_all(&frame_request(&hover(99, A))).await;
        }
        tokio::time::timeout(Duration::from_secs(20), server)
            .await
            .expect("it ends")
            .expect("it does not panic");
    }
}

/// A client may answer the server's question right after it sent `exit`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_answer_after_exit_is_ignored() {
    let (inner, socket, _state) = TextServer::service(1_000_000);
    let (mut input, server_input) = tokio::io::duplex(1 << 20);
    let (server_output, mut output) = tokio::io::duplex(1 << 16);
    let server = tokio::spawn(serve(
        inner,
        |queue| queue,
        server_input,
        server_output,
        socket,
        HELD_BYTES_LIMIT,
    ));
    let ask = notification(
        "workspace/didChangeConfiguration",
        json!({"settings": null}),
    );
    input
        .write_all(&frame_request(&initialize()))
        .await
        .unwrap();
    assert_eq!(read_message(&mut output).await["id"], "init");
    input.write_all(&frame_request(&ask)).await.unwrap();
    let question = read_message(&mut output).await;
    assert_eq!(question["method"], "workspace/configuration");
    let mut last = frame_request(&Request::build("exit").finish());
    // Time for the handler that asked to be dropped before its answer is handled.
    // All of it must fit in one read, because nothing is read after `exit`.
    for _ in 0..80 {
        last.extend(frame_request(&notification("$/x", json!({}))));
    }
    let answer = json!({"jsonrpc": "2.0", "id": question["id"], "result": [null]});
    last.extend(frame(&answer));
    assert!(last.len() < 8 * 1024, "{}", last.len());
    input.write_all(&last).await.unwrap();
    tokio::time::timeout(Duration::from_secs(20), server)
        .await
        .expect("it ends")
        .expect("it does not panic");
}

/// The process ends when a handler panics, so that the editor restarts it. A
/// panic that only ended the handler loop would leave a server that never answers.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_handler_panic_ends_the_server_loop() {
    let (inner, socket, _state) = TextServer::service(1);
    let (mut input, server_input) = tokio::io::duplex(1 << 16);
    let (server_output, _output) = tokio::io::duplex(1 << 16);
    let server = tokio::spawn(serve(
        inner,
        |queue| queue,
        server_input,
        server_output,
        socket,
        HELD_BYTES_LIMIT,
    ));
    input
        .write_all(&frame_request(&initialize()))
        .await
        .unwrap();
    let watched = notification("workspace/didChangeWatchedFiles", json!({"changes": []}));
    input.write_all(&frame_request(&watched)).await.unwrap();
    let ended = tokio::time::timeout(Duration::from_secs(20), server)
        .await
        .expect("it ends");
    let panic = ended.unwrap_err().into_panic();
    assert_eq!(panic.downcast_ref::<&str>(), Some(&"handler panic"));
}

// ---- Random interleavings against strict one-at-a-time processing ----

/// One step of a random session: what to send, and how far the handlers get.
#[derive(Clone, Debug)]
struct Step {
    action: u8,
    document: usize,
    picks: [prop::sample::Index; 4],
    released: u8,
}

fn steps() -> impl Strategy<Value = Vec<Step>> {
    // Most steps go to one document and let no handler finish, so that long
    // backlogs of neighbouring edits build up. Now and then the server catches up.
    let document = (0..6_usize).prop_map(|pick| pick.saturating_sub(3));
    let released = (0..20_u8).prop_map(|pick| match pick {
        0..=13 => 0,
        14..=17 => 1,
        18 => 3,
        _ => 30,
    });
    let picks = any::<[prop::sample::Index; 4]>();
    let step =
        (0..40_u8, document, picks, released).prop_map(|(action, document, picks, released)| {
            Step {
                action,
                document,
                picks,
                released,
            }
        });
    prop::collection::vec(step, 1..50)
}

/// The client's own copy of the documents, edited by byte offset. It checks the
/// server's UTF-16 arithmetic independently of the reference run.
struct Editor {
    open: BTreeMap<String, (String, i32)>,
    next_id: i64,
    names: [String; 3],
}

const PIECES: [&str; 10] = [
    "x",
    "é",
    "🎉",
    "中文",
    "\n",
    "\r\n",
    "\"",
    "a <- 1\r\n",
    "f(🎉)\n",
    "```{r}\n",
];

impl Editor {
    fn new() -> Self {
        Self {
            open: BTreeMap::new(),
            next_id: 0,
            names: ["a.R", "b.Rmd", "c.jags"].map(|name| format!("file:///w/{name}")),
        }
    }

    /// An offset between two characters, never between `\r` and `\n`.
    fn offset(text: &str, pick: prop::sample::Index) -> usize {
        let offsets: Vec<_> = (0..=text.len())
            .filter(|&at| text.is_char_boundary(at) && !(text[..at].ends_with('\r')))
            .collect();
        offsets[pick.index(offsets.len())]
    }

    fn position(text: &str, offset: usize) -> Value {
        let before = &text[..offset];
        let line_start = before.rfind('\n').map_or(0, |at| at + 1);
        json!({
            "line": before.matches('\n').count(),
            "character": before[line_start..].encode_utf16().count(),
        })
    }

    fn id(&mut self, pick: prop::sample::Index) -> Value {
        self.next_id += 1;
        match pick.index(3) {
            0 => json!(format!("s{}", self.next_id)),
            _ => json!(self.next_id),
        }
    }

    /// The messages one step sends.
    fn messages(&mut self, step: &Step, sent_ids: &[Value]) -> Vec<Request> {
        let uri = self.names[step.document].clone();
        let [p, q, r, s] = step.picks;
        let Some((text, version)) = self.open.get_mut(&uri) else {
            // Mostly open it. Otherwise edit or close a document that is not open.
            let text = PIECES[p.index(PIECES.len())].repeat(q.index(4));
            return match step.action {
                0 => vec![prepend(&uri, 7, "ignored")],
                1 => vec![close(&uri)],
                _ => {
                    self.open.insert(uri.clone(), (text.clone(), 1));
                    vec![open(&uri, 1, &text)]
                }
            };
        };
        match step.action {
            // Incremental edits: one notification with zero to three changes.
            0..=19 => {
                *version += 1 + r.index(2) as i32;
                let mut changes = Vec::new();
                for round in 0..r.index(4) {
                    let (a, b) = (
                        Self::offset(text, p),
                        Self::offset(text, if round == 0 { q } else { s }),
                    );
                    // Mostly short ranges, so that documents grow.
                    let (from, to) = if s.index(3) == 0 {
                        (a.min(b), a.max(b))
                    } else {
                        (a, a)
                    };
                    let piece = PIECES[(q.index(97) + round) % PIECES.len()];
                    changes.push(json!({
                        "range": {"start": Self::position(text, from), "end": Self::position(text, to)},
                        "text": piece,
                    }));
                    text.replace_range(from..to, piece);
                }
                vec![change(&uri, *version, json!(changes))]
            }
            20..=22 => {
                *version += 1;
                *text = PIECES[p.index(PIECES.len())].repeat(q.index(5));
                vec![change(&uri, *version, json!([{ "text": text }]))]
            }
            23 => {
                let malformed = json!([{"text": 1}]);
                vec![change(&uri, *version + 1, malformed)]
            }
            24..=30 => {
                let id = self.id(p);
                vec![hover(serde_json::from_value::<Id>(id).unwrap(), &uri)]
            }
            31..=34 => {
                // Usually recent; sometimes finished, repeated, or never sent.
                let id = match (sent_ids.len(), p.index(4)) {
                    (0, _) | (_, 0) => json!(9_000 + q.index(5)),
                    (n, 1) => sent_ids[q.index(n)].clone(),
                    (n, _) => sent_ids[n - 1 - q.index(n.min(3))].clone(),
                };
                vec![cancel(id)]
            }
            35 | 36 => vec![notification(
                "textDocument/didSave",
                json!({"textDocument": {"uri": uri}}),
            )],
            37 => {
                self.open.remove(&uri);
                vec![close(&uri)]
            }
            38 => {
                // Close and reopen in one go, so both wait in the queue with edits.
                let text = text.clone();
                self.open.insert(uri.clone(), (text.clone(), 1));
                vec![close(&uri), open(&uri, 1, &text)]
            }
            _ => {
                // A rename: the editor closes the old name and opens the new one.
                let (text, _) = self.open.remove(&uri).unwrap();
                let renamed = uri.replace("/w/", if uri.contains("/w/") { "/v/" } else { "/w/" });
                let renamed = if renamed == uri {
                    uri.replace("/v/", "/w/")
                } else {
                    renamed
                };
                self.names[step.document] = renamed.clone();
                self.open.insert(renamed.clone(), (text.clone(), 1));
                vec![close(&uri), open(&renamed, 1, &text)]
            }
        }
    }
}

fn close(uri: &str) -> Request {
    notification(
        "textDocument/didClose",
        json!({"textDocument": {"uri": uri}}),
    )
}

/// The log without the entries for `cancelled` requests, and with runs of edits to
/// one document as one entry.
fn merged_log(log: Vec<String>, cancelled: &[Id]) -> Vec<String> {
    let mut merged = log;
    merged.retain(|entry| !cancelled.iter().any(|id| *entry == format!("hover {id}")));
    merged.dedup_by(|next, previous| next.starts_with("change") && next == previous);
    merged
}

async fn check_against_strict_processing(steps: Vec<Step>) {
    let mut editor = Editor::new();
    let mut session = Session::start(HELD_BYTES_LIMIT).await;
    let (mut strict, _socket, strict_state) = TextServer::service(1_000_000);
    strict.call(initialize()).await.unwrap();

    let mut requests: Vec<(Id, Answer, Option<Response>)> = Vec::new();
    let mut sent_ids: Vec<Value> = Vec::new();
    // Requests that were cancelled after they were sent. Ids are never reused here.
    let mut may_be_cancelled: Vec<Id> = Vec::new();
    for step in &steps {
        for message in editor.messages(step, &sent_ids) {
            if message.method() == "$/cancelRequest" {
                let id = message.params().unwrap()["id"].clone();
                may_be_cancelled.push(serde_json::from_value(id).unwrap());
                session.send(message);
                continue;
            }
            let id = message.id().cloned();
            let scoped = id.clone().unwrap_or(Id::Null);
            let expected = CURRENT_LSP_REQUEST_ID
                .scope(scoped, strict.call(message.clone()))
                .await
                .unwrap();
            let answer = session.send(message);
            if let Some(id) = id {
                sent_ids.push(serde_json::to_value(&id).unwrap());
                requests.push((id, answer, expected));
            }
        }
        if step.released > 0 {
            session.release(usize::from(step.released)).await;
        }
    }
    session.finish().await;

    let mut cancelled = Vec::new();
    for (id, answer, expected) in requests {
        let actual = reply(answer).await;
        if error_code(&actual) == Some(CANCELLED) {
            assert!(
                may_be_cancelled.contains(&id),
                "{id} was cancelled by nobody"
            );
            assert_eq!(actual.id(), &id);
            cancelled.push(id);
        } else {
            assert_eq!(
                Some(actual),
                expected,
                "a request saw other text than its own"
            );
        }
    }
    assert_eq!(session.state.documents(), strict_state.documents());
    let client: Vec<_> = editor
        .open
        .into_iter()
        .map(|(uri, (text, v))| (uri, text, Some(v)))
        .collect();
    let server: Vec<_> = session
        .state
        .documents()
        .into_iter()
        .map(|d| (d.0, d.1, d.2))
        .collect();
    assert_eq!(server, client, "the server's text is not the client's");
    assert_eq!(
        merged_log(session.state.log(), &cancelled),
        merged_log(strict_state.log(), &cancelled),
        "messages ran in another order"
    );
    assert_eq!(session.queue.0.held.state.lock().unwrap().bytes, 0);
}

proptest! {
    /// Every request's answer, the final text, version and revision of every
    /// document, and the order handlers ran in, for random sessions.
    #[test]
    fn random_sessions_match_strict_processing(steps in steps()) {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(check_against_strict_processing(steps));
    }
}
