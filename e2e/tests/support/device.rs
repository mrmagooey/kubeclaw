// e2e/tests/support/device.rs
//
// Shared fixture for the G7 device-bound identity tests (docs/specs/2026-10-09-v2-device-bound-identity.md): ONE attested channel
// instance `device-e2e` of type `device` (verification adapter_attested), fronted by the reference vehicle (in-cluster
// Deployment `channel-device`, e2e/manifests/channel-device.yaml), a seeded native identity `e2e-user` (user `e2e-device-user`)
// and the echo capability. Brought up once per test binary.
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Context, Result};
use serde::Deserialize;

use super::*;

pub const DEVICE_INSTANCE: &str = "device-e2e";
pub const DEVICE_TYPE: &str = "device";
pub const DEVICE_USER: &str = "e2e-device-user";
const ECHO_ENDPOINT: &str = "http://capability-echo.kubeclaw-e2e.svc.cluster.local:8080/mcp";

#[derive(Debug, Clone, Deserialize)]
pub struct Reply {
    pub seq: u64,
    pub turn_id: String,
    pub conversation_ref: String,
    pub text: String,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
}

pub struct Vehicle {
    _pf: PortForward,
    base: String,
    client: reqwest::blocking::Client,
}

impl Vehicle {
    pub fn connect() -> Result<Vehicle> {
        let pf = PortForward::start("channel-device", 8080)?;
        let base = format!("http://127.0.0.1:{}", pf.local_port);
        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()?;
        Ok(Vehicle {
            _pf: pf,
            base,
            client,
        })
    }

    /// Returns `(http status, body)`. `body` keys: native_identity, conversation_ref, text, message_id, fingerprint, kind, control, redeliver.
    pub fn post_inbound(&self, body: &serde_json::Value) -> Result<(u16, serde_json::Value)> {
        let r = self
            .client
            .post(format!("{}/inbound", self.base))
            .json(body)
            .send()
            .context("POST /inbound")?;
        let status = r.status().as_u16();
        Ok((status, r.json().unwrap_or(serde_json::Value::Null)))
    }

    pub fn post_identity_event(&self, native: &str, kind: &str, fingerprint: &str) -> Result<u16> {
        let r = self
            .client
            .post(format!("{}/identity-event", self.base))
            .json(&serde_json::json!({"native_identity": native, "kind": kind, "fingerprint": fingerprint}))
            .send()
            .context("POST /identity-event")?;
        Ok(r.status().as_u16())
    }

    pub fn replies(&self, after: u64) -> Result<(Vec<Reply>, u64)> {
        let v: serde_json::Value = self
            .client
            .get(format!("{}/replies?after={after}", self.base))
            .send()
            .context("GET /replies")?
            .json()?;
        let replies = serde_json::from_value(v["replies"].clone()).context("parsing /replies")?;
        Ok((replies, v["last_seq"].as_u64().unwrap_or(0)))
    }

    pub fn last_seq(&self) -> Result<u64> {
        Ok(self.replies(u64::MAX)?.1)
    }

    /// The first reply for `conv` with `seq > after`, within `budget`.
    pub fn wait_reply(&self, conv: &str, after: u64, budget: Duration) -> Result<Reply> {
        let deadline = Instant::now() + budget;
        loop {
            if let Some(r) = self
                .replies(after)?
                .0
                .into_iter()
                .find(|r| r.conversation_ref == conv)
            {
                return Ok(r);
            }
            if Instant::now() >= deadline {
                bail!("no reply for conversation {conv:?} after seq {after} within {budget:?}");
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    /// Fails if ANY reply for `conv` with `seq > after` shows up within `settle`. Callers pair it with a positive control.
    pub fn assert_no_reply(&self, conv: &str, after: u64, settle: Duration) -> Result<()> {
        let deadline = Instant::now() + settle;
        while Instant::now() < deadline {
            if let Some(r) = self
                .replies(after)?
                .0
                .into_iter()
                .find(|r| r.conversation_ref == conv)
            {
                bail!("unexpected reply for conversation {conv:?}: {r:?}");
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        Ok(())
    }
}

pub struct DeviceEnv {
    pub admin: AdminSession,
    pub vehicle: Vehicle,
}

impl DeviceEnv {
    /// Sends one message as `who` and waits for its reply on `conv`.
    pub fn say_full(
        &self,
        who: &str,
        conv: &str,
        kind: &str,
        text: &str,
        fingerprint: &str,
        message_id: &str,
    ) -> Result<Reply> {
        let after = self.vehicle.last_seq()?;
        let (status, body) = self.vehicle.post_inbound(&serde_json::json!({
            "native_identity": who, "conversation_ref": conv, "text": text, "kind": kind,
            "fingerprint": fingerprint, "message_id": message_id,
        }))?;
        ensure!(
            status == 202,
            "the vehicle refused the inbound ({status}): {body}"
        );
        self.vehicle
            .wait_reply(conv, after, Duration::from_secs(90))
    }

    /// A DIRECT message with no fingerprint and a fresh message id.
    pub fn say(&self, who: &str, conv: &str, text: &str) -> Result<Reply> {
        self.say_full(who, conv, "direct", text, "", &unique("m"))
    }
}

/// Fails fast, naming the command, when the cluster predates this change (the overlay and the images are applied only by
/// `kubectl apply -k e2e/manifests` / `bash e2e/build-images.sh`).
pub fn device_configured() -> Result<()> {
    kubectl(&["-n", NAMESPACE, "get", "deployment/channel-device", "-o", "name"]).map_err(|e| {
        anyhow::anyhow!(
            "PRECONDITION: deployment/channel-device is missing ({e:#}): run `bash e2e/build-images.sh` then \
             `kubectl --context kubeclaw-v2 apply -k e2e/manifests` (cluster-up.sh does both)"
        )
    })?;
    // The deployed coordinator must know the scheme: a stale image would answer the seed below with an opaque CHECK violation.
    let has_role = psql_scalar("SELECT count(*) FROM role WHERE name = 'attested-ceiling'")?;
    ensure!(
        has_role.trim() == "1",
        "PRECONDITION: the role attested-ceiling does not exist (migration 0033 not applied): the deployed coordinator image predates \
         G7; run `bash e2e/build-images.sh` then `kubectl --context kubeclaw-v2 apply -k e2e/manifests` and restart deployment/coordinator"
    );
    Ok(())
}

/// Once per test binary: bring up broker+coordinator, seed the attested instance and its native `e2e-user`, hand the vehicle its
/// credential and wait for it.
pub fn device_env() -> &'static DeviceEnv {
    static ENV: OnceLock<DeviceEnv> = OnceLock::new();
    ENV.get_or_init(|| {
        let _ring = shared_ring();
        device_configured().unwrap_or_else(|e| panic!("{e:#}"));
        let admin = admin_session("e2e-device-admin", "device-admin-pw-e2e").expect("admin session");
        let credential = seed_e2e_fixture_with_capability_and_type(
            DEVICE_INSTANCE,
            DEVICE_TYPE,
            DEVICE_USER,
            &["capability:echo"],
            &[("echo", ECHO_ENDPOINT, &[])],
            &[
                "--verification", "adapter_attested",
                "--capability-identity-claims", r#"echo:{"username":true,"groups":{"prefixes":["auth"]}}"#,
            ],
        )
        .expect("seeding the attested device fixture");
        // Anonymous turns need a funded channel-level llm_turn bucket (quota fails closed for the anonymous principal otherwise).
        psql_scalar("DELETE FROM quota_bucket WHERE channel_instance_id = 'device-e2e' AND principal IS NULL").expect("clearing the old bucket");
        psql_scalar("INSERT INTO quota_bucket (principal, channel_instance_id, kind, tokens, capacity, refill_per_second, updated_at) VALUES (NULL, 'device-e2e', 'llm_turn', 1000.0, 1000.0, 10.0, now())").expect("anonymous llm_turn bucket");
        create_binary_secret("channel-device-credentials", "credential", credential.as_bytes()).expect("credential secret");
        restart_deployment_and_wait_stable("channel-device", "app=channel-device").unwrap_or_else(|e| {
            panic!("channel-device never became ready ({e:#}); if the pod shows ErrImageNeverPull run `bash e2e/build-images.sh`")
        });
        wait_for_ready("capability-echo").expect("capability-echo");
        let vehicle = Vehicle::connect().expect("vehicle port-forward");
        // The vehicle registers asynchronously: a first DM proves the link is up (retry while the session attaches).
        let env = DeviceEnv { admin, vehicle };
        let mut attached = false;
        for _ in 0..12 {
            let conv = unique("conv-warm");
            let after = env.vehicle.last_seq().expect("vehicle /replies");
            let _ = env.vehicle.post_inbound(&serde_json::json!({"native_identity": "e2e-user", "conversation_ref": conv, "text": "warm-up", "kind": "direct", "message_id": unique("w")}));
            if env.vehicle.wait_reply(&conv, after, Duration::from_secs(10)).is_ok() {
                attached = true;
                break;
            }
        }
        assert!(attached, "the vehicle never attached to the coordinator (pod logs: kubectl -n kubeclaw-e2e logs deploy/channel-device)");
        env
    })
}
