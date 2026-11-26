use serde_json::{json, Value};
use std::io::{Read, Write};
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
fn huge_output_is_not_buffered_and_line_is_bounded() {
    // ~150 MiB of control characters through the pipe; the result stays under 4 MiB encoded.
    let started = Instant::now();
    let mut c = Command::new(BIN)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let s = spec(
        &["/bin/sh", "-c", "head -c 157286400 /dev/zero"],
        json!({"output_max_bytes": 100_000_000}),
    );
    c.stdin
        .take()
        .unwrap()
        .write_all(s.to_string().as_bytes())
        .unwrap();
    let mut out = String::new();
    c.stdout.take().unwrap().read_to_string(&mut out).unwrap();
    c.wait().unwrap();
    assert!(out.trim_end().len() <= 4 * 1024 * 1024, "{}", out.len());
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(meta(&v)["stdout_truncated"], true);
    assert!(started.elapsed() < Duration::from_secs(60));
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
fn timeout_kills_the_whole_group() {
    let dir = std::env::temp_dir().join(format!("kc-exec-to-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let pidfile = dir.join("pids");
    let script = format!(
        "sleep 300 & echo $! > {}; echo $$ >> {}; wait",
        pidfile.display(),
        pidfile.display()
    );
    let started = Instant::now();
    let v = run_spec(&spec(
        &["/bin/sh", "-c", &script],
        json!({"timeout_ms": 700}),
    ));
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(v["isError"], true);
    assert!(
        text(&v).starts_with("timed out after 0.7 s"),
        "{}",
        text(&v)
    );
    assert_eq!(meta(&v)["timed_out"], true);
    let pids: Vec<i32> = std::fs::read_to_string(&pidfile)
        .unwrap()
        .lines()
        .map(|l| l.parse().unwrap())
        .collect();
    assert_eq!(pids.len(), 2);
    std::thread::sleep(Duration::from_millis(200));
    for p in pids {
        assert!(!alive(p), "pid {p} survived");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn timeout_escalates_to_sigkill_when_term_is_ignored() {
    let started = Instant::now();
    let v = run_spec(&spec(
        &["/bin/sh", "-c", "trap '' TERM; while :; do sleep 1; done"],
        json!({"timeout_ms": 300}),
    ));
    let took = started.elapsed();
    assert!(
        took >= Duration::from_secs(2) && took < Duration::from_secs(8),
        "{took:?}"
    );
    assert_eq!(meta(&v)["timed_out"], true);
    assert_eq!(meta(&v)["signal"], "SIGKILL");
}

#[test]
fn orphans_in_the_group_are_killed_when_the_child_exits() {
    let dir = std::env::temp_dir().join(format!("kc-exec-orph-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let pidfile = dir.join("pid");
    let script = format!(
        "sleep 300 >/dev/null 2>&1 & echo $! > {}; echo done",
        pidfile.display()
    );
    let started = Instant::now();
    let v = run_spec(&spec(&["/bin/sh", "-c", &script], json!({})));
    assert_eq!(text(&v), "done\n");
    assert!(started.elapsed() < Duration::from_secs(5));
    let pid: i32 = std::fs::read_to_string(&pidfile)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    std::thread::sleep(Duration::from_millis(200));
    assert!(!alive(pid));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn sigterm_is_forwarded_to_the_group_and_result_printed() {
    let dir = std::env::temp_dir().join(format!("kc-exec-term-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let pidfile = dir.join("pid");
    let script = format!("sleep 300 & echo $! > {}; wait", pidfile.display());
    let mut c = Command::new(BIN)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    c.stdin
        .take()
        .unwrap()
        .write_all(
            spec(&["/bin/sh", "-c", &script], json!({}))
                .to_string()
                .as_bytes(),
        )
        .unwrap();
    let t0 = Instant::now();
    while !pidfile.exists()
        || std::fs::read_to_string(&pidfile)
            .map(|s| s.trim().is_empty())
            .unwrap_or(true)
    {
        assert!(t0.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(20));
    }
    let sleeper: i32 = std::fs::read_to_string(&pidfile)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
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
    std::thread::sleep(Duration::from_millis(200));
    assert!(!alive(sleeper));
    let _ = std::fs::remove_dir_all(&dir);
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
    // The child forks a grandchild that outlives it (same group, killed) and one that exits on its own
    // after the child is gone (re-parented to the executor, which is PID 1, and must be reaped).
    let script = "sleep 300 & (sleep 0.3; exit 0) & echo started";
    let s = spec(&["/bin/sh", "-c", script], json!({}));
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
        .write_all(s.to_string().as_bytes())
        .unwrap();
    let started = Instant::now();
    let o = c.wait_with_output().unwrap();
    assert!(started.elapsed() < Duration::from_secs(10));
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(text(&v), "started\n");
}

fn wait_for_file(p: &std::path::Path) -> String {
    let t0 = Instant::now();
    loop {
        if let Ok(s) = std::fs::read_to_string(p) {
            if s.ends_with('\n') {
                return s;
            }
        }
        assert!(
            t0.elapsed() < Duration::from_secs(10),
            "timed out waiting for {}",
            p.display()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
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

#[test]
fn broken_result_pipe_kills_the_group() {
    let dir = std::env::temp_dir().join(format!("kc-exec-brk-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let pidfile = dir.join("pid");
    let script = format!("echo $$ > {}; exec sleep 300", pidfile.display());
    let mut c = Command::new(BIN)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    c.stdin
        .take()
        .unwrap()
        .write_all(
            spec(&["/bin/sh", "-c", &script], json!({}))
                .to_string()
                .as_bytes(),
        )
        .unwrap();
    let pid: i32 = wait_for_file(&pidfile).trim().parse().unwrap();
    drop(c.stdout.take());
    let t0 = Instant::now();
    c.wait().unwrap();
    assert!(t0.elapsed() < Duration::from_secs(5));
    std::thread::sleep(Duration::from_millis(200));
    assert!(!alive(pid));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn escaped_writer_cannot_hold_the_drain_forever() {
    let dir = std::env::temp_dir().join(format!("kc-exec-esc-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let pidfile = dir.join("pid");
    let script = format!(
        "setsid sh -c 'echo $$ > {}; while :; do echo x; sleep 0.05; done' & sleep 0.5; echo parent-done",
        pidfile.display()
    );
    let started = Instant::now();
    let v = run_spec(&spec(&["/bin/sh", "-c", &script], json!({})));
    let took = started.elapsed();
    let pid: i32 = std::fs::read_to_string(&pidfile)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    // SAFETY: cleaning up our own test process.
    unsafe { libc::kill(pid, libc::SIGKILL) };
    assert!(text(&v).contains("parent-done\n"));
    assert!(took < Duration::from_secs(5), "{took:?}");
    let _ = std::fs::remove_dir_all(&dir);
}
