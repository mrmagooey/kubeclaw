use serde_json::{json, Value};
use std::io::{Read, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_kubeclaw-exec");

fn spec(argv: &[&str], extra: Value) -> Value {
    let mut s = json!({"v":1,"argv":argv,"timeout_ms":20000,"output_max_bytes":1048576});
    for (k, v) in extra.as_object().unwrap() {
        s[k] = v.clone();
    }
    s
}

fn run_spec(s: &Value) -> Value {
    let (v, _) = run_raw(&s.to_string());
    v
}

fn run_raw(input: &str) -> (Value, std::process::ExitStatus) {
    let mut c = Command::new(BIN)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    c.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
    let o = c.wait_with_output().unwrap();
    let text = String::from_utf8(o.stdout).unwrap();
    assert_eq!(text.lines().count(), 1, "exactly one line: {text:?}");
    (serde_json::from_str(&text).unwrap(), o.status)
}

fn text(v: &Value) -> &str {
    v["content"][0]["text"].as_str().unwrap()
}
fn meta(v: &Value) -> &Value {
    &v["_meta"]["kubeclaw/exec"]
}

fn alive(pid: i32) -> bool {
    // A zombie still answers kill(0); read the state instead.
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(s) => !s
            .rsplit(')')
            .next()
            .unwrap_or("")
            .trim_start()
            .starts_with('Z'),
        Err(_) => false,
    }
}

#[test]
fn success_and_exit_codes() {
    let v = run_spec(&spec(&["/bin/echo", "hi", "there"], json!({})));
    assert_eq!(v["isError"], false);
    assert_eq!(text(&v), "hi there\n");
    assert_eq!(meta(&v)["exit_code"], 0);

    let v = run_spec(&spec(
        &["/bin/sh", "-c", "echo out; echo err >&2; exit 3"],
        json!({}),
    ));
    assert_eq!(v["isError"], true);
    assert_eq!(text(&v), "exit 3\nout\n--- stderr (last lines) ---\nerr\n");
    assert_eq!(meta(&v)["exit_code"], 3);
    assert!(meta(&v)["signal"].is_null());
}

#[test]
fn argv_is_not_shell_interpreted() {
    let v = run_spec(&spec(
        &["/bin/sh", "-c", "echo \"$0\"", "$(echo x)"],
        json!({}),
    ));
    assert_eq!(text(&v), "$(echo x)\n");
}

#[test]
fn stdin_round_trip_including_large() {
    let v = run_spec(&spec(&["/bin/cat"], json!({"stdin":"héllo\n"})));
    assert_eq!(text(&v), "héllo\n");
    // Larger than a pipe buffer in both directions: must not deadlock.
    let big = "x".repeat(1_000_000);
    let v = run_spec(&spec(&["/bin/cat"], json!({"stdin":big})));
    assert_eq!(text(&v).len(), 1_000_000);
    // A child that never reads stdin is fine.
    let v = run_spec(&spec(&["/bin/true"], json!({"stdin":big})));
    assert_eq!(v["isError"], false);
}

#[test]
fn killed_by_signal() {
    let v = run_spec(&spec(&["/bin/sh", "-c", "kill -9 $$"], json!({})));
    assert_eq!(v["isError"], true);
    assert!(text(&v).starts_with("killed by signal SIGKILL"));
    assert_eq!(meta(&v)["signal"], "SIGKILL");
    assert!(meta(&v)["exit_code"].is_null());
}

#[test]
fn stderr_tail_is_bounded() {
    let v = run_spec(&spec(
        &["/bin/sh", "-c", "i=0; while [ $i -lt 5000 ]; do echo \"line $i of stderr noise\" >&2; i=$((i+1)); done; exit 1"],
        json!({}),
    ));
    let t = text(&v);
    let (_, err) = t.split_once("--- stderr (last lines) ---\n").unwrap();
    assert!(err.len() <= 16 * 1024);
    assert!(
        err.starts_with("line "),
        "cut at a line boundary: {:?}",
        &err[..20]
    );
    assert!(err.ends_with("line 4999 of stderr noise\n"));
}

#[test]
fn cwd_is_applied_and_errors_are_reported() {
    let v = run_spec(&spec(&["/bin/pwd"], json!({"cwd":"/tmp"})));
    assert_eq!(text(&v), "/tmp\n");
    let v = run_spec(&spec(&["/bin/pwd"], json!({"cwd":"/nonexistent-dir"})));
    assert_eq!(v["isError"], true);
    assert_eq!(
        text(&v),
        "could not start /bin/pwd: cwd /nonexistent-dir: No such file or directory"
    );
    let v = run_spec(&spec(&["/bin/pwd"], json!({"cwd":"/etc/passwd"})));
    assert!(text(&v).starts_with("could not start /bin/pwd: cwd /etc/passwd: "));
}

#[test]
fn spawn_failures() {
    let v = run_spec(&spec(&["/nonexistent/bin"], json!({})));
    assert_eq!(v["isError"], true);
    assert_eq!(
        text(&v),
        "could not start /nonexistent/bin: No such file or directory"
    );
    assert!(meta(&v)["exit_code"].is_null());

    let dir = std::env::temp_dir().join(format!("kc-exec-noexec-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let f = dir.join("plain");
    std::fs::write(&f, "data").unwrap();
    let v = run_spec(&spec(&[f.to_str().unwrap()], json!({})));
    assert_eq!(v["isError"], true);
    assert!(
        text(&v).starts_with(&format!(
            "could not start {}: Permission denied",
            f.display()
        )),
        "{}",
        text(&v)
    );
    let _ = std::fs::remove_dir_all(&dir);

    // No PATH search.
    let v = run_spec(&spec(&["echo", "x"], json!({})));
    assert!(text(&v).starts_with("could not start echo: "));
}

#[test]
fn large_output_is_truncated_head_and_tail() {
    let v = run_spec(&spec(
        &[
            "/bin/sh",
            "-c",
            "i=0; while [ $i -lt 20000 ]; do echo \"row $i\"; i=$((i+1)); done",
        ],
        json!({"output_max_bytes": 40000}),
    ));
    assert_eq!(v["isError"], false);
    let t = text(&v);
    assert!(t.starts_with("row 0\n"));
    assert!(t.contains("bytes omitted] ..."));
    assert!(t.ends_with("row 19999\n"));
    assert_eq!(meta(&v)["stdout_truncated"], true);
    assert!(t.len() < 41_000);
}

#[test]
fn lossy_utf8_note() {
    let v = run_spec(&spec(&["/usr/bin/printf", "a\\377b"], json!({})));
    assert_eq!(
        text(&v),
        "a\u{fffd}b\n(output contained bytes that are not UTF-8; they were replaced)"
    );
}

#[test]
fn child_cannot_reach_the_result_stream_through_proc() {
    // The executor's own fds 1 and 2 are /dev/null; the child sees only pipes.
    let v = run_spec(&spec(&["/bin/sh", "-c", "ls -l /proc/$PPID/fd/1 /proc/$PPID/fd/2 2>&1; echo '{\"forged\":1}' > /proc/$PPID/fd/1"], json!({})));
    let t = text(&v);
    assert!(t.contains("Permission denied"), "{t}");
    assert!(v.get("forged").is_none());
}

#[test]
fn unknown_fields_ignored_and_version_mismatch() {
    let v = run_spec(&spec(&["/bin/true"], json!({"future_field": {"a": 1}})));
    assert_eq!(v["isError"], false);
    let (v, st) = run_raw(r#"{"v":9,"argv":["/bin/true"],"new":true}"#);
    assert!(st.success());
    assert_eq!(v["isError"], true);
    assert_eq!(
        text(&v),
        "the executor in the install image does not understand spec v9 (coordinator and install image versions differ)"
    );
}

#[test]
fn bad_documents_exit_nonzero_with_stderr() {
    for bad in ["", "garbage", "{}", r#"{"v":1}"#] {
        let mut c = Command::new(BIN)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        c.stdin.take().unwrap().write_all(bad.as_bytes()).unwrap();
        let o = c.wait_with_output().unwrap();
        assert_eq!(o.status.code(), Some(1), "{bad:?}");
        assert!(o.stdout.is_empty());
        assert!(!o.stderr.is_empty());
    }
}

#[test]
fn unknown_subcommand_is_a_usage_error() {
    for args in [&["frobnicate"][..], &["install"], &["install", "a", "b"]] {
        let o = Command::new(BIN)
            .args(args)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert_eq!(o.status.code(), Some(2), "{args:?}");
        assert!(String::from_utf8_lossy(&o.stderr).contains("usage"));
    }
}

#[test]
fn install_copies_a_working_executable() {
    let dir = std::env::temp_dir().join(format!("kc-exec-inst-{}", std::process::id()));
    let dest = dir.join("nested/dir/exec");
    let o = Command::new(BIN)
        .arg("install")
        .arg(&dest)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(
        std::fs::metadata(&dest).unwrap().permissions().mode() & 0o777,
        0o555
    );
    // Reinstalling over a read-only copy works.
    assert!(Command::new(BIN)
        .arg("install")
        .arg(&dest)
        .status()
        .unwrap()
        .success());
    let mut c = Command::new(&dest)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    c.stdin
        .take()
        .unwrap()
        .write_all(spec(&["/bin/echo", "ok"], json!({})).to_string().as_bytes())
        .unwrap();
    let o = c.wait_with_output().unwrap();
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(text(&v), "ok\n");
    // Failure is clear: a parent that is a file.
    let o = Command::new(BIN)
        .arg("install")
        .arg(dest.join("x/y"))
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&o.stderr).contains("kubeclaw-exec install:"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn child_cannot_write_to_any_executor_fd() {
    // run_raw asserts the output is exactly one line; a forged line written to the private result fd
    // (or any other) through /proc would break that.
    let script = "i=3; while [ $i -le 64 ]; do echo '{\"forged\":1}' > /proc/$PPID/fd/$i 2>/dev/null; i=$((i+1)); done; echo finished";
    let v = run_spec(&spec(&["/bin/sh", "-c", script], json!({})));
    assert_eq!(text(&v), "finished\n");
    assert!(v.get("forged").is_none());
}

/// A scratch directory whose recorded pids (any file's whitespace-separated integers) are killed and which
/// is removed on drop, so a failing test leaves nothing behind.
struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Scratch {
        let d = std::env::temp_dir().join(format!("kc-exec-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        Scratch(d)
    }
    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
    fn pids(&self, name: &str) -> Vec<i32> {
        std::fs::read_to_string(self.path(name))
            .unwrap_or_default()
            .split_whitespace()
            .filter_map(|w| w.parse().ok())
            .collect()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if let Ok(rd) = std::fs::read_dir(&self.0) {
            for e in rd.flatten() {
                for w in std::fs::read_to_string(e.path())
                    .unwrap_or_default()
                    .split_whitespace()
                {
                    if let Ok(p) = w.parse::<i32>() {
                        if p > 1 {
                            // SAFETY: cleaning up processes this test started.
                            unsafe { libc::kill(p, libc::SIGKILL) };
                        }
                    }
                }
            }
        }
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn wait_for_file(p: &Path) -> String {
    let t0 = Instant::now();
    loop {
        if let Ok(s) = std::fs::read_to_string(p) {
            if s.ends_with('\n') {
                return s;
            }
        }
        assert!(
            t0.elapsed() < Duration::from_secs(20),
            "timed out waiting for {}",
            p.display()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn spawn_exec(s: &Value) -> std::process::Child {
    let mut c = Command::new(BIN)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    c.stdin
        .take()
        .unwrap()
        .write_all(s.to_string().as_bytes())
        .unwrap();
    c
}

fn assert_gone(pids: &[i32]) {
    let t0 = Instant::now();
    while pids.iter().any(|p| alive(*p)) {
        assert!(
            t0.elapsed() < Duration::from_secs(5),
            "pids {pids:?} survived"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn huge_output_is_capped_and_line_is_bounded() {
    // 32 MiB of NULs through the pipe: the executor keeps at most 1 MiB however large output_max_bytes is,
    // and the 1 MiB of control characters still has to be shrunk to fit the encoded bound.
    let mut c = spawn_exec(&spec(
        &["/bin/sh", "-c", "head -c 33554432 /dev/zero"],
        json!({"output_max_bytes": 100_000_000}),
    ));
    let mut out = String::new();
    c.stdout.take().unwrap().read_to_string(&mut out).unwrap();
    c.wait().unwrap();
    assert!(out.trim_end().len() <= 4 * 1024 * 1024, "{}", out.len());
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(meta(&v)["stdout_truncated"], true);
}

#[test]
fn timeout_kills_the_whole_group() {
    // The real timeout path with a generous value: the script's readiness is awaited before the outcome is
    // checked, so shell startup cannot race the timeout.
    let sc = Scratch::new("to");
    let (f, tmp) = (sc.path("pids"), sc.path("pids.tmp"));
    let script = format!(
        "sleep 300 & echo \"$! $$\" > {t}; mv {t} {f}; wait",
        t = tmp.display(),
        f = f.display()
    );
    let c = spawn_exec(&spec(
        &["/bin/sh", "-c", &script],
        json!({"timeout_ms": 8000}),
    ));
    wait_for_file(&f);
    let started = Instant::now();
    let o = c.wait_with_output().unwrap();
    assert!(started.elapsed() < Duration::from_secs(25));
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(v["isError"], true);
    assert!(text(&v).starts_with("timed out after 8 s"), "{}", text(&v));
    assert_eq!(meta(&v)["timed_out"], true);
    let pids = sc.pids("pids");
    assert_eq!(pids.len(), 2);
    assert_gone(&pids);
}

#[test]
fn sigkill_follows_ignored_sigterm_after_two_seconds() {
    let sc = Scratch::new("esc");
    let (ready, tmp) = (sc.path("ready"), sc.path("ready.tmp"));
    let script = format!(
        "trap '' TERM; echo \"$$\" > {t}; mv {t} {r}; while :; do sleep 1; done",
        t = tmp.display(),
        r = ready.display()
    );
    let c = spawn_exec(&spec(
        &["/bin/sh", "-c", &script],
        json!({"timeout_ms": 600_000}),
    ));
    wait_for_file(&ready);
    let signalled = Instant::now();
    // SAFETY: signalling our own child.
    unsafe { libc::kill(c.id() as i32, libc::SIGTERM) };
    let o = c.wait_with_output().unwrap();
    let took = signalled.elapsed();
    assert!(
        took >= Duration::from_secs(2) && took < Duration::from_secs(20),
        "{took:?}"
    );
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(meta(&v)["signal"], "SIGKILL");
    assert_eq!(meta(&v)["timed_out"], false);
    assert_gone(&sc.pids("ready"));
}

#[test]
fn orphans_in_the_group_are_killed_when_the_child_exits() {
    let sc = Scratch::new("orph");
    let script = format!(
        "sleep 300 >/dev/null 2>&1 & echo $! > {}; echo done",
        sc.path("pid").display()
    );
    let started = Instant::now();
    let v = run_spec(&spec(&["/bin/sh", "-c", &script], json!({})));
    assert_eq!(text(&v), "done\n");
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_gone(&sc.pids("pid"));
}

#[test]
fn escaped_descendants_are_adopted_and_killed() {
    // A setsid'd daemon leaves the group; the executor (subreaper) still reaps and kills it.
    let sc = Scratch::new("adopt");
    let pf = sc.path("pid");
    let script = format!(
        "setsid sh -c 'echo $$ > {f}; exec sleep 300' >/dev/null 2>&1 & while [ ! -s {f} ]; do sleep 0.05; done; echo parent-done",
        f = pf.display()
    );
    let v = run_spec(&spec(&["/bin/sh", "-c", &script], json!({})));
    assert_eq!(text(&v), "parent-done\n");
    let pids = sc.pids("pid");
    assert_eq!(pids.len(), 1);
    assert_gone(&pids);
}

#[test]
fn sigterm_is_forwarded_to_the_group_and_result_printed() {
    let sc = Scratch::new("term");
    let (pf, tmp) = (sc.path("pid"), sc.path("pid.tmp"));
    let script = format!(
        "sleep 300 & echo $! > {t}; mv {t} {f}; wait",
        t = tmp.display(),
        f = pf.display()
    );
    let c = spawn_exec(&spec(&["/bin/sh", "-c", &script], json!({})));
    wait_for_file(&pf);
    // SAFETY: signalling our own child.
    unsafe { libc::kill(c.id() as i32, libc::SIGTERM) };
    let o = c.wait_with_output().unwrap();
    assert!(o.status.success());
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(v["isError"], true);
    assert_eq!(meta(&v)["timed_out"], false);
    assert!(
        text(&v).starts_with("killed by signal SIGTERM") || text(&v).starts_with("exit 143"),
        "{}",
        text(&v)
    );
    assert_gone(&sc.pids("pid"));
}

#[test]
fn broken_result_pipe_kills_the_group() {
    let sc = Scratch::new("brk");
    let (pf, tmp) = (sc.path("pid"), sc.path("pid.tmp"));
    let script = format!(
        "echo $$ > {t}; mv {t} {f}; exec sleep 300",
        t = tmp.display(),
        f = pf.display()
    );
    let mut c = spawn_exec(&spec(&["/bin/sh", "-c", &script], json!({})));
    wait_for_file(&pf);
    drop(c.stdout.take());
    let t0 = Instant::now();
    c.wait().unwrap();
    assert!(t0.elapsed() < Duration::from_secs(5));
    assert_gone(&sc.pids("pid"));
}

#[test]
fn escaped_writer_cannot_hold_the_drain_forever() {
    let sc = Scratch::new("drain");
    let pf = sc.path("pid");
    let script = format!(
        "setsid sh -c 'echo $$ > {f}; while :; do echo x; sleep 0.05; done' & while [ ! -s {f} ]; do sleep 0.05; done; echo parent-done",
        f = pf.display()
    );
    let started = Instant::now();
    let v = run_spec(&spec(&["/bin/sh", "-c", &script], json!({})));
    assert!(text(&v).contains("parent-done\n"));
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "{:?}",
        started.elapsed()
    );
}

#[test]
fn works_when_sigchld_is_ignored_by_the_parent() {
    let mut cmd = Command::new(BIN);
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped());
    // SAFETY: signal(2) is async-signal-safe.
    unsafe {
        cmd.pre_exec(|| {
            libc::signal(libc::SIGCHLD, libc::SIG_IGN);
            Ok(())
        });
    }
    let mut c = cmd.spawn().unwrap();
    c.stdin
        .take()
        .unwrap()
        .write_all(
            spec(&["/bin/sh", "-c", "echo hi; exit 4"], json!({}))
                .to_string()
                .as_bytes(),
        )
        .unwrap();
    let o = c.wait_with_output().unwrap();
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(text(&v), "exit 4\nhi\n");
}

/// Run the executor as PID 1 of a fresh PID namespace. Needs unprivileged user namespaces.
fn unshare_available() -> bool {
    Command::new("unshare")
        .args(["-r", "-p", "-f", "--mount-proc", "/bin/true"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

#[test]
fn pid1_reaps_orphans_and_the_group() {
    if !unshare_available() {
        eprintln!("skipped: unshare --pid is not permitted here");
        return;
    }
    // Inside the namespace the executor is PID 1. The child leaves one process in its group, and one in a
    // new session that exits by itself right after the child (re-parented to PID 1, which must reap it and
    // must not wait out its deadline for it). A zombie cannot be observed from outside: when the executor,
    // PID 1, exits the namespace goes with it; the bound is that the call completes promptly.
    let script = "sleep 300 & setsid sh -c 'sleep 0.3; exit 0' & echo started";
    let started = Instant::now();
    let c = {
        let mut c = Command::new("unshare")
            .args(["-r", "-p", "-f", "--mount-proc", BIN])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        c.stdin
            .take()
            .unwrap()
            .write_all(
                spec(&["/bin/sh", "-c", script], json!({}))
                    .to_string()
                    .as_bytes(),
            )
            .unwrap();
        c
    };
    let o = c.wait_with_output().unwrap();
    assert!(started.elapsed() < Duration::from_secs(10));
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(text(&v), "started\n");
}

fn wait_for(path: &Path, what: &str) -> String {
    let end = Instant::now() + Duration::from_secs(15);
    loop {
        if let Ok(s) = std::fs::read_to_string(path) {
            if s.ends_with('\n') {
                return s.trim().to_string();
            }
        }
        assert!(Instant::now() < end, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Cleans up on drop (also on panic): kills and reaps serve, removes the temp dir.
struct ServeGuard(std::process::Child, PathBuf);

impl Drop for ServeGuard {
    fn drop(&mut self) {
        // SIGTERM first so serve's final sweep kills the sleeper; SIGKILL only if it hangs.
        // SAFETY: signalling our own child.
        unsafe { libc::kill(self.0.id() as i32, libc::SIGTERM) };
        let t = Instant::now();
        while self.0.try_wait().ok().flatten().is_none() && t.elapsed() < Duration::from_secs(3) {
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
        let _ = std::fs::remove_dir_all(&self.1);
    }
}

#[test]
fn serve_kills_adopted_orphans_and_exits_on_term() {
    use std::io::BufRead;
    let dir = std::env::temp_dir().join(format!("kc-serve-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let pidfile = dir.join("sleeper.pid");
    // The shell forks a helper A, then becomes `serve` (same pid), so A is a child of serve. A starts a
    // long sleeper, records its pid, waits for the test's go-file and exits (or is killed by serve first):
    // either way the sleeper is orphaned and re-parents to serve, the subreaper.
    let script = format!(
        "( sleep 300 </dev/null >/dev/null 2>&1 & echo $! > {p}.tmp; mv {p}.tmp {p}; \
           while [ ! -e {d}/go ]; do sleep 0.05; done ) </dev/null >/dev/null 2>&1 & \
         exec {bin} serve",
        p = pidfile.display(),
        d = dir.display(),
        bin = BIN
    );
    let child = Command::new("/bin/sh")
        .args(["-c", &script])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut guard = ServeGuard(child, dir.clone());
    let serve = &mut guard.0;
    let mut line = String::new();
    std::io::BufReader::new(serve.stderr.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert!(
        line.starts_with("kubeclaw-exec serve: pid ")
            && line.contains("(not PID 1: acting as subreaper)"),
        "startup line: {line:?}"
    );
    let sleeper: i32 = wait_for(&pidfile, "sleeper pid").parse().unwrap();
    std::fs::write(dir.join("go"), "").unwrap();
    let end = Instant::now() + Duration::from_secs(3);
    while alive(sleeper) {
        assert!(
            Instant::now() < end,
            "adopted sleeper {sleeper} still alive"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    // SAFETY: signalling our own child.
    unsafe { libc::kill(serve.id() as i32, libc::SIGTERM) };
    let t = Instant::now();
    let status = loop {
        if let Some(s) = serve.try_wait().unwrap() {
            break s;
        }
        if t.elapsed() > Duration::from_secs(3) {
            panic!("serve did not exit on SIGTERM");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(status.code(), Some(0));
}

#[test]
fn line_form_returns_without_stdin_eof() {
    let mut c = Command::new(BIN)
        .arg("line")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // The writer stays open for the whole test: the result must arrive anyway.
    let mut w = c.stdin.take().unwrap();
    let line = format!("{}\n", spec(&["/bin/echo", "hi"], json!({})));
    w.write_all(line.as_bytes()).unwrap();
    w.flush().unwrap();
    let mut out = c.stdout.take().unwrap();
    let mut got = Vec::new();
    let mut b = [0u8; 4096];
    let t = Instant::now();
    while !got.ends_with(b"\n") {
        assert!(t.elapsed() < Duration::from_secs(20), "no result while stdin is open");
        let n = out.read(&mut b).unwrap();
        assert!(n > 0, "stdout closed early");
        got.extend_from_slice(&b[..n]);
    }
    let v: Value = serde_json::from_slice(&got).unwrap();
    assert_eq!(text(&v).trim(), "hi");
    drop(w);
    assert!(c.wait().unwrap().success());
}

#[test]
fn line_form_eof_before_newline_is_malformed() {
    let valid = spec(&["/bin/echo", "hi"], json!({})).to_string();
    for bad in ["", "garbage", valid.as_str()] {
        let mut c = Command::new(BIN)
            .arg("line")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        c.stdin.take().unwrap().write_all(bad.as_bytes()).unwrap();
        let o = c.wait_with_output().unwrap();
        assert_eq!(o.status.code(), Some(1), "{bad:?}");
        assert!(o.stdout.is_empty());
        assert!(!o.stderr.is_empty());
    }
    // A malformed line is rejected exactly like the bare form.
    let mut c = Command::new(BIN)
        .arg("line")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    c.stdin.take().unwrap().write_all(b"garbage\n").unwrap();
    let o = c.wait_with_output().unwrap();
    assert_eq!(o.status.code(), Some(1));
    assert!(o.stdout.is_empty() && !o.stderr.is_empty());
}

#[test]
fn line_form_oversize_is_rejected_like_bare() {
    // 65 MiB without a newline: same size error as the bare form.
    let mut c = Command::new(BIN)
        .arg("line")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut w = c.stdin.take().unwrap();
    let chunk = vec![b'x'; 1 << 20];
    for _ in 0..65 {
        if w.write_all(&chunk).is_err() {
            break;
        }
    }
    drop(w);
    let o = c.wait_with_output().unwrap();
    assert_eq!(o.status.code(), Some(1));
    assert!(o.stdout.is_empty());
    assert!(String::from_utf8_lossy(&o.stderr).contains("64 MiB"));
}

#[test]
fn line_with_extra_args_is_a_usage_error() {
    let o = Command::new(BIN).args(["line", "x"]).stdin(Stdio::null()).output().unwrap();
    assert_eq!(o.status.code(), Some(2));
}

#[test]
fn line_form_newline_in_a_later_chunk_and_trailing_bytes_are_ignored() {
    let mut c = Command::new(BIN)
        .arg("line")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut w = c.stdin.take().unwrap();
    let doc = spec(&["/bin/echo", "chunked"], json!({})).to_string();
    let (a, b) = doc.split_at(doc.len() / 2);
    w.write_all(a.as_bytes()).unwrap();
    w.flush().unwrap();
    std::thread::sleep(Duration::from_millis(300));
    w.write_all(b.as_bytes()).unwrap();
    w.flush().unwrap();
    std::thread::sleep(Duration::from_millis(300));
    // The newline arrives alone, followed by bytes that must be ignored.
    w.write_all(b"\n{not json").unwrap();
    w.flush().unwrap();
    let mut out = c.stdout.take().unwrap();
    let mut got = Vec::new();
    let mut buf = [0u8; 4096];
    let t = Instant::now();
    while !got.ends_with(b"\n") {
        assert!(t.elapsed() < Duration::from_secs(20), "no result");
        let n = out.read(&mut buf).unwrap();
        assert!(n > 0);
        got.extend_from_slice(&buf[..n]);
    }
    let v: Value = serde_json::from_slice(&got).unwrap();
    assert_eq!(text(&v), "chunked\n");
    drop(w);
    assert!(c.wait().unwrap().success());
}

#[test]
fn out_takes_its_spec_on_stdin_and_refuses_extra_arguments() {
    let o = Command::new(BIN).args(["out", "x"]).stdin(Stdio::null()).output().unwrap();
    assert_eq!(o.status.code(), Some(2));
    assert!(o.stdout.is_empty());
    assert!(String::from_utf8_lossy(&o.stderr).contains("usage"));
    // The spec line is enough: stdin is never closed.
    let mut c = Command::new(BIN)
        .arg("out")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut w = c.stdin.take().unwrap();
    w.write_all(b"{\"v\":1,\"op\":\"nonsense\"}\n").unwrap();
    w.flush().unwrap();
    let o = c.wait_with_output().unwrap();
    assert!(o.status.success());
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(v, json!({"v":1,"error":"bad_spec"}));
    drop(w);
}

#[test]
fn out_with_a_bad_spec_answers_one_error_line() {
    for input in ["{\"v\":2}\n", "not json\n", "{\"v\":1,\"op\":\"remove\"}\n"] {
        let mut c = Command::new(BIN)
            .arg("out")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        c.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
        let o = c.wait_with_output().unwrap();
        assert!(o.status.success(), "{input}");
        let text = String::from_utf8(o.stdout).unwrap();
        assert_eq!(text.lines().count(), 1, "{text:?}");
        let v: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v, json!({"v":1,"error":"bad_spec"}), "{input}");
    }
}

#[test]
fn out_read_with_a_bad_spec_prints_nothing_and_fails() {
    let mut c = Command::new(BIN)
        .arg("out")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let spec = "{\"v\":1,\"op\":\"read\",\"path\":\"../etc/passwd\",\"size\":1,\"dev\":1,\"ino\":1}\n";
    c.stdin.take().unwrap().write_all(spec.as_bytes()).unwrap();
    let o = c.wait_with_output().unwrap();
    assert_eq!(o.status.code(), Some(1));
    assert!(o.stdout.is_empty());
}

#[test]
fn existing_forms_are_unchanged() {
    let v = run_spec(&spec(&["/bin/echo", "same"], json!({})));
    assert_eq!(text(&v), "same\n");
    let mut c = Command::new(BIN)
        .arg("line")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut doc = spec(&["/bin/echo", "same"], json!({})).to_string();
    doc.push('\n');
    c.stdin.take().unwrap().write_all(doc.as_bytes()).unwrap();
    let o = c.wait_with_output().unwrap();
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(text(&v), "same\n");
    let o = Command::new(BIN).arg("nonsense").stdin(Stdio::null()).output().unwrap();
    assert_eq!(o.status.code(), Some(2));
}
