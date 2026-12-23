use super::access::Reader;
use super::*;
use crate::turn::approval::{AgentRunLabel, ApprovalState, ApprovalView};
use serde_json::json;
use tokio::sync::broadcast::error::TryRecvError;

fn owner() -> PrincipalId {
    PrincipalId(Uuid::from_u128(1))
}

fn info(turn_id: &str) -> EntryInfo {
    test_info(turn_id, owner(), Uuid::from_u128(100), true, false)
}

fn hub() -> Arc<ActivityHub> {
    ActivityHub::new(ActivityConfig::default())
}

fn owner_reader() -> Reader {
    Reader {
        principal: owner(),
        admin: false,
        members: HashSet::new(),
    }
}

fn tool_started(tap: &ActivityTap, n: u32) {
    tap.tool_started(
        &format!("c{n}"),
        Some(n),
        "x/y",
        Some("why"),
        &json!({"n": n}),
    );
}

fn drain(rx: &mut broadcast::Receiver<Arc<Published>>) -> Vec<Arc<Published>> {
    let mut v = Vec::new();
    while let Ok(p) = rx.try_recv() {
        v.push(p);
    }
    v
}

fn events_of(h: &ActivityHub, turn: &str) -> Vec<Arc<StoredEvent>> {
    h.turn_view(&owner_reader(), turn)
        .map(|v| v.events)
        .unwrap_or_default()
}

#[test]
fn seq_is_global_and_ids_carry_epoch() {
    let h = hub();
    assert_eq!(h.epoch().len(), 16);
    assert!(h.epoch().chars().all(|c| c.is_ascii_hexdigit()));
    let a = h.open(info("a"));
    let b = h.open(info("b"));
    drop(a.tap().model_call(1, "m"));
    drop(b.tap().model_call(1, "m"));
    let seqs: Vec<u64> = ["a", "b"]
        .iter()
        .flat_map(|t| events_of(&h, t))
        .map(|e| e.seq)
        .collect();
    let mut sorted = seqs.clone();
    sorted.sort();
    assert_eq!(
        sorted,
        vec![1, 2, 3, 4, 5, 6],
        "two turn.started, then model.started and model.finished of each, one global sequence"
    );
    assert_eq!(
        events_of(&h, "a").iter().map(|e| e.seq).collect::<Vec<_>>(),
        vec![1, 3, 4]
    );
    let ev = &events_of(&h, "b")[1];
    let v = event::project(ev, h.epoch(), Level::Status, true);
    assert_eq!(v["id"], json!(format!("{}-{}", h.epoch(), ev.seq)));
}

#[test]
fn ring_overflow_drops_oldest_and_counts() {
    let h = hub();
    let mut rx = h.subscribe();
    let t = h.open(info("a"));
    let tap = t.tap();
    // turn.started + 511 more fills the ring; one more overflows it
    for n in 0..MAX_EVENTS_PER_ENTRY {
        tool_started(&tap, n as u32);
    }
    let view = h.turn_view(&owner_reader(), "a").unwrap();
    assert_eq!(view.events.len(), MAX_EVENTS_PER_ENTRY);
    assert_eq!(view.dropped, 1);
    assert_eq!(view.summary.dropped, 1);
    assert!(
        !view.events.iter().any(|e| e.seq == 1),
        "the oldest (turn.started) was dropped"
    );
    let items: Vec<PublishedItem> = drain(&mut rx).into_iter().map(|p| p.item.clone()).collect();
    assert_eq!(
        items
            .iter()
            .filter(|i| matches!(i, PublishedItem::Dropped { count: 1 }))
            .count(),
        1
    );
    assert_eq!(
        items
            .iter()
            .filter(|i| matches!(i, PublishedItem::Event(_)))
            .count(),
        MAX_EVENTS_PER_ENTRY + 1
    );
}

fn big_tool(tap: &ActivityTap, n: u32, size: usize) {
    tap.tool_started(
        &format!("c{n}"),
        Some(n),
        "x/y",
        None,
        &json!("a".repeat(size)),
    );
}

#[test]
fn strip_keeps_dropped_equal() {
    // cap low enough that two 3 KiB detail events cannot both stay
    let h = ActivityHub::with_limits(
        ActivityConfig::default(),
        MAX_EVENTS_PER_ENTRY,
        MAX_ENTRIES,
        4096,
    );
    let t = h.open(info("a"));
    let tap = t.tap();
    big_tool(&tap, 1, 3000);
    big_tool(&tap, 2, 3000);
    let status = Reader {
        principal: PrincipalId(Uuid::from_u128(9)),
        admin: true,
        members: HashSet::new(),
    };
    let detail_view = h.turn_view(&owner_reader(), "a").unwrap();
    let evs = &detail_view.events;
    assert_eq!(evs.len(), 3, "every event is still present");
    let first_tool = &evs[1];
    assert!(first_tool.detail_dropped, "oldest live detail stripped");
    assert!(matches!(
        &first_tool.body,
        EventBody::ToolStarted { detail: None, .. }
    ));
    assert!(
        !evs[2].detail_dropped
            || !matches!(
                &evs[2].body,
                EventBody::ToolStarted {
                    detail: Some(_),
                    ..
                }
            )
    );
    // status projection of every event survives, and the drop count is the same for both levels
    for e in evs {
        let v = event::project(e, h.epoch(), Level::Status, true);
        assert_eq!(v["turn_id"], json!("a"));
    }
    let admin_view = h.turn_view(&status, "a").unwrap();
    assert_eq!(admin_view.dropped, detail_view.dropped);
    assert_eq!(admin_view.events.len(), evs.len());
    assert_eq!(detail_view.dropped, 0);
}

#[test]
fn entry_cap_evicts_ended_oldest_first_and_never_live() {
    let h = hub();
    let mut rx = h.subscribe();
    let mut guards = Vec::new();
    for n in 0..MAX_ENTRIES {
        guards.push(h.open(info(&format!("t{n}"))));
    }
    let first = guards.remove(0);
    first.end(Outcome::Completed);
    drain(&mut rx);
    guards.push(h.open(info("t256")));
    let items = drain(&mut rx);
    assert!(
        items
            .iter()
            .any(|p| p.meta.turn_id == "t0" && matches!(p.item, PublishedItem::Evicted)),
        "oldest ended entry evicted"
    );
    assert!(h.turn_view(&owner_reader(), "t0").is_none());
    assert!(h.turn_view(&owner_reader(), "t256").is_some());
    assert_eq!(h.over_cap.load(Ordering::Relaxed), 0);
    // every entry live now (256): the 257th is still opened and counted
    guards.push(h.open(info("t257")));
    assert!(h.turn_view(&owner_reader(), "t257").is_some());
    assert!(
        h.turn_view(&owner_reader(), "t1").is_some(),
        "live entries are never evicted"
    );
    assert_eq!(h.over_cap.load(Ordering::Relaxed), 1);
}

#[test]
fn byte_cap_evicts_ended_then_strips_largest_live() {
    let h = ActivityHub::with_limits(
        ActivityConfig::default(),
        MAX_EVENTS_PER_ENTRY,
        MAX_ENTRIES,
        7000,
    );
    let mut rx = h.subscribe();
    let ended = h.open(info("ended"));
    big_tool(&ended.tap(), 1, 2500);
    ended.end(Outcome::Completed);
    let small = h.open(info("small"));
    big_tool(&small.tap(), 1, 100);
    let large = h.open(info("large"));
    big_tool(&large.tap(), 1, 2500);
    assert!(
        h.turn_view(&owner_reader(), "ended").is_some(),
        "under the cap so far"
    );
    big_tool(&large.tap(), 2, 4000);
    // the ended entry went first
    assert!(h.turn_view(&owner_reader(), "ended").is_none());
    assert!(drain(&mut rx)
        .iter()
        .any(|p| p.meta.turn_id == "ended" && matches!(p.item, PublishedItem::Evicted)));
    // then (still over) the largest live entry was stripped, the small one untouched
    let large_events = events_of(&h, "large");
    assert!(
        large_events.iter().any(|e| e.detail_dropped),
        "{large_events:?}"
    );
    assert_eq!(large_events.len(), 3);
    assert!(events_of(&h, "small").iter().all(|e| !e.detail_dropped));
    assert!(h.lock().bytes <= 7000);
}

#[tokio::test(start_paused = true)]
async fn retention_expiry_lazy_and_swept() {
    let h = ActivityHub::new(ActivityConfig {
        enabled: true,
        retention: Duration::from_secs(60),
    });
    h.open(info("a")).end(Outcome::Completed);
    h.open(info("b")).end(Outcome::Completed);
    assert!(h.turn_view(&owner_reader(), "a").is_some());
    tokio::time::advance(Duration::from_secs(59)).await;
    assert!(
        h.turn_view(&owner_reader(), "a").is_some(),
        "not yet expired"
    );
    tokio::time::advance(Duration::from_secs(2)).await;
    // lazily, on the next publish
    let live = h.open(info("live"));
    assert!(!h.lock().entries.contains_key("a"));
    assert!(!h.lock().entries.contains_key("b"));
    assert!(h.lock().entries.contains_key("live"));
    drop(live);
    // by the sweep
    h.open(info("c")).end(Outcome::Failed);
    tokio::time::advance(Duration::from_secs(61)).await;
    assert!(h.lock().entries.contains_key("c"), "nothing ran since");
    h.sweep();
    assert!(!h.lock().entries.contains_key("c"));
}

#[tokio::test(start_paused = true)]
async fn the_sweeper_task_removes_expired_entries_and_stops_with_the_hub() {
    let h = ActivityHub::new(ActivityConfig {
        enabled: true,
        retention: Duration::from_secs(60),
    });
    h.spawn_sweeper();
    h.open(info("a")).end(Outcome::Completed);
    tokio::time::sleep(Duration::from_secs(95)).await;
    assert!(!h.lock().entries.contains_key("a"));
    let weak = Arc::downgrade(&h);
    drop(h);
    tokio::time::sleep(Duration::from_secs(31)).await;
    assert!(
        weak.upgrade().is_none(),
        "the sweeper holds no strong reference"
    );
}

#[test]
fn guard_outcomes() {
    let h = hub();
    drop(h.open(info("dropped")));
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _g = h.open(info("panicked"));
        panic!("boom");
    }));
    assert!(r.is_err());
    h.open(info("timed")).end(Outcome::TimedOut);
    let outcome = |t: &str| {
        let ev = events_of(&h, t).pop().unwrap();
        event::project(&ev, h.epoch(), Level::Status, true)["outcome"].clone()
    };
    assert_eq!(outcome("dropped"), json!("cancelled"));
    assert_eq!(outcome("panicked"), json!("failed"));
    assert_eq!(outcome("timed"), json!("timed_out"));
    let v = h.turn_view(&owner_reader(), "timed").unwrap();
    assert!(v.summary.ended);
    assert_eq!(v.summary.outcome, Some(Outcome::TimedOut));
}

#[test]
fn turn_ended_reads_accumulated_metrics_from_the_entry() {
    let h = hub();
    let t = h.open(info("a"));
    let tap = t.tap();
    for (i, o) in [(100u32, 10u32), (250, 30)] {
        let mut s = tap.model_call(1, "m");
        s.usage(i, o);
        s.stop_reason("end_turn");
    }
    // a foreground run's call does not count toward the turn's own figures
    let run = tap.for_run(
        RunLabel {
            id: Uuid::from_u128(5),
            profile: "p".into(),
            mode: "foreground".into(),
        },
        None,
    );
    let mut s = run.model_call(1, "m");
    s.usage(999, 999);
    drop(s);
    let live = h.turn_view(&owner_reader(), "a").unwrap().summary;
    assert_eq!(
        (
            live.model_calls,
            live.input_tokens,
            live.output_tokens,
            live.last_input_tokens
        ),
        (2, 350, 40, Some(250))
    );
    t.end(Outcome::Completed);
    let ended = events_of(&h, "a").pop().unwrap();
    assert!(matches!(
        ended.body,
        EventBody::TurnEnded {
            model_calls: 2,
            input_tokens: 350,
            output_tokens: 40,
            ..
        }
    ));
}

#[test]
fn publish_after_end_is_dropped_and_counted() {
    let h = hub();
    let t = h.open(info("a"));
    let tap = t.tap();
    t.end(Outcome::Completed);
    let (stored, no_entry) = (
        h.stored.load(Ordering::Relaxed),
        h.no_entry.load(Ordering::Relaxed),
    );
    let mut rx = h.subscribe();
    drop(tap.model_call(1, "m"));
    tool_started(&tap, 1);
    assert_eq!(h.stored.load(Ordering::Relaxed), stored);
    assert_eq!(h.no_entry.load(Ordering::Relaxed), no_entry + 3);
    assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));
    assert_eq!(
        events_of(&h, "a").len(),
        2,
        "turn.started and turn.ended only"
    );
}

#[test]
fn unknown_entry_is_dropped_and_counted() {
    let h = hub();
    let mut rx = h.subscribe();
    h.tap("nope").tool_started("c", None, "x", None, &json!({}));
    assert_eq!(h.no_entry.load(Ordering::Relaxed), 1);
    assert_eq!(h.stored.load(Ordering::Relaxed), 0);
    assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));
}

#[test]
fn orphan_finished_is_stored_without_underflow() {
    let h = hub();
    let t = h.open(info("a"));
    t.tap()
        .tool_finished("c1", Some(1), "x/y", None, None, "res", crate::output_rules::Filtered::None, None);
    let v = h.turn_view(&owner_reader(), "a").unwrap();
    assert_eq!(v.summary.open_tools, 0);
    assert!(matches!(
        v.events.last().unwrap().body,
        EventBody::ToolFinished { .. }
    ));
    // and the counter tracks started / finished normally
    let tap = t.tap();
    tool_started(&tap, 1);
    tool_started(&tap, 2);
    assert_eq!(
        h.turn_view(&owner_reader(), "a")
            .unwrap()
            .summary
            .open_tools,
        2
    );
    tap.tool_finished(
        "c1",
        Some(1),
        "x/y",
        Some(crate::turn::failure::FailureCode::ToolError),
        Some(RefusedBy::Policy),
        "bad",
        crate::output_rules::Filtered::None,
        None,
    );
    assert_eq!(
        h.turn_view(&owner_reader(), "a")
            .unwrap()
            .summary
            .open_tools,
        1
    );
}

#[test]
fn disabled_hub_is_inert() {
    let h = ActivityHub::new(ActivityConfig {
        enabled: false,
        ..Default::default()
    });
    let mut rx = h.subscribe();
    let t = h.open(info("a"));
    let tap = t.tap();
    tool_started(&tap, 1);
    drop(tap.model_call(1, "m"));
    h.register_run(Uuid::from_u128(1), "a");
    t.end(Outcome::Completed);
    assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));
    assert!(h.turn_view(&owner_reader(), "a").is_none());
    assert!(h.visible_summaries(&owner_reader(), None, None).is_empty());
    assert_eq!(
        (
            h.stored.load(Ordering::Relaxed),
            h.no_entry.load(Ordering::Relaxed)
        ),
        (0, 0)
    );
    ActivityTap::disabled().tool_started("c", None, "x", None, &json!({}));
}

fn approval_view(turn_id: &str, run: Option<Uuid>) -> ApprovalView {
    ApprovalView {
        id: Uuid::from_u128(42),
        principal: owner(),
        state: ApprovalState::Pending,
        resolution: None,
        tool: "x/y".into(),
        source: json!(null),
        reasons: json!([]),
        rewritten_by: None,
        arguments_sha256: String::new(),
        turn_id: turn_id.into(),
        channel_instance: "inst".into(),
        conversation_ref: "ref".into(),
        created_at: Utc::now(),
        expires_at: Utc::now(),
        decided_at: None,
        rationale: None,
        agent_run: run.map(|id| AgentRunLabel {
            id,
            profile: "p".into(),
            mode: "background".into(),
            api_key: None,
        }),
        parked: run.is_some(),
        announced: false,
        decided_by: None,
        started_via: None,
        parent_task: None,
    }
}

#[test]
fn approval_event_routes_to_run_entry_then_turn_entry() {
    let h = hub();
    let turn = h.open(info("turn"));
    let run_entry = h.open(info("run-entry"));
    let run = Uuid::from_u128(7);
    h.register_run(run, "run-entry");
    // agent_run set and registered: the run's entry
    h.approval_event(&ApprovalEvent::Created(approval_view("turn", Some(run))));
    assert!(matches!(
        events_of(&h, "run-entry").last().unwrap().body,
        EventBody::ApprovalPending { parked: true, .. }
    ));
    assert_eq!(events_of(&h, "turn").len(), 1);
    assert_eq!(events_of(&h, "run-entry").last().unwrap().run_id, Some(run));
    // no agent_run: the view's turn
    h.approval_event(&ApprovalEvent::Created(approval_view("turn", None)));
    assert!(matches!(
        events_of(&h, "turn").last().unwrap().body,
        EventBody::ApprovalPending { parked: false, .. }
    ));
    assert_eq!(
        h.turn_view(&owner_reader(), "turn")
            .unwrap()
            .summary
            .pending_approvals,
        1
    );
    let mut resolved = approval_view("turn", None);
    resolved.state = ApprovalState::Approved;
    h.approval_event(&ApprovalEvent::Resolved(resolved));
    assert_eq!(
        h.turn_view(&owner_reader(), "turn")
            .unwrap()
            .summary
            .pending_approvals,
        0
    );
    // once the run is unregistered (or its entry ended) the approval falls back to its turn
    h.unregister_run(run);
    h.approval_event(&ApprovalEvent::Created(approval_view("turn", Some(run))));
    assert_eq!(events_of(&h, "run-entry").len(), 2);
    drop((turn, run_entry));
}

#[test]
fn ending_an_entry_unregisters_its_runs() {
    let h = hub();
    let t = h.open(info("a"));
    let run = Uuid::from_u128(7);
    h.register_run(run, "a");
    assert!(h.lock().runs.contains_key(&run));
    t.end(Outcome::Completed);
    assert!(h.lock().runs.is_empty());
}

#[test]
fn first_detail_by_true_once() {
    let h = hub();
    let _t = h.open(info("a"));
    let admin = PrincipalId(Uuid::from_u128(9));
    assert!(h.first_detail_by("a", admin));
    assert!(!h.first_detail_by("a", admin));
    assert!(h.first_detail_by("a", PrincipalId(Uuid::from_u128(10))));
    assert!(!h.first_detail_by("unknown", admin));
}

#[test]
fn forget_detail_by_allows_the_next_first() {
    let h = hub();
    let admin = PrincipalId(Uuid::from_u128(9));
    let _t = h.open(info("a"));
    assert!(h.first_detail_by("a", admin));
    h.forget_detail_by("a", admin);
    assert!(h.first_detail_by("a", admin), "retried after a forget");
    assert!(!h.first_detail_by("a", admin));
    h.forget_detail_by("unknown", admin);
}

#[test]
fn visible_summaries_filter_and_order_live_first() {
    let h = hub();
    let mut other = info("b");
    other.conversation_id = Uuid::from_u128(200);
    h.open(info("ended")).end(Outcome::Completed);
    let _a = h.open(info("a"));
    let _b = h.open(other);
    let mut stranger_info = info("c");
    stranger_info.owner = PrincipalId(Uuid::from_u128(2));
    let _c = h.open(stranger_info);
    let all = h.visible_summaries(&owner_reader(), None, None);
    let ids: Vec<&str> = all.iter().map(|s| s.turn_id.as_str()).collect();
    assert_eq!(ids.len(), 3, "the stranger's entry is invisible: {ids:?}");
    assert_eq!(ids.last(), Some(&"ended"), "ended entries after live ones");
    assert_eq!(
        h.visible_summaries(&owner_reader(), Some(Uuid::from_u128(200)), None)
            .len(),
        1
    );
    assert_eq!(
        h.visible_summaries(&owner_reader(), None, Some("a")).len(),
        1
    );
    assert!(all.iter().all(|s| s.level == Level::Detail));
}

#[test]
fn replay_after_returns_visible_events_in_seq_order_or_a_distinct_outcome() {
    let h = hub();
    let a = h.open(info("a"));
    let b = h.open(info("b"));
    tool_started(&a.tap(), 1);
    tool_started(&b.tap(), 1);
    let Replay::Events(evs) = h.replay_after(&owner_reader(), 2, None) else {
        panic!("events")
    };
    assert_eq!(
        evs.iter().map(|(_, e)| e.seq).collect::<Vec<_>>(),
        vec![3, 4]
    );
    let Replay::Events(evs) = h.replay_after(&owner_reader(), 0, Some("b")) else {
        panic!("events")
    };
    assert_eq!(
        evs.iter()
            .map(|(m, _)| m.turn_id.as_str())
            .collect::<Vec<_>>(),
        vec!["b", "b"]
    );
    let stranger = Reader {
        principal: PrincipalId(Uuid::from_u128(2)),
        admin: false,
        members: HashSet::new(),
    };
    let Replay::Events(evs) = h.replay_after(&stranger, 0, None) else {
        panic!("events")
    };
    assert!(evs.is_empty());
    assert!(matches!(
        h.replay_after(&owner_reader(), 5, None),
        Replay::Future
    ));
    assert!(matches!(h.replay_after(&owner_reader(), 4, None), Replay::Events(e) if e.is_empty()));
    // an overflowed ring: a reader that last saw a dropped seq is fine, one before it is too old
    let t = h.open(info("big"));
    for n in 0..MAX_EVENTS_PER_ENTRY {
        tool_started(&t.tap(), n as u32);
    }
    assert!(matches!(
        h.replay_after(&owner_reader(), 0, None),
        Replay::TooOld
    ));
    let newest = h.lock().last_seq;
    assert!(matches!(
        h.replay_after(&owner_reader(), newest, None),
        Replay::Events(_)
    ));
}

#[test]
fn broadcast_order_matches_seq_under_concurrency() {
    let h = ActivityHub::with_broadcast_capacity(ActivityConfig::default(), 4096);
    let mut rx = h.subscribe();
    let (a, b) = (h.open(info("a")), h.open(info("b")));
    let taps = [a.tap(), b.tap()];
    std::thread::scope(|s| {
        for t in 0..8usize {
            let tap = taps[t % 2].clone();
            s.spawn(move || {
                for n in 0..200u32 {
                    tool_started(&tap, n);
                }
            });
        }
    });
    let seqs: Vec<u64> = drain(&mut rx)
        .iter()
        .filter_map(|p| match &p.item {
            PublishedItem::Event(e) => Some(e.seq),
            _ => None,
        })
        .collect();
    assert_eq!(seqs.len(), 2 + 8 * 200);
    assert!(
        seqs.windows(2).all(|w| w[0] < w[1]),
        "broadcast order is seq order"
    );
}

#[test]
fn a_finished_without_started_does_not_close_another_open_call() {
    let h = hub();
    let t = h.open(info("a"));
    let tap = t.tap();
    tool_started(&tap, 1);
    tap.tool_finished(
        "orphan",
        Some(2),
        "x/y",
        Some(crate::turn::failure::FailureCode::NotPermitted),
        Some(RefusedBy::Guard),
        "",
        crate::output_rules::Filtered::None,
        None,
    );
    let open = |h: &Arc<ActivityHub>| {
        h.turn_view(&owner_reader(), "a")
            .unwrap()
            .summary
            .open_tools
    };
    assert_eq!(
        open(&h),
        1,
        "a refused call's FINISHED leaves the running call open"
    );
    tap.close_open_tools();
    assert_eq!(open(&h), 0);
    let closed = h.turn_view(&owner_reader(), "a").unwrap().events.into_iter().filter(|e| matches!(&e.body, EventBody::ToolFinished { code: Some(c), .. } if c == "internal_error")).count();
    assert_eq!(closed, 1);
}

fn run_tap(h: &Arc<ActivityHub>, turn: &str, run: u128) -> ActivityTap {
    h.tap(turn).for_run(
        RunLabel {
            id: Uuid::from_u128(run),
            profile: "p".into(),
            mode: "foreground".into(),
        },
        None,
    )
}

#[test]
fn run_scope_publishes_started_and_ended_with_the_counts() {
    let h = hub();
    let _t = h.open(info("a"));
    let tap = run_tap(&h, "a", 7);
    let scope = tap.run_started(Some(Uuid::from_u128(6)));
    let counts = RunCounts {
        model_calls: 2,
        tool_calls: 3,
        input_tokens: 40,
        output_tokens: 5,
        ..RunCounts::default()
    };
    scope.end(RunStatus::MaxIterations, &counts);
    let evs = events_of(&h, "a");
    assert!(matches!(
        &evs[1].body,
        EventBody::RunStarted { run, parent_run_id: Some(p) } if run.id == Uuid::from_u128(7) && *p == Uuid::from_u128(6)
    ));
    assert!(matches!(
        &evs[2].body,
        EventBody::RunEnded { status, model_calls: 2, tool_calls: 3, input_tokens: 40, output_tokens: 5 } if status == "max_iterations"
    ));
    assert!(evs[1..]
        .iter()
        .all(|e| e.run_id == Some(Uuid::from_u128(7))));
    assert_eq!(evs.len(), 3, "end publishes exactly one run.ended");
}

#[test]
fn a_dropped_run_scope_publishes_cancelled_with_zero_counts() {
    let h = hub();
    let _t = h.open(info("a"));
    let tap = run_tap(&h, "a", 7);
    drop(tap.run_started(None));
    let ended = events_of(&h, "a").pop().unwrap();
    assert_eq!(ended.run_id, Some(Uuid::from_u128(7)));
    assert!(matches!(
        &ended.body,
        EventBody::RunEnded { status, model_calls: 0, tool_calls: 0, input_tokens: 0, output_tokens: 0 } if status == "cancelled"
    ));
}

#[test]
fn a_tap_without_a_run_publishes_no_run_events() {
    let h = hub();
    let _t = h.open(info("a"));
    let scope = h.tap("a").run_started(None);
    scope.end(RunStatus::Completed, &RunCounts::default());
    drop(h.tap("a").run_started(None));
    assert_eq!(events_of(&h, "a").len(), 1, "only turn.started");
}

#[test]
fn a_run_entry_ends_its_run_before_its_turn() {
    let h = hub();
    let turn = h.open(info("r"));
    let tap = run_tap(&h, "r", 9);
    let scope = tap.run_started(None);
    let entry = RunEntry {
        scope: Some(scope),
        turn: Some(turn),
        tap,
    };
    entry.wait(&RunCounts::default());
    let kinds: Vec<_> = events_of(&h, "r").iter().map(|e| e.body.kind()).collect();
    assert_eq!(
        kinds,
        ["turn.started", "run.started", "run.ended", "turn.ended"]
    );
    let evs = events_of(&h, "r");
    assert!(matches!(&evs[2].body, EventBody::RunEnded { status, .. } if status == "waiting"));
    assert!(matches!(
        &evs[3].body,
        EventBody::TurnEnded {
            outcome: Outcome::Completed,
            ..
        }
    ));
}

#[test]
fn a_dropped_run_entry_closes_run_then_turn_as_cancelled() {
    let h = hub();
    let turn = h.open(info("r"));
    let tap = run_tap(&h, "r", 9);
    let scope = tap.run_started(None);
    drop(RunEntry {
        scope: Some(scope),
        turn: Some(turn),
        tap,
    });
    let kinds: Vec<_> = events_of(&h, "r").iter().map(|e| e.body.kind()).collect();
    assert_eq!(
        kinds,
        ["turn.started", "run.started", "run.ended", "turn.ended"]
    );
}

#[test]
fn task_settled_after_end_is_stored() {
    let h = hub();
    let t = h.open(info("a"));
    let tap = t.tap();
    let task = Uuid::from_u128(7);
    tap.task_started(task, "job", Some("x/y"));
    t.end(Outcome::Completed);
    let mut rx = h.subscribe();
    tap.task_settled(task, "completed");
    let evs = events_of(&h, "a");
    let kinds: Vec<_> = evs.iter().map(|e| e.body.kind()).collect();
    assert_eq!(
        kinds,
        ["turn.started", "task.started", "turn.ended", "task.settled"]
    );
    assert!(matches!(
        &evs[2].body,
        EventBody::TurnEnded {
            outcome: Outcome::Completed,
            ..
        }
    ));
    let p = rx.try_recv().expect("the settle is broadcast");
    assert!(matches!(&p.item, PublishedItem::Event(e) if e.body.kind() == "task.settled"));
    let view = h.turn_view(&owner_reader(), "a").unwrap();
    assert!(view.summary.ended, "the entry stays ended");
}

#[test]
fn approval_resolved_after_end_is_stored() {
    let h = hub();
    let t = h.open(info("a"));
    h.approval_event(&ApprovalEvent::Created(approval_view("a", None)));
    t.end(Outcome::Completed);
    assert_eq!(
        h.turn_view(&owner_reader(), "a")
            .unwrap()
            .summary
            .pending_approvals,
        1
    );
    let mut v = approval_view("a", None);
    v.state = ApprovalState::Approved;
    h.approval_event(&ApprovalEvent::Resolved(v));
    let view = h.turn_view(&owner_reader(), "a").unwrap();
    assert_eq!(view.summary.pending_approvals, 0);
    assert_eq!(view.events.last().unwrap().body.kind(), "approval.resolved");
    assert!(view.summary.ended);
}

#[test]
fn tool_finished_after_end_closes_only_a_call_open_in_the_entry() {
    let h = hub();
    let t = h.open(info("a"));
    let tap = t.tap();
    tool_started(&tap, 1);
    t.end(Outcome::Failed);
    assert_eq!(h.turn_view(&owner_reader(), "a").unwrap().summary.open_tools, 0);
    tap.tool_finished("c1", Some(1), "x/y", None, None, "ok", crate::output_rules::Filtered::None, None);
    tap.tool_finished("c9", Some(9), "x/y", None, None, "ok", crate::output_rules::Filtered::None, None);
    let kinds: Vec<_> = events_of(&h, "a").iter().map(|e| e.body.kind()).collect();
    assert_eq!(
        kinds,
        ["turn.started", "tool.started", "turn.ended", "tool.finished"]
    );
}

#[test]
fn detail_not_stored_when_not_allowed() {
    let h = hub();
    let t = h.open(test_info("a", owner(), Uuid::from_u128(100), false, false));
    let tap = t.tap();
    tap.tool_started("c1", Some(1), "x/y", Some("why"), &json!({"k": "v".repeat(10_000)}));
    tap.tool_finished("c1", Some(1), "x/y", None, None, &"r".repeat(10_000), crate::output_rules::Filtered::None, None);
    let evs = events_of(&h, "a");
    for e in &evs {
        match &e.body {
            EventBody::ToolStarted { detail, .. } => assert!(detail.is_none()),
            EventBody::ToolFinished { detail, .. } => assert!(detail.is_none()),
            _ => {}
        }
        assert!(!e.detail_dropped, "no marker: nothing was ever stored");
    }
    let bytes: usize = h.lock().bytes;
    assert!(bytes < 4_000, "bytes stayed small: {bytes}");
}

#[test]
fn run_scope_end_and_drop_close_the_runs_open_tools_first() {
    let h = hub();
    let t = h.open(info("a"));
    let tap = run_tap(&h, "a", 9);
    let scope = tap.run_started(None);
    tool_started(&tap, 1);
    scope.end(RunStatus::TimedOut, &RunCounts::default());
    let kinds: Vec<_> = events_of(&h, "a").iter().map(|e| e.body.kind()).collect();
    assert_eq!(
        kinds,
        ["turn.started", "run.started", "tool.started", "tool.finished", "run.ended"]
    );
    assert_eq!(h.turn_view(&owner_reader(), "a").unwrap().summary.open_tools, 0);

    let tap = run_tap(&h, "a", 10);
    let scope = tap.run_started(None);
    tool_started(&tap, 2);
    drop(scope);
    let evs = events_of(&h, "a");
    let tail: Vec<_> = evs.iter().rev().take(2).map(|e| e.body.kind()).collect();
    assert_eq!(tail, ["run.ended", "tool.finished"]);
    drop(t);
}

#[test]
fn inert_guard_of_a_duplicate_open_yields_a_disabled_tap() {
    let h = hub();
    let first = h.open(info("a"));
    let second = h.open(info("a"));
    drop(second.tap().model_call(1, "m"));
    assert_eq!(events_of(&h, "a").len(), 1, "only turn.started");
    drop(first);
}

#[test]
fn roster_changed_reaches_subscribers_and_never_blocks() {
    let hub = hub();
    // No subscriber: no panic.
    hub.notify_roster_changed(Uuid::from_u128(1));
    let mut rx = hub.subscribe_roster();
    hub.notify_roster_changed(Uuid::from_u128(2));
    assert_eq!(rx.try_recv().unwrap(), Uuid::from_u128(2));
    // A slow subscriber lags (reported as `Lagged`); the sender never blocks.
    for n in 0..100u128 {
        hub.notify_roster_changed(Uuid::from_u128(n));
    }
    assert!(matches!(
        rx.try_recv(),
        Err(TryRecvError::Lagged(_))
    ));
    // A disabled hub still carries the bus.
    let off = ActivityHub::new(ActivityConfig {
        enabled: false,
        ..ActivityConfig::default()
    });
    let mut rx = off.subscribe_roster();
    off.notify_roster_changed(Uuid::from_u128(7));
    assert_eq!(rx.try_recv().unwrap(), Uuid::from_u128(7));
}

#[test]
fn render_includes_roster_counters() {
    assert!(render().contains("kubeclaw_roster_reports_total"));
}

#[test]
fn tool_finished_carries_filtered_at_both_levels() {
    use crate::output_rules::Filtered;
    let h = hub();
    let t = h.open(info("a"));
    let tap = t.tap();
    for (n, f) in [(1u32, Filtered::None), (2, Filtered::Redacted), (3, Filtered::Withheld)] {
        tool_started(&tap, n);
        tap.tool_finished(&format!("c{n}"), Some(n), "x/y", None, None, "text", f, None);
    }
    let evs = events_of(&h, "a");
    let finished: Vec<&Arc<StoredEvent>> = evs.iter().filter(|e| matches!(e.body, EventBody::ToolFinished { .. })).collect();
    assert_eq!(finished.len(), 3);
    for (e, want) in finished.iter().zip(["none", "redacted", "withheld"]) {
        let status = event::project(e, h.epoch(), Level::Status, true);
        let detail = event::project(e, h.epoch(), Level::Detail, true);
        assert_eq!(status["filtered"], want, "{status}");
        assert_eq!(detail["filtered"], want, "{detail}");
        assert!(status.get("result_text").is_none(), "the status level carries no content: {status}");
    }
}

#[test]
fn filtered_survives_strip() {
    use crate::output_rules::Filtered;
    let h = hub();
    let t = h.open(info("a"));
    t.tap().tool_finished("c1", Some(1), "x/y", None, None, "text", Filtered::Redacted, None);
    let mut ev = events_of(&h, "a").iter().find(|e| matches!(e.body, EventBody::ToolFinished { .. })).map(|e| (**e).clone()).unwrap();
    assert!(ev.strip_detail());
    assert!(matches!(ev.body, EventBody::ToolFinished { filtered: Filtered::Redacted, detail: None, .. }));
    let status = event::project(&ev, h.epoch(), Level::Status, true);
    assert_eq!(status["filtered"], "redacted");
}

#[test]
fn egress_denied_is_kept_when_detail_is_not_allowed() {
    use kubeclaw_store::egress::{DeniedItem, DeniedSummary};
    let h = hub();
    let t = h.open(test_info("a", owner(), Uuid::from_u128(100), false, false));
    let denied = DeniedSummary {
        count: 3,
        fold: false,
        items: vec![DeniedItem { dest: "d:1".into(), reason: "deny_list".into(), source: "broker".into() }],
    };
    t.tap().tool_finished("c1", Some(1), "x/y", None, None, "r", crate::output_rules::Filtered::None, Some(&denied));
    let evs = events_of(&h, "a");
    let kept = evs.iter().any(|e| matches!(&e.body, EventBody::ToolFinished { egress_denied: Some(d), detail: None, .. } if *d == denied));
    assert!(kept, "{evs:?}");
    // The reader of an entry that keeps no detail is at Status: the count and reasons, never the destination.
    let ev = evs.iter().find(|e| matches!(e.body, EventBody::ToolFinished { .. })).unwrap();
    let v = super::event::project(ev, "ep", crate::activity::access::Level::Status, true);
    assert_eq!(v["egress_denied"], json!({"count": 3, "items": [{"reason": "deny_list", "source": "broker"}]}));
    assert!(!v.to_string().contains("d:1"), "{v}");
}
