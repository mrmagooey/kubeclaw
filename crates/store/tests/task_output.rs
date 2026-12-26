//! Chunked task output (docs/specs/2026-10-30-v2-task-progress-and-output.md 4.3, 4.6, 4.8, 4.9): staging with a conditional UPDATE,
//! finish (assemble, UTF-8, blob, audit), the status sweep, the orphan-sweep exemption and erasure.
use kubeclaw_store::attachment;
use kubeclaw_store::attachment_handle;
use kubeclaw_store::conversation::{erase, load_or_create_conversation, ConversationId};
use kubeclaw_store::principal_erase::erase_principal_rows;
use kubeclaw_store::task::{self, CompleteOutcome, CreateOutcome, InjectOutcome, NewTask, OutputFlip, TaskId};
use kubeclaw_store::task_output::{self as out, FinishOutcome, StageOutcome};
use kubeclaw_store::PrincipalId;
use kubeclaw_test_support::fixtures::{insert_channel, insert_user};
use serde_json::json;
use sha2::Digest;
use sqlx::PgPool;

const CAP: i64 = 32 * 1024 * 1024;

struct World {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    principal: PrincipalId,
    conv: ConversationId,
}

async fn world() -> World {
    let (pool, g) =
        kubeclaw_test_support::fresh_db_with(sqlx::postgres::PgPoolOptions::new().max_connections(8)).await;
    let principal = PrincipalId(insert_user(&pool, "alice", None, "active").await);
    insert_channel(&pool, "chan-1", "none").await;
    let conv = load_or_create_conversation(&pool, "chan-1", "c1").await.unwrap();
    World { pool, _g: g, principal, conv }
}

/// A running JOB row of tool `tool`, exactly as the start sequence writes it.
async fn job(w: &World, tool: &str) -> TaskId {
    let id = uuid::Uuid::new_v4();
    let ext = task::job_external_id(id);
    match task::create_task(
        &w.pool,
        &NewTask {
            scope_from: None,
            budget: None,
            max_running_per_principal: kubeclaw_store::task::MAX_RUNNING_TASKS_PER_PRINCIPAL,
            chain_depth: 0,
            source: "job",
            id: Some(id),
            global_cap: Some(1000),
            capability: tool,
            external_id: &ext,
            principal: w.principal,
            channel_instance: "chan-1",
            conversation_ref: "c1",
            conversation_id: w.conv.0,
            origin_turn_id: "t1",
            description: "background tool x",
            deadline_seconds: 3600,
            refuse: None,
            origin_tool: None,
            parent: None,
        },
    )
    .await
    .unwrap()
    {
        CreateOutcome::Created(r) => r.id,
        other => panic!("{other:?}"),
    }
}

async fn stage(w: &World, id: TaskId, offset: i64, body: &[u8]) -> StageOutcome {
    out::stage_chunk(&w.pool, id, offset, body, CAP).await.unwrap()
}

async fn scalar<T>(pool: &PgPool, sql: &str) -> T
where
    T: Send + Unpin + for<'r> sqlx::Decode<'r, sqlx::Postgres> + sqlx::Type<sqlx::Postgres>,
{
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

fn sha(bytes: &[u8]) -> String {
    format!("{:x}", sha2::Sha256::digest(bytes))
}

async fn end_with(w: &World, id: TaskId, status: &str) {
    // A terminal status without going through complete_task (the CHECKs of 0029 decide the other columns).
    let (is_error, preview): (Option<bool>, Option<&str>) = match status {
        "completed" => (Some(false), Some("ok")),
        "failed" => (Some(true), Some("boom")),
        _ => (None, None),
    };
    sqlx::query(
        "UPDATE task SET status = $2::text, ended_at = now(), \
                delivery_status = CASE WHEN $2::text = 'cancelled' THEN 'none' ELSE 'pending' END, \
                next_attempt_at = CASE WHEN $2::text = 'cancelled' THEN NULL ELSE now() END, \
                result_is_error = $3, result_preview = $4, \
                cancelled_by = CASE WHEN $2::text = 'cancelled' THEN 'system:test' END, \
                cancel_reason = CASE WHEN $2::text = 'cancelled' THEN 'cancelled' END WHERE id = $1",
    )
    .bind(id.0)
    .bind(status)
    .bind(is_error)
    .bind(preview)
    .execute(&w.pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn in_order_chunks_assemble_to_one_text_plain_blob_of_the_tasks_instance_with_one_audit_row() {
    let w = world().await;
    let id = job(&w, "scan").await;
    let (a, b) = (vec![b'a'; 3 * 1024 * 1024], vec![b'b'; 1024 * 1024 + 7]);
    assert_eq!(stage(&w, id, 0, &a).await, StageOutcome::Staged { size: a.len() as i64 });
    assert_eq!(stage(&w, id, a.len() as i64, &b).await, StageOutcome::Staged { size: (a.len() + b.len()) as i64 });
    let want: Vec<u8> = [a.clone(), b.clone()].concat();
    let done = out::finish_output(&w.pool, id).await.unwrap();
    assert_eq!(done, FinishOutcome::Finished { size: want.len() as i64, sha256: sha(&want) });
    let (mime, size, bytes): (String, i64, Vec<u8>) =
        sqlx::query_as("SELECT mime, size, bytes FROM blob WHERE channel_instance_id = 'chan-1' AND sha256 = $1")
            .bind(sha(&want))
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!((mime.as_str(), size), ("text/plain", want.len() as i64));
    assert_eq!(bytes, want);
    let (staged, s, n): (i64, Option<String>, Option<i64>) =
        sqlx::query_as("SELECT output_staged, output_sha256, output_size FROM task WHERE id = $1")
            .bind(id.0)
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!((staged, s, n), (0, Some(sha(&want)), Some(want.len() as i64)));
    assert_eq!(scalar::<i64>(&w.pool, "SELECT count(*) FROM task_output_chunk").await, 0, "chunks deleted");
    let audit: Vec<(String, String, String, String)> = sqlx::query_as(
        "SELECT resource, verdict, reason, via FROM authz_audit WHERE reason LIKE 'task output finished%'",
    )
    .fetch_all(&w.pool)
    .await
    .unwrap();
    assert_eq!(
        audit,
        vec![(
            format!("task:{}", id.0),
            "allow".into(),
            format!("task output finished: {} bytes", want.len()),
            "tool:scan".into()
        )]
    );
    // The same bytes from another task dedupe on (instance, sha256): one blob row, refreshed clock.
    let id2 = job(&w, "scan").await;
    stage(&w, id2, 0, &a).await;
    stage(&w, id2, a.len() as i64, &b).await;
    out::finish_output(&w.pool, id2).await.unwrap();
    assert_eq!(scalar::<i64>(&w.pool, "SELECT count(*) FROM blob").await, 1);
}

#[tokio::test]
async fn offset_mismatch_reports_the_staged_size_a_lost_response_resumes_and_a_repeat_stores_nothing_twice() {
    let w = world().await;
    let id = job(&w, "scan").await;
    assert_eq!(stage(&w, id, 0, b"hello ").await, StageOutcome::Staged { size: 6 });
    // The Job lost the response of the chunk above and sends it again: a mismatch that names the real size.
    assert_eq!(stage(&w, id, 0, b"hello ").await, StageOutcome::OffsetMismatch { size: 6 });
    assert_eq!(stage(&w, id, 99, b"x").await, StageOutcome::OffsetMismatch { size: 6 }, "a gap is a mismatch too");
    assert_eq!(stage(&w, id, 6, b"world").await, StageOutcome::Staged { size: 11 }, "resume at size");
    assert_eq!(scalar::<i64>(&w.pool, "SELECT count(*) FROM task_output_chunk").await, 2, "nothing stored by the refusals");
    assert!(matches!(
        out::finish_output(&w.pool, id).await.unwrap(),
        FinishOutcome::Finished { size: 11, .. }
    ));
    assert_eq!(stage(&w, id, 11, b"x").await, StageOutcome::AlreadyFinished, "a chunk after finish");
    assert_eq!(out::finish_output(&w.pool, id).await.unwrap(), FinishOutcome::AlreadyFinished, "a second finish");
}

#[tokio::test]
async fn over_the_cap_is_too_large_with_nothing_stored_and_the_boundary_is_exact() {
    let w = world().await;
    let id = job(&w, "scan").await;
    assert_eq!(out::stage_chunk(&w.pool, id, 0, &[b'x'; 10], 10).await.unwrap(), StageOutcome::Staged { size: 10 }, "exactly the cap");
    assert_eq!(out::stage_chunk(&w.pool, id, 10, b"y", 10).await.unwrap(), StageOutcome::TooLarge, "one byte over");
    assert_eq!(scalar::<i64>(&w.pool, "SELECT output_staged FROM task").await, 10);
    assert_eq!(scalar::<i64>(&w.pool, "SELECT count(*) FROM task_output_chunk").await, 1);
    assert!(out::stage_chunk(&w.pool, id, 10, b"", 10).await.is_err(), "an empty body is a caller bug");
    assert!(out::stage_chunk(&w.pool, id, 10, &vec![0u8; out::OUTPUT_CHUNK_MAX_BYTES + 1], i64::MAX / 2).await.is_err());
}

#[tokio::test]
async fn a_chunk_after_the_task_ended_or_past_its_deadline_is_not_running() {
    let w = world().await;
    for status in ["completed", "failed", "cancelled"] {
        let id = job(&w, "scan").await;
        stage(&w, id, 0, b"abc").await;
        end_with(&w, id, status).await;
        assert_eq!(stage(&w, id, 3, b"def").await, StageOutcome::NotRunning, "{status}");
        assert_eq!(out::finish_output(&w.pool, id).await.unwrap(), FinishOutcome::NotRunning, "{status}");
    }
    // Past the deadline but not yet swept: the database clock refuses, the row is NOT transitioned here.
    let id = job(&w, "scan").await;
    stage(&w, id, 0, b"abc").await;
    sqlx::query("UPDATE task SET deadline_at = now() - interval '1 second' WHERE id = $1").bind(id.0).execute(&w.pool).await.unwrap();
    assert_eq!(stage(&w, id, 3, b"def").await, StageOutcome::NotRunning);
    assert_eq!(out::finish_output(&w.pool, id).await.unwrap(), FinishOutcome::NotRunning);
    assert_eq!(scalar::<String>(&w.pool, &format!("SELECT status FROM task WHERE id = '{}'", id.0)).await, "running");
    // an unknown id
    assert_eq!(stage(&w, TaskId(uuid::Uuid::new_v4()), 0, b"x").await, StageOutcome::NotRunning);
    // positive control: a fresh running job still stages
    let ok = job(&w, "scan").await;
    assert_eq!(stage(&w, ok, 0, b"x").await, StageOutcome::Staged { size: 1 });
}

#[tokio::test]
async fn two_chunks_at_the_same_offset_one_wins() {
    let w = world().await;
    let id = job(&w, "scan").await;
    let handles: Vec<_> = (0..8)
        .map(|i| {
            let pool = w.pool.clone();
            tokio::spawn(async move { out::stage_chunk(&pool, id, 0, format!("chunk-{i}").as_bytes(), CAP).await.unwrap() })
        })
        .collect();
    let mut staged = 0;
    let mut mismatched = 0;
    for h in handles {
        match h.await.unwrap() {
            StageOutcome::Staged { .. } => staged += 1,
            StageOutcome::OffsetMismatch { .. } => mismatched += 1,
            other => panic!("{other:?}"),
        }
    }
    assert_eq!((staged, mismatched), (1, 7));
    assert_eq!(scalar::<i64>(&w.pool, "SELECT count(*) FROM task_output_chunk").await, 1);
}

#[tokio::test]
async fn two_concurrent_finishes_one_wins_and_the_other_is_already_finished() {
    let w = world().await;
    let id = job(&w, "scan").await;
    stage(&w, id, 0, b"some output\n").await;
    let handles: Vec<_> = (0..4)
        .map(|_| {
            let pool = w.pool.clone();
            tokio::spawn(async move { out::finish_output(&pool, id).await.unwrap() })
        })
        .collect();
    let mut finished = 0;
    let mut already = 0;
    for h in handles {
        match h.await.unwrap() {
            FinishOutcome::Finished { .. } => finished += 1,
            FinishOutcome::AlreadyFinished => already += 1,
            other => panic!("{other:?}"),
        }
    }
    assert_eq!((finished, already), (1, 3));
    assert_eq!(scalar::<i64>(&w.pool, "SELECT count(*) FROM authz_audit WHERE reason LIKE 'task output finished%'").await, 1);
}

#[tokio::test]
async fn empty_output_and_not_utf8_reset_staging_so_the_job_can_start_again() {
    let w = world().await;
    let id = job(&w, "scan").await;
    assert_eq!(out::finish_output(&w.pool, id).await.unwrap(), FinishOutcome::Empty, "nothing staged");
    // 0xC3 starts a two-byte character; the file ends mid-character.
    stage(&w, id, 0, &[b'o', b'k', 0xC3]).await;
    assert_eq!(out::finish_output(&w.pool, id).await.unwrap(), FinishOutcome::NotUtf8);
    assert_eq!(scalar::<i64>(&w.pool, "SELECT output_staged FROM task").await, 0, "staging reset");
    assert_eq!(scalar::<i64>(&w.pool, "SELECT count(*) FROM task_output_chunk").await, 0);
    assert_eq!(scalar::<i64>(&w.pool, "SELECT count(*) FROM blob").await, 0, "no blob for invalid text");
    // restart from offset 0 succeeds (positive control for the reset)
    assert_eq!(stage(&w, id, 0, b"ok").await, StageOutcome::Staged { size: 2 });
    assert!(matches!(out::finish_output(&w.pool, id).await.unwrap(), FinishOutcome::Finished { size: 2, .. }));
}

#[tokio::test]
async fn a_multibyte_character_split_across_two_chunks_assembles_and_a_split_at_the_end_is_not_utf8_and_restartable() {
    let w = world().await;
    let id = job(&w, "scan").await;
    let euro = "\u{20ac}".as_bytes(); // 3 bytes: E2 82 AC
    let emoji = "\u{1F600}".as_bytes(); // 4 bytes
    stage(&w, id, 0, &[b'a', euro[0], euro[1]]).await;
    stage(&w, id, 3, &[euro[2], emoji[0]]).await;
    stage(&w, id, 5, &emoji[1..]).await;
    let want = format!("a\u{20ac}\u{1F600}");
    assert_eq!(
        out::finish_output(&w.pool, id).await.unwrap(),
        FinishOutcome::Finished { size: want.len() as i64, sha256: sha(want.as_bytes()) },
        "characters cut at every chunk boundary reassemble"
    );
    let id2 = job(&w, "scan").await;
    stage(&w, id2, 0, &[b'a', euro[0], euro[1]]).await; // the last chunk ends mid-character
    assert_eq!(out::finish_output(&w.pool, id2).await.unwrap(), FinishOutcome::NotUtf8);
    assert_eq!(stage(&w, id2, 0, b"a").await, StageOutcome::Staged { size: 1 }, "restartable from 0");
}

#[tokio::test]
async fn finish_refuses_chunk_rows_that_do_not_add_up_and_changes_nothing() {
    let w = world().await;
    let id = job(&w, "scan").await;
    stage(&w, id, 0, b"abc").await;
    stage(&w, id, 3, b"def").await;
    sqlx::query("DELETE FROM task_output_chunk WHERE seq = 3").execute(&w.pool).await.unwrap(); // a hand edit
    assert!(out::finish_output(&w.pool, id).await.is_err(), "sum differs from output_staged");
    assert_eq!(scalar::<i64>(&w.pool, "SELECT count(*) FROM blob").await, 0);
    assert_eq!(scalar::<i64>(&w.pool, "SELECT output_staged FROM task").await, 6, "the failed finish rolled back");
    assert_eq!(scalar::<i64>(&w.pool, "SELECT count(*) FROM authz_audit WHERE reason LIKE 'task output finished%'").await, 0);
}

#[tokio::test]
async fn load_output_returns_only_a_finished_output_of_a_pending_row() {
    let w = world().await;
    let id = job(&w, "scan").await;
    stage(&w, id, 0, b"x").await;
    let fin = out::finish_output(&w.pool, id).await.unwrap();
    assert!(out::load_output(&w.pool, id).await.unwrap().is_none(), "a running row has delivery none");
    end_with(&w, id, "completed").await;
    let FinishOutcome::Finished { size, sha256 } = fin else { panic!() };
    assert_eq!(out::load_output(&w.pool, id).await.unwrap(), Some(out::PendingOutput { sha256, size }));
    let plain = job(&w, "scan").await;
    end_with(&w, plain, "completed").await;
    assert!(out::load_output(&w.pool, plain).await.unwrap().is_none());
}

#[tokio::test]
async fn fetch_blob_prefix_reads_only_the_prefix_and_reports_the_stored_mime() {
    let w = world().await;
    let big = vec![b'z'; 200_000];
    attachment::insert_blob(&w.pool, "chan-1", &sha(&big), "text/plain", 200_000, &big).await.unwrap();
    let p = attachment::fetch_blob_prefix(&w.pool, "chan-1", &sha(&big), 64_000).await.unwrap().unwrap();
    assert_eq!((p.mime.as_str(), p.bytes.len()), ("text/plain", 64_000));
    let small = attachment::fetch_blob_prefix(&w.pool, "chan-1", &sha(&big), 1_000_000).await.unwrap().unwrap();
    assert_eq!(small.bytes.len(), 200_000);
    assert!(attachment::fetch_blob_prefix(&w.pool, "chan-1", &"0".repeat(64), 10).await.unwrap().is_none());
    assert!(attachment::fetch_blob_prefix(&w.pool, "other", &sha(&big), 10).await.unwrap().is_none(), "scoped by instance");
}

#[tokio::test]
async fn the_status_sweep_drops_chunks_of_ended_tasks_clears_cancelled_outputs_and_never_touches_a_running_one() {
    let w = world().await;
    let running = job(&w, "scan").await;
    stage(&w, running, 0, b"live").await;
    let mut ended = Vec::new();
    for status in ["completed", "failed", "cancelled", "timed_out"] {
        let id = job(&w, "scan").await;
        stage(&w, id, 0, b"partial").await;
        if status == "failed" {
            stage(&w, id, 7, b" and more").await; // P19: a 2-chunk task, so chunk rows and tasks are told apart
        }
        end_with(&w, id, status).await;
        ended.push(id);
    }
    // a cancelled task that FINISHED an output before it was cancelled
    let fin = job(&w, "scan").await;
    stage(&w, fin, 0, b"report").await;
    out::finish_output(&w.pool, fin).await.unwrap();
    end_with(&w, fin, "cancelled").await;
    // a completed task with a finished output keeps it (delivery clears it)
    let keep = job(&w, "scan").await;
    stage(&w, keep, 0, b"keep").await;
    out::finish_output(&w.pool, keep).await.unwrap();
    end_with(&w, keep, "completed").await;

    let counts = out::sweep_task_output(&w.pool, 100).await.unwrap();
    assert_eq!(counts, out::SweepCounts { chunks_dropped: 5, outputs_cleared: 1 }, "4 ended tasks, 5 chunk rows (one task staged two)");
    for id in &ended {
        let (staged, chunks): (i64, i64) = sqlx::query_as(
            "SELECT output_staged, (SELECT count(*) FROM task_output_chunk WHERE task_id = $1) FROM task WHERE id = $1",
        )
        .bind(id.0)
        .fetch_one(&w.pool)
        .await
        .unwrap();
        assert_eq!((staged, chunks), (0, 0));
    }
    let live: (i64, i64) = sqlx::query_as(
        "SELECT output_staged, (SELECT count(*) FROM task_output_chunk WHERE task_id = $1) FROM task WHERE id = $1",
    )
    .bind(running.0)
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert_eq!(live, (4, 1), "a RUNNING task's chunks are untouched (positive control)");
    assert!(scalar::<Option<String>>(&w.pool, &format!("SELECT output_sha256 FROM task WHERE id = '{}'", fin.0)).await.is_none(), "cancelled output cleared");
    assert!(scalar::<Option<String>>(&w.pool, &format!("SELECT output_sha256 FROM task WHERE id = '{}'", keep.0)).await.is_some(), "completed output kept");
    assert_eq!(out::sweep_task_output(&w.pool, 100).await.unwrap(), out::SweepCounts::default(), "idempotent");
}

#[tokio::test]
async fn the_sweep_batch_limit_applies_and_the_sweep_query_is_served_by_the_partial_index() {
    let w = world().await;
    for _ in 0..5 {
        let id = job(&w, "scan").await;
        stage(&w, id, 0, b"p").await;
        stage(&w, id, 1, b"q").await; // two chunk rows per task: the count is chunk rows, the limit is tasks (P19)
        end_with(&w, id, "failed").await;
    }
    assert_eq!(out::sweep_task_output(&w.pool, 2).await.unwrap().chunks_dropped, 4, "limit 2 = two tasks = four chunk rows");
    assert_eq!(out::sweep_task_output(&w.pool, 100).await.unwrap().chunks_dropped, 6, "the other three tasks");
    // EXPLAIN: with seq scans off the planner must pick task_output_cleanup_idx for the chunk sweep.
    let mut conn = w.pool.acquire().await.unwrap();
    sqlx::query("SET enable_seqscan = off").execute(&mut *conn).await.unwrap();
    let plan: Vec<(String,)> = sqlx::query_as(&format!("EXPLAIN {}", out::sweep_chunks_sql(100))).fetch_all(&mut *conn).await.unwrap();
    let plan = plan.into_iter().map(|r| r.0).collect::<Vec<_>>().join("\n");
    assert!(plan.contains("task_output_cleanup_idx"), "{plan}");
}

#[tokio::test]
async fn an_undeliverable_or_refused_row_loses_its_finished_output_but_leaves_staged_chunks_to_the_sweep() {
    let w = world().await;
    for (verb, mark) in [("undeliverable", true), ("refused", false)] {
        let id = job(&w, "scan").await;
        stage(&w, id, 0, b"report").await;
        out::finish_output(&w.pool, id).await.unwrap();
        // a second, unfinished upload attempt is not possible after finish; stage a different row's chunks for the leak check
        end_with(&w, id, "completed").await;
        assert!(if mark { task::mark_undeliverable(&w.pool, id, "gone").await.unwrap() } else { task::mark_refused(&w.pool, id, "no").await.unwrap() }, "{verb}");
        let sha_after: Option<String> = scalar(&w.pool, &format!("SELECT output_sha256 FROM task WHERE id = '{}'", id.0)).await;
        assert!(sha_after.is_none(), "{verb}: the finished output is cleared");
    }
    let leaky = job(&w, "scan").await;
    stage(&w, leaky, 0, b"partial").await;
    end_with(&w, leaky, "completed").await;
    assert!(task::mark_undeliverable(&w.pool, leaky, "gone").await.unwrap());
    assert_eq!(scalar::<i64>(&w.pool, &format!("SELECT output_staged FROM task WHERE id = '{}'", leaky.0)).await, 7, "output_staged is left for the sweep");
    assert_eq!(out::sweep_task_output(&w.pool, 100).await.unwrap().chunks_dropped, 1, "so the sweep still drops its chunks");
    assert_eq!(scalar::<i64>(&w.pool, "SELECT count(*) FROM task_output_chunk").await, 0);
}

#[tokio::test]
async fn the_orphan_sweep_keeps_a_pending_output_and_reclaims_a_cleared_one_past_the_grace() {
    let w = world().await;
    let id = job(&w, "scan").await;
    stage(&w, id, 0, b"report").await;
    let FinishOutcome::Finished { sha256, .. } = out::finish_output(&w.pool, id).await.unwrap() else { panic!() };
    sqlx::query("UPDATE blob SET created_at = now() - interval '2 hours'").execute(&w.pool).await.unwrap();
    // a stray blob of the same age is the positive control: the sweep does run and does delete
    let stray = b"stray bytes".to_vec();
    attachment::insert_blob(&w.pool, "chan-1", &sha(&stray), "text/plain", stray.len() as i64, &stray).await.unwrap();
    sqlx::query("UPDATE blob SET created_at = now() - interval '2 hours' WHERE sha256 = $1").bind(sha(&stray)).execute(&w.pool).await.unwrap();
    assert_eq!(attachment::sweep_orphaned_blobs(&w.pool).await.unwrap(), 1, "only the stray");
    let present = |s: String| {
        let pool = w.pool.clone();
        async move { sqlx::query_scalar::<_, i64>("SELECT count(*) FROM blob WHERE sha256 = $1").bind(s).fetch_one(&pool).await.unwrap() }
    };
    assert_eq!(present(sha256.clone()).await, 1, "a running task's finished output survives");
    end_with(&w, id, "completed").await;
    assert_eq!(attachment::sweep_orphaned_blobs(&w.pool).await.unwrap(), 0, "and so does a pending (undelivered) one");
    assert_eq!(attachment::sweep_orphaned_blobs_batch(&w.pool, 100).await.unwrap(), 0, "the batch sweep keeps it too");
    sqlx::query("UPDATE task SET delivery_status = 'delivered', output_sha256 = NULL, output_size = NULL WHERE id = $1")
        .bind(id.0)
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(attachment::sweep_orphaned_blobs_batch(&w.pool, 100).await.unwrap(), 1, "cleared columns lift the exemption");
    assert_eq!(present(sha256).await, 0);
}

#[tokio::test]
async fn conversation_erase_clears_output_columns_deletes_chunks_and_lifts_the_orphan_exemption() {
    let w = world().await;
    let finished = job(&w, "scan").await;
    stage(&w, finished, 0, b"report").await;
    out::finish_output(&w.pool, finished).await.unwrap();
    let staging = job(&w, "scan").await;
    stage(&w, staging, 0, b"partial").await;
    // another conversation's task must be untouched
    let conv2 = load_or_create_conversation(&w.pool, "chan-1", "c2").await.unwrap();
    let other = {
        let id = uuid::Uuid::new_v4();
        let ext = task::job_external_id(id);
        match task::create_task(&w.pool, &NewTask {
            scope_from: None,
            budget: None,
            max_running_per_principal: kubeclaw_store::task::MAX_RUNNING_TASKS_PER_PRINCIPAL,
            chain_depth: 0,
            source: "job", id: Some(id), global_cap: Some(1000), capability: "scan", external_id: &ext, principal: w.principal,
            channel_instance: "chan-1", conversation_ref: "c2", conversation_id: conv2.0, origin_turn_id: "t", description: "d",
            deadline_seconds: 3600, refuse: None, origin_tool: None,
            parent: None,
        }).await.unwrap() { CreateOutcome::Created(r) => r.id, o => panic!("{o:?}") }
    };
    stage(&w, other, 0, b"other").await;
    erase(&w.pool, "chan-1", "c1").await.unwrap().expect("existed");
    for id in [finished, staging] {
        let (staged, s, n, chunks): (i64, Option<String>, Option<i64>, i64) = sqlx::query_as(
            "SELECT output_staged, output_sha256, output_size, (SELECT count(*) FROM task_output_chunk WHERE task_id = $1) FROM task WHERE id = $1",
        ).bind(id.0).fetch_one(&w.pool).await.unwrap();
        assert_eq!((staged, s, n, chunks), (0, None, None, 0));
    }
    let (staged, chunks): (i64, i64) = sqlx::query_as(
        "SELECT output_staged, (SELECT count(*) FROM task_output_chunk WHERE task_id = $1) FROM task WHERE id = $1",
    ).bind(other.0).fetch_one(&w.pool).await.unwrap();
    assert_eq!((staged, chunks), (5, 1), "positive control: the other conversation is untouched");
}

/// Conversation A (`c1`) references blob `bytes` through a message attachment; returns its sha.
async fn attach_to_c1(w: &World, bytes: &[u8]) -> String {
    let x = sha(bytes);
    attachment::insert_blob(&w.pool, "chan-1", &x, "text/plain", bytes.len() as i64, bytes).await.unwrap();
    let msg = kubeclaw_store::conversation::append_message(&w.pool, w.conv, "user", &json!([{"type": "text", "text": "hi"}]), None)
        .await
        .unwrap();
    let mut tx = w.pool.begin().await.unwrap();
    attachment::bind_attachments(&mut tx, msg, "chan-1", &[x.clone()]).await.unwrap();
    tx.commit().await.unwrap();
    x
}

async fn blob_count(w: &World, x: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM blob WHERE channel_instance_id = 'chan-1' AND sha256 = $1")
        .bind(x)
        .fetch_one(&w.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn conversation_erase_keeps_a_blob_another_conversations_pending_task_output_holds() {
    let w = world().await;
    let bytes = b"shared bytes".to_vec();
    let x = attach_to_c1(&w, &bytes).await;
    // conversation B (c2, same instance): a completed job whose finished output is the same content, delivery pending
    let conv2 = load_or_create_conversation(&w.pool, "chan-1", "c2").await.unwrap();
    let id = uuid::Uuid::new_v4();
    let ext = task::job_external_id(id);
    let b = match task::create_task(&w.pool, &NewTask {
        scope_from: None,
        budget: None,
        max_running_per_principal: kubeclaw_store::task::MAX_RUNNING_TASKS_PER_PRINCIPAL,
        chain_depth: 0,
        source: "job", id: Some(id), global_cap: Some(1000), capability: "scan", external_id: &ext, principal: w.principal,
        channel_instance: "chan-1", conversation_ref: "c2", conversation_id: conv2.0, origin_turn_id: "t", description: "d",
        deadline_seconds: 3600, refuse: None, origin_tool: None,
        parent: None,
    }).await.unwrap() { CreateOutcome::Created(r) => r.id, o => panic!("{o:?}") };
    stage(&w, b, 0, &bytes).await;
    let FinishOutcome::Finished { sha256, .. } = out::finish_output(&w.pool, b).await.unwrap() else { panic!("finish") };
    assert_eq!(sha256, x, "same content, same instance: one content-addressed blob");
    let done = complete_job(&w, b, "scan", json!([{"type": "text", "text": "done"}]), false, None).await;
    assert!(matches!(done, CompleteOutcome::Completed(_)));
    assert!(out::load_output(&w.pool, b).await.unwrap().is_some(), "precondition: B's output is loadable");
    // erase A
    erase(&w.pool, "chan-1", "c1").await.unwrap().expect("existed");
    assert_eq!(blob_count(&w, &x).await, 1, "the blob B's pending output holds survives A's erase");
    assert!(out::load_output(&w.pool, b).await.unwrap().is_some(), "B's output still loads");
    assert!(attachment::fetch_blob_prefix(&w.pool, "chan-1", &x, 64).await.unwrap().is_some(), "and its bytes are readable");
}

#[tokio::test]
async fn conversation_erase_deletes_a_blob_nothing_else_holds() {
    // positive control for the test above: with no pending task output, the same erase reclaims the blob
    let w = world().await;
    let x = attach_to_c1(&w, b"shared bytes").await;
    assert_eq!(blob_count(&w, &x).await, 1);
    erase(&w.pool, "chan-1", "c1").await.unwrap().expect("existed");
    assert_eq!(blob_count(&w, &x).await, 0);
}

#[tokio::test]
async fn principal_erase_clears_output_columns_and_deletes_chunks_of_every_task_of_the_principal() {
    let w = world().await;
    let bob = PrincipalId(insert_user(&w.pool, "bob", None, "active").await);
    let finished = job(&w, "scan").await;
    stage(&w, finished, 0, b"report").await;
    out::finish_output(&w.pool, finished).await.unwrap();
    end_with(&w, finished, "completed").await;
    let staging = job(&w, "scan").await;
    stage(&w, staging, 0, b"partial").await;
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#).bind(w.principal.0).execute(&w.pool).await.unwrap();
    erase_principal_rows(&w.pool, w.principal.0, bob, "admin").await.unwrap();
    for id in [finished, staging] {
        let (staged, s, chunks): (i64, Option<String>, i64) = sqlx::query_as(
            "SELECT output_staged, output_sha256, (SELECT count(*) FROM task_output_chunk WHERE task_id = $1) FROM task WHERE id = $1",
        ).bind(id.0).fetch_one(&w.pool).await.unwrap();
        assert_eq!((staged, s, chunks), (0, None, 0));
    }
}

#[tokio::test]
async fn conversation_erase_waits_for_an_in_flight_stage_and_leaves_no_chunk_behind() {
    let w = world().await;
    let id = job(&w, "scan").await;
    // A stage in flight: counter UPDATE done, chunk INSERT done, nothing committed (holds the task row lock).
    let mut tx = w.pool.begin().await.unwrap();
    sqlx::query("UPDATE task SET output_staged = output_staged + 3 WHERE id = $1").bind(id.0).execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO task_output_chunk (task_id, seq, bytes) VALUES ($1, 0, $2)").bind(id.0).bind(&b"abc"[..]).execute(&mut *tx).await.unwrap();
    let pool = w.pool.clone();
    let eraser = tokio::spawn(async move { erase(&pool, "chan-1", "c1").await.unwrap().expect("existed") });
    tokio::time::sleep(std::time::Duration::from_millis(700)).await;
    assert!(!eraser.is_finished(), "erase must wait for the staging transaction's row lock");
    tx.commit().await.unwrap();
    eraser.await.unwrap();
    assert_eq!(scalar::<i64>(&w.pool, "SELECT count(*) FROM task_output_chunk").await, 0, "no orphaned chunk survives the erase");
    assert_eq!(scalar::<i64>(&w.pool, "SELECT output_staged FROM task").await, 0);
    // positive control: a stage after the erase is refused
    assert_eq!(stage(&w, id, 0, b"late").await, StageOutcome::NotRunning);
}

#[tokio::test]
async fn a_cap_above_the_hard_ceiling_is_clamped_to_too_large_not_a_check_error() {
    let w = world().await;
    let id = job(&w, "scan").await;
    let hard = out::OUTPUT_HARD_MAX_BYTES;
    // Fill to 4 bytes under the ceiling by direct counter write (no 64 MiB upload), then stage 5 bytes with an absurd cap.
    sqlx::query("UPDATE task SET output_staged = $2 WHERE id = $1").bind(id.0).bind(hard - 4).execute(&w.pool).await.unwrap();
    assert_eq!(out::stage_chunk(&w.pool, id, hard - 4, b"12345", i64::MAX).await.unwrap(), StageOutcome::TooLarge);
    assert_eq!(out::stage_chunk(&w.pool, id, hard - 4, b"1234", i64::MAX).await.unwrap(), StageOutcome::Staged { size: hard }, "boundary control");
}

const REPLACEMENT: &str = "the tool's result is in its attached output";

fn replacement() -> serde_json::Value {
    json!([{"type": "text", "text": REPLACEMENT}])
}

fn ext(id: TaskId) -> String {
    task::job_external_id(id.0)
}

async fn with_output(w: &World, tool: &str, bytes: &[u8]) -> (TaskId, String) {
    let id = job(w, tool).await;
    stage(w, id, 0, bytes).await;
    let FinishOutcome::Finished { sha256, .. } = out::finish_output(&w.pool, id).await.unwrap() else { panic!("finish") };
    (id, sha256)
}

async fn complete_job(w: &World, id: TaskId, tool: &str, content: serde_json::Value, is_error: bool, repl: Option<&serde_json::Value>) -> CompleteOutcome {
    task::complete_task_preferring_output(&w.pool, "job", tool, &ext(id), &content, is_error, repl, task::ResultFiltered::None).await.unwrap()
}

#[tokio::test]
async fn the_replacement_result_applies_only_to_a_row_with_a_finished_output() {
    let w = world().await;
    let too_large = json!([{"type": "text", "text": "tool exited 0: tool output too large"}]);
    // Two on_task_complete hooks. Only `observer` opted in with `include_result: true`, so only its outbox row snapshots the result
    // text (D16, P4); `plain` did not opt in and is the positive control: its snapshot stays NULL.
    for (name, cfg) in [("observer", r#"{"kubeclaw.on_task_complete": {"include_result": true}}"#), ("plain", "{}")] {
        sqlx::query(
            "INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks, hook_config) \
             VALUES ($1, $2, $3, '{}'::text[], ARRAY['kubeclaw.on_task_complete'], $4::jsonb)",
        )
        .bind(name)
        .bind(format!("registry.example/{name}@sha256:{}", "0".repeat(64)))
        .bind(format!("http://{name}:8080/mcp"))
        .bind(cfg)
        .execute(&w.pool)
        .await
        .unwrap();
    }

    // 1. a finished output: the replacement is stored, is_error false, status completed; the preview, content and outbox text agree
    let (a, _) = with_output(&w, "scan", b"report").await;
    let CompleteOutcome::Completed(row) = complete_job(&w, a, "scan", too_large.clone(), true, Some(&replacement())).await else { panic!() };
    assert_eq!((row.status, row.result_is_error), (task::TaskStatus::Completed, Some(false)));
    assert_eq!(row.result_preview.as_deref(), Some(REPLACEMENT));
    assert_eq!(row.result_content, Some(replacement()));
    let events: Vec<(String, String, Option<String>)> =
        sqlx::query_as("SELECT capability, status, result_text FROM task_event_outbox WHERE task_id = $1 ORDER BY capability")
            .bind(a.0)
            .fetch_all(&w.pool)
            .await
            .unwrap();
    assert_eq!(
        events,
        vec![
            ("observer".into(), "completed".into(), Some(REPLACEMENT.into())),
            ("plain".into(), "completed".into(), None),
        ],
        "the opted-in hook's snapshot is the replacement text, never the file; the hook that did not opt in has none"
    );
    // 2. no output on the row: the replacement is IGNORED and the Job's own failure stands (positive control for 1)
    let b = job(&w, "scan").await;
    let CompleteOutcome::Completed(row) = complete_job(&w, b, "scan", too_large.clone(), true, Some(&replacement())).await else { panic!() };
    assert_eq!((row.status, row.result_is_error), (task::TaskStatus::Failed, Some(true)));
    assert_eq!(row.result_content, Some(too_large.clone()));
    // 3. the plain wrapper never replaces, even with an output
    let (c, _) = with_output(&w, "scan", b"report2").await;
    let CompleteOutcome::Completed(row) =
        task::complete_task(&w.pool, "job", "scan", &ext(c), &too_large, true, task::ResultFiltered::None).await.unwrap() else { panic!() };
    assert_eq!((row.status, row.result_content), (task::TaskStatus::Failed, Some(too_large.clone())));
    // 4. an output and a result with exit code != 0 (the caller passes no replacement): failed, output kept for the failed-run label
    let (d, _) = with_output(&w, "scan", b"report3").await;
    let CompleteOutcome::Completed(row) = complete_job(&w, d, "scan", json!([{"type":"text","text":"tool exited 3: boom"}]), true, None).await else { panic!() };
    assert_eq!(row.status, task::TaskStatus::Failed);
    assert!(out::load_output(&w.pool, d).await.unwrap().is_some());
    // 5. an inline deadline timeout: NotRunning, the row is timed_out and KEEPS its output
    let (e, _) = with_output(&w, "scan", b"report4").await;
    sqlx::query("UPDATE task SET deadline_at = now() - interval '1 second' WHERE id = $1").bind(e.0).execute(&w.pool).await.unwrap();
    assert!(matches!(complete_job(&w, e, "scan", too_large, true, Some(&replacement())).await, CompleteOutcome::NotRunning));
    let after = task::get_task(&w.pool, e).await.unwrap().unwrap();
    assert_eq!(after.status, task::TaskStatus::TimedOut);
    assert!(out::load_output(&w.pool, e).await.unwrap().is_some(), "the timeout statement does not touch the output columns");
}

async fn completed_with_output(w: &World, bytes: &[u8]) -> (task::TaskRow, String) {
    let (id, sha256) = with_output(w, "scan", bytes).await;
    let CompleteOutcome::Completed(row) =
        complete_job(w, id, "scan", json!([{"type": "text", "text": "done"}]), false, None).await else { panic!() };
    (row, sha256)
}

fn pair() -> (serde_json::Value, serde_json::Value) {
    (
        json!([{"type":"tool_use","id":"toolu_task_x","name":"kubeclaw/task_result","input":{"task_id":"t"}}]),
        json!([{"type":"tool_result","tool_use_id":"toolu_task_x","content":"framed","is_error":false}]),
    )
}

#[tokio::test]
async fn the_flip_clears_the_columns_and_binds_the_blob_to_the_assistant_message_in_one_transaction() {
    let w = world().await;
    let (row, sha256) = completed_with_output(&w, b"the whole report").await;
    let (asst, tool) = pair();
    let InjectOutcome::Injected { assistant_id, tool_id } =
        task::inject_result(&w.pool, row.id, w.conv, &asst, &tool, Some(OutputFlip { sha256: &sha256, bind: true }), None).await.unwrap()
    else { panic!() };
    let (s, n): (Option<String>, Option<i64>) = sqlx::query_as("SELECT output_sha256, output_size FROM task WHERE id = $1")
        .bind(row.id.0)
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!((s, n), (None, None), "the columns are cleared by the flip");
    let bound: Vec<(i64, i32)> = sqlx::query_as("SELECT message_id, ord FROM message_attachment WHERE sha256 = $1")
        .bind(&sha256)
        .fetch_all(&w.pool)
        .await
        .unwrap();
    assert_eq!(bound, vec![(assistant_id, 0)], "bound to the synthetic ASSISTANT message, ord 0");
    assert!(tool_id > assistant_id);
    // (c) the prompt builder reads message.content, not message_attachment: the bound row's content is the bare tool_use
    let content: serde_json::Value = sqlx::query_scalar("SELECT content FROM message WHERE id = $1").bind(assistant_id).fetch_one(&w.pool).await.unwrap();
    assert_eq!(content, asst);
    assert!(!content.to_string().contains("kubeclaw_attachment"));
    // the handle resolves inside the conversation, with the file's size
    let handle = attachment_handle::handle_for(&sha256);
    let got = attachment_handle::resolve(&w.pool, w.conv, &handle).await.unwrap();
    assert_eq!((got.summary.size, got.summary.mime.as_str(), got.bytes.as_slice()), (16, "text/plain", &b"the whole report"[..]));
    // exactly once: the second flip adds nothing
    assert!(matches!(
        task::inject_result(&w.pool, row.id, w.conv, &asst, &tool, Some(OutputFlip { sha256: &sha256, bind: true }), None).await.unwrap(),
        InjectOutcome::AlreadyHandled
    ));
}

#[tokio::test]
async fn bind_false_clears_the_columns_and_binds_nothing_and_a_row_without_output_flips_with_none() {
    let w = world().await;
    let (row, sha256) = completed_with_output(&w, b"suppressed by a guard").await;
    let (asst, tool) = pair();
    assert!(matches!(
        task::inject_result(&w.pool, row.id, w.conv, &asst, &tool, Some(OutputFlip { sha256: &sha256, bind: false }), None).await.unwrap(),
        InjectOutcome::Injected { .. }
    ));
    assert_eq!(scalar::<i64>(&w.pool, "SELECT count(*) FROM message_attachment").await, 0, "D15: no binding");
    assert!(scalar::<Option<String>>(&w.pool, &format!("SELECT output_sha256 FROM task WHERE id = '{}'", row.id.0)).await.is_none());
    assert_eq!(scalar::<i64>(&w.pool, "SELECT count(*) FROM blob").await, 1, "the blob stays; the orphan sweep reclaims it later");
    // a row that never had an output flips with None (positive control: the existing behaviour)
    let plain = job(&w, "scan").await;
    complete_job(&w, plain, "scan", json!([{"type":"text","text":"x"}]), false, None).await;
    assert!(matches!(task::inject_result(&w.pool, plain, w.conv, &asst, &tool, None, None).await.unwrap(), InjectOutcome::Injected { .. }));
}

#[tokio::test]
async fn a_flip_with_a_changed_output_is_already_handled_and_leaves_the_row_pending() {
    let w = world().await;
    let (row, sha256) = completed_with_output(&w, b"report").await;
    let (asst, tool) = pair();
    let wrong = "b".repeat(64);
    for (why, flip) in [
        ("another sha", Some(OutputFlip { sha256: wrong.as_str(), bind: true })),
        ("none, but the row has an output", None),
    ] {
        assert!(
            matches!(task::inject_result(&w.pool, row.id, w.conv, &asst, &tool, flip, None).await.unwrap(), InjectOutcome::AlreadyHandled),
            "{why}"
        );
    }
    let after = task::get_task(&w.pool, row.id).await.unwrap().unwrap();
    assert_eq!(after.delivery, task::DeliveryStatus::Pending, "the row stays pending and is deferred");
    assert_eq!(scalar::<i64>(&w.pool, "SELECT count(*) FROM message").await, 0, "no message rows");
    assert!(out::load_output(&w.pool, row.id).await.unwrap().is_some(), "the output is intact");
    // the output erased between the follow-up's read and the flip: the expected sha no longer matches
    sqlx::query("UPDATE task SET output_sha256 = NULL, output_size = NULL WHERE id = $1").bind(row.id.0).execute(&w.pool).await.unwrap();
    assert!(matches!(
        task::inject_result(&w.pool, row.id, w.conv, &asst, &tool, Some(OutputFlip { sha256: &sha256, bind: true }), None).await.unwrap(),
        InjectOutcome::AlreadyHandled
    ));
}

#[tokio::test]
async fn a_blob_that_vanished_rolls_the_whole_flip_back() {
    let w = world().await;
    let (row, sha256) = completed_with_output(&w, b"report").await;
    let (asst, tool) = pair();
    sqlx::query("DELETE FROM blob").execute(&w.pool).await.unwrap(); // BlobGone cannot happen in production (the orphan sweep exempts it)
    let err = task::inject_result(&w.pool, row.id, w.conv, &asst, &tool, Some(OutputFlip { sha256: &sha256, bind: true }), None).await.unwrap_err();
    assert!(err.downcast_ref::<attachment::BlobGone>().is_some(), "{err:#}");
    let after = task::get_task(&w.pool, row.id).await.unwrap().unwrap();
    assert_eq!(after.delivery, task::DeliveryStatus::Pending, "both or neither: the flip is rolled back");
    assert_eq!(scalar::<i64>(&w.pool, "SELECT count(*) FROM message").await, 0);
    assert!(scalar::<Option<String>>(&w.pool, &format!("SELECT output_sha256 FROM task WHERE id = '{}'", row.id.0)).await.is_some());
}
