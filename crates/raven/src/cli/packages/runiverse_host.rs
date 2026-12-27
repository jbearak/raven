//! Asking one r-universe host for package records over a network that may be bad.
//!
//! `raven packages fetch` makes one curl request per package and host, several
//! at a time. [`RuniverseHost`] is one of those hosts, shared by every request
//! of a fetch. It decides what an answer means, whether to ask again, and when
//! to stop asking the host at all:
//!
//! - **A stalled request ends early.** curl gives up after
//!   [`FetchLimits::stall_seconds`] without a byte, not only at its five-minute
//!   `--max-time`.
//! - **A passing fault is retried.** A dropped connection, a timeout, HTTP 408,
//!   429, or 5xx is asked again after [`FetchLimits::retry_delays`], or after
//!   the server's own `Retry-After` when that is longer.
//! - **A host that is down is dropped.** One that has never answered is dropped
//!   as soon as a package runs out of attempts. One that has answered is
//!   dropped after [`FAILURES_TO_DROP`] packages in a row fail. Any answer
//!   starts the count again.
//! - **A dropped host gets another chance each round**, if it ever answered
//!   ([`RuniverseHost::start_round`]). `fetch` asks for dependencies in rounds,
//!   and late in a round the packages a host can't serve are all that is left,
//!   which says little about the next round's.
//! - **"Not found" is read from the HTTP status**, never from curl's exit code.
//!   With `--fail`, curl 8.7.1 (the one in macOS) exits 56, a network error,
//!   for a 404 over HTTP/2, where other versions exit 22.
//!
//! **Time stays bounded.** A host that never answers costs one stall. One that
//! dies partway costs a stall, its retry, and one more stall, then a stall per
//! later round. One that answers every request with an error costs the sum of
//! `retry_delays`, or twice `max_retry_after` if it asks for that, and double
//! either if it worked at first. No retry starts after
//! [`FetchLimits::retry_window`].
//!
//! **Any curl will do.** `--include`, `--write-out`, `--speed-limit`, and
//! `--speed-time` all predate the `--proto` that every Raven download already
//! passes, so there is no version to check. Two newer conveniences are avoided
//! on purpose: `%header{retry-after}` needs curl 7.84 (Ubuntu 22.04 has 7.81),
//! and curl's own `--retry` can't take back a partial body it already wrote to
//! a pipe.

use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use super::{
    MAX_ASSET_BYTES, MAX_CONCURRENT_FETCHES, curl_command, curl_failure_message, redact_url,
    send_curl_config,
};

/// Packages in a row that a host which once worked must fail before it counts as
/// down: every request under way, twice over. Once is not enough. A few packages
/// the host can't serve soon hold every worker, while the packages still waiting
/// are fine. The second set times out together, so it costs no more than one.
const FAILURES_TO_DROP: usize = 2 * MAX_CONCURRENT_FETCHES;

/// How long `fetch` waits, and how often it asks again. Tests shorten these.
#[derive(Clone, Copy, Debug)]
pub(super) struct FetchLimits {
    /// A request that receives nothing for this long has failed.
    pub stall_seconds: u32,
    /// Pauses before the second and third attempts.
    pub retry_delays: [Duration; 2],
    /// Longest `Retry-After` worth waiting for. Asking sooner than the server
    /// allows would be pointless, so a longer one ends the request instead.
    pub max_retry_after: Duration,
    /// Measured from the start of the fetch; later failures are final.
    pub retry_window: Duration,
}

impl Default for FetchLimits {
    fn default() -> Self {
        Self {
            stall_seconds: 30,
            retry_delays: [Duration::from_secs(1), Duration::from_secs(3)],
            max_retry_after: Duration::from_secs(60),
            retry_window: Duration::from_secs(600),
        }
    }
}

/// What a host had to say about one package.
pub(super) enum HostAnswer {
    /// The response body, where the package's record should be.
    Record(String),
    /// HTTP 404 or 410: this host doesn't have the package.
    NotFound,
    /// Anything else, after any retries, with the reason.
    Failed(String),
}

pub(super) struct RuniverseHost {
    /// Without a trailing slash.
    base_url: String,
    limits: FetchLimits,
    fetch_started: Instant,
    state: Mutex<HostState>,
    /// Signalled when the host is given up on, to end pauses early.
    given_up: Condvar,
}

#[derive(Default)]
struct HostState {
    /// Whether the host has shown it works. Any HTTP answer that isn't a
    /// passing fault does, so a 404 counts and a 503 doesn't.
    ever_answered: bool,
    /// Packages that ran out of attempts since the last answer.
    failed_in_a_row: usize,
    /// Why the rest of the round skips this host.
    given_up_because: Option<String>,
}

impl RuniverseHost {
    pub(super) fn new(base_url: &str, limits: FetchLimits) -> Self {
        Self {
            base_url: base_url.trim_end_matches('/').to_owned(),
            limits,
            fetch_started: Instant::now(),
            state: Mutex::default(),
            given_up: Condvar::new(),
        }
    }

    /// Reconsider a host given up on in an earlier round. One more failure
    /// before any answer drops it again, and one that never answered anything
    /// stays dropped.
    pub(super) fn start_round(&self) {
        let mut state = self.state();
        if state.ever_answered && state.given_up_because.take().is_some() {
            state.failed_in_a_row = FAILURES_TO_DROP - 1;
        }
    }

    /// Ask for `package`'s record, retrying as the module doc describes. Blocks
    /// until there is an answer.
    pub(super) fn ask(&self, package: &str) -> HostAnswer {
        let url = format!("{}/api/packages/{package}", self.base_url);
        let mut retries = 0;
        loop {
            if let Some(reason) = self.state().given_up_because.clone() {
                return HostAnswer::Failed(reason);
            }
            let fault = match request(&url, self.limits.stall_seconds) {
                Response::Record(body) => {
                    self.record_answer();
                    return HostAnswer::Record(body);
                }
                Response::NotFound => {
                    self.record_answer();
                    return HostAnswer::NotFound;
                }
                Response::Refused(reason) => {
                    self.record_answer();
                    return HostAnswer::Failed(reason);
                }
                Response::Fault(fault) => fault,
            };
            let Some(delay) = self.delay_before_retry(&fault, retries) else {
                self.record_failure(&fault.reason);
                return HostAnswer::Failed(fault.reason);
            };
            retries += 1;
            if self.pause_unless_given_up(delay) {
                return HostAnswer::Failed(fault.reason);
            }
        }
    }

    /// How long to wait before asking again, or `None` when `fault` is final.
    fn delay_before_retry(&self, fault: &Fault, retries: usize) -> Option<Duration> {
        let delay = *self.limits.retry_delays.get(retries)?;
        let delay = match fault.kind {
            FaultKind::Final => None,
            FaultKind::Passing => Some(delay),
            FaultKind::PassingAfter(wait) => {
                (wait <= self.limits.max_retry_after).then(|| wait.max(delay))
            }
            // Each timeout already cost a long wait: allow one more, and none
            // for a host that may be down.
            FaultKind::TimedOut => {
                let state = self.state();
                (retries == 0 && state.ever_answered && state.failed_in_a_row == 0).then_some(delay)
            }
        }?;
        (self.fetch_started.elapsed() + delay <= self.limits.retry_window).then_some(delay)
    }

    /// The host works, whatever its earlier failures suggested.
    fn record_answer(&self) {
        *self.state() = HostState {
            ever_answered: true,
            ..HostState::default()
        };
    }

    /// A package ran out of attempts.
    fn record_failure(&self, reason: &str) {
        let mut state = self.state();
        state.failed_in_a_row += 1;
        if !state.ever_answered || state.failed_in_a_row >= FAILURES_TO_DROP {
            state
                .given_up_because
                .get_or_insert_with(|| reason.to_owned());
            self.given_up.notify_all();
        }
    }

    /// Wait for `delay`, or less if the host is given up on. Returns whether it
    /// was.
    fn pause_unless_given_up(&self, delay: Duration) -> bool {
        let (state, _) = self
            .given_up
            .wait_timeout_while(self.state(), delay, |state| {
                state.given_up_because.is_none()
            })
            .unwrap_or_else(PoisonError::into_inner);
        state.given_up_because.is_some()
    }

    fn state(&self) -> MutexGuard<'_, HostState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The host's URL with any credentials hidden.
impl std::fmt::Display for RuniverseHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&redact_url(&self.base_url))
    }
}

/// One request's outcome.
#[derive(Debug, PartialEq)]
enum Response {
    Record(String),
    NotFound,
    /// The host answered, and asking again would get the same answer.
    Refused(String),
    Fault(Fault),
}

/// A request that got no usable answer.
#[derive(Debug, PartialEq)]
struct Fault {
    kind: FaultKind,
    reason: String,
}

#[derive(Debug, PartialEq)]
enum FaultKind {
    /// Asking again won't help: curl is missing, a certificate is invalid.
    Final,
    Passing,
    /// The server named the wait in `Retry-After`.
    PassingAfter(Duration),
    /// Connecting or receiving took too long.
    TimedOut,
}

fn request(url: &str, stall_seconds: u32) -> Response {
    let output = curl_command(url, MAX_ASSET_BYTES).and_then(|mut curl| {
        // Without `--fail`, so the status and headers of an error response
        // arrive whole whatever the curl version.
        // `--retry 0` overrides a `retry` in the user's `.curlrc`, with which
        // curl prints the failed response ahead of the good one.
        curl.args(["--include", "--write-out", "\\n%{http_code}"])
            .args(["--retry", "0"])
            .args(["--speed-limit", "1"])
            .args(["--speed-time", &stall_seconds.to_string()]);
        send_curl_config(curl.spawn()?, url)
    });
    match output {
        Ok(output) => read_response(
            url,
            &output.status.to_string(),
            output.status.code(),
            &output.stdout,
            String::from_utf8_lossy(&output.stderr).trim(),
        ),
        Err(e) => Response::Fault(Fault {
            kind: FaultKind::Final,
            reason: format!("failed to run curl for {}: {e}", redact_url(url)),
        }),
    }
}

fn read_response(
    url: &str,
    exit_status: &str,
    exit_code: Option<i32>,
    stdout: &[u8],
    stderr: &str,
) -> Response {
    let (status, headers, body) = split_output(stdout);
    match status {
        Some(200..=299) if exit_code == Some(0) => {
            return Response::Record(String::from_utf8_lossy(body).into_owned());
        }
        Some(404 | 410) => return Response::NotFound,
        Some(status @ (408 | 429 | 500..=599)) => {
            return Response::Fault(Fault {
                kind: retry_after(headers).map_or(FaultKind::Passing, FaultKind::PassingAfter),
                reason: format!("{} answered HTTP {status}", redact_url(url)),
            });
        }
        Some(status @ 400..=499) => {
            return Response::Refused(format!("{} answered HTTP {status}", redact_url(url)));
        }
        Some(status) if exit_code == Some(0) => {
            return Response::Refused(format!("{} answered HTTP {status}", redact_url(url)));
        }
        _ => {}
    }
    Response::Fault(Fault {
        kind: match exit_code {
            Some(28) => FaultKind::TimedOut,
            // Couldn't resolve a proxy (5) or host (6), or connect (7); an
            // HTTP/2 (16, 92) or HTTP/3 (95, 96) failure; a body cut short
            // (18); a failed TLS (35) or proxy (97) handshake; no answer (52);
            // sending (55) or receiving (56) failed.
            Some(5 | 6 | 7 | 16 | 18 | 35 | 52 | 55 | 56 | 92 | 95 | 96 | 97) => FaultKind::Passing,
            _ => FaultKind::Final,
        },
        reason: curl_failure_message(url, exit_status, stderr),
    })
}

/// Split what `--include` and `--write-out` make of a response: a block of
/// headers for each redirect or interim answer and for the response itself,
/// the body, and the HTTP status on a line of its own (`000` for none). The
/// headers returned are the last block's. A record is a JSON object, so a body
/// can't be mistaken for another block.
fn split_output(stdout: &[u8]) -> (Option<u16>, &[u8], &[u8]) {
    let (mut body, status) = match stdout.iter().rposition(|&b| b == b'\n') {
        Some(end) => (&stdout[..end], &stdout[end + 1..]),
        None => (&stdout[..0], stdout),
    };
    let status = std::str::from_utf8(status)
        .ok()
        .and_then(|status| status.trim().parse().ok())
        .filter(|&status| status != 0);
    let mut headers = &body[..0];
    while body.starts_with(b"HTTP/") {
        let mut end = 0;
        for line in body.split_inclusive(|&b| b == b'\n') {
            end += line.len();
            if line == b"\r\n" || line == b"\n" {
                break;
            }
        }
        (headers, body) = body.split_at(end);
    }
    (status, headers, body)
}

/// `Retry-After` in seconds, the form rate limiters send. A date is ignored, so
/// the usual delays apply.
fn retry_after(headers: &[u8]) -> Option<Duration> {
    String::from_utf8_lossy(headers).lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("retry-after")
            .then(|| value.trim().parse().ok().map(Duration::from_secs))?
    })
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::cli::packages::{FetchArgs, run_fetch_with};
    use crate::package_db::json_db::read_repo_db_file;
    use crate::workspace_trust::WorkspaceTrust;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, mpsc};

    /// Production behavior without the waiting.
    pub(in crate::cli::packages) const QUICK: FetchLimits = FetchLimits {
        stall_seconds: 30,
        retry_delays: [Duration::from_millis(20), Duration::from_millis(60)],
        max_retry_after: Duration::from_secs(60),
        retry_window: Duration::from_secs(600),
    };
    const QUICK_TO_STALL: FetchLimits = FetchLimits {
        stall_seconds: 2,
        ..QUICK
    };

    enum Reply {
        Package,
        /// A package that `Depends` on this one.
        PackageNeeding(&'static str),
        /// A status, and header lines each ending in `\r\n`.
        Status(u16, &'static str),
        /// Headers and half a record, then a closed connection.
        CutShort,
        /// Nothing, until the client hangs up.
        Silence,
    }

    struct Server {
        base_url: String,
        requests: Arc<Mutex<Vec<(String, Instant)>>>,
    }

    impl Server {
        /// `script` decides the reply to the `n`th request for a package,
        /// counting from 1.
        fn start(script: impl Fn(&str, usize) -> Reply + Send + Sync + 'static) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let base_url = format!("http://{}", listener.local_addr().unwrap());
            let requests: Arc<Mutex<Vec<(String, Instant)>>> = Arc::default();
            let log = Arc::clone(&requests);
            let script = Arc::new(script);
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { break };
                    let (log, script) = (Arc::clone(&log), Arc::clone(&script));
                    std::thread::spawn(move || {
                        let mut reader = BufReader::new(stream.try_clone().unwrap());
                        let mut request = String::new();
                        if reader.read_line(&mut request).unwrap_or(0) == 0 {
                            return;
                        }
                        let mut header = String::new();
                        while reader.read_line(&mut header).unwrap_or(0) > 2 {
                            header.clear();
                        }
                        let path = request.split_whitespace().nth(1).unwrap_or_default();
                        let package = path.strip_prefix("/api/packages/").unwrap().to_owned();
                        let nth = {
                            let mut log = log.lock().unwrap();
                            log.push((package.clone(), Instant::now()));
                            log.iter().filter(|(p, _)| *p == package).count()
                        };
                        let reply = script(&package, nth);
                        let needs = match reply {
                            Reply::PackageNeeding(needs) => {
                                format!(r#"{{"package":"{needs}","role":"Depends"}}"#)
                            }
                            _ => String::new(),
                        };
                        let body = format!(
                            r#"{{"Package":"{package}","Version":"1.0.0","_exports":["f"],"_dependencies":[{needs}]}}"#
                        );
                        let ok = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n", body.len());
                        let _ = match reply {
                            Reply::Package | Reply::PackageNeeding(_) => {
                                write!(stream, "{ok}Connection: close\r\n\r\n{body}")
                            }
                            Reply::CutShort => write!(stream, "{ok}\r\n{}", &body[..10]),
                            Reply::Status(status, headers) => write!(
                                stream,
                                "HTTP/1.1 {status} Status\r\n{headers}Content-Length: 4\r\n\
                                 Connection: close\r\n\r\nbody"
                            ),
                            Reply::Silence => reader.read_to_end(&mut Vec::new()).map(|_| ()),
                        };
                    });
                }
            });
            Self { base_url, requests }
        }

        fn host(&self, limits: FetchLimits) -> RuniverseHost {
            RuniverseHost::new(&self.base_url, limits)
        }

        /// When each request for `package` arrived.
        fn arrivals(&self, package: &str) -> Vec<Instant> {
            let requests = self.requests.lock().unwrap();
            let of_package = requests.iter().filter(|(p, _)| p == package);
            of_package.map(|(_, at)| *at).collect()
        }

        fn wait_for_request(&self, package: &str, nth: usize) {
            let started = Instant::now();
            while self.arrivals(package).len() < nth {
                assert!(started.elapsed() < Duration::from_secs(60));
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }

    /// Holds back a package's last failure until the others are under way, or a
    /// slow machine might drop the host before asking it for them.
    fn wait_until(condition: impl Fn() -> bool) {
        let started = Instant::now();
        while !condition() && started.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn package_names(count: usize) -> Vec<String> {
        (0..count).map(|i| format!("fakepkg{i:02}")).collect()
    }

    /// Run `fetch` in a workspace that uses `packages`. Returns its result and
    /// the packages in the file it wrote, if it wrote one.
    fn fetch(
        packages: &[String],
        servers: &[&Server],
        limits: FetchLimits,
        fail_on_missing: bool,
    ) -> (Result<(), String>, Option<Vec<String>>) {
        let workspace = tempfile::tempdir().unwrap();
        let script: String = packages.iter().map(|p| format!("library({p})\n")).collect();
        std::fs::write(workspace.path().join("script.R"), script).unwrap();
        let args = FetchArgs {
            missing_only: false,
            fail_on_missing,
            output: ".raven/packages.json".into(),
            workspace: Some(workspace.path().to_owned()),
            base_urls: servers.iter().map(|s| s.base_url.clone()).collect(),
        };
        let result = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(run_fetch_with(args, WorkspaceTrust::Trusted, limits));
        let written = read_repo_db_file(&workspace.path().join(".raven/packages.json"))
            .ok()
            .map(|db| db.packages.into_iter().map(|p| p.name).collect());
        (result, written)
    }

    fn failure(answer: HostAnswer) -> String {
        match answer {
            HostAnswer::Failed(reason) => reason,
            HostAnswer::Record(_) => panic!("expected a failure, got a record"),
            HostAnswer::NotFound => panic!("expected a failure, got not found"),
        }
    }

    #[test]
    fn fetch_gets_every_package_when_requests_fail_once() {
        let server = Server::start(|package, nth| match (nth, package.as_bytes().last()) {
            (1, Some(b'0')) => Reply::CutShort,
            (1, Some(b'1')) => Reply::Status(429, "Retry-After: 0\r\n"),
            (1, Some(b'2')) => Reply::Status(500, ""),
            (1, Some(b'3')) => Reply::Status(503, ""),
            (1, Some(b'4')) => Reply::Status(408, ""),
            _ => Reply::Package,
        });
        let packages = package_names(20);
        let (result, written) = fetch(&packages, &[&server], QUICK, true);
        assert_eq!(result, Ok(()));
        assert_eq!(written, Some(packages));
    }

    /// The host works, so only the broken package is left out, and only
    /// `--fail-on-missing` makes that an error.
    #[test]
    fn fetch_keeps_what_it_got_when_one_package_always_fails() {
        for fail_on_missing in [false, true] {
            let others = AtomicUsize::new(0);
            let server = Server::start(move |package, nth| {
                if package != "fakepkg01" {
                    others.fetch_add(1, Ordering::SeqCst);
                    return Reply::Package;
                }
                if nth == 3 {
                    wait_until(|| others.load(Ordering::SeqCst) == 2);
                }
                Reply::Status(500, "")
            });
            let (result, written) = fetch(&package_names(3), &[&server], QUICK, fail_on_missing);
            assert_eq!(result.is_err(), fail_on_missing, "{result:?}");
            let expected = ["fakepkg00", "fakepkg02"].map(str::to_owned).to_vec();
            assert_eq!(written, Some(expected));
            assert_eq!(server.arrivals("fakepkg01").len(), 3);
        }
    }

    #[test]
    fn fetch_drops_a_silent_host_after_one_stall_and_asks_the_next() {
        let silent = Server::start(|_, _| Reply::Silence);
        let working = Server::start(|_, _| Reply::Package);
        let packages = package_names(30);
        let (result, written) = fetch(&packages, &[&silent, &working], QUICK_TO_STALL, true);
        assert_eq!(result, Ok(()));
        assert_eq!(written, Some(packages));
        // The requests already under way when the first one gave up.
        assert!(silent.requests.lock().unwrap().len() <= MAX_CONCURRENT_FETCHES);
    }

    #[test]
    fn fetch_drops_a_host_that_fails_every_request() {
        let server = Server::start(|_, _| Reply::Status(503, ""));
        let (result, written) = fetch(&package_names(80), &[&server], QUICK, false);
        let error = result.unwrap_err();
        assert!(error.contains("could not reach"), "{error}");
        assert!(error.contains("HTTP 503"), "{error}");
        assert_eq!(written, None);
        let requests = server.requests.lock().unwrap().len();
        assert!(
            requests <= 3 * MAX_CONCURRENT_FETCHES,
            "{requests} requests"
        );
    }

    #[test]
    fn an_answer_that_would_not_change_is_not_asked_for_again() {
        let server = Server::start(|package, _| match package {
            "absent" => Reply::Status(404, ""),
            "removed" => Reply::Status(410, ""),
            _ => Reply::Status(403, ""),
        });
        let host = server.host(QUICK);
        assert!(matches!(host.ask("absent"), HostAnswer::NotFound));
        assert!(matches!(host.ask("removed"), HostAnswer::NotFound));
        assert!(failure(host.ask("private")).contains("HTTP 403"));
        assert_eq!(server.requests.lock().unwrap().len(), 3);
    }

    #[test]
    fn retry_after_is_honored_up_to_a_limit() {
        let server = Server::start(|package, nth| match (package, nth) {
            ("soon", 1) => Reply::Status(429, "retry-after: 1\r\n"),
            ("late", _) => Reply::Status(429, "Retry-After: 3600\r\n"),
            _ => Reply::Package,
        });
        let host = server.host(QUICK);
        assert!(matches!(host.ask("soon"), HostAnswer::Record(_)));
        let arrivals = server.arrivals("soon");
        assert_eq!(arrivals.len(), 2);
        assert!(arrivals[1] - arrivals[0] >= Duration::from_secs(1));

        assert!(failure(host.ask("late")).contains("HTTP 429"));
        assert_eq!(server.arrivals("late").len(), 1);
    }

    #[test]
    fn a_stall_is_retried_once_and_only_on_a_host_that_seems_to_work() {
        let server = Server::start(|package, nth| match (package, nth) {
            ("stalls", _) | ("stalls_once", 1) => Reply::Silence,
            _ => Reply::Package,
        });
        let host = server.host(QUICK_TO_STALL);
        assert!(matches!(host.ask("works"), HostAnswer::Record(_)));
        assert!(matches!(host.ask("stalls_once"), HostAnswer::Record(_)));
        failure(host.ask("stalls"));
        assert_eq!(server.arrivals("stalls").len(), 2);
        // The last thing this host did was fail.
        failure(host.ask("stalls"));
        assert_eq!(server.arrivals("stalls").len(), 3);

        let unheard_from = server.host(QUICK_TO_STALL);
        failure(unheard_from.ask("stalls"));
        assert_eq!(server.arrivals("stalls").len(), 4);
    }

    /// Packages a host can't serve must not cost the ones it can, neither in
    /// the same round nor in the next.
    #[test]
    fn a_host_that_worked_is_dropped_only_after_many_failures_in_a_row() {
        let server = Server::start(|package, _| match package {
            "broken" => Reply::Status(500, ""),
            _ => Reply::Package,
        });
        let host = server.host(QUICK);
        let works = |package: &str| matches!(host.ask(package), HostAnswer::Record(_));
        let break_times = |count: usize| {
            for _ in 0..count {
                failure(host.ask("broken"));
            }
        };
        assert!(works("first"));
        break_times(FAILURES_TO_DROP - 1);
        assert!(works("second"), "one failure too few");
        break_times(FAILURES_TO_DROP - 1);
        assert!(works("third"), "the answer started the count again");
        break_times(FAILURES_TO_DROP);
        assert!(!works("skipped"));
        assert_eq!(server.arrivals("skipped").len(), 0);

        host.start_round();
        break_times(1);
        assert!(!works("skipped"), "one more failure drops it again");
        host.start_round();
        assert!(works("fourth"));
        break_times(1);
        assert!(works("fifth"));
    }

    #[test]
    fn a_host_that_never_answered_is_dropped_for_good_after_one_failure() {
        let server = Server::start(|package, _| match package {
            "broken" => Reply::Status(500, ""),
            _ => Reply::Package,
        });
        let host = server.host(QUICK);
        failure(host.ask("broken"));
        failure(host.ask("skipped"));
        host.start_round();
        failure(host.ask("skipped"));
        assert_eq!(server.arrivals("skipped").len(), 0);
    }

    /// The first package fails before a slower one shows the host works.
    #[test]
    fn a_late_answer_brings_a_dropped_host_back() {
        let (release, released) = mpsc::channel::<()>();
        let released = Mutex::new(released);
        let server = Server::start(move |package, _| match package {
            "broken" => Reply::Status(500, ""),
            "slow" => {
                let _ = released.lock().unwrap().recv();
                Reply::Package
            }
            _ => Reply::Package,
        });
        let host = server.host(QUICK);
        std::thread::scope(|scope| {
            let slow = scope.spawn(|| matches!(host.ask("slow"), HostAnswer::Record(_)));
            server.wait_for_request("slow", 1);
            failure(host.ask("broken"));
            failure(host.ask("skipped"));
            release.send(()).unwrap();
            assert!(slow.join().unwrap());
        });
        assert!(matches!(host.ask("later"), HostAnswer::Record(_)));
        assert_eq!(server.arrivals("skipped").len(), 0);
    }

    /// `fakepkg00` needs `fakedep`, which is asked for in a second round, when
    /// the last thing the host did was fail several packages.
    #[test]
    fn fetch_finds_dependencies_after_a_round_that_ended_in_failures() {
        let asked = AtomicUsize::new(0);
        let server = Server::start(move |package, nth| match package {
            "fakepkg00" => {
                asked.store(1, Ordering::SeqCst);
                Reply::PackageNeeding("fakedep")
            }
            "fakedep" => Reply::Package,
            _ => {
                if nth == 3 {
                    wait_until(|| asked.load(Ordering::SeqCst) == 1);
                }
                Reply::Status(500, "")
            }
        });
        let (result, written) = fetch(&package_names(6), &[&server], QUICK, false);
        assert_eq!(result, Ok(()));
        let expected = ["fakedep", "fakepkg00"].map(str::to_owned).to_vec();
        assert_eq!(written, Some(expected));
    }

    #[test]
    fn giving_up_on_a_host_ends_other_requests_waiting_to_retry() {
        let server = Server::start(|package, _| match package {
            "waiting" => Reply::Status(429, "Retry-After: 50\r\n"),
            _ => Reply::Status(500, ""),
        });
        let host = server.host(QUICK);
        let started = Instant::now();
        std::thread::scope(|scope| {
            let waiting = scope.spawn(|| failure(host.ask("waiting")));
            server.wait_for_request("waiting", 1);
            failure(host.ask("broken"));
            assert!(waiting.join().unwrap().contains("HTTP 429"));
        });
        assert!(started.elapsed() < Duration::from_secs(45));
        assert_eq!(server.arrivals("waiting").len(), 1);
    }

    #[test]
    fn no_retry_starts_after_the_retry_window() {
        let server = Server::start(|_, _| Reply::Status(500, ""));
        let host = server.host(FetchLimits {
            retry_window: Duration::ZERO,
            ..QUICK
        });
        failure(host.ask("broken"));
        assert_eq!(server.arrivals("broken").len(), 1);

        // Nor one that a long `Retry-After` would push past the window.
        let server = Server::start(|_, _| Reply::Status(429, "Retry-After: 50\r\n"));
        let host = server.host(FetchLimits {
            retry_window: Duration::from_secs(40),
            ..QUICK
        });
        let started = Instant::now();
        failure(host.ask("busy"));
        assert!(started.elapsed() < Duration::from_secs(40));
        assert_eq!(server.arrivals("busy").len(), 1);
    }

    fn read(exit_code: i32, stdout: &str) -> Response {
        read_response(
            "http://h/x",
            "exit",
            Some(exit_code),
            stdout.as_bytes(),
            "e",
        )
    }

    /// curl 8.7.1 exits 56 for a 404 over HTTP/2 when given `--fail`.
    #[test]
    fn not_found_comes_from_the_status_whatever_curl_exits_with() {
        for exit_code in [0, 22, 56] {
            for status in [404, 410] {
                let output = format!("HTTP/2 {status} \r\nserver: x\r\n\r\n\n{status}");
                assert_eq!(read(exit_code, &output), Response::NotFound);
            }
        }
    }

    #[test]
    fn curl_output_is_split_into_its_parts() {
        let record = |body: &str| Response::Record(body.to_owned());
        // A redirect, an interim answer, and a proxy each add a header block.
        let blocks = "HTTP/1.1 302 Found\r\nLocation: /y\r\n\r\nHTTP/1.1 103 Early Hints\r\n\r\n\
                      HTTP/2 200 \r\netag: x\r\n\r\n";
        assert_eq!(read(0, &format!("{blocks}{{\n}}\n\n200")), record("{\n}\n"));
        assert_eq!(read(0, "HTTP/1.1 200 OK\n\n{}\n200"), record("{}"));
        assert_eq!(read(0, "HTTP/1.1 200 OK\r\n\r\n\n200"), record(""));

        let kind = |exit_code, stdout: &str| match read(exit_code, stdout) {
            Response::Fault(fault) => fault.kind,
            other => panic!("{other:?}"),
        };
        // The status alone doesn't make a record: the body was cut short.
        assert_eq!(
            kind(18, "HTTP/1.1 200 OK\r\n\r\n{\n200"),
            FaultKind::Passing
        );
        assert_eq!(kind(52, "\n000"), FaultKind::Passing);
        assert_eq!(kind(28, "\n000"), FaultKind::TimedOut);
        // curl too broken to print a status, and an invalid certificate.
        assert_eq!(kind(2, ""), FaultKind::Final);
        assert_eq!(kind(60, "\n000"), FaultKind::Final);

        // Only the last block's header counts.
        let retry = |value: &str| {
            let first = "HTTP/1.1 302 Found\r\nRetry-After: 9\r\n\r\n";
            kind(
                0,
                &format!("{first}HTTP/1.1 503 X\r\nrEtry-aFter:{value}\r\n\r\nbusy\n503"),
            )
        };
        assert_eq!(
            retry(" 7 "),
            FaultKind::PassingAfter(Duration::from_secs(7))
        );
        assert_eq!(retry("Wed, 21 Oct 2015 07:28:00 GMT"), FaultKind::Passing);
        assert_eq!(retry("-1"), FaultKind::Passing);
        // Headers cut off before the blank line.
        assert_eq!(
            kind(56, "HTTP/1.1 429 X\r\nRetry-After: 3\n429"),
            FaultKind::PassingAfter(Duration::from_secs(3))
        );
    }

    #[test]
    fn a_failure_hides_mirror_credentials() {
        let url = "http://alice:S3CRET@h/x";
        for (exit_code, stdout) in [(0, "HTTP/1.1 503 X\r\n\r\n\n503"), (6, "\n000")] {
            let stderr = "curl: (6) Could not resolve host: alice:S3CRET@h";
            match read_response(url, "exit", Some(exit_code), stdout.as_bytes(), stderr) {
                Response::Fault(fault) => assert!(!fault.reason.contains("S3CRET")),
                other => panic!("{other:?}"),
            }
        }
        let host = RuniverseHost::new("http://alice:S3CRET@h/", QUICK);
        assert!(!host.to_string().contains("S3CRET"));
    }
}
