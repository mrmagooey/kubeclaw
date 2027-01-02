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
statistic_answer() {
  [ -z "$SHIM_PROBE_FAIL" ] || exit 1
  if [ -n "$SHIM_NO_STATISTIC" ]; then echo kubeclaw-statistic-probe=20; else echo kubeclaw-statistic-probe=0; fi
}
case "$name" in
  minikube)
    [ "$1" != -p ] || shift 2   # `minikube -p P ssh ...` (cilium-kernel-compat.sh)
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
      # cilium-kernel-compat.sh's node probes. The statistic probe prints its answer (SHIM_NO_STATISTIC: the kernel lacks the
      # match; SHIM_PROBE_FAIL: ssh fails, no answer); the CT probe exits non-zero when SHIM_NO_CT says the kernel lacks it.
      ssh)
        case "$*" in
          *"-m statistic"*) statistic_answer ;;
          *"-j CT --notrack"*) [ -z "$SHIM_NO_CT" ] || exit 1 ;;
          *) unexpected "$@" ;;
        esac ;;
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
      "kustomize "*) printf 'cidr: 192.168.58.0/24\nhost: 192.168.58.13\nother: 10.96.0.1\n' ;;
      "apply -f - "*|"apply -f -") cat > "$SHIM_APPLIED" ;;
      "apply -k "*) ;;
      "set env "*) ;;
      # The live coordinator Deployment as "name|mode" (empty: none), the full stop's scale, and its pod listing (always empty).
      "get deployment coordinator "*) printf '%s' "$SHIM_COORD_DEPLOY" ;;
      "scale deployment/coordinator "*) ;;
      "get pods -l "*) ;;
      *) unexpected "$@" ;;
    esac ;;
  docker)
    case "$1" in
      inspect)
        for last; do :; done
        for entry in $SHIM_CONTAINERS; do
          if [ "${entry%%=*}" = "$last" ]; then
            # the network a container is attached to: SHIM_CONTAINER_NET, else the profile's own
            # a container `docker start`ed through this shim (listed in SHIM_STARTED) answers Running=true from then on
            case "$*" in
              *NetworkSettings*) echo "${SHIM_CONTAINER_NET:-$SHIM_PROFILE} " ;;
              *State.Running*) if grep -qx "$last" "$SHIM_STARTED" 2>/dev/null; then echo true; else echo "${entry#*=}"; fi ;;
              *) echo "${entry#*=}" ;;
            esac
            exit 0
          fi
        done
        exit 1 ;;
      network)
        # SHIM_NETWORKS: "name=subnet[,subnet] ..."
        case "$2" in
          ls) for e in $SHIM_NETWORKS; do echo "${e%%=*}"; done ;;
          inspect) for last; do :; done
            for e in $SHIM_NETWORKS; do [ "${e%%=*}" = "$last" ] && echo "${e#*=}" | tr , ' '; done ;;
          *) unexpected "$@" ;;
        esac ;;
      rm) ;;
      # cluster-refresh.sh starting a stopped fixture (SHIM_DOCKER_START_FAIL: the start fails)
      start) [ -z "$SHIM_DOCKER_START_FAIL" ] || exit 1; echo "$2" >> "$SHIM_STARTED" ;;
      # cilium-kernel-compat.sh --check-statistic-host: the cached kicbase image (none with SHIM_NO_KICBASE), then the probe container.
      images) [ -n "$SHIM_NO_KICBASE" ] || echo 0123456789ab ;;
      run)
        case "$*" in
          *"--network none"*"-m statistic"*) statistic_answer ;;
          *) unexpected "$@" ;;
        esac ;;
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
            .env("SHIM_PROFILE", "kubeclaw-e2e")
            .env("SHIM_NAMESPACES", HARNESS_NS)
            .env("SHIM_CONTAINERS", "")
            .env("SHIM_NETWORKS", "bridge=172.17.0.0/16 kubeclaw-local=192.168.59.0/24,fd00::/64")
            .env("SHIM_APPLIED", self.dir.join("applied.yaml"))
            .env("SHIM_STARTED", self.dir.join("started"));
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
    assert!(log.contains("minikube delete -p kubeclaw-e2e"), "{log}");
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
fn the_capability_tests_namespaces_count_as_the_harness_s_own() {
    // A capability test's teardown deletes its namespace asynchronously, so a refresh right after a gate can still see it.
    let sb = Sandbox::new();
    let out = sb.run(
        "cluster-down.sh",
        &[(
            "SHIM_NAMESPACES",
            &format!("{HARNESS_NS} kubeclaw-e2e-ext kubeclaw-e2e-proxy kubeclaw-e2e-health"),
        )],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(sb.log().contains("minikube delete"), "{}", sb.log());
}

#[test]
fn every_namespace_a_test_creates_is_in_the_harness_set() {
    // Drift guard: each `const NS` / `const EXT_NS` "kubeclaw-e2e-*" in e2e/tests must be listed in harness-lib.sh.
    let lib = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/harness-lib.sh")).unwrap();
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/tests");
    let mut seen = 0;
    for e in std::fs::read_dir(dir).unwrap() {
        let path = e.unwrap().path();
        if path.extension().and_then(|x| x.to_str()) != Some("rs") {
            continue;
        }
        for line in std::fs::read_to_string(&path).unwrap().lines() {
            let l = line.trim_start();
            if !(l.starts_with("const NS: &str = \"kubeclaw-e2e-") || l.starts_with("const EXT_NS: &str = \"kubeclaw-e2e-")) {
                continue;
            }
            let ns = l.split('"').nth(1).unwrap();
            seen += 1;
            assert!(lib.contains(&format!("{ns} |")) || lib.contains(&format!("| {ns})")), "{ns} ({}) is not in harness-lib.sh's harness namespace set", path.display());
        }
    }
    assert!(seen >= 3, "positive control: expected the capability tests' namespace constants, found {seen}");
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
        sb.log().contains("minikube delete -p kubeclaw-e2e"),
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
        for forbidden in ["-p kubeclaw-e2e", "-p=kubeclaw-e2e", "--profile kubeclaw-e2e", "--profile=kubeclaw-e2e", "--context kubeclaw-e2e", "--network kubeclaw-e2e", "--load kubeclaw-e2e"] {
            assert!(!log.contains(forbidden), "{script}: {forbidden}: {log}");
        }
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
        so.contains("DRY-RUN would: minikube delete -p kubeclaw-e2e"),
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
        spawn("kubectl --context kubeclaw-e2e port-forward -n kubeclaw-e2e svc/coordinator 1:9001");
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
    assert!(sb.log().contains("minikube delete -p kubeclaw-e2e"));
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
    let start = log.find("minikube start -p kubeclaw-e2e").expect(&log);
    let delete = log.find("minikube delete -p kubeclaw-e2e").expect(&log);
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
        .env("SHIM_APPLIED", sb.dir.join("applied.yaml"))
        .env("KUBECLAW_E2E_RUN_DIR", sb.run_dir())
        .output()
        .unwrap()
}

/// irc.rs trusts the CA in `support::ergo_tls_dir()`; cluster-up.sh writes it (and ergo-ext mounts it) at harness-lib.sh's
/// HARNESS_ERGO_TLS_DIR. The two must resolve identically for every combination of the override, XDG_STATE_HOME and HOME,
/// and neither may live inside a checkout (the IRC suite broke whenever the worktree that ran cluster-up.sh was deleted).
#[test]
fn the_fixture_tls_dirs_are_outside_the_checkout_and_resolved_the_same_by_the_harness_and_the_tests() {
    let sb = Sandbox::new();
    let cases: [(Option<&str>, Option<&str>, Option<&str>); 6] = [
        (None, None, Some("/home/u")),
        (None, Some("/xdg/state"), Some("/home/u")),
        (None, Some(""), Some("/home/u")),
        (Some("/fixtures/ergo"), Some("/xdg/state"), Some("/home/u")),
        (Some(""), None, Some("/home/u")),
        (None, None, None),
    ];
    for (over, xdg, home) in cases {
        let mut cmd = Command::new("bash");
        cmd.args(["-c", "set -euo pipefail; source \"$1/harness-lib.sh\"; printf %s \"$HARNESS_ERGO_TLS_DIR\"", "_"])
            .arg(e2e_root())
            .env_clear()
            .env("PATH", sb.path())
            .env("KUBECLAW_E2E_RUN_DIR", sb.run_dir());
        for (k, v) in [("KUBECLAW_E2E_ERGO_TLS_DIR", over), ("XDG_STATE_HOME", xdg), ("HOME", home)] {
            if let Some(v) = v {
                cmd.env(k, v);
            }
        }
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "{:?}: {}", (over, xdg, home), String::from_utf8_lossy(&out.stderr));
        let bash = String::from_utf8(out.stdout).unwrap();
        let rust = support::ergo_tls_dir_from(over, xdg, home);
        assert_eq!(std::path::Path::new(&bash), rust.as_path(), "{:?}", (over, xdg, home));
        assert!(!rust.starts_with(e2e_root()), "{} is inside the checkout", rust.display());
    }
    // The acme.test CA dir follows the same rule (shards and every checkout read the fixture profile's ca.pem from it).
    for (over, xdg, home) in cases {
        let mut cmd = Command::new("bash");
        cmd.args(["-c", "set -euo pipefail; source \"$1/harness-lib.sh\"; printf %s \"$HARNESS_ACME_TLS_DIR\"", "_"])
            .arg(e2e_root())
            .env_clear()
            .env("PATH", sb.path())
            .env("KUBECLAW_E2E_RUN_DIR", sb.run_dir());
        for (k, v) in [("KUBECLAW_E2E_ACME_TLS_DIR", over), ("XDG_STATE_HOME", xdg), ("HOME", home)] {
            if let Some(v) = v {
                cmd.env(k, v);
            }
        }
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let got = std::path::PathBuf::from(String::from_utf8(out.stdout).unwrap());
        let want = support::ergo_tls_dir_from(over, xdg, home).with_file_name("acme-tls");
        let want = if over.is_some_and(|o| !o.is_empty()) { std::path::PathBuf::from(over.unwrap()) } else { want };
        assert_eq!(got, want, "{:?}", (over, xdg, home));
        assert!(!got.starts_with(e2e_root()), "{} is inside the checkout", got.display());
    }
    // A container started from another checkout (or a deleted worktree) is not current, so cluster-refresh.sh recreates it.
    let refresh = std::fs::read_to_string(e2e_root().join("cluster-refresh.sh")).unwrap();
    assert!(refresh.contains("! harness_ergo_current") && refresh.contains("harness_ergo_up"), "cluster-refresh.sh must heal a stale ergo-ext");
    assert!(
        refresh.contains("! harness_acme_current") && refresh.contains("to_roll+=(broker)"),
        "cluster-refresh.sh must heal a stale acme-https-ext and roll the broker onto the new dynamic-ca"
    );
    let up = std::fs::read_to_string(e2e_root().join("cluster-up.sh")).unwrap();
    assert!(up.contains("harness_ergo_up") && !up.contains(".ergo-tls\""), "cluster-up.sh must use HARNESS_ERGO_TLS_DIR");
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
    for dir in [e2e_root().join("manifests"), e2e_root().join("../deploy/base"), e2e_root().join("../deploy/components/envoy-egress")] {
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
fn the_image_stream_carries_every_tag_referenced_external_image_the_overlay_runs() {
    let streamed = image_list();
    let third: Vec<&String> = streamed.iter().filter(|t| !t.ends_with(":e2e")).collect();
    assert!(third.iter().all(|t| !t.contains('@')), "a digest reference cannot ride a docker save stream: {third:?}");
    let manifests = manifest_images();
    for img in &manifests {
        if img.contains('@') {
            continue; // digest-pinned: pulled node-side (build-images.sh header)
        }
        assert!(third.contains(&img), "{img} is deployed by the overlay but not in build-images.sh EXTERNAL_IMAGES");
    }
    for t in &third {
        let used = manifests.contains(t)
            || (t.as_str() == "busybox:1.36"
                && std::fs::read_to_string(e2e_root().join("tests/install_e2e.rs")).unwrap().contains("--image=busybox:1.36"));
        assert!(used, "EXTERNAL_IMAGES names {t}, which nothing deploys any more");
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

    // A shard refreshed with the fixture profile's defaults: its network says otherwise, and the fixtures are not its own.
    let sb = Sandbox::new();
    let out = sb.run(
        "cluster-refresh.sh",
        &[
            ("KUBECLAW_E2E_PROFILE", "kc-s2"),
            ("SHIM_PROFILE", "kc-s2"),
            ("SHIM_NETWORKS", "kc-s2=192.168.60.0/24"),
            ("SHIM_CONTAINERS", FIXTURES_RUNNING),
            ("SHIM_CONTAINER_NET", "kubeclaw-e2e"),
        ],
    );
    assert!(!out.status.success());
    assert!(stderr(&out).contains("is on docker subnet 192.168.60.0/24"), "{}", stderr(&out));
    let sb = Sandbox::new();
    let out = sb.run(
        "cluster-refresh.sh",
        &[("KUBECLAW_E2E_PROFILE", "kc-s2"), ("SHIM_PROFILE", "kc-s2"), ("SHIM_CONTAINERS", FIXTURES_RUNNING), ("SHIM_CONTAINER_NET", "kubeclaw-e2e")],
    );
    assert!(!out.status.success());
    assert!(stderr(&out).contains("not running on kc-s2's network"), "{}", stderr(&out));
    assert!(!sb.log().contains("docker rm") && !sb.log().contains("docker build"), "{}", sb.log());

    // A STOPPED fixture on another profile's network is not this profile's to start: still refused, nothing started.
    let sb = Sandbox::new();
    let out = sb.run(
        "cluster-refresh.sh",
        &[
            ("KUBECLAW_E2E_PROFILE", "kc-s2"),
            ("SHIM_PROFILE", "kc-s2"),
            ("SHIM_CONTAINERS", "range-target-ext=false tcp-echo-ext=true ergo-ext=true acme-https-ext=true"),
            ("SHIM_CONTAINER_NET", "kubeclaw-e2e"),
        ],
    );
    assert!(!out.status.success());
    assert!(stderr(&out).contains("range-target-ext is not running"), "{}", stderr(&out));
    assert!(!sb.log().contains("docker start"), "{}", sb.log());
}

const ONE_FIXTURE_STOPPED: &str = "range-target-ext=true tcp-echo-ext=false ergo-ext=true acme-https-ext=true";

/// A fixture that exists on the profile's network but is stopped (a host reboot) is started, not refused. Two replicas on a
/// kernel lacking the statistic match make the run stop at the next check, before any build (three would be refused earlier:
/// the HA profile is fixture-less).
#[test]
fn refresh_starts_a_stopped_fixture_on_its_network() {
    let sb = Sandbox::new();
    let ca = with_ca(&sb);
    let out = sb.run(
        "cluster-refresh.sh",
        &[
            ("SHIM_CONTAINERS", ONE_FIXTURE_STOPPED),
            ("KUBECLAW_E2E_COORDINATOR_REPLICAS", "2"),
            ("SHIM_NO_STATISTIC", "1"),
            ("KUBECLAW_E2E_ACME_TLS_DIR", &ca),
        ],
    );
    assert!(!out.status.success(), "{}", stdout(&out));
    let err = stderr(&out);
    assert!(!err.contains("does not recreate fixtures"), "{err}");
    assert!(err.contains("REFUSING: KUBECLAW_E2E_COORDINATOR_REPLICAS=2 needs the statistic match"), "{err}");
    let log = sb.log();
    assert!(log.contains("docker start tcp-echo-ext"), "{log}");
    assert!(!log.contains("docker build"), "{log}");
}

#[test]
fn refresh_refuses_a_fixture_that_will_not_start() {
    let sb = Sandbox::new();
    let ca = with_ca(&sb);
    let out = sb.run(
        "cluster-refresh.sh",
        &[("SHIM_CONTAINERS", ONE_FIXTURE_STOPPED), ("SHIM_DOCKER_START_FAIL", "1"), ("KUBECLAW_E2E_ACME_TLS_DIR", &ca)],
    );
    assert!(!out.status.success(), "{}", stdout(&out));
    let err = stderr(&out);
    assert!(err.contains("tcp-echo-ext is not running") && err.contains("docker start failed"), "{err}");
    let log = sb.log();
    assert!(log.contains("docker start tcp-echo-ext"), "{log}");
    assert!(!log.contains("docker build"), "{log}");
}

#[test]
fn refresh_dry_run_plans_the_start_of_a_stopped_fixture() {
    let sb = Sandbox::new();
    let ca = with_ca(&sb);
    let out = sb.run(
        "cluster-refresh.sh",
        &[("KUBECLAW_E2E_DRY_RUN", "1"), ("SHIM_CONTAINERS", ONE_FIXTURE_STOPPED), ("KUBECLAW_E2E_ACME_TLS_DIR", &ca)],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stdout(&out).contains("DRY-RUN would: docker start tcp-echo-ext (stopped host fixture)"), "{}", stdout(&out));
    assert!(!sb.log().contains("docker start"), "{}", sb.log());
}

#[test]
fn refresh_dry_run_checks_then_prints_the_plan_and_never_deletes() {
    for (env, extra) in [
        (vec![("SHIM_CONTAINERS", FIXTURES_RUNNING)], None),
        // a fixture-less shard has no fixtures to check (its CA dir is set below)
        (vec![("KUBECLAW_E2E_HOST_FIXTURES", "0")], None),
        (vec![("SHIM_CONTAINERS", FIXTURES_RUNNING), ("KUBECLAW_E2E_PROFILE", "kc-other"), ("SHIM_PROFILE", "kc-other")], Some("--reset-db")),
    ] {
        let sb = Sandbox::new();
        let ca = with_ca(&sb);
        let mut all: Vec<(&str, &str)> = vec![("KUBECLAW_E2E_DRY_RUN", "1"), ("KUBECLAW_E2E_ACME_TLS_DIR", &ca)];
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
        let profile = all.iter().find(|(k, _)| *k == "KUBECLAW_E2E_PROFILE").map_or("kubeclaw-e2e", |(_, v)| v);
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

// ---------- gate-shards.sh ----------

fn gate_list(rel: &str) -> std::collections::BTreeSet<String> {
    std::fs::read_to_string(e2e_root().join(rel))
        .unwrap()
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(|l| l.split_whitespace().next().unwrap().to_string())
        .collect()
}

fn shards_cmd(sb: &Sandbox, args: &[&str], env: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new("bash");
    cmd.arg(e2e_root().join("gate-shards.sh"))
        .args(args)
        .env_clear()
        .env("PATH", sb.path())
        .env("HOME", &sb.dir)
        .env("TMPDIR", &sb.dir)
        .env("SHIM_LOG", sb.dir.join("shim.log"))
        .env("KUBECLAW_E2E_PROFILE", "kc-a");
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd.output().unwrap()
}

/// `== shard i profile predicted=Ns files=n` headers and the "kind stem" lines under each.
fn parse_shard_plan(text: &str) -> (Vec<(String, u64, Vec<String>)>, u64) {
    let (mut shards, mut makespan) = (Vec::<(String, u64, Vec<String>)>::new(), 0);
    for l in text.lines() {
        if let Some(rest) = l.strip_prefix("== shard ") {
            let f: Vec<&str> = rest.split_whitespace().collect();
            let secs = f[2].trim_start_matches("predicted=").trim_end_matches('s').parse().unwrap();
            shards.push((f[1].to_string(), secs, vec![]));
        } else if let Some(rest) = l.strip_prefix("predicted makespan ") {
            makespan = rest.split('s').next().unwrap().parse().unwrap();
        } else if let Some((_, stem)) = l.split_once(' ') {
            shards.last_mut().expect("a plan line before any shard header").2.push(stem.to_string());
        }
    }
    (shards, makespan)
}

#[test]
fn the_shard_plan_is_lpt_from_shard_one_s_pinned_load_with_the_median_for_unknown_files() {
    let sb = Sandbox::new();
    let baseline = sb.dir.join("baseline.txt");
    std::fs::write(
        &baseline,
        "100 turn 1\n90 capability 1\n80 registry 1\n60 egress 1\n50 user_disable 1\n30 tunnel 1\n5 harness_decisions 1\n",
    )
    .unwrap();
    let stems = ["turn", "capability", "registry", "egress", "user_disable", "tunnel", "harness_decisions", "turn_control"];
    let mut args = vec!["--dry-run", "--tier", "files"];
    args.extend(stems);
    let out = shards_cmd(&sb, &args, &[("GATE_SHARDS_BASELINE", baseline.to_str().unwrap())]);
    assert!(out.status.success(), "{}", stderr(&out));
    // Fixed on shard 1: tunnel (pinned) 30; harness_decisions (no-cluster) adds nothing, gate.sh runs it concurrently.
    // turn_control has no baseline: the median of {5,30,50,60,80,90,100} is 60, and it sorts after egress (60) by name.
    // LPT then: turn->2, capability->3, registry->1, egress->3, turn_control->2, user_disable->1.
    let want = "== shard 1 kc-a predicted=160s files=4\nnocluster harness_decisions\ncluster tunnel\ncluster registry\ncluster user_disable\n\
                == shard 2 kc-a-2 predicted=160s files=2\ncluster turn\ncluster turn_control\n\
                == shard 3 kc-a-3 predicted=150s files=2\ncluster capability\ncluster egress\n\
                predicted makespan 160s (serial 470s)\n";
    assert_eq!(stdout(&out), want);
    // Nothing ran: no cargo, no cluster client.
    assert!(!sb.dir.join("shim.log").exists() || !sb.log().contains("cargo"), "{}", sb.log());

    // --shards and GATE_SHARD_PROFILES
    let mut args2 = vec!["--shards", "2", "--dry-run", "--tier", "files"];
    args2.extend(stems);
    let out = shards_cmd(
        &sb,
        &args2,
        &[("GATE_SHARDS_BASELINE", baseline.to_str().unwrap()), ("GATE_SHARD_PROFILES", "fx sh"), ("KUBECLAW_E2E_PROFILE", "fx")],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    let (shards, makespan) = parse_shard_plan(&stdout(&out));
    assert_eq!(shards.iter().map(|s| s.0.as_str()).collect::<Vec<_>>(), ["fx", "sh"]);
    assert_eq!(makespan, shards.iter().map(|s| s.1).max().unwrap());
    let out = shards_cmd(&sb, &args2, &[("GATE_SHARD_PROFILES", "only-one"), ("KUBECLAW_E2E_PROFILE", "only-one")]);
    assert!(!out.status.success() && stderr(&out).contains("names 1 profiles for --shards 2"), "{}", stderr(&out));
    let out = shards_cmd(&sb, &["--shards", "0", "--dry-run", "--tier", "smoke"], &[]);
    assert!(!out.status.success());
}

#[test]
fn the_shard_plan_selects_with_the_host_fixtures_whatever_the_shell_exported() {
    // An HA run exports KUBECLAW_E2E_HOST_FIXTURES=0 in the controller's shell; a later sharded plan must still pin the fixture files.
    let sb = Sandbox::new();
    let plain = shards_cmd(&sb, &["--dry-run", "--tier", "full"], &[]);
    let exported = shards_cmd(&sb, &["--dry-run", "--tier", "full"], &[("KUBECLAW_E2E_HOST_FIXTURES", "0")]);
    assert!(plain.status.success() && exported.status.success(), "{}{}", stderr(&plain), stderr(&exported));
    assert_eq!(stdout(&exported), stdout(&plain));
    let (shards, _) = parse_shard_plan(&stdout(&exported));
    for stem in gate_list("gate/shard1-only.txt") {
        assert!(shards[0].2.contains(&stem), "{stem} is not on shard 1 with KUBECLAW_E2E_HOST_FIXTURES=0 exported");
    }
}

#[test]
fn every_fixture_file_and_every_no_cluster_file_runs_on_shard_one_and_each_file_exactly_once() {
    let sb = Sandbox::new();
    let out = shards_cmd(&sb, &["--dry-run", "--tier", "full"], &[]);
    assert!(out.status.success(), "{}", stderr(&out));
    let (shards, makespan) = parse_shard_plan(&stdout(&out));
    assert_eq!(shards.len(), 3);
    let (pinned, nc) = (gate_list("gate/shard1-only.txt"), gate_list("gate/no-cluster.txt"));
    let first: std::collections::BTreeSet<_> = shards[0].2.iter().cloned().collect();
    for s in pinned.iter().chain(nc.iter()) {
        assert!(first.contains(s), "{s} must run on shard 1");
    }
    for (p, _, files) in &shards[1..] {
        for f in files {
            assert!(!pinned.contains(f) && !nc.contains(f), "{f} landed on {p}");
        }
    }
    let mut all: Vec<&String> = shards.iter().flat_map(|s| s.2.iter()).collect();
    let n = all.len();
    all.sort();
    all.dedup();
    assert_eq!(all.len(), n, "a file is planned twice");
    // the ha_* files run only on the HA profile (gate.sh), which replaces shard 2 while it runs: the shard plan never has them
    let stems = std::fs::read_dir(e2e_root().join("tests"))
        .unwrap()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "rs"))
        .filter(|e| !e.file_name().to_string_lossy().starts_with("ha_"))
        .count();
    assert_eq!(n, stems, "the full tier plans every test file except the HA-profile ha_* files once");
    // LPT keeps the shards within the longest single file of each other.
    let longest = std::fs::read_to_string(e2e_root().join("gate/baseline-durations.txt"))
        .unwrap()
        .lines()
        .filter_map(|l| l.split_whitespace().next()?.parse::<f64>().ok())
        .fold(0.0, f64::max) as u64;
    let min = shards.iter().map(|s| s.1).min().unwrap();
    assert!(makespan - min <= longest + 1, "{makespan} vs {min} (longest file {longest})");
}

/// On a host kernel without the iptables statistic match (the shimmed kicbase probe says so) the shard plan has no `replica_*`
/// file and names them in gate.sh's "dropped (...)" line; KUBECLAW_E2E_ALLOW_NO_XT_STATISTIC=1 plans them again.
#[test]
fn gate_shards_drops_and_names_the_replica_files_on_a_kernel_without_the_statistic_match() {
    for allow in [false, true] {
        let sb = Sandbox::new();
        let mut env = vec![("SHIM_NO_STATISTIC", "1")];
        if allow {
            env.push(("KUBECLAW_E2E_ALLOW_NO_XT_STATISTIC", "1"));
        }
        let out = shards_cmd(&sb, &["--dry-run", "--tier", "full"], &env);
        assert!(out.status.success(), "{}", stderr(&out));
        let text = stdout(&out);
        let (shards, _) = parse_shard_plan(&text);
        let planned: Vec<&String> = shards.iter().flat_map(|s| s.2.iter()).filter(|s| s.starts_with("replica_")).collect();
        let line = text.lines().find(|l| l.starts_with("dropped (node kernel lacks the iptables statistic match"));
        if allow {
            assert_eq!(planned.len(), 8, "{text}");
            assert!(line.is_none(), "{text}");
            assert!(!sb.log().contains("docker run"), "the override skips the probe: {}", sb.log());
        } else {
            assert!(planned.is_empty(), "{planned:?}");
            let line = line.unwrap_or_else(|| panic!("{text}"));
            assert_eq!(line.matches(" replica_").count(), 8, "{line}");
            assert!(line.contains("KUBECLAW_E2E_ALLOW_NO_XT_STATISTIC=1"), "{line}");
        }
    }
}

/// gate-shards.sh with the HA profile on such a kernel stops before planning, with gate.sh's reason.
#[test]
fn gate_shards_stops_for_the_ha_profile_on_a_kernel_without_the_statistic_match() {
    let sb = Sandbox::new();
    let env = [("SHIM_NO_STATISTIC", "1"), ("KUBECLAW_E2E_COORDINATOR_REPLICAS", "3")];
    let out = shards_cmd(&sb, &["--dry-run", "--tier", "full"], &env);
    assert_eq!(out.status.code(), Some(2), "{}", stdout(&out));
    assert!(stderr(&out).contains("the HA profile (KUBECLAW_E2E_COORDINATOR_REPLICAS=3) cannot be brought up here"), "{}", stderr(&out));
    assert!(!stdout(&out).contains("== shard"), "{}", stdout(&out));
}

/// The pin list must equal what the fixture markers find in the cluster test sources (the same markers as its header).
#[test]
fn the_shard_one_pin_list_matches_the_fixture_markers_in_the_sources() {
    let markers = [
        "range-target-ext", "tcp-echo-ext", "ergo-ext", "acme-https-ext", "192.168.58.", "acme.test", "upstream.example.test",
        "\"range-probe\"", "\"tunnel-echo\"", "\"irc-ergo\"", "external-echo", "rebind-probe", "\"public-probe\"",
        "\"public-open\"", "\"tcp-literal\"", "\"tcp-name\"", "ergo-tls", "acme-tls",
    ];
    let nc = gate_list("gate/no-cluster.txt");
    let mut found = std::collections::BTreeSet::new();
    for e in std::fs::read_dir(e2e_root().join("tests")).unwrap().flatten() {
        let p = e.path();
        if p.extension().is_none_or(|x| x != "rs") {
            continue;
        }
        let stem = p.file_stem().unwrap().to_string_lossy().into_owned();
        let text = std::fs::read_to_string(&p).unwrap();
        if !nc.contains(&stem) && markers.iter().any(|m| text.contains(m)) {
            found.insert(stem);
        }
    }
    assert_eq!(found, gate_list("gate/shard1-only.txt"), "e2e/gate/shard1-only.txt is out of date");
    // The support code is shared by every file: a fixture reference there would pin everything.
    for f in ["support/mod.rs", "support/device.rs"] {
        if let Ok(text) = std::fs::read_to_string(e2e_root().join("tests").join(f)) {
            for m in ["range-target-ext", "tcp-echo-ext", "ergo-ext", "acme-https-ext"] {
                assert!(!text.contains(m), "tests/{f} names the host fixture {m}");
            }
        }
    }
}

const SHARD_CARGO: &str = r#"#!/bin/sh
echo "cargo $* profile=$KUBECLAW_E2E_PROFILE load=$GATE_MAX_LOAD rundir=${KUBECLAW_E2E_RUN_DIR-unset}" >> "$SHIM_LOG"
case "$*" in
  "test --no-run") [ -z "$SHIM_PREBUILD_FAIL" ] || { echo "error: could not compile"; exit 101; }; exit 0 ;;
  *"--example"*) exit 0 ;;
esac
stem=""; prev=""
for a in "$@"; do [ "$prev" = --test ] && stem="$a"; prev="$a"; done
for f in $SHIM_FAIL_STEMS; do
  if [ "$f" = "$stem" ]; then echo "assertion failed"; echo "test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured"; exit 101; fi
done
[ -z "$SHIM_SLOW" ] || sleep "$SHIM_SLOW"
echo "test result: ok. 2 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out"
"#;

const SHARD_CLIENT: &str = r#"#!/bin/sh
echo "kubectl $*" >> "$SHIM_LOG"
case "$*" in *use-context*) echo "UNEXPECTED $*" >> "$SHIM_LOG"; exit 99 ;; esac
exit 0
"#;

fn shard_sandbox() -> Sandbox {
    let sb = Sandbox::new();
    for (name, body) in [("cargo", SHARD_CARGO), ("kubectl", SHARD_CLIENT)] {
        let p = sb.dir.join("bin").join(name);
        std::fs::write(&p, body).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    std::fs::write(sb.dir.join("loadavg"), "1.00 1 1 1\n").unwrap();
    sb
}

fn shard_env<'a>(sb: &'a Sandbox, out: &'a str, extra: &[(&'a str, &'a str)]) -> Vec<(&'a str, String)> {
    let mut v = vec![
        ("GATE_TEST_FAST", "1".to_string()),
        ("GATE_LOADAVG_FILE", sb.dir.join("loadavg").display().to_string()),
        ("GATE_SHARD_PROFILES", "kc-a kc-b".to_string()),
        ("KUBECLAW_E2E_RUN_DIR", sb.dir.join("shared-run").display().to_string()),
        ("OUT", out.to_string()),
    ];
    v.extend(extra.iter().map(|(k, x)| (*k, x.to_string())));
    v
}

fn run_shards(sb: &Sandbox, args: &[&str], env: &[(&str, String)]) -> Output {
    let e: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
    shards_cmd(sb, args, &e)
}

#[test]
fn the_shards_run_in_parallel_on_their_own_profiles_and_their_summaries_merge() {
    let sb = shard_sandbox();
    let out_dir = sb.dir.join("out").display().to_string();
    let files = ["harness_decisions", "turn", "capability", "registry", "tunnel"];
    let mut args = vec!["--shards", "2", "--out", out_dir.as_str(), "--tier", "files"];
    args.extend(files);
    let out = run_shards(&sb, &args, &shard_env(&sb, &out_dir, &[("SHIM_SLOW", "1")]));
    assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
    let so = stdout(&out);
    assert!(so.contains("tests: passed=10 failed=0 ignored=5") && so.contains("files: ok=5 not_ok=0 planned=5"), "{so}");
    assert!(so.contains("shard 1 kc-a: exit=0") && so.contains("shard 2 kc-b: exit=0"), "{so}");
    let log = sb.log();
    assert_eq!(log.matches("cargo test --no-run").count(), 1, "one pre-build: {log}");
    assert!(!log.contains("UNEXPECTED"), "{log}");
    // Each file ran exactly once, on the shard the plan names, with its profile, the raised load limit and no shared run dir.
    let plan = std::fs::read_to_string(sb.dir.join("out/plan.txt")).unwrap();
    for l in plan.lines() {
        let f: Vec<&str> = l.split_whitespace().collect();
        let ran: Vec<&str> = log.lines().filter(|x| x.starts_with(&format!("cargo test --test {} ", f[4]))).collect();
        assert_eq!(ran.len(), 1, "{l}: {log}");
        assert!(ran[0].contains(&format!("profile={} ", f[1])) && ran[0].contains("rundir=unset"), "{}", ran[0]);
        assert!(!ran[0].contains("load=16 "), "{}", ran[0]);
    }
    assert!(plan.lines().any(|l| l.ends_with(" tunnel") && l.starts_with("1 kc-a ")), "{plan}");
    for l in log.lines().filter(|l| l.starts_with("kubectl ")) {
        assert!(l.starts_with("kubectl --context kc-a ") || l.starts_with("kubectl --context kc-b "), "unpinned: {l}");
    }
    let merged = std::fs::read_to_string(sb.dir.join("out/summary.txt")).unwrap();
    assert_eq!(merged.lines().count(), 5, "{merged}");
    assert!(merged.lines().all(|l| l.starts_with("ok ") && (l.ends_with(" shard=kc-a") || l.ends_with(" shard=kc-b"))), "{merged}");
}

#[test]
fn one_failing_shard_fails_the_run_and_resume_reruns_only_what_did_not_pass() {
    let sb = shard_sandbox();
    let out_dir = sb.dir.join("out").display().to_string();
    let mut args = vec!["--shards", "2", "--out", out_dir.as_str(), "--tier", "files"];
    args.extend(["turn", "capability", "registry"]);
    let out = run_shards(&sb, &args, &shard_env(&sb, &out_dir, &[("SHIM_FAIL_STEMS", "registry")]));
    assert!(!out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
    assert!(stdout(&out).contains("NOT_OK: registry(REAL_FAIL)"), "{}", stdout(&out));

    std::fs::write(sb.dir.join("shim.log"), "").unwrap();
    let out = run_shards(&sb, &["--resume", out_dir.as_str()], &shard_env(&sb, &out_dir, &[]));
    assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
    let log = sb.log();
    assert!(log.contains("cargo test --test registry "), "{log}");
    assert!(!log.contains("cargo test --test turn ") && !log.contains("cargo test --test capability "), "{log}");
    assert!(stdout(&out).contains("files: ok=3 not_ok=0 planned=3"), "{}", stdout(&out));
    // --resume takes no other option.
    let out = run_shards(&sb, &["--resume", out_dir.as_str(), "--shards", "2"], &shard_env(&sb, &out_dir, &[]));
    assert!(!out.status.success());
}

#[test]
fn a_failed_pre_build_starts_no_shard() {
    let sb = shard_sandbox();
    let out_dir = sb.dir.join("out").display().to_string();
    let out = run_shards(
        &sb,
        &["--shards", "2", "--out", out_dir.as_str(), "--tier", "files", "turn", "capability"],
        &shard_env(&sb, &out_dir, &[("SHIM_PREBUILD_FAIL", "1")]),
    );
    assert_eq!(out.status.code(), Some(2), "{}", stdout(&out));
    assert!(!sb.log().contains("--test "), "{}", sb.log());
}

#[test]
fn interrupting_the_run_stops_every_shard() {
    let sb = shard_sandbox();
    let out_dir = sb.dir.join("out").display().to_string();
    let env = shard_env(&sb, &out_dir, &[("SHIM_SLOW", "60")]);
    let mut cmd = Command::new("bash");
    cmd.arg(e2e_root().join("gate-shards.sh"))
        .args(["--shards", "2", "--out", out_dir.as_str(), "--tier", "files", "turn", "capability"])
        .env_clear()
        .env("PATH", sb.path())
        .env("HOME", &sb.dir)
        .env("TMPDIR", &sb.dir)
        .env("SHIM_LOG", sb.dir.join("shim.log"))
        .env("KUBECLAW_E2E_PROFILE", "kc-a")
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for (k, v) in &env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().unwrap();
    // Wait until both shards are inside their (slow) test file.
    let deadline = Instant::now() + Duration::from_secs(30);
    while sb.log().matches("cargo test --test ").count() < 2 {
        assert!(Instant::now() < deadline, "the shards never started: {}", sb.log());
        std::thread::sleep(Duration::from_millis(100));
    }
    let sleepers = || -> Vec<u32> {
        std::fs::read_dir("/proc")
            .unwrap()
            .flatten()
            .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok())
            .filter(|pid| {
                std::fs::read(format!("/proc/{pid}/environ"))
                    .map(|env| String::from_utf8_lossy(&env).contains(&format!("SHIM_LOG={}", sb.dir.join("shim.log").display())))
                    .unwrap_or(false)
                    && std::fs::read_to_string(format!("/proc/{pid}/cmdline")).unwrap_or_default().starts_with("sleep")
            })
            .collect()
    };
    assert_eq!(sleepers().len(), 2, "one test per shard is running");
    unsafe { kill(child.id() as i32, 15) };
    let status = child.wait().unwrap();
    assert_eq!(status.code(), Some(143));
    let deadline = Instant::now() + Duration::from_secs(10);
    while !sleepers().is_empty() {
        assert!(Instant::now() < deadline, "a shard's test survived the interrupt: {:?}", sleepers());
        std::thread::sleep(Duration::from_millis(100));
    }
}

extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
}

// ---------- fixture-less shards: subnet, fixtures, per-profile teardown ----------

fn with_ca(sb: &Sandbox) -> String {
    let dir = sb.dir.join("acme-tls");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("ca.pem"), "-----BEGIN CERTIFICATE-----\n").unwrap();
    dir.display().to_string()
}

#[test]
fn a_fixture_less_shard_dry_run_touches_no_host_container_and_needs_the_fixture_ca() {
    let sb = Sandbox::new();
    let ca = with_ca(&sb);
    let shard = [
        ("KUBECLAW_E2E_PROFILE", "kc-s2"),
        ("SHIM_PROFILE", "kc-s2"),
        ("KUBECLAW_E2E_SUBNET", "192.168.60.0/24"),
        ("KUBECLAW_E2E_HOST_FIXTURES", "0"),
        ("KUBECLAW_E2E_DRY_RUN", "1"),
        // the fixture profile's containers exist, on ITS network, without the label: a shard must not even look at them
        ("SHIM_CONTAINERS", "range-target-ext= tcp-echo-ext= ergo-ext= acme-https-ext="),
        ("SHIM_CONTAINER_NET", "kubeclaw-e2e"),
        ("SHIM_NETWORKS", "kubeclaw-e2e=192.168.58.0/24 kubeclaw-local=192.168.59.0/24 kc-s2=192.168.60.0/24"),
    ];
    let mut env = shard.to_vec();
    env.push(("KUBECLAW_E2E_ACME_TLS_DIR", &ca));
    let out = sb.run("cluster-up.sh", &env);
    assert!(out.status.success(), "{}", stderr(&out));
    let so = stdout(&out);
    assert!(so.contains("DRY-RUN would: minikube delete -p kc-s2") && so.contains("no host container would be touched"), "{so}");
    assert!(!so.contains("docker rm"), "{so}");
    let log = sb.log();
    assert!(!log.contains("docker rm") && !log.contains("docker inspect"), "{log}");

    // Without the fixture profile's CA it refuses before anything.
    let sb = Sandbox::new();
    let mut env = shard.to_vec();
    let missing = sb.dir.join("nope").display().to_string();
    env.push(("KUBECLAW_E2E_ACME_TLS_DIR", &missing));
    let out = sb.run("cluster-up.sh", &env);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("ca.pem") && stderr(&out).contains("missing"), "{}", stderr(&out));
    assert!(!sb.log().contains("profile list"), "{}", sb.log());
}

#[test]
fn a_taken_or_overlapping_subnet_and_fixtures_off_the_fixture_subnet_are_refused() {
    let cases: [(&str, &str, &str, &str); 4] = [
        // (subnet, fixtures, networks, expected stderr)
        ("192.168.58.0/24", "0", "kubeclaw-e2e=192.168.58.0/24", "overlaps docker network 'kubeclaw-e2e'"),
        ("192.168.60.0/24", "0", "wide=192.168.0.0/16", "overlaps docker network 'wide' (192.168.0.0/16)"),
        ("192.168.60.0/24", "1", "", "must be fixture-less"),
        ("192.168.60.0/16", "0", "", "is not an IPv4 a.b.c.0/24"),
    ];
    for (subnet, fixtures, nets, want) in cases {
        let sb = Sandbox::new();
        let ca = with_ca(&sb);
        let out = sb.run(
            "cluster-up.sh",
            &[
                ("KUBECLAW_E2E_PROFILE", "kc-s2"),
                ("SHIM_PROFILE", "kc-s2"),
                ("KUBECLAW_E2E_SUBNET", subnet),
                ("KUBECLAW_E2E_HOST_FIXTURES", fixtures),
                ("KUBECLAW_E2E_ACME_TLS_DIR", &ca),
                ("SHIM_NETWORKS", nets),
                ("KUBECLAW_E2E_DRY_RUN", "1"),
            ],
        );
        assert!(!out.status.success(), "{subnet} {fixtures} {nets}: {}", stdout(&out));
        assert!(stderr(&out).contains(want), "{subnet}: {}", stderr(&out));
        assert!(!stdout(&out).contains("DRY-RUN would"), "refused before planning: {}", stdout(&out));
    }
    // The profile's own network (deleted by the recreate) does not count as taken.
    let sb = Sandbox::new();
    let out = sb.run("cluster-up.sh", &[("KUBECLAW_E2E_DRY_RUN", "1"), ("SHIM_NETWORKS", "kubeclaw-e2e=192.168.58.0/24")]);
    assert!(out.status.success(), "{}", stderr(&out));
}

#[test]
fn tearing_down_a_shard_never_removes_the_fixture_profile_s_containers() {
    let sb = Sandbox::new();
    let out = sb.run(
        "cluster-down.sh",
        &[
            ("KUBECLAW_E2E_PROFILE", "kc-s2"),
            ("SHIM_PROFILE", "kc-s2"),
            ("SHIM_CONTAINERS", "range-target-ext=1 tcp-echo-ext=1 ergo-ext=1 acme-https-ext=1"),
            ("SHIM_CONTAINER_NET", "kubeclaw-e2e"),
        ],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    let log = sb.log();
    assert!(!log.contains("docker rm"), "{log}");
    assert!(log.contains("minikube delete -p kc-s2"), "{log}");
    // ...while the fixture profile's own teardown does remove them, and an unlabelled one on another network is no obstacle.
    let sb = Sandbox::new();
    let out = sb.run("cluster-down.sh", &[("SHIM_CONTAINERS", "range-target-ext=1 ergo-ext=1")]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(sb.log().contains("docker rm -f range-target-ext") && sb.log().contains("docker rm -f ergo-ext"), "{}", sb.log());
    let sb = Sandbox::new();
    let out = sb.run(
        "cluster-down.sh",
        &[("KUBECLAW_E2E_PROFILE", "kc-s2"), ("SHIM_PROFILE", "kc-s2"), ("SHIM_CONTAINERS", "ergo-ext="), ("SHIM_CONTAINER_NET", "kubeclaw-e2e")],
    );
    assert!(out.status.success(), "{}", stderr(&out));
}

#[test]
fn a_shard_s_overlay_names_its_own_subnet_and_the_fixture_profile_s_is_unchanged() {
    let sb = Sandbox::new();
    let out = lib_bash(&sb, "KUBECLAW_E2E_SUBNET=192.168.60.0/24; source \"$1/harness-lib.sh\"; harness_apply_overlay >/dev/null");
    assert!(out.status.success(), "{}", stderr(&out));
    // lib_bash sources with the default subnet first; re-sourcing applies the shard subnet. Render: kustomize | sed | apply -f -.
    let applied = std::fs::read_to_string(sb.dir.join("applied.yaml")).unwrap();
    assert_eq!(applied, "cidr: 192.168.60.0/24\nhost: 192.168.60.13\nother: 10.96.0.1\n");
    let log = sb.log();
    assert!(!log.contains("apply -k"), "{log}");
    for l in log.lines().filter(|l| l.starts_with("kubectl")) {
        assert!(l.starts_with("kubectl --context kubeclaw-e2e "), "unpinned: {l}");
    }
    // The fixture profile applies the kustomization unchanged.
    let sb = Sandbox::new();
    let out = lib_bash(&sb, "harness_apply_overlay >/dev/null");
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(sb.log().matches("apply -k").count(), 2, "{}", sb.log());
    assert!(!sb.log().contains("kustomize"), "{}", sb.log());
    // A single-replica apply clears the test hooks and the 2-replica test's leftover env (an idempotent unset) after the last apply.
    let hooks = "KUBECLAW_UNSTABLE_TEST_HOOKS- KUBECLAW_UNSTABLE_BINARY_VERSION-";
    let unset = format!(
        "kubectl --context kubeclaw-e2e set env -n kubeclaw-e2e deployment/coordinator {hooks} KUBECLAW_COORDINATOR_MODE- KUBECLAW_COORDINATOR_DRAIN_SECONDS-"
    );
    let log = sb.log();
    assert_eq!(log.matches(&unset).count(), 1, "{log}");
    assert_eq!(log.matches("set env").count(), 1, "{log}");
    assert!(log.rfind("apply -k").unwrap() < log.find(&unset).unwrap(), "{log}");
    // The 2- and 3-replica overlays set mode and drain themselves: only the test hooks are unset there.
    for n in ["2", "3"] {
        let sb2 = Sandbox::new();
        let out = lib_bash(&sb2, &format!("KUBECLAW_E2E_COORDINATOR_REPLICAS={n}; source \"$1/harness-lib.sh\"; harness_apply_overlay >/dev/null"));
        assert!(out.status.success(), "{}", stderr(&out));
        let want = format!("kubectl --context kubeclaw-e2e set env -n kubeclaw-e2e deployment/coordinator {hooks}\n");
        assert_eq!(sb2.log().matches("set env").count(), 1, "{}", sb2.log());
        assert!(sb2.log().contains(&want), "{n}: {}", sb2.log());
    }

    // The rewrite on the real manifests leaves no fixture-subnet address behind and changes nothing else.
    let mut text = String::new();
    for e in std::fs::read_dir(e2e_root().join("manifests")).unwrap().flatten() {
        text.push_str(&std::fs::read_to_string(e.path()).unwrap());
    }
    let n58 = text.matches("192.168.58.").count();
    assert!(n58 > 20, "{n58}");
    let mut child = Command::new("bash")
        .args(["-c", "KUBECLAW_E2E_SUBNET=192.168.61.0/24; source \"$1/harness-lib.sh\"; harness_render_rewrite", "_"])
        .arg(e2e_root())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    use std::io::Write;
    child.stdin.take().unwrap().write_all(text.as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    let rewritten = stdout(&out);
    assert_eq!(rewritten.matches("192.168.58.").count(), 0);
    assert_eq!(rewritten.matches("192.168.61.").count(), n58);
    assert_eq!(rewritten.replace("192.168.61.", "192.168.58."), text);
}

#[test]
fn shards_up_plans_each_secondary_shard_fixture_less_on_its_own_subnet_and_never_the_fixture_profile() {
    for mode in [vec!["--serial"], vec![], vec!["--down", "--serial"]] {
        let sb = Sandbox::new();
        let ca = with_ca(&sb);
        let mut args = vec!["--shards", "3"];
        args.extend(mode.iter().copied());
        let out = sb.run_args(
            "shards-up.sh",
            &args,
            &[
                ("KUBECLAW_E2E_PROFILE", "kc-a"),
                ("SHIM_PROFILE", ""),
                ("KUBECLAW_E2E_ACME_TLS_DIR", &ca),
                ("KUBECLAW_E2E_DRY_RUN", "1"),
                ("SHIM_NETWORKS", "kc-a=192.168.58.0/24 kubeclaw-local=192.168.59.0/24"),
            ],
        );
        assert!(out.status.success(), "{mode:?}: {}\n{}", stdout(&out), stderr(&out));
        let so = stdout(&out);
        for (p, net) in [("kc-a-2", "192.168.60.0/24"), ("kc-a-3", "192.168.61.0/24")] {
            assert!(so.contains(&format!("profile {p} on {net}")), "{mode:?}: {so}");
            assert!(so.contains(&format!("DRY-RUN would: minikube delete -p {p}")), "{mode:?}: {so}");
        }
        assert!(!so.contains("minikube delete -p kc-a\n") && !so.contains("docker rm"), "{mode:?}: {so}");
        let log = sb.log();
        assert!(!log.contains("docker build") && !log.contains("minikube start"), "{mode:?}: {log}");
        for l in log.lines().filter(|l| l.starts_with("kubectl")) {
            assert!(!l.starts_with("kubectl --context kc-a "), "{mode:?}: touched the fixture profile: {l}");
        }
    }
}

// ---------- cilium-kernel-compat.sh: the iptables statistic match ----------

/// A node kernel without xt_statistic breaks kube-proxy's iptables-mode load balancing over two or more ready endpoints. One
/// coordinator replica gets a warning and the CT probe as before; 2 and 3 replicas are refused before anything else runs, unless
/// KUBECLAW_E2E_ALLOW_NO_XT_STATISTIC=1.
#[test]
fn a_kernel_without_the_statistic_match_warns_for_one_replica_and_refuses_several() {
    let sb = Sandbox::new();
    let out = sb.run("cilium-kernel-compat.sh", &[("SHIM_NO_STATISTIC", "1")]);
    assert!(out.status.success(), "{}", stderr(&out));
    let err = stderr(&out);
    for want in [
        "CONFIG_NETFILTER_XT_MATCH_STATISTIC",
        "two or more ready endpoints",
        "Extension statistic revision 0 not supported",
        "CONFIG_NFT_NUMGEN",
    ] {
        assert!(err.contains(want), "{want}: {err}");
    }
    assert!(!err.contains("REFUSING"), "{err}");
    let log = sb.log();
    assert!(log.contains("-m statistic") && log.contains("-j CT --notrack"), "{log}");
    assert!(stdout(&out).contains("has the iptables CT target; nothing to do"), "{}", stdout(&out));

    for n in ["2", "3"] {
        let sb = Sandbox::new();
        let out = sb.run("cilium-kernel-compat.sh", &[("SHIM_NO_STATISTIC", "1"), ("KUBECLAW_E2E_COORDINATOR_REPLICAS", n)]);
        assert!(!out.status.success(), "{n}: {}", stdout(&out));
        let err = stderr(&out);
        assert!(err.contains(&format!("REFUSING: KUBECLAW_E2E_COORDINATOR_REPLICAS={n} needs the statistic match")), "{err}");
        assert!(err.contains("KUBECLAW_E2E_ALLOW_NO_XT_STATISTIC=1"), "{err}");
        let log = sb.log();
        assert!(!log.contains("-j CT --notrack") && !log.contains("kubectl"), "refused before the CT probe: {log}");

        let sb = Sandbox::new();
        let out = sb.run(
            "cilium-kernel-compat.sh",
            &[("SHIM_NO_STATISTIC", "1"), ("KUBECLAW_E2E_COORDINATOR_REPLICAS", n), ("KUBECLAW_E2E_ALLOW_NO_XT_STATISTIC", "1")],
        );
        assert!(out.status.success(), "{n}: {}", stderr(&out));
        assert!(stderr(&out).contains(&format!("continuing with {n} coordinator replicas")), "{}", stderr(&out));
        assert!(sb.log().contains("-j CT --notrack"), "{}", sb.log());
    }
}

#[test]
fn a_kernel_with_the_statistic_match_is_quiet_and_check_statistic_skips_the_ct_probe() {
    let sb = Sandbox::new();
    let out = sb.run_args("cilium-kernel-compat.sh", &["--check-statistic"], &[("KUBECLAW_E2E_COORDINATOR_REPLICAS", "3")]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(!stderr(&out).contains("WARNING"), "{}", stderr(&out));
    assert!(stdout(&out).contains("has the iptables statistic match"), "{}", stdout(&out));
    let log = sb.log();
    assert!(log.contains("-m statistic") && !log.contains("-j CT --notrack"), "{log}");

    let sb = Sandbox::new();
    let out = sb.run_args("cilium-kernel-compat.sh", &["--bogus"], &[]);
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
    assert!(!sb.log().contains("minikube"), "{}", sb.log());
}

/// A probe that cannot answer (ssh fails, or iptables refuses even the control rule) is not blamed on the kernel: it says
/// "could not probe", exits 3 for several replicas (same override) and only warns for one.
#[test]
fn a_probe_that_cannot_answer_says_so_and_still_refuses_several_replicas() {
    let sb = Sandbox::new();
    let out = sb.run_args("cilium-kernel-compat.sh", &["--check-statistic"], &[("SHIM_PROBE_FAIL", "1"), ("KUBECLAW_E2E_COORDINATOR_REPLICAS", "2")]);
    assert_eq!(out.status.code(), Some(3), "{}", stderr(&out));
    let err = stderr(&out);
    assert!(err.contains("could not probe the node kernel") && err.contains("KUBECLAW_E2E_ALLOW_NO_XT_STATISTIC=1"), "{err}");
    assert!(!err.contains("has no iptables statistic match"), "an unanswered probe must not blame the kernel: {err}");
    let out = sb.run_args(
        "cilium-kernel-compat.sh",
        &["--check-statistic"],
        &[("SHIM_PROBE_FAIL", "1"), ("KUBECLAW_E2E_COORDINATOR_REPLICAS", "2"), ("KUBECLAW_E2E_ALLOW_NO_XT_STATISTIC", "1")],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    let out = sb.run_args("cilium-kernel-compat.sh", &["--check-statistic"], &[("SHIM_PROBE_FAIL", "1")]);
    assert!(out.status.success() && stderr(&out).contains("could not probe"), "{}", stderr(&out));
}

/// cluster-up.sh asks the host kernel (a throwaway `--network none` kicbase container) before it deletes anything, so a 2/3-replica
/// bring-up on a kernel without the match is refused with the old profile intact, dry run included. No kicbase image cached: the
/// early probe is skipped and the node probe after start decides. One replica never runs the early probe.
#[test]
fn cluster_up_refuses_several_replicas_before_deleting_the_profile() {
    for dry in [false, true] {
        let sb = Sandbox::new();
        let mut env = vec![("SHIM_NO_STATISTIC", "1"), ("KUBECLAW_E2E_COORDINATOR_REPLICAS", "2")];
        if dry {
            env.push(("KUBECLAW_E2E_DRY_RUN", "1"));
        }
        let out = sb.run("cluster-up.sh", &env);
        assert_eq!(out.status.code(), Some(1), "dry={dry}: {}", stderr(&out));
        assert!(stderr(&out).contains("REFUSING: KUBECLAW_E2E_COORDINATOR_REPLICAS=2 needs the statistic match"), "{}", stderr(&out));
        let log = sb.log();
        assert!(log.contains("docker run --rm --privileged --network none"), "{log}");
        for forbidden in ["minikube delete", "minikube start", "ssh", "docker rm", "DRY-RUN"] {
            assert!(!log.contains(forbidden) && !stdout(&out).contains(forbidden), "{forbidden}: {log}");
        }
    }
    // the probe could not answer: refused with exit 3, nothing deleted
    let sb = Sandbox::new();
    let out = sb.run("cluster-up.sh", &[("SHIM_PROBE_FAIL", "1"), ("KUBECLAW_E2E_COORDINATOR_REPLICAS", "2")]);
    assert_eq!(out.status.code(), Some(3), "{}", stderr(&out));
    assert!(!sb.log().contains("minikube delete"), "{}", sb.log());
    // match present, the override, or no cached kicbase image: the dry run goes on to its plan
    for env in [
        vec![],
        vec![("SHIM_NO_STATISTIC", "1"), ("KUBECLAW_E2E_ALLOW_NO_XT_STATISTIC", "1")],
        vec![("SHIM_NO_STATISTIC", "1"), ("SHIM_NO_KICBASE", "1")],
    ] {
        let sb = Sandbox::new();
        let mut all = vec![("KUBECLAW_E2E_DRY_RUN", "1"), ("KUBECLAW_E2E_COORDINATOR_REPLICAS", "2")];
        all.extend(env.iter().copied());
        let out = sb.run("cluster-up.sh", &all);
        assert!(out.status.success(), "{env:?}: {}", stderr(&out));
        assert!(stdout(&out).contains("DRY-RUN would: minikube delete -p kubeclaw-e2e"), "{env:?}: {}", stdout(&out));
        assert_eq!(sb.log().contains("docker run"), env.iter().all(|(k, _)| *k != "SHIM_NO_KICBASE"), "{}", sb.log());
    }
    let sb = Sandbox::new();
    let out = sb.run("cluster-up.sh", &[("KUBECLAW_E2E_DRY_RUN", "1"), ("SHIM_NO_STATISTIC", "1")]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(!sb.log().contains("docker images") && !sb.log().contains("docker run"), "{}", sb.log());
}

/// cluster-refresh.sh can switch a running profile to 2 or 3 replicas, so it runs the same check first (dry run included: the
/// probe only adds and removes a scratch chain on the node) and never for one replica.
#[test]
fn refresh_to_several_replicas_checks_the_statistic_match_first() {
    for (replicas, missing, refused) in [("3", true, true), ("3", false, false), ("1", true, false)] {
        let sb = Sandbox::new();
        let ca = with_ca(&sb);
        let mut env: Vec<(&str, &str)> = vec![
            ("KUBECLAW_E2E_DRY_RUN", "1"),
            ("KUBECLAW_E2E_ACME_TLS_DIR", &ca),
            ("KUBECLAW_E2E_HOST_FIXTURES", "0"),
            ("KUBECLAW_E2E_COORDINATOR_REPLICAS", replicas),
        ];
        if missing {
            env.push(("SHIM_NO_STATISTIC", "1"));
        }
        let out = sb.run("cluster-refresh.sh", &env);
        assert_eq!(!out.status.success(), refused, "{replicas} {missing}: {}", stderr(&out));
        assert_eq!(stderr(&out).contains("REFUSING: KUBECLAW_E2E_COORDINATOR_REPLICAS=3"), refused, "{}", stderr(&out));
        assert_eq!(stdout(&out).contains("DRY-RUN would: build the e2e images"), !refused, "{}", stdout(&out));
        assert_eq!(sb.log().contains("-m statistic"), replicas != "1", "{}", sb.log());
    }
}

// ---------- cluster-refresh.sh against a stateful fake cluster (no dry run) ----------

/// kubectl/minikube/docker shims that keep a tiny cluster in files under $RS: the refresh-state ConfigMap, the Deployment
/// table, per-Deployment pod image IDs, ConfigMap/Secret resourceVersions before and after the overlay apply, and the
/// node's image IDs and fingerprints. Everything a refresh does is logged to $SHIM_LOG.
const REFRESH_SHIM: &str = r#"#!/bin/bash
name="$(basename "$0")"
echo "$name $*" >> "$SHIM_LOG"
case "$name" in
  minikube)
    case "$*" in
      "profile list"*) echo "{\"valid\":[{\"Name\":\"$RS_PROFILE\"}]}" ;;
      *docker-env) echo "export DOCKER_HOST=tcp://node:2376" ;;
      *) echo "UNEXPECTED $name $*" >> "$SHIM_LOG"; exit 99 ;;
    esac ;;
  docker)
    [ -n "$DOCKER_HOST" ] && side=node || side=host
    case "$1 $2" in
      "buildx version"|"build "*|"save "*|"load"*|"tag "*|"push "*|"pull "*) cat >/dev/null 2>&1 <&- ; exit 0 ;;
      "network inspect") exit 1 ;;
      "image inspect")
        for last; do :; done
        case "$*" in
          *"{{.Id}}"*) v="$(grep -m1 "^$side $last " "$RS/ids" | cut -d' ' -f3)"; [ -n "$v" ] && echo "$v" || echo "sha256:same-$last" ;;
          *Created*) v="$(grep -m1 "^$side $last " "$RS/fp" | cut -d' ' -f3)"; echo "${v:-fp-$last}" ;;
          *) exit 0 ;;
        esac ;;
      *) echo "UNEXPECTED $name $*" >> "$SHIM_LOG"; exit 99 ;;
    esac ;;
  kubectl)
    shift 2   # --context P
    a="$*"
    case "$a" in
      "get --raw=/readyz"|"get namespace "*) ;;
      "get namespaces -o name") echo namespace/kubeclaw-e2e ;;
      *"get configmap kubeclaw-e2e-refresh-state --ignore-not-found -o name") [ -f "$RS/state" ] && echo configmap/kubeclaw-e2e-refresh-state ;;
      *"get configmap kubeclaw-e2e-refresh-state -o go-template"*) cat "$RS/state" ;;
      *"create configmap kubeclaw-e2e-refresh-state "*)
        for x in "$@"; do case "$x" in --from-literal=*) y="${x#--from-literal=}"; printf '%s\t%s\n' "${y%%=*}" "${y#*=}" ;; esac; done ;;
      "apply -f -") body="$(cat)"; [ "${body%%$'\n'*}" = "export-bucket-secret-marker" ] || printf '%s\n' "$body" > "$RS/state" ;;
      *"get deployments -o go-template"*) cat "$RS/deploys" ;;
      *"get configmaps,secrets -o go-template"*) if [ -f "$RS/applied" ]; then cat "$RS/versions.post"; else cat "$RS/versions.pre"; fi ;;
      *"get svc registry"*) printf 10.96.0.9 ;;
      "apply -k "*) touch "$RS/applied"; [[ "$a" == *secret-namespaces* ]] || cat "$RS/applyout" ;;
      *"get ds kubeclaw-flow-reader "*) echo daemonset.apps/kubeclaw-flow-reader ;;
      *"get pods -l "*) sel="${a#*-l }"; sel="${sel%% *}"; cat "$RS/pods.${sel#app=}" 2>/dev/null ;;
      *"get deployment coordinator "*) cat "$RS/coordinator.mode" 2>/dev/null ;;
      "set env "*) ;;
      *"rollout restart "*) [ -z "$RS_RESTART_FAIL" ] || exit 1; echo "$a" >> "$RS/restarted" ;;
      *"rollout status "*) echo "$a" >> "$RS/waited" ;;
      *"get secret broker-signing-key"*|*"create token"*) ;;
      # The Garage export bucket (harness_garage_up): $RS/garage-bucket exists once the bucket does; $RS/garage-keys lists the key
      # ids Garage knows; $RS/secret.<key> holds the export Secret's values.
      *"get secret export-bucket-credentials "*)
        k="${a#*index .data \"}"; k="${k%%\"*}"; [ -f "$RS/secret.$k" ] && base64 -w0 < "$RS/secret.$k" ;;
      *"create secret generic export-bucket-credentials "*)
        for x in "$@"; do case "$x" in --from-literal=*) y="${x#--from-literal=}"; printf '%s' "${y#*=}" > "$RS/secret.${y%%=*}" ;; esac; done
        echo "export-bucket-secret-marker" ;;
      *"exec deploy/kubeclaw-garage "*)
        g="${a#*/garage }"
        case "$g" in
          status) ;;
          "bucket info "*) [ -f "$RS/garage-bucket" ] || exit 1 ;;
          "bucket create "*) touch "$RS/garage-bucket" ;;
          "key info "*) grep -qx -- "${g#key info }" "$RS/garage-keys" 2>/dev/null || exit 1 ;;
          "key create "*) n=$(( $(wc -l < "$RS/garage-keys" 2>/dev/null || echo 0) + 1 )); echo "GKfake$n" >> "$RS/garage-keys"
            printf '==== ACCESS KEY INFORMATION ====\nKey ID:              GKfake%s\nKey name:            x\nSecret key:          s3cret%s\n' "$n" "$n" ;;
          "key import "*) set -- $g; echo "${@: -2:1}" >> "$RS/garage-keys" ;;
          "bucket allow "*) echo "$g" >> "$RS/garage-grants" ;;
          *) echo "UNEXPECTED garage $g" >> "$SHIM_LOG"; exit 99 ;;
        esac ;;
      *" exec "*) case "$a" in *"auth list"*) echo '"kubernetes/"' ;; *"read -field"*) echo broker ;; esac ;;
      *) echo "UNEXPECTED kubectl $a" >> "$SHIM_LOG"; exit 99 ;;
    esac ;;
esac
exit 0
"#;

struct FakeCluster {
    sb: Sandbox,
}

impl FakeCluster {
    fn new() -> FakeCluster {
        let sb = Sandbox::new();
        for n in ["minikube", "docker", "kubectl"] {
            let p = sb.dir.join("bin").join(n);
            std::fs::write(&p, REFRESH_SHIM).unwrap();
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let fc = FakeCluster { sb };
        // broker runs the current image; capability-echo an older one; dex/conduit/postgres read overlay ConfigMaps.
        fc.put(
            "deploys",
            "broker|configmap/broker-catalog secret/broker-signing-key |broker=kubeclaw-broker:e2e |app=broker,\n\
             capability-echo||capability-echo=capability-echo:e2e |app=capability-echo,\n\
             dex|configmap/dex-config |dex=dexidp/dex:v2.41.1 |app=dex,\n\
             conduit|configmap/conduit-config |conduit=matrixconduit/matrix-conduit:v0.10.13@sha256:b0 |app=conduit,\n\
             postgres|configmap/pg-conf secret/postgres-credentials |postgres=postgres:16 |app=postgres,\n",
        );
        fc.put("ids", "node kubeclaw-broker:e2e sha256:bbbb\nnode capability-echo:e2e sha256:cccc\n");
        fc.put("pods.broker", "pod broker=docker://sha256:bbbb\n");
        fc.put("pods.capability-echo", "pod capability-echo=docker://sha256:0ld0\n");
        fc.put("fp", "");
        fc
    }
    fn put(&self, f: &str, text: &str) {
        std::fs::write(self.sb.dir.join(f), text).unwrap();
    }
    fn get(&self, f: &str) -> String {
        std::fs::read_to_string(self.sb.dir.join(f)).unwrap_or_default()
    }
    fn refresh(&self, extra: &[(&str, &str)]) -> Output {
        let _ = std::fs::remove_file(self.sb.dir.join("applied"));
        let _ = std::fs::remove_file(self.sb.dir.join("restarted"));
        let rs = self.sb.dir.display().to_string();
        let mut env = vec![
            ("RS", rs.as_str()),
            ("RS_PROFILE", "kc-r"),
            ("KUBECLAW_E2E_PROFILE", "kc-r"),
            ("KUBECLAW_E2E_HOST_FIXTURES", "0"),
            ("KUBECLAW_E2E_ACME_TLS_DIR", rs.as_str()),
        ];
        env.extend(extra.iter().copied());
        std::fs::write(self.sb.dir.join("ca.pem"), "x").unwrap();
        self.sb.run("cluster-refresh.sh", &env)
    }
    fn rolled(&self) -> String {
        self.get("restarted")
    }
}

#[test]
fn refresh_rolls_stale_images_and_changed_overlay_config_and_never_postgres() {
    let fc = FakeCluster::new();
    fc.put(
        "versions.pre",
        "configmap/broker-catalog=1\nconfigmap/dex-config=1\nconfigmap/conduit-config=1\nconfigmap/pg-conf=1\nsecret/broker-signing-key=1\n",
    );
    fc.put(
        "versions.post",
        "configmap/broker-catalog=1\nconfigmap/dex-config=2\nconfigmap/conduit-config=1\nconfigmap/pg-conf=2\nsecret/broker-signing-key=5\n",
    );
    fc.put(
        "applyout",
        "configmap/broker-catalog unchanged\nconfigmap/dex-config configured\nconfigmap/conduit-config unchanged\nconfigmap/pg-conf configured\n",
    );
    let out = fc.refresh(&[]);
    assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
    let rolled = fc.rolled();
    assert!(rolled.contains("deployment/dex") && rolled.contains("deployment/capability-echo"), "{rolled}");
    // broker: current image, and broker-signing-key is not an overlay object; conduit: unchanged; postgres: never.
    for d in ["deployment/broker", "deployment/conduit", "deployment/postgres"] {
        assert!(!rolled.contains(d), "{d}: {rolled}");
    }
    assert!(stderr(&out).contains("postgres would roll (config)"), "{}", stderr(&out));
    // The record advanced for what rolled.
    let state = fc.get("state");
    assert!(state.contains("dex\tconfigmap/dex-config=2"), "{state}");
    assert!(!fc.sb.log().contains("UNEXPECTED"), "{}", fc.sb.log());
    // Only differing images are streamed: every fingerprint matches here.
    assert!(stdout(&out).contains("== 0 of "), "{}", stdout(&out));
}

#[test]
fn refresh_restarts_the_flow_reader_only_when_its_image_changed() {
    for (pod_id, restarted) in [("docker://sha256:same-kubeclaw-flow-reader:e2e", false), ("docker://sha256:old", true)] {
        let fc = FakeCluster::new();
        fc.put("versions.pre", "configmap/broker-catalog=1\n");
        fc.put("versions.post", "configmap/broker-catalog=1\n");
        fc.put("applyout", "configmap/broker-catalog unchanged\n");
        fc.put("pods.kubeclaw-flow-reader", &format!("{pod_id}\n"));
        let out = fc.refresh(&[]);
        assert!(out.status.success(), "{pod_id}: {}\n{}", stdout(&out), stderr(&out));
        let log = fc.sb.log();
        assert!(!log.contains("UNEXPECTED"), "{log}");
        assert_eq!(log.contains("rollout restart ds/kubeclaw-flow-reader"), restarted, "{pod_id}\n{log}");
        // Either way the refresh waits for the reader, after the restart.
        assert!(log.contains("rollout status ds/kubeclaw-flow-reader"), "{log}");
        let applied = log.find("apply -k").unwrap();
        assert!(log.contains("with-hubble/manifests") && applied < log.find("rollout status ds/kubeclaw-flow-reader").unwrap(), "{log}");
    }
}

#[test]
fn refresh_rolls_but_does_not_wait_for_a_deployment_whose_secret_the_tests_have_not_created() {
    // A cluster no gate has run on lacks test-created Secrets (channel-device-credentials): its new pods cannot mount
    // them, so waiting would only time out (seen on a real cluster). It is still rolled; the stale echo is waited for.
    let fc = FakeCluster::new();
    fc.put(
        "deploys",
        "capability-echo||capability-echo=capability-echo:e2e |app=capability-echo,\n\
         channel-device|secret/channel-device-credentials |channel-device=kubeclaw-channel-device:e2e |app=channel-device,\n",
    );
    fc.put("ids", "node capability-echo:e2e sha256:cccc\nnode kubeclaw-channel-device:e2e sha256:dddd\n");
    fc.put("pods.channel-device", "pod\n");
    fc.put("versions.pre", "configmap/broker-catalog=1\n");
    fc.put("versions.post", "configmap/broker-catalog=1\n");
    fc.put("applyout", "configmap/broker-catalog unchanged\n");
    let out = fc.refresh(&[]);
    assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
    let rolled = fc.rolled();
    assert!(rolled.contains("deployment/channel-device") && rolled.contains("deployment/capability-echo"), "{rolled}");
    let waited = fc.get("waited");
    assert!(waited.contains("deployment/capability-echo"), "positive control: {waited}");
    assert!(!waited.contains("deployment/channel-device"), "{waited}");
    assert!(stdout(&out).contains("secret/channel-device-credentials"), "{}", stdout(&out));
}

#[test]
fn a_refresh_that_failed_after_its_apply_still_rolls_on_the_next_run() {
    let fc = FakeCluster::new();
    let v1 = "configmap/broker-catalog=1\nconfigmap/dex-config=1\nconfigmap/conduit-config=1\nconfigmap/pg-conf=1\n";
    let v2 = "configmap/broker-catalog=1\nconfigmap/dex-config=1\nconfigmap/conduit-config=2\nconfigmap/pg-conf=1\n";
    fc.put("versions.pre", v1);
    fc.put("versions.post", v2);
    fc.put("applyout", "configmap/broker-catalog unchanged\nconfigmap/dex-config unchanged\nconfigmap/conduit-config configured\nconfigmap/pg-conf unchanged\n");
    let out = fc.refresh(&[("RS_RESTART_FAIL", "1")]);
    assert!(!out.status.success(), "{}", stdout(&out));
    // Second run: the apply now reports nothing changed and the image load already happened, but the pods are still stale.
    fc.put("versions.pre", v2);
    fc.put("applyout", "configmap/broker-catalog unchanged\nconfigmap/dex-config unchanged\nconfigmap/conduit-config unchanged\nconfigmap/pg-conf unchanged\n");
    let out = fc.refresh(&[]);
    assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
    let rolled = fc.rolled();
    assert!(rolled.contains("deployment/conduit"), "the config change survives the failed run: {rolled}");
    assert!(rolled.contains("deployment/capability-echo"), "the image change survives the failed run: {rolled}");
    assert!(stderr(&out).contains("WARNING: rolling conduit"), "{}", stderr(&out));
    // Third run: everything current (the pod now runs the node image), nothing rolls.
    fc.put("pods.capability-echo", "pod capability-echo=docker://sha256:cccc\n");
    let out = fc.refresh(&[]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(fc.rolled(), "", "{}", stdout(&out));
}

#[test]
fn refresh_bootstraps_the_export_bucket_and_keeps_its_key_across_a_garage_restart() {
    let fc = FakeCluster::new();
    fc.put("versions.pre", "");
    fc.put("versions.post", "");
    fc.put("applyout", "");
    fc.put("coordinator.mode", "deployment.apps/coordinator|");
    // First refresh: no bucket, no key, no Secret. All three are made, the grant is read and write only, and the coordinator
    // (which may have read an older Secret) rolls.
    let out = fc.refresh(&[]);
    assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
    assert!(fc.sb.dir.join("garage-bucket").exists(), "{}", fc.sb.log());
    assert_eq!(fc.get("secret.access-key-id"), "GKfake1");
    assert_eq!(fc.get("secret.secret-access-key"), "s3cret1");
    assert_eq!(fc.get("garage-grants").trim(), "bucket allow --read --write kubeclaw-exports --key GKfake1");
    assert!(!fc.get("garage-grants").contains("--owner"));
    assert!(fc.rolled().contains("deployment/coordinator"), "{}", fc.rolled());
    assert!(!fc.get("state").contains("export-bucket-secret-marker"), "the Secret never lands in the refresh state");
    // Garage restarted (emptyDir): it knows no key. The Secret's pair is imported again; nothing new is created and the
    // coordinator does not roll.
    fc.put("garage-keys", "");
    let _ = std::fs::remove_file(fc.sb.dir.join("garage-bucket"));
    let out = fc.refresh(&[]);
    assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
    assert!(fc.sb.log().contains("key import --yes -n kubeclaw-e2e GKfake1 s3cret1"), "{}", fc.sb.log());
    assert_eq!(fc.get("garage-keys").trim(), "GKfake1");
    assert_eq!(fc.get("secret.access-key-id"), "GKfake1");
    assert!(fc.sb.dir.join("garage-bucket").exists());
    assert!(!fc.rolled().contains("deployment/coordinator"), "{}", fc.rolled());
    // A Garage that still has the key: nothing changes.
    let out = fc.refresh(&[]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(fc.get("garage-keys").trim(), "GKfake1");
    assert!(!fc.rolled().contains("deployment/coordinator"), "{}", fc.rolled());
    assert!(!fc.sb.log().contains("UNEXPECTED"), "{}", fc.sb.log());
}

#[test]
fn refresh_streams_only_the_images_whose_content_differs() {
    let fc = FakeCluster::new();
    fc.put("versions.pre", "");
    fc.put("versions.post", "");
    fc.put("applyout", "");
    fc.put("fp", "node kubeclaw-coordinator:e2e old\n");
    let out = fc.refresh(&[]);
    assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
    assert!(stdout(&out).contains("== 1 of ") && stdout(&out).contains("differ in kc-r: kubeclaw-coordinator:e2e =="), "{}", stdout(&out));
    let saves: Vec<String> = fc.sb.log().lines().filter(|l| l.starts_with("docker save")).map(str::to_string).collect();
    assert_eq!(saves, ["docker save kubeclaw-coordinator:e2e"], "{saves:?}");
}

#[test]
fn gate_shards_refuses_bad_inputs_and_runs_nothing_for_an_empty_selection() {
    let sb = shard_sandbox();
    // shard 1 must be the fixture profile
    let out = shards_cmd(&sb, &["--dry-run", "--tier", "smoke"], &[("GATE_SHARD_PROFILES", "other kc-a-2 kc-a-3")]);
    assert_eq!(out.status.code(), Some(2), "{}", stdout(&out));
    assert!(stderr(&out).contains("shard 1 must be the fixture profile"), "{}", stderr(&out));
    // a missing baseline would silently disable balancing
    let missing = sb.dir.join("no-baseline.txt").display().to_string();
    let out = shards_cmd(&sb, &["--dry-run", "--tier", "smoke"], &[("GATE_SHARDS_BASELINE", &missing)]);
    assert_eq!(out.status.code(), Some(2));
    assert!(stderr(&out).contains("no-baseline.txt is missing"), "{}", stderr(&out));
    // a non-empty --out without --resume
    let used = sb.dir.join("used");
    std::fs::create_dir_all(&used).unwrap();
    std::fs::write(used.join("plan.txt"), "1 kc-a cluster 1 turn\n").unwrap();
    let out = shards_cmd(&sb, &["--out", used.to_str().unwrap(), "--tier", "files", "turn"], &[]);
    assert_eq!(out.status.code(), Some(2));
    assert!(stderr(&out).contains("is not empty"), "{}", stderr(&out));
    // an empty selection: nothing is planned, built or run, and that is a success
    let stub = sb.dir.join("empty-gate.sh");
    std::fs::write(&stub, "printf '== no-cluster\\n== cluster\\nselected 0 files\\n'\n").unwrap();
    let empty_out = sb.dir.join("empty-out").display().to_string();
    let out = shards_cmd(&sb, &["--out", &empty_out, "--tier", "smoke"], &[("GATE_SHARDS_GATE", stub.to_str().unwrap())]);
    assert!(out.status.success(), "{}{}", stdout(&out), stderr(&out));
    assert!(stdout(&out).contains("the selection is empty"), "{}", stdout(&out));
    assert!(!sb.log().contains("cargo"), "{}", sb.log());
}

#[test]
fn shards_up_refuses_a_shard_list_that_does_not_start_with_the_fixture_profile() {
    let sb = Sandbox::new();
    let out = sb.run_args(
        "shards-up.sh",
        &["--shards", "3"],
        &[("KUBECLAW_E2E_PROFILE", "kc-a"), ("GATE_SHARD_PROFILES", "kc-b kc-a-2 kc-a-3"), ("KUBECLAW_E2E_DRY_RUN", "1")],
    );
    assert_eq!(out.status.code(), Some(2), "{}", stdout(&out));
    assert!(stderr(&out).contains("must be the fixture profile"), "{}", stderr(&out));
    assert!(!sb.log().contains("minikube"), "{}", sb.log());
}

#[test]
fn the_live_install_and_its_subnet_are_refused_even_with_force_recreate() {
    for (profile, subnet) in [("kubeclaw-local", ""), ("kc-s9", "192.168.59.0/24")] {
        for script in ["cluster-up.sh", "cluster-down.sh"] {
            if script == "cluster-down.sh" && !subnet.is_empty() {
                continue; // a teardown does not read the subnet
            }
            let sb = Sandbox::new();
            let ca = with_ca(&sb);
            let mut env = vec![
                ("KUBECLAW_E2E_PROFILE", profile),
                ("SHIM_PROFILE", profile),
                ("KUBECLAW_E2E_FORCE_RECREATE", "1"),
                ("KUBECLAW_E2E_HOST_FIXTURES", "0"),
                ("KUBECLAW_E2E_ACME_TLS_DIR", ca.as_str()),
                ("SHIM_NETWORKS", ""),
            ];
            if !subnet.is_empty() {
                env.push(("KUBECLAW_E2E_SUBNET", subnet));
            }
            let out = sb.run(script, &env);
            assert!(!out.status.success(), "{profile} {script}: {}", stdout(&out));
            assert!(stderr(&out).contains("live install"), "{profile} {script}: {}", stderr(&out));
            let log = sb.log();
            assert!(!log.contains("minikube delete") && !log.contains("delete namespace"), "{log}");
        }
    }
}

#[test]
fn a_subnet_with_leading_zero_octets_is_refused() {
    let sb = Sandbox::new();
    let ca = with_ca(&sb);
    let out = sb.run(
        "cluster-up.sh",
        &[
            ("KUBECLAW_E2E_PROFILE", "kc-s2"),
            ("KUBECLAW_E2E_SUBNET", "192.168.060.0/24"),
            ("KUBECLAW_E2E_HOST_FIXTURES", "0"),
            ("KUBECLAW_E2E_ACME_TLS_DIR", &ca),
            ("KUBECLAW_E2E_DRY_RUN", "1"),
        ],
    );
    assert!(!out.status.success());
    assert!(stderr(&out).contains("without leading zeros"), "{}", stderr(&out));
}

#[test]
fn a_background_step_that_fails_during_a_foreground_wait_ends_the_script_early() {
    let sb = Sandbox::new();
    let t0 = Instant::now();
    let out = lib_bash(
        &sb,
        "trap harness_kill_bg EXIT; harness_bg bad sh -c 'sleep 1; echo early-fail; exit 5'; harness_while_bg sleep 60; echo not-reached",
    );
    assert!(!out.status.success());
    assert!(stdout(&out).contains("[bad] early-fail") && !stdout(&out).contains("not-reached"), "{}", stdout(&out));
    assert!(t0.elapsed() < Duration::from_secs(20), "noticed only after the wait: {:?}", t0.elapsed());
}

#[test]
fn a_mode_switch_is_a_full_stop_before_the_apply() {
    const SCALE: &str = "kubectl --context kubeclaw-e2e scale deployment/coordinator -n kubeclaw-e2e --replicas=0";
    // (replicas, live Deployment as "name|mode", whether the apply is preceded by a full stop)
    let cases: [(&str, &str, bool); 7] = [
        ("3", "coordinator|", true),
        ("3", "coordinator|single", true),
        ("2", "coordinator|", true),
        ("1", "coordinator|active", true),
        ("3", "coordinator|active", false),
        ("1", "coordinator|", false),
        ("3", "", false),
    ];
    for (replicas, live, stop) in cases {
        let sb = Sandbox::new();
        let out = Command::new("bash")
            .args(["-c", "set -euo pipefail; source \"$1/harness-lib.sh\"; harness_apply_overlay >/dev/null", "_"])
            .arg(e2e_root())
            .env_clear()
            .env("PATH", sb.path())
            .env("SHIM_LOG", sb.dir.join("shim.log"))
            .env("SHIM_APPLIED", sb.dir.join("applied.yaml"))
            .env("KUBECLAW_E2E_RUN_DIR", sb.run_dir())
            .env("KUBECLAW_E2E_COORDINATOR_REPLICAS", replicas)
            .env("SHIM_COORD_DEPLOY", live)
            .output()
            .unwrap();
        assert!(out.status.success(), "{replicas} {live:?}: {}", stderr(&out));
        let log = sb.log();
        assert!(!log.contains("UNEXPECTED"), "{log}");
        assert_eq!(log.contains(SCALE), stop, "{replicas} {live:?}\n{log}");
        if stop {
            let (scaled, listed) = (log.find(SCALE).unwrap(), log.find("get pods -l app=coordinator").expect("waits for no pod"));
            let applied = log.find("apply -k").unwrap();
            assert!(scaled < listed && listed < applied, "scale, wait for no pod, then apply:\n{log}");
        }
    }
    let lib = std::fs::read_to_string(e2e_root().join("harness-lib.sh")).unwrap();
    assert!(lib.contains("harness_full_stop_on_mode_switch || return 1"), "a failed full stop ends the apply");
}

#[test]
fn replicas_3_applies_manifests_ha() {
    let sb = Sandbox::new();
    let out = lib_bash(&sb, "KUBECLAW_E2E_COORDINATOR_REPLICAS=3 KUBECLAW_E2E_HOST_FIXTURES=0; source \"$1/harness-lib.sh\"; harness_check_shard_config; harness_overlay_dir");
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(stdout(&out).trim(), "manifests-ha");
    // The HA profile is fixture-less: three replicas with the host fixtures are refused, on any subnet.
    for subnet in ["192.168.58.0/24", "192.168.60.0/24"] {
        let out = lib_bash(
            &sb,
            &format!("KUBECLAW_E2E_COORDINATOR_REPLICAS=3 KUBECLAW_E2E_HOST_FIXTURES=1 KUBECLAW_E2E_SUBNET={subnet}; source \"$1/harness-lib.sh\"; harness_check_shard_config"),
        );
        assert!(!out.status.success(), "{subnet}");
        assert!(stderr(&out).contains("KUBECLAW_E2E_COORDINATOR_REPLICAS=3 is the HA profile, which is fixture-less"), "{}", stderr(&out));
    }
    for (n, dir) in [("1", "manifests"), ("2", "manifests-replicas")] {
        let out = lib_bash(&sb, &format!("KUBECLAW_E2E_COORDINATOR_REPLICAS={n}; source \"$1/harness-lib.sh\"; harness_overlay_dir"));
        assert_eq!(stdout(&out).trim(), dir);
    }
    let out = lib_bash(&sb, "KUBECLAW_E2E_COORDINATOR_REPLICAS=4; source \"$1/harness-lib.sh\"; harness_check_shard_config");
    assert!(!out.status.success());
    assert!(stderr(&out).contains("must be 1, 2 or 3"), "{}", stderr(&out));
    let out = lib_bash(&sb, "KUBECLAW_E2E_COORDINATOR_REPLICAS=3; source \"$1/harness-lib.sh\"; harness_apply_overlay >/dev/null");
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(sb.log().contains("manifests-ha"), "{}", sb.log());
}

#[test]
fn the_restore_runs_only_for_one_replica_and_unsets_mode_and_drain() {
    let lib = std::fs::read_to_string(e2e_root().join("harness-lib.sh")).unwrap();
    assert!(lib.contains("if [ \"${HARNESS_COORDINATOR_REPLICAS}\" = 1 ]; then"), "restore must run for one replica only");
    assert!(!lib.contains("COORDINATOR_REPLICAS}\" != 2"), "the old `!= 2` restore condition is back");
    assert!(lib.contains("unset_env+=(KUBECLAW_COORDINATOR_MODE- KUBECLAW_COORDINATOR_DRAIN_SECONDS-)"), "restore must unset mode and drain");
    assert!(lib.contains("local unset_env=(KUBECLAW_UNSTABLE_TEST_HOOKS- KUBECLAW_UNSTABLE_BINARY_VERSION-)"), "every profile unsets the hooks");
    let replicas = std::fs::read_to_string(e2e_root().join("tests/support/replicas.rs")).unwrap();
    assert!(replicas.contains("for a raised liveness failureThreshold"), "ensure_ha_profile names the liveness restore");
    let replicas = std::fs::read_to_string(e2e_root().join("tests/support/replicas.rs")).unwrap();
    assert!(replicas.contains("&format!(\"{DRAIN_VAR}=0\")") && replicas.contains("&format!(\"{DRAIN_VAR}-\")"), "the switch helper sets drain 0 and removes it");
    assert!(!replicas.contains("UNSTABLE_ALLOW_ACTIVE"), "the gate variable is gone (Task 15)");
}

#[test]
fn pause_and_unpause_take_hex_ids_only() {
    let replicas = std::fs::read_to_string(e2e_root().join("tests/support/replicas.rs")).unwrap();
    let start = replicas.find("fn container_cmd").expect("container_cmd");
    let body = replicas.get(start..(start + 400).min(replicas.len())).unwrap_or(&replicas[start..]);
    assert!(body.contains("is_ascii_hexdigit"), "{body}");
    assert!(body.find("is_ascii_hexdigit").unwrap() < replicas[start..].find("Command::new").unwrap(), "the id is checked before the command is built");
    assert!(replicas.contains("pub fn pause_container") && replicas.contains("pub fn unpause_container"));
    assert!(replicas.contains("\"pause\"") && replicas.contains("\"unpause\""));
}

#[test]
fn refresh_waits_900_seconds_for_three_replicas() {
    let refresh = std::fs::read_to_string(e2e_root().join("cluster-refresh.sh")).unwrap();
    assert!(refresh.contains("rollout_timeout=900"), "{refresh}");
    assert!(refresh.contains("HARNESS_COORDINATOR_REPLICAS}\" = 3"));
    assert!(refresh.contains("--timeout=\"${rollout_timeout}s\""));
    // The 900 s applies to the coordinator only, and the header says so.
    assert!(refresh.contains("[ \"${d}\" = coordinator ]"));
    assert!(refresh.contains("900 s instead of 300 s"));
}

#[test]
fn the_strategy_probe_namespaces_are_scratch_and_only_a_deployment_is_applied() {
    let src = std::fs::read_to_string(e2e_root().join("tests/ha_strategy_switch.rs")).unwrap();
    // Every probe namespace is its own name, never the e2e namespace, and is deleted (waited for) before it is created.
    let names: Vec<&str> = src.match_indices("\"kc-ha-strategy-probe").map(|(i, _)| src[i + 1..].split('"').next().unwrap()).collect();
    assert!(!names.is_empty());
    for n in &names {
        assert_ne!(*n, "kubeclaw-e2e");
        assert!(n.starts_with("kc-ha-strategy-probe"), "{n}");
    }
    assert!(src.contains("\"--wait=true\""), "the leftover namespace is deleted with --wait=true before create");
    assert!(src.find("\"--wait=true\"").unwrap() < src.find("\"create\", \"namespace\"").unwrap());
    // Only the coordinator Deployment is applied by the test, and no cluster-scoped kind appears in it.
    assert!(src.contains("fn apply_coordinator"));
    assert_eq!(src.matches("kubectl_apply_in(").count(), 1, "one apply site");
    for kind in ["ClusterRole", "ClusterRoleBinding", "CustomResourceDefinition", "PersistentVolume", "StorageClass"] {
        assert!(!src.contains(&format!("kind\": \"{kind}")), "{kind}");
    }
    // The header owns up to the scratch namespace.
    assert!(!src.contains("Nothing here changes the cluster"));
    assert!(src.contains("CREATE a scratch namespace"));
}

/// N4 task 4: `KUBECLAW_E2E_DATA_PLANE=envoy` selects `manifests-envoy` on the single-replica profile in the shell and in the Rust
/// mirror alike; 2 and 3 replicas and unknown values are refused by both; unset, empty and `rust` keep today's three answers.
#[test]
fn the_data_plane_selector_agrees_between_the_shell_and_the_rust_mirror() {
    let cases: [(Option<&str>, Option<&str>, Option<&str>); 9] = [
        (None, Some("envoy"), Some("manifests-envoy")),
        (Some("1"), Some("envoy"), Some("manifests-envoy")),
        (Some("2"), Some("envoy"), None),
        (Some("3"), Some("envoy"), None),
        (None, Some("bogus"), None),
        (Some("2"), Some("bogus"), None),
        (Some("1"), Some("rust"), Some("manifests")),
        (Some("2"), Some("rust"), Some("manifests-replicas")),
        (Some("3"), Some(""), Some("manifests-ha")),
    ];
    for (replicas, plane, want) in cases {
        let sb = Sandbox::new();
        let mut set = String::new();
        if let Some(r) = replicas {
            set.push_str(&format!("KUBECLAW_E2E_COORDINATOR_REPLICAS={r}; "));
        }
        if let Some(p) = plane {
            set.push_str(&format!("KUBECLAW_E2E_DATA_PLANE={p}; "));
        }
        let out = lib_bash(&sb, &format!("{set}source \"$1/harness-lib.sh\"; harness_overlay_dir"));
        let rust = support::overlay_dir_for(replicas, plane).map_err(|e| e.to_string());
        match want {
            Some(w) => {
                assert!(out.status.success(), "{replicas:?} {plane:?}: {}", stderr(&out));
                assert_eq!(stdout(&out).trim(), w, "{replicas:?} {plane:?}");
                assert_eq!(rust.clone().unwrap(), format!("e2e/{w}"), "{replicas:?} {plane:?}");
                let mode = lib_bash(&sb, &format!("{set}source \"$1/harness-lib.sh\"; harness_overlay_mode"));
                assert_eq!(stdout(&mode).trim(), support::overlay_mode_of(rust.clone().unwrap()), "{replicas:?} {plane:?}");
            }
            None => {
                assert!(!out.status.success(), "{replicas:?} {plane:?} must be refused by the shell");
                assert!(stderr(&out).starts_with("REFUSING: KUBECLAW_E2E_DATA_PLANE"), "{}", stderr(&out));
                let err = rust.expect_err("and by the Rust mirror");
                assert!(err.starts_with("HARNESS_BROKEN: KUBECLAW_E2E_DATA_PLANE"), "{err}");
            }
        }
    }
    // The config check refuses the same combinations before any cluster step.
    let sb = Sandbox::new();
    for (set, needle) in [
        ("KUBECLAW_E2E_DATA_PLANE=bogus", "must be rust or envoy"),
        ("KUBECLAW_E2E_DATA_PLANE=envoy; KUBECLAW_E2E_COORDINATOR_REPLICAS=2", "single-replica profile only"),
    ] {
        let out = lib_bash(&sb, &format!("{set}; source \"$1/harness-lib.sh\"; harness_check_shard_config"));
        assert!(!out.status.success() && stderr(&out).contains(needle), "{set}: {}", stderr(&out));
    }
}

/// R11b triage: egress_cni re-applied `e2e/manifests` mid-gate and turned the HA profile (three active replicas, RollingUpdate)
/// back into one single-mode replica with Recreate, so every later `ha_*` file failed at `ensure_ha_profile`. Every test that
/// applies an e2e overlay to the live cluster must take it from `support::profile_overlay_dir` (the same choice as
/// harness-lib.sh's `harness_overlay_dir`), never from a literal `e2e/manifests` path.
#[test]
fn tests_apply_the_active_profile_s_overlay_never_a_literal_one() {
    // The Rust mapping is harness-lib's.
    for (n, want) in [(None, "manifests"), (Some("1"), "manifests"), (Some("2"), "manifests-replicas"), (Some("3"), "manifests-ha")] {
        let sb = Sandbox::new();
        let set = n.map(|n| format!("KUBECLAW_E2E_COORDINATOR_REPLICAS={n}; source \"$1/harness-lib.sh\"; ")).unwrap_or_default();
        let out = lib_bash(&sb, &format!("{set}harness_overlay_dir"));
        assert!(out.status.success(), "{}", stderr(&out));
        assert_eq!(stdout(&out).trim(), want, "{n:?}");
        assert_eq!(support::overlay_dir_for(n, None).unwrap(), format!("e2e/{want}"), "{n:?}");
        assert_eq!(support::overlay_mode_of(support::overlay_dir_for(n, None).unwrap()), if want == "manifests" { "single" } else { "active" });
    }
    // Odd values are refused by both mappings, never silently mapped (4 was `manifests` in Rust and `active` in the shell).
    for odd in ["0", "4", "x", "03"] {
        let sb = Sandbox::new();
        for func in ["harness_overlay_dir", "harness_overlay_mode"] {
            let out = lib_bash(&sb, &format!("KUBECLAW_E2E_COORDINATOR_REPLICAS={odd}; source \"$1/harness-lib.sh\"; {func}"));
            assert!(!out.status.success() && stderr(&out).contains("must be 1, 2 or 3"), "{func} {odd:?}: {}", stderr(&out));
        }
        assert!(support::overlay_dir_for(Some(odd), None).is_err(), "{odd:?}");
    }
    assert_eq!(support::overlay_shape_of("e2e/manifests-ha"), (3, "RollingUpdate"));
    assert_eq!(support::overlay_shape_of("e2e/manifests-replicas"), (2, "Recreate"));
    assert_eq!(support::overlay_shape_of("e2e/manifests"), (1, "Recreate"));
    assert_eq!(support::overlay_shape_of("e2e/manifests-envoy"), (1, "Recreate"));
    assert_eq!(support::overlay_mode_of("e2e/manifests-envoy"), "single");
    // Files that render a literal overlay but never apply it to the live e2e namespace: offline renders, a server-side dry-run, a
    // scratch namespace (ha_strategy_switch applies ONLY the coordinator Deployment into `kc-ha-strategy-probe-*`).
    const RENDER_ONLY: [&str; 6] =
        ["deploy_ops_render", "ha_strategy_switch", "install_e2e", "install_render", "secret_manifests_internal", "secret_manifests_k8s"];
    let mut offenders = Vec::new();
    for entry in std::fs::read_dir(e2e_root().join("tests")).unwrap() {
        let path = entry.unwrap().path();
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()).map(str::to_string) else { continue };
        if path.extension().and_then(|e| e.to_str()) != Some("rs") || RENDER_ONLY.contains(&stem.as_str()) || stem == "harness_safety" {
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap();
        for literal in [
            "\"e2e/manifests\"",
            "\"e2e/manifests-ha\"",
            "\"e2e/manifests-replicas\"",
            "../../manifests\\n",
            "../../manifests-ha\\n",
            "apply -k e2e/manifests\"",
        ] {
            // A literal path in an apply/render call (not in a comment or a precondition message, which name the command for a human).
            for line in text.lines().filter(|l| l.contains(literal)) {
                let code = line.trim_start();
                if code.starts_with("//") || code.starts_with("///") {
                    continue;
                }
                if code.contains("render(") || code.contains("kustomize(") || code.contains("resources:") || code.contains("apply") && !code.contains('`') {
                    offenders.push(format!("{stem}: {code}"));
                }
            }
        }
    }
    assert!(offenders.is_empty(), "apply or layer the profile overlay via support::profile_overlay_dir: {offenders:#?}");
    let cni = std::fs::read_to_string(e2e_root().join("tests/egress_cni.rs")).unwrap();
    assert!(cni.contains("ensure_overlay_matches_live_mode()"), "egress_cni must layer over the live profile's overlay");
    assert!(cni.contains("render(self.overlay)"), "egress_cni must restore the overlay it layered over");
}

/// `support::rewrite_fixture_subnet` (used by `render_overlay`, hence by egress_cni and envoy_data_plane) is `harness_render_rewrite`:
/// same inputs, same output, for the fixture subnet, a shard subnet and no subnet at all.
#[test]
fn the_rust_subnet_rewrite_is_the_shells_harness_render_rewrite() {
    let text = "a: 192.168.58.10\nb: 192.168.58.0/24\nc: 10.0.0.1\nd: 192.168.580.1 192.168.58.\n";
    for subnet in [None, Some("192.168.58.0/24"), Some("192.168.60.0/24"), Some("10.9.8.0/24")] {
        let sb = Sandbox::new();
        let mut cmd = Command::new("bash");
        cmd.args(["-c", "set -euo pipefail; source \"$1/harness-lib.sh\"; printf '%s' \"$2\" | harness_render_rewrite", "_"])
            .arg(e2e_root())
            .arg(text)
            .env_clear()
            .env("PATH", sb.path())
            .env("KUBECLAW_E2E_RUN_DIR", sb.run_dir());
        if let Some(s) = subnet {
            cmd.env("KUBECLAW_E2E_SUBNET", s);
        }
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "{subnet:?}: {}", stderr(&out));
        assert_eq!(stdout(&out), support::rewrite_fixture_subnet(text, subnet), "{subnet:?}");
    }
    assert!(support::rewrite_fixture_subnet("x 192.168.58.5", Some("192.168.60.0/24")).contains("192.168.60.5"));
}

#[test]
fn the_flow_reader_is_part_of_every_profile_s_layer_unless_switched_off() {
    // harness_layer_dir: the with-hubble layer by default, the bare overlay with KUBECLAW_E2E_HUBBLE=0; the Rust mapping agrees.
    for (replicas, plane, overlay) in [
        ("1", "rust", "manifests"),
        ("1", "envoy", "manifests-envoy"),
        ("2", "rust", "manifests-replicas"),
        ("3", "rust", "manifests-ha"),
    ] {
        let sb = Sandbox::new();
        for (knob, want) in [("", format!("with-hubble/{overlay}")), ("1", format!("with-hubble/{overlay}")), ("0", overlay.to_string())] {
            let set = if knob.is_empty() { String::new() } else { format!("KUBECLAW_E2E_HUBBLE={knob}; ") };
            let out = lib_bash(
                &sb,
                &format!("KUBECLAW_E2E_COORDINATOR_REPLICAS={replicas} KUBECLAW_E2E_DATA_PLANE={plane}; {set}source \"$1/harness-lib.sh\"; harness_layer_dir"),
            );
            assert!(out.status.success(), "{replicas} {plane} {knob:?}: {}", stderr(&out));
            assert_eq!(stdout(&out).trim(), want, "{replicas} {plane} {knob:?}");
            let rust = support::layer_dir_for(support::overlay_dir_for(Some(replicas), Some(plane)).unwrap(), (!knob.is_empty()).then_some(knob)).unwrap();
            assert_eq!(rust, format!("e2e/{want}"), "{replicas} {plane} {knob:?}");
        }
        // Each layer exists, lists the matching overlay first and the component last, sets no `namespace:` and pins the e2e image.
        let text = std::fs::read_to_string(e2e_root().join("with-hubble").join(overlay).join("kustomization.yaml")).unwrap();
        assert!(text.contains(&format!("resources:\n  - ../../{overlay}\ncomponents:\n  - ../../../deploy/components/hubble-egress\n")), "{overlay}: {text}");
        assert!(!text.lines().any(|l| l.starts_with("namespace:")), "{overlay}");
        assert!(text.contains("newName: kubeclaw-flow-reader\n    newTag: e2e"), "{overlay}");
    }
    // Odd values are refused by both mappings.
    let sb = Sandbox::new();
    let out = lib_bash(&sb, "KUBECLAW_E2E_HUBBLE=yes; source \"$1/harness-lib.sh\"; harness_check_shard_config");
    assert!(!out.status.success() && stderr(&out).contains("KUBECLAW_E2E_HUBBLE='yes' must be 0 or 1"), "{}", stderr(&out));
    let out = lib_bash(&sb, "KUBECLAW_E2E_HUBBLE=yes; source \"$1/harness-lib.sh\"; harness_layer_dir");
    assert!(!out.status.success() && stderr(&out).contains("must be 0 or 1"), "{}", stderr(&out));
    assert!(support::layer_dir_for("e2e/manifests", Some("yes")).is_err());
    // harness_apply_overlay applies the layer, or the bare overlay with the knob off.
    let sb = Sandbox::new();
    let out = lib_bash(&sb, "harness_apply_overlay >/dev/null");
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(sb.log().contains("apply -k ") && sb.log().contains("with-hubble/manifests"), "{}", sb.log());
    let sb = Sandbox::new();
    let out = lib_bash(&sb, "KUBECLAW_E2E_HUBBLE=0; source \"$1/harness-lib.sh\"; harness_apply_overlay >/dev/null");
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(!sb.log().contains("with-hubble"), "{}", sb.log());
}

#[test]
fn the_flow_reader_namespace_counts_as_the_harness_s_own() {
    let sb = Sandbox::new();
    let out = sb.run("cluster-down.sh", &[("SHIM_NAMESPACES", &format!("{HARNESS_NS} kubeclaw-flow-reader"))]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(sb.log().contains("minikube delete"), "{}", sb.log());
}

#[test]
fn the_flow_reader_counts_as_preinstalled_only_when_the_knob_is_on_and_it_is_whole() {
    for (knob, ds, env, want) in [
        (None, true, true, true),
        (Some("1"), true, true, true),
        (Some(""), true, true, true),
        (Some("0"), true, true, false),
        (Some("1"), false, true, false),
        (Some("1"), true, false, false),
        (None, false, false, false),
    ] {
        assert_eq!(support::reader_preinstalled(knob, ds, env), want, "{knob:?} ds={ds} env={env}");
    }
    // egress_cni restores to the layered overlay when the knob is on (the reader stays), and to the bare one with the deletes when off.
    let cni = std::fs::read_to_string(e2e_root().join("tests/egress_cni.rs")).unwrap();
    assert!(cni.contains("layer_of(self.overlay)") && cni.contains("render(self.overlay)") && cni.contains("keep_reader"), "egress_cni restore paths");
}
