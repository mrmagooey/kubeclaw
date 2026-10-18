//! The suite's own `/keys` endpoint (broker shape) and the tokens it signs.
use axum::{extract::State, routing::get, Json, Router};
use base64::Engine;
use kubeclaw_broker::{KeyRing, VerifyingKeyRing};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

pub type SharedRing = Arc<Mutex<KeyRing>>;
pub const PRINCIPAL: &str = "00000000-0000-4000-8000-000000000109";
const TTL: Duration = Duration::from_secs(120);

/// Serves `GET /keys` (the verifying half of `ring`) on `listener` until dropped.
pub async fn serve_keys(listener: tokio::net::TcpListener, ring: SharedRing) {
    async fn keys(State(r): State<SharedRing>) -> Json<VerifyingKeyRing> {
        Json(r.lock().unwrap_or_else(|e| e.into_inner()).verifying_only())
    }
    let app = Router::new().route("/keys", get(keys)).with_state(ring);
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

/// Validly signed, but `typ=broker`, so an identity verifier must refuse it.
pub fn broker_typ_token(ring: &SharedRing) -> anyhow::Result<String> {
    ring.lock()
        .unwrap_or_else(|e| e.into_inner())
        .mint("conformance", PRINCIPAL, &[], TTL)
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
        Arc::new(Mutex::new(kubeclaw_broker::KeyRing::generate(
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
    fn broker_typ_token_rejected_as_identity() {
        let r = ring();
        let vk = r.lock().unwrap().verifying_only();
        let t = broker_typ_token(&r).unwrap();
        // Signature is valid for the broker's own verifier...
        r.lock().unwrap().verify(&t).unwrap();
        // ...but it is not an identity token.
        assert!(vk.verify_identity(&t, "echo").is_err());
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
