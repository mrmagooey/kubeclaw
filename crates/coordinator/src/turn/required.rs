//! The `invoke` resources one tool call needs (docs/specs/2026-12-06-v2-api-consistency.md O3). The approval gate records this list on the
//! approval; a delegate decides only with a grant on EVERY entry (`crate::delegation`).
//!
//! The names come from the `*_resource` functions of `tools.rs` that the `authorize_*` checks themselves use, and the declared
//! credentials and volume classes from [`declared_credentials`] and `kubeclaw_store::volume::declared_classes`, which the dispatch
//! checks iterate. So the list and the turn's authorizations cannot name different resources; `tests/required_resources_drift.rs` drives
//! the real gate and dispatch with a recording policy engine and fails when they differ.
//!
//! Deliberately NOT in the list (decided 2026-12-06, delegated-access spec section 8): the `uses` of a tool or capability (service
//! delegation: the callee's later gateway requests are authorized then, against the owner's grants, not at the owner's call) and the
//! `capability:<name>` scope grant of a guard hook (it decides whether a guard applies to the owner, so it only restricts the call and is
//! no privilege that a decision releases).

use super::attachment_tools::READ_ATTACHMENT_TOOL;
use super::tools::{
    agent_resource, capability_tool_resource, credential_resource, sandbox_resource, tool_resource,
    volume_resource, ToolSource,
};

/// The distinct, sorted credential ids a declaration names (a duplicated id must not double-audit or double-resolve). The ONE place
/// the dispatch checks and [`required_resources`] get the ids they authorize.
pub fn declared_credentials(ids: &[String]) -> Vec<&str> {
    let mut v: Vec<&str> = ids.iter().map(String::as_str).collect();
    v.sort_unstable();
    v.dedup();
    v
}

fn credentials(ids: &[String]) -> impl Iterator<Item = String> + '_ {
    declared_credentials(ids)
        .into_iter()
        .map(credential_resource)
}

/// One order for both lists: sorted and distinct (the dispatch checks iterate `declared_classes`, which keeps declaration order; the
/// SET is what a delegate must hold, so the recorded order is normalized).
fn volumes(decls: &[kubeclaw_store::volume::VolumeDecl]) -> impl Iterator<Item = String> {
    let mut classes = kubeclaw_store::volume::declared_classes(decls);
    classes.sort_unstable();
    classes.dedup();
    classes.into_iter().map(|c| volume_resource(&c))
}

/// Every `invoke` resource a call of `tool` through `source` needs: the tool (or capability tool, or sandbox), the agent profile of an
/// agent start, every declared credential the dispatch will authorize and every volume class. `source` is the one the approval gate
/// sees (a sandbox source narrowed to the call's sandbox). `None` when the source cannot name them (an agent start without its
/// profile, a sandbox source that is not narrowed to one entry): the caller records nothing, which no delegate can decide.
pub fn required_resources(
    source: &ToolSource,
    tool: &str,
    agent_profile: Option<&str>,
    agent_attachments: bool,
) -> Option<Vec<String>> {
    let mut out = Vec::new();
    match source {
        ToolSource::Builtin(_) => out.push(tool_resource(tool)),
        ToolSource::Agent { .. } => {
            out.push(tool_resource(tool));
            out.push(agent_resource(agent_profile.filter(|p| !p.is_empty())?));
            // Passing attachments is authorized as `invoke tool:kubeclaw/read_attachment` (`agent::start`).
            if agent_attachments {
                out.push(tool_resource(READ_ATTACHMENT_TOOL));
            }
        }
        ToolSource::Registry(m) => {
            out.push(tool_resource(tool));
            out.extend(credentials(&m.credentials));
            out.extend(volumes(&m.volumes));
        }
        ToolSource::Capability {
            capability,
            raw_tool_name,
        } => {
            out.push(capability_tool_resource(&capability.name, raw_tool_name));
            out.extend(credentials(&capability.user_credentials));
        }
        ToolSource::Sandbox(snapshot) => {
            let mut entries = snapshot.entries.values();
            let (entry, None) = (entries.next()?, entries.next()) else {
                return None;
            };
            out.push(sandbox_resource(&entry.name));
            // A `network: none` Job carries no credentials, so none is authorized (`dispatch_sandbox`).
            if entry.network != crate::jobs::SandboxNetwork::None {
                out.extend(credentials(&entry.credentials));
            }
            out.extend(volumes(&entry.volumes));
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::turn::tools::AgentToolMode;

    fn manifest(credentials: &[&str], classes: &[&str]) -> crate::jobs::ToolManifestRow {
        crate::jobs::ToolManifestRow {
            sandbox: None,
            volumes: classes
                .iter()
                .map(|c| kubeclaw_store::volume::VolumeDecl {
                    class: (*c).into(),
                    path: format!("/v/{c}"),
                    read_only: None,
                })
                .collect(),
            requires_approval: true,
            parallel_safe: false,
            user_services: false,
            uses: Default::default(),
            name: "t".into(),
            image: format!("registry.example/t@sha256:{}", "0".repeat(64)),
            description: "d".into(),
            args_json_schema: serde_json::json!({"type": "object"}),
            credentials: credentials.iter().map(|c| (*c).to_string()).collect(),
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
        }
    }

    #[test]
    fn a_registry_tool_needs_its_tool_every_credential_once_and_every_volume_class() {
        let src = ToolSource::Registry(manifest(
            &["smtp", "api", "smtp"],
            &["scratch", "data", "scratch"],
        ));
        assert_eq!(
            required_resources(&src, "mail", None, false).unwrap(),
            [
                "tool:mail",
                "credential:api",
                "credential:smtp",
                "volume:data",
                "volume:scratch"
            ]
        );
    }

    #[test]
    fn a_plain_registry_tool_needs_only_its_tool() {
        let src = ToolSource::Registry(manifest(&[], &[]));
        assert_eq!(
            required_resources(&src, "plain", None, false).unwrap(),
            ["tool:plain"]
        );
    }

    #[test]
    fn an_agent_start_needs_its_profile_and_without_one_records_nothing() {
        let src = ToolSource::Agent {
            mode: AgentToolMode::Foreground,
        };
        assert_eq!(
            required_resources(&src, "kubeclaw/run_agent", Some("general"), false).unwrap(),
            ["tool:kubeclaw/run_agent", "agent:general"]
        );
        assert_eq!(
            required_resources(&src, "kubeclaw/run_agent", None, false),
            None
        );
        assert_eq!(
            required_resources(&src, "kubeclaw/run_agent", Some(""), false),
            None
        );
    }

    #[test]
    fn an_agent_start_with_attachments_also_needs_read_attachment() {
        let src = ToolSource::Agent {
            mode: AgentToolMode::Background,
        };
        assert_eq!(
            required_resources(&src, "kubeclaw/start_agent", Some("general"), true).unwrap(),
            [
                "tool:kubeclaw/start_agent",
                "agent:general",
                "tool:kubeclaw/read_attachment"
            ]
        );
    }

    #[test]
    fn a_sandbox_source_not_narrowed_to_one_entry_records_nothing() {
        let empty = ToolSource::Sandbox(crate::turn::sandbox::SandboxSnapshot {
            entries: Default::default(),
        });
        assert_eq!(
            required_resources(&empty, "kubeclaw/sandbox_exec", None, false),
            None
        );
    }
}
