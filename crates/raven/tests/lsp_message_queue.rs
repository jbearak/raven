//! `raven --stdio` when messages arrive faster than it handles them, driven
//! through the real binary and its pipes.

use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const TIMEOUT: Duration = Duration::from_secs(60);

fn read_message(stdout: &mut BufReader<ChildStdout>) -> Option<Value> {
    let mut length = 0;
    loop {
        let mut line = String::new();
        if stdout.read_line(&mut line).ok()? == 0 {
            return None;
        }
        if let Some(value) = line.strip_prefix("Content-Length:") {
            length = value.trim().parse().ok()?;
        } else if line.trim().is_empty() {
            break;
        }
    }
    let mut body = vec![0; length];
    stdout.read_exact(&mut body).ok()?;
    serde_json::from_slice(&body).ok()
}

struct Server {
    child: Child,
    /// `None` once the client has disconnected.
    stdin: Option<ChildStdin>,
    messages: Receiver<Value>,
    root: url::Url,
    _workspace: tempfile::TempDir,
}

impl Server {
    /// Start a server and complete `initialize`, but not `initialized`.
    fn start() -> Self {
        let workspace = tempfile::tempdir().unwrap();
        let root = url::Url::from_directory_path(workspace.path().canonicalize().unwrap()).unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_raven"))
            .arg("--stdio")
            .current_dir(workspace.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let (sender, messages) = channel();
        std::thread::spawn(move || {
            while let Some(message) = read_message(&mut stdout) {
                if sender.send(message).is_err() {
                    return;
                }
            }
        });
        let mut server = Self {
            child,
            stdin: Some(stdin),
            messages,
            root,
            _workspace: workspace,
        };
        let params = json!({
            "capabilities": {},
            "workspaceFolders": [{"uri": server.root, "name": "w"}],
            "initializationOptions": {"packages": {"enabled": false}},
        });
        server.request(0, "initialize", params);
        server.response(0);
        server
    }

    fn uri(&self, name: &str) -> String {
        self.root.join(name).unwrap().to_string()
    }

    fn send(&mut self, message: &Value) {
        let body = message.to_string();
        let stdin = self.stdin.as_mut().expect("still connected");
        write!(stdin, "Content-Length: {}\r\n\r\n{body}", body.len()).unwrap();
    }

    fn notify(&mut self, method: &str, params: Value) {
        self.send(&json!({"jsonrpc": "2.0", "method": method, "params": params}));
    }

    fn request(&mut self, id: i64, method: &str, params: Value) {
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
    }

    fn open(&mut self, name: &str, text: &str) {
        let document =
            json!({"uri": self.uri(name), "languageId": "r", "version": 1, "text": text});
        self.notify("textDocument/didOpen", json!({ "textDocument": document }));
    }

    /// Wait for the reply to `id`, answering the server's own requests.
    fn response(&mut self, id: i64) -> Value {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let message = self
                .messages
                .recv_timeout(left)
                .unwrap_or_else(|error| panic!("no reply to request {id}: {error}"));
            if message.get("method").is_some() {
                if let Some(id) = message.get("id") {
                    self.send(&json!({"jsonrpc": "2.0", "id": id, "result": null}));
                }
            } else if message["id"] == id {
                return message;
            }
        }
    }

    /// Queue edits to a large file, each followed by a request that keeps it from
    /// merging. This takes many seconds to work through.
    fn queue_slow_work(&mut self) {
        let line = "f <- function(a, b) { if (a > b) list(a, b[[1]]) else g(a, b)$c }\n";
        self.open("large.R", &line.repeat(4000));
        let uri = self.uri("large.R");
        for i in 0..80 {
            let start = json!({"line": 0, "character": 0});
            let changes = json!([{"range": {"start": start, "end": start}, "text": "y;"}]);
            let document = json!({"uri": uri, "version": i + 2});
            self.notify(
                "textDocument/didChange",
                json!({"textDocument": document, "contentChanges": changes}),
            );
            let params = json!({"textDocument": {"uri": uri}});
            self.request(100 + i, "textDocument/documentSymbol", params);
        }
        self.response(100);
    }

    fn assert_exits(mut self) {
        // Well below the time the queued work takes.
        let deadline = Instant::now() + Duration::from_secs(10);
        let status = loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() > deadline {
                self.child.kill().unwrap();
                panic!("the server is still running");
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        assert!(status.success(), "{status:?}");
    }
}

/// `initialized` registers file watches with the client and waits for its answer.
/// An editor that restores many files writes their `didOpen`s first, so the answer
/// arrives behind them. Raven must read that far, or it waits forever.
#[test]
fn a_restored_session_with_hundreds_of_files_does_not_hang() {
    let mut server = Server::start();
    server.notify("initialized", json!({}));
    for i in 0..300 {
        server.open(&format!("file{i}.R"), &format!("v{i} <- {i}\n"));
    }
    let params = json!({"textDocument": {"uri": server.uri("file299.R")}});
    server.request(1, "textDocument/documentSymbol", params);
    let symbols = server.response(1);
    assert_eq!(symbols["result"][0]["name"], "v299", "{symbols}");
}

#[test]
fn exit_ends_the_process_despite_queued_work_and_open_stdin() {
    let mut server = Server::start();
    server.queue_slow_work();
    server.send(&json!({"jsonrpc": "2.0", "method": "exit"}));
    server.assert_exits();
}

#[test]
fn a_disconnect_ends_the_process_despite_queued_work() {
    let mut server = Server::start();
    server.queue_slow_work();
    server.stdin = None;
    server.assert_exits();
}
