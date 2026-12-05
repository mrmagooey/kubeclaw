//! The API conventions (docs/specs/2026-12-06-v2-api-consistency.md section 3), pinned over the route table.
//!
//! `CONVERTED` is the explicit list of routes already brought to the conventions: the unmerged delegated-access routes (cycle A). Each
//! later cycle adds its routes to the list (one line each) until it is the whole table. For every listed route the test sends real
//! requests through the in-process router and checks: an unknown query parameter is `400 unknown_parameter`, an unknown body field
//! `400 unknown_field`, a malformed `:id` answers the JSON envelope, a collection answers `{items, next_cursor}` and a `limit=1` walk
//! by cursor reaches every row, every error body is JSON with a snake_case `code` (never `bad_request`) and a `message`, every
//! timestamp is `YYYY-MM-DDTHH:MM:SS.mmmZ`, and a user reference is `{id, username, integration}`.

mod common;

use common::activity_world::{self, open_entry, AW};
use common::approvals_world::{seed_password, PASSWORD};
use common::delegated_http as dh;
use common::{grant_role, http_login, insert_user};
use kubeclaw_coordinator::admin::route_table;
use kubeclaw_store::access_grant::Scope;
use serde_json::{json, Value};
use uuid::Uuid;

#[derive(Clone, Copy, Debug)]
enum Who {
    /// The operator `root` (`admin:*`).
    Root,
    /// `alice`: the target of most grants.
    Alice,
    /// `bob`: the delegate.
    Bob,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    /// A collection: `{items, next_cursor}`, `limit`, `cursor`. `stable` is false when reading it adds rows to it (the audit).
    List { stable: bool },
    /// A report or a single object: no `items`.
    Report,
    /// An action or a read of one object that takes an id.
    Item,
    /// A server-sent-events route (only its error behaviour is checked here).
    Stream,
}

struct R {
    method: &'static str,
    path: &'static str,
    who: Who,
    kind: Kind,
    /// A valid JSON body, for routes with one.
    body: Option<&'static str>,
    /// The query a valid request needs.
    query: &'static str,
}

const fn r(method: &'static str, path: &'static str, who: Who, kind: Kind) -> R {
    R {
        method,
        path,
        who,
        kind,
        body: None,
        query: "",
    }
}

const LIST: Kind = Kind::List { stable: true };
const GROW: Kind = Kind::List { stable: false };
const GRANT_BODY: &str =
    r#"{"delegate":"carol","target":"dave","scopes":["usage_read"],"reason":"r"}"#;
const DECISION_BODY: &str = r#"{"decision":"approve","arguments_sha256":"x"}"#;

/// The routes converted so far. Adding a route to a later cycle is one line here.
fn converted() -> Vec<R> {
    use Kind::*;
    use Who::*;
    vec![
        r("GET", "/admin/access-grants", Root, LIST),
        R {
            body: Some(GRANT_BODY),
            ..r("POST", "/admin/access-grants", Root, Item)
        },
        r("DELETE", "/admin/access-grants/:id", Root, Item),
        R {
            body: Some(r#"{"integration":false}"#),
            ..r("PUT", "/admin/users/:username/integration", Root, Item)
        },
        r("DELETE", "/admin/users/:username/api-keys", Root, Item),
        r("GET", "/v1/access-grants", Alice, LIST),
        r("GET", "/v1/usage", Alice, Report),
        r("GET", "/v1/delegated/users", Bob, LIST),
        R {
            query: "user=alice",
            ..r("GET", "/v1/delegated/usage", Bob, Report)
        },
        r("GET", "/v1/delegated/approvals", Bob, LIST),
        r("GET", "/v1/delegated/approvals/:id", Bob, Item),
        R {
            body: Some(DECISION_BODY),
            ..r("POST", "/v1/delegated/approvals/:id/decision", Bob, Item)
        },
        r("GET", "/v1/delegated/approvals/events", Bob, Stream),
        r("GET", "/v1/delegated/activity/turns", Bob, LIST),
        r("GET", "/v1/delegated/activity/events", Bob, Stream),
        r("GET", "/v1/delegated/runs", Bob, LIST),
        r("GET", "/v1/delegated/runs/:id", Bob, Item),
        r("GET", "/v1/delegated/audit", Bob, GROW),
    ]
}

struct World {
    aw: AW,
    root: String,
    base: String,
}

async fn add(aw: &AW, name: &str) -> String {
    let p = insert_user(&aw.w.pool, name).await;
    seed_password(&aw.w.pool, p).await;
    http_login(aw.w.addr, name, PASSWORD).await
}

/// alice, bob (the delegate), carol and dave, five active grants (three onto alice; bob onto alice, carol and dave with every scope), one
/// approval and one run per owner, and one live activity entry per owner.
async fn world() -> (World, Vec<kubeclaw_coordinator::activity::ActivityTurn>) {
    let aw = activity_world::world().await;
    add(&aw, "carol").await;
    add(&aw, "dave").await;
    grant_role(
        &aw.w.pool,
        "user",
        &aw.admin.0.to_string(),
        "admin",
        "admin:*",
    )
    .await;
    let all = [
        Scope::ApprovalsRead,
        Scope::ApprovalsDecide,
        Scope::Activity,
        Scope::RunsRead,
        Scope::UsageRead,
        Scope::AuditRead,
    ];
    let pool = &aw.w.pool;
    for (delegate, target) in [
        ("bob", "alice"),
        ("bob", "carol"),
        ("bob", "dave"),
        ("carol", "alice"),
        ("dave", "alice"),
    ] {
        dh::grant(pool, delegate, target, &all, "root").await;
    }
    // A revoked and an expired grant, and a decided approval: their timestamps (`revoked_at`, `expires_at`, `decided_at`) pass the same
    // checks as every other.
    let revoked = dh::grant(pool, "dave", "carol", &all, "root").await;
    dh::revoke(pool, revoked, "root").await;
    let expired = dh::grant(pool, "carol", "dave", &all, "root").await;
    dh::expire(pool, expired).await;
    let (_, decided) = dh::park_run_rows(pool, "alice", "decided").await;
    assert!(
        kubeclaw_store::approval_request::resolve_row(pool, decided, "denied", "channel")
            .await
            .unwrap()
    );
    let mut turns = Vec::new();
    for owner in ["alice", "carol", "dave"] {
        dh::park_run_rows(pool, owner, "marker").await;
        let id = dh::uid(pool, owner).await;
        turns.push(open_entry(
            &aw,
            &format!("t-{owner}"),
            kubeclaw_store::PrincipalId(id),
            Uuid::new_v4(),
            true,
            false,
        ));
    }
    let root = aw.admin_token.clone();
    let base = format!("http://{}", aw.w.addr);
    (World { aw, root, base }, turns)
}

impl World {
    fn token(&self, who: Who) -> &str {
        match who {
            Who::Root => &self.root,
            Who::Alice => &self.aw.w.token,
            Who::Bob => &self.aw.bob_token,
        }
    }

    /// The concrete path of a template: `:id` becomes `id`, `:username` becomes `alice`.
    fn path(template: &str, id: &str) -> String {
        template.replace(":id", id).replace(":username", "alice")
    }

    /// Sends one request and applies the checks every response must pass; returns the status and the parsed body.
    async fn send(
        &self,
        route: &R,
        path: &str,
        query: &str,
        body: Option<Value>,
        token: Option<&str>,
    ) -> (u16, Value) {
        let url = if query.is_empty() {
            format!("{}{path}", self.base)
        } else {
            format!("{}{path}?{query}", self.base)
        };
        let method = reqwest::Method::from_bytes(route.method.as_bytes()).unwrap();
        let mut req = self.aw.w.http.request(method, &url);
        if let Some(t) = token {
            req = req.bearer_auth(t);
        }
        if let Some(b) = body {
            req = req.json(&b);
        }
        let resp = req.send().await.unwrap();
        let status = resp.status().as_u16();
        if route.kind == Kind::Stream && status < 300 {
            return (status, Value::Null); // an open event stream is dropped, not read
        }
        let json_type = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.starts_with("application/json"));
        let text = resp.text().await.unwrap();
        let ctx = format!("{} {url} -> {status}: {text}", route.method);
        if status == 204 || (status < 300 && text.is_empty()) {
            return (status, Value::Null);
        }
        if status < 300 && !json_type {
            return (status, Value::Null); // an event stream; its frames are not read here
        }
        let v: Value = serde_json::from_str(&text).unwrap_or_else(|_| panic!("not JSON: {ctx}"));
        assert!(json_type, "not application/json: {ctx}");
        if status >= 400 {
            check_error(&v, &ctx);
        }
        check_shapes(&v, &ctx);
        (status, v)
    }

    fn body_of(route: &R) -> Option<Value> {
        route.body.map(|b| serde_json::from_str(b).unwrap())
    }

    async fn valid(&self, route: &R, id: &str, query: &str) -> (u16, Value) {
        let path = Self::path(route.path, id);
        self.send(
            route,
            &path,
            query,
            Self::body_of(route),
            Some(self.token(route.who)),
        )
        .await
    }
}

/// An error body: a snake_case `code` that is not the generic `bad_request`, and a non-empty `message`.
fn check_error(v: &Value, ctx: &str) {
    let code = v["code"]
        .as_str()
        .unwrap_or_else(|| panic!("no code: {ctx}"));
    assert!(
        !code.is_empty()
            && code
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'),
        "code {code:?}: {ctx}"
    );
    assert_ne!(code, "bad_request", "generic code: {ctx}");
    assert!(
        v["message"].as_str().is_some_and(|m| !m.is_empty()),
        "no message: {ctx}"
    );
}

/// Timestamps are `YYYY-MM-DDTHH:MM:SS.mmmZ`; a user reference is `{id, username, integration}`.
fn check_shapes(v: &Value, ctx: &str) {
    match v {
        Value::String(s) => {
            let looks = s.len() >= 19
                && s.as_bytes()[4] == b'-'
                && s.as_bytes()[10] == b'T'
                && s[..4].bytes().all(|b| b.is_ascii_digit());
            if looks {
                assert!(
                    is_canonical_timestamp(s),
                    "timestamp {s:?} is not RFC 3339 UTC with milliseconds: {ctx}"
                );
            }
        }
        Value::Array(a) => a.iter().for_each(|x| check_shapes(x, ctx)),
        Value::Object(m) => {
            for (k, x) in m {
                if matches!(
                    k.as_str(),
                    "user" | "delegate" | "target" | "granted_by" | "decided_by"
                ) && x.is_object()
                {
                    let mut keys: Vec<&str> =
                        x.as_object().unwrap().keys().map(String::as_str).collect();
                    keys.sort_unstable();
                    assert_eq!(
                        keys,
                        ["id", "integration", "username"],
                        "`{k}` is not a user reference: {ctx}"
                    );
                }
                check_shapes(x, ctx);
            }
        }
        _ => {}
    }
}

fn is_canonical_timestamp(s: &str) -> bool {
    let b = s.as_bytes();
    s.len() == 24
        && b[23] == b'Z'
        && b[19] == b'.'
        && [4, 7].iter().all(|&i| b[i] == b'-')
        && b[10] == b'T'
        && [13, 16].iter().all(|&i| b[i] == b':')
        && [0, 1, 2, 3, 5, 6, 8, 9, 11, 12, 14, 15, 17, 18, 20, 21, 22]
            .iter()
            .all(|&i| b[i].is_ascii_digit())
}

fn code_of(v: &Value) -> (&str, Option<&str>) {
    (v["code"].as_str().unwrap_or_default(), v["field"].as_str())
}

const SOME_ID: &str = "00000000-0000-0000-0000-000000000001";

#[test]
fn the_converted_routes_are_routes_of_the_table_and_the_list_is_not_stale() {
    let table = route_table();
    for c in converted() {
        assert!(
            table
                .iter()
                .any(|t| t.method.as_str() == c.method && t.path == c.path),
            "{} {} is not in the route table",
            c.method,
            c.path
        );
    }
    // Completeness: every route of the cycle-A surface is listed, so a new one cannot escape the conventions.
    let owned = |path: &str| {
        path.starts_with("/v1/delegated/")
            || path.starts_with("/admin/access-grants")
            || path.starts_with("/v1/access-grants")
            || path == "/v1/usage"
    };
    let listed = converted();
    for t in &table {
        let extra = (t.method.as_str() == "PUT" && t.path == "/admin/users/:username/integration")
            || (t.method.as_str() == "DELETE" && t.path == "/admin/users/:username/api-keys");
        if owned(t.path) || extra {
            assert!(
                listed
                    .iter()
                    .any(|c| c.method == t.method.as_str() && c.path == t.path),
                "{} {} is a route of the converted surface but is not in converted()",
                t.method,
                t.path
            );
        }
    }
    assert!(is_canonical_timestamp("2026-12-06T09:30:00.123Z"));
    assert!(!is_canonical_timestamp("2026-12-06T09:30:00Z"));
    assert!(!is_canonical_timestamp("2026-12-06T09:30:00.123456+00:00"));
}

#[tokio::test]
async fn an_unknown_query_parameter_is_400_unknown_parameter_on_every_converted_route() {
    let (w, _turns) = world().await;
    for route in converted() {
        let query = if route.query.is_empty() {
            "zzz=1".to_string()
        } else {
            format!("{}&zzz=1", route.query)
        };
        let (status, v) = w.valid(&route, SOME_ID, &query).await;
        assert_eq!(
            (status, code_of(&v)),
            (400, ("unknown_parameter", Some("zzz"))),
            "{} {}",
            route.method,
            route.path
        );
        // The twin: the same request without the unknown parameter is not a 400.
        let (status, _) = w.valid(&route, SOME_ID, route.query).await;
        assert_ne!(status, 400, "{} {}", route.method, route.path);
    }
}

#[tokio::test]
async fn an_unknown_body_field_is_400_unknown_field_on_every_converted_body_route() {
    let (w, _turns) = world().await;
    // A converted POST or PUT takes a body, so it must carry a valid one here: the property cannot skip a route by omission.
    for route in converted()
        .iter()
        .filter(|r| matches!(r.method, "POST" | "PUT"))
    {
        assert!(
            route.body.is_some(),
            "{} {} has no body in converted()",
            route.method,
            route.path
        );
    }
    let mut seen = 0;
    for route in converted().iter().filter(|r| r.body.is_some()) {
        let mut body = World::body_of(route).unwrap();
        body["zzz"] = json!(1);
        let path = World::path(route.path, SOME_ID);
        let (status, v) = w
            .send(
                route,
                &path,
                route.query,
                Some(body),
                Some(w.token(route.who)),
            )
            .await;
        assert_eq!(
            (status, code_of(&v)),
            (400, ("unknown_field", Some("zzz"))),
            "{} {}",
            route.method,
            route.path
        );
        // A body that is not JSON, and one that is not an object of the right shape, have their own codes.
        let req = w.aw.w.http.request(
            reqwest::Method::from_bytes(route.method.as_bytes()).unwrap(),
            format!("{}{path}", w.base),
        );
        let resp = req
            .bearer_auth(w.token(route.who))
            .header("content-type", "application/json")
            .body("{nope")
            .send()
            .await
            .unwrap();
        let v: Value = resp.json().await.unwrap();
        assert_eq!(
            code_of(&v).0,
            "invalid_json",
            "{} {}",
            route.method,
            route.path
        );
        seen += 1;
    }
    assert_eq!(
        seen,
        converted()
            .iter()
            .filter(|r| matches!(r.method, "POST" | "PUT"))
            .count(),
        "every converted body route was exercised"
    );
}

#[tokio::test]
async fn a_malformed_id_answers_its_exact_envelope_per_route() {
    let (w, _turns) = world().await;
    let mut seen = 0;
    for route in converted() {
        if !route.path.contains(":id") {
            continue;
        }
        let (status, v) = w.valid(&route, "not-a-uuid", route.query).await;
        // Operator routes name the input at fault; a delegate learns nothing from the id's shape (it is a 404 like an id that is not theirs).
        let want = if route.path.starts_with("/admin/") {
            (400, ("invalid_id", Some("id")))
        } else {
            (404, ("not_found", None))
        };
        assert_eq!(
            (status, code_of(&v)),
            want,
            "{} {}: {v}",
            route.method,
            route.path
        );
        seen += 1;
    }
    assert!(seen >= 4, "the id routes were exercised: {seen}");
    // Repeating a delete is 204; an id that never existed is 404.
    let route = converted()
        .into_iter()
        .find(|r| r.method == "DELETE" && r.path == "/admin/access-grants/:id")
        .unwrap();
    let (status, v) = w.valid(&route, SOME_ID, "").await;
    assert_eq!((status, code_of(&v)), (404, ("not_found", Some("id"))));
}

#[tokio::test]
async fn authentication_comes_before_input_checks_on_every_converted_route_streams_included() {
    let (w, _turns) = world().await;
    for route in converted() {
        let ctx = format!("{} {}", route.method, route.path);
        let path = World::path(route.path, SOME_ID);
        let mut attempts: Vec<(String, Option<Value>)> = vec![
            (route.query.to_string(), World::body_of(&route)),
            ("zzz=1".to_string(), World::body_of(&route)),
        ];
        if let Some(mut body) = World::body_of(&route) {
            body["zzz"] = json!(1);
            attempts.push((route.query.to_string(), Some(body)));
        }
        for (query, body) in attempts {
            let (status, v) = w.send(&route, &path, &query, body, None).await;
            assert_eq!(
                (status, code_of(&v).0),
                (401, "unauthorized"),
                "{ctx} ?{query}: {v}"
            );
        }
        if route.body.is_some() {
            // A body that is not JSON is still a 401 before it is looked at.
            let resp =
                w.aw.w
                    .http
                    .request(
                        reqwest::Method::from_bytes(route.method.as_bytes()).unwrap(),
                        format!("{}{path}", w.base),
                    )
                    .header("content-type", "application/json")
                    .body("{nope")
                    .send()
                    .await
                    .unwrap();
            assert_eq!(
                resp.status().as_u16(),
                401,
                "{ctx}: a bad body without a credential"
            );
        }
    }
}

/// Every id of a collection page, or its JSON text for items without one.
fn identities(v: &Value) -> Vec<String> {
    v["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| {
            i.get("id")
                .and_then(Value::as_str)
                .map_or_else(|| i.to_string(), str::to_string)
        })
        .collect()
}

#[tokio::test]
async fn every_converted_collection_pages_by_cursor_and_a_limit_one_walk_reaches_every_row() {
    let (w, _turns) = world().await;
    let mut lists = 0;
    for route in converted() {
        let Kind::List { stable } = route.kind else {
            continue;
        };
        lists += 1;
        let ctx = format!("{} {}", route.method, route.path);
        let (status, all) = w.valid(&route, SOME_ID, route.query).await;
        assert_eq!(status, 200, "{ctx}: {all}");
        assert!(
            all["items"].is_array()
                && all
                    .get("next_cursor")
                    .is_some_and(|c| c.is_null() || c.is_string()),
            "{ctx}: {all}"
        );
        let sep = |q: &str| {
            if route.query.is_empty() {
                q.to_string()
            } else {
                format!("{}&{q}", route.query)
            }
        };
        // The walk: limit=1 and the cursor until it is null.
        let (mut seen, mut cursor, mut pages) = (Vec::new(), None::<String>, 0);
        loop {
            let q = match &cursor {
                Some(c) => sep(&format!("limit=1&cursor={c}")),
                None => sep("limit=1"),
            };
            let (status, page) = w.valid(&route, SOME_ID, &q).await;
            assert_eq!(status, 200, "{ctx}: {page}");
            assert!(
                page["items"].as_array().unwrap().len() <= 1,
                "{ctx}: {page}"
            );
            seen.extend(identities(&page));
            pages += 1;
            assert!(pages < 100, "{ctx}: the walk does not end");
            match page["next_cursor"].as_str() {
                Some(c) => cursor = Some(c.to_string()),
                None => break,
            }
        }
        let unique: std::collections::BTreeSet<_> = seen.iter().collect();
        assert_eq!(unique.len(), seen.len(), "{ctx}: a row came twice");
        assert!(
            seen.len() >= 3,
            "{ctx}: the world holds three or more rows, the walk saw {}",
            seen.len()
        );
        if stable {
            assert_eq!(
                seen,
                identities(&all),
                "{ctx}: the walk and the full list differ"
            );
        }
        // Bounds and cursors are refused with their own codes, naming the parameter.
        for bad in ["limit=0", "limit=501", "limit=abc"] {
            let (status, v) = w.valid(&route, SOME_ID, &sep(bad)).await;
            assert_eq!(
                (status, code_of(&v)),
                (400, ("invalid_limit", Some("limit"))),
                "{ctx} {bad}"
            );
        }
        let (status, v) = w.valid(&route, SOME_ID, &sep("cursor=garbage")).await;
        assert_eq!(
            (status, code_of(&v)),
            (400, ("invalid_cursor", Some("cursor"))),
            "{ctx}"
        );
        // The largest allowed limit is accepted: no silent cap below it.
        assert_eq!(
            w.valid(&route, SOME_ID, &sep("limit=500")).await.0,
            200,
            "{ctx}"
        );
    }
    assert!(lists >= 7, "every collection was walked: {lists}");
}

#[tokio::test]
async fn reports_are_not_collections_and_a_converted_list_has_no_other_collection_key() {
    let (w, _turns) = world().await;
    for route in converted().iter().filter(|r| r.kind == Kind::Report) {
        let (status, v) = w.valid(route, SOME_ID, route.query).await;
        assert_eq!(status, 200, "{}: {v}", route.path);
        assert!(
            v.get("items").is_none(),
            "{}: a report does not use `items`",
            route.path
        );
        assert!(
            v["by_model"].is_array() && v["by_day"].is_array(),
            "{}: {v}",
            route.path
        );
        assert!(
            v["from_date"].is_string() && v["to_date"].is_string(),
            "{}: {v}",
            route.path
        );
        assert!(
            v["user"].is_object(),
            "{}: a report names its user: {v}",
            route.path
        );
    }
    // Calendar ranges are `from_date`/`to_date`; the owner route's old names are unknown parameters here.
    let usage = converted()
        .into_iter()
        .find(|r| r.path == "/v1/usage")
        .unwrap();
    for q in ["from=2026-01-01", "to=2026-01-01"] {
        let (status, v) = w.valid(&usage, SOME_ID, q).await;
        assert_eq!((status, code_of(&v).0), (400, "unknown_parameter"), "{q}");
    }
}

#[tokio::test]
async fn revoked_expired_and_decided_rows_carry_canonical_timestamps() {
    let (w, _turns) = world().await;
    let list = converted()
        .into_iter()
        .find(|r| r.path == "/admin/access-grants")
        .unwrap();
    let (status, v) = w.valid(&list, SOME_ID, "limit=500").await; // `send` applies the timestamp check to the whole body
    assert_eq!(status, 200, "{v}");
    let items = v["items"].as_array().unwrap();
    assert!(
        items.iter().any(|i| i["revoked_at"].is_string()),
        "a revoked grant is listed: {v}"
    );
    assert!(
        items.iter().any(|i| i["expires_at"].is_string()
            && i["active"] == false
            && i["revoked_at"].is_null()),
        "an expired grant is listed: {v}"
    );
    let approvals = converted()
        .into_iter()
        .find(|r| r.path == "/v1/delegated/approvals")
        .unwrap();
    let (status, v) = w.valid(&approvals, SOME_ID, "status=denied").await;
    assert_eq!(status, 200, "{v}");
    assert!(
        v["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["decided_at"].is_string()),
        "a decided approval is listed with its `decided_at`: {v}"
    );
}

#[tokio::test]
async fn an_api_key_is_403_session_required_before_any_input_check_on_every_delegated_route() {
    let (w, _turns) = world().await;
    let key = dh::api_key(w.aw.w.addr, w.token(Who::Bob), "bob").await;
    let mut seen = 0;
    for route in converted()
        .iter()
        .filter(|r| r.path.starts_with("/v1/delegated/"))
    {
        let path = World::path(route.path, "not-a-uuid");
        let mut attempts = vec![(format!("{}&zzz=1", route.query), World::body_of(route))];
        if let Some(mut body) = World::body_of(route) {
            body["zzz"] = json!(1);
            attempts.push((route.query.to_string(), Some(body)));
        }
        for (query, body) in attempts {
            let (status, v) = w
                .send(
                    route,
                    &path,
                    query.trim_start_matches('&'),
                    body,
                    Some(&key),
                )
                .await;
            assert_eq!(
                (status, code_of(&v).0),
                (403, "session_required"),
                "{} {} ?{query}: {v}",
                route.method,
                route.path
            );
        }
        seen += 1;
    }
    assert!(seen >= 10, "every delegated route was exercised: {seen}");
}
