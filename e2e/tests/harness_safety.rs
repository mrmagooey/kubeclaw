//! Hermetic tests of the e2e harness safety checks (forgejo #56, plan Decision 12). No cluster, docker daemon or minikube
//! is contacted: `minikube`, `docker`, `kubectl` and `pkill` are shims on PATH that log every invocation and answer from
//! fixtures held in env vars, and HOME/KUBECONFIG point into a temp dir. A refused run must change nothing, so the
//! assertions are mostly on what the shim log does NOT contain.
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

mod support;

fn e2e_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

const SHIM: &str = r#"#!/bin/sh
# Answers ONLY the subcommands the harness is expected to use; anything else is logged as UNEXPECTED and fails.
name="$(basename "$0")"
echo "$name $*" >> "$SHIM_LOG"
unexpected() { echo "UNEXPECTED $name $*" >> "$SHIM_LOG"; echo "shim: unexpected $name $*" >&2; exit 99; }
case "$name" in
  minikube)
    case "$1" in
      profile)
        [ "$2" = list ] || unexpected "$@"
        [ -z "$SHIM_PROFILE_LIST_FAIL" ] || { echo "minikube: profile list failed" >&2; exit 1; }
        [ -z "$SHIM_PROFILE" ] || echo "{\"invalid\":[],\"valid\":[{\"Name\":\"$SHIM_PROFILE\",\"Status\":\"Running\"}]}" ;;
      status)
        if [ -e "$SHIM_API_DOWN" ]; then echo Stopped; exit 7; else echo Running; fi ;;
      start)
        [ -z "$SHIM_START_FAIL" ] || exit 1
        rm -f "$SHIM_API_DOWN" ;;
      delete) ;;
      *) unexpected "$@" ;;
    esac ;;
  kubectl)
    # kubectl --context P <verb> ...
    case "$3 $4 $5 $6" in
      "get namespaces -o name")
        [ -z "$SHIM_KUBECTL_FAIL" ] || { echo "kubectl: connection refused" >&2; exit 1; }
        [ ! -e "$SHIM_API_DOWN" ] || { echo "kubectl: connection refused" >&2; exit 1; }
        for ns in $SHIM_NAMESPACES; do echo "namespace/$ns"; done ;;
      "delete namespace "*) ;;
      "get --raw=/readyz "*) [ ! -e "$SHIM_API_DOWN" ] || exit 1 ;;
      "get namespace "*) ;;
      *) unexpected "$@" ;;
    esac ;;
  docker)
    case "$1" in
      inspect)
        for last; do :; done
        for entry in $SHIM_CONTAINERS; do
          if [ "${entry%%=*}" = "$last" ]; then echo "${entry#*=}"; exit 0; fi
        done
        exit 1 ;;
      rm) ;;
      *) unexpected "$@" ;;
    esac ;;
  *) unexpected "$@" ;;
esac
exit 0
"#;

const SHIMMED: [&str; 8] = ["minikube", "docker", "kubectl", "pkill", "pgrep", "helm", "podman", "kind"];

const HARNESS_NS: &str =
    "default kube-system kube-public kube-node-lease cilium-secrets kubeclaw-e2e kubeclaw-secrets kubeclaw-secrets-external";

struct Sandbox {
    dir: PathBuf,
}

impl Sandbox {
    fn new() -> Sandbox {
        static N: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "kc-harness-safety-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        for name in SHIMMED {
            let p = dir.join("bin").join(name);
            std::fs::write(&p, SHIM).unwrap();
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        Sandbox { dir }
    }

    /// The shim log; fails the calling test if any shim saw a subcommand the harness is not expected to use.
    fn log(&self) -> String {
        let log = std::fs::read_to_string(self.dir.join("shim.log")).unwrap_or_default();
        assert!(!log.contains("UNEXPECTED"), "{log}");
        log
    }

    fn path(&self) -> String {
        format!("{}:/usr/bin:/bin", self.dir.join("bin").display())
    }

    fn run_dir(&self) -> PathBuf {
        self.dir.join("run")
    }

    /// Runs `script` with the shims first on PATH. `env` adds fixtures / switches on top of a scrubbed harness env.
    fn run(&self, script: &str, env: &[(&str, &str)]) -> Output {
        self.run_args(script, &[], env)
    }

    fn run_args(&self, script: &str, args: &[&str], env: &[(&str, &str)]) -> Output {
        let mut cmd = Command::new("bash");
        cmd.arg(e2e_root().join(script))
            .args(args)
            .env_clear()
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", self.dir.join("bin").display()),
            )
            .env("HOME", &self.dir)
            .env("KUBECONFIG", self.dir.join("kubeconfig"))
            .env("SHIM_LOG", self.dir.join("shim.log"))
            .env("KUBECLAW_E2E_RUN_DIR", self.run_dir())
            .env("SHIM_API_DOWN", self.dir.join("api-down"))
            .env("SHIM_PROFILE", "kubeclaw-v2")
            .env("SHIM_NAMESPACES", HARNESS_NS)
            .env("SHIM_CONTAINERS", "");
        for (k, v) in env {
            cmd.env(k, v);
        }
        cmd.output().expect("spawn bash")
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

#[test]
fn default_flow_with_only_harness_namespaces_proceeds_and_deletes_the_default_profile() {
    let sb = Sandbox::new();
    let out = sb.run("cluster-down.sh", &[]);
    assert!(out.status.success(), "{}", stderr(&out));
    let log = sb.log();
    assert!(log.contains("minikube delete -p kubeclaw-v2"), "{log}");
    // Positive control for the fixture: the namespace listing was really consulted.
    assert!(log.contains("get namespaces"), "{log}");
}

#[test]
fn a_foreign_namespace_refuses_and_never_deletes_the_profile() {
    for script in ["cluster-down.sh", "cluster-up.sh"] {
        let sb = Sandbox::new();
        let out = sb.run(
            script,
            &[
                ("SHIM_NAMESPACES", &format!("{HARNESS_NS} team-b-prod")),
                ("KUBECLAW_E2E_DRY_RUN", "1"),
            ],
        );
        assert!(
            !out.status.success(),
            "{script} must refuse: {}",
            stdout(&out)
        );
        assert!(
            stderr(&out).contains("team-b-prod"),
            "{script}: {}",
            stderr(&out)
        );
        let log = sb.log();
        assert!(!log.contains("minikube delete"), "{script}: {log}");
        assert!(!log.contains("minikube start"), "{script}: {log}");
        assert!(!log.contains("docker rm"), "{script}: {log}");
        assert!(
            !stdout(&out).contains("DRY-RUN would"),
            "{script}: refused before planning anything"
        );
    }
    // Same for a real (non-dry) down.
    let sb = Sandbox::new();
    let out = sb.run(
        "cluster-down.sh",
        &[("SHIM_NAMESPACES", &format!("{HARNESS_NS} team-b-prod"))],
    );
    assert!(!out.status.success());
    let log = sb.log();
    assert!(
        !log.contains("minikube delete") && !log.contains("delete namespace"),
        "{log}"
    );
}

#[test]
fn the_configured_namespace_counts_as_the_harness_s_own() {
    let sb = Sandbox::new();
    let out = sb.run(
        "cluster-down.sh",
        &[
            ("KUBECLAW_E2E_NAMESPACE", "kc-mine"),
            ("SHIM_NAMESPACES", &format!("{HARNESS_NS} kc-mine")),
        ],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(
        sb.log().contains("delete namespace kc-mine"),
        "{}",
        sb.log()
    );
}

#[test]
fn force_recreate_overrides_the_foreign_namespace_refusal() {
    let sb = Sandbox::new();
    let out = sb.run(
        "cluster-down.sh",
        &[
            ("SHIM_NAMESPACES", &format!("{HARNESS_NS} team-b-prod")),
            ("KUBECLAW_E2E_FORCE_RECREATE", "1"),
        ],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(
        sb.log().contains("minikube delete -p kubeclaw-v2"),
        "{}",
        sb.log()
    );
}

#[test]
fn a_profile_that_does_not_exist_needs_no_ownership_check() {
    let sb = Sandbox::new();
    let out = sb.run(
        "cluster-down.sh",
        &[("SHIM_PROFILE", ""), ("SHIM_NAMESPACES", "team-b-prod")],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(!sb.log().contains("get namespaces"));
}

#[test]
fn an_unlabelled_container_is_not_removed_and_the_adopt_hint_is_printed() {
    for script in ["cluster-down.sh", "cluster-up.sh"] {
        let sb = Sandbox::new();
        let out = sb.run(
            script,
            &[
                ("SHIM_CONTAINERS", "ergo-ext= tcp-echo-ext=1"),
                ("KUBECLAW_E2E_DRY_RUN", "1"),
            ],
        );
        assert!(!out.status.success(), "{script}: {}", stdout(&out));
        let err = stderr(&out);
        assert!(
            err.contains("ergo-ext") && err.contains("KUBECLAW_E2E_ADOPT=1"),
            "{script}: {err}"
        );
        let log = sb.log();
        assert!(
            !log.contains("docker rm") && !log.contains("minikube delete"),
            "{script}: {log}"
        );
    }
    // Non-dry: nothing at all is changed once a container is refused.
    let sb = Sandbox::new();
    let out = sb.run("cluster-down.sh", &[("SHIM_CONTAINERS", "ergo-ext=")]);
    assert!(!out.status.success());
    let log = sb.log();
    assert!(
        !log.contains("docker rm")
            && !log.contains("minikube delete")
            && !log.contains("delete namespace"),
        "{log}"
    );
}

#[test]
fn adopt_removes_an_unlabelled_container_and_a_labelled_one_needs_no_flag() {
    let sb = Sandbox::new();
    let out = sb.run(
        "cluster-down.sh",
        &[
            ("SHIM_CONTAINERS", "ergo-ext= range-target-ext=1"),
            ("KUBECLAW_E2E_ADOPT", "1"),
        ],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    let log = sb.log();
    assert!(log.contains("docker rm -f ergo-ext"), "{log}");
    assert!(log.contains("docker rm -f range-target-ext"), "{log}");

    let sb = Sandbox::new();
    let out = sb.run(
        "cluster-down.sh",
        &[("SHIM_CONTAINERS", "ergo-ext=1 acme-https-ext=1")],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(sb.log().contains("docker rm -f ergo-ext"), "{}", sb.log());
}

#[test]
fn a_custom_profile_is_used_everywhere_and_the_default_never_appears() {
    for script in ["cluster-down.sh", "cluster-up.sh"] {
        let sb = Sandbox::new();
        let dry = if script == "cluster-up.sh" { "1" } else { "" };
        let out = sb.run(
            script,
            &[
                ("KUBECLAW_E2E_PROFILE", "kc-other"),
                ("SHIM_PROFILE", "kc-other"),
                ("KUBECLAW_E2E_DRY_RUN", dry),
            ],
        );
        assert!(out.status.success(), "{script}: {}", stderr(&out));
        let log = sb.log();
        assert!(!log.contains("kubeclaw-v2"), "{script}: {log}");
        for line in log.lines().filter(|l| l.starts_with("kubectl")) {
            assert!(
                line.starts_with("kubectl --context kc-other "),
                "{script}: unpinned: {line}"
            );
        }
        if script == "cluster-down.sh" {
            assert!(log.contains("minikube delete -p kc-other"), "{log}");
        } else {
            assert!(
                stdout(&out).contains("minikube delete -p kc-other"),
                "{}",
                stdout(&out)
            );
        }
    }
}

#[test]
fn dry_run_prints_the_destructive_actions_and_changes_nothing() {
    let sb = Sandbox::new();
    let out = sb.run(
        "cluster-up.sh",
        &[
            ("KUBECLAW_E2E_DRY_RUN", "1"),
            ("SHIM_CONTAINERS", "ergo-ext=1"),
        ],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    let so = stdout(&out);
    assert!(
        so.contains("DRY-RUN would: minikube delete -p kubeclaw-v2"),
        "{so}"
    );
    assert!(so.contains("DRY-RUN would: docker rm -f ergo-ext"), "{so}");
    let log = sb.log();
    for forbidden in [
        "minikube delete",
        "minikube start",
        "docker rm",
        "docker build",
        "pkill",
    ] {
        assert!(!log.contains(forbidden), "{forbidden}: {log}");
    }
}

#[test]
fn the_scripts_never_call_pkill_and_stop_only_the_recorded_port_forwards() {
    let sb = Sandbox::new();
    std::fs::create_dir_all(sb.run_dir()).unwrap();
    // A process whose command line names the namespace and port-forward, like any user's `kubectl port-forward`.
    let spawn = |argv0: &str| {
        Command::new("bash")
            .args(["-c", &format!("exec -a '{argv0}' sleep 120")])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    };
    let mut recorded =
        spawn("kubectl --context kubeclaw-v2 port-forward -n kubeclaw-e2e svc/coordinator 1:9001");
    let mut foreign =
        spawn("kubectl --context other port-forward -n kubeclaw-e2e svc/coordinator 2:9001");
    let mut reused_pid = spawn("some-unrelated-daemon");
    std::fs::write(
        sb.run_dir().join("port-forward.pids"),
        format!("{}\n{}\nnot-a-pid\n", recorded.id(), reused_pid.id()),
    )
    .unwrap();
    // Let `exec -a` finish replacing the shell before the script reads /proc/<pid>/cmdline.
    std::thread::sleep(Duration::from_millis(300));

    let out = sb.run("cluster-down.sh", &[]);
    assert!(out.status.success(), "{}", stderr(&out));

    let deadline = Instant::now() + Duration::from_secs(5);
    while recorded.try_wait().unwrap().is_none() {
        assert!(
            Instant::now() < deadline,
            "the recorded port-forward was not stopped"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        foreign.try_wait().unwrap().is_none(),
        "a port-forward the harness did not start was killed"
    );
    assert!(
        reused_pid.try_wait().unwrap().is_none(),
        "a recorded PID that no longer names a port-forward was killed"
    );
    assert!(!sb.log().contains("pkill"), "{}", sb.log());
    assert!(
        !sb.run_dir().join("port-forward.pids").exists(),
        "the PID file is consumed"
    );
    for c in [&mut foreign, &mut reused_pid] {
        let _ = c.kill();
        let _ = c.wait();
    }
}

#[test]
fn the_scripts_and_the_support_code_agree_on_the_pid_file() {
    let out = Command::new("bash")
        .args([
            "-c",
            "source \"$1/harness-lib.sh\"; printf %s \"$PID_FILE\"",
            "_",
        ])
        .arg(e2e_root())
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    // Both read the same inherited env (KUBECLAW_E2E_RUN_DIR / KUBECLAW_E2E_PROFILE / TMPDIR).
    assert_eq!(
        Path::new(&stdout(&out)),
        support::port_forward_pid_file().as_path()
    );
}

#[test]
fn a_failing_profile_probe_refuses_instead_of_reading_as_absent() {
    for script in ["cluster-down.sh", "cluster-up.sh"] {
        let sb = Sandbox::new();
        let out = sb.run(
            script,
            &[("SHIM_PROFILE_LIST_FAIL", "1"), ("KUBECLAW_E2E_DRY_RUN", "1")],
        );
        assert!(!out.status.success(), "{script}: {}", stdout(&out));
        assert!(stderr(&out).contains("profile list"), "{script}: {}", stderr(&out));
        let log = sb.log();
        assert!(!log.contains("minikube delete") && !log.contains("docker rm"), "{script}: {log}");
    }
    let sb = Sandbox::new();
    let out = sb.run("cluster-down.sh", &[("SHIM_PROFILE_LIST_FAIL", "1")]);
    assert!(!out.status.success());
    let log = sb.log();
    assert!(!log.contains("minikube delete") && !log.contains("delete namespace"), "{log}");
    // The explicit override still works.
    let sb = Sandbox::new();
    let out = sb.run(
        "cluster-down.sh",
        &[("SHIM_PROFILE_LIST_FAIL", "1"), ("KUBECLAW_E2E_FORCE_RECREATE", "1")],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(sb.log().contains("minikube delete -p kubeclaw-v2"));
}

#[test]
fn a_failing_namespace_listing_refuses() {
    let sb = Sandbox::new();
    let out = sb.run("cluster-down.sh", &[("SHIM_KUBECTL_FAIL", "1")]);
    assert!(!out.status.success(), "{}", stdout(&out));
    assert!(stderr(&out).contains("cannot be listed"), "{}", stderr(&out));
    let log = sb.log();
    assert!(!log.contains("minikube delete") && !log.contains("delete namespace") && !log.contains("docker rm"), "{log}");
    // The listing is read exactly once (no unchecked second read).
    assert_eq!(log.matches("get namespaces").count(), 1, "{log}");
}

#[test]
fn a_stopped_profile_is_started_non_destructively_then_checked() {
    let sb = Sandbox::new();
    std::fs::write(sb.dir.join("api-down"), "").unwrap();
    let out = sb.run("cluster-down.sh", &[]);
    assert!(out.status.success(), "{}", stderr(&out));
    let log = sb.log();
    let start = log.find("minikube start -p kubeclaw-v2").expect(&log);
    let delete = log.find("minikube delete -p kubeclaw-v2").expect(&log);
    assert!(start < delete, "{log}");
    assert!(log.contains("--subnet=192.168.58.0/24"), "{log}");
    // Starting a profile must never switch the user's current kubectl context.
    assert!(log.contains("--keep-context"), "{log}");
    assert_eq!(log.matches("get namespaces").count(), 2, "one failed read, one after the start: {log}");

    // Started, then a foreign namespace is found: refuse, and the profile is not deleted.
    let sb = Sandbox::new();
    std::fs::write(sb.dir.join("api-down"), "").unwrap();
    let out = sb.run(
        "cluster-down.sh",
        &[("SHIM_NAMESPACES", &format!("{HARNESS_NS} team-b-prod"))],
    );
    assert!(!out.status.success());
    assert!(stderr(&out).contains("team-b-prod"), "{}", stderr(&out));
    assert!(!sb.log().contains("minikube delete"));

    // Start fails: refuse.
    let sb = Sandbox::new();
    std::fs::write(sb.dir.join("api-down"), "").unwrap();
    let out = sb.run("cluster-down.sh", &[("SHIM_START_FAIL", "1")]);
    assert!(!out.status.success());
    assert!(!sb.log().contains("minikube delete"));

    // A dry run never starts it: it refuses.
    let sb = Sandbox::new();
    std::fs::write(sb.dir.join("api-down"), "").unwrap();
    let out = sb.run("cluster-up.sh", &[("KUBECLAW_E2E_DRY_RUN", "1")]);
    assert!(!out.status.success());
    assert!(!sb.log().contains("minikube start"));
}

#[test]
fn a_symlinked_or_foreign_run_dir_is_refused_and_nothing_is_killed() {
    let sb = Sandbox::new();
    let target = sb.dir.join("elsewhere");
    std::fs::create_dir_all(&target).unwrap();
    std::os::unix::fs::symlink(&target, sb.run_dir()).unwrap();
    let out = sb.run("cluster-down.sh", &[]);
    assert!(!out.status.success(), "{}", stdout(&out));
    assert!(stderr(&out).contains("symlink"), "{}", stderr(&out));
    let log = sb.log();
    assert!(!log.contains("minikube delete") && !log.contains("docker rm"), "{log}");
}

#[test]
fn a_foreign_port_forward_recorded_in_the_file_survives() {
    let sb = Sandbox::new();
    std::fs::create_dir_all(sb.run_dir()).unwrap();
    // The developer's own port-forward in ANOTHER context: alive, same uid, recorded by a stale entry.
    let mut other = Command::new("bash")
        .args(["-c", "exec -a 'kubectl --context dev-cluster port-forward -n x svc/y 1:2' sleep 120"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    std::fs::write(sb.run_dir().join("port-forward.pids"), format!("{}\n99999999\n", other.id())).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    let out = sb.run("cluster-down.sh", &[]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(other.try_wait().unwrap().is_none(), "a port-forward in another context was killed");
    let _ = other.kill();
    let _ = other.wait();
    sb.log();
}

#[test]
fn the_run_dir_derivation_matches_the_shell_for_empty_and_set_variables() {
    let cases: [(Option<&str>, Option<&str>, Option<&str>); 5] = [
        (None, None, None),
        (Some(""), Some(""), None),
        (None, Some("/var/t"), None),
        (Some("/run/user/7"), Some("/var/t"), None),
        (None, None, Some("/explicit")),
    ];
    for (xdg, tmp, explicit) in cases {
        let mut cmd = Command::new("bash");
        cmd.args(["-c", "source \"$1/harness-lib.sh\"; printf %s \"$RUN_DIR\"", "_"])
            .arg(e2e_root())
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("KUBECLAW_E2E_PROFILE", "p1");
        for (k, v) in [("XDG_RUNTIME_DIR", xdg), ("TMPDIR", tmp), ("KUBECLAW_E2E_RUN_DIR", explicit)] {
            if let Some(v) = v {
                cmd.env(k, v);
            }
        }
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "{}", stderr(&out));
        let uid = unsafe { libc_getuid() };
        let want = support::run_dir_for(
            explicit.map(Into::into),
            xdg.map(Into::into),
            tmp.map(Into::into),
            uid,
            "p1",
        );
        assert_eq!(Path::new(&stdout(&out)), want.as_path(), "{xdg:?} {tmp:?} {explicit:?}");
    }
}

extern "C" {
    #[link_name = "getuid"]
    fn libc_getuid() -> u32;
}

#[test]
fn tests_can_only_reach_the_shims_never_a_real_cluster_tool() {
    let sb = Sandbox::new();
    let path = sb.path();
    assert!(!path.contains("/usr/local"), "{path}");
    let dirs: Vec<&str> = path.split(':').collect();
    assert_eq!(dirs[1..], ["/usr/bin", "/bin"], "{path}: only the shim dir and minimal system dirs");
    for name in SHIMMED {
        let out = Command::new("bash")
            .args(["-c", &format!("command -v {name}")])
            .env_clear()
            .env("PATH", &path)
            .output()
            .unwrap();
        let resolved = stdout(&out);
        assert!(
            resolved.trim().starts_with(&sb.dir.join("bin").display().to_string()),
            "{name} resolves to {resolved}, not the shim"
        );
    }
}

// ---------- bring-up overlap (background steps) and the image stream ----------

/// Runs `body` in bash after sourcing harness-lib.sh, with RUN_DIR in a private temp dir. No cluster tool is reached.
fn lib_bash(sb: &Sandbox, body: &str) -> Output {
    Command::new("bash")
        .args(["-c", &format!("set -euo pipefail; source \"$1/harness-lib.sh\"; {body}"), "_"])
        .arg(e2e_root())
        .env_clear()
        .env("PATH", sb.path())
        .env("SHIM_LOG", sb.dir.join("shim.log"))
        .env("KUBECLAW_E2E_RUN_DIR", sb.run_dir())
        .output()
        .unwrap()
}

#[test]
fn a_failed_background_step_ends_the_script_and_a_passing_one_does_not() {
    let sb = Sandbox::new();
    let out = lib_bash(
        &sb,
        "harness_bg good sh -c 'echo fine'; harness_bg bad sh -c 'echo broken-step >&2; exit 3'; \
         harness_wait good; echo after-good; harness_wait bad; echo after-bad",
    );
    assert!(!out.status.success(), "{}", stdout(&out));
    let (so, se) = (stdout(&out), stderr(&out));
    assert!(so.contains("[good] fine") && so.contains("after-good"), "{so}");
    assert!(so.contains("[bad] broken-step"), "the failed step's log is replayed: {so}");
    assert!(se.contains("background step bad failed (exit 3)"), "{se}");
    assert!(!so.contains("after-bad"), "the script must stop at the failed step: {so}");
    // A step that is never started cannot be waited on silently.
    let out = lib_bash(&sb, "harness_wait nope");
    assert!(!out.status.success() && stderr(&out).contains("no background step named nope"), "{}", stderr(&out));
}

#[test]
fn an_early_exit_kills_every_uncollected_background_step_and_its_children() {
    let sb = Sandbox::new();
    let marker = sb.dir.join("child.pid");
    let out = lib_bash(
        &sb,
        &format!(
            "trap harness_kill_bg EXIT; harness_bg slow sh -c 'sleep 300 & echo $! > {m}; wait'; \
             for i in $(seq 1 50); do [ -s {m} ] && break; sleep 0.1; done; false",
            m = marker.display()
        ),
    );
    assert!(!out.status.success());
    assert!(stderr(&out).contains("stopping slow"), "{}", stderr(&out));
    let pid: u32 = std::fs::read_to_string(&marker).unwrap().trim().parse().unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while Path::new(&format!("/proc/{pid}")).exists()
        && !std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default().contains(") Z ")
    {
        assert!(Instant::now() < deadline, "the background step's child {pid} survived the exit");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn image_list() -> Vec<String> {
    let out = Command::new("bash").arg(e2e_root().join("build-images.sh")).arg("--list-images").output().unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    stdout(&out).lines().map(str::to_string).collect()
}

/// Every non-e2e `image:` the overlay deploys, from the manifest sources (deploy/base and e2e/manifests).
fn manifest_images() -> Vec<String> {
    let mut images = vec![];
    for dir in [e2e_root().join("manifests"), e2e_root().join("../deploy/base")] {
        for e in std::fs::read_dir(&dir).unwrap().flatten() {
            let text = std::fs::read_to_string(e.path()).unwrap_or_default();
            for l in text.lines() {
                if let Some(img) = l.trim().strip_prefix("image: ") {
                    if !img.ends_with(":e2e") {
                        images.push(img.trim().to_string());
                    }
                }
            }
        }
    }
    images
}

#[test]
fn the_image_stream_carries_every_tag_referenced_third_party_image_the_overlay_runs() {
    let streamed = image_list();
    let third: Vec<&String> = streamed.iter().filter(|t| !t.ends_with(":e2e")).collect();
    assert!(third.iter().all(|t| !t.contains('@')), "a digest reference cannot ride a docker save stream: {third:?}");
    let manifests = manifest_images();
    for img in &manifests {
        if img.contains('@') {
            continue; // digest-pinned: pulled node-side (build-images.sh header)
        }
        assert!(third.contains(&img), "{img} is deployed by the overlay but not in build-images.sh THIRD_PARTY_IMAGES");
    }
    for t in &third {
        let used = manifests.contains(t)
            || (t.as_str() == "busybox:1.36"
                && std::fs::read_to_string(e2e_root().join("tests/install_e2e.rs")).unwrap().contains("--image=busybox:1.36"));
        assert!(used, "THIRD_PARTY_IMAGES names {t}, which nothing deploys any more");
    }
    // cluster-up.sh no longer pulls these node-side.
    let up = std::fs::read_to_string(e2e_root().join("cluster-up.sh")).unwrap();
    for t in &third {
        assert!(!up.contains(&format!("pull {t}")), "cluster-up.sh still pulls {t}");
    }
}

// ---------- cluster-refresh.sh ----------

const FIXTURES_RUNNING: &str = "range-target-ext=true tcp-echo-ext=true ergo-ext=true acme-https-ext=true";

#[test]
fn refresh_refuses_a_profile_that_does_not_exist_and_builds_nothing() {
    let sb = Sandbox::new();
    let out = sb.run("cluster-refresh.sh", &[("SHIM_PROFILE", "")]);
    assert!(!out.status.success(), "{}", stdout(&out));
    assert!(stderr(&out).contains("does not exist"), "{}", stderr(&out));
    let log = sb.log();
    for forbidden in ["docker build", "docker save", "docker load", "apply", "rollout", "minikube start", "minikube delete"] {
        assert!(!log.contains(forbidden), "{forbidden}: {log}");
    }
}

#[test]
fn refresh_refuses_a_foreign_namespace_and_a_missing_fixture() {
    let sb = Sandbox::new();
    let out = sb.run(
        "cluster-refresh.sh",
        &[("SHIM_NAMESPACES", &format!("{HARNESS_NS} team-b-prod")), ("SHIM_CONTAINERS", FIXTURES_RUNNING)],
    );
    assert!(!out.status.success());
    assert!(stderr(&out).contains("team-b-prod"), "{}", stderr(&out));
    assert!(!sb.log().contains("docker build"), "{}", sb.log());

    let sb = Sandbox::new();
    let out = sb.run("cluster-refresh.sh", &[("SHIM_CONTAINERS", "range-target-ext=true tcp-echo-ext=true ergo-ext=true")]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("acme-https-ext is not running"), "{}", stderr(&out));
    assert!(!sb.log().contains("docker build"), "{}", sb.log());
}

#[test]
fn refresh_dry_run_checks_then_prints_the_plan_and_never_deletes() {
    for (env, extra) in [
        (vec![("SHIM_CONTAINERS", FIXTURES_RUNNING)], None),
        // a fixture-less shard has no fixtures to check
        (vec![("KUBECLAW_E2E_HOST_FIXTURES", "0")], None),
        (vec![("SHIM_CONTAINERS", FIXTURES_RUNNING), ("KUBECLAW_E2E_PROFILE", "kc-other"), ("SHIM_PROFILE", "kc-other")], Some("--reset-db")),
    ] {
        let sb = Sandbox::new();
        let mut all: Vec<(&str, &str)> = vec![("KUBECLAW_E2E_DRY_RUN", "1")];
        all.extend(env.iter().copied());
        let args: Vec<&str> = extra.into_iter().collect();
        let out = sb.run_args("cluster-refresh.sh", &args, &all);
        assert!(out.status.success(), "{env:?}: {}", stderr(&out));
        let so = stdout(&out);
        assert!(so.contains("DRY-RUN would: build the e2e images"), "{so}");
        assert_eq!(so.contains("delete the postgres pod"), extra.is_some(), "{so}");
        let log = sb.log();
        for forbidden in ["minikube delete", "minikube start", "docker rm", "docker build", "rollout", "apply", "delete"] {
            assert!(!log.contains(forbidden), "{forbidden}: {log}");
        }
        assert!(log.contains("get --raw=/readyz"), "{log}");
        let profile = all.iter().find(|(k, _)| *k == "KUBECLAW_E2E_PROFILE").map_or("kubeclaw-v2", |(_, v)| v);
        for line in log.lines().filter(|l| l.starts_with("kubectl")) {
            assert!(line.starts_with(&format!("kubectl --context {profile} ")), "unpinned: {line}");
        }
    }
}

// ---------- e2e cargo profile ----------

#[test]
fn cargo_fresh_keeps_one_list_per_profile() {
    let out = Command::new("bash").arg(e2e_root().join("cargo-fresh-test.sh")).env("PATH", "/usr/bin:/bin").output().unwrap();
    assert!(out.status.success(), "{}{}", stdout(&out), stderr(&out));
    assert!(stdout(&out).contains("PASS e: another profile's commit does not make release current"), "{}", stdout(&out));
}

#[test]
fn the_image_build_uses_the_e2e_profile_by_default_and_release_stays_the_dockerfile_default() {
    let df = std::fs::read_to_string(e2e_root().join("images.Dockerfile")).unwrap();
    assert!(!df.contains("target/release/"), "copy paths must follow the profile");
    assert!(!df.contains("--release"), "the builder stages build --profile");
    assert_eq!(df.matches("ARG KUBECLAW_E2E_CARGO_PROFILE=release").count(), 2, "both builder stages, release by default");
    assert_eq!(df.matches("cp \"target/${PROFILE_DIR}/$b\"").count(), 2);
    let bi = std::fs::read_to_string(e2e_root().join("build-images.sh")).unwrap();
    assert!(bi.contains("${KUBECLAW_E2E_CARGO_PROFILE:-e2e}"), "build-images.sh defaults to the e2e profile");
    assert!(bi.contains("--build-arg \"KUBECLAW_E2E_CARGO_PROFILE=${cargo_profile}\""));
    let root = std::fs::read_to_string(e2e_root().join("../Cargo.toml")).unwrap();
    let e2e = root.split("[profile.e2e]").nth(1).expect("[profile.e2e] in the root Cargo.toml");
    assert!(e2e.contains("inherits = \"release\""), "{e2e}");
    // scripts/release.sh builds the released kits from images.Dockerfile and must not pick up the e2e profile.
    let rel = std::fs::read_to_string(e2e_root().join("../scripts/release.sh")).unwrap();
    assert!(rel.contains("e2e/images.Dockerfile") && !rel.contains("KUBECLAW_E2E_CARGO_PROFILE"), "release.sh relies on the release default");
}
