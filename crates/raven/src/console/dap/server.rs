//! DAP transport: a local socket the console listens on (a named pipe on
//! Windows; see `local_socket`), speaking the Debug Adapter Protocol's
//! `Content-Length` framing (design §2).
//!
//! One client at a time (a newer connection replaces an older one: VS Code
//! reconnects for each debug session, and the older one's messages are
//! dropped from then on). The reader thread hands every parsed
//! message to the handler; replies and events go through [`Outbox`], whose
//! writer thread owns the socket, so the R thread never blocks on I/O. None
//! of these threads ever touches R.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use crate::console::local_socket::{Listener, Stream};

/// The connection a request arrived on, stamped on it by the reader and
/// copied onto its response: a response is written only to that connection,
/// never to a client that replaced it (its `request_seq` would match one of
/// the new client's own requests).
const CONN: &str = "__raven_conn";

/// Sends messages to the current client (dropped when none is connected).
#[derive(Clone)]
pub struct Outbox {
    tx: mpsc::Sender<Value>,
}

impl Outbox {
    pub fn send(&self, msg: Value) {
        let _ = self.tx.send(msg);
    }

    pub fn event(&self, event: &str, body: Value) {
        self.send(json!({"type": "event", "event": event, "body": body}));
    }

    pub fn respond(&self, req: &Value, body: Value) {
        self.send(json!({
            CONN: req.get(CONN).cloned().unwrap_or(Value::Null),
            "type": "response",
            "request_seq": req.get("seq").cloned().unwrap_or(Value::Null),
            "success": true,
            "command": req.get("command").cloned().unwrap_or(Value::Null),
            "body": body,
        }));
    }

    pub fn fail(&self, req: &Value, message: &str) {
        self.send(json!({
            CONN: req.get(CONN).cloned().unwrap_or(Value::Null),
            "type": "response",
            "request_seq": req.get("seq").cloned().unwrap_or(Value::Null),
            "success": false,
            "command": req.get("command").cloned().unwrap_or(Value::Null),
            "message": message,
            "body": {"error": {"id": 1, "format": message}},
        }));
    }
}

/// Write one framed message.
pub fn write_frame(w: &mut impl Write, msg: &Value) -> std::io::Result<()> {
    let body = serde_json::to_vec(msg).unwrap_or_default();
    write!(w, "Content-Length: {}\r\n\r\n", body.len())?;
    w.write_all(&body)?;
    w.flush()
}

/// How much of a frame [`read_frame_limited`] accepts. Far beyond any real
/// DAP message; they bound what a misbehaving client can make the console
/// buffer.
#[derive(Clone, Copy, Debug)]
pub struct FrameLimits {
    /// Bytes in one header line, its line ending included.
    pub header_line: usize,
    /// Bytes in the whole header section, the blank line included.
    pub header_total: usize,
    /// The largest `Content-Length` accepted.
    pub body: usize,
}

impl FrameLimits {
    pub const DEFAULT: FrameLimits = FrameLimits {
        header_line: 8 * 1024,
        header_total: 64 * 1024,
        body: 64 * 1024 * 1024,
    };
}

/// Read one framed message; `None` at EOF or on a malformed frame.
pub fn read_frame(r: &mut impl BufRead) -> Option<Value> {
    read_frame_limited(r, FrameLimits::DEFAULT)
}

/// [`read_frame`] with explicit limits. A frame past any of them is
/// malformed (`None`, which ends the client's connection): a header line is
/// read no further than its cap, and a `Content-Length` over the body cap is
/// refused before anything is allocated for it.
pub fn read_frame_limited(r: &mut impl BufRead, limits: FrameLimits) -> Option<Value> {
    let mut len: Option<usize> = None;
    let mut header_bytes = 0usize;
    let mut raw = Vec::new();
    loop {
        let cap = limits
            .header_line
            .min(limits.header_total.saturating_sub(header_bytes));
        raw.clear();
        // One byte past the cap tells a line that fits from one that doesn't.
        let n = r
            .by_ref()
            .take(cap as u64 + 1)
            .read_until(b'\n', &mut raw)
            .ok()?;
        if n == 0 || n > cap || raw.last() != Some(&b'\n') {
            return None;
        }
        header_bytes += n;
        let line = std::str::from_utf8(&raw).ok()?;
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            break;
        }
        if let Some(v) = line.strip_prefix("Content-Length:") {
            len = v.trim().parse().ok();
        }
    }
    let len = len?;
    if len > limits.body {
        return None;
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf).ok()?;
    serde_json::from_slice(&buf).ok()
}

/// Listen on `path` (created owner-only, like the IPC socket) and call
/// `on_message` for every message from the client, and `on_close` when the
/// current client goes away: once per client, whether its reader found the
/// connection closed or a write to it failed first. A client that a newer
/// connection replaced gets no `on_close`; the state is the newer one's by
/// then.
pub fn start(
    path: &Path,
    on_message: impl Fn(Value) + Send + Sync + 'static,
    on_close: impl Fn() + Send + Sync + 'static,
) -> std::io::Result<Outbox> {
    let listener = Listener::bind(path)?;

    let (tx, rx) = mpsc::channel::<Value>();
    let current: Arc<Mutex<Option<(u64, Stream)>>> = Arc::new(Mutex::new(None));
    let connection = Arc::new(AtomicU64::new(0));

    let on_message = Arc::new(on_message);
    let on_close = Arc::new(on_close);
    let writer_current = current.clone();
    let writer_on_close = on_close.clone();
    std::thread::Builder::new()
        .name("raven-dap-writer".into())
        .spawn(move || {
            let mut seq: u64 = 1;
            for mut msg in rx {
                let mut g = writer_current.lock().unwrap_or_else(|e| e.into_inner());
                let Some((cid, stream)) = g.as_mut() else {
                    continue;
                };
                if let Some(obj) = msg.as_object_mut() {
                    if let Some(conn) = obj.remove(CONN)
                        && conn.as_u64().is_some_and(|c| c != *cid)
                    {
                        continue;
                    }
                    obj.insert("seq".into(), json!(seq));
                }
                seq += 1;
                if write_frame(stream, &msg).is_err() {
                    // Gone as far as the debugger is concerned, exactly as
                    // when its reader finds the connection closed (which,
                    // no longer current, then reports nothing). Closed for
                    // the client too: its reader here holds the connection
                    // open, and a client that is only slow would go on
                    // believing it has a session.
                    #[cfg(unix)]
                    let _ = stream.shutdown(std::net::Shutdown::Both);
                    *g = None;
                    writer_on_close();
                }
            }
        })?;

    let accept_current = current.clone();
    let accept_connection = connection.clone();
    std::thread::Builder::new()
        .name("raven-dap-accept".into())
        .spawn(move || {
            for stream in listener.incoming() {
                let Ok(reader) = stream.try_clone() else {
                    continue;
                };
                // A client that stops reading must not wedge the writer (and
                // with it the lock a replacement client needs).
                let _ = stream.set_write_timeout(Some(std::time::Duration::from_secs(5)));
                let id = accept_connection.fetch_add(1, Ordering::SeqCst) + 1;
                *accept_current.lock().unwrap_or_else(|e| e.into_inner()) = Some((id, stream));
                let on_message = on_message.clone();
                let on_close = on_close.clone();
                let current = accept_current.clone();
                let _ = std::thread::Builder::new()
                    .name("raven-dap-client".into())
                    .spawn(move || {
                        let mut r = BufReader::new(reader);
                        while let Some(mut msg) = read_frame(&mut r) {
                            if let Some(obj) = msg.as_object_mut() {
                                obj.insert(CONN.into(), json!(id));
                            }
                            // A client replaced by a newer one is gone as far
                            // as the debugger is concerned: its late requests
                            // (typically a `disconnect`) must not act on the
                            // new session's stop, and replies would reach the
                            // new client anyway.
                            // Held across dispatch so no replacement can
                            // connect between the check and the handler
                            // (handlers only queue work; they never block).
                            let g = current.lock().unwrap_or_else(|e| e.into_inner());
                            if g.as_ref().is_none_or(|(cid, _)| *cid != id) {
                                break;
                            }
                            on_message(msg);
                            drop(g);
                        }
                        let mut g = current.lock().unwrap_or_else(|e| e.into_inner());
                        if g.as_ref().is_some_and(|(cid, _)| *cid == id) {
                            *g = None;
                            // Still under the lock: a replacement client
                            // can't connect and configure in between, only
                            // to have this close reset its state.
                            on_close();
                        }
                        drop(g);
                    });
            }
        })?;
    Ok(Outbox { tx })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_round_trip() {
        let mut buf = Vec::new();
        write_frame(&mut buf, &json!({"a": 1, "b": "é"})).unwrap();
        write_frame(&mut buf, &json!({"c": [1, 2]})).unwrap();
        let mut r = std::io::Cursor::new(buf);
        assert_eq!(read_frame(&mut r).unwrap()["b"], "é");
        assert_eq!(read_frame(&mut r).unwrap()["c"][1], 2);
        assert!(read_frame(&mut r).is_none());
    }

    const SMALL: FrameLimits = FrameLimits {
        header_line: 32,
        header_total: 64,
        body: 16,
    };

    /// A declared length past the body cap is refused before the body is
    /// read (or anything allocated for it), even when the body is there.
    #[test]
    fn a_body_over_the_cap_is_refused_before_reading_it() {
        let body = br#"{"a":"123456789"}"#; // 17 bytes
        let head = format!("Content-Length: {}\r\n\r\n", body.len());
        let mut r = std::io::Cursor::new([head.as_bytes(), body].concat());
        assert!(read_frame_limited(&mut r, SMALL).is_none());
        assert_eq!(r.position(), head.len() as u64, "the body was read");
    }

    #[test]
    fn frames_at_every_cap_still_parse() {
        let body = br#"{"a":"12345678"}"#; // 16 bytes: the body cap
        // 32 bytes with its CRLF: the header-line cap.
        let line = format!("Content-Length: {:0>14}\r\n", body.len());
        assert_eq!(line.len(), SMALL.header_line);
        // Header section: 32 + 30 + 2 = 64 bytes, the total cap.
        let filler = format!("X-Filler: {}\r\n", "y".repeat(18));
        let frame = [line.as_bytes(), filler.as_bytes(), b"\r\n", body].concat();
        let mut r = std::io::Cursor::new(frame);
        assert_eq!(read_frame_limited(&mut r, SMALL).unwrap()["a"], "12345678");
    }

    #[test]
    fn a_header_section_over_the_cap_is_refused() {
        // Every line fits the line cap; together they pass the total cap.
        let line = format!("X-Filler: {}\r\n", "y".repeat(18)); // 30 bytes
        let frame = format!("Content-Length: 2\r\n{line}{line}\r\n{{}}");
        let mut r = std::io::Cursor::new(frame.into_bytes());
        assert!(read_frame_limited(&mut r, SMALL).is_none());
    }

    #[test]
    fn a_header_line_over_the_cap_is_refused() {
        let line = format!("Content-Length: {:0>15}\r\n", 2); // 33 bytes
        let frame = format!("{line}\r\n{{}}");
        let mut r = std::io::Cursor::new(frame.into_bytes());
        assert!(read_frame_limited(&mut r, SMALL).is_none());
        assert!(r.position() <= SMALL.header_line as u64 + 1);
    }

    /// A header line that never ends is read only up to the line cap: the
    /// reader gives up instead of buffering whatever the client sends.
    #[test]
    fn an_endless_header_line_is_read_only_up_to_the_cap() {
        let mut r = std::io::Cursor::new(vec![b'A'; 1 << 20]);
        assert!(read_frame(&mut r).is_none());
        assert!(
            r.position() <= 8 * 1024 + 1,
            "read {} bytes of one header line",
            r.position()
        );
    }

    #[cfg(unix)]
    mod transport {
        use super::super::*;
        use std::net::Shutdown;
        use std::os::unix::net::UnixStream;
        use std::sync::atomic::AtomicUsize;
        use std::time::{Duration, Instant};

        /// A server in a scratch directory; how many times it called
        /// `on_close`, and how many messages it dispatched.
        struct Server {
            dir: std::path::PathBuf,
            out: Outbox,
            closes: Arc<AtomicUsize>,
            messages: Arc<AtomicUsize>,
        }

        impl Server {
            fn start(tag: &str) -> Server {
                // Short: macOS caps Unix socket paths at 104 bytes.
                let dir =
                    std::path::PathBuf::from(format!("/tmp/rvdap-{}-{tag}", std::process::id()));
                let _ = std::fs::remove_dir_all(&dir);
                std::fs::create_dir_all(&dir).unwrap();
                let closes = Arc::new(AtomicUsize::new(0));
                let messages = Arc::new(AtomicUsize::new(0));
                let (c, m) = (closes.clone(), messages.clone());
                let out = start(
                    &dir.join("d"),
                    move |_| {
                        m.fetch_add(1, Ordering::SeqCst);
                    },
                    move || {
                        c.fetch_add(1, Ordering::SeqCst);
                    },
                )
                .unwrap();
                Server {
                    dir,
                    out,
                    closes,
                    messages,
                }
            }

            /// A client the server has seen a message from (so it is the
            /// current one).
            fn client(&self) -> UnixStream {
                let before = self.messages.load(Ordering::SeqCst);
                let mut s = UnixStream::connect(self.dir.join("d")).unwrap();
                write_frame(&mut s, &json!({"type": "request", "command": "hello"})).unwrap();
                wait(|| self.messages.load(Ordering::SeqCst) > before);
                s
            }

            fn closes(&self) -> usize {
                self.closes.load(Ordering::SeqCst)
            }
        }

        impl Drop for Server {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.dir);
            }
        }

        fn wait(done: impl Fn() -> bool) {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !done() {
                assert!(Instant::now() < deadline, "timed out");
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        fn settle() {
            std::thread::sleep(Duration::from_millis(200));
        }

        #[test]
        fn a_client_that_closes_is_reported_once() {
            let server = Server::start("eof");
            let client = server.client();
            client.shutdown(Shutdown::Both).unwrap();
            wait(|| server.closes() == 1);
            settle();
            assert_eq!(server.closes(), 1);
        }

        /// A client that stops reading (but stays connected, so its reader
        /// here is still blocked) fails a write once the socket's buffer is
        /// full and the write times out: the writer reports the client
        /// gone, and the reader's later end of file doesn't again.
        #[test]
        fn a_failed_write_reports_the_client_gone_once() {
            let server = Server::start("write");
            let client = server.client();
            client
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            // More than any socket buffer holds.
            for _ in 0..64 {
                server
                    .out
                    .event("output", json!({"output": "x".repeat(64 * 1024)}));
            }
            let deadline = Instant::now() + Duration::from_secs(30);
            while server.closes() == 0 {
                assert!(Instant::now() < deadline, "the write never failed");
                std::thread::sleep(Duration::from_millis(50));
            }
            // The connection is closed for the client as well: what was
            // buffered, then end of file.
            use std::io::Read;
            let mut rest = Vec::new();
            (&client)
                .read_to_end(&mut rest)
                .expect("the dropped client's connection stayed open");
            settle();
            assert_eq!(server.closes(), 1);
        }

        /// A frame past the limits ends that client's connection (reported
        /// like any close); the server goes on accepting clients.
        #[test]
        fn an_oversized_frame_drops_only_that_client() {
            let server = Server::start("big");
            let mut client = server.client();
            client
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            write!(client, "Content-Length: {}\r\n\r\n", 1u64 << 40).unwrap();
            wait(|| server.closes() == 1);
            use std::io::Read;
            let mut rest = Vec::new();
            (&client)
                .read_to_end(&mut rest)
                .expect("the dropped client's connection stayed open");
            let _next = server.client();
        }

        #[test]
        fn a_replaced_client_closing_is_not_reported() {
            let server = Server::start("stale");
            let old = server.client();
            let new = server.client();
            old.shutdown(Shutdown::Both).unwrap();
            settle();
            assert_eq!(server.closes(), 0, "the replacement is still connected");
            new.shutdown(Shutdown::Both).unwrap();
            wait(|| server.closes() == 1);
        }
    }
}
