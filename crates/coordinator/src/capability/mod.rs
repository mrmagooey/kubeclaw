//! `CapabilityClient`: the seam between the turn loop and a long-running
//! MCP server that provides tools (and, later, hooks — Task 5) for a
//! conversation turn. Sibling to `LlmProvider` (`crates/coordinator/src/llm/mod.rs`)
//! and `JobRunner` (`crates/coordinator/src/jobs/mod.rs`): the coordinator
//! is a capability's only client and dials it directly, the same way it
//! dials the broker for an LLM completion or Kubernetes for a tool Job.
//!
//! One implementation ships here — `HttpMcpClient`, a minimal MCP
//! streamable-HTTP client (`mcp.rs`) — plus a scripted fake for tests that
//! must not depend on a live capability server (`fake.rs`).
//!
//! `McpTool.name` is deliberately the capability's OWN unqualified name.
//! Qualifying/namespacing tool names across multiple capabilities is a
//! later task's job (Task 4); nothing in this module ever prefixes one.

use async_trait::async_trait;

pub mod fake;
pub mod mcp;

pub use fake::FakeCapability;
pub use mcp::HttpMcpClient;

/// Request timeout for every capability (MCP) call. Moved here from the
/// coordinator binary so `delegation_ttl` and the HTTP client share ONE value.
pub const CAPABILITY_CALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// TTL of a delegation token minted for one capability/hook call
/// (spec §4.6): the call timeout + 5 s, so it outlives exactly the call.
pub fn delegation_ttl() -> std::time::Duration {
    CAPABILITY_CALL_TIMEOUT + std::time::Duration::from_secs(5)
}

/// One tool a capability exposes via `tools/list`, forwarded unchanged —
/// same shape as `llm::ToolDef`, but kept as a separate type rather than
/// reused: `ToolDef` is Anthropic's wire vocabulary, this is MCP's, and
/// Task 4 is the place those two get reconciled (with qualification), not
/// this trait.
#[derive(Debug, Clone, PartialEq)]
pub struct McpTool {
    /// The capability's OWN name, unqualified — never prefixed or
    /// namespaced here.
    pub name: String,
    pub description: String,
    pub input_schema: serde_json::Value,
}

/// The result of one `tools/call`. `content` is passed through unchanged —
/// MCP content blocks (text, image, resource, ...) are exactly what has to
/// go back to the model, so typing them here would only be a lossy round
/// trip through a second representation, the same reasoning `llm::Message`
/// uses for its own `content: serde_json::Value`.
#[derive(Debug, Clone, PartialEq)]
pub struct CallResult {
    pub content: serde_json::Value,
    pub is_error: bool,
}

/// A `tools/call` result plus the MCP `_meta` member it carried (G5b). `meta` is the whole `_meta` object,
/// unparsed: `task::meta` owns its meaning. `None` when the result had no `_meta`.
#[derive(Debug, Clone, PartialEq)]
pub struct CallOutcome {
    pub result: CallResult,
    pub meta: Option<serde_json::Value>,
}

#[async_trait]
pub trait CapabilityClient: Send + Sync {
    /// `initialize` then `tools/list`. Called once per turn per capability.
    async fn list_tools(&self, endpoint: &str, token: &str) -> anyhow::Result<Vec<McpTool>>;

    /// `tools/call` with the capability's own unqualified tool name.
    async fn call_tool(
        &self,
        endpoint: &str,
        token: &str,
        tool: &str,
        arguments: serde_json::Value,
        delegation: Option<&str>,
    ) -> anyhow::Result<CallResult>;

    /// `call_tool` that also returns the result's `_meta`. Only the TURN LOOP's capability arm calls it
    /// (spec R2): hooks and the gateway's nested `/mcp` calls keep `call_tool`, which drops `_meta`, so
    /// neither can start a task. The default has no `_meta`.
    async fn call_tool_with_meta(
        &self,
        endpoint: &str,
        token: &str,
        tool: &str,
        arguments: serde_json::Value,
        delegation: Option<&str>,
    ) -> anyhow::Result<CallOutcome> {
        self.call_tool(endpoint, token, tool, arguments, delegation)
            .await
            .map(|result| CallOutcome { result, meta: None })
    }

    /// Tells a capability that a task it reported ended WITHOUT its completion (`cancelled` or `timed_out`),
    /// best effort (spec R19). The capability learns the rest from the 409 of a late completion. The default
    /// does nothing.
    async fn notify_task_ended(
        &self,
        endpoint: &str,
        token: &str,
        external_id: &str,
        status: &str,
    ) -> anyhow::Result<()> {
        let _ = (endpoint, token, external_id, status);
        Ok(())
    }
}

/// Optional PEM bundle of extra CA roots for capability endpoints (G6a, spec §11). Built-in roots stay enabled; the
/// bundle is global (any listed CA can vouch for any capability host, R212).
pub const CA_BUNDLE_ENV: &str = "KUBECLAW_CAPABILITY_CA_BUNDLE";

/// Reads the bundle once at startup. Unreadable, not PEM, an invalid certificate or ZERO certificates is an error that
/// names the variable and the path: never ignored, never a silent fallback to system roots only.
pub fn load_extra_roots(path: &std::path::Path) -> anyhow::Result<Vec<reqwest::Certificate>> {
    let pem = std::fs::read(path)
        .map_err(|e| anyhow::anyhow!("{CA_BUNDLE_ENV}: cannot read {}: {e}", path.display()))?;
    let certs = reqwest::Certificate::from_pem_bundle(&pem).map_err(|e| {
        anyhow::anyhow!(
            "{CA_BUNDLE_ENV}: {} is not a valid PEM certificate bundle: {e}",
            path.display()
        )
    })?;
    if certs.is_empty() {
        anyhow::bail!(
            "{CA_BUNDLE_ENV}: {} contains no certificates",
            path.display()
        );
    }
    // `from_pem_bundle` only base64-decodes: a CERTIFICATE block holding garbage DER would load here and then PANIC in
    // `with_extra_roots`' `.build().expect(..)` with no variable or path named. Prove each one is usable NOW.
    for cert in &certs {
        reqwest::Client::builder()
            .add_root_certificate(cert.clone())
            .build()
            .map_err(|e| {
                anyhow::anyhow!(
                    "{CA_BUNDLE_ENV}: {} holds a certificate that cannot be used as a root: {e}",
                    path.display()
                )
            })?;
    }
    Ok(certs)
}

/// One notification a fake capability received: `(endpoint, bearer token, external_id, status)`.
pub type TaskNotice = (String, String, String, String);

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    struct Plain;

    #[async_trait]
    impl CapabilityClient for Plain {
        async fn list_tools(&self, _endpoint: &str, _token: &str) -> anyhow::Result<Vec<McpTool>> {
            Ok(vec![])
        }
        async fn call_tool(
            &self,
            _endpoint: &str,
            _token: &str,
            _tool: &str,
            _arguments: serde_json::Value,
            _delegation: Option<&str>,
        ) -> anyhow::Result<CallResult> {
            Ok(CallResult {
                content: serde_json::json!([{"type": "text", "text": "plain"}]),
                is_error: false,
            })
        }
    }

    #[tokio::test]
    async fn the_default_call_tool_with_meta_returns_the_plain_result_and_no_meta() {
        let out = Plain
            .call_tool_with_meta("e", "t", "x", serde_json::json!({}), None)
            .await
            .unwrap();
        assert_eq!(out.result.content[0]["text"], "plain");
        assert_eq!(
            out.meta, None,
            "a client that never heard of _meta can never start a task"
        );
    }

    #[test]
    fn delegation_ttl_is_the_call_timeout_plus_five_seconds() {
        assert_eq!(CAPABILITY_CALL_TIMEOUT, Duration::from_secs(30));
        assert_eq!(delegation_ttl(), Duration::from_secs(35));
    }
}

#[cfg(test)]
mod ca_bundle_tests {
    use super::*;

    fn cert_pem(name: &str) -> String {
        let rcgen::CertifiedKey { cert, .. } =
            rcgen::generate_simple_self_signed(vec![name.to_string()]).unwrap();
        cert.pem()
    }

    fn write(dir: &tempfile::TempDir, name: &str, text: &str) -> std::path::PathBuf {
        let p = dir.path().join(name);
        std::fs::write(&p, text).unwrap();
        p
    }

    #[test]
    fn load_extra_roots_table() {
        let dir = tempfile::tempdir().unwrap();
        let (one, two) = (cert_pem("a.test"), cert_pem("b.test"));
        let key_only = "-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----\n";
        assert_eq!(
            load_extra_roots(&write(&dir, "one.pem", &one))
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            load_extra_roots(&write(&dir, "two.pem", &format!("{one}{two}")))
                .unwrap()
                .len(),
            2
        );
        for (what, path) in [
            ("missing file", dir.path().join("nope.pem")),
            ("empty file", write(&dir, "empty.pem", "")),
            (
                "garbage text",
                write(&dir, "garbage.pem", "this is not pem at all"),
            ),
            ("a private key only", write(&dir, "key.pem", key_only)),
            ("whitespace only", write(&dir, "ws.pem", "\n\n  \n")),
            ("a directory", dir.path().to_path_buf()),
            // valid base64, not DER: only the throwaway client build catches it
            (
                "a CERTIFICATE block with garbage DER",
                write(
                    &dir,
                    "der.pem",
                    "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n",
                ),
            ),
        ] {
            let err = load_extra_roots(&path).expect_err(what).to_string();
            assert!(
                err.contains(CA_BUNDLE_ENV),
                "{what}: the error must name the variable: {err}"
            );
            assert!(
                err.contains(&path.display().to_string()),
                "{what}: and the path: {err}"
            );
        }
        // Trailing garbage after valid certificates: the certificates still load (the PEM reader ignores non-PEM text
        // between and after blocks), exactly as `openssl` does; documented rather than refused.
        assert_eq!(
            load_extra_roots(&write(
                &dir,
                "trail.pem",
                &format!("{one}\ntrailing text\n")
            ))
            .unwrap()
            .len(),
            1
        );
        // A PEM block that is not valid base64/DER is refused, not skipped.
        let broken = "-----BEGIN CERTIFICATE-----\n!!!!\n-----END CERTIFICATE-----\n";
        assert!(load_extra_roots(&write(&dir, "broken.pem", broken)).is_err());
    }
}
