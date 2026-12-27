//! The 18 capability checks (C1-C18). One `async fn` per check on [`Ctx`].
use crate::driver::{Driver, Rpc};
use crate::keys::{
    active_kid, forged_token, identity_token, lifecycle_token, probe_token, rotate,
    short_lived_token, task_event_token, wrong_typ_token, SharedRing,
};
use crate::report::{CheckResult, Status};
use crate::CHECKS;
use serde_json::{json, Value};
use std::time::Duration;

const MAX_PAGES: usize = 50;
const UNKNOWN_TOOL: &str = "kubeclaw-conformance-no-such-tool";

pub struct Ctx {
    pub driver: Driver,
    pub audience: String,
    pub ring: SharedRing,
    pub tool: Option<(String, Value)>,
    pub hook: Option<String>,
    pub serve_keys: bool,
}

fn res(id: &'static str, status: Status, detail: impl Into<String>) -> CheckResult {
    let (id, title) = CHECKS
        .iter()
        .find(|(i, _)| *i == id)
        .copied()
        .expect("known check id");
    CheckResult {
        id,
        title,
        status,
        detail: detail.into(),
    }
}

fn pass(id: &'static str, d: impl Into<String>) -> CheckResult {
    res(id, Status::Pass, d)
}
fn fail(id: &'static str, d: impl Into<String>) -> CheckResult {
    res(id, Status::Fail, d)
}
fn skip(id: &'static str, d: impl Into<String>) -> CheckResult {
    res(id, Status::Skip, d)
}

/// Reserved hook tool names: `kubeclaw/…` and its dotted alias `kubeclaw.…`. Duplicated from the store crate's
/// `hook_names::is_reserved_hook_prefix` on purpose: this kit depends on nothing but the capability SDK.
pub fn is_reserved(name: &str) -> bool {
    name.starts_with("kubeclaw/") || name.starts_with("kubeclaw.")
}

/// The coordinator exposes tools as `<audience>__<name>`: 1-64 chars of `[A-Za-z0-9_-]`.
pub fn qualified_name_ok(aud: &str, name: &str) -> bool {
    let q = format!("{aud}__{name}");
    (1..=64).contains(&q.len())
        && q.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Ok(detail) = the request was rejected; Err(detail) = it was not.
/// Rejected iff HTTP 4xx, or HTTP 2xx whose body decoded to a JSON-RPC error (the reference
/// capability answers bad tokens that way). Anything else (a result, an undecodable 2xx, 1xx, 3xx,
/// 5xx) is not a clear rejection.
pub fn classify_rejection(status: u16, rpc: &Result<Rpc, String>) -> Result<String, String> {
    match status {
        400..=499 => Ok(format!("rejected (HTTP {status})")),
        500..=u16::MAX => Err(format!(
            "5xx (HTTP {status}): a bad token must be refused, not crash the server"
        )),
        200..=299 => match rpc {
            Ok(Rpc::Error(_)) => Ok(format!("rejected (HTTP {status} + JSON-RPC error)")),
            Ok(Rpc::Result(_)) => Err(format!("accepted: HTTP {status} carried a JSON-RPC result")),
            Err(_) => Err(format!(
                "ambiguous: HTTP {status} without a JSON-RPC error; reject with 401/403 or a JSON-RPC error"
            )),
        },
        300..=399 => Err(format!("redirected (HTTP {status}); reject with 401/403")),
        _ => Err(format!("unexpected HTTP {status}; reject with 401/403")),
    }
}

/// Plain-text description of a failed initialize (status + message).
fn describe_init(o: &crate::driver::Opened) -> String {
    match &o.init_rpc {
        Ok(Rpc::Error(e)) => format!("HTTP {}: JSON-RPC error {e}", o.init.status),
        Ok(Rpc::Result(_)) => format!("HTTP {}: ok", o.init.status),
        Err(e) => e.clone(),
    }
}

fn trunc(s: &str) -> String {
    s.chars().take(200).collect()
}

fn meta() -> Value {
    json!({
        "kubeclaw/turn_id": "conformance-turn",
        "kubeclaw/tool_use_id": "conformance-tool-use",
        "kubeclaw/max_response_bytes": 1048576,
        "kubeclaw/tasks_allowed": true
    })
}

/// Pages `tools/list` (cursor from page 2). Returns (tools, pages).
pub(crate) async fn list_all(
    d: &Driver,
    token: &str,
    session: Option<&str>,
) -> Result<(Vec<Value>, usize), String> {
    let mut tools = Vec::new();
    let mut cursor: Option<String> = None;
    for page in 1..=MAX_PAGES {
        let params = match &cursor {
            Some(c) => json!({"cursor": c}),
            None => json!({}),
        };
        let (reply, rpc) = d.call(token, session, "tools/list", params).await?;
        let r = match rpc {
            Ok(Rpc::Result(r)) => r,
            Ok(Rpc::Error(e)) => return Err(format!("tools/list returned a JSON-RPC error: {e}")),
            Err(e) => return Err(format!("tools/list (HTTP {}): {e}", reply.status)),
        };
        let Some(arr) = r.get("tools").and_then(Value::as_array) else {
            return Err("tools/list result has no `tools` array".into());
        };
        tools.extend(arr.iter().cloned());
        match r.get("nextCursor").and_then(Value::as_str) {
            Some(c) => cursor = Some(c.to_string()),
            None => return Ok((tools, page)),
        }
    }
    Err(format!(
        "tools/list exceeded {MAX_PAGES} pages (endless nextCursor)"
    ))
}

pub async fn list_tool_names(
    url: &str,
    audience: &str,
    ring: &SharedRing,
) -> Result<Vec<String>, String> {
    let d = Driver::new(url);
    let token = identity_token(ring, audience).map_err(|e| e.to_string())?;
    let o = d.open(&token).await?;
    if !matches!(o.init_rpc, Ok(Rpc::Result(_))) {
        return Err(format!("initialize failed: {:?}", o.init_rpc));
    }
    let (tools, _) = list_all(&d, &token, o.session.as_deref()).await?;
    Ok(tools
        .iter()
        .filter_map(|t| t["name"].as_str().map(str::to_string))
        .collect())
}

impl Ctx {
    fn valid(&self) -> Result<String, String> {
        identity_token(&self.ring, &self.audience).map_err(|e| format!("minting token: {e}"))
    }

    /// Best-effort session cleanup; the result is deliberately ignored.
    async fn close(&self, token: &str, session: Option<&str>) {
        if session.is_some() {
            let _ = self.driver.delete(Some(token), session).await;
        }
    }

    pub async fn c1(&self) -> CheckResult {
        let token = match self.valid() {
            Ok(t) => t,
            Err(e) => return fail("C1", e),
        };
        let o = match self.driver.open(&token).await {
            Ok(o) => o,
            Err(e) => return fail("C1", e),
        };
        let r = Self::c1_result(&o);
        self.close(&token, o.session.as_deref()).await;
        r
    }

    fn c1_result(o: &crate::driver::Opened) -> CheckResult {
        match &o.init_rpc {
            Ok(Rpc::Result(r)) => {
                if !r["protocolVersion"].is_string() {
                    return fail("C1", "initialize result has no string `protocolVersion`");
                }
                if !r["capabilities"].is_object() {
                    return fail("C1", "initialize result has no object `capabilities`");
                }
                let how = if o.init.is_sse() { "SSE" } else { "JSON" };
                pass("C1", format!("answered as {how}"))
            }
            Ok(Rpc::Error(e)) => fail("C1", format!("HTTP {}: JSON-RPC error {e}", o.init.status)),
            Err(e) => fail("C1", e.clone()),
        }
    }

    pub async fn c2(&self) -> CheckResult {
        let token = match self.valid() {
            Ok(t) => t,
            Err(e) => return fail("C2", e),
        };
        let o = match self.driver.open(&token).await {
            Ok(o) => o,
            Err(e) => return fail("C2", e),
        };
        if !matches!(o.init_rpc, Ok(Rpc::Result(_))) {
            return skip("C2", "initialize returned no result");
        }
        self.close(&token, o.session.as_deref()).await;
        match o.initialized {
            Ok(r) if (400..500).contains(&r.status) => pass(
                "C2",
                format!("HTTP {}: refused; the coordinator tolerates this, but later tools/* calls may fail if the capability requires the notification", r.status),
            ),
            Ok(r) if r.status < 500 => pass("C2", format!("HTTP {}", r.status)),
            Ok(r) => fail(
                "C2",
                format!("HTTP {}: notification crashed the server", r.status),
            ),
            Err(e) => fail("C2", e),
        }
    }

    pub async fn c3(&self) -> CheckResult {
        let (token, session) = match self.session("C3").await {
            Ok(x) => x,
            Err(r) => return r,
        };
        let r = self.c3_body(&token, session.as_deref()).await;
        self.close(&token, session.as_deref()).await;
        r
    }

    async fn c3_body(&self, token: &str, session: Option<&str>) -> CheckResult {
        let (tools, pages) = match list_all(&self.driver, token, session).await {
            Ok(x) => x,
            Err(e) => return fail("C3", e),
        };
        for t in &tools {
            let name = t["name"].as_str().unwrap_or("");
            if is_reserved(name) {
                continue;
            }
            if name.is_empty() || !qualified_name_ok(&self.audience, name) {
                return fail(
                    "C3",
                    format!(
                        "tool name {name:?} does not qualify as `{}__<name>` (1-64 chars of [A-Za-z0-9_-])",
                        self.audience
                    ),
                );
            }
            if t["inputSchema"]["type"] != "object" {
                return fail(
                    "C3",
                    format!("tool {name:?} inputSchema.type is not \"object\""),
                );
            }
        }
        pass("C3", format!("{} tools over {pages} pages", tools.len()))
    }

    /// Opens a session with a valid token; a failed open is a FAIL result for `id`.
    async fn session(&self, id: &'static str) -> Result<(String, Option<String>), CheckResult> {
        let token = self.valid().map_err(|e| fail(id, e))?;
        self.session_with(id, Ok(token)).await
    }

    /// Like `session`, but with the given token (a `task_event` token for the task hook: a normal token must be REFUSED there).
    async fn session_with(
        &self,
        id: &'static str,
        token: anyhow::Result<String>,
    ) -> Result<(String, Option<String>), CheckResult> {
        let token = token.map_err(|e| fail(id, format!("minting token: {e}")))?;
        let o = self.driver.open(&token).await.map_err(|e| fail(id, e))?;
        if !matches!(o.init_rpc, Ok(Rpc::Result(_))) {
            return Err(fail(
                id,
                format!("initialize failed: {}", describe_init(&o)),
            ));
        }
        Ok((token, o.session))
    }

    pub async fn c4(&self) -> CheckResult {
        let (token, session) = match self.session("C4").await {
            Ok(x) => x,
            Err(r) => return r,
        };
        let r = self.c4_body(&token, session.as_deref()).await;
        self.close(&token, session.as_deref()).await;
        r
    }

    async fn c4_body(&self, token: &str, session: Option<&str>) -> CheckResult {
        let params = json!({"name": UNKNOWN_TOOL, "arguments": {}, "_meta": meta()});
        match self.driver.call(token, session, "tools/call", params).await {
            Err(e) => fail("C4", e),
            Ok((reply, _)) if reply.status != 200 => fail(
                "C4",
                format!("HTTP {}: an unknown tool must answer 200 with an error (health probe relies on it)", reply.status),
            ),
            Ok((_, Ok(Rpc::Error(e)))) => pass(
                "C4",
                format!(
                    "JSON-RPC error {} {}",
                    e["code"],
                    trunc(e["message"].as_str().unwrap_or(""))
                ),
            ),
            Ok((_, Ok(Rpc::Result(r)))) if r["isError"] == true => pass(
                "C4",
                format!("result with isError:true: {}", trunc(&r["content"].to_string())),
            ),
            Ok((_, Ok(Rpc::Result(_)))) => fail("C4", "unknown tool succeeded"),
            Ok((_, Err(e))) => fail("C4", e),
        }
    }

    pub async fn c5(&self) -> CheckResult {
        let Some((name, args)) = &self.tool else {
            return skip("C5", "no --tool given");
        };
        let (token, session) = match self.session("C5").await {
            Ok(x) => x,
            Err(r) => return r,
        };
        let r = self.c5_body(name, args, &token, session.as_deref()).await;
        self.close(&token, session.as_deref()).await;
        r
    }

    async fn c5_body(
        &self,
        name: &str,
        args: &Value,
        token: &str,
        session: Option<&str>,
    ) -> CheckResult {
        let params = json!({"name": name, "arguments": args, "_meta": meta()});
        match self.driver.call(token, session, "tools/call", params).await {
            Err(e) => fail("C5", e),
            Ok((reply, _)) if reply.status != 200 => fail("C5", format!("HTTP {}", reply.status)),
            Ok((_, Err(e))) => fail("C5", e),
            Ok((_, Ok(Rpc::Error(e)))) => fail("C5", format!("JSON-RPC error: {e}")),
            Ok((_, Ok(Rpc::Result(r)))) => {
                if !r["content"].is_array() {
                    fail("C5", "result has no `content` array")
                } else if r.get("isError").is_some_and(|v| !v.is_boolean()) {
                    fail("C5", "`isError` is not a boolean")
                } else if r["isError"] == true {
                    fail(
                        "C5",
                        format!("tool reported isError:true: {}", r["content"]),
                    )
                } else {
                    pass("C5", format!("tool {name:?} returned content"))
                }
            }
        }
    }

    async fn expect_rejection(
        &self,
        id: &'static str,
        token: Result<Option<String>, String>,
        pass_note: &str,
        fail_note: &str,
    ) -> CheckResult {
        let token = match token {
            Ok(t) => t,
            Err(e) => return fail(id, format!("minting token: {e}")),
        };
        match self.driver.initialize(token.as_deref()).await {
            Err(e) => fail(id, e),
            Ok((reply, rpc)) => match classify_rejection(reply.status, &rpc) {
                Ok(d) => pass(id, format!("{d}{pass_note}")),
                Err(d) => fail(id, format!("{d}{fail_note}")),
            },
        }
    }

    pub async fn c6(&self) -> CheckResult {
        self.expect_rejection("C6", Ok(None), "", "").await
    }

    pub async fn c7(&self) -> CheckResult {
        let t = forged_token(&active_kid(&self.ring), &self.audience).map(Some);
        self.expect_rejection("C7", t.map_err(|e| e.to_string()), "", "")
            .await
    }

    pub async fn c8(&self) -> CheckResult {
        let t = identity_token(&self.ring, "kubeclaw-conformance-other-audience").map(Some);
        self.expect_rejection("C8", t.map_err(|e| e.to_string()), "", "")
            .await
    }

    pub async fn c9(&self) -> CheckResult {
        let t = match short_lived_token(&self.ring, &self.audience) {
            Ok(t) => t,
            Err(e) => return fail("C9", format!("minting token: {e}")),
        };
        tokio::time::sleep(Duration::from_millis(2100)).await;
        self.expect_rejection(
            "C9",
            Ok(Some(t)),
            "",
            "; the token expired 1 s before this request. The coordinator's verifier allows no clock-skew leeway; a verifier with leeway (e.g. jsonwebtoken's default 60 s) would accept it",
        )
        .await
    }

    /// The tokens carry the RIGHT `aud` (and are validly signed), so only a `typ` check can refuse them.
    pub async fn c10(&self) -> CheckResult {
        for typ in ["broker", "tunnel"] {
            let t = wrong_typ_token(&self.ring, &self.audience, typ).map(Some);
            let r = self
                .expect_rejection(
                    "C10",
                    t.map_err(|e| e.to_string()),
                    "",
                    &format!("; a {typ}-typ token with the correct `aud` must be refused: check `typ == \"identity\"` as well as the audience"),
                )
                .await;
            if r.status != Status::Pass {
                return r;
            }
        }
        pass(
            "C10",
            "broker-typ and tunnel-typ tokens with the correct `aud` were rejected",
        )
    }

    pub async fn c11(&self) -> CheckResult {
        let token = match probe_token(&self.ring, &self.audience) {
            Ok(t) => t,
            Err(e) => return fail("C11", format!("minting token: {e}")),
        };
        let o = match self.driver.open(&token).await {
            Ok(o) => o,
            Err(e) => return fail("C11", e),
        };
        if !matches!(o.init_rpc, Ok(Rpc::Result(_))) {
            return fail(
                "C11",
                format!("initialize with the probe token failed: {:?}", o.init_rpc),
            );
        }
        let r = match list_all(&self.driver, &token, o.session.as_deref()).await {
            Ok((t, _)) => pass(
                "C11",
                format!("probe identity initialized and listed {} tools", t.len()),
            ),
            Err(e) => fail("C11", e),
        };
        self.close(&token, o.session.as_deref()).await;
        r
    }

    pub async fn c12(&self) -> CheckResult {
        if !self.serve_keys {
            return skip(
                "C12",
                "--signing-key-file mode (this suite does not own the key set)",
            );
        }
        rotate(&self.ring, "conformance-2");
        let token = match self.valid() {
            Ok(t) => t,
            Err(e) => return fail("C12", e),
        };
        let mut last = String::new();
        for attempt in 1..=3 {
            if attempt > 1 {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            match self.driver.open(&token).await {
                Err(e) => last = e,
                Ok(o) => match o.init_rpc {
                    Ok(Rpc::Result(_)) => {
                        self.close(&token, o.session.as_deref()).await;
                        return pass(
                            "C12",
                            format!(
                            "capability refreshed its keys on the unknown kid (attempt {attempt})"
                        ),
                        );
                    }
                    _ => last = describe_init(&o),
                },
            }
        }
        fail(
            "C12",
            format!("token signed by the rotated key was refused after 3 attempts ({last}); the capability may rate-limit key refreshes (refresh cooldown) after the bad tokens of C7-C10"),
        )
    }

    pub async fn c13(&self) -> CheckResult {
        let token = match self.valid() {
            Ok(t) => t,
            Err(e) => return fail("C13", e),
        };
        let o = match self.driver.open(&token).await {
            Ok(o) => o,
            Err(e) => return fail("C13", e),
        };
        let Some(session) = o.session else {
            return skip("C13", "no Mcp-Session-Id issued");
        };
        match self.driver.delete(Some(&token), Some(&session)).await {
            Err(e) => fail("C13", e),
            Ok(r) if [200, 202, 204, 404, 405].contains(&r.status) => {
                pass("C13", format!("DELETE answered HTTP {}", r.status))
            }
            Ok(r) => fail("C13", format!("DELETE answered HTTP {}", r.status)),
        }
    }

    /// C15 / C16: a probe (or lifecycle) token is a valid identity token, but a normal tool must refuse it.
    ///
    /// A refusal at `initialize` is a FAIL for the probe token (`init_refusal_ok == false`): C11 requires the health probe
    /// identity to be accepted there. For the lifecycle token it counts as a pass: only a capability that declares lifecycle
    /// hooks ever receives one, and the guide (5m) asks that capability to accept it; a capability without hooks may refuse it.
    async fn fence(
        &self,
        id: &'static str,
        token: anyhow::Result<String>,
        what: &str,
        init_refusal_ok: bool,
    ) -> CheckResult {
        let Some((name, args)) = &self.tool else {
            return skip(id, "no --tool given");
        };
        let token = match token {
            Ok(t) => t,
            Err(e) => return fail(id, format!("minting token: {e}")),
        };
        let o = match self.driver.open(&token).await {
            Ok(o) => o,
            Err(e) => return fail(id, e),
        };
        if !matches!(o.init_rpc, Ok(Rpc::Result(_))) {
            return match classify_rejection(o.init.status, &o.init_rpc) {
                Ok(d) if init_refusal_ok => pass(
                    id,
                    format!("{what} token refused already at initialize: {d}"),
                ),
                Ok(d) => fail(
                    id,
                    format!("the {what} token was refused at initialize ({d}); it must be accepted there (C11) and refused only on tools/call"),
                ),
                Err(d) => fail(id, format!("initialize with the {what} token: {d}")),
            };
        }
        let params = json!({"name": name, "arguments": args, "_meta": meta()});
        let guide = if id == "C18" { "5m, 5o" } else { "5m" };
        let r = match self
            .driver
            .call(&token, o.session.as_deref(), "tools/call", params)
            .await
        {
            Err(e) => fail(id, e),
            Ok((reply, rpc)) => match classify_rejection(reply.status, &rpc) {
                Ok(d) => pass(id, format!("{what} token refused on tools/call of {name:?}: {d}")),
                Err(d) => fail(
                    id,
                    format!("{d}; a {what} token must not run a normal tool: refuse `purpose == \"{what}\"` on every other tools/call (guide {guide})"),
                ),
            },
        };
        self.close(&token, o.session.as_deref()).await;
        r
    }

    pub async fn c15(&self) -> CheckResult {
        let t = probe_token(&self.ring, &self.audience);
        self.fence("C15", t, "probe", false).await
    }

    pub async fn c16(&self) -> CheckResult {
        let t = lifecycle_token(&self.ring, &self.audience);
        self.fence("C16", t, "lifecycle", true).await
    }

    /// C18: a task_event token is a valid identity token, but a normal tool must refuse it (a refusal at initialize is tolerated, as for C16).
    pub async fn c18(&self) -> CheckResult {
        let t = task_event_token(&self.ring, &self.audience);
        self.fence("C18", t, "task_event", true).await
    }

    /// C17 (opt-in `--hook`): the attachment, turn-pre, turn-post, tool-result, tool-call, turn-reply or task-complete hook answers its built-in sample payload with a valid, non-error hook result.
    pub async fn c17(&self) -> CheckResult {
        let Some(hook) = &self.hook else {
            return skip("C17", "no --hook given");
        };
        let opened = if crate::hook_sample::is_task_complete_hook(hook) {
            // the generalised fence refuses a normal token on this hook: open with the token the coordinator would send
            self.session_with("C17", task_event_token(&self.ring, &self.audience))
                .await
        } else {
            self.session("C17").await
        };
        let (token, session) = match opened {
            Ok(x) => x,
            Err(r) => return r,
        };
        let arguments = if crate::hook_sample::is_task_complete_hook(hook) {
            crate::hook_sample::sample_task_complete_arguments()
        } else if crate::hook_sample::is_turn_pre_hook(hook) {
            crate::hook_sample::sample_turn_pre_arguments()
        } else if crate::hook_sample::is_turn_post_hook(hook) {
            crate::hook_sample::sample_turn_post_arguments()
        } else if crate::hook_sample::is_tool_result_hook(hook) {
            crate::hook_sample::sample_tool_result_arguments()
        } else if crate::hook_sample::is_tool_call_hook(hook) {
            crate::hook_sample::sample_tool_call_arguments()
        } else if crate::hook_sample::is_turn_reply_hook(hook) {
            crate::hook_sample::sample_turn_reply_arguments()
        } else {
            crate::hook_sample::sample_arguments()
        };
        let params = json!({"name": hook, "arguments": arguments, "_meta": meta()});
        let r = match self
            .driver
            .call(&token, session.as_deref(), "tools/call", params)
            .await
        {
            Err(e) => fail("C17", e),
            Ok((reply, _)) if reply.status != 200 => fail("C17", format!("HTTP {}", reply.status)),
            Ok((_, Err(e))) => fail("C17", e),
            Ok((_, Ok(Rpc::Error(e)))) => fail("C17", format!("JSON-RPC error: {e}")),
            Ok((_, Ok(Rpc::Result(r)))) => match crate::hook_sample::check_hook_result_for(hook, &r) {
                Ok(d) => pass("C17", format!("{hook} answered the sample payload: {d}")),
                Err(d) => fail("C17", d),
            },
        };
        self.close(&token, session.as_deref()).await;
        r
    }

    /// Runs last so it sees every request the suite made.
    pub fn c14(&self) -> CheckResult {
        let r = self.driver.redirects();
        if r.is_empty() {
            pass(
                "C14",
                format!("no 3xx seen in {} requests", self.driver.request_count()),
            )
        } else {
            fail("C14", format!("redirects seen: {}", r.join("; ")))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{spawn_fake, Handler};
    use axum::http::Method;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Copy, PartialEq)]
    enum Unknown {
        Http500,
        RpcErr,
        IsError,
        Success,
    }

    #[derive(Clone)]
    struct Fake {
        sse: bool,
        session: bool,
        notif: u16,
        del: u16,
        tools: Value,
        endless: bool,
        unknown: Unknown,
        call_result: Value,
        redirect_list: bool,
        init_reject: Arc<Mutex<usize>>,
        /// Refuse (401) a bearer-less request or one whose `aud` is not "echo".
        check_aud: bool,
        /// Refuse (401) a bearer whose `typ` is not "identity".
        check_typ: bool,
        /// Refuse (JSON-RPC error) a `tools/call` carrying `purpose` probe / lifecycle.
        fence_probe: bool,
        fence_lifecycle: bool,
        /// Refuse (JSON-RPC error) a `tools/call` carrying `purpose` task_event (what a capability that built the C18 fence does).
        fence_task_event: bool,
        /// Refuse a `tools/call` of the task hook unless the token carries `purpose` task_event (what a capability that serves the hook does).
        task_hook_needs_purpose: bool,
        /// Refuse (401) `initialize` carrying a probe or lifecycle token.
        refuse_purpose_at_init: bool,
        log: Arc<Mutex<Vec<Value>>>,
    }

    impl Fake {
        fn new() -> Fake {
            Fake {
                sse: false,
                session: true,
                notif: 202,
                del: 204,
                tools: json!([{"name":"t","inputSchema":{"type":"object"}}]),
                endless: false,
                unknown: Unknown::RpcErr,
                call_result: json!({"content":[{"type":"text","text":"ok"}],"isError":false}),
                redirect_list: false,
                init_reject: Default::default(),
                check_aud: false,
                check_typ: false,
                fence_probe: false,
                fence_lifecycle: false,
                fence_task_event: false,
                task_hook_needs_purpose: false,
                refuse_purpose_at_init: false,
                log: Default::default(),
            }
        }

        async fn spawn(&self) -> String {
            let f = self.clone();
            let h: Handler = Arc::new(move |m: &Method, hd, body: Value| {
                f.log.lock().unwrap().push(body.clone());
                let claims = bearer_claims(hd);
                if f.refuse_purpose_at_init
                    && body["method"] == "initialize"
                    && (claims["purpose"] == "probe"
                        || claims["purpose"] == "lifecycle"
                        || claims["purpose"] == "task_event")
                {
                    return (401, vec![], "denied".into());
                }
                if f.check_aud || f.check_typ {
                    let aud_ok = claims["aud"] == "echo";
                    let typ_ok = claims["typ"] == "identity";
                    if (f.check_aud && !aud_ok) || (f.check_typ && !typ_ok) {
                        return (401, vec![], "denied".into());
                    }
                }
                if m == Method::DELETE {
                    return (f.del, vec![], String::new());
                }
                let method = body["method"].as_str().unwrap_or("");
                let id = body["id"].clone();
                if id.is_null() {
                    return (f.notif, vec![], String::new());
                }
                let reply = |v: Value| -> (u16, Vec<(String, String)>, String) {
                    let full = {
                        let mut v = v;
                        v["jsonrpc"] = json!("2.0");
                        v["id"] = id.clone();
                        v
                    };
                    let mut hdrs = vec![];
                    if f.session {
                        hdrs.push(("mcp-session-id".into(), "s1".into()));
                    }
                    if f.sse {
                        hdrs.push(("content-type".into(), "text/event-stream".into()));
                        let note = json!({"jsonrpc":"2.0","method":"notifications/progress"});
                        (
                            200,
                            hdrs,
                            format!("id: 1\ndata:\n\ndata: {note}\n\ndata: {full}\n\n"),
                        )
                    } else {
                        hdrs.push(("content-type".into(), "application/json".into()));
                        (200, hdrs, full.to_string())
                    }
                };
                match method {
                    "initialize"
                        if {
                            let mut n = f.init_reject.lock().unwrap();
                            let r = *n > 0;
                            *n = n.saturating_sub(1);
                            r
                        } =>
                    {
                        (401, vec![], "denied".into())
                    }
                    "initialize" => {
                        reply(json!({"result":{"protocolVersion":"2025-06-18","capabilities":{}}}))
                    }
                    "tools/list" if f.redirect_list => {
                        (302, vec![("location".into(), "/x".into())], String::new())
                    }
                    "tools/list" if f.endless => {
                        reply(json!({"result":{"tools":f.tools,"nextCursor":"n"}}))
                    }
                    "tools/list" => reply(json!({"result":{"tools":f.tools}})),
                    "tools/call" if body["params"]["name"] == UNKNOWN_TOOL => match f.unknown {
                        Unknown::Http500 => (500, vec![], "boom".into()),
                        Unknown::RpcErr => {
                            reply(json!({"error":{"code":-32602,"message":"unknown"}}))
                        }
                        Unknown::IsError => reply(json!({"result":{"content":[],"isError":true}})),
                        Unknown::Success => reply(json!({"result":{"content":[]}})),
                    },
                    "tools/call"
                        if (f.fence_probe && claims["purpose"] == "probe")
                            || (f.fence_lifecycle && claims["purpose"] == "lifecycle")
                            || (f.fence_task_event && claims["purpose"] == "task_event") =>
                    {
                        reply(json!({"error":{"code":-32001,"message":"purpose fence"}}))
                    }
                    "tools/call"
                        if f.task_hook_needs_purpose
                            && crate::hook_sample::is_task_complete_hook(
                                body["params"]["name"].as_str().unwrap_or(""),
                            )
                            && claims["purpose"] != "task_event" =>
                    {
                        reply(json!({"error":{"code":-32001,"message":"the task hook needs a task_event token"}}))
                    }
                    "tools/call" => reply(json!({"result":f.call_result})),
                    _ => reply(json!({"error":{"code":-32601,"message":"nope"}})),
                }
            });
            spawn_fake(h).await
        }

        async fn ctx(&self, tool: Option<(String, Value)>) -> Ctx {
            ctx_for(&self.spawn().await, tool)
        }
    }

    fn ring() -> SharedRing {
        Arc::new(Mutex::new(kubeclaw_capability_sdk::KeyRing::generate(
            "conformance-1",
        )))
    }

    /// The JWT payload of the `Authorization: Bearer` header (signature NOT checked: a fake), or Null.
    fn bearer_claims(hd: &axum::http::HeaderMap) -> Value {
        use base64::Engine;
        hd.get("authorization")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .and_then(|t| t.split('.').nth(1))
            .and_then(|p| {
                base64::engine::general_purpose::URL_SAFE_NO_PAD
                    .decode(p)
                    .ok()
            })
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or(Value::Null)
    }

    fn ctx_for(url: &str, tool: Option<(String, Value)>) -> Ctx {
        Ctx {
            driver: Driver::new(url),
            audience: "echo".into(),
            ring: ring(),
            tool,
            hook: None,
            serve_keys: false,
        }
    }

    #[test]
    fn name_helpers() {
        assert!(qualified_name_ok("echo", "echo"));
        assert!(!qualified_name_ok("echo", "has space"));
        assert!(!qualified_name_ok("echo", &"a".repeat(70)));
        assert!(is_reserved("kubeclaw/on_x"));
        assert!(is_reserved("kubeclaw.on_x"));
        assert!(!is_reserved("kubeclaw_on_x"));
        assert!(!is_reserved("echo"));
    }

    #[test]
    fn classify() {
        let e = |s: &str| -> Result<Rpc, String> { Err(s.into()) };
        assert!(classify_rejection(401, &e("HTTP 401"))
            .unwrap()
            .contains("HTTP 401"));
        assert!(classify_rejection(403, &e("HTTP 403")).is_ok());
        assert!(classify_rejection(200, &Ok(Rpc::Error(json!({})))).is_ok());
        assert!(classify_rejection(200, &Ok(Rpc::Result(json!({}))))
            .unwrap_err()
            .contains("accepted"));
        assert!(classify_rejection(500, &e("HTTP 500"))
            .unwrap_err()
            .contains("5xx"));
        for st in [200u16, 204] {
            let d = classify_rejection(st, &e("empty")).unwrap_err();
            assert!(d.contains("ambiguous"), "{d}");
        }
        assert!(classify_rejection(200, &e("<html>nope</html>")).is_err());
        assert!(classify_rejection(302, &e("HTTP 302"))
            .unwrap_err()
            .contains("redirected"));
        assert!(classify_rejection(101, &e("x"))
            .unwrap_err()
            .contains("unexpected"));
        assert!(classify_rejection(404, &e("HTTP 404")).is_ok());
        assert!(classify_rejection(429, &e("HTTP 429")).is_ok());
    }

    #[tokio::test]
    async fn probe_sessions_are_closed_and_failures_ignored() {
        let mut f = Fake::new();
        f.del = 500; // a failing cleanup DELETE must not affect the check
        let ctx = f.ctx(None).await;
        assert_eq!(ctx.c3().await.status, Status::Pass);
        assert_eq!(ctx.c4().await.status, Status::Pass);
        let deletes = f.log.lock().unwrap().iter().filter(|b| b.is_null()).count();
        assert_eq!(deletes, 2);
    }

    #[tokio::test]
    async fn c1_fails_rest_skip() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://127.0.0.1:{}/mcp", l.local_addr().unwrap().port());
        drop(l);
        let rep = crate::run_capability_suite(crate::SuiteConfig {
            url,
            audience: "echo".into(),
            ring: ring(),
            keys_listener: None,
            tool: None,
            hook: None,
            wait: Duration::ZERO,
        })
        .await;
        assert_eq!(rep.results.len(), 18);
        for (r, (id, _)) in rep.results.iter().zip(CHECKS) {
            assert_eq!(r.id, *id);
        }
        assert_eq!(rep.results[0].status, Status::Fail);
        for r in &rep.results[1..] {
            assert_eq!(r.status, Status::Skip);
            assert_eq!(r.detail, "initialize failed");
        }
        assert_eq!(rep.exit_code(), 1);
    }

    /// One full run against a fake that accepts any token: C6-C10 must be detected as FAIL.
    #[tokio::test]
    async fn full_run_conforming_sse_fake() {
        let mut f = Fake::new();
        f.sse = true;
        let rep = crate::run_capability_suite(crate::SuiteConfig {
            url: f.spawn().await,
            audience: "echo".into(),
            ring: ring(),
            keys_listener: None,
            tool: None,
            hook: None,
            wait: Duration::ZERO,
        })
        .await;
        let st = |i: usize| rep.results[i].status;
        assert!(
            rep.results[0].detail.contains("SSE"),
            "{:?}",
            rep.results[0]
        );
        for i in [0, 1, 2, 3, 12, 13] {
            assert_eq!(st(i), Status::Pass, "{:?}", rep.results[i]);
        }
        assert_eq!(st(4), Status::Skip);
        for i in 5..=9 {
            assert_eq!(st(i), Status::Fail, "{:?}", rep.results[i]);
        }
        assert_eq!(st(10), Status::Pass);
        assert_eq!(st(11), Status::Skip);
        assert_eq!(st(14), Status::Skip, "C15 needs --tool");
        assert_eq!(st(15), Status::Skip, "C16 needs --tool");
    }

    #[tokio::test]
    async fn c3_endless_cursor() {
        let mut f = Fake::new();
        f.endless = true;
        let c = f.ctx(None).await;
        let r = tokio::time::timeout(Duration::from_secs(8), c.c3())
            .await
            .unwrap();
        assert_eq!(r.status, Status::Fail);
        assert!(r.detail.contains("50 pages"), "{}", r.detail);
    }

    #[tokio::test]
    async fn c3_reserved_skipped() {
        let mut f = Fake::new();
        f.tools = json!([{"name":"kubeclaw/on_turn_pre"},{"name":"ok_tool","inputSchema":{"type":"object"}}]);
        let r = f.ctx(None).await.c3().await;
        assert_eq!(r.status, Status::Pass, "{}", r.detail);
    }

    #[tokio::test]
    async fn c3_dotted_reserved_skipped() {
        let mut f = Fake::new();
        f.tools = json!([{"name":"kubeclaw.on_turn_pre"},{"name":"kubeclaw.on_attachment"},{"name":"ok_tool","inputSchema":{"type":"object"}}]);
        let r = f.ctx(None).await.c3().await;
        assert_eq!(r.status, Status::Pass, "{}", r.detail);
    }

    #[tokio::test]
    async fn c3_bad_schema_and_name() {
        let mut f = Fake::new();
        f.tools = json!([{"name":"strtool","inputSchema":{"type":"string"}}]);
        let r = f.ctx(None).await.c3().await;
        assert_eq!(r.status, Status::Fail);
        assert!(r.detail.contains("strtool"));
        f.tools = json!([{"name":"bad name","inputSchema":{"type":"object"}}]);
        let r = f.ctx(None).await.c3().await;
        assert_eq!(r.status, Status::Fail);
        assert!(r.detail.contains("bad name"));
    }

    #[tokio::test]
    async fn c4_variants() {
        let mut f = Fake::new();
        for (u, want) in [
            (Unknown::Http500, Status::Fail),
            (Unknown::IsError, Status::Pass),
            (Unknown::Success, Status::Fail),
            (Unknown::RpcErr, Status::Pass),
        ] {
            f.unknown = u;
            let r = f.ctx(None).await.c4().await;
            assert_eq!(r.status, want, "{}", r.detail);
        }
    }

    #[tokio::test]
    async fn c2_variants() {
        let mut f = Fake::new();
        for (n, want) in [
            (404, Status::Pass),
            (503, Status::Fail),
            (202, Status::Pass),
        ] {
            f.notif = n;
            let r = f.ctx(None).await.c2().await;
            assert_eq!(r.status, want, "{n}: {}", r.detail);
        }
    }

    #[tokio::test]
    async fn c13_variants() {
        let mut f = Fake::new();
        for (d, want) in [
            (405, Status::Pass),
            (500, Status::Fail),
            (204, Status::Pass),
        ] {
            f.del = d;
            let r = f.ctx(None).await.c13().await;
            assert_eq!(r.status, want, "{d}: {}", r.detail);
        }
        f.session = false;
        assert_eq!(f.ctx(None).await.c13().await.status, Status::Skip);
    }

    #[tokio::test]
    async fn c14_redirect_fails() {
        let mut f = Fake::new();
        f.redirect_list = true;
        let c = f.ctx(None).await;
        assert_eq!(c.c3().await.status, Status::Fail);
        let r = c.c14();
        assert_eq!(r.status, Status::Fail);
        assert!(
            r.detail.contains("302") && r.detail.contains("/x"),
            "{}",
            r.detail
        );
        // and a clean run passes
        let c = Fake::new().ctx(None).await;
        c.c3().await;
        assert_eq!(c.c14().status, Status::Pass);
    }

    #[tokio::test]
    async fn c17_is_opt_in_and_checks_the_hook_result() {
        let mut f = Fake::new();
        assert_eq!(f.ctx(None).await.c17().await.status, Status::Skip);
        let hooked = |mut c: Ctx| {
            c.hook = Some("kubeclaw.on_attachment".into());
            c
        };
        // the default fake result ({content:[text]}) is a valid hook result; the call carries the sample + _meta
        let r = hooked(f.ctx(None).await).c17().await;
        assert_eq!(r.status, Status::Pass, "{}", r.detail);
        let log = f.log.lock().unwrap().clone();
        let call = log
            .iter()
            .find(|b| b["params"]["name"] == "kubeclaw.on_attachment")
            .expect("hook called by the declared spelling");
        assert_eq!(call["params"]["arguments"]["attachments"][0]["index"], 0);
        assert!(!call["params"]["_meta"]["kubeclaw/turn_id"].is_null());
        for bad in [
            json!({"isError": false}),
            json!({"content": [], "isError": true}),
            json!({"content": [{"type": "text"}]}),
        ] {
            f.call_result = bad;
            assert_eq!(hooked(f.ctx(None).await).c17().await.status, Status::Fail);
        }
        f.call_result = json!({"content": []});
        assert_eq!(hooked(f.ctx(None).await).c17().await.status, Status::Pass);
    }

    #[tokio::test]
    async fn c17_sends_the_turn_pre_sample_to_an_on_turn_pre_hook() {
        let f = Fake::new();
        let mut c = f.ctx(None).await;
        c.hook = Some("kubeclaw/on_turn_pre".into());
        let r = c.c17().await;
        assert_eq!(r.status, Status::Pass, "{}", r.detail);
        let log = f.log.lock().unwrap().clone();
        let call = log
            .iter()
            .find(|b| b["params"]["name"] == "kubeclaw/on_turn_pre")
            .expect("hook called by the declared spelling");
        assert_eq!(
            call["params"]["arguments"],
            crate::hook_sample::sample_turn_pre_arguments()
        );
        assert!(call["params"]["arguments"]["attachments"].is_null());
    }

    #[tokio::test]
    async fn c17_sends_the_tool_result_sample_to_an_on_tool_result_hook() {
        let f = Fake::new();
        let mut c = f.ctx(None).await;
        c.hook = Some("kubeclaw.on_tool_result".into());
        let r = c.c17().await;
        assert_eq!(r.status, Status::Pass, "{}", r.detail);
        let log = f.log.lock().unwrap().clone();
        let call = log
            .iter()
            .find(|b| b["params"]["name"] == "kubeclaw.on_tool_result")
            .expect("hook called by the declared spelling");
        assert_eq!(call["params"]["arguments"], crate::hook_sample::sample_tool_result_arguments());
    }

    #[tokio::test]
    async fn c17_sends_the_turn_post_sample_to_an_on_turn_post_hook() {
        let f = Fake::new();
        let mut c = f.ctx(None).await;
        c.hook = Some("kubeclaw.on_turn_post".into());
        let r = c.c17().await;
        assert_eq!(r.status, Status::Pass, "{}", r.detail);
        let log = f.log.lock().unwrap().clone();
        let call = log
            .iter()
            .find(|b| b["params"]["name"] == "kubeclaw.on_turn_post")
            .expect("hook called by the declared spelling");
        assert_eq!(call["params"]["arguments"], crate::hook_sample::sample_turn_post_arguments());
    }

    #[tokio::test]
    async fn c5_meta_and_shape() {
        let mut f = Fake::new();
        let tool = Some(("t".to_string(), json!({})));
        let r = f.ctx(tool.clone()).await.c5().await;
        assert_eq!(r.status, Status::Pass, "{}", r.detail);
        let log = f.log.lock().unwrap().clone();
        let call = log
            .iter()
            .find(|b| b["params"]["name"] == "t")
            .expect("tools/call sent");
        for k in [
            "kubeclaw/turn_id",
            "kubeclaw/tool_use_id",
            "kubeclaw/max_response_bytes",
            "kubeclaw/tasks_allowed",
        ] {
            assert!(!call["params"]["_meta"][k].is_null(), "missing {k}");
        }
        f.call_result = json!({"isError": false});
        assert_eq!(f.ctx(tool.clone()).await.c5().await.status, Status::Fail);
        f.call_result = json!({"content":[],"isError":"x"});
        assert_eq!(f.ctx(tool).await.c5().await.status, Status::Fail);
        assert_eq!(Fake::new().ctx(None).await.c5().await.status, Status::Skip);
    }

    #[tokio::test]
    async fn detail_improvements() {
        let f = Fake::new();
        let r = f.ctx(None).await.c4().await;
        assert!(
            r.detail.contains("-32602") && r.detail.contains("unknown"),
            "{}",
            r.detail
        );
        let mut g = Fake::new();
        g.notif = 404;
        let r = g.ctx(None).await.c2().await;
        assert!(r.detail.contains("tools/*"), "{}", r.detail);
        let c = f.ctx(None).await;
        // accept-anything fake: C10 fails and the detail says to check `typ`.
        let r = c.c10().await;
        assert_eq!(r.status, Status::Fail);
        assert!(r.detail.contains("check `typ"), "{}", r.detail);
        c.c3().await;
        let r = c.c14();
        assert!(
            r.detail.contains("requests") && !r.detail.contains(" 0 requests"),
            "{}",
            r.detail
        );
        // a failed initialize in session() is plain text, not Debug output.
        let mut h = Fake::new();
        h.init_reject = Arc::new(Mutex::new(1));
        let r = h.ctx(None).await.c3().await;
        assert_eq!(r.status, Status::Fail);
        assert!(
            r.detail.contains("HTTP 401") && !r.detail.contains("Err("),
            "{}",
            r.detail
        );
    }

    #[tokio::test]
    async fn c10_fails_a_verifier_that_checks_aud_but_not_typ() {
        let mut f = Fake::new();
        f.check_aud = true;
        let r = f.ctx(None).await.c10().await;
        assert_eq!(r.status, Status::Fail, "{}", r.detail);
        assert!(r.detail.contains("accepted"), "{}", r.detail);
        // control: the same fake that also checks typ passes, so the failure above is the typ gap alone.
        f.check_typ = true;
        let r = f.ctx(None).await.c10().await;
        assert_eq!(r.status, Status::Pass, "{}", r.detail);
    }

    #[tokio::test]
    async fn fence_checks_skip_without_tool_and_pass_when_fenced() {
        let tool = Some(("t".to_string(), json!({})));
        let mut f = Fake::new();
        f.fence_probe = true;
        f.fence_lifecycle = true;
        let c = f.ctx(None).await;
        assert_eq!(c.c15().await.status, Status::Skip);
        assert_eq!(c.c16().await.status, Status::Skip);
        let c = f.ctx(tool).await;
        let (a, b) = (c.c15().await, c.c16().await);
        assert_eq!(a.status, Status::Pass, "{}", a.detail);
        assert_eq!(b.status, Status::Pass, "{}", b.detail);
    }

    #[tokio::test]
    async fn c15_fails_a_probe_token_refused_at_initialize_but_c16_accepts_that_for_lifecycle() {
        let tool = Some(("t".to_string(), json!({})));
        let mut f = Fake::new();
        f.refuse_purpose_at_init = true;
        let c = f.ctx(tool).await;
        let r = c.c15().await;
        assert_eq!(r.status, Status::Fail, "{}", r.detail);
        assert!(r.detail.contains("C11"), "{}", r.detail);
        assert_eq!(c.c16().await.status, Status::Pass);
    }

    #[tokio::test]
    async fn fence_checks_fail_a_server_that_accepts_those_tokens_on_tools_call() {
        let tool = Some(("t".to_string(), json!({})));
        // Only the probe fence: C15 passes, C16 fails (and vice versa), so each check tests its own token.
        let mut f = Fake::new();
        f.fence_probe = true;
        let c = f.ctx(tool.clone()).await;
        assert_eq!(c.c15().await.status, Status::Pass);
        let r = c.c16().await;
        assert_eq!(r.status, Status::Fail, "{}", r.detail);
        assert!(r.detail.contains("accepted"), "{}", r.detail);
        let mut f = Fake::new();
        f.fence_lifecycle = true;
        let c = f.ctx(tool).await;
        let r = c.c15().await;
        assert_eq!(r.status, Status::Fail, "{}", r.detail);
        assert_eq!(c.c16().await.status, Status::Pass);
    }

    #[tokio::test]
    async fn c18_skips_without_a_tool_passes_when_fenced_and_fails_a_pre_c18_capability() {
        let tool = Some(("t".to_string(), json!({})));
        let mut f = Fake::new();
        f.fence_probe = true;
        f.fence_lifecycle = true;
        assert_eq!(f.ctx(None).await.c18().await.status, Status::Skip);
        // The BREAKING case (CHANGELOG): a capability that fenced exactly probe and lifecycle passes C15/C16 and FAILS C18.
        let c = f.ctx(tool.clone()).await;
        assert_eq!(c.c15().await.status, Status::Pass);
        assert_eq!(c.c16().await.status, Status::Pass);
        let r = c.c18().await;
        assert_eq!(r.status, Status::Fail, "{}", r.detail);
        assert!(
            r.detail.contains("accepted") && r.detail.contains("task_event"),
            "{}",
            r.detail
        );
        f.fence_task_event = true;
        let r = f.ctx(tool).await.c18().await;
        assert_eq!(r.status, Status::Pass, "{}", r.detail);
    }

    #[tokio::test]
    async fn c18_tolerates_a_refusal_at_initialize_like_c16() {
        let tool = Some(("t".to_string(), json!({})));
        let mut f = Fake::new();
        f.refuse_purpose_at_init = true;
        let r = f.ctx(tool).await.c18().await;
        assert_eq!(r.status, Status::Pass, "{}", r.detail);
    }

    #[tokio::test]
    async fn c17_opens_the_task_hook_with_a_task_event_token_and_every_other_hook_with_a_normal_one() {
        let mut f = Fake::new();
        f.task_hook_needs_purpose = true;
        for spelling in ["kubeclaw.on_task_complete", "kubeclaw/on_task_complete"] {
            let mut c = f.ctx(None).await;
            c.hook = Some(spelling.into());
            let r = c.c17().await;
            assert_eq!(r.status, Status::Pass, "{spelling}: {}", r.detail);
        }
        let log = f.log.lock().unwrap().clone();
        let call = log
            .iter()
            .find(|b| b["params"]["name"] == "kubeclaw/on_task_complete")
            .expect("hook called by the declared spelling");
        assert_eq!(
            call["params"]["arguments"],
            crate::hook_sample::sample_task_complete_arguments()
        );
        // control: the same fake does not require a purpose for another hook, and its sample is the ordinary one
        let mut c = f.ctx(None).await;
        c.hook = Some("kubeclaw.on_turn_reply".into());
        assert_eq!(c.c17().await.status, Status::Pass);
    }

    #[tokio::test]
    async fn c9_fail_detail_mentions_leeway() {
        let r = Fake::new().ctx(None).await.c9().await;
        assert_eq!(r.status, Status::Fail);
        assert!(r.detail.contains("leeway"), "{}", r.detail);
    }

    #[tokio::test]
    async fn c12_retries_after_cooldown() {
        let mut f = Fake::new();
        f.init_reject = Arc::new(Mutex::new(1));
        let mut c = f.ctx(None).await;
        c.serve_keys = true;
        let r = c.c12().await;
        assert_eq!(r.status, Status::Pass, "{}", r.detail);
        assert!(r.detail.contains("attempt 2"), "{}", r.detail);

        f.init_reject = Arc::new(Mutex::new(10));
        let mut c = f.ctx(None).await;
        c.serve_keys = true;
        let r = c.c12().await;
        assert_eq!(r.status, Status::Fail);
        assert!(
            r.detail.contains("3 attempts") && r.detail.contains("cooldown"),
            "{}",
            r.detail
        );
    }

    #[tokio::test]
    async fn list_tool_names_works() {
        let f = Fake::new();
        let names = list_tool_names(&f.spawn().await, "echo", &ring())
            .await
            .unwrap();
        assert_eq!(names, ["t"]);
    }

    #[tokio::test]
    async fn c17_sends_the_turn_reply_sample_to_an_on_turn_reply_hook() {
        let f = Fake::new();
        let mut c = f.ctx(None).await;
        c.hook = Some("kubeclaw.on_turn_reply".into());
        let r = c.c17().await;
        assert_eq!(r.status, Status::Pass, "{}", r.detail);
        let log = f.log.lock().unwrap().clone();
        let call = log
            .iter()
            .find(|b| b["params"]["name"] == "kubeclaw.on_turn_reply")
            .expect("hook called by the declared spelling");
        assert_eq!(call["params"]["arguments"], crate::hook_sample::sample_turn_reply_arguments());
    }
}
