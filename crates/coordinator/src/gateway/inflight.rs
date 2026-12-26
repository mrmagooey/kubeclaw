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

/// The `kc_mcp_cancel` payload for `key`: the lowercase hex SHA-256 of its fields joined with `\x1f`, so no subject or id travels in
/// clear text. Each field carries its byte length, so a `\x1f` inside a field cannot alias a key whose fields split elsewhere.
pub(crate) fn key_hash(key: &CallKey) -> String {
    use sha2::{Digest, Sha256};
    let (sub, via, scope, depth, rpc_id) = key;
    let depth = depth.to_string();
    let joined = [sub, via, scope, &depth, rpc_id]
        .iter()
        .map(|f| format!("{}:{f}", f.len()))
        .collect::<Vec<_>>()
        .join("\x1f");
    Sha256::digest(joined.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// A plain task of the bus (not a named loop): a `kc_mcp_cancel` from a peer cancels the matching live call here. Advisory (HA-D21):
/// no poll, so a lost notify cancels nothing and the call's own deadline still ends it. Only task and service scope cancels are sent
/// (a turn-scope cancel travels with the forward step to the owner, HA R10). Subscribes before returning.
pub(crate) fn spawn_cancel_listener(
    inflight: Arc<Inflight>,
    bus: &crate::signal_bus::SignalBus,
    shutdown: kubeclaw_broker::shutdown::Shutdown,
) {
    let mut sub = bus.subscribe::<crate::signal_bus::McpCancelTopic>();
    tokio::spawn(async move {
        let mut stop = Box::pin(shutdown.wait());
        loop {
            tokio::select! {
                _ = &mut stop => break,
                hash = sub.next_signal() => {
                    let Some(hash) = hash else { break };
                    let cancelled = inflight.cancel_hashed(&hash);
                    tracing::debug!(cancelled, "kc_mcp_cancel");
                }
            }
        }
    });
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

    /// Cancels the call under `key`; returns whether a live call was found (a missing key is a no-op).
    pub(crate) fn cancel(&self, key: &CallKey) -> bool {
        let token = self
            .calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(key)
            .map(|(_, t)| t.clone());
        token.map(|t| t.cancel()).is_some()
    }

    /// Cancels every live call whose [`key_hash`] is `hash` (a `kc_mcp_cancel` notify from a peer); returns how many.
    pub(crate) fn cancel_hashed(&self, hash: &str) -> usize {
        // Clone under the lock, hash and match outside it.
        let live: Vec<(CallKey, CancellationToken)> = self
            .calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|(k, (_, t))| (k.clone(), t.clone()))
            .collect();
        let tokens: Vec<CancellationToken> = live
            .into_iter()
            .filter(|(k, _)| key_hash(k) == hash)
            .map(|(_, t)| t)
            .collect();
        for t in &tokens {
            t.cancel();
        }
        tokens.len()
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
            tree: None,
            cid: (mode == DelegationMode::Turn).then(DelegationClaims::test_turn_cid),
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
            scope: kubeclaw_broker::ScopeClaim::Unscoped,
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

    #[test]
    fn cancel_returns_whether_a_call_was_found() {
        let reg = Arc::new(Inflight::default());
        assert!(!reg.cancel(&key("1")));
        let live = reg.register(key("1")).unwrap();
        assert!(reg.cancel(&key("1")));
        assert!(live.token.is_cancelled());
        assert!(!reg.cancel(&key("2")));
    }

    #[test]
    fn key_hash_is_stable_and_differs_per_field() {
        let base = key("1");
        assert_eq!(key_hash(&base), key_hash(&key("1")));
        assert_eq!(key_hash(&base).len(), 64);
        let mut variants = Vec::new();
        let mut k = base.clone();
        k.0 = "v".into();
        variants.push(k);
        let mut k = base.clone();
        k.1 = "capability:b".into();
        variants.push(k);
        let mut k = base.clone();
        k.2 = "task:t1".into();
        variants.push(k);
        let mut k = base.clone();
        k.3 = 2;
        variants.push(k);
        let mut k = base.clone();
        k.4 = "2".into();
        variants.push(k);
        for v in &variants {
            assert_ne!(key_hash(v), key_hash(&base));
        }
        // A separator inside a field cannot alias a key whose fields split elsewhere.
        let a = (
            "a\x1fb".to_string(),
            "c".to_string(),
            "s".to_string(),
            1,
            "i".to_string(),
        );
        let b = (
            "a".to_string(),
            "b\x1fc".to_string(),
            "s".to_string(),
            1,
            "i".to_string(),
        );
        assert_ne!(key_hash(&a), key_hash(&b));
    }

    #[test]
    fn cancel_hashed_cancels_only_the_matching_call() {
        let reg = Arc::new(Inflight::default());
        let one = reg.register(key("1")).unwrap();
        let two = reg.register(key("2")).unwrap();
        assert_eq!(reg.cancel_hashed(&key_hash(&key("1"))), 1);
        assert!(one.token.is_cancelled());
        assert!(!two.token.is_cancelled());
        assert_eq!(reg.cancel_hashed(&key_hash(&key("9"))), 0);
    }

    #[test]
    fn a_hash_of_the_same_key_for_another_sub_cancels_nothing() {
        let reg = Arc::new(Inflight::default());
        let live = reg.register(key("1")).unwrap();
        let mut other = key("1");
        other.0 = "y".into();
        assert_eq!(reg.cancel_hashed(&key_hash(&other)), 0);
        assert!(!live.token.is_cancelled());
    }
}
