// e2e/tests/admin_pagination.rs
//
// Forgejo #26/#33: every admin list answers `{items, next_cursor}` and pages by keyset. Driven against the deployed
// coordinator: a paged `GET /admin/users` visits every user exactly once, the CLI follows `next_cursor` by default and
// `--limit` caps it, and a bodiless service-token POST is accepted (#35 is covered by the integration suite).
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` and `--test-threads=1`.
mod support;

use anyhow::{ensure, Result};
use support::*;

const ADMIN_A: &str = "admin-paging-a";
const ADMIN_B: &str = "admin-paging-b";
const PW: &str = "admin-paging-password-1";

#[test]
fn a_paged_list_visits_every_row_once_and_the_cli_follows_the_cursor() -> Result<()> {
    let _other = admin_session(ADMIN_B, PW)?;
    let admin = admin_session(ADMIN_A, PW)?;
    let client = reqwest::blocking::Client::new();

    let mut seen: Vec<String> = Vec::new();
    let mut cursor: Option<String> = None;
    let mut pages = 0;
    let mut cursors = std::collections::HashSet::new();
    loop {
        let mut url = format!("{}/admin/users?limit=1", admin.addr);
        if let Some(c) = &cursor {
            url.push_str(&format!("&cursor={c}"));
        }
        let body: serde_json::Value = client.get(&url).bearer_auth(&admin.token).send()?.json()?;
        let items = body["items"].as_array().expect("an items array");
        ensure!(items.len() == 1, "limit=1 returns one row per page: {body}");
        seen.push(items[0]["username"].as_str().unwrap().to_string());
        pages += 1;
        // A cursor loop, not a row count: the shared e2e cluster accumulates users across runs (520 by 2026-11-09).
        ensure!(pages < 20_000, "runaway paging after {pages} pages");
        match body["next_cursor"].as_str() {
            Some(c) => {
                ensure!(cursors.insert(c.to_string()), "next_cursor {c} repeated after {pages} pages: a cursor loop");
                cursor = Some(c.to_string())
            }
            None => break,
        }
    }
    ensure!(pages >= 2, "two admins exist, so at least two pages: {seen:?}");
    let mut sorted = seen.clone();
    sorted.sort();
    sorted.dedup();
    ensure!(sorted == seen, "each user once, in username order: {seen:?}");
    ensure!(seen.contains(&ADMIN_A.to_string()) && seen.contains(&ADMIN_B.to_string()), "{seen:?}");

    // The CLI fetches every page by default; `--limit` caps the rows it prints.
    let (ok, all, err) = run_admin_cli(&admin.binary, &admin.addr, &["users", "--token", &admin.token], None)?;
    ensure!(ok, "users failed: {err}");
    let all: serde_json::Value = serde_json::from_str(&all)?;
    ensure!(all.as_array().map(Vec::len) == Some(seen.len()), "the CLI lists every user: {all}");
    let (ok, one, err) = run_admin_cli(
        &admin.binary,
        &admin.addr,
        &["users", "--limit", "1", "--token", &admin.token],
        None,
    )?;
    ensure!(ok, "users --limit failed: {err}");
    let one: serde_json::Value = serde_json::from_str(&one)?;
    ensure!(one.as_array().map(Vec::len) == Some(1), "--limit 1 prints one row: {one}");

    // Out-of-range limits are a JSON 400 naming the field.
    let bad = client
        .get(format!("{}/admin/users?limit=501", admin.addr))
        .bearer_auth(&admin.token)
        .send()?;
    ensure!(bad.status().as_u16() == 400, "limit=501 is refused");
    let bad: serde_json::Value = bad.json()?;
    ensure!(bad["field"] == "limit", "{bad}");
    Ok(())
}
