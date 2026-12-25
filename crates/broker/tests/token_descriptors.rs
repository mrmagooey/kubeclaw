//! A broker token carrying descriptors is still an ordinary broker token for every consumer that does not read
//! `svc`: it verifies through the public KeyRing::verify, and its payload stays within the size the workload env can
//! carry.
use std::time::Duration;

use kubeclaw_broker::{CredentialId, KeyRing, ServicePosition, SvcDescriptor, SvcSecret};

#[test]
fn a_token_with_sixteen_descriptors_verifies_through_the_public_verifying_ring() {
    let ring = KeyRing::generate("k1");
    let user = uuid::Uuid::from_u128(0xAA);
    let svc: Vec<SvcDescriptor> = (1..=16u128)
        .map(|n| SvcDescriptor {
            id: uuid::Uuid::from_u128(n),
            owner: Some(user),
            host: format!("service-{n}.example.com"),
            port: 443,
            path_prefix: "/v1/some/long/prefix".into(),
            position: ServicePosition::Header {
                name: "X-Api-Key".into(),
            },
            secret: SvcSecret::Managed {
                key: uuid::Uuid::from_u128(n).to_string(),
            },
            template: false,
        })
        .collect();
    let token = ring
        .mint_job_with_services(
            uuid::Uuid::from_u128(1),
            &user.to_string(),
            &[CredentialId("anthropic".into())],
            &user.to_string(),
            &svc,
            Duration::from_secs(60),
            &kubeclaw_broker::ScopeClaim::Unscoped,
        )
        .unwrap();
    // Everything a workload env var or k8s Secret value will have to carry.
    assert!(token.len() < 16 * 1024, "token is {} bytes", token.len());
    let claims = ring.verify(&token).unwrap();
    assert_eq!(claims.svc, svc);
    assert_eq!(claims.pri, user.to_string());
}

#[test]
fn a_tunnel_token_minted_the_old_way_has_no_descriptors() {
    let ring = KeyRing::generate("k1");
    let t = ring
        .mint_tunnel(
            "w",
            "p",
            &[CredentialId("echo".into())],
            Duration::from_secs(60),
        )
        .unwrap();
    let c = ring.verify_tunnel(&t).unwrap();
    assert!(c.svc.is_empty());
    assert_eq!(c.pri, "");
}

#[test]
fn service_position_round_trips_and_refuses_an_unknown_tag() {
    use serde_json::json;
    for (j, want) in [
        (json!({"type":"query","param":"api_key"}), ServicePosition::Query { param: "api_key".into() }),
        (json!({"type":"json_body","field":"api_key"}), ServicePosition::JsonBody { field: "api_key".into() }),
        (json!({"type":"header","name":"X-K"}), ServicePosition::Header { name: "X-K".into() }),
        (json!({"type":"body","field":"f"}), ServicePosition::Body { field: "f".into() }),
    ] {
        let got: ServicePosition = serde_json::from_value(j.clone()).unwrap();
        assert_eq!(got, want);
        assert_eq!(serde_json::to_value(&got).unwrap(), j);
    }
    // Version skew (spec 7): a binary that does not know a position refuses the whole descriptor. Pinned via an unknown tag,
    // which is exactly what an older broker sees for `query`/`json_body`.
    for bad in [json!({"type":"cookie","name":"x"}), json!({"type":"query"}), json!({"type":"json_body","param":"x"})] {
        assert!(serde_json::from_value::<ServicePosition>(bad.clone()).is_err(), "{bad}");
    }
}
