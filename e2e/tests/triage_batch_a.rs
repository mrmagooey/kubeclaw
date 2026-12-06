//! Cluster e2e for triage batch A (#120 #121 #127 #141 #160 #170). Requires a cluster from `cd e2e && ./cluster-up.sh` and
//! `--test-threads=1`. Every test calls `ensure_control_plane()` (directly or through `admin_session`) and uses fresh names.
//!
//! Covered here:
//! - #121/#170: `conversation get <id>` returns the row (200) and a coded 404; erasing your own account is `409 cannot_erase_self`
//!   and the CLI appends the code.
//! - #127: a 3 MiB request body through a brokered catalog entry (`echo-credentialed`, go-httpbin) reaches the upstream (the old
//!   limit was 2 MiB).
//! - #141: the broker's `GET /keys.jwks` serves OKP keys that match `/keys`.
//! - #160: a blob upload with the channel-prefixed header pair succeeds, and a mixed pair is refused.
//!
//! Not drivable from e2e (covered by lower levels):
//! - #129 (`MCP-Protocol-Version`): the header is seen only by the capability; covered by the coordinator's `mcp.rs` integration
//!   tests against a mock MCP server.
//! - #133/#134 (capability-name rules, `user_credentials` pattern): admin validation; covered by the registry-route integration tests.
//! - #159 (`presence` in the manifest schema): schema only; covered by `crates/proto/tests/schemas.rs`.
//! - #164 (`native_identity` bound): the e2e channel adapters (`channel-http`, the oidc web channel) cannot send a raw oversized
//!   `Inbound.native_identity` on a `none` or `adapter_attested` instance, so the refusal is covered by the coordinator's inbound
//!   admission integration tests.
mod support;

use anyhow::{ensure, Context, Result};
use serde_json::Value;
use std::sync::OnceLock;
use std::time::Duration;

use kubeclaw_broker::KeyRing;
use support::*;

const ADMIN_PW: &str = "triage-batch-a-admin-password-1";

fn ring() -> &'static KeyRing {
    static KEYRING: OnceLock<KeyRing> = OnceLock::new();
    KEYRING.get_or_init(|| adopt_or_bring_up().map(|(ring, _)| ring).expect("bring up the shared signing key, broker and coordinator"))
}

/// Removes the rows a test created, on `Drop` so a failed assertion still cleans up.
struct Cleanup(Vec<String>);
impl Drop for Cleanup {
    fn drop(&mut self) {
        for sql in &self.0 {
            let _ = psql_scalar(sql);
        }
    }
}

fn client() -> Result<reqwest::blocking::Client> {
    Ok(reqwest::blocking::Client::builder().timeout(Duration::from_secs(60)).build()?)
}

#[test]
fn conversation_get_returns_the_row_and_a_coded_404() -> Result<()> {
    ensure_control_plane()?;
    let pid = std::process::id();
    let instance = unique("tba-conv-inst");
    let conv_ref = unique(&format!("tba-conv-{pid}"));
    let admin = admin_session(&unique("tba-conv-admin"), ADMIN_PW)?;
    ensure_channel_instance_row(&instance, "http")?;
    let _cleanup = Cleanup(vec![
        format!("DELETE FROM conversation WHERE conversation_ref = '{conv_ref}'"),
        format!("DELETE FROM channel_instance WHERE id = '{instance}'"),
    ]);
    psql_scalar(&format!(
        "WITH i AS (INSERT INTO conversation (channel_instance_id, conversation_ref) VALUES ('{instance}', '{conv_ref}') RETURNING 1) \
         SELECT count(*) FROM i"
    ))?;
    let id = psql_scalar(&format!("SELECT id FROM conversation WHERE conversation_ref = '{conv_ref}'"))?;

    // The CLI prints one TSV line: id, instance, ref, owner, created_at.
    let (ok, out, err) = run_admin_cli(&admin.binary, &admin.addr, &["conversation", "get", &id, "--token", &admin.token], None)?;
    ensure!(ok, "conversation get failed: {err}");
    let cols: Vec<&str> = out.lines().last().unwrap_or("").split('\t').collect();
    ensure!(
        cols.len() >= 3 && cols[0] == id && cols[1] == instance && cols[2] == conv_ref,
        "get prints id, instance and ref: {out:?}"
    );

    // The same row over HTTP.
    let resp = client()?
        .get(format!("{}/admin/conversations/{id}", admin.addr))
        .bearer_auth(&admin.token)
        .send()?;
    ensure!(resp.status().as_u16() == 200, "GET /admin/conversations/:id: {}", resp.status());
    let http_row: Value = resp.json()?;
    ensure!(
        http_row["id"] == id.as_str() && http_row["channel_instance"] == instance.as_str() && http_row["ref"] == conv_ref.as_str(),
        "http row: {http_row}"
    );

    // An unknown id is a coded 404, and the CLI prefixes it.
    let missing = "00000000-0000-4000-8000-000000000000";
    let (ok, _o, err) = run_admin_cli(&admin.binary, &admin.addr, &["conversation", "get", missing, "--token", &admin.token], None)?;
    ensure!(
        !ok && err.starts_with("not found: ") && err.contains("(not_found"),
        "an unknown id is a coded 404 with the CLI prefix: {err}"
    );
    // A malformed id is a 400 with its code.
    let (ok, _o, err) = run_admin_cli(&admin.binary, &admin.addr, &["conversation", "get", "not-a-uuid", "--token", &admin.token], None)?;
    ensure!(!ok && err.contains("(invalid_id"), "a malformed id is a coded 400: {err}");
    Ok(())
}

#[test]
fn erasing_your_own_account_is_refused_with_a_code() -> Result<()> {
    ensure_control_plane()?;
    let name = unique("tba-self-admin");
    let admin = admin_session(&name, ADMIN_PW)?;
    let _cleanup = Cleanup(vec![format!("DELETE FROM \"user\" WHERE username = '{name}'")]);
    for (verb, code) in [("erase", "cannot_erase_self"), ("disable", "cannot_disable_self")] {
        let (ok, _o, err) = run_admin_cli(&admin.binary, &admin.addr, &["user", verb, &name, "--token", &admin.token], None)?;
        ensure!(!ok, "{verb} of yourself must be refused");
        ensure!(err.contains(&format!("({code})")), "the CLI appends the code ({code}): {err}");
    }
    // The wire status and body code, not only the CLI formatting.
    let resp = client()?
        .post(format!("{}/admin/users/{name}/erase", admin.addr))
        .bearer_auth(&admin.token)
        .send()?;
    ensure!(resp.status().as_u16() == 409, "self-erase is 409: {}", resp.status());
    let body: Value = resp.json()?;
    ensure!(body["code"] == "cannot_erase_self", "self-erase carries its code: {body}");
    Ok(())
}

#[test]
fn a_three_mib_body_through_a_brokered_entry_reaches_the_upstream() -> Result<()> {
    ensure_control_plane()?;
    let ring = ring();
    let token = mint(ring, "triage-batch-a", "triage-batch-a", &["echo-credentialed"], 60)?;
    let pf = PortForward::start("broker", 8443)?;
    let body = "a".repeat(3 * 1024 * 1024);
    let resp = client()?
        .post(format!("http://127.0.0.1:{}/echo-credentialed/post", pf.local_port))
        .header("x-kubeclaw-token", &token)
        .header("content-type", "text/plain")
        .body(body.clone())
        .send()?;
    ensure!(resp.status().is_success(), "a 3 MiB body must be proxied (was refused above 2 MiB): {}", resp.status());
    let echoed: Value = resp.json().context("go-httpbin /post answers JSON")?;
    let data = echoed["data"].as_str().unwrap_or_default();
    ensure!(data.len() == body.len(), "the upstream received all {} bytes (got {})", body.len(), data.len());
    Ok(())
}

#[test]
fn the_brokers_jwks_matches_its_keys() -> Result<()> {
    ensure_control_plane()?;
    let _ring = ring();
    let pf = PortForward::start("broker", 8443)?;
    let base = format!("http://127.0.0.1:{}", pf.local_port);
    let c = client()?;
    let legacy: Value = c.get(format!("{base}/keys")).send()?.json()?;
    let resp = c.get(format!("{base}/keys.jwks")).send()?;
    ensure!(resp.status().is_success(), "/keys.jwks: {}", resp.status());
    let jwks: Value = resp.json()?;
    let keys = jwks["keys"].as_array().context("keys array")?;
    let legacy_keys = legacy["verifying_keys"].as_object().context("legacy verifying_keys")?;
    ensure!(!keys.is_empty() && keys.len() == legacy_keys.len(), "same number of keys: {jwks} vs {legacy}");
    for jwk in keys {
        let kid = jwk["kid"].as_str().context("kid")?;
        ensure!(jwk["kty"] == "OKP" && jwk["crv"] == "Ed25519", "OKP/Ed25519: {jwk}");
        ensure!(jwk["use"] == "sig" && jwk["alg"] == "EdDSA", "sig/EdDSA: {jwk}");
        ensure!(jwk["x"] == legacy_keys[kid], "x matches /keys for {kid}: {jwk}");
    }
    Ok(())
}

#[test]
fn a_blob_upload_with_the_channel_prefixed_headers_succeeds() -> Result<()> {
    ensure_control_plane()?;
    let _ring = ring();
    let instance = unique("tba-blob");
    let credential = seed_e2e_fixture(&instance, &unique("tba-blob-user"), &[], &[])?;
    let pf = PortForward::start("coordinator", 9001)?;
    let url = format!("http://127.0.0.1:{}/v1/blobs", pf.local_port);
    let c = client()?;
    let bytes = format!("triage-batch-a blob {instance}").into_bytes();

    // The channel-prefixed pair (the same headers as the gRPC Session) is accepted.
    let resp = c
        .post(&url)
        .header("x-kubeclaw-channel-instance", &instance)
        .header("x-kubeclaw-channel-credential", &credential)
        .header("content-type", "image/png")
        .body(bytes.clone())
        .send()?;
    ensure!(resp.status().as_u16() == 201, "channel-prefixed upload: {}", resp.status());
    let stored: Value = resp.json()?;
    ensure!(stored["size"] == bytes.len(), "stored size: {stored}");

    // Control: the legacy pair still works.
    let resp = c
        .post(&url)
        .header("x-kubeclaw-instance", &instance)
        .header("authorization", format!("Bearer {credential}"))
        .header("content-type", "image/png")
        .body(bytes.clone())
        .send()?;
    ensure!(resp.status().as_u16() == 201, "legacy upload: {}", resp.status());

    // A mix is never accepted: the channel-prefixed instance with only a legacy credential is a 401.
    let resp = c
        .post(&url)
        .header("x-kubeclaw-channel-instance", &instance)
        .header("authorization", format!("Bearer {credential}"))
        .header("content-type", "image/png")
        .body(bytes)
        .send()?;
    ensure!(resp.status().as_u16() == 401, "a mixed pair is refused: {}", resp.status());
    // The reverse mix: the legacy instance header with only a channel-prefixed credential.
    let resp = c
        .post(&url)
        .header("x-kubeclaw-instance", &instance)
        .header("x-kubeclaw-channel-credential", &credential)
        .header("content-type", "image/png")
        .body(b"reverse mix".to_vec())
        .send()?;
    ensure!(resp.status().as_u16() == 401, "the reverse mixed pair is refused: {}", resp.status());
    Ok(())
}
