//! The queue between the client's messages and Raven's handlers.
//!
//! tower-lsp calls [`QueueService`] for each message as it reads it. The
//! service puts the message in a queue and returns at once. [`MessageQueue::run`]
//! is the one loop that takes messages out and runs their handlers, on its own
//! thread, so the reader keeps reading while a handler computes. That is what
//! lets the server skip work the client has already overtaken:
//!
//! - A starting `didChange` takes the `didChange`s for the same document that
//!   are directly behind it, and applies all of them in one pass.
//! - A `$/cancelRequest` answers a request that has not started, without running
//!   it. A request that has started finishes normally.
//!
//! Invariants:
//!
//! - **Order.** A message's place is fixed when it is read, and one handler runs
//!   at a time, to completion. This is the server's ordering guarantee, which
//!   incremental text sync depends on. tower-lsp's own concurrency limit does not
//!   provide it, because tower-lsp only holds futures that wait for replies.
//!   Nothing may pass a message to the inner service except the loop.
//! - **Text.** Merging never crosses another message, so a request sees the text
//!   as of its own place in the queue. Edits that do not parse are never merged,
//!   because one of them would make the inner service reject the whole batch.
//! - **Replies.** Every request owns one reply channel. Sending on it is the
//!   reply; dropping it unsent is the `RequestCancelled` reply. So a request that
//!   leaves the queue for any reason is answered exactly once.
//! - **State checks.** The inner service sees a message when its turn comes, not
//!   when it is read. tower-lsp checks `initialize` and `shutdown` state in
//!   `call`, so an early call would reject work queued ahead of a `shutdown`.
//! - **Memory.** The reader stops while the queue holds [`HELD_BYTES_LIMIT`], and
//!   the loop stops while [`UNSENT_REPLIES_LIMIT`] replies wait to be written.
//! - **End of session.** `exit`, end of input, a read error and dropping the
//!   service all close the queue. Queued work is dropped, the running handler is
//!   dropped at its next await, and [`QueueInput`] reports end of input so that
//!   tower-lsp's server loop returns even if the client keeps stdin open. Two
//!   things that tower-lsp 0.20 answers with a panic are normal by then, and are
//!   kept from it: a reply that can't be written because the client is gone
//!   ([`QueueOutput`]), and a client's answer that nobody waits for any more.
//!
//! # Why it cannot deadlock
//!
//! Handlers may send the client a request and await the answer. `initialized`
//! does, to register file watches. An editor sends `initialized` and a `didOpen`
//! for every restored file before it answers anything, so the answer arrives
//! behind all of them, and the reader must get that far. tower-lsp 0.20 does not:
//! its reader stops once 100 messages wait for the running handler, so with more
//! than about 100 files open the handler waited for an answer that the reader
//! would never read.
//!
//! Here, each side can wait only for something that does not depend on it:
//!
//! - The reader never waits for a handler. It waits for room under
//!   [`HELD_BYTES_LIMIT`], but only while the client owes no answer. As soon as a
//!   request to the client goes out, the reader carries on past the limit until
//!   the answer is in ([`HeldBytes::poll_below_limit`]). The queue then grows by
//!   what the client sends before it answers, and it stops again afterwards.
//! - With no answer owed, a handler waits only for the server's own work, so it
//!   finishes, frees its bytes, and wakes the reader.
//! - tower-lsp's channel still holds 100 futures, but it has no concurrency limit
//!   to fill it: notifications finish at once, and waiting requests leave it.
//! - Writing to the client waits for the client to read. A client that stops
//!   reading while it writes can block any server that uses pipes; editors read
//!   and write independently.

use std::collections::{HashSet, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker, ready};

use futures_util::{Sink, Stream};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, oneshot};
use tokio_util::sync::CancellationToken;
use tower::Service;
use tower_lsp::jsonrpc::{Error, Id, Request, Response};
use tower_lsp::lsp_types::DidChangeTextDocumentParams;
use tower_lsp::{ClientSocket, Loopback, Server};

use crate::backend::CURRENT_LSP_REQUEST_ID;

/// Approximate bytes of messages the queue holds before the reader waits. Room
/// for several hundred restored files of 100 KB, which few R files reach.
pub(crate) const HELD_BYTES_LIMIT: usize = 64 * 1024 * 1024;

/// Bytes charged for a message on top of its JSON params.
const MESSAGE_OVERHEAD: usize = 1024;

/// Finished replies that may wait for the client to read them before the loop
/// waits too. A completion list can be a megabyte.
const UNSENT_REPLIES_LIMIT: usize = 8;

/// Run a language server over `input` and `output` until the client leaves.
///
/// `layer` wraps the queue in services that must see each message as it is read.
/// `held_bytes_limit` is [`HELD_BYTES_LIMIT`] outside tests. A panic in a handler
/// panics here, which ends the process.
pub(crate) async fn serve<S, T, I, O>(
    service: S,
    layer: impl FnOnce(QueueService) -> T,
    input: I,
    output: O,
    socket: ClientSocket,
    held_bytes_limit: usize,
) where
    S: Service<Request, Response = Option<Response>> + Send + 'static,
    S::Error: std::fmt::Display + Send,
    S::Future: Send,
    T: Service<Request, Response = Option<Response>> + Send + 'static,
    T::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    T::Future: Send,
    I: AsyncRead + Unpin,
    O: AsyncWrite + Unpin,
{
    let queue = MessageQueue::new(held_bytes_limit);
    // A thread of its own, so that neither a long handler nor busy runtime
    // workers can stop the other side. Blocking threads get the stack size that
    // syntax tree walks need (see `analysis_stack`).
    let runtime = tokio::runtime::Handle::current();
    let handlers = queue.clone();
    let handlers = tokio::task::spawn_blocking(move || runtime.block_on(handlers.run(service)));

    let server = Server::new(
        queue.input(input),
        queue.output(output),
        queue.socket(socket),
    )
    // These futures only wait for replies. Any smaller number would let
    // unanswered requests stop the reader; see the module doc on order.
    .concurrency_level(usize::MAX)
    .serve(layer(queue.service()));
    tokio::join!(server, async {
        if let Err(error) = handlers.await {
            std::panic::resume_unwind(error.into_panic());
        }
    });
}

/// A handle to the queue; clones share it.
#[derive(Clone)]
pub(crate) struct MessageQueue(Arc<Shared>);

struct Shared {
    messages: Mutex<VecDeque<Queued>>,
    arrived: Notify,
    closed: CancellationToken,
    held: Arc<HeldBytes>,
    reply_slots: Arc<Semaphore>,
}

struct Queued {
    request: Request,
    /// `None` for a notification. Dropping it unsent cancels the request.
    reply: Option<oneshot::Sender<Reply>>,
    /// The charge for a notification, until its handler ends. A request's charge
    /// lives in its reply future, until the reply is on its way out.
    held: Option<HeldShare>,
}

struct Reply {
    /// `None` when the inner service gives no answer, which tower-lsp does for
    /// unknown `$/` requests.
    response: Option<Response>,
    _slot: OwnedSemaphorePermit,
}

impl MessageQueue {
    pub(crate) fn new(held_bytes_limit: usize) -> Self {
        Self(Arc::new(Shared {
            messages: Mutex::default(),
            arrived: Notify::new(),
            closed: CancellationToken::new(),
            held: Arc::new(HeldBytes {
                limit: held_bytes_limit,
                state: Mutex::default(),
            }),
            reply_slots: Arc::new(Semaphore::new(UNSENT_REPLIES_LIMIT)),
        }))
    }

    /// The service that queues messages. Dropping it closes the queue.
    pub(crate) fn service(&self) -> QueueService {
        QueueService(self.clone())
    }

    /// Wrap the client's input so that its end closes the queue, and so that
    /// closing the queue ends the input.
    fn input<R>(&self, inner: R) -> QueueInput<R> {
        QueueInput {
            inner,
            queue: self.clone(),
        }
    }

    /// Wrap the output to the client so that its end closes the queue.
    fn output<W>(&self, inner: W) -> QueueOutput<W> {
        QueueOutput {
            inner,
            queue: self.clone(),
            broken: false,
        }
    }

    /// Wrap the client socket so that the queue knows which answers handlers may
    /// be waiting for.
    fn socket(&self, inner: ClientSocket) -> QueueSocket {
        QueueSocket {
            inner,
            queue: self.clone(),
        }
    }

    /// Run the handlers of queued messages in order until the queue closes.
    pub(crate) async fn run<S>(self, mut inner: S)
    where
        S: Service<Request, Response = Option<Response>>,
        S::Error: std::fmt::Display,
    {
        // However the loop ends, nothing will answer what is still queued.
        let _close = CloseOnDrop(self.clone());
        let work = async {
            loop {
                let slot = Arc::clone(&self.0.reply_slots)
                    .acquire_owned()
                    .await
                    .expect("the reply semaphore is never closed");
                let Queued {
                    request,
                    reply,
                    held: _held,
                } = self.next().await;
                let id = request.id().cloned();
                let handler = async {
                    std::future::poll_fn(|cx| inner.poll_ready(cx)).await?;
                    inner.call(request).await
                };
                let result = match id {
                    Some(id) => CURRENT_LSP_REQUEST_ID.scope(id, handler).await,
                    None => handler.await,
                };
                match (result, reply) {
                    (Ok(response), Some(reply)) => {
                        // The receiver is gone only when the server loop is.
                        let _ = reply.send(Reply {
                            response,
                            _slot: slot,
                        });
                    }
                    (Ok(_), None) => {}
                    (Err(error), _) => {
                        log::error!("The language service stopped: {error}");
                        return;
                    }
                }
            }
        };
        tokio::select! {
            biased;
            () = self.0.closed.cancelled() => {}
            () = work => {}
        }
    }

    async fn next(&self) -> Queued {
        loop {
            // `notify_one` stores a permit when nobody waits, and this loop is
            // the only waiter, so an arrival between the two lines is not lost.
            if let Some(queued) = self.take_next() {
                return queued;
            }
            self.0.arrived.notified().await;
        }
    }

    /// Take the first message, with the edits directly behind it when both are
    /// for the same document.
    fn take_next(&self) -> Option<Queued> {
        let mut messages = self.0.messages.lock().unwrap();
        let mut first = messages.pop_front()?;
        // Compare the raw URIs before parsing anything: usually nothing follows.
        let follows = |uri: &str, next: Option<&Queued>| {
            next.is_some_and(|next| edited_uri(&next.request) == Some(uri))
        };
        let Some(uri) = edited_uri(&first.request).map(str::to_owned) else {
            return Some(first);
        };
        if !follows(&uri, messages.front()) {
            return Some(first);
        }
        let Some(mut edit) = parse_edit(&first.request) else {
            return Some(first);
        };
        while follows(&uri, messages.front())
            && let Some(later) = messages.front().and_then(|next| parse_edit(&next.request))
        {
            // The later version, and its changes after ours: a client applies
            // the changes of one notification in order, against the text the
            // previous change left, exactly as it does for two notifications.
            edit.text_document = later.text_document;
            edit.content_changes.extend(later.content_changes);
            let absorbed = messages.pop_front().expect("the front was just parsed");
            if let (Some(held), Some(more)) = (&mut first.held, absorbed.held) {
                held.absorb(more);
            }
        }
        first.request = Request::build("textDocument/didChange")
            .params(serde_json::to_value(edit).expect("edit params are plain JSON"))
            .finish();
        Some(first)
    }

    /// Answer the queued requests with this id. `initialize` and `shutdown` are
    /// the session's own state changes, so they always run.
    fn cancel(&self, id: &Id) {
        self.0.messages.lock().unwrap().retain(|queued| {
            queued.request.id() != Some(id)
                || matches!(queued.request.method(), "initialize" | "shutdown")
        });
    }

    fn is_closed(&self) -> bool {
        self.0.closed.is_cancelled()
    }

    fn close(&self) {
        self.0.closed.cancel();
        self.0.messages.lock().unwrap().clear();
    }

    /// Queue a message. `Err` when the queue is closed.
    fn push(&self, queued: Queued) -> Result<(), ()> {
        let mut messages = self.0.messages.lock().unwrap();
        // Checked under the lock: `close` marks the queue before it clears it.
        if self.is_closed() {
            return Err(());
        }
        messages.push_back(queued);
        drop(messages);
        self.0.arrived.notify_one();
        Ok(())
    }
}

/// The document a well-formed `didChange` notification edits, as written.
fn edited_uri(request: &Request) -> Option<&str> {
    if request.method() != "textDocument/didChange" || request.id().is_some() {
        return None;
    }
    request.params()?.pointer("/textDocument/uri")?.as_str()
}

fn parse_edit(request: &Request) -> Option<DidChangeTextDocumentParams> {
    serde::Deserialize::deserialize(request.params()?).ok()
}

struct CloseOnDrop(MessageQueue);

impl Drop for CloseOnDrop {
    fn drop(&mut self) {
        self.0.close();
    }
}

/// See the module doc.
pub(crate) struct QueueService(MessageQueue);

impl Drop for QueueService {
    fn drop(&mut self) {
        self.0.close();
    }
}

impl Service<Request> for QueueService {
    type Response = Option<Response>;
    type Error = std::convert::Infallible;
    type Future = Pin<Box<dyn Future<Output = Result<Option<Response>, Self::Error>> + Send>>;

    /// Never an error, not even after `exit`: tower-lsp's server loop answers an
    /// error by waiting forever.
    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.0.0.held.poll_below_limit(cx).map(Ok)
    }

    fn call(&mut self, request: Request) -> Self::Future {
        let queue = &self.0;
        match (request.method(), request.id()) {
            ("exit", _) => {
                queue.close();
                return Box::pin(std::future::ready(Ok(None)));
            }
            ("$/cancelRequest", None) => {
                let id = request.params().and_then(|params| params.get("id"));
                match id.map(<Id as serde::Deserialize>::deserialize) {
                    Some(Ok(id)) => queue.cancel(&id),
                    _ => log::trace!("Ignoring malformed $/cancelRequest params"),
                }
                return Box::pin(std::future::ready(Ok(None)));
            }
            _ => {}
        }

        let held = queue.0.held.charge(&request);
        let Some(id) = request.id().cloned() else {
            let _ = queue.push(Queued {
                request,
                reply: None,
                held: Some(held),
            });
            return Box::pin(std::future::ready(Ok(None)));
        };
        let (reply, answered) = oneshot::channel();
        if queue
            .push(Queued {
                request,
                reply: Some(reply),
                held: None,
            })
            .is_err()
        {
            let response = Response::from_error(id, Error::invalid_request());
            return Box::pin(std::future::ready(Ok(Some(response))));
        }
        Box::pin(async move {
            let _held = held;
            Ok(match answered.await {
                Ok(reply) => reply.response,
                Err(_) => Some(Response::from_error(id, Error::request_cancelled())),
            })
        })
    }
}

/// See [`MessageQueue::input`].
struct QueueInput<R> {
    inner: R,
    queue: MessageQueue,
}

impl<R: AsyncRead + Unpin> AsyncRead for QueueInput<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        // The reader handles every message it has before it reads more, so it
        // sees the close that its own `exit` caused. Not starting another read
        // matters for stdin, where tokio cannot abandon one.
        if self.queue.is_closed() || buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        let filled = buf.filled().len();
        let result = ready!(Pin::new(&mut self.inner).poll_read(cx, buf));
        if result.is_err() || buf.filled().len() == filled {
            self.queue.close();
        }
        Poll::Ready(result)
    }
}

/// See [`MessageQueue::output`].
///
/// Once a write fails, this one and all later ones claim to succeed. tower-lsp
/// stops taking replies after an error, and then panics on the next one.
struct QueueOutput<W> {
    inner: W,
    queue: MessageQueue,
    broken: bool,
}

impl<W> QueueOutput<W> {
    fn unless_broken<T>(
        &mut self,
        when_broken: T,
        write: impl FnOnce(&mut W) -> Poll<std::io::Result<T>>,
    ) -> Poll<std::io::Result<T>> {
        if !self.broken {
            match ready!(write(&mut self.inner)) {
                Ok(done) => return Poll::Ready(Ok(done)),
                Err(error) => {
                    log::info!("The client stopped reading: {error}");
                    self.broken = true;
                    self.queue.close();
                }
            }
        }
        Poll::Ready(Ok(when_broken))
    }
}

impl<W: AsyncWrite + Unpin> AsyncWrite for QueueOutput<W> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        self.unless_broken(buf.len(), |inner| Pin::new(inner).poll_write(cx, buf))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        self.unless_broken((), |inner| Pin::new(inner).poll_flush(cx))
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        self.unless_broken((), |inner| Pin::new(inner).poll_shutdown(cx))
    }
}

/// See [`MessageQueue::socket`].
struct QueueSocket {
    inner: ClientSocket,
    queue: MessageQueue,
}

/// One direction of a [`QueueSocket`]: requests on their way to the client, or
/// the client's answers.
struct SocketHalf<T> {
    inner: T,
    queue: MessageQueue,
}

impl Loopback for QueueSocket {
    type RequestStream = SocketHalf<<ClientSocket as Loopback>::RequestStream>;
    type ResponseSink = SocketHalf<<ClientSocket as Loopback>::ResponseSink>;

    fn split(self) -> (Self::RequestStream, Self::ResponseSink) {
        let (requests, responses) = self.inner.split();
        let half = SocketHalf {
            inner: requests,
            queue: self.queue.clone(),
        };
        let other = SocketHalf {
            inner: responses,
            queue: self.queue,
        };
        (half, other)
    }
}

impl<T: Stream<Item = Request> + Unpin> Stream for SocketHalf<T> {
    type Item = Request;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Request>> {
        let request = ready!(Pin::new(&mut self.inner).poll_next(cx));
        if let Some(id) = request.as_ref().and_then(Request::id) {
            self.queue.0.held.answer_is_owed(id.clone());
        }
        Poll::Ready(request)
    }
}

impl<T: Sink<Response> + Unpin> Sink<Response> for SocketHalf<T> {
    type Error = T::Error;

    fn poll_ready(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), T::Error>> {
        Pin::new(&mut self.inner).poll_ready(cx)
    }

    fn start_send(mut self: Pin<&mut Self>, response: Response) -> Result<(), T::Error> {
        self.queue.0.held.answer_arrived(response.id());
        if self.queue.is_closed() {
            // The handler that asked is gone, and tower-lsp insists on one.
            return Ok(());
        }
        Pin::new(&mut self.inner).start_send(response)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), T::Error>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), T::Error>> {
        Pin::new(&mut self.inner).poll_close(cx)
    }
}

/// The memory that unhandled messages and unwritten replies stand for, and
/// whether the reader must go on regardless.
struct HeldBytes {
    limit: usize,
    state: Mutex<HeldState>,
}

#[derive(Default)]
struct HeldState {
    bytes: usize,
    /// Requests sent to the client that it has not answered.
    owed: HashSet<Id>,
    reader: Option<Waker>,
}

impl HeldBytes {
    fn charge(self: &Arc<Self>, request: &Request) -> HeldShare {
        let bytes = MESSAGE_OVERHEAD + request.params().map_or(0, json_bytes);
        self.state.lock().unwrap().bytes += bytes;
        HeldShare {
            bytes,
            total: Arc::clone(self),
        }
    }

    /// Ready when the reader may read another message: below the limit, or at any
    /// size while the client owes an answer. A handler may be waiting for that
    /// answer, and stopping here would leave it unread for good.
    fn poll_below_limit(&self, cx: &mut Context<'_>) -> Poll<()> {
        let mut state = self.state.lock().unwrap();
        if state.bytes < self.limit || !state.owed.is_empty() {
            return Poll::Ready(());
        }
        state.reader = Some(cx.waker().clone());
        Poll::Pending
    }

    fn answer_is_owed(&self, id: Id) {
        let mut state = self.state.lock().unwrap();
        state.owed.insert(id);
        // The reader may already have stopped at the limit.
        if let Some(reader) = state.reader.take() {
            reader.wake();
        }
    }

    fn answer_arrived(&self, id: &Id) {
        self.state.lock().unwrap().owed.remove(id);
    }
}

/// One message's part of [`HeldBytes`], given back on drop.
struct HeldShare {
    bytes: usize,
    total: Arc<HeldBytes>,
}

impl HeldShare {
    fn absorb(&mut self, mut other: HeldShare) {
        self.bytes += std::mem::take(&mut other.bytes);
    }
}

impl Drop for HeldShare {
    fn drop(&mut self) {
        let mut state = self.total.state.lock().unwrap();
        state.bytes -= self.bytes;
        if state.bytes < self.total.limit
            && let Some(reader) = state.reader.take()
        {
            reader.wake();
        }
    }
}

fn json_bytes(value: &serde_json::Value) -> usize {
    use serde_json::Value;
    std::mem::size_of::<Value>()
        + match value {
            Value::String(text) => text.len(),
            Value::Array(items) => items.iter().map(json_bytes).sum(),
            Value::Object(members) => members
                .iter()
                .map(|(key, value)| std::mem::size_of::<String>() + key.len() + json_bytes(value))
                .sum(),
            Value::Null | Value::Bool(_) | Value::Number(_) => 0,
        }
}

/// How many `didChange` handlers a backlog of `edits` edits to one document runs.
/// For `tests/performance_budgets.rs`.
#[cfg(any(test, feature = "test-support"))]
pub async fn edit_passes_for_backlog_for_test(edits: i32) -> usize {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let passes = Arc::new(AtomicUsize::new(0));
    let queue = MessageQueue::new(HELD_BYTES_LIMIT);
    let mut service = queue.service();
    for version in 0..edits {
        let edit = Request::build("textDocument/didChange").params(serde_json::json!({
            "textDocument": {"uri": "file:///edited.R", "version": version},
            "contentChanges": [{"text": "x"}],
        }));
        let _ = service.call(edit.finish()).await;
    }
    let done = service.call(Request::build("textDocument/hover").id(1).finish());
    let counted = Arc::clone(&passes);
    let handlers = queue.run(tower::service_fn(move |request: Request| {
        if request.method() == "textDocument/didChange" {
            counted.fetch_add(1, Ordering::Relaxed);
        }
        let id = request.id().cloned();
        let response = id.map(|id| Response::from_ok(id, serde_json::Value::Null));
        std::future::ready(Ok::<_, std::convert::Infallible>(response))
    }));
    tokio::select! {
        () = handlers => unreachable!("the queue is open"),
        _ = done => passes.load(Ordering::Relaxed),
    }
}

#[cfg(test)]
#[path = "message_queue_tests.rs"]
mod tests;
