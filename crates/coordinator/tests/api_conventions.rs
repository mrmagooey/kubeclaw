//! The API conventions (docs/specs/2026-12-06-v2-api-consistency.md section 3), pinned over the route table.
//!
//! `converted()` lists EVERY route of `route_table()` (cycle B: conventions 4 and 5 hold on the whole table; the completeness test
//! fails when a route is added to the table and not here). For every route the tests send real requests through the in-process
//! router and check: an unknown query parameter is `400 unknown_parameter`, an unknown body field `400 unknown_field`, a malformed
//! path parameter answers its documented envelope, a wrong method is a JSON `405` with `Allow`, an unknown path a JSON `404`, every
//! error body is JSON with a registered snake_case `code` (never `bad_request`, one status per code) and a `message`, every `429`
//! and `503` carries `Retry-After`, and the bodiless `401` of a failed login is the one bodiless error. Every response of every route is
//! also checked for timestamps (`YYYY-MM-DDTHH:MM:SS.mmmZ`) and the object conventions (convention 8: user references, no `state`, no
//! `user_id`); the verb rules (convention 3) and the run object's key sets are driven over the table (cycle D part 2).

mod common;

#[path = "api_conventions/discovery_stub.rs"]
mod discovery_stub;
#[path = "api_conventions/seed.rs"]
mod seed;

use common::activity_world::{self, open_entry, AW};
use common::approvals_world::{seed_password, PASSWORD};
use common::delegated_http as dh;
use common::{grant_role, http_login, insert_user};
use kubeclaw_coordinator::admin::{codes, route_table};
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

/// What a GET route answers, declared on the route (convention 6): the completeness test fails when a GET route without a path
/// parameter carries none, so a new list cannot be added unpaged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shape {
    Unmarked,
    /// `{items, next_cursor}`: `limit`, `cursor`, a keyset walk.
    Collection,
    /// A computed report or snapshot of several parts (no `items`).
    Report,
    /// One object.
    Single,
    /// Server-sent events or NDJSON.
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
    /// Needs no credential (`POST /v1/session`).
    public: bool,
    /// A route of cycle A: also checked for user-reference shapes, and its valid twin must not be a 400.
    cycle_a: bool,
    shape: Shape,
}

const fn r(method: &'static str, path: &'static str, who: Who, kind: Kind) -> R {
    R {
        method,
        path,
        who,
        kind,
        body: None,
        query: "",
        public: false,
        cycle_a: false,
        shape: Shape::Unmarked,
    }
}

impl R {
    const fn b(mut self, body: &'static str) -> Self {
        self.body = Some(body);
        self
    }
    const fn q(mut self, query: &'static str) -> Self {
        self.query = query;
        self
    }
    const fn a(mut self) -> Self {
        self.cycle_a = true;
        self
    }
    const fn collection(mut self) -> Self {
        self.shape = Shape::Collection;
        self
    }
    const fn report(mut self) -> Self {
        self.shape = Shape::Report;
        self
    }
    const fn single(mut self) -> Self {
        self.shape = Shape::Single;
        self
    }
    const fn stream(mut self) -> Self {
        self.shape = Shape::Stream;
        self
    }
    const fn open(mut self) -> Self {
        self.public = true;
        self
    }
}

const LIST: Kind = Kind::List { stable: true };
const GROW: Kind = Kind::List { stable: false };
const GRANT_BODY: &str =
    r#"{"delegate":"carol","target":"dave","scopes":["usage_read"],"reason":"r"}"#;
const DECISION_BODY: &str = r#"{"decision":"approve","arguments_sha256":"x"}"#;

const TOOL_BODY: &str = r#"{"name":"zz","image":"ghcr.io/kubeclaw/zz@sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855","description":"d","args_json_schema":{"type":"object"},"credentials":[],"resources":{},"timeout_seconds":30,"needs_workspace":false}"#;
const CAPABILITY_BODY: &str = r#"{"name":"zz","image":"ghcr.io/kubeclaw/zz@sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855","endpoint":"http://capability-echo:8080/mcp","credentials":[],"hooks":[]}"#;
const CHANNEL_BODY: &str = r#"{"type":"zz","image":"ghcr.io/kubeclaw/kubeclaw-channel-zz@sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855","credential_mode":"brokered","verification":"none","allowed_entries":[],"features":{"streaming":false,"attachments":false,"threads":false,"reactions":false,"max_message_bytes":1024}}"#;
const SANDBOX_BODY: &str = r#"{"name":"zz","image":"ghcr.io/kubeclaw/box@sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855","description":"d","commands":{"mode":"allowlist","allow":["/bin/cat"]}}"#;
const RULE_BODY: &str = r#"{"name":"zz","matcher":{"kind":"literal","value":"hunter2"},"action":"redact","tools":["*"]}"#;
const PROFILE_BODY: &str = r#"{"description":"d","system_prompt":"Be brief.","tools":["*"]}"#;
const VOLUME_BODY: &str = r#"{"name":"zz","scope":"principal","size_mib":64}"#;
const INSTANCE_BODY: &str = r#"{"id":"zz","type":"http","config":{}}"#;

/// The authenticated routes that take no body although they are POST or PUT (an action on the path, or a PUT whose value is the path).
const BODYLESS: &[(&str, &str)] = &[
    ("DELETE", "/v1/session"),
    ("POST", "/admin/users/:username/disable"),
    ("POST", "/admin/users/:username/enable"),
    ("POST", "/admin/users/:username/approve"),
    ("POST", "/admin/users/:username/erase"),
    ("POST", "/admin/channel-instances/:id/credential"),
    ("PUT", "/admin/groups/:name/members/:username"),
    ("POST", "/admin/services/:id/approve"),
    ("POST", "/admin/services/:id/reject"),
    ("POST", "/admin/services/:id/disable"),
    ("POST", "/admin/approvals/:id/deny"),
    ("POST", "/admin/tasks/:id/cancel"),
    ("POST", "/admin/turns/:turn_id/cancel"),
    ("POST", "/admin/schedules/:id/cancel"),
    ("POST", "/admin/agent-runs/:id/cancel"),
    ("POST", "/v1/agent-runs/:id/cancel"),
    ("POST", "/v1/tool-calls/:id/cancel"),
];

/// EVERY route of the table, one line each. A route added to `route_table()` without a line here fails
/// `every_route_of_the_table_is_listed`.
fn converted() -> Vec<R> {
    let mut v = session_and_users();
    v.extend(roles_registry_services());
    v.extend(instances_runtime_views());
    v.extend(usage_conversations_volumes());
    v.extend(user_apis_and_delegated());
    v
}

fn session_and_users() -> Vec<R> {
    use Kind::*;
    use Who::*;
    vec![
        r("POST", "/v1/session", Root, Item)
            .open()
            .b(r#"{"type":"local","username":"zz","password":"zz"}"#),
        r("DELETE", "/v1/session", Root, Item),
        r("GET", "/v1/session", Root, Report).single(),
        r("POST", "/v1/password", Root, Item).b(r#"{"current_password":"zz","new_password":"zz"}"#),
        r("GET", "/v1/audit", Root, GROW).collection(),
        r("GET", "/v1/openapi.json", Root, Report).single(),
        r("GET", "/v1/api-keys", Root, LIST).collection(),
        r("POST", "/v1/api-keys", Root, Item).b(r#"{"name":"k"}"#),
        r("GET", "/v1/api-keys/:id", Root, Item),
        r("DELETE", "/v1/api-keys/:id", Root, Item),
        r("GET", "/admin/users", Root, LIST).collection(),
        r("POST", "/admin/users", Root, Item)
            .b(r#"{"username":"zz-new","password":"a-long-enough-password"}"#),
        r("GET", "/admin/users/:username", Root, Report).single(),
        r(
            "GET",
            "/admin/users/:username/effective-permissions",
            Root,
            Report,
        )
        .report(),
        r("GET", "/admin/users/:username/watchers", Root, Report).report(),
        r("POST", "/admin/authz/check", Root, Item)
            .b(r#"{"user":"alice","verb":"invoke","resource":"tool:x"}"#),
        r("POST", "/admin/users/:username/password", Root, Item)
            .b(r#"{"password":"a-long-enough-password"}"#),
        r("POST", "/admin/users/:username/disable", Root, Item),
        r("POST", "/admin/users/:username/enable", Root, Item),
        r("POST", "/admin/users/:username/approve", Root, Item),
        r("POST", "/admin/users/:username/erase", Root, Item),
        r("PUT", "/admin/users/:username/integration", Root, Item)
            .b(r#"{"integration":false}"#)
            .a(),
        r("GET", "/admin/users/:username/api-keys", Root, LIST).collection(),
        r("POST", "/admin/users/:username/api-keys", Root, Item).b(r#"{"name":"k"}"#),
        r("DELETE", "/admin/users/:username/api-keys", Root, Item).a(),
        r("GET", "/admin/users/:username/api-keys/:id", Root, Item),
        r("DELETE", "/admin/users/:username/api-keys/:id", Root, Item),
        r("GET", "/admin/registration", Root, Report).single(),
        r("PUT", "/admin/registration", Root, Item).b(
            r#"{"mode":"closed","allowed_groups":[],"allowed_email_domains":[],"pending_max":0}"#,
        ),
        r("GET", "/admin/identities", Root, LIST).collection(),
        r("POST", "/admin/identities", Root, Item)
            .b(r#"{"provider":"channel:zz","subject":"s","username":"alice"}"#),
        r("GET", "/admin/identities/:provider/:subject", Root, Item),
        r("DELETE", "/admin/identities/:provider/:subject", Root, Item),
        r("POST", "/admin/identity-relinks/clear", Root, Item).b(r#"{"channel_instance":"zz"}"#),
        r("GET", "/admin/access-grants", Root, LIST)
            .collection()
            .a(),
        r("POST", "/admin/access-grants", Root, Item)
            .b(GRANT_BODY)
            .a(),
        r("DELETE", "/admin/access-grants/:id", Root, Item).a(),
    ]
}

fn roles_registry_services() -> Vec<R> {
    use Kind::*;
    use Who::*;
    vec![
        r("GET", "/admin/roles", Root, LIST).collection(),
        r("GET", "/admin/roles/:name", Root, Item),
        r("PUT", "/admin/roles/:name", Root, Item)
            .b(r#"{"permissions":[{"verb":"read","resource":"admin:users"}]}"#),
        r("DELETE", "/admin/roles/:name", Root, Item),
        r("GET", "/admin/bindings", Root, LIST).collection(),
        r("POST", "/admin/bindings", Root, Item)
            .b(r#"{"role":"zz","subject_kind":"user","subject":"alice"}"#),
        r(
            "GET",
            "/admin/bindings/:role/:subject_kind/:subject",
            Root,
            Item,
        ),
        r(
            "DELETE",
            "/admin/bindings/:role/:subject_kind/:subject",
            Root,
            Item,
        ),
        r("GET", "/admin/groups", Root, LIST).collection(),
        r("POST", "/admin/groups", Root, Item).b(r#"{"name":"zz"}"#),
        r("GET", "/admin/groups/:name", Root, Item),
        r("DELETE", "/admin/groups/:name", Root, Item),
        r("GET", "/admin/groups/:name/members", Root, LIST).collection(),
        r("PUT", "/admin/groups/:name/members/:username", Root, Item),
        r(
            "DELETE",
            "/admin/groups/:name/members/:username",
            Root,
            Item,
        ),
        r("GET", "/admin/registry/tools", Root, LIST).collection(),
        r("PUT", "/admin/registry/tools/:name", Root, Item).b(TOOL_BODY),
        r("GET", "/admin/registry/tools/:name", Root, Item),
        r("DELETE", "/admin/registry/tools/:name", Root, Item),
        r("GET", "/admin/registry/capabilities", Root, LIST).collection(),
        r("PUT", "/admin/registry/capabilities/:name", Root, Item).b(CAPABILITY_BODY),
        r("GET", "/admin/registry/capabilities/:name", Root, Item),
        r("DELETE", "/admin/registry/capabilities/:name", Root, Item),
        r(
            "GET",
            "/admin/registry/capabilities/:name/tools",
            Root,
            Report,
        )
        .report(),
        r(
            "POST",
            "/admin/registry/capabilities/:name/service-token",
            Root,
            Item,
        )
        .b(r#"{"ttl_secs":60}"#),
        r(
            "POST",
            "/admin/registry/capabilities/:name/service-token/rotate",
            Root,
            Item,
        )
        .b(r#"{"ttl_secs":60}"#),
        r("GET", "/admin/registry/channels", Root, LIST).collection(),
        r("PUT", "/admin/registry/channels/:name", Root, Item).b(CHANNEL_BODY),
        r("GET", "/admin/registry/channels/:name", Root, Item),
        r("DELETE", "/admin/registry/channels/:name", Root, Item),
        r("GET", "/admin/sandboxes", Root, LIST).collection(),
        r("PUT", "/admin/sandboxes/:name", Root, Item).b(SANDBOX_BODY),
        r("GET", "/admin/sandboxes/:name", Root, Item),
        r("DELETE", "/admin/sandboxes/:name", Root, Item),
        r("GET", "/admin/tool-output-rules", Root, LIST).collection(),
        r("PUT", "/admin/tool-output-rules/:name", Root, Item).b(RULE_BODY),
        r("GET", "/admin/tool-output-rules/:name", Root, Item),
        r("DELETE", "/admin/tool-output-rules/:name", Root, Item),
        r("GET", "/admin/secrets", Root, LIST).collection(),
        r("POST", "/admin/secrets", Root, Item)
            .b(r#"{"name":"zz","external_ref":"vault:kv/zz#value"}"#),
        r("GET", "/admin/secrets/:name", Root, Item),
        r("PUT", "/admin/secrets/:name", Root, Item).b(r#"{"value":"v"}"#),
        r("DELETE", "/admin/secrets/:name", Root, Item),
        r("GET", "/admin/services", Root, LIST).collection(),
        r("POST", "/admin/services", Root, Item)
            .b(r#"{"name":"zz","url":"https://example.com","auth":"bearer","secret":"s"}"#),
        r("GET", "/admin/services/:id", Root, Item),
        r("DELETE", "/admin/services/:id", Root, Item),
        r("POST", "/admin/services/:id/approve", Root, Item),
        r("POST", "/admin/services/:id/reject", Root, Item),
        r("POST", "/admin/services/:id/disable", Root, Item),
    ]
}

fn instances_runtime_views() -> Vec<R> {
    use Kind::*;
    use Who::*;
    vec![
        r("GET", "/admin/channel-instances", Root, LIST).collection(),
        r("PUT", "/admin/channel-instances/:id", Root, Item).b(INSTANCE_BODY),
        r("GET", "/admin/channel-instances/:id", Root, Item),
        r("DELETE", "/admin/channel-instances/:id", Root, Item),
        r(
            "POST",
            "/admin/channel-instances/:id/credential",
            Root,
            Item,
        ),
        r("POST", "/admin/channel-tokens", Root, Item)
            .b(r#"{"channel_type":"zz","workload":"zz","principal":"p"}"#),
        r("GET", "/admin/schedules", Root, LIST)
            .q("include_cancelled=true")
            .collection(),
        r("GET", "/admin/schedules/:id", Root, Item),
        r("POST", "/admin/schedules/:id/cancel", Root, Item),
        r("GET", "/admin/tasks", Root, LIST).collection(),
        r("GET", "/admin/tasks/:id", Root, Item),
        r("GET", "/admin/tasks/:id/tree", Root, Item),
        r("POST", "/admin/tasks/:id/cancel", Root, Item),
        r("GET", "/admin/turns", Root, LIST).collection(),
        r("GET", "/admin/turns/:turn_id", Root, Item),
        r("POST", "/admin/turns/:turn_id/cancel", Root, Item),
        r("GET", "/admin/agent-profiles", Root, LIST).collection(),
        r("PUT", "/admin/agent-profiles/:name", Root, Item).b(PROFILE_BODY),
        r("GET", "/admin/agent-profiles/:name", Root, Item),
        r("DELETE", "/admin/agent-profiles/:name", Root, Item),
        r("GET", "/admin/agent-runs", Root, LIST).collection(),
        r("GET", "/admin/agent-runs/:id", Root, Item),
        r("POST", "/admin/agent-runs/:id/cancel", Root, Item),
        r("GET", "/admin/approvals", Root, LIST).collection(),
        r("GET", "/admin/approvals/:id", Root, Item),
        r("POST", "/admin/approvals/:id/deny", Root, Item),
        r("GET", "/admin/audit/authz", Root, GROW)
            .q("resource=admin:roles")
            .collection(),
        r("GET", "/admin/audit/authz/export", Root, Stream).stream(),
        r("GET", "/admin/egress-events", Root, LIST).collection(),
    ]
}

fn usage_conversations_volumes() -> Vec<R> {
    use Kind::*;
    use Who::*;
    vec![
        r("GET", "/admin/usage", Root, Report).report(),
        r("GET", "/admin/usage/calls", Root, LIST).collection(),
        r("GET", "/admin/usage/budgets", Root, LIST).collection(),
        r("PUT", "/admin/usage/budgets", Root, Item)
            .b(r#"{"subject":{"user":"alice"},"metric":"tokens","period":"day","limit":100}"#),
        r("GET", "/admin/usage/budgets/:subject_kind/:subject/:metric/:period", Root, Item),
        r("DELETE", "/admin/usage/budgets/:subject_kind/:subject/:metric/:period", Root, Item),
        r("GET", "/admin/quota", Root, LIST).collection(),
        r("PUT", "/admin/quota", Root, Item)
            .b(r#"{"subject":{"user":"alice"},"kind":"llm_call","capacity":10.0,"refill_per_second":1.0}"#),
        r("GET", "/admin/quota/:subject_kind/:subject/:kind", Root, Item),
        r("DELETE", "/admin/quota/:subject_kind/:subject/:kind", Root, Item),
        r("GET", "/admin/conversations", Root, LIST).collection(),
        r("GET", "/admin/conversations/:id", Root, Item),
        r("DELETE", "/admin/conversations/:id", Root, Item),
        r("PUT", "/admin/conversations/:id/owner", Root, Item).b(r#"{"username":"alice"}"#),
        r("PUT", "/admin/conversations/:id/hold", Root, Item).b(r#"{"hold":true}"#),
        r("GET", "/admin/retention/conversations/preview", Root, Report).report(),
        r("GET", "/admin/volumes", Root, LIST).collection(),
        r("GET", "/admin/exports", Root, LIST).collection(),
        r("GET", "/admin/exports/:id", Root, Item),
        r("DELETE", "/admin/exports/:id", Root, Item),
        r("GET", "/admin/exports/:id/content", Root, Stream).stream(),
        r("GET", "/admin/volume-orphans", Root, Report).report(),
        r("POST", "/admin/volume-orphans/release", Root, Item).b(r#"{"expected_orphans":0}"#),
        r("GET", "/admin/volumes/:name", Root, Item),
        r("PUT", "/admin/volumes/:name", Root, Item).b(VOLUME_BODY),
        r("DELETE", "/admin/volumes/:name", Root, Item),
        r("GET", "/admin/volumes/:name/instances", Root, LIST).collection(),
        r("DELETE", "/admin/volumes/:name/instances", Root, Item),
        r("DELETE", "/admin/volumes/:name/instances/:id", Root, Item),
    ]
}

fn user_apis_and_delegated() -> Vec<R> {
    use Kind::*;
    use Who::*;
    vec![
        r("GET", "/v1/access-grants", Alice, LIST).collection().a(),
        r("GET", "/v1/usage", Alice, Report).report().a(),
        r("GET", "/v1/approvals", Alice, LIST).collection(),
        r("GET", "/v1/approvals/:id", Alice, Item),
        r("POST", "/v1/approvals/:id/decision", Alice, Item).b(DECISION_BODY),
        r("GET", "/v1/approval-events", Alice, Stream).stream(),
        r("GET", "/v1/notice-grants", Alice, LIST).collection(),
        r("GET", "/v1/exports", Alice, LIST).collection(),
        r("GET", "/v1/exports/:id", Alice, Item),
        r("GET", "/v1/exports/:id/content", Alice, Stream).stream(),
        r("DELETE", "/v1/notice-grants", Alice, Item),
        r("DELETE", "/v1/notice-grants/:capability", Alice, Item),
        r("GET", "/v1/activity/turns", Alice, LIST).collection(),
        r("GET", "/v1/activity/turns/:turn_id", Alice, Item),
        r("GET", "/v1/activity/events", Alice, Stream).stream(),
        r("POST", "/v1/agent-runs", Alice, Item).b(r#"{"profile":"zz","task":"t"}"#),
        r("GET", "/v1/agent-runs", Alice, LIST).collection(),
        r("GET", "/v1/agent-runs/:id", Alice, Item),
        r("GET", "/v1/agent-runs/:id/approval", Alice, Item),
        r("GET", "/v1/agent-runs/:id/events", Alice, Stream).stream(),
        r("POST", "/v1/agent-runs/:id/cancel", Alice, Item),
        r("DELETE", "/v1/agent-runs/:id", Alice, Item),
        r("GET", "/v1/tools", Alice, LIST).collection(),
        r("GET", "/v1/agent-profiles", Alice, LIST).collection(),
        r("POST", "/v1/tool-calls", Alice, Item).b(r#"{"tool":"zz","arguments":{}}"#),
        r("GET", "/v1/tool-calls", Alice, LIST).collection(),
        r("GET", "/v1/tool-calls/:id", Alice, Item),
        r("GET", "/v1/tool-calls/:id/approval", Alice, Item),
        r("GET", "/v1/tool-calls/:id/events", Alice, Stream).stream(),
        r("POST", "/v1/tool-calls/:id/cancel", Alice, Item),
        r("DELETE", "/v1/tool-calls/:id", Alice, Item),
        r("GET", "/v1/delegated/users", Bob, LIST).collection().a(),
        r("GET", "/v1/delegated/usage", Bob, Report)
            .report()
            .q("user=alice")
            .a(),
        r("GET", "/v1/delegated/approvals", Bob, LIST)
            .collection()
            .a(),
        r("GET", "/v1/delegated/approvals/:id", Bob, Item).a(),
        r("POST", "/v1/delegated/approvals/:id/decision", Bob, Item)
            .b(DECISION_BODY)
            .a(),
        r("GET", "/v1/delegated/approval-events", Bob, Stream)
            .stream()
            .a(),
        r("GET", "/v1/delegated/activity/turns", Bob, LIST)
            .collection()
            .a(),
        r("GET", "/v1/delegated/activity/events", Bob, Stream)
            .stream()
            .a(),
        r("GET", "/v1/delegated/runs", Bob, LIST).collection().a(),
        r("GET", "/v1/delegated/runs/:id", Bob, Item).a(),
        r("GET", "/v1/delegated/audit", Bob, GROW).collection().a(),
    ]
}

/// The routes of cycle A: the ones the paging, timestamp and shape checks run on.
fn cycle_a() -> Vec<R> {
    converted().into_iter().filter(|r| r.cycle_a).collect()
}

struct World {
    aw: AW,
    root: String,
    base: String,
    /// How many instants the timestamp check has seen across every response.
    instants: std::sync::atomic::AtomicUsize,
}

async fn add(aw: &AW, name: &str) -> String {
    let p = insert_user(&aw.w.pool, name).await;
    seed_password(&aw.w.pool, p).await;
    http_login(aw.w.addr, name, PASSWORD).await
}

/// alice, bob (the delegate), carol and dave, five active grants (three onto alice; bob onto alice, carol and dave with every scope), one
/// approval and one run per owner, and one live activity entry per owner.
async fn world() -> (World, Vec<kubeclaw_coordinator::activity::ActivityTurn>) {
    let aw = activity_world::world_with(None, vec![], |s| {
        s.with_agent_run_api_enabled(true)
            .with_agent_run_api(discovery_stub::weak())
            .with_exports(Some(seed::exports_service()))
    })
    .await;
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
    (
        World {
            aw,
            root,
            base,
            instants: Default::default(),
        },
        turns,
    )
}

impl World {
    fn token(&self, who: Who) -> &str {
        match who {
            Who::Root => &self.root,
            Who::Alice => &self.aw.w.token,
            Who::Bob => &self.aw.bob_token,
        }
    }

    /// The concrete path of a template: `:id` and `:turn_id` become `id`, the other parameters a value the route accepts.
    fn path(template: &str, id: &str) -> String {
        template
            .replace(":id", id)
            .replace(":turn_id", id)
            .replace(":username", "alice")
            .replace(":subject_kind", "user")
            .replace(":subject", "alice")
            .replace(":provider", "channel:zz")
            .replace(":role", "zz")
            .replace(":metric", "tokens")
            .replace(":period", "day")
            .replace(":kind", "llm_call")
            .replace(":name", "zz")
            .replace(":capability", "zz")
    }

    /// The credential of the route's caller; `None` for a public route.
    fn token_of(&self, route: &R) -> Option<&str> {
        (!route.public).then(|| self.token(route.who))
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
        let retry_after = resp.headers().get("retry-after").cloned();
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
            check_error(&v, status, retry_after.is_some(), &ctx);
        }
        let instants = check_timestamps(&v, &ctx);
        self.instants
            .fetch_add(instants, std::sync::atomic::Ordering::Relaxed);
        check_object_keys(&v, &ctx);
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
            self.token_of(route),
        )
        .await
    }
}

/// An error body: a registered snake_case `code` of its one status (never the generic `bad_request`), a non-empty `message`, and
/// `Retry-After` on every `429` and `503` that can be retried.
fn check_error(v: &Value, status: u16, has_retry_after: bool, ctx: &str) {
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
        codes::agrees(status, code),
        "code {code:?} is not registered with status {status}: {ctx}"
    );
    if matches!(status, 429 | 503) {
        assert_eq!(
            has_retry_after,
            !codes::NOT_RETRYABLE.contains(&code),
            "Retry-After of {code}: {ctx}"
        );
    }
    assert!(
        v["message"].as_str().is_some_and(|m| !m.is_empty()),
        "no message: {ctx}"
    );
}

/// The keys whose value is a document of the caller's, the model's or the operator's own (tool arguments and results, task text,
/// manifests, stored configuration): convention 9 never touches what is inside them, so the timestamp walk does not enter them.
const OPEN_VALUES: &[&str] = &[
    "arguments",
    "result",
    "result_content",
    "result_preview",
    "task",
    "task_text",
    "payload",
    "config",
    "args_json_schema",
    "description",
    "descriptions",
    "hook_config",
    "pins",
    "resources",
    "profile_snapshot",
    "effective_tools",
    "attachments",
    "reasons",
    "source",
    "rationale",
    "dump",
    "tools",
    "exec",
    "commands",
    "manifest",
];

fn looks_like_instant(s: &str) -> bool {
    s.len() >= 19
        && s.as_bytes()[4] == b'-'
        && s.as_bytes()[10] == b'T'
        && s[..4].bytes().all(|b| b.is_ascii_digit())
}

/// Every string of the body that looks like an instant is `YYYY-MM-DDTHH:MM:SS.mmmZ` (open values are not entered). Returns the number
/// of instants seen, so a test can insist that a route had some.
fn check_timestamps(v: &Value, ctx: &str) -> usize {
    match v {
        Value::String(s) if looks_like_instant(s) => {
            assert!(
                is_canonical_timestamp(s),
                "timestamp {s:?} is not RFC 3339 UTC with milliseconds: {ctx}"
            );
            1
        }
        Value::Array(a) => a.iter().map(|x| check_timestamps(x, ctx)).sum(),
        Value::Object(m) => m
            .iter()
            .filter(|(k, _)| !OPEN_VALUES.contains(&k.as_str()))
            .map(|(_, x)| check_timestamps(x, ctx))
            .sum(),
        _ => 0,
    }
}

/// The keys that hold a user reference (convention 8): `null` or exactly `{id, username, integration}`.
const USER_REF_KEYS: &[&str] = &[
    "user",
    "decided_by",
    "granted_by",
    "delegate",
    "target",
    "created_by",
    "revoked_by",
    "cancelled_by",
    "updated_by",
];

/// Keys that never appear in a response object: the old spellings of a user (`user_id`, `principal`, `owner` as a string) and the old
/// lifecycle key `state`.
const REMOVED_KEYS: &[&str] = &["user_id", "principal", "owner", "state", "actor"];

/// `*_by` keys that hold a plain string on purpose (every other `*_by` is a user reference or `null`, never a string).
const STRING_BY_KEYS: &[(&str, &str)] = &[
    (
        "started_by",
        "the origin of a run (`model`, `capability` or `api`), an enumeration and not a user",
    ),
    (
        "rewritten_by",
        "the validated name of the capability whose hook rewrote the arguments of a call, not a user",
    ),
    (
        "group_by",
        "the dimension of a usage report (`user`, `channel_instance`, ...), a name and not a user",
    ),
];

/// What the operator's views withhold of a direct tool call (the arguments and the output, review fix D3-1) and what they add.
fn operator_tool_call_keys(
    keys: &std::collections::BTreeSet<String>,
) -> std::collections::BTreeSet<String> {
    let mut k: std::collections::BTreeSet<String> = keys
        .iter()
        .filter(|k| {
            ![
                "task",
                "result_preview",
                "result",
                "attachments",
                "progress",
                "progress_at",
            ]
            .contains(&k.as_str())
        })
        .cloned()
        .collect();
    for key in ["tool", "bound_task", "subject"] {
        k.insert(key.to_string());
    }
    k
}

/// Routes whose own resource is a user: an object with `id` and `username` there is the user itself (`status`, `created_at`, ...), not a
/// reference. Everything else holding both keys must be exactly `{id, username, integration}`.
const USER_RESOURCE_ROUTES: &[&str] = &["/admin/users", "/v1/session"];

/// Where a user-reference key legitimately holds something else, with the reason. A parent key and the key under it.
const NOT_A_REFERENCE: &[(&str, &str, &str)] = &[(
    "subject",
    "user",
    "a quota or budget `subject` selector `{user: <username>}` is the same document the PUT takes, a name and not a reference",
)];

/// Every object of `v` follows convention 8: a user-reference key is `null` or `{id, username, integration}`, and no object carries a
/// removed key. Open values (documents of the caller's, the model's or the operator's own) are not entered.
fn check_object_keys(v: &Value, ctx: &str) {
    // `GET /v1/openapi.json` DESCRIBES objects (its keys are property names such as `delegate`), it is not one; its schemas are checked
    // against the same conventions by the traffic validation of every other route.
    if ctx.contains("/v1/openapi.json") {
        return;
    }
    walk_object_keys(v, "", ctx);
}

fn walk_object_keys(v: &Value, parent: &str, ctx: &str) {
    match v {
        Value::Array(a) => a.iter().for_each(|x| walk_object_keys(x, parent, ctx)),
        Value::Object(m) => {
            if m.contains_key("id") && m.contains_key("username") && !is_user_resource_route(ctx) {
                let mut keys: Vec<&str> = m.keys().map(String::as_str).collect();
                keys.sort_unstable();
                assert_eq!(
                    keys,
                    ["id", "integration", "username"],
                    "an object with `id` and `username` is a user reference, exactly {{id, username, integration}}: {ctx}"
                );
            }
            for (k, x) in m {
                if OPEN_VALUES.contains(&k.as_str()) {
                    continue;
                }
                assert!(
                    !REMOVED_KEYS.contains(&k.as_str()),
                    "a `{k}` key is gone from the API (convention 8): {ctx}"
                );
                assert!(
                    !(k.ends_with("_by")
                        && x.is_string()
                        && !STRING_BY_KEYS.iter().any(|(s, _)| s == k)),
                    "`{k}` is a string: a `*_by` key is a user reference or null (convention 8): {ctx}"
                );
                assert!(
                    !(k.ends_with("_at") && (x.is_i64() || x.is_u64() || x.is_f64())),
                    "`{k}` is a number: an instant is an RFC 3339 string (convention 9): {ctx}"
                );
                let excused = NOT_A_REFERENCE
                    .iter()
                    .any(|(p, key, _)| *p == parent && *key == k);
                if USER_REF_KEYS.contains(&k.as_str()) && !excused {
                    match x {
                        Value::Null => {}
                        Value::Object(o) => {
                            let mut keys: Vec<&str> = o.keys().map(String::as_str).collect();
                            keys.sort_unstable();
                            assert_eq!(
                                keys,
                                ["id", "integration", "username"],
                                "`{k}` is not a user reference: {ctx}"
                            );
                            assert!(
                                o["id"].is_string() && o["integration"].is_boolean(),
                                "`{k}`: {ctx}"
                            );
                            assert!(
                                o["username"].is_string() || o["username"].is_null(),
                                "`{k}`: {ctx}"
                            );
                            // The unresolved form is the id with a null username and `integration: false`.
                            if o["username"].is_null() {
                                assert_eq!(o["integration"], false, "`{k}`: {ctx}");
                            }
                        }
                        other => panic!("`{k}` is {other}, not a user reference or null: {ctx}"),
                    }
                }
                walk_object_keys(x, k, ctx);
            }
        }
        _ => {}
    }
}

/// Both shape checks, for a body of the converted routes.
fn is_user_resource_route(ctx: &str) -> bool {
    // ctx is "METHOD url -> status: body" (or a bare label such as a stream path).
    let url = ctx.split_whitespace().nth(1).unwrap_or(ctx);
    let path = url.split("://").last().unwrap_or(url);
    let path = path.find('/').map_or("", |i| &path[i..]);
    USER_RESOURCE_ROUTES.iter().any(|p| path.starts_with(p))
}

fn check_shapes(v: &Value, ctx: &str) {
    check_timestamps(v, ctx);
    check_object_keys(v, ctx);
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

/// The documented answer to a malformed path parameter, per route: a typed parameter that does not parse. `None`: every value is a
/// valid parameter of that route (a string).
fn malformed(route: &R) -> Option<(u16, &'static str, Option<&'static str>)> {
    let p = route.path;
    if p.contains(":turn_id") {
        return p
            .starts_with("/admin/turns")
            .then_some((400, "invalid_turn_id", Some("turn_id")));
    }
    if !p.contains(":id") || p.starts_with("/admin/channel-instances") {
        return None;
    }
    // The owner's own approvals and the delegated routes answer `404` for any id that is not theirs, a malformed one included: the
    // shape of an id tells nothing. Every other route names the input at fault.
    // The runs and tool-calls APIs hide other users' objects behind the same 404, so they belong to that class too.
    if [
        "/v1/approvals",
        "/v1/delegated/",
        "/v1/agent-runs",
        "/v1/tool-calls",
    ]
    .iter()
    .any(|prefix| p.starts_with(prefix))
    {
        return Some((404, "not_found", None));
    }
    Some((400, "invalid_id", Some("id")))
}

#[test]
fn every_route_of_the_table_is_listed() {
    let table = route_table();
    let listed = converted();
    for t in &table {
        assert!(
            listed
                .iter()
                .any(|c| c.method == t.method.as_str() && c.path == t.path),
            "{} {} is a route of the table but is not in converted()",
            t.method,
            t.path
        );
    }
    for c in &listed {
        assert!(
            table
                .iter()
                .any(|t| t.method.as_str() == c.method && t.path == c.path),
            "{} {} is not in the route table",
            c.method,
            c.path
        );
    }
    assert_eq!(listed.len(), table.len(), "a route is listed twice");
    // Every POST or PUT has a body in the list, unless it is one of the few that take none.
    for c in listed.iter().filter(|r| matches!(r.method, "POST" | "PUT")) {
        let bodiless = BODYLESS.contains(&(c.method, c.path));
        assert_eq!(
            c.body.is_none(),
            bodiless,
            "{} {}: body in converted() and BODYLESS disagree",
            c.method,
            c.path
        );
    }
    assert!(is_canonical_timestamp("2026-12-06T09:30:00.123Z"));
    assert!(!is_canonical_timestamp("2026-12-06T09:30:00Z"));
    assert!(!is_canonical_timestamp("2026-12-06T09:30:00.123456+00:00"));
}

/// Convention 2: no keyword sits in a path-parameter position. Under one prefix (parameters normalised), a position holds either
/// static segments or one parameter, never both, so a literal can never shadow an id or a name.
#[test]
fn no_static_path_segment_has_a_sibling_parameter_segment() {
    use std::collections::{BTreeMap, BTreeSet};
    // prefix -> (static names seen, parameter names seen) at the next position
    let mut at: BTreeMap<String, (BTreeSet<String>, BTreeSet<String>)> = BTreeMap::new();
    for t in route_table() {
        let mut prefix = String::new();
        for seg in t.path.split('/').skip(1) {
            let e = at.entry(prefix.clone()).or_default();
            match seg.strip_prefix(':') {
                Some(name) => e.1.insert(name.to_string()),
                None => e.0.insert(seg.to_string()),
            };
            prefix.push('/');
            prefix.push_str(if seg.starts_with(':') { ":" } else { seg });
        }
    }
    let mut bad = Vec::new();
    for (prefix, (statics, params)) in &at {
        if !statics.is_empty() && !params.is_empty() {
            bad.push(format!(
                "{prefix}/: static {statics:?} beside parameter {params:?}"
            ));
        }
        assert!(
            params.len() <= 1,
            "{prefix}/: two parameter names {params:?} at one position"
        );
    }
    assert!(bad.is_empty(), "keywords in parameter positions: {bad:#?}");
}

#[tokio::test]
async fn an_unknown_query_parameter_is_400_unknown_parameter_on_every_route() {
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
            "{} {}: {v}",
            route.method,
            route.path
        );
    }
    // The twin of a cycle-A route: the same request without the unknown parameter is not a 400.
    for route in cycle_a() {
        let (status, _) = w.valid(&route, SOME_ID, route.query).await;
        assert_ne!(status, 400, "{} {}", route.method, route.path);
    }
}

/// Dotted path of key segments (`permissions[0].resource`), as the error's `field` spells it.
fn dotted(segs: &[String]) -> String {
    let mut out = String::new();
    for s in segs {
        if !s.starts_with('[') && !out.is_empty() {
            out.push('.');
        }
        out.push_str(s);
    }
    out
}

/// `a.b.0.c` and `a.b[0].c` are one path: the schema routes spell an array index the first way, the serde routes the second.
fn normal(field: &str) -> String {
    field.replace('[', ".").replace(']', "")
}

/// The path of every object of `v` (the root is `[]`), each as its key segments; arrays contribute `[i]` segments.
fn object_paths(v: &Value, at: &mut Vec<String>, out: &mut Vec<Vec<String>>) {
    match v {
        Value::Object(m) => {
            out.push(at.clone());
            for (k, x) in m {
                at.push(k.clone());
                object_paths(x, at, out);
                at.pop();
            }
        }
        Value::Array(a) => {
            for (i, x) in a.iter().enumerate() {
                at.push(format!("[{i}]"));
                object_paths(x, at, out);
                at.pop();
            }
        }
        _ => {}
    }
}

/// The path of every scalar of `v`.
fn leaf_paths(v: &Value, at: &mut Vec<String>, out: &mut Vec<Vec<String>>) {
    match v {
        Value::Object(m) => {
            for (k, x) in m {
                at.push(k.clone());
                leaf_paths(x, at, out);
                at.pop();
            }
        }
        Value::Array(a) => {
            for (i, x) in a.iter().enumerate() {
                at.push(format!("[{i}]"));
                leaf_paths(x, at, out);
                at.pop();
            }
        }
        _ => out.push(at.clone()),
    }
}

fn at_mut<'a>(v: &'a mut Value, segs: &[String]) -> &'a mut Value {
    let mut cur = v;
    for s in segs {
        cur = match s.strip_prefix('[') {
            Some(i) => &mut cur[i.trim_end_matches(']').parse::<usize>().unwrap()],
            None => &mut cur[s.as_str()],
        };
    }
    cur
}

/// Whether the object at `segs` is (or is inside) a documented open value (`kubeclaw_coordinator::admin::OPEN_BODY_FIELDS`).
fn is_open(segs: &[String]) -> bool {
    segs.iter()
        .any(|s| kubeclaw_coordinator::admin::OPEN_BODY_FIELDS.contains(&s.as_str()))
}

#[tokio::test]
async fn an_unknown_body_field_is_400_unknown_field_at_every_object_level_of_every_body_route() {
    let (w, _turns) = world().await;
    let (mut seen, mut levels) = (0, 0);
    for route in converted().iter().filter(|r| r.body.is_some()) {
        let sample = World::body_of(route).unwrap();
        let mut paths = Vec::new();
        object_paths(&sample, &mut Vec::new(), &mut paths);
        let path = World::path(route.path, SOME_ID);
        for at in paths.iter().filter(|p| !is_open(p)) {
            let mut body = sample.clone();
            at_mut(&mut body, at)["zzz"] = json!(1);
            let (status, v) = w
                .send(route, &path, route.query, Some(body), w.token_of(route))
                .await;
            let mut want = at.clone();
            want.push("zzz".into());
            assert_eq!(
                (status, v["code"].as_str(), v["field"].as_str().map(normal)),
                (400, Some("unknown_field"), Some(normal(&dotted(&want)))),
                "{} {} at `{}`: {v}",
                route.method,
                route.path,
                dotted(at)
            );
            levels += 1;
        }
        // A body that is not JSON, and a body without the JSON content type, have their own codes.
        for (content_type, text, want) in [
            ("application/json", "{nope", "invalid_json"),
            ("text/plain", "{}", "invalid_content_type"),
        ] {
            let mut req = w.aw.w.http.request(
                reqwest::Method::from_bytes(route.method.as_bytes()).unwrap(),
                format!("{}{path}", w.base),
            );
            if let Some(t) = w.token_of(route) {
                req = req.bearer_auth(t);
            }
            let resp = req
                .header("content-type", content_type)
                .body(text)
                .send()
                .await
                .unwrap();
            let status = resp.status().as_u16();
            let v: Value = resp.json().await.unwrap();
            check_error(
                &v,
                status,
                false,
                &format!("{} {}", route.method, route.path),
            );
            assert_eq!(
                code_of(&v).0,
                want,
                "{} {} ({content_type})",
                route.method,
                route.path
            );
        }
        seen += 1;
    }
    assert_eq!(
        seen,
        converted().iter().filter(|r| r.body.is_some()).count()
    );
    assert!(
        seen >= 30 && levels >= 40,
        "exercised: {seen} routes, {levels} levels"
    );
}

const MARK: &str = "zqmarker9x";

/// Fails when an error body names a request value in its `message` (or anywhere, for values), or is not small.
fn assert_no_echo(leaks: &mut Vec<String>, v: &Value, status: u16, whole_body: bool, ctx: &str) {
    if status < 400 {
        return;
    }
    let text = v.to_string();
    let searched = if whole_body {
        text.clone()
    } else {
        v["message"].as_str().unwrap_or_default().to_string()
    };
    if searched.contains(MARK) {
        leaks.push(format!(
            "echoes a request value: {ctx} -> {status} {}",
            &text[..text.len().min(300)]
        ));
    }
    if text.len() >= 2048 {
        leaks.push(format!("an error body of {} bytes: {ctx}", text.len()));
    }
}

/// No request VALUE is ever in an error: every scalar of every body is replaced by a marker (and by a 100 KB string starting with it);
/// every object level gets an unknown key that is the marker and one that is 100 KB long; a path parameter, a query value is the marker.
/// The `message` (the whole body, for a value) must not contain the marker, and the body stays small.
#[tokio::test]
async fn no_request_value_or_key_is_echoed_in_a_message_and_error_bodies_stay_small() {
    let (w, _turns) = world().await;
    let big = format!("{MARK}{}", "a".repeat(100_000));
    let big_key = "k".repeat(100_000);
    let (mut requests, mut leaks) = (0, Vec::new());
    for route in converted().iter().filter(|r| !r.public) {
        let ctx = format!("{} {}", route.method, route.path);
        // A request that succeeds must not end the sessions the rest of the loop uses (a password set on alice would): dave stands in.
        let path = World::path(route.path, SOME_ID).replace("/alice", "/dave");
        if let Some(sample) = World::body_of(route) {
            let mut leaves = Vec::new();
            leaf_paths(&sample, &mut Vec::new(), &mut leaves);
            for at in &leaves {
                for value in [MARK, big.as_str()] {
                    let mut body = sample.clone();
                    *at_mut(&mut body, at) = json!(value);
                    let (status, v) = w
                        .send(route, &path, route.query, Some(body), w.token_of(route))
                        .await;
                    assert_no_echo(
                        &mut leaks,
                        &v,
                        status,
                        true,
                        &format!("{ctx} value at `{}`", dotted(at)),
                    );
                    requests += 1;
                }
            }
            let mut objects = Vec::new();
            object_paths(&sample, &mut Vec::new(), &mut objects);
            for at in objects.iter().filter(|p| !is_open(p)) {
                for key in [MARK, big_key.as_str()] {
                    let mut body = sample.clone();
                    at_mut(&mut body, at)[key] = json!(1);
                    let (status, v) = w
                        .send(route, &path, route.query, Some(body), w.token_of(route))
                        .await;
                    assert_no_echo(
                        &mut leaks,
                        &v,
                        status,
                        false,
                        &format!("{ctx} key at `{}`", dotted(at)),
                    );
                    if key.len() > 1000 {
                        assert!(
                            status == 400
                                && v["field"]
                                    .as_str()
                                    .is_some_and(|f| f.ends_with("(invalid name)")),
                            "{ctx}: a 100 KB key is named by a fixed placeholder: {v}"
                        );
                    }
                    requests += 1;
                }
            }
        }
        // A path parameter that is a name (every one that is not an id) is the marker.
        let marked = route
            .path
            .replace(":id", SOME_ID)
            .replace(":turn_id", SOME_ID)
            .split('/')
            .map(|seg| if seg.starts_with(':') { MARK } else { seg })
            .collect::<Vec<_>>()
            .join("/");
        if marked
            != route
                .path
                .replace(":id", SOME_ID)
                .replace(":turn_id", SOME_ID)
            || route.path.contains(':')
        {
            let (status, v) = w
                .send(
                    route,
                    &marked,
                    route.query,
                    World::body_of(route),
                    w.token_of(route),
                )
                .await;
            assert_no_echo(&mut leaks, &v, status, true, &format!("{ctx} path"));
        }
        // A query value is the marker, for every parameter name a route of the surface takes.
        for param in [
            "limit",
            "cursor",
            "status",
            "state",
            "user",
            "since",
            "until",
            "from_date",
            "to_date",
            "wait",
            "channel_instance",
            "group_by",
            "source",
            "kind",
            "days",
            "after_id",
            "verdict",
            "profile",
        ] {
            let query = if route.query.is_empty() {
                format!("{param}={MARK}")
            } else {
                format!("{}&{param}={MARK}", route.query)
            };
            let (status, v) = w
                .send(
                    route,
                    &path,
                    &query,
                    World::body_of(route),
                    w.token_of(route),
                )
                .await;
            assert_no_echo(&mut leaks, &v, status, true, &format!("{ctx} ?{param}"));
            requests += 1;
        }
    }
    leaks.sort();
    leaks.dedup();
    assert!(
        leaks.is_empty(),
        "{} leaks:\n{}",
        leaks.len(),
        leaks.join("\n")
    );
    assert!(requests > 1500, "{requests} requests");
}

/// The routes that take no body refuse one: `400 unexpected_body`, whatever it holds (and the empty twin is not that error).
#[tokio::test]
async fn a_bodiless_route_refuses_a_non_empty_body() {
    let (w, _turns) = world().await;
    let mut seen = 0;
    for route in converted()
        .iter()
        .filter(|r| BODYLESS.contains(&(r.method, r.path)))
    {
        let path = World::path(route.path, SOME_ID);
        for (content_type, body) in [("application/json", "{}"), ("text/plain", "x")] {
            let mut req = w.aw.w.http.request(
                reqwest::Method::from_bytes(route.method.as_bytes()).unwrap(),
                format!("{}{path}", w.base),
            );
            req = req
                .bearer_auth(w.token(route.who))
                .header("content-type", content_type)
                .body(body);
            let resp = req.send().await.unwrap();
            let status = resp.status().as_u16();
            let v: Value = resp.json().await.unwrap();
            check_error(&v, status, false, route.path);
            assert_eq!(
                (status, code_of(&v).0),
                (400, "unexpected_body"),
                "{} {} ({content_type}): {v}",
                route.method,
                route.path
            );
        }
        // The empty twin is not that error (only on the routes of an id nobody has: the others would disable, erase or log out the callers).
        if route.path.contains(":id") {
            let (_, v) = w.valid(route, SOME_ID, route.query).await;
            assert_ne!(
                code_of(&v).0,
                "unexpected_body",
                "{} {}",
                route.method,
                route.path
            );
        }
        seen += 1;
    }
    assert_eq!(seen, BODYLESS.len());
    assert_eq!(seen, 17);
}

#[tokio::test]
async fn a_malformed_path_parameter_answers_its_exact_envelope_per_route() {
    let (w, _turns) = world().await;
    let (mut seen, mut v1) = (0, 0);
    for route in converted() {
        let Some(want) = malformed(&route) else {
            continue;
        };
        let (status, v) = w.valid(&route, "not-a-uuid", route.query).await;
        assert_eq!(
            (status, code_of(&v)),
            (want.0, (want.1, want.2)),
            "{} {}: {v}",
            route.method,
            route.path
        );
        seen += 1;
        if route.path.starts_with("/v1/") {
            v1 += 1;
        }
    }
    assert!(seen >= 25, "the id routes were exercised: {seen}");
    // The written rule: every `/v1/*/:id` route (the callers' own objects, which hide other users' behind 404) answers a malformed id as
    // the same `404 not_found` as a missing one.
    assert!(v1 >= 10, "the /v1 id routes were exercised: {v1}");
    // Repeating a delete is 204; an id that never existed is 404.
    let route = converted()
        .into_iter()
        .find(|r| r.method == "DELETE" && r.path == "/admin/access-grants/:id")
        .unwrap();
    let (status, v) = w.valid(&route, SOME_ID, "").await;
    assert_eq!((status, code_of(&v)), (404, ("not_found", Some("id"))));
}

#[tokio::test]
async fn authentication_comes_before_input_checks_on_every_route_streams_included() {
    let (w, _turns) = world().await;
    for route in converted().iter().filter(|r| !r.public) {
        let ctx = format!("{} {}", route.method, route.path);
        let path = World::path(route.path, SOME_ID);
        let mut attempts: Vec<(String, Option<Value>)> = vec![
            (route.query.to_string(), World::body_of(route)),
            ("zzz=1".to_string(), World::body_of(route)),
        ];
        if let Some(mut body) = World::body_of(route) {
            body["zzz"] = json!(1);
            attempts.push((route.query.to_string(), Some(body)));
        }
        for (query, body) in attempts {
            let (status, v) = w.send(route, &path, &query, body, None).await;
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

/// An unlisted method on a listed path is a JSON `405` with `Allow` (before authentication), an unknown path a JSON `404`.
#[tokio::test]
async fn a_wrong_method_is_405_and_an_unknown_path_is_404_both_as_json() {
    let (w, _turns) = world().await;
    let mut paths: Vec<&str> = converted().iter().map(|r| r.path).collect();
    paths.sort_unstable();
    paths.dedup();
    for template in paths {
        let path = World::path(template, SOME_ID);
        let resp =
            w.aw.w
                .http
                .patch(format!("{}{path}", w.base))
                .send()
                .await
                .unwrap();
        let ctx = format!("PATCH {template}");
        assert_eq!(resp.status().as_u16(), 405, "{ctx}");
        let allow = resp
            .headers()
            .get("allow")
            .unwrap_or_else(|| panic!("{ctx}: no Allow"))
            .to_str()
            .unwrap()
            .to_string();
        for r in converted().iter().filter(|r| r.path == template) {
            assert!(
                allow.split(", ").any(|m| m == r.method),
                "{ctx}: Allow {allow:?} lacks {}",
                r.method
            );
        }
        let v: Value = resp.json().await.unwrap();
        assert_eq!(code_of(&v).0, "method_not_allowed", "{ctx}");
        check_error(&v, 405, false, &ctx);
    }
    for path in [
        "/",
        "/nope",
        "/admin",
        "/admin/zzz",
        "/admin/users/alice/zzz",
        "/v1/zzz",
        "/v1/delegated/zzz",
    ] {
        let resp =
            w.aw.w
                .http
                .get(format!("{}{path}", w.base))
                .send()
                .await
                .unwrap();
        assert_eq!(resp.status().as_u16(), 404, "{path}");
        assert!(
            resp.headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| v.starts_with("application/json")),
            "{path}"
        );
        let v: Value = resp.json().await.unwrap();
        check_error(&v, 404, false, path);
        assert_eq!(code_of(&v).0, "not_found", "{path}");
    }
    // The probe outside the table is sealed too: a wrong method on `/healthz` is the same envelope.
    let resp =
        w.aw.w
            .http
            .post(format!("{}/healthz", w.base))
            .send()
            .await
            .unwrap();
    assert_eq!(resp.status().as_u16(), 405);
    let v: Value = resp.json().await.unwrap();
    check_error(&v, 405, false, "POST /healthz");
    assert_eq!(code_of(&v).0, "method_not_allowed");
}

/// The one bodiless error of the listener is the `401` of a failed login; every other `401` carries the envelope.
#[tokio::test]
async fn the_failed_login_401_is_the_only_bodiless_error() {
    let (w, _turns) = world().await;
    let login = |body: Value| {
        w.aw.w
            .http
            .post(format!("{}/v1/session", w.base))
            .json(&body)
            .send()
    };
    let resp = login(json!({"type": "local", "username": "alice", "password": "wrong"}))
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 401);
    assert!(
        resp.bytes().await.unwrap().is_empty(),
        "a failed login says nothing"
    );
    // The same failure for an unknown user: indistinguishable.
    let resp = login(json!({"type": "local", "username": "nobody", "password": "wrong"}))
        .await
        .unwrap();
    assert_eq!(
        (resp.status().as_u16(), resp.bytes().await.unwrap().len()),
        (401, 0)
    );
    // Any other 401 is the envelope.
    let resp =
        w.aw.w
            .http
            .get(format!("{}/v1/session", w.base))
            .send()
            .await
            .unwrap();
    assert_eq!(resp.status().as_u16(), 401);
    let v: Value = resp.json().await.unwrap();
    check_error(&v, 401, false, "GET /v1/session");
    assert_eq!(code_of(&v).0, "unauthorized");
    // A malformed login body is a JSON 400, not the bodiless 401.
    let resp = login(json!({"type": "local", "username": "alice", "password": "x", "zzz": 1}))
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 400);
    let v: Value = resp.json().await.unwrap();
    check_error(&v, 400, false, "POST /v1/session");
    assert_eq!(code_of(&v), ("unknown_field", Some("zzz")));
}

/// A body over the 2 MiB extractor limit is `413 body_too_large` as JSON.
#[tokio::test]
async fn an_oversized_body_is_413_body_too_large() {
    let (w, _turns) = world().await;
    let route = converted()
        .into_iter()
        .find(|r| r.path == "/admin/users" && r.method == "POST")
        .unwrap();
    let big = format!(r#"{{"username":"{}","password":"x"}}"#, "a".repeat(3 << 20));
    let resp =
        w.aw.w
            .http
            .post(format!("{}{}", w.base, route.path))
            .bearer_auth(w.token(route.who))
            .header("content-type", "application/json")
            .body(big)
            .send()
            .await
            .unwrap();
    assert_eq!(resp.status().as_u16(), 413);
    let v: Value = resp.json().await.unwrap();
    check_error(&v, 413, false, "POST /admin/users (3 MiB)");
    assert_eq!(code_of(&v).0, "body_too_large");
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
async fn every_collection_pages_by_cursor_and_a_limit_one_walk_reaches_every_row() {
    let (w, _held) = world_seeded().await;
    let mut lists = 0;
    for route in converted()
        .into_iter()
        .filter(|r| r.shape == Shape::Collection)
    {
        let Kind::List { stable } = route.kind else {
            panic!("{} {}: a collection is a List", route.method, route.path);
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
        let min = seed::MIN_ROWS
            .iter()
            .find(|(p, _)| *p == route.path)
            .map_or(1, |(_, n)| *n);
        assert!(
            seen.len() >= min,
            "{ctx}: the seeded world holds {min} or more rows, the walk saw {}",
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
    assert!(lists >= 40, "every collection was walked: {lists}");
}

#[tokio::test]
async fn reports_are_not_collections_and_a_converted_list_has_no_other_collection_key() {
    let (w, _turns) = world().await;
    for route in cycle_a().iter().filter(|r| r.kind == Kind::Report) {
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
    for route in cycle_a()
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

/// Every type under `src/admin/` that derives `Deserialize` (the request bodies and queries of the admin listener, and what they embed)
/// refuses unknown members: a new request type that forgets `#[serde(deny_unknown_fields)]` fails here, listed.
/// The allow-list is `(file, type)` with the reason.
const MAY_ACCEPT_UNKNOWN: &[(&str, &str, &str)] = &[(
    "pagination.rs",
    "PageQuery",
    "`#[serde(flatten)]` into the query types, which deny unknown members themselves; serde cannot combine the two attributes",
)];

#[test]
fn every_deserialized_admin_type_denies_unknown_fields() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/admin");
    let mut missing = Vec::new();
    let mut seen = 0;
    for entry in std::fs::read_dir(&root).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|e| e != "rs") {
            continue;
        }
        let file = path.file_name().unwrap().to_string_lossy().to_string();
        let src = std::fs::read_to_string(&path).unwrap();
        // Unit tests inside the file are not request types.
        let src = src.split("#[cfg(test)]").next().unwrap();
        let (mut attrs, mut open) = (String::new(), 0i32);
        for line in src.lines() {
            let t = line.trim();
            if open > 0 || t.starts_with("#[") {
                attrs.push_str(t);
                open += t.matches('[').count() as i32 - t.matches(']').count() as i32;
                continue;
            }
            if t.is_empty() || t.starts_with("//") {
                continue;
            }
            let item = t
                .trim_start_matches("pub(crate) ")
                .trim_start_matches("pub(super) ")
                .trim_start_matches("pub ");
            if let Some(rest) = item
                .strip_prefix("struct ")
                .or_else(|| item.strip_prefix("enum "))
            {
                let name: String = rest
                    .chars()
                    .take_while(|c| c.is_alphanumeric() || *c == '_')
                    .collect();
                if attrs.contains("Deserialize") {
                    seen += 1;
                    let allowed = MAY_ACCEPT_UNKNOWN
                        .iter()
                        .any(|(f, n, _)| *f == file && *n == name);
                    if !attrs.contains("deny_unknown_fields") && !allowed {
                        missing.push(format!("{file}: {name}"));
                    }
                }
            }
            attrs.clear();
        }
    }
    assert!(seen > 40, "the scan found only {seen} types");
    assert!(
        missing.is_empty(),
        "Deserialize types of the admin listener without #[serde(deny_unknown_fields)]: {missing:?}"
    );
}

/// Convention 9 on the key routes (both route sets) and the session object: every instant is RFC 3339 UTC with milliseconds.
#[tokio::test]
async fn key_and_session_instants_are_canonical_on_both_key_route_sets() {
    let (w, _turns) = world().await;
    let http = &w.aw.w.http;
    let call = |method: reqwest::Method, path: String, token: String, body: Option<Value>| {
        let (http, url) = (http.clone(), format!("{}{path}", w.base));
        async move {
            let mut r = http.request(method, url).bearer_auth(token);
            if let Some(b) = body {
                r = r.json(&b);
            }
            let resp = r.send().await.unwrap();
            let status = resp.status().as_u16();
            let text = resp.text().await.unwrap();
            let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
            check_shapes(&v, &path);
            (status, v)
        }
    };
    let get = reqwest::Method::GET;
    let (alice, root) = (w.aw.w.token.clone(), w.root.clone());

    // The session object, for a session and for a key.
    let (st, v) = call(get.clone(), "/v1/session".into(), alice.clone(), None).await;
    assert_eq!(st, 200);
    assert!(v["credential"]["created_at"].is_string() && v["expires_at"].is_string());

    // Own routes: create, use (sets `last_used_at`), list, get, revoke (sets `revoked_at`).
    let (st, created) = call(
        reqwest::Method::POST,
        "/v1/api-keys".into(),
        alice.clone(),
        Some(json!({"name": "ts", "expires_in_secs": 3600})),
    )
    .await;
    assert_eq!(st, 201, "{created}");
    assert!(created["created_at"].is_string() && created["expires_at"].is_string());
    let (id, key) = (
        created["id"].as_str().unwrap().to_string(),
        created["key"].as_str().unwrap().to_string(),
    );
    let (st, v) = call(get.clone(), "/v1/session".into(), key, None).await;
    assert_eq!(st, 200);
    assert!(v["credential"]["created_at"].is_string() && v["expires_at"].is_string());
    let (_, listed) = call(get.clone(), "/v1/api-keys".into(), alice.clone(), None).await;
    assert!(listed["items"][0]["last_used_at"].is_string(), "{listed}");
    let (st, _) = call(
        reqwest::Method::DELETE,
        format!("/v1/api-keys/{id}"),
        alice.clone(),
        None,
    )
    .await;
    assert_eq!(st, 204);
    let (_, one) = call(
        get.clone(),
        format!("/v1/api-keys/{id}"),
        alice.clone(),
        None,
    )
    .await;
    assert!(
        one["revoked_at"].is_string()
            && one["last_used_at"].is_string()
            && one["expires_at"].is_string(),
        "{one}"
    );

    // Operator routes for the same user.
    let (st, created) = call(
        reqwest::Method::POST,
        "/admin/users/alice/api-keys".into(),
        root.clone(),
        Some(json!({"name": "op", "expires_in_secs": 3600})),
    )
    .await;
    assert_eq!(st, 201, "{created}");
    assert!(created["created_at"].is_string() && created["expires_at"].is_string());
    let (st, listed) = call(
        get.clone(),
        "/admin/users/alice/api-keys".into(),
        root.clone(),
        None,
    )
    .await;
    assert_eq!(st, 200);
    assert!(listed["items"].as_array().unwrap().len() >= 2, "{listed}");
    let id2 = created["id"].as_str().unwrap();
    let (st, _) = call(
        reqwest::Method::DELETE,
        format!("/admin/users/alice/api-keys/{id2}"),
        root.clone(),
        None,
    )
    .await;
    assert_eq!(st, 204);
    let (_, one) = call(
        get,
        format!("/admin/users/alice/api-keys/{id2}"),
        root,
        None,
    )
    .await;
    assert!(one["revoked_at"].is_string(), "{one}");
}

/// [`world`] plus the rows of [`seed::seed`]; the second member keeps the live turn slots open.
async fn world_seeded() -> (World, seed::Held) {
    let (w, _turns) = world().await;
    let held = seed::seed(&w).await;
    (w, held)
}

#[test]
fn every_get_route_without_a_path_parameter_is_marked_collection_report_single_or_stream() {
    let mut collections = 0;
    for r in converted().iter().filter(|r| r.method == "GET") {
        if !r.path.contains(':') {
            assert_ne!(
                r.shape,
                Shape::Unmarked,
                "GET {} must be marked collection(), report(), single() or stream(): a new list cannot be added unpaged",
                r.path
            );
        }
        match r.shape {
            Shape::Collection => {
                collections += 1;
                assert!(matches!(r.kind, Kind::List { .. }), "{}", r.path);
            }
            Shape::Stream => assert_eq!(r.kind, Kind::Stream, "{}", r.path),
            Shape::Report | Shape::Single | Shape::Unmarked => {
                assert!(
                    !matches!(r.kind, Kind::List { .. }),
                    "{}: a list is a collection()",
                    r.path
                )
            }
        }
    }
    assert!(collections >= 40, "{collections}");
}

/// The keys of an object that name an instant: `*_at`, `*_until`.
fn instant_key(k: &str) -> bool {
    k.ends_with("_at") || k.ends_with("_until")
}

/// Instants that no seeded row of their collection can carry, with the reason.
const NEVER_SET: &[(&str, &str)] = &[
    (
        "/admin/users",
        "status_changed_at is always set; `created_at` is null only for pre-migration rows",
    ),
    ("/v1/delegated/audit", "rows carry only `created_at`"),
];

/// Convention 9 on every route: every response of every route of the table (reads first, then the writes, each with a valid request)
/// holds only canonical instants, and every optional instant of every collection is set on at least one seeded row, so the check
/// really looked at it.
#[tokio::test]
async fn every_instant_of_every_route_is_canonical_and_the_seeded_rows_set_every_optional_one() {
    let (w, _held) = world_seeded().await;
    let routes = converted();
    let mut unset = Vec::new();
    let mut first_rows: std::collections::HashMap<&str, Value> = Default::default();
    for route in routes
        .iter()
        .filter(|r| r.method == "GET" && r.kind != Kind::Stream)
    {
        let (status, v) = w.valid(route, SOME_ID, route.query).await;
        if route.shape == Shape::Collection {
            assert_eq!(status, 200, "{}: {v}", route.path);
            let items = v["items"].as_array().unwrap();
            if let Some(first) = items.first() {
                first_rows.insert(route.path, first.clone());
            }
            let mut keys = std::collections::BTreeSet::new();
            for i in items {
                keys.extend(
                    i.as_object()
                        .unwrap()
                        .keys()
                        .filter(|k| instant_key(k))
                        .cloned(),
                );
            }
            for k in keys {
                let set = items.iter().any(|i| i[&k].is_string());
                let excused = NEVER_SET.iter().any(|(p, _)| *p == route.path);
                if !set && !excused {
                    unset.push(format!("{} .{k}", route.path));
                }
            }
        }
    }
    // The item route of each collection, asked for a real row: the single-object views carry the same instants.
    let mut items_read = 0;
    for route in routes
        .iter()
        .filter(|r| r.method == "GET" && r.kind == Kind::Item && r.path.contains(':'))
    {
        let Some((parent, last)) = route.path.rsplit_once('/') else {
            continue;
        };
        let Some(row) = first_rows.get(parent) else {
            continue;
        };
        let key = match last {
            ":id" => row["id"].as_str(),
            ":name" => row["name"].as_str(),
            ":username" => row["username"].as_str(),
            ":turn_id" => row["turn_id"].as_str(),
            _ => None,
        };
        let Some(key) = key else { continue };
        let path = format!("{}/{key}", World::path(parent, SOME_ID));
        let (status, v) = w
            .send(route, &path, route.query, None, w.token_of(route))
            .await;
        assert_eq!(status, 200, "GET {path}: {v}");
        items_read += 1;
    }
    assert!(items_read >= 12, "only {items_read} item routes were read");
    // Writes after the reads: their answers are bodies too (created objects carry instants; a one-time `expires_at` is RFC 3339).
    for route in routes.iter().filter(|r| r.method != "GET" && !r.public) {
        w.valid(route, SOME_ID, route.query).await;
    }
    let seen = w.instants.load(std::sync::atomic::Ordering::Relaxed);
    assert!(seen >= 300, "only {seen} instants were looked at");
    assert!(
        unset.is_empty(),
        "optional instants no seeded row sets (the check never saw them): {unset:?}"
    );
}

/// The frames of an event stream read for a moment: `(event, data)` pairs.
async fn sse_frames(w: &World, path: &str, token: &str) -> Vec<(String, Value)> {
    drain_frames(sse_open(w, path, token, None).await).await
}

/// Opens an event stream (optionally with a `Last-Event-ID`); the response is read later by [`drain_frames`], so events published in
/// between are buffered by the connection.
async fn sse_open(
    w: &World,
    path: &str,
    token: &str,
    last_event_id: Option<&str>,
) -> reqwest::Response {
    let mut req =
        w.aw.w
            .http
            .get(format!("{}{path}", w.base))
            .bearer_auth(token);
    if let Some(id) = last_event_id {
        req = req.header("Last-Event-ID", id);
    }
    let resp = req.send().await.unwrap();
    assert_eq!(resp.status(), 200, "{path}");
    resp
}

/// Everything the stream sends within a quiet period of 1.5 s.
async fn drain_frames(mut resp: reqwest::Response) -> Vec<(String, Value)> {
    let (mut text, mut frames) = (String::new(), Vec::new());
    while let Ok(Ok(Some(chunk))) =
        tokio::time::timeout(std::time::Duration::from_millis(1500), resp.chunk()).await
    {
        text.push_str(&String::from_utf8_lossy(&chunk));
    }
    for block in text.split("\n\n") {
        let (mut event, mut data) = (String::new(), String::new());
        for line in block.lines() {
            if let Some(e) = line.strip_prefix("event:") {
                event = e.trim().to_string();
            } else if let Some(d) = line.strip_prefix("data:") {
                data.push_str(d.trim());
            }
        }
        if let Ok(v) = serde_json::from_str::<Value>(&data) {
            frames.push((event, v));
        }
    }
    frames
}

/// Convention 9 on the SSE frames of the approvals and activity streams (owner and delegated) and on the NDJSON audit export.
#[tokio::test]
async fn sse_frames_and_the_ndjson_export_carry_canonical_instants() {
    let (w, _held) = world_seeded().await;
    let (alice, bob) = (
        w.token(Who::Alice).to_string(),
        w.token(Who::Bob).to_string(),
    );
    for (path, token) in [
        ("/v1/approval-events", &alice),
        ("/v1/activity/events", &alice),
        ("/v1/delegated/approval-events", &bob),
        ("/v1/delegated/activity/events", &bob),
    ] {
        let frames = sse_frames(&w, path, token).await;
        assert!(!frames.is_empty(), "{path}: no frame within the wait");
        frames.iter().for_each(|(_, d)| check_object_keys(d, path));
        let seen: usize = frames.iter().map(|(_, d)| check_timestamps(d, path)).sum();
        assert!(
            seen >= 1,
            "{path}: the frames held no instant ({} frames)",
            frames.len()
        );
    }
    // The NDJSON export: one JSON object per line, each row's `created_at` canonical.
    let resp =
        w.aw.w
            .http
            .get(format!("{}/admin/audit/authz/export", w.base))
            .bearer_auth(w.token(Who::Root))
            .send()
            .await
            .unwrap();
    assert_eq!(resp.status(), 200);
    let body = resp.text().await.unwrap();
    let rows: Vec<Value> = body
        .lines()
        .map(|l| serde_json::from_str(l).expect("a JSON line"))
        .collect();
    assert!(rows.len() >= 3, "{} rows", rows.len());
    rows.iter().for_each(|r| check_object_keys(r, "export"));
    assert!(
        rows.iter()
            .all(|r| r["user"].is_null() || r["user"]["id"].is_string()),
        "an export row names its principal as a user reference"
    );
    let seen: usize = rows.iter().map(|r| check_timestamps(r, "export")).sum();
    assert_eq!(
        seen,
        rows.len(),
        "every export row has exactly its `created_at`"
    );
}

/// Convention 7: the old filter names are gone everywhere (`unknown_parameter`, naming the parameter), and an unknown `user` is
/// `404` naming `user` on every route that takes it.
#[tokio::test]
async fn the_filter_vocabulary_is_one_and_an_unknown_user_is_404_on_every_route_that_takes_one() {
    let (w, _held) = world_seeded().await;
    let mut taking_user = Vec::new();
    for route in converted()
        .iter()
        .filter(|r| r.method == "GET" && !r.public)
    {
        for old in [
            "principal",
            "owner",
            "instance",
            "state",
            "from",
            "to",
            "created_after",
            "username",
        ] {
            let q = if route.query.is_empty() {
                format!("{old}=alice")
            } else {
                format!("{}&{old}=alice", route.query)
            };
            let (status, v) = w.valid(route, SOME_ID, &q).await;
            assert_eq!(
                (status, code_of(&v)),
                (400, ("unknown_parameter", Some(old))),
                "GET {} takes `{old}`",
                route.path
            );
        }
        if route.kind == Kind::Stream {
            continue;
        }
        // A route whose own query already names a `user` (a delegated report needs one) is asked with the unknown one in its place.
        let with = |user: &str| match (route.query.is_empty(), route.query.contains("user=")) {
            (true, _) => format!("user={user}"),
            (false, true) => route.query.replace("user=alice", &format!("user={user}")),
            (false, false) => format!("{}&user={user}", route.query),
        };
        let (status, v) = w.valid(route, SOME_ID, &with("alice")).await;
        if code_of(&v).0 == "unknown_parameter" {
            continue;
        }
        taking_user.push(route.path);
        let q = with("no-such-user");
        let (status2, v2) = w.valid(route, SOME_ID, &q).await;
        assert_eq!(
            (status2, code_of(&v2)),
            (404, ("not_found", Some("user"))),
            "GET {} with an unknown user (the known one answered {status})",
            route.path
        );
    }
    for expected in [
        "/admin/users/:username/api-keys",
        "/admin/agent-runs",
        "/admin/approvals",
        "/admin/audit/authz",
        "/admin/conversations",
        "/admin/schedules",
        "/admin/services",
        "/admin/tasks",
        "/admin/turns",
        "/admin/usage",
        "/admin/usage/calls",
        "/v1/delegated/approvals",
        "/v1/delegated/audit",
        "/v1/delegated/runs",
    ] {
        if expected != "/admin/users/:username/api-keys" {
            assert!(
                taking_user.contains(&expected),
                "{expected} takes `user`: {taking_user:?}"
            );
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------------------------
// Convention 3 (verbs) and convention 8 (the run object), cycle D part 2

/// Cancel is always `POST .../cancel`: the three cancel-by-DELETE routes of `/admin` are gone, every route ending in `/cancel` is a POST,
/// and the six cancel routes exist.
#[test]
fn cancel_is_always_a_post_and_the_three_old_cancel_deletes_are_gone() {
    let table = route_table();
    let has = |m: &str, p: &str| table.iter().any(|t| t.method.as_str() == m && t.path == p);
    for t in table.iter().filter(|t| t.path.ends_with("/cancel")) {
        assert_eq!(t.method.as_str(), "POST", "{} is a cancel", t.path);
    }
    for p in [
        "/admin/tasks/:id",
        "/admin/turns/:turn_id",
        "/admin/schedules/:id",
    ] {
        assert!(!has("DELETE", p), "DELETE {p} was a cancel and is gone");
        assert!(has("GET", p), "GET {p} stays");
    }
    for p in [
        "/admin/tasks/:id/cancel",
        "/admin/turns/:turn_id/cancel",
        "/admin/schedules/:id/cancel",
        "/admin/agent-runs/:id/cancel",
        "/v1/agent-runs/:id/cancel",
        "/v1/tool-calls/:id/cancel",
    ] {
        assert!(has("POST", p), "POST {p}");
    }
}

/// The DELETE routes whose repeat or whose unknown id is not `204`, with the status and the reason. Everything else answers `204` for an
/// id or a name that is gone or never existed, as many times as it is asked.
const DELETE_EXCEPTIONS: &[(&str, u16, &str)] = &[
    ("/v1/session", 0, "logout ends the credential that authenticates it: the one stated exception (a repeat is 401); not driven here"),
    ("/admin/access-grants/:id", 404, "revoked rows are kept, so an id that never existed is told apart: 404 (a repeat on a real row is 204, see access_grants tests)"),
    ("/v1/api-keys/:id", 404, "revoked keys are kept: an id that never existed is 404 (a repeat on a real key is 204, see the key tests)"),
    ("/admin/users/:username/api-keys/:id", 404, "as /v1/api-keys/:id"),
    ("/admin/volumes/:name/instances", 404, "the class is the parent: an unknown class is 404"),
];

#[tokio::test]
async fn deleting_twice_is_204_on_every_delete_route_except_the_stated_ones() {
    let (w, _turns) = world().await;
    let mut driven = 0;
    for route in converted().iter().filter(|r| r.method == "DELETE") {
        let exception = DELETE_EXCEPTIONS.iter().find(|(p, _, _)| *p == route.path);
        if matches!(exception, Some((_, 0, _))) {
            continue;
        }
        let want = exception.map_or(204, |(_, s, _)| *s);
        for attempt in 1..=2 {
            let (status, v) = w.valid(route, SOME_ID, route.query).await;
            assert_eq!(
                status, want,
                "DELETE {} (attempt {attempt}): {v}",
                route.path
            );
        }
        driven += 1;
    }
    assert!(driven >= 25, "only {driven} DELETE routes were driven");
}

/// `PUT` routes that are not a create-or-replace of a named resource, with the reason.
const PUT_NOT_CREATE: &[(&str, &str)] = &[
    ("/admin/users/:username/integration", "sets a field of an existing user: 200"),
    ("/admin/registration", "the singleton policy: 200"),
    ("/admin/conversations/:id/owner", "sets a field of an existing conversation: 200"),
    ("/admin/conversations/:id/hold", "sets a field of an existing conversation: 200"),
    ("/admin/secrets/:name", "needs a secret backend, which this world has not (503); asserted with a backend in admin_secrets.rs"),
];

#[tokio::test]
async fn every_put_create_is_201_then_a_replace_is_200_and_its_delete_is_204_twice() {
    let (w, _turns) = world().await;
    // A group for the member route.
    let (st, v) = w
        .send(
            &r("POST", "/admin/groups", Who::Root, Kind::Item),
            "/admin/groups",
            "",
            Some(json!({"name": "zz"})),
            Some(&w.root),
        )
        .await;
    assert_eq!(st, 201, "{v}");
    // The channel type the instance body names.
    let http = r(
        "PUT",
        "/admin/registry/channels/http",
        Who::Root,
        Kind::Item,
    );
    let (st, v) = w
        .send(
            &http,
            "/admin/registry/channels/http",
            "",
            Some(
                serde_json::from_str(&CHANNEL_BODY.replace(r#""type":"zz""#, r#""type":"http""#))
                    .unwrap(),
            ),
            Some(&w.root),
        )
        .await;
    assert_eq!(st, 201, "{v}");
    let mut driven = Vec::new();
    for route in converted().iter().filter(|r| r.method == "PUT") {
        if PUT_NOT_CREATE.iter().any(|(p, _)| *p == route.path) {
            continue;
        }
        // The name in the path is the name in the body (`zz`): an `:id` of these routes is a name too.
        let (first, v1) = w.valid(route, "zz", route.query).await;
        assert_eq!(first, 201, "PUT {} creates: {v1}", route.path);
        let (second, v2) = w.valid(route, "zz", route.query).await;
        assert_eq!(second, 200, "PUT {} replaces: {v2}", route.path);
        driven.push(route.path);
    }
    assert!(
        driven.len() >= 12,
        "only {} PUT routes were driven: {driven:?}",
        driven.len()
    );
    // The thing a PUT made can be deleted, twice.
    for path in &driven {
        let Some(del) = converted()
            .into_iter()
            .find(|r| r.method == "DELETE" && r.path == *path)
        else {
            continue;
        };
        let audit_rows = || async {
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM authz_audit WHERE resource LIKE '%zz%' AND verb = 'admin'",
            )
            .fetch_one(&w.aw.w.pool)
            .await
            .unwrap()
        };
        for attempt in 1..=2 {
            let before = audit_rows().await;
            let (status, v) = w.valid(&del, "zz", "").await;
            assert_eq!(
                status, 204,
                "DELETE {path} after its PUT (attempt {attempt}): {v}"
            );
            if attempt == 2 {
                assert_eq!(audit_rows().await, before, "DELETE {path} of an absent target wrote a detail audit row claiming a deletion");
            }
        }
        // Gone: the same path read is 404 (a collection-only resource has no read route).
        if let Some(get) = converted()
            .into_iter()
            .find(|r| r.method == "GET" && r.path == *path)
        {
            let (status, v) = w.valid(&get, "zz", "").await;
            assert_eq!(status, 404, "GET {path} after its DELETE: {v}");
        }
    }
}

/// Every collection `POST` (not an action) and the status it answers; a POST that is neither listed here nor an action is a new route
/// that must be classified.
const POST_CREATES: &[(&str, u16)] = &[
    ("/v1/session", 201),
    ("/v1/api-keys", 201),
    ("/admin/users", 201),
    ("/admin/users/:username/api-keys", 201),
    ("/admin/identities", 201),
    ("/admin/access-grants", 201),
    ("/admin/bindings", 201),
    ("/admin/groups", 201),
    ("/admin/secrets", 201),
    ("/admin/services", 201),
    ("/admin/channel-tokens", 201),
    ("/admin/registry/capabilities/:name/service-token", 201),
    ("/v1/agent-runs", 202),
    ("/v1/tool-calls", 202),
];

/// A `POST` that acts on something that exists: it answers `200` with the resource (or its report), never `201`.
const POST_ACTIONS: &[&str] = &[
    "/v1/password",
    "/admin/users/:username/password",
    "/admin/users/:username/disable",
    "/admin/users/:username/enable",
    "/admin/users/:username/approve",
    "/admin/users/:username/erase",
    "/admin/authz/check",
    "/admin/identity-relinks/clear",
    "/admin/channel-instances/:id/credential",
    "/admin/registry/capabilities/:name/service-token/rotate",
    "/admin/volume-orphans/release",
    "/admin/services/:id/approve",
    "/admin/services/:id/reject",
    "/admin/services/:id/disable",
    "/admin/approvals/:id/deny",
    "/v1/approvals/:id/decision",
    "/v1/delegated/approvals/:id/decision",
    "/admin/tasks/:id/cancel",
    "/admin/turns/:turn_id/cancel",
    "/admin/schedules/:id/cancel",
    "/admin/agent-runs/:id/cancel",
    "/v1/agent-runs/:id/cancel",
    "/v1/tool-calls/:id/cancel",
];

#[test]
fn every_post_is_classified_as_a_create_or_an_action() {
    for t in route_table().iter().filter(|t| t.method.as_str() == "POST") {
        let create = POST_CREATES.iter().any(|(p, _)| *p == t.path);
        let action = POST_ACTIONS.contains(&t.path);
        assert!(
            create ^ action,
            "POST {} must be listed once, as a create or as an action",
            t.path
        );
    }
    for (p, _) in POST_CREATES {
        assert!(
            route_table()
                .iter()
                .any(|t| t.method.as_str() == "POST" && t.path == *p),
            "{p}"
        );
    }
}

#[tokio::test]
async fn every_post_create_answers_201_with_the_resource_and_the_runs_202() {
    let (w, _turns) = world().await;
    // Prerequisites the bodies name: a role, a shared secret, a capability.
    for (method, path, body) in [
        (
            "PUT",
            "/admin/roles/zz",
            r#"{"permissions":[{"verb":"read","resource":"admin:users"}]}"#,
        ),
        ("PUT", "/admin/registry/capabilities/zz", CAPABILITY_BODY),
    ] {
        let route = r(method, path, Who::Root, Kind::Item);
        let (st, v) = w
            .send(
                &route,
                path,
                "",
                Some(serde_json::from_str(body).unwrap()),
                Some(&w.root),
            )
            .await;
        assert!(st == 200 || st == 201, "{method} {path}: {st} {v}");
    }
    let mut driven = 0;
    for route in converted().iter().filter(|r| r.method == "POST") {
        let Some((_, want)) = POST_CREATES.iter().find(|(p, _)| *p == route.path) else {
            continue;
        };
        // These need what this world has not: a secret backend (`POST /admin/secrets`, and the service that names a shared secret),
        // asserted with one in admin_secrets.rs and admin_services.rs.
        // `POST /v1/session` needs a real credential (session_api.rs asserts its 201), a channel token a channel type with an allow-list
        // (admin_channel_tokens.rs asserts its 201).
        if matches!(
            route.path,
            "/admin/secrets" | "/admin/services" | "/v1/session" | "/admin/channel-tokens"
        ) {
            continue;
        }
        let (status, v) = w.valid(route, SOME_ID, route.query).await;
        // The run starts need the starter, which this world has not wired: they are asserted by their own tests.
        if matches!(route.path, "/v1/agent-runs" | "/v1/tool-calls") {
            continue;
        }
        assert_eq!(status, *want, "POST {}: {v}", route.path);
        assert!(
            v.is_object(),
            "POST {} answers the resource: {v}",
            route.path
        );
        driven += 1;
    }
    assert!(driven >= 8, "only {driven} creates were driven");
}

fn key_set(v: &Value) -> std::collections::BTreeSet<String> {
    v.as_object().unwrap().keys().cloned().collect()
}

fn keys_of_view(parts: &[&[&str]]) -> std::collections::BTreeSet<String> {
    parts
        .iter()
        .flat_map(|p| p.iter().map(|k| k.to_string()))
        .collect()
}

/// The keys every run object carries, whatever the route.
const COMMON: &[&str] = kubeclaw_coordinator::admin::run_view::COMMON_KEYS;
const AGENT_COUNTERS: &[&str] = &[
    "profile",
    "iterations",
    "tool_calls",
    "model_calls",
    "input_tokens",
    "output_tokens",
    "approval_count",
    "is_error",
];
const AGENT_FULL_EXTRA: &[&str] = &[
    "task",
    "pending_approval_id",
    "last_approval",
    "result",
    "result_source",
];
/// A direct tool call's own keys; `bound_task` and `subject` are `null` for an unbound call (docs/specs/2027-01-01-v2-task-bound-tool-calls.md).
const TOOL_LIST_EXTRA: &[&str] = &["tool", "bound_task", "subject"];
const TOOL_FULL_EXTRA: &[&str] = &[
    "arguments",
    "pending_approval_id",
    "last_approval",
    "job_name",
    "is_error",
    "result",
    "truncated",
];
const OPERATOR_EXTRA: &[&str] = &[
    "mode",
    "conversation_id",
    "channel_instance",
    "conversation_ref",
    "parent_turn_id",
    "parent_tool_use_id",
    "task_id",
    "model",
    "result_preview",
    "started_by",
    "started_via",
    "parent_task",
    "progress",
    "progress_at",
];
const OPERATOR_FULL_EXTRA: &[&str] = &[
    "profile_snapshot",
    "effective_tools",
    "task",
    "attachments",
    "owner_instance",
    "lease_until",
    "resume_count",
    "compactions",
    "run_depth",
    "parent_run_id",
    "pending_approval_id",
];

fn check_run_common(run: &Value, ctx: &str) {
    let keys = key_set(run);
    for k in COMMON {
        assert!(keys.contains(*k), "run object without `{k}`: {ctx}: {run}");
    }
    assert!(
        matches!(run["kind"].as_str(), Some("agent_run" | "tool_call")),
        "{ctx}: {run}"
    );
    let final_status = matches!(
        run["status"].as_str(),
        Some(
            "completed"
                | "max_iterations"
                | "context_exhausted"
                | "timed_out"
                | "cancelled"
                | "failed"
        )
    );
    assert_eq!(
        run["terminal"],
        json!(final_status),
        "terminal agrees with status: {ctx}: {run}"
    );
    assert!(
        run["approvals"].is_boolean(),
        "`approvals` is a boolean on every run: {ctx}: {run}"
    );
    assert!(
        run["user"].is_object(),
        "a run names its owner: {ctx}: {run}"
    );
}

/// Every run object of every route that renders runs carries `kind`, `terminal`, `status`, `id`, `user` and the same key set up to its
/// documented restricted view: the owner's list item and full view (agent run and tool call), the operator's, the delegate's.
#[tokio::test]
async fn every_run_object_has_the_common_keys_and_its_views_have_the_pinned_key_sets() {
    let (w, _held) = world_seeded().await;
    let get = |token: String, path: &'static str, query: &'static str| {
        let w = &w;
        async move {
            let url = if query.is_empty() {
                format!("{}{path}", w.base)
            } else {
                format!("{}{path}?{query}", w.base)
            };
            let resp =
                w.aw.w
                    .http
                    .get(url)
                    .bearer_auth(token)
                    .send()
                    .await
                    .unwrap();
            assert_eq!(resp.status(), 200, "{path}");
            resp.json::<Value>().await.unwrap()
        }
    };
    let get_one = |token: String, path: String| {
        let w = &w;
        async move {
            let resp =
                w.aw.w
                    .http
                    .get(format!("{}{path}", w.base))
                    .bearer_auth(token)
                    .send()
                    .await
                    .unwrap();
            assert_eq!(resp.status(), 200, "{path}");
            resp.json::<Value>().await.unwrap()
        }
    };
    let (alice, root, bob) = (
        w.token(Who::Alice).to_string(),
        w.token(Who::Root).to_string(),
        w.token(Who::Bob).to_string(),
    );
    let agent_list = keys_of_view(&[COMMON, AGENT_COUNTERS]);
    let agent_full = keys_of_view(&[COMMON, AGENT_COUNTERS, AGENT_FULL_EXTRA]);
    let tool_list = keys_of_view(&[COMMON, TOOL_LIST_EXTRA]);
    let tool_full = keys_of_view(&[COMMON, TOOL_LIST_EXTRA, TOOL_FULL_EXTRA]);
    let operator_list = keys_of_view(&[COMMON, AGENT_COUNTERS, OPERATOR_EXTRA]);
    let operator_full =
        keys_of_view(&[COMMON, AGENT_COUNTERS, OPERATOR_EXTRA, OPERATOR_FULL_EXTRA]);
    let delegated_agent_full: std::collections::BTreeSet<String> = agent_full
        .iter()
        .filter(|k| *k != "pending_approval_id" && *k != "last_approval")
        .cloned()
        .collect();
    let (mut seen_agent, mut seen_tool, mut seen_terminal) = (0, 0, 0);

    // The owner.
    for (list_path, item_base, list_keys, full_keys, kind) in [
        (
            "/v1/agent-runs",
            "/v1/agent-runs",
            &agent_list,
            &agent_full,
            "agent_run",
        ),
        (
            "/v1/tool-calls",
            "/v1/tool-calls",
            &tool_list,
            &tool_full,
            "tool_call",
        ),
    ] {
        let list = get(alice.clone(), list_path, "limit=500").await;
        let items = list["items"].as_array().unwrap();
        assert!(
            !items.is_empty(),
            "{list_path} has rows in the seeded world"
        );
        for item in items {
            check_run_common(item, list_path);
            assert_eq!(item["kind"], kind, "{list_path}: {item}");
            assert_eq!(&key_set(item), list_keys, "{list_path} list item");
            seen_terminal += usize::from(item["terminal"] == true);
        }
        let one = get_one(
            alice.clone(),
            format!("{item_base}/{}", items[0]["id"].as_str().unwrap()),
        )
        .await;
        check_run_common(&one, item_base);
        assert_eq!(&key_set(&one), full_keys, "{item_base} full view");
        if kind == "agent_run" {
            seen_agent += items.len()
        } else {
            seen_tool += items.len()
        }
    }

    // The operator: both kinds in one collection, one key set.
    let list = get(root.clone(), "/admin/agent-runs", "limit=500").await;
    let items = list["items"].as_array().unwrap();
    for item in items {
        check_run_common(item, "/admin/agent-runs");
        let want = if item["kind"] == "tool_call" {
            operator_tool_call_keys(&operator_list)
        } else {
            operator_list.clone()
        };
        assert_eq!(key_set(item), want, "operator list item: {item}");
    }
    assert!(
        items.iter().any(|i| i["kind"] == "tool_call")
            && items.iter().any(|i| i["kind"] == "agent_run"),
        "{list}"
    );
    let one = get_one(
        root.clone(),
        format!("/admin/agent-runs/{}", items[0]["id"].as_str().unwrap()),
    )
    .await;
    check_run_common(&one, "/admin/agent-runs/:id");
    let want = if one["kind"] == "tool_call" {
        operator_tool_call_keys(&operator_full)
    } else {
        operator_full.clone()
    };
    assert_eq!(key_set(&one), want);

    // The delegate: the owner's list view of each kind; the full agent run without the pending approval id; a tool call stays a list item.
    let list = get(bob.clone(), "/v1/delegated/runs", "user=alice&limit=500").await;
    let items = list["items"].as_array().unwrap();
    for item in items {
        check_run_common(item, "/v1/delegated/runs");
        let want = if item["kind"] == "tool_call" {
            &tool_list
        } else {
            &agent_list
        };
        assert_eq!(&key_set(item), want, "delegated list item: {item}");
        let one = get_one(
            bob.clone(),
            format!("/v1/delegated/runs/{}", item["id"].as_str().unwrap()),
        )
        .await;
        check_run_common(&one, "/v1/delegated/runs/:id");
        let want = if item["kind"] == "tool_call" {
            &tool_list
        } else {
            &delegated_agent_full
        };
        assert_eq!(&key_set(&one), want, "delegated item view");
    }
    assert!(
        seen_agent > 0 && seen_tool > 0 && seen_terminal > 0,
        "agent {seen_agent} tool {seen_tool} terminal {seen_terminal}"
    );
}

/// An approval of `owner` written and announced the way the park path does (`approval.created` on the hub).
async fn announce_approval(w: &World, owner: &str) -> Uuid {
    use kubeclaw_coordinator::turn::approval::{ApprovalEvent, ApprovalView};
    let id = Uuid::new_v4();
    let new = kubeclaw_store::approval_request::NewApproval {
        id,
        principal: dh::uid(&w.aw.w.pool, owner).await,
        turn_id: "t".into(),
        channel_instance: "chan".into(),
        conversation_ref: "c".into(),
        tool: "mail__send".into(),
        source: json!({"kind": "capability"}),
        reasons: json!([]),
        rewritten_by: None,
        arguments_sha256: "ab".repeat(32),
        rationale: None,
        expires_at: chrono::Utc::now() + chrono::Duration::minutes(5),
        required_resources: None,
        channel_code_hash: None,
        owner_subject: None,
    };
    kubeclaw_store::approval_request::insert(&w.aw.w.pool, &new)
        .await
        .unwrap();
    let row = kubeclaw_store::approval_request::get(&w.aw.w.pool, id)
        .await
        .unwrap()
        .unwrap();
    w.aw.w
        .deps
        .turn_control
        .approvals()
        .emit(ApprovalEvent::Created(ApprovalView::from(&row)));
    id
}

/// `approval.resolved` for `id`.
async fn resolve_approval(w: &World, id: Uuid) {
    use kubeclaw_coordinator::turn::approval::{ApprovalEvent, ApprovalView};
    assert!(
        kubeclaw_store::approval_request::resolve_row(&w.aw.w.pool, id, "denied", "channel")
            .await
            .unwrap()
    );
    let row = kubeclaw_store::approval_request::get(&w.aw.w.pool, id)
        .await
        .unwrap()
        .unwrap();
    w.aw.w
        .deps
        .turn_control
        .approvals()
        .emit(ApprovalEvent::Resolved(ApprovalView::from(&row)));
}

fn names(frames: &[(String, Value)]) -> Vec<&str> {
    frames.iter().map(|(n, _)| n.as_str()).collect()
}

/// Every frame passes the object and timestamp checks; the frame types asked for are all present, each with an instant where the
/// frame has one (`at`).
fn check_frames(path: &str, frames: &[(String, Value)], want: &[&str]) {
    for kind in want {
        let of: Vec<&Value> = frames
            .iter()
            .filter(|(n, _)| n == kind)
            .map(|(_, d)| d)
            .collect();
        assert!(
            !of.is_empty(),
            "{path}: no `{kind}` frame, got {:?}",
            names(frames)
        );
        for d in of {
            check_object_keys(d, path);
            check_timestamps(d, path);
        }
    }
}

/// Convention 9 on every frame TYPE of the approvals and activity streams, owner and delegated: each type is driven (not whichever
/// frame arrives first) and its keys and instants checked. `reset` is driven where a client can cause one (a malformed
/// `Last-Event-ID`); on the approvals streams it only follows a lagged receiver, which the stream tests cover.
#[tokio::test]
async fn every_frame_type_of_the_approval_and_activity_streams_is_driven_and_checked() {
    let (w, mut turns) = world().await;
    let (alice, bob) = (
        w.token(Who::Alice).to_string(),
        w.token(Who::Bob).to_string(),
    );
    // Approvals: snapshot, created, resolved.
    let approvals = [
        ("/v1/approval-events", &alice),
        ("/v1/delegated/approval-events", &bob),
    ];
    let mut open = Vec::new();
    for (path, token) in approvals {
        open.push((path, sse_open(&w, path, token, None).await));
    }
    let id = announce_approval(&w, "alice").await;
    resolve_approval(&w, id).await;
    for (path, resp) in open {
        let frames = drain_frames(resp).await;
        check_frames(
            path,
            &frames,
            &["snapshot", "approval.created", "approval.resolved"],
        );
        let created = frames
            .iter()
            .find(|(n, _)| n == "approval.created")
            .unwrap();
        assert!(
            created.1["created_at"].is_string() && created.1["expires_at"].is_string(),
            "{path}: {created:?}"
        );
        let resolved = frames
            .iter()
            .find(|(n, _)| n == "approval.resolved")
            .unwrap();
        assert!(resolved.1["decided_at"].is_string(), "{path}: {resolved:?}");
    }
    // Activity: snapshot, turn.started, tool.started, tool.finished, turn.ended.
    let activity = [
        ("/v1/activity/events", &alice),
        ("/v1/delegated/activity/events", &bob),
    ];
    let mut open = Vec::new();
    for (path, token) in activity {
        open.push((path, sse_open(&w, path, token, None).await));
    }
    let alice_id = dh::uid(&w.aw.w.pool, "alice").await;
    let fresh = open_entry(
        &w.aw,
        "t-fresh",
        kubeclaw_store::PrincipalId(alice_id),
        Uuid::new_v4(),
        true,
        false,
    );
    activity_world::tool_pair(&fresh, "tc1", json!({"a": 1}));
    fresh.end(kubeclaw_coordinator::activity::event::Outcome::Completed);
    for (path, resp) in open {
        let frames = drain_frames(resp).await;
        check_frames(
            path,
            &frames,
            &[
                "snapshot",
                "turn.started",
                "tool.started",
                "tool.finished",
                "turn.ended",
            ],
        );
    }
    // Reset (then a snapshot) on a resume the server cannot honour.
    for (path, token) in activity {
        let frames = drain_frames(sse_open(&w, path, token, Some("garbage")).await).await;
        check_frames(path, &frames, &["reset", "snapshot"]);
        assert_eq!(
            frames[0].0,
            "reset",
            "{path}: reset comes first: {:?}",
            names(&frames)
        );
    }
    turns.clear();
}

/// Collections whose items legitimately differ in keys, with the reason (a restricted view is a different projection, never a skipped key).
const RAGGED_COLLECTIONS: &[(&str, &str)] = &[
    ("/admin/registry/channels", "a registry manifest document is echoed as published: `image` and `features` are optional members (the system `api` type has neither)"),
    ("/admin/agent-runs", "one collection of two kinds: a direct tool call is a restricted projection (it names `tool` and withholds the task and the result, review fix D3-1)"),
    ("/v1/delegated/runs", "one collection of two kinds: the owner's list item of each (a tool call has `tool` and no agent counters)"),
];

/// Convention 8: every key of a view is always present, so all items of one collection have the same key set.
#[tokio::test]
async fn all_items_of_every_seeded_collection_have_the_same_keys() {
    let (w, _held) = world_seeded().await;
    let mut ragged = Vec::new();
    let mut checked = 0;
    for route in converted()
        .iter()
        .filter(|r| r.method == "GET" && r.shape == Shape::Collection)
    {
        let (status, v) = w.valid(route, SOME_ID, route.query).await;
        assert_eq!(status, 200, "{}: {v}", route.path);
        let items = v["items"].as_array().unwrap();
        let sets: std::collections::BTreeSet<_> = items
            .iter()
            .filter(|i| i.is_object())
            .map(key_set)
            .collect();
        checked += usize::from(items.len() > 1);
        if sets.len() > 1 && !RAGGED_COLLECTIONS.iter().any(|(p, _)| *p == route.path) {
            let all: std::collections::BTreeSet<_> = sets.iter().flatten().cloned().collect();
            let common: std::collections::BTreeSet<_> = sets
                .iter()
                .skip(1)
                .fold(sets.iter().next().unwrap().clone(), |a, b| {
                    a.intersection(b).cloned().collect()
                });
            ragged.push(format!(
                "{}: keys not on every item: {:?}",
                route.path,
                all.difference(&common).collect::<Vec<_>>()
            ));
        }
    }
    assert!(
        checked >= 15,
        "only {checked} collections had two or more items"
    );
    assert!(ragged.is_empty(), "{ragged:#?}");
}

/// Files whose response types serialize views. `skip_serializing_if` is never used there (convention 8: restricted views are other
/// structs or projections, not skipped keys) except where listed with the reason.
const SKIP_ALLOWED: &[(&str, &str)] = &[
    ("error.rs", "the error envelope: `field`, `status`, `current`, ... are present only when they apply (convention 4)"),
    ("quota_routes.rs", "`QuotaSubjectWire` is a selector document echoed back as the PUT takes it (exactly one of its members)"),
    ("usage_routes.rs", "`SubjectWire` is a selector document echoed back as the PUT takes it (exactly one of its members)"),
];

#[test]
fn no_response_type_skips_a_key() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files: Vec<std::path::PathBuf> = std::fs::read_dir(root.join("admin"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "rs"))
        .collect();
    files.push(root.join("turn/approval.rs"));
    files.push(root.join("activity/event.rs"));
    let mut offenders = Vec::new();
    for f in files {
        let name = f.file_name().unwrap().to_str().unwrap().to_string();
        if SKIP_ALLOWED.iter().any(|(n, _)| *n == name) {
            continue;
        }
        let text = std::fs::read_to_string(&f).unwrap();
        for (i, line) in text.lines().enumerate() {
            if line.contains("skip_serializing_if") && !line.trim_start().starts_with("//") {
                offenders.push(format!("{name}:{}", i + 1));
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "a response type skips a key (emit null or [] instead): {offenders:?}"
    );
}

/// The conventions world wires a starter (the discovery stub), so its checks no longer reach the "no starter wired" path of the two run
/// starts. A second, small world without one keeps that path under the conventions: the error envelope, a registered code of its one
/// status, and `Retry-After`.
#[tokio::test]
async fn the_run_starts_without_a_starter_answer_the_conventional_503() {
    let aw = activity_world::world_with(None, vec![], |s| s.with_agent_run_api_enabled(true)).await;
    let token = add(&aw, "erin").await;
    let http = reqwest::Client::new();
    for (path, body) in [
        ("/v1/agent-runs", r#"{"profile":"zz","task":"t"}"#),
        ("/v1/tool-calls", r#"{"tool":"zz","arguments":{}}"#),
        ("/v1/tools", ""),
        ("/v1/agent-profiles", ""),
    ] {
        let url = format!("http://{}{path}", aw.w.addr);
        let req = if body.is_empty() {
            http.get(&url)
        } else {
            http.post(&url)
                .header("content-type", "application/json")
                .body(body.to_string())
        };
        let resp = req.bearer_auth(&token).send().await.unwrap();
        let status = resp.status().as_u16();
        let retry_after = resp.headers().get("retry-after").is_some();
        let v: Value = resp.json().await.unwrap();
        assert_eq!(status, 503, "{path}: {v}");
        assert_eq!(v["code"], "agent_run_api_unavailable", "{path}");
        check_error(&v, status, retry_after, path);
    }
}
