//! The approval event table as a stream source (docs/specs/2026-12-11-v2-coordinator-ha.md HA-D13): events are read in id order from
//! `approval_event`, rendered from the CURRENT row with the event's state overlaid, and the source waits on `kc_approval` or its poll.
//! Ids are table ids and id order equals commit order, so a resume at any id on any replica has no gap and no duplicate.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use kubeclaw_store::approval_event::{self, EventKind, EventRow};
use kubeclaw_store::approval_request;
use sqlx::PgPool;
use uuid::Uuid;

use axum::http::HeaderMap;

use super::sse::{self, LastNumeric, Recv, ReplayErr, Sequenced, Source, Start};
use crate::signal_bus::{ApprovalTopic, SignalBus, Subscription, Wake};
use crate::supervise::{FailureEpisode, Transition};
use crate::turn::approval::{ApprovalEvent, ApprovalState, ApprovalView, Resolution};

/// Events read per query.
const BATCH: i64 = 100;

/// Whose events a source yields (filtered in SQL).
#[derive(Debug, Clone)]
pub enum Principals {
    One(Uuid),
    Many(Vec<Uuid>),
    Any,
}

impl Principals {
    fn filter(&self) -> Option<Vec<Uuid>> {
        match self {
            Principals::One(p) => Some(vec![*p]),
            Principals::Many(ps) => Some(ps.clone()),
            Principals::Any => None,
        }
    }
}

/// One yielded event: the table id as `seq`.
pub type TableItem = Arc<Sequenced<ApprovalEvent>>;

/// The principals a source loads rows for, shared with the stream that owns it (which updates it as its candidates change).
pub type Wanted = Arc<std::sync::Mutex<std::collections::HashSet<Uuid>>>;

pub struct TableSource {
    wanted: Option<Wanted>,
    pool: PgPool,
    sub: Subscription<ApprovalTopic>,
    poll: Duration,
    after: i64,
    principals: Principals,
    batch: VecDeque<TableItem>,
    /// One warn when reads start failing and one info when they recover, not one warn per poll while the database is down.
    episode: FailureEpisode,
}

impl TableSource {
    /// A source of the events after `after`. The subscription is created here, so open the source BEFORE the head read of a new stream.
    pub fn open(
        pool: PgPool,
        bus: &SignalBus,
        poll: Duration,
        after: i64,
        principals: Principals,
    ) -> Self {
        TableSource {
            wanted: None,
            pool,
            sub: bus.subscribe::<ApprovalTopic>(),
            poll,
            after,
            principals,
            batch: VecDeque::new(),
            episode: FailureEpisode::default(),
        }
    }

    /// Loads rows only for events of the principals in `wanted` (the others are passed over unread).
    pub fn wanting(mut self, wanted: Wanted) -> Self {
        self.wanted = Some(wanted);
        self
    }

    /// The next event, waiting on a signal or the poll while there is none. Every wake just reads again.
    pub async fn next(&mut self) -> TableItem {
        loop {
            if let Some(item) = self.batch.pop_front() {
                return item;
            }
            let filled = self.fill().await;
            match self.episode.observe(filled.is_err()) {
                Transition::Failed => tracing::warn!(
                    error = ?filled.as_ref().err(),
                    "reading the approval event table failed; retrying at the next wake"
                ),
                Transition::Recovered => {
                    tracing::info!("reading the approval event table recovered")
                }
                Transition::Unchanged => {}
            }
            if matches!(filled, Ok(true)) {
                continue;
            }
            self.sub.wait(self.poll).await;
        }
    }

    /// Reads the next batch into the buffer; `false` when there was nothing new.
    async fn fill(&mut self) -> anyhow::Result<bool> {
        let filter = self.principals.filter();
        let all =
            approval_event::read_after(&self.pool, self.after, filter.as_deref(), BATCH).await?;
        let events = &all;
        let Some(last) = all.last() else {
            return Ok(false);
        };
        let events: Vec<&EventRow> = events
            .iter()
            .filter(|e| self.is_wanted(e.principal))
            .collect();
        let ids: Vec<Uuid> = events.iter().map(|e| e.approval_id).collect();
        let rows = if ids.is_empty() {
            Vec::new()
        } else {
            approval_request::get_many(&self.pool, &ids).await?
        };
        for ev in events {
            // A row that is gone (erased, pruned) is skipped; `after` still moves past it.
            if let Some(row) = rows.iter().find(|r| r.id == ev.approval_id) {
                self.batch.push_back(render(ev, ApprovalView::from(row)));
            }
        }
        self.after = last.id;
        Ok(true)
    }
}

impl TableSource {
    fn is_wanted(&self, principal: Uuid) -> bool {
        self.wanted.as_ref().is_none_or(|w| {
            w.lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains(&principal)
        })
    }
}

/// The event's transition laid over the current row's view.
fn render(ev: &EventRow, mut view: ApprovalView) -> TableItem {
    view.state = ApprovalState::parse(&ev.state).unwrap_or(ApprovalState::Cancelled);
    view.resolution = ev.resolution.as_deref().and_then(Resolution::parse);
    view.decided_at = ev.decided_at;
    if view.state == ApprovalState::Pending {
        view.decided_by = None;
    }
    let item = match ev.kind {
        EventKind::Created => ApprovalEvent::Created(view),
        EventKind::Resolved => ApprovalEvent::Resolved(view),
    };
    Arc::new(Sequenced {
        seq: ev.id as u64,
        item,
    })
}

#[async_trait]
impl Source for TableSource {
    type Item = TableItem;

    async fn recv(&mut self) -> Recv<TableItem> {
        Recv::Item(self.next().await)
    }
}

/// How long the pruner keeps resolved approvals and their events: the replay depth of the streams.
fn retention() -> Duration {
    Duration::from_secs(crate::turn::approval_row::APPROVAL_RETENTION_DAYS * 86400)
}

/// The newest id and the held range (events within retention). The head is read FIRST (it takes the event lock), so a caller that reads
/// its row snapshot after this sees every event up to the head, and every later event has a higher id.
pub async fn head_and_bounds(pool: &PgPool) -> anyhow::Result<(i64, Option<(i64, i64)>)> {
    let head = approval_event::head(pool).await?;
    Ok((head, approval_event::bounds(pool, retention()).await?))
}

/// Whether the events after `after` can be replayed: the id must not be ahead of the head, and the first event needed (`after + 1`) must
/// not be older than the oldest event held within retention. Interior gaps in the held ids are tolerated (ids are never reused, and a
/// pruned id is one nobody can still need once the id is below the low bound), so only `after + 1 < oldest` is too old.
pub fn check_replay(after: i64, head: i64, bounds: Option<(i64, i64)>) -> Result<(), ReplayErr> {
    if after > head {
        return Err(ReplayErr::Future);
    }
    if after == head {
        return Ok(());
    }
    match bounds {
        Some((lo, _)) if after + 1 >= lo => Ok(()),
        _ => Err(ReplayErr::TooOld),
    }
}

/// How an approval stream starts from `Last-Event-ID`. Reads the head and the bounds (head first) only when the header carries a table id;
/// a fresh stream reads its own head before its snapshot.
pub async fn start(pool: &PgPool, headers: &HeaderMap) -> anyhow::Result<Start<()>> {
    let held = match sse::last_numeric_id(headers) {
        LastNumeric::At(_) => Some(head_and_bounds(pool).await?),
        _ => None,
    };
    Ok(sse::decide_numeric(headers, |after| {
        let (head, bounds) = held.unwrap_or((0, None));
        check_replay(after, head, bounds)
    }))
}

/// A run stream's wake source: any approval signal, or a resync, yields `()`; the poll of the stream itself is the driver's own timer.
pub struct ApprovalWake {
    sub: Subscription<ApprovalTopic>,
    poll: Duration,
}

impl ApprovalWake {
    pub fn open(bus: &SignalBus, poll: Duration) -> Self {
        ApprovalWake {
            sub: bus.subscribe::<ApprovalTopic>(),
            poll,
        }
    }
}

#[async_trait]
impl Source for ApprovalWake {
    type Item = ();

    async fn recv(&mut self) -> Recv<()> {
        loop {
            if !matches!(self.sub.wait(self.poll).await, Wake::Poll) {
                return Recv::Item(());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_bounds_are_checked_against_the_head_and_the_oldest_held() {
        assert_eq!(check_replay(0, 0, None), Ok(()));
        assert_eq!(
            check_replay(5, 5, None),
            Ok(()),
            "the head misses nothing, even with the table pruned empty"
        );
        assert_eq!(check_replay(3, 5, None), Err(ReplayErr::TooOld));
        assert_eq!(check_replay(6, 5, None), Err(ReplayErr::Future));
        assert_eq!(check_replay(2, 9, Some((3, 9))), Ok(()));
        assert_eq!(check_replay(1, 9, Some((3, 9))), Err(ReplayErr::TooOld));
        assert_eq!(check_replay(0, 9, Some((1, 9))), Ok(()));
        assert_eq!(check_replay(10, 9, Some((3, 9))), Err(ReplayErr::Future));
        assert_eq!(check_replay(2, 9, Some((4, 9))), Err(ReplayErr::TooOld));
        assert_eq!(
            check_replay(3, 9, Some((4, 9))),
            Ok(()),
            "after + 1 is the oldest held"
        );
    }

    #[test]
    fn interior_gaps_in_the_held_ids_are_tolerated() {
        // Ids 4..9 are held but 6 and 7 are not (never used or pruned with a resolved row): a resume at 5 or 6 still replays.
        assert_eq!(check_replay(5, 9, Some((4, 9))), Ok(()));
        assert_eq!(check_replay(6, 9, Some((4, 9))), Ok(()));
        assert_eq!(check_replay(4, 9, Some((4, 9))), Ok(()));
    }

    #[test]
    fn principals_filter_shapes() {
        let p = Uuid::new_v4();
        assert_eq!(Principals::One(p).filter(), Some(vec![p]));
        assert_eq!(Principals::Many(vec![p, p]).filter(), Some(vec![p, p]));
        assert_eq!(Principals::Any.filter(), None);
    }
}
