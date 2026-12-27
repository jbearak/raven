//! One long-lived R process that renders help text.
//!
//! Hover, signature help, and completion documentation ask for one topic at a
//! time. R needs 130 ms or more to start and 5 to 60 ms to render a topic, so
//! starting it for each topic is mostly waiting. This process is started like a
//! one-shot lookup ([`HelpRuntime::command`]), so workspace trust, the working
//! directory, and the startup files mean the same for both, and it renders with
//! the same R code. Its stdin is a private pipe that carries the requests, never
//! Raven's own stdin.
//!
//! **It is an optimization, never a dependency.** [`HelpProcess::query`] returns
//! `None` whenever the process can't answer, and the caller runs the one-shot
//! lookup. A process that crashes or breaks the protocol isn't started again for
//! [`RETRY_AFTER`], so a broken R costs one extra start, not one per topic.
//!
//! **It must not answer for a world that is gone.** A query replaces the process
//! when the R executable, the trust, or a startup file changed (a project can
//! gain an renv library through `.Rprofile`). [`HelpProcess::stop`] ends it when
//! the installed packages or the workspace folders change. R also caches the help databases it has
//! read by file name, so the R code drops that cache before each topic: a
//! package upgraded in place shows its new help, or none, never a mix.
//!
//! **It must not be left behind.** It stops after [`IDLE_LIMIT`] without a
//! request, because it holds about 90 MB. Closing its stdin ends it
//! ([`Shared::retire`]), and so does the end of Raven, however that comes; a time
//! limit inside R ends a topic that would keep it from getting there. That way R
//! also removes its session directory. A killed R can't, so only one that hangs or
//! breaks the protocol is killed, by dropping it. An R that hangs in a startup
//! file never reads its stdin, so a server that ends waits until its R is gone
//! ([`HelpProcess::wait_until_ended`]).

use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};

use parking_lot::Mutex;

use super::HelpRuntime;
use crate::workspace_trust::WorkspaceTrust;

/// How long the process may sit idle before it is stopped.
const IDLE_LIMIT: Duration = Duration::from_secs(600);

/// How long the one-shot lookup is used after the process broke.
const RETRY_AFTER: Duration = Duration::from_secs(60);

/// How long R may take to start. A lookup gives up earlier, but the start goes
/// on, so on a very slow disk a later lookup finds the process ready.
const START_LIMIT: Duration = Duration::from_secs(60);

/// How long a lookup waits for another topic before it runs its own R. It
/// waits longer while the process is starting, because its own R would have to
/// start too, and later.
const BUSY_LIMIT: Duration = Duration::from_secs(2);

/// How long R may take to end by itself. An idle R needs some 20 ms, one that is
/// still starting has to finish that first.
const EXIT_LIMIT: Duration = Duration::from_secs(5);

/// The same when Raven itself is ending and has to wait for it. Enough for the
/// topic that R is working on.
const EXIT_LIMIT_CLOSING: Duration = Duration::from_secs(1);

/// How often a waiting lookup checks whether the process was stopped.
const STOP_CHECK: Duration = Duration::from_millis(50);

/// Largest reply accepted, far above any help page.
const MAX_REPLY: usize = 16 * 1024 * 1024;

/// Reads `topic<TAB>package` lines and answers each with a header line, the
/// text, and an end line, both marked with `\001` and the request's number.
/// Output outside such a frame (a startup file may print) is ignored.
///
/// `help(topic, package = NULL)` searches the loaded namespaces, and rendering a
/// page can load more, so the set a fresh R starts with is kept. That includes
/// tools: the one-shot code loads it before it searches.
///
/// R compiles its renderer on first use, which takes about 100 ms. A process
/// that is started ahead of the first lookup does that before it is asked.
const SERVER_CODE: &str = r#"
local({
  loadNamespace("tools")
  fresh <- loadedNamespaces()
  render <- function(topic, pkg) {
    files <- help(topic, package = (pkg))
    # R searches the packages that aren't loaded only when it is given none.
    if (!length(files) && identical(pkg, fresh) &&
        isTRUE(getOption("help.try.all.packages"))) files <- help(topic)
    for (dir in unique(dirname(files))) {
      rdb <- file.path(dir, paste0(basename(dirname(dir)), ".rdb"))
      try(.Internal(lazyLoadDBflush(rdb)), silent = TRUE)
    }
    txt <- capture.output(
      tools::Rd2txt(
        utils:::.getHelpFile(files),
        options = list(underline_titles = FALSE)
      )
    )
    paste(txt, collapse = "\n")
  }
  if (nzchar(Sys.getenv("RAVEN_HELP_WARM_UP"))) try(render("mean", "base"), silent = TRUE)
  con <- file("stdin", "r")
  n <- 0L
  cat("\n\001H 0\n\n\001E 0\n")
  flush(stdout())
  while (length(line <- readLines(con, n = 1L))) {
    n <- n + 1L
    part <- strsplit(line, "\t", fixed = TRUE)[[1L]]
    text <- tryCatch({
      setTimeLimit(elapsed = 20, transient = TRUE)
      render(part[1L], if (length(part) > 1L) part[2L] else fresh)
    }, error = function(e) "")
    setTimeLimit()
    cat("\n\001H ", n, "\n", sep = "")
    cat(text)
    cat("\n\001E ", n, "\n", sep = "")
    flush(stdout())
  }
})
"#;

/// The process, or the reason there is none. See the module doc.
pub(super) struct HelpProcess {
    shared: Arc<Shared>,
    idle_limit: Duration,
}

struct Shared {
    state: Mutex<State>,
    /// The threads that end a retired process.
    ending: Mutex<Vec<JoinHandle<()>>>,
    /// Bumped to stop the process. A lookup that holds `state` while it waits
    /// for R notices within [`STOP_CHECK`], so stopping never waits for R.
    stops: AtomicU64,
    /// Set for good when the server ends: no R starts any more.
    closed: Arc<AtomicBool>,
    /// Whether the lookup that holds `state` is waiting for R to start.
    starting: AtomicBool,
}

#[derive(Default)]
struct State {
    running: Option<Running>,
    /// When the process last broke.
    broke_at: Option<Instant>,
    /// Whether [`HelpProcess::prestart`] has done its work. Cleared when a
    /// running process is stopped, so that its successor starts early too. An
    /// idle stop leaves it set: nobody is using the process.
    prestarted: bool,
}

impl Shared {
    /// End the process, if there is one, the way that lets R clean up. Doesn't
    /// wait for it: the caller can hold the server's state lock.
    fn retire(&self, state: &mut State) {
        if let Some(running) = state.running.take() {
            let closed = Arc::clone(&self.closed);
            let mut ending = self.ending.lock();
            ending.retain(|thread| !thread.is_finished());
            ending.push(std::thread::spawn(move || running.end(&closed)));
        }
    }
}

/// What [`HelpProcess::query`] got.
#[derive(Debug, PartialEq)]
pub(super) enum Reply {
    /// The text R prints for the topic, empty when it has none.
    Text(Vec<u8>),
    /// Nothing yet, because R is still starting. Asking again later can help.
    Starting,
}

struct Running {
    runtime: HelpRuntime,
    startup_files: Vec<FileStamp>,
    stops: u64,
    child: Child,
    /// `None` once the process was told to end.
    stdin: Option<ChildStdin>,
    replies: Receiver<(u64, Vec<u8>)>,
    ready: bool,
    requests: u64,
    started: Instant,
    last_used: Instant,
    /// Working directory of a restricted R; must outlive it.
    _private_dir: Option<tempfile::TempDir>,
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Why a lookup got no reply.
#[derive(Debug)]
enum NoReply {
    /// R didn't finish the topic in time.
    TimedOut,
    /// R is still starting.
    Starting,
    /// R exited or broke the protocol.
    Broke,
    /// [`HelpProcess::stop`] was called.
    Stopped,
}

type FileStamp = (PathBuf, Option<(SystemTime, u64)>);

/// The files a trusted R reads when it starts, and when they last changed.
/// `--vanilla`, as used for a restricted workspace, reads none.
fn startup_files(runtime: &HelpRuntime) -> Vec<FileStamp> {
    if runtime.workspace_trust == WorkspaceTrust::Restricted {
        return Vec::new();
    }
    let from_env = |name: &str| std::env::var_os(name).map(PathBuf::from);
    let mut files: Vec<PathBuf> = ["R_PROFILE_USER", "R_ENVIRON_USER"]
        .into_iter()
        .filter_map(from_env)
        .collect();
    let dirs = [std::env::current_dir().ok(), from_env("HOME")];
    for dir in dirs.into_iter().flatten() {
        files.extend([".Rprofile", ".Renviron"].map(|name| dir.join(name)));
        files.extend(["activate.R", "settings.json"].map(|name| dir.join("renv").join(name)));
    }
    files
        .into_iter()
        .map(|path| {
            let stamp = std::fs::metadata(&path)
                .ok()
                .and_then(|meta| Some((meta.modified().ok()?, meta.len())));
            (path, stamp)
        })
        .collect()
}

impl Running {
    /// Tell R to end, and kill it if it doesn't in time.
    fn end(mut self, closed: &AtomicBool) {
        self.stdin = None;
        let told = Instant::now();
        let mut closing = None;
        while matches!(self.child.try_wait(), Ok(None)) && told.elapsed() < EXIT_LIMIT {
            if closed.load(Ordering::Acquire)
                && closing.get_or_insert_with(Instant::now).elapsed() >= EXIT_LIMIT_CLOSING
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        // Dropping `self` kills what is left.
    }

    /// Start R without waiting for it.
    fn start(runtime: &HelpRuntime, stops: u64, warm_up: bool) -> std::io::Result<Self> {
        let startup_files = startup_files(runtime);
        let (mut command, private_dir) = runtime.command()?;
        if warm_up {
            command.env("RAVEN_HELP_WARM_UP", "1");
        }
        let mut child = command
            .args(["--slave", "--no-save", "--no-restore", "-e", SERVER_CODE])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let (stdin, stdout) = match (child.stdin.take(), child.stdout.take()) {
            (Some(stdin), Some(stdout)) => (stdin, stdout),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(std::io::Error::other("R was started without pipes"));
            }
        };
        let (sender, replies) = channel();
        std::thread::spawn(move || forward_replies(stdout, &sender));
        let now = Instant::now();
        Ok(Self {
            runtime: runtime.clone(),
            startup_files,
            stops,
            child,
            stdin: Some(stdin),
            replies,
            ready: false,
            requests: 0,
            started: now,
            last_used: now,
            _private_dir: private_dir,
        })
    }

    /// Render one topic, waiting until `deadline`.
    fn ask(
        &mut self,
        topic: &str,
        package: Option<&str>,
        deadline: Instant,
        shared: &Shared,
    ) -> Result<Vec<u8>, NoReply> {
        // R's startup files run before the request loop, and could read a
        // request sent too early.
        if !self.ready {
            shared.starting.store(true, Ordering::Release);
            let started = self.wait_for(0, deadline, shared);
            shared.starting.store(false, Ordering::Release);
            started.map_err(|error| match error {
                NoReply::TimedOut if self.started.elapsed() < START_LIMIT => NoReply::Starting,
                NoReply::TimedOut => NoReply::Broke,
                other => other,
            })?;
            self.ready = true;
        }
        self.requests += 1;
        // Validated topics and package names hold no control characters, so
        // each request is one line with at most one tab.
        let request = match package {
            Some(package) => format!("{topic}\t{package}\n"),
            None => format!("{topic}\n"),
        };
        let stdin = self.stdin.as_mut().ok_or(NoReply::Stopped)?;
        stdin
            .write_all(request.as_bytes())
            .and_then(|()| stdin.flush())
            .map_err(|_| NoReply::Broke)?;
        let text = self.wait_for(self.requests, deadline, shared)?;
        self.last_used = Instant::now();
        Ok(text)
    }

    fn wait_for(
        &self,
        request: u64,
        deadline: Instant,
        shared: &Shared,
    ) -> Result<Vec<u8>, NoReply> {
        loop {
            if shared.stops.load(Ordering::Acquire) != self.stops {
                return Err(NoReply::Stopped);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            match self.replies.recv_timeout(left.min(STOP_CHECK)) {
                Ok((id, text)) if id == request => return Ok(text),
                Ok(_) => return Err(NoReply::Broke),
                Err(RecvTimeoutError::Disconnected) => return Err(NoReply::Broke),
                Err(RecvTimeoutError::Timeout) if left.is_zero() => return Err(NoReply::TimedOut),
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
    }
}

/// Pass each framed reply on until R closes its stdout, sends more than
/// [`MAX_REPLY`] bytes without finishing one, or nobody listens. Returning drops
/// `replies`, which the waiting lookup sees at once.
fn forward_replies(stdout: ChildStdout, replies: &Sender<(u64, Vec<u8>)>) {
    let marked = |line: &[u8], kind: u8| -> Option<u64> {
        let rest = line.strip_prefix(&[1, kind, b' '])?.strip_suffix(b"\n")?;
        std::str::from_utf8(rest).ok()?.trim_end().parse().ok()
    };
    let mut stdout = BufReader::new(stdout);
    let mut open: Option<(u64, Vec<u8>)> = None;
    let mut line = Vec::new();
    loop {
        line.clear();
        let limit = MAX_REPLY - open.as_ref().map_or(0, |(_, text)| text.len());
        let read = stdout
            .by_ref()
            .take(limit as u64)
            .read_until(b'\n', &mut line);
        if !matches!(read, Ok(1..)) || !line.ends_with(b"\n") {
            return;
        }
        if let Some(id) = marked(&line, b'H') {
            open = Some((id, Vec::new()));
        } else if let Some((id, text)) = open.as_mut() {
            if marked(&line, b'E') == Some(*id) {
                // The line break before the end line is part of the frame.
                // Windows writes it as `\r\n`.
                text.pop();
                if cfg!(windows) && text.ends_with(b"\r") {
                    text.pop();
                }
                let reply = (*id, std::mem::take(text));
                open = None;
                if replies.send(reply).is_err() {
                    return;
                }
            } else {
                text.extend_from_slice(&line);
            }
        }
    }
}

impl HelpProcess {
    pub(super) fn new() -> Self {
        Self::with_idle_limit(IDLE_LIMIT)
    }

    fn with_idle_limit(idle_limit: Duration) -> Self {
        Self {
            shared: Arc::new(Shared {
                state: Mutex::default(),
                ending: Mutex::default(),
                stops: AtomicU64::new(0),
                closed: Arc::default(),
                starting: AtomicBool::new(false),
            }),
            idle_limit,
        }
    }

    /// Start R ahead of the next lookup, without waiting for it. Does nothing
    /// when it was done before and R was not stopped since.
    pub(super) fn prestart(&self, runtime: &HelpRuntime) {
        // A lookup that holds the lock has R running already.
        let Some(mut state) = self.shared.state.try_lock_for(BUSY_LIMIT) else {
            return;
        };
        let stops = self.shared.stops.load(Ordering::Acquire);
        if state.running.as_ref().is_some_and(|r| r.stops != stops) {
            // Stopped while it was being started.
            self.shared.retire(&mut state);
            state.prestarted = false;
        }
        if !std::mem::replace(&mut state.prestarted, true) && state.running.is_none() {
            self.start(&mut state, runtime, true);
        }
    }

    /// What R prints for a topic. `None` means that the caller has to run a
    /// one-shot lookup. `topic` and `package` must have passed validation.
    pub(super) fn query(
        &self,
        topic: &str,
        package: Option<&str>,
        runtime: &HelpRuntime,
        timeout: Duration,
    ) -> Option<Reply> {
        let deadline = Instant::now() + timeout;
        let mut state = loop {
            let starting = || self.shared.starting.load(Ordering::Acquire);
            let was_starting = starting();
            let left = deadline.saturating_duration_since(Instant::now());
            if let Some(state) = self.shared.state.try_lock_for(BUSY_LIMIT.min(left)) {
                break state;
            }
            if left.is_zero() || !(was_starting || starting()) {
                return None;
            }
        };
        if self.shared.closed.load(Ordering::Acquire) {
            return Some(Reply::Text(Vec::new()));
        }
        if let Some(running) = &state.running {
            if running.runtime != *runtime {
                // Killed, because it must not outlive the trust it has.
                state.running = None;
            } else if running.stops != self.shared.stops.load(Ordering::Acquire)
                || running.startup_files != startup_files(runtime)
            {
                self.shared.retire(&mut state);
            }
        }
        if state.running.is_none() {
            if state.broke_at.is_some_and(|at| at.elapsed() < RETRY_AFTER) {
                return None;
            }
            self.start(&mut state, runtime, false);
        }
        let error = match state
            .running
            .as_mut()?
            .ask(topic, package, deadline, &self.shared)
        {
            Ok(text) => return Some(Reply::Text(text)),
            Err(error) => error,
        };
        log::trace!("help process gave no reply for {topic:?}: {error:?}");
        match error {
            NoReply::Starting => Some(Reply::Starting),
            NoReply::TimedOut => {
                state.running = None;
                // A one-shot lookup would hang on the same topic.
                Some(Reply::Text(Vec::new()))
            }
            NoReply::Broke => {
                state.running = None;
                state.broke_at = Some(Instant::now());
                None
            }
            NoReply::Stopped => {
                self.shared.retire(&mut state);
                state.prestarted = false;
                let closed = self.shared.closed.load(Ordering::Acquire);
                closed.then(|| Reply::Text(Vec::new()))
            }
        }
    }

    /// Stop R; the next lookup starts a new one. Doesn't wait for a lookup that
    /// is running: that one falls back to a one-shot R.
    pub(super) fn stop(&self) {
        self.shared.stops.fetch_add(1, Ordering::AcqRel);
        if let Some(mut state) = self.shared.state.try_lock() {
            state.broke_at = None;
            if state.running.is_some() {
                self.shared.retire(&mut state);
                state.prestarted = false;
            }
        }
    }

    /// Stop R for good, without waiting for it.
    pub(super) fn close(&self) {
        self.shared.closed.store(true, Ordering::Release);
        self.stop();
    }

    /// Wait, after [`Self::close`], until every R that was told to end has ended.
    /// Takes little more than [`EXIT_LIMIT_CLOSING`], and some 20 ms if R isn't
    /// stuck.
    pub(super) fn wait_until_ended(&self) {
        // Whoever held `state` during `close` is done with it now. That is a
        // lookup, which has retired its R, or a start, which hasn't.
        self.shared.retire(&mut self.shared.state.lock());
        let ending = std::mem::take(&mut *self.shared.ending.lock());
        for thread in ending {
            let _ = thread.join();
        }
    }

    fn start(&self, state: &mut State, runtime: &HelpRuntime, warm_up: bool) {
        // In this order: a `close` after the second read has yet to bump the
        // count, so the lookup that waits for this R sees that it was stopped.
        let stops = self.shared.stops.load(Ordering::Acquire);
        if self.shared.closed.load(Ordering::Acquire) {
            return;
        }
        match Running::start(runtime, stops, warm_up) {
            Ok(running) => {
                let (shared, started) = (Arc::downgrade(&self.shared), running.started);
                let idle_limit = self.idle_limit;
                std::thread::spawn(move || stop_when_idle(&shared, started, idle_limit));
                state.running = Some(running);
            }
            Err(error) => {
                log::trace!("help process did not start: {error}");
                state.broke_at = Some(Instant::now());
            }
        }
    }
}

/// Wait until the process started at `started` has been idle for `limit`, and
/// stop it. Ends early when that process is gone.
fn stop_when_idle(shared: &Weak<Shared>, started: Instant, limit: Duration) {
    let mut wait = limit;
    loop {
        std::thread::sleep(wait);
        let Some(shared) = shared.upgrade() else {
            return;
        };
        let mut state = shared.state.lock();
        let Some(running) = state.running.as_ref().filter(|r| r.started == started) else {
            return;
        };
        let idle = running.last_used.elapsed();
        if idle >= limit {
            shared.retire(&mut state);
            return;
        }
        wait = limit - idle;
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::path::Path;

    const LONG: Duration = Duration::from_secs(20);

    /// Write an executable `/bin/sh` script named `R`.
    fn script(dir: &Path, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("R");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    /// A stand-in for R that speaks the protocol and logs `pid cwd first-argument`
    /// for each start, and its pid when it ends by itself. Some topics misbehave.
    /// A one-shot lookup (`--args`) prints `one-shot`.
    fn fake_r(dir: &Path) -> HelpRuntime {
        let log = dir.join("starts").display().to_string();
        let body = format!(
            r#"echo "$$ $(pwd -P) $1" >> '{log}'
case "$*" in *--args*) echo one-shot; exit 0 ;; esac
echo "printed by a startup file"
printf '\n\001H 0\n\n\001E 0\n'
n=0
while IFS= read -r line; do
  n=$((n + 1))
  case $line in
    hang*) exec sleep 30 ;;
    crash*) exit 3 ;;
    half*) printf '\n\001H %s\nhalf a rep' $n; exit 0 ;;
    stuck*) printf '\n\001H %s\nhalf a rep' $n; exec sleep 30 ;;
    wrong*) printf '\n\001H 99\nx\n\001E 99\n' ;;
    noisy*) printf 'noise \001E 1\n\001H x\n\377\376\n' ;;
  esac
  printf '\n\001H %s\n%s\n\n  two lines \n\001E %s\n' $n "$line" $n
done
echo "$$" >> '{log}.ended'"#
        );
        HelpRuntime::trusted(script(dir, &body))
    }

    fn starts(dir: &Path) -> Vec<(libc::pid_t, String, String)> {
        let log = std::fs::read_to_string(dir.join("starts")).unwrap_or_default();
        log.lines()
            .map(|line| {
                let mut parts = line.splitn(3, ' ').map(str::to_string);
                let mut next = || parts.next().unwrap();
                (next().parse().unwrap(), next(), next())
            })
            .collect()
    }

    fn is_running(pid: libc::pid_t) -> bool {
        // SAFETY: signal 0 only checks whether the process exists.
        unsafe { libc::kill(pid, 0) == 0 }
    }

    fn ask(process: &HelpProcess, r: &HelpRuntime, topic: &str) -> Option<String> {
        match process.query(topic, Some("pkg"), r, LONG)? {
            Reply::Text(text) => Some(String::from_utf8_lossy(&text).into_owned()),
            Reply::Starting => panic!("R takes too long to start"),
        }
    }

    /// The processes that ended without being killed.
    fn ended(dir: &Path) -> Vec<libc::pid_t> {
        let log = std::fs::read_to_string(dir.join("starts.ended")).unwrap_or_default();
        log.lines().map(|line| line.parse().unwrap()).collect()
    }

    fn wait_until_gone(pid: libc::pid_t) {
        let start = Instant::now();
        while is_running(pid) {
            assert!(start.elapsed() < LONG, "process {pid} must end");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn answer(topic: &str) -> Option<String> {
        Some(format!("{topic}\tpkg\n\n  two lines "))
    }

    #[test]
    fn one_process_answers_every_topic_exactly() {
        let dir = tempfile::tempdir().unwrap();
        let r = fake_r(dir.path());
        let process = HelpProcess::new();
        process.prestart(&r);
        for topic in [
            "mean", "noisy", "%in%", "\"", "'", "\\", "a b", "$(x)", "[[",
        ] {
            assert_eq!(ask(&process, &r, topic), answer(topic), "{topic}");
        }
        process.prestart(&r);
        let starts = starts(dir.path());
        assert_eq!(starts.len(), 1, "{starts:?}");
        drop(process);
        assert!(!is_running(starts[0].0), "R outlived its owner");
    }

    /// A topic that hangs costs its own timeout and nothing else.
    #[test]
    fn a_hung_topic_is_killed_and_the_next_one_works() {
        let dir = tempfile::tempdir().unwrap();
        let r = fake_r(dir.path());
        let process = HelpProcess::new();
        assert_eq!(ask(&process, &r, "mean"), answer("mean"));
        for topic in ["hang", "stuck"] {
            let start = Instant::now();
            let text = process.query(topic, None, &r, Duration::from_millis(400));
            assert_eq!(text, Some(Reply::Text(Vec::new())), "{topic}");
            assert!(start.elapsed() < Duration::from_secs(5));
            let hung = starts(dir.path()).last().unwrap().0;
            assert!(!is_running(hung));
            assert_eq!(ask(&process, &r, "mean"), answer("mean"));
        }
        assert_eq!(starts(dir.path()).len(), 3);
    }

    /// After a crash or a broken reply the caller runs a one-shot R, and the
    /// process isn't started again for every topic.
    #[test]
    fn a_broken_process_leaves_lookups_to_one_shot_r() {
        for topic in ["crash", "half", "wrong"] {
            let dir = tempfile::tempdir().unwrap();
            let r = fake_r(dir.path());
            let process = HelpProcess::new();
            assert_eq!(ask(&process, &r, topic), None, "{topic}");
            assert_eq!(ask(&process, &r, "mean"), None);
            assert_eq!(starts(dir.path()).len(), 1);
            assert!(!is_running(starts(dir.path())[0].0));
            // A library change is a reason to try again at once.
            process.stop();
            assert_eq!(ask(&process, &r, "mean"), answer("mean"));
        }
        let missing = HelpRuntime::trusted("/nonexistent/raven-test-R");
        assert_eq!(ask(&HelpProcess::new(), &missing, "mean"), None);
    }

    #[test]
    fn endless_output_without_a_reply_ends_the_process() {
        let dir = tempfile::tempdir().unwrap();
        let ready = r"printf '\n\001H 0\n\n\001E 0\n'; read line";
        let r = script(
            dir.path(),
            &format!("{ready}; printf '\\n\\001H 1\\n'; exec yes"),
        );
        let process = HelpProcess::new();
        assert_eq!(ask(&process, &HelpRuntime::trusted(r), "mean"), None);
    }

    /// Stopping must not wait for R: it runs while the server holds its state.
    #[test]
    fn stopping_ends_a_running_lookup_without_waiting_for_it() {
        for close in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let r = fake_r(dir.path());
            let process = Arc::new(HelpProcess::new());
            assert_eq!(ask(&process, &r, "mean"), answer("mean"));
            let lookup = {
                let (process, r) = (Arc::clone(&process), r.clone());
                std::thread::spawn(move || ask(&process, &r, "hang"))
            };
            std::thread::sleep(Duration::from_millis(200));
            let start = Instant::now();
            if close {
                process.close()
            } else {
                process.stop()
            }
            assert!(start.elapsed() < Duration::from_millis(150));
            // Closed: no answer and no one-shot R. Stopped: use one-shot R.
            let expected = close.then(String::new);
            assert_eq!(lookup.join().unwrap(), expected);
            assert!(start.elapsed() < Duration::from_secs(5));
            wait_until_gone(starts(dir.path())[0].0);
            let after = ask(&process, &r, "mean");
            assert_eq!(
                after,
                if close {
                    Some(String::new())
                } else {
                    answer("mean")
                }
            );
            assert_eq!(starts(dir.path()).len(), if close { 1 } else { 2 });
        }
    }

    /// R removes its session directory only when it ends by itself. That must
    /// also work while it is still starting, as at a library change right after
    /// the server started.
    #[test]
    fn a_process_that_is_not_needed_ends_by_itself() {
        for close in [false, true] {
            for ready in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                let r = fake_r(dir.path());
                let process = HelpProcess::new();
                process.prestart(&r);
                if ready {
                    assert_eq!(ask(&process, &r, "mean"), answer("mean"));
                }
                // A busy machine can take longer to launch the script than
                // `close` waits before it kills R.
                let launched = Instant::now();
                while starts(dir.path()).is_empty() {
                    assert!(launched.elapsed() < LONG);
                    std::thread::sleep(Duration::from_millis(5));
                }
                let start = Instant::now();
                if close {
                    process.close()
                } else {
                    process.stop()
                }
                assert!(start.elapsed() < Duration::from_millis(150));
                while ended(dir.path()).is_empty() {
                    assert!(start.elapsed() < LONG, "close: {close}, ready: {ready}");
                    std::thread::sleep(Duration::from_millis(5));
                }
                let pid = starts(dir.path())[0].0;
                assert_eq!(ended(dir.path()), [pid]);
                wait_until_gone(pid);
            }
        }
    }

    /// A startup file can hang before R reads its stdin. The server waits only
    /// for lookups, and nobody has asked for one here.
    #[test]
    fn a_server_that_ends_waits_for_an_r_stuck_in_its_startup_file() {
        for stop_first in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let log = dir.path().join("starts").display().to_string();
            let body = format!("echo \"$$ x x\" >> '{log}'\nexec sleep 30");
            let r = HelpRuntime::trusted(script(dir.path(), &body));
            let process = HelpProcess::new();
            process.prestart(&r);
            let start = Instant::now();
            while starts(dir.path()).is_empty() {
                assert!(start.elapsed() < LONG);
                std::thread::sleep(Duration::from_millis(5));
            }
            let start = Instant::now();
            if stop_first {
                process.stop();
            }
            process.close();
            assert!(start.elapsed() < Duration::from_millis(150));
            process.wait_until_ended();
            assert!(!is_running(starts(dir.path())[0].0), "{stop_first}");
            assert!(start.elapsed() < Duration::from_secs(4), "{stop_first}");
        }
    }

    /// The server can end while another thread is starting R. It holds `state`,
    /// so `close` can't stop that R.
    #[test]
    fn a_server_that_ends_waits_for_an_r_that_was_just_started() {
        let dir = tempfile::tempdir().unwrap();
        let r = HelpRuntime::trusted(script(dir.path(), "exec sleep 30"));
        let process = HelpProcess::new();
        let mut starting = process.shared.state.lock();
        process.close();
        let running = Running::start(&r, 0, true).unwrap();
        let pid = libc::pid_t::try_from(running.child.id()).unwrap();
        starting.running = Some(running);
        drop(starting);
        process.wait_until_ended();
        assert!(!is_running(pid));
    }

    /// A lookup behind a topic that hangs runs its own R instead of waiting.
    #[test]
    fn a_busy_process_does_not_hold_up_another_topic() {
        let dir = tempfile::tempdir().unwrap();
        let r = fake_r(dir.path());
        let process = Arc::new(HelpProcess::new());
        assert_eq!(ask(&process, &r, "mean"), answer("mean"));
        let hung = {
            let (process, r) = (Arc::clone(&process), r.clone());
            std::thread::spawn(move || process.query("hang", None, &r, Duration::from_secs(5)))
        };
        std::thread::sleep(Duration::from_millis(200));
        let start = Instant::now();
        assert_eq!(ask(&process, &r, "median"), None);
        assert!(start.elapsed() < Duration::from_secs(4));
        assert_eq!(hung.join().unwrap(), Some(Reply::Text(Vec::new())));
    }

    /// On a slow computer R starts for longer than [`BUSY_LIMIT`]. Lookups that
    /// arrive meanwhile wait for it instead of starting an R of their own.
    #[test]
    fn lookups_wait_together_while_r_starts() {
        let dir = tempfile::tempdir().unwrap();
        let r = fake_r(dir.path());
        let text = std::fs::read_to_string(&r.r_path).unwrap();
        let slow = text.replace("echo \"printed by a startup file\"", "sleep 3");
        assert_ne!(slow, text);
        std::fs::write(&r.r_path, slow).unwrap();
        let process = HelpProcess::new();
        std::thread::scope(|scope| {
            for topic in ["mean", "median", "sd"] {
                let (process, r) = (&process, &r);
                scope.spawn(move || assert_eq!(ask(process, r, topic), answer(topic)));
            }
        });
        assert_eq!(starts(dir.path()).len(), 1);
    }

    /// The process must not outlive the trust it was started under. A
    /// restricted one runs `--vanilla` in a private directory.
    #[test]
    fn a_change_of_trust_replaces_the_process() {
        let dir = tempfile::tempdir().unwrap();
        let trusted = fake_r(dir.path());
        let restricted = HelpRuntime {
            workspace_trust: WorkspaceTrust::Restricted,
            ..trusted.clone()
        };
        let process = HelpProcess::new();
        assert_eq!(ask(&process, &trusted, "mean"), answer("mean"));
        assert_eq!(ask(&process, &restricted, "mean"), answer("mean"));
        let starts = starts(dir.path());
        assert_eq!(starts.len(), 2);
        assert!(!is_running(starts[0].0));
        let inherited = std::env::current_dir().unwrap().canonicalize().unwrap();
        assert_eq!(
            (Path::new(&starts[0].1), &*starts[0].2),
            (&*inherited, "--slave")
        );
        let private = Path::new(&starts[1].1);
        assert_eq!(starts[1].2, "--vanilla");
        assert!(!private.starts_with(&inherited) && private.exists());
        drop(process);
        assert!(!private.exists(), "the private directory is removed");
    }

    #[test]
    fn an_idle_process_stops_and_the_next_lookup_starts_another() {
        let dir = tempfile::tempdir().unwrap();
        let r = fake_r(dir.path());
        let process = HelpProcess::with_idle_limit(Duration::from_millis(300));
        assert_eq!(ask(&process, &r, "mean"), answer("mean"));
        let first = starts(dir.path())[0].0;
        wait_until_gone(first);
        assert_eq!(ended(dir.path()), [first]);
        assert_eq!(ask(&process, &r, "median"), answer("median"));
        assert_eq!(starts(dir.path()).len(), 2);
    }

    /// The package library can be committed twice in a row at startup. The
    /// second commit stops the process that the first one started, and must
    /// leave another one running. After an idle stop nothing starts early.
    #[test]
    fn a_stopped_process_is_started_early_again() {
        let dir = tempfile::tempdir().unwrap();
        let r = fake_r(dir.path());
        let process = HelpProcess::with_idle_limit(Duration::from_millis(1500));
        let wait_for_starts = |count: usize| {
            let start = Instant::now();
            while starts(dir.path()).len() < count {
                assert!(start.elapsed() < LONG, "start {count} is missing");
                std::thread::sleep(Duration::from_millis(10));
            }
            starts(dir.path())[count - 1].0
        };
        process.prestart(&r);
        let first = wait_for_starts(1);
        process.stop();
        process.prestart(&r);
        let second = wait_for_starts(2);
        assert!(is_running(second));
        process.prestart(&r);
        let start = Instant::now();
        while is_running(first) || is_running(second) {
            assert!(start.elapsed() < LONG, "an idle process must stop");
            std::thread::sleep(Duration::from_millis(20));
        }
        process.stop();
        process.prestart(&r);
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(starts(dir.path()).len(), 2);
    }

    /// The text must be what a one-shot lookup prints, byte for byte, also
    /// after a page that loads packages, and for names that need quoting.
    #[test]
    fn replies_match_one_shot_lookups() {
        let Some(r) = crate::r_subprocess::RSubprocess::new(None) else {
            eprintln!("skip: no R");
            return;
        };
        let r = HelpRuntime::trusted(r.r_path().clone());
        let process = HelpProcess::new();
        for (topic, package) in [
            ("lm", Some("stats")),
            ("no_such_topic", Some("stats")),
            ("mean", Some("no.such.package")),
            ("[", Some("base")),
            ("%in%", None),
            ("\"", None),
            ("if", None),
            ("toTitleCase", None),
            ("mean", None),
            ("fréquence", None),
        ] {
            let reply = process.query(topic, package, &r, LONG);
            let Some(Reply::Text(text)) = reply else {
                panic!("{topic}: {reply:?}");
            };
            let text = String::from_utf8(text).unwrap();
            let text = Some(text).filter(|text| !text.is_empty());
            assert_eq!(text, super::super::get_help(topic, package, &r), "{topic}");
            assert_eq!(
                text.is_some(),
                !topic.contains("no_such")
                    && package != Some("no.such.package")
                    && topic != "fréquence",
                "{topic}"
            );
        }
    }

    /// A startup file can tell R to search the packages that aren't loaded too.
    #[test]
    fn a_topic_without_a_package_honors_help_try_all_packages() {
        let Some(r) = crate::r_subprocess::RSubprocess::new(None) else {
            eprintln!("skip: no R");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("profile.R");
        let body = format!(
            "R_PROFILE_USER='{}' exec '{}' \"$@\"",
            profile.display(),
            r.r_path().display()
        );
        let runtime = HelpRuntime::trusted(script(dir.path(), &body));
        for search_all in [false, true] {
            let option = if search_all { "TRUE" } else { "FALSE" };
            // R skips a last line that has no newline.
            let line = format!("options(help.try.all.packages = {option})\n");
            std::fs::write(&profile, line).unwrap();
            let process = HelpProcess::new();
            // From splines, which R installs but doesn't load.
            let reply = process.query("interpSpline", None, &runtime, LONG);
            let Some(Reply::Text(text)) = reply else {
                panic!("{option}: {reply:?}");
            };
            let text = Some(String::from_utf8(text).unwrap()).filter(|text| !text.is_empty());
            assert_eq!(text.is_some(), search_all, "{option}");
            let one_shot = super::super::get_help("interpSpline", None, &runtime);
            assert_eq!(text, one_shot, "{option}");
        }
    }

    /// R caches help databases by file name. A package upgraded in place must
    /// show its new page, even if nobody told Raven about the upgrade.
    #[test]
    fn a_package_upgraded_in_place_shows_its_new_help() {
        let Some(r) = crate::r_subprocess::RSubprocess::new(None) else {
            eprintln!("skip: no R");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let (lib, source) = (dir.path().join("lib"), dir.path().join("ravenhelp"));
        std::fs::create_dir_all(source.join("man")).unwrap();
        std::fs::create_dir_all(&lib).unwrap();
        std::fs::write(source.join("NAMESPACE"), "").unwrap();
        let install = |title: &str| {
            let description =
                "Package: ravenhelp\nVersion: 1.0\nTitle: T\nDescription: D.\nLicense: GPL-3\n";
            std::fs::write(source.join("DESCRIPTION"), description).unwrap();
            let page = format!(
                "\\name{{topic}}\\alias{{topic}}\\title{{{title}}}\\description{{{title}}}\n"
            );
            std::fs::write(source.join("man/topic.Rd"), page).unwrap();
            let output = std::process::Command::new(r.r_path())
                .args(["CMD", "INSTALL", "--no-test-load"])
                .arg(format!("--library={}", lib.display()))
                .arg(&source)
                .stdin(Stdio::null())
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        let body = format!(
            "R_LIBS='{}' exec '{}' \"$@\"",
            lib.display(),
            r.r_path().display()
        );
        let runtime = HelpRuntime::trusted(script(dir.path(), &body));
        let process = HelpProcess::new();
        for title in ["Old", "A new title that is rather longer than before"] {
            install(title);
            let reply = process.query("topic", Some("ravenhelp"), &runtime, LONG);
            let Some(Reply::Text(text)) = reply else {
                panic!("{title}: {reply:?}");
            };
            assert!(String::from_utf8_lossy(&text).contains(title), "{title}");
        }
        assert_eq!(
            process
                .shared
                .state
                .lock()
                .running
                .as_ref()
                .unwrap()
                .requests,
            2
        );
    }
}
