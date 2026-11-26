//! Process handling over libc: spawn, feed stdin, capture output, signals, timeout, reaping.

use crate::shape::{self, Capture, Outcome, TAIL_BYTES};
use crate::spec::Spec;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant};

const KILL_GRACE: Duration = Duration::from_secs(2);
const TICK_MS: i32 = 20;

static PENDING_SIGNAL: AtomicI32 = AtomicI32::new(0);

extern "C" fn on_signal(sig: libc::c_int) {
    PENDING_SIGNAL.store(sig, Ordering::SeqCst);
}

pub fn install_handlers() {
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

pub fn signalled() -> bool {
    PENDING_SIGNAL.load(Ordering::SeqCst) != 0
}

/// Read all of stdin, giving up (None) as soon as a termination signal arrives.
pub fn read_stdin() -> io::Result<Option<Vec<u8>>> {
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
            0 => return Ok(Some(data)),
            r if r > 0 => data.extend_from_slice(&buf[..r as usize]),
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

/// waitpid; with `all`, reap every child (orphans re-parented to PID 1) and report the direct child's status.
fn reap(child: i32, all: bool, status_out: &mut Option<i32>) {
    loop {
        let mut st = 0;
        // SAFETY: waitpid with a valid out pointer.
        let r = unsafe { libc::waitpid(if all { -1 } else { child }, &mut st, libc::WNOHANG) };
        if r <= 0 {
            return;
        }
        if r == child {
            *status_out = Some(st);
        }
    }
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
        if fds.iter().all(|f| f.fd == self.result) {
            std::thread::sleep(Duration::from_millis(timeout_ms as u64));
            return false;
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
                        } else if r < 0
                            && io::Error::last_os_error().kind() != io::ErrorKind::WouldBlock
                        {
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
                    } else if r == 0
                        || io::Error::last_os_error().kind() != io::ErrorKind::WouldBlock
                    {
                        close(fd);
                    }
                }
            }
        }
        moved
    }
}

/// Run the spec; returns the one-line JSON result.
pub fn run(spec: &Spec, result_fd: &OwnedFd) -> String {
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
        input: spec.stdin.clone().unwrap_or_default().into_bytes(),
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
    let mut out = Capture::new(spec.output_max_bytes);
    let mut err = Capture::tail_only(TAIL_BYTES);

    let pid1 = std::process::id() == 1;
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
            reap(pid, pid1, &mut status);
            std::process::exit(0);
        }
        reap(pid, pid1, &mut status);
        if status.is_some() {
            break;
        }
        let sig = PENDING_SIGNAL.swap(0, Ordering::SeqCst);
        if sig != 0 && term_at.is_none() {
            killpg(pid, libc::SIGTERM);
            term_at = Some(Instant::now());
        }
        if term_at.is_none() && started.elapsed() >= timeout {
            timed_out = true;
            killpg(pid, libc::SIGTERM);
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
    if pid1 {
        let deadline = Instant::now() + Duration::from_secs(1);
        let mut ignore = None;
        loop {
            let mut st = 0;
            // SAFETY: waitpid with a valid out pointer.
            let r = unsafe { libc::waitpid(-1, &mut st, libc::WNOHANG) };
            if r < 0 || Instant::now() >= deadline {
                break;
            }
            if r == 0 {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        reap(pid, true, &mut ignore);
    }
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

/// Write the line to the private stdout; a broken pipe just ends the run.
pub fn emit(fd: OwnedFd, line: &str) {
    use std::io::Write;
    let mut f = std::fs::File::from(fd);
    let _ = f
        .write_all(line.as_bytes())
        .and_then(|_| f.write_all(b"\n"))
        .and_then(|_| f.flush());
}
