//! The suite's own `/keys` and `/keys.jwks` endpoints (broker shapes) and the tokens it signs.
use axum::{extract::State, routing::get, Json, Router};
use base64::Engine;
use kubeclaw_capability_sdk::{KeyRing, VerifyingKeyRing};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

pub type SharedRing = Arc<Mutex<KeyRing>>;
pub const PRINCIPAL: &str = "00000000-0000-4000-8000-000000000109";
const TTL: Duration = Duration::from_secs(120);

/// Serves `GET /keys` and `GET /keys.jwks` (the verifying half of `ring`, in the broker's two shapes) on `listener` until dropped.
pub async fn serve_keys(listener: tokio::net::TcpListener, ring: SharedRing) {
    async fn keys(State(r): State<SharedRing>) -> Json<VerifyingKeyRing> {
        Json(r.lock().unwrap_or_else(|e| e.into_inner()).verifying_only())
    }
    async fn jwks(State(r): State<SharedRing>) -> Json<serde_json::Value> {
        Json(
            r.lock()
                .unwrap_or_else(|e| e.into_inner())
                .verifying_only()
                .to_jwks(),
        )
    }
    let app = Router::new()
        .route("/keys", get(keys))
        .route("/keys.jwks", get(jwks))
        .with_state(ring);
    if let Err(e) = axum::serve(listener, app).await {
        eprintln!("conformance /keys server stopped: {e}");
    }
}

fn mint(ring: &SharedRing, audience: &str, ttl: Duration) -> anyhow::Result<String> {
    ring.lock()
        .unwrap_or_else(|e| e.into_inner())
        .mint_identity(PRINCIPAL, "conformance", "conformance", audience, ttl)
}

pub fn identity_token(ring: &SharedRing, audience: &str) -> anyhow::Result<String> {
    mint(ring, audience, TTL)
}

pub fn probe_token(ring: &SharedRing, audience: &str) -> anyhow::Result<String> {
    ring.lock()
        .unwrap_or_else(|e| e.into_inner())
        .mint_probe_identity(audience, TTL)
}

/// 1 s TTL; C9 sleeps 2.1 s before using it.
pub fn short_lived_token(ring: &SharedRing, audience: &str) -> anyhow::Result<String> {
    mint(ring, audience, Duration::from_secs(1))
}

/// Validly signed, identity-shaped, with the RIGHT `aud`, but `typ` is `typ` (broker or tunnel): only a
/// verifier that checks `typ` can refuse it.
pub fn wrong_typ_token(ring: &SharedRing, audience: &str, typ: &str) -> anyhow::Result<String> {
    ring.lock()
        .unwrap_or_else(|e| e.into_inner())
        .mint_identity_with_other_typ(typ, PRINCIPAL, audience, TTL)
}

/// The coordinator's lifecycle-delivery identity (`purpose = "lifecycle"`).
pub fn lifecycle_token(ring: &SharedRing, audience: &str) -> anyhow::Result<String> {
    ring.lock()
        .unwrap_or_else(|e| e.into_inner())
        .mint_lifecycle_identity(audience, TTL)
}

/// The coordinator's task-completion delivery identity (`purpose = "task_event"`, an empty `conversation_ref`, no declared claims).
pub fn task_event_token(ring: &SharedRing, audience: &str) -> anyhow::Result<String> {
    ring.lock()
        .unwrap_or_else(|e| e.into_inner())
        .mint_identity_with_purpose(
            PRINCIPAL,
            "conformance",
            "",
            audience,
            &kubeclaw_capability_sdk::PrincipalClaims::default(),
            Some(kubeclaw_capability_sdk::TASK_EVENT_PURPOSE),
            TTL,
        )
}

/// Claims the served kid but is signed by an unrelated key.
pub fn forged_token(kid: &str, audience: &str) -> anyhow::Result<String> {
    KeyRing::generate(kid).mint_identity(PRINCIPAL, "conformance", "conformance", audience, TTL)
}

pub fn rotate(ring: &SharedRing, new_kid: &str) {
    ring.lock()
        .unwrap_or_else(|e| e.into_inner())
        .rotate(new_kid);
}

/// `KeyRing` has no `active_kid()`; the kid is in the JWT header of anything it signs.
pub fn active_kid(ring: &SharedRing) -> String {
    let token = probe_token(ring, "x").expect("mint probe token");
    let header = token.split('.').next().expect("jwt header segment");
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(header)
        .expect("jwt header is base64url");
    let v: serde_json::Value = serde_json::from_slice(&bytes).expect("jwt header is json");
    v["kid"].as_str().expect("kid in header").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ring() -> SharedRing {
        Arc::new(Mutex::new(kubeclaw_capability_sdk::KeyRing::generate(
            "conformance-1",
        )))
    }

    async fn serve(r: &SharedRing) -> String {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        tokio::spawn(serve_keys(l, r.clone()));
        format!("http://127.0.0.1:{port}/keys")
    }

    async fn fetch(url: &str) -> (serde_json::Value, VerifyingKeyRing) {
        let text = reqwest::get(url).await.unwrap().text().await.unwrap();
        (
            serde_json::from_str(&text).unwrap(),
            serde_json::from_str(&text).unwrap(),
        )
    }

    #[tokio::test]
    async fn keys_served_and_token_verifies() {
        let r = ring();
        let url = serve(&r).await;
        let (raw, vk) = fetch(&url).await;
        let kids: Vec<_> = raw["verifying_keys"].as_object().unwrap().keys().collect();
        assert_eq!(kids, ["conformance-1"]);
        let c = vk
            .verify_identity(&identity_token(&r, "echo").unwrap(), "echo")
            .unwrap();
        assert_eq!(c.principal, PRINCIPAL);
    }

    #[tokio::test]
    async fn rotation_lists_both_kids_and_new_key_verifies() {
        let r = ring();
        let url = serve(&r).await;
        rotate(&r, "conformance-2");
        let (raw, vk) = fetch(&url).await;
        let obj = raw["verifying_keys"].as_object().unwrap();
        assert!(obj.contains_key("conformance-1") && obj.contains_key("conformance-2"));
        vk.verify_identity(&identity_token(&r, "echo").unwrap(), "echo")
            .unwrap();
    }

    #[tokio::test]
    async fn short_lived_token_expires() {
        let r = ring();
        let vk = r.lock().unwrap().verifying_only();
        let t = short_lived_token(&r, "echo").unwrap();
        vk.verify_identity(&t, "echo").unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(2100)).await;
        assert!(vk.verify_identity(&t, "echo").is_err());
    }

    #[test]
    fn wrong_typ_token_has_the_right_aud_and_is_refused_for_typ_alone() {
        let r = ring();
        let vk = r.lock().unwrap().verifying_only();
        for typ in ["broker", "tunnel"] {
            let t = wrong_typ_token(&r, "echo", typ).unwrap();
            let err = vk.verify_identity(&t, "echo").unwrap_err().to_string();
            assert!(
                err.contains("typ"),
                "{typ}: refused for typ, not aud: {err}"
            );
        }
    }

    #[test]
    fn lifecycle_token_verifies_with_lifecycle_purpose() {
        let r = ring();
        let vk = r.lock().unwrap().verifying_only();
        let c = vk
            .verify_identity(&lifecycle_token(&r, "echo").unwrap(), "echo")
            .unwrap();
        assert_eq!(c.purpose.as_deref(), Some("lifecycle"));
    }

    #[test]
    fn task_event_token_verifies_with_the_task_event_purpose_and_an_empty_conversation_ref() {
        let r = ring();
        // mint first: the lock guard of the verifying ring would be held across the mint's own lock (self-deadlock)
        let token = task_event_token(&r, "echo").unwrap();
        let vk = r.lock().unwrap().verifying_only();
        let c = vk.verify_identity(&token, "echo").unwrap();
        assert_eq!(c.purpose.as_deref(), Some("task_event"));
        assert_eq!(
            (c.principal.as_str(), c.conversation_ref.as_str()),
            (PRINCIPAL, "")
        );
    }

    #[tokio::test]
    async fn jwks_served_with_the_same_keys_including_after_rotation() {
        let r = ring();
        let base = serve(&r).await;
        rotate(&r, "conformance-2");
        let jwks: serde_json::Value = reqwest::get(format!("{base}.jwks"))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let (raw, _) = fetch(&base).await;
        let keys = jwks["keys"].as_array().unwrap();
        assert_eq!(keys.len(), 2, "{jwks}");
        for k in keys {
            let kid = k["kid"].as_str().unwrap();
            assert_eq!(k["x"], raw["verifying_keys"][kid]);
            assert_eq!(
                (
                    k["kty"].as_str(),
                    k["crv"].as_str(),
                    k["use"].as_str(),
                    k["alg"].as_str()
                ),
                (Some("OKP"), Some("Ed25519"), Some("sig"), Some("EdDSA"))
            );
        }
    }

    #[test]
    fn forged_token_rejected() {
        let r = ring();
        let vk = r.lock().unwrap().verifying_only();
        // Control: the real ring's own token with the same kid and audience verifies,
        // so the forged failure below is attributable to the signature alone.
        let real = identity_token(&r, "echo").unwrap();
        vk.verify_identity(&real, "echo").unwrap();
        let t = forged_token("conformance-1", "echo").unwrap();
        assert!(vk.verify_identity(&t, "echo").is_err());
    }

    #[test]
    fn active_kid_follows_rotation() {
        let r = ring();
        assert_eq!(active_kid(&r), "conformance-1");
        rotate(&r, "conformance-2");
        assert_eq!(active_kid(&r), "conformance-2");
    }

    #[test]
    fn wrong_audience_rejected() {
        let r = ring();
        let vk = r.lock().unwrap().verifying_only();
        assert!(vk
            .verify_identity(&identity_token(&r, "other").unwrap(), "echo")
            .is_err());
    }

    #[test]
    fn probe_token_verifies_with_probe_subject() {
        let r = ring();
        let vk = r.lock().unwrap().verifying_only();
        let c = vk
            .verify_identity(&probe_token(&r, "echo").unwrap(), "echo")
            .unwrap();
        assert_eq!(c.principal, "kubeclaw-probe");
    }
}
