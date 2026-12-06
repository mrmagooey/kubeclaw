//! The one user reference (programme spec convention 8): `{"id", "username", "integration"}` under a role key (`user`, `decided_by`,
//! `granted_by`, `delegate`, `target`, `created_by`, `cancelled_by`, ...).
//!
//! The rule for a user that does not resolve, the same on every route:
//! - no user in that role (a NULL column, an anonymous system actor, an actor string that names no user): `null`;
//! - an id whose `"user"` row cannot be read: `{"id": <id>, "username": null, "integration": false}`.
//!
//! A page is rendered with ONE batched lookup ([`UserRefs::load`]), never a query per row.

use std::collections::HashMap;

use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

use super::error::AdminError;

/// The `{id, username, integration}` of a known user.
pub(crate) fn reference(id: Uuid, username: &str, integration: bool) -> Value {
    json!({ "id": id, "username": username, "integration": integration })
}

/// The reference of an id whose user row is gone.
pub(crate) fn unresolved(id: Uuid) -> Value {
    json!({ "id": id, "username": Value::Null, "integration": false })
}

/// The reference of a user looked up by [`kubeclaw_store::rbac::username_and_integration`] AFTER a state change took effect: a failed
/// lookup (or a vanished row) is the unresolved form, never an error answer.
pub(crate) fn after_effect<E: std::fmt::Display>(
    id: Uuid,
    found: Result<Option<(String, bool)>, E>,
) -> Value {
    match found {
        Ok(Some((username, integration))) => reference(id, &username, integration),
        Ok(None) => unresolved(id),
        Err(e) => {
            tracing::error!(error = %e, "looking up a user reference after the effect failed");
            unresolved(id)
        }
    }
}

/// The reference for an optional id with the row's own (left-joined) username and flag: no id is `null`, an id without a username is
/// the unresolved form.
pub(crate) fn joined(id: Option<Uuid>, username: Option<&str>, integration: Option<bool>) -> Value {
    match (id, username) {
        (None, _) => Value::Null,
        (Some(id), Some(u)) => reference(id, u, integration.unwrap_or(false)),
        (Some(id), None) => unresolved(id),
    }
}

/// The user id inside an actor string (`admin:<uuid>`, `self:<uuid>`, `api:<uuid>`, `user:<uuid>`); `None` for any other actor
/// (`system:<reason>`, `tool:<name>`, `api`), which names no user.
pub(crate) fn actor_user(actor: &str) -> Option<Uuid> {
    let (kind, rest) = actor.split_once(':')?;
    matches!(kind, "admin" | "self" | "api" | "user")
        .then(|| Uuid::parse_str(rest).ok())
        .flatten()
}

/// The users of one page, looked up together.
#[derive(Default)]
pub(crate) struct UserRefs(HashMap<Uuid, (String, bool)>);

impl UserRefs {
    /// One query for every id (duplicates are fine). A `Vec`, not an iterator: an iterator type held across the await makes a handler's
    /// future fail the router's `Send` inference.
    pub(crate) async fn load(pool: &PgPool, mut ids: Vec<Uuid>) -> Result<Self, AdminError> {
        ids.sort_unstable();
        ids.dedup();
        if ids.is_empty() {
            return Ok(Self::default());
        }
        let rows = kubeclaw_store::rbac::user_refs_by_ids(pool, &ids)
            .await
            .map_err(|e| {
                tracing::error!(error = %e, "looking up the users of a page failed");
                AdminError::internal()
            })?;
        Ok(Self(
            rows.into_iter().map(|(i, u, g)| (i, (u, g))).collect(),
        ))
    }

    /// [`Self::load`] for a lookup AFTER a state change took effect (a start, a cancel): a failure must not turn the success into an
    /// error answer, so it is logged and every reference falls back to the unresolved form.
    pub(crate) async fn load_after_effect(pool: &PgPool, ids: Vec<Uuid>) -> Self {
        match Self::load(pool, ids).await {
            Ok(refs) => refs,
            Err(_) => Self::default(),
        }
    }

    /// The reference of `id`.
    pub(crate) fn get(&self, id: Uuid) -> Value {
        match self.0.get(&id) {
            Some((u, g)) => reference(id, u, *g),
            None => unresolved(id),
        }
    }

    /// The username of `id`, when its row was found.
    pub(crate) fn username(&self, id: Uuid) -> Option<&str> {
        self.0.get(&id).map(|(u, _)| u.as_str())
    }

    /// The reference of an optional id (`null` for none).
    pub(crate) fn opt(&self, id: Option<Uuid>) -> Value {
        id.map_or(Value::Null, |i| self.get(i))
    }

    /// The reference of an actor string ([`actor_user`]); `null` for an actor that is not a user.
    pub(crate) fn actor(&self, actor: Option<&str>) -> Value {
        self.opt(actor.and_then(actor_user))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unresolved_user_is_the_id_with_a_null_username_and_no_user_is_null() {
        let id = Uuid::from_u128(5);
        assert_eq!(joined(None, None, None), Value::Null);
        assert_eq!(
            joined(Some(id), None, None),
            json!({"id": id, "username": null, "integration": false})
        );
        assert_eq!(
            joined(Some(id), Some("a"), Some(true)),
            json!({"id": id, "username": "a", "integration": true})
        );
        assert_eq!(UserRefs::default().get(id), unresolved(id));
        assert_eq!(UserRefs::default().opt(None), Value::Null);
    }

    #[test]
    fn a_failed_lookup_after_the_effect_is_the_unresolved_reference() {
        let id = Uuid::from_u128(7);
        assert_eq!(
            after_effect(id, Err::<Option<(String, bool)>, _>("db down")),
            unresolved(id)
        );
        assert_eq!(
            after_effect(id, Ok::<_, String>(None)),
            unresolved(id)
        );
        assert_eq!(
            after_effect(id, Ok::<_, String>(Some(("a".into(), true)))),
            reference(id, "a", true)
        );
    }

    #[test]
    fn only_user_actors_name_a_user() {
        let id = Uuid::from_u128(9);
        for kind in ["admin", "self", "api", "user"] {
            assert_eq!(actor_user(&format!("{kind}:{id}")), Some(id), "{kind}");
        }
        for other in [
            "system:principal_disabled",
            "tool:x",
            "api",
            "admin:not-a-uuid",
            "",
        ] {
            assert_eq!(actor_user(other), None, "{other}");
        }
    }
}
