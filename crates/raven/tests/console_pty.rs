//! End-to-end tests for `raven console`, driven through a pseudo-terminal the
//! way a user's terminal drives it. Each test is skipped (passes vacuously,
//! with a note on stderr) when no R with a shared libR is installed; CI
//! installs `r-base-core` so they run there.
#![cfg(unix)]

use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(20);

fn r_available() -> bool {
    let ok = Command::new("R")
        .arg("RHOME")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|h| {
            let lib = std::path::Path::new(h.trim()).join("lib");
            lib.join("libR.so").exists() || lib.join("libR.dylib").exists()
        })
        .unwrap_or(false);
    if !ok {
        eprintln!("skipping: no R with a shared libR on PATH");
    }
    ok
}

/// Open a pseudo-terminal pair for a console.
///
/// macOS `openpty` fails when called from several threads of one process at
/// once (errno -6, a negated `ENXIO`), and now and then even when serialized,
/// while other processes allocate PTYs (issue #908). Calls are serialized
/// within this test process, and a failed call is retried until `TIMEOUT`. A
/// PTY that never comes still fails the test, with the error.
///
/// Both descriptors are close-on-exec, so no console inherits another
/// console's PTY, or its own master. A console holding its own master never
/// sees its terminal hang up, and outlives a test process that is killed.
/// The returned guard keeps other threads from opening a PTY or spawning a
/// console until the caller has spawned its own; hold it through
/// `Command::spawn`.
fn open_pty(ws: &libc::winsize) -> (MutexGuard<'static, ()>, File, OwnedFd) {
    static OPENPTY: Mutex<()> = Mutex::new(());
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let mut master: libc::c_int = 0;
        let mut slave: libc::c_int = 0;
        let serialized = OPENPTY.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: openpty fills two descriptors; the winsize pointer is
        // valid. The pointer constness of the last two parameters differs
        // between macOS and Linux, hence the casts.
        let rc = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut::<libc::termios>() as _,
                ws as *const libc::winsize as _,
            )
        };
        let err = std::io::Error::last_os_error();
        if rc == 0 {
            for fd in [master, slave] {
                // SAFETY: a descriptor openpty just returned.
                let set = unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
                assert_eq!(set, 0, "FD_CLOEXEC: {}", std::io::Error::last_os_error());
            }
            // SAFETY: both descriptors were just returned by openpty and are
            // owned here.
            return unsafe {
                (
                    serialized,
                    File::from_raw_fd(master),
                    OwnedFd::from_raw_fd(slave),
                )
            };
        }
        drop(serialized);
        assert!(Instant::now() < deadline, "openpty failed: {err}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

struct Console {
    child: Child,
    /// `None` only during drop: closed before reaping the child, because on
    /// macOS a child blocked writing to an unread PTY isn't reaped after
    /// SIGKILL while the master stays open.
    master: Option<File>,
    out: Vec<u8>,
    mark: usize,
}

impl Console {
    fn spawn(extra: &[&str]) -> Console {
        Self::spawn_with(extra, true)
    }

    fn spawn_with(extra: &[&str], no_history: bool) -> Console {
        Self::spawn_env(extra, no_history, &[], None)
    }

    /// Spawn a console with `env` added, in the working directory `cwd`
    /// (this process's when `None`).
    fn spawn_env(
        extra: &[&str],
        no_history: bool,
        env: &[(&str, &str)],
        cwd: Option<&std::path::Path>,
    ) -> Console {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_raven"));
        cmd.arg("console")
            .args(if no_history {
                &["--no-history"][..]
            } else {
                &[][..]
            })
            .args(["--no-save", "--no-restore", "--vanilla", "-q"])
            .args(extra)
            .envs(env.iter().copied());
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }
        Self::spawn_command(cmd, true, libc::SIG_DFL)
    }

    /// Run `cmd` on a new pseudo-terminal, in a session of its own that the
    /// terminal controls or not, with this response to SIGHUP.
    fn spawn_command(mut cmd: Command, controlling: bool, on_hangup: libc::sighandler_t) -> Self {
        let (spawning, master, slave) = open_pty(&libc::winsize {
            ws_row: 30,
            ws_col: 100,
            ws_xpixel: 0,
            ws_ypixel: 0,
        });
        // SAFETY: fcntl on a descriptor we own.
        unsafe {
            let flags = libc::fcntl(master.as_raw_fd(), libc::F_GETFL);
            libc::fcntl(master.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
        cmd.env("TERM", "xterm-256color")
            .env_remove("RAVEN_CONSOLE_BOOTSTRAPPED")
            .stdin(Stdio::from(slave.try_clone().unwrap()))
            .stdout(Stdio::from(slave.try_clone().unwrap()))
            .stderr(Stdio::from(slave));
        // SAFETY: only async-signal-safe calls between fork and exec.
        unsafe {
            cmd.pre_exec(move || {
                libc::signal(libc::SIGHUP, on_hangup);
                libc::setsid();
                if controlling {
                    libc::ioctl(0, libc::TIOCSCTTY as _, 0);
                }
                Ok(())
            });
        }
        let child = cmd.spawn().expect("spawn the console");
        drop(spawning);
        Console {
            child,
            master: Some(master),
            out: Vec::new(),
            mark: 0,
        }
    }

    /// Close the terminal and wait for the process on it to end.
    fn hang_up(&mut self) -> ExitStatus {
        drop(self.master.take());
        let deadline = Instant::now() + TIMEOUT;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            assert!(Instant::now() < deadline, "still running: no terminal");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn m(&mut self) -> &mut File {
        self.master.as_mut().expect("open")
    }

    /// Write all of `bytes`, draining output while the PTY's input buffer
    /// is full (the master is non-blocking).
    fn write(&mut self, mut bytes: &[u8]) {
        let deadline = Instant::now() + TIMEOUT;
        while !bytes.is_empty() {
            match self.m().write(bytes) {
                Ok(n) => bytes = &bytes[n..],
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline =>
                {
                    self.pump();
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(e) => panic!("write to console: {e}"),
            }
        }
    }

    fn pump(&mut self) {
        let mut buf = [0u8; 65536];
        loop {
            match self.m().read(&mut buf) {
                Ok(0) => return,
                Ok(n) => {
                    // Answer cursor-position queries the way a terminal would.
                    if buf[..n].windows(4).any(|w| w == b"\x1b[6n") {
                        let _ = self.m().write_all(b"\x1b[1;1R");
                    }
                    self.out.extend_from_slice(&buf[..n]);
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return,
                Err(_) => return,
            }
        }
    }

    /// Plain text of everything since the last `send`, escapes removed.
    fn since_mark(&self) -> String {
        strip_ansi(&String::from_utf8_lossy(&self.out[self.mark..]))
    }

    fn expect(&mut self, needle: &str) -> String {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            self.pump();
            let text = self.since_mark();
            if text.contains(needle) {
                return text;
            }
            if Instant::now() > deadline {
                panic!("timed out waiting for {needle:?}; output since last input:\n{text}");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Wait until output has been quiet for a moment (the editor settled).
    fn settle(&mut self) {
        let mut last = self.out.len();
        let mut quiet = Instant::now();
        let deadline = Instant::now() + TIMEOUT;
        while quiet.elapsed() < Duration::from_millis(250) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
            self.pump();
            if self.out.len() != last {
                last = self.out.len();
                quiet = Instant::now();
            }
        }
    }

    fn send(&mut self, s: &str) {
        self.settle();
        self.mark = self.out.len();
        self.write(s.as_bytes());
    }

    /// Type a line and press Enter as separate events, as a person would.
    fn line(&mut self, s: &str) {
        self.send(s);
        self.settle();
        self.write(b"\r");
    }
}

impl Drop for Console {
    fn drop(&mut self) {
        let _ = self.child.kill();
        drop(self.master.take());
        let _ = self.child.wait();
    }
}

fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c != '\x1b' {
            out.push(c);
            continue;
        }
        match it.next() {
            Some('[') => {
                while let Some(&n) = it.peek() {
                    it.next();
                    if n.is_ascii_alphabetic() || n == '~' {
                        break;
                    }
                }
            }
            Some(']') => {
                for n in it.by_ref() {
                    if n == '\x07' {
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    out
}

#[test]
fn evaluates_multiline_input_and_recovers_from_errors() {
    if !r_available() {
        return;
    }
    let mut c = Console::spawn(&[]);
    c.expect("> ");
    c.line("1 + 1");
    c.expect("[1] 2");
    // Enter continues incomplete input (R's parser decides), with indent.
    c.line("f <- function(a) {");
    c.line("b <- a * 10");
    c.line("b");
    c.line("}");
    c.line("f(4)");
    c.expect("[1] 40");
    // A multi-line call continues after a trailing comma.
    c.line("d <- data.frame(a = 1,");
    c.line("b = 2)");
    c.line("ncol(d)");
    c.expect("[1] 2");
    // Enter at an empty prompt is an empty line, not EOF.
    c.line("");
    c.line("2 + 2");
    c.expect("[1] 4");
    // A syntax error is reported, never traps the user in continuation.
    c.line("1 +* 2");
    c.expect("unexpected");
    c.line("3 + 3");
    c.expect("[1] 6");
}

#[test]
fn ctrl_c_interrupts_evaluation() {
    if !r_available() {
        return;
    }
    let mut c = Console::spawn(&[]);
    c.expect("> ");
    c.line("Sys.sleep(30); cat('not interrupted\\n')");
    std::thread::sleep(Duration::from_millis(800));
    let started = Instant::now();
    c.send("\x03");
    c.line("cat('alive\\n')");
    let out = c.expect("alive");
    assert!(started.elapsed() < Duration::from_secs(10));
    assert!(!out.contains("not interrupted"), "{out}");
}

#[test]
fn nested_prompts_get_their_own_input() {
    if !r_available() {
        return;
    }
    let mut c = Console::spawn(&[]);
    c.expect("> ");
    c.line("x <- readline('Name? ')");
    c.expect("Name? ");
    c.line("bob");
    c.line("cat(toupper(x), '\\n')");
    c.expect("BOB");
    c.line("g <- function() { y <- 5; browser(); y * 2 }");
    c.line("g()");
    c.expect("Browse[1]>");
    c.line("y");
    c.expect("[1] 5");
    c.line("c");
    c.expect("[1] 10");
}

fn request(socket: &std::path::Path, msg: serde_json::Value) -> Vec<String> {
    request_with_timeout(socket, msg, TIMEOUT)
}

fn request_with_timeout(
    socket: &std::path::Path,
    msg: serde_json::Value,
    timeout: Duration,
) -> Vec<String> {
    let s = UnixStream::connect(socket).expect("connect");
    s.set_read_timeout(Some(timeout)).unwrap();
    let mut w = s.try_clone().unwrap();
    writeln!(w, "{msg}").unwrap();
    let mut statuses = Vec::new();
    for line in BufReader::new(s).lines() {
        // A read timeout ends the exchange (the request is still running).
        let Ok(line) = line else { break };
        let v: serde_json::Value = serde_json::from_str(&line).unwrap();
        let st = v["status"].as_str().unwrap_or_default().to_string();
        let more = st == "queued";
        statuses.push(st);
        if !more {
            break;
        }
    }
    statuses
}

#[test]
fn socket_runs_code_and_stops_at_the_first_error() {
    if !r_available() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("s");
    let mut c = Console::spawn(&["--ipc", sock.to_str().unwrap()]);
    c.expect("> ");
    // Half-typed input survives a request from the editor.
    c.send("half");
    c.settle();
    c.mark = c.out.len();
    let st = request(
        &sock,
        serde_json::json!({"v": 1, "id": 1, "op": "execute", "code": "x <- 6:8\nsum(x)"}),
    );
    assert_eq!(st, ["queued", "done"]);
    let out = c.expect("[1] 21");
    assert!(out.contains("x <- 6:8"), "request is echoed: {out}");
    c.expect("half");
    c.send("\x15"); // Ctrl-U: drop the restored text

    c.mark = c.out.len();
    let st = request(
        &sock,
        serde_json::json!({"v": 1, "id": 2, "op": "execute", "code": "stop('first fails')\ncat('must not run\\n')"}),
    );
    assert_eq!(st, ["queued", "error"]);
    let out = c.expect("first fails");
    c.settle();
    assert!(!c.since_mark().contains("must not run"), "{out}");

    // Interrupt a long-running request from the editor.
    c.settle();
    c.mark = c.out.len();
    let sock2 = sock.clone();
    let long = std::thread::spawn(move || {
        request(
            &sock2,
            serde_json::json!({"v": 1, "id": 3, "op": "execute", "code": "Sys.sleep(30)"}),
        )
    });
    // Interrupt only once R is running the request (echoed at the prompt).
    c.expect("Sys.sleep(30)");
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        request(
            &sock,
            serde_json::json!({"v": 1, "id": 4, "op": "interrupt"})
        ),
        ["ok"]
    );
    assert_eq!(long.join().unwrap(), ["queued", "error"]);
}

fn later_available() -> bool {
    let ok = Command::new("Rscript")
        .args([
            "-e",
            "quit(status = !requireNamespace('later', quietly = TRUE))",
        ])
        .status()
        .is_ok_and(|s| s.success());
    if !ok {
        eprintln!("skipping: R package 'later' not installed");
    }
    ok
}

#[test]
fn event_loop_runs_while_idle() {
    if !r_available() {
        return;
    }
    if !later_available() {
        return;
    }
    let mut c = Console::spawn(&[]);
    c.expect("> ");
    // Long enough that the callback fires after typing has started.
    c.line("later::later(function() cat('fired\\n'), 2)");
    c.send("abc"); // typing in progress when the callback fires
    c.expect("fired");
}

#[test]
fn long_plain_input_is_delivered_whole() {
    if !r_available() {
        return;
    }
    // Longer than R's 4096-byte console buffer: must arrive intact, in pieces.
    let mut c = Console::spawn(&[]);
    c.expect("> ");
    c.line("x <- readline('> ')");
    c.settle();
    c.line(&"a".repeat(6000));
    c.line("cat(nchar(x), '\\n')");
    c.expect("6000");
}

#[test]
fn sent_lines_wait_while_a_browser_they_opened_runs() {
    if !r_available() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("s");
    let mut c = Console::spawn(&["--ipc", sock.to_str().unwrap()]);
    c.expect("> ");
    c.line("f <- function() { browser(); invisible(1) }");
    c.settle();
    c.mark = c.out.len();
    // `n` would be a debugger command if it were fed to the browser.
    let code = "f()\nn <- 42\ncat('after', n, '\\n')";
    let st = request_with_timeout(
        &sock,
        serde_json::json!({"v": 1, "id": 1, "op": "execute", "code": code}),
        Duration::from_secs(3),
    );
    assert_eq!(st, ["queued"], "request stays open while the browser runs");
    c.expect("Browse[1]>");
    c.settle();
    assert!(!c.since_mark().contains("after"), "{}", c.since_mark());
    c.line("c");
    c.expect("after 42");
}

#[test]
fn quitting_a_browser_drops_the_rest_of_a_sent_block() {
    if !r_available() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("s");
    let mut c = Console::spawn(&["--ipc", sock.to_str().unwrap()]);
    c.expect("> ");
    c.line("f <- function() { browser(); invisible(1) }");
    c.settle();
    let sock2 = sock.clone();
    let req = std::thread::spawn(move || {
        request(
            &sock2,
            serde_json::json!({"v": 1, "id": 1, "op": "execute", "code": "f()\ncat('after\\n')"}),
        )
    });
    c.expect("Browse[1]>");
    c.mark = c.out.len();
    c.line("Q");
    assert_eq!(req.join().unwrap(), ["queued", "error"]);
    c.line("cat('next\\n')");
    c.expect("next");
    assert!(!c.since_mark().contains("after"), "{}", c.since_mark());
}

#[test]
fn a_request_that_opens_a_browser_is_done_only_when_it_returns() {
    if !r_available() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("s");
    let mut c = Console::spawn(&["--ipc", sock.to_str().unwrap()]);
    c.expect("> ");
    let st = request_with_timeout(
        &sock,
        serde_json::json!({"v": 1, "id": 1, "op": "execute", "code": "browser()"}),
        Duration::from_secs(3),
    );
    assert_eq!(st, ["queued"], "not done while paused in the browser");
    c.expect("Browse[1]>");
}

#[test]
fn rapid_dependent_sends_run_in_order() {
    if !r_available() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("s");
    let mut c = Console::spawn(&["--ipc", sock.to_str().unwrap()]);
    c.expect("> ");
    // What the extension does: each send waits for the previous `queued`.
    for i in 0..20 {
        let code = if i == 0 {
            "acc <- ''".to_string()
        } else {
            format!("acc <- paste0(acc, {})", i % 10)
        };
        // Wait for `queued` (as the extension does), then hang up without
        // waiting for `done`.
        let stream = UnixStream::connect(&sock).expect("connect");
        stream.set_read_timeout(Some(TIMEOUT)).unwrap();
        let mut w = stream.try_clone().unwrap();
        writeln!(
            w,
            "{}",
            serde_json::json!({"v": 1, "id": i, "op": "execute", "code": code})
        )
        .unwrap();
        let mut first = String::new();
        BufReader::new(stream).read_line(&mut first).unwrap();
        let v: serde_json::Value = serde_json::from_str(&first).unwrap();
        assert_eq!(v["status"], "queued");
    }
    c.line("cat(acc, '\\n')");
    c.expect("1234567890123456789");
}

#[test]
fn socket_interrupt_works_after_a_readline_answer() {
    if !r_available() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("s");
    let mut c = Console::spawn(&["--ipc", sock.to_str().unwrap()]);
    c.expect("> ");
    c.line("x <- readline('go? '); Sys.sleep(30); cat('slept\\n')");
    c.expect("go? ");
    c.line("y");
    std::thread::sleep(Duration::from_millis(800));
    assert_eq!(
        request(
            &sock,
            serde_json::json!({"v": 1, "id": 9, "op": "interrupt"})
        ),
        ["ok"]
    );
    c.mark = c.out.len();
    c.line("cat('alive\\n')");
    let out = c.expect("alive");
    assert!(!out.contains("slept"), "{out}");
}

#[test]
fn output_right_before_quit_is_not_lost() {
    if !r_available() {
        return;
    }
    let mut c = Console::spawn(&[]);
    c.expect("> ");
    c.line("cat('LAST', 'LINE\\n', sep = ''); q('no')");
    c.expect("LASTLINE");
}

#[test]
fn r_output_and_child_process_output_stay_in_order() {
    if !r_available() {
        return;
    }
    // The background flusher is slowed down so that only the synchronous
    // flush before a child starts (R_Busy on macOS, the system() wrapper on
    // Linux) can keep the order; a timing-based pass would prove nothing.
    let mut c = Console::spawn_env(
        &[],
        true,
        &[("RAVEN_CONSOLE_TEST_FLUSH_DELAY_MS", "500")],
        None,
    );
    c.expect("> ");
    c.line("cat('BEFORE\\n'); system(\"printf 'CHILD\\\\n'\"); cat('AFTER\\n')");
    let out = c.expect("AFTER");
    let (b, ch, a) = (
        out.find("BEFORE\r\n").or(out.rfind("BEFORE")),
        out.rfind("CHILD"),
        out.rfind("AFTER"),
    );
    assert!(b < ch && ch < a, "order: {out}");

    // Several quick writes before each child: the later ones are buffered as
    // a burst and must still reach the terminal before the child's output.
    c.line(
        "for (i in 1:30) { cat(paste0('A', i, '\\n')); cat(paste0('B', i, '\\n')); \
         system(paste0('echo C', i)); system2('echo', paste0('D', i)) }; cat('LOOPDONE\\n')",
    );
    let out = c.expect("LOOPDONE\r\n");
    let shown: Vec<&str> = out
        .lines()
        .map(str::trim)
        .filter(|l| l.len() > 1 && l[1..].parse::<u32>().is_ok())
        .collect();
    let expected: Vec<String> = (1..=30)
        .flat_map(|i| {
            [
                format!("A{i}"),
                format!("B{i}"),
                format!("C{i}"),
                format!("D{i}"),
            ]
        })
        .collect();
    assert_eq!(shown, expected, "order: {out}");
}

#[test]
fn idle_output_is_visible_and_ordered_while_editing() {
    if !r_available() || !later_available() {
        return;
    }
    let mut c = Console::spawn(&[]);
    c.expect("> ");
    // A partial line made visible with flush.console(), then a flood.
    c.line("later::later(function() { cat('PROGRESS 50%'); flush.console() }, 1)");
    c.send("abc");
    c.expect("PROGRESS 50%");
    c.send("\x15");
    c.line("later::later(function() for (i in 1:5000) cat('L', i, '\\n'), 0.5)");
    c.send("x");
    c.expect("L 5000");
    c.settle();
    let out = c.since_mark();
    let nums: Vec<u32> = out
        .lines()
        // What the terminal shows on each line: the text after the last
        // carriage return (reedline redraws the prompt between messages).
        .map(|l| l.trim_end().rsplit('\r').next().unwrap_or(""))
        .filter_map(|l| {
            l.trim()
                .strip_prefix("L ")
                .and_then(|n| n.trim().parse().ok())
        })
        .collect();
    let missing: Vec<u32> = (1..=5000).filter(|n| !nums.contains(n)).collect();
    assert!(missing.is_empty(), "missing lines {missing:?}");
    assert!(nums.windows(2).all(|w| w[0] < w[1]), "in order");
}

#[test]
fn history_survives_quit_and_restart() {
    if !r_available() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let hist = dir.path().join("history");
    let hist_arg = hist.to_str().unwrap();
    {
        let mut c = Console::spawn_with(&["--history-file", hist_arg], false);
        c.expect("> ");
        c.line("remember_me <- 123");
        c.line("q()");
        let deadline = Instant::now() + TIMEOUT;
        while c.child.try_wait().unwrap().is_none() && Instant::now() < deadline {
            c.pump();
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    let saved = std::fs::read_to_string(&hist).unwrap_or_default();
    assert!(
        saved.contains("remember_me <- 123"),
        "history file: {saved:?}"
    );
}

#[test]
fn history_suggestion_is_dim_and_underlined_in_the_text_color() {
    if !r_available() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let hist = dir.path().join("history");
    let mut c = Console::spawn_with(&["--history-file", hist.to_str().unwrap()], false);
    c.expect("> ");
    // Typed here, so it is this folder's entry (a line seeded into the
    // history file has no folder and is suggested nowhere).
    c.line("summary(x)  # seeded");
    c.expect("> ");
    c.send("summ");
    c.expect("ary(x)  # seeded");
    c.settle();
    // The suggestion is drawn dim and underlined; it was bright black (`90`),
    // the background color in Solarized.
    let raw = String::from_utf8_lossy(&c.out[c.mark..]).into_owned();
    assert!(raw.contains("\x1b[2;4mary(x)  # seeded"), "{raw:?}");
    assert!(!raw.contains("\x1b[90m"), "{raw:?}");
}

#[test]
fn history_suggestion_stops_at_the_end_of_the_line() {
    if !r_available() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let hist = dir.path().join("history");
    let mut c = Console::spawn_with(&["--history-file", hist.to_str().unwrap()], false);
    c.expect("> ");
    c.line("a <- function() 42");
    // One two-line entry, typed in this folder: `print(a(` then `))`.
    c.line("print(a(");
    c.expect("+ ");
    c.line("))");
    c.expect("[1] 42");
    c.send("p");
    let drawn = c.expect("rint(a(");
    c.settle();
    // The entry's second line is not drawn under the input, where it read as
    // text the console had inserted.
    assert!(!c.since_mark().contains("))"), "{drawn:?}");
    // Right accepts what was shown, and no more.
    c.send("\x1b[C");
    c.settle();
    assert!(!c.since_mark().contains("))"), "{:?}", c.since_mark());
    // On the continuation line, the entry's next line is suggested.
    c.send("\r");
    c.expect("))");
    assert_eq!(style_of(&c, "))"), ["2;4"]);
}

/// Type `prefix` and check that no suggestion containing `absent` is drawn
/// once the editor settles; then clear the line.
fn assert_no_suggestion(c: &mut Console, prefix: &str, absent: &str) {
    c.send(prefix);
    c.expect(prefix);
    c.settle();
    assert!(!c.since_mark().contains(absent), "{:?}", c.since_mark());
    c.send("\x15");
}

/// Type `prefix`, wait for `rest` to be suggested, then clear the line.
fn assert_suggests(c: &mut Console, prefix: &str, rest: &str) {
    c.send(prefix);
    c.expect(rest);
    c.send("\x15");
}

fn quit(mut c: Console) {
    c.line("q()");
    let deadline = Instant::now() + TIMEOUT;
    while c.child.try_wait().unwrap().is_none() && Instant::now() < deadline {
        c.pump();
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn history_suggestion_comes_from_the_current_folder() {
    if !r_available() {
        return;
    }
    let (a, b, h) = (
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
    );
    // The paths R reports, with symlinks resolved (`/var` is `/private/var`
    // on macOS).
    let a_path = a.path().canonicalize().unwrap();
    let b_path = b.path().canonicalize().unwrap();
    let (a_str, b_str) = (a_path.to_str().unwrap(), b_path.to_str().unwrap());
    let hist = h.path().join("history");
    let hist_arg = hist.to_str().unwrap();
    // An entry from before folders were recorded.
    std::fs::write(&hist, "legacy_entry <- 0\n").unwrap();
    let spawn_in = |dir: &std::path::Path| {
        let mut c = Console::spawn_env(&["--history-file", hist_arg], false, &[], Some(dir));
        c.expect("> ");
        c
    };

    let mut c = spawn_in(&a_path);
    // An entry with no folder is suggested nowhere, but Up recalls it.
    assert_no_suggestion(&mut c, "legacy_e", "ntry");
    c.send("legacy_e");
    c.send("\x1b[A");
    c.expect("legacy_entry <- 0");
    // Submitted again here, it is this folder's, though the history file
    // already ends with it.
    c.send("\r");
    assert_suggests(&mut c, "legacy_e", "ntry <- 0");
    c.line("folder_a_only <- 1");
    quit(c);
    // The history file keeps bare entries; the folders are in a file beside it.
    let saved = std::fs::read_to_string(&hist).unwrap_or_default();
    assert!(
        saved.lines().any(|l| l == "folder_a_only <- 1"),
        "history file: {saved:?}"
    );
    assert!(
        h.path().join("history.folders").exists(),
        "no folder record"
    );

    let mut c = spawn_in(&b_path);
    // Another folder: no suggestion from folder A, but Up searches every folder.
    assert_no_suggestion(&mut c, "folder_a", "_only");
    c.send("folder_a");
    c.send("\x1b[A");
    c.expect("folder_a_only <- 1");
    c.send("\x15");
    // The suggestion follows `setwd()`.
    c.line(&format!("setwd({a_str:?})"));
    assert_suggests(&mut c, "folder_a", "_only <- 1");
    // So does recording: this entry is folder A's.
    c.line("folder_a_second <- 2");
    quit(c);

    let mut c = spawn_in(&a_path);
    assert_suggests(&mut c, "folder_a_sec", "ond <- 2");
    // The `setwd()` that moved the last console here was typed in B.
    assert_no_suggestion(&mut c, "setwd(", a_str);
    c.line(&format!("setwd({b_str:?})"));
    assert_no_suggestion(&mut c, "folder_a_sec", "ond");
    assert_suggests(&mut c, "setwd(", &format!("{a_str:?})")[1..]);
}

#[test]
fn a_request_can_finish_an_expression_an_earlier_one_started() {
    if !r_available() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("s");
    let mut c = Console::spawn(&["--ipc", sock.to_str().unwrap()]);
    c.expect("> ");
    // Ctrl+Enter through a pipeline, one line at a time.
    let st = request(
        &sock,
        serde_json::json!({"v": 1, "id": 1, "op": "execute", "code": "x <- c(1, 2, 3) |>"}),
    );
    assert_eq!(st, ["queued", "done"]);
    let st = request(
        &sock,
        serde_json::json!({"v": 1, "id": 2, "op": "execute", "code": "  sum()"}),
    );
    assert_eq!(st, ["queued", "done"]);
    c.line("x");
    c.expect("[1] 6");
}

#[test]
fn enter_in_a_burst_still_opens_a_block() {
    if !r_available() {
        return;
    }
    // Keys arriving faster than repaints (type-ahead): one write.
    let mut c = Console::spawn(&[]);
    c.expect("> ");
    c.send("f <- function(a) {\r");
    c.settle();
    c.line("a * 10");
    c.line("}");
    c.line("f(4)");
    c.expect("[1] 40");
}

#[test]
fn ctrl_c_at_readline_and_continuation_prompts_interrupts() {
    if !r_available() {
        return;
    }
    let mut c = Console::spawn(&[]);
    c.expect("> ");
    c.line("answer_xyz <- readline('name: ')");
    c.expect("name: ");
    c.settle();
    c.send("\x03");
    c.line("cat('exists:', exists('answer_xyz'), '\\n')");
    c.expect("exists: FALSE");
    // At `+ `, Ctrl-C abandons the unfinished expression.
    c.line("1 +");
    c.settle();
    c.send("\x03");
    c.line("2 + 2");
    c.expect("[1] 4");
}

#[test]
fn falls_back_to_plain_r_when_it_cannot_embed() {
    if !r_available() {
        return;
    }
    let mut c = Console::spawn(&["--r-home", "/nonexistent/R"]);
    c.expect("starting plain R");
    c.expect("> ");
    c.line("1 + 1");
    c.expect("[1] 2");
}

#[test]
fn forked_workers_output_reaches_the_terminal() {
    if !r_available() {
        return;
    }
    // Each forked worker inherits the output buffer but not the thread that
    // drains it; everything a worker writes must still appear, exactly once.
    let mut c = Console::spawn(&[]);
    c.expect("> ");
    c.line(
        "invisible(parallel::mclapply(1:2, function(i) { \
         cat(sprintf('worker %d first\\n', i)); cat(sprintf('worker %d last\\n', i)) }, \
         mc.cores = 2)); cat('ALL', 'DONE\\n', sep = '')",
    );
    let out = c.expect("ALLDONE");
    let all = strip_ansi(&String::from_utf8_lossy(&c.out));
    assert!(!all.contains("starting plain R"), "{all}");
    for i in 1..=2 {
        for w in ["first", "last"] {
            let line = format!("worker {i} {w}");
            assert_eq!(out.matches(&line).count(), 1, "{line:?} in: {out}");
        }
    }
}

impl Console {
    /// Wait for the console process to exit on its own.
    fn wait_exit(&mut self) -> std::process::ExitStatus {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            self.pump();
            if let Some(status) = self.child.try_wait().expect("try_wait") {
                self.pump();
                return status;
            }
            if Instant::now() > deadline {
                panic!(
                    "console did not exit; output:\n{}",
                    strip_ansi(&String::from_utf8_lossy(&self.out))
                );
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// A console with no history or profiles, for the tests of closing terminals.
fn bare_console() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_raven"));
    cmd.args(["console", "--no-history", "--vanilla", "-q"]);
    cmd
}

/// Whether process `pid` runs (one that ended but wasn't reaped does not).
fn runs(pid: &str) -> bool {
    let ps = Command::new("ps").args(["-o", "stat=", "-p", pid]).output();
    let stat = String::from_utf8(ps.expect("ps").stdout).unwrap();
    !stat.trim().is_empty() && !stat.trim().starts_with('Z')
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + TIMEOUT;
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Only a controlling terminal sends SIGHUP when it closes. Without one, the
/// console used to retry reading it for ever, at full speed (issue #917).
#[test]
fn closing_a_terminal_that_does_not_control_the_console_hangs_it_up() {
    if !r_available() {
        return;
    }
    std::thread::scope(|s| {
        for (code, shows) in [
            ("", "> "),
            ("readline(paste0('Name', '? '))", "Name? "),
            ("browser()", "Browse[1]> "),
            ("{ cat('bu', 'sy', sep = ''); Sys.sleep(60) }", "busy"),
        ] {
            s.spawn(move || {
                let mut c = Console::spawn_command(bare_console(), false, libc::SIG_DFL);
                c.expect("> ");
                // A forked worker ends with the console, as it does when a
                // controlling terminal closes.
                c.line("p <- parallel::mcparallel(Sys.sleep(60)); cat('fork', p$pid, 'ed')");
                let out = c.expect("ed> ");
                let worker = out.rsplit("fork ").next().unwrap();
                let worker = worker.split(' ').next().unwrap().to_string();
                assert!(runs(&worker), "{worker:?}");
                c.line(code);
                c.expect(shows);
                c.settle();
                let status = c.hang_up();
                assert_eq!(status.signal(), Some(libc::SIGHUP), "{code:?}: {status}");
                wait_until("the worker to end", || !runs(&worker));
            });
        }
    });
}

/// With SIGHUP ignored (`nohup`), a closed terminal is the end of R's input:
/// R finishes what it runs and ends normally, as plain R does.
#[test]
fn a_console_that_ignores_sighup_ends_normally_without_its_terminal() {
    if !r_available() {
        return;
    }
    std::thread::scope(|s| {
        for (controlling, code, shows) in [
            (true, "", "> "),
            (false, "", "> "),
            (true, "x <- readline(paste0('Name', '? '))", "Name? "),
            (true, "browser()", "Browse[1]> "),
            (
                true,
                "{ cat('bu', 'sy', sep = ''); Sys.sleep(2); finished <- TRUE }",
                "busy",
            ),
        ] {
            s.spawn(move || {
                let dir = tempfile::tempdir().unwrap();
                let mut cmd = bare_console();
                cmd.env("RAVEN_TEST_DIR", dir.path());
                let mut c = Console::spawn_command(cmd, controlling, libc::SIG_IGN);
                c.expect("> ");
                c.line(
                    ".Last <- function() writeLines(paste('last', exists('finished')), \
                     file.path(Sys.getenv('RAVEN_TEST_DIR'), 'last'))",
                );
                c.line(code);
                c.expect(shows);
                c.settle();
                let status = c.hang_up();
                assert_eq!(status.code(), Some(0), "{code:?}: {status}");
                let last = std::fs::read_to_string(dir.path().join("last")).unwrap_or_default();
                let finished = code.contains("finished");
                let want = format!("last {}", if finished { "TRUE" } else { "FALSE" });
                assert_eq!(last.trim(), want, "{code:?}");
            });
        }
    });
}

/// A calculation sent to the background and disowned outlives its terminal:
/// nobody sends that console a SIGHUP, so it must not send itself one.
#[test]
fn a_disowned_console_finishes_its_work_after_the_terminal_closes() {
    if !r_available() || Command::new("bash").arg("--version").output().is_err() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let mut cmd = Command::new("bash");
    cmd.args(["--norc", "--noprofile", "-i"])
        .env("RAVEN", env!("CARGO_BIN_EXE_raven"))
        .env("RAVEN_TEST_DIR", dir.path());
    let mut c = Console::spawn_command(cmd, true, libc::SIG_DFL);
    c.expect("$ ");
    c.line("\"$RAVEN\" console --no-history --vanilla -q");
    c.expect("> ");
    c.line("at <- function(f) file.path(Sys.getenv('RAVEN_TEST_DIR'), f)");
    c.line("cat(Sys.getpid(), file = at('pid'))");
    // Bounded, so a failed test leaves no process behind.
    c.line(
        "{ cat('bu', 'sy', sep = ''); for (i in 1:600) if (!file.exists(at('go'))) \
         Sys.sleep(0.1); file.create(at('done')) }",
    );
    c.expect("busy");
    c.send("\x1a");
    c.expect("Stopped");
    c.line("bg");
    c.line("disown; echo dis$((1 + 1))owned");
    c.expect("dis2owned");
    let pid = std::fs::read_to_string(dir.path().join("pid")).unwrap();
    c.hang_up();
    // Longer than the console waits for a SIGHUP before it ends its input.
    std::thread::sleep(Duration::from_millis(1500));
    assert!(runs(&pid), "the calculation was killed");
    std::fs::write(dir.path().join("go"), "").unwrap();
    wait_until("the calculation", || dir.path().join("done").exists());
    wait_until("the console to end", || !runs(&pid));
}

/// What is not a hang-up: a resize, a stop and continue, input R hasn't read.
#[test]
fn a_console_without_a_controlling_terminal_survives_everything_but_a_hangup() {
    if !r_available() {
        return;
    }
    let mut c = Console::spawn_command(bare_console(), false, libc::SIG_DFL);
    c.expect("> ");
    c.settle();
    let pid = c.child.id() as libc::pid_t;
    for rows in 20..30 {
        let ws = libc::winsize {
            ws_row: rows,
            ws_col: 90,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: a valid winsize for a terminal we own, and our own child.
        unsafe {
            libc::ioctl(c.m().as_raw_fd(), libc::TIOCSWINSZ as _, &ws);
            libc::kill(pid, libc::SIGWINCH);
        }
        c.pump();
    }
    // SAFETY: our own child.
    unsafe { libc::kill(pid, libc::SIGSTOP) };
    std::thread::sleep(Duration::from_millis(300));
    // SAFETY: as above.
    unsafe { libc::kill(pid, libc::SIGCONT) };
    c.line("Sys.sleep(1.5)");
    c.write(b"cat('st', 'ill here', sep = '')\r");
    c.expect("still here");
}

#[test]
fn expression_and_file_arguments_run_and_exit() {
    if !r_available() {
        return;
    }
    let mut c = Console::spawn(&["-e", "cat('EXPR', 'RAN\\n', sep = '')"]);
    assert!(c.wait_exit().success());
    let out = c.since_mark();
    assert!(out.contains("EXPRRAN"), "{out}");

    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("script.R");
    std::fs::write(&script, "cat('FILE', 'RAN\\n', sep = '')\n").unwrap();
    let path = script.to_str().unwrap();
    let file_arg = format!("--file={path}");
    for args in [vec!["-f", path], vec![file_arg.as_str()]] {
        let mut c = Console::spawn(&args);
        assert!(c.wait_exit().success());
        let out = c.since_mark();
        assert!(out.contains("FILERAN"), "{args:?}: {out}");
    }
}

#[test]
fn program_arguments_reach_r_unchanged() {
    if !r_available() {
        return;
    }
    let mut c = Console::spawn(&["--args", "--help", "--untrusted", "--untrusted=true", "x"]);
    c.expect("> ");
    c.line("cat(commandArgs(TRUE), 'END\\n', sep = '|')");
    let out = c.expect("|END");
    assert!(
        out.contains("--help|--untrusted|--untrusted=true|x|END"),
        "{out}"
    );
}

/// The SGR parameters in effect where `text` is last drawn in everything
/// since the last `send`: every SGR between the last reset before it and its
/// first character. `text` is matched against the visible text, so escapes
/// inside it do not stop a match. Each style is checked where its text is on
/// screen, because reedline repaints emit colors (an empty indicator's, say)
/// in other places too.
fn style_of(c: &Console, text: &str) -> Vec<String> {
    let raw = String::from_utf8_lossy(&c.out[c.mark..]).into_owned();
    let mut visible = String::new();
    // SGR parameters in effect at each byte of `visible`.
    let mut active: Vec<String> = Vec::new();
    let mut at = Vec::new();
    let mut it = raw.chars().peekable();
    while let Some(ch) = it.next() {
        if ch != '\x1b' {
            visible.push(ch);
            at.extend(std::iter::repeat_n(active.clone(), ch.len_utf8()));
            continue;
        }
        match it.next() {
            Some('[') => {
                let mut params = String::new();
                for n in it.by_ref() {
                    if n.is_ascii_alphabetic() || n == '~' {
                        if n == 'm' {
                            if params.is_empty() || params == "0" {
                                active.clear();
                            } else {
                                active.push(params.clone());
                            }
                        }
                        break;
                    }
                    params.push(n);
                }
            }
            Some(']') => {
                for n in it.by_ref() {
                    if n == '\x07' {
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    let Some(found) = visible.rfind(text) else {
        panic!("{text:?} not drawn; output since last input:\n{visible}");
    };
    at[found].clone()
}

#[test]
fn readline_answer_is_unstyled() {
    if !r_available() {
        return;
    }
    let mut c = Console::spawn(&[]);
    c.expect("> ");
    // The prompt is built at run time, so `Name? ` appears only once R asks.
    c.line("x <- readline(paste0('Name', '? '))");
    c.expect("Name? ");
    c.send("bobby 42");
    c.expect("bobby 42");
    c.settle();
    // Was white (`37`), invisible on a light background.
    assert_eq!(style_of(&c, "bobby 42"), Vec::<String>::new());
    c.write(b"\r");
    c.line("cat(toupper(x), '\\n')");
    c.expect("BOBBY 42");
}

#[test]
fn vi_selection_is_reverse_video() {
    if !r_available() {
        return;
    }
    let mut c = Console::spawn(&["--edit-mode", "vi"]);
    c.expect("> ");
    c.send("abc <- 123  # sel");
    c.expect("# sel");
    // Separate events, so Esc is not read as Alt with the next key.
    c.send("\x1b");
    c.send("v");
    c.send("bbb");
    c.settle();
    // Was a bright-white background (`107`) under unchanged text.
    assert_eq!(style_of(&c, "123  # sel"), ["7"]);
}

#[test]
fn selected_completion_prefix_is_not_green() {
    if !r_available() {
        return;
    }
    let mut c = Console::spawn(&[]);
    c.expect("> ");
    c.line("zqxab1 <- 1; zqxab2 <- 2");
    c.send("zqx");
    c.expect("zqx");
    c.send("\t");
    c.expect("zqxab2");
    c.settle();
    // The selected row's matching prefix: bold, underlined and reversed,
    // after the row's own reverse. Was `1;4;7;32`.
    let style = style_of(&c, "zqxab1");
    assert_eq!(style.last().map(String::as_str), Some("1;4;7"), "{style:?}");
    assert!(
        !style.iter().any(|p| p.split(';').any(|n| n == "32")),
        "{style:?}"
    );
}

/// Completion inside a call answers as R's own completer does, over
/// user-redefined generics, S4, masks and hostile packages, without listing
/// every attached package once per method. The fixture has the cases; it also
/// fails on a version of R whose completer the fast way no longer fits.
#[test]
fn argument_completion_matches_r() {
    if !r_available() {
        return;
    }
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let out = Command::new("R")
        .args(["--vanilla", "--no-echo", "-f"])
        .arg(root.join("tests/fixtures/console/argument_completion.R"))
        .arg("--args")
        .arg(root.join("src/console/helpers.R"))
        .output()
        .expect("run R");
    let text = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(text.contains("differences: 0"), "{text}\n{stderr}");
    let listed: Vec<u32> = text
        .lines()
        .find_map(|l| l.strip_prefix("listed: "))
        .expect("a count")
        .split_whitespace()
        .filter_map(|w| w.parse().ok())
        .collect();
    let [calls, frames] = listed[..] else {
        panic!("{text}")
    };
    // methods() and the names completed in the same call list each once.
    assert!(calls <= 3 * frames, "{calls} listings of {frames} frames");
}

/// Keys typed while the completion menu is open reuse the argument names
/// looked up for the first. Counts calls to `args()`, which R's completer
/// makes once per function whose arguments it looks up.
#[test]
fn argument_names_are_kept_while_the_menu_is_open() {
    if !r_available() {
        return;
    }
    let mut c = Console::spawn(&[]);
    c.expect("> ");
    c.line(
        "looked <- 0; counted <- args; body(counted) <- bquote({ \
         assign('looked', get('looked', envir = globalenv()) + 1, envir = globalenv()); .(body(args)) }); \
         unlockBinding('args', baseenv()); assign('args', counted, envir = baseenv())",
    );
    c.send("print(");
    c.send("\t");
    c.expect("digits");
    // Leave the menu, then the line.
    c.send("\x1b");
    c.send("\x03");
    c.line("first <- looked; cat('looked', 'up', first, '\\n')");
    let text = c.expect("looked up ");
    assert!(!text.contains("looked up 0 "), "{text}");
    c.send("print(");
    c.send("\t");
    c.expect("digits");
    for key in ["d", "i", "g"] {
        c.send(key);
        c.expect("digits");
    }
    c.send("\x1b");
    c.send("\x03");
    c.line("cat('kept', (looked - first) < 1.5 * first, looked, '\\n')");
    let text = c.expect("kept ");
    assert!(text.contains("kept TRUE"), "{text}");
}

/// R code that runs while the completion menu is open (here a timer) can
/// change any function, so the next key looks arguments up again.
#[test]
fn argument_names_follow_code_run_while_the_menu_is_open() {
    if !r_available() {
        return;
    }
    // `later` wakes R's input handlers, Tcl its polled events. Tcl comes with
    // R, but starting it can show an icon in the macOS Dock.
    let timer = if later_available() {
        "later::later(change, 3)"
    } else if tcltk_available() {
        "invisible(tcltk::tcl('after', 3000L, change))"
    } else {
        return;
    };
    let done = std::env::temp_dir().join(format!("raven-console-changed-{}", std::process::id()));
    let _ = std::fs::remove_file(&done);
    let mut c = Console::spawn(&[]);
    c.expect("> ");
    // Completion loads `tools` the first time, and a newly loaded namespace
    // alone would make it look arguments up again.
    c.line(&format!(
        "invisible(loadNamespace('tools')); f <- function(red, green) 1; change <- function(...) {{ \
         f <<- function(red, green, gold) 1; file.create('{}') }}; {timer}",
        done.display()
    ));
    c.send("f(");
    c.send("\t");
    c.expect("green");
    let deadline = Instant::now() + TIMEOUT;
    while !done.exists() {
        c.pump();
        assert!(Instant::now() < deadline, "the timer never fired");
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = std::fs::remove_file(&done);
    c.send("g");
    c.expect("gold");
}

fn tcltk_available() -> bool {
    let ok = Command::new("Rscript")
        .args([
            "-e",
            "quit(status = !requireNamespace('tcltk', quietly = TRUE))",
        ])
        .status()
        .is_ok_and(|s| s.success());
    if !ok {
        eprintln!("skipping: R was built without Tcl/Tk");
    }
    ok
}

#[test]
fn history_search_prompt_is_in_the_text_color() {
    if !r_available() {
        return;
    }
    let mut c = Console::spawn(&[]);
    c.expect("> ");
    c.line("searched_for <- 1");
    c.send("\x12");
    c.send("searched");
    c.expect("(search: searched)");
    c.settle();
    // Was bright cyan (`96`), invisible on a light background.
    // The indicator's color is the last one set before its text.
    let style = style_of(&c, "(search: searched)");
    assert_eq!(style.last().map(String::as_str), Some("39"), "{style:?}");
}
