//! C10 D7: the registry of in-flight `/mcp tools/call`s, so a `notifications/cancelled` from the same caller can end one.
//!
//! The key is `(sub, via, scope, depth, rpc_id)`:
//! - `scope` is `turn:<id>`, `task:<id>` or `service`. Turn and task scopes bind a call to one user's turn or task. Service scope
//!   binds it to the capability's service principal, which is one trust domain: any holder of that capability's service token is the
//!   same caller.
//! - `rpc_id` is the JSON-RPC id, normalised by [`normalise_id`].
//!
//! A duplicate live key runs unregistered (never cancellable) and never displaces the first entry. The drop guard removes its entry
//! only if the entry's `seq` still matches. Single replica, in memory, like the other gateway limiters.

use kubeclaw_broker::{DelegationClaims, DelegationMode};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;

/// `(sub, via, scope, depth, rpc_id)`.
pub(crate) type CallKey = (String, String, String, u8, String);

#[derive(Default)]
pub(crate) struct Inflight {
    calls: Mutex<HashMap<CallKey, (u64, CancellationToken)>>,
    seq: AtomicU64,
}

/// A JSON-RPC id as key text: a number keeps its decimal text, a string becomes `s:<string>`, any other type is `None`.
pub(crate) fn normalise_id(id: &Value) -> Option<String> {
    match id {
        Value::Number(n) => Some(n.to_string()),
        Value::String(s) => Some(format!("s:{s}")),
        _ => None,
    }
}

/// The key of the call `claims` make with JSON-RPC id `id`; `None` when the id has no normal form, or when a turn-mode token has no
/// `turn_id` / a task-mode token has no `task_id` (such a call is not registered, so no cancel can reach it).
pub(crate) fn key_for(claims: &DelegationClaims, id: &Value) -> Option<CallKey> {
    let scope = match claims.mode {
        DelegationMode::Turn => format!(
            "turn:{}",
            claims.turn_id.as_deref().filter(|t| !t.is_empty())?
        ),
        DelegationMode::Task => format!(
            "task:{}",
            claims.task_id.as_deref().filter(|t| !t.is_empty())?
        ),
        DelegationMode::Service => "service".to_string(),
    };
    Some((
        claims.sub.clone(),
        claims.via.clone(),
        scope,
        claims.depth,
        normalise_id(id)?,
    ))
}

/// Removes its entry on drop, only if the entry is still the one it registered.
pub(crate) struct Registration {
    owner: Arc<Inflight>,
    key: CallKey,
    seq: u64,
    pub(crate) token: CancellationToken,
}

impl Inflight {
    /// Registers `key`; `None` when it is already live (the caller then runs unregistered and the first entry stays).
    pub(crate) fn register(self: &Arc<Self>, key: CallKey) -> Option<Registration> {
        let mut calls = self.calls.lock().unwrap_or_else(|e| e.into_inner());
        if calls.contains_key(&key) {
            tracing::debug!(sub = %key.0, via = %key.1, "gateway /mcp: a live call already uses this JSON-RPC id; this one cannot be cancelled");
            return None;
        }
        let seq = self.seq.fetch_add(1, Ordering::Relaxed);
        let token = CancellationToken::new();
        calls.insert(key.clone(), (seq, token.clone()));
        Some(Registration {
            owner: self.clone(),
            key,
            seq,
            token,
        })
    }

    /// Cancels the call under `key`; a missing key is a no-op.
    pub(crate) fn cancel(&self, key: &CallKey) {
        let token = self
            .calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(key)
            .map(|(_, t)| t.clone());
        if let Some(t) = token {
            t.cancel();
        }
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.calls.lock().unwrap_or_else(|e| e.into_inner()).len()
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        let mut calls = self.owner.calls.lock().unwrap_or_else(|e| e.into_inner());
        if calls.get(&self.key).is_some_and(|(s, _)| *s == self.seq) {
            calls.remove(&self.key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn key(id: &str) -> CallKey {
        (
            "u".into(),
            "capability:a".into(),
            "turn:t1".into(),
            1,
            id.into(),
        )
    }

    #[test]
    fn ids_normalise_by_type() {
        assert_eq!(normalise_id(&json!(7)).as_deref(), Some("7"));
        assert_eq!(normalise_id(&json!("7")).as_deref(), Some("s:7"));
        assert_ne!(normalise_id(&json!(7)), normalise_id(&json!("7")));
        assert_eq!(normalise_id(&json!(1.5)).as_deref(), Some("1.5"));
        for other in [json!(null), json!(true), json!([1]), json!({"a": 1})] {
            assert_eq!(normalise_id(&other), None);
        }
    }

    fn claims(mode: DelegationMode, turn: Option<&str>, task: Option<&str>) -> DelegationClaims {
        DelegationClaims {
            agent_run: None,
            guard_hops: None,
            sub: "u".into(),
            via: "capability:a".into(),
            mode,
            turn_id: turn.map(str::to_string),
            channel_instance: None,
            conversation_ref: None,
            depth: 1,
            epoch: Some(0),
            task_id: task.map(str::to_string),
        }
    }

    #[test]
    fn a_turn_token_without_a_turn_id_or_a_task_token_without_a_task_id_has_no_key() {
        let id = json!(1);
        assert!(key_for(&claims(DelegationMode::Turn, Some("t1"), None), &id).is_some());
        assert!(key_for(&claims(DelegationMode::Task, None, Some("k1")), &id).is_some());
        assert!(key_for(&claims(DelegationMode::Service, None, None), &id).is_some());
        for bad in [
            claims(DelegationMode::Turn, None, None),
            claims(DelegationMode::Turn, Some(""), None),
            claims(DelegationMode::Task, Some("t1"), None),
            claims(DelegationMode::Task, None, Some("")),
        ] {
            assert_eq!(key_for(&bad, &id), None);
        }
    }

    #[test]
    fn a_duplicate_live_key_is_not_registered_and_never_displaces_the_first() {
        let reg = Arc::new(Inflight::default());
        let first = reg.register(key("1")).expect("first registers");
        assert!(reg.register(key("1")).is_none());
        reg.cancel(&key("1"));
        assert!(first.token.is_cancelled());
        assert_eq!(reg.len(), 1);
    }

    #[test]
    fn removal_is_guarded_by_seq_and_a_finished_key_can_be_reused() {
        let reg = Arc::new(Inflight::default());
        let first = reg.register(key("1")).unwrap();
        // simulate a stale guard: replace the entry with a newer seq, then drop the old guard
        reg.calls
            .lock()
            .unwrap()
            .insert(key("1"), (999, CancellationToken::new()));
        drop(first);
        assert_eq!(
            reg.len(),
            1,
            "a guard whose seq no longer matches must not remove the entry"
        );
        reg.calls.lock().unwrap().remove(&key("1"));
        let second = reg.register(key("1")).unwrap();
        drop(second);
        assert_eq!(reg.len(), 0);
        reg.cancel(&key("1")); // after completion: no-op
    }
}
