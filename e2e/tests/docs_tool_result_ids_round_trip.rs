//! Docs gate for the tool result ids and the round-trip limit End (docs/specs/2026-12-30-v2-tool-result-ids-and-round-trip-limit.md):
//! the `capability` and `raw_tool` members of `on_tool_result` in the author guide (the "What you receive" sentences, the nested
//! exception, the C17 sample) compared with the published schema, the `turn_round_trip_limit` code in the channel guide, INSTALL and
//! the coordinator source, the four porting notes (two gates on a `cidr` target, `host` against `cidr` targets, redaction markers,
//! the API server's port and capability DNS) in both guides, PROJECT-STATE (status row, "Current numbers", two risks), the changelog,
//! the doc test list, the gate lists and the words the public docs avoid. No cluster: string presence in the shipped docs,
//! whitespace-normalised.
mod support_docs;
use support_docs::{
    assert_mentions, assert_table_row, highest_risk, normalise, read_norm, read_raw, risk_exists,
};

const GUIDE: &str = "docs/capability-author-guide.md";
const INSTALL: &str = "docs/INSTALL.md";
const CHANNEL: &str = "docs/channel-adapter-guide.md";
const STATE: &str = "docs/PROJECT-STATE.md";
const SCHEMA: &str = "crates/proto/schemas/hook-on-tool-result-args.schema.json";
const TURN: &str = "crates/coordinator/src/turn/mod.rs";
const ROW_TITLE: &str = "| **Tool result ids and the round-trip limit End** |";
const BULLET: &str = "- **Tool result ids and the round-trip limit End (";
const RISK_615: &str = "615. **A guard that inferred a nested call from `capability` now misreads native results (tool result ids).**";
const RISK_616: &str = "616. **The round-trip limit End names tasks from a read made as the turn ends (round-trip limit).**";

const RESULT_SENTENCE: &str = r##"A capability tool's result (`source: "capability"`) also carries `capability` and `raw_tool`, the pair `on_tool_call` sent for the call, and a background task's result (`source: "task"`) carries them when the task was started by a capability tool that the task row recorded; on the native path the call and its result share `kubeclaw/tool_use_id`, which is how you join the two phases (a task's result has its own id)."##;
const NESTED_EXCEPTION: &str =
    "these members appear only then (`capability` and `raw_tool` excepted, see above)";
const PRESENT_AS_ON_EVERY: &str = "`capability` and `raw_tool` (the callee and the tool as it lists it) are present as on every capability result.";
const CHANNEL_ROW: &str = "| `turn_round_trip_limit` | the turn reached its limit of 25 model and tool round trips and stopped; the message says so and names the background tasks it started that are still running | yes |";
const INSTALL_BULLET: &str = "- **The round-trip limit** (fixed, 25 model calls with their tool batches per turn): a turn that reaches it ends with `turn_round_trip_limit` and the fixed message, which names the turn's background tasks that are still running; it logs `turn stopped at the round-trip limit` (a `warn` line with the turn id, `limit` and `background_tasks`). Tasks keep running and deliver as usual. A subagent run has its own limit (`max_iterations`) and ends with a report instead.";
const CHANGELOG_LINES: [&str; 3] = [
    "`kubeclaw.on_tool_result` arguments: `capability` and `raw_tool` on every capability tool result and on a capability task's result that recorded its tool; the schema requires them with `source: \"capability\"`, allows them with `source: \"task\"`, and no longer ties them to `turn_kind: \"gateway\"`; a guard that took `capability` as the mark of a nested call must read `turn_kind`.",
    "Channel wire: a turn stopped at the round-trip limit ends with `turn_round_trip_limit` and a fixed message naming its running background tasks, instead of `turn_error` with the generic text.",
    "Conformance (capability): the C17 `on_tool_result` sample carries `capability` and `raw_tool`.",
];

const TWO_GATES_GUIDE: &str = r##"Two gates decide a `cidr` target, and they belong to different people. The operator's gate: with per-task network policies on, `KUBECLAW_TASK_NETWORK_POLICY_ALLOW_CIDRS` (empty by default) must cover the target and `KUBECLAW_TASK_NETWORK_POLICY_DENY_CIDRS` must not. Your gate: the target scope you send, which the broker applies to every call of the task's runs. A `cidr` target outside the operator's list fails every start that sends it, before the run makes its first tool call, with `400 target_scope_invalid: cidr target <net> is not inside a range the operator allows for task scopes`; it reads like a fault in your scope, but only the operator can fix it. The message tells them apart: `is not inside a range the operator allows` and `lies inside a range the operator keeps out of task scopes` are the operator's lists, and any other `target_scope_invalid` message names a problem in the scope you sent."##;
const TWO_GATES_RECIPE: &str = r##"- **Every start is `400 target_scope_invalid`.** If the message says `is not inside a range the operator allows for task scopes`, your scope is fine and the operator's allow-list lacks the range (5q, "The target scope"); ask for it, or use `host` targets where a broker-mediated tool is enough."##;
const TWO_GATES_INSTALL: &str = r##"The list is the first of two gates on a `cidr` target; the second is the task's own target scope, which the capability writes. A scope that names a `cidr` target outside this list fails at every start, before its run's first tool call, with the `target_scope_invalid` text above, and the capability's author sees what looks like an error in their scope: when an author reports one, check this list first."##;
const HOST_CIDR_GUIDE: &str = r##"`host` and `cidr` targets reach different things. A broker-mediated call (a capability or registry tool through the broker, a sandbox on the broker network) is admitted by a `host` target for the name and every address it resolves to, and by a `cidr` target for an address inside it. A profile pod (a registry tool with an egress profile, or a sandbox of network `profile`, which run only with per-task network policies on) gets direct TCP only to the `cidr` targets: a `host` target opens no path from it to the target (the pod keeps only what every scoped pod keeps, the broker and the restricted resolver, and cluster DNS on port 53 when its profile asks for cluster DNS). So a target that a profile pod must reach needs a `cidr` target, a `/32` for one address, which the operator's allow-list covers and the deny ranges do not; when the same host is also called through the broker, keep a `host` target for it as well. A scope never reopens an address the broker refuses (the cluster's own ranges, loopback, link-local, the API server, and private space that a `public` entry or a dynamic service does not allow): that is the operator's catalog. For example: `{"targets": [{"host": "app.internal.example", "ports": [443]}, {"cidr": "10.20.30.5/32", "ports": [443]}]}`."##;
const HOST_CIDR_INSTALL: &str = r##"A `host` target does not reach a profile pod: the per-task policy is built from the `cidr` targets only. An engine that runs a profile sandbox against an address therefore needs a `cidr` target for it (inside `KUBECLAW_TASK_NETWORK_POLICY_ALLOW_CIDRS`, outside the deny ranges), usually next to a `host` target for its broker-mediated tools. A target scope never widens the broker's own address filter: a name that resolves to an address the broker refuses stays refused whatever the scope says."##;
const REDACTION_GUIDE: &str = r##"A redaction is in place: only the matched text is replaced, and the rest of the line, the block and the result stay. A line that contains `[redacted]` or `[redacted: <label>]` is therefore not what your tool returned. Do not quote such a line back as evidence, compare it with an original or parse it as your own output; keep the original in your own store if you need it. The `on_tool_result` guards, the model, the channel, the activity stream and the task row all see the redacted text."##;
const REDACTION_INSTALL: &str = r##"A redaction is in place: the rest of the result is kept, so a quoted line that contains the marker is the filtered text, not the tool's output. Tell the authors of capabilities that check evidence against their tools' output which tools your rules name."##;
const API_PORT_INSTALL: &str = r##"**The API server's port.** The chart lets the coordinator and the two resolvers reach the API server through two rules: a NetworkPolicy rule for TCP 443 to `network.kubeAPIServerIP` (the `kubernetes` Service address) and a CiliumNetworkPolicy rule to the entity `kube-apiserver`, which names no port. A policy is applied after the Service address is translated to the API server's own address and port (8443 on minikube, 6443 on kubeadm clusters, 443 on most managed clusters), so the entity rule is the one that admits the connection, and the port is not a chart value. A capability chart of your own that calls the Kubernetes API needs the same: egress to the API server's real address and port (`kubectl get endpointslice -l kubernetes.io/service-name=kubernetes`) or, on Cilium, `toEntities: [kube-apiserver]`. A rule for 443 to the Service address alone is not enough. The chart renders no capability workload, so it has no `dnsConfig` or `hostAliases` values for one: those are fields of the capability chart's own pod spec (author guide 5h, "The network")."##;
const API_PORT_GUIDE: &str = r##"If your capability calls the Kubernetes API, add egress to the API server's real address and port to your policy: Kubernetes applies the policy after the `kubernetes` Service address is translated, so the port is the API server's own (8443 on minikube, 6443 on kubeadm, 443 on most managed clusters; `kubectl get endpointslice -l kubernetes.io/service-name=kubernetes`), or on Cilium use `toEntities: [kube-apiserver]`. KubeClaw's chart does not deploy your pod, so `dnsPolicy`, `dnsConfig` and `hostAliases` are yours to set in your own chart: a pod whose resolver cannot see cluster DNS sets `dnsConfig.nameservers` (and admits that resolver in its egress policy; the reference policy admits `kube-dns` on port 53 only), or pins names with `hostAliases`. A name you pin is resolved by your pod only: a call through the broker is resolved by the broker, which never reads your pod's resolver or hosts file."##;

/// The words are built from parts so that this file does not hold them as one literal.
fn joined(parts: &[&str]) -> String {
    parts.concat()
}

fn line_starting<'a>(raw: &'a str, prefix: &str) -> &'a str {
    raw.lines()
        .find(|l| l.starts_with(prefix))
        .unwrap_or_else(|| panic!("no line starting {prefix:?}"))
}

fn changelog_changed(log: &str) -> String {
    let from = log.find("## [Unreleased]").expect("Unreleased");
    let rest = &log[from + 5..];
    let to = rest.find("\n## [").unwrap_or(rest.len());
    let unreleased = &rest[..to];
    let at = unreleased.find("\n### Changed\n").expect("Changed");
    let tail = &unreleased[at + 1..];
    let end = tail[4..].find("\n### ").map_or(tail.len(), |e| e + 4);
    normalise(&tail[..end])
}

/// The branch of an `if`/`else` chain that carries `if.properties.source.const == value`.
fn source_branch<'a>(node: &'a serde_json::Value, value: &str) -> Option<&'a serde_json::Value> {
    let is_branch = node
        .pointer("/if/properties/source/const")
        .and_then(|v| v.as_str())
        == Some(value);
    if is_branch {
        return Some(node);
    }
    node.get("else").and_then(|e| source_branch(e, value))
}

fn required_names(node: &serde_json::Value) -> Vec<String> {
    node.as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn the_result_members_are_documented_and_match_the_schema() {
    let guide = read_raw(GUIDE);
    let norm = normalise(&guide);
    assert_mentions(
        GUIDE,
        &norm,
        &[
            RESULT_SENTENCE,
            NESTED_EXCEPTION,
            PRESENT_AS_ON_EVERY,
            "A nested result has no `kubeclaw/tool_use_id`.",
        ],
    );
    // The C17 row's `on_tool_result` sample carries both members.
    assert_table_row(GUIDE, &guide, "| C17 |");
    let c17 = normalise(line_starting(&guide, "| C17 |"));
    let from = c17
        .find("for `on_tool_result` `{")
        .expect("on_tool_result sample");
    let sample = &c17[from..];
    let sample = &sample[..sample.find("}`").expect("sample end")];
    assert!(sample.contains("\"capability\""), "{sample}");
    assert!(sample.contains("\"raw_tool\""), "{sample}");

    // The schema, walked rather than matched as text: both members are required for `capability`, allowed for `task`
    // and forbidden for every other source.
    let schema: serde_json::Value =
        serde_json::from_str(&read_raw(SCHEMA)).expect("schema is JSON");
    let capability = schema["allOf"]
        .as_array()
        .expect("allOf")
        .iter()
        .find_map(|b| source_branch(b, "capability"))
        .expect("a branch for source capability");
    let required = required_names(&capability["then"]["required"]);
    assert!(
        required.contains(&"capability".to_string()) && required.contains(&"raw_tool".to_string()),
        "capability results require both members: {required:?}"
    );
    let task = source_branch(&capability["else"], "task").expect("a branch for source task");
    assert!(
        task.get("then").is_none(),
        "a task result may omit the pair"
    );
    let forbidden: Vec<String> = task["else"]["not"]["anyOf"]
        .as_array()
        .expect("the forbidding branch")
        .iter()
        .flat_map(|b| required_names(&b["required"]))
        .collect();
    assert!(
        forbidden.contains(&"capability".to_string())
            && forbidden.contains(&"raw_tool".to_string()),
        "other sources forbid both members: {forbidden:?}"
    );
    for member in ["capability", "raw_tool"] {
        assert!(
            schema["properties"][member].is_object(),
            "{member} is a declared property"
        );
    }
}

#[test]
fn the_round_trip_limit_code_is_documented() {
    let channel = read_raw(CHANNEL);
    assert_table_row(CHANNEL, &channel, "| `turn_round_trip_limit` |");
    assert_mentions(CHANNEL, &normalise(&channel), &[CHANNEL_ROW]);
    assert_mentions(INSTALL, &read_norm(INSTALL), &[INSTALL_BULLET]);
    let turn = read_raw(TURN);
    assert!(
        turn.contains("\"turn_round_trip_limit\""),
        "the code constant"
    );
    assert!(
        turn.contains("this turn stopped at its limit of "),
        "the fixed message"
    );
    assert!(
        turn.contains("turn stopped at the round-trip limit"),
        "the log line"
    );
}

#[test]
fn the_porting_notes_are_in_both_guides() {
    let guide = read_norm(GUIDE);
    assert_mentions(
        GUIDE,
        &guide,
        &[
            TWO_GATES_GUIDE,
            TWO_GATES_RECIPE,
            HOST_CIDR_GUIDE,
            REDACTION_GUIDE,
            API_PORT_GUIDE,
        ],
    );
    let install = read_norm(INSTALL);
    assert_mentions(
        INSTALL,
        &install,
        &[
            TWO_GATES_INSTALL,
            HOST_CIDR_INSTALL,
            REDACTION_INSTALL,
            API_PORT_INSTALL,
        ],
    );
    // The texts quote the source: the two range refusals, the redaction markers and the chart's API server rules.
    let runs = read_raw("crates/coordinator/src/gateway/agent_runs.rs");
    assert!(runs.contains("is not inside a range the operator allows for task scopes"));
    assert!(runs.contains("lies inside a range the operator keeps out of task scopes"));
    let snapshot = read_raw("crates/coordinator/src/output_rules/snapshot.rs");
    assert!(snapshot.contains("[redacted: {l}]") && snapshot.contains("\"[redacted]\""));
    let policies = read_raw("charts/kubeclaw/templates/networkpolicies.yaml");
    assert!(policies.contains(".Values.network.kubeAPIServerIP"));
    let cilium = read_raw("charts/kubeclaw/templates/ciliumnetworkpolicies.yaml");
    assert!(cilium.contains("- kube-apiserver"));
}

#[test]
fn project_state_changelog_and_lists() {
    let raw = read_raw(STATE);
    let row = normalise(line_starting(&raw, ROW_TITLE));
    assert_mentions(
        "status row",
        &row,
        &[
            "`docs/specs/2026-12-30-v2-tool-result-ids-and-round-trip-limit.md`",
            "`turn_round_trip_limit`",
            "`crates/coordinator/src/turn/body.rs`",
            "`e2e/tests/docs_tool_result_ids_round_trip.rs`",
            "and integration binaries pass; the two cluster cases are compile-checked",
        ],
    );
    let bullet = normalise(line_starting(&raw, BULLET));
    assert_mentions(
        "bullet",
        &bullet,
        &[
            "no migration; no new environment variable, metric, RBAC rule, network rule, chart value or route; one wire error code (`turn_round_trip_limit`); `capability` and `raw_tool` on every capability tool result's guard input; two accepted risks (615, 616); highest accepted risk 616 (next is 617).",
        ],
    );
    assert!(
        raw.lines().any(|l| l.starts_with(RISK_615)),
        "risk 615 heading"
    );
    assert!(
        raw.lines().any(|l| l.starts_with(RISK_616)),
        "risk 616 heading"
    );
    assert!(risk_exists(&raw, 614) && risk_exists(&raw, 615) && risk_exists(&raw, 616));
    assert!(highest_risk(&raw) >= 616, "no accepted risk is removed");

    let changed = changelog_changed(&read_raw("CHANGELOG.md"));
    assert_mentions("Changed", &changed, &CHANGELOG_LINES);
    assert_mentions(
        "docs/DOC-TESTS.md",
        &read_norm("docs/DOC-TESTS.md"),
        &[
            "`docs_tool_result_ids_round_trip.rs`",
            "the C17 sample",
            "risks 615 and 616 by their exact headings",
        ],
    );
    assert!(
        read_raw("e2e/gate/no-cluster.txt")
            .lines()
            .any(|l| l.trim() == "docs_tool_result_ids_round_trip"),
        "docs_tool_result_ids_round_trip is a no-cluster file"
    );
    assert!(
        read_raw("e2e/gate/baseline-durations.txt")
            .lines()
            .any(|l| l.split_whitespace().nth(1) == Some("docs_tool_result_ids_round_trip")),
        "the baseline durations list docs_tool_result_ids_round_trip"
    );
}

#[test]
fn no_avoided_words_in_the_new_text() {
    let state = read_raw(STATE);
    let texts: Vec<(&str, String)> = vec![
        ("status row", line_starting(&state, ROW_TITLE).to_string()),
        ("bullet", line_starting(&state, BULLET).to_string()),
        ("risk 615", line_starting(&state, "615. **").to_string()),
        ("risk 616", line_starting(&state, "616. **").to_string()),
        ("guide sentence", RESULT_SENTENCE.to_string()),
        ("channel row", CHANNEL_ROW.to_string()),
        ("install bullet", INSTALL_BULLET.to_string()),
        ("changelog", CHANGELOG_LINES.join("\n")),
        (
            "two gates",
            [TWO_GATES_GUIDE, TWO_GATES_RECIPE, TWO_GATES_INSTALL].join("\n"),
        ),
        (
            "host and cidr",
            [HOST_CIDR_GUIDE, HOST_CIDR_INSTALL].join("\n"),
        ),
        ("redaction", [REDACTION_GUIDE, REDACTION_INSTALL].join("\n")),
        (
            "api server port",
            [API_PORT_GUIDE, API_PORT_INSTALL].join("\n"),
        ),
    ];
    let banned_words = [
        joined(&["pro", "gramme"]),
        joined(&["cy", "cle"]),
        joined(&["cy", "cles"]),
        joined(&["wa", "ve"]),
        joined(&["wa", "ves"]),
    ];
    let paths = [
        joined(&["/ho", "me/"]),
        joined(&[".super", "powers"]),
        joined(&["/t", "mp/"]),
        joined(&["feat", "/board"]),
        joined(&["kc-", "boardfixes"]),
    ];
    let prefixes = [
        joined(&["D", "L"]),
        joined(&["R", "L"]),
        joined(&["T", "R"]),
    ];
    for (name, text) in texts {
        assert!(!text.trim().is_empty(), "{name} is empty");
        for p in &paths {
            assert!(!text.contains(p.as_str()), "{name}: {p:?}");
        }
        for token in text
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .filter(|t| !t.is_empty())
        {
            let t = token.to_lowercase();
            assert!(!banned_words.contains(&t), "{name}: the word {t:?}");
            let is_id = prefixes.iter().any(|p| {
                token.strip_prefix(p.as_str()).is_some_and(|d| {
                    !d.is_empty() && d.len() <= 2 && d.bytes().all(|b| b.is_ascii_digit())
                })
            });
            assert!(!is_id, "{name}: the identifier {token:?}");
        }
    }
}
