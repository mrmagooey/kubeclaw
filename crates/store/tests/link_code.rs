use kubeclaw_store::link_code::*;
use sqlx::PgPool;
use uuid::Uuid;

async fn pool_with_instance() -> (PgPool, kubeclaw_test_support::Guard, Uuid) {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    kubeclaw_test_support::fixtures::insert_channel(&pool, "dev", "adapter_attested").await;
    let req: Uuid =
        sqlx::query_scalar(r#"INSERT INTO "user" (username) VALUES ('req') RETURNING id"#)
            .fetch_one(&pool)
            .await
            .unwrap();
    (pool, g, req)
}

#[test]
fn a_generated_code_is_twelve_crockford_characters_and_displays_with_the_link_prefix() {
    let c = generate_code();
    assert_eq!(c.len(), 12);
    assert!(
        c.chars()
            .all(|ch| "0123456789ABCDEFGHJKMNPQRSTVWXYZ".contains(ch)),
        "{c}"
    );
    let shown = display_code(&c);
    assert_eq!(shown.len(), "LINK-XXXX-XXXX-XXXX".len());
    assert!(shown.starts_with("LINK-") && shown[5..].split('-').all(|g| g.len() == 4));
    assert_ne!(
        generate_code(),
        generate_code(),
        "two draws differ (60 bits)"
    );
}

#[test]
fn normalise_accepts_only_the_exact_link_shape_with_case_and_crockford_aliases() {
    let c = "7K3M9Q2VX8TD";
    for ok in [
        "LINK-7K3M-9Q2V-X8TD",
        "link-7k3m-9q2v-x8td",
        "  LINK-7K3M-9Q2V-X8TD\n",
        "Link-7k3m-9Q2V-x8tD",
    ] {
        assert_eq!(normalise_code(ok).as_deref(), Some(c), "{ok:?}");
    }
    assert_eq!(
        normalise_code("LINK-OILO-OILO-OILO").as_deref(),
        Some("011001100110"),
        "O->0, I->1, L->1 per character"
    );
    for bad in [
        "",
        "hello",
        "hi there how are you",
        "yes",
        "YES",
        // ordinary words and numbers of the right LENGTH must never be code-shaped (the oracle / swallowed-message hazard)
        "Transmission",
        "presentation",
        "123456789012",
        "LINK 1234",
        "7K3M9Q2VX8TD",
        "7k3m 9q2v x8td",
        "7K3M-9Q2V-X8TD",
        "LINK7K3M9Q2VX8TD",
        "LINK 7K3M 9Q2V X8TD",
        "LINK-7K3M9Q2V-X8TD",
        "LINK-7K3M-9Q2V",
        "LINK-7K3M-9Q2V-X8TD-1234",
        "LINK-7K3M-9Q2V-X8T!",
        "LINK-7K3M-9Q2V-X8TU", /* U is not in the alphabet */
        "my code is LINK-7K3M-9Q2V-X8TD",
        "LINK-7K3M-9Q2V-X8TD please",
        "LINK-7K3M-9Q2V-X8TD\nLINK-7K3M-9Q2V-X8TD",
    ] {
        assert_eq!(normalise_code(bad), None, "{bad:?}");
    }
}

#[test]
fn the_hash_binds_instance_target_and_code() {
    let h = code_hash("dev", "aci-1", "7K3M9Q2VX8TD");
    assert_eq!(h.len(), 32);
    assert_ne!(h, code_hash("dev2", "aci-1", "7K3M9Q2VX8TD"));
    assert_ne!(h, code_hash("dev", "aci-2", "7K3M9Q2VX8TD"));
    assert_ne!(h, code_hash("dev", "aci-1", "7K3M9Q2VX8TE"));
    assert_ne!(
        code_hash("a", "bc", "x"),
        code_hash("ab", "c", "x"),
        "the 0x00 separators prevent boundary shifting"
    );
    assert_eq!(target_hash8("aci-1").len(), 8);
}

#[tokio::test]
async fn issue_enforces_the_live_cap_and_the_hourly_rate_and_stores_only_the_hash() {
    let (pool, _g, req) = pool_with_instance().await;
    let mut codes = Vec::new();
    for i in 0..3 {
        codes.push(
            issue(&pool, "dev", &format!("aci-{i}"), req, "web-e2e")
                .await
                .unwrap()
                .expect("under the live cap"),
        );
    }
    assert_eq!(
        issue(&pool, "dev", "aci-9", req, "web-e2e").await.unwrap(),
        Err(IssueError::TooManyLive),
        "a fourth live code is refused"
    );
    let stored: Vec<Vec<u8>> =
        sqlx::query_scalar("SELECT code_hash FROM link_code ORDER BY created_at")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(stored[0], code_hash("dev", "aci-0", &codes[0]));
    // Whole-row text search (every column, so a code leaked into requested_via/target/etc. would be found); control: it finds a known string.
    let row_text_hits = |needle: String| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM link_code lc WHERE lc::text LIKE '%' || $1 || '%'",
            )
            .bind(needle)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    assert_eq!(
        row_text_hits("aci-0".to_string()).await,
        1,
        "control: the search sees the stored target"
    );
    assert_eq!(
        row_text_hits(codes[0].clone()).await,
        0,
        "the code itself is never stored"
    );
    // Rate limit: expire the live ones (control: the cap clears), issue to 5 per hour, the 6th is RateLimited.
    sqlx::query("UPDATE link_code SET used_at = now()")
        .execute(&pool)
        .await
        .unwrap();
    for i in 0..2 {
        issue(&pool, "dev", &format!("aci-r{i}"), req, "web-e2e")
            .await
            .unwrap()
            .expect("still under 5 in the hour");
    }
    sqlx::query("UPDATE link_code SET used_at = now()")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        issue(&pool, "dev", "aci-r9", req, "web-e2e").await.unwrap(),
        Err(IssueError::RateLimited),
        "5 issuances in the hour, retained rows count"
    );
}

#[tokio::test]
async fn step_one_is_atomic_bound_to_the_declared_target_and_single_use() {
    let (pool, _g, req) = pool_with_instance().await;
    let code = issue(&pool, "dev", "aci-1", req, "web-e2e")
        .await
        .unwrap()
        .unwrap();
    let h = code_hash("dev", "aci-1", &code);
    // A different sender (hash binds the target) matches NOTHING and consumes nothing.
    let other = code_hash("dev", "aci-2", &code);
    assert_eq!(
        start_redemption(&pool, "dev", "aci-2", &other, "c1", true, true)
            .await
            .unwrap(),
        Step1::NoMatch
    );
    let attempts: i16 = sqlx::query_scalar("SELECT attempts FROM link_code")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        attempts, 0,
        "a non-matching shape-match consumes no attempt"
    );
    // Concurrent double match: exactly one wins.
    let (p1, p2, h1, h2) = (pool.clone(), pool.clone(), h.clone(), h.clone());
    let a = tokio::spawn(async move {
        start_redemption(&p1, "dev", "aci-1", &h1, "c1", true, true)
            .await
            .unwrap()
    });
    let b = tokio::spawn(async move {
        start_redemption(&p2, "dev", "aci-1", &h2, "c1", true, true)
            .await
            .unwrap()
    });
    let mut got = [a.await.unwrap(), b.await.unwrap()];
    got.sort_by_key(|s| format!("{s:?}"));
    assert_eq!(
        got,
        [Step1::NoMatch, Step1::Prompt(req)],
        "exactly one prompt"
    );
}

#[tokio::test]
async fn a_non_direct_conversation_burns_a_matching_code_before_anything_else() {
    let (pool, _g, req) = pool_with_instance().await;
    let code = issue(&pool, "dev", "aci-1", req, "web-e2e")
        .await
        .unwrap()
        .unwrap();
    let h = code_hash("dev", "aci-1", &code);
    assert_eq!(
        start_redemption(&pool, "dev", "aci-1", &h, "group-1", false, true)
            .await
            .unwrap(),
        Step1::BurnedNotDirect(req)
    );
    assert_eq!(
        start_redemption(&pool, "dev", "aci-1", &h, "dm-1", true, true)
            .await
            .unwrap(),
        Step1::NoMatch,
        "burned: a later DM cannot use it"
    );
    // Nothing matched => nothing burned (no oracle): a wrong hash in a group leaves a live code alone.
    let live = issue(&pool, "dev", "aci-3", req, "web-e2e")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        start_redemption(
            &pool,
            "dev",
            "aci-3",
            &code_hash("dev", "aci-3", "WRONGWRONG00"),
            "group-1",
            false,
            true
        )
        .await
        .unwrap(),
        Step1::NoMatch
    );
    assert!(
        matches!(
            start_redemption(
                &pool,
                "dev",
                "aci-3",
                &code_hash("dev", "aci-3", &live),
                "dm-1",
                true,
                true
            )
            .await
            .unwrap(),
            Step1::Prompt(_)
        ),
        "control: the live code still works"
    );
}

#[tokio::test]
async fn an_already_linked_target_is_refused_and_burned_before_any_prompt_except_a_flagged_row_owned_by_the_requester(
) {
    let (pool, _g, req) = pool_with_instance().await;
    let other: Uuid =
        sqlx::query_scalar(r#"INSERT INTO "user" (username) VALUES ('other') RETURNING id"#)
            .fetch_one(&pool)
            .await
            .unwrap();
    sqlx::query(
        "INSERT INTO identity (provider, subject, user_id) VALUES ('channel:dev', 'aci-1', $1)",
    )
    .bind(other)
    .execute(&pool)
    .await
    .unwrap();
    let code = issue(&pool, "dev", "aci-1", req, "web-e2e")
        .await
        .unwrap()
        .unwrap();
    let h = code_hash("dev", "aci-1", &code);
    assert_eq!(
        start_redemption(&pool, "dev", "aci-1", &h, "dm", true, true)
            .await
            .unwrap(),
        Step1::Refused(req, RefuseReason::AlreadyLinked)
    );
    assert_eq!(
        start_redemption(&pool, "dev", "aci-1", &h, "dm", true, true)
            .await
            .unwrap(),
        Step1::NoMatch,
        "burned"
    );
    // Refresh exception: flagged AND owned by the requester.
    sqlx::query("UPDATE identity SET user_id = $1, needs_relink = true WHERE subject = 'aci-1'")
        .bind(req)
        .execute(&pool)
        .await
        .unwrap();
    let code2 = issue(&pool, "dev", "aci-1", req, "web-e2e")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        start_redemption(
            &pool,
            "dev",
            "aci-1",
            &code_hash("dev", "aci-1", &code2),
            "dm",
            true,
            true
        )
        .await
        .unwrap(),
        Step1::Prompt(req)
    );
    // A flagged row owned by SOMEONE ELSE is not refreshable.
    sqlx::query("UPDATE identity SET user_id = $1 WHERE subject = 'aci-1'")
        .bind(other)
        .execute(&pool)
        .await
        .unwrap();
    let code3 = issue(&pool, "dev", "aci-1", req, "web-e2e")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        start_redemption(
            &pool,
            "dev",
            "aci-1",
            &code_hash("dev", "aci-1", &code3),
            "dm",
            true,
            true
        )
        .await
        .unwrap(),
        Step1::Refused(req, RefuseReason::AlreadyLinked)
    );
}

#[tokio::test]
async fn an_ineligible_requester_is_refused_and_counts_an_attempt() {
    let (pool, _g, req) = pool_with_instance().await;
    let code = issue(&pool, "dev", "aci-1", req, "web-e2e")
        .await
        .unwrap()
        .unwrap();
    let h = code_hash("dev", "aci-1", &code);
    assert_eq!(
        start_redemption(&pool, "dev", "aci-1", &h, "dm", true, false)
            .await
            .unwrap(),
        Step1::Refused(req, RefuseReason::RequesterIneligible)
    );
    let attempts: i16 = sqlx::query_scalar("SELECT attempts FROM link_code")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        attempts, 1,
        "attempts increment only on a matched-but-failed redemption"
    );
    for _ in 0..4 {
        let _ = start_redemption(&pool, "dev", "aci-1", &h, "dm", true, false)
            .await
            .unwrap();
    }
    assert_eq!(
        start_redemption(&pool, "dev", "aci-1", &h, "dm", true, true)
            .await
            .unwrap(),
        Step1::NoMatch,
        "5 failed attempts kill the code"
    );
}

#[tokio::test]
async fn confirm_links_once_within_the_window_in_the_same_conversation_and_pins_the_fingerprint() {
    let (pool, _g, req) = pool_with_instance().await;
    let code = issue(&pool, "dev", "aci-1", req, "web-e2e")
        .await
        .unwrap()
        .unwrap();
    let h = code_hash("dev", "aci-1", &code);
    assert_eq!(
        confirm(&pool, "dev", "aci-1", "dm-1", Some("fp"))
            .await
            .unwrap(),
        Step2::NoPending,
        "YES with nothing pending is nothing"
    );
    assert!(matches!(
        start_redemption(&pool, "dev", "aci-1", &h, "dm-1", true, true)
            .await
            .unwrap(),
        Step1::Prompt(_)
    ));
    assert_eq!(
        pending_requester(&pool, "dev", "aci-1", "dm-1")
            .await
            .unwrap(),
        Some(req)
    );
    assert_eq!(
        pending_requester(&pool, "dev", "aci-1", "other-conv")
            .await
            .unwrap(),
        None,
        "pending is per conversation"
    );
    assert_eq!(
        confirm(&pool, "dev", "aci-1", "other-conv", Some("fp"))
            .await
            .unwrap(),
        Step2::NoPending
    );
    // Concurrent double YES: exactly one wins.
    let (p1, p2) = (pool.clone(), pool.clone());
    let a = tokio::spawn(async move {
        confirm(&p1, "dev", "aci-1", "dm-1", Some("fp"))
            .await
            .unwrap()
    });
    let b = tokio::spawn(async move {
        confirm(&p2, "dev", "aci-1", "dm-1", Some("fp"))
            .await
            .unwrap()
    });
    let mut got = [a.await.unwrap(), b.await.unwrap()];
    got.sort_by_key(|s| format!("{s:?}"));
    assert_eq!(
        got,
        [
            Step2::Linked {
                requester: req,
                refresh: false
            },
            Step2::NoPending
        ]
    );
    let (owner, fp): (Uuid, Option<String>) = sqlx::query_as("SELECT user_id, fingerprint FROM identity WHERE provider = 'channel:dev' AND subject = 'aci-1'").fetch_one(&pool).await.unwrap();
    assert_eq!((owner, fp.as_deref()), (req, Some("fp")));
}

#[tokio::test]
async fn the_consent_window_lapses_and_a_disabled_requester_cannot_be_confirmed_and_refresh_replaces_the_row(
) {
    let (pool, _g, req) = pool_with_instance().await;
    let code = issue(&pool, "dev", "aci-1", req, "web-e2e")
        .await
        .unwrap()
        .unwrap();
    let h = code_hash("dev", "aci-1", &code);
    assert!(matches!(
        start_redemption(&pool, "dev", "aci-1", &h, "dm", true, true)
            .await
            .unwrap(),
        Step1::Prompt(_)
    ));
    sqlx::query("UPDATE link_code SET matched_at = now() - interval '121 seconds'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        confirm(&pool, "dev", "aci-1", "dm", None).await.unwrap(),
        Step2::NoPending,
        "lapsed after 2 minutes"
    );
    // Disabled requester: step 2 re-checks in SQL.
    let c2 = issue(&pool, "dev", "aci-2", req, "web-e2e")
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        start_redemption(
            &pool,
            "dev",
            "aci-2",
            &code_hash("dev", "aci-2", &c2),
            "dm",
            true,
            true
        )
        .await
        .unwrap(),
        Step1::Prompt(_)
    ));
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(req)
        .execute(&pool)
        .await
        .unwrap();
    assert!(
        matches!(
            confirm(&pool, "dev", "aci-2", "dm", None).await.unwrap(),
            Step2::NoPending | Step2::Refused(_)
        ),
        "a disabled requester cannot link a device"
    );
    let linked: i64 = sqlx::query_scalar("SELECT count(*) FROM identity WHERE subject = 'aci-2'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(linked, 0);
    // Refresh: a flagged row owned by the requester is refreshed (flag cleared, fingerprint replaced), not duplicated.
    sqlx::query(r#"UPDATE "user" SET status = 'active' WHERE id = $1"#)
        .bind(req)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO identity (provider, subject, user_id, fingerprint, needs_relink) VALUES ('channel:dev', 'aci-3', $1, 'old', true)").bind(req).execute(&pool).await.unwrap();
    let c3 = issue(&pool, "dev", "aci-3", req, "web-e2e")
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        start_redemption(
            &pool,
            "dev",
            "aci-3",
            &code_hash("dev", "aci-3", &c3),
            "dm",
            true,
            true
        )
        .await
        .unwrap(),
        Step1::Prompt(_)
    ));
    assert_eq!(
        confirm(&pool, "dev", "aci-3", "dm", Some("new"))
            .await
            .unwrap(),
        Step2::Linked {
            requester: req,
            refresh: true
        }
    );
    let (fp, nr): (Option<String>, bool) =
        sqlx::query_as("SELECT fingerprint, needs_relink FROM identity WHERE subject = 'aci-3'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!((fp.as_deref(), nr), (Some("new"), false));
}

#[tokio::test]
async fn prune_deletes_rows_expired_or_used_over_24_hours_ago_and_keeps_the_rest() {
    let (pool, _g, req) = pool_with_instance().await;
    for i in 0..3 {
        issue(&pool, "dev", &format!("aci-{i}"), req, "web-e2e")
            .await
            .unwrap()
            .unwrap();
    }
    sqlx::query("UPDATE link_code SET expires_at = now() - interval '25 hours' WHERE target_native_identity = 'aci-0'").execute(&pool).await.unwrap();
    sqlx::query("UPDATE link_code SET used_at = now() - interval '25 hours' WHERE target_native_identity = 'aci-1'").execute(&pool).await.unwrap();
    assert_eq!(prune(&pool).await.unwrap(), 2);
    let left: Vec<String> = sqlx::query_scalar("SELECT target_native_identity FROM link_code")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(
        left,
        ["aci-2"],
        "a live, recent row stays (it also counts toward the issuance rate limit)"
    );
}

#[tokio::test]
async fn peek_requester_sees_only_a_live_unmatched_code_for_the_declared_target() {
    let (pool, _g, req) = pool_with_instance().await;
    let code = issue(&pool, "dev", "aci-1", req, "web-e2e")
        .await
        .unwrap()
        .unwrap();
    let h = code_hash("dev", "aci-1", &code);
    assert_eq!(
        peek_requester(&pool, "dev", "aci-1", &h).await.unwrap(),
        Some(req),
        "live and unmatched"
    );
    assert_eq!(
        peek_requester(&pool, "dev", "aci-2", &h).await.unwrap(),
        None,
        "another target"
    );
    assert_eq!(
        peek_requester(
            &pool,
            "dev",
            "aci-1",
            &code_hash("dev", "aci-1", "WRONGWRONG00")
        )
        .await
        .unwrap(),
        None,
        "wrong hash"
    );
    assert!(matches!(
        start_redemption(&pool, "dev", "aci-1", &h, "dm", true, true)
            .await
            .unwrap(),
        Step1::Prompt(_)
    ));
    assert_eq!(
        peek_requester(&pool, "dev", "aci-1", &h).await.unwrap(),
        None,
        "after a prompt the code is matched, no longer peekable"
    );
    let c2 = issue(&pool, "dev", "aci-3", req, "web-e2e")
        .await
        .unwrap()
        .unwrap();
    let h2 = code_hash("dev", "aci-3", &c2);
    sqlx::query("UPDATE link_code SET used_at = now() WHERE target_native_identity = 'aci-3'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        peek_requester(&pool, "dev", "aci-3", &h2).await.unwrap(),
        None,
        "burned"
    );
    sqlx::query("UPDATE link_code SET used_at = NULL, expires_at = now() - interval '1 second' WHERE target_native_identity = 'aci-3'").execute(&pool).await.unwrap();
    assert_eq!(
        peek_requester(&pool, "dev", "aci-3", &h2).await.unwrap(),
        None,
        "expired"
    );
}

#[tokio::test]
async fn a_refused_confirm_burns_the_code_and_a_lapsed_prompt_is_taken_exactly_once() {
    let (pool, _g, req) = pool_with_instance().await;
    let other: Uuid =
        sqlx::query_scalar(r#"INSERT INTO "user" (username) VALUES ('other') RETURNING id"#)
            .fetch_one(&pool)
            .await
            .unwrap();
    let code = issue(&pool, "dev", "aci-1", req, "web-e2e")
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        start_redemption(
            &pool,
            "dev",
            "aci-1",
            &code_hash("dev", "aci-1", &code),
            "dm",
            true,
            true
        )
        .await
        .unwrap(),
        Step1::Prompt(_)
    ));
    sqlx::query(
        "INSERT INTO identity (provider, subject, user_id) VALUES ('channel:dev', 'aci-1', $1)",
    )
    .bind(other)
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(
        confirm(&pool, "dev", "aci-1", "dm", None).await.unwrap(),
        Step2::Refused(req)
    );
    let used: bool = sqlx::query_scalar("SELECT used_at IS NOT NULL FROM link_code")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(used, "burned, not left matched");
    // take_lapsed: nothing while fresh; once after the window; never twice.
    let c2 = issue(&pool, "dev", "aci-2", req, "web-e2e")
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        start_redemption(
            &pool,
            "dev",
            "aci-2",
            &code_hash("dev", "aci-2", &c2),
            "dm",
            true,
            true
        )
        .await
        .unwrap(),
        Step1::Prompt(_)
    ));
    assert_eq!(
        take_lapsed(&pool, "dev", "aci-2", "dm").await.unwrap(),
        None,
        "still fresh"
    );
    sqlx::query("UPDATE link_code SET matched_at = now() - interval '121 seconds' WHERE target_native_identity = 'aci-2'").execute(&pool).await.unwrap();
    assert_eq!(
        take_lapsed(&pool, "dev", "aci-2", "dm").await.unwrap(),
        Some(req)
    );
    assert_eq!(
        take_lapsed(&pool, "dev", "aci-2", "dm").await.unwrap(),
        None,
        "once per code"
    );
    // burn_pending and caps_exceeded.
    let c3 = issue(&pool, "dev", "aci-3", req, "web-e2e")
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        start_redemption(
            &pool,
            "dev",
            "aci-3",
            &code_hash("dev", "aci-3", &c3),
            "dm",
            true,
            true
        )
        .await
        .unwrap(),
        Step1::Prompt(_)
    ));
    assert!(!burn_pending(&pool, "dev", "aci-3", "other-conv")
        .await
        .unwrap());
    assert!(burn_pending(&pool, "dev", "aci-3", "dm").await.unwrap());
    assert_eq!(caps_exceeded(&pool, req).await.unwrap(), None);
}

#[tokio::test]
async fn two_concurrent_confirms_link_exactly_once_and_the_sweep_takes_a_lapsed_code_once() {
    let (pool, _g, req) = pool_with_instance().await;
    let code = issue(&pool, "dev", "aci-1", req, "web-e2e")
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        start_redemption(
            &pool,
            "dev",
            "aci-1",
            &code_hash("dev", "aci-1", &code),
            "dm",
            true,
            true
        )
        .await
        .unwrap(),
        Step1::Prompt(_)
    ));
    let (a, b) = tokio::join!(
        confirm(&pool, "dev", "aci-1", "dm", Some("fp")),
        confirm(&pool, "dev", "aci-1", "dm", Some("fp"))
    );
    let mut got = [format!("{:?}", a.unwrap()), format!("{:?}", b.unwrap())];
    got.sort();
    assert_eq!(
        got,
        [
            format!(
                "{:?}",
                Step2::Linked {
                    requester: req,
                    refresh: false
                }
            ),
            format!("{:?}", Step2::NoPending)
        ]
    );
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM identity WHERE subject = 'aci-1'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(n, 1);
    // Sweep: a used code is never reported; a lapsed one exactly once.
    sqlx::query("UPDATE link_code SET matched_at = now() - interval '200 seconds'")
        .execute(&pool)
        .await
        .unwrap();
    assert!(
        take_all_lapsed(&pool).await.unwrap().is_empty(),
        "a used code is not lapsed"
    );
    let c2 = issue(&pool, "dev", "aci-2", req, "web-e2e")
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        start_redemption(
            &pool,
            "dev",
            "aci-2",
            &code_hash("dev", "aci-2", &c2),
            "dm",
            true,
            true
        )
        .await
        .unwrap(),
        Step1::Prompt(_)
    ));
    sqlx::query("UPDATE link_code SET matched_at = now() - interval '200 seconds' WHERE target_native_identity = 'aci-2'").execute(&pool).await.unwrap();
    assert_eq!(
        take_all_lapsed(&pool).await.unwrap(),
        vec![(req, "dev".to_string())]
    );
    assert!(take_all_lapsed(&pool).await.unwrap().is_empty());
}

/// R11: the pending twin of the disabled-requester refusal. A requester who goes `pending` after `start_redemption`
/// cannot be confirmed and no `identity` row appears; the same flow for an active requester links (control).
#[tokio::test]
async fn a_pending_requester_cannot_be_confirmed() {
    let (pool, _g, req) = pool_with_instance().await;
    for (subject, make_pending) in [("aci-ok", false), ("aci-pending", true)] {
        let code = issue(&pool, "dev", subject, req, "web-e2e")
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            start_redemption(
                &pool,
                "dev",
                subject,
                &code_hash("dev", subject, &code),
                "dm",
                true,
                true
            )
            .await
            .unwrap(),
            Step1::Prompt(_)
        ));
        if make_pending {
            sqlx::query(r#"UPDATE "user" SET status = 'pending' WHERE id = $1"#)
                .bind(req)
                .execute(&pool)
                .await
                .unwrap();
        }
        let step = confirm(&pool, "dev", subject, "dm", Some("fp")).await.unwrap();
        let linked: i64 = sqlx::query_scalar("SELECT count(*) FROM identity WHERE subject = $1")
            .bind(subject)
            .fetch_one(&pool)
            .await
            .unwrap();
        if make_pending {
            // `confirm`'s consuming UPDATE requires an active human requester, so it matches no row at all.
            assert_eq!(
                step,
                Step2::NoPending,
                "a pending requester cannot link a device"
            );
            assert_eq!(linked, 0);
        } else {
            assert!(matches!(step, Step2::Linked { .. }), "control: {step:?}");
            assert_eq!(linked, 1, "control: the identity row is visible to this query");
        }
    }
}
