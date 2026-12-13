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

use super::sse::{Recv, ReplayErr, Sequenced, Source};
use crate::signal_bus::{ApprovalTopic, SignalBus, Subscription};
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

pub struct TableSource {
    pool: PgPool,
    sub: Subscription<ApprovalTopic>,
    poll: Duration,
    after: i64,
    principals: Principals,
    batch: VecDeque<TableItem>,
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
            pool,
            sub: bus.subscribe::<ApprovalTopic>(),
            poll,
            after,
            principals,
            batch: VecDeque::new(),
        }
    }

    /// The next event, waiting on a signal or the poll while there is none. Every wake just reads again.
    pub async fn next(&mut self) -> TableItem {
        loop {
            if let Some(item) = self.batch.pop_front() {
                return item;
            }
            match self.fill().await {
                Ok(true) => continue,
                Ok(false) => {}
                Err(error) => tracing::warn!(
                    ?error,
                    "reading the approval event table failed; retrying at the next wake"
                ),
            }
            self.sub.wait(self.poll).await;
        }
    }

    /// Reads the next batch into the buffer; `false` when there was nothing new.
    async fn fill(&mut self) -> anyhow::Result<bool> {
        let filter = self.principals.filter();
        let events =
            approval_event::read_after(&self.pool, self.after, filter.as_deref(), BATCH).await?;
        let Some(last) = events.last() else {
            return Ok(false);
        };
        let ids: Vec<Uuid> = events.iter().map(|e| e.approval_id).collect();
        let rows = approval_request::get_many(&self.pool, &ids).await?;
        for ev in &events {
            // A row that is gone (erased, pruned) is skipped; `after` still moves past it.
            if let Some(row) = rows.iter().find(|r| r.id == ev.approval_id) {
                self.batch.push_back(render(ev, ApprovalView::from(row)));
            }
        }
        self.after = last.id;
        Ok(true)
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

/// The newest id and the held range. The head is read FIRST (it takes the event lock), so a caller that reads its row snapshot after this
/// sees every event up to the head, and every later event has a higher id.
pub async fn head_and_bounds(pool: &PgPool) -> anyhow::Result<(i64, Option<(i64, i64)>)> {
    let head = approval_event::head(pool).await?;
    Ok((head, approval_event::bounds(pool).await?))
}

/// Whether the events after `after` can be replayed: the id must not be ahead of the head, and the first event needed (`after + 1`) must
/// not have been pruned. A gap in the held ids reads as too old, which only costs the client a snapshot.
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
    }

    #[test]
    fn principals_filter_shapes() {
        let p = Uuid::new_v4();
        assert_eq!(Principals::One(p).filter(), Some(vec![p]));
        assert_eq!(Principals::Many(vec![p, p]).filter(), Some(vec![p, p]));
        assert_eq!(Principals::Any.filter(), None);
    }
}
