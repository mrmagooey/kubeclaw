//! Usage accounting and budgets, coordinator side (docs/specs/2026-12-01-v2-usage-budgets.md sections 5-7, 10): prices, the recorder
//! every model-call site goes through, and the budget check that refuses a call before it starts. All SQL is in `kubeclaw_store::usage`.
//!
//! Neither helper ever fails a call: a ledger write error is logged and counted (`kubeclaw_usage_write_failures_total`) and the call
//! continues; a budget-read error fails OPEN, is logged and counted (`kubeclaw_budget_check_failures_total`) and the call proceeds.

use chrono::{DateTime, SecondsFormat, Utc};
use kubeclaw_metrics::{Counter, CounterVec};
use kubeclaw_store::usage::{self as store, Exhausted, Metric, Period, Source, SubjectKind};
use sqlx::PgPool;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use uuid::Uuid;

static TOKENS: CounterVec = CounterVec::new(
    "kubeclaw_llm_tokens_total",
    "Model tokens recorded in the usage ledger, by call site, class and model.",
    &["source", "class", "model"],
);
static COST: CounterVec = CounterVec::new(
    "kubeclaw_llm_cost_microusd_total",
    "Priced model cost recorded in the usage ledger, in micro-USD, by call site and model.",
    &["source", "model"],
);
static CALLS: CounterVec = CounterVec::new(
    "kubeclaw_llm_calls_total",
    "Model calls recorded in the usage ledger, by call site, model and whether the model has a price.",
    &["source", "model", "priced"],
);
static REFUSALS: CounterVec = CounterVec::new(
    "kubeclaw_budget_refusals_total",
    "Model calls refused because a usage budget was exhausted, by subject kind and metric.",
    &["subject_kind", "metric"],
);
static WRITE_FAILURES: Counter = Counter::new(
    "kubeclaw_usage_write_failures_total",
    "Usage ledger writes that failed (the call went on; the usage is not recorded).",
);
static CHECK_FAILURES: Counter = Counter::new(
    "kubeclaw_budget_check_failures_total",
    "Usage budget reads that failed (the call went on: the check fails open).",
);
static UNMEASURED: CounterVec = CounterVec::new(
    "kubeclaw_llm_usage_unmeasured_total",
    "Model calls that ended without a usage block, by call site (no ledger row).",
    &["source"],
);

const SOURCES: [Source; 4] = [
    Source::Turn,
    Source::Agent,
    Source::Compaction,
    Source::Gateway,
];
const CLASSES: [&str; 4] = ["input", "cache_creation", "cache_read", "output"];
const SUBJECT_KINDS: [SubjectKind; 3] = [
    SubjectKind::User,
    SubjectKind::Group,
    SubjectKind::ChannelInstance,
];
const METRICS: [Metric; 2] = [Metric::Tokens, Metric::CostUsd];

/// Appends the usage families to a `/metrics` body; the unlabelled and the closed-label series exist at 0.
pub fn render(out: &mut String) {
    for s in SOURCES {
        UNMEASURED.with(&[s.as_str()]);
    }
    for k in SUBJECT_KINDS {
        for m in METRICS {
            REFUSALS.with(&[k.as_str(), m.as_str()]);
        }
    }
    TOKENS.render(out);
    COST.render(out);
    CALLS.render(out);
    REFUSALS.render(out);
    WRITE_FAILURES.render(out);
    CHECK_FAILURES.render(out);
    UNMEASURED.render(out);
}

/// Process-wide totals, for tests (the statics are process-global: tests assert deltas).
pub fn unmeasured_total(source: Source) -> u64 {
    UNMEASURED.with(&[source.as_str()]).get()
}
pub fn write_failures_total() -> u64 {
    WRITE_FAILURES.get()
}
pub fn check_failures_total() -> u64 {
    CHECK_FAILURES.get()
}
pub fn refusals_total(kind: SubjectKind, metric: Metric) -> u64 {
    REFUSALS.with(&[kind.as_str(), metric.as_str()]).get()
}

/// One call's usage by billing class (the provider's own split; `uncached_input` excludes both cache classes).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Split {
    pub uncached_input: u32,
    pub cache_creation: u32,
    pub cache_read: u32,
    pub output: u32,
}

/// The measured usage of one finished model call: the model id actually sent upstream and its split.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Measured {
    pub model: String,
    pub split: Split,
}

/// Collects the `Usage` events of ONE call: a later event replaces an earlier one (the stream sends the input figures at
/// `message_start` and again, with the output count and any larger input figures the delta itself carries, at `message_delta`), and
/// `finish` yields the call's single `Measured`.
#[derive(Debug, Default)]
pub struct CallUsage {
    split: Option<Split>,
}

impl CallUsage {
    /// Takes one `StreamEvent::Usage`; `output_tokens: None` counts as 0 output (the provider did report the call).
    pub fn set(
        &mut self,
        uncached_input: u32,
        cache_creation: u32,
        cache_read: u32,
        output: Option<u32>,
    ) {
        self.split = Some(Split {
            uncached_input,
            cache_creation,
            cache_read,
            output: output.unwrap_or(0),
        });
    }
    pub fn is_measured(&self) -> bool {
        self.split.is_some()
    }
    pub fn finish(&self, model: &str) -> Option<Measured> {
        self.split.map(|split| Measured {
            model: model.to_string(),
            split,
        })
    }
}

/// Who and what one recorded call belongs to.
#[derive(Debug, Clone)]
pub struct UsageContext {
    pub principal: Uuid,
    pub channel_instance: Option<String>,
    pub conversation_id: Option<Uuid>,
    pub turn_id: Option<Uuid>,
    pub agent_run_id: Option<Uuid>,
    pub source: Source,
    /// Gateway: the calling capability's name.
    pub via: Option<String>,
    /// The root task of the budgeted tree this call belongs to; the recorder adds the call's spend to that row.
    pub tree: Option<Uuid>,
}

/// The coordinator's usage settings: the price table and the models the deployment itself can call. `Default` = no prices and no
/// models, as in tests.
#[derive(Debug, Clone, Default)]
pub struct UsageSettings {
    pub prices: ModelPrices,
    /// `KUBECLAW_MODEL` plus every gateway allow-listed model (messages, chat and embeddings lists), then every routed model
    /// (`KUBECLAW_MODEL_ROUTES`, see `with_models`), deduplicated, in that order.
    pub deployment_models: Vec<String>,
}

impl UsageSettings {
    pub fn new(
        prices: ModelPrices,
        coordinator_model: &str,
        gateway: &crate::gateway::GatewayConfig,
    ) -> Self {
        let mut deployment_models: Vec<String> = Vec::new();
        let all = std::iter::once(coordinator_model)
            .chain(gateway.allowed_models.iter().map(String::as_str))
            .chain(
                gateway
                    .chat
                    .iter()
                    .flat_map(|c| c.models.iter().map(String::as_str)),
            )
            .chain(
                gateway
                    .embeddings
                    .iter()
                    .flat_map(|e| e.models.iter().map(String::as_str)),
            );
        for m in all {
            if !deployment_models.iter().any(|d| d == m) {
                deployment_models.push(m.to_string());
            }
        }
        UsageSettings {
            prices,
            deployment_models,
        }
    }

    /// Adds models the deployment can call that no other list names (the routed models of `KUBECLAW_MODEL_ROUTES`): appended after the
    /// existing ones, in order, skipping any already present. They count as callable for the cost-budget guard and the unpriced WARN.
    pub fn with_models(mut self, models: impl IntoIterator<Item = String>) -> Self {
        for m in models {
            if !self.deployment_models.contains(&m) {
                self.deployment_models.push(m);
            }
        }
        self
    }

    /// Every model this deployment can call right now: the deployment's own models plus the `model` of every stored agent profile
    /// (spec 6.3). The set the `PUT` guard of a cost budget and the startup WARN check against the prices.
    pub async fn callable_models(&self, pool: &PgPool) -> anyhow::Result<Vec<String>> {
        let mut models = self.deployment_models.clone();
        for p in kubeclaw_store::agent_profile::list(pool).await? {
            if let Some(m) = p.model {
                if !models.contains(&m) {
                    models.push(m);
                }
            }
        }
        Ok(models)
    }

    /// The callable models that have no price, in `callable_models` order.
    pub async fn unpriced_models(&self, pool: &PgPool) -> anyhow::Result<Vec<String>> {
        let models = self.callable_models(pool).await?;
        Ok(self.prices.unpriced(models.iter().map(String::as_str)))
    }

    /// Startup WARN: when any cost budget exists, the callable models without a price (their calls count 0 against it).
    pub async fn warn_unpriced_at_startup(&self, pool: &PgPool) {
        match cost_budget_exists(pool).await {
            Ok(true) => match self.unpriced_models(pool).await {
                Ok(m) if !m.is_empty() => {
                    tracing::warn!(models = %m.join(", "), "cost usage budgets exist but these callable models have no price in KUBECLAW_MODEL_PRICES; their calls count as 0 cost")
                }
                Ok(_) => {}
                Err(e) => {
                    tracing::warn!(error = %format!("{e:#}"), "could not list the callable models to check their prices")
                }
            },
            Ok(false) => {}
            Err(e) => {
                tracing::warn!(error = %format!("{e:#}"), "could not read the usage budgets to check model prices")
            }
        }
    }

    /// WARN on an agent profile create or update: a cost budget exists and the profile's own model is unpriced (no refusal).
    pub async fn warn_profile_model(&self, pool: &PgPool, profile: &str, model: Option<&str>) {
        let Some(model) = model else { return };
        if self.prices.is_priced(model) {
            return;
        }
        if matches!(cost_budget_exists(pool).await, Ok(true)) {
            tracing::warn!(profile, model, "agent profile model has no price in KUBECLAW_MODEL_PRICES while cost usage budgets exist; its calls count as 0 cost");
        }
    }
}

/// Whether any `cost_usd` usage budget exists.
pub async fn cost_budget_exists(pool: &PgPool) -> anyhow::Result<bool> {
    Ok(store::budgets_with_spend(pool, Utc::now())
        .await?
        .iter()
        .any(|b| b.metric == Metric::CostUsd))
}

const MICRO: i128 = 1_000_000;

/// One model's prices in micro-USD per million tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Price {
    pub input: u64,
    pub output: u64,
    pub cache_write: u64,
    pub cache_read: u64,
}

/// `KUBECLAW_MODEL_PRICES`: model id -> [`Price`]. Keyed by the model id alone.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModelPrices(BTreeMap<String, Price>);

impl ModelPrices {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    pub fn get(&self, model: &str) -> Option<&Price> {
        self.0.get(model)
    }
    pub fn is_priced(&self, model: &str) -> bool {
        self.0.contains_key(model)
    }
    /// The models of `models` that have no price, in the order given, each once.
    pub fn unpriced<'a>(&self, models: impl IntoIterator<Item = &'a str>) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for m in models {
            if !self.is_priced(m) && !out.iter().any(|o| o == m) {
                out.push(m.to_string());
            }
        }
        out
    }

    /// `round_half_up(sum(tokens_class * price_class) / 1e6)` in micro-USD; `None` = the model has no price.
    pub fn cost_microusd(&self, model: &str, s: &Split) -> Option<i64> {
        let p = self.get(model)?;
        let sum = i128::from(s.uncached_input) * i128::from(p.input)
            + i128::from(s.cache_creation) * i128::from(p.cache_write)
            + i128::from(s.cache_read) * i128::from(p.cache_read)
            + i128::from(s.output) * i128::from(p.output);
        Some(i64::try_from((sum + MICRO / 2) / MICRO).unwrap_or(i64::MAX))
    }

    /// Parses the value of `KUBECLAW_MODEL_PRICES` (spec 5.1). `Err` names the offending entry.
    pub fn parse(raw: &str) -> Result<Self, String> {
        let mut map = BTreeMap::new();
        if raw.is_empty() {
            return Ok(Self(map));
        }
        for entry in raw.split(';') {
            let bad = |why: &str| format!("KUBECLAW_MODEL_PRICES entry \"{entry}\": {why}");
            let Some((model, nums)) = entry.split_once('=') else {
                return Err(bad(
                    "expected <model>=<input>,<output>,<cache_write>,<cache_read>",
                ));
            };
            if model.is_empty() {
                return Err(bad("the model id is empty"));
            }
            if model.chars().any(|c| c.is_whitespace() || c.is_control()) {
                return Err(bad("the model id contains whitespace"));
            }
            let fields: Vec<&str> = nums.split(',').collect();
            if fields.len() != 4 {
                return Err(bad(&format!(
                    "expected exactly 4 prices (input, output, cache_write, cache_read), got {}",
                    fields.len()
                )));
            }
            let mut p = [0u64; 4];
            for (slot, f) in p.iter_mut().zip(&fields) {
                *slot = parse_usd_per_million(f).map_err(|why| bad(&why))?;
            }
            let price = Price {
                input: p[0],
                output: p[1],
                cache_write: p[2],
                cache_read: p[3],
            };
            if map.insert(model.to_string(), price).is_some() {
                return Err(bad("the model is listed twice"));
            }
        }
        Ok(Self(map))
    }
}

/// A non-negative decimal with at most 6 fraction digits ("3", "0.30", "3.75") as micro-USD (x 1e6).
fn parse_usd_per_million(s: &str) -> Result<u64, String> {
    let bad = || format!("\"{s}\" is not a non-negative decimal with at most 6 fractional digits");
    let (int, frac) = match s.split_once('.') {
        Some((i, f)) => (i, f),
        None => (s, ""),
    };
    let digits = |t: &str| t.bytes().all(|b| b.is_ascii_digit());
    if int.is_empty()
        || !digits(int)
        || !digits(frac)
        || (s.contains('.') && frac.is_empty())
        || frac.len() > 6
    {
        return Err(bad());
    }
    let int: u64 = int.parse().map_err(|_| format!("\"{s}\" is too large"))?;
    let frac_micro: u64 = format!("{frac:0<6}").parse().map_err(|_| bad())?;
    int.checked_mul(1_000_000)
        .and_then(|v| v.checked_add(frac_micro))
        // A price this large (above 10^12 USD per million tokens) is a typo; it also keeps the i128 cost sum far from overflow.
        .filter(|v| *v <= 1_000_000_000_000_000_000)
        .ok_or_else(|| format!("\"{s}\" is too large"))
}

/// Prices the call, writes the ledger row and the rollup (one store transaction) and bumps the metrics; for a call in a budgeted task
/// tree it then adds the call's spend to the root task row, whether or not the ledger write succeeded. Never fails the call.
pub async fn record(pool: &PgPool, settings: &UsageSettings, ctx: &UsageContext, m: &Measured) {
    let cost = settings.prices.cost_microusd(&m.model, &m.split);
    let row = store::Row {
        principal: ctx.principal,
        channel_instance_id: ctx.channel_instance.clone(),
        conversation_id: ctx.conversation_id,
        turn_id: ctx.turn_id,
        agent_run_id: ctx.agent_run_id,
        source: ctx.source,
        via: ctx.via.clone(),
        model: m.model.clone(),
        input_tokens: i64::from(m.split.uncached_input),
        cache_creation_tokens: i64::from(m.split.cache_creation),
        cache_read_tokens: i64::from(m.split.cache_read),
        output_tokens: i64::from(m.split.output),
        cost_microusd: cost,
    };
    record_with(
        ctx,
        m,
        cost,
        // The app clock, like `check`: both sides of the budget agree on the day however far the database clock is from this host's.
        store::record_at(pool, &row, Some(Utc::now())),
        |root, tokens, cost| kubeclaw_store::task_budget::add_spend(pool, root, tokens, cost),
    )
    .await
}

/// `record` over two seams: the finished ledger write and the counter write.
async fn record_with<F, Fut>(
    ctx: &UsageContext,
    m: &Measured,
    cost: Option<i64>,
    ledger_write: impl std::future::Future<Output = anyhow::Result<()>>,
    counter_write: F,
) where
    F: FnOnce(Uuid, i64, i64) -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<u64>>,
{
    match ledger_write.await {
        Ok(()) => count_metrics(ctx, m, cost),
        Err(e) => {
            WRITE_FAILURES.inc();
            tracing::error!(error = %format!("{e:#}"), source = ctx.source.as_str(), model = %m.model, "usage ledger write failed; the call is not recorded");
        }
    }
    if let Some(root) = ctx.tree {
        let (tokens, cost) = crate::task_budget::spend_of(m, cost);
        crate::task_budget::record_spend_with(root, tokens, cost, counter_write).await;
    }
}

fn count_metrics(ctx: &UsageContext, m: &Measured, cost: Option<i64>) {
    let src = ctx.source.as_str();
    for (class, n) in CLASSES.iter().zip([
        m.split.uncached_input,
        m.split.cache_creation,
        m.split.cache_read,
        m.split.output,
    ]) {
        TOKENS.add(&[src, class, &m.model], u64::from(n));
    }
    if let Some(c) = cost {
        COST.add(&[src, &m.model], u64::try_from(c).unwrap_or(0));
    }
    CALLS.inc(&[src, &m.model, if cost.is_some() { "true" } else { "false" }]);
}

/// Counts a call that ended without a usage block (no ledger row).
pub fn unmeasured(source: Source) {
    UNMEASURED.inc(&[source.as_str()]);
}

/// Records ONE model call exactly once however its future ends. The call site feeds `usage` as events arrive (or sets a usage it
/// measured itself with [`RecordOnDrop::set_measured`]) and ends the call with [`RecordOnDrop::finish`]. When the guard is dropped
/// first (the future was cancelled, timed out or its client went away) the `Drop` does the same: a measured call is recorded on a
/// task of the current runtime, and an unmeasured one, or one with no runtime to spawn on, is counted in
/// `kubeclaw_llm_usage_unmeasured_total`.
///
/// The write always runs on its own task, so dropping the future that awaits [`RecordOnDrop::finish`] cannot lose or repeat it.
pub struct RecordOnDrop {
    pool: PgPool,
    settings: Arc<UsageSettings>,
    ctx: UsageContext,
    model: String,
    /// The latest usage the call reported.
    pub usage: CallUsage,
    /// A usage the call site measured itself; wins over `usage`.
    measured: Option<Measured>,
    /// The call's in-flight budget reservation (D11); released once the record is written, or at once when nothing is recorded.
    reservation: Option<Reservation>,
    done: bool,
}

impl RecordOnDrop {
    pub fn new(
        pool: &PgPool,
        settings: &Arc<UsageSettings>,
        ctx: UsageContext,
        model: &str,
    ) -> Self {
        RecordOnDrop {
            pool: pool.clone(),
            settings: settings.clone(),
            ctx,
            model: model.to_string(),
            usage: CallUsage::default(),
            measured: None,
            reservation: None,
            done: false,
        }
    }

    /// Hands the guard the call's budget reservation: it is released by whichever way the guard ends (`finish` or drop), after the
    /// usage row is written, so the spend and the reservation are never both missing from a concurrent check.
    pub fn with_reservation(mut self, reservation: Option<Reservation>) -> Self {
        self.reservation = reservation;
        self
    }

    /// Replaces the measured usage (`None` clears it): for callers that scan the usage out of a response themselves.
    pub fn set_measured(&mut self, m: Option<Measured>) {
        self.measured = m;
    }

    /// The model id the call is recorded under.
    pub fn model(&self) -> &str {
        &self.model
    }

    /// Replaces the model the call is recorded under with the one that SERVED it (a fallback hop answered, not the requested model).
    /// `settle` builds the `Measured` from `self.model` at the end, so the price, the ledger row and `kubeclaw_llm_calls_total{model}`
    /// all follow it.
    pub fn set_model(&mut self, model: &str) {
        self.model = model.to_string();
    }

    fn current(&self) -> Option<Measured> {
        self.measured
            .clone()
            .or_else(|| self.usage.finish(&self.model))
    }

    /// Disarms the guard and starts the record; `None` when nothing was measured (counted unmeasured) or there is no runtime.
    fn settle(&mut self) -> Option<tokio::task::JoinHandle<()>> {
        self.done = true;
        let reservation = self.reservation.take();
        let Some(m) = self.current() else {
            unmeasured(self.ctx.source);
            return None;
        };
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            unmeasured(self.ctx.source);
            return None;
        };
        let (pool, settings, ctx) = (self.pool.clone(), self.settings.clone(), self.ctx.clone());
        Some(rt.spawn(async move {
            record(&pool, &settings, &ctx, &m).await;
            drop(reservation);
        }))
    }

    /// The call ended: record it (or count it unmeasured) and disarm the guard.
    pub async fn finish(mut self) {
        if let Some(h) = self.settle() {
            let _ = h.await;
        }
    }
}

impl Drop for RecordOnDrop {
    fn drop(&mut self) {
        if !self.done {
            self.settle();
        }
    }
}

/// A model call refused because a usage budget is exhausted. Its `Display` is the turn text (spec 7), safe for the wire.
#[derive(Debug, Clone)]
pub struct UsageBudgetExceeded {
    pub subject_kind: SubjectKind,
    pub subject_label: String,
    pub metric: Metric,
    pub period: Period,
    pub resets_at: DateTime<Utc>,
}

/// The fixed start of every turn-side refusal text (a failed subagent run keeps such a text as its reason).
pub const REFUSAL_PREFIX: &str = "usage budget reached (";

impl UsageBudgetExceeded {
    fn subject(&self) -> String {
        match self.subject_kind {
            SubjectKind::User => format!("user {}", self.subject_label),
            SubjectKind::Group => format!("group {}", self.subject_label),
            SubjectKind::ChannelInstance => format!("channel {}", self.subject_label),
        }
    }
    fn resets(&self) -> String {
        self.resets_at.to_rfc3339_opts(SecondsFormat::Secs, true)
    }
    /// The gateway message: `usage_budget_exceeded: ` + the turn text (`usage budget reached (<subject>, <period>); resets at <RFC3339>`).
    pub fn gateway_text(&self) -> String {
        format!("usage_budget_exceeded: {self}")
    }
    /// Whole seconds from `now` to the reset, at least 1 (`Retry-After`).
    pub fn retry_after_secs(&self, now: DateTime<Utc>) -> u64 {
        u64::try_from((self.resets_at - now).num_seconds())
            .unwrap_or(0)
            .max(1)
    }
}

impl From<Exhausted> for UsageBudgetExceeded {
    fn from(e: Exhausted) -> Self {
        UsageBudgetExceeded {
            subject_kind: e.subject_kind,
            subject_label: e.subject_label,
            metric: e.metric,
            period: e.period,
            resets_at: e.resets_at,
        }
    }
}

impl std::fmt::Display for UsageBudgetExceeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{REFUSAL_PREFIX}{}, {}); resets at {}",
            self.subject(),
            self.period.as_str(),
            self.resets()
        )
    }
}

impl std::error::Error for UsageBudgetExceeded {}

/// The budget check before a model call: `Err` = refused (counted in `kubeclaw_budget_refusals_total`); a store error fails open
/// (logged, counted, `Ok`).
pub async fn check(
    pool: &PgPool,
    principal: Uuid,
    channel_instance: Option<&str>,
    now: DateTime<Utc>,
) -> Result<(), UsageBudgetExceeded> {
    match store::check_budgets(pool, principal, channel_instance, now).await {
        Ok(None) => Ok(()),
        Ok(Some(e)) => {
            REFUSALS.inc(&[e.subject_kind.as_str(), e.metric.as_str()]);
            Err(e.into())
        }
        Err(e) => {
            CHECK_FAILURES.inc();
            tracing::error!(error = %format!("{e:#}"), "usage budget check failed; the call proceeds (fail open)");
            Ok(())
        }
    }
}

/// What one call may use at most (D11), in both budget units. Cost is 0 for an unpriced model, as unpriced usage is recorded.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Reserved {
    pub tokens: i64,
    pub cost_microusd: i64,
}

/// A call's worst case before it runs: the tokens it may send and receive (a route's `reserve_estimate`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Estimate {
    pub input_tokens: u64,
    pub output_tokens: u64,
}

impl Estimate {
    /// `ceil(body bytes / 4)` input tokens and `output_tokens` of output.
    pub fn of_body(body_len: usize, output_tokens: u64) -> Self {
        Estimate {
            input_tokens: (body_len as u64).div_ceil(4),
            output_tokens,
        }
    }

    /// The estimate at `model`'s price. An unpriced model reserves no cost.
    pub fn reserved(&self, prices: &ModelPrices, model: &str) -> Reserved {
        let clamp = |n: u64| u32::try_from(n).unwrap_or(u32::MAX);
        let cost = prices
            .cost_microusd(
                model,
                &Split {
                    uncached_input: clamp(self.input_tokens),
                    output: clamp(self.output_tokens),
                    ..Split::default()
                },
            )
            .unwrap_or(0);
        Reserved {
            tokens: i64::try_from(self.input_tokens.saturating_add(self.output_tokens))
                .unwrap_or(i64::MAX),
            cost_microusd: cost,
        }
    }
}

type ScopeKey = (&'static str, String);

/// The in-flight reservations of the gateway's LLM calls, per budget scope (a user, a group or a channel instance), in memory
/// (single replica, like the gateway's other limiters).
#[derive(Debug, Default)]
pub struct Reservations(Mutex<BTreeMap<ScopeKey, Reserved>>);

impl Reservations {
    /// What other in-flight calls hold for `scope` (observability and tests).
    pub fn held(&self, kind: SubjectKind, label: &str) -> Reserved {
        let map = self.0.lock().unwrap_or_else(|e| e.into_inner());
        map.get(&(kind.as_str(), label.to_string()))
            .copied()
            .unwrap_or_default()
    }

    /// The atomic check and reserve. Under ONE lock: every budget in `budgets` must satisfy `spent + the others' reservations <
    /// limit` (the call's own amount is never part of its own check); if any refuses, that budget is returned and nothing is
    /// inserted, otherwise `amount` is inserted for every distinct scope in the same critical section.
    pub fn check_and_reserve<'a>(
        self: &Arc<Self>,
        budgets: &'a [store::BudgetWithSpend],
        amount: Reserved,
    ) -> Result<Reservation, &'a store::BudgetWithSpend> {
        let mut map = self.0.lock().unwrap_or_else(|e| e.into_inner());
        for b in budgets {
            let held = map
                .get(&(b.subject_kind.as_str(), b.subject_label.clone()))
                .copied()
                .unwrap_or_default();
            let others = match b.metric {
                Metric::Tokens => held.tokens,
                Metric::CostUsd => held.cost_microusd,
            };
            if b.spent.saturating_add(others) >= b.limit {
                return Err(b);
            }
        }
        let mut scopes: Vec<ScopeKey> = Vec::new();
        for b in budgets {
            let key = (b.subject_kind.as_str(), b.subject_label.clone());
            if !scopes.contains(&key) {
                let e = map.entry(key.clone()).or_default();
                e.tokens = e.tokens.saturating_add(amount.tokens);
                e.cost_microusd = e.cost_microusd.saturating_add(amount.cost_microusd);
                scopes.push(key);
            }
        }
        Ok(Reservation {
            owner: self.clone(),
            scopes,
            amount,
        })
    }
}

/// One call's reservation; released when dropped (the usage guard holds it until the usage row is written).
#[derive(Debug)]
pub struct Reservation {
    owner: Arc<Reservations>,
    scopes: Vec<ScopeKey>,
    amount: Reserved,
}

impl Drop for Reservation {
    fn drop(&mut self) {
        let mut map = self.owner.0.lock().unwrap_or_else(|e| e.into_inner());
        for key in self.scopes.drain(..) {
            if let Some(e) = map.get_mut(&key) {
                e.tokens = e.tokens.saturating_sub(self.amount.tokens);
                e.cost_microusd = e.cost_microusd.saturating_sub(self.amount.cost_microusd);
                if *e == Reserved::default() {
                    map.remove(&key);
                }
            }
        }
    }
}

/// The gateway's budget check with reservations (D11): reads the budgets that apply and their `spent` (a failing read fails open,
/// logged and counted, with no reservation), then checks and reserves under the reservations lock. `Err` = refused (counted in
/// `kubeclaw_budget_refusals_total`); `Ok(Some)` holds `amount` against every scope that has a budget until it is dropped.
pub async fn check_and_reserve(
    pool: &PgPool,
    reservations: &Arc<Reservations>,
    principal: Uuid,
    channel_instance: Option<&str>,
    now: DateTime<Utc>,
    amount: Reserved,
) -> Result<Option<Reservation>, UsageBudgetExceeded> {
    let budgets = match store::applicable_budgets(pool, principal, channel_instance, now).await {
        Ok(b) => b,
        Err(e) => {
            CHECK_FAILURES.inc();
            tracing::error!(error = %format!("{e:#}"), "usage budget check failed; the call proceeds (fail open)");
            return Ok(None);
        }
    };
    if budgets.is_empty() {
        return Ok(None);
    }
    match reservations.check_and_reserve(&budgets, amount) {
        Ok(r) => Ok(Some(r)),
        Err(b) => {
            REFUSALS.inc(&[b.subject_kind.as_str(), b.metric.as_str()]);
            Err(UsageBudgetExceeded {
                subject_kind: b.subject_kind,
                subject_label: b.subject_label.clone(),
                metric: b.metric,
                period: b.period,
                resets_at: b.resets_at,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prices() -> ModelPrices {
        ModelPrices::parse("claude-sonnet-4-5=3,15,3.75,0.30;claude-haiku-4-5=1,5,1.25,0.10;embed-small=0.02,0,0,0").unwrap()
    }

    fn budget_of(
        kind: SubjectKind,
        label: &str,
        metric: Metric,
        spent: i64,
        limit: i64,
    ) -> store::BudgetWithSpend {
        store::BudgetWithSpend {
            id: Uuid::new_v4(),
            subject_kind: kind,
            subject_label: label.into(),
            metric,
            period: Period::Month,
            limit,
            spent,
            unpriced_calls: 0,
            resets_at: "2026-01-01T00:00:00Z".parse().unwrap(),
        }
    }

    #[test]
    fn the_estimate_is_input_bytes_over_four_rounded_up_plus_output_at_the_models_price() {
        let e = Estimate::of_body(10, 100);
        assert_eq!((e.input_tokens, e.output_tokens), (3, 100));
        assert_eq!(Estimate::of_body(0, 0).input_tokens, 0);
        assert_eq!(Estimate::of_body(8, 0).input_tokens, 2);
        let p = prices();
        // sonnet: 3 USD in, 15 USD out per million tokens: 3 * 3 + 100 * 15 micro-USD
        assert_eq!(
            e.reserved(&p, "claude-sonnet-4-5"),
            Reserved {
                tokens: 103,
                cost_microusd: 9 + 1500
            }
        );
        // an unpriced model reserves no cost (its tokens still count against token budgets)
        assert_eq!(
            e.reserved(&p, "unpriced"),
            Reserved {
                tokens: 103,
                cost_microusd: 0
            }
        );
        // an embeddings estimate has no output
        assert_eq!(
            Estimate::of_body(40, 0).reserved(&p, "embed-small").tokens,
            10
        );
    }

    #[test]
    fn the_check_excludes_the_calls_own_amount_and_includes_the_others() {
        let r = Arc::new(Reservations::default());
        let b = [budget_of(SubjectKind::User, "u", Metric::Tokens, 0, 100)];
        let amt = Reserved {
            tokens: 60,
            cost_microusd: 0,
        };
        // 60 < 100 on its own; and even an amount over the limit runs when nothing else is in flight
        let a = r.check_and_reserve(&b, amt).unwrap();
        assert_eq!(r.held(SubjectKind::User, "u").tokens, 60);
        // one other (60 < 100): admitted; two others (120 >= 100): refused
        let c = r.check_and_reserve(&b, amt).unwrap();
        assert_eq!(r.held(SubjectKind::User, "u").tokens, 120);
        assert!(r.check_and_reserve(&b, amt).is_err());
        assert_eq!(
            r.held(SubjectKind::User, "u").tokens,
            120,
            "a refusal inserts nothing"
        );
        drop(a);
        assert_eq!(r.held(SubjectKind::User, "u").tokens, 60);
        drop(c);
        assert_eq!(r.held(SubjectKind::User, "u"), Reserved::default());
        let huge = Reserved {
            tokens: 1_000,
            cost_microusd: 0,
        };
        assert!(
            r.check_and_reserve(&b, huge).is_ok(),
            "a budget smaller than one worst case still admits the first call"
        );
    }

    #[test]
    fn spent_counts_with_the_reservations_and_each_metric_uses_its_own_unit() {
        let r = Arc::new(Reservations::default());
        let tokens = budget_of(SubjectKind::User, "u", Metric::Tokens, 40, 100);
        let cost = budget_of(SubjectKind::User, "u", Metric::CostUsd, 0, 50);
        let amt = Reserved {
            tokens: 30,
            cost_microusd: 25,
        };
        let both = [tokens.clone(), cost.clone()];
        let _a = r.check_and_reserve(&both, amt).unwrap(); // 40 + 0 < 100, 0 + 0 < 50
        let _b = r.check_and_reserve(&both, amt).unwrap(); // 40 + 30 < 100, 0 + 25 < 50
                                                           // 40 + 60 >= 100 refuses on tokens; cost (50 >= 50) would too
        let refused = r.check_and_reserve(&both, amt).unwrap_err();
        assert_eq!(
            refused.metric,
            Metric::Tokens,
            "the first refusing budget in order"
        );
        let only_cost = [cost];
        assert_eq!(
            r.check_and_reserve(&only_cost, amt).unwrap_err().metric,
            Metric::CostUsd
        );
    }

    #[test]
    fn any_refusing_scope_inserts_nothing_in_any_scope() {
        let r = Arc::new(Reservations::default());
        let user = budget_of(SubjectKind::User, "u", Metric::Tokens, 0, 1000);
        let group = budget_of(SubjectKind::Group, "g", Metric::Tokens, 100, 100);
        let amt = Reserved {
            tokens: 5,
            cost_microusd: 0,
        };
        let both = [user.clone(), group];
        let e = r.check_and_reserve(&both, amt).unwrap_err();
        assert_eq!(e.subject_kind, SubjectKind::Group);
        assert_eq!(r.held(SubjectKind::User, "u"), Reserved::default());
        assert_eq!(r.held(SubjectKind::Group, "g"), Reserved::default());
        // two budgets of one scope reserve it once
        let month = budget_of(SubjectKind::User, "u", Metric::Tokens, 0, 1000);
        let day = store::BudgetWithSpend {
            period: Period::Day,
            ..month.clone()
        };
        let _g = r.check_and_reserve(&[day, month], amt).unwrap();
        assert_eq!(r.held(SubjectKind::User, "u").tokens, 5);
    }

    #[tokio::test]
    async fn set_model_changes_the_model_the_call_is_priced_and_recorded_under() {
        let pool = PgPool::connect_lazy("postgres://u:p@127.0.0.1:1/none").unwrap();
        let ctx = UsageContext {
            principal: Uuid::nil(),
            channel_instance: None,
            conversation_id: None,
            turn_id: None,
            agent_run_id: None,
            source: Source::Turn,
            via: None,
            tree: None,
        };
        let mut rec = RecordOnDrop::new(&pool, &Arc::new(UsageSettings::default()), ctx, "model-a");
        rec.usage.set(10, 0, 0, Some(5));
        assert_eq!(rec.model(), "model-a");
        assert_eq!(rec.usage.finish(rec.model()).unwrap().model, "model-a");
        rec.set_model("model-b");
        assert_eq!(rec.model(), "model-b");
        assert_eq!(rec.usage.finish(rec.model()).unwrap().model, "model-b");
        rec.done = true; // nothing to record: keep the drop away from the database
    }

    #[test]
    fn with_models_appends_routed_models_in_order_without_duplicates() {
        let s = UsageSettings {
            prices: prices(),
            deployment_models: vec!["a".into(), "b".into()],
        };
        let s = s.with_models([
            "c".to_string(),
            "a".to_string(),
            "d".to_string(),
            "c".to_string(),
        ]);
        assert_eq!(s.deployment_models, ["a", "b", "c", "d"]);
        assert_eq!(
            UsageSettings::default()
                .with_models(Vec::new())
                .deployment_models,
            Vec::<String>::new()
        );
    }

    #[test]
    fn the_spec_example_parses_to_micro_usd_per_million() {
        let p = prices();
        assert_eq!(
            p.get("claude-sonnet-4-5"),
            Some(&Price {
                input: 3_000_000,
                output: 15_000_000,
                cache_write: 3_750_000,
                cache_read: 300_000
            })
        );
        assert_eq!(
            p.get("embed-small"),
            Some(&Price {
                input: 20_000,
                output: 0,
                cache_write: 0,
                cache_read: 0
            })
        );
        assert!(p.get("other").is_none());
        assert!(ModelPrices::parse("").unwrap().is_empty());
    }

    #[test]
    fn each_bad_entry_is_refused_naming_the_entry() {
        for (raw, why) in [
            ("m", "expected <model>="),
            ("=1,2,3,4", "model id is empty"),
            ("m=1,2,3", "exactly 4 prices"),
            ("m=1,2,3,4,5", "exactly 4 prices"),
            ("m=1,2,3,-4", "not a non-negative decimal"),
            ("m=1,2,x,4", "not a non-negative decimal"),
            ("m=1,2,,4", "not a non-negative decimal"),
            ("m=1,2,3.,4", "not a non-negative decimal"),
            ("m=1,2,.5,4", "not a non-negative decimal"),
            ("m=1,2,3.1234567,4", "at most 6 fractional digits"),
            ("m=1e3,2,3,4", "not a non-negative decimal"),
            ("m=1,2,3,4;m=5,6,7,8", "listed twice"),
            ("a=1,2,3,4;", "expected <model>="),
            ("a b=1,2,3,4", "whitespace"),
            ("m=99999999999999999999999,2,3,4", "too large"),
        ] {
            let e = ModelPrices::parse(raw).unwrap_err();
            assert!(
                e.starts_with("KUBECLAW_MODEL_PRICES entry \""),
                "{raw}: {e}"
            );
            assert!(e.contains(why), "{raw}: {e}");
        }
        let e = ModelPrices::parse("ok=1,2,3,4;broken=1,2").unwrap_err();
        assert!(e.contains("entry \"broken=1,2\""), "{e}");
    }

    #[test]
    fn cost_rounds_half_up_to_micro_usd_per_call() {
        let p = prices();
        let split = |u, cw, cr, o| Split {
            uncached_input: u,
            cache_creation: cw,
            cache_read: cr,
            output: o,
        };
        // 1000 in * 3 + 100 out * 15 = 3000 + 1500 = 4500 micro-USD
        assert_eq!(
            p.cost_microusd("claude-sonnet-4-5", &split(1000, 0, 0, 100)),
            Some(4500)
        );
        // every class: 1M uncached 3 + 1M write 3.75 + 1M read 0.3 + 1M out 15 = 22.05 USD
        assert_eq!(
            p.cost_microusd(
                "claude-sonnet-4-5",
                &split(1_000_000, 1_000_000, 1_000_000, 1_000_000)
            ),
            Some(22_050_000)
        );
        // embed-small: 25 tokens * 0.02 = 0.5 micro-USD, rounds half up to 1; 24 tokens = 0.48 -> 0
        assert_eq!(p.cost_microusd("embed-small", &split(25, 0, 0, 0)), Some(1));
        assert_eq!(p.cost_microusd("embed-small", &split(24, 0, 0, 0)), Some(0));
        assert_eq!(p.cost_microusd("unknown", &split(1, 1, 1, 1)), None);
    }

    #[test]
    fn a_later_usage_event_replaces_the_earlier_one_for_a_call() {
        let mut u = CallUsage::default();
        assert!(u.finish("m").is_none());
        u.set(10, 2, 3, None);
        assert_eq!(
            u.finish("m").unwrap().split,
            Split {
                uncached_input: 10,
                cache_creation: 2,
                cache_read: 3,
                output: 0
            }
        );
        u.set(10, 2, 3, Some(7));
        assert_eq!(u.finish("m").unwrap().split.output, 7);
    }

    #[test]
    fn refusal_texts_are_verbatim() {
        let e = UsageBudgetExceeded {
            subject_kind: SubjectKind::Group,
            subject_label: "eng".into(),
            metric: Metric::Tokens,
            period: Period::Month,
            resets_at: "2026-01-01T00:00:00Z".parse().unwrap(),
        };
        assert_eq!(
            e.to_string(),
            "usage budget reached (group eng, month); resets at 2026-01-01T00:00:00Z"
        );
        assert_eq!(e.gateway_text(), "usage_budget_exceeded: usage budget reached (group eng, month); resets at 2026-01-01T00:00:00Z");
        let now: DateTime<Utc> = "2025-12-31T23:00:00Z".parse().unwrap();
        assert_eq!(e.retry_after_secs(now), 3600);
        assert_eq!(
            e.retry_after_secs("2026-01-01T00:00:00Z".parse().unwrap()),
            1,
            "at least one second"
        );
        let u = UsageBudgetExceeded {
            subject_kind: SubjectKind::User,
            subject_label: "alice".into(),
            ..e.clone()
        };
        assert!(u
            .to_string()
            .starts_with("usage budget reached (user alice, month)"));
        let c = UsageBudgetExceeded {
            subject_kind: SubjectKind::ChannelInstance,
            subject_label: "sig-1".into(),
            ..e
        };
        assert!(c
            .to_string()
            .starts_with("usage budget reached (channel sig-1, month)"));
    }

    fn tree_ctx(tree: Option<Uuid>) -> UsageContext {
        UsageContext {
            principal: Uuid::nil(),
            channel_instance: None,
            conversation_id: None,
            turn_id: None,
            agent_run_id: None,
            source: Source::Turn,
            via: None,
            tree,
        }
    }

    fn measured() -> Measured {
        Measured {
            model: "m".into(),
            split: Split {
                uncached_input: 10,
                cache_creation: 0,
                cache_read: 5,
                output: 3,
            },
        }
    }

    #[tokio::test]
    async fn record_counts_for_a_tree_even_when_the_ledger_write_fails() {
        let root = Uuid::from_u128(7);
        for ledger_ok in [true, false] {
            let seen = Mutex::new(Vec::new());
            let (w0, c0) = (
                WRITE_FAILURES.get(),
                crate::task_budget::RECORD_FAILURES.get(),
            );
            record_with(
                &tree_ctx(Some(root)),
                &measured(),
                Some(42),
                async move {
                    if ledger_ok {
                        Ok(())
                    } else {
                        Err(anyhow::anyhow!("ledger down"))
                    }
                },
                |r, t, c| {
                    seen.lock().unwrap().push((r, t, c));
                    async { Ok(1) }
                },
            )
            .await;
            assert_eq!(
                *seen.lock().unwrap(),
                vec![(root, 18, 42)],
                "ledger_ok={ledger_ok}"
            );
            assert_eq!(WRITE_FAILURES.get() - w0, u64::from(!ledger_ok));
            assert_eq!(
                crate::task_budget::RECORD_FAILURES.get(),
                c0,
                "the failure counter bumps only when the counter write fails"
            );
        }
        let c0 = crate::task_budget::RECORD_FAILURES.get();
        record_with(
            &tree_ctx(Some(root)),
            &measured(),
            None,
            async { Ok(()) },
            |_, _, _| async { Err(anyhow::anyhow!("counter down")) },
        )
        .await;
        assert_eq!(crate::task_budget::RECORD_FAILURES.get(), c0 + 1);
    }

    #[tokio::test]
    async fn record_without_a_tree_writes_no_counter() {
        let called = Mutex::new(false);
        record_with(
            &tree_ctx(None),
            &measured(),
            Some(1),
            async { Ok(()) },
            |_, _, _| {
                *called.lock().unwrap() = true;
                async { Ok(1) }
            },
        )
        .await;
        assert!(!*called.lock().unwrap());
    }

    #[tokio::test]
    async fn an_unmeasured_call_adds_nothing() {
        // A call with no usage block never reaches `record`: the guard counts it unmeasured and writes no counter.
        let pool = PgPool::connect_lazy("postgres://u:p@127.0.0.1:1/none").unwrap();
        let mut rec = RecordOnDrop::new(
            &pool,
            &Arc::new(UsageSettings::default()),
            tree_ctx(Some(Uuid::from_u128(1))),
            "m",
        );
        assert!(rec.current().is_none());
        assert!(rec.settle().is_none(), "nothing to record");
    }

    #[test]
    fn the_families_render_with_their_series_at_zero() {
        let mut out = String::new();
        render(&mut out);
        for name in [
            "kubeclaw_llm_tokens_total",
            "kubeclaw_llm_cost_microusd_total",
            "kubeclaw_llm_calls_total",
            "kubeclaw_budget_refusals_total",
            "kubeclaw_usage_write_failures_total",
            "kubeclaw_budget_check_failures_total",
            "kubeclaw_llm_usage_unmeasured_total",
        ] {
            assert!(
                out.contains(&format!("# TYPE {name} counter")),
                "{name}: {out}"
            );
        }
        assert!(
            out.contains("kubeclaw_llm_usage_unmeasured_total{source=\"gateway\"} "),
            "{out}"
        );
        assert!(
            out.contains(
                "kubeclaw_budget_refusals_total{subject_kind=\"group\",metric=\"cost_usd\"} "
            ),
            "{out}"
        );
    }
}
