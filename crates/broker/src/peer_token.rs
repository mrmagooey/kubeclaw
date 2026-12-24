//! The coordinator peer token (HA R10): a replica proves to another that it is a coordinator of the same installation, using the
//! keyring every coordinator already holds. `typ` `coordinator-peer`, `aud` `coordinator-peer`, 30 s lifetime; no other verifier
//! accepts it and it is accepted by no other verifier.

use jsonwebtoken::{Algorithm, Validation};
use kubeclaw_capability_sdk::VerifyingKeyRing;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::token::KeyRing;

/// `typ` of a peer token.
pub const TYP_PEER: &str = "coordinator-peer";
/// The `aud` a peer token is pinned to.
pub const PEER_AUDIENCE: &str = "coordinator-peer";
/// How long a minted peer token lives, and the longest lifetime a verifier accepts.
pub const PEER_TTL_SECS: i64 = 30;
const PEER_MAX_JTI_LEN: usize = 64;

/// Claims of a peer token: `{typ, aud, jti, iat, exp, from}`. `from` is the sending replica's instance id (an audit hint, not a
/// credential: the signature is the proof).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerClaims {
    pub typ: String,
    pub aud: String,
    pub jti: String,
    pub iat: i64,
    pub exp: i64,
    pub from: String,
}

impl KeyRing {
    /// Mints a peer token naming `from` as the sending replica.
    pub fn mint_peer(&self, from: Uuid) -> anyhow::Result<String> {
        let iat = kubeclaw_capability_sdk::KeyRing::expiry_secs(std::time::Duration::ZERO)?;
        let exp = iat
            .checked_add(PEER_TTL_SECS)
            .ok_or_else(|| anyhow::anyhow!("peer token expiry overflows i64"))?;
        self.sign(&PeerClaims {
            typ: TYP_PEER.to_string(),
            aud: PEER_AUDIENCE.to_string(),
            jti: Uuid::new_v4().to_string(),
            iat,
            exp,
            from: from.to_string(),
        })
    }
}

/// The verifier of peer tokens, as an extension trait on the SDK's `VerifyingKeyRing`.
pub trait PeerVerify {
    /// Fully fail-closed verification against the current clock.
    fn verify_peer(&self, token: &str) -> anyhow::Result<PeerClaims>;
}

impl PeerVerify for VerifyingKeyRing {
    /// Unknown `kid`, bad signature, expiry (zero leeway), `aud != coordinator-peer`, `typ != coordinator-peer`, a lifetime outside
    /// `1..=30` seconds, or a missing or oversized `jti` are all `Err`.
    fn verify_peer(&self, token: &str) -> anyhow::Result<PeerClaims> {
        let decoding_key = self.decoding_key(token)?;
        let mut validation = Validation::new(Algorithm::EdDSA);
        validation.leeway = 0;
        validation.set_audience(&[PEER_AUDIENCE]);
        validation.set_required_spec_claims(&["exp", "aud"]);
        let claims = jsonwebtoken::decode::<PeerClaims>(token, &decoding_key, &validation)?.claims;
        if claims.typ != TYP_PEER {
            anyhow::bail!("token typ '{}' is not a peer token", claims.typ);
        }
        let lifetime = claims
            .exp
            .checked_sub(claims.iat)
            .ok_or_else(|| anyhow::anyhow!("peer token timestamps overflow"))?;
        if !(1..=PEER_TTL_SECS).contains(&lifetime) {
            anyhow::bail!("peer token lifetime {lifetime}s is outside 1..={PEER_TTL_SECS}s");
        }
        if claims.jti.is_empty() || claims.jti.len() > PEER_MAX_JTI_LEN {
            anyhow::bail!("peer token has no usable jti");
        }
        Ok(claims)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::CredentialId;
    use crate::token::{EgressReportVerify, GATEWAY_AUDIENCE};
    use std::time::Duration;

    fn claims_with(iat_offset: i64, lifetime: i64, aud: &str) -> PeerClaims {
        let iat =
            kubeclaw_capability_sdk::KeyRing::expiry_secs(Duration::ZERO).unwrap() + iat_offset;
        PeerClaims {
            typ: TYP_PEER.into(),
            aud: aud.into(),
            jti: Uuid::new_v4().to_string(),
            iat,
            exp: iat + lifetime,
            from: Uuid::new_v4().to_string(),
        }
    }

    #[test]
    fn a_minted_peer_token_verifies_and_names_its_sender() {
        let ring = KeyRing::generate("k1");
        let from = Uuid::new_v4();
        let token = ring.mint_peer(from).unwrap();
        let claims = ring.verifying_only().verify_peer(&token).unwrap();
        assert_eq!(claims.from, from.to_string());
        assert_eq!(claims.typ, "coordinator-peer");
        assert_eq!(claims.aud, "coordinator-peer");
        assert_eq!(claims.exp - claims.iat, 30);
        assert!(!claims.jti.is_empty());
    }

    #[test]
    fn a_peer_token_is_not_a_delegation_or_egress_token_and_vice_versa() {
        let ring = KeyRing::generate("k1");
        let vr = ring.verifying_only();
        let peer = ring.mint_peer(Uuid::new_v4()).unwrap();
        assert!(vr.verify_peer(&peer).is_ok(), "positive control");
        assert!(ring.verify(&peer).is_err(), "broker verifier");
        assert!(ring.verify_tunnel(&peer).is_err(), "tunnel verifier");
        assert!(
            ring.verify_delegation(&peer).is_err(),
            "delegation verifier"
        );
        assert!(vr.verify_egress_report(&peer).is_err(), "egress verifier");
        assert!(
            vr.verify_identity(&peer, GATEWAY_AUDIENCE).is_err(),
            "identity verifier"
        );
        assert!(
            vr.verify_identity(&peer, PEER_AUDIENCE).is_err(),
            "identity verifier, peer audience"
        );
        let egress = ring.mint_egress_report().unwrap();
        let broker = ring
            .mint(
                "w",
                "p",
                &[CredentialId("a".into())],
                Duration::from_secs(60),
                &crate::ScopeClaim::Unscoped,
            )
            .unwrap();
        let identity = ring
            .mint_identity("p", "chan", "conv", PEER_AUDIENCE, Duration::from_secs(60))
            .unwrap();
        for (name, t) in [
            ("egress", egress),
            ("broker", broker),
            ("identity", identity),
        ] {
            assert!(vr.verify_peer(&t).is_err(), "{name} token as a peer token");
        }
    }

    #[test]
    fn an_expired_or_wrong_audience_peer_token_is_refused() {
        let ring = KeyRing::generate("k1");
        let vr = ring.verifying_only();
        let expired = ring.sign(&claims_with(-60, 30, PEER_AUDIENCE)).unwrap();
        assert!(vr.verify_peer(&expired).is_err(), "expired");
        let wrong = ring.sign(&claims_with(0, 30, "coordinator")).unwrap();
        assert!(vr.verify_peer(&wrong).is_err(), "wrong audience");
        let mut other_typ = claims_with(0, 30, PEER_AUDIENCE);
        other_typ.typ = "egress-report".into();
        assert!(
            vr.verify_peer(&ring.sign(&other_typ).unwrap()).is_err(),
            "wrong typ"
        );
        let mut no_jti = claims_with(0, 30, PEER_AUDIENCE);
        no_jti.jti = String::new();
        assert!(
            vr.verify_peer(&ring.sign(&no_jti).unwrap()).is_err(),
            "empty jti"
        );
        let good = ring.sign(&claims_with(0, 30, PEER_AUDIENCE)).unwrap();
        assert!(vr.verify_peer(&good).is_ok(), "positive control");
        let other_ring = KeyRing::generate("k2");
        assert!(
            other_ring.verifying_only().verify_peer(&good).is_err(),
            "unknown kid"
        );
    }

    #[test]
    fn a_lifetime_over_30_seconds_is_refused() {
        let ring = KeyRing::generate("k1");
        let vr = ring.verifying_only();
        let long = ring.sign(&claims_with(0, 31, PEER_AUDIENCE)).unwrap();
        assert!(vr.verify_peer(&long).is_err(), "31 s");
        let zero = ring.sign(&claims_with(0, 0, PEER_AUDIENCE)).unwrap();
        assert!(vr.verify_peer(&zero).is_err(), "0 s");
        let edge = ring.sign(&claims_with(0, 30, PEER_AUDIENCE)).unwrap();
        assert!(vr.verify_peer(&edge).is_ok(), "30 s");
    }
}
