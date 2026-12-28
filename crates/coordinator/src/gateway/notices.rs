//! `POST /v1/notices`: a capability queues one short plain-text notice for a user who switched notices on for it
//! (docs/specs/2026-12-27-v2-capability-notices.md 4.4 and 4.5).
//!
//! Only the capability's own service token reaches this route. After the shared token checks, the `uses.notices` flag and the body,
//! ONE transaction decides: the user's grant, its destination, the user's scope there, then the shared duplicate / budget / insert of
//! `hook_notice::enqueue_direct`. Every cause of "no grant" is the one EMPTY 404 with no audit row and no probe row, and a
//! `202 duplicate` or a `429` is only ever answered after the grant checks passed, so nothing a capability sees tells it anything
//! about a user who has not granted it.

use super::error::Reason;
use super::permits::Pool;
use super::tasks::{admit_caller, check_kind_and_via, Refusal};
use super::wire::{has_duplicate_top_level_key, read_capped_body_with};
use super::{authenticate, internal, GatewayState};
use crate::turn::hooks::{sanitize_user_message, NOTICE_MAX_CHARS};
use axum::body::Body;
use axum::extract::State;
use axum::http::{header::CACHE_CONTROL, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use kubeclaw_metrics::CounterVec;
use kubeclaw_policy::{Decision, Verb};
use kubeclaw_store::hook_notice::{self, DirectOutcome, NewNotice};
use kubeclaw_store::{notice_grant, registry, ChannelInstanceId, PrincipalId};
use serde_json::{json, Value};
use std::sync::Arc;
use uuid::Uuid;

/// Body cap: the text is cut to 500 characters, the principal is 36, the key at most 128.
pub(super) const NOTICE_BODY_CAP_BYTES: usize = 4096;

/// The `hook` value of a row queued through this route.
const DIRECT_HOOK: &str = "direct";

/// What one answer counts as in `kubeclaw_capability_notices_total{outcome}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Outcome {
    Queued,
    Duplicate,
    RateLimited,
    NotGranted,
    Invalid,
    NotDeclared,
}

impl Outcome {
    const ALL: [Outcome; 6] = [
        Outcome::Queued,
        Outcome::Duplicate,
        Outcome::RateLimited,
        Outcome::NotGranted,
        Outcome::Invalid,
        Outcome::NotDeclared,
    ];

    fn label(self) -> &'static str {
        match self {
            Outcome::Queued => "queued",
            Outcome::Duplicate => "duplicate",
            Outcome::RateLimited => "rate_limited",
            Outcome::NotGranted => "not_granted",
            Outcome::Invalid => "invalid",
            Outcome::NotDeclared => "not_declared",
        }
    }
}

static NOTICES: CounterVec = CounterVec::new(
    "kubeclaw_capability_notices_total",
    "Answers of POST /v1/notices by outcome: queued, duplicate, rate_limited (the hourly budget), not_granted (the empty 404, whatever the cause), invalid (a 400, a 413 or a body-read timeout) or not_declared (the capability's manifest does not declare uses.notices). Refusals of the shared token checks are counted by the gateway request counter only.",
    &["outcome"],
);

fn count(outcome: Outcome) {
    NOTICES.inc(&[outcome.label()]);
}

/// Appends the family to a `/metrics` body; the six closed series exist at 0.
pub(crate) fn render(out: &mut String) {
    for o in Outcome::ALL {
        NOTICES.with(&[o.label()]);
    }
    NOTICES.render(out);
}

/// The counter's current value (tests assert deltas: the static is process-global).
#[cfg(test)]
fn total(outcome: Outcome) -> u64 {
    NOTICES.with(&[outcome.label()]).get()
}

#[derive(Debug, PartialEq, Eq)]
struct ParsedNotice {
    principal: Uuid,
    /// Sanitised, at most `NOTICE_MAX_CHARS` characters, never empty.
    text: String,
    dedupe_key: Option<String>,
}

fn invalid(msg: &'static str) -> Reason {
    Reason::InvalidRequest(msg)
}

/// A principal is the 36 character hyphenated form (either case) and nothing else.
fn parse_principal(v: Option<&Value>) -> Option<Uuid> {
    let s = v?.as_str()?;
    if s.len() != 36 {
        return None;
    }
    Uuid::parse_str(s).ok()
}

fn valid_dedupe_key(s: &str) -> bool {
    (1..=128).contains(&s.len()) && s.bytes().all(|b| (0x21..=0x7e).contains(&b))
}

/// Spec 4.5: the faults in their order, the first wins.
fn parse_notice_body(body: &[u8]) -> Result<ParsedNotice, Reason> {
    // `has_duplicate_top_level_key` is true for non-JSON and non-objects too, so it runs only after both are ruled out.
    let v: Value = serde_json::from_slice(body)
        .map_err(|_| invalid("invalid_request_error: body is not valid JSON"))?;
    let obj = v
        .as_object()
        .ok_or(invalid("invalid_request_error: body must be a JSON object"))?;
    if has_duplicate_top_level_key(body) {
        return Err(invalid(
            "invalid_request_error: duplicate keys in the request body",
        ));
    }
    let principal = parse_principal(obj.get("principal")).ok_or(invalid(
        "invalid_request_error: principal must be a UUID string",
    ))?;
    let raw = obj
        .get("text")
        .and_then(Value::as_str)
        .ok_or(invalid("invalid_request_error: text must be a string"))?;
    let dedupe_key = match obj.get("dedupe_key") {
        None => None,
        Some(Value::String(s)) if valid_dedupe_key(s) => Some(s.clone()),
        Some(_) => {
            return Err(invalid(
                "invalid_request_error: dedupe_key must be 1 to 128 printable ASCII characters",
            ))
        }
    };
    let text = sanitize_user_message(raw, NOTICE_MAX_CHARS).ok_or(Reason::InvalidText)?;
    Ok(ParsedNotice {
        principal,
        text,
        dedupe_key,
    })
}

fn dedupe_key_for(capability: &str, principal: Uuid, given: Option<&str>) -> String {
    let key = given.map_or_else(|| Uuid::new_v4().to_string(), str::to_string);
    hook_notice::direct_dedupe_key(capability, principal, &key)
}

/// Whole seconds until the oldest counted row leaves the hour: at least 1, at most 3600.
fn retry_after_secs(oldest_age_secs: i64) -> u64 {
    (3600 - oldest_age_secs).clamp(1, 3600) as u64
}

/// How the transaction ended.
enum Decided {
    NotGranted,
    Queued,
    Duplicate,
    RateLimited { retry_after_secs: u64 },
}

/// Steps 1 to 3 of spec 4.5, all on the pool and before the transaction begins (a plain read takes no lock): the grant, its
/// destination and the user's scope there. `Ok(None)` is the empty 404.
async fn granted_destination(
    state: &GatewayState,
    principal: Uuid,
    capability: &str,
) -> Result<Option<(String, String)>, Reason> {
    let granted = {
        // The connection goes back to the pool before the next read.
        let mut conn = state
            .pool
            .acquire()
            .await
            .map_err(|e| internal("gateway notice grant read failed")(e.into()))?;
        notice_grant::active_destination(&mut conn, principal, capability)
            .await
            .map_err(internal("gateway notice grant read failed"))?
    };
    let Some((instance, conversation)) = granted else {
        return Ok(None);
    };
    let exists = registry::channel_instance_exists(&state.pool, &instance)
        .await
        .map_err(|e| internal("gateway notice destination read failed")(e.into()))?;
    if !exists
        || kubeclaw_store::conversation::load_conversation(&state.pool, &instance, &conversation)
            .await
            .map_err(internal("gateway notice conversation read failed"))?
            .is_none()
    {
        return Ok(None);
    }
    let ctx = state
        .policy
        .decision_context(
            PrincipalId(principal),
            Some(&ChannelInstanceId(instance.clone())),
        )
        .await
        .map_err(internal("gateway notice scope read failed"))?;
    let eval = ctx.evaluate(Verb::Invoke, &format!("capability:{capability}"));
    if !(eval.principal_active && matches!(eval.decision, Decision::Allow)) {
        return Ok(None);
    }
    Ok(Some((instance, conversation)))
}

async fn commit(tx: sqlx::Transaction<'_, sqlx::Postgres>) -> Result<(), Reason> {
    tx.commit()
        .await
        .map_err(|e| internal("gateway notice commit failed")(e.into()))
}

/// The transaction of spec 4.5. Returns after it has committed or rolled back.
async fn decide(
    state: &GatewayState,
    capability: &str,
    p: ParsedNotice,
) -> Result<Decided, Reason> {
    let Some((channel_instance, conversation_ref)) =
        granted_destination(state, p.principal, capability).await?
    else {
        return Ok(Decided::NotGranted);
    };
    let mut tx = state
        .pool
        .begin()
        .await
        .map_err(|e| internal("gateway notice transaction failed")(e.into()))?;
    let notice = NewNotice {
        principal: p.principal,
        capability: capability.to_string(),
        hook: DIRECT_HOOK.to_string(),
        channel_instance,
        conversation_ref,
        turn_ref: None,
        text: p.text,
        dedupe_key: dedupe_key_for(capability, p.principal, p.dedupe_key.as_deref()),
    };
    let outcome = hook_notice::enqueue_direct(&mut tx, &notice)
        .await
        .map_err(internal("gateway notice enqueue failed"))?;
    match outcome {
        DirectOutcome::Duplicate => Ok(Decided::Duplicate),
        DirectOutcome::Queued => {
            commit(tx).await?;
            Ok(Decided::Queued)
        }
        // The audit row of the refusal is written on the transaction: it must survive.
        DirectOutcome::RateLimited { oldest_age_secs } => {
            commit(tx).await?;
            Ok(Decided::RateLimited {
                retry_after_secs: retry_after_secs(oldest_age_secs),
            })
        }
    }
}

fn accepted(status: &str) -> Response {
    (
        StatusCode::ACCEPTED,
        [(CACHE_CONTROL, "no-store")],
        Json(json!({ "status": status })),
    )
        .into_response()
}

pub(crate) async fn notices_handler(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    match run(&state, headers, body).await {
        Ok(resp) => resp,
        Err(refusal) => refusal.into_response(),
    }
}

async fn run(
    state: &Arc<GatewayState>,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, Refusal> {
    let pre_auth = state.take_pre_auth()?;
    let claims = authenticate(state, &headers).inspect_err(|r| {
        tracing::warn!(
            reason = r.code(),
            "gateway notice refused before a verified principal"
        );
    })?;
    let _permit = state.take_route(Pool::Other, &claims)?;
    drop(pre_auth);
    let identity = check_kind_and_via(state, &claims, "notice-probe").await?;
    let caller = admit_caller(state, &claims, identity, |u| u.notices)
        .await
        .inspect_err(|r| {
            if *r == Reason::NotDeclared {
                count(Outcome::NotDeclared);
            }
        })?;
    // The body only after the flag: a capability that does not declare notices learns nothing from its own malformed body.
    let parsed = match read_capped_body_with(state, &headers, body, NOTICE_BODY_CAP_BYTES)
        .await
        .and_then(|bytes| parse_notice_body(&bytes))
    {
        Ok(p) => p,
        Err(r) => {
            count(Outcome::Invalid);
            return Err(r.into());
        }
    };
    match decide(state, &caller.capability, parsed).await? {
        Decided::NotGranted => {
            count(Outcome::NotGranted);
            Err(Refusal::NotFound)
        }
        Decided::Duplicate => {
            count(Outcome::Duplicate);
            Ok(accepted("duplicate"))
        }
        Decided::Queued => {
            count(Outcome::Queued);
            Ok(accepted("queued"))
        }
        Decided::RateLimited { retry_after_secs } => {
            count(Outcome::RateLimited);
            Err(Reason::NoticeRateLimited { retry_after_secs }.into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const P: &str = "0b9a3c1e-5d2f-4e7a-8c61-9f0d2b3a4c5e";

    fn parse(s: &str) -> Result<ParsedNotice, Reason> {
        parse_notice_body(s.as_bytes())
    }

    fn msg(r: Result<ParsedNotice, Reason>) -> String {
        match r {
            Err(Reason::InvalidRequest(m)) => m.to_string(),
            Err(Reason::InvalidText) => "invalid_text".to_string(),
            other => panic!("expected a refusal: {other:?}"),
        }
    }

    #[test]
    fn body_parse_table() {
        let ok = parse(&format!(r#"{{"principal":"{P}","text":"hi","extra":1}}"#)).unwrap();
        assert_eq!(ok.text, "hi");
        assert_eq!(ok.principal, Uuid::parse_str(P).unwrap());
        assert_eq!(ok.dedupe_key, None);
        let rows: &[(&str, &str)] = &[
            ("not json", "invalid_request_error: body is not valid JSON"),
            ("[1]", "invalid_request_error: body must be a JSON object"),
            ("\"x\"", "invalid_request_error: body must be a JSON object"),
            (
                &format!(r#"{{"principal":"{P}","principal":"{P}","text":"a"}}"#),
                "invalid_request_error: duplicate keys in the request body",
            ),
            (
                &format!(r#"{{"principal":"{P}","Principal":"{P}","text":"a"}}"#),
                "invalid_request_error: duplicate keys in the request body",
            ),
            (
                r#"{"text":"a"}"#,
                "invalid_request_error: principal must be a UUID string",
            ),
            (
                r#"{"principal":5,"text":"a"}"#,
                "invalid_request_error: principal must be a UUID string",
            ),
            (
                &format!(r#"{{"principal":"{}","text":"a"}}"#, P.replace('-', "")),
                "invalid_request_error: principal must be a UUID string",
            ),
            (
                &format!(r#"{{"principal":"{{{P}}}","text":"a"}}"#),
                "invalid_request_error: principal must be a UUID string",
            ),
            (
                &format!(r#"{{"principal":"urn:uuid:{P}","text":"a"}}"#),
                "invalid_request_error: principal must be a UUID string",
            ),
            (
                &format!(r#"{{"principal":"{P}"}}"#),
                "invalid_request_error: text must be a string",
            ),
            (
                &format!(r#"{{"principal":"{P}","text":7}}"#),
                "invalid_request_error: text must be a string",
            ),
            (
                &format!(r#"{{"principal":"{P}","text":"   "}}"#),
                "invalid_text",
            ),
        ];
        for (body, want) in rows {
            assert_eq!(msg(parse(body)), *want, "{body}");
        }
        // the first fault wins: a bad principal before a bad text before a bad key before an empty text
        assert_eq!(
            msg(parse(r#"{"principal":"x","text":1,"dedupe_key":""}"#)),
            "invalid_request_error: principal must be a UUID string"
        );
        assert_eq!(
            msg(parse(&format!(
                r#"{{"principal":"{P}","text":1,"dedupe_key":""}}"#
            ))),
            "invalid_request_error: text must be a string"
        );
        assert_eq!(
            msg(parse(&format!(
                r#"{{"principal":"{P}","text":" ","dedupe_key":""}}"#
            ))),
            "invalid_request_error: dedupe_key must be 1 to 128 printable ASCII characters"
        );
        // upper case hyphenated parses
        let upper = parse(&format!(
            r#"{{"principal":"{}","text":"a"}}"#,
            P.to_uppercase()
        ))
        .unwrap();
        assert_eq!(upper.principal, Uuid::parse_str(P).unwrap());
        // the dedupe key: 1, 128 pass; 0, 129, a space, a non-ASCII character and a non-string do not
        for good in ["k".to_string(), "k".repeat(128), "a:b:c".to_string()] {
            let r = parse(&format!(
                r#"{{"principal":"{P}","text":"a","dedupe_key":"{good}"}}"#
            ))
            .unwrap();
            assert_eq!(r.dedupe_key.as_deref(), Some(good.as_str()));
        }
        for bad in [
            r#""""#.to_string(),
            format!("\"{}\"", "k".repeat(129)),
            r#""a b""#.to_string(),
            r#""é""#.to_string(),
            "5".to_string(),
            "null".to_string(),
        ] {
            assert_eq!(
                msg(parse(&format!(
                    r#"{{"principal":"{P}","text":"a","dedupe_key":{bad}}}"#
                ))),
                "invalid_request_error: dedupe_key must be 1 to 128 printable ASCII characters",
                "{bad}"
            );
        }
    }

    #[test]
    fn text_edge_cases() {
        let text = |t: &str| {
            parse(&format!(
                r#"{{"principal":"{P}","text":{}}}"#,
                serde_json::to_string(t).unwrap()
            ))
        };
        for empty in ["", "  \t ", "\u{200b}\u{200d}", "\u{0}\u{7}", "\n"] {
            assert_eq!(text(empty), Err(Reason::InvalidText), "{empty:?}");
        }
        assert_eq!(text("a\n\n b\t c").unwrap().text, "a b c");
        assert_eq!(text(&"é".repeat(500)).unwrap().text.chars().count(), 500);
        let cut = text(&"é".repeat(501)).unwrap().text;
        assert_eq!(cut, "é".repeat(500));
        assert_eq!(text("/notices off echo").unwrap().text, "/notices off echo");
    }

    #[test]
    fn dedupe_key_has_the_documented_shape() {
        let p = Uuid::parse_str(P).unwrap();
        assert_eq!(
            dedupe_key_for("echo", p, Some("evt-1")),
            format!("direct:echo:{P}:evt-1")
        );
        assert_eq!(
            dedupe_key_for("echo", p, Some("a:b")),
            format!("direct:echo:{P}:a:b")
        );
        let upper = Uuid::parse_str(&P.to_uppercase()).unwrap();
        assert_eq!(
            dedupe_key_for("echo", upper, Some("k")),
            dedupe_key_for("echo", p, Some("k"))
        );
        let (a, b) = (
            dedupe_key_for("echo", p, None),
            dedupe_key_for("echo", p, None),
        );
        assert_ne!(a, b, "a missing key is random");
        let tail = a.strip_prefix(&format!("direct:echo:{P}:")).unwrap();
        assert!(Uuid::parse_str(tail).is_ok(), "{a}");
    }

    #[test]
    fn outcome_labels_are_the_six_documented() {
        let labels: Vec<_> = Outcome::ALL.iter().map(|o| o.label()).collect();
        assert_eq!(
            labels,
            [
                "queued",
                "duplicate",
                "rate_limited",
                "not_granted",
                "invalid",
                "not_declared"
            ]
        );
        let mut s = String::new();
        render(&mut s);
        for l in labels {
            assert!(
                s.contains(&format!(
                    "kubeclaw_capability_notices_total{{outcome=\"{l}\"}} "
                )),
                "{l}: {s}"
            );
        }
        let before = total(Outcome::Invalid);
        count(Outcome::Invalid);
        assert_eq!(total(Outcome::Invalid), before + 1);
    }

    #[test]
    fn retry_after_is_whole_seconds_between_one_and_3600() {
        for (age, want) in [
            (-5, 3600),
            (0, 3600),
            (1, 3599),
            (3599, 1),
            (3600, 1),
            (99999, 1),
        ] {
            assert_eq!(retry_after_secs(age), want, "age {age}");
        }
    }
}
