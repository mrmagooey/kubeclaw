//! Reloads the operator egress profiles file (`KUBECLAW_EGRESS_PROFILES_PATH`, docs/specs/2026-10-26-v2-egress-profiles.md,
//! amendment "reload and several images") while the coordinator runs. Startup stays fail-closed (`CoordinatorConfig::from_env`
//! refuses an invalid file); after that, every [`RELOAD_EVERY`] the loop `egress_profiles_reload` reads the file, and only when its
//! bytes differ from the last content it saw parses it with the unchanged `EgressProfiles::parse` and installs it into the shared
//! `EgressProfilesHandle`. An unreadable or invalid file keeps the last valid profiles. Content is compared by SHA-256, never by
//! mtime: a ConfigMap volume updates by an atomic symlink swap whose timestamps say nothing useful. Per replica, no coordination.
//!
//! Metrics (no profile or tool names as labels): `kubeclaw_egress_profile_reloads_total{result}` (`applied` | `rejected`, once per
//! distinct content; an unreadable file counts once each time it becomes unreadable) and `kubeclaw_egress_profile_file_rejected`
//! (1 while the replica runs on the last valid version because the file on disk is unreadable or invalid).

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use sha2::{Digest, Sha256};

use crate::egress::{EgressProfiles, EgressProfilesHandle};

/// How often each replica looks at the file. Fixed: the kubelet's ConfigMap propagation (about a minute) dominates anyway.
pub const RELOAD_EVERY: Duration = Duration::from_secs(10);

static RELOADS_APPLIED: AtomicU64 = AtomicU64::new(0);
static RELOADS_REJECTED: AtomicU64 = AtomicU64::new(0);
static FILE_REJECTED: AtomicU64 = AtomicU64::new(0);

/// What one look at the file did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TickOutcome {
    /// The bytes equal the last content seen: nothing parsed.
    Unchanged,
    /// New content, parsed and installed.
    Applied,
    /// New content, valid and equal to the installed profiles (a whitespace-only edit, or the file the process started with):
    /// nothing installed.
    Same,
    /// New content that does not parse or validate: the last valid profiles stay installed.
    Rejected,
    /// The file cannot be read: the last valid profiles stay installed.
    Unreadable,
}

/// The per-replica reload state: the last content seen and whether the file on disk is currently refused.
pub struct Reloader {
    path: PathBuf,
    handle: EgressProfilesHandle,
    last_seen: Option<[u8; 32]>,
    rejected: bool,
}

impl Reloader {
    pub fn new(path: PathBuf, handle: EgressProfilesHandle) -> Self {
        Self {
            path,
            handle,
            last_seen: None,
            rejected: false,
        }
    }

    /// True while the replica runs on the last valid version because the file is unreadable or invalid.
    pub fn rejected(&self) -> bool {
        self.rejected
    }

    /// One look at the file (synchronous: a small local file).
    pub(crate) fn tick(&mut self) -> TickOutcome {
        let outcome = match std::fs::read(&self.path) {
            Ok(bytes) => self.consider(&bytes),
            Err(e) => self.unreadable(&e),
        };
        FILE_REJECTED.store(u64::from(self.rejected), Ordering::Relaxed);
        outcome
    }

    fn unreadable(&mut self, e: &std::io::Error) -> TickOutcome {
        if self.last_seen.is_some() || !self.rejected {
            tracing::warn!(path = %self.path.display(), error = %e, "egress profiles file is unreadable; keeping the last valid profiles");
            RELOADS_REJECTED.fetch_add(1, Ordering::Relaxed);
        }
        self.last_seen = None;
        self.rejected = true;
        TickOutcome::Unreadable
    }

    fn consider(&mut self, bytes: &[u8]) -> TickOutcome {
        let digest: [u8; 32] = Sha256::digest(bytes).into();
        if self.last_seen == Some(digest) {
            return TickOutcome::Unchanged;
        }
        self.last_seen = Some(digest);
        let sha = hex::encode(&digest[..6]);
        let parsed = std::str::from_utf8(bytes)
            .map_err(anyhow::Error::from)
            .and_then(EgressProfiles::parse);
        let profiles = match parsed {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!(path = %self.path.display(), sha256 = %sha, error = format!("{e:#}"), "egress profiles file rejected; keeping the last valid profiles");
                RELOADS_REJECTED.fetch_add(1, Ordering::Relaxed);
                self.rejected = true;
                return TickOutcome::Rejected;
            }
        };
        let was_rejected = std::mem::replace(&mut self.rejected, false);
        if *self.handle.snapshot() == profiles {
            if was_rejected {
                tracing::info!(path = %self.path.display(), sha256 = %sha, "egress profiles file matches the loaded profiles again");
            }
            return TickOutcome::Same;
        }
        let count = profiles.len();
        let profiles = Arc::new(profiles);
        self.handle.install(profiles.clone());
        RELOADS_APPLIED.fetch_add(1, Ordering::Relaxed);
        tracing::info!(path = %self.path.display(), sha256 = %sha, profiles = count, "egress profiles reloaded");
        crate::egress::log_loaded(&profiles);
        TickOutcome::Applied
    }
}

/// Names, with one WARN each, the registry tools that declare `network: "profile"` and the `network: profile` sandboxes that no
/// binding in `profiles` names (`egress::unbound_declared_lines`). Run at startup and after every applied reload. A database error is
/// one WARN, never fatal.
pub async fn log_unbound_declared(pool: &sqlx::PgPool, profiles: &EgressProfiles) {
    let listed = async {
        let tools = kubeclaw_store::registry::list_tools(pool).await?;
        let sandboxes = kubeclaw_store::sandbox::list(pool).await?;
        anyhow::Ok((tools, sandboxes))
    };
    let (tools, sandboxes) = match listed.await {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(error = %e, "could not list the tools that declare network: profile; unbound ones are not named");
            return;
        }
    };
    let tools: Vec<&str> = tools
        .iter()
        .filter(|t| t.network.is_some())
        .map(|t| t.name.as_str())
        .collect();
    let sandboxes: Vec<&str> = sandboxes
        .iter()
        .filter(|s| s.network == "profile")
        .map(|s| s.name.as_str())
        .collect();
    for line in crate::egress::unbound_declared_lines(profiles, &tools, &sandboxes) {
        tracing::warn!("{line}");
    }
}

/// Starts `egress_profiles_reload`: the first look is one `every` after start (the startup load just read the file); it ends on
/// the shutdown signal. A pass is `Failed` while the file is refused, so `kubeclaw_loop_passes_total` shows it too. `on_applied`
/// is called with the installed profiles after each look that applied new content (never on an unchanged, equal, refused or
/// unreadable file).
pub fn spawn(
    path: PathBuf,
    handle: EgressProfilesHandle,
    every: Duration,
    on_applied: impl Fn(Arc<EgressProfiles>) + Send + Sync + 'static,
    shutdown: kubeclaw_broker::shutdown::Shutdown,
) -> tokio::task::JoinHandle<()> {
    crate::supervise::spawn_loop("egress_profiles_reload", move |loop_handle| async move {
        let mut reloader = Reloader::new(path, handle);
        let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + every, every);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut stop = Box::pin(shutdown.wait());
        loop {
            tokio::select! {
                _ = tick.tick() => {}
                _ = &mut stop => {
                    loop_handle.finish();
                    break;
                }
            }
            if reloader.tick() == TickOutcome::Applied {
                on_applied(reloader.handle.snapshot());
            }
            loop_handle.pass(if reloader.rejected() {
                crate::supervise::PassResult::Failed
            } else {
                crate::supervise::PassResult::Ok
            });
        }
    })
}

/// `kubeclaw_egress_profile_reloads_total` for `applied` or `rejected`.
pub fn reloads_total(result: &str) -> u64 {
    match result {
        "applied" => RELOADS_APPLIED.load(Ordering::Relaxed),
        "rejected" => RELOADS_REJECTED.load(Ordering::Relaxed),
        _ => 0,
    }
}

/// The two families; `# HELP`, `# TYPE` and both `result` series are always present.
pub fn render(out: &mut String) {
    out.push_str("# HELP kubeclaw_egress_profile_reloads_total Changed egress profiles file contents this replica applied or rejected, once per distinct content.\n");
    out.push_str("# TYPE kubeclaw_egress_profile_reloads_total counter\n");
    for result in ["applied", "rejected"] {
        out.push_str(&format!(
            "kubeclaw_egress_profile_reloads_total{{result=\"{result}\"}} {}\n",
            reloads_total(result)
        ));
    }
    out.push_str("# HELP kubeclaw_egress_profile_file_rejected 1 while the egress profiles file is unreadable or invalid and this replica runs on the last valid version.\n");
    out.push_str("# TYPE kubeclaw_egress_profile_file_rejected gauge\n");
    out.push_str(&format!(
        "kubeclaw_egress_profile_file_rejected {}\n",
        FILE_REJECTED.load(Ordering::Relaxed)
    ));
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The counters and the gauge are process-wide: every test here holds this.
    static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    fn v(image: &str) -> String {
        json!({"profiles": [{"name": "scan", "tools": [{"name": "t", "image": image}]}]})
            .to_string()
    }

    fn parsed(raw: &str) -> Arc<EgressProfiles> {
        Arc::new(EgressProfiles::parse(raw).unwrap())
    }

    fn gauge() -> u64 {
        FILE_REJECTED.load(Ordering::Relaxed)
    }

    fn bound(h: &EgressProfilesHandle, image: &str) -> bool {
        matches!(
            h.snapshot().resolve("t", image),
            crate::egress::Resolution::Bound(_)
        )
    }

    /// A reloader over `dir/profiles.json` holding `v1` (as after a startup load of that file).
    fn setup(dir: &std::path::Path, v1: &str) -> (PathBuf, EgressProfilesHandle, Reloader) {
        let path = dir.join("profiles.json");
        std::fs::write(&path, v1).unwrap();
        let h = EgressProfilesHandle::from(parsed(v1));
        let r = Reloader::new(path.clone(), h.clone());
        (path, h, r)
    }

    #[test]
    fn a_changed_file_is_applied_and_counted_once() {
        let _g = SERIAL.blocking_lock();
        let dir = tempfile::tempdir().unwrap();
        let (path, h, mut r) = setup(dir.path(), &v("img:1"));
        let applied = reloads_total("applied");
        let first = h.snapshot();
        assert_eq!(
            r.tick(),
            TickOutcome::Same,
            "the first look finds the startup content"
        );
        assert!(Arc::ptr_eq(&first, &h.snapshot()), "nothing installed");
        assert_eq!(reloads_total("applied"), applied);
        std::fs::write(&path, v("img:2")).unwrap();
        assert_eq!(r.tick(), TickOutcome::Applied);
        assert!(bound(&h, "img:2") && !bound(&h, "img:1"));
        assert_eq!(reloads_total("applied"), applied + 1);
        assert_eq!(r.tick(), TickOutcome::Unchanged);
        assert_eq!(
            reloads_total("applied"),
            applied + 1,
            "counted once per content, not per tick"
        );
        assert_eq!(gauge(), 0);
    }

    #[test]
    fn an_invalid_or_unreadable_file_keeps_the_last_valid_profiles() {
        let _g = SERIAL.blocking_lock();
        let dir = tempfile::tempdir().unwrap();
        let (path, h, mut r) = setup(dir.path(), &v("img:1"));
        let kept = h.snapshot();
        let rejected = reloads_total("rejected");
        std::fs::write(&path, "{\"profiles\": 3}").unwrap();
        assert_eq!(r.tick(), TickOutcome::Rejected);
        assert!(
            Arc::ptr_eq(&kept, &h.snapshot()),
            "the last valid profiles stay installed"
        );
        assert!(r.rejected());
        assert_eq!(gauge(), 1);
        assert_eq!(reloads_total("rejected"), rejected + 1);
        assert_eq!(r.tick(), TickOutcome::Unchanged);
        assert_eq!(r.tick(), TickOutcome::Unchanged);
        assert_eq!(
            reloads_total("rejected"),
            rejected + 1,
            "once per distinct bad content"
        );
        assert_eq!(gauge(), 1, "still refused");
        // A second, different bad content counts again; invalid UTF-8 is a bad content too.
        std::fs::write(&path, [0xffu8, 0xfe]).unwrap();
        assert_eq!(r.tick(), TickOutcome::Rejected);
        assert_eq!(reloads_total("rejected"), rejected + 2);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(r.tick(), TickOutcome::Unreadable);
        assert_eq!(r.tick(), TickOutcome::Unreadable);
        assert_eq!(
            reloads_total("rejected"),
            rejected + 3,
            "once when it becomes unreadable"
        );
        assert_eq!(gauge(), 1);
        assert!(
            Arc::ptr_eq(&kept, &h.snapshot()),
            "a deleted file is not 'no profiles'"
        );
        std::fs::write(&path, v("img:2")).unwrap();
        assert_eq!(r.tick(), TickOutcome::Applied);
        assert!(bound(&h, "img:2"));
        assert_eq!(gauge(), 0);
        assert!(!r.rejected());
    }

    #[test]
    fn reverting_to_the_loaded_content_clears_the_rejection_without_an_install() {
        let _g = SERIAL.blocking_lock();
        let dir = tempfile::tempdir().unwrap();
        let (path, h, mut r) = setup(dir.path(), &v("img:1"));
        let kept = h.snapshot();
        assert_eq!(r.tick(), TickOutcome::Same);
        std::fs::write(&path, "not json").unwrap();
        assert_eq!(r.tick(), TickOutcome::Rejected);
        assert_eq!(gauge(), 1);
        std::fs::write(&path, v("img:1")).unwrap();
        assert_eq!(r.tick(), TickOutcome::Same);
        assert_eq!(gauge(), 0);
        assert!(!r.rejected());
        assert!(Arc::ptr_eq(&kept, &h.snapshot()));
        // The same after an unreadable spell: the content it finds again is looked at anew.
        std::fs::remove_file(&path).unwrap();
        assert_eq!(r.tick(), TickOutcome::Unreadable);
        std::fs::write(&path, v("img:1")).unwrap();
        assert_eq!(r.tick(), TickOutcome::Same);
        assert_eq!(gauge(), 0);
        assert!(Arc::ptr_eq(&kept, &h.snapshot()));
    }

    #[test]
    fn a_whitespace_only_edit_installs_nothing() {
        let _g = SERIAL.blocking_lock();
        let dir = tempfile::tempdir().unwrap();
        let (path, h, mut r) = setup(dir.path(), &v("img:1"));
        let kept = h.snapshot();
        let applied = reloads_total("applied");
        let pretty = serde_json::to_string_pretty(
            &serde_json::from_str::<serde_json::Value>(&v("img:1")).unwrap(),
        )
        .unwrap();
        std::fs::write(&path, format!("{pretty}\n\n")).unwrap();
        assert_eq!(r.tick(), TickOutcome::Same);
        assert!(Arc::ptr_eq(&kept, &h.snapshot()));
        assert_eq!(reloads_total("applied"), applied);
    }

    #[cfg(unix)]
    #[test]
    fn a_configmap_symlink_swap_is_followed() {
        use std::os::unix::fs::symlink;
        let _g = SERIAL.blocking_lock();
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        std::fs::create_dir(d.join("..2027_a")).unwrap();
        std::fs::write(d.join("..2027_a/profiles.json"), v("img:1")).unwrap();
        symlink("..2027_a", d.join("..data")).unwrap();
        symlink("..data/profiles.json", d.join("profiles.json")).unwrap();
        let h = EgressProfilesHandle::from(parsed(&v("img:1")));
        let mut r = Reloader::new(d.join("profiles.json"), h.clone());
        assert_eq!(r.tick(), TickOutcome::Same);
        std::fs::create_dir(d.join("..2027_b")).unwrap();
        std::fs::write(d.join("..2027_b/profiles.json"), v("img:2")).unwrap();
        symlink("..2027_b", d.join("..data_tmp")).unwrap();
        std::fs::rename(d.join("..data_tmp"), d.join("..data")).unwrap();
        assert_eq!(r.tick(), TickOutcome::Applied);
        assert!(bound(&h, "img:2"));
    }

    #[test]
    fn render_has_help_type_and_both_results() {
        let mut out = String::new();
        render(&mut out);
        for family in [
            "kubeclaw_egress_profile_reloads_total",
            "kubeclaw_egress_profile_file_rejected",
        ] {
            assert!(out.contains(&format!("# HELP {family} ")), "{out}");
            assert!(out.contains(&format!("# TYPE {family} ")), "{out}");
        }
        assert!(out.contains("# TYPE kubeclaw_egress_profile_reloads_total counter"));
        assert!(out.contains("# TYPE kubeclaw_egress_profile_file_rejected gauge"));
        assert!(out.contains("kubeclaw_egress_profile_reloads_total{result=\"applied\"} "));
        assert!(out.contains("kubeclaw_egress_profile_reloads_total{result=\"rejected\"} "));
        assert!(
            !out.contains("profile=") && !out.contains("tool="),
            "no profile or tool label: {out}"
        );
    }

    /// `kubeclaw_loop_passes_total{loop="egress_profiles_reload",result}` and `kubeclaw_loop_running` read back from the exposition.
    fn loop_metric(family: &str, labels: &str) -> u64 {
        let mut out = String::new();
        crate::supervise::render(&mut out);
        let key = format!("{family}{{loop=\"egress_profiles_reload\"{labels}}} ");
        out.lines()
            .find_map(|l| l.strip_prefix(key.as_str()))
            .map_or(0, |v| v.trim().parse::<f64>().unwrap() as u64)
    }

    /// The loop: a refused file makes its passes `failed`, a valid one `ok` and installs it; the shutdown signal ends it normally.
    #[tokio::test]
    async fn the_loop_reloads_counts_its_passes_and_ends_on_shutdown() {
        let _g = SERIAL.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profiles.json");
        std::fs::write(&path, "not json").unwrap();
        let h = EgressProfilesHandle::from(parsed(&v("img:1")));
        let (trigger, shutdown) = kubeclaw_broker::shutdown::Shutdown::channel();
        let failed = loop_metric("kubeclaw_loop_passes_total", ",result=\"failed\"");
        let ok = loop_metric("kubeclaw_loop_passes_total", ",result=\"ok\"");
        let applied = Arc::new(std::sync::Mutex::new(Vec::<Arc<EgressProfiles>>::new()));
        let seen = applied.clone();
        let on_applied = move |p: Arc<EgressProfiles>| seen.lock().unwrap().push(p);
        let join = spawn(
            path.clone(),
            h.clone(),
            Duration::from_millis(20),
            on_applied,
            shutdown,
        );
        let wait = |cond: Box<dyn Fn() -> bool + Send>| async move {
            tokio::time::timeout(Duration::from_secs(10), async {
                while !cond() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("condition never held");
        };
        wait(Box::new(move || {
            loop_metric("kubeclaw_loop_passes_total", ",result=\"failed\"") > failed
        }))
        .await;
        assert!(
            bound(&h, "img:1"),
            "a refused file keeps the last valid profiles"
        );
        std::fs::write(&path, v("img:2")).unwrap();
        let h2 = h.clone();
        wait(Box::new(move || bound(&h2, "img:2"))).await;
        wait(Box::new(move || {
            loop_metric("kubeclaw_loop_passes_total", ",result=\"ok\"") > ok
        }))
        .await;
        assert_eq!(
            applied.lock().unwrap().len(),
            1,
            "a refused file is not applied; the valid one is, once"
        );
        assert!(
            bound(
                &EgressProfilesHandle::from(applied.lock().unwrap()[0].clone()),
                "img:2"
            ),
            "it gets the installed profiles"
        );
        // An equal file (only whitespace differs) and a refused one: no call.
        let passes = |n: u64| {
            let start = loop_metric("kubeclaw_loop_passes_total", ",result=\"ok\"")
                + loop_metric("kubeclaw_loop_passes_total", ",result=\"failed\"");
            move || {
                loop_metric("kubeclaw_loop_passes_total", ",result=\"ok\"")
                    + loop_metric("kubeclaw_loop_passes_total", ",result=\"failed\"")
                    >= start + n
            }
        };
        std::fs::write(&path, format!("{}\n", v("img:2"))).unwrap();
        wait(Box::new(passes(3))).await;
        std::fs::write(&path, "not json").unwrap();
        wait(Box::new(passes(3))).await;
        assert_eq!(
            applied.lock().unwrap().len(),
            1,
            "an equal, unchanged or refused file calls nothing"
        );
        std::fs::write(&path, v("img:3")).unwrap();
        let h3 = h.clone();
        wait(Box::new(move || bound(&h3, "img:3"))).await;
        assert_eq!(
            applied.lock().unwrap().len(),
            2,
            "each applied content calls once"
        );
        assert_eq!(loop_metric("kubeclaw_loop_running", ""), 1);
        trigger.fire();
        tokio::time::timeout(Duration::from_secs(10), join)
            .await
            .expect("the loop ends on shutdown")
            .unwrap();
        assert_eq!(loop_metric("kubeclaw_loop_running", ""), 0);
        assert!(
            !crate::supervise::LoopHealth::global()
                .ended()
                .contains(&"egress_profiles_reload"),
            "a shutdown is a normal end, not a crash"
        );
    }
}
