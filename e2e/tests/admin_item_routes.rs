// e2e/tests/admin_item_routes.rs
//
// Forgejo #26/#31/#32: every admin resource has an item URL with GET, DELETE never takes a body (bindings, identities and
// quota get item paths, the old body DELETE is a 405), rows speak `user_id` + `username`, and a POST/PUT answers with the
// stored resource. Driven against the deployed coordinator over HTTP and through `kubeclaw-admin`'s new `get` subcommands.
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` and `--test-threads=1`.
mod support;

use anyhow::{ensure, Result};
use serde_json::{json, Value};
use support::*;

const ADMIN: &str = "admin-items-a";
const PW: &str = "admin-items-password-1";
const USER: &str = "item-user";
const ROLE: &str = "item-role";
const PROVIDER: &str = "channel:item-matrix";
const SUBJECT: &str = "@item:example.org";

fn url(admin: &AdminSession, segments: &[&str]) -> Result<reqwest::Url> {
    let mut u = reqwest::Url::parse(&format!("{}/admin", admin.addr))?;
    u.path_segments_mut()
        .map_err(|_| anyhow::anyhow!("not a base url"))?
        .extend(segments);
    Ok(u)
}

fn expect(r: reqwest::blocking::Response, status: u16, what: &str) -> Result<Value> {
    let got = r.status().as_u16();
    let text = r.text().unwrap_or_default();
    ensure!(
        got == status,
        "{what}: expected {status}, got {got}: {text}"
    );
    Ok(serde_json::from_str(&text).unwrap_or(Value::Null))
}

#[test]
fn items_have_urls_deletes_are_bodyless_and_mutations_return_the_resource() -> Result<()> {
    let admin = admin_session(ADMIN, PW)?;
    let c = reqwest::blocking::Client::new();
    let tok = &admin.token;
    // Idempotent re-run: clear what a previous run may have left (failures are fine).
    let _ = psql_scalar(&format!(r#"DELETE FROM "user" WHERE username = '{USER}'"#));
    let _ = psql_scalar(&format!("DELETE FROM role WHERE name = '{ROLE}'"));

    // Users: POST returns the user, GET :username returns the same row, the CLI `user get` agrees.
    let created = expect(
        c.post(url(&admin, &["users"])?)
            .bearer_auth(tok)
            .json(&json!({"username": USER, "password": "item-user-password-1"}))
            .send()?,
        201,
        "POST /admin/users",
    )?;
    ensure!(
        created["username"] == USER && created["id"].is_string(),
        "{created}"
    );
    let fetched = expect(
        c.get(url(&admin, &["users", USER])?)
            .bearer_auth(tok)
            .send()?,
        200,
        "GET user",
    )?;
    ensure!(
        fetched == created,
        "GET returns what POST returned: {fetched} vs {created}"
    );
    ensure!(
        admin.json(&["user", "get", USER])? == created,
        "CLI user get"
    );

    // Bindings: the item path carries the key, DELETE has no body, the old collection DELETE is gone.
    expect(
        c.put(url(&admin, &["roles", ROLE])?)
            .bearer_auth(tok)
            .json(&json!({"permissions": [{"verb": "invoke", "resource": "tool:item"}]}))
            .send()?,
        201,
        "PUT role",
    )?;
    let bound = expect(
        c.post(url(&admin, &["bindings"])?)
            .bearer_auth(tok)
            .json(&json!({"role": ROLE, "subject_kind": "user", "subject": USER}))
            .send()?,
        201,
        "POST binding",
    )?;
    ensure!(
        bound["subject"] == USER && bound["user"]["id"] == created["id"],
        "{bound}"
    );
    let item = ["bindings", ROLE, "user", USER];
    expect(
        c.get(url(&admin, &item)?).bearer_auth(tok).send()?,
        200,
        "GET binding",
    )?;
    ensure!(
        admin.json(&[
            "binding",
            "get",
            "--role",
            ROLE,
            "--subject-kind",
            "user",
            "--subject",
            USER
        ])?["role"]
            == ROLE,
        "CLI binding get"
    );
    expect(
        c.delete(url(&admin, &["bindings"])?)
            .bearer_auth(tok)
            .json(&json!({"role": ROLE, "subject_kind": "user", "subject": USER}))
            .send()?,
        405,
        "the old body DELETE",
    )?;
    expect(
        c.delete(url(&admin, &item)?).bearer_auth(tok).send()?,
        204,
        "DELETE binding",
    )?;
    expect(
        c.get(url(&admin, &item)?).bearer_auth(tok).send()?,
        404,
        "GET deleted binding",
    )?;

    // Identities: a Matrix id (`@`, `:`) in the item path.
    expect(
        c.post(url(&admin, &["identities"])?)
            .bearer_auth(tok)
            .json(&json!({"provider": PROVIDER, "subject": SUBJECT, "username": USER}))
            .send()?,
        201,
        "POST identity",
    )?;
    let ident = ["identities", PROVIDER, SUBJECT];
    let got = expect(
        c.get(url(&admin, &ident)?).bearer_auth(tok).send()?,
        200,
        "GET identity",
    )?;
    ensure!(
        got["subject"] == SUBJECT && got["user"]["username"] == USER,
        "{got}"
    );
    ensure!(
        admin.json(&[
            "identity",
            "get",
            "--provider",
            PROVIDER,
            "--subject",
            SUBJECT
        ])?["subject"]
            == SUBJECT,
        "CLI identity get"
    );
    expect(
        c.delete(url(&admin, &ident)?).bearer_auth(tok).send()?,
        204,
        "DELETE identity",
    )?;
    expect(
        c.get(url(&admin, &ident)?).bearer_auth(tok).send()?,
        404,
        "GET unlinked identity",
    )?;

    // Quota: PUT returns the bucket; the item path reads and deletes it.
    let bucket = expect(
        c.put(url(&admin, &["quota"])?)
            .bearer_auth(tok)
            .json(&json!({"subject": {"user": USER}, "kind": "llm_turn", "capacity": 3.0, "refill_per_second": 1.0}))
            .send()?,
        201,
        "PUT quota",
    )?;
    ensure!(
        bucket["kind"] == "llm_turn" && bucket["subject"]["user"] == USER,
        "{bucket}"
    );
    let q = ["quota", "user", USER, "llm_turn"];
    expect(
        c.get(url(&admin, &q)?).bearer_auth(tok).send()?,
        200,
        "GET quota",
    )?;
    ensure!(
        admin.json(&["quota", "get", "--user", USER, "--kind", "llm_turn"])?["capacity"] == 3.0,
        "CLI quota get"
    );
    expect(
        c.delete(url(&admin, &q)?).bearer_auth(tok).send()?,
        204,
        "DELETE quota",
    )?;

    // The filter vocabulary: `user=<username>`; an unknown user is a JSON 404 naming the field.
    let ghost = c
        .get(format!("{}/admin/schedules?user=ghost-nobody", admin.addr))
        .bearer_auth(tok)
        .send()?;
    let body = expect(ghost, 404, "unknown user filter")?;
    ensure!(body["field"] == "user", "{body}");

    // Cleanup.
    let _ = psql_scalar(&format!(r#"DELETE FROM "user" WHERE username = '{USER}'"#));
    let _ = psql_scalar(&format!("DELETE FROM role WHERE name = '{ROLE}'"));
    Ok(())
}
