//! Drift guard for the coordinator's test-only tick knobs (no cluster). The e2e tests derive their waits from
//! `support::ticks`, so that module must say what the overlay (e2e/manifests/kustomization.yaml) deploys, the product constants it
//! mirrors must still hold in the coordinator source, the coordinator must still parse each knob with the documented default and
//! bounds, and docs/INSTALL.md must document each knob as test-only.
mod support;

use std::path::PathBuf;

use support::ticks;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).parent().expect("e2e crate has a parent").to_path_buf()
}

fn read(rel: &str) -> String {
    std::fs::read_to_string(repo_root().join(rel)).unwrap_or_else(|e| panic!("reading {rel}: {e}"))
}

/// The `value:` of the overlay's coordinator env entry `name: <var>`; `None` when it is absent.
fn overlay_value(kustomization: &str, var: &str) -> Option<String> {
    let mut lines = kustomization.lines().map(str::trim);
    while let Some(l) = lines.next() {
        if l == format!("name: {var}") {
            let v = lines.next()?.strip_prefix("value:")?.trim().trim_matches('"').to_string();
            return Some(v);
        }
    }
    None
}

#[test]
fn the_support_constants_match_the_values_the_overlay_deploys() {
    let k = read("e2e/manifests/kustomization.yaml");
    assert_eq!(ticks::OVERLAY_TICK_SECS.len(), 3, "every tick knob is listed");
    for (var, want) in ticks::OVERLAY_TICK_SECS {
        assert_eq!(k.matches(&format!("name: {var}")).count(), 1, "{var} is set exactly once in the overlay");
        let got = overlay_value(&k, var).unwrap_or_else(|| panic!("the overlay does not set {var}"));
        assert_eq!(got, want.to_string(), "{var}: overlay {got:?} != support::ticks {want}");
    }
}

#[test]
fn the_overlay_reader_finds_a_value_and_reports_an_absent_one() {
    let k = "        value:\n          name: KUBECLAW_X\n          value: \"7\"\n";
    assert_eq!(overlay_value(k, "KUBECLAW_X").as_deref(), Some("7"));
    assert_eq!(overlay_value(k, "KUBECLAW_Y"), None);
}

/// The e2e values are short but never below the coordinator's floor, and each is shorter than the production default (otherwise
/// the knob buys nothing).
#[test]
fn the_overlay_values_are_inside_the_coordinator_bounds_and_below_the_defaults() {
    let config = read("crates/coordinator/src/config.rs");
    for (var, parser, default, max) in [
        ("KUBECLAW_HOOK_NOTICE_TICK_SECS", "parse_hook_notice_tick", "DEFAULT_HOOK_NOTICE_TICK_SECS", 60),
        ("KUBECLAW_TASK_EVENT_TICK_SECS", "parse_task_event_tick", "DEFAULT_TASK_EVENT_TICK_SECS", 60),
        ("KUBECLAW_CAPABILITY_PROBE_INTERVAL_SECS", "parse_capability_probe_interval", "DEFAULT_CAPABILITY_PROBE_INTERVAL_SECS", 300),
    ] {
        let call = format!("parse_bounded_seconds(\"{var}\", raw, {default}, 1, {max})");
        assert!(config.contains(&format!("pub fn {parser}(")) && config.contains(&call), "config.rs lost {call}");
        assert!(config.contains(&format!("std::env::var_os(\"{var}\")")), "config.rs no longer reads {var}");
        let want = ticks::OVERLAY_TICK_SECS.iter().find(|(v, _)| *v == var).unwrap().1;
        let shipped: u64 = config
            .lines()
            .find_map(|l| l.trim().strip_prefix(&format!("pub const {default}: u64 = ")))
            .and_then(|r| r.trim_end_matches(';').parse().ok())
            .unwrap_or_else(|| panic!("config.rs lost {default}"));
        assert!((1..shipped).contains(&want), "{var}: the e2e value {want} must be >= 1 and below the default {shipped}");
    }
}

/// The product constants `support::ticks` mirrors (they are not knobs): the prober's jitter and timeout and the first task-event
/// retry. A change there must change the derived waits too.
#[test]
fn the_mirrored_product_constants_still_hold() {
    let probe = read("crates/coordinator/src/capability/probe.rs");
    assert_eq!(ticks::PROBE_JITTER_PERCENT, 20);
    assert!(probe.contains("jitter: 0.2,"), "ProbeConfig::default().jitter changed: update PROBE_JITTER_PERCENT");
    assert_eq!(ticks::PROBE_TIMEOUT.as_secs(), 5);
    assert!(probe.contains("timeout: Duration::from_secs(5),"), "ProbeConfig::default().timeout changed: update PROBE_TIMEOUT");
    let lifecycle = read("crates/coordinator/src/lifecycle.rs");
    assert_eq!(ticks::TASK_EVENT_FIRST_RETRY.as_secs(), 5);
    assert!(
        lifecycle.contains("chrono::Duration::seconds((5u64 << exp).min(3600) as i64)"),
        "lifecycle::backoff changed: update TASK_EVENT_FIRST_RETRY"
    );
}

/// The derived waits keep at least one whole tick (plus margin) for every "nothing more arrives" check.
#[test]
fn the_derived_waits_cover_whole_ticks() {
    assert!(ticks::hook_notice_settle() > ticks::HOOK_NOTICE_TICK * 2, "{:?}", ticks::hook_notice_settle());
    assert_eq!(ticks::probe_max_gap(), ticks::CAPABILITY_PROBE_INTERVAL * 6 / 5);
    assert_eq!(ticks::probe_ticks(3), (ticks::probe_max_gap() + ticks::PROBE_TIMEOUT) * 3);
    assert!(ticks::TICK_POLL.max(ticks::SLOW_POLL) < ticks::HOOK_NOTICE_TICK.min(ticks::TASK_EVENT_TICK));
    // Three failed probes open the breaker: a stalled-but-healthy capability must keep its tools for well over 30 s.
    assert!(ticks::CAPABILITY_PROBE_INTERVAL.as_secs() >= 10, "a shorter probe interval trips the breaker on a busy node");
    assert!(ticks::probe_ticks(3) >= std::time::Duration::from_secs(45), "{:?}", ticks::probe_ticks(3));
}

#[test]
fn install_documents_every_tick_knob_as_test_only_with_its_default() {
    let install: String = read("docs/INSTALL.md").split_whitespace().collect::<Vec<_>>().join(" ");
    for needle in [
        "| `KUBECLAW_HOOK_NOTICE_TICK_SECS` | `10` | **Test only.**",
        "| `KUBECLAW_TASK_EVENT_TICK_SECS` | `5` | **Test only.**",
        "| `KUBECLAW_CAPABILITY_PROBE_INTERVAL_SECS` | `30` | **Test only.**",
    ] {
        assert!(install.contains(needle), "INSTALL.md does not carry: {needle}");
    }
}
