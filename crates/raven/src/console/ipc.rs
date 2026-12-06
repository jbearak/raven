//! Local socket through which an editor sends code to the console.
//!
//! The socket thread never touches R: it parses requests, queues them, and
//! raises the editor's break flag so the R thread picks them up at the next
//! prompt. Protocol: newline-delimited JSON, one request per line.
//!
//! ```text
//! → {"v":1,"id":7,"op":"execute","code":"df |>\n  head()"}
//! ← {"id":7,"status":"queued"}      // accepted; it will run (never resend)
//! ← {"id":7,"status":"done"}        // R returned to a prompt
//! ← {"id":7,"status":"error"}       // an error or interrupt discarded the rest
//! → {"v":1,"id":8,"op":"interrupt"}
//! ← {"id":8,"status":"ok"}
//! ```
//!
//! For the debugger (see `dap`):
//!
//! ```text
//! → {"v":1,"id":9,"op":"execute","code":"f(1)",
//!    "location":{"path":"/w/a.R","line":12,"col":0}}   // tagged send (§3)
//! → {"v":1,"id":12,"op":"execute","code":"source(…)",
//!    "debugProgram":true}                              // F5's program: its
//!                                                      // session ends with it
//! → {"v":1,"id":10,"op":"subscribe"}                  // keeps the connection:
//! ← {"id":10,"status":"ok"}                            // the console pushes
//! ← {"event":"stopped","reason":"breakpoint"}          // stop/run events
//! ← {"event":"breakpoints","breakpoints":[…]}          // and line breakpoint
//!                                                      // states (DAP shape)
//! ← {"event":"ready"}                                  // the debugger started
//! → {"v":1,"id":11,"op":"breakpoints","files":{"/w/a.R":[{"line":3}]},
//!    "functions":["f"],"exceptionFilters":["error"],   // mirror while no
//!    "stopOnError":"inSession"}                        // session exists
//! ← {"id":11,"status":"ok"}
//! ← {"event":"error","message":"boom","path":"/w/a.R",  // an error from a
//!    "line":3,"inspect":true}                          // file reached the
//!                                                      // prompt (subscribers)
//! ```
//!
//! `stopOnError` is `inSession` (the default when absent: the `error`
//! filter applies only while a debug session is connected) or `always`.
//!
//! A `subscribe` made while R is stopped in the debugger, with no debug
//! session showing the stop, is followed by that stop's `stopped` event, so
//! an editor that connects (or reconnects to a persistent console) after the
//! stop still attaches. A stop is pushed again, to every subscriber, if the
//! session showing it loses its connection without ending or resuming it.
//!
//! `{"event":"running"}` says the last `stopped` is over: R was given a
//! command that leaves the stop (Continue or a step, from the debug session
//! or typed at `Browse>`, or the Continue that ends an error stop when an
//! `execute` arrives during it), or is back at the top-level prompt with nothing
//! more of the submission to run. It does not mean R is idle; after a step
//! the next `stopped` follows.
//!
//! A `breakpoints` mirror is answered `not-ready` while R is starting (the
//! console pushes `ready` once the debugger runs) and `unavailable` when the
//! debugger will never run in this console; a client should stop resending
//! it then. Clients that predate `unavailable` treat it as "not applied" and
//! stop too.
//!
//! ```text
//! → {"v":1,"id":13,"op":"inspect"}                    // Inspect Last Error
//! ← {"id":13,"status":"ok"}        // or "none", "busy", "stopped"
//! ```
//!
//! Access control: the socket is owner-only, inside a directory the editor
//! created private (see `local_socket`, which also covers Windows' named
//! pipes).

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;

use super::local_socket::{Listener, Stream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

pub struct Request {
    pub id: u64,
    pub code: String,
    /// Where the code came from in the editor, when the sender knows.
    pub location: Option<super::dap::Location>,
    /// The `program` of a debug session (`"debugProgram": true`): the
    /// session ends when this request finishes.
    pub debug_program: bool,
    /// When the request was queued.
    arrived: Instant,
    reply: Option<Stream>,
}

impl Request {
    pub fn finish(mut self, status: &str) {
        if let Some(s) = self.reply.as_mut() {
            let _ = writeln!(
                s,
                "{}",
                serde_json::json!({"id": self.id, "status": status})
            );
        }
    }
}

#[derive(Clone)]
pub struct Server {
    queue: Arc<Mutex<VecDeque<Request>>>,
}

impl Server {
    pub fn start(
        path: &Path,
        break_flag: Arc<AtomicBool>,
        subscribers: Arc<Mutex<Vec<Stream>>>,
    ) -> std::io::Result<Self> {
        let listener = Listener::bind(path)?;
        let server = Server {
            queue: Arc::new(Mutex::new(VecDeque::new())),
        };
        let queue = server.queue.clone();
        std::thread::Builder::new()
            .name("raven-console-ipc".into())
            .spawn(move || {
                for stream in listener.incoming() {
                    let queue = queue.clone();
                    let break_flag = break_flag.clone();
                    let subscribers = subscribers.clone();
                    let _ = std::thread::Builder::new()
                        .name("raven-console-client".into())
                        .spawn(move || {
                            serve(stream, &queue, &break_flag, &subscribers);
                        });
                }
            })?;
        Ok(server)
    }

    pub fn pop(&self) -> Option<Request> {
        self.queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop_front()
    }

    /// A request queued after `t` is waiting.
    pub fn has_pending_since(&self, t: Instant) -> bool {
        self.queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|r| r.arrived > t)
    }

    pub fn has_pending(&self) -> bool {
        !self
            .queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
    }
}

/// The longest request line accepted, in bytes before its newline: far
/// beyond any code an editor sends, and a bound on what a misbehaving client
/// can make the console buffer.
const MAX_LINE: usize = 64 * 1024 * 1024;

/// One line read by [`read_line_bounded`].
#[derive(Debug, PartialEq)]
enum Line {
    /// A line without its `\n` or `\r\n` (the last one may lack either).
    Text(String),
    /// More than the cap before a newline; the reader is left mid-line.
    TooLong,
    Eof,
}

/// `BufRead::lines` with a cap: reads at most `max + 1` bytes of a line
/// before giving up on it. Invalid UTF-8 is an `InvalidData` error, as there.
fn read_line_bounded(r: &mut impl BufRead, max: usize) -> std::io::Result<Line> {
    let mut raw = Vec::new();
    let n = r
        .by_ref()
        .take(max as u64 + 1)
        .read_until(b'\n', &mut raw)?;
    if n == 0 {
        return Ok(Line::Eof);
    }
    if raw.last() == Some(&b'\n') {
        raw.pop();
        if raw.last() == Some(&b'\r') {
            raw.pop();
        }
    } else if n > max {
        return Ok(Line::TooLong);
    }
    String::from_utf8(raw)
        .map(Line::Text)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

fn serve(
    stream: Stream,
    queue: &Mutex<VecDeque<Request>>,
    break_flag: &AtomicBool,
    subscribers: &Mutex<Vec<Stream>>,
) {
    let Ok(mut writer) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(stream);
    loop {
        let line = match read_line_bounded(&mut reader, MAX_LINE) {
            Ok(Line::Text(line)) => line,
            Ok(Line::TooLong) => {
                // The rest of the line can't be told from the next request,
                // so the connection ends here: shut down, not just dropped,
                // since a subscriber list or a queued request may hold a
                // clone that would keep it open. (Windows' pipe `Stream` has
                // no shutdown; there such a clone keeps the pipe open until
                // it is dropped. Nothing is read from it either way.)
                let _ = writeln!(
                    writer,
                    "{}",
                    serde_json::json!({"status": "invalid", "error": "line too long"})
                );
                #[cfg(unix)]
                let _ = writer.shutdown(std::net::Shutdown::Both);
                return;
            }
            Ok(Line::Eof) | Err(_) => return,
        };
        let Ok(msg) = serde_json::from_str::<serde_json::Value>(&line) else {
            let _ = writeln!(writer, "{}", serde_json::json!({"status": "invalid"}));
            continue;
        };
        let id = msg.get("id").and_then(|v| v.as_u64()).unwrap_or(0);
        match msg.get("op").and_then(|v| v.as_str()) {
            Some("execute") => {
                let Some(code) = msg.get("code").and_then(|v| v.as_str()) else {
                    let _ = writeln!(
                        writer,
                        "{}",
                        serde_json::json!({"id": id, "status": "invalid"})
                    );
                    continue;
                };
                // Acknowledge and publish under the queue lock. The R thread
                // pops under the same lock, so it can't finish (and write
                // `done`) before this `queued` is written; and once a client
                // has `queued`, the request is already in line, so the
                // client's next send lands after it. After the ack the
                // request runs (unless the console itself exits); a client
                // must never fall back and resend it.
                let reply = writer.try_clone().ok();
                {
                    let mut q = queue.lock().unwrap_or_else(|e| e.into_inner());
                    let _ = writeln!(
                        writer,
                        "{}",
                        serde_json::json!({"id": id, "status": "queued"})
                    );
                    let location = msg.get("location").and_then(|l| {
                        Some(super::dap::Location {
                            path: l.get("path")?.as_str()?.to_string(),
                            line: l.get("line")?.as_u64()? as u32,
                            col: l.get("col").and_then(|c| c.as_u64()).unwrap_or(0) as u32,
                            lines: l.get("lines").and_then(|m| m.as_array()).map(|a| {
                                a.iter()
                                    .filter_map(|v| v.as_u64().map(|n| n as u32))
                                    .collect()
                            }),
                        })
                    });
                    q.push_back(Request {
                        id,
                        code: code.to_string(),
                        location,
                        debug_program: msg.get("debugProgram").and_then(|v| v.as_bool())
                            == Some(true),
                        arrived: Instant::now(),
                        reply,
                    });
                }
                break_flag.store(true, Ordering::Relaxed);
            }
            Some("interrupt") => {
                // Only running code takes a signal; at a prompt it would
                // interrupt whatever runs next.
                if super::r_wait() == super::RWait::Evaluating {
                    super::sys::interrupt_r();
                }
                let _ = writeln!(writer, "{}", serde_json::json!({"id": id, "status": "ok"}));
            }
            Some("subscribe") => {
                let _ = writeln!(writer, "{}", serde_json::json!({"id": id, "status": "ok"}));
                if let Ok(mut push) = writer.try_clone() {
                    // A subscriber that stops reading is dropped rather
                    // than stalling every later push.
                    let _ = push.set_write_timeout(Some(std::time::Duration::from_secs(5)));
                    // Under the lock the pushing thread writes under: a stop
                    // recorded before this check is replayed here, and one
                    // recorded after it is pushed once this subscriber is in
                    // the list. Either way the editor hears of it.
                    let mut subs = subscribers.lock().unwrap_or_else(|e| e.into_inner());
                    let replayed = match super::dap::unattended_stop_reason() {
                        Some(reason) => {
                            let line = serde_json::json!({"event": "stopped", "reason": reason});
                            push.write_all(format!("{line}\n").as_bytes()).is_ok()
                        }
                        None => true,
                    };
                    if replayed {
                        subs.push(push);
                    }
                }
            }
            Some("breakpoints") => {
                let status = if apply_breakpoint_mirror(&msg) {
                    "ok"
                } else if super::dap::unavailable() {
                    "unavailable"
                } else {
                    "not-ready"
                };
                let _ = writeln!(
                    writer,
                    "{}",
                    serde_json::json!({"id": id, "status": status})
                );
            }
            Some("inspect") => {
                let status = super::dap::request_inspect();
                let _ = writeln!(
                    writer,
                    "{}",
                    serde_json::json!({"id": id, "status": status})
                );
            }
            Some("ping") => {
                let _ = writeln!(
                    writer,
                    "{}",
                    serde_json::json!({"id": id, "status": "ok", "version": 1})
                );
            }
            _ => {
                let _ = writeln!(
                    writer,
                    "{}",
                    serde_json::json!({"id": id, "status": "invalid"})
                );
            }
        }
    }
}

/// The extension's copy of VS Code's R breakpoints, sent while no debug
/// session exists (design §2.1), so code run before the first stop is
/// already instrumented. `false` until the debugger has started (and for
/// good when it can't start; see `dap::unavailable`).
fn apply_breakpoint_mirror(msg: &serde_json::Value) -> bool {
    if !super::dap::ready() {
        return false;
    }
    // Before any file is read: a read that stalls must not let this
    // request overwrite one that arrived after it.
    let ticket = super::dap::breakpoint_ticket();
    if let Some(files) = msg.get("files").and_then(|f| f.as_object()) {
        for (path, bps) in files {
            let wanted = bps
                .as_array()
                .map(|a| {
                    a.iter()
                        .map(|b| {
                            let s = |k: &str| {
                                b.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string()
                            };
                            (
                                b.get("line").and_then(|v| v.as_u64()).unwrap_or(0) as u32,
                                s("condition"),
                                s("hitCondition"),
                                s("logMessage"),
                            )
                        })
                        .collect()
                })
                .unwrap_or_default();
            super::dap::set_file_breakpoints(path, wanted, ticket);
        }
    }
    let strings = |k: &str| {
        msg.get(k).and_then(|v| v.as_array()).map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect::<Vec<_>>()
        })
    };
    let errors_outside_session = msg
        .get("stopOnError")
        .and_then(|v| v.as_str())
        .map(|v| v == "always");
    super::dap::set_mirrored(
        strings("functions"),
        strings("exceptionFilters"),
        errors_outside_session,
        ticket,
    );
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(input: &[u8], max: usize) -> Vec<Line> {
        let mut r = std::io::Cursor::new(input.to_vec());
        let mut out = Vec::new();
        loop {
            match read_line_bounded(&mut r, max).unwrap() {
                Line::Eof => return out,
                Line::TooLong => {
                    out.push(Line::TooLong);
                    return out;
                }
                line => out.push(line),
            }
        }
    }

    fn text(s: &str) -> Line {
        Line::Text(s.to_string())
    }

    #[test]
    fn bounded_lines_match_std_lines() {
        assert_eq!(
            lines(b"ab\ncd\r\n\nef", 4),
            [text("ab"), text("cd"), text(""), text("ef")]
        );
        // A bare `\r` at the end of input is kept, as `lines()` keeps it.
        assert_eq!(lines(b"ab\r", 4), [text("ab\r")]);
    }

    /// The cap counts the line's bytes, not its newline.
    #[test]
    fn a_line_at_the_cap_is_read_and_one_past_it_is_too_long() {
        assert_eq!(lines(b"abcd\nefgh", 4), [text("abcd"), text("efgh")]);
        assert_eq!(lines(b"abcd\r\n", 4), [Line::TooLong]);
        assert_eq!(lines(b"ab\nabcde\n", 4), [text("ab"), Line::TooLong]);
        assert_eq!(lines(b"abcde", 4), [Line::TooLong]);
    }

    #[test]
    fn a_too_long_line_is_read_no_further_than_the_cap() {
        let mut r = std::io::Cursor::new(vec![b'x'; 1 << 20]);
        assert_eq!(read_line_bounded(&mut r, 4).unwrap(), Line::TooLong);
        assert_eq!(r.position(), 5);
    }

    #[test]
    fn invalid_utf8_is_an_error_not_too_long() {
        let mut r = std::io::Cursor::new(b"\xff\n".to_vec());
        let err = read_line_bounded(&mut r, 4).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    }
}

#[cfg(all(test, unix))]
mod transport_tests {
    use super::*;
    use std::os::unix::net::UnixStream;
    use std::time::Duration;

    /// A client that sends one line longer than the cap gets an `invalid`
    /// reply and a closed connection, instead of the console buffering
    /// whatever it sends; the console still serves the next client.
    #[test]
    fn an_overlong_line_closes_the_connection() {
        // Short: macOS caps Unix socket paths at 104 bytes.
        let dir = std::path::PathBuf::from(format!("/tmp/rvipc-{}-long", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("s");
        let _server = Server::start(
            &path,
            Arc::new(AtomicBool::new(false)),
            Arc::new(Mutex::new(Vec::new())),
        )
        .unwrap();

        let mut s = UnixStream::connect(&path).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
        s.write_all(&vec![b'x'; 64 * 1024 * 1024 + 1]).unwrap();
        let mut reply = String::new();
        s.read_to_string(&mut reply)
            .expect("the connection stayed open");
        assert!(reply.contains("line too long"), "got {reply:?}");

        let mut s = UnixStream::connect(&path).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        s.write_all(b"{\"v\":1,\"id\":3,\"op\":\"ping\"}\n")
            .unwrap();
        let mut line = String::new();
        BufReader::new(&s).read_line(&mut line).unwrap();
        assert!(line.contains("\"id\":3"), "got {line:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A subscribed connection is held open by its clone in the subscriber
    /// list, so an overlong line must close it outright, not only stop
    /// reading it.
    #[test]
    fn an_overlong_line_closes_a_subscribed_connection() {
        let dir = std::path::PathBuf::from(format!("/tmp/rvipc-{}-sub", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("s");
        let subscribers = Arc::new(Mutex::new(Vec::new()));
        let _server =
            Server::start(&path, Arc::new(AtomicBool::new(false)), subscribers.clone()).unwrap();

        let mut s = UnixStream::connect(&path).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
        s.write_all(b"{\"v\":1,\"id\":1,\"op\":\"subscribe\"}\n")
            .unwrap();
        let mut r = BufReader::new(s.try_clone().unwrap());
        let mut line = String::new();
        r.read_line(&mut line).unwrap();
        assert!(line.contains("\"ok\""), "got {line:?}");
        // The reply can arrive before the subscriber is registered (#914);
        // wait for the registration so the overlong line hits a subscribed
        // connection.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while subscribers.lock().unwrap().is_empty() {
            assert!(
                std::time::Instant::now() < deadline,
                "subscriber never registered"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(subscribers.lock().unwrap().len(), 1);

        s.write_all(&vec![b'x'; 64 * 1024 * 1024 + 1]).unwrap();
        let mut rest = String::new();
        r.read_to_string(&mut rest)
            .expect("the subscribed connection stayed open");
        assert!(rest.contains("line too long"), "got {rest:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
