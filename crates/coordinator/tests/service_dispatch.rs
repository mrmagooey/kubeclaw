//! Dispatch resolution (spec 5.1): named operator services, templates, `user_services`, DIRECT-only per-user credentials.

mod common;

use std::collections::HashMap;
use std::sync::Arc;

use common::{
    done, grant_both, insert_channel, insert_user, result_text, seed_external_secret, seed_service,
    seed_shared_secret, seed_user_secret, test_deps, tool_call, turn_ctx, RecordingSink, SeedService,
};
use kubeclaw_broker::service_policy::ServicePolicy;
use kubeclaw_broker::token::{ServicePosition, SvcSecret};
use kubeclaw_broker::{Catalog, CatalogEntry, CredentialPosition, Destination, SecretRef};
use kubeclaw_coordinator::jobs::JobResult;
use kubeclaw_coordinator::llm::FakeLlm;
use kubeclaw_coordinator::secrets::resolve::{
    map_broker_codes, resolve_capability_user_credentials, resolve_named, resolve_tool_grant,
    resolve_user_service, ResolveDeps, ResolveError, ServiceContext, TurnOrigin,
};
use kubeclaw_coordinator::turn::{run_turn, TurnContext, TurnDeps};
use kubeclaw_coordinator::FakeJobRunner;
use kubeclaw_store::PrincipalId;
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

const BROKER: &str = "http://broker.test:8443";
const CHAN: &str = "chan-a";

fn brave_catalog() -> Catalog {
    Catalog {
        entries: vec![CatalogEntry {
            requests: None,
            websocket: false,
            id: "brave".to_string(),
            destination: Destination::Host {
                host: "api.brave.test".into(),
                port: 443,
            },
            scheme: Default::default(),
            position: CredentialPosition::Header,
            base_url_envs: Default::default(),
            credential_ref: Some(SecretRef {
                kind: "Secret".into(),
                name: "broker-credentials".into(),
                key: "brave".into(),
            }),
        }],
    }
}

fn policy(host_pattern: &str) -> Option<Arc<ServicePolicy>> {
    Some(Arc::new(
        serde_json::from_value(json!({ "host_patterns": [host_pattern] })).expect("a valid policy"),
    ))
}

fn ctx(policy: Option<Arc<ServicePolicy>>) -> ServiceContext {
    ServiceContext {
        catalog: Arc::new(brave_catalog()),
        policy,
        broker_base_url: BROKER.to_string(),
    }
}

struct W {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
}

async fn world() -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    W { pool, _g: g }
}

impl W {
    async fn service(
        &self,
        name: &str,
        owner: Option<Uuid>,
        scope: &str,
        status: &str,
        secret: Option<&str>,
    ) -> Uuid {
        let id = Uuid::new_v4();
        seed_service(
            &self.pool,
            &SeedService {
                id,
                name,
                owner,
                scope,
                status,
                shared_secret: secret,
            },
        )
        .await;
        id
    }
    async fn disable(&self, user: Uuid) {
        sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
            .bind(user)
            .execute(&self.pool)
            .await
            .unwrap();
    }
}

fn direct() -> TurnOrigin {
    TurnOrigin::direct()
}

#[test]
fn turn_origin_defaults_to_not_direct() {
    assert_eq!(TurnOrigin::default(), TurnOrigin::not_direct());
    assert!(!TurnOrigin::default().direct);
    assert!(direct().direct);
}

#[test]
fn error_texts_are_the_documented_user_messages() {
    let n = |s: &str| s.to_string();
    assert_eq!(
        ResolveError::NotKeyed { name: n("crm") }.user_message(),
        "This needs your key for crm \u{2014} in a direct message send `/secret crm`"
    );
    assert_eq!(
        ResolveError::Pending { name: n("crm") }.user_message(),
        "crm is awaiting admin approval"
    );
    assert_eq!(
        ResolveError::Unavailable { name: n("crm") }.user_message(),
        "crm is not available"
    );
    assert_eq!(
        ResolveError::NeedsDirect { name: n("crm") }.user_message(),
        "crm needs a direct conversation"
    );
    assert_eq!(
        ResolveError::Unknown { name: n("crm") }.user_message(),
        "Unknown service \"crm\""
    );
    let long = ResolveError::Unknown {
        name: "x\ny".repeat(100),
    }
    .user_message();
    assert!(
        long.len() < 200 && !long.contains('\n'),
        "bounded and escaped: {long}"
    );
    assert!(ResolveError::Unknown { name: n("") }
        .user_message()
        .contains("`service` argument"));
}

#[tokio::test]
async fn a_catalog_id_or_an_unknown_name_is_not_a_service() {
    let w = world().await;
    let alice = insert_user(&w.pool, "alice").await.0;
    let c = ctx(policy("*.acme.test"));
    let deps = ResolveDeps::new(&w.pool, &c);
    assert_eq!(
        resolve_named(&deps, alice, &direct(), "brave").await,
        Ok(None)
    );
    assert_eq!(
        resolve_named(&deps, alice, &direct(), "never-heard-of-it").await,
        Ok(None),
        "a dangling id is left to the runner's own catalog check, exactly as before"
    );
}

#[tokio::test]
async fn an_operator_shared_service_resolves_to_an_ownerless_descriptor_in_any_turn() {
    let w = world().await;
    let alice = insert_user(&w.pool, "alice").await.0;
    seed_shared_secret(&w.pool, "acme-key").await;
    let id = w
        .service("acme", None, "shared", "active", Some("acme-key"))
        .await;
    let c = ctx(None); // no boundary policy needed for an operator service
    let deps = ResolveDeps::new(&w.pool, &c);
    for origin in [TurnOrigin::direct(), TurnOrigin::not_direct()] {
        let d = resolve_named(&deps, alice, &origin, "acme")
            .await
            .unwrap()
            .expect("a descriptor");
        assert_eq!(d.id, id);
        assert_eq!(d.owner, None);
        assert!(!d.template);
        assert_eq!(
            (d.host.as_str(), d.port, d.path_prefix.as_str()),
            ("api.acme.test", 443, "")
        );
        assert_eq!(d.position, ServicePosition::Bearer);
        assert_eq!(
            d.secret,
            SvcSecret::Managed {
                key: "acme-key".to_string()
            }
        );
    }
}

#[tokio::test]
async fn an_external_shared_secret_becomes_an_external_descriptor() {
    let w = world().await;
    let alice = insert_user(&w.pool, "alice").await.0;
    seed_external_secret(&w.pool, "ext-key", "k8s:acme-creds#token").await;
    w.service("acme", None, "shared", "active", Some("ext-key"))
        .await;
    let c = ctx(None);
    let d = resolve_named(&ResolveDeps::new(&w.pool, &c), alice, &direct(), "acme")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        d.secret,
        SvcSecret::External {
            r#ref: "k8s:acme-creds#token".to_string()
        }
    );
}

#[tokio::test]
async fn a_shared_service_whose_secret_is_gone_or_whose_status_is_not_active_is_refused() {
    let w = world().await;
    let alice = insert_user(&w.pool, "alice").await.0;
    w.service("nokey", None, "shared", "active", Some("missing-secret"))
        .await;
    seed_shared_secret(&w.pool, "k").await;
    for (name, status) in [
        ("dis", "disabled"),
        ("rej", "rejected"),
        ("del", "deleting"),
    ] {
        w.service(name, None, "shared", status, Some("k")).await;
    }
    w.service("pend", None, "shared", "pending", Some("k"))
        .await;
    let c = ctx(None);
    let deps = ResolveDeps::new(&w.pool, &c);
    let n = |s: &str| s.to_string();
    assert_eq!(
        resolve_named(&deps, alice, &direct(), "nokey").await,
        Err(ResolveError::Unavailable { name: n("nokey") })
    );
    for name in ["dis", "rej", "del"] {
        assert_eq!(
            resolve_named(&deps, alice, &direct(), name).await,
            Err(ResolveError::Unavailable { name: n(name) }),
            "{name}"
        );
    }
    assert_eq!(
        resolve_named(&deps, alice, &direct(), "pend").await,
        Err(ResolveError::Pending { name: n("pend") })
    );
}

/// R-C: a template descriptor is marked `template: true`, owned by the turn principal, and needs NO boundary policy (mode A).
#[tokio::test]
async fn a_template_needs_a_direct_turn_an_enabled_user_and_a_key_but_no_policy() {
    let w = world().await;
    let alice = insert_user(&w.pool, "alice").await.0;
    let tmpl = w.service("crm", None, "per_user", "active", None).await;
    let n = |s: &str| s.to_string();
    let none = ctx(None); // mode A: no policy file at all
    let deps = ResolveDeps::new(&w.pool, &none);

    // Not keyed yet.
    assert_eq!(
        resolve_named(&deps, alice, &direct(), "crm").await,
        Err(ResolveError::NotKeyed { name: n("crm") })
    );
    seed_user_secret(&w.pool, alice, &tmpl.to_string()).await;

    // Keyed and DIRECT: a template descriptor over the user's key, bound to this service.
    let d = resolve_named(&deps, alice, &direct(), "crm")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(d.id, tmpl);
    assert_eq!(d.owner, Some(alice));
    assert!(
        d.template,
        "an operator template is marked so the broker skips host_patterns"
    );
    assert_eq!(
        d.secret,
        SvcSecret::Managed {
            key: tmpl.to_string()
        }
    );
    // A policy that does not admit the host changes nothing for a template.
    let other = ctx(policy("*.elsewhere.test"));
    assert!(
        resolve_named(&ResolveDeps::new(&w.pool, &other), alice, &direct(), "crm")
            .await
            .unwrap()
            .unwrap()
            .template
    );

    // Not DIRECT: refused before the key is even looked at.
    assert_eq!(
        resolve_named(&deps, alice, &TurnOrigin::not_direct(), "crm").await,
        Err(ResolveError::NeedsDirect { name: n("crm") })
    );

    // A disabled user is never minted a per-user credential (spec 5.6).
    w.disable(alice).await;
    assert_eq!(
        resolve_named(&deps, alice, &direct(), "crm").await,
        Err(ResolveError::Unavailable { name: n("crm") })
    );
}

/// A user-owned service still needs a present policy that admits its host and port.
#[tokio::test]
async fn an_owned_service_needs_an_admitting_policy_and_is_not_marked_template() {
    let w = world().await;
    let alice = insert_user(&w.pool, "alice").await.0;
    let mine = w
        .service("mine", Some(alice), "per_user", "active", None)
        .await;
    seed_user_secret(&w.pool, alice, &mine.to_string()).await;
    let n = |s: &str| s.to_string();
    let admit = ctx(policy("*.acme.test"));
    let d = resolve_user_service(
        &ResolveDeps::new(&w.pool, &admit),
        alice,
        &direct(),
        "mine",
        &[],
    )
    .await
    .unwrap();
    assert!(!d.template);
    assert_eq!(d.owner, Some(alice));
    for c in [ctx(None), ctx(policy("*.elsewhere.test"))] {
        assert_eq!(
            resolve_user_service(
                &ResolveDeps::new(&w.pool, &c),
                alice,
                &direct(),
                "mine",
                &[]
            )
            .await,
            Err(ResolveError::Unavailable { name: n("mine") })
        );
    }
    w.disable(alice).await;
    assert_eq!(
        resolve_user_service(
            &ResolveDeps::new(&w.pool, &admit),
            alice,
            &direct(),
            "mine",
            &[]
        )
        .await,
        Err(ResolveError::Unavailable { name: n("mine") }),
        "a disabled user's own service is not minted either"
    );
}

/// R11: a PENDING user (registration `approval` mode, not yet approved) is never minted a per-user credential, for an
/// owned service or an operator template. Active control first, in the same test.
#[tokio::test]
async fn a_pending_user_is_never_minted_a_per_user_credential() {
    let w = world().await;
    let alice = insert_user(&w.pool, "alice").await.0;
    let mine = w
        .service("mine", Some(alice), "per_user", "active", None)
        .await;
    seed_user_secret(&w.pool, alice, &mine.to_string()).await;
    let tmpl = w
        .service("crm", None, "per_user", "active", None)
        .await;
    seed_user_secret(&w.pool, alice, &tmpl.to_string()).await;
    let c = ctx(policy("*.acme.test"));
    let deps = ResolveDeps::new(&w.pool, &c);
    assert!(
        resolve_user_service(&deps, alice, &direct(), "mine", &[])
            .await
            .is_ok(),
        "control: an active user resolves their own service"
    );
    assert!(
        resolve_named(&deps, alice, &direct(), "crm").await.unwrap().is_some(),
        "control: an active user resolves the template"
    );
    sqlx::query(r#"UPDATE "user" SET status = 'pending' WHERE id = $1"#)
        .bind(alice)
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(
        resolve_user_service(&deps, alice, &direct(), "mine", &[]).await,
        Err(ResolveError::Unavailable {
            name: "mine".to_string()
        })
    );
    assert_eq!(
        resolve_named(&deps, alice, &direct(), "crm").await,
        Err(ResolveError::Unavailable {
            name: "crm".to_string()
        })
    );
}

/// P4 (coordinator half): the descriptor names the TURN principal and only that principal's key makes a service keyed; another user's
/// key never counts.
#[tokio::test]
async fn p4_template_descriptor_owner_is_the_turn_principal_never_another_users_key() {
    let w = world().await;
    let alice = insert_user(&w.pool, "alice").await.0;
    let bob = insert_user(&w.pool, "bob").await.0;
    let tmpl = w.service("crm", None, "per_user", "active", None).await;
    seed_user_secret(&w.pool, alice, &tmpl.to_string()).await;
    let c = ctx(None);
    let deps = ResolveDeps::new(&w.pool, &c);

    let for_alice = resolve_named(&deps, alice, &direct(), "crm")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(for_alice.owner, Some(alice));
    assert_eq!(
        resolve_named(&deps, bob, &direct(), "crm").await,
        Err(ResolveError::NotKeyed {
            name: "crm".to_string()
        }),
        "Alice's key does not make the template keyed for Bob"
    );
    seed_user_secret(&w.pool, bob, &tmpl.to_string()).await;
    let for_bob = resolve_named(&deps, bob, &direct(), "crm")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(for_bob.owner, Some(bob));
    assert_ne!(for_bob.owner, for_alice.owner);
}

/// P8: per-user credentials are never minted outside a DIRECT turn -- templates, own services, and `user_services`.
#[tokio::test]
async fn p8_per_user_credentials_never_minted_outside_direct_turn() {
    let w = world().await;
    let alice = insert_user(&w.pool, "alice").await.0;
    let tmpl = w.service("crm", None, "per_user", "active", None).await;
    let mine = w
        .service("mine", Some(alice), "per_user", "active", None)
        .await;
    for id in [tmpl, mine] {
        seed_user_secret(&w.pool, alice, &id.to_string()).await;
    }
    seed_shared_secret(&w.pool, "k").await;
    w.service("acme", None, "shared", "active", Some("k")).await;
    let c = ctx(policy("*.acme.test"));
    let deps = ResolveDeps::new(&w.pool, &c);
    let not_direct = TurnOrigin::not_direct();

    // Every per-user path is refused...
    assert!(matches!(
        resolve_named(&deps, alice, &not_direct, "crm").await,
        Err(ResolveError::NeedsDirect { .. })
    ));
    assert!(matches!(
        resolve_user_service(&deps, alice, &not_direct, "mine", &[]).await,
        Err(ResolveError::NeedsDirect { .. })
    ));
    assert!(matches!(
        resolve_tool_grant(
            &deps,
            alice,
            &not_direct,
            &["crm".to_string()],
            false,
            &json!({})
        )
        .await,
        Err(ResolveError::NeedsDirect { .. })
    ));
    assert!(matches!(
        resolve_tool_grant(
            &deps,
            alice,
            &not_direct,
            &[],
            true,
            &json!({"service": "mine"})
        )
        .await,
        Err(ResolveError::NeedsDirect { .. })
    ));
    // ...the same calls succeed in a DIRECT turn (positive control)...
    assert!(resolve_named(&deps, alice, &direct(), "crm")
        .await
        .unwrap()
        .is_some());
    assert!(resolve_user_service(&deps, alice, &direct(), "mine", &[])
        .await
        .is_ok());
    // ...and an operator SHARED service needs no DIRECT turn.
    let g = resolve_tool_grant(
        &deps,
        alice,
        &not_direct,
        &["acme".to_string()],
        false,
        &json!({}),
    )
    .await
    .unwrap();
    assert_eq!(g.descriptors.len(), 1);
    assert!(g.per_user_names.is_empty());
}

#[tokio::test]
async fn resolve_user_service_picks_own_services_and_templates_with_the_documented_refusals() {
    let w = world().await;
    let alice = insert_user(&w.pool, "alice").await.0;
    let bob = insert_user(&w.pool, "bob").await.0;
    let mine = w
        .service("mine", Some(alice), "per_user", "active", None)
        .await;
    seed_user_secret(&w.pool, alice, &mine.to_string()).await;
    let pending = w
        .service("wip", Some(alice), "per_user", "pending", None)
        .await;
    seed_user_secret(&w.pool, alice, &pending.to_string()).await;
    w.service("gone", Some(alice), "per_user", "deleting", None)
        .await;
    let tmpl = w.service("crm", None, "per_user", "active", None).await;
    seed_user_secret(&w.pool, alice, &tmpl.to_string()).await;
    seed_shared_secret(&w.pool, "k").await;
    w.service("acme", None, "shared", "active", Some("k")).await;
    // A name that is both an own service and an operator template: the DB exclusion trigger (migration 0035) normally forbids it, so the
    // trigger is switched off just for this fixture; the resolver must still refuse the ambiguity (defence in depth).
    sqlx::query("ALTER TABLE service DISABLE TRIGGER USER")
        .execute(&w.pool)
        .await
        .unwrap();
    w.service("dup", Some(alice), "per_user", "active", None)
        .await;
    w.service("dup", None, "per_user", "active", None).await;
    sqlx::query("ALTER TABLE service ENABLE TRIGGER USER")
        .execute(&w.pool)
        .await
        .unwrap();
    let c = ctx(policy("*.acme.test"));
    let deps = ResolveDeps::new(&w.pool, &c);
    let n = |s: &str| s.to_string();

    let own = resolve_user_service(&deps, alice, &direct(), "mine", &[])
        .await
        .unwrap();
    assert_eq!((own.id, own.owner), (mine, Some(alice)));
    assert_eq!(
        resolve_user_service(&deps, alice, &direct(), "crm", &[])
            .await
            .unwrap()
            .id,
        tmpl,
        "a template is selectable"
    );
    assert_eq!(
        resolve_user_service(&deps, alice, &direct(), "crm", &[n("crm")]).await,
        Err(ResolveError::Unknown { name: n("crm") }),
        "a template the tool already names is not also selectable by the argument"
    );
    assert_eq!(
        resolve_user_service(&deps, alice, &direct(), "wip", &[]).await,
        Err(ResolveError::Pending { name: n("wip") })
    );
    assert_eq!(
        resolve_user_service(&deps, alice, &direct(), "gone", &[]).await,
        Err(ResolveError::Unavailable { name: n("gone") })
    );
    assert_eq!(
        resolve_user_service(&deps, alice, &direct(), "acme", &[]).await,
        Err(ResolveError::Unknown { name: n("acme") }),
        "a shared service is named by the manifest, not chosen"
    );
    assert_eq!(
        resolve_user_service(&deps, alice, &direct(), "dup", &[]).await,
        Err(ResolveError::Unavailable { name: n("dup") })
    );
    assert_eq!(
        resolve_user_service(&deps, alice, &direct(), "nope", &[]).await,
        Err(ResolveError::Unknown { name: n("nope") })
    );
    assert_eq!(
        resolve_user_service(&deps, alice, &direct(), "Bad Name", &[]).await,
        Err(ResolveError::Unknown {
            name: n("Bad Name")
        })
    );
    // Another user's service is invisible: owner == turn principal is the only way in.
    assert_eq!(
        resolve_user_service(&deps, bob, &direct(), "mine", &[]).await,
        Err(ResolveError::Unknown { name: n("mine") })
    );
    // Unkeyed own service.
    w.service("fresh", Some(alice), "per_user", "active", None)
        .await;
    assert_eq!(
        resolve_user_service(&deps, alice, &direct(), "fresh", &[]).await,
        Err(ResolveError::NotKeyed { name: n("fresh") })
    );
}

#[tokio::test]
async fn resolve_tool_grant_builds_descriptors_envs_and_the_user_service_env() {
    let w = world().await;
    let alice = insert_user(&w.pool, "alice").await.0;
    seed_shared_secret(&w.pool, "k").await;
    let acme = w
        .service("acme-crm", None, "shared", "active", Some("k"))
        .await;
    let mine = w
        .service("mine", Some(alice), "per_user", "active", None)
        .await;
    seed_user_secret(&w.pool, alice, &mine.to_string()).await;
    let c = ctx(policy("*.acme.test"));
    let deps = ResolveDeps::new(&w.pool, &c);
    let creds: Vec<String> = ["brave", "acme-crm", "acme-crm", "unknown-id"]
        .iter()
        .map(|s| s.to_string())
        .collect();

    let g = resolve_tool_grant(
        &deps,
        alice,
        &direct(),
        &creds,
        true,
        &json!({"service": "mine"}),
    )
    .await
    .unwrap();
    assert_eq!(
        g.descriptors.len(),
        2,
        "one for acme-crm (deduplicated), one for the user's service"
    );
    assert_eq!(
        g.service_ids,
        vec!["acme-crm".to_string()],
        "only resolved service names leave the catalog path"
    );
    assert_eq!(
        g.envs["KUBECLAW_SERVICE_ACME_CRM_URL"],
        format!("{BROKER}/s/{acme}")
    );
    assert_eq!(g.envs["KUBECLAW_SERVICE_URL"], format!("{BROKER}/s/{mine}"));
    assert_eq!(g.per_user_names, vec!["mine".to_string()]);

    // The `service` argument is required and must be a string.
    for args in [json!({}), json!({"service": 7}), json!({"service": ""})] {
        let e = resolve_tool_grant(&deps, alice, &direct(), &[], true, &args)
            .await
            .unwrap_err();
        assert!(
            matches!(e, ResolveError::Unknown { ref name } if name.is_empty()),
            "{args}: {e:?}"
        );
    }
    // A tool without the flag ignores a `service` argument entirely.
    let g = resolve_tool_grant(
        &deps,
        alice,
        &direct(),
        &[],
        false,
        &json!({"service": "mine"}),
    )
    .await
    .unwrap();
    assert!(g.is_empty());
    // No broker origin configured: nothing can be pointed at, so fail closed.
    let no_origin = ServiceContext {
        broker_base_url: String::new(),
        ..ctx(policy("*.acme.test"))
    };
    assert!(matches!(
        resolve_tool_grant(
            &ResolveDeps::new(&w.pool, &no_origin),
            alice,
            &direct(),
            &["acme-crm".to_string()],
            false,
            &json!({})
        )
        .await,
        Err(ResolveError::Unavailable { .. })
    ));
}

#[tokio::test]
async fn more_than_sixteen_services_in_one_dispatch_is_refused() {
    let w = world().await;
    let alice = insert_user(&w.pool, "alice").await.0;
    seed_shared_secret(&w.pool, "k").await;
    let mut creds = Vec::new();
    for i in 0..17 {
        let name = format!("svc-{i:02}");
        w.service(&name, None, "shared", "active", Some("k")).await;
        creds.push(name);
    }
    let c = ctx(None);
    let deps = ResolveDeps::new(&w.pool, &c);
    assert!(matches!(
        resolve_tool_grant(&deps, alice, &direct(), &creds, false, &json!({})).await,
        Err(ResolveError::Unavailable { .. })
    ));
    assert_eq!(
        resolve_tool_grant(&deps, alice, &direct(), &creds[..16], false, &json!({}))
            .await
            .unwrap()
            .descriptors
            .len(),
        16
    );
}

#[test]
fn broker_codes_become_a_hint_naming_the_users_service() {
    let mut grant = kubeclaw_coordinator::jobs::ServiceGrant::default();
    grant.per_user_names.push("crm".to_string());
    let raw = |text: &str| json!({"content": [{"type": "text", "text": text}], "isError": true});
    let body = |code: &str| format!(r#"{{"error":"x","code":"{code}"}}"#);
    let missing = map_broker_codes(raw(&body("secret_missing")), &grant);
    let text = missing["content"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["text"].as_str().unwrap().to_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        text.contains("secret_missing"),
        "the original block is kept: {text}"
    );
    assert!(
        text.contains("Your key for crm is missing") && text.contains("`/secret crm`"),
        "{text}"
    );
    let mismatch = map_broker_codes(raw(&body("binding_mismatch")), &grant);
    assert!(mismatch["content"]
        .to_string()
        .contains("no longer matches"));
    // Two per-user services: the hint names them and points at the generic command.
    grant.per_user_names.push("erp".to_string());
    let both = map_broker_codes(raw(&body("secret_missing")), &grant);
    assert!(
        both["content"].to_string().contains("crm, erp")
            && both["content"].to_string().contains("/secret <name>")
    );
    // Negatives: incidental mentions, a non-JSON body, a different code, a nested/other field, and isError:false.
    grant.per_user_names.truncate(1);
    for text in [
        "upstream said binding_mismatch".to_string(),
        "secret_missing".to_string(),
        r#"{"message":"secret_missing"}"#.to_string(),
        body("destination_denied"),
        r#"["secret_missing"]"#.to_string(),
    ] {
        assert_eq!(map_broker_codes(raw(&text), &grant), raw(&text), "{text}");
    }
    // The reference tools prefix the upstream body: `upstream returned <status> <phrase>: <body>`.
    let real = |status: &str, code: &str| {
        format!(r#"upstream returned {status}: {{"error":"x","code":"{code}"}}"#)
    };
    let m = map_broker_codes(
        raw(&real("424 Failed Dependency", "secret_missing")),
        &grant,
    );
    assert!(m["content"]
        .to_string()
        .contains("Your key for crm is missing"));
    let m = map_broker_codes(raw(&real("403 Forbidden", "binding_mismatch")), &grant);
    assert!(m["content"].to_string().contains("no longer matches"));
    let m = map_broker_codes(raw(&real("424", "secret_missing")), &grant);
    assert!(m["content"]
        .to_string()
        .contains("Your key for crm is missing"));
    for text in [
        real("403 Forbidden", "destination_denied"),
        format!(
            "{} trailing",
            real("424 Failed Dependency", "secret_missing")
        ),
        format!("see: {}", real("424", "secret_missing")),
        r#"note upstream returned 424: {"code":"secret_missing"} ok"#.to_string(),
        r#"upstream returned 42: {"code":"secret_missing"}"#.to_string(),
        r#"upstream returned 4xx: {"code":"secret_missing"}"#.to_string(),
        r#"upstream returned 424 Bad:Phrase: {"code":"secret_missing"}"#.to_string(),
    ] {
        assert_eq!(map_broker_codes(raw(&text), &grant), raw(&text), "{text}");
    }
    let prefixed_ok = json!({"content": [{"type": "text", "text": real("424", "secret_missing")}], "isError": false});
    assert_eq!(map_broker_codes(prefixed_ok.clone(), &grant), prefixed_ok);
    let not_error =
        json!({"content": [{"type": "text", "text": body("secret_missing")}], "isError": false});
    assert_eq!(map_broker_codes(not_error.clone(), &grant), not_error);
    let none = kubeclaw_coordinator::jobs::ServiceGrant::default();
    assert_eq!(
        map_broker_codes(raw(&body("secret_missing")), &none),
        raw(&body("secret_missing"))
    );
}

// ---------- turn-loop dispatch ----------

async fn tool_row(pool: &PgPool, name: &str, credentials: &[&str], user_services: bool) {
    sqlx::query(
        "INSERT INTO tool_manifest (name, image, description, args_json_schema, credentials, resources, timeout_seconds, needs_workspace, user_services) \
         VALUES ($1, $2, 'd', $3::jsonb, $4, '{}'::jsonb, 30, false, $5)",
    )
    .bind(name)
    .bind(format!("registry.example/{name}@sha256:{}", "0".repeat(64)))
    .bind(r#"{"type":"object","properties":{"service":{"type":"string"}}}"#)
    .bind(credentials.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    .bind(user_services)
    .execute(pool)
    .await
    .expect("insert tool_manifest");
}

struct Turn {
    deps: TurnDeps,
    fake_llm: Arc<FakeLlm>,
    fake_jobs: Arc<FakeJobRunner>,
    sink: Arc<RecordingSink>,
}

fn turn_deps(
    pool: &PgPool,
    script: Vec<Vec<kubeclaw_coordinator::llm::StreamEvent>>,
    canned: JobResult,
    services: ServiceContext,
) -> Turn {
    let fake_llm = Arc::new(FakeLlm::scripted(script));
    let fake_jobs = Arc::new(FakeJobRunner::new(HashMap::from([(
        "crm_lookup".to_string(),
        canned,
    )])));
    let mut deps = test_deps(pool.clone());
    deps.llm = fake_llm.clone();
    deps.jobs = fake_jobs.clone();
    deps.services = Arc::new(services);
    let sink = Arc::new(RecordingSink::default());
    deps.outbound = sink.clone();
    Turn {
        sink,
        deps,
        fake_llm,
        fake_jobs,
    }
}

fn ok_result() -> JobResult {
    JobResult::Ok(json!({"content": [{"type": "text", "text": "looked up"}], "isError": false}))
}

/// The typed failure codes the turn's End carried.
fn failure_codes(t: &Turn) -> Vec<String> {
    t.sink.last_end().rich.tool_failures.iter().map(|f| f.code.clone()).collect()
}

async fn run(t: &Turn, ctx: TurnContext) {
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        run_turn(&t.deps, ctx, Some("go".to_string()), Vec::new()),
    )
    .await
    .expect("run_turn must not hang")
    .expect("run_turn itself must not error");
}

/// A user with a keyed template `crm`, a `crm_lookup` tool naming it, and every grant the turn needs.
async fn template_world(pool: &PgPool) -> (PrincipalId, Uuid) {
    let alice = insert_user(pool, "alice").await;
    insert_channel(pool, CHAN).await;
    let tmpl = Uuid::new_v4();
    seed_service(
        pool,
        &SeedService {
            id: tmpl,
            name: "crm",
            owner: None,
            scope: "per_user",
            status: "active",
            shared_secret: None,
        },
    )
    .await;
    seed_user_secret(pool, alice.0, &tmpl.to_string()).await;
    tool_row(pool, "crm_lookup", &["crm"], false).await;
    grant_both(pool, &alice, CHAN, "tool:crm_lookup").await;
    grant_both(pool, &alice, CHAN, "credential:crm").await;
    (alice, tmpl)
}

#[tokio::test]
async fn a_direct_turn_runs_the_tool_with_the_users_descriptor_and_the_service_env() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (alice, tmpl) = template_world(&pool).await;
    let t = turn_deps(
        &pool,
        vec![tool_call("c1", "crm_lookup", json!({})), done()],
        ok_result(),
        ctx(policy("*.acme.test")),
    );
    let mut turn = turn_ctx(&pool, alice, CHAN, "thread-1").await;
    turn.origin = TurnOrigin::direct();
    run(&t, turn).await;

    let grants = t.fake_jobs.service_grants();
    assert_eq!(
        grants.len(),
        1,
        "the Job ran once, through run_with_services"
    );
    let (tool, grant) = &grants[0];
    assert_eq!(tool, "crm_lookup");
    assert_eq!(grant.descriptors.len(), 1);
    assert_eq!(grant.descriptors[0].id, tmpl);
    assert_eq!(
        grant.descriptors[0].owner,
        Some(alice.0),
        "the descriptor names the turn principal"
    );
    assert_eq!(grant.service_ids, vec!["crm".to_string()]);
    assert_eq!(
        grant.envs["KUBECLAW_SERVICE_CRM_URL"],
        format!("{BROKER}/s/{tmpl}")
    );
    assert_eq!(result_text(&t.fake_llm.requests()[1], "c1"), "looked up");
    assert!(failure_codes(&t).is_empty(), "positive control: a resolved credential records no failure");
}

#[tokio::test]
async fn a_turn_that_is_not_direct_gets_a_tool_error_and_no_job() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (alice, _tmpl) = template_world(&pool).await;
    let t = turn_deps(
        &pool,
        vec![tool_call("c1", "crm_lookup", json!({})), done()],
        ok_result(),
        ctx(policy("*.acme.test")),
    );
    // The default origin: what a scheduled turn, a task follow-up and a GROUP inbound all carry.
    let turn = turn_ctx(&pool, alice, CHAN, "thread-1").await;
    assert!(!turn.origin.direct);
    run(&t, turn).await;

    assert!(
        t.fake_jobs.service_grants().is_empty(),
        "no Job was created"
    );
    let text = result_text(&t.fake_llm.requests()[1], "c1");
    assert!(text.contains("crm needs a direct conversation"), "{text}");
    assert_eq!(failure_codes(&t), ["credential_required"], "NeedsDirect");
}

#[tokio::test]
async fn an_unkeyed_template_names_the_secret_command_and_creates_no_job() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (alice, tmpl) = template_world(&pool).await;
    sqlx::query("DELETE FROM secret_meta WHERE key = $1")
        .bind(tmpl.to_string())
        .execute(&pool)
        .await
        .unwrap();
    let t = turn_deps(
        &pool,
        vec![tool_call("c1", "crm_lookup", json!({})), done()],
        ok_result(),
        ctx(policy("*.acme.test")),
    );
    let mut turn = turn_ctx(&pool, alice, CHAN, "thread-1").await;
    turn.origin = TurnOrigin::direct();
    run(&t, turn).await;
    assert!(t.fake_jobs.service_grants().is_empty());
    let text = result_text(&t.fake_llm.requests()[1], "c1");
    assert!(
        text.contains("This needs your key for crm") && text.contains("`/secret crm`"),
        "{text}"
    );
    assert_eq!(failure_codes(&t), ["credential_required"], "ResolveError::NotKeyed");
}

#[tokio::test]
async fn a_broker_binding_mismatch_in_the_result_reaches_the_model_as_the_hint() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (alice, _tmpl) = template_world(&pool).await;
    let failing = JobResult::Ok(
        json!({"content": [{"type": "text", "text": "upstream returned 403 Forbidden: {\"error\":\"x\",\"code\":\"binding_mismatch\"}"}], "isError": true}),
    );
    let t = turn_deps(
        &pool,
        vec![tool_call("c1", "crm_lookup", json!({})), done()],
        failing,
        ctx(policy("*.acme.test")),
    );
    let mut turn = turn_ctx(&pool, alice, CHAN, "thread-1").await;
    turn.origin = TurnOrigin::direct();
    run(&t, turn).await;
    let text = result_text(&t.fake_llm.requests()[1], "c1");
    assert!(
        text.contains("Your key for crm no longer matches") && text.contains("`/secret crm`"),
        "{text}"
    );
    assert_eq!(failure_codes(&t), ["credential_required"], "the broker binding_mismatch hint");
}

#[tokio::test]
async fn a_user_services_tool_gets_exactly_the_one_service_its_argument_names() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice").await;
    insert_channel(&pool, CHAN).await;
    let mine = Uuid::new_v4();
    seed_service(
        &pool,
        &SeedService {
            id: mine,
            name: "mine",
            owner: Some(alice.0),
            scope: "per_user",
            status: "active",
            shared_secret: None,
        },
    )
    .await;
    seed_user_secret(&pool, alice.0, &mine.to_string()).await;
    tool_row(&pool, "crm_lookup", &[], true).await;
    grant_both(&pool, &alice, CHAN, "tool:crm_lookup").await;
    let t = turn_deps(
        &pool,
        vec![
            tool_call("c1", "crm_lookup", json!({"service": "mine"})),
            tool_call("c2", "crm_lookup", json!({"service": "somebody-elses"})),
            done(),
        ],
        ok_result(),
        ctx(policy("*.acme.test")),
    );
    let mut turn = turn_ctx(&pool, alice, CHAN, "thread-1").await;
    turn.origin = TurnOrigin::direct();
    run(&t, turn).await;

    let grants = t.fake_jobs.service_grants();
    assert_eq!(
        grants.len(),
        1,
        "the second call (an unknown service) created no Job"
    );
    assert_eq!(
        grants[0].1.envs["KUBECLAW_SERVICE_URL"],
        format!("{BROKER}/s/{mine}")
    );
    assert_eq!(grants[0].1.descriptors[0].owner, Some(alice.0));
    assert!(
        grants[0].1.service_ids.is_empty(),
        "a picked service is not a manifest credential"
    );
    let reqs = t.fake_llm.requests();
    assert!(result_text(&reqs[2], "c2").contains("Unknown service \"somebody-elses\""));
}

#[tokio::test]
async fn a_tool_with_only_static_credentials_gets_an_empty_grant_and_runs_as_before() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice").await;
    insert_channel(&pool, CHAN).await;
    tool_row(&pool, "crm_lookup", &["brave"], false).await;
    grant_both(&pool, &alice, CHAN, "tool:crm_lookup").await;
    grant_both(&pool, &alice, CHAN, "credential:brave").await;
    let t = turn_deps(
        &pool,
        vec![tool_call("c1", "crm_lookup", json!({})), done()],
        ok_result(),
        ctx(None),
    );
    let turn = turn_ctx(&pool, alice, CHAN, "thread-1").await; // not direct, and it does not matter
    run(&t, turn).await;
    let grants = t.fake_jobs.service_grants();
    assert_eq!(grants.len(), 1);
    assert!(
        grants[0].1.is_empty(),
        "a static-only tool gets an empty grant: nothing changes for it"
    );
    assert_eq!(result_text(&t.fake_llm.requests()[1], "c1"), "looked up");
}

/// P8 through the real scheduler: a schedule-fired turn is originated, not DIRECT, so a tool that needs the user's own key is refused
/// with no Job -- even though the user is keyed, enabled and granted everything (positive control: the same setup in a DIRECT
/// inbound turn runs the Job; see `a_direct_turn_runs_the_tool_with_the_users_descriptor_and_the_service_env`).
#[tokio::test]
async fn p8_a_scheduled_turn_is_never_direct() {
    use common::due_schedule_fixture;
    use kubeclaw_coordinator::schedule::{fire_one, FireOutcome};
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (principal, channel, _id) = due_schedule_fixture(&pool).await;
    let tmpl = Uuid::new_v4();
    seed_service(
        &pool,
        &SeedService {
            id: tmpl,
            name: "crm",
            owner: None,
            scope: "per_user",
            status: "active",
            shared_secret: None,
        },
    )
    .await;
    seed_user_secret(&pool, principal.0, &tmpl.to_string()).await;
    tool_row(&pool, "crm_lookup", &["crm"], false).await;
    grant_both(&pool, &principal, &channel, "tool:crm_lookup").await;
    grant_both(&pool, &principal, &channel, "credential:crm").await;
    let t = turn_deps(
        &pool,
        vec![tool_call("c1", "crm_lookup", json!({})), done()],
        ok_result(),
        ctx(policy("*.acme.test")),
    );
    let now = chrono::Utc::now() + chrono::Duration::seconds(1);
    let row = kubeclaw_store::schedule::due_schedules(&pool, now)
        .await
        .unwrap()
        .into_iter()
        .next()
        .expect("the fixture schedule is due");
    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(20),
        fire_one(&t.deps, &row, now),
    )
    .await
    .expect("fire_one must not hang")
    .expect("fire_one");
    assert!(
        !matches!(outcome, FireOutcome::SkippedCancelled),
        "the schedule really fired: {outcome:?}"
    );
    assert!(
        t.fake_jobs.service_grants().is_empty(),
        "no Job was created for a scheduled turn"
    );
    let text = result_text(&t.fake_llm.requests()[1], "c1");
    assert!(text.contains("crm needs a direct conversation"), "{text}");
}

fn names(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

#[tokio::test]
async fn resolve_capability_user_credentials_resolves_keyed_templates_for_the_principal_only() {
    let w = world().await;
    let alice = insert_user(&w.pool, "alice").await.0;
    let gh = w.service("github", None, "per_user", "active", None).await;
    let jira = w.service("jira", None, "per_user", "active", None).await;
    seed_user_secret(&w.pool, alice, &gh.to_string()).await;
    seed_user_secret(&w.pool, alice, &jira.to_string()).await;
    let c = ctx(None); // a template needs no boundary policy
    let deps = ResolveDeps::new(&w.pool, &c);
    let got =
        resolve_capability_user_credentials(&deps, alice, &direct(), &names(&["github", "jira"]))
            .await
            .unwrap();
    assert_eq!(
        got.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(),
        ["github", "jira"]
    );
    for ((_, d), id) in got.iter().zip([gh, jira]) {
        assert_eq!(d.id, id);
        assert_eq!(d.owner, Some(alice), "owner == the turn principal");
        assert!(d.template);
        assert_eq!(
            d.secret,
            SvcSecret::Managed {
                key: id.to_string()
            }
        );
    }
    // Duplicates are deduplicated (one descriptor each).
    let dup = resolve_capability_user_credentials(
        &deps,
        alice,
        &direct(),
        &names(&["jira", "github", "jira"]),
    )
    .await
    .unwrap();
    assert_eq!(dup.len(), 2);
}

#[tokio::test]
async fn resolve_capability_user_credentials_refuses_like_a_tool_job_and_the_first_refusal_wins() {
    let w = world().await;
    let alice = insert_user(&w.pool, "alice").await.0;
    let bob = insert_user(&w.pool, "bob").await.0;
    let keyed = w.service("keyed", None, "per_user", "active", None).await;
    seed_user_secret(&w.pool, alice, &keyed.to_string()).await;
    w.service("unkeyed", None, "per_user", "active", None).await;
    w.service("waiting", None, "per_user", "pending", None)
        .await;
    w.service("off", None, "per_user", "disabled", None).await;
    w.service("shared", None, "shared", "active", Some("k"))
        .await;
    let own = w
        .service("mine", Some(alice), "per_user", "active", None)
        .await;
    seed_user_secret(&w.pool, alice, &own.to_string()).await;
    let theirs = w
        .service("bobs", Some(bob), "per_user", "active", None)
        .await;
    seed_user_secret(&w.pool, bob, &theirs.to_string()).await;
    let c = ctx(policy("*.acme.test"));
    let deps = ResolveDeps::new(&w.pool, &c);
    let r = |origin: TurnOrigin, n: &[&str]| {
        let n = names(n);
        let deps = &deps;
        async move { resolve_capability_user_credentials(deps, alice, &origin, &n).await }
    };
    let nm = |s: &str| s.to_string();
    assert_eq!(
        r(TurnOrigin::not_direct(), &["keyed"]).await,
        Err(ResolveError::NeedsDirect { name: nm("keyed") })
    );
    assert_eq!(
        r(direct(), &["unkeyed"]).await,
        Err(ResolveError::NotKeyed {
            name: nm("unkeyed")
        })
    );
    assert_eq!(
        r(direct(), &["waiting"]).await,
        Err(ResolveError::Pending {
            name: nm("waiting")
        })
    );
    assert_eq!(
        r(direct(), &["off"]).await,
        Err(ResolveError::Unavailable { name: nm("off") })
    );
    for unusable in ["shared", "brave", "never-heard-of-it", "mine", "bobs"] {
        assert_eq!(
            r(direct(), &[unusable]).await,
            Err(ResolveError::Unavailable { name: nm(unusable) }),
            "{unusable}: a shared service, a catalog id, an unknown name or a user-owned service is not a capability user credential"
        );
    }
    // First refusal wins, in the order given; and a refusal anywhere fails the WHOLE call (no partial grant).
    assert_eq!(
        r(direct(), &["unkeyed", "off"]).await,
        Err(ResolveError::NotKeyed {
            name: nm("unkeyed")
        })
    );
    assert_eq!(
        r(direct(), &["off", "unkeyed"]).await,
        Err(ResolveError::Unavailable { name: nm("off") })
    );
    assert!(r(direct(), &["keyed", "unkeyed"]).await.is_err());
    // A disabled user is refused even for a keyed template.
    w.disable(alice).await;
    assert_eq!(
        r(direct(), &["keyed"]).await,
        Err(ResolveError::Unavailable { name: nm("keyed") })
    );
}
