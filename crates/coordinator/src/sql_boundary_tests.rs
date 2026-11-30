//! Guard for the store boundary (spec `docs/specs/2026-11-30-v2-store-boundary.md` S5): production code in
//! `crates/coordinator/src` and `crates/policy/src` must not run SQL. The rule lives in the `kubeclaw-store` crate docs
//! (`crates/store/src/lib.rs`: "Production SQL lives in kubeclaw-store").
//!
//! The scanner lexes each production file (test modules cut with the shared rule in `crate::source_scan`), so comments
//! never count and whitespace or line breaks cannot hide a call. It finds:
//! - calls of `sqlx::query`, `query_as`, `query_scalar`, their `_with` forms, their `!` macros, `raw_sql`, and
//!   `QueryBuilder::..`, also bare ones when the file imports them with `use sqlx::{..}`;
//! - string literals (normal, `\`-continued, multi-line, raw) that start with SELECT/INSERT/UPDATE/DELETE/WITH and
//!   contain FROM/INTO/SET/WHERE/VALUES/RETURNING as a word. A literal that is the first argument of a found call is
//!   part of that call's site, not a site of its own;
//! - an `as` alias in a `use sqlx..` path (`use sqlx::query as q;`), which would hide a call from the name match.
//!
//! Two further guards live here: the text after the shared test-module cut holds nothing but test items
//! (`after_the_cut_there_are_only_test_items`), and the store's `fixture` module is referenced only by the coordinator
//! binary (`store_fixture_is_only_used_by_the_coordinator_binary`).
//!
//! Deliberate remaining gaps: a literal that starts with SET/LOCK/TRUNCATE/CREATE or `--` and is passed to a non-sqlx
//! helper is not detected (widening the verb list would hit ordinary prose). A call through `sqlx` itself is always seen.
//!
//! There are no exceptions: the counted allow-list the migration started from is gone, and any site fails the guard.

use crate::source_scan::{non_test_code, production_sources};
use std::collections::{BTreeMap, BTreeSet};

const CALLS: &[&str] = &[
    "query",
    "query_as",
    "query_scalar",
    "query_with",
    "query_as_with",
    "query_scalar_with",
    "raw_sql",
];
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

/// The names a file imports from sqlx (`use sqlx::query;`, `use sqlx::{query, query_as};`, `use sqlx::*` = all), and the
/// lines of `as` aliases in such paths (an alias would hide a call from the name match, so each one is an offence).
fn sqlx_imports(toks: &[(Tok, usize)]) -> (BTreeSet<String>, Vec<usize>) {
    let mut names = BTreeSet::new();
    let mut aliases = Vec::new();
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
                            if n == "as" {
                                aliases.push(toks[j].1);
                            }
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
    (names, aliases)
}

/// Every SQL site in the production code of `src` as (line, kind).
fn sql_sites(src: &str) -> Vec<(usize, String)> {
    let toks = lex(non_test_code(src));
    let (imports, aliases) = sqlx_imports(&toks);
    let tok = |k: usize| toks.get(k).map(|t| &t.0);
    let punct = |k: usize, p: &str| tok(k) == Some(&Tok::Punct(p.into()));
    let mut sites = Vec::new();
    let mut consumed = BTreeSet::new();
    sites.extend(
        aliases
            .into_iter()
            .map(|l| (l, "sqlx import alias".to_string())),
    );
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

/// Offences of `sites`: every SQL site is one (zero exceptions, spec S5), one line per file.
fn offences(sites: &BTreeMap<String, Vec<String>>) -> Vec<String> {
    sites
        .iter()
        .map(|(file, found)| format!("{file}: {} SQL site(s): {found:#?}", found.len()))
        .collect()
}

/// Spec S5: no SQL in the production code of coordinator and policy, with zero exceptions.
#[test]
fn production_sql_lives_in_the_store() {
    let found = offences(&all_sites());
    assert!(
        found.is_empty(),
        "Production SQL lives in kubeclaw-store (the rule \"Production SQL lives in kubeclaw-store\" in the crate docs, \
         crates/store/src/lib.rs): move these statements into a store function of the module for their table and call \
         it.\n{found:#?}"
    );
}

/// Whether the attribute starting at token `k` (a `#`) is `#[cfg(test)]`; returns (is_cfg_test, index after its `]`).
fn attribute_at(toks: &[(Tok, usize)], k: usize) -> (bool, usize) {
    let p = |i: usize, s: &str| toks.get(i).map(|t| &t.0) == Some(&Tok::Punct(s.into()));
    let start = k + 1;
    // Not an outer attribute (`#!` or a stray `#`): count it as a non-test item and keep scanning after it, so a
    // malformed or inner attribute can never swallow the rest of the tail.
    if !p(start, "[") {
        return (false, k + 1);
    }
    let mut j = start;
    let mut depth = 0;
    while j < toks.len() {
        if p(j, "[") {
            depth += 1;
        } else if p(j, "]") {
            depth -= 1;
            if depth == 0 {
                break;
            }
        }
        j += 1;
    }
    if j >= toks.len() {
        // Unclosed `[`: treat as a non-test item rather than consuming the tail.
        return (false, k + 1);
    }
    let body: Vec<&Tok> = toks[start..j]
        .iter()
        .map(|t| &t.0)
        .collect();
    let is_test = body
        == [
            &Tok::Punct("[".into()),
            &Tok::Ident("cfg".into()),
            &Tok::Punct("(".into()),
            &Tok::Ident("test".into()),
            &Tok::Punct(")".into()),
        ];
    (is_test, j + 1)
}

/// The lines of top-level items in `tail` (the text after the test-module cut) that are not `#[cfg(test)]`-attributed.
/// Comments, strings and chars are skipped by `lex`; an item ends at a `;` or at the `}` closing its first `{`, with
/// parentheses and brackets balanced.
fn non_test_items_after_cut(tail: &str) -> Vec<usize> {
    let toks = lex(tail);
    let mut bad = Vec::new();
    let mut k = 0;
    while k < toks.len() {
        let first_line = toks[k].1;
        let mut is_test = false;
        while k < toks.len() && toks[k].0 == Tok::Punct("#".into()) {
            let (t, next) = attribute_at(&toks, k);
            is_test |= t;
            k = next;
        }
        let (mut brace, mut other) = (0i32, 0i32);
        while k < toks.len() {
            match &toks[k].0 {
                Tok::Punct(p) if p == "{" => brace += 1,
                Tok::Punct(p) if p == "(" || p == "[" => other += 1,
                Tok::Punct(p) if p == ")" || p == "]" => other -= 1,
                Tok::Punct(p) if p == "}" => {
                    brace -= 1;
                    if brace == 0 && other == 0 {
                        k += 1;
                        break;
                    }
                }
                Tok::Punct(p) if p == ";" && brace == 0 && other == 0 => {
                    k += 1;
                    break;
                }
                _ => {}
            }
            k += 1;
        }
        if !is_test {
            bad.push(first_line);
        }
    }
    bad
}

/// The shared cut (`non_test_code`) drops everything after the first `#[cfg(test)] mod`. That is only sound when nothing
/// but test items follows, so production code placed after the test module would escape every scanner.
#[test]
fn after_the_cut_there_are_only_test_items() {
    let crates = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut found = Vec::new();
    for krate in ["coordinator", "policy"] {
        for (rel, src) in production_sources(&crates.join(krate).join("src")) {
            let cut = non_test_code(&src).len();
            let line0 = src[..cut].matches('\n').count();
            for l in non_test_items_after_cut(&src[cut..]) {
                found.push(format!("{krate}/src/{rel}:{}", line0 + l));
            }
        }
    }
    assert!(
        found.is_empty(),
        "non-test items after the first `#[cfg(test)] mod` (the source scanners cut the file there, so they never see \
         these): move them above the test module.\n{found:#?}"
    );
}

/// The files (relative to `crates/`) allowed to reference the store's `fixture` module.
const FIXTURE_USERS: &[&str] = &["coordinator/src/bin/kubeclaw-coordinator.rs"];

/// The lines where the production part of `src` references the store's `fixture` module: `fixture::`,
/// `kubeclaw_store::fixture`, or `fixture` inside a `use kubeclaw_store..` statement.
fn fixture_references(src: &str) -> Vec<usize> {
    let toks = lex(non_test_code(src));
    let tok = |k: usize| toks.get(k).map(|t| &t.0);
    let mut lines = Vec::new();
    let mut from_store = false;
    for (k, (t, line)) in toks.iter().enumerate() {
        match t {
            Tok::Ident(w) if w == "use" => {
                let store = Tok::Ident("kubeclaw_store".into());
                let sep = Tok::Punct("::".into());
                from_store = tok(k + 1) == Some(&store)
                    || (tok(k + 1) == Some(&sep) && tok(k + 2) == Some(&store));
            }
            Tok::Punct(p) if p == ";" => from_store = false,
            Tok::Ident(w) if w == "fixture" => {
                let after = tok(k + 1) == Some(&Tok::Punct("::".into()));
                let before = k >= 2
                    && tok(k - 1) == Some(&Tok::Punct("::".into()))
                    && tok(k - 2) == Some(&Tok::Ident("kubeclaw_store".into()));
                if after || before || from_store {
                    lines.push(*line);
                }
            }
            _ => {}
        }
    }
    lines
}

/// `kubeclaw_store::fixture` is test and e2e seeding support: among the production sources of coordinator and policy only
/// the coordinator binary (the `seed-e2e-fixture` subcommand) may use it.
#[test]
fn store_fixture_is_only_used_by_the_coordinator_binary() {
    let crates = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut found = Vec::new();
    for krate in ["coordinator", "policy"] {
        for (rel, src) in production_sources(&crates.join(krate).join("src")) {
            let file = format!("{krate}/src/{rel}");
            if FIXTURE_USERS.contains(&file.as_str()) {
                continue;
            }
            found.extend(
                fixture_references(&src)
                    .into_iter()
                    .map(|l| format!("{file}:{l}")),
            );
        }
    }
    assert!(
        found.is_empty(),
        "kubeclaw_store::fixture is only for the coordinator's seed-e2e-fixture subcommand ({FIXTURE_USERS:?}):\n{found:#?}"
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
    fn detects_aliases_and_with_forms() {
        assert_eq!(
            kinds("use sqlx::query as q;\nfn f() { q(\"x\"); }"),
            ["sqlx import alias"]
        );
        assert_eq!(
            kinds("use sqlx::{query_as as qa, Row};"),
            ["sqlx import alias"]
        );
        assert!(kinds("use std::io::Result as R;").is_empty());
        assert_eq!(
            kinds("fn f() { sqlx::query_with(s, a); }"),
            ["sqlx::query_with"]
        );
        assert_eq!(
            kinds("use sqlx::{query_as_with};\nfn f() { query_as_with::<_, R, _>(s, a); }"),
            ["query_as_with"]
        );
        assert_eq!(
            kinds("fn f() { sqlx::query_scalar_with(s, a); }"),
            ["sqlx::query_scalar_with"]
        );
    }

    #[test]
    fn after_cut_items_are_classified() {
        assert!(non_test_items_after_cut("").is_empty());
        let ok = "#[cfg(test)]\nmod tests { fn a() { let s = \"}\"; /* } */ } }\n// c\n#[cfg(test)]\nuse x::y;\n#[cfg(test)]\n#[allow(x)]\nfn g(a: [u8; 4]) { }\n";
        assert!(non_test_items_after_cut(ok).is_empty());
        let bad = "#[cfg(test)]\nmod tests { }\n\nfn prod() {}\n";
        assert_eq!(non_test_items_after_cut(bad), [4]);
        assert_eq!(non_test_items_after_cut("mod tests { }"), [1]);
        // An inner or unclosed attribute never swallows the production code after it.
        assert!(!non_test_items_after_cut("#![allow(x)]\nfn prod() {}\n").is_empty());
        assert!(!non_test_items_after_cut("# fn prod() {}\n").is_empty());
    }

    #[test]
    fn fixture_references_are_found() {
        assert_eq!(
            fixture_references("fn f() { kubeclaw_store::fixture::x(); }"),
            [1]
        );
        assert_eq!(
            fixture_references("use kubeclaw_store::{fixture, db};"),
            [1]
        );
        assert_eq!(fixture_references("use kubeclaw_store::fixture as f;"), [1]);
        assert_eq!(
            fixture_references("use kubeclaw_store::db;\nfn f() { fixture::x(); }"),
            [2]
        );
        assert!(fixture_references("fn f() { let fixture = 1; g(&fixture); }").is_empty());
        assert!(fixture_references(
            "// fixture::x\n#[cfg(test)]\nmod t { fn f() { fixture::x(); } }"
        )
        .is_empty());
    }

    #[test]
    fn every_site_is_an_offence() {
        let sites: BTreeMap<String, Vec<String>> = [(
            "a.rs".to_string(),
            vec!["a.rs:1: x".to_string(), "a.rs:2: x".to_string()],
        )]
        .into();
        let found = offences(&sites);
        assert_eq!(found.len(), 1, "one line per file: {found:?}");
        assert!(found[0].starts_with("a.rs: 2 SQL site(s)"), "{found:?}");
        assert!(
            offences(&BTreeMap::new()).is_empty(),
            "no sites, no offence"
        );
    }
}
