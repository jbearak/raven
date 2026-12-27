//! `raven packages fetch` against a server that misbehaves, run through the
//! binary: what it writes, what it says, and how it exits. The retry rules
//! themselves are tested beside `cli/packages/runiverse_host.rs`.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};

/// Serves a small record for every package, of which `needy` depends on
/// `fakedep`. `fault` says what the `n`th request
/// for a package gets instead, counting from 1: a status, or no answer at all
/// for status 0. The receiver yields each package as it is asked for.
fn serve(
    fault: impl Fn(&str, usize) -> Option<u16> + Send + Sync + 'static,
) -> (String, mpsc::Receiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let (sender, requests) = mpsc::channel();
    let counts: Arc<Mutex<HashMap<String, usize>>> = Arc::default();
    let fault = Arc::new(fault);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let (sender, counts, fault) = (sender.clone(), Arc::clone(&counts), Arc::clone(&fault));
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
                let package = path.rsplit('/').next().unwrap().to_owned();
                let nth = {
                    let mut counts = counts.lock().unwrap();
                    let count = counts.entry(package.clone()).or_default();
                    *count += 1;
                    *count
                };
                let _ = sender.send(package.clone());
                let (status, body) = match fault(&package, nth) {
                    Some(0) => {
                        let _ = reader.read_to_end(&mut Vec::new());
                        return;
                    }
                    Some(status) => (status, "busy".to_owned()),
                    None => {
                        let depends = if package == "needy" {
                            r#","_dependencies":[{"package":"fakedep","role":"Depends"}]"#
                        } else {
                            ""
                        };
                        let body = format!(
                            r#"{{"Package":"{package}","Version":"1.0.0","_exports":["f"]{depends}}}"#
                        );
                        (200, body)
                    }
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} Status\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            });
        }
    });
    (base_url, requests)
}

/// A workspace using three packages, and `raven packages fetch` for it.
fn fetch_command(base_url: &str) -> (tempfile::TempDir, Command) {
    let workspace = tempfile::tempdir().unwrap();
    std::fs::write(
        workspace.path().join("script.R"),
        "library(fakeone)\nlibrary(faketwo)\nlibrary(fakethree)\n",
    )
    .unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_raven"));
    command
        .args(["packages", "fetch", "--base-urls", base_url, "--workspace"])
        .arg(workspace.path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    (workspace, command)
}

fn written_packages(workspace: &tempfile::TempDir) -> Vec<String> {
    let text = std::fs::read_to_string(workspace.path().join(".raven/packages.json")).unwrap();
    let json: serde_json::Value = serde_json::from_str(&text).unwrap();
    let packages = json["packages"].as_array().unwrap();
    let name = |package: &serde_json::Value| package["name"].as_str().unwrap().to_owned();
    packages.iter().map(name).collect()
}

/// A busy server used to cost the package it refused, silently: the file came
/// out short and the command still succeeded.
#[test]
fn a_request_that_fails_once_does_not_lose_its_package() {
    let (base_url, _requests) = serve(|_, nth| (nth == 1).then_some(503));
    let (workspace, mut command) = fetch_command(&base_url);
    let output = command.output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert_eq!(
        written_packages(&workspace),
        ["fakeone", "fakethree", "faketwo"]
    );
    assert!(!stderr.contains("warning"), "{stderr}");
}

/// curl's own retries print each failed response ahead of the good one.
#[test]
fn retries_set_in_curlrc_lose_no_package() {
    let (base_url, _requests) = serve(|_, nth| (nth == 1).then_some(503));
    let (workspace, mut command) = fetch_command(&base_url);
    let curl_home = tempfile::tempdir().unwrap();
    std::fs::write(curl_home.path().join(".curlrc"), "retry = 3\n").unwrap();
    let output = command.env("CURL_HOME", curl_home.path()).output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert_eq!(
        written_packages(&workspace),
        ["fakeone", "fakethree", "faketwo"]
    );
}

/// The warning says to run `fetch` again. By then the file has `needy`, whose
/// dependency is what failed.
#[test]
fn a_second_run_adds_a_dependency_that_failed() {
    let (base_url, _requests) =
        serve(|package, nth| (package == "fakedep" && nth <= 3).then_some(503));
    let (workspace, mut command) = fetch_command(&base_url);
    std::fs::write(workspace.path().join("script.R"), "library(needy)\n").unwrap();
    for expected in [["needy"].as_slice(), &["fakedep", "needy"]] {
        let output = command.output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stderr}");
        assert_eq!(written_packages(&workspace), expected, "{stderr}");
    }
}

#[test]
fn packages_lost_to_the_network_are_named_apart_from_unknown_ones() {
    let (base_url, _requests) = serve(|package, _| match package {
        "fakeone" => Some(503),
        "faketwo" => Some(404),
        _ => None,
    });
    let run = |fail_on_missing: bool| {
        let (workspace, mut command) = fetch_command(&base_url);
        if fail_on_missing {
            command.arg("--fail-on-missing");
        }
        let output = command.output().unwrap();
        assert_eq!(written_packages(&workspace), ["fakethree"]);
        (
            output.status.success(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    };
    let (lenient, strict) = std::thread::scope(|scope| {
        let strict = scope.spawn(|| run(true));
        (run(false), strict.join().unwrap())
    });

    let (succeeded, stderr) = lenient;
    assert!(succeeded, "{stderr}");
    let line = |text: &str| stderr.lines().find(|l| l.contains(text)).unwrap_or("");
    let lost = line("could not be downloaded");
    assert!(lost.contains("fakeone"), "{stderr}");
    assert!(lost.contains("HTTP 503"), "{stderr}");
    assert!(!lost.contains("faketwo"), "{stderr}");
    let unknown = line("could not be resolved");
    assert!(unknown.contains("faketwo"), "{stderr}");
    assert!(!unknown.contains("fakeone"), "{stderr}");

    let (succeeded, stderr) = strict;
    assert!(!succeeded, "{stderr}");
    assert!(stderr.contains("2 package(s) could not"), "{stderr}");
}

/// Ctrl-C reaches the terminal's whole process group: Raven and its curls.
#[cfg(unix)]
#[test]
fn ctrl_c_stops_at_once_and_leaves_no_file() {
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    use std::time::{Duration, Instant};

    // One package waits for an answer while the others wait to be retried.
    let (base_url, requests) = serve(|package, _| Some(if package == "fakeone" { 0 } else { 503 }));
    let (workspace, mut command) = fetch_command(&base_url);
    // A shell starts background jobs with SIGINT ignored, and children inherit
    // that, so restore the terminal's default in case the tests run in one.
    // SAFETY: `signal` is async-signal-safe.
    unsafe {
        command.pre_exec(|| {
            libc::signal(libc::SIGINT, libc::SIG_DFL);
            Ok(())
        });
    }
    let mut child = command.process_group(0).spawn().unwrap();
    for _ in 0..3 {
        requests.recv_timeout(Duration::from_secs(60)).unwrap();
    }
    let interrupted = Instant::now();
    // SAFETY: signals the process group created for the child above, which
    // hasn't been waited for, so its id can't have been reused.
    assert_eq!(
        unsafe { libc::killpg(child.id() as libc::pid_t, libc::SIGINT) },
        0
    );
    let status = child.wait().unwrap();
    assert_eq!(status.signal(), Some(libc::SIGINT));
    assert!(interrupted.elapsed() < Duration::from_secs(10));
    let left: Vec<_> = std::fs::read_dir(workspace.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(left, ["script.R"]);
}
