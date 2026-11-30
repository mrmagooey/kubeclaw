//! Guard for the store boundary (spec `docs/specs/2026-11-30-v2-store-boundary.md` S5): production code in
//! `crates/coordinator/src` and `crates/policy/src` must not run SQL. The rule lives in the `kubeclaw-store` crate docs
//! (`crates/store/src/lib.rs`: "Production SQL lives in kubeclaw-store").
//!
//! The scanner lexes each production file (test modules cut with the shared rule in `crate::source_scan`), so comments
//! never count and whitespace or line breaks cannot hide a call. It finds:
//! - calls of `sqlx::query`, `query_as`, `query_scalar`, their `!` macros, `raw_sql`, and `QueryBuilder::..`, also bare
//!   ones when the file imports them with `use sqlx::{..}`;
//! - string literals (normal, `\`-continued, multi-line, raw) that start with SELECT/INSERT/UPDATE/DELETE/WITH and
//!   contain FROM/INTO/SET/WHERE/VALUES/RETURNING as a word. A literal that is the first argument of a found call is
//!   part of that call's site, not a site of its own.

use crate::source_scan::{non_test_code, production_sources};
use std::collections::{BTreeMap, BTreeSet};

/// Production SQL sites that have not moved into `kubeclaw-store` yet: (file relative to `crates/`, exact count).
/// It may only shrink. It must be EMPTY when the store-boundary cycle ends (T2 deletes it and asserts zero sites).
const REMAINING: &[(&str, usize)] = &[
    ("coordinator/src/activity/mod.rs", 2),
    ("coordinator/src/admin/agent_routes.rs", 1),
    ("coordinator/src/admin/api_key_routes.rs", 2),
    ("coordinator/src/admin/approval_routes.rs", 2),
    ("coordinator/src/admin/audit_routes.rs", 1),
    ("coordinator/src/admin/binding_routes.rs", 3),
    ("coordinator/src/admin/catalog_drift.rs", 1),
    ("coordinator/src/admin/conversation_routes.rs", 2),
    ("coordinator/src/admin/mod.rs", 5),
    ("coordinator/src/admin/quota_routes.rs", 1),
    ("coordinator/src/admin/registry_routes.rs", 3),
    ("coordinator/src/admin/sandbox_routes.rs", 1),
    ("coordinator/src/admin/schedule_routes.rs", 1),
    ("coordinator/src/admin/secret_routes.rs", 1),
    ("coordinator/src/admin/service_routes.rs", 3),
    ("coordinator/src/admin/task_routes.rs", 2),
    ("coordinator/src/admin/turn_routes.rs", 3),
    ("coordinator/src/admin/user_routes.rs", 7),
    ("coordinator/src/auth/local.rs", 1),
    ("coordinator/src/auth/signed_webhook.rs", 1),
    ("coordinator/src/bin/kubeclaw-coordinator.rs", 17),
    ("coordinator/src/channel/auth.rs", 1),
    ("coordinator/src/channel/device.rs", 1),
    ("coordinator/src/gateway/mod.rs", 1),
    ("coordinator/src/hook_notice.rs", 1),
    ("coordinator/src/identity_link.rs", 3),
    ("coordinator/src/parked_notice.rs", 1),
    ("coordinator/src/principal_claims.rs", 1),
    ("coordinator/src/quota.rs", 15),
    ("coordinator/src/readiness.rs", 1),
    ("coordinator/src/registration.rs", 1),
    ("coordinator/src/schedule/mod.rs", 3),
    ("coordinator/src/secrets/chat.rs", 1),
    ("coordinator/src/secrets/lifecycle.rs", 5),
    ("coordinator/src/secrets/notice.rs", 1),
    ("coordinator/src/secrets/resolve.rs", 1),
    ("coordinator/src/task/agent.rs", 3),
    ("coordinator/src/task/delivery.rs", 1),
    ("coordinator/src/task/store_result.rs", 1),
    ("coordinator/src/turn/channel_output.rs", 1),
    ("coordinator/src/turn/mod.rs", 3),
    ("coordinator/src/turn/tools.rs", 1),
    ("policy/src/sql.rs", 6),
];

const CALLS: &[&str] = &["query", "query_as", "query_scalar", "raw_sql"];
const VERBS: &[&str] = &["select", "insert", "update", "delete", "with"];
const KEYWORDS: &[&str] = &["from", "into", "set", "where", "values", "returning"];

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Ident(String),
    Punct(String),
    Str(String),
}

/// Lexes Rust source into tokens with their 1-based line: comments dropped, string contents kept (escapes undone
/// loosely, a `\` line continuation removed).
fn lex(src: &str) -> Vec<(Tok, usize)> {
    let c: Vec<char> = src.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    let mut line = 1;
    let is_ident = |ch: char| ch.is_alphanumeric() || ch == '_';
    while i < c.len() {
        let ch = c[i];
        if ch == '\n' {
            line += 1;
            i += 1;
        } else if ch.is_whitespace() {
            i += 1;
        } else if ch == '/' && c.get(i + 1) == Some(&'/') {
            while i < c.len() && c[i] != '\n' {
                i += 1;
            }
        } else if ch == '/' && c.get(i + 1) == Some(&'*') {
            let mut depth = 0;
            while i < c.len() {
                if c[i] == '/' && c.get(i + 1) == Some(&'*') {
                    depth += 1;
                    i += 2;
                } else if c[i] == '*' && c.get(i + 1) == Some(&'/') {
                    depth -= 1;
                    i += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    if c[i] == '\n' {
                        line += 1;
                    }
                    i += 1;
                }
            }
        } else if let Some((prefix, hashes)) = raw_string_start(&c, i) {
            let start_line = line;
            i += prefix + hashes + 1;
            let mut s = String::new();
            while i < c.len() {
                if c[i] == '"' && (0..hashes).all(|k| c.get(i + 1 + k) == Some(&'#')) {
                    i += 1 + hashes;
                    break;
                }
                if c[i] == '\n' {
                    line += 1;
                }
                s.push(c[i]);
                i += 1;
            }
            out.push((Tok::Str(s), start_line));
        } else if ch == '"' || (ch == 'b' && c.get(i + 1) == Some(&'"')) {
            let start_line = line;
            i += if ch == 'b' { 2 } else { 1 };
            let mut s = String::new();
            while i < c.len() && c[i] != '"' {
                if c[i] == '\\' {
                    match c.get(i + 1) {
                        Some('\n') => {
                            // Line continuation: the newline and the next line's leading whitespace vanish.
                            line += 1;
                            i += 2;
                            while i < c.len() && c[i].is_whitespace() {
                                if c[i] == '\n' {
                                    line += 1;
                                }
                                i += 1;
                            }
                            continue;
                        }
                        Some('n') | Some('t') | Some('r') => s.push(' '),
                        Some(&e) => s.push(e),
                        None => {}
                    }
                    i += 2;
                    continue;
                }
                if c[i] == '\n' {
                    line += 1;
                }
                s.push(c[i]);
                i += 1;
            }
            i += 1;
            out.push((Tok::Str(s), start_line));
        } else if ch == '\'' {
            // A char literal ('a', '\n', '"') or a lifetime ('a).
            if c.get(i + 1) == Some(&'\\') {
                i += 3;
                while i < c.len() && c[i] != '\'' {
                    i += 1;
                }
                i += 1;
            } else if c.get(i + 2) == Some(&'\'') {
                i += 3;
            } else {
                i += 1;
                while i < c.len() && is_ident(c[i]) {
                    i += 1;
                }
            }
            out.push((Tok::Punct("'".into()), line));
        } else if is_ident(ch) {
            let s = i;
            if ch == 'r' && c.get(i + 1) == Some(&'#') {
                i += 2; // raw identifier r#name
            }
            while i < c.len() && is_ident(c[i]) {
                i += 1;
            }
            let word: String = c[s..i].iter().collect();
            out.push((Tok::Ident(word.trim_start_matches("r#").to_string()), line));
        } else if ch == ':' && c.get(i + 1) == Some(&':') {
            out.push((Tok::Punct("::".into()), line));
            i += 2;
        } else {
            out.push((Tok::Punct(ch.to_string()), line));
            i += 1;
        }
    }
    out
}

/// At `i`, a raw string `r"`, `r#"`, `br"`, `br#"`..: (prefix length, number of `#`).
fn raw_string_start(c: &[char], i: usize) -> Option<(usize, usize)> {
    if i > 0 && (c[i - 1].is_alphanumeric() || c[i - 1] == '_') {
        return None;
    }
    let prefix = match (c.get(i), c.get(i + 1)) {
        (Some('r'), _) => 1,
        (Some('b'), Some('r')) => 2,
        _ => return None,
    };
    let mut j = i + prefix;
    while c.get(j) == Some(&'#') {
        j += 1;
    }
    (c.get(j) == Some(&'"')).then_some((prefix, j - i - prefix))
}

/// A literal whose whitespace-normalised content starts with a SQL verb and contains a structural keyword as a word
/// (case-insensitive). DELETE and INSERT need their own keyword next (`DELETE FROM`, `INSERT INTO`), so prose such as
/// "Delete your message from this chat" is not SQL.
fn is_sql_literal(s: &str) -> bool {
    let norm = s
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    let words: Vec<&str> = norm
        .split(|ch: char| !(ch.is_alphanumeric() || ch == '_'))
        .filter(|w| !w.is_empty())
        .collect();
    let Some(verb) = VERBS.iter().find(|v| {
        norm.strip_prefix(*v)
            .is_some_and(|rest| rest.starts_with(' '))
    }) else {
        return false;
    };
    match *verb {
        "delete" => words.get(1) == Some(&"from"),
        "insert" => words.get(1) == Some(&"into"),
        _ => words.iter().any(|w| KEYWORDS.contains(w)),
    }
}

/// The names a file imports from sqlx (`use sqlx::query;`, `use sqlx::{query, query_as};`, `use sqlx::*` = all).
fn sqlx_imports(toks: &[(Tok, usize)]) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    let mut i = 0;
    while i < toks.len() {
        if toks[i].0 == Tok::Ident("use".into()) {
            let mut j = i + 1;
            if toks.get(j).map(|t| &t.0) == Some(&Tok::Punct("::".into())) {
                j += 1;
            }
            let from_sqlx = toks.get(j).map(|t| &t.0) == Some(&Tok::Ident("sqlx".into()));
            while j < toks.len() && toks[j].0 != Tok::Punct(";".into()) {
                if from_sqlx {
                    match &toks[j].0 {
                        Tok::Ident(n) => {
                            names.insert(n.clone());
                        }
                        Tok::Punct(p) if p == "*" => {
                            names.extend(CALLS.iter().map(|s| s.to_string()));
                            names.insert("QueryBuilder".into());
                        }
                        _ => {}
                    }
                }
                j += 1;
            }
            i = j;
        }
        i += 1;
    }
    names
}

/// Every SQL site in the production code of `src` as (line, kind).
fn sql_sites(src: &str) -> Vec<(usize, String)> {
    let toks = lex(non_test_code(src));
    let imports = sqlx_imports(&toks);
    let tok = |k: usize| toks.get(k).map(|t| &t.0);
    let punct = |k: usize, p: &str| tok(k) == Some(&Tok::Punct(p.into()));
    let mut sites = Vec::new();
    let mut consumed = BTreeSet::new();
    let mut in_use = false;
    for k in 0..toks.len() {
        match &toks[k].0 {
            Tok::Ident(w) if w == "use" => in_use = true,
            Tok::Punct(p) if p == ";" => in_use = false,
            _ => {}
        }
        if in_use {
            continue;
        }
        let Tok::Ident(name) = &toks[k].0 else {
            continue;
        };
        let via_path =
            k >= 2 && punct(k - 1, "::") && tok(k - 2) == Some(&Tok::Ident("sqlx".into()));
        let bare = imports.contains(name)
            && !(k >= 1 && (punct(k - 1, "::") || punct(k - 1, ".")))
            && tok(k.wrapping_sub(1)) != Some(&Tok::Ident("fn".into()));
        if !(via_path || bare) {
            continue;
        }
        let line = toks[if via_path { k - 2 } else { k }].1;
        let prefix = if via_path { "sqlx::" } else { "" };
        let mut j = k + 1;
        let kind = if name == "QueryBuilder" {
            if !punct(j, "::") && !punct(j, "<") {
                continue;
            }
            format!("{prefix}QueryBuilder")
        } else if CALLS.contains(&name.as_str()) {
            if punct(j, "!") {
                j += 1;
                format!("{prefix}{name}!")
            } else {
                if punct(j, "::") && punct(j + 1, "<") {
                    // Turbofish: skip to the matching `>`.
                    let mut depth = 0;
                    j += 1;
                    while j < toks.len() {
                        if punct(j, "<") {
                            depth += 1;
                        } else if punct(j, ">") {
                            depth -= 1;
                            if depth == 0 {
                                j += 1;
                                break;
                            }
                        }
                        j += 1;
                    }
                }
                if !punct(j, "(") {
                    continue;
                }
                format!("{prefix}{name}")
            }
        } else {
            continue;
        };
        if punct(j, "::") {
            j += 2; // QueryBuilder::new
        }
        if punct(j, "(") && matches!(tok(j + 1), Some(Tok::Str(_))) {
            consumed.insert(j + 1);
        }
        sites.push((line, kind));
    }
    for (k, (t, line)) in toks.iter().enumerate() {
        if let Tok::Str(s) = t {
            if !consumed.contains(&k) && is_sql_literal(s) {
                sites.push((*line, "SQL string literal".into()));
            }
        }
    }
    sites.sort();
    sites
}

/// Every production SQL site in coordinator and policy: `file:line: kind`, file relative to `crates/`.
fn all_sites() -> BTreeMap<String, Vec<String>> {
    let crates = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut out = BTreeMap::new();
    for krate in ["coordinator", "policy"] {
        for (rel, src) in production_sources(&crates.join(krate).join("src")) {
            let file = format!("{krate}/src/{rel}");
            let found: Vec<String> = sql_sites(&src)
                .into_iter()
                .map(|(line, kind)| format!("{file}:{line}: {kind}"))
                .collect();
            if !found.is_empty() {
                out.insert(file, found);
            }
        }
    }
    out
}

/// Offences of `sites` against the counted allow-list `remaining`.
fn offences(sites: &BTreeMap<String, Vec<String>>, remaining: &[(&str, usize)]) -> Vec<String> {
    let mut out = Vec::new();
    for (file, found) in sites {
        match remaining.iter().find(|(f, _)| f == file) {
            None => out.push(format!(
                "{file}: {} new SQL site(s): {found:#?}",
                found.len()
            )),
            Some((_, n)) if found.len() > *n => out.push(format!(
                "{file}: {} SQL sites, only {n} allowed (new SQL): {found:#?}",
                found.len()
            )),
            _ => {}
        }
    }
    for (file, n) in remaining {
        let have = sites.get(*file).map_or(0, Vec::len);
        if have < *n {
            out.push(format!(
                "{file}: {have} SQL sites, but REMAINING lists {n}: shrink the list to {have}"
            ));
        }
    }
    out
}

/// Spec S5: no SQL in the production code of coordinator and policy beyond the shrinking REMAINING list.
#[test]
fn production_sql_lives_in_the_store() {
    let found = offences(&all_sites(), REMAINING);
    assert!(
        found.is_empty(),
        "Production SQL lives in kubeclaw-store (see the crate docs in crates/store/src/lib.rs): move these \
         statements into a store function and call it.\n{found:#?}"
    );
}

#[cfg(test)]
mod meta {
    use super::*;

    fn kinds(src: &str) -> Vec<String> {
        sql_sites(src).into_iter().map(|(_, k)| k).collect()
    }

    #[test]
    fn detects_each_form() {
        assert_eq!(
            kinds("fn f() { sqlx::query(\"SELECT 1\"); }"),
            ["sqlx::query"]
        );
        assert_eq!(
            kinds("fn f() { sqlx::query_as::<_, (i64,)>(\"SELECT now()\").fetch_one(p); }"),
            ["sqlx::query_as"]
        );
        assert_eq!(
            kinds("use sqlx::{query, Row};\nfn f() { let r = query(\"SELECT 1\").fetch_one(p); }"),
            ["query"]
        );
        assert_eq!(
            kinds("fn f() { sqlx::query!(\"SELECT x FROM t\"); }"),
            ["sqlx::query!"]
        );
        assert_eq!(
            kinds("fn f() { sqlx::query_scalar!(\"x\"); }"),
            ["sqlx::query_scalar!"]
        );
        assert_eq!(kinds("fn f() { sqlx::raw_sql(s); }"), ["sqlx::raw_sql"]);
        assert_eq!(
            kinds("fn f() { let b = sqlx::QueryBuilder::<Postgres>::new(s); }"),
            ["sqlx::QueryBuilder"]
        );
        // Broken across lines and spaced out.
        assert_eq!(
            kinds("fn f() { sqlx\n  ::\n  query_scalar\n  (s); }"),
            ["sqlx::query_scalar"]
        );
        // A raw multi-line literal, and a `\`-continued one.
        let raw = "fn f() { let s = r#\"\n  UPDATE t\n  SET x = 1\"#; }";
        assert_eq!(sql_sites(raw), [(1, "SQL string literal".to_string())]);
        let cont = "fn f() {\n let s = \"INSERT \\\n   INTO t (a) \\\n   VALUES (1)\"; }";
        assert_eq!(sql_sites(cont), [(2, "SQL string literal".to_string())]);
        // A lower-case WITH query on its own, and the line of the call.
        assert_eq!(
            sql_sites("fn f() {\n\n sqlx::query(x);\n let q = \"with a as (select 1) select * from a\"; }"),
            [(3, "sqlx::query".to_string()), (4, "SQL string literal".to_string())]
        );
    }

    #[test]
    fn ignores_non_sql() {
        assert!(kinds("fn f() { log(\"DELETE rules are applied in order\"); }").is_empty());
        assert!(kinds("fn f() { bail!(\"Update failed\"); }").is_empty());
        assert!(
            kinds("const D: &str = \" Delete your message from this chat; rotate the key.\";")
                .is_empty()
        );
        assert_eq!(
            kinds("const D: &str = \"delete from t where id = $1\";"),
            ["SQL string literal"]
        );
        assert!(kinds("fn f() { x }\n#[cfg(test)]\nmod tests { fn t() { sqlx::query(\"SELECT * FROM x\"); } }")
            .is_empty());
        assert!(
            kinds("// SELECT * FROM x\nfn f() {} /* sqlx::query(\"DELETE FROM t\") */").is_empty()
        );
        // Not imported from sqlx: a local `query` function, a method, a definition, the import itself.
        assert!(kinds("fn query(a: u8) {}\nfn f() { query(1); x.query(2); }").is_empty());
        assert!(kinds("use sqlx::query;\nfn query_all() {}").is_empty());
        // Lifetimes and char literals do not derail the lexer.
        assert!(
            kinds("fn f<'a>(x: &'a str) -> char { '\"' }\nfn g() { let s = \"SELECT\"; }")
                .is_empty()
        );
    }

    #[test]
    fn counted_allow_list() {
        let sites: BTreeMap<String, Vec<String>> = [(
            "a.rs".to_string(),
            vec!["a.rs:1: x".to_string(), "a.rs:2: x".to_string()],
        )]
        .into();
        assert!(offences(&sites, &[("a.rs", 2)]).is_empty());
        assert_eq!(
            offences(&sites, &[("a.rs", 1)]).len(),
            1,
            "more than listed"
        );
        let shrink = offences(&sites, &[("a.rs", 3)]);
        assert!(shrink[0].contains("shrink the list"), "{shrink:?}");
        assert_eq!(offences(&sites, &[]).len(), 1, "unlisted file");
        assert_eq!(
            offences(&BTreeMap::new(), &[("b.rs", 1)]).len(),
            1,
            "listed file now clean"
        );
    }
}
