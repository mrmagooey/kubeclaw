//! E15: a database error while attesting a roster report is returned, not counted. The counters are process-wide, so this
//! lives in its own test binary with a single test: nothing else can move them while the before/after snapshots are compared.
use kubeclaw_coordinator::activity::roster::{handle_report, render};
use kubeclaw_coordinator::activity::{ActivityConfig, ActivityHub};
use kubeclaw_proto::channel::ConversationRoster;

#[tokio::test]
async fn store_error_is_returned_and_counts_no_outcome() {
    let (pool, _guard) = kubeclaw_test_support::fresh_db().await;
    let hub = ActivityHub::new(ActivityConfig::default());
    pool.close().await;
    let before = render();
    let result = handle_report(
        &pool,
        &hub,
        "any-instance",
        true,
        ConversationRoster {
            conversation_ref: "g1".into(),
            native_identities: vec!["alice".into()],
        },
    )
    .await;
    assert!(result.is_err(), "a failed store read is an Err, got {result:?}");
    assert_eq!(render(), before, "no outcome counter moved");
}
