//! `reply_rich::load_bound_bytes` (docs/specs/2026-11-10-v2-reply-guard-rich.md section 5) against a real blob table: an item no row could
//! inline is never read, a missing blob or a size mismatch is an error, a stored blob is loaded and inlined.
mod common;

use base64::Engine;
use kubeclaw_coordinator::turn::reply_rich::{load_bound_bytes, RichReview};
use kubeclaw_coordinator::turn::rich::TurnRichState;
use kubeclaw_proto::channel::AttachmentRef;
use sha2::{Digest, Sha256};
use sqlx::PgPool;

const CHAN: &str = "chan-1";

fn sha(b: &[u8]) -> String {
    format!("{:x}", Sha256::digest(b))
}

fn task_ref(sha256: &str, size: u64) -> AttachmentRef {
    AttachmentRef { uri: format!("blob:sha256:{sha256}"), name: "output.txt".into(), mime: "text/plain".into(), size, sha256: sha256.into() }
}

fn state(refs: Vec<AttachmentRef>) -> TurnRichState {
    let mut s = TurnRichState::default();
    for r in refs {
        assert!(s.push_bound(r));
    }
    s
}

async fn store(pool: &PgPool, instance: &str, bytes: &[u8]) -> String {
    let sha256 = sha(bytes);
    kubeclaw_store::attachment::insert_blob(pool, instance, &sha256, "text/plain", bytes.len() as i64, bytes).await.unwrap();
    sha256
}

#[tokio::test]
async fn an_oversize_bound_ref_is_never_read() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    common::insert_channel(&pool, CHAN).await;
    // no blob row exists: a read would fail, so Ok proves none was attempted
    let big = 5 * 1024 * 1024;
    let st = state(vec![task_ref(&"a".repeat(64), big as u64)]);
    let mut review = RichReview::from_state(&st);
    load_bound_bytes(&pool, CHAN, &mut review, &[4 * 1024 * 1024]).await.expect("over every budget: nothing is read");
    let v = review.value(Some(4 * 1024 * 1024));
    assert_eq!(v["attachments"][0]["data_omitted"], true);
    assert_eq!(v["attachments"][0]["size"], big);
    // no budgets at all (no opted-in row): nothing is read either
    load_bound_bytes(&pool, CHAN, &mut review, &[]).await.expect("no budgets, no reads");
    // control: the same ref within a budget IS read, and its absence is an error
    let err = load_bound_bytes(&pool, CHAN, &mut review, &[big]).await.unwrap_err();
    assert!(err.to_string().contains("is missing"), "{err}");
}

#[tokio::test]
async fn a_missing_bound_blob_is_an_error() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    common::insert_channel(&pool, CHAN).await;
    let st = state(vec![task_ref(&"b".repeat(64), 10)]);
    let mut review = RichReview::from_state(&st);
    let err = load_bound_bytes(&pool, CHAN, &mut review, &[1024]).await.unwrap_err();
    assert!(err.to_string().contains(&"b".repeat(64)) && err.to_string().contains("is missing"), "{err}");
    // another instance's blob is not this instance's (the read is scoped by channel instance)
    common::insert_channel(&pool, "chan-2").await;
    let other = store(&pool, "chan-2", b"hello other").await;
    let st = state(vec![task_ref(&other, 11)]);
    let mut review = RichReview::from_state(&st);
    assert!(load_bound_bytes(&pool, CHAN, &mut review, &[1024]).await.is_err(), "scoped by channel instance");
    assert!(load_bound_bytes(&pool, "chan-2", &mut review, &[1024]).await.is_ok(), "control: its own instance reads it");
}

#[tokio::test]
async fn a_stored_bound_blob_is_loaded_once_and_inlined() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    common::insert_channel(&pool, CHAN).await;
    let bytes = b"scan finished: 3 findings".to_vec();
    let sha256 = store(&pool, CHAN, &bytes).await;
    let st = state(vec![task_ref(&sha256, bytes.len() as u64)]);
    let mut review = RichReview::from_state(&st);
    // two distinct row budgets name the same item: it is fetched (and inlined) once
    load_bound_bytes(&pool, CHAN, &mut review, &[1024, 4096]).await.unwrap();
    let v = review.value(Some(1024));
    assert_eq!(v["attachments"][0]["data"], base64::engine::general_purpose::STANDARD.encode(&bytes));
    assert_eq!(v["attachments"][0]["source"], "task");
    assert_eq!(v["attachments"][0]["name"], "output.txt");
    // a row whose budget cannot hold it omits it although it is loaded
    let v = review.value(Some(bytes.len() - 1));
    assert_eq!(v["attachments"][0]["data_omitted"], true);
}

#[tokio::test]
async fn a_size_mismatch_is_an_error() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    common::insert_channel(&pool, CHAN).await;
    let sha256 = store(&pool, CHAN, b"twelve bytes").await;
    let st = state(vec![task_ref(&sha256, 5)]); // the ref lies about the size
    let mut review = RichReview::from_state(&st);
    let err = load_bound_bytes(&pool, CHAN, &mut review, &[1024]).await.unwrap_err();
    assert!(err.to_string().contains("holds 12 bytes, its ref says 5"), "{err}");
}

#[tokio::test]
async fn two_row_budgets_fetch_the_union_of_their_selections_each_blob_once() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    common::insert_channel(&pool, CHAN).await;
    let (a, b, c) = (vec![b'a'; 3000], vec![b'b'; 2000], vec![b'c'; 100]);
    let (sa, sb, sc) = (store(&pool, CHAN, &a).await, store(&pool, CHAN, &b).await, store(&pool, CHAN, &c).await);
    let st = state(vec![task_ref(&sa, 3000), task_ref(&sb, 2000), task_ref(&sc, 100)]);
    let mut review = RichReview::from_state(&st);
    // 4000 inlines a and c (b no longer fits); 2500 inlines b and c: the union is all three, c named by both rows
    load_bound_bytes(&pool, CHAN, &mut review, &[4000, 2500]).await.unwrap();
    let datas = |v: &serde_json::Value| -> Vec<bool> { v["attachments"].as_array().unwrap().iter().map(|x| x.get("data").is_some()).collect() };
    assert_eq!(datas(&review.value(Some(4000))), vec![true, false, true]);
    assert_eq!(datas(&review.value(Some(2500))), vec![false, true, true]);
    let enc = base64::engine::general_purpose::STANDARD.encode(&b);
    assert_eq!(review.value(Some(2500))["attachments"][1]["data"], enc, "the second row's item was loaded although the first row skipped it");
}
