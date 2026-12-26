//! Docs gate for token binding (docs/specs/2026-12-25-v2-token-binding.md section 8): the INSTALL section on Job tokens and the upgrade
//! notes for migration 0127, the two broker variables and the metric families, the architecture token table, the guide statements,
//! risks 92, 199, 212, 221 and 250 reworded and 570 to 575 added, the status row and "Current numbers", the changelog, the amended
//! target scope spec, and the constants, refusal texts and log lines the docs state compared with the source. No cluster: string
//! presence in the shipped docs, whitespace-normalised.
mod support_docs;
use support_docs::{
    assert_changelog_mentions, assert_mentions, assert_risk_exists, assert_table_row, highest_risk,
    read_norm, read_raw,
};

const INSTALL: &str = "docs/INSTALL.md";
const ARCH: &str = "docs/ARCHITECTURE.md";
const ADMIN: &str = "docs/ADMIN-API.md";
const TOOL_GUIDE: &str = "docs/tool-author-guide.md";
const CAP_GUIDE: &str = "docs/capability-author-guide.md";
const SERVER_GUIDE: &str = "docs/capability-server-guide.md";
const STATE: &str = "docs/PROJECT-STATE.md";
const SPEC: &str = "docs/specs/2026-12-25-v2-token-binding.md";
const SCOPE_SPEC: &str = "docs/specs/2026-12-24-v2-task-target-scope.md";

fn between<'a>(doc: &'a str, start: &str, end_marker: &str) -> &'a str {
    let from = doc
        .find(start)
        .unwrap_or_else(|| panic!("no section {start:?}"));
    let rest = &doc[from + start.len()..];
    &rest[..rest.find(end_marker).unwrap_or(rest.len())]
}

fn risk_line(raw: &str, n: u32) -> String {
    raw.lines()
        .find(|l| l.starts_with(&format!("{n}. **")))
        .unwrap_or_else(|| panic!("no risk {n}"))
        .to_string()
}

#[test]
fn install_has_the_job_token_section_with_its_topics() {
    let install = read_norm(INSTALL);
    let section = between(
        &install,
        "### Job tokens: revocation and pod binding",
        " ## Operating the Envoy data plane",
    );
    assert_mentions(
        "INSTALL job tokens",
        section,
        &[
            "`GET /v1/broker/jobs/<jid>`",
            "`kubeclaw-gateway` catalog entry",
            "`broker-job-query`",
            "`egress_workload`",
            "`ended_at`, `pod_ip` and `pod_uid`",
            "migration `0127`",
            "Every Job has `backoffLimit: 0`",
            "only the pod whose controller owner is the Job",
            "a live answer for 8 to 10 s",
            "an ended answer until the token's own `exp`",
            "for 1 s",
            "for 2 s",
            "at most 10,000",
            "`REGISTRY_STEP_BUDGET`",
            "at most 1.5 s in all",
            "`job_ended`",
            "`job_unknown`",
            "`peer_mismatch`",
            "`peer_unregistered`",
            "`registry_unavailable`",
            "`Retry-After: 1`",
            "A CONNECT answer has no body",
            "the pipe closes 10 to 20 s after the end",
            "On the Envoy data plane an established tunnel is not cut",
            "up to 1.5 s of the 2 s ext_authz timeout",
            "Envoy's own `403` without `Retry-After`",
            "`X-Forwarded-For`, `Forwarded` and `X-Real-IP` are never read",
            "primary `status.podIP`",
            "is always bound as in `enforce`, whatever the variable says",
            "There is no setting that relaxes it.",
            "a masquerading CNI",
            "every call of a scoped task is refused `peer_mismatch`",
            "An ended Job is refused in all three modes",
            "\"Clean\" means `outcome=\"match\"` rises",
            "`KUBECLAW_BROKER_POD_BINDING=enforce`",
            "`broker.podBinding: enforce`",
            "`broker.jobRegistryGraceSeconds`",
            "60 s by default, `0` to `900`",
            "A coordinator stop longer than the grace therefore cuts the egress",
            "`app: broker`",
            "restrict the right to create pods in that namespace to the install's operators",
            "with `-p kubeclaw-broker`",
            "`cid`",
            "`401 call_ended`",
            "is not cut when its call ends",
            "`kubeclaw_gateway_delegation_refused_total{reason=\"call_ended\"}`",
            "`tunnel_revoked job=<jid> reason=<reason> entry=<entry>`",
            "10 pages of 2000",
            "604,860 s",
            "600 s",
            "`KUBECLAW_BACKGROUND_JOB_START_SECONDS`",
        ],
    );
}

#[test]
fn install_states_the_variables_metrics_reasons_and_the_corrected_proxy_text() {
    let install = read_norm(INSTALL);
    assert_mentions(
        INSTALL,
        &install,
        &[
            "| `KUBECLAW_BROKER_POD_BINDING` | `audit` |",
            "| `KUBECLAW_BROKER_JOB_REGISTRY_GRACE_SECONDS` | `60` |",
            "Helm: `broker.podBinding`",
            "Helm: `broker.jobRegistryGraceSeconds`",
            "`kubeclaw_broker_job_token_refused_total{reason}`",
            "`kubeclaw_broker_pod_binding_total{mode,outcome}`",
            "`kubeclaw_broker_legacy_job_token_total`",
            "`kubeclaw_gateway_delegation_refused_total{reason}`",
            "`job_ended` (the token belongs to a Job that has ended)",
            "`peer_unregistered` (the Job is live but its pod is not registered yet)",
            "is refused within about 10 s of the Job's end (on the Rust plane an open tunnel is closed then; on the Envoy plane it is not)",
        ],
    );
    assert!(
        !install.contains("and expires with the Job. A CONNECT with no credential"),
        "the proxy paragraph still says the token expires with the Job"
    );
    let admin = read_norm(ADMIN);
    assert_mentions(
        ADMIN,
        &admin,
        &["`job_ended`, `job_unknown`, `registry_unavailable`, `peer_mismatch` or `peer_unregistered`"],
    );
}

#[test]
fn install_upgrade_notes_cover_migration_0127() {
    let install = read_norm(INSTALL);
    let section = between(
        &install,
        "### Upgrading to token binding (migration 0127)",
        " ### Upgrading to data governance (migration 0094)",
    );
    assert_mentions(
        "INSTALL upgrade 0127",
        section,
        &[
            "`0127_job_registry.sql`",
            "`egress_workload_live_idx`",
            "`cancel_tasks_of_conversation()`",
            "This release is a full stop in active (HA) mode",
            "Upgrade the broker first, in the same change.",
            "the old coordinator mints `broker` tokens without `jid`",
            "`kubeclaw-gateway` entry in its catalog",
            "`kubeclaw_broker_legacy_job_token_total`",
            "cancel the running background tasks before the upgrade",
            "a turn-mode delegation without `cid` is refused at verification as an invalid token (`401 invalid_token`)",
            "pre-release integration branches",
            "`broker-scoped` tokens without `jid`",
            "channel instance whose id parses as a UUID",
            "recreate that database",
            "leaves `KUBECLAW_BROKER_POD_BINDING` at `audit`",
            "scoped tasks are refused `peer_mismatch` whatever the mode",
            "An old broker cannot run beside a new coordinator",
        ],
    );
}

#[test]
fn architecture_has_the_job_token_table() {
    let arch = read_norm(ARCH);
    let section = between(&arch, "## Job tokens", " Operating detail");
    assert_mentions(
        "ARCHITECTURE job tokens",
        section,
        &[
            "| `broker` |",
            "| `broker-job` |",
            "| `broker-scoped` |",
            "| `tunnel` |",
            "| `broker-job-query` |",
            "`GET /v1/broker/jobs/:jid`",
            "`job_gate`",
            "`cid`",
            "`401 call_ended`",
            "Fail closed",
        ],
    );
}

#[test]
fn the_guides_state_the_token_and_delegation_rules() {
    let tool = read_norm(TOOL_GUIDE);
    assert_mentions(
        TOOL_GUIDE,
        &tool,
        &[
            "**The token lives with the Job.**",
            "retry a `503` with `Retry-After`",
            "`this token belongs to a job that has ended`",
            "`this token cannot be used from this pod`",
            "which is valid only while the Job is live",
        ],
    );
    assert!(
        !tool.to_lowercase().contains("expires with the job"),
        "the tool author guide still says a token expires with the Job"
    );
    let cap = read_norm(CAP_GUIDE);
    assert_mentions(
        CAP_GUIDE,
        &cap,
        &[
            "`turn_ended`, `call_ended`",
            "`call_ended` when the call this delegation was minted for has ended",
            "**A delegation lives as long as its call.**",
            "is not cut when its call ends",
            "ends sooner when the call returns",
        ],
    );
    let server = read_norm(SERVER_GUIDE);
    assert_mentions(
        SERVER_GUIDE,
        &server,
        &[
            "`call_ended`",
            "A delegation lives only as long as the call it came with",
        ],
    );
}

#[test]
fn reworded_risks_carry_the_new_text() {
    let raw = read_raw(STATE);
    let r92 = risk_line(&raw, 92);
    assert!(
        r92.contains("then every 10 s")
            && r92.contains("closed when the Job has ended")
            && r92.contains("10 to 20 s")
            && r92.contains("any pipe on the Envoy data plane is checked once"),
        "{r92}"
    );
    let r199 = risk_line(&raw, 199);
    assert!(
        r199.contains("stop with the Job, within about 10 s")
            && r199.contains("a Job started before the upgrade keeps them to its exp")
            && r199.contains("risks 571, 572, 573, 574"),
        "{r199}"
    );
    let r212 = risk_line(&raw, 212);
    assert!(
        r212.contains("bound to its call (`cid`)")
            && r212.contains("`call_ended`")
            && r212.contains("not cut")
            && r212.contains("(risk 575)"),
        "{r212}"
    );
    let r221 = risk_line(&raw, 221);
    assert!(
        r221.contains("can be revoked only through its Job or by key rotation")
            && r221.contains("legacy Job tokens")
            && r221.contains("Grants live on `svc:<cap>`"),
        "{r221}"
    );
    let r250 = risk_line(&raw, 250);
    assert!(
        r250.contains("except Job tokens")
            && r250.contains("a Job's token stops within the cache time"),
        "{r250}"
    );
    let state = read_norm(STATE);
    assert_mentions(
        STATE,
        &state,
        &[
            "(2) token echo:",
            "an echoed token is useful only while the Job runs and only from its pod",
        ],
    );
}

#[test]
fn risks_570_to_575_exist_and_name_the_feature() {
    let raw = read_raw(STATE);
    for n in 570..=575 {
        assert_risk_exists(n);
        assert!(
            risk_line(&raw, n).contains("(token binding)"),
            "risk {n} must name the feature"
        );
    }
    let r570 = risk_line(&raw, 570);
    assert!(
        r570.contains("defaults to `audit`") && r570.contains("outcome=\"mismatch\""),
        "{r570}"
    );
    let r571 = risk_line(&raw, 571);
    assert!(
        r571.contains("fail closed")
            && r571.contains("`peer_mismatch`")
            && r571.contains("primary `status.podIP`"),
        "{r571}"
    );
    let r572 = risk_line(&raw, 572);
    assert!(r572.contains("Envoy-plane tunnels are not cut"), "{r572}");
    let r573 = risk_line(&raw, 573);
    assert!(
        r573.contains("stay valid until their `exp`")
            && r573.contains("`kubeclaw_broker_legacy_job_token_total`")
            && r573.contains("UUID"),
        "{r573}"
    );
    let r574 = risk_line(&raw, 574);
    assert!(
        r574.contains("60 s by default, at most 900 s")
            && r574.contains("registry is a dependency")
            && r574.contains("`Retry-After: 1`")
            && r574.contains("1.5 s"),
        "{r574}"
    );
    let r575 = risk_line(&raw, 575);
    assert!(
        r575.contains("Two short-lived bearer tokens stay unbound")
            && r575.contains("120 s")
            && r575.contains("60 s"),
        "{r575}"
    );
    assert!(
        highest_risk(&raw) >= 575,
        "the highest accepted risk is at least 575"
    );
}

#[test]
fn the_status_row_and_current_numbers_are_updated() {
    let raw = read_raw(STATE);
    assert_table_row(
        STATE,
        &raw,
        "| **Job token binding and revocation (token binding)** |",
    );
    let state = read_norm(STATE);
    assert_mentions(
        STATE,
        &state,
        &[
            "highest migration `0127`",
            "highest accepted risk 575 (next is 576",
            "`KUBECLAW_BROKER_POD_BINDING`",
            "`KUBECLAW_BROKER_JOB_REGISTRY_GRACE_SECONDS`",
            "`kubeclaw_broker_job_token_refused_total{reason}`",
            "`kubeclaw_broker_pod_binding_total{mode,outcome}`",
            "`kubeclaw_broker_legacy_job_token_total`",
            "`kubeclaw_gateway_delegation_refused_total{reason}`",
            "no new coordinator variable",
            SPEC,
        ],
    );
}

#[test]
fn the_changelog_and_the_specs_record_the_change() {
    assert_changelog_mentions(&[
        "`GET /v1/broker/jobs/:jid`",
        "`broker-job`",
        "`jid`",
        "`cid`",
        "`call_ended`",
        "`kubeclaw_broker_job_token_refused_total{reason}`",
        "`kubeclaw_broker_pod_binding_total{mode,outcome}`",
        "`kubeclaw_broker_legacy_job_token_total`",
        "`KUBECLAW_BROKER_POD_BINDING`",
        "`KUBECLAW_BROKER_JOB_REGISTRY_GRACE_SECONDS`",
        "`broker.podBinding`",
        "`broker.jobRegistryGraceSeconds`",
        "`0127_job_registry.sql`",
        "`job_ended`",
        "`peer_unregistered`",
        "full stop",
        "broker first",
        "legacy tokens",
    ]);
    let scope = read_norm(SCOPE_SPEC);
    assert_mentions(
        SCOPE_SPEC,
        &scope,
        &[
            "Amended by `docs/specs/2026-12-25-v2-token-binding.md` (TS13:",
            "`verify` accepts `typ: \"broker\"` only without `tsc` and without `jid`",
            "`broker-job` only with `jid` and without `tsc`",
            "it is an authentication input, the broker compares it with the Job's registered pod address",
        ],
    );
    let spec = read_norm(SPEC);
    assert_mentions(
        SPEC,
        &spec,
        &[
            "Status: built;",
            "no Job-held broker token (`broker-job` or `broker-scoped`) is minted before the Job's row is live",
            "Only the pod whose controller owner is the Job (by uid) is recorded",
            "an `Ended` or `Unknown` answer clears it",
            "a 404 that persists after the re-fetches is `job_unknown`",
            "`job not registered:",
            "a job token was refused because the request has no peer address",
        ],
    );
}

fn source(rel: &str) -> String {
    read_raw(rel)
}

/// The expression assigned to `const NAME` in `src` (text between `=` and `;`).
fn const_expr(src: &str, name: &str) -> String {
    let at = src
        .find(&format!("const {name}:"))
        .unwrap_or_else(|| panic!("no const {name}"));
    let rest = &src[at..];
    let eq = rest.find('=').expect("=") + 1;
    let end = rest.find(';').expect(";");
    rest[eq..end].trim().to_string()
}

/// The first integer inside the parentheses (or the whole expression) of a const expression, underscores removed.
fn const_number(src: &str, name: &str) -> u64 {
    let e = const_expr(src, name);
    let digits: String = e
        .split(['(', ')'])
        .find(|p| p.chars().any(|c| c.is_ascii_digit()) && !p.contains("Duration"))
        .unwrap_or(&e)
        .chars()
        .filter(|c| c.is_ascii_digit())
        .collect();
    digits.parse().unwrap_or_else(|_| panic!("{name}: {e}"))
}

fn thousands(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

#[test]
fn numbers_in_the_docs_are_read_from_the_source() {
    let install = read_norm(INSTALL);
    let reg = source("crates/broker/src/job_registry.rs");
    let step_ms = const_number(&reg, "REGISTRY_STEP_BUDGET");
    let secs = format!("{}.{} s", step_ms / 1000, (step_ms % 1000) / 100);
    assert!(
        install.contains(&format!("at most {secs} in all")),
        "{secs}"
    );
    let entries = thousands(const_number(&reg, "MAX_ENTRIES"));
    assert!(install.contains(&format!("at most {entries}")), "{entries}");
    let grace = const_number(&reg, "DEFAULT_GRACE_SECS");
    let max = const_number(&reg, "MAX_GRACE_SECS");
    assert!(
        install.contains(&format!("{grace} s by default, `0` to `{max}`")),
        "{grace} {max}"
    );
    assert!(install.contains(&format!(
        "| `KUBECLAW_BROKER_JOB_REGISTRY_GRACE_SECONDS` | `{grace}` |"
    )));
    let short = const_number(&reg, "SHORT_TTL");
    let unavailable = const_number(&reg, "UNAVAILABLE_TTL");
    assert!(
        install.contains(&format!("for {short} s"))
            && install.contains(&format!("for {unavailable} s"))
    );
    let recheck = const_number(&source("crates/broker/src/connect.rs"), "TUNNEL_RECHECK");
    assert!(
        install.contains(&format!("asks the same cache every {recheck} s")),
        "{recheck}"
    );
    let sweep = source("crates/coordinator/src/task/job_registry_sweep.rs");
    let expired = thousands(const_number(&sweep, "EXPIRED_AGE"));
    assert!(install.contains(&format!("{expired} s")), "{expired}");
    assert!(install.contains(&format!("every {} s", const_number(&sweep, "EVERY"))));
    assert!(install.contains(&format!("bounded to {} s", const_number(&sweep, "BUDGET"))));
    assert!(install.contains(&format!(
        "larger of {} s",
        const_number(&sweep, "ORPHAN_AGE")
    )));
    let batch = const_number(&source("crates/store/src/egress.rs"), "MAX_END_BATCH");
    assert!(install.contains(&format!("at most {batch} rows per statement")));
    let warn = const_number(&source("crates/broker/src/decision/job.rs"), "WARN_WINDOW");
    assert!(
        install.contains(&format!("once per Job every {warn} s")),
        "{warn}"
    );
    let state = read_norm(STATE);
    assert!(state.contains(&format!("{grace} s by default, at most {max} s")));
    assert!(state.contains(&format!("every {recheck} s")));
}

#[test]
fn constants_in_the_docs_match_the_source() {
    let reg = source("crates/broker/src/job_registry.rs");
    for needle in [
        "pub const REGISTRY_STEP_BUDGET: Duration = Duration::from_millis(1500);",
        "pub const FIRST_TIMEOUT: Duration = Duration::from_secs(1);",
        "pub const REFETCH_TIMEOUT: Duration = Duration::from_millis(500);",
        "pub const MAX_ENTRIES: usize = 10_000;",
        "pub const SHORT_TTL: Duration = Duration::from_secs(1);",
        "pub const UNAVAILABLE_TTL: Duration = Duration::from_secs(2);",
        "pub const DEFAULT_GRACE_SECS: u64 = 60;",
        "pub const MAX_GRACE_SECS: u64 = 900;",
        "const GRACE_VAR: &str = \"KUBECLAW_BROKER_JOB_REGISTRY_GRACE_SECONDS\";",
    ] {
        assert!(reg.contains(needle), "job_registry.rs lost {needle}");
    }
    assert!(source("crates/broker/src/connect.rs")
        .contains("pub(crate) const TUNNEL_RECHECK: Duration = Duration::from_secs(10);"));
    let sweep = source("crates/coordinator/src/task/job_registry_sweep.rs");
    for needle in [
        "pub const EVERY: Duration = Duration::from_secs(30);",
        "pub const BUDGET: Duration = Duration::from_secs(25);",
        "pub const ORPHAN_AGE: Duration = Duration::from_secs(600);",
        "pub const EXPIRED_AGE: Duration = Duration::from_secs(604_860);",
    ] {
        assert!(
            sweep.contains(needle),
            "job_registry_sweep.rs lost {needle}"
        );
    }
    assert!(source("crates/store/src/egress.rs").contains("pub const MAX_END_BATCH: usize = 500;"));
    assert!(source("crates/store/src/retention.rs").contains("interval '604860 seconds'"));
    let tool_jobs = source("crates/coordinator/src/jobs/k8s/tool_jobs.rs");
    assert!(
        tool_jobs.contains("const PAGE: u32 = 2000;")
            && tool_jobs.contains("const MAX_PAGES: usize = 10;")
    );
    let recorder = source("crates/coordinator/src/jobs/k8s/pod_record.rs");
    assert!(
        recorder.contains("250"),
        "the pod recorder no longer polls every 250 ms"
    );
    // The shipped Envoy configurations keep the 2 s ext_authz timeout the docs state.
    for rel in [
        "crates/broker/envoy/envoy.yaml",
        "deploy/components/envoy-egress/envoy.yaml",
        "charts/kubeclaw/files/envoy.yaml",
    ] {
        let y = source(rel);
        assert!(
            y.contains("timeout: 2s"),
            "{rel} lost the 2 s ext_authz timeout"
        );
        assert!(
            y.contains("failure_mode_allow: false"),
            "{rel} lost failure_mode_allow: false"
        );
    }
    let m = source("crates/store/migrations/0127_job_registry.sql");
    for needle in [
        "ended_at",
        "pod_ip",
        "pod_uid",
        "egress_workload_live_idx",
        "cancel_tasks_of_conversation",
    ] {
        assert!(m.contains(needle), "migration 0127 lost {needle}");
    }
}

#[test]
fn refusal_texts_log_lines_and_metrics_match_the_source() {
    let job = source("crates/broker/src/decision/job.rs");
    let install = read_norm(INSTALL);
    for text in [
        "this token belongs to a job that has ended",
        "this token belongs to a job the platform does not know",
        "this token cannot be used from this pod",
        "this job's pod is not registered yet; retry",
        "the job registry is unavailable; retry",
    ] {
        assert!(
            job.contains(&format!("\"{text}\"")),
            "decision/job.rs lost {text:?}"
        );
        assert!(
            install.contains(&format!("`{text}`")),
            "INSTALL lost {text:?}"
        );
    }
    for line in [
        "no job registry URL: the catalog has no kubeclaw-gateway entry; job tokens are refused until it has one",
        "job registry at {url}; pod binding {}; stale grace {} s",
        "kubeclaw-broker: pod binding (audit): job {jid} presented from {}, registered {registered}; allowed",
        "a job token was refused because the request has no peer address; the data plane or the",
    ] {
        assert!(job.contains(line), "decision/job.rs lost the log line {line:?}");
    }
    for line in [
        "no job registry URL: the catalog has no kubeclaw-gateway entry; job tokens are refused until it has one",
        "a job token was refused because the request has no peer address; the data plane or the network hides pod addresses",
        "pod binding (audit): job <jid> presented from <peer>, registered <address>; allowed",
    ] {
        assert!(install.contains(line), "INSTALL lost the log line {line:?}");
    }
    assert!(source("crates/broker/src/connect.rs")
        .contains("kubeclaw-broker: tunnel_revoked job={} reason={} entry={entry}"));
    assert!(source("crates/coordinator/src/gateway/error.rs")
        .contains("call_ended: the call this token was issued for has ended"));
    let broker_metrics = source("crates/broker/src/metrics.rs");
    for metric in [
        "kubeclaw_broker_job_token_refused_total",
        "kubeclaw_broker_pod_binding_total",
        "kubeclaw_broker_legacy_job_token_total",
    ] {
        assert!(
            broker_metrics.contains(metric),
            "{metric} is not registered in the broker"
        );
        assert!(install.contains(metric), "INSTALL lost {metric}");
    }
    assert!(source("crates/coordinator/src/gateway/metrics.rs")
        .contains("kubeclaw_gateway_delegation_refused_total"));
    assert!(source("crates/coordinator/src/jobs/k8s/pod_record.rs")
        .contains("the job's pod address could not be recorded; the job is not started"));
    assert!(source("crates/coordinator/src/task/job_registry_sweep.rs")
        .contains("the job registry sweep ended {} rows"));
    assert!(source("crates/coordinator/src/jobs/k8s/foreground.rs")
        .contains("ending a job's registry row failed after 3 attempts; the sweep ends it"));
    // The chart's install note matches the spec's text.
    assert!(source("charts/kubeclaw/templates/_helpers.tpl")
        .contains("scoped tasks are always bound to their pod, other job tokens only when it is"));
}
