//! User self-erasure by a channel command (docs/specs/2026-12-01-v2-data-governance.md part C): `/forget-me` in a direct conversation,
//! confirmed by `ERASE ME` within two minutes. Both messages are consumed before the model (never a turn, never in history, never
//! logged as text). Parsing is in `channel/inbound_prep.rs`; this module owns the texts, the eligibility checks, the request and
//! confirmation handlers and the metric. The erase itself is `principal_erase::erase_principal`.

use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use futures::FutureExt;
use kubeclaw_metrics::CounterVec;
use kubeclaw_store::{PrincipalId, ANONYMOUS_PRINCIPAL};
use uuid::Uuid;

use kubeclaw_broker::shutdown::Shutdown;

use crate::leader::LeaderGate;
use crate::principal_erase::{erase_principal, EraseActor, EraseDeps};
use crate::secrets::writer::SecretWriter;
use crate::turn::TurnDeps;

pub const REFUSED_NOT_DIRECT: &str = "Send /forget-me in a direct conversation with me.";
pub const REFUSED_DISABLED: &str =
    "Self-erasure is not enabled on this deployment. Ask an operator to erase your account.";
pub const REFUSED_UNVERIFIED: &str =
    "Your identity on this channel is not verified well enough to erase your account here. Ask an operator.";
pub const REFUSED_ADMIN: &str =
    "Accounts with administrator access cannot be erased this way. Ask another operator.";
pub const REQUEST_PROMPT: &str = "Erase your account data? This permanently erases: your direct conversations (every message in them), \
your linked services and secrets, your schedules and tasks, your usage records, and your account's email and password. \
This keeps: messages you sent in group or shared conversations, audit records, the link between your channel identity and the disabled account, and your username as a disabled account. \
Reply ERASE ME within 2 minutes to confirm.";
pub const CONFIRM_EXPIRED: &str = "That confirmation expired. Send /forget-me again to start over.";
pub const ERASING: &str =
    "Your account is being erased. Messages you send from now on are refused.";

const COMMAND: &str = "/forget-me";
const CONFIRMATION: &str = "erase me";
const MAX_BOT_NAME: usize = 64;
/// Anything longer is never one of the two commands (a huge message is not scanned).
const MAX_COMMAND_BYTES: usize = COMMAND.len() + 1 + MAX_BOT_NAME + 8;

/// How the channel service is wired for self-erasure (`ChannelServiceImpl::with_self_erase`). Without it the command is consumed and
/// refused as disabled.
#[derive(Clone)]
pub struct SelfErase {
    pub writer: Arc<dyn SecretWriter>,
    /// `KUBECLAW_SELF_ERASE`.
    pub enabled: bool,
}

/// What `prepare` knew when it consumed the message: never the text.
#[derive(Debug, Clone)]
pub struct SelfEraseAttempt {
    pub principal: PrincipalId,
    pub weak_sender: Option<String>,
    pub weak: bool,
    pub direct: bool,
    pub idem: Option<String>,
}

impl SelfEraseAttempt {
    pub(crate) fn new(
        principal: PrincipalId,
        weak_sender: Option<String>,
        weak: bool,
        direct: bool,
        idem: Option<String>,
    ) -> Self {
        Self {
            principal,
            weak_sender,
            weak,
            direct,
            idem,
        }
    }
}

/// Whether the whole trimmed message is `/forget-me` or `/forget-me@<botname>` (ASCII case-insensitive; the bot-name rule of
/// `/secret@botname`). Extra words make it ordinary text.
pub fn parse_request(text: &str) -> bool {
    let t = text.trim();
    if t.len() > MAX_COMMAND_BYTES {
        return false;
    }
    let Some(head) = t.as_bytes().get(..COMMAND.len()) else {
        return false;
    };
    if !head.eq_ignore_ascii_case(COMMAND.as_bytes()) {
        return false;
    }
    let rest = &t[COMMAND.len()..];
    match rest.strip_prefix('@') {
        None => rest.is_empty(),
        Some(name) => {
            !name.is_empty()
                && name.len() <= MAX_BOT_NAME
                && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        }
    }
}

/// Whether the whole trimmed message is `erase me` (ASCII case-insensitive). The caller also requires a direct conversation and a pending row.
pub fn is_confirmation(text: &str) -> bool {
    text.trim().eq_ignore_ascii_case(CONFIRMATION)
}

// ---- metric ----

static TOTAL: CounterVec = CounterVec::new(
    "kubeclaw_self_erase_total",
    "User self-erasure flow outcomes (a /forget-me request, a refusal, an erase that completed, an erase that failed).",
    &["outcome"],
);
const OUTCOMES: [&str; 4] = ["requested", "refused", "erased", "failed"];

pub fn init_metrics() {
    for o in OUTCOMES {
        TOTAL.with(&[o]);
    }
}

pub fn render(out: &mut String) {
    init_metrics();
    TOTAL.render(out);
}

/// The counter's current value (tests assert deltas: the static is process-global).
pub fn total(outcome: &str) -> u64 {
    TOTAL.with(&[outcome]).get()
}

fn count(outcome: &str) {
    TOTAL.add(&[outcome], 1);
}

// ---- replies ----

/// What the channel path sends back; mapped to `Reply::Ack` / `Reply::Error` in `channel/mod.rs`.
#[derive(Debug, PartialEq, Eq)]
pub enum SelfEraseReply {
    Ack(&'static str),
    /// A refusal: `Reply::Error` with `self_erase_refused`.
    Refused(&'static str),
    /// A store or policy failure: the generic `identity_unavailable` error.
    Unavailable,
}

/// A refused check: its audit reason and its text.
#[derive(Debug, PartialEq, Eq)]
pub struct Refusal {
    pub check: &'static str,
    pub text: &'static str,
}

/// The first failing check of spec 8.2 (public so the tests can call it with principals a channel cannot carry).
pub async fn eligibility(
    deps: &TurnDeps,
    cfg: Option<&SelfErase>,
    a: &SelfEraseAttempt,
) -> Result<Result<(), Refusal>, anyhow::Error> {
    if !a.direct {
        return Ok(Err(Refusal {
            check: "not a direct conversation",
            text: REFUSED_NOT_DIRECT,
        }));
    }
    if !cfg.is_some_and(|c| c.enabled) {
        return Ok(Err(Refusal {
            check: "self-erasure not enabled",
            text: REFUSED_DISABLED,
        }));
    }
    let user = a.principal.0;
    let human = user != ANONYMOUS_PRINCIPAL
        && kubeclaw_store::rbac::user_is_human(&deps.pool, user).await?;
    if !human || (a.weak && a.weak_sender.is_none()) {
        return Ok(Err(Refusal {
            check: "identity not verified well enough",
            text: REFUSED_UNVERIFIED,
        }));
    }
    let grants = deps.policy.effective_grants(a.principal).await?;
    if grants.0.iter().any(|g| g.resource.0.starts_with("admin:")) {
        return Ok(Err(Refusal {
            check: "administrator access",
            text: REFUSED_ADMIN,
        }));
    }
    Ok(Ok(()))
}

/// The audit reason of a self-erase that did not finish (disable failed, erase failed or panicked): operators find incomplete erases
/// with it and finish them with `user erase` (idempotent).
pub const FAILED_REASON: &str = "self-erase failed";

async fn audit(pool: &sqlx::PgPool, user: Uuid, verdict: &str, reason: &str) {
    if user == ANONYMOUS_PRINCIPAL {
        return;
    }
    if let Err(e) = kubeclaw_store::audit::insert_audit(
        pool,
        user,
        "admin",
        &format!("user:{user}"),
        verdict,
        reason,
        Some("self"),
    )
    .await
    {
        tracing::error!(error = %e, "writing a self-erase audit row failed");
    }
}

/// Runs the eligibility checks and turns a refusal into its reply (audit row and metric included).
async fn check(
    deps: &TurnDeps,
    cfg: Option<&SelfErase>,
    a: &SelfEraseAttempt,
) -> Result<(), SelfEraseReply> {
    match eligibility(deps, cfg, a).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(r)) => {
            audit(
                &deps.pool,
                a.principal.0,
                "deny",
                &format!("self-erase refused: {}", r.check),
            )
            .await;
            count("refused");
            Err(SelfEraseReply::Refused(r.text))
        }
        Err(e) => {
            tracing::error!(error = %e, "self-erase eligibility check failed");
            Err(SelfEraseReply::Unavailable)
        }
    }
}

/// `/forget-me` (spec 8.3): refuse, or record the pending confirmation and ask.
pub async fn handle_request(
    deps: &TurnDeps,
    cfg: Option<&SelfErase>,
    instance_id: &str,
    conversation_ref: &str,
    a: &SelfEraseAttempt,
) -> SelfEraseReply {
    if let Err(reply) = check(deps, cfg, a).await {
        return reply;
    }
    let user = a.principal.0;
    if let Err(e) = kubeclaw_store::self_erase::upsert(
        &deps.pool,
        user,
        instance_id,
        conversation_ref,
        kubeclaw_store::self_erase::CONFIRM_WINDOW_SECS,
    )
    .await
    {
        tracing::error!(error = %e, "recording a self-erase request failed");
        return SelfEraseReply::Unavailable;
    }
    audit(&deps.pool, user, "allow", "self-erase requested").await;
    count("requested");
    SelfEraseReply::Ack(REQUEST_PROMPT)
}

/// The erase that follows a confirmation. The channel path sends [`ERASING`] first, then calls [`EraseJob::start`].
pub struct EraseJob {
    deps: EraseDeps,
    pool: sqlx::PgPool,
    user: PrincipalId,
    username: String,
}

pub enum Confirmation {
    /// Reply and stop.
    Reply(SelfEraseReply),
    /// Reply [`ERASING`], then `start()` the job.
    Erase(EraseJob),
}

/// `ERASE ME` (spec 8.4 steps 1-2): consume the pending row, re-check, and hand back the job.
pub async fn handle_confirm(
    deps: &TurnDeps,
    cfg: Option<&SelfErase>,
    instance_id: &str,
    conversation_ref: &str,
    a: &SelfEraseAttempt,
) -> Confirmation {
    let user = a.principal.0;
    match kubeclaw_store::self_erase::consume(&deps.pool, user, instance_id, conversation_ref).await
    {
        Ok(true) => {}
        // The two minutes ran out between interception and use.
        Ok(false) => return Confirmation::Reply(SelfEraseReply::Ack(CONFIRM_EXPIRED)),
        Err(e) => {
            tracing::error!(error = %e, "consuming a self-erase request failed");
            return Confirmation::Reply(SelfEraseReply::Unavailable);
        }
    }
    if let Err(reply) = check(deps, cfg, a).await {
        return Confirmation::Reply(reply);
    }
    // `check` passed, so the feature is configured.
    let Some(cfg) = cfg else {
        return Confirmation::Reply(SelfEraseReply::Refused(REFUSED_DISABLED));
    };
    let username = match kubeclaw_store::rbac::username_by_id(&deps.pool, user).await {
        Ok(Some(u)) => u,
        Ok(None) => return Confirmation::Reply(SelfEraseReply::Refused(REFUSED_UNVERIFIED)),
        Err(e) => {
            tracing::error!(error = %e, "reading the username for a self-erase failed");
            return Confirmation::Reply(SelfEraseReply::Unavailable);
        }
    };
    Confirmation::Erase(EraseJob {
        deps: EraseDeps {
            pool: deps.pool.clone(),
            turns: deps.turn_control.clone(),
            jobs: Some(deps.jobs.clone()),
            secret_writer: cfg.writer.clone(),
            busy_wait: crate::channel::delete::DEFAULT_BUSY_WAIT,
            request_conversation: Some((instance_id.to_string(), conversation_ref.to_string())),
        },
        pool: deps.pool.clone(),
        user: a.principal,
        username,
    })
}

impl EraseJob {
    /// Spec 8.4 steps 4-5: audit, DISABLE (inline, so a later message is refused at once), then the erase in a detached, panic-caught
    /// task so the caller's ordering slot is not held for its duration. A failure is an ERROR log and `failed`; the operator re-runs
    /// `user erase` (idempotent).
    pub async fn start(self) {
        let EraseJob {
            deps,
            pool,
            user,
            username,
        } = self;
        if let Err(e) = kubeclaw_store::audit::insert_audit(
            &pool,
            user.0,
            "admin",
            &format!("user:{}", user.0),
            "allow",
            "self-erase confirmed",
            Some("self"),
        )
        .await
        {
            tracing::error!(error = %e, "writing a self-erase audit row failed");
        }
        use kubeclaw_store::rbac::SetUserStatusOutcome as O;
        match kubeclaw_store::rbac::set_user_status_as(&pool, &username, false, Some(user.0)).await
        {
            Ok(Some(O::Changed | O::Unchanged | O::Rejected | O::Erased)) => {}
            other => {
                count("failed");
                audit(&pool, user.0, "deny", FAILED_REASON).await;
                tracing::error!(
                    principal = %user.0, outcome = ?other.as_ref().map(|o| o.is_some()),
                    "self-erase: disabling the account failed; the operator must run `user erase`"
                );
                return;
            }
        }
        tokio::spawn(async move {
            let run = AssertUnwindSafe(erase_principal(&deps, user, EraseActor::SelfErase(user)))
                .catch_unwind()
                .await;
            match run {
                Ok(Ok(r)) => {
                    count("erased");
                    tracing::info!(
                        principal = %user.0, conversations_erased = r.conversations_erased,
                        services_removed = r.services_removed, secrets_removed = r.secrets_removed,
                        "self-erase completed"
                    );
                }
                Ok(Err(e)) => {
                    count("failed");
                    audit(&pool, user.0, "deny", FAILED_REASON).await;
                    tracing::error!(
                        principal = %user.0, error = %e,
                        "self-erase failed; the account stays disabled and part-erased until an operator runs `user erase`"
                    );
                }
                Err(panic) => {
                    count("failed");
                    audit(&pool, user.0, "deny", FAILED_REASON).await;
                    tracing::error!(
                        principal = %user.0, panic = %crate::panic_message(&*panic),
                        "PANIC in self-erase; the account stays disabled and part-erased until an operator runs `user erase`"
                    );
                }
            }
        });
    }
}

/// How many unfinished self-erases one startup pass resumes, and how long each may run.
pub const RESUME_MAX_USERS: i64 = 50;
pub const RESUME_PER_USER: std::time::Duration = std::time::Duration::from_secs(300);

/// The startup pass (PROJECT-STATE risk 425): finishes every self-erase that was confirmed (`self-erase confirmed` audit row) but
/// interrupted, for example by a restart between the reply and the end of the erase. The erase is idempotent. Bounded to
/// [`RESUME_MAX_USERS`] users, [`RESUME_PER_USER`] each, run once after startup recovery; a failure is an ERROR log, an audit row
/// `self-erase failed` and `kubeclaw_self_erase_total{outcome="failed"}`, and the next restart tries again. Returns the number erased.
/// Each user is re-validated right before the erase (`erase_principal` also refuses a user who is not `disabled` before any destructive
/// step), and `stop` (the shutdown signal) ends the pass between users. Only the leader runs it (HA-D7), through [`run_on_leadership`]:
/// in single mode the process holds the singleton lock, which the watchdog loop holds for the process's life and exits the process on
/// losing; in active mode the leader gate says so. The erase is idempotent, so a pass that overlaps a demoted leader's last one is safe.
pub async fn resume_interrupted(
    deps: &TurnDeps,
    writer: Arc<dyn SecretWriter>,
    stop: &(dyn Fn() -> bool + Sync),
) -> usize {
    let users = match kubeclaw_store::self_erase::unfinished(&deps.pool, RESUME_MAX_USERS).await {
        Ok(u) => u,
        Err(e) => {
            tracing::error!(error = %e, "self-erase resume: listing unfinished erases failed; retried at the next start");
            return 0;
        }
    };
    let edeps = EraseDeps {
        pool: deps.pool.clone(),
        turns: deps.turn_control.clone(),
        jobs: Some(deps.jobs.clone()),
        secret_writer: writer,
        busy_wait: crate::channel::delete::DEFAULT_BUSY_WAIT,
        request_conversation: None,
    };
    let mut done = 0;
    for user in users {
        if stop() {
            tracing::info!("self-erase resume: stopping (shutdown or no longer leader); the next start continues");
            break;
        }
        // Asked again right before the erase: an operator may have re-enabled the user since the listing (a re-enabled user keeps their data).
        match kubeclaw_store::self_erase::is_unfinished(&deps.pool, user).await {
            Ok(true) => {}
            Ok(false) => {
                tracing::warn!(principal = %user, "self-erase resume: the user is no longer disabled, already erased or has no marker; skipped");
                continue;
            }
            Err(e) => {
                tracing::error!(principal = %user, error = %e, "self-erase resume: re-checking the user failed; skipped until the next start");
                continue;
            }
        }
        tracing::warn!(principal = %user, "self-erase resume: finishing an erase interrupted before it completed");
        let run = tokio::time::timeout(
            RESUME_PER_USER,
            AssertUnwindSafe(erase_principal(
                &edeps,
                PrincipalId(user),
                EraseActor::SelfErase(PrincipalId(user)),
            ))
            .catch_unwind(),
        )
        .await;
        let failure = match run {
            Ok(Ok(Ok(r))) => {
                count("erased");
                done += 1;
                tracing::info!(principal = %user, conversations_erased = r.conversations_erased, "self-erase resumed and completed");
                continue;
            }
            Ok(Ok(Err(e))) => e.to_string(),
            Ok(Err(panic)) => format!("panic: {}", crate::panic_message(&*panic)),
            Err(_) => "timed out".to_string(),
        };
        count("failed");
        audit(&deps.pool, user, "deny", FAILED_REASON).await;
        tracing::error!(principal = %user, error = %failure, "self-erase resume failed; the account stays disabled and part-erased until an operator runs `user erase` or the next start retries");
    }
    done
}

/// Runs `resume` once when `gate` is the leader at the call, then once more at every promotion that leaves it leader, until `stop`
/// fires (HA-D7: a failover must finish the erases the old leader left half done). Single mode (`LeaderGate::always`) runs it once.
/// `promotions()` marks the current generation as seen when it subscribes, so leadership is read from `is_leader()` first.
pub async fn run_each_leadership<F, Fut>(gate: LeaderGate, stop: Shutdown, mut resume: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    // Subscribe before the check: a promotion between the two is then seen by `changed()` (a second, idempotent run) rather than lost.
    let mut promotions = gate.promotions();
    if gate.is_leader() {
        resume().await;
    }
    loop {
        tokio::select! {
            _ = stop.clone().wait() => return,
            changed = promotions.changed() => {
                if changed.is_err() {
                    return;
                }
                if gate.is_leader() {
                    resume().await;
                }
            }
        }
    }
}

/// The self-erase resume as a leader duty: [`resume_interrupted`] at start when leader and at each later promotion (see
/// [`run_each_leadership`]). `stop` ends it, also between users of a pass.
pub async fn run_on_leadership(
    deps: Arc<TurnDeps>,
    writer: Arc<dyn SecretWriter>,
    gate: LeaderGate,
    stop: Shutdown,
) {
    let stopping = stop.clone();
    let leader = gate.clone();
    run_each_leadership(gate, stop, move || {
        let deps = deps.clone();
        let writer = writer.clone();
        let stopping = stopping.clone();
        let gate = leader.clone();
        async move {
            resume_while_leader(&deps, writer, &gate, &stopping).await;
        }
    })
    .await;
}

/// One resume pass that also ends, between users, when `gate` stops being the leader: a demoted replica must not carry on erasing.
pub async fn resume_while_leader(
    deps: &TurnDeps,
    writer: Arc<dyn SecretWriter>,
    gate: &LeaderGate,
    stopping: &Shutdown,
) -> usize {
    resume_interrupted(deps, writer, &|| {
        stopping.is_triggered() || !gate.is_leader()
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_parser() {
        for ok in [
            "/forget-me",
            "  /FORGET-me \n",
            "/forget-me@my_Bot1",
            "\u{3000}/forget-me\t",
        ] {
            assert!(parse_request(ok), "{ok:?}");
        }
        for no in [
            "",
            "forget-me",
            "/forget-me now",
            "/forget-me@",
            "/forget-me@bot.x",
            "/forget-me@bot-x",
            "/forget-mex",
            "/forget-me@a b",
            "please /forget-me",
            "/forget",
            "/forget-me\n/forget-me",
        ] {
            assert!(!parse_request(no), "{no:?}");
        }
        assert!(parse_request(&format!("/forget-me@{}", "b".repeat(64))));
        assert!(!parse_request(&format!("/forget-me@{}", "b".repeat(65))));
    }

    #[test]
    fn confirmation_parser() {
        for ok in ["ERASE ME", "erase me", " Erase Me\n"] {
            assert!(is_confirmation(ok), "{ok:?}");
        }
        for no in [
            "",
            "erase",
            "erase  me",
            "erase me please",
            "ERASE ME!",
            "eraseme",
        ] {
            assert!(!is_confirmation(no), "{no:?}");
        }
    }
}
