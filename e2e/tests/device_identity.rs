// e2e/tests/device_identity.rs
//
// G7 (docs/specs/2026-10-09-v2-device-bound-identity.md): device-bound channel identity, through the reference vehicle.
// Requires the cluster from `bash e2e/build-images.sh` + `kubectl --context kubeclaw-v2 apply -k e2e/manifests`; every test
// body starts with `device_env()`, whose precondition names that command when the cluster is stale. Serial: `--test-threads=1`
// (the tests share the global attested-ceiling role).
mod support;

use anyhow::Result;
use support::device::*;
use support::*;

/// Smoke (Task 0): the vehicle registers, a DM as the seeded native identity reaches the real coordinator and the reply comes back.
#[test]
fn a_device_vehicle_dm_from_the_seeded_identity_gets_a_reply() -> Result<()> {
    let env = device_env();
    let conv = unique("conv-smoke");
    let reply = env.say("e2e-user", &conv, "hello")?;
    assert_eq!(
        reply.error_code, None,
        "a DM from the linked seeded identity must not be refused: {reply:?}"
    );
    assert_eq!(
        reply.text, "echo: hello",
        "the fake LLM echoes; the turn ran to completion: {reply:?}"
    );
    // The vehicle did not namespace the identity (the coordinator did): the audit/identity row is channel:device-e2e / e2e-user.
    let provider = psql_scalar("SELECT provider FROM identity WHERE subject = 'e2e-user' AND provider = 'channel:device-e2e'")?;
    assert_eq!(provider.trim(), "channel:device-e2e");
    Ok(())
}
