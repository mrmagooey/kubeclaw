//! How one model reply's tool calls are scheduled (docs/specs/2026-11-08-v2-parallel-tool-calls.md 6, 7.1): which calls are eligible
//! to run concurrently, and the split of the batch, in call order, into segments. Pure: no I/O, no turn state, so every rule here is
//! unit-tested directly. The drivers that run the segments are in `turn/mod.rs`.
use super::tools::{ToolSource, VisibleTool};
use crate::egress::EgressGate;
use crate::jobs::JobRunner;

/// A half-open range of one batch's calls and how it runs: `parallel` segments hold only eligible calls (a run of one behaves
/// serially); a non-eligible call is a serial segment of one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Segment {
    pub start: usize,
    pub end: usize,
    pub parallel: bool,
}

/// Splits a batch, by per-call eligibility, into segments that cover it exactly once and in order: each maximal run of consecutive
/// `true` values is one parallel segment; each `false` is its own serial segment. Calls are never reordered.
pub fn partition_segments(eligible: &[bool]) -> Vec<Segment> {
    let mut segments = Vec::new();
    let mut i = 0;
    while i < eligible.len() {
        if eligible[i] {
            let start = i;
            while i < eligible.len() && eligible[i] {
                i += 1;
            }
            segments.push(Segment { start, end: i, parallel: true });
        } else {
            segments.push(Segment { start: i, end: i + 1, parallel: false });
            i += 1;
        }
    }
    segments
}

/// The operator egress gate of a registry tool (the same pure lookup `admit_tool_call` makes); `Unbound` for every other source.
/// Resolved at partition time and again at admission; a reload in between can make them disagree, but admission (which decides the
/// approval) runs serially even inside a parallel segment, and the runner compares the admitted gate at spawn.
pub(super) fn egress_gate_of(jobs: &dyn JobRunner, tool: &VisibleTool) -> EgressGate {
    match &tool.source {
        ToolSource::Registry(manifest) => jobs.egress_gate(manifest),
        // An agent tool starts no Job of its own; the run's inner calls pass their own egress gates.
        // A sandbox call's egress gate is resolved per call, from the entry it names (`turn::admit_tool_call_steps`).
        ToolSource::Builtin(_) | ToolSource::Capability { .. } | ToolSource::Agent { .. } | ToolSource::Sandbox(_) => EgressGate::Unbound,
    }
}

/// Whether each call of a batch may run concurrently, by the name the model used. A name not in `visible` (model-invented, or the
/// inert task-result marker) is `false`: it stays a barrier and still gets today's `unknown tool` result from admission.
pub(super) fn eligibility<'a>(
    jobs: &dyn JobRunner,
    visible: &[VisibleTool],
    names: impl Iterator<Item = &'a str>,
) -> Vec<bool> {
    names
        .map(|name| {
            visible
                .iter()
                .find(|t| t.name == name)
                .is_some_and(|t| t.parallel_eligible(&egress_gate_of(jobs, t)))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jobs::{FakeJobRunner, ToolManifestRow};
    use crate::turn::tools::ToolArgsCheck;
    use std::collections::HashMap;
    use std::sync::Arc;

    fn seg(start: usize, end: usize, parallel: bool) -> Segment {
        Segment { start, end, parallel }
    }

    #[test]
    fn partition_segments_table() {
        let t = true;
        let f = false;
        let cases: Vec<(Vec<bool>, Vec<Segment>)> = vec![
            (vec![], vec![]),
            (vec![f], vec![seg(0, 1, false)]),
            (vec![t], vec![seg(0, 1, true)]),
            (vec![t, t, t], vec![seg(0, 3, true)]),
            (vec![f, f], vec![seg(0, 1, false), seg(1, 2, false)]),
            // the worked example of spec 7.1: [p, p, b, p]
            (vec![t, t, f, t], vec![seg(0, 2, true), seg(2, 3, false), seg(3, 4, true)]),
            (vec![t, f, t], vec![seg(0, 1, true), seg(1, 2, false), seg(2, 3, true)]),
            (vec![f, t, t, f], vec![seg(0, 1, false), seg(1, 3, true), seg(3, 4, false)]),
        ];
        for (eligible, want) in cases {
            let got = partition_segments(&eligible);
            assert_eq!(got, want, "{eligible:?}");
            // the segments cover the batch exactly once, in order
            let mut next = 0;
            for s in &got {
                assert_eq!(s.start, next, "{eligible:?}: contiguous and in order");
                assert!(s.end > s.start);
                assert!(eligible[s.start..s.end].iter().all(|e| *e == s.parallel), "{eligible:?}: a segment is uniform");
                next = s.end;
            }
            assert_eq!(next, eligible.len(), "{eligible:?}: covers the whole batch");
        }
    }

    fn registry_tool(name: &str, parallel_safe: bool) -> VisibleTool {
        let row = ToolManifestRow {
                      sandbox: None,
                      volumes: Vec::new(),
            requires_approval: false,
            parallel_safe,
            user_services: false,
            uses: Default::default(),
            name: name.to_string(),
            image: format!("registry.example/{name}@sha256:{}", "0".repeat(64)),
            description: "d".to_string(),
            args_json_schema: serde_json::json!({"type": "object"}),
            credentials: vec![],
            resources: serde_json::json!({}),
            timeout_seconds: 30,
            needs_workspace: false,
            identity_claims: None,
            background_deadline_seconds: None,
            background_reporting: false,
            scratch_mib: None,
            run_as: None,
            shm_mib: None,
            exec: None,
            network: None,
        };
        VisibleTool {
            name: name.to_string(),
            description: "d".to_string(),
            input_schema: serde_json::json!({"type": "object"}),
            source: ToolSource::Registry(row),
            args_check: ToolArgsCheck::default(),
            output_check: ToolArgsCheck::default(),
            output_schema: None,
        }
    }

    fn profiles(json: serde_json::Value) -> Arc<crate::egress::EgressProfiles> {
        Arc::new(crate::egress::EgressProfiles::parse(&json.to_string()).unwrap())
    }

    #[test]
    fn eligibility_follows_the_visible_list_the_flag_and_the_operator_egress_profile() {
        let jobs = FakeJobRunner::new(HashMap::new());
        let visible = vec![registry_tool("par", true), registry_tool("ser", false), registry_tool("mismatch", true)];
        let names = ["par", "ser", "no_such_tool", "kubeclaw/task_result", "mismatch", "par"];
        let got = eligibility(&jobs, &visible, names.iter().copied());
        assert_eq!(got, vec![true, false, false, false, true, true], "no profiles: only the flag decides, an unknown name is a barrier");
        // an operator profile binding `mismatch` to ANOTHER image refuses it in place (admission): it must be a barrier here
        jobs.set_egress_profiles(profiles(serde_json::json!({"profiles": [
            {"name": "scan", "tools": [{"name": "mismatch", "image": "registry.example/other@sha256:1111111111111111111111111111111111111111111111111111111111111111"}]}
        ]})));
        let got = eligibility(&jobs, &visible, names.iter().copied());
        assert_eq!(got, vec![true, false, false, false, false, true], "ImageMismatch is a barrier; the rest are unchanged");
        // a tool that declares network: profile with no binding is refused at admission (Missing): a barrier, even opted in
        let mut declared = registry_tool("declared", true);
        if let ToolSource::Registry(row) = &mut declared.source {
            row.network = Some(kubeclaw_store::registry::ToolNetwork::Profile);
        }
        let visible = vec![registry_tool("par", true), declared];
        let got = eligibility(&jobs, &visible, ["par", "declared"].iter().copied());
        assert_eq!(got, vec![true, false], "Missing is a barrier");
    }
}
