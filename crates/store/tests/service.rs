use kubeclaw_store::service::*;
use kubeclaw_store::StoreError;
use kubeclaw_test_support::fixtures::insert_user;
use serde_json::json;
use uuid::Uuid;

fn operator_shared(name: &str, secret: &str) -> NewService {
    NewService {
        name: name.into(),
        owner_user_id: None,
        scope: ServiceScope::Shared,
        host: "api.acme.test".into(),
        port: 443,
        path_prefix: String::new(),
        position: json!({"type": "bearer"}),
        shared_secret: Some(secret.into()),
        status: ServiceStatus::Active,
        origin_instance: None,
        origin_conversation: None,
        created_by: "admin:root".into(),
    }
}

fn template(name: &str) -> NewService {
    NewService {
        scope: ServiceScope::PerUser,
        shared_secret: None,
        ..operator_shared(name, "unused")
    }
}

fn user_service(owner: Uuid, name: &str) -> NewService {
    NewService {
        owner_user_id: Some(owner),
        scope: ServiceScope::PerUser,
        shared_secret: None,
        status: ServiceStatus::Pending,
        origin_instance: Some("dm-1".into()),
        origin_conversation: Some("conv-9".into()),
        created_by: format!("user:{owner}"),
        position: json!({"type": "header", "name": "X-Api-Key"}),
        path_prefix: "/v1".into(),
        port: 8443,
        ..operator_shared(name, "unused")
    }
}

#[tokio::test]
async fn insert_and_get_round_trip_every_field() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice", None, "active").await;
    let row = insert_service(&pool, &user_service(alice, "acme"))
        .await
        .unwrap();
    assert_eq!(row.name, "acme");
    assert_eq!(row.owner_user_id, Some(alice));
    assert_eq!(row.scope, ServiceScope::PerUser);
    assert_eq!(row.host, "api.acme.test");
    assert_eq!(row.port, 8443);
    assert_eq!(row.path_prefix, "/v1");
    assert_eq!(row.position, json!({"type": "header", "name": "X-Api-Key"}));
    assert_eq!(row.shared_secret, None);
    assert_eq!(row.status, ServiceStatus::Pending);
    assert_eq!(row.origin_instance.as_deref(), Some("dm-1"));
    assert_eq!(row.origin_conversation.as_deref(), Some("conv-9"));
    assert_eq!(row.created_by, format!("user:{alice}"));
    let got = get_service(&pool, row.id).await.unwrap().unwrap();
    assert_eq!(got.id, row.id);
    assert_eq!(got.position, row.position);
    assert!(get_service(&pool, Uuid::new_v4()).await.unwrap().is_none());
}

#[tokio::test]
async fn a_duplicate_operator_name_conflicts_even_though_the_owner_is_null() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    insert_service(&pool, &operator_shared("acme", "k1"))
        .await
        .unwrap();
    let err = insert_service(&pool, &operator_shared("acme", "k2"))
        .await
        .unwrap_err();
    assert!(matches!(err, StoreError::Conflict), "{err}");
    // A template (also owner NULL) with the same name conflicts too.
    let err = insert_service(&pool, &template("acme")).await.unwrap_err();
    assert!(matches!(err, StoreError::Conflict), "{err}");
}

#[tokio::test]
async fn the_same_name_under_different_owners_is_allowed_but_not_twice_under_one() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice", None, "active").await;
    let bob = insert_user(&pool, "bob", None, "active").await;
    insert_service(&pool, &user_service(alice, "acme"))
        .await
        .unwrap();
    insert_service(&pool, &user_service(bob, "acme"))
        .await
        .unwrap();
    let err = insert_service(&pool, &user_service(alice, "acme"))
        .await
        .unwrap_err();
    assert!(matches!(err, StoreError::Conflict), "{err}");
}

#[tokio::test]
async fn an_insert_for_a_nonexistent_owner_is_refused() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let err = insert_service(&pool, &user_service(Uuid::new_v4(), "ghost"))
        .await
        .unwrap_err();
    assert!(matches!(err, StoreError::UnknownOwner), "{err}");
}

#[tokio::test]
async fn check_constraints_tie_owner_to_per_user_and_scope_to_shared_secret() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice", None, "active").await;

    // A user-owned service must be per_user.
    let bad_owner_scope = NewService {
        scope: ServiceScope::Shared,
        shared_secret: Some("k".into()),
        ..user_service(alice, "acme")
    };
    let err = insert_service(&pool, &bad_owner_scope).await.unwrap_err();
    assert!(
        err.to_string().contains("service_owner_implies_per_user"),
        "{err}"
    );

    // A shared service needs a shared_secret.
    let shared_without_secret = NewService {
        shared_secret: None,
        ..operator_shared("acme", "k")
    };
    let err = insert_service(&pool, &shared_without_secret)
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("service_shared_secret_iff_shared"),
        "{err}"
    );

    // A per_user service must not carry one.
    let template_with_secret = NewService {
        shared_secret: Some("k".into()),
        ..template("acme")
    };
    let err = insert_service(&pool, &template_with_secret)
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("service_shared_secret_iff_shared"),
        "{err}"
    );
}

#[tokio::test]
async fn check_constraints_reject_malformed_names_hosts_ports_prefixes_and_positions() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let cases: Vec<(&str, NewService)> = vec![
        (
            "service_name_check",
            NewService {
                name: "Acme".into(),
                ..operator_shared("x", "k")
            },
        ),
        (
            "service_name_check",
            NewService {
                name: "-acme".into(),
                ..operator_shared("x", "k")
            },
        ),
        (
            "service_name_check",
            NewService {
                name: "a".repeat(64),
                ..operator_shared("x", "k")
            },
        ),
        (
            "service_host_check",
            NewService {
                host: "API.acme.test".into(),
                ..operator_shared("x", "k")
            },
        ),
        (
            "service_host_check",
            NewService {
                host: String::new(),
                ..operator_shared("x", "k")
            },
        ),
        (
            "service_port_check",
            NewService {
                port: 0,
                ..operator_shared("x", "k")
            },
        ),
        (
            "service_port_check",
            NewService {
                port: 65536,
                ..operator_shared("x", "k")
            },
        ),
        (
            "service_path_prefix_check",
            NewService {
                path_prefix: "v1".into(),
                ..operator_shared("x", "k")
            },
        ),
        (
            "service_path_prefix_check",
            NewService {
                path_prefix: "/v1?x=1".into(),
                ..operator_shared("x", "k")
            },
        ),
        (
            "service_path_prefix_check",
            NewService {
                path_prefix: "/v1#frag".into(),
                ..operator_shared("x", "k")
            },
        ),
        (
            "service_position_check",
            NewService {
                position: json!({"type": "cookie"}),
                ..operator_shared("x", "k")
            },
        ),
        (
            "service_position_check",
            NewService {
                position: json!("bearer"),
                ..operator_shared("x", "k")
            },
        ),
    ];
    for (constraint, svc) in cases {
        let err = insert_service(&pool, &svc).await.unwrap_err();
        assert!(
            err.to_string().contains(constraint),
            "expected {constraint} for name={:?} host={:?} port={} prefix={:?} position={}: got {err}",
            svc.name,
            svc.host,
            svc.port,
            svc.path_prefix,
            svc.position
        );
    }
    // Positive control: the base shape is accepted.
    insert_service(&pool, &operator_shared("ok", "k"))
        .await
        .unwrap();
}

#[tokio::test]
async fn the_status_check_rejects_an_invented_status() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let row = insert_service(&pool, &operator_shared("acme", "k"))
        .await
        .unwrap();
    let err = sqlx::query("UPDATE service SET status = 'frozen' WHERE id = $1")
        .bind(row.id)
        .execute(&pool)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("service_status_check"), "{err}");
}

#[tokio::test]
async fn find_service_by_name_distinguishes_operator_rows_from_user_rows() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice", None, "active").await;
    let op = insert_service(&pool, &operator_shared("acme", "k"))
        .await
        .unwrap();
    let mine = insert_service(&pool, &user_service(alice, "mine"))
        .await
        .unwrap();
    assert_eq!(
        find_service_by_name(&pool, None, "acme")
            .await
            .unwrap()
            .unwrap()
            .id,
        op.id
    );
    assert!(find_service_by_name(&pool, None, "mine")
        .await
        .unwrap()
        .is_none());
    assert_eq!(
        find_service_by_name(&pool, Some(alice), "mine")
            .await
            .unwrap()
            .unwrap()
            .id,
        mine.id
    );
    assert!(find_service_by_name(&pool, Some(alice), "acme")
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn list_services_filters_by_owner_and_status() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice", None, "active").await;
    let bob = insert_user(&pool, "bob", None, "active").await;
    let op = insert_service(&pool, &operator_shared("acme", "k"))
        .await
        .unwrap();
    let a = insert_service(&pool, &user_service(alice, "a1"))
        .await
        .unwrap();
    let b = insert_service(&pool, &user_service(bob, "b1"))
        .await
        .unwrap();
    assert!(set_service_status(
        &pool,
        b.id,
        &[ServiceStatus::Pending],
        ServiceStatus::Active
    )
    .await
    .unwrap());

    let ids = |rows: Vec<ServiceRow>| {
        let mut v: Vec<Uuid> = rows.into_iter().map(|r| r.id).collect();
        v.sort();
        v
    };
    let sorted = |mut v: Vec<Uuid>| {
        v.sort();
        v
    };
    assert_eq!(
        ids(list_services(&pool, None, None).await.unwrap()),
        sorted(vec![op.id, a.id, b.id])
    );
    assert_eq!(
        ids(list_services(&pool, Some(None), None).await.unwrap()),
        vec![op.id]
    );
    assert_eq!(
        ids(list_services(&pool, Some(Some(alice)), None).await.unwrap()),
        vec![a.id]
    );
    assert_eq!(
        ids(list_services(&pool, None, Some(ServiceStatus::Pending))
            .await
            .unwrap()),
        vec![a.id]
    );
    assert_eq!(
        ids(
            list_services(&pool, Some(Some(bob)), Some(ServiceStatus::Pending))
                .await
                .unwrap()
        ),
        Vec::<Uuid>::new()
    );
}

#[tokio::test]
async fn set_service_status_only_moves_from_the_listed_states() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice", None, "active").await;
    let s = insert_service(&pool, &user_service(alice, "acme"))
        .await
        .unwrap();
    // Wrong source state: no change, reports false.
    assert!(!set_service_status(
        &pool,
        s.id,
        &[ServiceStatus::Active, ServiceStatus::Disabled],
        ServiceStatus::Rejected
    )
    .await
    .unwrap());
    assert_eq!(
        get_service(&pool, s.id).await.unwrap().unwrap().status,
        ServiceStatus::Pending
    );
    // Right source state (one of several listed): moves.
    assert!(set_service_status(
        &pool,
        s.id,
        &[ServiceStatus::Pending, ServiceStatus::Disabled],
        ServiceStatus::Active
    )
    .await
    .unwrap());
    let after = get_service(&pool, s.id).await.unwrap().unwrap();
    assert_eq!(after.status, ServiceStatus::Active);
    assert!(after.updated_at >= s.updated_at);
    // Unknown id: false, not an error.
    assert!(!set_service_status(
        &pool,
        Uuid::new_v4(),
        &[ServiceStatus::Pending],
        ServiceStatus::Active
    )
    .await
    .unwrap());
}

#[tokio::test]
async fn count_user_services_counts_every_status_and_only_that_users_rows() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice", None, "active").await;
    let bob = insert_user(&pool, "bob", None, "active").await;
    insert_service(&pool, &operator_shared("acme", "k"))
        .await
        .unwrap();
    let a1 = insert_service(&pool, &user_service(alice, "a1"))
        .await
        .unwrap();
    insert_service(&pool, &user_service(alice, "a2"))
        .await
        .unwrap();
    insert_service(&pool, &user_service(bob, "b1"))
        .await
        .unwrap();
    assert_eq!(count_user_services(&pool, alice).await.unwrap(), 2);
    set_service_status(
        &pool,
        a1.id,
        &[ServiceStatus::Pending],
        ServiceStatus::Rejected,
    )
    .await
    .unwrap();
    assert_eq!(
        count_user_services(&pool, alice).await.unwrap(),
        2,
        "a rejected row still counts against the quota until it is deleted"
    );
    assert_eq!(count_user_services(&pool, bob).await.unwrap(), 1);
}

#[tokio::test]
async fn user_service_name_exists_ignores_operator_rows() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice", None, "active").await;
    insert_service(&pool, &operator_shared("acme", "k"))
        .await
        .unwrap();
    insert_service(&pool, &user_service(alice, "mine"))
        .await
        .unwrap();
    assert!(user_service_name_exists(&pool, "mine").await.unwrap());
    assert!(!user_service_name_exists(&pool, "acme").await.unwrap());
    assert!(!user_service_name_exists(&pool, "nobody").await.unwrap());
}

#[tokio::test]
async fn delete_service_row_reports_whether_a_row_was_deleted() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let s = insert_service(&pool, &operator_shared("acme", "k"))
        .await
        .unwrap();
    assert!(delete_service_row(&pool, s.id).await.unwrap());
    assert!(!delete_service_row(&pool, s.id).await.unwrap());
    assert!(get_service(&pool, s.id).await.unwrap().is_none());
}

/// Deviation 3: the row must outlive its owner so the reaper can still find and clean the backend secrets.
#[tokio::test]
async fn a_service_row_survives_the_deletion_of_its_owner() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice", None, "active").await;
    let s = insert_service(&pool, &user_service(alice, "acme"))
        .await
        .unwrap();
    sqlx::query(r#"DELETE FROM "user" WHERE id = $1"#)
        .bind(alice)
        .execute(&pool)
        .await
        .expect("a user with a service must still be deletable");
    let still = get_service(&pool, s.id).await.unwrap().unwrap();
    assert_eq!(still.owner_user_id, Some(alice));
}

#[tokio::test]
async fn query_and_json_body_positions_round_trip_and_an_unknown_type_is_still_refused() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    for (name, position) in [
        ("qpos", json!({"type": "query", "param": "api_key"})),
        ("jpos", json!({"type": "json_body", "field": "api_key"})),
    ] {
        let svc = NewService {
            position: position.clone(),
            ..operator_shared(name, "k")
        };
        let row = insert_service(&pool, &svc).await.unwrap();
        assert_eq!(get_service(&pool, row.id).await.unwrap().unwrap().position, position);
    }
    let bad = NewService {
        position: json!({"type": "cookie"}),
        ..operator_shared("cpos", "k")
    };
    let err = insert_service(&pool, &bad).await.unwrap_err();
    assert!(err.to_string().contains("service_position_check"), "{err}");
}
