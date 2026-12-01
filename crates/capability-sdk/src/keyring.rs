//! The minting `KeyRing` (feature `mint`): "authors don't need this". It signs tokens, which only the broker does in
//! production; the capability conformance harness and tests use it. Moved from `kubeclaw-broker`'s `token` module;
//! every signing path is byte-identical to the broker's.

use std::collections::BTreeMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use ed25519_dalek::pkcs8::EncodePrivateKey;
use ed25519_dalek::SigningKey;
use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header};
use serde::{Deserialize, Serialize};

use crate::claims::{
    IdentityTokenClaims, PrincipalClaims, LIFECYCLE_PURPOSE, LIFECYCLE_SUBJECT, PROBE_PURPOSE,
    PROBE_SUBJECT, TYP_IDENTITY,
};
use crate::verify::VerifyingKeyRing;

/// Ed25519 signing/verification keys, addressed by `kid`. Every token
/// carries its signer's `kid` in the header; `verify` looks the key up by
/// that id rather than trying every known key, so an unknown kid is a
/// one-line rejection rather than N failed signature checks.
///
/// This struct — and its `to_json`/`from_json`/`load` form — is the only
/// place the broker's private signing key exists outside process memory.
/// The serialised form contains that private key **in the clear**: it is
/// written only to a Kubernetes Secret mounted at mode 0400, and the file
/// must never be logged. `load` refuses to read a file that is group- or
/// world-readable, which catches the most common way that mount goes wrong.
/// `Clone` (Task 10 M2a review fix): the coordinator loads one `KeyRing`
/// at startup and hands independent copies to `K8sJobRunner` and
/// `AnthropicProvider` alike (both mint their own tokens against it) --
/// needed the moment a second consumer of the same loaded ring showed up,
/// which nothing before Task 10 exercised. Cloning key material in memory
/// is fine; the sensitive operation this type already guards against is
/// writing it to disk or a wire, which `Clone` has no bearing on.
#[derive(Debug, Clone)]
pub struct KeyRing {
    active_kid: String,
    active_signing_key: SigningKey,
    verifying_keys: BTreeMap<String, [u8; 32]>,
}

/// The on-disk / on-wire form of a `KeyRing`. Kept as a private mirror
/// struct rather than deriving `Serialize`/`Deserialize` on `KeyRing`
/// itself, because the in-memory type is shaped for how keys are *used*
/// (a `SigningKey`, raw verifying-key bytes looked up by kid) while this
/// one is shaped for how they're *stored* (plain base64url text — no
/// binary blobs inside a Secret).
#[derive(Serialize, Deserialize)]
struct KeyRingFile {
    active_kid: String,
    /// base64url (no padding) of the 32-byte Ed25519 signing key seed.
    signing_key_seed: String,
    /// kid -> base64url (no padding) of the 32-byte Ed25519 public key.
    /// Every retired key lives here too, not just the active one — losing a
    /// retired key on restart would make `rotate` meaningless.
    verifying_keys: BTreeMap<String, String>,
}

/// Generates a fresh Ed25519 keypair. Only the raw key material is kept:
/// `EncodingKey`/`DecodingKey` (the jsonwebtoken wrapper types) implement
/// neither `Serialize` nor `Deserialize`, so a `KeyRing` that stored them
/// directly could never survive a restart. `mint`, `verify` and `to_json`
/// each build the wrapper they need from this raw material on demand.
fn fresh_keypair() -> (SigningKey, [u8; 32]) {
    let signing_key = SigningKey::generate(&mut rand::rngs::OsRng);
    let verifying_key_bytes = signing_key.verifying_key().to_bytes();
    (signing_key, verifying_key_bytes)
}

impl KeyRing {
    /// Generates a fresh keypair as the sole, active key under `active_kid`.
    /// This is what tests use to build a self-contained ring of trust, and
    /// what an operator uses (via `kubeclaw-broker init-keyring`, Task 10)
    /// to create the file a running broker loads.
    pub fn generate(active_kid: &str) -> KeyRing {
        let (signing_key, verifying_key_bytes) = fresh_keypair();
        let mut verifying_keys = BTreeMap::new();
        verifying_keys.insert(active_kid.to_string(), verifying_key_bytes);
        KeyRing {
            active_kid: active_kid.to_string(),
            active_signing_key: signing_key,
            verifying_keys,
        }
    }

    /// Serializes this ring — active kid, active signing key, and every
    /// retired verification key — to JSON. The output contains a private
    /// key in the clear; treat it exactly like the secret material it is.
    pub fn to_json(&self) -> anyhow::Result<String> {
        let file = KeyRingFile {
            active_kid: self.active_kid.clone(),
            signing_key_seed: URL_SAFE_NO_PAD.encode(self.active_signing_key.to_bytes()),
            verifying_keys: self
                .verifying_keys
                .iter()
                .map(|(kid, bytes)| (kid.clone(), URL_SAFE_NO_PAD.encode(bytes)))
                .collect(),
        };
        Ok(serde_json::to_string_pretty(&file)?)
    }

    /// Reconstructs a ring from `to_json`'s output. Retired verification
    /// keys round-trip along with the active signing key — rotation is only
    /// meaningful if a token signed before a rotation still verifies after
    /// the process that rotated it has restarted.
    pub fn from_json(s: &str) -> anyhow::Result<KeyRing> {
        let file: KeyRingFile = serde_json::from_str(s)?;
        let seed = URL_SAFE_NO_PAD
            .decode(&file.signing_key_seed)
            .map_err(|e| anyhow::anyhow!("signing key seed is not valid base64url: {e}"))?;
        let seed: [u8; 32] = seed
            .try_into()
            .map_err(|_| anyhow::anyhow!("signing key seed must be exactly 32 bytes"))?;
        let active_signing_key = SigningKey::from_bytes(&seed);

        let mut verifying_keys = BTreeMap::new();
        for (kid, encoded) in file.verifying_keys {
            let raw = URL_SAFE_NO_PAD.decode(&encoded).map_err(|e| {
                anyhow::anyhow!("verifying key for kid {kid} is not valid base64url: {e}")
            })?;
            let raw: [u8; 32] = raw.try_into().map_err(|_| {
                anyhow::anyhow!("verifying key for kid {kid} must be exactly 32 bytes")
            })?;
            verifying_keys.insert(kid, raw);
        }
        Ok(KeyRing {
            active_kid: file.active_kid,
            active_signing_key,
            verifying_keys,
        })
    }

    /// Loads a ring from a file on disk — the only way the `kubeclaw-broker`
    /// binary ever obtains one; it never generates its own (Task 10).
    /// Refuses to read a file that is world-readable, but permits
    /// group-readable: this file holds a plaintext private key, and the
    /// threat model this check defends against is other users on a shared
    /// host, or another container/pod entirely - `0o007` (reject any
    /// "other" bit) still covers that. Group-read is not a meaningful
    /// exposure here: a Kubernetes Secret volume is always root-owned, so
    /// group-read plus `fsGroup` is the *only* way a non-root container can
    /// ever read it, and the only processes sharing that group are other
    /// containers in the same pod's own mount namespace - not a privilege
    /// boundary this key needs to defend against.
    ///
    /// This was originally `mode & 0o077 != 0` (reject group- *or*
    /// world-readable), which forces root: the sole permission combination
    /// satisfying "group- and world-readable both forbidden" on a
    /// root-owned Secret-volume file is 0400 read by root itself. That
    /// made the one component holding every plaintext secret in the system
    /// run as root - strictly worse than the world-readable file this check
    /// was written to prevent. Relaxed after e2e testing against a real
    /// Kubernetes Secret volume surfaced exactly that chain (Tasks 15/16).
    pub fn load(path: &std::path::Path) -> anyhow::Result<KeyRing> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(path)
                .map_err(|e| anyhow::anyhow!("statting keyring at {}: {e}", path.display()))?
                .permissions()
                .mode();
            if mode & 0o007 != 0 {
                anyhow::bail!(
                    "refusing to load keyring at {}: mode {:o} is world-readable; it must be at most \
                     0440 (owner/group read only) because it contains a plaintext private signing key",
                    path.display(),
                    mode & 0o777
                );
            }
        }
        let raw = std::fs::read_to_string(path)
            .map_err(|e| anyhow::anyhow!("reading keyring at {}: {e}", path.display()))?;
        KeyRing::from_json(&raw)
    }

    /// Mints an identity token asserting who a turn is for, scoped to the one
    /// capability (`audience`) it's valid against. `principal`,
    /// `channel_instance` and `conversation_ref` must come from pinned turn
    /// context on the caller's side, never from caller-supplied arguments
    /// chosen per-call — this function only signs what it's given. Carries
    /// no principal claims — listing tokens and callers that need none use this;
    /// `mint_identity_with` adds them.
    pub fn mint_identity(
        &self,
        principal: &str,
        channel_instance: &str,
        conversation_ref: &str,
        audience: &str,
        ttl: Duration,
    ) -> anyhow::Result<String> {
        self.mint_identity_with(
            principal,
            channel_instance,
            conversation_ref,
            audience,
            &PrincipalClaims::default(),
            ttl,
        )
    }

    /// `mint_identity` plus the optional principal claims (spec §4.2). Like
    /// `mint_identity` this only signs what it is given: the caller (the
    /// coordinator's `mint_workload_identity`) has already applied the
    /// workload's declaration, the D4 suppression and the group filter.
    pub fn mint_identity_with(
        &self,
        principal: &str,
        channel_instance: &str,
        conversation_ref: &str,
        audience: &str,
        claims: &PrincipalClaims,
        ttl: Duration,
    ) -> anyhow::Result<String> {
        self.mint_identity_wire(
            principal,
            channel_instance,
            conversation_ref,
            audience,
            claims,
            None,
            ttl,
        )
    }

    /// `mint_identity_with` plus a `purpose` (`Some(TASK_EVENT_PURPOSE)` for a task-completion delivery). `None` is exactly
    /// `mint_identity_with`: an ordinary token carries no `purpose` member.
    #[allow(clippy::too_many_arguments)]
    pub fn mint_identity_with_purpose(
        &self,
        principal: &str,
        channel_instance: &str,
        conversation_ref: &str,
        audience: &str,
        claims: &PrincipalClaims,
        purpose: Option<&str>,
        ttl: Duration,
    ) -> anyhow::Result<String> {
        self.mint_identity_wire(
            principal,
            channel_instance,
            conversation_ref,
            audience,
            claims,
            purpose,
            ttl,
        )
    }

    /// The coordinator's health-probe identity (G6c): `sub = channel_instance = conversation_ref = PROBE_SUBJECT`,
    /// `purpose = "probe"`, no principal claims (clarification (d)). Claim-free like `mint_identity`.
    pub fn mint_probe_identity(&self, audience: &str, ttl: Duration) -> anyhow::Result<String> {
        self.mint_identity_wire(
            PROBE_SUBJECT,
            PROBE_SUBJECT,
            PROBE_SUBJECT,
            audience,
            &PrincipalClaims::default(),
            Some(PROBE_PURPOSE),
            ttl,
        )
    }

    /// The identity of a principal-lifecycle delivery (forgejo #99): `sub = channel_instance = conversation_ref =
    /// LIFECYCLE_SUBJECT`, `purpose = "lifecycle"`, no principal claims (the probe token's shape). The principal the event is about
    /// travels in the call arguments, never in the token.
    pub fn mint_lifecycle_identity(&self, audience: &str, ttl: Duration) -> anyhow::Result<String> {
        self.mint_identity_wire(
            LIFECYCLE_SUBJECT,
            LIFECYCLE_SUBJECT,
            LIFECYCLE_SUBJECT,
            audience,
            &PrincipalClaims::default(),
            Some(LIFECYCLE_PURPOSE),
            ttl,
        )
    }

    /// FOR THE CAPABILITY CONFORMANCE KIT ONLY (check C10); not part of the supported API. An identity-SHAPED token (with the right `aud`, a principal and
    /// `channel_instance`/`conversation_ref`) whose `typ` is `typ` instead of `identity`, so only a verifier that checks `typ`
    /// refuses it. Refuses `typ == identity` (that is `mint_identity`). Like every mint it only signs with the ring's key.
    #[doc(hidden)]
    pub fn mint_identity_with_other_typ(
        &self,
        typ: &str,
        principal: &str,
        audience: &str,
        ttl: Duration,
    ) -> anyhow::Result<String> {
        anyhow::ensure!(
            typ != TYP_IDENTITY,
            "mint_identity_with_other_typ is for non-identity types"
        );
        let wire = IdentityTokenClaims {
            typ: typ.to_string(),
            aud: audience.to_string(),
            sub: principal.to_string(),
            channel_instance: "conformance".to_string(),
            conversation_ref: "conformance".to_string(),
            exp: Self::expiry_secs(ttl)?,
            channel_verified: None,
            channel_trust: None,
            username: None,
            email: None,
            groups: None,
            conversation_kind: None,
            purpose: None,
        };
        self.sign(&wire)
    }

    // ponytail: eight positional arguments is the honest shape of the one shared signer (as `build_job_spec`).
    #[allow(clippy::too_many_arguments)]
    fn mint_identity_wire(
        &self,
        principal: &str,
        channel_instance: &str,
        conversation_ref: &str,
        audience: &str,
        claims: &PrincipalClaims,
        purpose: Option<&str>,
        ttl: Duration,
    ) -> anyhow::Result<String> {
        let exp = Self::expiry_secs(ttl)?;
        let wire = IdentityTokenClaims {
            typ: TYP_IDENTITY.to_string(),
            aud: audience.to_string(),
            sub: principal.to_string(),
            channel_instance: channel_instance.to_string(),
            conversation_ref: conversation_ref.to_string(),
            exp,
            channel_verified: claims.channel_verified,
            channel_trust: claims.channel_trust.clone(),
            username: claims.username.clone(),
            email: claims.email.clone(),
            groups: claims.groups.clone(),
            conversation_kind: claims.conversation_kind.clone(),
            purpose: purpose.map(str::to_string),
        };
        self.sign(&wire)
    }

    /// Public keys only — the `kid -> base64url public key` half of this
    /// ring, with no `active_kid` and no `SigningKey`. Safe to hand to a T2
    /// capability (via `GET /keys`): it can verify identity tokens, and
    /// cannot mint anything.
    pub fn verifying_only(&self) -> VerifyingKeyRing {
        VerifyingKeyRing {
            verifying_keys: self
                .verifying_keys
                .iter()
                .map(|(kid, bytes)| (kid.clone(), URL_SAFE_NO_PAD.encode(bytes)))
                .collect(),
        }
    }

    /// `SystemTime::now() + ttl`, truncated to whole Unix seconds — the `exp`
    /// claim shape `mint`, `mint_identity` and `mint_tunnel` all need.
    ///
    /// Fails closed instead of panicking on an oversized `ttl` (BLOCKING,
    /// spec review round 2): `SystemTime`'s `Add<Duration>` impl (what the
    /// old `SystemTime::now() + ttl` used) panics on overflow, and `ttl` is
    /// caller-supplied all the way from the admin tunnel-token mint route
    /// (T18) -- a request naming `ttl_secs: u64::MAX` must not be able to
    /// crash the handler task. `checked_add` turns that overflow into an
    /// `Err` instead. The route itself additionally caps `ttl_secs` well
    /// below anything that could overflow, but this is the library-level
    /// backstop for every caller of `mint`/`mint_identity`/`mint_tunnel`,
    /// not just this one route.
    ///
    /// The trailing `as i64` cast had the same class of bug one level down:
    /// `.as_secs()` is `u64`, and a value at or beyond `i64::MAX` seconds
    /// would silently wrap to a negative `exp` instead of erroring.
    /// `i64::try_from` turns that into a checked, explicit failure too.
    #[doc(hidden)]
    pub fn expiry_secs(ttl: Duration) -> anyhow::Result<i64> {
        let expiry = SystemTime::now()
            .checked_add(ttl)
            .ok_or_else(|| anyhow::anyhow!("ttl {ttl:?} added to the current time overflows"))?;
        let secs = expiry
            .duration_since(UNIX_EPOCH)
            .map_err(|e| anyhow::anyhow!("system clock is before the Unix epoch: {e}"))?
            .as_secs();
        i64::try_from(secs)
            .map_err(|_| anyhow::anyhow!("expiry of {secs} seconds since the epoch overflows i64"))
    }

    /// Shared signing step for `mint` and `mint_identity`: everything about
    /// building and signing the JWT is identical between a broker token and
    /// an identity token except which claims struct goes in, so that
    /// mechanics live in exactly one place rather than two copies that could
    /// drift.
    #[doc(hidden)]
    pub fn sign<T: Serialize>(&self, claims: &T) -> anyhow::Result<String> {
        let mut header = Header::new(Algorithm::EdDSA);
        header.kid = Some(self.active_kid.clone());

        // `EncodingKey::from_ed_der` wants a PKCS8 DER private key — exactly
        // what `SigningKey::to_pkcs8_der` produces — built fresh here since
        // `EncodingKey` isn't something a `KeyRing` can store serializably.
        let der = self
            .active_signing_key
            .to_pkcs8_der()
            .map_err(|e| anyhow::anyhow!("PKCS8-encoding the active signing key: {e}"))?;
        let encoding_key = EncodingKey::from_ed_der(der.as_bytes());
        Ok(jsonwebtoken::encode(&header, claims, &encoding_key)?)
    }

    /// Shared by every `KeyRing` verifier: resolves the token's `kid` header
    /// to a verifying key. An unknown `kid`, a missing `kid` or an unusable
    /// key is `Err` before any signature is checked.
    ///
    /// `DecodingKey::from_ed_components` wants the raw 32-byte public key,
    /// base64url-encoded with no padding (the JWK `"x"` convention for OKP
    /// keys, RFC 8037), built fresh because `DecodingKey` isn't stored.
    #[doc(hidden)]
    pub fn decoding_key(&self, token: &str) -> anyhow::Result<DecodingKey> {
        let header = jsonwebtoken::decode_header(token)?;
        let kid = header
            .kid
            .ok_or_else(|| anyhow::anyhow!("token has no kid header"))?;
        let verifying_key_bytes = self
            .verifying_keys
            .get(&kid)
            .ok_or_else(|| anyhow::anyhow!("unknown signing key id: {kid}"))?;
        let x = URL_SAFE_NO_PAD.encode(verifying_key_bytes);
        DecodingKey::from_ed_components(&x)
            .map_err(|e| anyhow::anyhow!("verifying key for kid {kid} is invalid: {e}"))
    }

    /// Adds a new active signing key under `new_kid`. The previous key stays
    /// in the verification set (verify-only, never signs again) so tokens
    /// minted moments before a rotation aren't stranded mid-flight — and,
    /// via `to_json`, survives a restart too.
    pub fn rotate(&mut self, new_kid: &str) {
        let (signing_key, verifying_key_bytes) = fresh_keypair();
        self.verifying_keys
            .insert(new_kid.to_string(), verifying_key_bytes);
        self.active_signing_key = signing_key;
        self.active_kid = new_kid.to_string();
    }
}
