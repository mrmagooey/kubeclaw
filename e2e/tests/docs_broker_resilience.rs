//! Docs gate for broker resilience (docs/specs/2026-12-27-v2-broker-resilience.md section 8.5): INSTALL's Rust data plane limits
//! subsection, the `broker_jobs` pool and its two variables, the health bind row, the broker resources paragraph, the Envoy
//! differences and the metric row, PROJECT-STATE (the status row, the bullet, risks 126 and 496 corrected, risks 594 to 597, highest
//! 597, next 598), the changelog, the doc test list, the manifests and the chart, the figures compared with `Limits::default()`
//! in the source, and the words and identifiers the public docs avoid. No cluster: string presence in the shipped docs and
//! manifests, whitespace-normalised.
mod support_docs;
use support_docs::{
    assert_absent, assert_changelog_mentions, assert_mentions, assert_risk_exists,
    assert_table_row, highest_risk, normalise, read_norm, read_raw, repo_root,
};

const INSTALL: &str = "docs/INSTALL.md";
const STATE: &str = "docs/PROJECT-STATE.md";
const LIB: &str = "crates/broker/src/lib.rs";

/// The words are built from parts so that this file does not hold them as one literal.
fn joined(parts: &[&str]) -> String {
    parts.concat()
}

/// The text after `start` up to the next occurrence of `end` (or the end of the document).
fn between<'a>(doc: &'a str, start: &str, end: &str) -> &'a str {
    let from = doc.find(start).unwrap_or_else(|| panic!("no {start:?}"));
    let rest = &doc[from + start.len()..];
    &rest[..rest.find(end).unwrap_or(rest.len())]
}

fn rust_section(install_raw: &str) -> &str {
    between(install_raw, "### Rust data plane limits\n", "\n### ")
}

/// The raw text of risk `n` of the accepted-risks list: from its `n. **` line to the next risk or heading.
fn risk_text(state_raw: &str, n: u32) -> String {
    let start = state_raw
        .find(&format!("\n{n}. **"))
        .unwrap_or_else(|| panic!("no risk {n}"))
        + 1;
    let rest = &state_raw[start..];
    let next = format!("\n{}. **", n + 1);
    let end = rest
        .find(&next)
        .into_iter()
        .chain(rest.find("\n\n#"))
        .min()
        .unwrap_or(rest.len());
    normalise(&rest[..end])
}

/// A constant of `Limits::default()` in the source: the text of `field: <value>,` with underscores removed.
fn default_field(src: &str, field: &str) -> String {
    let at = src
        .find("impl Default for Limits")
        .expect("impl Default for Limits");
    let body = &src[at..];
    let key = format!("{field}: ");
    let from = body
        .find(&key)
        .unwrap_or_else(|| panic!("no field {field}"))
        + key.len();
    let rest = &body[from..];
    rest[..rest.find(",\n").expect("field end")].to_string()
}

fn secs(src: &str, field: &str) -> u64 {
    let v = default_field(src, field);
    v.strip_prefix("Duration::from_secs(")
        .and_then(|v| v.strip_suffix(')'))
        .unwrap_or_else(|| panic!("{field} is not Duration::from_secs(n): {v}"))
        .parse()
        .unwrap()
}

fn num(src: &str, field: &str) -> u64 {
    default_field(src, field)
        .replace('_', "")
        .parse()
        .unwrap_or_else(|_| panic!("{field} is not a number"))
}

#[test]
fn install_has_the_rust_plane_subsection_with_the_numbers_and_the_scope() {
    let raw = read_raw(INSTALL);
    assert!(
        raw.contains("\n### Rust data plane limits\n"),
        "INSTALL has the subsection"
    );
    let section = normalise(rust_section(&raw));
    assert_mentions(
        "INSTALL Rust data plane limits",
        &section,
        &[
            "These limits apply to the Rust plane (the default, `broker.dataPlane=rust`) only",
            "the Envoy plane has one of them (the header timeout, below) and none of the others",
            "per broker process",
            "decides on a request's headers before it reads any body",
            "10 s to send its request head",
            "idle with nothing in flight is closed after 60 s",
            "A request body has 60 s in all",
            "64 KiB/s, checked after the first 5 s",
            "only after 256 KiB",
            "At most 192 MiB of request bodies are held in memory at once",
            "at most 32 MiB of it",
            "reserves 8 MiB",
            "At most 4096 connections",
            "stops accepting new connections",
            "never closes an existing one",
            "`503` with the body `body budget exhausted` and `Retry-After: 1`",
            "`408` when a body misses its deadline or its rate floor",
            "a client retries with backoff",
            "At the cap new connections wait in the listen backlog for longer instead of being refused",
            "`kubeclaw_broker_body_budget_refused_total{reason}`",
            "probes keep working at the cap",
        ],
    );
}

#[test]
fn install_states_broker_memory_sizing_and_the_residual_limits() {
    let raw = read_raw(INSTALL);
    let section = normalise(rust_section(&raw));
    assert_mentions(
        "INSTALL broker memory",
        &section,
        &[
            "The budget counts declared bytes",
            "plus the catalog, the keyring and per-connection state",
            "raise `broker.resources` (chart) or patch the Deployment",
            "do not try to lower the budget, which is not configurable",
            "watch the broker's working-set memory",
            "roughly 2 x 192 MiB at a full budget",
            "a keep-alive connection that idles past 10 s and then sends a request is not reset",
            "`OOMKilled`",
            "The broker Deployment changes (probe port 9008",
            "rolls once",
        ],
    );
    assert_mentions(
        "INSTALL residual limits",
        &section,
        &[
            "A partial next request head that stalls on a pipelined connection gets the 60 s idle rule",
            "On HTTP/2, partial HEADERS are cut at 60 s",
            "closes the whole connection after the idle timeout",
            "While an HTTP/2 CONNECT tunnel is live on a connection, that connection's idle, write-stall and stalled-frame rules are lifted",
            "64 streams per connection",
            "needs a valid token and an allowed target",
            "A reader that takes more than 60 s to read a frame",
            "A static route's token is not checked again after the body window (up to 60 s)",
            "runs two decision passes (risk 597)",
            "Tokenless requests share one budget per (entry, peer address)",
            "Four or more colluding tokens can still use all of the global budget",
            "An unauthenticated pod can hold at most 512 proxy-port connection slots",
            "The `/verify` control route authenticates on its headers and only then reads its body",
            "A request head larger than 64 KiB is refused `431`",
            "At most 512 of those connections may come from one peer IP address",
            "node-level SNAT",
            "A static route's request body reservation is held until the upstream has answered its headers",
            "relies on the NetworkPolicy",
            "does not drop a connection that sends no first byte",
        ],
    );
}

#[test]
fn install_pool_text_variables_and_health_row() {
    let install = read_norm(INSTALL);
    assert_mentions(
        INSTALL,
        &install,
        &[
            "| `broker_jobs` | `GET /v1/broker/jobs/:jid` (the broker's Job registry lookup; see \"Job tokens: revocation and pod binding\") | 32 | 32 |",
            "**Which routes still use pre-auth.**",
            "verify the broker's token (a local check, no lookup) and bind it to the Job in the path before they take any permit",
            "a full pre-auth pool refuses neither route",
            "`KUBECLAW_GATEWAY_MAX_IN_FLIGHT_{LLM,MCP,MCP_NESTED,OTHER,EGRESS,BROKER_JOBS}`",
            "`KUBECLAW_GATEWAY_MAX_IN_FLIGHT_PER_CALLER_{LLM,MCP,MCP_NESTED,OTHER,EGRESS,BROKER_JOBS}`",
            "| `KUBECLAW_GATEWAY_MAX_IN_FLIGHT_BROKER_JOBS` | `32` |",
            "| `KUBECLAW_GATEWAY_MAX_IN_FLIGHT_PER_CALLER_BROKER_JOBS` | `32` |",
            "| `KUBECLAW_BROKER_HEALTH_BIND` | `0.0.0.0:9008` | Both data planes: the health-only listener",
            "so a full connection cap there cannot fail a probe",
            "A broker that cannot bind it does not start",
            "the manifests probe 9008",
            "`request_headers_timeout: 10s`",
            "`common_http_protocol_options.idle_timeout: 60s`",
            "no per-source connection limit",
            "no request-body budget",
            "no `request_timeout`",
            "| `kubeclaw_broker_body_budget_refused_total{reason}` | counter |",
            "`egress` or `broker_jobs`",
        ],
    );
    let raw = read_raw(INSTALL);
    assert_table_row(
        INSTALL,
        &raw,
        "| `KUBECLAW_GATEWAY_MAX_IN_FLIGHT_BROKER_JOBS` |",
    );
}

#[test]
fn install_resources_paragraph_names_the_broker_figures_and_the_patch() {
    let install = read_norm(INSTALL);
    assert_mentions(
        INSTALL,
        &install,
        &[
            "**The manifests declare no CPU or memory requests or limits, except on the broker.**",
            "requests of `256Mi` memory and `100m` cpu and a `1Gi` memory limit",
            "the chart value is `broker.resources`",
            "`containers: [{name: broker, resources: {requests: {memory: 512Mi}, limits: {memory: 2Gi}}}]` on `deployment/broker`",
            "| `broker` | 1 replica; requests 256Mi and 100m, limit 1Gi memory |",
        ],
    );
    assert_absent(
        INSTALL,
        &install,
        &["**The manifests declare no CPU or memory requests or limits.**"],
    );
}

#[test]
fn project_state_has_risks_593_to_596_and_the_corrections() {
    let raw = read_raw(STATE);
    for n in 594..=597 {
        assert_risk_exists(n);
        let line = risk_text(&raw, n);
        assert!(
            line.contains("(broker resilience)"),
            "risk {n} names the feature: {line}"
        );
    }
    let want: [(u32, &[&str]); 4] = [
        (
            594,
            &[
                "no per-source connection limit and no request timeout",
                "`request_headers_timeout` (10 s)",
                "`stream_idle_timeout` (300 s)",
            ],
        ),
        (
            595,
            &[
                "bounds memory, not fairness across colluding holders",
                "one identity holds at most 32 MiB",
                "per (entry, peer address)",
                "one peer address may hold at most 512 of the slots",
                "node-level SNAT",
            ],
        ),
        (
            596,
            &[
                "256Mi requested and 1Gi limit",
                "no production load was measured",
                "drops every tunnel",
            ],
        ),
        (
            597,
            &[
                "verify an ed25519 token before any permit",
                "`/verify/:entry_id` authenticates on its headers and reads its body (at most 2 MiB) only afterwards",
                "for at most 60 s",
                "a second DNS resolve and secret read",
            ],
        ),
    ];
    for (n, needles) in want {
        let line = risk_text(&raw, n);
        for needle in needles {
            assert!(
                line.contains(&normalise(needle)),
                "risk {n} lacks {needle:?}: {line}"
            );
        }
    }
    assert_eq!(
        highest_risk(&raw),
        599,
        "the highest accepted risk is 599 (scoped egress bound, docs_scoped_egress_bound.rs; 598 is the guard rewrites risk)"
    );
    assert!(
        !raw.lines().any(|l| l.starts_with("600. **")),
        "600 is the next free number"
    );
    // Risk 126 no longer says only nested calls are affected; risk 496 names the two routes' own pools.
    let r126 = risk_text(&raw, 126);
    assert_absent("risk 126", &r126, &["Only nested calls are affected"]);
    assert_mentions(
        "risk 126",
        &r126,
        &[
            "the Job registry lookup every Job token depends on",
            "have pools of their own (risk 496)",
        ],
    );
    let r496 = risk_text(&raw, 496);
    assert_mentions(
        "risk 496",
        &r496,
        &[
            "the broker's own reports have their own pools (`egress` 8 and `broker_jobs` 32, for the Job registry)",
            "Pre-auth is still shared by every route except those two",
        ],
    );
}

#[test]
fn project_state_has_the_row_and_the_bullet() {
    let raw = read_raw(STATE);
    assert_table_row(
        STATE,
        &raw,
        "| **Broker resilience against slow and oversized requests (broker resilience)** |",
    );
    assert_mentions(
        STATE,
        &read_norm(STATE),
        &[
            "docs/specs/2026-12-27-v2-broker-resilience.md",
            "highest accepted risk 597 (next is 598; risks 594 to 597, risks 126 and 496 corrected)",
            "no migration; no proto change; no new broker variable",
            "`KUBECLAW_GATEWAY_MAX_IN_FLIGHT_BROKER_JOBS`",
            "the broker Deployment rolls once",
        ],
    );
}

#[test]
fn the_changelog_doc_tests_and_gate_list_the_work() {
    assert_changelog_mentions(&[
        "`KUBECLAW_GATEWAY_MAX_IN_FLIGHT_BROKER_JOBS`",
        "`KUBECLAW_GATEWAY_MAX_IN_FLIGHT_PER_CALLER_BROKER_JOBS`",
        "`KUBECLAW_BROKER_HEALTH_BIND`",
        "port 9008",
        "`broker.resources`",
        "`body budget exhausted`",
        "`request_headers_timeout: 10s`",
        "kubeclaw_broker_body_budget_refused_total",
    ]);
    assert_mentions(
        "docs/DOC-TESTS.md",
        &read_norm("docs/DOC-TESTS.md"),
        &["`docs_broker_resilience.rs`", "risks 594-597"],
    );
    let gate = read_raw("e2e/gate/no-cluster.txt");
    assert!(
        gate.lines().any(|l| l.trim() == "docs_broker_resilience"),
        "the no-cluster list names this file"
    );
    // The cluster file is written after this docs change; once it exists the map must select it for the sources.
    if !repo_root().join("e2e/tests/broker_resilience.rs").exists() {
        return;
    }
    let map = read_raw("e2e/gate/affected.map");
    for glob in [
        "crates/broker/src/proxy*",
        "deploy/base/broker.yaml",
        "deploy/components/envoy-egress/*",
        "crates/coordinator/src/gateway/*",
        "scripts/chart/*",
        "charts/*",
    ] {
        assert!(
            map.lines()
                .any(|l| l.starts_with(&format!("{glob} ")) && l.ends_with("broker_resilience")),
            "affected.map maps {glob} to broker_resilience"
        );
    }
}

#[test]
fn the_manifests_and_the_chart_carry_the_figures() {
    let broker = read_raw("deploy/base/broker.yaml");
    assert!(
        broker
            .matches("path: /healthz\n              port: 9008")
            .count()
            == 2,
        "both broker probes target 9008"
    );
    assert!(broker.contains("containerPort: 9008"), "the health port");
    let resources =
        "requests:\n              memory: 256Mi\n              cpu: 100m\n            limits:\n              memory: 1Gi";
    assert!(broker.contains(resources), "broker resources");
    for path in [
        "crates/broker/envoy/envoy.yaml",
        "deploy/components/envoy-egress/envoy.yaml",
        "charts/kubeclaw/files/envoy.yaml",
    ] {
        assert!(
            read_raw(path).contains("request_headers_timeout: 10s"),
            "{path} carries request_headers_timeout: 10s"
        );
        assert!(
            read_raw(path).contains("idle_timeout: 60s"),
            "{path} carries the 60 s connection idle timeout"
        );
    }
    let values = read_raw("charts/kubeclaw/values.yaml");
    let at = values
        .find("  resources:\n    requests:\n      memory: 256Mi")
        .expect("values broker.resources");
    assert!(
        values[at..].starts_with("  resources:\n    requests:\n      memory: 256Mi\n      cpu: 100m\n    limits:\n      memory: 1Gi"),
        "values.yaml broker.resources"
    );
    assert_mentions(
        "chart README",
        &read_norm("charts/kubeclaw/README.md"),
        &["| `broker.resources` |"],
    );
}

#[test]
fn the_documented_figures_match_the_source_defaults() {
    let src = read_raw(LIB);
    let install = read_norm(INSTALL);
    assert_eq!(num(&src, "budget_kib"), 192 * 1024, "budget 192 MiB");
    assert_eq!(num(&src, "share_kib"), 32 * 1024, "share 32 MiB");
    assert_eq!(num(&src, "chunked_reserve_kib"), 8 * 1024, "chunked 8 MiB");
    assert_eq!(secs(&src, "body_deadline"), 60);
    assert_eq!(num(&src, "rate_floor_bytes_per_s"), 64 * 1024, "64 KiB/s");
    assert_eq!(secs(&src, "rate_floor_after"), 5);
    assert_eq!(secs(&src, "header_timeout"), 10);
    assert_eq!(secs(&src, "idle_timeout"), 60);
    assert_eq!(num(&src, "conn_cap"), 4096);
    assert_eq!(num(&src, "peer_cap"), 512);
    assert_eq!(num(&src, "h2_max_streams"), 64);
    for needle in [
        "At most 192 MiB of request bodies",
        "at most 32 MiB of it",
        "reserves 8 MiB",
        "10 s to send its request head",
        "closed after 60 s",
        "A request body has 60 s in all",
        "64 KiB/s, checked after the first 5 s",
        "At most 4096 connections",
        "At most 512 of those connections may come from one peer IP address",
        "A request head larger than 64 KiB is refused `431`",
        "64 streams per connection",
    ] {
        assert!(install.contains(needle), "INSTALL lacks {needle:?}");
    }
    // The pool defaults and the health bind.
    let permits = read_raw("crates/coordinator/src/gateway/permits.rs");
    assert!(
        permits.contains("broker_jobs: l(32, 32)"),
        "the broker_jobs pool defaults to 32 and 32"
    );
    assert!(
        read_raw("crates/broker/src/envoy/config.rs").contains("0.0.0.0:9008"),
        "the health bind defaults to 0.0.0.0:9008"
    );
}

/// The new text of this change, to scan for the words and identifiers the shipped docs avoid.
fn new_text() -> Vec<(&'static str, String)> {
    let install = read_raw(INSTALL);
    let state = read_raw(STATE);
    let log = read_raw("CHANGELOG.md");
    let mut out = vec![("install rust plane", rust_section(&install).to_string())];
    let mut risks = String::new();
    for n in [594, 595, 596, 597] {
        risks.push_str(&risk_text(&state, n));
        risks.push('\n');
    }
    out.push(("risks", risks));
    for (name, start) in [
        ("status row", "| **Broker resilience against slow"),
        ("bullet", "- **Broker resilience (`docs/specs/"),
    ] {
        let at = state.find(start).unwrap_or_else(|| panic!("no {start}"));
        out.push((name, state[at..].lines().next().unwrap().to_string()));
    }
    let from = log
        .find("- Operator change (broker, Rust data plane): the proxy port")
        .expect("changelog entry");
    out.push((
        "changelog",
        log[from..].lines().take(4).collect::<Vec<_>>().join("\n"),
    ));
    let pools = between(
        &install,
        "**Which routes still use pre-auth.**",
        "Settings (all",
    );
    out.push(("pool text", pools.to_string()));
    out
}

#[test]
fn the_new_text_avoids_the_words_identifiers_and_paths_public_docs_avoid() {
    let banned_phrases = [joined(&["por", "ter"]), joined(&["third", " ", "party"])];
    let banned_words = [
        joined(&["pro", "gramme"]),
        joined(&["cy", "cle"]),
        joined(&["cy", "cles"]),
        joined(&["ro", "und"]),
        joined(&["ro", "unds"]),
        joined(&["wa", "ve"]),
        joined(&["wa", "ves"]),
    ];
    let paths = [
        joined(&["/ho", "me/"]),
        joined(&[".super", "powers"]),
        joined(&["/t", "mp/"]),
    ];
    for (name, text) in new_text() {
        let lower = text.to_lowercase().replace('-', " ");
        for phrase in &banned_phrases {
            assert!(
                !lower.contains(phrase.as_str()),
                "{name} must not contain {phrase:?}"
            );
        }
        for p in &paths {
            assert!(
                !text.contains(p.as_str()),
                "{name} must not contain a local path: {p:?}"
            );
        }
        for token in text
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .filter(|t| !t.is_empty())
        {
            let t = token.to_lowercase();
            assert!(
                !banned_words.contains(&t),
                "{name} must not contain the word {t:?}"
            );
            let b: Vec<char> = token.chars().collect();
            assert!(
                !((b.len() == 2 || b.len() == 3)
                    && b[0].is_ascii_uppercase()
                    && b[1..].iter().all(char::is_ascii_digit)),
                "{name} must not contain the identifier {token:?}"
            );
        }
    }
}

#[test]
fn no_shipped_doc_or_manifest_carries_a_requirement_id() {
    for path in [
        INSTALL,
        STATE,
        "CHANGELOG.md",
        "docs/DOC-TESTS.md",
        "docs/ARCHITECTURE.md",
        "deploy/base/broker.yaml",
        "deploy/components/envoy-egress/broker-patch.yaml",
        "deploy/components/envoy-egress/envoy.yaml",
        "crates/broker/envoy/envoy.yaml",
        "charts/kubeclaw/values.yaml",
        "charts/kubeclaw/README.md",
        "crates/broker/src/body_budget.rs",
        "crates/broker/src/body_read.rs",
        "crates/broker/src/serve.rs",
        "crates/broker/src/proxy.rs",
        "crates/coordinator/src/gateway/permits.rs",
        "crates/coordinator/src/gateway/broker_jobs.rs",
        "crates/coordinator/src/gateway/egress_events.rs",
    ] {
        let raw = read_raw(path);
        for t in raw.split(|c: char| !c.is_ascii_alphanumeric()) {
            let digits = t.strip_prefix("BR");
            assert!(
                !digits.is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit())),
                "{path} carries the requirement id {t:?}"
            );
        }
    }
}
