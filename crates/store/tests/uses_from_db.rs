//! `uses_from_db` fails closed on a malformed JSONB and says so (warn!), and
//! `Uses` rejects unknown keys so a typo'd key cannot silently read as
//! "declares nothing" without a log line.

use std::sync::{Arc, Mutex};

use kubeclaw_store::registry::{uses_from_db, AgentUse, ScopedAgentUse, Uses};

#[derive(Clone, Default)]
struct CapturingWriter(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for CapturingWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CapturingWriter {
    type Writer = CapturingWriter;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

/// Run `uses_from_db` under a capturing subscriber; return (result, log).
fn decode(value: serde_json::Value) -> (Uses, String) {
    let buf = CapturingWriter::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(buf.clone())
        .with_ansi(false)
        .finish();
    let uses =
        tracing::subscriber::with_default(subscriber, || uses_from_db("tool", "victim", value));
    let log = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
    (uses, log)
}

#[test]
fn a_valid_value_decodes_without_a_warning() {
    // Positive control: capture is live only if a bad value (below) logs;
    // here the good value must log nothing and round-trip.
    let (uses, log) = decode(serde_json::json!({"llm": true, "capabilities": ["x"]}));
    assert_eq!(
        uses,
        Uses {
            llm: true,
            capabilities: vec!["x".to_string()],
            ..Default::default()
        }
    );
    assert!(!log.contains("malformed uses JSONB"), "{log}");
}

#[test]
fn a_malformed_value_fails_closed_and_warns() {
    let (uses, log) = decode(serde_json::json!("garbage"));
    assert_eq!(uses, Uses::default(), "must fail closed");
    assert!(
        log.contains("WARN") && log.contains("malformed uses JSONB"),
        "expected a warn!, got: {log:?}"
    );
    assert!(
        log.contains("victim") && log.contains("manifest_kind"),
        "the warn must identify the manifest: {log:?}"
    );
}

#[test]
fn an_unknown_key_is_malformed_not_silently_dropped() {
    // `llm: true` alongside a typo'd key: without deny_unknown_fields this
    // decodes to llm=true and the typo is invisible; with it the whole value
    // is refused (fail closed, declares nothing) and logged.
    let (uses, log) = decode(serde_json::json!({"llm": true, "capabilites": ["x"]}));
    assert_eq!(uses, Uses::default());
    assert!(
        log.contains("malformed uses JSONB") && log.contains("capabilites"),
        "the warn must name the unknown key: {log:?}"
    );
}

#[test]
fn embeddings_defaults_false_is_omitted_when_false_and_present_when_true() {
    let (uses, log) = decode(serde_json::json!({"llm": false, "capabilities": []}));
    assert!(
        !uses.embeddings && uses.is_empty() && !log.contains("malformed"),
        "{log}"
    );
    assert_eq!(
        serde_json::to_value(&uses).unwrap(),
        serde_json::json!({"llm": false, "capabilities": []}),
        "an undeclared embeddings flag adds NOTHING to the serialised JSONB (R14)"
    );
    let (on, log) = decode(serde_json::json!({"embeddings": true}));
    assert!(
        on.embeddings && !on.llm && !on.is_empty() && !log.contains("malformed"),
        "{log}"
    );
    assert_eq!(
        serde_json::to_value(&on).unwrap(),
        serde_json::json!({"llm": false, "embeddings": true, "capabilities": []})
    );
    // fail-closed posture is unchanged: an unknown key still declares nothing, with a warn
    let (unknown, log) = decode(serde_json::json!({"embeddings": true, "image_generation": true}));
    assert_eq!(unknown, Uses::default());
    assert!(log.contains("malformed uses JSONB"), "{log}");
}

#[test]
fn chat_defaults_false_is_omitted_when_false_and_present_when_true() {
    let (uses, log) = decode(serde_json::json!({"llm": false, "capabilities": []}));
    assert!(
        !uses.chat && uses.is_empty() && !log.contains("malformed"),
        "{log}"
    );
    assert_eq!(
        serde_json::to_value(&uses).unwrap(),
        serde_json::json!({"llm": false, "capabilities": []}),
        "an undeclared chat flag adds NOTHING to the serialised JSONB"
    );
    let (on, log) = decode(serde_json::json!({"chat": true}));
    assert!(
        on.chat && !on.llm && !on.embeddings && !on.is_empty() && !log.contains("malformed"),
        "{log}"
    );
    assert_eq!(
        serde_json::to_value(&on).unwrap(),
        serde_json::json!({"llm": false, "chat": true, "capabilities": []})
    );
    // an unknown key still declares nothing, with a warn (fail-closed posture unchanged)
    let (unknown, log) = decode(serde_json::json!({"chat": true, "image_generation": true}));
    assert_eq!(unknown, Uses::default());
    assert!(log.contains("malformed uses JSONB"), "{log}");
}

#[test]
fn uses_tasks_round_trips_is_omitted_when_false_and_does_not_make_uses_non_empty() {
    let declared = Uses {
        tasks: true,
        ..Default::default()
    };
    let json = serde_json::to_value(&declared).unwrap();
    assert_eq!(
        json,
        serde_json::json!({"llm": false, "capabilities": [], "tasks": true})
    );
    assert_eq!(serde_json::from_value::<Uses>(json).unwrap(), declared);
    assert_eq!(
        serde_json::to_value(Uses::default()).unwrap(),
        serde_json::json!({"llm": false, "capabilities": []}),
        "an undeclared tasks is omitted: existing manifests serialise unchanged"
    );
    // R4: tasks is not a gateway target, so declaring it alone mints no turn delegation.
    assert!(declared.is_empty());
}

#[test]
fn uses_notices_round_trips_is_omitted_when_false_and_is_ignored_by_is_empty() {
    let declared = Uses { notices: true, ..Default::default() };
    let json = serde_json::to_value(&declared).unwrap();
    assert_eq!(json, serde_json::json!({"llm": false, "capabilities": [], "notices": true}));
    assert_eq!(serde_json::from_value::<Uses>(json).unwrap(), declared);
    assert_eq!(
        serde_json::to_value(Uses { notices: false, ..Default::default() }).unwrap(),
        serde_json::json!({"llm": false, "capabilities": []}),
        "an undeclared notices is omitted: existing manifests serialise unchanged"
    );
    assert!(declared.is_empty(), "notices is not a gateway target, so it mints no delegation");
    let (decoded, log) = decode(serde_json::json!({"notices": true}));
    assert!(!log.contains("malformed uses JSONB"), "{log}");
    assert!(decoded.notices);
}

#[test]
fn uses_attachments_round_trips_is_omitted_when_false_and_makes_uses_non_empty() {
    let declared = Uses { attachments: true, ..Default::default() };
    let json = serde_json::to_value(&declared).unwrap();
    assert_eq!(json, serde_json::json!({"llm": false, "capabilities": [], "attachments": true}));
    assert_eq!(serde_json::from_value::<Uses>(json).unwrap(), declared);
    assert!(!declared.is_empty(), "attachments alone mints a delegation (unlike tasks)");
    let none = serde_json::to_value(Uses::default()).unwrap();
    assert!(none.get("attachments").is_none(), "existing registrations are byte-identical: {none}");
    assert!(!serde_json::from_value::<Uses>(serde_json::json!({"llm": false, "capabilities": []})).unwrap().attachments);
}

#[test]
fn uses_agents_parses_defaults_empty_and_round_trips() {
    let (uses, log) = decode(serde_json::json!({"agents": ["general", "research_agent"]}));
    assert!(!log.contains("malformed uses JSONB"), "{log}");
    assert_eq!(uses.agents, vec![AgentUse::from("general"), AgentUse::from("research_agent")]);
    assert!(!uses.is_empty(), "agents is a gateway target, so it counts");
    let back = serde_json::to_value(&uses).unwrap();
    assert_eq!(back, serde_json::json!({"llm": false, "agents": ["general", "research_agent"], "capabilities": []}));
    assert_eq!(serde_json::from_value::<Uses>(back).unwrap(), uses);
    // Absent = empty, and an empty list is omitted from the serialised JSONB.
    let (plain, _) = decode(serde_json::json!({"llm": true}));
    assert!(plain.agents.is_empty());
    assert!(serde_json::to_value(&plain).unwrap().get("agents").is_none());
    // `tasks` alone stays empty (positive control for the contrast).
    assert!(Uses { tasks: true, ..Default::default() }.is_empty());
}

#[test]
fn agent_use_string_form_round_trips_byte_identical() {
    let json = serde_json::json!({"llm": false, "agents": ["general"], "capabilities": []});
    let (uses, log) = decode(json.clone());
    assert!(!log.contains("malformed uses JSONB"), "{log}");
    assert_eq!(serde_json::to_value(&uses).unwrap(), json);
    assert_eq!(serde_json::to_string(&uses).unwrap(), r#"{"llm":false,"agents":["general"],"capabilities":[]}"#);
}

#[test]
fn agent_use_object_form_and_mixed_list() {
    let json = serde_json::json!({"llm": false, "agents": ["general", {"profile": "research_agent", "tools": ["echo__*", "http_get"]}], "capabilities": []});
    let (uses, log) = decode(json.clone());
    assert!(!log.contains("malformed uses JSONB"), "{log}");
    assert_eq!(uses.agents[0], AgentUse::Name("general".into()));
    let scoped = AgentUse::Scoped(ScopedAgentUse { profile: "research_agent".into(), tools: Some(vec!["echo__*".into(), "http_get".into()]), approvals: false, scoped: false });
    assert_eq!(uses.agents[1], scoped);
    assert_eq!(uses.agents[0].profile(), "general");
    assert_eq!(uses.agents[0].ceiling(), None);
    assert_eq!(uses.agents[1].profile(), "research_agent");
    assert_eq!(uses.agents[1].ceiling(), Some(&["echo__*".to_string(), "http_get".to_string()][..]));
    assert_eq!(serde_json::to_value(&uses).unwrap(), json);
}

#[test]
fn agent_use_object_denies_unknown_fields() {
    let (uses, log) = decode(serde_json::json!({"agents": [{"profile": "general", "tools": ["a"], "extra": 1}]}));
    assert!(log.contains("malformed uses JSONB"), "{log}");
    assert!(uses.agents.is_empty(), "fails closed");
}

#[test]
fn old_shape_vec_of_strings_still_loads() {
    let (uses, log) = decode(serde_json::json!({"agents": ["a", "b"]}));
    assert!(!log.contains("malformed uses JSONB"), "{log}");
    assert_eq!(uses.agents, vec![AgentUse::from("a"), AgentUse::from("b")]);
}

#[test]
fn agent_entry_lookup() {
    let (uses, _) = decode(serde_json::json!({"agents": ["general", {"profile": "scoped", "tools": ["t"]}]}));
    assert_eq!(uses.agent_entry("general"), Some(&AgentUse::from("general")));
    assert_eq!(uses.agent_entry("scoped").and_then(AgentUse::ceiling), Some(&["t".to_string()][..]));
    assert!(uses.agent_entry("other").is_none());
}

#[test]
fn scoped_entry_round_trips_byte_identically() {
    let raw = r#"{"llm":false,"agents":[{"profile":"general","tools":["echo__*"]}],"capabilities":[]}"#;
    let (uses, log) = decode(serde_json::from_str(raw).unwrap());
    assert!(!log.contains("malformed uses JSONB"), "{log}");
    assert_eq!(serde_json::to_string(&uses).unwrap(), raw);
}

#[test]
fn approvals_only_entry_round_trips_and_skips_absent_tools_and_false_approvals() {
    let json = serde_json::json!({"llm": false, "agents": [{"profile": "a", "approvals": true}, {"profile": "b", "tools": ["t"], "approvals": true}], "capabilities": []});
    let (uses, log) = decode(json.clone());
    assert!(!log.contains("malformed uses JSONB"), "{log}");
    assert_eq!(serde_json::to_value(&uses).unwrap(), json);
    // `approvals: false` is read but never written back.
    let (uses, _) = decode(serde_json::json!({"agents": [{"profile": "c", "tools": ["t"], "approvals": false}]}));
    assert_eq!(serde_json::to_value(&uses).unwrap()["agents"], serde_json::json!([{"profile": "c", "tools": ["t"]}]));
    // `tools: null` is `None`.
    let (uses, log) = decode(serde_json::json!({"agents": [{"profile": "d", "tools": null, "approvals": true}]}));
    assert!(!log.contains("malformed uses JSONB"), "{log}");
    assert_eq!(uses.agents[0].ceiling(), None);
}

#[test]
fn approvals_null_or_non_boolean_fails_closed_to_declaring_nothing() {
    for bad in [serde_json::json!(null), serde_json::json!("yes"), serde_json::json!(1)] {
        let (uses, log) = decode(serde_json::json!({"agents": [{"profile": "a", "tools": ["t"], "approvals": bad}]}));
        assert!(log.contains("malformed uses JSONB"), "{bad}: {log}");
        assert!(uses.agents.is_empty(), "fails closed: {bad}");
    }
}

#[test]
fn ceiling_and_approvals_accessors() {
    let (uses, _) = decode(serde_json::json!({"agents": ["n", {"profile": "t", "tools": ["x"]}, {"profile": "a", "approvals": true}, {"profile": "ta", "tools": ["x"], "approvals": true}]}));
    let got: Vec<(Option<Vec<String>>, bool)> = uses.agents.iter().map(|a| (a.ceiling().map(<[String]>::to_vec), a.approvals())).collect();
    let x = || Some(vec!["x".to_string()]);
    assert_eq!(got, vec![(None, false), (x(), false), (None, true), (x(), true)]);
}

#[test]
fn uses_agents_scoped_round_trips_and_old_decoder_refuses() {
    let json = serde_json::json!({"llm": false, "agents": [{"profile": "recon", "scoped": true}, {"profile": "x", "tools": ["a"], "scoped": true, "approvals": true}], "capabilities": []});
    let (uses, log) = decode(json.clone());
    assert!(!log.contains("malformed uses JSONB"), "{log}");
    assert!(uses.agents[0].scoped() && uses.agents[1].scoped());
    assert!(!uses.agents[0].approvals());
    assert!(!AgentUse::from("plain").scoped());
    assert_eq!(serde_json::to_value(&uses).unwrap(), json);
    let off = serde_json::json!({"agents": [{"profile": "p", "tools": ["a"], "scoped": false}]});
    assert!(!decode(off).0.agents[0].scoped());
    assert_eq!(serde_json::to_value(AgentUse::Scoped(ScopedAgentUse { profile: "p".into(), tools: Some(vec!["a".into()]), approvals: false, scoped: false })).unwrap(), serde_json::json!({"profile": "p", "tools": ["a"]}), "false is not serialised");

    // A frozen copy of the previous object form: a manifest using `scoped` is refused by an old decoder, never half-read.
    #[derive(Debug, serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    #[allow(dead_code)]
    struct OldScopedAgentUse {
        profile: String,
        #[serde(default)]
        tools: Option<Vec<String>>,
        #[serde(default)]
        approvals: bool,
    }
    assert!(serde_json::from_value::<OldScopedAgentUse>(serde_json::json!({"profile": "recon", "scoped": true})).is_err());
}

#[test]
fn uses_exports_round_trips_and_is_omitted_when_false() {
    let declared = Uses { exports: true, ..Default::default() };
    assert_eq!(serde_json::to_value(&declared).unwrap(), serde_json::json!({"llm": false, "capabilities": [], "exports": true}));
    assert_eq!(serde_json::from_value::<Uses>(serde_json::json!({"exports": true})).unwrap(), declared);
    let undeclared = serde_json::to_value(Uses::default()).unwrap();
    assert!(undeclared.get("exports").is_none(), "an undeclared exports is omitted: existing manifests serialise unchanged");
    // Not a gateway target: declaring it alone mints no turn delegation.
    assert!(declared.is_empty());
}
