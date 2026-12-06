//! Programme O6 (docs/specs/2026-12-06-v2-api-consistency.md): every delegated READ writes `authz_audit` rows before it returns data,
//! one per target the response covers (principal the target, verb `read`, resource `delegated:<surface>`, via `delegate:<uuid>`, the
//! grant id in the reason). A read whose rows cannot be written fails with no data. alice and carol are targets, bob the delegate.

mod common;

use std::time::Duration;

use common::activity_world::*;
use common::delegated_http::{self as dh, Sse};
use common::insert_user;
use kubeclaw_store::access_grant::Scope;
use serde_json::Value;
use uuid::Uuid;

const MARKER: &str = "READ-AUDIT-MARKER-5531";
const ALL: [Scope; 5] = [
    Scope::ApprovalsRead,
    Scope::Activity,
    Scope::RunsRead,
    Scope::UsageRead,
    Scope::AuditRead,
];

struct D {
    aw: AW,
}

async fn world() -> D {
    let aw = world_with(None, vec![], |s| {
        s.with_approval_keepalive(Duration::from_millis(200))
    })
    .await;
    let carol = insert_user(&aw.w.pool, "carol").await;
    common::approvals_world::seed_password(&aw.w.pool, carol).await;
    D { aw }
}

type Row = (String, String, String, String, Option<String>, String);

impl D {
    async fn grant(&self, target: &str) -> Uuid {
        dh::grant(&self.aw.w.pool, "bob", target, &ALL, "carol").await
    }

    async fn get(&self, path: &str) -> (u16, Value) {
        dh::get(self.aw.w.addr, &self.aw.bob_token, path).await
    }

    /// Every `delegated:*` audit row so far, oldest first: (principal name, verb, resource, verdict, via, reason).
    async fn rows(&self) -> Vec<Row> {
        sqlx::query_as(
            r#"SELECT u.username, a.verb, a.resource, a.verdict, a.via, a.reason FROM authz_audit a JOIN "user" u ON u.id = a.principal
               WHERE a.resource LIKE 'delegated:%' ORDER BY a.id"#,
        )
        .fetch_all(&self.aw.w.pool)
        .await
        .unwrap()
    }

    /// Rows written by `f` alone.
    async fn written_by<F: std::future::Future>(&self, f: F) -> (F::Output, Vec<Row>) {
        let before = self.rows().await.len();
        let out = f.await;
        (out, self.rows().await.split_off(before))
    }

    async fn block_reads(&self) {
        sqlx::query("CREATE FUNCTION refuse_read_audit() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'refused'; END $$")
            .execute(&self.aw.w.pool)
            .await
            .unwrap();
        sqlx::query("CREATE TRIGGER refuse_read_audit BEFORE INSERT ON authz_audit FOR EACH ROW WHEN (NEW.resource LIKE 'delegated:%') EXECUTE FUNCTION refuse_read_audit()")
            .execute(&self.aw.w.pool)
            .await
            .unwrap();
    }
}

fn expect(rows: &[Row], who: &str, surface: &str, delegate: Uuid, grant: Uuid) {
    let row = rows
        .iter()
        .find(|r| r.0 == who && r.2 == format!("delegated:{surface}"))
        .unwrap_or_else(|| panic!("no {surface} row for {who}: {rows:?}"));
    assert_eq!(row.1, "read");
    assert_eq!(row.3, "allow");
    assert_eq!(
        row.4.as_deref(),
        Some(format!("delegate:{delegate}").as_str())
    );
    assert!(row.5.contains(&grant.to_string()), "{}", row.5);
}

#[tokio::test]
async fn each_surface_writes_one_row_for_its_target_before_returning() {
    let d = world().await;
    let g = d.grant("alice").await;
    let bob = dh::uid(&d.aw.w.pool, "bob").await;
    let (run, approval) = dh::park_run_rows(&d.aw.w.pool, "alice", MARKER).await;
    let run = run.to_string();
    let paths = [
        ("users", "/v1/delegated/users".to_string()),
        ("usage", "/v1/delegated/usage?user=alice".to_string()),
        ("approvals", "/v1/delegated/approvals".to_string()),
        ("approvals", format!("/v1/delegated/approvals/{approval}")),
        ("activity", "/v1/delegated/activity/turns".to_string()),
        ("runs", "/v1/delegated/runs".to_string()),
        ("runs", format!("/v1/delegated/runs/{run}")),
        ("audit", "/v1/delegated/audit".to_string()),
    ];
    for (surface, path) in paths {
        let ((status, body), rows) = d.written_by(d.get(&path)).await;
        assert_eq!(status, 200, "{path}: {body}");
        assert_eq!(rows.len(), 1, "{path}: {rows:?}");
        expect(&rows, "alice", surface, bob, g);
    }
    // The audit read returns its own just-written row (written first, then queried): page 1 shows it, and it is the newest.
    let (_, audit) = d.get("/v1/delegated/audit?resource=delegated:audit").await;
    let items = audit["items"].as_array().unwrap();
    assert!(
        !items.is_empty() && items.iter().all(|i| i["resource"] == "delegated:audit"),
        "{audit}"
    );
}

#[tokio::test]
async fn a_list_over_several_targets_writes_one_row_per_target_even_without_items() {
    let d = world().await;
    let ga = d.grant("alice").await;
    let gc = d.grant("carol").await;
    let bob = dh::uid(&d.aw.w.pool, "bob").await;
    // Only alice has an approval; carol contributes nothing.
    dh::park_run_rows(&d.aw.w.pool, "alice", MARKER).await;
    let ((_, list), rows) = d.written_by(d.get("/v1/delegated/approvals")).await;
    assert_eq!(list["items"].as_array().unwrap().len(), 1);
    assert_eq!(rows.len(), 2, "{rows:?}");
    expect(&rows, "alice", "approvals", bob, ga);
    expect(&rows, "carol", "approvals", bob, gc);
    let (_, rows) = d.written_by(d.get("/v1/delegated/users")).await;
    assert_eq!(rows.len(), 2, "one per listed target: {rows:?}");
    // `?user=` narrows the rows to that target.
    let (_, rows) = d.written_by(d.get("/v1/delegated/runs?user=carol")).await;
    assert_eq!(rows.len(), 1);
    expect(&rows, "carol", "runs", bob, gc);
}

#[tokio::test]
async fn reads_of_the_callers_own_data_and_refusals_write_no_row() {
    let d = world().await;
    d.grant("alice").await;
    let (_, rows) = d
        .written_by(async {
            let own = d.get("/v1/access-grants").await.0;
            let usage = d.get("/v1/usage").await.0;
            let unseen = d.get("/v1/delegated/usage?user=carol").await.0;
            let missing = d
                .get(&format!("/v1/delegated/runs/{}", Uuid::new_v4()))
                .await
                .0;
            let bad = d.get("/v1/delegated/approvals?status=nonsense").await.0;
            (own, usage, unseen, missing, bad)
        })
        .await;
    assert!(rows.is_empty(), "{rows:?}");
    // A user with no grant lists nothing and writes nothing.
    let dave = dh::get(d.aw.w.addr, &d.aw.w.token, "/v1/delegated/runs").await;
    assert_eq!(dave.0, 200);
    assert!(d.rows().await.is_empty());
}

#[tokio::test]
async fn opening_a_stream_writes_its_rows_once_and_events_and_keepalives_write_none() {
    let d = world().await;
    let ga = d.grant("alice").await;
    let bob = dh::uid(&d.aw.w.pool, "bob").await;
    for (surface, path) in [
        ("approvals", "/v1/delegated/approvals/events"),
        ("activity", "/v1/delegated/activity/events"),
    ] {
        let before = d.rows().await.len();
        let mut sse = Sse::open(d.aw.w.addr, &d.aw.bob_token, path).await.unwrap();
        let first = sse.next().await;
        assert_eq!(first.name, "snapshot");
        let rows = d.rows().await.split_off(before);
        assert_eq!(rows.len(), 1, "{path}: {rows:?}");
        expect(&rows, "alice", surface, bob, ga);
        // Several keepalives (200 ms each) and, for approvals, a new event: still one row.
        sse.keepalives(3).await;
        if surface == "approvals" {
            dh::park_run_rows(&d.aw.w.pool, "alice", MARKER).await;
        }
        let _ = sse.poll_next(Duration::from_millis(300)).await;
        assert_eq!(
            d.rows().await.len(),
            before + 1,
            "{path}: nothing more after the open"
        );
        drop(sse);
    }
}

/// `Retry-After` and status of a stream open attempt, read raw.
async fn refused(d: &D, token: &str, path: &str) -> (u16, Option<String>, Value) {
    let r = reqwest::Client::new()
        .get(format!("http://{}{path}", d.aw.w.addr))
        .bearer_auth(token)
        .send()
        .await
        .unwrap();
    let status = r.status().as_u16();
    let retry = r
        .headers()
        .get("retry-after")
        .map(|v| v.to_str().unwrap().to_string());
    (status, retry, r.json().await.unwrap_or(Value::Null))
}

#[tokio::test]
async fn a_refused_stream_is_429_with_retry_after_and_writes_no_audit_row() {
    let d = D {
        aw: world_with(None, vec![], |s| {
            s.with_approval_keepalive(Duration::from_millis(200))
                .with_approval_stream_caps(10, 1)
                .with_activity_stream_caps(10, 1)
        })
        .await,
    };
    let carol = insert_user(&d.aw.w.pool, "carol").await;
    common::approvals_world::seed_password(&d.aw.w.pool, carol).await;
    d.grant("alice").await;
    for path in [
        "/v1/delegated/approvals/events",
        "/v1/delegated/activity/events",
    ] {
        let _open = Sse::open(d.aw.w.addr, &d.aw.bob_token, path).await.unwrap();
        let before = d.rows().await.len();
        let (status, retry, v) = refused(&d, &d.aw.bob_token, path).await;
        assert_eq!(
            (status, v["code"].as_str()),
            (429, Some("too_many_streams")),
            "{path}"
        );
        assert_eq!(retry.as_deref(), Some("5"), "{path}: Retry-After");
        assert_eq!(
            d.rows().await.len(),
            before,
            "{path}: a refused stream is not a read"
        );
    }
    // The owner streams share the constructor: alice holds a stream, her second is refused with the same header.
    for path in ["/v1/approvals/events", "/v1/activity/events"] {
        let _open = Sse::open(d.aw.w.addr, &d.aw.w.token, path).await.unwrap();
        let (status, retry, v) = refused(&d, &d.aw.w.token, path).await;
        assert_eq!(
            (status, v["code"].as_str(), retry.as_deref()),
            (429, Some("too_many_streams"), Some("5")),
            "{path}"
        );
    }
}

#[tokio::test]
async fn when_the_row_cannot_be_written_the_read_fails_and_returns_no_data() {
    let d = world().await;
    d.grant("alice").await;
    let (run, approval) = dh::park_run_rows(&d.aw.w.pool, "alice", MARKER).await;
    d.block_reads().await;
    let paths = [
        "/v1/delegated/users".to_string(),
        "/v1/delegated/usage?user=alice".to_string(),
        "/v1/delegated/approvals".to_string(),
        format!("/v1/delegated/approvals/{approval}"),
        "/v1/delegated/activity/turns".to_string(),
        "/v1/delegated/runs".to_string(),
        format!("/v1/delegated/runs/{run}"),
        "/v1/delegated/audit".to_string(),
    ];
    for path in paths {
        let (status, body) = d.get(&path).await;
        assert_eq!(status, 500, "{path}: {body}");
        let text = body.to_string();
        assert!(
            !text.contains("alice") && !text.contains("items"),
            "{path}: {text}"
        );
    }
    for path in [
        "/v1/delegated/approvals/events",
        "/v1/delegated/activity/events",
    ] {
        let r = Sse::open(d.aw.w.addr, &d.aw.bob_token, path).await;
        assert_eq!(r.err().map(|(s, _)| s), Some(500), "{path}");
    }
    // Reads of the caller's own data are unaffected by the block.
    assert_eq!(d.get("/v1/access-grants").await.0, 200);
}

/// The line up to its `//` comment, where the `//` is outside a string or char literal (`"a // b"` and `'/'` keep their text). A string
/// literal that does not end on its line is a panic: this scan reads one line at a time, so it must be extended before it can be trusted
/// with such a module.
fn strip_line_comment(line: &str) -> &str {
    let b = line.as_bytes();
    let (mut i, mut in_str) = (0, false);
    while i < b.len() {
        let c = b[i];
        if in_str {
            match c {
                b'\\' => i += 1,
                b'"' => in_str = false,
                _ => {}
            }
        } else if c == b'"' {
            in_str = true;
        } else if c == b'\''
            && i + 2 < b.len()
            && (b[i + 2] == b'\'' || (b[i + 1] == b'\\' && i + 3 < b.len() && b[i + 3] == b'\''))
        {
            i += if b[i + 1] == b'\\' { 3 } else { 2 };
        } else if c == b'/' && b.get(i + 1) == Some(&b'/') {
            return &line[..i];
        }
        i += 1;
    }
    assert!(!in_str, "a string literal spans lines in a handler module (`{line}`): make `strip_line_comment` multi-line aware");
    line
}

/// The source of a module without its `//` comments (whole-line and trailing), so a mention of `audit_read(` or of a route in a comment
/// counts for nothing. A `//` inside a string literal is not a comment.
fn without_comments(src: &str) -> String {
    src.lines()
        .map(|l| {
            if l.trim_start().starts_with("//") {
                ""
            } else {
                strip_line_comment(l)
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
        + "\n"
}

#[test]
fn comment_stripping_keeps_string_literals_and_chars() {
    assert_eq!(
        strip_line_comment(r#"let u = "http://x"; // note"#),
        r#"let u = "http://x"; "#
    );
    assert_eq!(
        strip_line_comment(r#"let s = "a \" // b"; // c"#),
        r#"let s = "a \" // b"; "#
    );
    assert_eq!(
        strip_line_comment("let c = '/'; let d = '\\''; // c"),
        "let c = '/'; let d = '\\''; "
    );
    assert_eq!(
        strip_line_comment("audit_read(); // audit_read("),
        "audit_read(); "
    );
    assert_eq!(
        without_comments("// only\nfn f() {} // t\n"),
        "\nfn f() {} \n"
    );
}

#[test]
#[should_panic(expected = "string literal spans lines")]
fn a_string_that_spans_lines_is_refused_rather_than_misread() {
    strip_line_comment(r#"let s = "open"#);
}

/// `(route, handler)` of every GET registration of the source: `.get("/v1/delegated/..", handler, ..)` and
/// `.route("/v1/delegated/..", get(handler))`.
fn get_registrations(src: &str) -> Vec<(String, String)> {
    let mut found = Vec::new();
    for (at, _) in src.match_indices("\"/v1/delegated/") {
        let before = src[..at].trim_end();
        let (route, rest) = src[at + 1..].split_once('"').unwrap();
        let rest = rest.trim_start_matches(',').trim_start();
        let handler = if before.ends_with(".get(") {
            rest.split([',', ')']).next()
        } else if before.ends_with(".route(") {
            rest.strip_prefix("get(").and_then(|r| r.split(')').next())
        } else {
            None
        };
        if let Some(h) = handler {
            found.push((route.to_string(), h.trim().to_string()));
        }
    }
    found
}

/// Every `GET /v1/delegated/*` handler calls `delegation::audit_read`: the registrations are read from the source of the
/// `admin/delegated_*.rs` modules (comments stripped), each registered handler's body must contain the call, and the discovered routes
/// must be exactly the `GET /v1/delegated/*` entries of `route_table()`, so a route added anywhere cannot go unchecked.
#[test]
fn every_delegated_get_handler_audits_its_read() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/admin");
    let mut checked = Vec::new();
    for entry in std::fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        if !name.starts_with("delegated_") || !name.ends_with(".rs") {
            continue;
        }
        let src = without_comments(&std::fs::read_to_string(&path).unwrap());
        for (route, handler) in get_registrations(&src) {
            let start = src
                .find(&format!("fn {handler}("))
                .unwrap_or_else(|| panic!("{name}: no fn {handler}"));
            let body = &src[start..];
            let body = &body[..body.find("\n}\n").expect("end of fn")];
            assert!(
                body.contains("audit_read("),
                "{name}: GET {route} (`{handler}`) does not call audit_read"
            );
            checked.push(route);
        }
    }
    checked.sort();
    let table: Vec<String> = {
        let mut t: Vec<String> = kubeclaw_coordinator::admin::route_table()
            .into_iter()
            .filter(|r| r.method == reqwest::Method::GET && r.path.starts_with("/v1/delegated/"))
            .map(|r| r.path.to_string())
            .collect();
        t.sort();
        t
    };
    assert_eq!(
        checked, table,
        "a GET /v1/delegated route registered where the scan does not look (or by a form it does not read) is unchecked"
    );
    assert_eq!(
        checked
            .iter()
            .map(|r| r.trim_start_matches("/v1/delegated/"))
            .collect::<Vec<_>>(),
        [
            "activity/events",
            "activity/turns",
            "approvals",
            "approvals/:id",
            "approvals/events",
            "audit",
            "runs",
            "runs/:id",
            "usage",
            "users"
        ]
    );
}
