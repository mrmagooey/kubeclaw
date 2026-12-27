//! `message.sender_principal_id` (migration 0126): written by `append_user_row`, read by `load_context`, cleared by principal erase.

use kubeclaw_store::conversation::{
    append_message, append_user_row, load_context, load_or_create_conversation, ConversationId,
    NewUserRow,
};
use kubeclaw_store::{PrincipalId, ANONYMOUS_PRINCIPAL};
use sqlx::PgPool;
use uuid::Uuid;

async fn db() -> (PgPool, kubeclaw_test_support::Guard) {
    kubeclaw_test_support::fresh_db().await
}

async fn user(pool: &PgPool, name: &str) -> Uuid {
    kubeclaw_test_support::fixtures::insert_user(pool, name, None, "active").await
}

async fn conv(pool: &PgPool) -> ConversationId {
    kubeclaw_test_support::fixtures::insert_channel(pool, "chan", "none").await;
    load_or_create_conversation(pool, "chan", "r")
        .await
        .unwrap()
}

async fn put(pool: &PgPool, c: ConversationId, sender: Option<Uuid>) -> i64 {
    append_user_row(
        pool,
        NewUserRow {
            conversation: c,
            instance: "chan",
            conversation_ref: "r",
            content: &serde_json::json!("hi"),
            attachment_shas: &[],
            native_identity: Some("someone"),
            anonymous_inbound: false,
            sender_principal: sender,
            native_message_id: None,
            retained: &[],
        },
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn a_linked_sender_is_written_and_loaded_with_the_username() {
    let (pool, _g) = db().await;
    let alice = user(&pool, "alice").await;
    let c = conv(&pool).await;
    let id = put(&pool, c, Some(alice)).await;
    let loaded = load_context(&pool, c).await.unwrap();
    let m = loaded.messages.iter().find(|m| m.id == id).unwrap();
    assert_eq!(m.sender_principal_id, Some(alice));
    assert_eq!(m.sender_username.as_deref(), Some("alice"));
}

#[tokio::test]
async fn the_anonymous_principal_is_stored_as_null_and_never_reads_as_a_sender() {
    let (pool, _g) = db().await;
    let c = conv(&pool).await;
    let id = put(&pool, c, Some(ANONYMOUS_PRINCIPAL)).await;
    let stored: Option<Uuid> =
        sqlx::query_scalar("SELECT sender_principal_id FROM message WHERE id = $1")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(stored, None, "the writer drops the anonymous principal");
    // A row that holds it anyway (written by something else) still reads as no sender and no username.
    sqlx::query("UPDATE message SET sender_principal_id = $2 WHERE id = $1")
        .bind(id)
        .bind(ANONYMOUS_PRINCIPAL)
        .execute(&pool)
        .await
        .unwrap();
    let loaded = load_context(&pool, c).await.unwrap();
    let m = loaded.messages.iter().find(|m| m.id == id).unwrap();
    assert_eq!(
        (m.sender_principal_id, m.sender_username.clone()),
        (None, None)
    );
}

#[tokio::test]
async fn system_rows_and_rows_from_before_the_column_read_as_null() {
    let (pool, _g) = db().await;
    let c = conv(&pool).await;
    let a = append_message(&pool, c, "assistant", &serde_json::json!("x"), None)
        .await
        .unwrap();
    let old = put(&pool, c, None).await;
    // An old row: the column was never written.
    sqlx::query("UPDATE message SET sender_principal_id = NULL WHERE id = $1")
        .bind(old)
        .execute(&pool)
        .await
        .unwrap();
    let loaded = load_context(&pool, c).await.unwrap();
    for m in &loaded.messages {
        assert!(m.id == a || m.id == old);
        assert_eq!(
            (m.sender_principal_id, m.sender_username.clone()),
            (None, None),
            "row {}",
            m.id
        );
    }
}

#[tokio::test]
async fn erasing_a_principal_clears_its_sender_column_and_only_its_own() {
    let (pool, _g) = db().await;
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    let c = conv(&pool).await;
    let a = put(&pool, c, Some(alice)).await;
    let b = put(&pool, c, Some(bob)).await;
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(alice)
        .execute(&pool)
        .await
        .unwrap();
    kubeclaw_store::principal_erase::erase_principal_rows(&pool, alice, PrincipalId(bob), "admin")
        .await
        .unwrap();
    let loaded = load_context(&pool, c).await.unwrap();
    let get = |id| {
        loaded
            .messages
            .iter()
            .find(|m| m.id == id)
            .unwrap()
            .sender_principal_id
    };
    assert_eq!(get(a), None);
    assert_eq!(get(b), Some(bob));
    // Both readers drop the erased sender's id and username together; the other sender is untouched.
    let name = |id| {
        loaded
            .messages
            .iter()
            .find(|m| m.id == id)
            .unwrap()
            .sender_username
            .clone()
    };
    assert_eq!(name(a), None);
    assert_eq!(name(b).as_deref(), Some("bob"));
    let one = kubeclaw_store::conversation::load_message(&pool, c, a)
        .await
        .unwrap()
        .unwrap();
    assert_eq!((one.sender_principal_id, one.sender_username), (None, None));
    let two = kubeclaw_store::conversation::load_message(&pool, c, b)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (two.sender_principal_id, two.sender_username.as_deref()),
        (Some(bob), Some("bob"))
    );
}

/// Erasing a principal keeps its rows as one sender that is no one in particular: the fixed marker replaces the adapter identity (here an
/// identity no link ties to the user), the other sender's identity is untouched, and no adapter value can write the marker.
#[tokio::test]
async fn erasing_a_principal_leaves_the_fixed_erased_marker_and_no_personal_identity() {
    let (pool, _g) = db().await;
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    let c = conv(&pool).await;
    let a = put(&pool, c, Some(alice)).await;
    let b = put(&pool, c, Some(bob)).await;
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(alice)
        .execute(&pool)
        .await
        .unwrap();
    for _ in 0..2 {
        kubeclaw_store::principal_erase::erase_principal_rows(
            &pool,
            alice,
            PrincipalId(bob),
            "admin",
        )
        .await
        .unwrap();
    }
    let loaded = load_context(&pool, c).await.unwrap();
    let native = |id| {
        loaded
            .messages
            .iter()
            .find(|m| m.id == id)
            .unwrap()
            .sender_native_identity
            .clone()
    };
    assert_eq!(
        native(a).as_deref(),
        Some(kubeclaw_store::ERASED_NATIVE_IDENTITY)
    );
    assert_eq!(native(b).as_deref(), Some("someone"));
    assert!(kubeclaw_store::ERASED_NATIVE_IDENTITY
        .chars()
        .any(char::is_control));
    // an adapter value equal to the marker is stored as absent
    let sneaky = kubeclaw_store::conversation::append_message_from(
        &pool,
        c,
        "user",
        &serde_json::json!("x"),
        None,
        Some(kubeclaw_store::ERASED_NATIVE_IDENTITY),
    )
    .await
    .unwrap();
    let got = kubeclaw_store::conversation::load_message(&pool, c, sneaky)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got.sender_native_identity, None);
}

async fn put_flagged(
    pool: &PgPool,
    c: ConversationId,
    flag: bool,
    sender: Option<Uuid>,
    identity: Option<&str>,
) -> i64 {
    append_user_row(
        pool,
        NewUserRow {
            conversation: c,
            instance: "chan",
            conversation_ref: "r",
            content: &serde_json::json!("hi"),
            attachment_shas: &[],
            native_identity: identity,
            anonymous_inbound: flag,
            sender_principal: sender,
            native_message_id: None,
            retained: &[],
        },
    )
    .await
    .unwrap()
}

async fn stored_identity(pool: &PgPool, id: i64) -> Option<String> {
    sqlx::query_scalar("SELECT native_identity FROM message WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn an_anonymous_inbound_row_with_no_identity_stores_the_marker() {
    let (pool, _g) = db().await;
    let c = conv(&pool).await;
    let id = put_flagged(&pool, c, true, Some(ANONYMOUS_PRINCIPAL), None).await;
    assert_eq!(
        stored_identity(&pool, id).await.as_deref(),
        Some(kubeclaw_store::ANONYMOUS_NATIVE_IDENTITY)
    );
    assert!(kubeclaw_store::ANONYMOUS_NATIVE_IDENTITY
        .chars()
        .any(char::is_control));
}

#[tokio::test]
async fn the_flag_changes_nothing_else() {
    let (pool, _g) = db().await;
    let c = conv(&pool).await;
    let alice = user(&pool, "alice").await;
    let unflagged = put_flagged(&pool, c, false, Some(ANONYMOUS_PRINCIPAL), None).await;
    assert_eq!(stored_identity(&pool, unflagged).await, None);
    let with_identity = put_flagged(&pool, c, true, None, Some("someone")).await;
    assert_eq!(
        stored_identity(&pool, with_identity).await.as_deref(),
        Some("someone")
    );
    let linked = put_flagged(&pool, c, true, Some(alice), None).await;
    assert_eq!(stored_identity(&pool, linked).await, None);
    let principal: Option<Uuid> =
        sqlx::query_scalar("SELECT sender_principal_id FROM message WHERE id = $1")
            .bind(linked)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(principal, Some(alice));
}

#[tokio::test]
async fn an_adapter_value_equal_to_either_marker_is_not_stored() {
    let (pool, _g) = db().await;
    let c = conv(&pool).await;
    for marker in [
        kubeclaw_store::ERASED_NATIVE_IDENTITY,
        kubeclaw_store::ANONYMOUS_NATIVE_IDENTITY,
    ] {
        let plain = put_flagged(&pool, c, false, None, Some(marker)).await;
        assert_eq!(stored_identity(&pool, plain).await, None, "{marker:?}");
        let flagged = put_flagged(&pool, c, true, None, Some(marker)).await;
        assert_eq!(
            stored_identity(&pool, flagged).await.as_deref(),
            Some(kubeclaw_store::ANONYMOUS_NATIVE_IDENTITY),
            "{marker:?}"
        );
        let via_append = kubeclaw_store::conversation::append_message_from(
            &pool,
            c,
            "user",
            &serde_json::json!("x"),
            None,
            Some(marker),
        )
        .await
        .unwrap();
        assert_eq!(stored_identity(&pool, via_append).await, None, "{marker:?}");
    }
}

#[tokio::test]
async fn history_never_returns_either_marker() {
    let (pool, _g) = db().await;
    let c = conv(&pool).await;
    let anon = put_flagged(&pool, c, true, None, None).await;
    let erased = put_flagged(&pool, c, false, None, Some("gone")).await;
    sqlx::query("UPDATE message SET native_identity = $2 WHERE id = $1")
        .bind(erased)
        .bind(kubeclaw_store::ERASED_NATIVE_IDENTITY)
        .execute(&pool)
        .await
        .unwrap();
    let named = put_flagged(&pool, c, false, None, Some("someone")).await;
    let (rows, _) = kubeclaw_store::conversation::history_page(
        &pool,
        "chan",
        "r",
        None,
        50,
        kubeclaw_store::ReplyLevel::Narrated,
    )
    .await
    .unwrap()
    .unwrap();
    let native = |id: i64| {
        rows.iter()
            .find(|r| r.id == id)
            .unwrap()
            .native_identity
            .clone()
    };
    assert_eq!(native(anon), None);
    assert_eq!(native(erased), None);
    assert_eq!(native(named).as_deref(), Some("someone"));
}
