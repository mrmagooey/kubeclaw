//! `GET /v1/notice-grants`, `DELETE /v1/notice-grants/:capability` and `DELETE /v1/notice-grants`: a user lists and turns off their
//! own capability notices (docs/specs/2026-12-28-v2-notice-grants-page.md). Owner-only by principal; the credential is a session
//! token or a `kcak_` key created with `approvals: true`, as for the approvals API. The routes never create or renew a grant.

use std::sync::Arc;

use axum::extract::rejection::PathRejection;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::Json;
use kubeclaw_store::notice_grant::{self, Grant};
use kubeclaw_store::PrincipalId;
use serde::Deserialize;
use serde_json::{json, Value};

use super::access::{Access, AdminRoutes, Authed};
use super::error::AdminError;
use super::pagination::Page;
use super::strict::{strict_page, NoParams, StrictPage, StrictQuery};
use super::{timefmt, AdminState, Credential};

/// Session or approvals key; own notice grants only (the handlers enforce both).
const NOTICE_GRANTS: Access = Access::Authenticated {
    handler_enforced: Some("session or approvals key; own notice grants only"),
};

/// The list, the single delete and the delete of every grant.
pub(crate) fn routes() -> AdminRoutes {
    AdminRoutes::new()
        .get("/v1/notice-grants", list_route, NOTICE_GRANTS)
        .delete("/v1/notice-grants", delete_all_route, NOTICE_GRANTS)
        .delete(
            "/v1/notice-grants/:capability",
            delete_one_route,
            NOTICE_GRANTS,
        )
}

/// The key-kind and anonymous-principal rules, in that order. The anonymous principal owns no grants and is refused outright.
#[allow(clippy::result_large_err)]
fn owner_rule(principal: PrincipalId, credential: Credential) -> Result<PrincipalId, AdminError> {
    if matches!(
        credential,
        Credential::ApiKey {
            approvals: false,
            ..
        }
    ) {
        return Err(AdminError::forbidden_because(
            "approvals_key_required",
            "this API key cannot use the notice grants API; create one with \"approvals\": true",
        ));
    }
    if principal.0 == kubeclaw_store::ANONYMOUS_PRINCIPAL {
        return Err(AdminError::unauthorized());
    }
    Ok(principal)
}

/// The capability name of a path segment: lower-cased, a valid name, and not the wildcard `all`.
#[allow(clippy::result_large_err)]
fn capability_arg(raw: &str) -> Result<String, AdminError> {
    let lower = raw.to_ascii_lowercase();
    if lower == "all" || !crate::agent_names::valid_capability_name(&lower) {
        return Err(AdminError::bad_request(
            "invalid_capability",
            "`capability` is not a capability name",
        )
        .with_field("capability"));
    }
    Ok(lower)
}

fn internal(e: impl std::fmt::Display) -> AdminError {
    tracing::error!(error = %e, "notice grants API store call failed");
    AdminError::internal()
}

/// A grant as the API shows it: exactly these five keys.
fn item_json(g: &Grant) -> Value {
    json!({
        "capability": g.capability,
        "channel_instance": g.channel_instance,
        "conversation_ref": g.conversation_ref,
        "created_at": timefmt::rfc3339(g.created_at),
        "expires_at": timefmt::rfc3339(g.expires_at),
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ListQuery {
    limit: Option<u32>,
    cursor: Option<String>,
}
strict_page!(ListQuery);

/// `GET /v1/notice-grants[?limit=&cursor=]`: the caller's active grants in capability-name order.
async fn list_route(
    State(state): State<Arc<AdminState>>,
    Authed {
        principal,
        credential,
    }: Authed,
    StrictQuery(q): StrictQuery<ListQuery>,
) -> Result<Json<Page<Value>>, AdminError> {
    let principal = owner_rule(principal, credential)?;
    let page = q.page().resolve()?;
    let grants = notice_grant::list_active(&state.pool, principal.0)
        .await
        .map_err(internal)?;
    let page = Page::from_all(grants, &page, |g| vec![g.capability.clone()]);
    Ok(Json(page.map(|g| item_json(&g))))
}

/// `DELETE /v1/notice-grants/:capability`: `204`, whether or not a row existed. The segment is taken as a `Result` so that the owner
/// rule answers before a segment that cannot be decoded.
async fn delete_one_route(
    State(state): State<Arc<AdminState>>,
    Authed {
        principal,
        credential,
    }: Authed,
    segment: Result<Path<String>, PathRejection>,
    StrictQuery(_): StrictQuery<NoParams>,
) -> Result<StatusCode, AdminError> {
    let principal = owner_rule(principal, credential)?;
    let capability = match segment {
        Ok(Path(raw)) => capability_arg(&raw)?,
        Err(_) => capability_arg("")?,
    };
    notice_grant::revoke(&state.pool, principal.0, Some(&capability), "api")
        .await
        .map_err(internal)?;
    Ok(StatusCode::NO_CONTENT)
}

/// `DELETE /v1/notice-grants`: every grant of the caller; `204`, whether or not any existed.
async fn delete_all_route(
    State(state): State<Arc<AdminState>>,
    Authed {
        principal,
        credential,
    }: Authed,
    StrictQuery(_): StrictQuery<NoParams>,
) -> Result<StatusCode, AdminError> {
    let principal = owner_rule(principal, credential)?;
    notice_grant::revoke(&state.pool, principal.0, None, "api")
        .await
        .map_err(internal)?;
    Ok(StatusCode::NO_CONTENT)
}

/// The declarations of these routes.
pub(crate) fn api() -> Vec<super::openapi::RouteDoc> {
    use super::openapi::doc;
    use super::openapi::schema::*;
    const KEY: &[&str] = &["approvals_key_required"];
    vec![
        doc("GET", "/v1/notice-grants", "The caller's active notice grants, in capability-name order (a session or an approvals key).", "notice-grants")
            .paged()
            .ok(200, page(r("NoticeGrant")))
            .errors(KEY),
        doc("DELETE", "/v1/notice-grants", "Turn off every one of the caller's notices (204, also when there were none).", "notice-grants")
            .no_content(204)
            .errors(KEY),
        doc("DELETE", "/v1/notice-grants/:capability", "Turn off the caller's notices from one capability (204, also when there were none).", "notice-grants")
            .no_content(204)
            .errors(&["approvals_key_required", "invalid_capability"]),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn fault(raw: &str) -> Option<(String, Option<String>)> {
        capability_arg(raw).err().map(|e| (e.code, e.field))
    }

    #[test]
    fn capability_check_table() {
        assert_eq!(capability_arg("scanner").unwrap(), "scanner");
        assert_eq!(capability_arg("a_b2").unwrap(), "a_b2");
        assert_eq!(capability_arg("Scanner").unwrap(), "scanner");
        assert_eq!(
            capability_arg("Ab").unwrap(),
            "ab",
            "the decoded form of %41b"
        );
        let bad = Some((
            "invalid_capability".to_string(),
            Some("capability".to_string()),
        ));
        let long61 = "a".repeat(61);
        let long62 = "a".repeat(62);
        assert!(capability_arg(&long61).is_ok());
        for raw in [
            "all",
            "ALL",
            "All",
            "",
            long62.as_str(),
            "_x",
            "x_",
            "a__b",
            "..",
            "a/b",
            "a b",
            "a%2fb",
        ] {
            assert_eq!(fault(raw), bad, "{raw:?}");
        }
        assert_eq!(
            capability_arg("all").unwrap_err().message,
            "`capability` is not a capability name"
        );
    }

    fn key(approvals: bool) -> Credential {
        Credential::ApiKey {
            approvals,
            key_id: Uuid::new_v4(),
            scope_of: None,
        }
    }

    #[test]
    fn owner_rule_table() {
        let user = PrincipalId(Uuid::new_v4());
        assert_eq!(owner_rule(user, Credential::Session).unwrap(), user);
        assert_eq!(owner_rule(user, key(true)).unwrap(), user);
        let e = owner_rule(user, key(false)).unwrap_err();
        assert_eq!(e.code, "approvals_key_required");
        assert_eq!(
            e.message,
            "this API key cannot use the notice grants API; create one with \"approvals\": true"
        );
        for c in [Credential::Session, key(true)] {
            let e = owner_rule(PrincipalId(kubeclaw_store::ANONYMOUS_PRINCIPAL), c).unwrap_err();
            assert_eq!(e.status, StatusCode::UNAUTHORIZED);
        }
        // The key rule comes first.
        let e =
            owner_rule(PrincipalId(kubeclaw_store::ANONYMOUS_PRINCIPAL), key(false)).unwrap_err();
        assert_eq!(e.code, "approvals_key_required");
    }

    #[test]
    fn item_has_exactly_the_five_keys() {
        let now = chrono::Utc::now();
        let g = Grant {
            capability: "scanner".into(),
            channel_instance: "chan".into(),
            conversation_ref: "conv".into(),
            created_at: now,
            expires_at: now + chrono::Duration::days(90),
        };
        let v = item_json(&g);
        let mut keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
        keys.sort();
        assert_eq!(
            keys,
            [
                "capability",
                "channel_instance",
                "conversation_ref",
                "created_at",
                "expires_at"
            ]
        );
        assert_eq!(v["created_at"], timefmt::rfc3339(now));
    }

    #[test]
    fn page_is_one_page_with_a_null_cursor() {
        let now = chrono::Utc::now();
        let grants: Vec<Grant> = ["b", "a", "c"]
            .iter()
            .map(|c| Grant {
                capability: c.to_string(),
                channel_instance: "i".into(),
                conversation_ref: "r".into(),
                created_at: now,
                expires_at: now,
            })
            .collect();
        let q = ListQuery {
            limit: None,
            cursor: None,
        };
        let r = q.page().resolve().unwrap();
        let page = Page::from_all(grants, &r, |g| vec![g.capability.clone()]);
        assert!(page.next_cursor.is_none());
        let names: Vec<&str> = page.items.iter().map(|g| g.capability.as_str()).collect();
        assert_eq!(names, ["a", "b", "c"]);
    }

    #[test]
    fn declarations_cover_the_three_routes() {
        use super::super::openapi::Resp;
        let docs = api();
        let mut seen: Vec<(String, String)> = docs
            .iter()
            .map(|d| (d.method.to_string(), d.path.to_string()))
            .collect();
        seen.sort();
        assert_eq!(
            seen,
            [
                ("DELETE".to_string(), "/v1/notice-grants".to_string()),
                (
                    "DELETE".to_string(),
                    "/v1/notice-grants/:capability".to_string()
                ),
                ("GET".to_string(), "/v1/notice-grants".to_string()),
            ]
        );
        for d in &docs {
            assert_eq!(d.tag, "notice-grants");
            assert_eq!(d.responses.len(), 1, "{} {}", d.method, d.path);
            match (d.method, &d.responses[0]) {
                ("DELETE", (204, Resp::NoContent)) => {}
                ("GET", (200, Resp::Json(_))) => assert!(d.paged),
                other => panic!("unexpected response {other:?}"),
            }
        }
        let schema = &super::super::openapi::document()["components"]["schemas"]["NoticeGrant"];
        let mut required: Vec<&str> = schema["required"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        required.sort();
        assert_eq!(
            required,
            [
                "capability",
                "channel_instance",
                "conversation_ref",
                "created_at",
                "expires_at"
            ]
        );
        assert_eq!(schema["properties"].as_object().unwrap().len(), 5);
    }
}
