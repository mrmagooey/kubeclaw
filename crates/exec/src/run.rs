//! Process handling over libc: spawn, feed stdin, capture output, signals, timeout, reaping.

use crate::shape::{self, Capture, Outcome, TAIL_BYTES};
use crate::spec::Spec;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::{Duration, Instant};

const KILL_GRACE: Duration = Duration::from_secs(2);
const TICK_MS: i32 = 20;

static PENDING_SIGNAL: AtomicI32 = AtomicI32::new(0);

/// Set (and never cleared) once SIGTERM or SIGINT arrives, so a later signal cannot overwrite the stop.
static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(sig: libc::c_int) {
    if sig == libc::SIGTERM || sig == libc::SIGINT {
        STOP.store(true, Ordering::SeqCst);
    }
    PENDING_SIGNAL.store(sig, Ordering::SeqCst);
}

/// Largest spec document accepted on stdin.
const SPEC_MAX_BYTES: usize = 64 * 1024 * 1024;
/// The executor never keeps more stdout than this, whatever the spec asks (the coordinator caps it too).
const OUTPUT_MAX_BYTES: u64 = 1024 * 1024;
/// Stand-in wait status: the direct child is gone but nobody told us how (SIGCHLD ignored, or it was reaped).
const UNKNOWN_STATUS: i32 = -1;

pub fn install_handlers() {
    // SAFETY: restoring the default disposition; an inherited SIG_IGN would auto-reap children and hide
    // their exit status.
    unsafe { libc::signal(libc::SIGCHLD, libc::SIG_DFL) };
    if std::process::id() != 1 {
        // Escaped descendants (new sessions, double forks) re-parent to us instead of outliving the call,
        // so they can be reaped and killed. A same-uid child can still SIGSTOP the executor; separating
        // the child's uid is a later cycle's work.
        // SAFETY: prctl with integer arguments.
        unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) };
    }
    for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        // SAFETY: plain sigaction with an async-signal-safe handler (one atomic store); no SA_RESTART so
        // poll() is interrupted.
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = on_signal as *const () as usize;
            libc::sigemptyset(&mut sa.sa_mask);
            sa.sa_flags = 0;
            libc::sigaction(sig, &sa, std::ptr::null_mut());
        }
    }
}

/// Not dumpable: same-uid processes (the child) cannot open /proc/<executor>/fd/*, so they cannot reach the
/// private result fd. A child's own execve resets its dumpable flag.
pub fn harden() {
    // SAFETY: prctl with integer arguments.
    unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) };
}

/// A private (close-on-exec) duplicate of our stdout, for the result.
pub fn private_stdout() -> io::Result<OwnedFd> {
    // SAFETY: fcntl on fd 1.
    unsafe {
        let private = libc::fcntl(1, libc::F_DUPFD_CLOEXEC, 10);
        if private < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(OwnedFd::from_raw_fd(private))
    }
}

/// Point fds 1 and 2 at /dev/null so nothing a child does through /proc/<pid>/fd can reach the log stream.
pub fn silence_stdio() {
    // SAFETY: open/dup2/close on fds we own.
    unsafe {
        let null = libc::open(c"/dev/null".as_ptr(), libc::O_RDWR | libc::O_CLOEXEC);
        if null >= 0 {
            libc::dup2(null, 1);
            libc::dup2(null, 2);
            libc::close(null);
        }
    }
}

/// Whether SIGTERM or SIGINT has arrived (not cleared).
pub fn stop_requested() -> bool {
    STOP.load(Ordering::SeqCst)
}

/// Reap every exited child without blocking; returns how many were reaped.
pub fn reap_all() -> usize {
    let mut n = 0;
    loop {
        let mut st = 0;
        // SAFETY: waitpid with a valid out pointer.
        let r = unsafe { libc::waitpid(-1, &mut st, libc::WNOHANG) };
        if r > 0 {
            n += 1;
        } else if r < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
            continue;
        } else {
            return n;
        }
    }
}

pub fn signalled() -> bool {
    PENDING_SIGNAL.load(Ordering::SeqCst) != 0
}

/// Read all of stdin, giving up (None) as soon as a termination signal arrives.
pub fn read_stdin() -> io::Result<Option<Vec<u8>>> {
    read_input(false)
}

/// Read stdin up to and including the first newline (returned without it), without waiting for EOF. Bytes after the
/// newline (in the same read or later) are ignored.
/// EOF before a newline is an error, like any unreadable spec.
pub fn read_stdin_line() -> io::Result<Option<Vec<u8>>> {
    read_input(true)
}

fn read_input(line: bool) -> io::Result<Option<Vec<u8>>> {
    let mut data = Vec::new();
    let mut buf = [0u8; 65536];
    loop {
        if signalled() {
            return Ok(None);
        }
        let mut pf = libc::pollfd {
            fd: 0,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd.
        let n = unsafe { libc::poll(&mut pf, 1, 100) };
        if n < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        if n == 0 {
            continue;
        }
        // SAFETY: read into a local buffer.
        let r = unsafe { libc::read(0, buf.as_mut_ptr().cast(), buf.len()) };
        match r {
            0 if line => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "stdin ended before the spec line's newline",
                ))
            }
            0 => return Ok(Some(data)),
            r if r > 0 => {
                let chunk = &buf[..r as usize];
                if line {
                    if let Some(i) = chunk.iter().position(|&b| b == b'\n') {
                        data.extend_from_slice(&chunk[..i]);
                        if data.len() > SPEC_MAX_BYTES {
                            return Err(io::Error::other("spec document exceeds 64 MiB"));
                        }
                        return Ok(Some(data));
                    }
                }
                data.extend_from_slice(chunk);
                if data.len() > SPEC_MAX_BYTES {
                    return Err(io::Error::other("spec document exceeds 64 MiB"));
                }
            }
            _ => {
                let e = io::Error::last_os_error();
                if e.kind() != io::ErrorKind::Interrupted && e.kind() != io::ErrorKind::WouldBlock {
                    return Err(e);
                }
            }
        }
    }
}

pub fn signal_name(sig: i32) -> &'static str {
    match sig {
        libc::SIGHUP => "SIGHUP",
        libc::SIGINT => "SIGINT",
        libc::SIGQUIT => "SIGQUIT",
        libc::SIGILL => "SIGILL",
        libc::SIGTRAP => "SIGTRAP",
        libc::SIGABRT => "SIGABRT",
        libc::SIGBUS => "SIGBUS",
        libc::SIGFPE => "SIGFPE",
        libc::SIGKILL => "SIGKILL",
        libc::SIGUSR1 => "SIGUSR1",
        libc::SIGSEGV => "SIGSEGV",
        libc::SIGUSR2 => "SIGUSR2",
        libc::SIGPIPE => "SIGPIPE",
        libc::SIGALRM => "SIGALRM",
        libc::SIGTERM => "SIGTERM",
        libc::SIGCHLD => "SIGCHLD",
        libc::SIGCONT => "SIGCONT",
        libc::SIGSTOP => "SIGSTOP",
        libc::SIGTSTP => "SIGTSTP",
        libc::SIGTTIN => "SIGTTIN",
        libc::SIGTTOU => "SIGTTOU",
        libc::SIGXCPU => "SIGXCPU",
        libc::SIGXFSZ => "SIGXFSZ",
        libc::SIGSYS => "SIGSYS",
        _ => "SIGUNKNOWN",
    }
}

fn set_nonblocking(fd: RawFd) {
    // SAFETY: fcntl on an fd we own.
    unsafe {
        let fl = libc::fcntl(fd, libc::F_GETFL);
        libc::fcntl(fd, libc::F_SETFL, fl | libc::O_NONBLOCK);
    }
}

fn close(fd: &mut RawFd) {
    if *fd >= 0 {
        // SAFETY: closing an fd we own exactly once.
        unsafe { libc::close(*fd) };
        *fd = -1;
    }
}

fn err_text(e: &io::Error) -> String {
    let s = e.to_string();
    match s.find(" (os error") {
        Some(i) => s[..i].to_owned(),
        None => s,
    }
}

fn killpg(pid: i32, sig: i32) {
    // SAFETY: kill(2) on our child's process group.
    unsafe { libc::kill(-pid, sig) };
}

fn decode(status: i32) -> (Option<i32>, Option<&'static str>) {
    if libc::WIFEXITED(status) {
        (Some(libc::WEXITSTATUS(status)), None)
    } else if libc::WIFSIGNALED(status) {
        (None, Some(signal_name(libc::WTERMSIG(status))))
    } else {
        (None, None)
    }
}

enum Reaped {
    /// Something was reaped; ask again.
    Some,
    /// Children exist but none has exited.
    Nothing,
    /// No children at all.
    NoChildren,
}

/// Reap every exited child (orphans re-parented to us included) and note the direct child's status. If there
/// are no children left the direct child is gone too, whatever its status was.
fn reap(child: i32, status_out: &mut Option<i32>) -> Reaped {
    let mut any = false;
    loop {
        let mut st = 0;
        // SAFETY: waitpid with a valid out pointer.
        let r = unsafe { libc::waitpid(-1, &mut st, libc::WNOHANG) };
        if r > 0 {
            any = true;
            if r == child {
                *status_out = Some(st);
            }
        } else if r == 0 {
            return if any { Reaped::Some } else { Reaped::Nothing };
        } else if io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
            continue;
        } else {
            if status_out.is_none() {
                *status_out = Some(UNKNOWN_STATUS);
            }
            return if any {
                Reaped::Some
            } else {
                Reaped::NoChildren
            };
        }
    }
}

/// SIGKILL every process whose parent is us (escaped descendants adopted as subreaper or PID 1).
pub fn kill_adopted() {
    let me = std::process::id();
    // Only trust /proc when it is this PID namespace's procfs (a container may mount the host's).
    let own = std::fs::read_link("/proc/self")
        .ok()
        .and_then(|l| l.to_str().and_then(|n| n.parse::<u32>().ok()));
    if own != Some(me) {
        return;
    }
    let Ok(dir) = std::fs::read_dir("/proc") else {
        return;
    };
    for e in dir.flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|n| n.parse::<i32>().ok()) else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        let ppid = stat
            .rsplit(')')
            .next()
            .and_then(|r| r.split_whitespace().nth(1))
            .and_then(|p| p.parse::<u32>().ok());
        if ppid == Some(me) {
            // SAFETY: kill(2).
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
    }
}

/// Kill and reap everything left of the call (escaped trees included) for up to a second; `pause` waits a
/// moment between rounds.
fn sweep(pid: i32, status: &mut Option<i32>, mut pause: impl FnMut(())) {
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        kill_adopted();
        if matches!(reap(pid, status), Reaped::NoChildren) || Instant::now() >= deadline {
            return;
        }
        pause(());
    }
}

fn terminate(pid: i32) {
    killpg(pid, libc::SIGTERM);
    // A stopped group would never act on the TERM.
    killpg(pid, libc::SIGCONT);
}

fn retry(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
    )
}

struct Pipes {
    stdin: RawFd,
    out: RawFd,
    err: RawFd,
    input: Vec<u8>,
    written: usize,
    result: RawFd,
    /// The reader of the result stream went away.
    broken: bool,
}

impl Pipes {
    fn open(&self) -> bool {
        self.out >= 0 || self.err >= 0
    }

    /// One poll round over the open pipes; returns whether any data moved.
    fn service(&mut self, timeout_ms: i32, out: &mut Capture, err: &mut Capture) -> bool {
        let mut fds = Vec::with_capacity(3);
        let mut which = Vec::with_capacity(3);
        if self.stdin >= 0 {
            fds.push(libc::pollfd {
                fd: self.stdin,
                events: libc::POLLOUT,
                revents: 0,
            });
            which.push(0);
        }
        if self.out >= 0 {
            fds.push(libc::pollfd {
                fd: self.out,
                events: libc::POLLIN,
                revents: 0,
            });
            which.push(1);
        }
        if self.err >= 0 {
            fds.push(libc::pollfd {
                fd: self.err,
                events: libc::POLLIN,
                revents: 0,
            });
            which.push(2);
        }
        if self.result >= 0 {
            fds.push(libc::pollfd {
                fd: self.result,
                events: 0,
                revents: 0,
            });
            which.push(3);
        }
        // SAFETY: fds is a valid pollfd array.
        let n = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms) };
        if n <= 0 {
            return false;
        }
        let mut moved = false;
        for (pf, w) in fds.iter().zip(which) {
            if pf.revents == 0 {
                continue;
            }
            match w {
                3 => self.broken = true,
                0 => {
                    if pf.revents & (libc::POLLERR | libc::POLLHUP) != 0 {
                        close(&mut self.stdin);
                    } else {
                        let rest = &self.input[self.written..];
                        // SAFETY: writing from a live slice to a non-blocking pipe.
                        let r =
                            unsafe { libc::write(self.stdin, rest.as_ptr().cast(), rest.len()) };
                        if r > 0 {
                            self.written += r as usize;
                            moved = true;
                        } else if r < 0 && !retry(&io::Error::last_os_error()) {
                            close(&mut self.stdin);
                        }
                        if self.written >= self.input.len() {
                            close(&mut self.stdin);
                        }
                    }
                }
                _ => {
                    let (fd, cap) = if w == 1 {
                        (&mut self.out, &mut *out)
                    } else {
                        (&mut self.err, &mut *err)
                    };
                    let mut buf = [0u8; 65536];
                    // SAFETY: reading into a local buffer from a non-blocking pipe.
                    let r = unsafe { libc::read(*fd, buf.as_mut_ptr().cast(), buf.len()) };
                    if r > 0 {
                        cap.push(&buf[..r as usize]);
                        moved = true;
                    } else if r == 0 || (r < 0 && !retry(&io::Error::last_os_error())) {
                        close(fd);
                    }
                }
            }
        }
        moved
    }
}

/// Run the spec; returns the one-line JSON result.
pub fn run(mut spec: Spec, result_fd: &OwnedFd) -> String {
    let started = Instant::now();
    let ms = |s: Instant| s.elapsed().as_millis() as u64;
    let argv0 = &spec.argv[0];
    let fail = |e: String| shape::spawn_failure(argv0, &e, ms(started));

    if !argv0.starts_with('/') {
        return fail("argv[0] must be an absolute path".into());
    }
    if let Some(cwd) = &spec.cwd {
        let ok = std::fs::metadata(cwd)
            .map_err(|e| err_text(&e))
            .and_then(|m| {
                if !m.is_dir() {
                    return Err("Not a directory".to_string());
                }
                let c = std::ffi::CString::new(cwd.as_str())
                    .map_err(|_| "path contains NUL".to_string())?;
                // SAFETY: access(2) with a valid C string.
                if unsafe { libc::access(c.as_ptr(), libc::X_OK) } != 0 {
                    return Err(err_text(&io::Error::last_os_error()));
                }
                Ok(())
            });
        if let Err(e) = ok {
            return fail(format!("cwd {cwd}: {e}"));
        }
    }

    let mut cmd = Command::new(argv0);
    cmd.arg0(argv0).args(&spec.argv[1..]);
    if let Some(cwd) = &spec.cwd {
        cmd.current_dir(cwd);
    }
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // SAFETY: setsid is async-signal-safe.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return fail(err_text(&e)),
    };
    let pid = child.id() as i32;
    let mut pipes = Pipes {
        stdin: child.stdin.take().map(IntoRawFd::into_raw_fd).unwrap_or(-1),
        out: child
            .stdout
            .take()
            .map(IntoRawFd::into_raw_fd)
            .unwrap_or(-1),
        err: child
            .stderr
            .take()
            .map(IntoRawFd::into_raw_fd)
            .unwrap_or(-1),
        input: spec.stdin.take().unwrap_or_default().into_bytes(),
        written: 0,
        result: result_fd.as_raw_fd(),
        broken: false,
    };
    drop(child); // no wait on drop; we use waitpid directly
    for fd in [pipes.stdin, pipes.out, pipes.err] {
        set_nonblocking(fd);
    }
    if pipes.input.is_empty() {
        close(&mut pipes.stdin);
    }
    let mut out = Capture::new(spec.output_max_bytes.min(OUTPUT_MAX_BYTES));
    let mut err = Capture::tail_only(TAIL_BYTES);

    let timeout = Duration::from_millis(spec.timeout_ms);
    let mut status = None;
    let mut timed_out = false;
    let mut term_at: Option<Instant> = None;
    let mut killed = false;
    while status.is_none() {
        pipes.service(TICK_MS, &mut out, &mut err);
        if pipes.broken {
            // Nobody can read the result: do not leave the call running.
            killpg(pid, libc::SIGKILL);
            sweep(pid, &mut status, |_| {
                std::thread::sleep(Duration::from_millis(5))
            });
            std::process::exit(0);
        }
        reap(pid, &mut status);
        if status.is_some() {
            break;
        }
        let sig = PENDING_SIGNAL.swap(0, Ordering::SeqCst);
        if sig != 0 && term_at.is_none() {
            terminate(pid);
            term_at = Some(Instant::now());
        }
        if term_at.is_none() && started.elapsed() >= timeout {
            timed_out = true;
            terminate(pid);
            term_at = Some(Instant::now());
        }
        if let Some(t) = term_at {
            if !killed && t.elapsed() >= KILL_GRACE {
                killpg(pid, libc::SIGKILL);
                killed = true;
            }
        }
    }
    // The direct child is gone: nothing else in its group may outlive the call.
    killpg(pid, libc::SIGKILL);
    sweep(pid, &mut status, |_| {
        pipes.service(5, &mut out, &mut err);
    });
    // Drain what the child wrote; stop when the pipes close or stay quiet (a process that escaped the
    // group may still hold them).
    let drain_start = Instant::now();
    let mut idle = drain_start;
    while pipes.open()
        && idle.elapsed() < Duration::from_millis(300)
        && drain_start.elapsed() < Duration::from_secs(2)
    {
        if pipes.service(50, &mut out, &mut err) {
            idle = Instant::now();
        }
    }
    for fd in [&mut pipes.stdin, &mut pipes.out, &mut pipes.err] {
        close(fd);
    }
    let (exit_code, signal) = decode(status.unwrap_or(0));
    let outcome = Outcome {
        exit_code,
        signal,
        timed_out,
        timeout_ms: spec.timeout_ms,
        duration_ms: ms(started),
    };
    shape::result_line(&outcome, out.parts, &err.parts)
}

/// Write the line to the private stdout; a broken pipe just ends the run. A non-blocking fd is waited on.
pub fn emit(fd: OwnedFd, line: &str) {
    let mut data = line.as_bytes().to_vec();
    data.push(b'\n');
    let raw = fd.as_raw_fd();
    let started = Instant::now();
    let mut off = 0;
    while off < data.len() {
        // SAFETY: writing from a live slice.
        let r = unsafe { libc::write(raw, data[off..].as_ptr().cast(), data.len() - off) };
        if r > 0 {
            off += r as usize;
            continue;
        }
        let e = io::Error::last_os_error();
        if r < 0 && retry(&e) && started.elapsed() < Duration::from_secs(30) {
            let mut pf = libc::pollfd {
                fd: raw,
                events: libc::POLLOUT,
                revents: 0,
            };
            // SAFETY: one valid pollfd.
            unsafe { libc::poll(&mut pf, 1, 1000) };
            continue;
        }
        return;
    }
}
