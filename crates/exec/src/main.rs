//! kubeclaw-exec: the static command-template executor.
//!
//!   kubeclaw-exec install <dest>   copy this binary to <dest> (mode 0555)
//!   kubeclaw-exec serve            long-lived warm-sandbox main process: kill and reap escaped leftovers
//!   kubeclaw-exec line             like the bare form, but the spec is one line (newline-terminated); stdin need not reach EOF
//!   kubeclaw-exec out              one JSON spec line on stdin: clear, list, read or remove files under /work/out
//!   kubeclaw-exec                  read one JSON spec on stdin, run it, print one JSON result line

mod out;
mod run;
mod serve;
mod shape;
mod spec;

use std::os::unix::fs::PermissionsExt;
use std::process::ExitCode;

const USAGE: &str = "usage: kubeclaw-exec [install <dest> | serve | line | out]\n  (no arguments)  read one JSON spec on stdin and run it\n  install <dest>  copy this executable to <dest> with mode 0555\n  line            read one JSON spec line on stdin (up to the first newline) and run it\n  out             read one JSON spec line on stdin and clear, list, read or remove files under /work/out\n  serve           run as a warm sandbox's main process until SIGTERM/SIGINT";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        None => exec_stdin(false),
        Some("line") if args.len() == 1 => exec_stdin(true),
        Some("install") if args.len() == 2 => install(&args[1]),
        Some("serve") if args.len() == 1 => serve::main(),
        Some("out") if args.len() == 1 => out_stdin(),
        Some(_) => {
            eprintln!("{USAGE}");
            ExitCode::from(2)
        }
    }
}

/// Unbuffered stdout, so the raw bytes of an `out` read go out as they are read.
struct RawStdout;

impl std::io::Write for RawStdout {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        loop {
            // SAFETY: write from a valid slice to fd 1.
            let n = unsafe { libc::write(1, buf.as_ptr().cast(), buf.len()) };
            if n >= 0 {
                return Ok(n as usize);
            }
            let e = std::io::Error::last_os_error();
            if e.kind() != std::io::ErrorKind::Interrupted {
                return Err(e);
            }
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn out_stdin() -> ExitCode {
    run::harden();
    let input = match run::read_stdin_line() {
        Ok(Some(i)) => i,
        Ok(None) => return ExitCode::from(1),
        Err(e) => {
            eprintln!("kubeclaw-exec out: cannot read the spec from stdin: {e}");
            return ExitCode::from(1);
        }
    };
    out::run(std::path::Path::new("/work/out"), &input, &mut RawStdout)
}

fn install(dest: &str) -> ExitCode {
    let dest = std::path::Path::new(dest);
    let go = || -> Result<(), String> {
        if let Some(dir) = dest.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir)
                .map_err(|e| format!("cannot create directory {}: {e}", dir.display()))?;
        }
        let tmp = dest.with_extension(format!("tmp{}", std::process::id()));
        let _ = std::fs::remove_file(&tmp);
        std::fs::copy("/proc/self/exe", &tmp)
            .map_err(|e| format!("cannot copy /proc/self/exe to {}: {e}", tmp.display()))?;
        let finish = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o555))
            .map_err(|e| format!("cannot chmod {}: {e}", tmp.display()))
            .and_then(|_| {
                std::fs::rename(&tmp, dest)
                    .map_err(|e| format!("cannot move into place at {}: {e}", dest.display()))
            });
        if finish.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        finish
    };
    match go() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("kubeclaw-exec install: {e}");
            ExitCode::from(1)
        }
    }
}

fn exec_stdin(line: bool) -> ExitCode {
    run::harden();
    run::install_handlers();
    let out = match run::private_stdout() {
        Ok(fd) => fd,
        Err(e) => {
            eprintln!("kubeclaw-exec: cannot set up output: {e}");
            return ExitCode::from(1);
        }
    };
    let read = if line { run::read_stdin_line() } else { run::read_stdin() };
    let input = match read {
        Ok(Some(i)) => i,
        Ok(None) => return cancelled(out),
        Err(e) => {
            eprintln!("kubeclaw-exec: cannot read the spec from stdin: {e}");
            return ExitCode::from(1);
        }
    };
    let parsed = match spec::parse(&input) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("kubeclaw-exec: bad spec: {e}");
            return ExitCode::from(1);
        }
    };
    drop(input);
    run::silence_stdio();
    if run::signalled() {
        return cancelled(out);
    }
    let result_line = match parsed {
        spec::Parsed::UnknownVersion(v) => shape::version_mismatch(&v),
        spec::Parsed::Spec(s) => run::run(s, &out),
    };
    run::emit(out, &result_line);
    ExitCode::SUCCESS
}

fn cancelled(out: std::os::fd::OwnedFd) -> ExitCode {
    run::emit(out, &shape::cancelled());
    ExitCode::SUCCESS
}
