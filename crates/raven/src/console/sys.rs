//! Platform specifics of interrupting R and of the terminal the console runs
//! in. Everything else in the console is platform-neutral.
//!
//! Interrupting R from another thread (the IPC `interrupt` request, the
//! debugger's Pause/Stop) must look exactly like the user's Ctrl-C:
//!
//! * Unix: `SIGINT` delivered to the R thread runs R's own handler there.
//! * Windows: R polls its exported `UserBreak` flag (in `R_ProcessEvents`,
//!   which `R_CheckUserInterrupt` calls), so the flag is set. Ctrl-C itself
//!   reaches the console as a console control event while R runs (outside
//!   the line editor's raw mode), and the handler installed by [`init`] sets
//!   the same flag — Rterm does the same.
//!
//! # When the terminal goes away (Unix)
//!
//! crossterm's reader retries a read that reports end of file at full speed
//! and never returns, so a console waiting at its prompt when the terminal
//! closes has to be ended from outside the editor (issue #917).
//! [`watch_for_hangup`] starts a thread that sleeps until then:
//!
//! 1. If the terminal does not control the console, no SIGHUP is coming, so
//!    the thread sends the one a controlling terminal would. If it does, the
//!    kernel and the shell have already decided who gets one, and a console
//!    they spare (`bg`, `disown`) must go on.
//! 2. If the console still runs a second later, its input is over:
//!    [`hung_up`] turns true, and R gets end of input at its next prompt and
//!    ends normally, as plain R does. An editor that is waiting is released.

#[cfg(unix)]
mod imp {
    use std::io::{Error, ErrorKind};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use crate::console::{RWait, r_wait};

    struct MainThread(libc::pthread_t);
    // SAFETY: pthread_t is an opaque thread id; it is only passed to
    // pthread_kill.
    unsafe impl Send for MainThread {}
    unsafe impl Sync for MainThread {}

    static MAIN: OnceLock<MainThread> = OnceLock::new();

    /// Record the R thread. Call on it, before any thread may interrupt.
    pub fn init(_lib: &'static crate::console::libr::LibR) {
        // SAFETY: pthread_self has no preconditions.
        let _ = MAIN.set(MainThread(unsafe { libc::pthread_self() }));
    }

    pub fn interrupt_r() {
        if let Some(t) = MAIN.get() {
            // SAFETY: delivering SIGINT to the R thread runs R's own handler
            // there, exactly as a Ctrl-C would.
            unsafe { libc::pthread_kill(t.0, libc::SIGINT) };
        }
    }

    /// The terminal is gone and nothing ended the console: its input is over.
    static HUNG_UP: AtomicBool = AtomicBool::new(false);

    /// How long a SIGHUP may take to arrive (a shell passes its own on to its
    /// jobs) before the console ends its input instead.
    const HANGUP_GRACE: Duration = Duration::from_secs(1);

    pub fn hung_up() -> bool {
        HUNG_UP.load(Ordering::SeqCst)
    }

    /// End the console when its terminal goes away (see the module doc).
    /// Call on the R thread, while stdin is still the terminal.
    pub fn watch_for_hangup() {
        // A duplicate, so R code that closes or redirects stdin neither ends
        // the watch nor passes for a hang-up.
        // SAFETY: fcntl on stdin; the new descriptor is owned here.
        let tty = unsafe {
            match libc::fcntl(0, libc::F_DUPFD_CLOEXEC, 3) {
                fd if fd < 0 => return,
                fd => OwnedFd::from_raw_fd(fd),
            }
        };
        // SAFETY: a query. It fails unless this is the controlling terminal.
        let controlling = unsafe { libc::tcgetpgrp(0) } != -1;
        let _ = std::thread::Builder::new()
            .name("raven-console-hangup".into())
            .spawn(move || {
                if !wait_for_hangup(&tty) {
                    return;
                }
                if !controlling {
                    // To the whole process group, as from the kernel, so that
                    // forked workers end too; but only to a group of our own,
                    // never to that of the program that started the console.
                    // SAFETY: plain queries, and signals to our own processes.
                    unsafe {
                        let me = libc::getpid();
                        let group = if libc::getpgrp() == me { 0 } else { me };
                        libc::kill(group, libc::SIGHUP);
                    }
                }
                std::thread::sleep(HANGUP_GRACE);
                end_input();
            });
    }

    /// Block until the terminal is gone; false if that can't be watched. The
    /// kernel's word alone doesn't count, because a session ends on it: a
    /// write of no bytes, which a live terminal accepts, must fail as well.
    fn wait_for_hangup(tty: &OwnedFd) -> bool {
        if !wait_for_report(tty) {
            return false;
        }
        // SAFETY: writes no bytes.
        while unsafe { libc::write(tty.as_raw_fd(), [0u8; 0].as_ptr().cast(), 0) } == 0 {
            std::thread::sleep(Duration::from_millis(100));
        }
        true
    }

    /// Block until the kernel reports a hang-up; false on an error. kqueue,
    /// because closing a macOS terminal doesn't wake a `poll` that asks only
    /// for that. `EV_CLEAR`: input nobody has read yet wakes it once.
    #[cfg(target_os = "macos")]
    fn wait_for_report(tty: &OwnedFd) -> bool {
        let watch = libc::kevent {
            ident: tty.as_raw_fd() as usize,
            filter: libc::EVFILT_READ,
            flags: libc::EV_ADD | libc::EV_CLEAR,
            fflags: 0,
            data: 0,
            udata: std::ptr::null_mut(),
        };
        let mut event = watch;
        let null = std::ptr::null();
        // SAFETY: a kqueue of our own; every pointer is to one valid event or
        // goes with a count of zero.
        unsafe {
            let kq = libc::kqueue();
            if kq < 0 {
                return false;
            }
            // Closes it on the way out.
            let _kq = OwnedFd::from_raw_fd(kq);
            if libc::kevent(kq, &watch, 1, std::ptr::null_mut(), 0, null) < 0 {
                return false;
            }
            loop {
                let n = libc::kevent(kq, std::ptr::null(), 0, &mut event, 1, null);
                if n > 0 && event.flags & libc::EV_EOF != 0 {
                    return true;
                }
                if n < 0 && Error::last_os_error().kind() != ErrorKind::Interrupted {
                    return false;
                }
            }
        }
    }

    /// Block until the kernel reports a hang-up; false on an error. No events
    /// are asked for, so input doesn't wake it.
    #[cfg(not(target_os = "macos"))]
    fn wait_for_report(tty: &OwnedFd) -> bool {
        let mut pfd = libc::pollfd {
            fd: tty.as_raw_fd(),
            events: 0,
            revents: 0,
        };
        loop {
            // SAFETY: one valid pollfd.
            let n = unsafe { libc::poll(&mut pfd, 1, -1) };
            if n > 0 {
                return pfd.revents & (libc::POLLHUP | libc::POLLERR) != 0;
            }
            if n < 0 && Error::last_os_error().kind() != ErrorKind::Interrupted {
                return false;
            }
        }
    }

    /// The console outlived its terminal: SIGHUP is ignored (`nohup`), or was
    /// not meant for it. End its input.
    fn end_input() {
        // Before asking what R does: a prompt it reaches from here on sees
        // the flag (`read_new_input` records the wait first, then looks).
        HUNG_UP.store(true, Ordering::SeqCst);
        if r_wait() == RWait::Evaluating {
            return;
        }
        // The editor may be inside crossterm's loop, which ends only when a
        // read says there is nothing yet. An empty pipe says that. Its write
        // end stays open for good: closing it would mean end of file again.
        let mut fds = [0; 2];
        // SAFETY: pipe fills the two descriptors the next calls use.
        unsafe {
            if libc::pipe(fds.as_mut_ptr()) == 0 {
                libc::fcntl(fds[0], libc::F_SETFL, libc::O_NONBLOCK);
                libc::fcntl(fds[1], libc::F_SETFD, libc::FD_CLOEXEC);
                libc::dup2(fds[0], 0);
                libc::close(fds[0]);
            }
        }
    }

    pub fn stdin_and_stdout_are_terminals() -> bool {
        // SAFETY: isatty only inspects the descriptor.
        unsafe { libc::isatty(0) == 1 && libc::isatty(1) == 1 }
    }

    /// Nothing to set up: Unix terminals interpret escape sequences and
    /// carry UTF-8 already.
    pub fn prepare_terminal() -> bool {
        true
    }

    pub fn read_line(mut idle: Option<&mut dyn FnMut() -> Option<String>>) -> super::Line {
        use super::Line;
        // Read with libc so that Ctrl-C (EINTR) interrupts instead of
        // retrying.
        let mut line = Vec::new();
        let mut byte = 0u8;
        loop {
            if line.is_empty()
                && let Some(idle) = idle.as_mut()
            {
                if hung_up() {
                    return Line::Eof;
                }
                if let Some(text) = idle() {
                    return Line::Text(text);
                }
                let mut pfd = libc::pollfd {
                    fd: 0,
                    events: libc::POLLIN,
                    revents: 0,
                };
                // SAFETY: one valid pollfd.
                let ready = unsafe { libc::poll(&mut pfd, 1, 50) };
                if ready == 0 {
                    continue;
                }
                if ready < 0 && Error::last_os_error().kind() == ErrorKind::Interrupted {
                    return Line::Interrupted;
                }
            }
            // SAFETY: reading one byte into a valid buffer.
            let n = unsafe { libc::read(0, (&raw mut byte).cast(), 1) };
            if n == 1 {
                line.push(byte);
                if byte == b'\n' {
                    return Line::Text(String::from_utf8_lossy(&line).into_owned());
                }
            } else if n != 0 && Error::last_os_error().kind() == ErrorKind::Interrupted {
                return Line::Interrupted;
            } else {
                return Line::Eof;
            }
        }
    }
}

#[cfg(windows)]
mod imp {
    use std::ffi::c_int;
    use std::io::IsTerminal;
    use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};

    use windows_sys::Win32::Foundation::{ERROR_OPERATION_ABORTED, GetLastError, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Console::{
        CTRL_BREAK_EVENT, CTRL_C_EVENT, ENABLE_VIRTUAL_TERMINAL_PROCESSING, GetConsoleMode,
        GetStdHandle, INPUT_RECORD, KEY_EVENT, PeekConsoleInputW, ReadConsoleInputW, ReadConsoleW,
        STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetConsoleCP, SetConsoleCtrlHandler,
        SetConsoleMode, SetConsoleOutputCP,
    };
    use windows_sys::Win32::System::Threading::WaitForSingleObject;

    /// R's `UserBreak` (an `int`-sized `Rboolean`).
    static USER_BREAK: AtomicPtr<c_int> = AtomicPtr::new(std::ptr::null_mut());
    /// Ctrl-C was pressed (for [`read_line`], which must stop waiting).
    static CTRL_C: AtomicBool = AtomicBool::new(false);

    /// Record R's interrupt flag and route Ctrl-C to it.
    pub fn init(lib: &'static crate::console::libr::LibR) {
        USER_BREAK.store(lib.user_break, Ordering::SeqCst);
        // Handlers run newest first, so this one answers Ctrl-C before the
        // C runtime's (which would end the process).
        // SAFETY: registers a plain extern "system" fn.
        unsafe { SetConsoleCtrlHandler(Some(on_ctrl), 1) };
    }

    unsafe extern "system" fn on_ctrl(event: u32) -> windows_sys::core::BOOL {
        if event == CTRL_C_EVENT || event == CTRL_BREAK_EVENT {
            CTRL_C.store(true, Ordering::SeqCst);
            interrupt_r();
            return 1;
        }
        0
    }

    /// Nothing to watch: Windows ends a console's processes with it.
    pub fn watch_for_hangup() {}

    pub fn hung_up() -> bool {
        false
    }

    pub fn interrupt_r() {
        let p = USER_BREAK.load(Ordering::SeqCst);
        if !p.is_null() {
            // SAFETY: R's exported global, valid for the life of the process;
            // R only ever reads it as a flag, as from a signal handler.
            unsafe { std::ptr::write_volatile(p, 1) };
        }
    }

    /// Real console handles: `is_terminal` also accepts MSYS/Cygwin pty
    /// pipes (mintty), where the console API the editor needs fails.
    pub fn stdin_and_stdout_are_terminals() -> bool {
        let is_console = |which| {
            let mut mode = 0u32;
            // SAFETY: a plain query on the process's own handle.
            unsafe { GetConsoleMode(GetStdHandle(which), &mut mode) != 0 }
        };
        std::io::stdin().is_terminal()
            && std::io::stdout().is_terminal()
            && is_console(STD_INPUT_HANDLE)
            && is_console(STD_OUTPUT_HANDLE)
    }

    /// Make the console carry UTF-8 (R's native encoding under raven.exe's
    /// manifest; Rterm does the same) and interpret escape sequences.
    /// Returns false when it can't do the latter (colors are then off).
    pub fn prepare_terminal() -> bool {
        // SAFETY: plain console-mode calls on the process's own handles.
        unsafe {
            SetConsoleOutputCP(65001);
            SetConsoleCP(65001);
            let mut vt = true;
            for which in [STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
                let h = GetStdHandle(which);
                let mut mode = 0u32;
                if GetConsoleMode(h, &mut mode) == 0 {
                    continue;
                }
                if SetConsoleMode(h, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING) == 0 {
                    vt = false;
                }
            }
            vt
        }
    }

    /// A cooked console line. ReadConsoleW directly, because Rust's stdin
    /// retries after Ctrl-C (which must interrupt instead).
    pub fn read_line(mut idle: Option<&mut dyn FnMut() -> Option<String>>) -> super::Line {
        use super::Line;
        // SAFETY: the process's own input handle.
        let h = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
        CTRL_C.store(false, Ordering::SeqCst);
        if let Some(idle) = idle.as_mut() {
            loop {
                if let Some(text) = idle() {
                    return Line::Text(text);
                }
                if CTRL_C.swap(false, Ordering::SeqCst) {
                    return Line::Interrupted;
                }
                // SAFETY: waiting on a console input handle.
                if unsafe { WaitForSingleObject(h, 50) } == WAIT_OBJECT_0 && key_pending(h) {
                    break;
                }
            }
        }
        let mut line: Vec<u16> = Vec::new();
        let mut buf = [0u16; 512];
        loop {
            let mut n = 0u32;
            // SAFETY: `buf` holds `buf.len()` UTF-16 units.
            let ok = unsafe {
                ReadConsoleW(
                    h,
                    buf.as_mut_ptr().cast(),
                    buf.len() as u32,
                    &mut n,
                    std::ptr::null(),
                )
            };
            // Ctrl-C ends a cooked read early with nothing read (the control
            // handler, on its own thread, may not have run yet).
            // SAFETY: no preconditions.
            let aborted = ok != 0 && n == 0 && unsafe { GetLastError() } == ERROR_OPERATION_ABORTED;
            if aborted || CTRL_C.swap(false, Ordering::SeqCst) {
                return Line::Interrupted;
            }
            if ok == 0 || n == 0 {
                return Line::Eof;
            }
            line.extend_from_slice(&buf[..n as usize]);
            if line.last() == Some(&(b'\n' as u16)) {
                break;
            }
        }
        let text = String::from_utf16_lossy(&line);
        let text = text.trim_end_matches(['\r', '\n']);
        // Ctrl-Z at the start of a line is the console's end of input.
        if text.starts_with('\u{1a}') {
            return Line::Eof;
        }
        Line::Text(format!("{text}\n"))
    }

    /// Whether the console's input holds a key press that types something;
    /// other events (focus, mouse, key releases, bare modifiers) are discarded, so a wait on the handle doesn't
    /// spin on them.
    fn key_pending(h: windows_sys::Win32::Foundation::HANDLE) -> bool {
        // SAFETY: an all-zero INPUT_RECORD is valid; the API writes at most
        // `recs.len()` records.
        unsafe {
            let mut recs: [INPUT_RECORD; 64] = std::mem::zeroed();
            let mut n = 0u32;
            if PeekConsoleInputW(h, recs.as_mut_ptr(), recs.len() as u32, &mut n) == 0 {
                return true; // let the read decide
            }
            // A cooked read ignores keys without a character (Shift, Alt);
            // they must not end the idle loop that serves the debugger.
            let key = recs[..n as usize].iter().any(|r| {
                u32::from(r.EventType) == KEY_EVENT
                    && r.Event.KeyEvent.bKeyDown != 0
                    && r.Event.KeyEvent.uChar.UnicodeChar != 0
            });
            if !key && n > 0 {
                ReadConsoleInputW(h, recs.as_mut_ptr(), n, &mut n);
            }
            key
        }
    }
}

/// What a cooked-mode line read ended with.
pub enum Line {
    /// The line, ending in `\n`.
    Text(String),
    /// Ctrl-C.
    Interrupted,
    Eof,
}

/// Read one cooked-mode line from the terminal. While nothing has been typed,
/// `idle` (if given) is called about every 50 ms; a line it returns is used
/// instead.
pub use imp::read_line;

pub use imp::{
    hung_up, init, interrupt_r, prepare_terminal, stdin_and_stdout_are_terminals, watch_for_hangup,
};
