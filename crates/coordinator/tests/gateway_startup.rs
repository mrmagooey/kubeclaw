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
