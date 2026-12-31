//! The file retrieval token (docs/specs/2026-12-30-v2-run-file-export.md 8.6): a bearer credential (`typ` `export-read`, `aud`
//! `kubeclaw-export`) that lets one capability list, read and delete the exports of one anchor it owns, for weeks after the work ended.
//!
//! * [`issue`] mints it for the answer of a capability's run start (`POST /v1/agent-runs`, background and foreground).
//! * `POST /v1/tasks/:external_id/export-token` mints it for a capability that only answers plain tool calls and reported a task: the
//!   task route admission of `POST /v1/tasks/:external_id/delegation` (the capability's own service token, `uses.exports`), for that
//!   task running or ended. The same route refreshes a token.
//!
//! A token is issued only when exports are configured, the capability's LIVE manifest declares `uses.exports`, the anchor is a task or
//! a run (never a turn) and the anchor's owning capability (`run_export::owner_of`) is the caller. Its `sub` and `epoch` are the
//! capability's service principal and that principal's current `token_epoch`: disabling or rotating it revokes every retrieval token
//! it holds (checked on use). The token is never logged, stored or audited.

use super::error::Reason;
use super::permits::Pool;
use super::tasks::{admit_caller, check_id, check_kind_and_via, not_found, Refusal};
use super::wire::read_capped_body_with;
use super::{authenticate, internal, refuse, GatewayState, BODY_CAP_BYTES};
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{header::CACHE_CONTROL, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{DateTime, Utc};
use kubeclaw_broker::ExportAnchorClaim;
use kubeclaw_store::run_export::{self, Anchor};
use kubeclaw_store::{registry, task};
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;

/// The fixed part of a retrieval token's lifetime; the installation's export retention is added to it.
pub const EXPORT_TOKEN_BASE_LIFETIME: Duration = Duration::from_secs(30 * 86_400);

/// A minted retrieval token and the instant it expires (its `exp`).
pub struct IssuedToken {
    pub token: String,
    pub expires_at: DateTime<Utc>,
}

impl std::fmt::Debug for IssuedToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IssuedToken")
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

/// Why no token was minted.
enum Minted {
    Issued(IssuedToken),
    /// Exports are not configured on this installation.
    Off,
    /// The live manifest does not declare `uses.exports` (or the capability is gone).
    NotDeclared,
    /// A turn anchor, or an anchor another capability (or no capability) owns.
    NotOwner,
    /// The service principal is missing or not active.
    Inactive,
}

/// The token's lifetime: 30 days plus the retention (spec 8.6, a fixed formula).
fn lifetime(retain: Duration) -> Duration {
    EXPORT_TOKEN_BASE_LIFETIME.saturating_add(retain)
}

async fn mint(state: &GatewayState, capability: &str, anchor: &Anchor) -> Result<Minted, Reason> {
    let Some(exports) = state.exports.as_ref() else {
        return Ok(Minted::Off);
    };
    let claim = match anchor {
        Anchor::Task(id) => ExportAnchorClaim::Task(*id),
        Anchor::Run(id) => ExportAnchorClaim::Run(*id),
        Anchor::Turn(_) => return Ok(Minted::NotOwner),
    };
    let declared = registry::get_capability(&state.pool, capability)
        .await
        .map_err(internal("export token manifest read failed"))?
        .is_some_and(|m| m.uses.exports);
    if !declared {
        return Ok(Minted::NotDeclared);
    }
    let owner = run_export::owner_of(&state.pool, anchor)
        .await
        .map_err(internal("export token anchor owner read failed"))?;
    if owner.as_deref() != Some(capability) {
        return Ok(Minted::NotOwner);
    }
    let sub = kubeclaw_store::identity::service_principal_id(&state.pool, capability)
        .await
        .map_err(internal("export token service principal lookup failed"))?;
    let principal_state = task::service_principal_state(&state.pool, capability)
        .await
        .map_err(internal("export token service principal read failed"))?;
    let (Some(sub), Some((status, epoch))) = (sub, principal_state) else {
        return Ok(Minted::Inactive);
    };
    if status != "active" {
        return Ok(Minted::Inactive);
    }
    let token = state
        .keyring
        .mint_export_read(
            sub,
            capability,
            claim,
            epoch,
            lifetime(exports.config.retain),
        )
        .map_err(internal("minting a file retrieval token failed"))?;
    // `expires_at` is the token's own `exp`, read back from the token just minted (one clock read).
    let exp = state
        .keyring
        .verify_export_read(&token)
        .map_err(internal(
            "a freshly minted file retrieval token did not verify",
        ))?
        .exp;
    let expires_at = DateTime::from_timestamp(exp, 0).ok_or(Reason::Internal)?;
    Ok(Minted::Issued(IssuedToken { token, expires_at }))
}

/// A retrieval token for `capability` over `anchor`, or `None` when exports are off, the live manifest does not declare
/// `uses.exports`, the anchor is a turn, `owner_of(anchor)` is not `capability`, or its service principal is not active. Never logs
/// the token.
pub(crate) async fn issue(
    state: &GatewayState,
    capability: &str,
    anchor: &Anchor,
) -> Result<Option<IssuedToken>, Reason> {
    Ok(match mint(state, capability, anchor).await? {
        Minted::Issued(t) => Some(t),
        Minted::Off | Minted::NotDeclared | Minted::NotOwner | Minted::Inactive => None,
    })
}

/// The token a run start's answer carries for the starter `via` (`capability:<name>`), or `None`. The run has already started, so a
/// failure to mint is logged (reason code only) and leaves the token out; the capability can fetch one from the task route.
pub(crate) async fn for_start(state: &GatewayState, via: &str, anchor: &Anchor) -> Option<String> {
    let capability = via.strip_prefix("capability:").filter(|c| !c.is_empty())?;
    match issue(state, capability, anchor).await {
        Ok(issued) => issued.map(|t| t.token),
        Err(reason) => {
            tracing::warn!(
                reason = reason.code(),
                "a run started but its file retrieval token could not be minted"
            );
            None
        }
    }
}

pub(crate) async fn handler(
    State(state): State<Arc<GatewayState>>,
    Path(external_id): Path<String>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    match run(&state, &external_id, headers, body).await {
        Ok(resp) => resp,
        Err(refusal) => refusal.into_response(),
    }
}

/// `POST /v1/tasks/:external_id/export-token`: the admission of the task delegation route, then the mint.
async fn run(
    state: &Arc<GatewayState>,
    external_id: &str,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, Refusal> {
    let pre_auth = state.take_pre_auth()?;
    let claims = authenticate(state, &headers).inspect_err(|r| {
        tracing::warn!(
            reason = r.code(),
            "gateway export token request refused before a verified principal"
        );
    })?;
    let _permit = state.take_route(Pool::Other, &claims)?;
    drop(pre_auth);
    check_id(external_id)?;
    let identity = check_kind_and_via(state, &claims, "task-probe").await?;
    // The body is read (slowloris deadline, normal cap) and ignored, only for an authenticated caller.
    let _ = read_capped_body_with(state, &headers, body, BODY_CAP_BYTES).await?;
    let caller = admit_caller(state, &claims, identity, |u| u.exports).await?;
    let resource = format!("task-probe:{}", caller.capability);
    let refused = |reason: Reason| {
        refuse(
            state,
            caller.principal,
            &claims.via,
            &resource,
            reason,
            None,
        )
    };
    if state.exports.is_none() {
        return Err(refused(Reason::OperationNotConfigured).await.into());
    }
    let Some(row) =
        task::find_by_external_id(&state.pool, "capability", &caller.capability, external_id)
            .await
            .map_err(internal("gateway task lookup failed"))?
    else {
        return Err(not_found(state, &claims, &caller).await);
    };
    if crate::task::cap_notice::is_erased(&row) {
        return Err(not_found(state, &claims, &caller).await);
    }
    let issued = match mint(state, &caller.capability, &Anchor::Task(row.id.0)).await? {
        Minted::Issued(t) => t,
        Minted::Off => return Err(refused(Reason::OperationNotConfigured).await.into()),
        Minted::NotDeclared => return Err(refused(Reason::NotDeclared).await.into()),
        Minted::NotOwner => return Err(not_found(state, &claims, &caller).await),
        Minted::Inactive => return Err(refused(Reason::PrincipalDisabled).await.into()),
    };
    crate::task::audit_task(&state.pool, &row, "allow", "export token minted").await;
    // (never log the token -- a bearer credential valid for weeks.)
    Ok((
        StatusCode::CREATED,
        [(CACHE_CONTROL, "no-store")],
        Json(json!({
            "export_token": issued.token,
            "expires_at": crate::admin::timefmt::rfc3339(issued.expires_at),
        })),
    )
        .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_lifetime_is_thirty_days_plus_the_retention() {
        assert_eq!(
            lifetime(Duration::from_secs(3600)),
            Duration::from_secs(30 * 86_400 + 3600)
        );
        let max = Duration::from_secs(7_776_000);
        assert_eq!(
            i64::try_from(lifetime(max).as_secs()).unwrap(),
            kubeclaw_broker::EXPORT_READ_MAX_LIFETIME_SECS,
            "the longest retention still mints a token the verifier accepts"
        );
    }

    #[test]
    fn an_issued_token_never_prints_its_value() {
        let t = IssuedToken {
            token: "eyJ.secret-token-value.sig".into(),
            expires_at: Utc::now(),
        };
        assert!(!format!("{t:?}").contains("secret-token-value"));
    }

    async fn task_of(
        pool: &sqlx::PgPool,
        principal: uuid::Uuid,
        capability: &str,
        ext: &str,
    ) -> uuid::Uuid {
        let conv = kubeclaw_store::conversation::load_or_create_conversation(pool, "chan", "conv")
            .await
            .unwrap();
        let new = task::NewTask {
            scope_from: None,
            budget: None,
            max_running_per_principal: task::MAX_RUNNING_TASKS_PER_PRINCIPAL,
            chain_depth: 0,
            source: "capability",
            id: None,
            global_cap: None,
            capability,
            external_id: ext,
            principal: kubeclaw_store::PrincipalId(principal),
            channel_instance: "chan",
            conversation_ref: "conv",
            conversation_id: conv.0,
            origin_turn_id: "turn-0",
            description: "t",
            deadline_seconds: 3600,
            refuse: None,
            origin_tool: None,
            parent: None,
        };
        match task::create_task(pool, &new).await.unwrap() {
            task::CreateOutcome::Created(r) => r.id.0,
            other => panic!("{other:?}"),
        }
    }

    /// `issue` mints only for the capability that owns the anchor, with `uses.exports` live, exports on and its service principal
    /// active; the token names that principal, its current epoch and exactly that anchor.
    #[tokio::test]
    async fn a_token_is_issued_only_for_an_owned_anchor_of_a_declaring_active_capability() {
        let (pool, _g) = kubeclaw_test_support::fresh_db().await;
        let ring = kubeclaw_broker::KeyRing::generate("k1");
        let exports = crate::export::Exports::new(
            crate::export::ExportConfig {
                endpoint: "http://garage:3900".into(),
                region: "r".into(),
                bucket: "b".into(),
                prefix: "p".into(),
                access_key_id: "k".into(),
                secret_access_key: "s".into(),
                file_max_bytes: 1 << 20,
                task_max_bytes: 1 << 20,
                principal_max_bytes: 0,
                total_max_bytes: 0,
                retain: Duration::from_secs(3600),
            },
            Arc::new(crate::export::memory::MemoryStore::new()),
        );
        let state = GatewayState::try_new(
            pool.clone(),
            Arc::new(kubeclaw_policy::SqlPolicyEngine::new(pool.clone())),
            Some(ring.clone()),
            Arc::new(crate::turn::live::LiveTurns::default()),
            super::super::GatewayConfig::from_lookup(|_| None)
                .unwrap()
                .with_default_model("m"),
            "http://127.0.0.1:1",
        )
        .unwrap()
        .with_exports(Some(exports));
        sqlx::query("INSERT INTO channel_manifest (type, image, credential_mode, verification) VALUES ('t', $1, 'brokered', 'oidc_jwt')")
            .bind(format!("registry.example/t@sha256:{}", "c".repeat(64)))
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO channel_instance (id, type, config) VALUES ('chan', 't', '{}'::jsonb)",
        )
        .execute(&pool)
        .await
        .unwrap();
        for name in ["echo", "other"] {
            sqlx::query("INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks, uses) VALUES ($1, $2, $3, '{}', '{}', $4)")
                .bind(name)
                .bind(format!("registry.example/{name}@sha256:{}", "0".repeat(64)))
                .bind(format!("http://{name}.test/mcp"))
                .bind(json!({"tasks": true, "exports": true}))
                .execute(&pool)
                .await
                .unwrap();
        }
        let user: uuid::Uuid = sqlx::query_scalar(r#"INSERT INTO "user" (username, kind, status) VALUES ('alice', 'human', 'active') RETURNING id"#)
            .fetch_one(&pool)
            .await
            .unwrap();
        let svc: uuid::Uuid = sqlx::query_scalar(r#"INSERT INTO "user" (username, kind, status, token_epoch) VALUES ('svc:echo', 'service', 'active', 5) RETURNING id"#)
            .fetch_one(&pool)
            .await
            .unwrap();
        let own = task_of(&pool, user, "echo", "own-1").await;
        let foreign = task_of(&pool, user, "other", "foreign-1").await;
        let issued = issue(&state, "echo", &Anchor::Task(own))
            .await
            .unwrap()
            .expect("a token for its own task");
        let c = ring.verify_export_read(&issued.token).unwrap();
        assert_eq!(
            (
                c.sub,
                c.cap.as_str(),
                c.anchor,
                c.epoch,
                c.exp,
                c.exp - c.iat
            ),
            (
                svc.to_string(),
                "echo",
                ExportAnchorClaim::Task(own),
                5,
                issued.expires_at.timestamp(),
                30 * 86_400 + 3600
            )
        );
        for (what, anchor) in [
            ("another capability's task", Anchor::Task(foreign)),
            ("an unknown task", Anchor::Task(uuid::Uuid::new_v4())),
            ("an unknown run", Anchor::Run(uuid::Uuid::new_v4())),
            ("a turn", Anchor::Turn("turn-1".into())),
        ] {
            assert!(
                issue(&state, "echo", &anchor).await.unwrap().is_none(),
                "{what}"
            );
        }
        // `other` declares exports but has no service principal: nothing, even for its own task.
        assert!(issue(&state, "other", &Anchor::Task(foreign))
            .await
            .unwrap()
            .is_none());
        // The live manifest decides.
        sqlx::query(
            "UPDATE capability_manifest SET uses = '{\"tasks\": true}' WHERE name = 'echo'",
        )
        .execute(&pool)
        .await
        .unwrap();
        assert!(
            issue(&state, "echo", &Anchor::Task(own))
                .await
                .unwrap()
                .is_none(),
            "not declared"
        );
        sqlx::query("UPDATE capability_manifest SET uses = '{\"tasks\": true, \"exports\": true}' WHERE name = 'echo'").execute(&pool).await.unwrap();
        assert!(
            issue(&state, "echo", &Anchor::Task(own))
                .await
                .unwrap()
                .is_some(),
            "control: declared again"
        );
        sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
            .bind(svc)
            .execute(&pool)
            .await
            .unwrap();
        assert!(
            issue(&state, "echo", &Anchor::Task(own))
                .await
                .unwrap()
                .is_none(),
            "a disabled service principal"
        );
        sqlx::query(r#"UPDATE "user" SET status = 'active' WHERE id = $1"#)
            .bind(svc)
            .execute(&pool)
            .await
            .unwrap();
        let off = GatewayState {
            exports: None,
            ..state
        };
        assert!(
            issue(&off, "echo", &Anchor::Task(own))
                .await
                .unwrap()
                .is_none(),
            "exports off"
        );
    }
}
