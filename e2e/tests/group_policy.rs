// e2e/tests/group_policy.rs
//
// Per-channel-instance `group_policy` (`dm_only` default | `members`) on an adapter_attested channel, through the reference
// vehicle. Requires the cluster from `bash e2e/build-images.sh` + `kubectl --context kubeclaw-e2e apply -k e2e/manifests`; every
// test body starts with `device_env()`. Serial: `--test-threads=1` (the tests mutate the shared `device-e2e` instance).
mod support;

use anyhow::{Context, Result};
use support::device::*;
use support::*;

/// GETs `device-e2e`, sets (or, for `None`, removes) `group_policy`, and PUTs it back (PUT is a full replace; absent = dm_only).
fn set_group_policy(env: &DeviceEnv, value: Option<&str>) -> Result<()> {
    let out = env.admin_cli(&["channel-instance", "get", DEVICE_INSTANCE])?;
    let mut body: serde_json::Value =
        serde_json::from_str(&out).context("channel-instance get printed non-JSON")?;
    let obj = body.as_object_mut().context("instance is not an object")?;
    match value {
        Some(v) => {
            obj.insert("group_policy".into(), v.into());
        }
        None => {
            obj.remove("group_policy");
        }
    }
    let path = std::env::temp_dir().join(format!("{}.json", unique("group-policy")));
    std::fs::write(&path, serde_json::to_vec(&body)?)?;
    let res = env.admin_cli(&["channel-instance", "put", "--file", path.to_str().unwrap()]);
    let _ = std::fs::remove_file(&path);
    res.map(|_| ())
}

fn get_group_policy(env: &DeviceEnv) -> Result<String> {
    let out = env.admin_cli(&["channel-instance", "get", DEVICE_INSTANCE])?;
    let body: serde_json::Value = serde_json::from_str(&out)?;
    Ok(body["group_policy"].as_str().unwrap_or_default().to_string())
}

/// Puts the instance back to the default on drop, even when an assertion fails.
struct RestoreDmOnly;
impl Drop for RestoreDmOnly {
    fn drop(&mut self) {
        if let Err(e) = set_group_policy(device_env(), None) {
            eprintln!("RestoreDmOnly: failed to restore device-e2e to dm_only: {e:#}");
        }
    }
}

#[test]
fn members_admits_an_explicit_group_message() -> Result<()> {
    let env = device_env();
    let _restore = RestoreDmOnly;
    set_group_policy(env, Some("members"))?;
    let reply = env.say_full("e2e-user", &unique("conv-grp"), "group", "hello group", "", &unique("m"))?;
    assert_eq!(reply.error_code, None, "members must admit a GROUP message: {reply:?}");
    assert_eq!(reply.text, "echo: hello group", "{reply:?}");
    Ok(())
}

#[test]
fn members_still_refuses_an_unspecified_conversation_kind() -> Result<()> {
    let env = device_env();
    let _restore = RestoreDmOnly;
    set_group_policy(env, Some("members"))?;
    let reply = env.say_full("e2e-user", &unique("conv-unspec"), "unspecified", "hello", "", &unique("m"))?;
    assert_eq!(reply.error_code.as_deref(), Some("group_tools_disabled"), "{reply:?}");
    Ok(())
}

#[test]
fn reverting_to_dm_only_refuses_group_messages_again() -> Result<()> {
    let env = device_env();
    let _restore = RestoreDmOnly;
    set_group_policy(env, Some("members"))?;
    assert_eq!(get_group_policy(env)?, "members");
    set_group_policy(env, None)?;
    assert_eq!(get_group_policy(env)?, "dm_only");
    let reply = env.say_full("e2e-user", &unique("conv-back"), "group", "hello group", "", &unique("m"))?;
    assert_eq!(reply.error_code.as_deref(), Some("group_tools_disabled"), "{reply:?}");
    Ok(())
}
