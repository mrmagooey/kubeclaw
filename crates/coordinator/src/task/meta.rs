//! The `_meta["kubeclaw/task"]` contract (spec §3). Pure: no database, no logging of attacker text.

use kubeclaw_store::registry::TaskBudgetDecl;
use serde_json::Value;

pub const META_KEY: &str = "kubeclaw/task";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskMeta {
    pub external_id: String,
    pub deadline_seconds: u64,
    pub description: String,
    /// The optional narrowing `budget` member (spec TQ4); validated, never clamped.
    pub budget: Option<TaskBudgetDecl>,
}

/// The rule a malformed `_meta` violated (named in the one warn line; never the value).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetaError {
    NotAnObject,
    ExternalId,
    Deadline,
    Description,
    ReservedPrefix,
    ReservedId,
    Budget,
}

impl MetaError {
    pub fn rule(self) -> &'static str {
        match self {
            MetaError::NotAnObject => "kubeclaw/task must be an object",
            MetaError::ExternalId => "external_id",
            MetaError::Deadline => "deadline_seconds",
            MetaError::Description => "description",
            MetaError::ReservedPrefix => "external_id (the job: prefix is reserved)",
            MetaError::ReservedId => "external_id (the self id is reserved)",
            MetaError::Budget => "budget",
        }
    }
}

/// `meta` is a result's whole `_meta` value. `Ok(None)`: it carries no `kubeclaw/task` (or is not an
/// object at all): not ours. `Err`: it does and the object breaks a §3 rule: the caller returns the result
/// unchanged and warns. No clamping anywhere: an over-limit value is a bug to surface, not to hide.
pub fn parse_task_meta(meta: &Value) -> Result<Option<TaskMeta>, MetaError> {
    let Some(raw) = meta.get(META_KEY) else {
        return Ok(None);
    };
    let obj = raw.as_object().ok_or(MetaError::NotAnObject)?;
    let external_id = obj
        .get("external_id")
        .and_then(Value::as_str)
        .filter(|s| kubeclaw_store::task::valid_external_id(s))
        .ok_or(MetaError::ExternalId)?
        .to_string();
    // D4: `job:<uuid>` is the job key space, and `agent:<uuid>` (spec Q22) the subagent run's. The key is lowercased by the
    // application, so fold the same way here.
    let folded = external_id.to_ascii_lowercase();
    if folded.starts_with(kubeclaw_store::task::JOB_KEY_PREFIX) || folded.starts_with(kubeclaw_store::task::AGENT_KEY_PREFIX) {
        return Err(MetaError::ReservedPrefix);
    }
    // `self` is the Job-side route segment (POST /v1/tasks/self/...): a capability task with that id could never report progress.
    if external_id.eq_ignore_ascii_case("self") {
        return Err(MetaError::ReservedId);
    }
    // `as_u64` is None for a float (even `60.0`), a string, a negative number and null.
    let deadline_seconds = obj
        .get("deadline_seconds")
        .and_then(Value::as_u64)
        .filter(|n| (1..=kubeclaw_store::task::MAX_DEADLINE_SECONDS).contains(n))
        .ok_or(MetaError::Deadline)?;
    let description = obj
        .get("description")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|d| kubeclaw_store::task::valid_description(d))
        .ok_or(MetaError::Description)?
        .to_string();
    let budget = parse_budget(obj.get("budget"))?;
    Ok(Some(TaskMeta {
        external_id,
        deadline_seconds,
        description,
        budget,
    }))
}

/// `budget`: absent is no budget; present must be an object of JSON integers (`tokens`, `cost_microusd`), at least one,
/// each in range, nothing else. `null` is present and invalid.
fn parse_budget(raw: Option<&Value>) -> Result<Option<TaskBudgetDecl>, MetaError> {
    let Some(raw) = raw else { return Ok(None) };
    let obj = raw.as_object().ok_or(MetaError::Budget)?;
    if obj.keys().any(|k| k != "tokens" && k != "cost_microusd") {
        return Err(MetaError::Budget);
    }
    let member = |k: &str| -> Result<Option<u64>, MetaError> {
        obj.get(k).map(|v| v.as_u64().ok_or(MetaError::Budget)).transpose()
    };
    let decl = TaskBudgetDecl { tokens: member("tokens")?, cost_microusd: member("cost_microusd")? };
    decl.valid().then_some(Some(decl)).ok_or(MetaError::Budget)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn meta(external_id: Value, deadline: Value, description: Value) -> Value {
        json!({META_KEY: {"external_id": external_id, "deadline_seconds": deadline, "description": description}})
    }
    fn good() -> Value {
        meta(json!("scan-1"), json!(3600), json!("full scan"))
    }

    #[test]
    fn a_valid_meta_parses_and_the_description_is_trimmed() {
        let m = parse_task_meta(&meta(json!("Scan-1"), json!(1), json!("  full scan  ")))
            .unwrap()
            .unwrap();
        assert_eq!(
            (
                m.external_id.as_str(),
                m.deadline_seconds,
                m.description.as_str()
            ),
            ("Scan-1", 1, "full scan")
        );
        // Unknown extra keys are ignored.
        let mut extra = good();
        extra[META_KEY]["progress"] = json!(0.5);
        assert!(parse_task_meta(&extra).unwrap().is_some());
    }

    #[test]
    fn no_meta_key_is_no_task_and_a_non_object_meta_is_unrelated() {
        assert_eq!(parse_task_meta(&json!({})), Ok(None));
        assert_eq!(parse_task_meta(&json!({"other": 1})), Ok(None));
        assert_eq!(parse_task_meta(&json!("text")), Ok(None));
        assert_eq!(
            parse_task_meta(&json!({META_KEY: "oops"})),
            Err(MetaError::NotAnObject)
        );
        assert_eq!(
            parse_task_meta(&json!({META_KEY: [1]})),
            Err(MetaError::NotAnObject)
        );
    }

    #[test]
    fn parse_task_meta_rejects_the_reserved_prefix_case_insensitively() {
        for bad in [
            "job:abc",
            "JOB:abc",
            "Job:x",
            "jOb:0b0f6a52-1111-4222-8333-444455556666",
            "job:",
            "agent:abc",
            "AGENT:abc",
            "Agent:0b0f6a52-1111-4222-8333-444455556666",
            "agent:",
        ] {
            assert_eq!(
                parse_task_meta(&meta(json!(bad), json!(60), json!("d"))),
                Err(MetaError::ReservedPrefix),
                "{bad}"
            );
        }
        // Positive controls: near misses stay legal tasks.
        for ok in [
            "jobs:abc", "job-1", "xjob:1", "jo:b", "job", "jobb:1", "1job:x", "agents:x", "agent-1", "xagent:1", "agent",
        ] {
            assert!(
                parse_task_meta(&meta(json!(ok), json!(60), json!("d")))
                    .unwrap()
                    .is_some(),
                "{ok}"
            );
        }
        // An id that is invalid for another reason keeps its own rule (the reserved check runs after validity).
        assert_eq!(
            parse_task_meta(&meta(json!("job: x"), json!(60), json!("d"))),
            Err(MetaError::ExternalId)
        );
        assert_eq!(
            MetaError::ReservedPrefix.rule(),
            "external_id (the job: prefix is reserved)"
        );
    }

    #[test]
    fn parse_task_meta_reserves_self_case_insensitively_and_keeps_near_misses() {
        for bad in ["self", "SELF", "Self", "sElF"] {
            assert_eq!(
                parse_task_meta(&meta(json!(bad), json!(60), json!("d"))),
                Err(MetaError::ReservedId),
                "{bad}"
            );
        }
        for ok in ["selfie", "self-1", "myself", "self.x", "self:1", "elf", "sel", "1self"] {
            assert!(parse_task_meta(&meta(json!(ok), json!(60), json!("d"))).unwrap().is_some(), "{ok}");
        }
        assert_eq!(MetaError::ReservedId.rule(), "external_id (the self id is reserved)");
        // an id invalid for another reason keeps its own rule (the reserved check runs after validity)
        assert_eq!(parse_task_meta(&meta(json!("self x"), json!(60), json!("d"))), Err(MetaError::ExternalId));
    }

    #[test]
    fn external_id_rules_each_with_the_positive_control_of_the_good_object() {
        assert!(parse_task_meta(&good()).unwrap().is_some());
        for ok in ["a", "Scan-1", "x.y:z_9"] {
            assert!(
                parse_task_meta(&meta(json!(ok), json!(60), json!("d")))
                    .unwrap()
                    .is_some(),
                "{ok:?}"
            );
        }
        assert!(
            parse_task_meta(&meta(json!("a".repeat(128)), json!(60), json!("d")))
                .unwrap()
                .is_some()
        );
        for bad in [
            json!(""),
            json!("a".repeat(129)),
            json!("."),
            json!(".."),
            json!(".x"),
            json!("-x"),
            json!(":x"),
            json!("_x"),
            json!("a/b"),
            json!("a b"),
            json!("a%2fb"),
            json!("é"),
            json!("a\u{0}"),
            json!("a\n"),
            json!(5),
            json!(null),
            json!(["a"]),
        ] {
            assert_eq!(
                parse_task_meta(&meta(bad.clone(), json!(60), json!("d"))),
                Err(MetaError::ExternalId),
                "{bad}"
            );
        }
        let mut missing = good();
        missing[META_KEY]
            .as_object_mut()
            .unwrap()
            .remove("external_id");
        assert_eq!(parse_task_meta(&missing), Err(MetaError::ExternalId));
    }

    #[test]
    fn deadline_must_be_an_integer_within_one_second_and_seven_days() {
        for ok in [json!(1), json!(604_800)] {
            assert!(
                parse_task_meta(&meta(json!("a"), ok.clone(), json!("d")))
                    .unwrap()
                    .is_some(),
                "{ok}"
            );
        }
        for bad in [
            json!(0),
            json!(604_801),
            json!(-1),
            json!(60.0),
            json!(60.5),
            json!("60"),
            json!(null),
            json!(true),
            json!(1e2),
        ] {
            assert_eq!(
                parse_task_meta(&meta(json!("a"), bad.clone(), json!("d"))),
                Err(MetaError::Deadline),
                "{bad}"
            );
        }
        let mut missing = good();
        missing[META_KEY]
            .as_object_mut()
            .unwrap()
            .remove("deadline_seconds");
        assert_eq!(parse_task_meta(&missing), Err(MetaError::Deadline));
    }

    #[test]
    fn description_is_one_to_two_hundred_characters_without_control_characters() {
        assert!(
            parse_task_meta(&meta(json!("a"), json!(60), json!("é".repeat(200))))
                .unwrap()
                .is_some(),
            "200 multi-byte characters are fine"
        );
        for bad in [
            json!(""),
            json!("   "),
            json!("x".repeat(201)),
            json!("é".repeat(201)),
            json!("a\nb"),
            json!("a\tb"),
            json!("a\u{7f}b"),
            json!("a\u{85}b"),
            json!("a\u{2028}b"),
            json!("a\u{2029}b"),
            json!(7),
            json!(null),
        ] {
            assert_eq!(
                parse_task_meta(&meta(json!("a"), json!(60), bad.clone())),
                Err(MetaError::Description),
                "{bad}"
            );
        }
    }

    fn with_budget(b: Value) -> Value {
        let mut m = good();
        m[META_KEY]["budget"] = b;
        m
    }

    #[test]
    fn a_valid_budget_parses() {
        let m = parse_task_meta(&with_budget(json!({"tokens": 5, "cost_microusd": 1_000_000_000_000u64}))).unwrap().unwrap();
        assert_eq!(m.budget, Some(TaskBudgetDecl { tokens: Some(5), cost_microusd: Some(1_000_000_000_000) }));
        let m = parse_task_meta(&with_budget(json!({"cost_microusd": 1}))).unwrap().unwrap();
        assert_eq!(m.budget, Some(TaskBudgetDecl { tokens: None, cost_microusd: Some(1) }));
    }

    #[test]
    fn a_malformed_budget_is_a_budget_error_each_case() {
        for bad in [
            json!(null),
            json!(5),
            json!("x"),
            json!([]),
            json!({}),
            json!({"tokens": 0}),
            json!({"tokens": -1}),
            json!({"tokens": 1.5}),
            json!({"tokens": 5.0}),
            json!({"tokens": "5"}),
            json!({"tokens": null}),
            json!({"tokens": 1_000_000_000_001u64}),
            json!({"cost_microusd": 0}),
            json!({"tokens": 5, "extra": 1}),
            json!({"tokens": 5, "cost_microusd": 0}),
        ] {
            assert_eq!(parse_task_meta(&with_budget(bad.clone())), Err(MetaError::Budget), "{bad}");
        }
        assert_eq!(MetaError::Budget.rule(), "budget");
    }

    #[test]
    fn no_budget_member_is_no_budget() {
        assert_eq!(parse_task_meta(&good()).unwrap().unwrap().budget, None);
    }
}
