pub mod checks;
pub mod driver;
pub mod hook_sample;
pub mod keys;
pub mod report;
pub mod sse;
#[cfg(test)]
mod testutil;

pub use checks::{classify_rejection, is_reserved, list_tool_names, qualified_name_ok};
pub use keys::{serve_keys, SharedRing};

use report::{CheckResult, Status, SuiteReport};
use std::time::Duration;

/// (id, title); titles carry the guide section. The docs gate parses these ids.
pub const CHECKS: &[(&str, &str)] = &[
    ("C1", "initialize (guide 5i)"),
    ("C2", "notifications/initialized (guide 5i)"),
    ("C3", "tools/list (guide 5i)"),
    ("C4", "unknown tool (guide 5i, health)"),
    ("C5", "named tool (guide 2)"),
    ("C6", "missing token (guide 5b)"),
    ("C7", "forged token (guide 5b)"),
    ("C8", "wrong audience (guide 5b)"),
    ("C9", "expired token (guide 5b)"),
    ("C10", "wrong token type (guide 5b)"),
    ("C11", "probe token (guide health)"),
    ("C12", "key rotation (guide 5b)"),
    ("C13", "session close (guide 5i)"),
    ("C14", "no redirects (guide 5i)"),
    ("C15", "probe token refused on tools/call (guide 5m)"),
    ("C16", "lifecycle token refused on tools/call (guide 5m)"),
    ("C17", "hook call (guide 5n / server guide hooks)"),
    ("C18", "task_event token refused on tools/call (guide 5o)"),
];

pub struct SuiteConfig {
    pub url: String,
    pub audience: String,
    pub ring: SharedRing,
    /// Some = serve /keys on it (default mode); None = `--signing-key-file` mode.
    pub keys_listener: Option<tokio::net::TcpListener>,
    pub tool: Option<(String, serde_json::Value)>,
    /// `--hook`: either spelling of `on_attachment`, `on_turn_pre`, `on_turn_post`, `on_tool_result`, `on_tool_call`, `on_turn_reply` or `on_task_complete`; enables C17.
    pub hook: Option<String>,
    pub wait: Duration,
}

pub async fn run_capability_suite(cfg: SuiteConfig) -> SuiteReport {
    let serve = cfg.keys_listener.is_some();
    if let Some(l) = cfg.keys_listener {
        if let Ok(a) = l.local_addr() {
            eprintln!("point the capability's KUBECLAW_BROKER_URL at http://{a}");
        }
        tokio::spawn(serve_keys(l, cfg.ring.clone()));
    }
    let ctx = checks::Ctx {
        driver: driver::Driver::new(&cfg.url),
        audience: cfg.audience,
        ring: cfg.ring,
        tool: cfg.tool,
        hook: cfg.hook,
        serve_keys: serve,
    };
    // Wait for the capability to answer at all (any HTTP answer counts).
    let deadline = tokio::time::Instant::now() + cfg.wait;
    loop {
        let t = keys::identity_token(&ctx.ring, &ctx.audience).ok();
        if ctx.driver.initialize(t.as_deref()).await.is_ok()
            || tokio::time::Instant::now() >= deadline
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    let c1 = ctx.c1().await;
    if c1.status != Status::Pass {
        let mut results = vec![c1];
        for (id, title) in &CHECKS[1..] {
            results.push(CheckResult {
                id,
                title,
                status: Status::Skip,
                detail: "initialize failed".into(),
            });
        }
        return SuiteReport { results };
    }
    // C15-C18 run before C14 so C14 still sees every request; they are reported after it, in id order.
    let c15 = ctx.c15().await;
    let c16 = ctx.c16().await;
    let c17 = ctx.c17().await;
    let c18 = ctx.c18().await;
    let results = vec![
        c1,
        ctx.c2().await,
        ctx.c3().await,
        ctx.c4().await,
        ctx.c5().await,
        ctx.c6().await,
        ctx.c7().await,
        ctx.c8().await,
        ctx.c9().await,
        ctx.c10().await,
        ctx.c11().await,
        ctx.c12().await,
        ctx.c13().await,
        ctx.c14(),
        c15,
        c16,
        c17,
        c18,
    ];
    SuiteReport { results }
}
