//! An operator configures `kubeclaw/sandbox_exec` for capability-started background runs through the admin API: the profile names it
//! exactly, the manifest's `uses.agents` entry opts in with `approvals: true` (optionally with a ceiling naming it), and the user holds
//! the sandbox grant. The run is offered the tool only with all three. Real admin API and gateway start, real Postgres, scripted model.

mod common;

use common::cbr_world::*;
use kubeclaw_coordinator::turn::sandbox::SANDBOX_EXEC_TOOL;
use kubeclaw_store::sandbox::SandboxManifest;
use serde_json::{json, Value};
use uuid::Uuid;

const IMAGE: &str =
    "registry.example/box@sha256:0000000000000000000000000000000000000000000000000000000000000000";

fn sandbox(name: &str) -> SandboxManifest {
    SandboxManifest {
        name: name.to_string(),
        image: IMAGE.to_string(),
        description: format!("the {name} sandbox"),
        commands: json!({"mode": "any"}),
        network: "none".to_string(),
        credentials: vec![],
        runtime_class: None,
        limits: json!({"timeout_seconds": 60, "cpu": "1", "memory": "512Mi", "output_max_bytes": 262_144, "work_mib": 256}),
        approval: "always".to_string(),
        warm: None,
        run_as: None,
        volumes: vec![],
        export: true,
    }
}

struct Sbx {
    w: W,
    h: Http,
    addr: std::net::SocketAddr,
    token: String,
}

/// alice with the sandbox `box1` (granted when `granted`), the admin API over the world's pool and her admin grants.
async fn sbx_world(granted: bool) -> Sbx {
    let w = world_opts(Opts {
        events: vec![reply("REPORT"), reply("REPORT")],
        sandbox_exec: true,
        ..Opts::default()
    })
    .await;
    kubeclaw_store::sandbox::put(&w.pool, &sandbox("box1"))
        .await
        .unwrap();
    if granted {
        common::grant_both(&w.pool, &w.alice, "chan-1", "sandbox:box1").await;
    }
    for resource in ["admin:agent_profiles", "admin:capabilities"] {
        common::grant_role(&w.pool, "user", &w.alice.0.to_string(), "admin", resource).await;
    }
    common::grant_both(&w.pool, &w.alice, "chan-1", "agent:sbxrun").await;
    let h = serve(&w, |s| s, true).await;
    let addr =
        common::spawn_admin_server_with_turns(w.pool.clone(), w.deps.turn_control.clone()).await;
    common::approvals_world::seed_password(&w.pool, w.alice).await;
    let token = common::http_login(addr, "alice", common::approvals_world::PASSWORD).await;
    Sbx { w, h, addr, token }
}

impl Sbx {
    async fn put(&self, path: &str, body: &Value) -> (u16, Value) {
        let r = reqwest::Client::new()
            .put(format!("http://{}{path}", self.addr))
            .bearer_auth(&self.token)
            .json(body)
            .send()
            .await
            .unwrap();
        (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
    }

    async fn put_profile(&self, tools: Value) {
        let body =
            json!({"description": "runs scripts", "system_prompt": "Be brief.", "tools": tools});
        let (st, v) = self.put("/admin/agent-profiles/sbxrun", &body).await;
        assert!(st == 201 || st == 200, "{st} {v}");
        assert_eq!(v["warnings"], json!([]), "no unmatched-tool warning: {v}");
    }

    /// PUTs the capability `echo` with this `uses.agents` entry.
    async fn put_uses(&self, entry: Value) {
        let mut m = common::admin_http::manifest("echo", None);
        m["uses"] = json!({"tasks": true, "agents": [entry]});
        let (st, v) = self.put("/admin/registry/capabilities/echo", &m).await;
        assert!(st == 201 || st == 200, "{st} {v}");
    }

    /// Starts a background run of `sbxrun` through the gateway; its stored effective tools.
    async fn start(&self) -> Vec<String> {
        let body = json!({"profile": "sbxrun", "task": "scan", "background": true});
        let (st, v) = self.h.post(&self.h.token(&self.w), None, &body).await;
        assert_eq!(st, 202, "{v}");
        let run: Uuid = v["id"].as_str().unwrap().parse().unwrap();
        let tools: Value =
            sqlx::query_scalar("SELECT effective_tools FROM agent_run WHERE id = $1")
                .bind(run)
                .fetch_one(&self.w.pool)
                .await
                .unwrap();
        tools
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t.as_str().unwrap().to_string())
            .collect()
    }
}

fn has_sandbox(tools: &[String]) -> bool {
    tools.iter().any(|t| t == SANDBOX_EXEC_TOOL)
}

#[tokio::test]
async fn a_run_is_offered_the_sandbox_with_the_opt_in_the_exact_profile_item_and_the_grant() {
    let s = sbx_world(true).await;
    s.put_profile(json!([SANDBOX_EXEC_TOOL])).await;
    s.put_uses(json!({"profile": "sbxrun", "approvals": true}))
        .await;
    let tools = s.start().await;
    assert!(has_sandbox(&tools), "{tools:?}");
}

#[tokio::test]
async fn a_ceiling_naming_the_sandbox_keeps_it_and_a_ceiling_without_it_drops_it() {
    let s = sbx_world(true).await;
    s.put_profile(json!([SANDBOX_EXEC_TOOL])).await;
    s.put_uses(json!({"profile": "sbxrun", "approvals": true, "tools": [SANDBOX_EXEC_TOOL]}))
        .await;
    assert!(has_sandbox(&s.start().await));
    s.put_uses(json!({"profile": "sbxrun", "approvals": true, "tools": ["plain"]}))
        .await;
    let tools = s.start().await;
    assert!(!has_sandbox(&tools), "{tools:?}");
}

#[tokio::test]
async fn a_run_is_not_offered_the_sandbox_without_the_opt_in() {
    let s = sbx_world(true).await;
    s.put_profile(json!([SANDBOX_EXEC_TOOL])).await;
    s.put_uses(json!("sbxrun")).await;
    let tools = s.start().await;
    assert!(!has_sandbox(&tools), "{tools:?}");
}

#[tokio::test]
async fn a_run_is_not_offered_the_sandbox_without_the_sandbox_grant() {
    let s = sbx_world(false).await;
    s.put_profile(json!([SANDBOX_EXEC_TOOL])).await;
    s.put_uses(json!({"profile": "sbxrun", "approvals": true}))
        .await;
    let tools = s.start().await;
    assert!(!has_sandbox(&tools), "{tools:?}");
}

#[tokio::test]
async fn a_star_profile_never_selects_the_sandbox() {
    let s = sbx_world(true).await;
    s.put_profile(json!(["*"])).await;
    s.put_uses(json!({"profile": "sbxrun", "approvals": true}))
        .await;
    let tools = s.start().await;
    assert!(!has_sandbox(&tools), "{tools:?}");
}
