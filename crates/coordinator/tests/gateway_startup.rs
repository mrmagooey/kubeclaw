//! The startup checks of the embeddings operation (spec §3.6): a bad config aborts, and so does an
//! upstream the broker catalog does not carry. `main` calls exactly these two functions.
use kubeclaw_broker::Catalog;
use kubeclaw_coordinator::gateway::GatewayConfig;

fn catalog(entries: serde_json::Value) -> Catalog {
    Catalog::from_json(&serde_json::json!({ "entries": entries })).unwrap()
}
fn host(id: &str) -> serde_json::Value {
    serde_json::json!({"id": id, "host": "h.example", "port": 8080, "scheme": "http", "position": "header", "base_url_envs": {}})
}
fn cfg(pairs: &'static [(&'static str, &'static str)]) -> anyhow::Result<GatewayConfig> {
    GatewayConfig::from_lookup(|k| {
        pairs
            .iter()
            .find(|(n, _)| *n == k)
            .map(|(_, v)| v.to_string())
    })
}
const UP: (&str, &str) = ("KUBECLAW_GATEWAY_EMBEDDINGS_UPSTREAM", "embeddings");
const MODELS: (&str, &str) = ("KUBECLAW_GATEWAY_EMBEDDINGS_MODELS", "m");

#[test]
fn a_bad_embeddings_config_aborts_startup_and_a_good_one_passes_both_checks() {
    // bad configs: stray variable, upstream without models, the gateway's own entry
    assert!(cfg(&[MODELS]).is_err(), "models without an upstream");
    assert!(cfg(&[UP]).is_err(), "upstream without models");
    assert!(cfg(&[
        ("KUBECLAW_GATEWAY_EMBEDDINGS_UPSTREAM", "kubeclaw-gateway"),
        MODELS
    ])
    .is_err());
    // an operator-named id/path that could smuggle a different credential or URL is refused
    assert!(cfg(&[("KUBECLAW_GATEWAY_EMBEDDINGS_UPSTREAM", "Bad/Id"), MODELS]).is_err());
    assert!(cfg(&[UP, MODELS, ("KUBECLAW_GATEWAY_EMBEDDINGS_PATH", "/a?b=c")]).is_err());
    // positive control: the good config parses and passes the catalog check
    let good = cfg(&[UP, MODELS]).unwrap();
    good.check_catalog(&catalog(serde_json::json!([host("embeddings")])))
        .unwrap();
}

#[test]
fn an_upstream_missing_from_the_catalog_or_not_a_host_entry_aborts_startup() {
    let good = cfg(&[UP, MODELS]).unwrap();
    let missing = good.check_catalog(&catalog(serde_json::json!([host("other")])));
    assert!(missing.unwrap_err().to_string().contains("names no entry"));
    let tunnel =
        serde_json::json!({"id": "embeddings", "tunnel_host": "192.0.2.1", "tunnel_port": 9});
    assert!(good
        .check_catalog(&catalog(serde_json::json!([tunnel])))
        .is_err());
    // embeddings not configured: nothing to check, even against an empty catalog
    assert!(cfg(&[])
        .unwrap()
        .check_catalog(&catalog(serde_json::json!([])))
        .is_ok());
}

#[derive(Clone, Default)]
struct Buf(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
impl std::io::Write for Buf {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Buf {
    type Writer = Buf;
    fn make_writer(&'a self) -> Buf {
        self.clone()
    }
}

static LOGS: std::sync::LazyLock<Buf> = std::sync::LazyLock::new(|| {
    let buf = Buf::default();
    // Global, not per-thread: tracing caches a callsite's interest, and the other tests in this
    // binary reach the same `warn!` on other threads.
    let _ = tracing::subscriber::set_global_default(
        tracing_subscriber::fmt()
            .with_writer(buf.clone())
            .with_ansi(false)
            .finish(),
    );
    buf
});

/// An unauthenticated local provider is legitimate (so no error), but an embeddings upstream
/// without a `credential_ref` sends every call unauthenticated: warn once at startup.
/// (Unique upstream ids keep this test's lines apart from other tests' warnings.)
#[test]
fn an_embeddings_upstream_without_a_credential_ref_warns_and_one_with_it_does_not() {
    let logged = || String::from_utf8(LOGS.0.lock().unwrap().clone()).unwrap();
    let _ = &*LOGS;
    let c = |id: &'static str| {
        GatewayConfig::from_lookup(|k| match k {
            "KUBECLAW_GATEWAY_EMBEDDINGS_UPSTREAM" => Some(id.to_string()),
            "KUBECLAW_GATEWAY_EMBEDDINGS_MODELS" => Some("m".into()),
            _ => None,
        })
        .unwrap()
    };
    let mut with_ref = host("emb-authed");
    with_ref["credential_ref"] = serde_json::json!({"kind":"Secret","name":"n","key":"k"});
    c("emb-authed")
        .check_catalog(&catalog(serde_json::json!([with_ref])))
        .unwrap();
    assert!(
        !logged().contains("emb-authed"),
        "positive control: an authenticated entry is silent: {}",
        logged()
    );
    c("emb-bare")
        .check_catalog(&catalog(serde_json::json!([host("emb-bare")])))
        .expect("a warning, never an error");
    let out = logged();
    let line = out
        .lines()
        .find(|l| l.contains("emb-bare"))
        .unwrap_or_else(|| panic!("no warning logged: {out}"));
    assert!(
        line.contains("WARN") && line.contains("credential_ref"),
        "{line}"
    );
}

#[test]
fn a_verify_entry_is_not_a_valid_embeddings_upstream() {
    let verify = serde_json::json!({"id":"embeddings","algorithm":"hmac_sha256","credential_ref":{"kind":"Secret","name":"n","key":"k"}});
    assert!(cfg(&[UP, MODELS])
        .unwrap()
        .check_catalog(&catalog(serde_json::json!([verify])))
        .is_err());
}

const CUP: (&str, &str) = ("KUBECLAW_GATEWAY_CHAT_UPSTREAM", "chat");
const CMODELS: (&str, &str) = ("KUBECLAW_GATEWAY_CHAT_MODELS", "m");

#[test]
fn a_bad_chat_config_aborts_startup_and_a_good_one_passes_both_checks() {
    assert!(cfg(&[CMODELS]).is_err(), "models without an upstream");
    assert!(cfg(&[CUP]).is_err(), "upstream without models");
    assert!(cfg(&[
        ("KUBECLAW_GATEWAY_CHAT_UPSTREAM", "kubeclaw-gateway"),
        CMODELS
    ])
    .is_err());
    assert!(cfg(&[("KUBECLAW_GATEWAY_CHAT_UPSTREAM", "Bad/Id"), CMODELS]).is_err());
    assert!(cfg(&[CUP, CMODELS, ("KUBECLAW_GATEWAY_CHAT_PATH", "/a?b=c")]).is_err());
    let good = cfg(&[CUP, CMODELS]).unwrap();
    good.check_catalog(&catalog(serde_json::json!([host("chat")])))
        .unwrap();
}

#[test]
fn a_chat_upstream_missing_from_the_catalog_or_not_a_host_entry_aborts_startup() {
    let good = cfg(&[CUP, CMODELS]).unwrap();
    let missing = good.check_catalog(&catalog(serde_json::json!([host("other")])));
    let e = missing.unwrap_err().to_string();
    assert!(
        e.contains("names no entry") && e.contains("KUBECLAW_GATEWAY_CHAT_UPSTREAM"),
        "{e}"
    );
    let tunnel = serde_json::json!({"id": "chat", "tunnel_host": "192.0.2.1", "tunnel_port": 9});
    assert!(good
        .check_catalog(&catalog(serde_json::json!([tunnel])))
        .is_err());
    let verify = serde_json::json!({"id":"chat","algorithm":"hmac_sha256","credential_ref":{"kind":"Secret","name":"n","key":"k"}});
    assert!(good
        .check_catalog(&catalog(serde_json::json!([verify])))
        .is_err());
    // an embeddings entry present does not satisfy chat: each operation is checked on its own
    let both = cfg(&[UP, MODELS, CUP, CMODELS]).unwrap();
    assert!(both
        .check_catalog(&catalog(serde_json::json!([host("embeddings")])))
        .is_err());
    assert!(both
        .check_catalog(&catalog(serde_json::json!([
            host("embeddings"),
            host("chat")
        ])))
        .is_ok());
}

#[test]
fn one_catalog_entry_may_serve_embeddings_and_chat() {
    let c = cfg(&[
        ("KUBECLAW_GATEWAY_EMBEDDINGS_UPSTREAM", "openai"),
        MODELS,
        ("KUBECLAW_GATEWAY_CHAT_UPSTREAM", "openai"),
        CMODELS,
    ])
    .unwrap();
    c.check_catalog(&catalog(serde_json::json!([host("openai")])))
        .unwrap();
}

/// The credential-less warning names the operation (unique ids keep lines apart).
#[test]
fn a_chat_upstream_without_a_credential_ref_warns_naming_chat_and_one_with_it_does_not() {
    let logged = || String::from_utf8(LOGS.0.lock().unwrap().clone()).unwrap();
    let _ = &*LOGS;
    let c = |id: &'static str| {
        GatewayConfig::from_lookup(|k| match k {
            "KUBECLAW_GATEWAY_CHAT_UPSTREAM" => Some(id.to_string()),
            "KUBECLAW_GATEWAY_CHAT_MODELS" => Some("m".into()),
            _ => None,
        })
        .unwrap()
    };
    let mut with_ref = host("chat-authed");
    with_ref["credential_ref"] = serde_json::json!({"kind":"Secret","name":"n","key":"k"});
    c("chat-authed")
        .check_catalog(&catalog(serde_json::json!([with_ref])))
        .unwrap();
    assert!(
        !logged().contains("chat-authed"),
        "positive control: authenticated is silent: {}",
        logged()
    );
    c("chat-bare")
        .check_catalog(&catalog(serde_json::json!([host("chat-bare")])))
        .expect("a warning, never an error");
    let out = logged();
    let line = out
        .lines()
        .find(|l| l.contains("chat-bare"))
        .unwrap_or_else(|| panic!("no warning: {out}"));
    assert!(
        line.contains("WARN") && line.contains("credential_ref"),
        "{line}"
    );
    // The operation is named by a FIELD the entry id cannot satisfy (tracing Debug-quotes it);
    // positive control: an embeddings upstream reports its own name through the same code.
    assert!(
        line.contains(r#"operation="chat""#) && !line.contains(r#"operation="embeddings""#),
        "{line}"
    );
    let emb = GatewayConfig::from_lookup(|k| match k {
        "KUBECLAW_GATEWAY_EMBEDDINGS_UPSTREAM" => Some("emb-bare-ctl".to_string()),
        "KUBECLAW_GATEWAY_EMBEDDINGS_MODELS" => Some("m".into()),
        _ => None,
    })
    .unwrap();
    emb.check_catalog(&catalog(serde_json::json!([host("emb-bare-ctl")])))
        .unwrap();
    let out = logged();
    let eline = out
        .lines()
        .find(|l| l.contains("emb-bare-ctl"))
        .unwrap_or_else(|| panic!("no warning: {out}"));
    assert!(
        eline.contains(r#"operation="embeddings""#) && !eline.contains(r#"operation="chat""#),
        "{eline}"
    );
}
