//! Migration 0084 `volume_class` / `managed_volume` and `kubeclaw_store::volume`
//! (docs/specs/2026-11-26-v2-managed-volumes.md V3, V6, V8, V9, V10, V14).

use kubeclaw_store::volume::{
    self as vol, Acquire, CapKind, Caps, ClassDeleteError, ClassPutError, ClassPutOutcome,
    CreateError, VolumeClass, VolumeDecl, VolumeRow,
};
use kubeclaw_test_support::fixtures::{insert_channel, insert_user};
use sqlx::PgPool;
use std::time::Duration;
use uuid::Uuid;

const LEASE: Duration = Duration::from_secs(60);
const CAPS: Caps = Caps {
    per_principal: 10,
    principal_mib: 100_000,
    total: 50,
};

struct World {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    user: Uuid,
    me: Uuid,
}

async fn world() -> World {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "c1", "none").await;
    let user = insert_user(&pool, "alice", None, "active").await;
    let w = World {
        pool,
        _g: g,
        user,
        me: Uuid::new_v4(),
    };
    put_class(&w, "scratch", "principal", 128).await;
    put_class(&w, "notes", "conversation", 64).await;
    w
}

fn class(name: &str, scope: &str, size: u32) -> VolumeClass {
    VolumeClass {
        name: name.into(),
        scope: scope.into(),
        size_mib: Some(size),
        storage_class: None,
        idle_days: Some(30),
        claim: None,
        description: String::new(),
        retain_seconds: 0,
    }
}

fn deployment(name: &str, claim: &str) -> VolumeClass {
    VolumeClass {
        name: name.into(),
        scope: "deployment".into(),
        size_mib: None,
        storage_class: None,
        idle_days: None,
        claim: Some(claim.into()),
        description: "shared".into(),
        retain_seconds: 0,
    }
}

async fn put_class(w: &World, name: &str, scope: &str, size: u32) {
    vol::put_class(&w.pool, &class(name, scope, size))
        .await
        .unwrap();
}

async fn conv(pool: &PgPool) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query("INSERT INTO conversation (id, channel_instance_id, conversation_ref) VALUES ($1, 'c1', $1::text)")
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    id
}

async fn create_with(
    w: &World,
    class: &str,
    principal: Uuid,
    conversation: Option<Uuid>,
    caps: Caps,
) -> Result<VolumeRow, CreateError> {
    vol::create_instance(
        &w.pool,
        Uuid::new_v4(),
        class,
        principal,
        conversation,
        None,
        caps,
        w.me,
        LEASE,
    )
    .await
}

/// A principal-scope row, created and provisioned, still `busy` and owned by `w.me`.
async fn create(w: &World, class: &str) -> VolumeRow {
    let r = create_with(w, class, w.user, None, CAPS).await.unwrap();
    assert!(vol::mark_provisioned(&w.pool, r.id, w.me).await.unwrap());
    vol::get_instance(&w.pool, r.id).await.unwrap().unwrap()
}

/// A principal-scope row, created and released: `ready`.
async fn ready(w: &World, class: &str, principal: Uuid) -> VolumeRow {
    let r = create_with(w, class, principal, None, CAPS).await.unwrap();
    assert!(vol::mark_provisioned(&w.pool, r.id, w.me).await.unwrap());
    assert!(vol::release(&w.pool, r.id, w.me).await.unwrap());
    vol::get_instance(&w.pool, r.id).await.unwrap().unwrap()
}

async fn backdate_lease(pool: &PgPool, id: Uuid) {
    sqlx::query(
        "UPDATE managed_volume SET lease_until = now() - interval '1 second' WHERE id = $1",
    )
    .bind(id)
    .execute(pool)
    .await
    .unwrap();
}

async fn backdate_use(pool: &PgPool, id: Uuid, days: i32) {
    sqlx::query(
        "UPDATE managed_volume SET last_used_at = now() - make_interval(days => $2) WHERE id = $1",
    )
    .bind(id)
    .bind(days)
    .execute(pool)
    .await
    .unwrap();
}

// ---------- classes ----------

#[tokio::test]
async fn class_round_trip_order_and_delete() {
    let w = world().await;
    let mut b = class("b-cls", "conversation", 256);
    b.storage_class = Some("fast".into());
    b.idle_days = Some(7);
    b.description = "desc".into();
    assert_eq!(
        vol::put_class(&w.pool, &b).await.unwrap(),
        ClassPutOutcome::Created
    );
    assert_eq!(
        vol::put_class(&w.pool, &deployment("a-dep", "ref-data"))
            .await
            .unwrap(),
        ClassPutOutcome::Created
    );
    assert_eq!(vol::get_class(&w.pool, "b-cls").await.unwrap().unwrap(), b);
    assert_eq!(
        vol::get_class(&w.pool, "a-dep").await.unwrap().unwrap(),
        deployment("a-dep", "ref-data")
    );
    assert!(vol::get_class(&w.pool, "missing").await.unwrap().is_none());
    let names: Vec<String> = vol::list_classes(&w.pool)
        .await
        .unwrap()
        .into_iter()
        .map(|c| c.name)
        .collect();
    assert_eq!(names, ["a-dep", "b-cls", "notes", "scratch"]);
    assert_eq!(vol::class_claims(&w.pool).await.unwrap(), ["ref-data"]);

    b.idle_days = Some(9);
    b.description = "other".into();
    assert_eq!(
        vol::put_class(&w.pool, &b).await.unwrap(),
        ClassPutOutcome::Updated
    );
    assert_eq!(vol::get_class(&w.pool, "b-cls").await.unwrap().unwrap(), b);

    assert!(vol::delete_class(&w.pool, "b-cls").await.unwrap());
    assert!(
        !vol::delete_class(&w.pool, "b-cls").await.unwrap(),
        "second delete finds nothing"
    );
}

#[tokio::test]
async fn class_table_checks() {
    let w = world().await;
    let bad = |sql: &'static str| {
        let pool = w.pool.clone();
        async move { sqlx::query(sql).execute(&pool).await.is_err() }
    };
    assert!(bad("INSERT INTO volume_class (name, scope, size_mib, idle_days) VALUES ('Bad', 'principal', 64, 1)").await, "name regex");
    assert!(bad("INSERT INTO volume_class (name, scope, size_mib, idle_days) VALUES ('x', 'tool', 64, 1)").await, "scope");
    assert!(
        bad("INSERT INTO volume_class (name, scope, claim) VALUES ('x', 'deployment', NULL)").await,
        "deployment needs a claim"
    );
    assert!(bad("INSERT INTO volume_class (name, scope, claim, size_mib) VALUES ('x', 'deployment', 'c', 64)").await, "deployment has no size");
    assert!(bad("INSERT INTO volume_class (name, scope, claim, storage_class) VALUES ('x', 'deployment', 'c', 'sc')").await, "deployment has no storage class");
    assert!(bad("INSERT INTO volume_class (name, scope, claim, idle_days) VALUES ('x', 'deployment', 'c', 3)").await, "deployment has no idle");
    assert!(bad("INSERT INTO volume_class (name, scope, size_mib, idle_days, claim) VALUES ('x', 'principal', 64, 1, 'c')").await, "principal has no claim");
    assert!(
        bad("INSERT INTO volume_class (name, scope, idle_days) VALUES ('x', 'principal', 1)").await,
        "principal needs size"
    );
    assert!(
        bad("INSERT INTO volume_class (name, scope, size_mib) VALUES ('x', 'conversation', 64)")
            .await,
        "conversation needs idle"
    );
    assert!(bad("INSERT INTO volume_class (name, scope, size_mib, idle_days) VALUES ('x', 'principal', 63, 1)").await, "size floor");
    assert!(bad("INSERT INTO volume_class (name, scope, size_mib, idle_days) VALUES ('x', 'principal', 64, 366)").await, "idle ceiling");
    assert!(!bad("INSERT INTO volume_class (name, scope, size_mib, idle_days) VALUES ('ok', 'principal', 64, 365)").await);
}

#[tokio::test]
async fn instance_table_checks() {
    let w = world().await;
    let conv_id = conv(&w.pool).await;
    let ins = |scope: &'static str,
               conversation: Option<Uuid>,
               pvc: &'static str,
               state: &'static str| {
        let (pool, user) = (w.pool.clone(), w.user);
        async move {
            sqlx::query(
                "INSERT INTO managed_volume (id, class, scope, principal, conversation_id, pvc_name, size_mib, state) \
                 VALUES (gen_random_uuid(), 'scratch', $1, $2, $3, $4, 64, $5)",
            )
            .bind(scope)
            .bind(user)
            .bind(conversation)
            .bind(pvc)
            .bind(state)
            .execute(&pool)
            .await
            .is_ok()
        }
    };
    assert!(
        !ins("principal", Some(conv_id), "p1", "ready").await,
        "principal scope has no conversation"
    );
    assert!(
        !ins("conversation", None, "p2", "ready").await,
        "conversation scope needs one"
    );
    assert!(!ins("deployment", None, "p3", "ready").await, "scope");
    assert!(!ins("principal", None, "p4", "starting").await, "state");
    assert!(ins("principal", None, "p5", "ready").await);
    assert!(
        !ins("principal", None, "p5", "erasing").await,
        "pvc_name is unique"
    );
    // the live unique index (NULLS NOT DISTINCT: a principal row has a NULL conversation)
    assert!(
        !ins("principal", None, "p6", "ready").await,
        "one live row per (class, principal)"
    );
    assert!(
        ins("principal", None, "p7", "erasing").await,
        "erasing rows are outside the index"
    );
    assert!(
        ins("principal", None, "p8", "erasing").await,
        "any number of them"
    );
}

#[tokio::test]
async fn size_and_storage_class_are_immutable_with_instances() {
    let w = world().await;
    create(&w, "scratch").await;
    let mut c = class("scratch", "principal", 256);
    assert!(matches!(
        vol::put_class(&w.pool, &c).await,
        Err(ClassPutError::Immutable {
            field: "size_mib",
            instances: 1
        })
    ));
    c.size_mib = Some(128);
    c.storage_class = Some("fast".into());
    assert!(matches!(
        vol::put_class(&w.pool, &c).await,
        Err(ClassPutError::Immutable {
            field: "storage_class",
            ..
        })
    ));
    let mut c = class("scratch", "conversation", 128);
    c.idle_days = Some(30);
    assert!(matches!(
        vol::put_class(&w.pool, &c).await,
        Err(ClassPutError::Immutable { field: "scope", .. })
    ));
    // idle_days and description may change
    let mut c = class("scratch", "principal", 128);
    c.idle_days = Some(3);
    c.description = "new".into();
    assert_eq!(
        vol::put_class(&w.pool, &c).await.unwrap(),
        ClassPutOutcome::Updated
    );
    assert_eq!(
        vol::get_class(&w.pool, "scratch").await.unwrap().unwrap(),
        c
    );
    // an erasing instance still pins the size (its PVC exists)
    let r = vol::get_instance_for(&w.pool, "scratch", w.user, None, None)
        .await
        .unwrap()
        .unwrap();
    assert!(vol::mark_erasing(&w.pool, r.id, "operator").await.unwrap());
    let c2 = class("scratch", "principal", 512);
    assert!(matches!(
        vol::put_class(&w.pool, &c2).await,
        Err(ClassPutError::Immutable { .. })
    ));
    assert!(vol::delete_row(&w.pool, r.id).await.unwrap());
    assert_eq!(
        vol::put_class(&w.pool, &c2).await.unwrap(),
        ClassPutOutcome::Updated
    );
}

#[tokio::test]
async fn delete_class_is_refused_while_referenced_or_with_instances() {
    let w = world().await;
    let r = create(&w, "scratch").await;
    assert!(matches!(
        vol::delete_class(&w.pool, "scratch").await,
        Err(ClassDeleteError::HasInstances(1))
    ));
    assert!(vol::mark_erasing(&w.pool, r.id, "operator").await.unwrap());
    assert!(
        matches!(
            vol::delete_class(&w.pool, "scratch").await,
            Err(ClassDeleteError::HasInstances(1))
        ),
        "an erasing row still has its PVC"
    );
    assert!(vol::delete_row(&w.pool, r.id).await.unwrap());

    // a tool and a sandbox that name it
    sqlx::query(
        "INSERT INTO tool_manifest (name, image, description, args_json_schema, timeout_seconds, needs_workspace, volumes) \
         VALUES ('t1', 'img@sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855', 'd', '{}', 10, false, \
                 '[{\"class\":\"scratch\",\"path\":\"/data\"}]')",
    )
    .execute(&w.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO sandbox_manifest (name, image, description, commands, network, limits, approval, volumes) \
         VALUES ('b1', 'img@sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855', 'd', '{}', 'none', '{}', 'always', \
                 '[{\"class\":\"scratch\",\"path\":\"/work\"}]')",
    )
    .execute(&w.pool)
    .await
    .unwrap();
    match vol::delete_class(&w.pool, "scratch").await {
        Err(ClassDeleteError::Referenced(by)) => assert_eq!(by, ["sandbox:b1", "tool:t1"]),
        other => panic!("{other:?}"),
    }
    sqlx::query("DELETE FROM tool_manifest WHERE name = 't1'")
        .execute(&w.pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM sandbox_manifest WHERE name = 'b1'")
        .execute(&w.pool)
        .await
        .unwrap();
    assert!(vol::delete_class(&w.pool, "scratch").await.unwrap());
}

// ---------- manifest guards (store side of V4) ----------

fn tool(name: &str, volumes: Vec<VolumeDecl>) -> kubeclaw_store::registry::ToolManifest {
    kubeclaw_store::registry::ToolManifest {
        name: name.into(),
        image:
            "ghcr.io/x/y@sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
                .into(),
        description: "d".into(),
        args_json_schema: serde_json::json!({"type": "object"}),
        credentials: vec![],
        resources: serde_json::json!({}),
        timeout_seconds: 30,
        needs_workspace: false,
        uses: Default::default(),
        identity_claims: None,
        background: None,
        user_services: false,
        requires_approval: false,
        parallel_safe: false,
        scratch_mib: None,
        run_as: None,
        shm_mib: None,
        exec: None,
        volumes,
        network: None,
    }
}

fn decl(class: &str, path: &str) -> VolumeDecl {
    VolumeDecl {
        class: class.into(),
        path: path.into(),
        read_only: None,
    }
}

#[tokio::test]
async fn put_tool_guarded_compares_the_pre_image_and_locks_the_classes() {
    use kubeclaw_store::registry::{get_tool, put_tool_guarded, PutToolError};
    let w = world().await;
    // adding a class without the permission is refused; nothing is written
    let m = tool("t", vec![decl("scratch", "/data")]);
    assert!(
        matches!(put_tool_guarded(&w.pool, &m, false, &[]).await, Err(PutToolError::NeedsVolumesAdmin(c)) if c == ["scratch"])
    );
    assert!(get_tool(&w.pool, "t").await.unwrap().is_none());
    // a class that does not exist
    let m2 = tool("t", vec![decl("nope", "/data")]);
    assert!(
        matches!(put_tool_guarded(&w.pool, &m2, true, &[]).await, Err(PutToolError::UnknownVolumeClass(c)) if c == "nope")
    );
    // with the permission
    put_tool_guarded(&w.pool, &m, true, &[]).await.unwrap();
    assert_eq!(
        get_tool(&w.pool, "t").await.unwrap().unwrap().volumes,
        m.volumes
    );
    // keeping the entry unchanged (other fields may change) needs no permission
    let mut kept = tool("t", vec![decl("scratch", "/data")]);
    kept.description = "other text".into();
    put_tool_guarded(&w.pool, &kept, false, &[]).await.unwrap();
    // changing the path, or loosening read_only, is a widening; tightening is not
    let moved = tool("t", vec![decl("scratch", "/other")]);
    assert!(matches!(put_tool_guarded(&w.pool, &moved, false, &[]).await, Err(PutToolError::NeedsVolumesAdmin(c)) if c == ["scratch"]));
    let ro = VolumeDecl { class: "scratch".into(), path: "/data".into(), read_only: Some(true) };
    put_tool_guarded(&w.pool, &tool("t", vec![ro.clone()]), false, &[]).await.unwrap();
    assert!(matches!(
        put_tool_guarded(&w.pool, &tool("t", vec![decl("scratch", "/data")]), false, &[]).await,
        Err(PutToolError::NeedsVolumesAdmin(_))
    ), "read_only true -> writable needs the permission");
    let rw = VolumeDecl { class: "scratch".into(), path: "/data".into(), read_only: Some(false) };
    assert!(matches!(put_tool_guarded(&w.pool, &tool("t", vec![rw]), false, &[]).await, Err(PutToolError::NeedsVolumesAdmin(_))));
    put_tool_guarded(&w.pool, &tool("t", vec![decl("scratch", "/data")]), true, &[]).await.unwrap();
    // a changed scope since the route looked is refused, an unchanged one is not
    let scopes_ok = [("scratch".to_string(), "principal".to_string())];
    put_tool_guarded(&w.pool, &tool("t", vec![decl("scratch", "/data")]), true, &scopes_ok).await.unwrap();
    let scopes_bad = [("scratch".to_string(), "conversation".to_string())];
    assert!(matches!(
        put_tool_guarded(&w.pool, &tool("t", vec![decl("scratch", "/data")]), true, &scopes_bad).await,
        Err(PutToolError::ScopeChanged(c)) if c == "scratch"
    ));
    // adding a second class is refused, keeping the first alone is not
    let two = tool("t", vec![decl("scratch", "/data"), decl("notes", "/n")]);
    assert!(
        matches!(put_tool_guarded(&w.pool, &two, false, &[]).await, Err(PutToolError::NeedsVolumesAdmin(c)) if c == ["notes"])
    );
    put_tool_guarded(&w.pool, &tool("t", vec![]), false, &[])
        .await
        .unwrap();
    assert!(get_tool(&w.pool, "t")
        .await
        .unwrap()
        .unwrap()
        .volumes
        .is_empty());
    // now it is "new" again
    assert!(matches!(
        put_tool_guarded(&w.pool, &m, false, &[]).await,
        Err(PutToolError::NeedsVolumesAdmin(_))
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_class_delete_racing_a_manifest_put_never_leaves_a_dangling_reference() {
    use kubeclaw_store::registry::put_tool_guarded;
    for i in 0..8 {
        let w = world().await;
        let name = format!("t{i}");
        let (p1, p2) = (w.pool.clone(), w.pool.clone());
        let m = tool(&name, vec![decl("scratch", "/data")]);
        let put = tokio::spawn(async move { put_tool_guarded(&p1, &m, true, &[]).await.is_ok() });
        let del = tokio::spawn(async move { vol::delete_class(&p2, "scratch").await });
        let put_ok = put.await.unwrap();
        let del_res = del.await.unwrap();
        let referenced: i64 =
            sqlx::query_scalar("SELECT count(*) FROM tool_manifest WHERE volumes IS NOT NULL")
                .fetch_one(&w.pool)
                .await
                .unwrap();
        let class_exists = vol::get_class(&w.pool, "scratch").await.unwrap().is_some();
        assert!(
            !(referenced == 1 && !class_exists),
            "round {i}: manifest names a deleted class (put {put_ok}, delete {del_res:?})"
        );
    }
}

#[tokio::test]
async fn put_sandbox_guarded_compares_the_pre_image() {
    use kubeclaw_store::registry::PutToolError;
    use kubeclaw_store::sandbox::{get, put_guarded, SandboxManifest};
    let w = world().await;
    let mut m = SandboxManifest {
        name: "box".into(),
        image:
            "ghcr.io/x/y@sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
                .into(),
        description: "d".into(),
        commands: serde_json::json!({"mode": "allowlist", "allow": ["/bin/cat"]}),
        network: "none".into(),
        credentials: vec![],
        runtime_class: None,
        limits: serde_json::json!({"timeout_seconds": 60, "cpu": "1", "memory": "512Mi", "output_max_bytes": 262144, "work_mib": 256}),
        approval: "always".into(),
        warm: None,
        run_as: None,
        volumes: vec![decl("scratch", "/work")],
        export: true,
    };
    assert!(matches!(
        put_guarded(&w.pool, &m, false, &[]).await,
        Err(PutToolError::NeedsVolumesAdmin(_))
    ));
    assert!(get(&w.pool, "box").await.unwrap().is_none());
    put_guarded(&w.pool, &m, true, &[]).await.unwrap();
    assert_eq!(get(&w.pool, "box").await.unwrap().unwrap(), m);
    m.description = "changed".into();
    put_guarded(&w.pool, &m, false, &[]).await.unwrap();
    m.volumes = vec![];
    put_guarded(&w.pool, &m, false, &[]).await.unwrap();
    assert!(get(&w.pool, "box")
        .await
        .unwrap()
        .unwrap()
        .volumes
        .is_empty());
}

// ---------- instances ----------

#[tokio::test]
async fn create_inserts_a_busy_owned_row_with_the_class_size_and_pvc_name() {
    let w = world().await;
    let r = create(&w, "scratch").await;
    assert_eq!(
        (
            r.state.as_str(),
            r.scope.as_str(),
            r.size_mib,
            r.owner_instance
        ),
        ("busy", "principal", 128, Some(w.me))
    );
    assert_eq!(r.pvc_name, vol::pvc_name(r.id));
    assert!(r.pvc_name.starts_with("kc-vol-") && r.pvc_name.len() == "kc-vol-".len() + 12);
    assert!(r.lease_until.unwrap() > chrono::Utc::now());
    assert_eq!(r.conversation_id, None);
    assert!(matches!(
        create_with(&w, "scratch", w.user, None, CAPS).await,
        Err(CreateError::Exists)
    ));
    // a conversation-scoped row per (class, principal, conversation)
    let c1 = conv(&w.pool).await;
    let c2 = conv(&w.pool).await;
    let a = create_with(&w, "notes", w.user, Some(c1), CAPS)
        .await
        .unwrap();
    assert_eq!(a.conversation_id, Some(c1));
    assert!(matches!(
        create_with(&w, "notes", w.user, Some(c1), CAPS).await,
        Err(CreateError::Exists)
    ));
    create_with(&w, "notes", w.user, Some(c2), CAPS)
        .await
        .unwrap();
    // another principal has its own
    let bob = insert_user(&w.pool, "bob", None, "active").await;
    create_with(&w, "scratch", bob, None, CAPS).await.unwrap();
    create_with(&w, "notes", bob, Some(c1), CAPS).await.unwrap();
    assert_eq!(
        vol::get_instance_for(&w.pool, "notes", w.user, Some(c1), None)
            .await
            .unwrap()
            .unwrap()
            .id,
        a.id
    );
    assert_eq!(
        vol::get_instance_for(&w.pool, "scratch", w.user, None, None)
            .await
            .unwrap()
            .unwrap()
            .id,
        r.id
    );
    assert!(vol::get_instance_for(&w.pool, "scratch", w.user, Some(c1), None)
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn create_refuses_wrong_scope_unknown_class_and_gone_scopes() {
    let w = world().await;
    let c1 = conv(&w.pool).await;
    assert!(
        matches!(
            create_with(&w, "scratch", w.user, Some(c1), CAPS).await,
            Err(CreateError::BadScope)
        ),
        "principal class with a conversation"
    );
    assert!(
        matches!(
            create_with(&w, "notes", w.user, None, CAPS).await,
            Err(CreateError::BadScope)
        ),
        "conversation class without one"
    );
    vol::put_class(&w.pool, &deployment("dep", "claim-a"))
        .await
        .unwrap();
    assert!(
        matches!(
            create_with(&w, "dep", w.user, None, CAPS).await,
            Err(CreateError::BadScope)
        ),
        "deployment classes have no instances"
    );
    assert!(matches!(
        create_with(&w, "nope", w.user, None, CAPS).await,
        Err(CreateError::UnknownClass)
    ));
    assert!(
        matches!(
            create_with(&w, "notes", w.user, Some(Uuid::new_v4()), CAPS).await,
            Err(CreateError::Gone)
        ),
        "unknown conversation"
    );
    assert!(
        matches!(
            create_with(&w, "scratch", Uuid::new_v4(), None, CAPS).await,
            Err(CreateError::Gone)
        ),
        "unknown principal"
    );
    let bob = insert_user(&w.pool, "bob", None, "active").await;
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(bob)
        .execute(&w.pool)
        .await
        .unwrap();
    assert!(
        matches!(
            create_with(&w, "scratch", bob, None, CAPS).await,
            Err(CreateError::Gone)
        ),
        "disabled principal"
    );
}

#[tokio::test]
async fn caps_count_every_row_including_erasing() {
    let w = world().await;
    for i in 0..3 {
        put_class(&w, &format!("c{i}"), "principal", 64).await;
    }
    let caps = Caps {
        per_principal: 2,
        principal_mib: 100_000,
        total: 50,
    };
    let a = create_with(&w, "c0", w.user, None, caps).await.unwrap();
    create_with(&w, "c1", w.user, None, caps).await.unwrap();
    assert!(matches!(
        create_with(&w, "c2", w.user, None, caps).await,
        Err(CreateError::CapExceeded(CapKind::PerPrincipal))
    ));
    // an erasing row still counts (its PVC exists)
    assert!(vol::mark_erasing(&w.pool, a.id, "operator").await.unwrap());
    assert!(matches!(
        create_with(&w, "c2", w.user, None, caps).await,
        Err(CreateError::CapExceeded(CapKind::PerPrincipal))
    ));
    // once the PVC is confirmed gone and the row dropped, there is room
    assert!(vol::delete_row(&w.pool, a.id).await.unwrap());
    create_with(&w, "c2", w.user, None, caps).await.unwrap();
    // another principal is unaffected
    let bob = insert_user(&w.pool, "bob", None, "active").await;
    create_with(&w, "c0", bob, None, caps).await.unwrap();
}

#[tokio::test]
async fn the_mib_and_total_caps_count_erasing_rows_too() {
    let w = world().await;
    put_class(&w, "big", "principal", 512).await;
    put_class(&w, "mid", "principal", 256).await;
    let caps = Caps {
        per_principal: 10,
        principal_mib: 768,
        total: 3,
    };
    let big = create_with(&w, "big", w.user, None, caps).await.unwrap();
    create_with(&w, "mid", w.user, None, caps).await.unwrap(); // 768 total
    assert!(matches!(
        create_with(&w, "scratch", w.user, None, caps).await,
        Err(CreateError::CapExceeded(CapKind::PrincipalMib))
    ));
    vol::mark_erasing(&w.pool, big.id, "idle").await.unwrap();
    assert!(
        matches!(
            create_with(&w, "scratch", w.user, None, caps).await,
            Err(CreateError::CapExceeded(CapKind::PrincipalMib))
        ),
        "erasing MiB still count"
    );
    vol::delete_row(&w.pool, big.id).await.unwrap();
    create_with(&w, "scratch", w.user, None, caps)
        .await
        .unwrap(); // 256 + 128
                   // total: a third principal fills the deployment
    let bob = insert_user(&w.pool, "bob", None, "active").await;
    create_with(&w, "mid", bob, None, caps).await.unwrap();
    let carol = insert_user(&w.pool, "carol", None, "active").await;
    assert!(matches!(
        create_with(&w, "mid", carol, None, caps).await,
        Err(CreateError::CapExceeded(CapKind::Total))
    ));
    assert_eq!(
        CapKind::Total.reason(),
        "the deployment's volume limit is reached"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_creates_cannot_pass_a_cap_together() {
    let w = world().await;
    for i in 0..10 {
        put_class(&w, &format!("k{i}"), "principal", 64).await;
    }
    let caps = Caps {
        per_principal: 3,
        principal_mib: 100_000,
        total: 50,
    };
    let mut tasks = Vec::new();
    for i in 0..10 {
        let (pool, user, me) = (w.pool.clone(), w.user, w.me);
        tasks.push(tokio::spawn(async move {
            vol::create_instance(
                &pool,
                Uuid::new_v4(),
                &format!("k{i}"),
                user,
                None,
                None,
                caps,
                me,
                LEASE,
            )
            .await
        }));
    }
    let mut ok = 0;
    let mut capped = 0;
    for t in tasks {
        match t.await.unwrap() {
            Ok(_) => ok += 1,
            Err(CreateError::CapExceeded(CapKind::PerPrincipal)) => capped += 1,
            Err(e) => panic!("{e}"),
        }
    }
    assert_eq!((ok, capped), (3, 7));

    // the deployment-wide cap across principals
    let w = world().await;
    let caps = Caps {
        per_principal: 10,
        principal_mib: 100_000,
        total: 4,
    };
    let mut tasks = Vec::new();
    for i in 0..8 {
        let user = insert_user(&w.pool, &format!("u{i}"), None, "active").await;
        let (pool, me) = (w.pool.clone(), w.me);
        tasks.push(tokio::spawn(async move {
            vol::create_instance(
                &pool,
                Uuid::new_v4(),
                "scratch",
                user,
                None,
                None,
                caps,
                me,
                LEASE,
            )
            .await
        }));
    }
    let mut ok = 0;
    for t in tasks {
        match t.await.unwrap() {
            Ok(_) => ok += 1,
            Err(CreateError::CapExceeded(CapKind::Total)) => {}
            Err(e) => panic!("{e}"),
        }
    }
    assert_eq!(ok, 4);
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_creates_for_one_scope_yield_one_row() {
    let w = world().await;
    let mut tasks = Vec::new();
    for _ in 0..6 {
        let (pool, user, me) = (w.pool.clone(), w.user, w.me);
        tasks.push(tokio::spawn(async move {
            vol::create_instance(
                &pool,
                Uuid::new_v4(),
                "scratch",
                user,
                None,
                None,
                CAPS,
                me,
                LEASE,
            )
            .await
        }));
    }
    let (mut ok, mut exists) = (0, 0);
    for t in tasks {
        match t.await.unwrap() {
            Ok(_) => ok += 1,
            Err(CreateError::Exists) => exists += 1,
            Err(e) => panic!("{e}"),
        }
    }
    assert_eq!((ok, exists), (1, 5));
}

#[tokio::test]
async fn a_new_row_may_be_created_while_the_old_one_is_erasing() {
    let w = world().await;
    let old = create(&w, "scratch").await;
    assert!(vol::mark_erasing(&w.pool, old.id, "operator")
        .await
        .unwrap());
    assert!(
        vol::get_instance_for(&w.pool, "scratch", w.user, None, None)
            .await
            .unwrap()
            .is_none(),
        "erasing rows are not the scope's row"
    );
    let fresh = create(&w, "scratch").await;
    assert_ne!(fresh.id, old.id);
    assert_ne!(fresh.pvc_name, old.pvc_name);
}

#[tokio::test]
async fn acquire_busy_erasing_and_none() {
    let w = world().await;
    let r = ready(&w, "scratch", w.user).await;
    let other = Uuid::new_v4();
    let Acquire::Acquired(got) = vol::acquire(&w.pool, r.id, other, LEASE).await.unwrap() else {
        panic!()
    };
    assert_eq!(
        (got.state.as_str(), got.owner_instance),
        ("busy", Some(other))
    );
    assert!(got.lease_until.unwrap() > chrono::Utc::now());
    assert_eq!(
        vol::acquire(&w.pool, r.id, w.me, LEASE).await.unwrap(),
        Acquire::Busy
    );
    assert!(vol::release(&w.pool, r.id, other).await.unwrap());
    assert!(vol::mark_erasing(&w.pool, r.id, "operator").await.unwrap());
    assert_eq!(
        vol::acquire(&w.pool, r.id, w.me, LEASE).await.unwrap(),
        Acquire::Erasing
    );
    assert_eq!(
        vol::acquire(&w.pool, Uuid::new_v4(), w.me, LEASE)
            .await
            .unwrap(),
        Acquire::None
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_acquires_have_one_winner() {
    let w = world().await;
    let r = ready(&w, "scratch", w.user).await;
    let mut tasks = Vec::new();
    for _ in 0..8 {
        let pool = w.pool.clone();
        tasks.push(tokio::spawn(async move {
            vol::acquire(&pool, r.id, Uuid::new_v4(), LEASE)
                .await
                .unwrap()
        }));
    }
    let mut won = 0;
    for t in tasks {
        match t.await.unwrap() {
            Acquire::Acquired(_) => won += 1,
            Acquire::Busy => {}
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(won, 1);
}

#[tokio::test]
async fn heartbeat_and_release_are_conditional_on_owner_and_state() {
    let w = world().await;
    let r = create(&w, "scratch").await;
    let stranger = Uuid::new_v4();
    assert!(vol::heartbeat(&w.pool, r.id, w.me, LEASE).await.unwrap());
    assert!(
        !vol::heartbeat(&w.pool, r.id, stranger, LEASE)
            .await
            .unwrap(),
        "wrong owner"
    );
    assert!(!vol::release(&w.pool, r.id, stranger).await.unwrap());
    let before = vol::get_instance(&w.pool, r.id).await.unwrap().unwrap();
    assert!(vol::release(&w.pool, r.id, w.me).await.unwrap());
    let after = vol::get_instance(&w.pool, r.id).await.unwrap().unwrap();
    assert_eq!(
        (
            after.state.as_str(),
            after.owner_instance,
            after.lease_until
        ),
        ("ready", None, None)
    );
    assert!(after.last_used_at >= before.last_used_at);
    assert!(
        !vol::release(&w.pool, r.id, w.me).await.unwrap(),
        "already released"
    );
    assert!(
        !vol::heartbeat(&w.pool, r.id, w.me, LEASE).await.unwrap(),
        "a ready row has no holder"
    );
    // erase clears the holder: heartbeat and release find nothing
    let Acquire::Acquired(_) = vol::acquire(&w.pool, r.id, w.me, LEASE).await.unwrap() else {
        panic!()
    };
    assert!(vol::mark_erasing(&w.pool, r.id, "operator").await.unwrap());
    assert!(!vol::heartbeat(&w.pool, r.id, w.me, LEASE).await.unwrap());
    assert!(!vol::release(&w.pool, r.id, w.me).await.unwrap());
    assert!(
        !vol::mark_erasing(&w.pool, r.id, "operator").await.unwrap(),
        "idempotent"
    );
    let row = vol::get_instance(&w.pool, r.id).await.unwrap().unwrap();
    assert_eq!(
        (
            row.state.as_str(),
            row.stop_reason.as_deref(),
            row.owner_instance
        ),
        ("erasing", Some("operator"), None)
    );
}

#[tokio::test]
async fn a_lapsed_busy_row_is_listed_and_returns_to_ready_only_when_lapsed() {
    let w = world().await;
    let r = create(&w, "scratch").await;
    assert!(vol::lapsed_busy(&w.pool).await.unwrap().is_empty());
    assert!(
        vol::return_to_ready(&w.pool, r.id).await.unwrap().is_none(),
        "a live lease is not lapsed"
    );
    backdate_lease(&w.pool, r.id).await;
    let lapsed = vol::lapsed_busy(&w.pool).await.unwrap();
    assert_eq!(lapsed.iter().map(|l| l.id).collect::<Vec<_>>(), [r.id]);
    // a heartbeat that raced the sweep saves it
    assert!(vol::heartbeat(&w.pool, r.id, w.me, LEASE).await.unwrap());
    assert!(vol::return_to_ready(&w.pool, r.id).await.unwrap().is_none());
    backdate_lease(&w.pool, r.id).await;
    assert_eq!(
        vol::acquire(&w.pool, r.id, Uuid::new_v4(), LEASE)
            .await
            .unwrap(),
        Acquire::Busy,
        "until the sweep returns it"
    );
    assert_eq!(vol::return_to_ready(&w.pool, r.id).await.unwrap().as_deref(), Some("ready"));
    let row = vol::get_instance(&w.pool, r.id).await.unwrap().unwrap();
    assert_eq!(
        (row.state.as_str(), row.owner_instance, row.lease_until),
        ("ready", None, None)
    );
    assert!(
        !vol::release(&w.pool, r.id, w.me).await.unwrap(),
        "the old holder's release finds nothing"
    );
    assert!(matches!(
        vol::acquire(&w.pool, r.id, Uuid::new_v4(), LEASE)
            .await
            .unwrap(),
        Acquire::Acquired(_)
    ));
}

#[tokio::test]
async fn idle_ready_rows_older_than_the_class_limit_start_erasing() {
    let w = world().await;
    let mut c = class("short", "principal", 64);
    c.idle_days = Some(7);
    vol::put_class(&w.pool, &c).await.unwrap();
    let old = ready(&w, "short", w.user).await;
    let fresh = ready(&w, "scratch", w.user).await; // idle_days 30
    let busy = {
        let bob = insert_user(&w.pool, "bob", None, "active").await;
        create_with(&w, "short", bob, None, CAPS).await.unwrap()
    };
    backdate_use(&w.pool, old.id, 8).await;
    backdate_use(&w.pool, fresh.id, 8).await;
    backdate_use(&w.pool, busy.id, 400).await;
    let stopped = vol::stop_idle(&w.pool).await.unwrap();
    assert_eq!(stopped.iter().map(|r| r.id).collect::<Vec<_>>(), [old.id]);
    let row = vol::get_instance(&w.pool, old.id).await.unwrap().unwrap();
    assert_eq!(
        (row.state.as_str(), row.stop_reason.as_deref()),
        ("erasing", Some("idle"))
    );
    assert_eq!(
        vol::get_instance(&w.pool, fresh.id)
            .await
            .unwrap()
            .unwrap()
            .state,
        "ready"
    );
    assert_eq!(
        vol::get_instance(&w.pool, busy.id)
            .await
            .unwrap()
            .unwrap()
            .state,
        "busy",
        "a busy row is never idle-erased"
    );
    assert!(
        vol::stop_idle(&w.pool).await.unwrap().is_empty(),
        "idempotent"
    );
    // the sweep reads erasing rows, deletes them once the PVC is gone, and only erasing rows
    assert_eq!(
        vol::erasing_rows(&w.pool)
            .await
            .unwrap()
            .iter()
            .map(|r| r.id)
            .collect::<Vec<_>>(),
        [old.id]
    );
    assert!(
        !vol::delete_row(&w.pool, fresh.id).await.unwrap(),
        "only erasing rows are deleted"
    );
    assert!(vol::delete_row(&w.pool, old.id).await.unwrap());
    assert!(!vol::delete_row(&w.pool, old.id).await.unwrap());
}

#[tokio::test]
async fn orphan_helpers_list_ids_names_and_claims() {
    let w = world().await;
    vol::put_class(&w.pool, &deployment("dep", "operator-claim"))
        .await
        .unwrap();
    let a = create(&w, "scratch").await;
    vol::mark_erasing(&w.pool, a.id, "idle").await.unwrap();
    let b = create(&w, "scratch").await;
    let mut ids = vol::all_ids(&w.pool).await.unwrap();
    ids.sort();
    let mut expect = vec![a.id, b.id];
    expect.sort();
    assert_eq!(ids, expect, "every state");
    let mut names = vol::pvc_names(&w.pool).await.unwrap();
    names.sort();
    let mut expect = vec![a.pvc_name.clone(), b.pvc_name.clone()];
    expect.sort();
    assert_eq!(names, expect);
    assert_eq!(
        vol::class_claims(&w.pool).await.unwrap(),
        ["operator-claim"]
    );
    assert_eq!(vol::instances(&w.pool, "scratch").await.unwrap().len(), 2);
    assert!(vol::instances(&w.pool, "notes").await.unwrap().is_empty());
    assert_eq!(vol::count_live(&w.pool).await.unwrap(), 1);
}

#[tokio::test]
async fn mark_class_erasing_moves_every_live_instance() {
    let w = world().await;
    let a = ready(&w, "scratch", w.user).await;
    let bob = insert_user(&w.pool, "bob", None, "active").await;
    let b = create_with(&w, "scratch", bob, None, CAPS).await.unwrap(); // busy
    let keep = create_with(&w, "notes", w.user, Some(conv(&w.pool).await), CAPS)
        .await
        .unwrap();
    let rows = vol::mark_class_erasing(&w.pool, "scratch", "operator")
        .await
        .unwrap();
    let mut ids: Vec<Uuid> = rows.iter().map(|r| r.id).collect();
    ids.sort();
    let mut expect = vec![a.id, b.id];
    expect.sort();
    assert_eq!(ids, expect);
    assert_eq!(
        vol::get_instance(&w.pool, keep.id)
            .await
            .unwrap()
            .unwrap()
            .state,
        "busy"
    );
    assert!(
        vol::mark_class_erasing(&w.pool, "scratch", "operator")
            .await
            .unwrap()
            .is_empty(),
        "idempotent"
    );
}

// ---------- erase ----------

#[tokio::test]
async fn erase_conversation_marks_its_rows_idempotently_and_returns_pvc_names() {
    let w = world().await;
    let c1 = conv(&w.pool).await;
    let c2 = conv(&w.pool).await;
    let a = create_with(&w, "notes", w.user, Some(c1), CAPS)
        .await
        .unwrap(); // busy: its holder must lose the lease
    let keep = create_with(&w, "notes", w.user, Some(c2), CAPS)
        .await
        .unwrap();
    let principal_row = create(&w, "scratch").await;

    let mut tx = w.pool.begin().await.unwrap();
    let names = vol::erase_conversation(&mut tx, c1).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(names, [a.pvc_name.clone()]);
    let row = vol::get_instance(&w.pool, a.id).await.unwrap().unwrap();
    assert_eq!(
        (
            row.state.as_str(),
            row.stop_reason.as_deref(),
            row.owner_instance,
            row.lease_until
        ),
        ("erasing", Some("erased"), None, None)
    );
    assert!(!vol::heartbeat(&w.pool, a.id, w.me, LEASE).await.unwrap());
    assert!(!vol::release(&w.pool, a.id, w.me).await.unwrap());
    assert_eq!(
        vol::get_instance(&w.pool, keep.id)
            .await
            .unwrap()
            .unwrap()
            .state,
        "busy",
        "other conversations are untouched"
    );
    assert_eq!(
        vol::get_instance(&w.pool, principal_row.id)
            .await
            .unwrap()
            .unwrap()
            .state,
        "busy",
        "principal volumes survive a conversation erase"
    );

    // idempotent: a re-run lists the row again (still pending) and keeps its reason
    let mut tx = w.pool.begin().await.unwrap();
    assert_eq!(
        vol::erase_conversation(&mut tx, c1).await.unwrap(),
        [a.pvc_name.clone()]
    );
    tx.commit().await.unwrap();
    assert_eq!(
        vol::get_instance(&w.pool, a.id)
            .await
            .unwrap()
            .unwrap()
            .stop_reason
            .as_deref(),
        Some("erased")
    );
    // a row already erasing for another reason keeps it
    let mut tx = w.pool.begin().await.unwrap();
    vol::mark_erasing(&w.pool, keep.id, "idle").await.unwrap();
    vol::erase_conversation(&mut tx, c2).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(
        vol::get_instance(&w.pool, keep.id)
            .await
            .unwrap()
            .unwrap()
            .stop_reason
            .as_deref(),
        Some("idle")
    );
    // a rolled-back erase changes nothing
    let mut tx = w.pool.begin().await.unwrap();
    vol::erase_principal(&mut tx, w.user).await.unwrap();
    drop(tx);
    assert_eq!(
        vol::get_instance(&w.pool, principal_row.id)
            .await
            .unwrap()
            .unwrap()
            .state,
        "busy"
    );
}

#[tokio::test]
async fn erase_principal_marks_every_row_of_the_principal_only() {
    let w = world().await;
    let c1 = conv(&w.pool).await;
    let a = create(&w, "scratch").await;
    let b = create_with(&w, "notes", w.user, Some(c1), CAPS)
        .await
        .unwrap();
    let bob = insert_user(&w.pool, "bob", None, "active").await;
    let o = create_with(&w, "scratch", bob, None, CAPS).await.unwrap();
    let mut tx = w.pool.begin().await.unwrap();
    let mut names = vol::erase_principal(&mut tx, w.user).await.unwrap();
    tx.commit().await.unwrap();
    names.sort();
    let mut expect = vec![a.pvc_name.clone(), b.pvc_name.clone()];
    expect.sort();
    assert_eq!(names, expect);
    for id in [a.id, b.id] {
        assert_eq!(
            vol::get_instance(&w.pool, id).await.unwrap().unwrap().state,
            "erasing"
        );
    }
    assert_eq!(
        vol::get_instance(&w.pool, o.id)
            .await
            .unwrap()
            .unwrap()
            .state,
        "busy"
    );
}

#[tokio::test]
async fn the_real_erases_report_volumes_pending() {
    use kubeclaw_store::principal_erase::{erase_principal_rows, PrincipalEraseCounts};
    use kubeclaw_store::PrincipalId;
    let w = world().await;
    let conv_id: Uuid = sqlx::query_scalar(
        "INSERT INTO conversation (id, channel_instance_id, conversation_ref) VALUES (gen_random_uuid(), 'c1', 'room') RETURNING id",
    )
    .fetch_one(&w.pool)
    .await
    .unwrap();
    let a = create_with(&w, "notes", w.user, Some(conv_id), CAPS)
        .await
        .unwrap();
    let b = create(&w, "scratch").await;
    let counts = kubeclaw_store::conversation::erase(&w.pool, "c1", "room")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(counts.volumes_pending, [a.pvc_name.clone()]);
    assert_eq!(
        vol::get_instance(&w.pool, a.id)
            .await
            .unwrap()
            .unwrap()
            .state,
        "erasing"
    );
    assert_eq!(
        vol::get_instance(&w.pool, b.id)
            .await
            .unwrap()
            .unwrap()
            .state,
        "busy"
    );

    // principal erase: re-marks the erased conversation's row too, and the pending list never counts as "erased something"
    let admin = insert_user(&w.pool, "root", None, "active").await;
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(w.user)
        .execute(&w.pool)
        .await
        .unwrap();
    let c = erase_principal_rows(&w.pool, w.user, PrincipalId(admin), "admin")
        .await
        .unwrap();
    let mut got = c.volumes_pending.clone();
    got.sort();
    let mut expect = vec![a.pvc_name.clone(), b.pvc_name.clone()];
    expect.sort();
    assert_eq!(got, expect);
    assert_eq!(
        vol::get_instance(&w.pool, b.id)
            .await
            .unwrap()
            .unwrap()
            .state,
        "erasing"
    );
    // a re-run: nothing erased, the rows are still pending, no audit row
    let again = erase_principal_rows(&w.pool, w.user, PrincipalId(admin), "admin")
        .await
        .unwrap();
    assert_eq!(again.volumes_pending.len(), 2);
    assert!(!again.erased_something());
    assert!(!again.audited);
    let only_pending = PrincipalEraseCounts {
        volumes_pending: vec!["kc-vol-x".into()],
        ..Default::default()
    };
    assert!(!only_pending.erased_something());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_create_racing_a_conversation_erase_leaves_no_live_row() {
    let w = world().await;
    for i in 0..10 {
        let conv_id: Uuid = sqlx::query_scalar(
            "INSERT INTO conversation (id, channel_instance_id, conversation_ref) VALUES (gen_random_uuid(), 'c1', $1) RETURNING id",
        )
        .bind(format!("room{i}"))
        .fetch_one(&w.pool)
        .await
        .unwrap();
        let (pool, user, me) = (w.pool.clone(), w.user, w.me);
        let creator = tokio::spawn(async move {
            vol::create_instance(
                &pool,
                Uuid::new_v4(),
                "notes",
                user,
                Some(conv_id),
                None,
                CAPS,
                me,
                LEASE,
            )
            .await
        });
        kubeclaw_store::conversation::erase(&w.pool, "c1", &format!("room{i}"))
            .await
            .unwrap()
            .unwrap();
        let _ = creator.await.unwrap();
        let live: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM managed_volume WHERE conversation_id = $1 AND state <> 'erasing'",
        )
        .bind(conv_id)
        .fetch_one(&w.pool)
        .await
        .unwrap();
        assert_eq!(live, 0, "round {i}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_create_racing_a_principal_erase_leaves_no_live_row() {
    use kubeclaw_store::principal_erase::erase_principal_rows;
    use kubeclaw_store::PrincipalId;
    let w = world().await;
    let admin = insert_user(&w.pool, "root", None, "active").await;
    for i in 0..8 {
        let user = insert_user(&w.pool, &format!("racer{i}"), None, "active").await;
        sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
            .bind(user)
            .execute(&w.pool)
            .await
            .unwrap();
        let (pool, me) = (w.pool.clone(), w.me);
        let creator = tokio::spawn(async move {
            vol::create_instance(
                &pool,
                Uuid::new_v4(),
                "scratch",
                user,
                None,
                None,
                CAPS,
                me,
                LEASE,
            )
            .await
        });
        erase_principal_rows(&w.pool, user, PrincipalId(admin), "admin")
            .await
            .unwrap();
        let res = creator.await.unwrap();
        // a disabled principal never gets a row at all
        assert!(matches!(res, Err(CreateError::Gone)), "round {i}: {res:?}");
    }
    // and an ACTIVE user whose erase starts after a create committed: the row is marked, not live
    let user = insert_user(&w.pool, "racer-active", None, "active").await;
    let r = create_with(&w, "scratch", user, None, CAPS).await.unwrap();
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(user)
        .execute(&w.pool)
        .await
        .unwrap();
    let c = erase_principal_rows(&w.pool, user, PrincipalId(admin), "admin")
        .await
        .unwrap();
    assert_eq!(c.volumes_pending, [r.pvc_name.clone()]);
    assert_eq!(
        vol::get_instance(&w.pool, r.id)
            .await
            .unwrap()
            .unwrap()
            .state,
        "erasing"
    );
}

#[tokio::test]
async fn an_unprovisioned_row_cannot_be_released_and_a_lapse_sends_it_to_erasing() {
    let w = world().await;
    let r = create_with(&w, "scratch", w.user, None, CAPS).await.unwrap();
    assert_eq!(r.provisioned_at, None);
    assert!(!vol::release(&w.pool, r.id, w.me).await.unwrap(), "release is refused before mark_provisioned");
    assert_eq!(vol::get_instance(&w.pool, r.id).await.unwrap().unwrap().state, "busy");
    // a stranger cannot confirm it
    assert!(!vol::mark_provisioned(&w.pool, r.id, Uuid::new_v4()).await.unwrap());
    // the creator died: the lapse sweep sends it to erasing so the PVC (if any) is deleted by name
    backdate_lease(&w.pool, r.id).await;
    assert_eq!(vol::return_to_ready(&w.pool, r.id).await.unwrap().as_deref(), Some("erasing"));
    let row = vol::get_instance(&w.pool, r.id).await.unwrap().unwrap();
    assert_eq!((row.state.as_str(), row.stop_reason.as_deref(), row.owner_instance, row.lease_until), ("erasing", Some("unprovisioned"), None, None));
    assert!(!vol::mark_provisioned(&w.pool, r.id, w.me).await.unwrap(), "too late");
}

#[tokio::test]
async fn mark_provisioned_then_release_works_and_abandon_is_owner_conditional() {
    let w = world().await;
    let r = create_with(&w, "scratch", w.user, None, CAPS).await.unwrap();
    assert!(vol::mark_provisioned(&w.pool, r.id, w.me).await.unwrap());
    assert!(vol::mark_provisioned(&w.pool, r.id, w.me).await.unwrap(), "idempotent");
    assert!(vol::get_instance(&w.pool, r.id).await.unwrap().unwrap().provisioned_at.is_some());
    assert!(vol::release(&w.pool, r.id, w.me).await.unwrap());
    assert!(!vol::mark_provisioned(&w.pool, r.id, w.me).await.unwrap(), "a ready row has no creator");

    let bob = insert_user(&w.pool, "bob", None, "active").await;
    let f = create_with(&w, "scratch", bob, None, CAPS).await.unwrap();
    assert!(!vol::abandon(&w.pool, f.id, Uuid::new_v4()).await.unwrap(), "a stranger cannot abandon");
    assert_eq!(vol::get_instance(&w.pool, f.id).await.unwrap().unwrap().state, "busy");
    assert!(vol::abandon(&w.pool, f.id, w.me).await.unwrap());
    let row = vol::get_instance(&w.pool, f.id).await.unwrap().unwrap();
    assert_eq!((row.state.as_str(), row.stop_reason.as_deref(), row.owner_instance), ("erasing", Some("create_failed"), None));
    assert!(!vol::abandon(&w.pool, f.id, w.me).await.unwrap(), "once");
    // the scope is free for a fresh row while the half-created PVC is deleted
    create_with(&w, "scratch", bob, None, CAPS).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_release_racing_the_idle_sweep_wins_or_the_row_is_genuinely_idle() {
    let w = world().await;
    let mut c = class("short", "principal", 64);
    c.idle_days = Some(7);
    vol::put_class(&w.pool, &c).await.unwrap();
    for i in 0..8 {
        let user = insert_user(&w.pool, &format!("racer{i}"), None, "active").await;
        let r = ready(&w, "short", user).await;
        backdate_use(&w.pool, r.id, 8).await;
        // a call acquires and releases (bumping last_used_at) while the sweep runs
        let (p1, p2, me) = (w.pool.clone(), w.pool.clone(), w.me);
        let id = r.id;
        let call = tokio::spawn(async move {
            if let Acquire::Acquired(_) = vol::acquire(&p1, id, me, LEASE).await.unwrap() {
                vol::release(&p1, id, me).await.unwrap();
            }
        });
        let sweep = tokio::spawn(async move { vol::stop_idle(&p2).await.unwrap() });
        call.await.unwrap();
        let swept = sweep.await.unwrap();
        let row = vol::get_instance(&w.pool, r.id).await.unwrap().unwrap();
        // never an erasing row that a call is using, never a busy row the sweep marked
        assert!(
            (row.state == "erasing" && row.owner_instance.is_none()) || row.state == "ready",
            "round {i}: {} swept={}",
            row.state,
            swept.len()
        );
        if row.state == "erasing" {
            assert_eq!(row.stop_reason.as_deref(), Some("idle"));
        } else {
            assert!(swept.iter().all(|s| s.id != r.id), "a row that stayed ready was not reported idle");
        }
    }
}

#[tokio::test]
async fn delete_class_tolerates_a_hand_edited_non_array_volumes_value() {
    let w = world().await;
    for (i, v) in ["\"text\"", "{}", "5", "null"].iter().enumerate() {
        sqlx::query(
            "INSERT INTO tool_manifest (name, image, description, args_json_schema, timeout_seconds, needs_workspace, volumes) \
             VALUES ($1, 'img@sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855', 'd', '{}', 10, false, $2::jsonb)",
        )
        .bind(format!("t{i}"))
        .bind(v)
        .execute(&w.pool)
        .await
        .unwrap();
    }
    sqlx::query(
        "INSERT INTO sandbox_manifest (name, image, description, commands, network, limits, approval, volumes) \
         VALUES ('b1', 'img@sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855', 'd', '{}', 'none', '{}', 'always', '[1, \"x\"]')",
    )
    .execute(&w.pool)
    .await
    .unwrap();
    assert!(vol::delete_class(&w.pool, "scratch").await.unwrap(), "malformed values name no class and do not error");
}

#[tokio::test]
async fn instances_page_walks_every_row_once_across_equal_creation_times() {
    let w = world().await;
    let mut ids = Vec::new();
    for i in 0..5 {
        let owner = insert_user(&w.pool, &format!("p{i}"), None, "active").await;
        ids.push(ready(&w, "scratch", owner).await.id);
    }
    // Equal sort keys: every row of the class shares one `created_at`, so only the id breaks ties.
    sqlx::query("UPDATE managed_volume SET created_at = '2026-01-01T00:00:00Z' WHERE class = 'scratch'")
        .execute(&w.pool)
        .await
        .unwrap();
    ids.sort();
    let (mut seen, mut after) = (Vec::new(), None);
    loop {
        let rows = vol::instances_page(&w.pool, "scratch", after, 3).await.unwrap();
        let more = rows.len() > 2;
        for r in rows.iter().take(2) {
            seen.push(r.id);
        }
        match (more, rows.get(1)) {
            (true, Some(last)) => after = Some((last.created_at, last.id)),
            _ => break,
        }
    }
    assert_eq!(seen, ids, "ties on created_at: each row once, in id order");
    assert!(vol::instances_page(&w.pool, "notes", None, 10).await.unwrap().is_empty());
}
