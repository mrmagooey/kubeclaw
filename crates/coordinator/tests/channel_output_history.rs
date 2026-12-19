//! `History` follows the requesting session's effective reply mode (docs/specs/2026-11-27-v2-channel-output.md O9): the declared
//! `Features.reply_mode` of the instance's current session, capped by the instance's `output`. Real Postgres.
use kubeclaw_coordinator::channel::auth::CRED_HEADER;
use kubeclaw_coordinator::channel::history::{history, INSTANCE_HEADER};
use kubeclaw_coordinator::channel::output::{effective_output, turn_output};
use kubeclaw_coordinator::ConnectionRegistry;
use kubeclaw_proto::channel::{Features, HistoryRequest, ReplyMode};
use kubeclaw_store::conversation::{append_message, load_or_create_conversation, set_delivered_summary};
use kubeclaw_store::{OutputSettings, ReplyLevel, ToolLevel, Verification};
use sqlx::PgPool;
use tokio::sync::mpsc;
use tonic::metadata::MetadataValue;

const INSTANCE: &str = "chan-out";

async fn world() -> (PgPool, kubeclaw_test_support::Guard) {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    kubeclaw_test_support::fixtures::insert_channel(&pool, INSTANCE, "none").await;
    sqlx::query("UPDATE channel_instance SET credential_ref = $2 WHERE id = $1")
        .bind(INSTANCE)
        .bind(kubeclaw_store::registry::hash_credential("cred-out"))
        .execute(&pool)
        .await
        .unwrap();
    let conv = load_or_create_conversation(&pool, INSTANCE, "c1").await.unwrap();
    append_message(&pool, conv, "user", &serde_json::json!("question"), None).await.unwrap();
    append_message(
        &pool,
        conv,
        "assistant",
        &serde_json::json!([{"type":"text","text":"checking"},{"type":"tool_use","id":"a","name":"t","input":{}}]),
        None,
    )
    .await
    .unwrap();
    let fin = append_message(&pool, conv, "assistant", &serde_json::json!([{"type":"text","text":"full answer"}]), None)
        .await
        .unwrap();
    set_delivered_summary(&pool, conv, fin, "gist", None).await.unwrap();
    (pool, g)
}

async fn set_output(pool: &PgPool, out: serde_json::Value) {
    sqlx::query("UPDATE channel_instance SET output = $2 WHERE id = $1")
        .bind(INSTANCE)
        .bind(out)
        .execute(pool)
        .await
        .unwrap();
}

async fn texts(pool: &PgPool, registry: &ConnectionRegistry) -> Vec<String> {
    let mut req = tonic::Request::new(HistoryRequest { conversation_ref: "c1".into(), before: String::new(), limit: 0 });
    req.metadata_mut().insert(CRED_HEADER, MetadataValue::try_from("cred-out").unwrap());
    req.metadata_mut().insert(INSTANCE_HEADER, MetadataValue::try_from(INSTANCE).unwrap());
    history(pool, registry, req).await.unwrap().into_inner().messages.into_iter().map(|m| m.text).collect()
}

fn attach(registry: &ConnectionRegistry, reply_mode: ReplyMode) -> tokio_util::sync::CancellationToken {
    let (tx, _rx) = mpsc::channel(4);
    std::mem::forget(_rx);
    let (token, _id) = registry.attach_session(
        INSTANCE.into(),
        Features { reply_mode: reply_mode as i32, ..Default::default() },
        tx,
        "h".into(),
    );
    (*token).clone()
}

#[tokio::test]
async fn history_follows_the_declared_reply_mode_capped_by_the_instance() {
    let (pool, _g) = world().await;
    let registry = ConnectionRegistry::new();

    // no session, defaults: narrated, unchanged from today
    assert_eq!(texts(&pool, &registry).await, ["question", "checking", "full answer"]);

    let _a = attach(&registry, ReplyMode::Final);
    assert_eq!(texts(&pool, &registry).await, ["question", "full answer"], "final: the interim row is omitted");

    // the operator cap lowers a narrated declaration; read per request
    let registry2 = ConnectionRegistry::new();
    let _b = attach(&registry2, ReplyMode::Narrated);
    assert_eq!(texts(&pool, &registry2).await, ["question", "checking", "full answer"]);
    set_output(&pool, serde_json::json!({"reply_max": "final"})).await;
    assert_eq!(texts(&pool, &registry2).await, ["question", "full answer"]);
    set_output(&pool, serde_json::json!({"reply_max": "summary"})).await;
    assert_eq!(texts(&pool, &registry2).await, ["question", "gist"], "summary: the delivered summary replaces the text");

    // an undeclaring adapter gets reply_default
    let registry3 = ConnectionRegistry::new();
    let _c = attach(&registry3, ReplyMode::Unspecified);
    set_output(&pool, serde_json::json!({"reply_max": "narrated", "reply_default": "summary"})).await;
    assert_eq!(texts(&pool, &registry3).await, ["question", "gist"]);
    set_output(&pool, serde_json::json!({"reply_max": "narrated", "reply_default": "final"})).await;
    assert_eq!(texts(&pool, &registry3).await, ["question", "full answer"]);

    // summary mode with a final row that has no summary omits it (never the full text)
    sqlx::query("UPDATE message SET delivered_summary = NULL").execute(&pool).await.unwrap();
    set_output(&pool, serde_json::json!({"reply_max": "summary"})).await;
    assert_eq!(texts(&pool, &registry3).await, ["question"]);
}

#[tokio::test]
async fn turn_output_reads_the_current_settings_and_the_sessions_declared_features() {
    let (pool, _g) = world().await;
    let registry = ConnectionRegistry::new();
    let (s, f) = turn_output(&pool, &registry, INSTANCE, None).await.unwrap();
    assert_eq!((s, f), (OutputSettings::default(), Features::default()), "no session: nothing declared");

    let (tx, _rx) = mpsc::channel(4);
    let (_t, id) = registry.attach_session(
        INSTANCE.into(),
        Features { reply_mode: ReplyMode::Summary as i32, tool_activity: 2, ..Default::default() },
        tx,
        "h".into(),
    );
    set_output(&pool, serde_json::json!({"tool_activity_max": "detail"})).await;
    let (s, f) = turn_output(&pool, &registry, INSTANCE, Some(id)).await.unwrap();
    assert_eq!(s.tool_activity_max, ToolLevel::Detail);
    assert_eq!((f.reply_mode, f.tool_activity), (3, 2), "the DECLARED values, not the echo");
    let e = effective_output(&s, f.reply_mode, f.tool_activity, Verification::AdapterAttested, true, false);
    assert_eq!((e.reply, e.reply_ceiling, e.tool_activity), (ReplyLevel::Summary, ReplyLevel::Narrated, ToolLevel::Detail));
}

#[tokio::test]
async fn history_uses_the_least_exposing_live_session_and_reply_default_with_none() {
    let (pool, _g) = world().await;
    let registry = ConnectionRegistry::new();
    set_output(&pool, serde_json::json!({"reply_default": "final"})).await;
    assert_eq!(texts(&pool, &registry).await, ["question", "full answer"], "no live session: reply_default");
    let _a = attach(&registry, ReplyMode::Narrated);
    let _b = attach(&registry, ReplyMode::Summary);
    assert_eq!(texts(&pool, &registry).await, ["question", "gist"], "narrated + summary sessions: summary");
}
