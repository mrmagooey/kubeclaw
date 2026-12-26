//! Tags a failed tool call with the egress broker's refusals for its Job (docs/specs/2026-12-09-v2-egress-visibility.md V8, V9).
//!
//! `lookup` is best effort: any store error is a warn log and no tag. `note` is the line the model sees: fixed phrases chosen by reason
//! only, never a destination, a count or any event text (a destination is attacker-influenced). `reasons` is what channels receive.

use kubeclaw_store::egress::{denied_for_job, DeniedSummary};
use sqlx::PgPool;
use std::time::{Duration, Instant};
use uuid::Uuid;

/// How often the wait re-queries.
const POLL: Duration = Duration::from_millis(100);
/// The longest one query may take: a locked or overloaded store must not hold a tool result back (the lookup is at most `grace` plus this).
const QUERY_TIMEOUT: Duration = Duration::from_secs(2);
/// The reason of a fold row, and of anything this build does not know.
const OTHER: &str = "other";

/// The summary of `job_id`'s egress events. Queries once; with `wait` and a non-zero `grace`, and no rows yet, polls every 100 ms until rows
/// appear or `grace` has elapsed (the broker reports asynchronously, so the events of a call that just failed may land a moment later).
/// A store error ends the lookup with `None`. A lookup that waited (`wait`) is observed in `kubeclaw_egress_tag_wait_seconds`.
pub async fn lookup(
    pool: &PgPool,
    job_id: Uuid,
    grace: Duration,
    wait: bool,
) -> Option<DeniedSummary> {
    let start = Instant::now();
    let found = poll(pool, job_id, grace, wait, start).await;
    if wait {
        super::metrics::observe_egress_tag_wait(start.elapsed().as_secs_f64());
    }
    found
}

async fn poll(
    pool: &PgPool,
    job_id: Uuid,
    grace: Duration,
    wait: bool,
    start: Instant,
) -> Option<DeniedSummary> {
    loop {
        match tokio::time::timeout(QUERY_TIMEOUT, denied_for_job(pool, job_id)).await {
            Ok(Ok(Some(s))) => return Some(s),
            Ok(Ok(None)) => {}
            Err(_) => {
                tracing::warn!(job = %job_id, "reading the egress events of a failed tool call timed out; the call is not tagged");
                return None;
            }
            Ok(Err(e)) => {
                tracing::warn!(error = ?e, job = %job_id, "reading the egress events of a failed tool call failed; the call is not tagged");
                return None;
            }
        }
        let left = grace.saturating_sub(start.elapsed());
        if !wait || left.is_zero() {
            return None;
        }
        tokio::time::sleep(left.min(POLL)).await;
    }
}

/// Adds the note to `text` on its own line: a newline first only when `text` is non-empty and does not already end with one.
pub fn append_note(text: &mut String, found: &DeniedSummary) {
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(&note(found));
}

/// The closed reason set and the fixed phrase of each (V9). `other` is the fold's reason and the reading of anything unknown.
const PHRASES: [(&str, &str); 21] = [
    ("not_admitted", "destination not permitted for this tool"),
    ("invalid_token", "credential token rejected"),
    ("no_credential", "no credential available"),
    ("deny_list", "destination blocked by policy"),
    ("dns_failed", "name lookup failed"),
    ("redirect_refused", "redirect refused"),
    ("cap_reached", "connection limit reached"),
    ("dial_failed", "could not connect"),
    ("upstream_error", "upstream error"),
    ("tls_failed", "TLS failure"),
    ("not_ipv4", "address family not supported"),
    ("network_policy", "destination blocked by network policy"),
    (
        "unsupported_position",
        "credential position not supported by this data plane",
    ),
    (
        "out_of_scope",
        "destination outside the task's target scope",
    ),
    ("path_not_allowed", "request not allowed by path rules"),
    ("job_ended", "the tool's job has ended"),
    ("job_unknown", "the tool's job is not known"),
    ("registry_unavailable", "job registry unavailable"),
    ("peer_mismatch", "credential used from the wrong pod"),
    ("peer_unregistered", "the tool's pod is not registered yet"),
    (OTHER, "other refusals"),
];

/// The known reason as its table entry; anything else is `other`.
fn entry(reason: &str) -> &'static (&'static str, &'static str) {
    PHRASES
        .iter()
        .find(|(r, _)| *r == reason)
        .unwrap_or(&PHRASES[PHRASES.len() - 1])
}

/// The distinct reasons of `summary`, in item order with `other` last; `other` is present when the summary has a fold row or no items.
pub fn reasons(summary: &DeniedSummary) -> Vec<String> {
    let mut out: Vec<&'static str> = Vec::new();
    for item in &summary.items {
        let r = entry(&item.reason).0;
        if r != OTHER && !out.contains(&r) {
            out.push(r);
        }
    }
    let other = summary.fold
        || summary.items.is_empty()
        || summary.items.iter().any(|i| entry(&i.reason).0 == OTHER);
    if other {
        out.push(OTHER);
    }
    out.into_iter().map(str::to_string).collect()
}

/// The note appended to a failed tool result, on its own line: `[network: outbound connections were refused (<phrases>)]`.
pub fn note(summary: &DeniedSummary) -> String {
    let phrases: Vec<&str> = reasons(summary).iter().map(|r| entry(r).1).collect();
    format!(
        "[network: outbound connections were refused ({})]",
        phrases.join("; ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use kubeclaw_store::egress::{ingest, register_live_workload, DeniedItem, NewEvent, Workload};

    fn item(dest: &str, reason: &str) -> DeniedItem {
        DeniedItem {
            dest: dest.into(),
            reason: reason.into(),
            source: "broker".into(),
        }
    }
    fn summary(items: Vec<DeniedItem>) -> DeniedSummary {
        DeniedSummary {
            count: 3,
            fold: false,
            items,
        }
    }

    #[test]
    fn note_uses_fixed_phrases_only() {
        let n = note(&summary(vec![item("evil.example:443", "not_admitted")]));
        assert_eq!(n, "[network: outbound connections were refused (destination not permitted for this tool)]");
        assert!(!n.contains("evil"));
    }

    #[test]
    fn the_note_goes_on_its_own_line_without_a_doubled_or_leading_newline() {
        let s = summary(vec![item("a:1", "deny_list")]);
        let n = note(&s);
        let mut t = "boom".to_string();
        append_note(&mut t, &s);
        assert_eq!(t, format!("boom\n{n}"));
        let mut t = "boom\n".to_string();
        append_note(&mut t, &s);
        assert_eq!(t, format!("boom\n{n}"));
        let mut t = String::new();
        append_note(&mut t, &s);
        assert_eq!(t, n);
    }

    #[test]
    fn note_dedups_and_orders_phrases() {
        let s = summary(vec![
            item("a:1", "other"),
            item("b:1", "deny_list"),
            item("c:1", "not_admitted"),
            item("d:1", "deny_list"),
        ]);
        assert_eq!(reasons(&s), ["deny_list", "not_admitted", "other"]);
        assert_eq!(
            note(&s),
            "[network: outbound connections were refused (destination blocked by policy; destination not permitted for this tool; other refusals)]"
        );
        let fold_only = summary(vec![]);
        assert_eq!(reasons(&fold_only), ["other"]);
        assert_eq!(
            note(&fold_only),
            "[network: outbound connections were refused (other refusals)]"
        );
    }

    #[test]
    fn items_plus_fold_ends_with_other_refusals() {
        let mut s = summary(vec![item("a:1", "deny_list"), item("b:1", "dns_failed")]);
        s.fold = true;
        assert_eq!(reasons(&s), ["deny_list", "dns_failed", "other"]);
        assert!(note(&s).ends_with("; other refusals)]"), "{}", note(&s));
        s.items.push(item("c:1", "other"));
        assert_eq!(
            reasons(&s),
            ["deny_list", "dns_failed", "other"],
            "no duplicate other"
        );
    }

    #[test]
    fn unknown_reason_maps_to_other() {
        let s = summary(vec![item("a:1", "made_up\u{202e}"), item("b:1", "other")]);
        assert_eq!(reasons(&s), ["other"]);
        assert_eq!(
            note(&s),
            "[network: outbound connections were refused (other refusals)]"
        );
    }

    #[test]
    fn every_broker_reason_has_its_own_phrase() {
        for r in kubeclaw_broker::egress_report::Reason::ALL {
            assert_ne!(entry(r.as_str()).1, "other refusals", "{}", r.as_str());
            assert_eq!(entry(r.as_str()).0, r.as_str());
        }
    }

    #[test]
    fn reason_phrase_table_names_both_new_reasons() {
        assert_eq!(PHRASES.len(), 21);
        assert_eq!(
            entry("out_of_scope").1,
            "destination outside the task's target scope"
        );
        assert_eq!(
            entry("path_not_allowed").1,
            "request not allowed by path rules"
        );
        let s = summary(vec![
            item("a.test:443", "out_of_scope"),
            item("b.test:443", "path_not_allowed"),
        ]);
        assert_eq!(reasons(&s), ["out_of_scope", "path_not_allowed"]);
        assert_eq!(
            note(&s),
            "[network: outbound connections were refused (destination outside the task's target scope; request not allowed by path rules)]"
        );
    }

    #[test]
    fn the_job_reasons_have_plain_phrases() {
        for (r, phrase) in [
            ("job_ended", "the tool's job has ended"),
            ("job_unknown", "the tool's job is not known"),
            ("registry_unavailable", "job registry unavailable"),
            ("peer_mismatch", "credential used from the wrong pod"),
            ("peer_unregistered", "the tool's pod is not registered yet"),
        ] {
            assert_eq!(entry(r).0, r);
            assert_eq!(entry(r).1, phrase);
        }
    }

    #[test]
    fn network_policy_reason_has_its_phrase() {
        let s = summary(vec![item("10.1.2.3:443", "network_policy")]);
        assert_eq!(reasons(&s), ["network_policy"]);
        assert_eq!(
            note(&s),
            "[network: outbound connections were refused (destination blocked by network policy)]"
        );
        assert_eq!(entry("other").0, "other", "the fallback row stays last");
    }

    async fn job_with_pool() -> (PgPool, kubeclaw_test_support::Guard, Uuid, Uuid) {
        let (pool, g) = kubeclaw_test_support::fresh_db().await;
        let user =
            kubeclaw_test_support::fixtures::insert_user(&pool, "tagger", None, "active").await;
        let job = Uuid::new_v4();
        let w = Workload {
            job_id: job,
            principal: user,
            turn_id: Some("t1".into()),
            call_id: None,
            tool: Some("fetch".into()),
            task_id: None,
            agent_run_id: None,
        };
        register_live_workload(&pool, &w).await.unwrap();
        (pool, g, job, user)
    }

    fn event(job: Uuid, user: Uuid) -> NewEvent {
        NewEvent {
            source: "broker",
            entry: "web".into(),
            dest: "x.example:443".into(),
            reason: "deny_list".into(),
            workload: Some(job.to_string()),
            principal: Some(user),
            turn: Some("t1".into()),
            at: chrono::Utc::now(),
            count: 1,
        }
    }

    #[tokio::test]
    async fn lookup_waits_until_rows_appear() {
        let (pool, _g, job, user) = job_with_pool().await;
        let p2 = pool.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            ingest(&p2, &[event(job, user)]).await.unwrap();
        });
        let t = Instant::now();
        let s = lookup(&pool, job, Duration::from_millis(1500), true)
            .await
            .expect("rows appeared within the grace");
        assert_eq!(s.count, 1);
        assert!(
            t.elapsed() >= Duration::from_millis(250) && t.elapsed() < Duration::from_millis(1500),
            "{:?}",
            t.elapsed()
        );
    }

    #[tokio::test]
    async fn lookup_without_wait_queries_once() {
        let (pool, _g, job, _user) = job_with_pool().await;
        let t = Instant::now();
        assert!(lookup(&pool, job, Duration::from_millis(1500), false)
            .await
            .is_none());
        assert!(
            t.elapsed() < Duration::from_millis(500),
            "{:?}",
            t.elapsed()
        );
        // Grace 0 never waits either.
        assert!(lookup(&pool, job, Duration::ZERO, true).await.is_none());
        assert!(
            t.elapsed() < Duration::from_millis(500),
            "{:?}",
            t.elapsed()
        );
    }

    #[tokio::test]
    async fn lookup_returns_none_on_store_error() {
        let (pool, _g, job, _user) = job_with_pool().await;
        pool.close().await;
        let t = Instant::now();
        assert!(lookup(&pool, job, Duration::from_millis(1500), true)
            .await
            .is_none());
        assert!(
            t.elapsed() < Duration::from_millis(1000),
            "an error ends the wait: {:?}",
            t.elapsed()
        );
    }

    #[tokio::test]
    async fn lookup_gives_up_on_a_query_that_cannot_answer_in_time() {
        let (pool, _g, job, user) = job_with_pool().await;
        ingest(&pool, &[event(job, user)]).await.unwrap();
        // An open transaction holding ACCESS EXCLUSIVE on the table blocks every read until it ends.
        let mut tx = pool.begin().await.unwrap();
        sqlx::query("LOCK TABLE egress_event IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *tx)
            .await
            .unwrap();
        let grace = Duration::from_millis(500);
        let t = Instant::now();
        assert!(lookup(&pool, job, grace, true).await.is_none());
        let took = t.elapsed();
        assert!(
            took >= QUERY_TIMEOUT && took < grace + QUERY_TIMEOUT + Duration::from_secs(1),
            "{took:?}"
        );
        tx.rollback().await.unwrap();
        assert!(
            lookup(&pool, job, grace, true).await.is_some(),
            "the lookup works again once the lock is gone"
        );
    }

    #[test]
    fn the_wait_metric_is_rendered() {
        super::super::metrics::observe_egress_tag_wait(0.0);
        let mut out = String::new();
        super::super::metrics::render(&mut out);
        assert!(
            out.contains("# TYPE kubeclaw_egress_tag_wait_seconds histogram"),
            "{out}"
        );
        assert!(out.contains("kubeclaw_egress_tag_wait_seconds_count"));
    }
}
