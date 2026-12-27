//! A trait-level fake `CapabilityClient`, the same role `FakeLlm` plays for
//! `LlmProvider` and `FakeJobRunner` plays for `JobRunner`: integration
//! tests for the turn loop (Task 4 onward) script a capability's tools and
//! results through this rather than a live MCP server.

use super::{
    CallContext, CallResult, CapabilityClient, CapabilityError, ErrorClass, McpTool,
    UserCredentialToken,
};
use crate::fake_sync::{Gate, Rendezvous};
use async_trait::async_trait;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

pub struct FakeCapability {
    tools: Vec<McpTool>,
    results: HashMap<String, CallResult>,
    unreachable: bool,
    metas: HashMap<String, serde_json::Value>,
    /// Per-(endpoint, tool) canned answers; they win over `results`/`metas` keyed by tool alone.
    endpoint_answers: HashMap<(String, String), (CallResult, Option<serde_json::Value>)>,
    delays: HashMap<String, std::time::Duration>,
    /// Per (endpoint, tool): an answer computed from the call's arguments and its position (0-based) among the calls of that pair;
    /// it wins over `endpoint_answers`.
    responders: HashMap<(String, String), Responder>,
    responder_calls: Mutex<HashMap<(String, String), usize>>,
    /// Per tool: every `tools/call` enters each rendezvous in registration order (a `target` of 1 is a pure in-flight tracker) and the
    /// last one waits until its target number are in flight at once.
    rendezvous: HashMap<String, Vec<Arc<Rendezvous>>>,
    /// Per tool: the call answers only after the gate opened.
    waits: HashMap<String, Arc<Gate>>,
    /// Per tool: the gate opens right after the call answered.
    opens: HashMap<String, Arc<Gate>>,
    /// Per (endpoint, tool): the result's `_meta["kubeclaw/notice"]` is `<prefix><the call's tool_use_id>`.
    notice_prefixes: HashMap<(String, String), String>,
    /// When set, the notice above is added only for these `tool_use_id`s.
    notice_only_for: Option<std::collections::HashSet<String>>,
    /// When set, the meta of an `endpoint_answers` entry (a guard verdict) is returned only for calls with these `tool_use_id`s.
    verdict_only_for: Option<std::collections::HashSet<String>>,
    args: Mutex<Vec<(String, serde_json::Value)>>,
    /// Every call this fake saw: ((endpoint, token, tool), delegation),
    /// recorded as ONE tuple under ONE lock so a call and the delegation it
    /// presented can never drift apart under concurrent hook calls. `tool`
    /// is empty (and the delegation `None`) for a `list_tools` call. Read
    /// through `calls()`, `delegations()` or `calls_with_delegation()`.
    records: Mutex<Vec<(CallRecord, Option<String>)>>,
    ctxs: Mutex<Vec<(String, CallContext)>>,
    user_tokens: Mutex<Vec<(String, Option<String>)>>,
    /// Each notice with its `(end_reason, actor)`, recorded together under one lock.
    notices: Mutex<Vec<(crate::capability::TaskNotice, (String, String))>>,
    notices_failing: std::sync::atomic::AtomicBool,
    /// Awaited inside every `notify_task_ended`, before it answers (a test uses it to change the database mid-call).
    notice_hook: Mutex<Option<NoticeHook>>,
    /// Endpoints whose `notify_task_ended` fails while every other endpoint answers.
    notices_failing_endpoints: Mutex<std::collections::HashSet<String>>,
    list_error: Mutex<Option<(ErrorClass, Option<u16>)>>,
    call_error: Mutex<Option<(ErrorClass, Option<u16>)>>,
    call_rpc_message: Mutex<Option<String>>,
}

/// A future run inside `notify_task_ended` (see `FakeCapability::set_notice_hook`).
pub type NoticeHook = Arc<dyn Fn() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> + Send + Sync>;

/// What a [`Responder`] answers one call with: a result and `_meta`, optionally after a delay or as a classified failure.
#[derive(Clone)]
pub struct Responded {
    pub result: CallResult,
    pub meta: Option<serde_json::Value>,
    pub delay: std::time::Duration,
    pub fail: Option<(ErrorClass, Option<u16>)>,
}

impl Responded {
    /// An answer with `meta` and an empty successful result (a guard verdict).
    pub fn meta(meta: Option<serde_json::Value>) -> Self {
        Responded {
            result: CallResult { content: serde_json::json!([]), is_error: false, structured_content: None },
            meta,
            delay: std::time::Duration::ZERO,
            fail: None,
        }
    }

    /// The call fails with a classified error.
    pub fn failing(class: ErrorClass) -> Self {
        Responded { fail: Some((class, None)), ..Self::meta(None) }
    }

    /// Answers only after `delay`.
    pub fn after(mut self, delay: std::time::Duration) -> Self {
        self.delay = delay;
        self
    }
}

/// Computes the answer to one call from its arguments and its 0-based position among the calls of its (endpoint, tool).
pub type Responder = Arc<dyn Fn(&serde_json::Value, usize) -> Responded + Send + Sync>;

/// (endpoint, token, tool) of one recorded call.
pub type CallRecord = (String, String, String);

impl FakeCapability {
    pub fn new(tools: Vec<McpTool>, results: HashMap<String, CallResult>) -> Self {
        FakeCapability {
            tools,
            results,
            unreachable: false,
            metas: HashMap::new(),
            endpoint_answers: HashMap::new(),
            delays: HashMap::new(),
            responders: HashMap::new(),
            responder_calls: Mutex::new(HashMap::new()),
            rendezvous: HashMap::new(),
            waits: HashMap::new(),
            opens: HashMap::new(),
            notice_prefixes: HashMap::new(),
            notice_only_for: None,
            verdict_only_for: None,
            args: Mutex::new(Vec::new()),
            records: Mutex::new(Vec::new()),
            ctxs: Mutex::new(Vec::new()),
            user_tokens: Mutex::new(Vec::new()),
            notices: Mutex::new(Vec::new()),
            notices_failing: std::sync::atomic::AtomicBool::new(false),
            notice_hook: Mutex::new(None),
            notices_failing_endpoints: Mutex::new(std::collections::HashSet::new()),
            list_error: Mutex::new(None),
            call_error: Mutex::new(None),
            call_rpc_message: Mutex::new(None),
        }
    }

    /// A capability that fails every call — the fake's analogue of a
    /// capability server that's down, unreachable, or never dialed
    /// successfully. Every `CapabilityClient` method returns `Err`.
    pub fn unreachable() -> Self {
        FakeCapability {
            tools: Vec::new(),
            results: HashMap::new(),
            unreachable: true,
            metas: HashMap::new(),
            endpoint_answers: HashMap::new(),
            delays: HashMap::new(),
            responders: HashMap::new(),
            responder_calls: Mutex::new(HashMap::new()),
            rendezvous: HashMap::new(),
            waits: HashMap::new(),
            opens: HashMap::new(),
            notice_prefixes: HashMap::new(),
            notice_only_for: None,
            verdict_only_for: None,
            args: Mutex::new(Vec::new()),
            records: Mutex::new(Vec::new()),
            ctxs: Mutex::new(Vec::new()),
            user_tokens: Mutex::new(Vec::new()),
            notices: Mutex::new(Vec::new()),
            notices_failing: std::sync::atomic::AtomicBool::new(false),
            notice_hook: Mutex::new(None),
            notices_failing_endpoints: Mutex::new(std::collections::HashSet::new()),
            list_error: Mutex::new(None),
            call_error: Mutex::new(None),
            call_rpc_message: Mutex::new(None),
        }
    }

    /// A capability whose every `list_tools` and `call_tool` fails with a CLASSIFIED error (G6c): the fake's analogue of
    /// a server answering 503, refusing connections, ... `unreachable()` stays untyped (unclassified, SD2).
    pub fn failing_with(class: ErrorClass, status: Option<u16>) -> Self {
        let f = Self::new(Vec::new(), HashMap::new());
        f.set_list_error(Some((class, status)));
        f.set_call_error(Some((class, status)));
        f
    }

    /// Makes `list_tools` fail with a classified error (or work again with `None`); switchable at run time.
    pub fn set_list_error(&self, e: Option<(ErrorClass, Option<u16>)>) {
        *self
            .list_error
            .lock()
            .expect("FakeCapability list_error mutex poisoned") = e;
    }

    /// Same for `call_tool` / `call_tool_with_meta`.
    pub fn set_call_error(&self, e: Option<(ErrorClass, Option<u16>)>) {
        *self
            .call_error
            .lock()
            .expect("FakeCapability call_error mutex poisoned") = e;
    }

    /// The injected `call_tool` error carries this JSON-RPC `error.message` (the capability answered with one).
    pub fn set_call_rpc_message(&self, m: Option<&str>) {
        *self
            .call_rpc_message
            .lock()
            .expect("FakeCapability call_rpc_message mutex poisoned") = m.map(str::to_string);
    }

    fn typed(e: Option<(ErrorClass, Option<u16>)>, endpoint: &str) -> Option<anyhow::Error> {
        Self::typed_with(e, endpoint, None)
    }

    fn typed_with(
        e: Option<(ErrorClass, Option<u16>)>,
        endpoint: &str,
        rpc: Option<String>,
    ) -> Option<anyhow::Error> {
        e.map(|(class, status)| {
            let message = format!("FakeCapability: endpoint {endpoint} failed ({class:?})");
            match rpc {
                Some(m) => CapabilityError::err_with_rpc_message(class, status, message, m),
                None => CapabilityError::err(class, status, message),
            }
        })
    }

    fn call_rpc(&self) -> Option<String> {
        self.call_rpc_message
            .lock()
            .expect("FakeCapability call_rpc_message mutex poisoned")
            .clone()
    }

    /// The result of `tool` carries this `_meta` object when called through `call_tool_with_meta`.
    pub fn with_meta(mut self, tool: &str, meta: serde_json::Value) -> Self {
        self.metas.insert(tool.to_string(), meta);
        self
    }

    /// `tool` called at `endpoint` answers `result` with `meta` (when called through `call_tool_with_meta`), whatever the
    /// tool-keyed `results`/`with_meta` say: several capabilities answering one hook differently.
    pub fn with_endpoint_answer(
        mut self,
        endpoint: &str,
        tool: &str,
        result: CallResult,
        meta: Option<serde_json::Value>,
    ) -> Self {
        self.endpoint_answers
            .insert((endpoint.to_string(), tool.to_string()), (result, meta));
        self
    }

    /// `tool` called at `endpoint` is answered by `responder` (see [`Responder`]): the answer may depend on the arguments the call
    /// carries and on how many calls came before it. Wins over `with_endpoint_answer`.
    pub fn with_responder(mut self, endpoint: &str, tool: &str, responder: Responder) -> Self {
        self.responders.insert((endpoint.to_string(), tool.to_string()), responder);
        self
    }

    /// Every `tools/call` to `endpoint` sleeps this long before answering (a slow capability, for budget tests).
    pub fn with_delay(mut self, endpoint: &str, delay: std::time::Duration) -> Self {
        self.delays.insert(endpoint.to_string(), delay);
        self
    }

    /// Every `tools/call` of `tool` registers with `rv`; the call waits until its target number of calls are in flight at once (or its
    /// timeout elapses): the proof that calls overlapped. Registering several rendezvous on one tool enters them in registration order
    /// (register a never-waiting tracker first). Assert `in_flight_peak(tool)` after the run.
    pub fn with_rendezvous(mut self, tool: &str, rv: Arc<Rendezvous>) -> Self {
        self.rendezvous.entry(tool.to_string()).or_default().push(rv);
        self
    }

    /// The call of `tool` answers only after `gate` opened (fixes the order in which calls finish).
    pub fn with_wait_for(mut self, tool: &str, gate: Arc<Gate>) -> Self {
        self.waits.insert(tool.to_string(), gate);
        self
    }

    /// `gate` opens right after the call of `tool` answered.
    pub fn with_opens(mut self, tool: &str, gate: Arc<Gate>) -> Self {
        self.opens.insert(tool.to_string(), gate);
        self
    }

    /// `tool` called at `endpoint` answers with `_meta["kubeclaw/notice"] = <prefix><tool_use_id>`: one DIFFERENT notice per call of a
    /// guard hook that every call reaches. Wins over the meta of `with_endpoint_answer`.
    pub fn with_notice_per_tool_use(mut self, endpoint: &str, tool: &str, prefix: &str) -> Self {
        self.notice_prefixes.insert((endpoint.to_string(), tool.to_string()), prefix.to_string());
        self
    }

    /// Restricts `with_notice_per_tool_use` to calls with these `tool_use_id`s (other calls answer without a notice).
    pub fn with_notice_only_for(mut self, ids: &[&str]) -> Self {
        self.notice_only_for = Some(ids.iter().map(|s| s.to_string()).collect());
        self
    }

    /// Restricts the meta that `with_endpoint_answer` attaches to a tool's result to calls with these `tool_use_id`s; other calls of that tool
    /// get no meta (so no verdict). It does not touch notice prefixes (`with_notice_only_for`) or metas set another way.
    pub fn with_verdict_only_for(mut self, ids: &[&str]) -> Self {
        self.verdict_only_for = Some(ids.iter().map(|s| s.to_string()).collect());
        self
    }

    /// The highest number of calls of `tool` that were in flight together, by its first rendezvous (0 when none was set for it).
    pub fn in_flight_peak(&self, tool: &str) -> usize {
        self.rendezvous.get(tool).and_then(|v| v.first()).map_or(0, |rv| rv.peak())
    }

    /// The (endpoint, arguments) of every `call_tool` / `call_tool_with_meta`, in call order.
    pub fn arguments(&self) -> Vec<(String, serde_json::Value)> {
        self.args
            .lock()
            .expect("FakeCapability args mutex poisoned")
            .clone()
    }

    fn record(&self, endpoint: &str, token: &str, tool: &str, delegation: Option<&str>) {
        self.records
            .lock()
            .expect("FakeCapability records mutex poisoned")
            .push((
                (endpoint.to_string(), token.to_string(), tool.to_string()),
                delegation.map(str::to_string),
            ));
    }

    /// The raw user-credential token each `call_tool_with_meta` presented, aligned with `contexts()` order, `None` when the
    /// call carried none. Test-only by name: the token is never reachable through `Debug` or `CallContext`.
    pub fn user_credential_tokens_for_tests(&self) -> Vec<(String, Option<String>)> {
        self.user_tokens
            .lock()
            .expect("FakeCapability user_tokens mutex poisoned")
            .clone()
    }

    /// The (tool, `CallContext`) of every `call_tool` / `call_tool_with_meta`, in call order (none for `list_tools`).
    pub fn contexts(&self) -> Vec<(String, CallContext)> {
        self.ctxs
            .lock()
            .expect("FakeCapability ctxs mutex poisoned")
            .clone()
    }

    /// Every `notify_task_ended` this fake received (recorded even when it then fails).
    pub fn task_notices(&self) -> Vec<crate::capability::TaskNotice> {
        self.notices
            .lock()
            .expect("FakeCapability notices mutex poisoned")
            .iter()
            .map(|(n, _)| n.clone())
            .collect()
    }

    /// The `(end_reason, actor)` of every `notify_task_ended`, aligned with [`Self::task_notices`].
    pub fn task_notice_causes(&self) -> Vec<(String, String)> {
        self.notices
            .lock()
            .expect("FakeCapability notices mutex poisoned")
            .iter()
            .map(|(_, c)| c.clone())
            .collect()
    }

    /// Makes every `notify_task_ended` fail (the fake's analogue of a capability that is down) or work again.
    pub fn set_notices_failing(&self, failing: bool) {
        self.notices_failing
            .store(failing, std::sync::atomic::Ordering::SeqCst);
    }

    /// Runs `hook` (awaited) inside every `notify_task_ended`, after the notice is recorded and before it answers.
    pub fn set_notice_hook(&self, hook: Option<NoticeHook>) {
        *self.notice_hook.lock().expect("FakeCapability notice_hook mutex poisoned") = hook;
    }

    /// Makes `notify_task_ended` fail for one endpoint only (or work again), leaving the other endpoints alone.
    pub fn set_notices_failing_for(&self, endpoint: &str, failing: bool) {
        let mut set = self
            .notices_failing_endpoints
            .lock()
            .expect("FakeCapability notices_failing_endpoints mutex poisoned");
        if failing {
            set.insert(endpoint.to_string());
        } else {
            set.remove(endpoint);
        }
    }

    /// Every (endpoint, token, tool) this fake was called with, so tests
    /// can assert WHICH token was presented. `tool` is empty for `list_tools`.
    pub fn calls(&self) -> Vec<CallRecord> {
        self.calls_with_delegation()
            .into_iter()
            .map(|(c, _)| c)
            .collect()
    }

    /// The delegation presented on each call, aligned with `calls()`
    /// (`None` for `list_tools` and for calls made without one).
    pub fn delegations(&self) -> Vec<Option<String>> {
        self.calls_with_delegation()
            .into_iter()
            .map(|(_, d)| d)
            .collect()
    }

    /// Each call with its delegation, snapshotted under one lock.
    pub fn calls_with_delegation(&self) -> Vec<(CallRecord, Option<String>)> {
        self.records
            .lock()
            .expect("FakeCapability records mutex poisoned")
            .clone()
    }

    /// The shared body of `call_tool` and `call_tool_with_meta`: the result, and the `_meta` a responder gave it (`None` when no
    /// responder answered).
    async fn call_inner(
        &self,
        endpoint: &str,
        token: &str,
        tool: &str,
        arguments: serde_json::Value,
        delegation: Option<&str>,
        call: &CallContext,
    ) -> anyhow::Result<(CallResult, Option<Option<serde_json::Value>>)> {
        self.record(endpoint, token, tool, delegation);
        self.args
            .lock()
            .expect("FakeCapability args mutex poisoned")
            .push((endpoint.to_string(), arguments.clone()));
        // The calls are "in flight" from here, so an endpoint delay below is spent INSIDE the window the rendezvous observes. Dropped
        // unfinished (the call's future was cancelled) each entry counts as `cancelled`.
        let mut in_flight = Vec::new();
        for rv in self.rendezvous.get(tool).into_iter().flatten() {
            in_flight.push(rv.enter().await);
        }
        if let Some(gate) = self.waits.get(tool) {
            gate.wait().await;
        }
        let responded = self.responders.get(&(endpoint.to_string(), tool.to_string())).map(|f| {
            let mut seen = self.responder_calls.lock().expect("FakeCapability responder_calls mutex poisoned");
            let n = seen.entry((endpoint.to_string(), tool.to_string())).or_default();
            let at = *n;
            *n += 1;
            f(&arguments, at)
        });
        if let Some(d) = self.delays.get(endpoint) {
            tokio::time::sleep(*d).await;
        }
        if let Some(r) = responded.as_ref().filter(|r| !r.delay.is_zero()) {
            tokio::time::sleep(r.delay).await;
        }
        self.ctxs
            .lock()
            .expect("FakeCapability ctxs mutex poisoned")
            .push((tool.to_string(), call.clone()));
        // the canned answer, as a closure so the gate and the rendezvous below see every early return
        let answer = (|| -> anyhow::Result<(CallResult, Option<Option<serde_json::Value>>)> {
            if self.unreachable {
                anyhow::bail!("FakeCapability: endpoint {endpoint} is unreachable");
            }
            let injected = *self
                .call_error
                .lock()
                .expect("FakeCapability call_error mutex poisoned");
            if let Some(e) = Self::typed_with(injected, endpoint, self.call_rpc()) {
                return Err(e);
            }
            if let Some(r) = &responded {
                if let Some((class, status)) = r.fail {
                    return Err(Self::typed_with(Some((class, status)), endpoint, None).expect("a failure was asked for"));
                }
                return Ok((r.result.clone(), Some(r.meta.clone())));
            }
            if let Some((r, _)) = self
                .endpoint_answers
                .get(&(endpoint.to_string(), tool.to_string()))
            {
                return Ok((r.clone(), None));
            }
            self.results
                .get(tool)
                .cloned()
                .map(|r| (r, None))
                .ok_or_else(|| anyhow::anyhow!("FakeCapability: no canned result for tool '{tool}'"))
        })();
        if let Some(gate) = self.opens.get(tool) {
            gate.open();
        }
        for entry in in_flight {
            entry.finish();
        }
        answer
    }
}

#[async_trait]
impl CapabilityClient for FakeCapability {
    async fn list_tools(&self, endpoint: &str, token: &str) -> anyhow::Result<Vec<McpTool>> {
        self.record(endpoint, token, "", None);
        if self.unreachable {
            anyhow::bail!("FakeCapability: endpoint {endpoint} is unreachable");
        }
        let injected = *self
            .list_error
            .lock()
            .expect("FakeCapability list_error mutex poisoned");
        if let Some(e) = Self::typed(injected, endpoint) {
            return Err(e);
        }
        Ok(self.tools.clone())
    }

    async fn call_tool(
        &self,
        endpoint: &str,
        token: &str,
        tool: &str,
        arguments: serde_json::Value,
        delegation: Option<&str>,
        call: &CallContext,
    ) -> anyhow::Result<CallResult> {
        self.call_inner(endpoint, token, tool, arguments, delegation, call).await.map(|(r, _)| r)
    }
    #[allow(clippy::too_many_arguments)]
    async fn call_tool_with_meta(
        &self,
        endpoint: &str,
        token: &str,
        tool: &str,
        arguments: serde_json::Value,
        delegation: Option<&str>,
        user_credentials: Option<&UserCredentialToken>,
        call: &CallContext,
    ) -> anyhow::Result<crate::capability::CallOutcome> {
        self.user_tokens
            .lock()
            .expect("FakeCapability user_tokens mutex poisoned")
            .push((
                tool.to_string(),
                user_credentials.map(|t| t.expose().to_string()),
            ));
        let (result, responded) = self.call_inner(endpoint, token, tool, arguments, delegation, call).await?;
        Ok(crate::capability::CallOutcome {
            result,
            meta: if let Some(meta) = responded {
                meta
            } else {
                match self.notice_prefixes.get(&(endpoint.to_string(), tool.to_string())) {
                    Some(prefix) => {
                        let id = call.tool_use_id.clone().unwrap_or_default();
                        match &self.notice_only_for {
                            Some(only) if !only.contains(&id) => None,
                            _ => Some(serde_json::json!({"kubeclaw/notice": format!("{prefix}{id}")})),
                        }
                    }
                    None => match self.endpoint_answers.get(&(endpoint.to_string(), tool.to_string())) {
                        Some((_, m)) => match &self.verdict_only_for {
                            Some(only) if !only.contains(call.tool_use_id.as_deref().unwrap_or_default()) => None,
                            _ => m.clone(),
                        },
                        None => self.metas.get(tool).cloned(),
                    },
                }
            },
        })
    }

    async fn notify_task_ended(
        &self,
        endpoint: &str,
        token: &str,
        external_id: &str,
        status: &str,
        end_reason: &str,
        actor: &str,
    ) -> anyhow::Result<()> {
        self.notices
            .lock()
            .expect("FakeCapability notices mutex poisoned")
            .push((
                (
                    endpoint.to_string(),
                    token.to_string(),
                    external_id.to_string(),
                    status.to_string(),
                ),
                (end_reason.to_string(), actor.to_string()),
            ));
        let hook = self.notice_hook.lock().expect("FakeCapability notice_hook mutex poisoned").clone();
        if let Some(hook) = hook {
            hook().await;
        }
        if self.unreachable
            || self
                .notices_failing
                .load(std::sync::atomic::Ordering::SeqCst)
            || self
                .notices_failing_endpoints
                .lock()
                .expect("FakeCapability notices_failing_endpoints mutex poisoned")
                .contains(endpoint)
        {
            anyhow::bail!("FakeCapability: endpoint {endpoint} is unreachable");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(name: &str) -> McpTool {
        McpTool {
            name: name.to_string(),
            description: "a fake tool".to_string(),
            input_schema: serde_json::json!({"type": "object"}), title: None, output_schema: None, annotations: None,
        }
    }

    #[tokio::test]
    async fn failing_with_is_classified_and_set_list_error_toggles() {
        use crate::capability::classify;
        let fake = FakeCapability::failing_with(ErrorClass::Http5xx, Some(503));
        let e = fake.list_tools("http://cap", "tok").await.unwrap_err();
        assert_eq!(classify(&e), Some((ErrorClass::Http5xx, Some(503))));
        let e = fake
            .call_tool(
                "http://cap",
                "tok",
                "t",
                serde_json::json!({}),
                None,
                &CallContext::default(),
            )
            .await
            .unwrap_err();
        assert_eq!(classify(&e), Some((ErrorClass::Http5xx, Some(503))));
        assert_eq!(fake.calls().len(), 2, "the dial is still recorded");

        fake.set_list_error(None);
        assert!(fake.list_tools("http://cap", "tok").await.is_ok());
        assert!(
            fake.call_tool(
                "http://cap",
                "tok",
                "t",
                serde_json::json!({}),
                None,
                &CallContext::default()
            )
            .await
            .is_err(),
            "clearing the list error leaves the call error in place"
        );
        fake.set_call_error(None);
        let e = fake
            .call_tool(
                "http://cap",
                "tok",
                "t",
                serde_json::json!({}),
                None,
                &CallContext::default(),
            )
            .await
            .unwrap_err();
        assert_eq!(classify(&e), None, "no canned result: untyped");

        let down = FakeCapability::unreachable();
        let e = down.list_tools("http://cap", "tok").await.unwrap_err();
        assert_eq!(classify(&e), None, "SD2: unreachable() stays unclassified");
    }

    #[tokio::test]
    async fn lists_the_scripted_tools_unchanged() {
        let fake = FakeCapability::new(vec![tool("search")], HashMap::new());
        let tools = fake.list_tools("http://cap", "tok").await.unwrap();
        assert_eq!(tools, vec![tool("search")]);
    }

    #[tokio::test]
    async fn calls_the_canned_result_for_a_known_tool() {
        let mut results = HashMap::new();
        results.insert(
            "search".to_string(),
            CallResult {
                content: serde_json::json!([{"type": "text", "text": "found it"}]),
                is_error: false, structured_content: None,
            },
        );
        let fake = FakeCapability::new(vec![tool("search")], results);
        let out = fake
            .call_tool(
                "http://cap",
                "tok",
                "search",
                serde_json::json!({"q": "x"}),
                None,
                &CallContext::default(),
            )
            .await
            .unwrap();
        assert!(!out.is_error);
        assert_eq!(out.content[0]["text"], "found it");
    }

    #[tokio::test]
    async fn an_uncanned_tool_is_a_loud_error_not_a_default_success() {
        let fake = FakeCapability::new(vec![], HashMap::new());
        let err = fake
            .call_tool(
                "http://cap",
                "tok",
                "missing",
                serde_json::json!({}),
                None,
                &CallContext::default(),
            )
            .await
            .expect_err("no canned result should be a hard error, not a silent Ok");
        assert!(err.to_string().contains("missing"));
    }

    #[tokio::test]
    async fn unreachable_fails_every_method() {
        let fake = FakeCapability::unreachable();
        assert!(fake.list_tools("http://cap", "tok").await.is_err());
        assert!(fake
            .call_tool(
                "http://cap",
                "tok",
                "anything",
                serde_json::json!({}),
                None,
                &CallContext::default()
            )
            .await
            .is_err());
    }

    #[tokio::test]
    async fn records_the_endpoint_and_token_presented_on_each_call() {
        // Positive control for Task 3's identity assertions: this test
        // proves `calls` actually captures what was presented, not just
        // that the fake was invoked at all.
        let fake = FakeCapability::new(vec![tool("search")], HashMap::new());
        let _ = fake.list_tools("http://cap-1", "tok-a").await;
        let _ = fake
            .call_tool(
                "http://cap-1",
                "tok-b",
                "search",
                serde_json::json!({}),
                None,
                &CallContext::default(),
            )
            .await;
        let calls = fake.calls();
        assert_eq!(
            calls,
            vec![
                (
                    "http://cap-1".to_string(),
                    "tok-a".to_string(),
                    "".to_string()
                ),
                (
                    "http://cap-1".to_string(),
                    "tok-b".to_string(),
                    "search".to_string()
                ),
            ]
        );
    }

    #[tokio::test]
    async fn records_the_delegation_presented_on_a_call_and_none_for_list() {
        let fake = FakeCapability::new(vec![tool("search")], HashMap::new());
        let _ = fake.list_tools("http://cap", "tok").await;
        let _ = fake
            .call_tool(
                "http://cap",
                "tok",
                "search",
                serde_json::json!({}),
                Some("dtok"),
                &CallContext::default(),
            )
            .await;
        let _ = fake
            .call_tool(
                "http://cap",
                "tok",
                "search",
                serde_json::json!({}),
                None,
                &CallContext::default(),
            )
            .await;
        assert_eq!(
            fake.delegations(),
            vec![None, Some("dtok".to_string()), None]
        );
        // One lock, one tuple per call: the pairing cannot drift.
        let paired = fake.calls_with_delegation();
        assert_eq!(paired.len(), 3);
        assert_eq!(paired[1].0 .2, "search");
        assert_eq!(paired[1].1.as_deref(), Some("dtok"));
    }

    #[tokio::test]
    async fn with_meta_attaches_the_meta_to_its_own_tool_only() {
        let mut results = HashMap::new();
        for t in ["a", "b"] {
            results.insert(
                t.to_string(),
                CallResult {
                    content: serde_json::json!([]),
                    is_error: false, structured_content: None,
                },
            );
        }
        let fake = FakeCapability::new(vec![], results).with_meta("a", serde_json::json!({"k": 1}));
        let a = fake
            .call_tool_with_meta(
                "e",
                "t",
                "a",
                serde_json::json!({}),
                None,
                None,
                &CallContext::default(),
            )
            .await
            .unwrap();
        let b = fake
            .call_tool_with_meta(
                "e",
                "t",
                "b",
                serde_json::json!({}),
                None,
                None,
                &CallContext::default(),
            )
            .await
            .unwrap();
        assert_eq!((a.meta, b.meta), (Some(serde_json::json!({"k": 1})), None));
    }

    #[tokio::test]
    async fn contexts_records_each_call_context_but_not_list_tools() {
        let mut results = HashMap::new();
        results.insert(
            "a".to_string(),
            CallResult {
                content: serde_json::json!([]),
                is_error: false, structured_content: None,
            },
        );
        let fake = FakeCapability::new(vec![], results);
        let _ = fake.list_tools("e", "t").await;
        let c1 = CallContext {
            turn_id: Some("t1".into()),
            ..Default::default()
        };
        let c2 = CallContext {
            tool_use_id: Some("u2".into()),
            max_response_bytes: Some(9),
            ..Default::default()
        };
        fake.call_tool("e", "t", "a", serde_json::json!({}), None, &c1)
            .await
            .unwrap();
        fake.call_tool_with_meta("e", "t", "a", serde_json::json!({}), None, None, &c2)
            .await
            .unwrap();
        assert_eq!(
            fake.contexts(),
            vec![("a".to_string(), c1), ("a".to_string(), c2)]
        );
    }

    #[tokio::test]
    async fn the_fake_records_the_raw_user_credential_token_behind_a_test_accessor_only() {
        let mut results = HashMap::new();
        results.insert(
            "a".to_string(),
            CallResult {
                content: serde_json::json!([]),
                is_error: false, structured_content: None,
            },
        );
        let fake = FakeCapability::new(vec![], results);
        let tok = UserCredentialToken::new("RAW-TOKEN".to_string());
        let ctx = CallContext {
            user_services: std::collections::BTreeMap::from([(
                "gh".to_string(),
                "http://b/s/1".to_string(),
            )]),
            ..Default::default()
        };
        fake.call_tool_with_meta("e", "t", "a", serde_json::json!({}), None, Some(&tok), &ctx)
            .await
            .unwrap();
        fake.call_tool_with_meta(
            "e",
            "t",
            "a",
            serde_json::json!({}),
            None,
            None,
            &CallContext::default(),
        )
        .await
        .unwrap();
        assert_eq!(
            fake.user_credential_tokens_for_tests(),
            vec![
                ("a".to_string(), Some("RAW-TOKEN".to_string())),
                ("a".to_string(), None)
            ]
        );
        assert!(
            !format!("{:?}", fake.contexts()).contains("RAW-TOKEN"),
            "CallContext never holds the token"
        );
    }
}
