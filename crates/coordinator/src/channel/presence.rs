//! Coordinator-side session presence (HA R9, docs/specs/2026-12-11-v2-coordinator-ha.md HA-D15): which replica holds which adapter
//! session. An active-mode replica writes one `channel_session` row per attached session and removes it when the session ends. The
//! CURRENT session of an instance is the alive row with the highest `attach_seq` (controller ruling: nothing is ever closed because a
//! newer session exists); this module only maps between the table's session uuids and this process's [`SessionId`]s.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use kubeclaw_proto::channel::{CoordinatorMsg, Features};
use kubeclaw_proto::prost::Message;
use kubeclaw_store::channel_session::{self, NewSession};
use serde_json::{json, Value};
use sqlx::PgPool;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tonic::Status;
use uuid::Uuid;

use super::registry::{ConnectionRegistry, SessionId};

/// The `features` jsonb of a session row (plan decision 12): two booleans for SQL and operators, everything else in `proto_hex`.
pub fn features_json(f: &Features) -> Value {
    json!({"acks": f.acks, "approvals": f.approvals, "proto_hex": hex::encode(f.encode_to_vec())})
}

/// The inverse of [`features_json`]; `None` when `proto_hex` is missing or does not decode.
pub fn features_of(v: &Value) -> Option<Features> {
    let bytes = hex::decode(v.get("proto_hex")?.as_str()?).ok()?;
    Features::decode(bytes.as_slice()).ok()
}

/// One local session and the row that stands for it.
#[derive(Debug, Clone)]
pub struct LocalSession {
    pub local: SessionId,
    pub row: Uuid,
    pub instance_id: String,
}

/// This replica's sessions in the table.
pub struct SessionPresence {
    pool: PgPool,
    me: Uuid,
    sessions: Mutex<HashMap<SessionId, (Uuid, String)>>,
    /// Held across a register (row insert and map insert) and across the watch's ghost-row snapshot and delete, so a row that exists but is not yet in
    /// the map is never taken for a ghost.
    settle: tokio::sync::Mutex<()>,
}

impl SessionPresence {
    pub fn new(pool: PgPool, me: Uuid) -> Arc<Self> {
        Arc::new(SessionPresence {
            pool,
            me,
            sessions: Mutex::new(HashMap::new()),
            settle: tokio::sync::Mutex::new(()),
        })
    }

    /// Inserts the row (and notifies `kc_session`) and remembers `local <-> row`.
    pub async fn register(
        &self,
        instance_id: &str,
        local: SessionId,
        features: &Features,
        hash: &str,
    ) -> anyhow::Result<Uuid> {
        let row = Uuid::new_v4();
        let _settled = self.settle.lock().await;
        channel_session::register(
            &self.pool,
            &NewSession {
                session_id: row,
                channel_instance_id: instance_id,
                instance: self.me,
                features: features_json(features),
                credential_hash: hash,
            },
        )
        .await?;
        self.sessions
            .lock()
            .unwrap()
            .insert(local, (row, instance_id.to_string()));
        Ok(row)
    }

    /// Blocks registrations while held: the watch takes it around its ghost-row snapshot and delete.
    pub(crate) async fn settled(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.settle.lock().await
    }

    pub(crate) fn me(&self) -> Uuid {
        self.me
    }

    /// The row uuids of every session this replica holds.
    pub(crate) fn live_rows(&self) -> Vec<Uuid> {
        self.sessions
            .lock()
            .unwrap()
            .values()
            .map(|(row, _)| *row)
            .collect()
    }

    /// Forgets `local` at once and deletes its row on a spawned task (a drop guard is synchronous); an error is logged.
    pub fn unregister(&self, local: SessionId) {
        let Some(row) = self.forget(local) else {
            return;
        };
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let pool = self.pool.clone();
        rt.spawn(async move {
            if let Err(e) = channel_session::unregister(&pool, row).await {
                tracing::warn!(error = ?e, session = %row, "removing a channel session row failed; the session watch removes the ghost row on its next pass");
            }
        });
    }

    /// [`Self::unregister`], but the row is deleted before this returns (the drain closes a session only after its row is gone, so a peer
    /// never sees a session that is about to close). An error is logged; the session watch removes a ghost row.
    pub async fn unregister_now(&self, local: SessionId) {
        let Some(row) = self.forget(local) else {
            return;
        };
        if let Err(e) = channel_session::unregister(&self.pool, row).await {
            tracing::warn!(error = ?e, session = %row, "removing a channel session row failed; the session watch removes the ghost row on its next pass");
        }
    }

    /// Drops the local mapping without touching the row (the state a failed unregister delete leaves).
    #[doc(hidden)]
    pub fn forget_for_test(&self, local: SessionId) {
        self.forget(local);
    }

    /// Drops the local mapping; returns the row uuid.
    pub(crate) fn forget(&self, local: SessionId) -> Option<Uuid> {
        self.sessions
            .lock()
            .unwrap()
            .remove(&local)
            .map(|(row, _)| row)
    }

    pub fn uuid_of(&self, local: SessionId) -> Option<Uuid> {
        self.sessions
            .lock()
            .unwrap()
            .get(&local)
            .map(|(row, _)| *row)
    }

    /// Every session this replica holds in the table.
    pub fn locals(&self) -> Vec<LocalSession> {
        let map = self.sessions.lock().unwrap();
        map.iter()
            .map(|(local, (row, instance_id))| LocalSession {
                local: *local,
                row: *row,
                instance_id: instance_id.clone(),
            })
            .collect()
    }

    /// This replica's sessions of `instance_id` in the table.
    pub fn locals_of(&self, instance_id: &str) -> Vec<LocalSession> {
        self.locals()
            .into_iter()
            .filter(|s| s.instance_id == instance_id)
            .collect()
    }

    /// The instance's current local session: the table's current row when its replica is `me` and the session is still attached here.
    /// An error is the caller's to handle (a watcher keeps what it knew).
    pub async fn try_current_local(
        &self,
        registry: &ConnectionRegistry,
        instance_id: &str,
    ) -> anyhow::Result<Option<SessionId>> {
        Ok(match self.try_current_place(registry, instance_id).await? {
            CurrentPlace::Here(local) => Some(local),
            CurrentPlace::Elsewhere | CurrentPlace::Nowhere => None,
        })
    }

    /// Where the instance's current session is, from one read of the table: on this replica and still attached here, on another alive
    /// replica, or nowhere (no alive session, or the current row is this replica's but its session is no longer attached here).
    pub async fn try_current_place(
        &self,
        registry: &ConnectionRegistry,
        instance_id: &str,
    ) -> anyhow::Result<CurrentPlace> {
        let Some(row) = channel_session::current(&self.pool, instance_id).await? else {
            return Ok(CurrentPlace::Nowhere);
        };
        if row.instance != self.me {
            return Ok(CurrentPlace::Elsewhere);
        }
        let local = self
            .sessions
            .lock()
            .unwrap()
            .iter()
            .find(|(_, (uuid, _))| *uuid == row.session_id)
            .map(|(local, _)| *local);
        Ok(
            match local.filter(|l| registry.session_ids(instance_id).contains(l)) {
                Some(local) => CurrentPlace::Here(local),
                None => CurrentPlace::Nowhere,
            },
        )
    }

    /// [`try_current_local`](Self::try_current_local) with an error logged and read as "none".
    pub async fn current_local(
        &self,
        registry: &ConnectionRegistry,
        instance_id: &str,
    ) -> Option<SessionId> {
        match self.try_current_local(registry, instance_id).await {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(error = ?e, instance_id, "reading the current channel session failed");
                None
            }
        }
    }
}

/// Where an instance's current session is ([`SessionPresence::try_current_place`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CurrentPlace {
    /// On this replica, attached here: the local session.
    Here(SessionId),
    /// On another alive replica.
    Elsewhere,
    /// No alive session (or only this replica's stale row).
    Nowhere,
}

/// Why [`SessionPresence::register_checked`] wrote no row.
pub enum NotRegistered {
    /// The credential the session proved is stale or deleted (the reason names which).
    Credential(&'static str),
    /// The row insert failed.
    Store(anyhow::Error),
}

impl SessionPresence {
    /// [`Self::register`] after the post-attach credential re-check passed (the check a Session handler runs once it is attached,
    /// `auth::verified_hash_still_current`): a session that is about to self-revoke (rotated or deleted credential, or a failed read, which
    /// fails closed) never gets a row, so no drained frame can reach it. A revoke that lands after the check finds the session by its
    /// hash (`revoke_pass` also covers it).
    pub async fn register_checked(
        &self,
        instance_id: &str,
        local: SessionId,
        features: &Features,
        hash: &str,
    ) -> Result<Uuid, NotRegistered> {
        match super::auth::verified_hash_still_current(&self.pool, instance_id, hash).await {
            Ok(true) => {}
            Ok(false) => return Err(NotRegistered::Credential("stale_on_attach")),
            Err(e) => {
                tracing::error!(error = ?e, instance_id, "post-attach credential re-check failed; failing closed");
                return Err(NotRegistered::Credential("recheck_query_failed"));
            }
        }
        self.register(instance_id, local, features, hash)
            .await
            .map_err(NotRegistered::Store)
    }
}

/// Attaches the session to the registry and, in active mode, records it in the table AFTER the credential re-check (so a session that
/// will self-revoke never has a row the drain could send to). A refused credential revokes the session, answers the adapter
/// `unauthenticated` and returns `None`; a failed registration detaches the session, answers `unavailable` (it retries) and returns
/// `None`: no unregistered session stays live. Single mode has no presence and attaches plainly.
pub async fn attach_registered(
    registry: &Arc<ConnectionRegistry>,
    tx: &mpsc::Sender<Result<CoordinatorMsg, Status>>,
    instance_id: &str,
    features: Features,
    hash: &str,
) -> Option<(Arc<CancellationToken>, SessionId)> {
    let (token, local) = registry.attach_session(
        instance_id.to_string(),
        features,
        tx.clone(),
        hash.to_string(),
    );
    let Some(presence) = registry.presence() else {
        return Some((token, local));
    };
    match presence
        .register_checked(instance_id, local, &features, hash)
        .await
    {
        Ok(_) => Some((token, local)),
        Err(NotRegistered::Credential(why)) => {
            tracing::warn!(
                instance_id,
                why,
                "not registering a Session whose credential is stale or unreadable"
            );
            registry.revoke_self(instance_id, hash, why);
            registry.disconnect(instance_id, &token);
            let _ = tx
                .send(Err(Status::unauthenticated(
                    "credential did not match this channel instance",
                )))
                .await;
            None
        }
        Err(NotRegistered::Store(e)) => {
            tracing::error!(error = ?e, instance_id, "recording the channel session failed; refusing it");
            // Frames the attach drained to `tx` before this refusal are lost (active mode only; the outbox rows of R9 supersede the buffer).
            registry.disconnect(instance_id, &token);
            let _ = tx
                .send(Err(Status::unavailable("session registration failed")))
                .await;
            None
        }
    }
}
