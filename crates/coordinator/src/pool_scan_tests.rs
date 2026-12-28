//! Guard for the pool rule (`kubeclaw_store::pool::options`): the connection check that rolls back a transaction a cancelled
//! `begin()` left open only runs for pools built through the store's constructor, and only on `acquire`-style checkouts. Production
//! code under `crates/*/src` (inline test modules cut, comments never count) therefore must not
//! - construct `PgPoolOptions` / `PoolOptions` (`::new`, `::default`) or call `PgPool::connect*` / `Pool::connect*`, outside the
//!   constructor's own file and the test-support crate (test infrastructure); or
//! - call `try_acquire`, `try_begin` or `try_begin_with` on a pool: sqlx's `try_*` checkouts skip the `before_acquire` hook.
//!
//! This is a heuristic, not a complete guard: it catches the common forms written on one line, and misses a receiver split across
//! lines, an alias and some turbofish forms.
//!
//! `try_acquire` is also a semaphore method, so it is flagged only when a token containing `pool` sits before it in the same
//! statement.

use crate::source_scan::{lex, non_test_code, production_sources, Tok};

/// Files that may build a pool themselves: the constructor, and the test database helper.
const POOL_BUILDERS: &[&str] = &["store/src/pool.rs", "test-support/src/lib.rs"];

fn ident(toks: &[(Tok, usize)], i: usize) -> Option<&str> {
    match toks.get(i) {
        Some((Tok::Ident(s), _)) => Some(s),
        _ => None,
    }
}

fn punct(toks: &[(Tok, usize)], i: usize, p: &str) -> bool {
    matches!(toks.get(i), Some((Tok::Punct(s), _)) if s == p)
}

/// (line, what) of every offence in `src`, `construct` being whether pool construction is checked too.
fn offences(src: &str, construct: bool) -> Vec<(usize, String)> {
    let toks = lex(&non_test_code(src));
    let mut out = Vec::new();
    for i in 0..toks.len() {
        let line = toks[i].1;
        let Some(name) = ident(&toks, i) else {
            continue;
        };
        if construct && punct(&toks, i + 1, "::") {
            let next = ident(&toks, i + 2).unwrap_or("");
            let opts = matches!(name, "PgPoolOptions" | "PoolOptions")
                && (matches!(next, "new" | "default") || punct(&toks, i + 2, "<"));
            let connect = matches!(name, "PgPool" | "Pool") && next.starts_with("connect");
            if opts || connect {
                out.push((line, format!("{name}::{next}")));
            }
        }
        if matches!(name, "try_begin" | "try_begin_with") {
            out.push((line, name.to_string()));
        }
        if name == "try_acquire" && i > 0 && punct(&toks, i - 1, ".") {
            let mut j = i;
            while j > 0 && toks[j - 1].1 == line && !punct(&toks, j - 1, ";") {
                j -= 1;
                if ident(&toks, j).is_some_and(|s| s.to_lowercase().contains("pool")) {
                    out.push((line, "try_acquire on a pool".to_string()));
                    break;
                }
            }
        }
    }
    out
}

#[test]
fn pools_are_built_through_the_store_constructor_and_checked_out_with_the_hook() {
    let crates = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut found = Vec::new();
    let mut dirs: Vec<_> = std::fs::read_dir(&crates)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.join("src").is_dir())
        .collect();
    dirs.sort();
    for dir in dirs {
        let krate = dir.file_name().unwrap().to_string_lossy().to_string();
        for (rel, src) in production_sources(&dir.join("src")) {
            let file = format!("{krate}/src/{rel}");
            let construct = !POOL_BUILDERS.contains(&file.as_str());
            found.extend(
                offences(&src, construct)
                    .into_iter()
                    .map(|(l, w)| format!("{file}:{l}: {w}")),
            );
        }
    }
    assert!(
        found.is_empty(),
        "build every pool with `kubeclaw_store::pool::options()` and check connections out with `acquire` / `begin`, never `try_*`:\n{found:#?}"
    );
}

#[cfg(test)]
mod meta {
    use super::*;

    fn found(src: &str) -> Vec<String> {
        offences(src, true).into_iter().map(|(_, w)| w).collect()
    }

    #[test]
    fn detects_each_form() {
        assert_eq!(
            found("fn f() { let o = PgPoolOptions::new(); }"),
            ["PgPoolOptions::new"]
        );
        assert_eq!(
            found("fn f() { sqlx::postgres::PgPoolOptions::default(); }"),
            ["PgPoolOptions::default"]
        );
        assert_eq!(
            found("fn f() { PgPool::connect_lazy(u); }"),
            ["PgPool::connect_lazy"]
        );
        assert_eq!(found("fn f() { pool.try_begin(); }"), ["try_begin"]);
        assert_eq!(
            found("fn f() { self.pool.try_acquire(); }"),
            ["try_acquire on a pool"]
        );
    }

    #[test]
    fn ignores_semaphores_comments_and_test_modules() {
        assert!(found("fn f() { permits.try_acquire(); sem.try_acquire_owned(); }").is_empty());
        assert!(found("// PgPoolOptions::new()\nfn f() {}").is_empty());
        assert!(found("#[cfg(test)]\nmod tests { fn f() { PgPoolOptions::new(); } }").is_empty());
        assert!(found("fn f() { kubeclaw_store::pool::options(); }").is_empty());
    }
}
