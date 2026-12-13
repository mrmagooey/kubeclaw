//! The startup resume decision of one `running` turn row (docs/specs/2026-12-01-v2-turn-resume.md section 8).
//!
//! [`decide`] runs the checks of 8.2 in their exact order, reading the facts it needs through a [`FactSource`] only when the checks
//! before it passed (so a row refused early costs no query and writes no audit row). The production source is [`DbFacts`]; the unit table
//! uses a fake. The "covered turn" check of 10.1 (reply hooks in scope) needs the resumed body's own machinery and is evaluated THERE
//! (`resume.rs` and `body.rs`), not here.

use std::time::Duration;

use chrono::{DateTime, Utc};
use kubeclaw_policy::{AuthzRequest, Decision, ResourceRef, Verb};
use kubeclaw_store::conversation::{ConversationId, MessageState};
use kubeclaw_store::schedule::ScheduleId;
use kubeclaw_store::task::TaskId;
use kubeclaw_store::turn::{ResumePhase, ResumeRecord, TurnKind, TurnRow};
use kubeclaw_store::ChannelInstanceId;

use super::TurnDeps;

/// The knobs of the decision (`KUBECLAW_TURN_MAX_RESUMES`, `KUBECLAW_TURN_RESUME_MAX_AGE_SECS`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResumeCfg {
    /// `0` = resume is off: every row is `exhausted` and nothing is read.
    pub max_resumes: u32,
    pub max_age: Duration,
}

/// Why a row was not resumed, or `Resumed`: the `outcome` label of `kubeclaw_turn_resumes_total` (spec 15).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Resumed,
    TooOld,
    Exhausted,
    Refused,
    NotResumable,
    Advanced,
    /// A database error while deciding or taking over.
    Failed,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Outcome::Resumed => "resumed",
            Outcome::TooOld => "too_old",
            Outcome::Exhausted => "exhausted",
            Outcome::Refused => "refused",
            Outcome::NotResumable => "not_resumable",
            Outcome::Advanced => "advanced",
            Outcome::Failed => "failed",
        }
    }
}

/// What a scheduled turn's schedule row says (spec 8.3, 9.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScheduleFacts {
    pub cancelled: bool,
    pub failed: bool,
    /// `schedule.last_turn_id` still names this turn (a later fire makes the occurrence stale).
    pub last_turn_is_this: bool,
}

/// The reads the decision needs. Every method is a single read; an `Err` makes the row `failed` (it ends `interrupted`).
#[async_trait::async_trait]
pub trait FactSource: Send + Sync {
    /// The turn's conversation (`turn.conversation_id`, else by `(instance, ref)`); `None` = unknown.
    async fn conversation(&self) -> anyhow::Result<Option<ConversationId>>;
    /// A user cancel of this turn is recorded (`audit::turn_was_cancelled`).
    async fn cancelled(&self) -> anyhow::Result<bool>;
    async fn principal_active(&self) -> anyhow::Result<bool>;
    async fn channel_exists(&self) -> anyhow::Result<bool>;
    /// Inbound: the identity-link check of `owner_needs_relink` flags the sender.
    async fn relink_needed(&self, rec: &ResumeRecord) -> anyhow::Result<bool>;
    /// Inbound: `group_refused_now` for the recorded conversation kind.
    async fn group_refused(&self, rec: &ResumeRecord) -> anyhow::Result<bool>;
    /// Scheduled: the schedule row; `None` = it does not exist.
    async fn schedule(&self, rec: &ResumeRecord) -> anyhow::Result<Option<ScheduleFacts>>;
    /// Scheduled: the fresh `authorize(Invoke, "schedule:<id>")` of `prepare_fire`, without its quota or advance writes.
    async fn schedule_authorized(&self, rec: &ResumeRecord) -> anyhow::Result<bool>;
    /// Follow-ups: the delivery authorization of `task::delivery_resources` for the first task (`false` when the task is gone).
    async fn followup_authorized(&self, rec: &ResumeRecord) -> anyhow::Result<bool>;
    /// Follow-ups: every injected task (and the group) still `delivered`.
    async fn followups_delivered(&self, rec: &ResumeRecord) -> anyhow::Result<bool>;
    /// A `user` row with an id above `after_id` exists in the conversation.
    async fn advanced(&self, conv: ConversationId, after_id: i64) -> anyhow::Result<bool>;
    async fn input_state(&self, conv: ConversationId, id: i64) -> anyhow::Result<MessageState>;
    /// The rows after `after_id` form the sequence of spec 10.2.
    async fn tail_consistent(&self, conv: ConversationId, after_id: i64) -> anyhow::Result<bool>;
}

/// The structural part of check 2: the record must carry what its kind and phase need.
fn record_fits(kind: TurnKind, rec: &ResumeRecord) -> bool {
    match (kind, rec.phase) {
        // `pre_input` exists for a scheduled fire only.
        (TurnKind::Scheduled, ResumePhase::PreInput) => rec.schedule_id.is_some(),
        (_, ResumePhase::PreInput) => false,
        // A maintenance row holds a slot only; it has no input to continue (recovery ends it).
        (TurnKind::Maintenance, ResumePhase::Input) => false,
        // An inbound record always carries the conversation kind (`InboundTurnPayload::conversation_kind` is not optional and is copied in
        // the user-row transaction): a record without it is damaged, and the group gate must not read the missing kind as a direct chat.
        (TurnKind::Inbound, ResumePhase::Input) => {
            rec.input_last_id.is_some()
                && rec.user_message_id.is_some()
                && rec.conversation_kind.is_some()
        }
        (TurnKind::Scheduled, ResumePhase::Input) => {
            rec.schedule_id.is_some()
                && rec.input_last_id.is_some()
                && rec.user_message_id.is_some()
        }
        (TurnKind::TaskResult | TurnKind::TaskGroupResult, ResumePhase::Input) => {
            rec.input_last_id.is_some()
                && !rec.task_ids.is_empty()
                && (kind == TurnKind::TaskResult || rec.group_id.is_some())
        }
    }
}

/// The decision procedure of spec 8.2 for a startup-pass `running` row. `Ok(record)` = take it over and resume.
pub async fn decide(
    row: &TurnRow,
    cfg: &ResumeCfg,
    now: DateTime<Utc>,
    src: &dyn FactSource,
) -> Result<ResumeRecord, Outcome> {
    // 1. Resume off: today's behaviour, nothing is read.
    if cfg.max_resumes == 0 {
        return Err(Outcome::Exhausted);
    }
    // 2. No usable record.
    let Some(rec) = row.resume_record() else {
        return Err(Outcome::NotResumable);
    };
    if !record_fits(row.kind, &rec) {
        return Err(Outcome::NotResumable);
    }
    // 3. Too old (measured from the lease: the last renewal after a crash, the shutdown time after a graceful exit).
    let too_old =
        chrono::Duration::from_std(cfg.max_age).is_ok_and(|max| now - row.lease_until > max);
    if too_old {
        return Err(Outcome::TooOld);
    }
    // 4. No resume left.
    if i64::from(row.resume_count) >= i64::from(cfg.max_resumes) {
        return Err(Outcome::Exhausted);
    }
    match check_facts(row, &rec, src).await {
        Ok(()) => Ok(rec),
        Err(Fail::Outcome(o)) => Err(o),
        Err(Fail::Read(e)) => {
            tracing::error!(error = %e, turn_id = %row.id, "turn resume: reading the facts of a row failed; ending it interrupted");
            Err(Outcome::Failed)
        }
    }
}

enum Fail {
    Outcome(Outcome),
    Read(anyhow::Error),
}

impl From<anyhow::Error> for Fail {
    fn from(e: anyhow::Error) -> Self {
        Fail::Read(e)
    }
}

fn refuse(o: Outcome) -> Fail {
    Fail::Outcome(o)
}

/// Checks 5 to 9 of spec 8.2.
async fn check_facts(row: &TurnRow, rec: &ResumeRecord, src: &dyn FactSource) -> Result<(), Fail> {
    // 5. Unknown conversation.
    let Some(conv) = src.conversation().await? else {
        return Err(refuse(Outcome::Refused));
    };
    // 6. A recorded user cancel.
    if src.cancelled().await? {
        return Err(refuse(Outcome::Refused));
    }
    // 7. The per-kind gates (section 9).
    if !src.principal_active().await? || !src.channel_exists().await? {
        return Err(refuse(Outcome::Refused));
    }
    let schedule = match row.kind {
        TurnKind::Inbound => {
            if src.relink_needed(rec).await? || src.group_refused(rec).await? {
                return Err(refuse(Outcome::Refused));
            }
            None
        }
        TurnKind::Scheduled => {
            let Some(s) = src.schedule(rec).await? else {
                return Err(refuse(Outcome::Refused));
            };
            if s.cancelled || s.failed || !src.schedule_authorized(rec).await? {
                return Err(refuse(Outcome::Refused));
            }
            Some(s)
        }
        TurnKind::TaskResult | TurnKind::TaskGroupResult => {
            if !src.followup_authorized(rec).await? {
                return Err(refuse(Outcome::Refused));
            }
            None
        }
        // A maintenance row is never resumed.
        TurnKind::Maintenance => return Err(refuse(Outcome::Refused)),
    };
    // 8. The safety nets (8.3).
    if let Some(input_last_id) = rec.input_last_id {
        if src.advanced(conv, input_last_id).await? {
            return Err(refuse(Outcome::Advanced));
        }
    }
    if let Some(s) = schedule {
        if !s.last_turn_is_this {
            return Err(refuse(Outcome::Refused));
        }
    }
    if matches!(row.kind, TurnKind::TaskResult | TurnKind::TaskGroupResult)
        && !src.followups_delivered(rec).await?
    {
        return Err(refuse(Outcome::Refused));
    }
    // 9. The input row and the rows after it (phase `input` only; `pre_input` committed nothing).
    if rec.phase == ResumePhase::Input {
        let Some(input_last_id) = rec.input_last_id else {
            return Err(refuse(Outcome::NotResumable));
        };
        // The input row: the user row, or the last injected row of a follow-up.
        let input_row = rec.user_message_id.unwrap_or(input_last_id);
        if src.input_state(conv, input_row).await? != MessageState::Present {
            return Err(refuse(Outcome::NotResumable));
        }
        if !src.tail_consistent(conv, input_last_id).await? {
            return Err(refuse(Outcome::NotResumable));
        }
    }
    Ok(())
}

/// The production [`FactSource`]: single-statement reads over the pool (and the policy engine for the two authorizations).
pub struct DbFacts<'a> {
    pub deps: &'a TurnDeps,
    pub row: &'a TurnRow,
}

impl DbFacts<'_> {
    fn pool(&self) -> &sqlx::PgPool {
        &self.deps.pool
    }

    async fn authorized(&self, resources: Vec<String>) -> anyhow::Result<bool> {
        for resource in resources {
            let decision = self
                .deps
                .policy
                .authorize(&AuthzRequest {
                    principal: kubeclaw_store::PrincipalId(self.row.principal_id),
                    verb: Verb::Invoke,
                    resource: ResourceRef(resource),
                    channel: Some(ChannelInstanceId(self.row.channel_instance_id.clone())),
                    via: None,
                    rationale: None,
                    agent_run: None,
                })
                .await?;
            if matches!(decision, Decision::Deny { .. }) {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

#[async_trait::async_trait]
impl FactSource for DbFacts<'_> {
    async fn conversation(&self) -> anyhow::Result<Option<ConversationId>> {
        if let Some(c) = self.row.conversation_id {
            return Ok(Some(ConversationId(c)));
        }
        kubeclaw_store::conversation::load_conversation(
            self.pool(),
            &self.row.channel_instance_id,
            &self.row.conversation_ref,
        )
        .await
    }

    async fn cancelled(&self) -> anyhow::Result<bool> {
        kubeclaw_store::audit::turn_was_cancelled(self.pool(), &self.row.id.to_string()).await
    }

    async fn principal_active(&self) -> anyhow::Result<bool> {
        Ok(
            kubeclaw_store::rbac::user_is_active(self.pool(), self.row.principal_id).await?
                == Some(true),
        )
    }

    async fn channel_exists(&self) -> anyhow::Result<bool> {
        Ok(kubeclaw_store::registry::channel_instance_exists(
            self.pool(),
            &self.row.channel_instance_id,
        )
        .await?)
    }

    async fn relink_needed(&self, rec: &ResumeRecord) -> anyhow::Result<bool> {
        Ok(crate::channel::resume_owner_needs_relink(
            self.pool(),
            &self.row.channel_instance_id,
            rec.weak_sender.as_deref(),
        )
        .await)
    }

    async fn group_refused(&self, rec: &ResumeRecord) -> anyhow::Result<bool> {
        Ok(crate::channel::resume_group_refused(
            self.pool(),
            &self.row.channel_instance_id,
            // `record_fits` already refused an inbound record without a kind; a missing one here fails closed (refused).
            match rec.conversation_kind {
                Some(kind) => kind,
                None => return Ok(true),
            },
        )
        .await)
    }

    async fn schedule(&self, rec: &ResumeRecord) -> anyhow::Result<Option<ScheduleFacts>> {
        let Some(id) = rec.schedule_id else {
            return Ok(None);
        };
        let view = kubeclaw_store::schedule::resume_view(self.pool(), ScheduleId(id)).await?;
        Ok(view.map(|v| ScheduleFacts {
            cancelled: v.cancelled_at.is_some(),
            failed: v.failed_reason.is_some(),
            last_turn_is_this: v.last_turn_id.as_deref() == Some(self.row.id.to_string().as_str()),
        }))
    }

    async fn schedule_authorized(&self, rec: &ResumeRecord) -> anyhow::Result<bool> {
        let Some(id) = rec.schedule_id else {
            return Ok(false);
        };
        self.authorized(vec![format!("schedule:{id}")]).await
    }

    async fn followup_authorized(&self, rec: &ResumeRecord) -> anyhow::Result<bool> {
        let Some(first) = rec.task_ids.first() else {
            return Ok(false);
        };
        let Some(task) = kubeclaw_store::task::get_task(self.pool(), TaskId(*first)).await? else {
            return Ok(false);
        };
        self.authorized(crate::task::delivery_resources(&task))
            .await
    }

    async fn followups_delivered(&self, rec: &ResumeRecord) -> anyhow::Result<bool> {
        if !kubeclaw_store::task::all_delivered(self.pool(), &rec.task_ids).await? {
            return Ok(false);
        }
        match rec.group_id {
            Some(g) => kubeclaw_store::task_group::is_delivered(self.pool(), g).await,
            None => Ok(true),
        }
    }

    async fn advanced(&self, conv: ConversationId, after_id: i64) -> anyhow::Result<bool> {
        kubeclaw_store::conversation::has_user_row_after(self.pool(), conv, after_id).await
    }

    async fn input_state(&self, conv: ConversationId, id: i64) -> anyhow::Result<MessageState> {
        kubeclaw_store::conversation::message_state(self.pool(), conv, id).await
    }

    async fn tail_consistent(&self, conv: ConversationId, after_id: i64) -> anyhow::Result<bool> {
        let rows =
            kubeclaw_store::conversation::messages_after(self.pool(), conv, after_id).await?;
        Ok(super::resume::classify_tail(&rows).is_some())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use uuid::Uuid;

    /// Every fact "healthy" by default; a test flips one. `reads` records which facts were read, in order.
    struct Fake {
        conv: bool,
        cancelled: bool,
        principal_active: bool,
        channel_exists: bool,
        relink: bool,
        group: bool,
        schedule: Option<ScheduleFacts>,
        schedule_authorized: bool,
        followup_authorized: bool,
        delivered: bool,
        advanced: bool,
        input: MessageState,
        tail: bool,
        fail_on: Option<&'static str>,
        reads: Mutex<Vec<&'static str>>,
    }

    impl Fake {
        fn ok() -> Self {
            Self {
                conv: true,
                cancelled: false,
                principal_active: true,
                channel_exists: true,
                relink: false,
                group: false,
                schedule: Some(ScheduleFacts {
                    cancelled: false,
                    failed: false,
                    last_turn_is_this: true,
                }),
                schedule_authorized: true,
                followup_authorized: true,
                delivered: true,
                advanced: false,
                input: MessageState::Present,
                tail: true,
                fail_on: None,
                reads: Mutex::new(Vec::new()),
            }
        }
        fn read(&self, what: &'static str) -> anyhow::Result<()> {
            self.reads.lock().unwrap().push(what);
            if self.fail_on == Some(what) {
                anyhow::bail!("injected read error: {what}");
            }
            Ok(())
        }
    }

    #[async_trait::async_trait]
    impl FactSource for Fake {
        async fn conversation(&self) -> anyhow::Result<Option<ConversationId>> {
            self.read("conversation")?;
            Ok(self.conv.then(|| ConversationId(Uuid::nil())))
        }
        async fn cancelled(&self) -> anyhow::Result<bool> {
            self.read("cancelled")?;
            Ok(self.cancelled)
        }
        async fn principal_active(&self) -> anyhow::Result<bool> {
            self.read("principal_active")?;
            Ok(self.principal_active)
        }
        async fn channel_exists(&self) -> anyhow::Result<bool> {
            self.read("channel_exists")?;
            Ok(self.channel_exists)
        }
        async fn relink_needed(&self, _: &ResumeRecord) -> anyhow::Result<bool> {
            self.read("relink")?;
            Ok(self.relink)
        }
        async fn group_refused(&self, _: &ResumeRecord) -> anyhow::Result<bool> {
            self.read("group")?;
            Ok(self.group)
        }
        async fn schedule(&self, _: &ResumeRecord) -> anyhow::Result<Option<ScheduleFacts>> {
            self.read("schedule")?;
            Ok(self.schedule)
        }
        async fn schedule_authorized(&self, _: &ResumeRecord) -> anyhow::Result<bool> {
            self.read("schedule_authorized")?;
            Ok(self.schedule_authorized)
        }
        async fn followup_authorized(&self, _: &ResumeRecord) -> anyhow::Result<bool> {
            self.read("followup_authorized")?;
            Ok(self.followup_authorized)
        }
        async fn followups_delivered(&self, _: &ResumeRecord) -> anyhow::Result<bool> {
            self.read("delivered")?;
            Ok(self.delivered)
        }
        async fn advanced(&self, _: ConversationId, _: i64) -> anyhow::Result<bool> {
            self.read("advanced")?;
            Ok(self.advanced)
        }
        async fn input_state(&self, _: ConversationId, _: i64) -> anyhow::Result<MessageState> {
            self.read("input_state")?;
            Ok(self.input)
        }
        async fn tail_consistent(&self, _: ConversationId, _: i64) -> anyhow::Result<bool> {
            self.read("tail")?;
            Ok(self.tail)
        }
    }

    fn cfg() -> ResumeCfg {
        ResumeCfg {
            max_resumes: 3,
            max_age: Duration::from_secs(3600),
        }
    }

    fn input_record(kind: TurnKind) -> ResumeRecord {
        let mut r = ResumeRecord::pre_input(Uuid::nil());
        r.phase = ResumePhase::Input;
        r.input_last_id = Some(10);
        match kind {
            TurnKind::Inbound => {
                r.schedule_id = None;
                r.user_message_id = Some(10);
                r.conversation_kind = Some(0);
            }
            TurnKind::Scheduled => r.user_message_id = Some(10),
            TurnKind::TaskResult => {
                r.schedule_id = None;
                r.task_ids = vec![Uuid::new_v4()];
            }
            TurnKind::TaskGroupResult => {
                r.schedule_id = None;
                r.task_ids = vec![Uuid::new_v4(), Uuid::new_v4()];
                r.group_id = Some(Uuid::new_v4());
            }
            TurnKind::Maintenance => {}
        }
        r
    }

    fn row(kind: TurnKind, rec: Option<&ResumeRecord>) -> TurnRow {
        TurnRow {
            id: Uuid::new_v4(),
            kind,
            channel_instance_id: "chan".into(),
            conversation_ref: "room".into(),
            principal_id: Uuid::new_v4(),
            conversation_id: None,
            source_ref: None,
            payload: None,
            state: kubeclaw_store::turn::TurnState::Running,
            end_reason: None,
            end_routed_at: None,
            owner_instance: Uuid::new_v4(),
            lease_until: Utc::now(),
            created_at: Utc::now(),
            started_at: None,
            ended_at: None,
            resume: rec.map(ResumeRecord::to_value),
            resume_count: 0,
            execution: 0,
            cancel_requested_at: None,
            cancel_requested_by: None,
            queue_seq: 0,
            admitted_by: None,
            owner_subject: None,
        }
    }

    async fn run(
        kind: TurnKind,
        rec: Option<&ResumeRecord>,
        fake: &Fake,
    ) -> Result<ResumeRecord, Outcome> {
        decide(&row(kind, rec), &cfg(), Utc::now(), fake).await
    }

    #[tokio::test]
    async fn a_healthy_row_of_every_kind_and_phase_resumes() {
        for kind in [
            TurnKind::Inbound,
            TurnKind::Scheduled,
            TurnKind::TaskResult,
            TurnKind::TaskGroupResult,
        ] {
            let rec = input_record(kind);
            assert!(run(kind, Some(&rec), &Fake::ok()).await.is_ok(), "{kind:?}");
        }
        // Scheduled `pre_input`: no input rows are read.
        let pre = ResumeRecord::pre_input(Uuid::nil());
        let fake = Fake::ok();
        assert!(run(TurnKind::Scheduled, Some(&pre), &fake).await.is_ok());
        let reads = fake.reads.lock().unwrap().clone();
        assert!(
            !reads.contains(&"input_state")
                && !reads.contains(&"tail")
                && !reads.contains(&"advanced"),
            "{reads:?}"
        );
    }

    #[tokio::test]
    async fn resume_off_reads_nothing_and_is_exhausted() {
        let rec = input_record(TurnKind::Inbound);
        let fake = Fake::ok();
        let r = decide(
            &row(TurnKind::Inbound, Some(&rec)),
            &ResumeCfg {
                max_resumes: 0,
                ..cfg()
            },
            Utc::now(),
            &fake,
        )
        .await;
        assert_eq!(r.unwrap_err(), Outcome::Exhausted);
        assert!(fake.reads.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn no_record_a_foreign_version_or_a_misfit_is_not_resumable() {
        let fake = Fake::ok();
        assert_eq!(
            run(TurnKind::Inbound, None, &fake).await.unwrap_err(),
            Outcome::NotResumable
        );
        let mut unknown = row(TurnKind::Inbound, Some(&input_record(TurnKind::Inbound)));
        unknown.resume.as_mut().unwrap()["v"] = serde_json::json!(2);
        assert_eq!(
            decide(&unknown, &cfg(), Utc::now(), &fake)
                .await
                .unwrap_err(),
            Outcome::NotResumable
        );
        let mut garbage = row(TurnKind::Inbound, None);
        garbage.resume = Some(serde_json::json!("nonsense"));
        assert_eq!(
            decide(&garbage, &cfg(), Utc::now(), &fake)
                .await
                .unwrap_err(),
            Outcome::NotResumable
        );
        // `pre_input` only exists for a scheduled fire; an input record needs its ids.
        let pre = ResumeRecord::pre_input(Uuid::nil());
        for kind in [
            TurnKind::Inbound,
            TurnKind::TaskResult,
            TurnKind::TaskGroupResult,
        ] {
            assert_eq!(
                run(kind, Some(&pre), &fake).await.unwrap_err(),
                Outcome::NotResumable,
                "{kind:?}"
            );
        }
        let mut no_user = input_record(TurnKind::Inbound);
        no_user.user_message_id = None;
        assert_eq!(
            run(TurnKind::Inbound, Some(&no_user), &fake)
                .await
                .unwrap_err(),
            Outcome::NotResumable
        );
        let mut no_group = input_record(TurnKind::TaskGroupResult);
        no_group.group_id = None;
        assert_eq!(
            run(TurnKind::TaskGroupResult, Some(&no_group), &fake)
                .await
                .unwrap_err(),
            Outcome::NotResumable
        );
        assert!(
            fake.reads.lock().unwrap().is_empty(),
            "structural checks read nothing"
        );
    }

    #[tokio::test]
    async fn an_inbound_record_without_a_conversation_kind_is_not_resumable() {
        let mut rec = input_record(TurnKind::Inbound);
        rec.conversation_kind = None;
        let r = row(TurnKind::Inbound, Some(&rec));
        assert_eq!(
            decide(&r, &cfg(), Utc::now(), &Fake::ok())
                .await
                .unwrap_err(),
            Outcome::NotResumable
        );
    }

    #[tokio::test]
    async fn age_is_measured_from_the_lease_and_exhaustion_from_the_count() {
        let rec = input_record(TurnKind::Inbound);
        let fake = Fake::ok();
        let now = Utc::now();
        let mut old = row(TurnKind::Inbound, Some(&rec));
        old.lease_until = now - chrono::Duration::seconds(3601);
        assert_eq!(
            decide(&old, &cfg(), now, &fake).await.unwrap_err(),
            Outcome::TooOld
        );
        old.lease_until = now - chrono::Duration::seconds(3599);
        assert!(decide(&old, &cfg(), now, &fake).await.is_ok());
        // A lease still in the future (a live-looking owner) is not old.
        old.lease_until = now + chrono::Duration::seconds(50);
        assert!(decide(&old, &cfg(), now, &fake).await.is_ok());
        let mut spent = row(TurnKind::Inbound, Some(&rec));
        spent.resume_count = 3;
        assert_eq!(
            decide(&spent, &cfg(), now, &fake).await.unwrap_err(),
            Outcome::Exhausted
        );
        spent.resume_count = 2;
        assert!(decide(&spent, &cfg(), now, &fake).await.is_ok());
        // The age check precedes the count check.
        let mut both = row(TurnKind::Inbound, Some(&rec));
        both.resume_count = 3;
        both.lease_until = now - chrono::Duration::seconds(7200);
        assert_eq!(
            decide(&both, &cfg(), now, &fake).await.unwrap_err(),
            Outcome::TooOld
        );
    }

    #[tokio::test]
    async fn every_gate_refuses_in_its_kind_and_in_order() {
        macro_rules! refused {
            ($kind:expr, $mutate:expr) => {{
                let rec = input_record($kind);
                let mut fake = Fake::ok();
                #[allow(clippy::redundant_closure_call)]
                ($mutate)(&mut fake);
                assert_eq!(
                    run($kind, Some(&rec), &fake).await.unwrap_err(),
                    Outcome::Refused
                );
            }};
        }
        // Common gates, all kinds.
        for kind in [
            TurnKind::Inbound,
            TurnKind::Scheduled,
            TurnKind::TaskResult,
            TurnKind::TaskGroupResult,
        ] {
            refused!(kind, |f: &mut Fake| f.conv = false);
            refused!(kind, |f: &mut Fake| f.cancelled = true);
            refused!(kind, |f: &mut Fake| f.principal_active = false);
            refused!(kind, |f: &mut Fake| f.channel_exists = false);
        }
        refused!(TurnKind::Inbound, |f: &mut Fake| f.relink = true);
        refused!(TurnKind::Inbound, |f: &mut Fake| f.group = true);
        refused!(TurnKind::Scheduled, |f: &mut Fake| f.schedule = None);
        refused!(TurnKind::Scheduled, |f: &mut Fake| f
            .schedule
            .as_mut()
            .unwrap()
            .cancelled = true);
        refused!(TurnKind::Scheduled, |f: &mut Fake| f
            .schedule
            .as_mut()
            .unwrap()
            .failed = true);
        refused!(TurnKind::Scheduled, |f: &mut Fake| f.schedule_authorized =
            false);
        refused!(TurnKind::Scheduled, |f: &mut Fake| f
            .schedule
            .as_mut()
            .unwrap()
            .last_turn_is_this =
            false);
        for kind in [TurnKind::TaskResult, TurnKind::TaskGroupResult] {
            refused!(kind, |f: &mut Fake| f.followup_authorized = false);
            refused!(kind, |f: &mut Fake| f.delivered = false);
        }
        // Kind-specific gates are not asked of other kinds.
        let rec = input_record(TurnKind::TaskResult);
        let mut fake = Fake::ok();
        fake.relink = true;
        fake.group = true;
        fake.schedule = None;
        assert!(run(TurnKind::TaskResult, Some(&rec), &fake).await.is_ok());
        // Order: an unknown conversation wins over a cancel; a cancel over a gate; a gate over the advanced net.
        let rec = input_record(TurnKind::Inbound);
        let mut fake = Fake::ok();
        fake.conv = false;
        fake.cancelled = true;
        assert_eq!(
            run(TurnKind::Inbound, Some(&rec), &fake).await.unwrap_err(),
            Outcome::Refused
        );
        assert_eq!(fake.reads.lock().unwrap().as_slice(), ["conversation"]);
        let mut fake = Fake::ok();
        fake.relink = true;
        fake.advanced = true;
        assert_eq!(
            run(TurnKind::Inbound, Some(&rec), &fake).await.unwrap_err(),
            Outcome::Refused
        );
    }

    #[tokio::test]
    async fn the_conversation_moving_on_is_advanced_in_every_input_phase_kind() {
        for kind in [
            TurnKind::Inbound,
            TurnKind::Scheduled,
            TurnKind::TaskResult,
            TurnKind::TaskGroupResult,
        ] {
            let rec = input_record(kind);
            let mut fake = Fake::ok();
            fake.advanced = true;
            assert_eq!(
                run(kind, Some(&rec), &fake).await.unwrap_err(),
                Outcome::Advanced,
                "{kind:?}"
            );
        }
        // A scheduled `pre_input` row has no input to compare against.
        let pre = ResumeRecord::pre_input(Uuid::nil());
        let mut fake = Fake::ok();
        fake.advanced = true;
        assert!(run(TurnKind::Scheduled, Some(&pre), &fake).await.is_ok());
        // ...but its `last_turn_id` net still applies.
        fake.schedule.as_mut().unwrap().last_turn_is_this = false;
        assert_eq!(
            run(TurnKind::Scheduled, Some(&pre), &fake)
                .await
                .unwrap_err(),
            Outcome::Refused
        );
    }

    #[tokio::test]
    async fn an_absent_or_retracted_input_or_an_inconsistent_tail_is_not_resumable() {
        for kind in [
            TurnKind::Inbound,
            TurnKind::Scheduled,
            TurnKind::TaskResult,
            TurnKind::TaskGroupResult,
        ] {
            let rec = input_record(kind);
            for state in [MessageState::Absent, MessageState::Retracted] {
                let mut fake = Fake::ok();
                fake.input = state;
                assert_eq!(
                    run(kind, Some(&rec), &fake).await.unwrap_err(),
                    Outcome::NotResumable,
                    "{kind:?} {state:?}"
                );
            }
            let mut fake = Fake::ok();
            fake.tail = false;
            assert_eq!(
                run(kind, Some(&rec), &fake).await.unwrap_err(),
                Outcome::NotResumable,
                "{kind:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_read_error_is_failed_and_stops_the_reads() {
        let rec = input_record(TurnKind::Inbound);
        let mut fake = Fake::ok();
        fake.fail_on = Some("cancelled");
        assert_eq!(
            run(TurnKind::Inbound, Some(&rec), &fake).await.unwrap_err(),
            Outcome::Failed
        );
        assert_eq!(
            fake.reads.lock().unwrap().as_slice(),
            ["conversation", "cancelled"]
        );
    }

    #[test]
    fn outcome_labels_match_the_metric() {
        for o in [
            Outcome::Resumed,
            Outcome::TooOld,
            Outcome::Exhausted,
            Outcome::Refused,
            Outcome::NotResumable,
            Outcome::Advanced,
            Outcome::Failed,
        ] {
            assert!(
                super::super::metrics::RESUME_OUTCOMES.contains(&o.as_str()),
                "{o:?}"
            );
        }
    }
}
