//! The error-code table of `docs/ADMIN-API.md` ("### Error codes") is the registry of `admin/codes.rs`: every code with its one status and
//! its default `Retry-After`, no more and no fewer. The table is generated from the registry (the `print_the_error_code_table` test with
//! `--ignored --nocapture` prints it); this test pins the document against it.

use std::collections::BTreeMap;

use kubeclaw_coordinator::admin::codes;

/// `(status, retry-after seconds)` per documented code of the `### Error codes` table.
fn documented() -> BTreeMap<String, (u16, u32)> {
    let doc = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/ADMIN-API.md"),
    )
    .unwrap();
    let mut lines = doc.lines().skip_while(|l| *l != "### Error codes");
    assert!(
        lines.next().is_some(),
        "ADMIN-API.md needs a `### Error codes` section"
    );
    let mut out = BTreeMap::new();
    for line in lines {
        if line.starts_with('#') {
            break;
        }
        let cells: Vec<&str> = line
            .trim()
            .trim_matches('|')
            .split('|')
            .map(str::trim)
            .collect();
        if cells.len() < 4 || !cells[0].starts_with('`') {
            continue;
        }
        let Ok(status) = cells[1].parse::<u16>() else {
            continue;
        };
        let code = cells[0].trim_matches('`').to_string();
        let retry = cells[2]
            .strip_suffix(" s")
            .map_or(0, |n| n.parse().unwrap());
        let prev = out.insert(code.clone(), (status, retry));
        assert!(prev.is_none(), "`{code}` is documented twice");
    }
    out
}

fn registered() -> BTreeMap<String, (u16, u32)> {
    let mut out: BTreeMap<String, (u16, u32)> = codes::CODES
        .iter()
        .map(|s| (s.code.to_string(), (s.status, s.retry_after_secs)))
        .collect();
    for (shown, _, _, status, _) in codes::families() {
        out.insert((*shown).to_string(), (*status, 0));
    }
    out
}

#[test]
fn the_documented_error_table_is_the_registry() {
    let (doc, reg) = (documented(), registered());
    assert!(reg.len() > 150, "the registry looks empty: {}", reg.len());
    let missing: Vec<_> = reg.keys().filter(|c| !doc.contains_key(*c)).collect();
    assert!(
        missing.is_empty(),
        "codes in admin/codes.rs but not in the `### Error codes` table: {missing:?}"
    );
    let stale: Vec<_> = doc.keys().filter(|c| !reg.contains_key(*c)).collect();
    assert!(
        stale.is_empty(),
        "codes in the table that admin/codes.rs does not list: {stale:?}"
    );
    let differing: Vec<_> = reg
        .iter()
        .filter(|(c, v)| doc[*c] != **v)
        .map(|(c, v)| format!("{c}: registry {v:?}, document {:?}", doc[c]))
        .collect();
    assert!(
        differing.is_empty(),
        "status or Retry-After differ: {differing:?}"
    );
}

/// The Markdown of the table, for pasting into the document: `cargo test -p kubeclaw-coordinator --test docs_error_codes -- --ignored --nocapture`.
#[test]
#[ignore = "prints the table"]
fn print_the_error_code_table() {
    let mut rows: Vec<(u16, String, String, &str)> = codes::CODES
        .iter()
        .map(|s| {
            (
                s.status,
                s.code.to_string(),
                if s.retry_after_secs > 0 {
                    format!("{} s", s.retry_after_secs)
                } else {
                    "-".into()
                },
                s.meaning,
            )
        })
        .collect();
    rows.extend(
        codes::families()
            .iter()
            .map(|(shown, _, _, status, meaning)| {
                (*status, (*shown).to_string(), "-".into(), *meaning)
            }),
    );
    rows.sort();
    println!("| `code` | Status | `Retry-After` | Meaning |\n| --- | --- | --- | --- |");
    for (status, code, retry, meaning) in rows {
        println!("| `{code}` | {status} | {retry} | {meaning} |");
    }
}
