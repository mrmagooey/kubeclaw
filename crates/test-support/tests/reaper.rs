use kubeclaw_test_support::{pid_namespace, reap_orphans, IMAGE_TAG, NS_LABEL, PID_LABEL};
use std::process::Command;

fn docker(args: &[&str]) -> String {
    let o = Command::new("docker").args(args).output().expect("docker");
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

/// Removes the container on drop, on every path.
struct C(String);
impl Drop for C {
    fn drop(&mut self) {
        docker(&["rm", "-f", "-v", &self.0]);
    }
}

fn labelled(pid: u32, ns: &str) -> C {
    let id = docker(&[
        "run",
        "-d",
        "--label",
        &format!("{PID_LABEL}={pid}"),
        "--label",
        &format!("{NS_LABEL}={ns}"),
        "--entrypoint",
        "sleep",
        &format!("postgres:{IMAGE_TAG}"),
        "300",
    ]);
    assert!(!id.is_empty(), "docker run failed");
    C(id)
}

fn exists(c: &C) -> bool {
    !docker(&["ps", "-aq", "--filter", &format!("id={}", c.0)]).is_empty()
}

#[test]
fn reaper_removes_containers_of_dead_pids_and_keeps_live_ones() {
    let mut child = Command::new("true").spawn().unwrap();
    let dead = child.id();
    child.wait().unwrap();
    assert!(
        !std::path::Path::new(&format!("/proc/{dead}")).exists(),
        "chosen pid must be dead"
    );
    let ns = pid_namespace();
    let orphan = labelled(dead, &ns);
    let live = labelled(std::process::id(), &ns);
    let foreign = labelled(dead, "pid:[1]-some-other-namespace");
    reap_orphans();
    assert!(!exists(&orphan), "container of a dead pid must be reaped");
    assert!(exists(&live), "container of a live pid must be kept");
    assert!(
        exists(&foreign),
        "a dead-pid container from a FOREIGN pid namespace must never be reaped"
    );
}
