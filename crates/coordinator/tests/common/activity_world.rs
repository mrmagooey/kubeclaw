//! A world for the user activity API tests (docs/specs/2026-11-27-v2-activity.md section 6): `approvals_world`'s alice on `chan-1`
//! with the gated `mail__send` tool, plus a second user `bob`, an admin holding Read on `admin:turns`, a `MemberSource` double, and
//! an admin API served over the turns' own `TurnControl` (whose hub a test may replace). Entries are usually opened straight on the
//! hub (`open_entry`); the gated mail tool drives the real approval events.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::approvals_world::{seed_password, Sink, W, CHAN, PASSWORD};
use super::{grant_both, insert_channel, insert_user, rich_deps};
use async_trait::async_trait;
use kubeclaw_coordinator::activity::access::MemberSource;
use kubeclaw_coordinator::activity::{
    ActivityHub, ActivityTurn, ConversationKind, EntryInfo, EntryKind,
};
use kubeclaw_coordinator::admin::AdminState;
use kubeclaw_coordinator::llm::{FakeLlm, StreamEvent};
use kubeclaw_coordinator::turn::approval::DEFAULT_APPROVAL_MAX_ARGS_BYTES;
use kubeclaw_coordinator::turn::control::TurnControl;
use kubeclaw_coordinator::{CallResult, FakeCapability, McpTool};
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

/// A roster double: the conversations each principal is a member of, and a switch that makes every lookup fail.
#[derive(Default)]
pub struct Members {
    map: Mutex<HashMap<PrincipalId, HashSet<Uuid>>>,
    pub fail: AtomicBool,
}

impl Members {
    pub fn set(&self, p: PrincipalId, conversations: &[Uuid]) {
        self.map
            .lock()
            .unwrap()
            .insert(p, conversations.iter().copied().collect());
    }
}

#[async_trait]
impl MemberSource for Members {
    async fn members_of(&self, principal: PrincipalId) -> anyhow::Result<HashSet<Uuid>> {
        if self.fail.load(Ordering::SeqCst) {
            anyhow::bail!("roster unavailable");
        }
        Ok(self
            .map
            .lock()
            .unwrap()
            .get(&principal)
            .cloned()
            .unwrap_or_default())
    }
}

pub struct AW {
    /// alice's approvals world (her session token is `w.token`).
    pub w: W,
    pub hub: Arc<ActivityHub>,
    pub members: Arc<Members>,
    pub bob: PrincipalId,
    pub bob_token: String,
    pub admin: PrincipalId,
    /// A session token of a user holding Read on `admin:turns`.
    pub admin_token: String,
}

pub async fn world() -> AW {
    world_with(None, vec![], |s| s).await
}

/// `hub` replaces the default hub of the turns' `TurnControl`; `tune` adjusts the `AdminState`.
pub async fn world_with(
    hub: Option<Arc<ActivityHub>>,
    script: Vec<Vec<StreamEvent>>,
    tune: impl FnOnce(AdminState) -> AdminState,
) -> AW {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice").await;
    seed_password(&pool, alice).await;
    insert_channel(&pool, CHAN).await;
    super::seed_capability(&pool, "mail", "http://mail.test/mcp", &[]).await;
    sqlx::query(
        "UPDATE capability_manifest SET approval_tools = '[\"send\"]'::jsonb WHERE name = 'mail'",
    )
    .execute(&pool)
    .await
    .unwrap();
    grant_both(&pool, &alice, CHAN, "capability:mail").await;
    let mut results = HashMap::new();
    results.insert(
        "send".to_string(),
        CallResult {
            content: json!([{"type": "text", "text": "mail-sent"}]),
            is_error: false,
        },
    );
    let send = McpTool {
        name: "send".into(),
        description: "d".into(),
        input_schema: json!({"type": "object", "required": ["to"], "properties": {"to": {"type": "string"}}}),
    };
    let cap = Arc::new(FakeCapability::new(vec![send], results));
    let sink = Arc::new(Sink::default());
    let llm = Arc::new(FakeLlm::scripted(script));
    let mut d = rich_deps(pool.clone(), llm.clone(), cap.clone(), sink.clone());
    let mut turns = TurnControl::default()
        .with_approval_timeout(Duration::from_secs(60))
        .with_approval_max_args_bytes(DEFAULT_APPROVAL_MAX_ARGS_BYTES);
    if let Some(h) = hub {
        turns = turns.with_activity(h);
    }
    let turns = Arc::new(turns);
    let hub = turns.activity().clone();
    d.turn_control = turns.clone();

    let bob = insert_user(&pool, "bob").await;
    seed_password(&pool, bob).await;
    let admin = insert_user(&pool, "root").await;
    seed_password(&pool, admin).await;
    super::grant_role(&pool, "user", &admin.0.to_string(), "read", "admin:turns").await;
    let members = Arc::new(Members::default());
    let src = members.clone();
    let addr = super::spawn_admin_server_tuned(pool.clone(), turns, move |s| {
        tune(s.with_member_source(src))
    })
    .await;
    let token = super::http_login(addr, "alice", PASSWORD).await;
    let bob_token = super::http_login(addr, "bob", PASSWORD).await;
    let admin_token = super::http_login(addr, "root", PASSWORD).await;
    AW {
        w: W {
            pool,
            _g: g,
            alice,
            sink,
            cap,
            llm,
            deps: Arc::new(d),
            addr,
            http: reqwest::Client::new(),
            token,
        },
        hub,
        members,
        bob,
        bob_token,
        admin,
        admin_token,
    }
}

/// The entry info of a main-loop turn of `owner` in `conversation`.
pub fn info(turn_id: &str, owner: PrincipalId, conversation: Uuid, detail: bool, members: bool) -> EntryInfo {
    EntryInfo {
        turn_id: turn_id.to_string(),
        kind: EntryKind::Inbound,
        parent_turn_id: None,
        run: None,
        owner,
        owner_name: Some("alice".into()),
        conversation_id: conversation,
        channel_instance: CHAN.into(),
        conversation_ref: "ref".into(),
        conversation_kind: ConversationKind::Direct,
        model: "m".into(),
        context_window_tokens: 200_000,
        detail_allowed: detail,
        members_allowed: members,
    }
}

/// Opens an entry on the hub (a test holds the handle to keep it live, or `end`s it).
pub fn open_entry(aw: &AW, turn_id: &str, owner: PrincipalId, conversation: Uuid, detail: bool, members: bool) -> ActivityTurn {
    aw.hub.open(info(turn_id, owner, conversation, detail, members))
}

/// A tool call that started and finished on `turn`'s tap.
pub fn tool_pair(turn: &ActivityTurn, id: &str, args: Value) {
    let tap = turn.tap();
    tap.tool_started(id, Some(0), "echo__a", Some("because"), &args);
    tap.tool_finished(id, Some(0), "echo__a", None, None, "result-text");
}

pub fn url(aw: &AW, path: &str) -> String {
    format!("http://{}{}", aw.w.addr, path)
}

pub async fn get_as(aw: &AW, bearer: &str, path: &str) -> (u16, Value) {
    let r = aw
        .w
        .http
        .get(url(aw, path))
        .bearer_auth(bearer)
        .send()
        .await
        .unwrap();
    (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
}

pub async fn get_raw(aw: &AW, bearer: Option<&str>, path: &str) -> (u16, String) {
    let mut r = aw.w.http.get(url(aw, path));
    if let Some(b) = bearer {
        r = r.bearer_auth(b);
    }
    let r = r.send().await.unwrap();
    (r.status().as_u16(), r.text().await.unwrap())
}

/// The `authz_audit` rows about activity: `(principal, verb, resource, verdict)`.
pub async fn activity_audit(pool: &PgPool) -> Vec<(Uuid, String, String, String)> {
    sqlx::query_as(
        "SELECT principal, verb, resource, verdict FROM authz_audit WHERE resource LIKE 'activity:%' ORDER BY id",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

/// Mints an API key for alice through her session; the plaintext.
pub async fn mint_key(aw: &AW, name: &str) -> String {
    super::approvals_world::mint_key(&aw.w, name, false).await.1
}
