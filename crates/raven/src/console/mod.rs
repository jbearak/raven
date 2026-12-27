//! `raven console`: a native terminal front end for R.
//!
//! R is embedded in-process on the main thread: the console finds the user's
//! R (see `discovery`), loads its `libR` at runtime (see `libr`), installs
//! itself as R's console callbacks, and hands control to R's own main loop.
//! R then calls back into `read_console` whenever it wants input, and the
//! console answers with a line editor (reedline) — so everything R does at
//! its prompt (autoprint, `.Last.value`, task callbacks, `browser()`, error
//! recovery) is exactly what plain R does.
//!
//! # Thread and safety model
//!
//! * Only the main thread touches R. The socket thread (`ipc`), the output
//!   flusher, and the hang-up watcher (`sys`) never do.
//! * A `fork()` child of R (`parallel::mclapply` workers) has only the main
//!   thread. Its console output bypasses every lock and buffer shared with
//!   the threads it lost and goes straight to the terminal (`output`).
//! * Every R operation the console starts itself goes through `shim.c`, which
//!   runs it under `R_ToplevelExec` so an R error or interrupt (a `longjmp`)
//!   can never cross a Rust frame. Callbacks R invokes (`WriteConsoleEx`, …)
//!   never call back into R.
//! * The line editor is taken out of the thread-local `State` while it runs,
//!   so a nested `ReadConsole` (R code run from the idle event pump asking for
//!   input) sees no editor and falls back to a plain line read instead of
//!   re-entering reedline.
//!
//! # Input state machine
//!
//! A submission (typed, or received over the socket) becomes a queue of
//! lines. `ReadConsole` drains one line per call, answering R's continuation
//! prompts silently, until the queue is empty and R asks at a top-level
//! prompt again — that marks the submission finished. An uncaught error or an
//! interrupt makes R call `ResetConsole`, which discards the rest of the
//! queue (so the lines after a failed `read.csv()` don't run). Queued lines
//! and socket requests are only ever fed to R's own REPL prompts, never to
//! `readline()`/`menu()`/`scan()` input (R marks those with `hist = 0`).

mod dap;
mod discovery;
mod editor;
mod folder_history;
mod ipc;
mod lexer;
mod libr;
mod local_socket;
mod output;
mod sys;
mod term;

use std::cell::RefCell;
use std::collections::VecDeque;
use std::ffi::{CStr, CString, OsString, c_char, c_int};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::time::{Duration, Instant};

use reedline::{EditCommand, Reedline, Signal};

use editor::{EditMode, IndentRequest, PromptKind, RPrompt};
use libr::Sexp;
use output::ColorMode;

const HELPERS_R: &str = include_str!("helpers.R");
/// How often R's event loop is serviced while the editor waits for input.
const EVENT_PUMP_INTERVAL: Duration = Duration::from_millis(33);

struct Options {
    r_home: Option<PathBuf>,
    ipc: Option<PathBuf>,
    dap: Option<PathBuf>,
    edit_mode: EditMode,
    color: ColorMode,
    history_file: Option<PathBuf>,
    r_args: Vec<OsString>,
}

pub fn print_help() {
    println!(
        "raven console — an R console with syntax highlighting, completion, and colored output

Usage: raven console [OPTIONS] [R OPTIONS...]

Options:
  --r-home DIR          Use the R installation at DIR (default: $R_HOME, else `R RHOME`)
  --edit-mode MODE      emacs (default) or vi
  --color-output MODE   streams (default), values, or off
  --history-file PATH   Where to keep input history (and, in PATH.folders, the folder
                        of each entry, for suggestions as you type)
  --no-history          Keep history in memory only
  --ipc PATH            Listen for code from an editor on this local socket
  --dap PATH            Serve the R debugger (Debug Adapter Protocol) on this local socket
                        (on Windows, a named pipe derived from PATH)
  --help                Show this help

Every other option is passed to R unchanged (e.g. --no-save, --vanilla, -q).
With -e EXPR, -f FILE, or --file=FILE, plain R runs the program and exits."
    );
}

fn parse_args(args: Vec<OsString>) -> Result<Option<Options>, String> {
    let mut o = Options {
        r_home: None,
        ipc: None,
        dap: None,
        edit_mode: EditMode::Emacs,
        color: if std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty()) {
            ColorMode::Off
        } else {
            ColorMode::Streams
        },
        history_file: default_history_file(),
        r_args: Vec::new(),
    };
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        let mut value = |name: &str| -> Result<OsString, String> {
            it.next().ok_or_else(|| format!("{name} needs a value"))
        };
        match a.to_str() {
            // The rest belongs to the R program (`commandArgs(TRUE)`).
            Some("--args") => {
                o.r_args.push(a);
                o.r_args.extend(it.by_ref());
            }
            Some("--help") => return Ok(None),
            Some("--r-home") => o.r_home = Some(PathBuf::from(value("--r-home")?)),
            Some("--ipc") => o.ipc = Some(PathBuf::from(value("--ipc")?)),
            Some("--dap") => o.dap = Some(PathBuf::from(value("--dap")?)),
            Some("--history-file") => {
                o.history_file = Some(PathBuf::from(value("--history-file")?))
            }
            Some("--no-history") => o.history_file = None,
            Some("--edit-mode") => {
                o.edit_mode = match value("--edit-mode")?.to_str() {
                    Some("emacs") => EditMode::Emacs,
                    Some("vi") => EditMode::Vi,
                    _ => return Err("--edit-mode must be emacs or vi".into()),
                }
            }
            Some("--color-output") => {
                let v = value("--color-output")?;
                o.color = v
                    .to_str()
                    .and_then(ColorMode::parse)
                    .ok_or("--color-output must be streams, values, or off")?;
            }
            _ => o.r_args.push(a),
        }
    }
    Ok(Some(o))
}

fn default_history_file() -> Option<PathBuf> {
    if cfg!(windows) {
        let appdata = std::env::var_os("APPDATA").map(PathBuf::from)?;
        return Some(appdata.join("raven").join("console_history"));
    }
    let home = std::env::var_os("HOME").map(PathBuf::from)?;
    let dir = if cfg!(target_os = "macos") {
        home.join("Library/Application Support/raven")
    } else {
        std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .unwrap_or_else(|| home.join(".local/share"))
            .join("raven")
    };
    Some(dir.join("console_history"))
}

/// Entry point for `raven console`. Never returns on success: R's main loop
/// exits the process itself (`q()`).
pub fn main(args: Vec<OsString>, trust: crate::workspace_trust::WorkspaceTrust) -> i32 {
    let opts = match parse_args(args) {
        Ok(Some(o)) => o,
        Ok(None) => {
            print_help();
            return 0;
        }
        Err(e) => {
            eprintln!("raven console: {e}");
            return 2;
        }
    };

    if !trust.is_trusted() {
        eprintln!("raven console: cannot run R in an untrusted workspace");
        return 2;
    }

    // A console needs a terminal. Anything else (pipes, CI) gets plain R,
    // and so does a program given on the command line (`-e`, `-f`), which
    // plain R runs and then exits.
    let interactive = sys::stdin_and_stdout_are_terminals() && !runs_a_program(&opts.r_args);
    let mut opts = opts;
    if interactive && !sys::prepare_terminal() {
        opts.color = ColorMode::Off;
    }

    let install = match discovery::discover(opts.r_home.as_deref()) {
        #[cfg(unix)]
        Ok(discovery::Discovered::NeedsReexec(install, env)) => {
            let err = discovery::reexec(&env);
            return fallback(
                Some(&install.home),
                &opts,
                &format!("could not restart with R's environment: {err}"),
            );
        }
        Ok(discovery::Discovered::Ready(install)) => install,
        Err(e) => return fallback(e.home.as_deref(), &opts, &e.reason),
    };
    if !interactive {
        return fallback(Some(&install.home), &opts, "");
    }
    let lib = match libr::load(&install.libr) {
        Ok(l) => l,
        Err(reason) => return fallback(Some(&install.home), &opts, &reason),
    };
    // SAFETY: called once, on the main thread, before R is initialised.
    if let Err(reason) = unsafe { init_r(lib, &opts, &install.home) } {
        return fallback(Some(&install.home), &opts, &reason);
    }
    // SAFETY: as above; R is initialised but its main loop not set up.
    unsafe { start_r(lib, opts) }
}

/// R's arguments name a program to run (`-e EXPR`, `-f FILE`, `--file=FILE`)
/// rather than asking for an interactive session. Arguments after `--args`
/// belong to that program, not to R.
fn runs_a_program(r_args: &[OsString]) -> bool {
    r_args
        .iter()
        .map(|a| a.to_string_lossy())
        .take_while(|a| a != "--args")
        .any(|a| a == "-e" || a == "-f" || a.starts_with("--file="))
}

/// Run plain R instead (same installation when known), after saying why.
fn fallback(home: Option<&std::path::Path>, opts: &Options, reason: &str) -> i32 {
    if !reason.is_empty() {
        eprintln!("\x1b[2mraven console: {reason}; starting plain R\x1b[0m");
    }
    let err = discovery::exec_plain_r(home, &opts.r_args);
    eprintln!("raven console: could not start R: {err}");
    127
}

// ---- R thread state ---------------------------------------------------------

struct State {
    editor: Option<Reedline>,
    /// For `hist == 0` input (`readline()` and friends).
    plain_editor: Option<Reedline>,
    /// Lines of the submission being fed to R.
    pending: VecDeque<String>,
    /// Location-tagged top-level expressions not yet rendered and fed (the
    /// debugger renders each one just before it runs; see `dap`).
    segments: VecDeque<dap::Segment>,
    /// Lines of the current rendered segment still to feed without echo
    /// (its original lines were echoed instead).
    quiet_lines: usize,
    /// Echo each pending line as it is fed (socket submissions).
    echo: bool,
    /// The socket request that owns `pending`, if any.
    request: Option<ipc::Request>,
    /// ResetConsole fired during the current request.
    request_failed: bool,
    /// Browser depth (0 = top level) the current request started at.
    request_level: u32,
    /// Browser depth (0 = top level) of the prompt the submission started at.
    start_level: u32,
    /// Submissions set aside while a deeper `browser()` runs (innermost last).
    suspended: Vec<Submission>,
    /// The rest of a line too long for R's input buffer; R reads it next.
    overflow: String,
    /// The user's half-typed buffer, set aside while a socket request runs.
    stash: Option<(String, usize)>,
    ipc: Option<ipc::Server>,
    break_flag: Arc<AtomicBool>,
    indent: Arc<IndentRequest>,
    set_width_fn: Sexp,
    release_hook_fn: Sexp,
    depth: u32,
}

/// A partly fed submission, parked while a nested `browser()` it started runs.
struct Submission {
    pending: VecDeque<String>,
    segments: VecDeque<dap::Segment>,
    quiet_lines: usize,
    echo: bool,
    request: Option<ipc::Request>,
    request_failed: bool,
    request_level: u32,
    start_level: u32,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

fn with_state<T>(f: impl FnOnce(&mut State) -> T) -> Option<T> {
    STATE.with(|s| s.borrow_mut().as_mut().map(f))
}

/// argv for R: program name, the console's own options (`extra`), then the
/// user's, which may end in `--args` and the program's arguments. The strings
/// must outlive R, so they are leaked.
fn r_argv(opts: &Options, extra: &[&[u8]]) -> &'static mut [*mut c_char] {
    let leak = |s: &[u8]| CString::new(s).unwrap_or_default().into_raw();
    let mut argv = vec![leak(b"R")];
    argv.extend(extra.iter().map(|e| leak(e)));
    for a in &opts.r_args {
        #[cfg(unix)]
        let a = std::os::unix::ffi::OsStrExt::as_bytes(a.as_os_str());
        #[cfg(windows)]
        let a = a.to_string_lossy();
        #[cfg(windows)]
        let a = a.as_bytes();
        argv.push(leak(a));
    }
    Vec::leak(argv)
}

/// Initialise R and install the console's callbacks (Unix): R-exts §8.1's
/// embedding sequence, with `--no-readline` (the console owns line editing).
#[cfg(unix)]
unsafe fn init_r(
    lib: &'static libr::LibR,
    opts: &Options,
    _home: &std::path::Path,
) -> Result<(), String> {
    let u = &lib.unix;
    let argv = r_argv(opts, &[b"--no-readline"]);
    // SAFETY: documented embedding sequence: initialise, then replace the
    // console callbacks; the caller sets up and runs the main loop.
    unsafe {
        (u.initialize_r)(argv.len() as c_int, argv.as_mut_ptr());
        *u.r_interactive = 1;
        *u.r_outputfile = std::ptr::null_mut();
        *u.r_consolefile = std::ptr::null_mut();
        *u.ptr_write_console = None;
        *u.ptr_write_console_ex = Some(write_console_ex);
        // R calls the C wrapper, which calls `read_console` and raises any
        // interrupt it reports once the Rust frames are gone.
        libr::raven_set_read_console(read_console);
        *u.ptr_read_console = Some(libr::raven_read_console);
        *u.ptr_reset_console = Some(reset_console);
        *u.ptr_flush_console = Some(flush_console);
        *u.ptr_clearerr_console = Some(noop);
        *u.ptr_show_message = Some(show_message);
        *u.ptr_busy = Some(busy);
        *u.r_wait_usec = 10_000;
    }
    Ok(())
}

/// Initialise R and install the console's callbacks (Windows): the sequence
/// of R's own embedding example (`src/gnuwin32/front-ends/rtest.c`), with
/// R's command-line options applied first, as Rterm does. `R_SetParams`
/// reads `Renviron.site` and the user's `.Renviron`.
#[cfg(windows)]
unsafe fn init_r(
    lib: &'static libr::LibR,
    opts: &Options,
    home: &std::path::Path,
) -> Result<(), String> {
    const LINK_DLL: c_int = 2;
    let w = &lib.windows;
    // SAFETY: an all-zero Rstart is a valid bit pattern (null pointers,
    // `None` callbacks); R_DefParamsEx then fills in every field.
    let mut rp: libr::Rstart = unsafe { std::mem::zeroed() };
    // SAFETY: as above.
    if unsafe { (w.r_def_params_ex)(&mut rp, 1) } != 0 {
        return Err("this R is older than 4.2, which Raven's console needs on Windows".into());
    }
    let argv = r_argv(opts, &[]);
    // R_common_command_line compacts the array it is given; commandArgs()
    // gets the untouched copy.
    let all: &'static mut [*mut c_char] = Vec::leak(argv.to_vec());
    let mut argc = argv.len() as c_int;
    // SAFETY: R's documented startup sequence, on the main thread, before
    // R is set up; every pointer handed over lives for the process.
    unsafe {
        if let Some(start) = w.r_set_start_time {
            start();
        }
        (w.r_common_command_line)(&mut argc, argv.as_mut_ptr(), &mut rp);
        rp.rhome = CString::new(home.to_string_lossy().as_bytes())
            .unwrap_or_default()
            .into_raw();
        rp.home = (w.get_r_user)();
        rp.character_mode = LINK_DLL;
        rp.r_interactive = 1;
        // R calls the C wrapper, which calls `read_console` and raises any
        // interrupt it reports once the Rust frames are gone.
        libr::raven_set_read_console(read_console);
        rp.read_console = Some(libr::raven_read_console);
        rp.write_console = None;
        rp.write_console_ex = Some(write_console_ex);
        rp.call_back = Some(noop);
        rp.show_message = Some(show_message);
        rp.yes_no_cancel = Some(yes_no_cancel);
        rp.busy = Some(busy);
        rp.reset_console = Some(reset_console);
        rp.flush_console = Some(flush_console);
        rp.clearerr_console = Some(noop);
        (w.r_set_params)(&mut rp);
        (w.r_set_command_line_arguments)(all.len() as c_int, all.as_mut_ptr());
        if let Some(initapp) = w.ga_initapp {
            initapp(0, std::ptr::null_mut());
        }
    }
    Ok(())
}

unsafe fn start_r(lib: &'static libr::LibR, opts: Options) -> i32 {
    sys::init(lib);
    sys::watch_for_hangup();
    output::init(opts.color, output::Headers::default());

    let break_flag = Arc::new(AtomicBool::new(false));
    let indent = Arc::new(IndentRequest::default());
    let subscribers = Arc::new(std::sync::Mutex::new(Vec::new()));
    let ipc = opts.ipc.as_ref().and_then(|p| {
        match ipc::Server::start(p, break_flag.clone(), subscribers.clone()) {
            Ok(s) => Some(s),
            Err(e) => {
                eprintln!("raven console: cannot listen on {}: {e}", p.display());
                None
            }
        }
    });

    STATE.with(|s| {
        *s.borrow_mut() = Some(State {
            editor: None,
            plain_editor: None,
            pending: VecDeque::new(),
            segments: VecDeque::new(),
            quiet_lines: 0,
            echo: false,
            request: None,
            request_failed: false,
            request_level: 0,
            start_level: 0,
            suspended: Vec::new(),
            overflow: String::new(),
            stash: None,
            ipc,
            break_flag: break_flag.clone(),
            indent: indent.clone(),
            set_width_fn: std::ptr::null_mut(),
            release_hook_fn: std::ptr::null_mut(),
            depth: 0,
        })
    });

    // Runs the site and user profiles (including Raven's plot/data-viewer
    // bootstrap via R_PROFILE_USER) and prints the banner.
    // SAFETY: as above.
    unsafe { (lib.setup_rmainloop)() };

    // The helpers need a live R; build the editor once they exist.
    let helpers = load_helpers();
    let complete_fn = helpers
        .as_ref()
        .map(|h| h.complete)
        .unwrap_or(std::ptr::null_mut());
    let set_width_fn = helpers
        .as_ref()
        .map(|h| h.set_width)
        .unwrap_or(std::ptr::null_mut());
    let release_hook_fn = helpers
        .as_ref()
        .map(|h| h.release_hook)
        .unwrap_or(std::ptr::null_mut());
    if let Some(h) = helpers {
        output::get().set_headers(h.headers);
    }
    if opts.dap.is_some()
        && let Err(e) = dap::init(opts.dap.as_deref(), break_flag.clone(), subscribers)
    {
        eprintln!("\x1b[2mraven console: {e}\x1b[0m");
    }
    // From here on a breakpoint mirror is answered `ok` or, if the debugger
    // didn't start, `unavailable` (never again `not-ready`).
    dap::init_settled();
    let printer = reedline::ExternalPrinter::new(4096);
    let printer_tx = printer.sender();
    let mut ed = editor::build(editor::EditorConfig {
        mode: opts.edit_mode,
        history_file: opts.history_file.clone(),
        complete_fn,
        break_flag: break_flag.clone(),
        indent,
        printer,
    });
    let ipc_for_idle = with_state(|s| s.ipc.clone()).flatten();
    let flag_for_idle = break_flag.clone();
    let mut pump = event_pump();
    ed = ed.with_idle_callback(Box::new(move || {
        pump();
        output::get().pump_editor();
        if dap::has_work() {
            dap::service();
            note_r_ran();
        }
        if sys::hung_up()
            || ACCEPTING.load(Ordering::Relaxed)
                && ipc_for_idle.as_ref().is_some_and(ipc::Server::has_pending)
        {
            flag_for_idle.store(true, Ordering::Relaxed);
        }
    }));
    let mut pump = event_pump();
    let abort = dap::input_abort_signal();
    let idle = move || {
        pump();
        if sys::hung_up() {
            abort.store(true, Ordering::SeqCst);
        }
    };
    let plain = editor::build_plain(Box::new(idle), dap::input_abort_signal());
    with_state(|s| {
        s.editor = Some(ed);
        s.plain_editor = Some(plain);
        s.set_width_fn = set_width_fn;
        s.release_hook_fn = release_hook_fn;
    });
    PRINTER.with(|p| *p.borrow_mut() = Some(printer_tx));

    // SAFETY: as above. R exits the process from q(); this does not return.
    unsafe { (lib.run_rmainloop)() };
    0
}

/// What the R thread is doing, as the socket and debugger threads see it.
/// Written only by [`read_new_input`]; read through [`r_wait`] wherever
/// another thread decides what an interrupt, Stop, Pause, or Inspect Last
/// Error can do right now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum RWait {
    /// R is running code: a signal interrupts it.
    Evaluating = 0,
    /// The editor waits at R's top-level prompt, outside any browser.
    IdleTopLevel = 1,
    /// Another REPL prompt (`+`, `Browse>`, a nested top level), or R is
    /// still starting up.
    OtherPrompt = 2,
    /// `readline()`, `menu()`, or `scan()` waits for the user's answer.
    UserInput = 3,
}

static R_WAIT: AtomicU8 = AtomicU8::new(RWait::OtherPrompt as u8);

pub(crate) fn r_wait() -> RWait {
    match R_WAIT.load(Ordering::SeqCst) {
        0 => RWait::Evaluating,
        1 => RWait::IdleTopLevel,
        3 => RWait::UserInput,
        _ => RWait::OtherPrompt,
    }
}

fn set_r_wait(wait: RWait) {
    R_WAIT.store(wait as u8, Ordering::SeqCst);
}

/// Held while R leaves a prompt for evaluation and while the debugger's Stop
/// decides what to do, so Stop either sees R still waiting for an answer (and
/// [`read_new_input`] finds its abort on the way out) or sees R evaluating
/// (and interrupts that) — never an answer slipping between the two.
static R_WAIT_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Run `f` on what R is doing, with no move out of a prompt in between.
pub(crate) fn with_r_wait<T>(f: impl FnOnce(RWait) -> T) -> T {
    let _guard = R_WAIT_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    f(r_wait())
}

/// The editor is at a prompt where it would start a queued request now (the
/// idle callback only interrupts the editor for requests it can serve, so a
/// request that has to wait never spins the read loop).
static ACCEPTING: AtomicBool = AtomicBool::new(false);

/// Services R's event loop while an editor waits for input. reedline calls
/// its idle callback on every loop iteration (including after each key), so
/// the R work is throttled to [`EVENT_PUMP_INTERVAL`].
fn event_pump() -> impl FnMut() + Send {
    let mut last = Instant::now();
    move || {
        if last.elapsed() >= EVENT_PUMP_INTERVAL {
            last = Instant::now();
            // SAFETY: only reached on the R thread, inside `read_line` while R
            // is idle; the shim guards jumps.
            if unsafe { libr::raven_pump_events() } != 0 {
                note_r_ran();
            }
        }
    }
}

/// Whether R code may have run since the completer last asked. The completer
/// keeps functions' argument names between the keys typed while its menu is
/// open, and any R code can change them: what the last prompt ran, an event
/// handler (a `later` callback), or a debugger request.
static R_RAN: AtomicBool = AtomicBool::new(true);

fn note_r_ran() {
    R_RAN.store(true, Ordering::Relaxed);
}

/// Whether R code may have run since the last call.
fn take_r_ran() -> bool {
    R_RAN.swap(false, Ordering::Relaxed)
}

thread_local! {
    static PRINTER: RefCell<Option<std::sync::mpsc::SyncSender<String>>> = const { RefCell::new(None) };
}

struct Helpers {
    complete: Sexp,
    set_width: Sexp,
    release_hook: Sexp,
    headers: output::Headers,
}

/// Evaluate `helpers.R` into its private environment.
fn load_helpers() -> Option<Helpers> {
    let code = CString::new(HELPERS_R).ok()?;
    let mut env: Sexp = std::ptr::null_mut();
    // SAFETY: R thread, R idle; the shim guards jumps.
    if unsafe { libr::raven_eval(code.as_ptr(), std::ptr::null_mut(), &mut env) } != 0 {
        return None;
    }
    let get = |name: &str| -> Option<Sexp> {
        let c = CString::new(name).ok()?;
        let mut out: Sexp = std::ptr::null_mut();
        // SAFETY: as above; `env` is preserved.
        (unsafe { libr::raven_eval(c.as_ptr(), env, &mut out) } == 0).then_some(out)
    };
    let complete = get("complete")?;
    let set_width = get("set_width")?;
    let release_hook = get("release_output_hook")?;
    let mut headers = output::Headers::default();
    if let Some(h) = get("headers") {
        let mut out: Sexp = std::ptr::null_mut();
        // SAFETY: as above.
        if unsafe { libr::raven_call(h, 0, std::ptr::null(), &mut out) } == 0 {
            // SAFETY: preserved result.
            let v = unsafe { libr::strings(out) };
            // SAFETY: releases the shim's reference.
            unsafe { libr::raven_release(out) };
            let mut bucket = None;
            for s in v {
                match s.as_str() {
                    "E" => bucket = Some(true),
                    "W" => bucket = Some(false),
                    _ => match bucket {
                        Some(true) if !headers.error.contains(&s) => headers.error.push(s),
                        Some(false) if !headers.warning.contains(&s) => headers.warning.push(s),
                        _ => {}
                    },
                }
            }
        }
        // SAFETY: releases the reference `get` took.
        unsafe { libr::raven_release(h) };
    }
    Some(Helpers {
        complete,
        set_width,
        release_hook,
        headers,
    })
}

/// The console must own R's output hook: output written behind its back
/// (colorout writes straight to the terminal) would bypass ordering, the
/// editor's above-the-prompt printing, and the socket echo. Checked after the
/// profiles run and at every prompt (a cheap pointer comparison).
///
/// Windows R keeps its callbacks private (they are set once, through
/// `R_SetParams`), so nothing can replace them there.
#[cfg(windows)]
fn reclaim_output_hook() {}

#[cfg(unix)]
fn reclaim_output_hook() {
    let lib = &libr::get().unix;
    // SAFETY: R thread; plain reads/writes of R's callback globals.
    let ours = unsafe { *lib.ptr_write_console_ex }
        .is_some_and(|f| std::ptr::fn_addr_eq(f, write_console_ex as libr::WriteConsoleExFn));
    if ours {
        return;
    }
    let fun = with_state(|s| s.release_hook_fn).unwrap_or(std::ptr::null_mut());
    let mut who = String::new();
    if !fun.is_null() {
        let mut out: Sexp = std::ptr::null_mut();
        // SAFETY: R thread, R idle; the shim guards jumps.
        if unsafe { libr::raven_call(fun, 0, std::ptr::null(), &mut out) } == 0 {
            // SAFETY: preserved result; released right after.
            who = unsafe { libr::strings(out) }
                .into_iter()
                .next()
                .unwrap_or_default();
            unsafe { libr::raven_release(out) };
        }
    }
    // SAFETY: as above.
    unsafe {
        *lib.ptr_write_console = None;
        *lib.ptr_write_console_ex = Some(write_console_ex);
        *lib.r_outputfile = std::ptr::null_mut();
        *lib.r_consolefile = std::ptr::null_mut();
    }
    let what = if who.is_empty() {
        "another package".to_string()
    } else {
        who
    };
    output::get().write(
        format!("\x1b[2mraven console: {what} replaced the console's output; turned it off for this session (Raven colors output itself)\x1b[0m\n").as_bytes(),
        0,
    );
}

// ---- callbacks R invokes ----------------------------------------------------

unsafe extern "C" fn write_console_ex(buf: *const c_char, len: c_int, otype: c_int) {
    let _ = std::panic::catch_unwind(|| {
        if buf.is_null() || len <= 0 {
            return;
        }
        // SAFETY: R passes a buffer of `len` bytes.
        let bytes = unsafe { std::slice::from_raw_parts(buf.cast::<u8>(), len as usize) };
        // A forked worker (`mclapply`) must not touch state shared with
        // threads it did not inherit (the debugger's, the output buffer's).
        if output::forked() {
            output::write_forked(bytes, otype);
            return;
        }
        if otype == 0 && dap::active() {
            let text = dap::filter_output(&String::from_utf8_lossy(bytes));
            if !text.is_empty() {
                output::get().write(text.as_bytes(), otype);
            }
            return;
        }
        output::get().write(bytes, otype);
    });
}

unsafe extern "C" fn flush_console() {
    let _ = std::panic::catch_unwind(|| output::get().flush());
}

unsafe extern "C" fn noop() {}

/// R's macOS (Aqua) builds call `R_Busy(1)` just before `system()` and
/// `system2()` start a child, so write out buffered output first: the child
/// writes straight to the terminal and must not overtake it.
unsafe extern "C" fn busy(which: c_int) {
    if which == 1 {
        let _ = std::panic::catch_unwind(|| output::get().flush());
    }
}

unsafe extern "C" fn show_message(msg: *const c_char) {
    let _ = std::panic::catch_unwind(|| {
        if msg.is_null() {
            return;
        }
        // SAFETY: NUL-terminated string from R.
        let m = unsafe { CStr::from_ptr(msg) }.to_string_lossy();
        output::get().write(format!("{m}\n").as_bytes(), 1);
    });
}

/// Windows R's question for `q()` ("Save workspace image?"): asked on the
/// terminal, as Rterm does. 1 = yes, -1 = no, 0 = cancel.
#[cfg(windows)]
unsafe extern "C" fn yes_no_cancel(question: *const c_char) -> c_int {
    std::panic::catch_unwind(|| {
        let q = if question.is_null() {
            String::new()
        } else {
            // SAFETY: NUL-terminated string from R.
            unsafe { CStr::from_ptr(question) }
                .to_string_lossy()
                .into_owned()
        };
        output::get().flush();
        loop {
            let Some(answer) = plain_read(&format!("{q} [y/n/c]: ")) else {
                return 0;
            };
            match answer.trim().chars().next().map(|c| c.to_ascii_lowercase()) {
                Some('y') => return 1,
                Some('n') => return -1,
                Some('c') => return 0,
                _ => {}
            }
        }
    })
    .unwrap_or(0)
}

/// R calls this after an uncaught error or an interrupt (including `Q` in
/// the browser): discard whatever is left of the current submission *and* of
/// any submission parked behind a nested browser — errors stop the rest of
/// what was sent, wherever it was waiting. Parked socket requests are
/// reported as failed.
unsafe extern "C" fn reset_console() {
    let _ = std::panic::catch_unwind(|| {
        dap::note_reset();
        let parked = with_state(|s| {
            s.pending.clear();
            s.segments.clear();
            s.quiet_lines = 0;
            if s.request.is_some() {
                s.request_failed = true;
            }
            std::mem::take(&mut s.suspended)
        })
        .unwrap_or_default();
        for sub in parked {
            if let Some(r) = sub.request {
                r.finish("error");
            }
        }
    });
}

thread_local! {
    /// Set by an input path when Ctrl-C there means "interrupt R" (plain
    /// input, continuation lines); `read_console` hands it to the C wrapper.
    static INTERRUPT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn request_interrupt() {
    INTERRUPT.with(|i| i.set(true));
}

unsafe extern "C" fn read_console(
    prompt: *const c_char,
    buf: *mut u8,
    len: c_int,
    hist: c_int,
    interrupt: *mut c_int,
) -> c_int {
    let r = read_console_inner(prompt, buf, len, hist);
    if INTERRUPT.with(|i| i.replace(false)) && !interrupt.is_null() {
        // SAFETY: the shim passes a valid out-pointer.
        unsafe { *interrupt = 1 };
        // What R would discard on the interrupt anyway.
        with_state(|s| {
            s.pending.clear();
            s.overflow.clear();
        });
    }
    r
}

fn read_console_inner(prompt: *const c_char, buf: *mut u8, len: c_int, hist: c_int) -> c_int {
    let prompt = if prompt.is_null() {
        String::new()
    } else {
        // SAFETY: NUL-terminated prompt from R.
        unsafe { CStr::from_ptr(prompt) }
            .to_string_lossy()
            .into_owned()
    };
    if buf.is_null() || len < 2 {
        return 0;
    }
    let cap = (len - 1) as usize; // room for the NUL
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // Every path is bounded here, once: whatever doesn't fit in R's
        // buffer is kept and handed to R on its next read.
        read_console_impl(&prompt, hist, cap).map(|mut line| {
            let chunk = take_chunk(&mut line, cap);
            if !line.is_empty() {
                with_state(|s| s.overflow = line);
            }
            chunk
        })
    }));
    let line = match r {
        Ok(Some(l)) => l,
        Ok(None) | Err(_) => return 0, // EOF
    };
    let bytes = line.as_bytes();
    debug_assert!(bytes.len() <= cap);
    let n = bytes.len().min(cap);
    // SAFETY: `buf` has `len` bytes; we write at most `cap` plus a NUL.
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), buf, n);
        *buf.add(n) = 0;
    }
    1
}

fn classify(prompt: &str, hist: c_int) -> PromptKind {
    if hist == 0 {
        return PromptKind::Other;
    }
    if is_browser_prompt(prompt) {
        return PromptKind::Browser;
    }
    if option_string(c"continue").is_some_and(|c| c == prompt) {
        return PromptKind::Continuation;
    }
    // Any other REPL prompt (the `prompt` option, or a prompt set by a
    // package) is treated as top level.
    PromptKind::TopLevel
}

/// `getOption(name)` if it is a string (through the shim: looking up the
/// option's symbol can allocate, and so jump).
fn option_string(name: &CStr) -> Option<String> {
    let mut buf = [0 as c_char; 256];
    // SAFETY: R thread, R idle; the buffer is valid for its length.
    let found =
        unsafe { libr::raven_option_string(name.as_ptr(), buf.as_mut_ptr(), buf.len() as c_int) };
    // SAFETY: the shim NUL-terminates within the buffer.
    (found == 1).then(|| {
        unsafe { CStr::from_ptr(buf.as_ptr()) }
            .to_string_lossy()
            .into_owned()
    })
}

fn is_browser_prompt(p: &str) -> bool {
    browse_level(p).is_some()
}

/// `n` for a `Browse[n]> ` prompt.
fn browse_level(p: &str) -> Option<u32> {
    p.strip_prefix("Browse[")
        .and_then(|r| r.strip_suffix("]> "))
        .filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|n| n.parse().ok())
}

/// Next chunk of a pending line that fits in R's buffer, cut on a UTF-8
/// boundary; the remainder stays queued (R keeps reading until it sees the
/// newline).
fn take_chunk(line: &mut String, cap: usize) -> String {
    if line.len() <= cap {
        return std::mem::take(line);
    }
    let mut cut = cap;
    while cut > 0 && !line.is_char_boundary(cut) {
        cut -= 1;
    }
    let rest = line.split_off(cut);
    std::mem::replace(line, rest)
}

/// Pops the next piece of pending input for R, if any.
fn next_pending(cap: usize) -> Option<(String, bool)> {
    with_state(|s| {
        let mut line = s.pending.pop_front()?;
        let chunk = take_chunk(&mut line, cap);
        if !line.is_empty() {
            s.pending.push_front(line);
        }
        let mut echo = s.echo;
        if s.quiet_lines > 0 {
            echo = false;
            if chunk.ends_with('\n') {
                s.quiet_lines -= 1;
            }
        }
        Some((chunk, echo))
    })
    .flatten()
}

/// One newline-terminated line per element. Empty input is one empty line
/// (plain R's behaviour for Enter at an empty prompt), never EOF.
fn split_submission(text: &str) -> VecDeque<String> {
    if text.is_empty() {
        return VecDeque::from([String::from("\n")]);
    }
    text.split_inclusive('\n')
        .map(|l| {
            if l.ends_with('\n') {
                l.to_string()
            } else {
                format!("{l}\n")
            }
        })
        .collect()
}

fn echo_line(prompt: &str, kind: PromptKind, line: &str) {
    // What R printed is still buffered (e.g. a traceback written at this
    // prompt); it comes before the echoed line.
    output::get().flush();
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(echo_text(prompt, kind, line).as_bytes());
    let _ = out.flush();
}

/// What [`echo_line`] writes: `line` after its prompt, as the editor would
/// have drawn them (the prompt in [`editor::prompt_color`], the code
/// highlighted), replacing the current terminal line.
fn echo_text(prompt: &str, kind: PromptKind, line: &str) -> String {
    let color = editor::prompt_color(kind).prefix();
    let body = line.trim_end_matches('\n');
    let styled = editor::highlight_ansi(body);
    format!("\r\x1b[2K{color}{prompt}\x1b[0m{styled}\n")
}

fn read_console_impl(prompt: &str, hist: c_int, cap: usize) -> Option<String> {
    // The rest of an over-long line comes first: R is still reading it.
    if let Some(rest) = with_state(|s| std::mem::take(&mut s.overflow)).filter(|r| !r.is_empty()) {
        return Some(rest);
    }
    reclaim_output_hook();
    let kind = classify(prompt, hist);
    if kind == PromptKind::Other {
        // Before the flush below: what the debugger's output filter holds
        // is on screen before `readline()` waits for an answer.
        dap::on_input_prompt();
    }
    output::get().at_prompt();
    let repl_prompt = kind != PromptKind::Other;
    if repl_prompt {
        // A request whose lines have all been fed is finished once R asks at
        // a REPL prompt at (or above) the level it started from — not inside
        // a `browser()` its last line opened. Record that before deciding
        // what to feed next.
        let level = browse_level(prompt).unwrap_or(0);
        if with_state(|s| s.pending.is_empty() && s.segments.is_empty() && level <= s.request_level)
            .unwrap_or(false)
        {
            finish_request();
        }
        route_submission(level);
        // The debugger's hidden input (stack capture, stepping through
        // probes, installing handlers) comes before anything queued.
        // More to run: the rest of this submission, an unfinished
        // expression, or sends already queued behind it.
        let more = kind != PromptKind::TopLevel
            || with_state(|s| {
                !s.pending.is_empty()
                    || !s.segments.is_empty()
                    || s.ipc.as_ref().is_some_and(ipc::Server::has_pending)
            })
            .unwrap_or(false);
        if let Some(hidden) = dap::on_repl_prompt(level, more) {
            return Some(hidden);
        }
        // Breakpoints changed while R ran are applied before anything more
        // runs: a `source()` in the next line or request must see them.
        service_debugger();
        if kind == PromptKind::TopLevel {
            start_next_segment(prompt, true);
        }
    }

    // Continue feeding the current submission at R's own REPL prompts.
    if repl_prompt && let Some((chunk, echo)) = next_pending(cap) {
        if echo {
            echo_line(prompt, kind, &chunk);
        }
        return Some(chunk);
    }

    let depth = with_state(|s| {
        s.depth += 1;
        s.depth
    })?;
    let result = read_new_input(prompt, kind, cap, depth);
    with_state(|s| s.depth -= 1);
    result
}

/// At a top-level prompt with no lines pending, render the next tagged
/// expression of the submission (if any) and queue its lines; its original
/// lines are echoed now, the rendered ones are fed silently. `continuing` is
/// true when the segment follows an earlier one of the same submission (a
/// step may carry over into it), false for the first segment of a new one.
fn start_next_segment(prompt: &str, continuing: bool) {
    let next = with_state(|s| {
        if s.pending.is_empty() {
            Some(s.segments.pop_front().map(|seg| (seg, s.echo)))
        } else {
            None
        }
    })
    .flatten();
    let Some(next) = next else { return };
    // Nothing left to step into: drop any carried-over step.
    dap::on_next_segment(continuing && next.is_some());
    let Some((seg, echo)) = next else { return };
    let text = dap::render_segment(&seg);
    if echo {
        for (i, line) in seg.echo.iter().enumerate() {
            let p = if i == 0 { prompt } else { "+ " };
            let kind = if i == 0 {
                PromptKind::TopLevel
            } else {
                PromptKind::Continuation
            };
            echo_line(p, kind, line);
        }
    }
    with_state(|s| {
        s.pending = split_submission(&text);
        s.quiet_lines = s.pending.len();
    });
}

/// Keep a submission's lines out of a deeper `browser()` that one of its own
/// lines started (they would become debugger commands — `n`, `c`, `Q`): set
/// it aside there, and pick it up again once R is back at the level it
/// started from.
fn route_submission(level: u32) {
    with_state(|s| {
        if (!s.pending.is_empty() || !s.segments.is_empty()) && level > s.start_level {
            let parked = Submission {
                pending: std::mem::take(&mut s.pending),
                segments: std::mem::take(&mut s.segments),
                quiet_lines: std::mem::take(&mut s.quiet_lines),
                echo: s.echo,
                request: s.request.take(),
                request_failed: std::mem::take(&mut s.request_failed),
                request_level: s.request_level,
                start_level: s.start_level,
            };
            s.suspended.push(parked);
            s.start_level = level;
        } else if s.pending.is_empty()
            && s.segments.is_empty()
            && s.request.is_none()
            && s.suspended.last().is_some_and(|p| level <= p.start_level)
        {
            let p = s.suspended.pop().expect("checked");
            s.pending = p.pending;
            s.segments = p.segments;
            s.quiet_lines = p.quiet_lines;
            s.echo = p.echo;
            s.request = p.request;
            s.request_failed = p.request_failed;
            s.request_level = p.request_level;
            s.start_level = p.start_level;
        }
    });
}

fn finish_request() {
    let finished = with_state(|s| {
        let failed = std::mem::take(&mut s.request_failed);
        s.request.take().map(|r| (r, failed))
    })
    .flatten();
    if let Some((r, failed)) = finished {
        let program = r.debug_program;
        r.finish(if failed { "error" } else { "done" });
        if program {
            dap::on_program_finished();
        }
    }
}

fn read_new_input(prompt: &str, kind: PromptKind, cap: usize, depth: u32) -> Option<String> {
    set_r_wait(match kind {
        PromptKind::TopLevel if depth == 1 => RWait::IdleTopLevel,
        PromptKind::Other => RWait::UserInput,
        _ => RWait::OtherPrompt,
    });
    let result = read_new_input_from(prompt, kind, cap, depth);
    // Tests widen the gap between an answer arriving and R running again, so
    // a Stop can be landed inside it.
    #[cfg(feature = "test-support")]
    if kind == PromptKind::Other
        && result.is_some()
        && let Some(ms) = std::env::var("RAVEN_TEST_INPUT_DEPARTURE_DELAY_MS")
            .ok()
            .and_then(|v| v.parse().ok())
    {
        std::thread::sleep(std::time::Duration::from_millis(ms));
    }
    if result.is_some() {
        let _guard = R_WAIT_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Stop arrived after the answer was typed but before R ran again:
        // drop the answer and interrupt the code that asked, as Stop meant.
        if kind == PromptKind::Other && dap::take_input_abort() {
            request_interrupt();
        }
        // R runs again (also after a `readline()` answer): socket interrupts
        // apply from here.
        set_r_wait(RWait::Evaluating);
    } else {
        set_r_wait(RWait::OtherPrompt);
    }
    result
}

fn read_new_input_from(prompt: &str, kind: PromptKind, cap: usize, depth: u32) -> Option<String> {
    if sys::hung_up() {
        return None;
    }
    // `readline()`, `menu()`, `scan()`: a plain line, as R's own console
    // reads it — no history, completion, or pairing.
    if kind == PromptKind::Other {
        let plain = if depth == 1 {
            with_state(|s| s.plain_editor.take()).flatten()
        } else {
            None
        };
        let Some(mut ed) = plain else {
            return plain_read(prompt);
        };
        let result = plain_edit(&mut ed, prompt);
        with_state(|s| s.plain_editor = Some(ed));
        return result;
    }
    let editor = if depth == 1 {
        with_state(|s| s.editor.take()).flatten()
    } else {
        None
    };
    let Some(mut ed) = editor else {
        return plain_read(prompt);
    };

    let result = edit_loop(&mut ed, prompt, kind, cap);
    with_state(|s| s.editor = Some(ed));
    if result.is_some() {
        // A Ctrl-C pressed while R was idle must not interrupt the new input.
        if let Some(p) = libr::get().r_interrupts_pending {
            // SAFETY: R thread; R's own handler only ever stores 1 here.
            unsafe { *p = 0 };
        }
        // Windows R's flag: R clears it only when it polls.
        #[cfg(windows)]
        // SAFETY: R's exported global; R thread, R idle.
        unsafe {
            std::ptr::write_volatile(libr::get().user_break, 0)
        };
    }
    result
}

fn edit_loop(ed: &mut Reedline, prompt: &str, kind: PromptKind, cap: usize) -> Option<String> {
    // Every REPL prompt takes queued requests, including `+ ` (a request may
    // finish an expression an earlier one started, as typed lines would) —
    // but only one request at a time: one paused in a `browser()` it opened
    // keeps the next waiting, unless it stopped on an error (below). Sent
    // code never runs in the frame of an error: it waits for the top level.
    let accepts_queue = kind != PromptKind::Other
        && with_state(|s| s.request.is_none()).unwrap_or(false)
        && !(kind == PromptKind::Browser && dap::at_error_stop());
    // Stopped on an error with code sent: leave the stop first, so the code
    // runs at the top level rather than waiting behind the stop (or, if the
    // stop came from typed code, running in the failed frame).
    if kind == PromptKind::Browser
        && dap::yield_error_stop(ipc_pending_since)
        && let Some(cmd) = dap::take_resume()
    {
        echo_line(prompt, kind, &cmd);
        return Some(format!("{cmd}\n"));
    }
    // Socket request waiting? Run it before showing the editor.
    if accepts_queue && let Some(line) = start_request(prompt, kind, cap) {
        return Some(line);
    }
    // Restore a buffer the user was typing when a request arrived.
    if let Some((buf, pos)) = with_state(|s| s.stash.take()).flatten() {
        ed.run_edit_commands(&[
            EditCommand::InsertString(buf),
            EditCommand::MoveToPosition {
                position: pos,
                select: false,
            },
        ]);
    }
    let rprompt = RPrompt {
        text: prompt.to_string(),
        kind,
    };
    let printer = PRINTER.with(|p| p.borrow().clone());
    ACCEPTING.store(accepts_queue, Ordering::Relaxed);
    loop {
        update_width();
        output::get().set_editor_sink(printer.clone());
        note_r_ran();
        let sig = ed.read_line(&rprompt);
        output::get().set_editor_sink(None);
        match sig {
            Ok(Signal::Success(text)) => {
                // `q()` exits the process without dropping the editor, so
                // history is written after every submission.
                let _ = ed.sync_history();
                let text = if kind == PromptKind::Browser {
                    dap::on_user_line(&text).unwrap_or(text)
                } else {
                    text
                };
                with_state(|s| {
                    s.pending = split_submission(&text);
                    s.echo = false;
                    s.start_level = browse_level(prompt).unwrap_or(0);
                });
                return next_pending(cap).map(|(c, _)| c);
            }
            // At `+ `, Ctrl-C abandons the unfinished expression, as in plain
            // R; elsewhere it just clears the line being edited.
            Ok(Signal::CtrlC) if kind == PromptKind::Continuation => {
                request_interrupt();
                return Some("\n".into());
            }
            Ok(Signal::CtrlC) => continue,
            Ok(Signal::CtrlD) => return None,
            Ok(Signal::ExternalBreak(_)) if sys::hung_up() => return None,
            Ok(Signal::ExternalBreak(buf)) => {
                // Code sent while stopped on an error ends the stop (see
                // above); the resume below feeds the Continue.
                if kind == PromptKind::Browser {
                    dap::yield_error_stop(ipc_pending_since);
                }
                // The debugger resumes R (Continue, Step…): feed its browser
                // command, keeping whatever the user had typed for later.
                if kind == PromptKind::Browser
                    && let Some(cmd) = dap::take_resume()
                {
                    if !buf.is_empty() {
                        let pos = ed.current_insertion_point();
                        with_state(|s| s.stash = Some((buf, pos)));
                    }
                    ed.run_edit_commands(&[EditCommand::Clear]);
                    echo_line(prompt, kind, &cmd);
                    return Some(format!("{cmd}\n"));
                }
                // Inspect Last Error, asked for from the editor.
                if kind == PromptKind::TopLevel
                    && let Some(hidden) = dap::take_inspect()
                {
                    if !buf.is_empty() {
                        let pos = ed.current_insertion_point();
                        with_state(|s| s.stash = Some((buf, pos)));
                    }
                    ed.run_edit_commands(&[EditCommand::Clear]);
                    return Some(hidden);
                }
                let indent = with_state(|s| s.indent.take()).flatten();
                if let Some(indent) = indent {
                    ed.run_edit_commands(&[EditCommand::InsertString(indent)]);
                    continue;
                }
                if accepts_queue && ipc_pending() {
                    let pos = ed.current_insertion_point();
                    with_state(|s| s.stash = Some((buf, pos)));
                    ed.run_edit_commands(&[EditCommand::Clear]);
                    // Repaint the (now empty) prompt in place so the echoed
                    // request replaces it instead of the half-typed text.
                    with_state(|s| s.break_flag.store(true, Ordering::Relaxed));
                    let _ = ed.read_line(&rprompt);
                    if let Some(line) = start_request(prompt, kind, cap) {
                        return Some(line);
                    }
                }
            }
            Ok(_) => continue,
            Err(_) => return plain_read(prompt),
        }
    }
}

/// Code sent from the editor is waiting in the console's queue.
fn ipc_pending() -> bool {
    with_state(|s| s.ipc.as_ref().is_some_and(ipc::Server::has_pending)).unwrap_or(false)
}

/// Code sent from the editor after `t` is waiting in the console's queue.
fn ipc_pending_since(t: std::time::Instant) -> bool {
    with_state(|s| s.ipc.as_ref().is_some_and(|q| q.has_pending_since(t))).unwrap_or(false)
}

/// Pop a socket request (if any) and return its first line for R.
fn start_request(prompt: &str, kind: PromptKind, cap: usize) -> Option<String> {
    let mut req = with_state(|s| s.ipc.as_ref().and_then(ipc::Server::pop)).flatten()?;
    // A breakpoint acknowledged after the last idle tick binds before the
    // request runs (see `service_debugger`).
    service_debugger();
    // A CRLF file's lines arrive with their `\r`, which R rejects as an
    // invalid token.
    if req.code.contains("\r\n") {
        req.code = req.code.replace("\r\n", "\n");
    }
    // Code sent from an editor with its location, at a top-level prompt,
    // runs expression by expression wrapped in `{ #line … }` so its srcrefs
    // point at the file (and breakpoints can be injected; design §3).
    let segments = if kind == PromptKind::TopLevel && browse_level(prompt).is_none() {
        req.location
            .as_ref()
            .and_then(|loc| dap::split_submission(&req.code, loc))
    } else {
        None
    };
    if let Some(segments) = segments {
        with_state(|s| {
            s.pending.clear();
            s.segments = segments;
            s.echo = true;
            s.request_failed = false;
            s.request = Some(req);
            s.start_level = 0;
            s.request_level = 0;
        });
        start_next_segment(prompt, false);
        let (chunk, echo) = next_pending(cap)?;
        if echo {
            echo_line(prompt, kind, &chunk);
        }
        return Some(chunk);
    }
    with_state(|s| {
        s.pending = split_submission(&req.code);
        s.echo = true;
        s.request_failed = false;
        s.request = Some(req);
        s.start_level = browse_level(prompt).unwrap_or(0);
        s.request_level = s.start_level;
    });
    let (chunk, _) = next_pending(cap)?;
    echo_line(prompt, kind, &chunk);
    Some(chunk)
}

/// Run the debugger's pending R-thread work now, rather than at the editor's
/// next idle tick. A breakpoint the console has acknowledged while R was
/// busy is only recorded (`hooks_dirty`, a queued function-breakpoint job);
/// installing the `source()` wrapper or `debug()`-ing the function happens
/// here, on the R thread. A queued request starts without an idle tick, so
/// it would otherwise run past that breakpoint.
fn service_debugger() {
    if dap::has_work() {
        dap::service();
    }
}

fn update_width() {
    let Some(w) = term::width() else { return };
    let fun = with_state(|s| s.set_width_fn).unwrap_or(std::ptr::null_mut());
    if fun.is_null() {
        return;
    }
    let arg = CString::new(w.to_string()).expect("digits");
    let args = [arg.as_ptr()];
    let mut out: Sexp = std::ptr::null_mut();
    // SAFETY: R thread, R idle; the shim guards jumps.
    if unsafe { libr::raven_call(fun, 1, args.as_ptr(), &mut out) } == 0 {
        // SAFETY: releases the shim's reference.
        unsafe { libr::raven_release(out) };
    }
}

fn plain_edit(ed: &mut Reedline, prompt: &str) -> Option<String> {
    let rprompt = RPrompt {
        text: prompt.to_string(),
        kind: PromptKind::Other,
    };
    loop {
        match ed.read_line(&rprompt) {
            Ok(Signal::Success(text)) => return Some(text + "\n"),
            Ok(Signal::CtrlC) => {
                // As in R's own console: Ctrl-C at `readline()` interrupts
                // the code that asked.
                request_interrupt();
                return Some("\n".into());
            }
            Ok(Signal::CtrlD) => return None,
            Ok(Signal::ExternalBreak(_)) if sys::hung_up() => return None,
            // Only the debugger's Stop breaks this editor: end the program
            // waiting here, as Ctrl-C would. The break keeps the half-typed
            // answer in the editor; drop it so the next read starts empty.
            Ok(Signal::ExternalBreak(_)) => {
                ed.run_edit_commands(&[EditCommand::Clear]);
                request_interrupt();
                return Some("\n".into());
            }
            Ok(_) => continue,
            Err(_) => return plain_read(prompt),
        }
    }
}

/// Input for reads nested inside the editor (R code run by the event pump
/// asking for input): a cooked-mode line.
fn plain_read(prompt: &str) -> Option<String> {
    let raw = crossterm::terminal::is_raw_mode_enabled().unwrap_or(false);
    if raw {
        let _ = crossterm::terminal::disable_raw_mode();
    }
    {
        let mut out = std::io::stdout().lock();
        let _ = write!(out, "{prompt}");
        let _ = out.flush();
    }
    // While nothing is typed, serve the debugger (a breakpoint hit inside a
    // `later`/httpuv callback stops here; design §2).
    let browser = is_browser_prompt(prompt);
    // The debugger fed the line (Continue, Step… in the UI), not the user.
    let mut fed = false;
    let mut idle = || {
        if dap::has_work() {
            dap::service();
        }
        if !browser && dap::take_input_abort() {
            // Stop ends a program waiting here, as Ctrl-C would.
            request_interrupt();
            return Some("\n".into());
        }
        if browser {
            let cmd = dap::take_resume();
            fed |= cmd.is_some();
            cmd.map(|cmd| format!("{cmd}\n"))
        } else {
            None
        }
    };
    let result = match sys::read_line(
        dap::active().then_some(&mut idle as &mut dyn FnMut() -> Option<String>),
    ) {
        // Typed at a browser prompt: a browser command is a resume, exactly
        // as in the editor (`edit_loop`).
        sys::Line::Text(text) if browser && !fed => Some(
            dap::on_user_line(&text)
                .map(|cmd| format!("{cmd}\n"))
                .unwrap_or(text),
        ),
        sys::Line::Text(text) => Some(text),
        sys::Line::Interrupted => {
            request_interrupt();
            Some("\n".into())
        }
        sys::Line::Eof => None,
    };
    if raw {
        let _ = crossterm::terminal::enable_raw_mode();
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_prompts() {
        assert!(is_browser_prompt("Browse[1]> "));
        assert!(is_browser_prompt("Browse[12]> "));
        assert!(!is_browser_prompt("Browse[]> "));
        assert!(!is_browser_prompt("> "));
    }

    #[test]
    fn program_arguments_are_recognised() {
        let args = |a: &[&str]| a.iter().map(OsString::from).collect::<Vec<_>>();
        assert!(runs_a_program(&args(&["-e", "1"])));
        assert!(runs_a_program(&args(&["--vanilla", "-f", "x.R"])));
        assert!(runs_a_program(&args(&["--file=x.R"])));
        assert!(!runs_a_program(&args(&["--no-save", "-q"])));
        assert!(!runs_a_program(&args(&["--args", "-e", "1"])));
        // Raven's own options after `--args` are the program's, not Raven's.
        let o = parse_args(args(&["-e", "1", "--args", "--help", "--no-history"]))
            .unwrap()
            .unwrap();
        assert_eq!(
            o.r_args,
            args(&["-e", "1", "--args", "--help", "--no-history"])
        );
    }

    #[test]
    fn echoed_prompts_use_the_terminal_text_color_except_the_browser() {
        // The code itself is highlighted as the editor would: `1` unstyled,
        // the keyword bold magenta.
        assert_eq!(
            echo_text("> ", PromptKind::TopLevel, "if (x) 1\n"),
            "\r\x1b[2K\x1b[39m> \x1b[0m\x1b[1;35mif\x1b[0m (x) 1\n"
        );
        assert_eq!(
            echo_text("+ ", PromptKind::Continuation, "1"),
            "\r\x1b[2K\x1b[39m+ \x1b[0m1\n"
        );
        assert_eq!(
            echo_text("Browse[1]> ", PromptKind::Browser, "n\n"),
            "\r\x1b[2K\x1b[33mBrowse[1]> \x1b[0mn\n"
        );
    }

    #[test]
    fn browse_levels() {
        assert_eq!(browse_level("Browse[2]> "), Some(2));
        assert_eq!(browse_level("> "), None);
    }

    #[test]
    fn chunks_respect_utf8_and_capacity() {
        let mut s = "aé😀b\n".to_string();
        let a = take_chunk(&mut s, 4);
        assert_eq!(a, "aé");
        assert_eq!(take_chunk(&mut s, 4), "😀");
        assert_eq!(take_chunk(&mut s, 4), "b\n");
    }

    #[test]
    fn submissions_split_into_newline_terminated_lines() {
        let v: Vec<_> = split_submission("a <- 1\nb").into_iter().collect();
        assert_eq!(v, vec!["a <- 1\n", "b\n"]);
        let v: Vec<_> = split_submission("").into_iter().collect();
        assert_eq!(v, vec!["\n"]);
    }

    #[test]
    fn args_split_console_and_r_options() {
        let o = parse_args(
            [
                "--edit-mode",
                "vi",
                "--no-save",
                "-q",
                "--color-output",
                "values",
            ]
            .map(OsString::from)
            .to_vec(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(o.edit_mode, EditMode::Vi);
        assert_eq!(o.color, ColorMode::Values);
        assert_eq!(
            o.r_args,
            vec![OsString::from("--no-save"), OsString::from("-q")]
        );
    }
}
