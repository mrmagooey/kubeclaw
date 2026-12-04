//! Postgres pool gauges (spec V2, V13). Read from the pool handle at render time; no query is made. The handle is a process-global
//! `OnceLock` set by the binary at startup: a second [`set_pool`] is ignored and nothing at all (not even HELP/TYPE) renders
//! while it is unset.

use kubeclaw_metrics::Gauge;
use sqlx::PgPool;
use std::sync::OnceLock;

static POOL: OnceLock<PgPool> = OnceLock::new();

/// Registers the main pool for the gauges. Only the first call has an effect.
pub fn set_pool(pool: &PgPool) {
    let _ = POOL.set(pool.clone());
}

/// Appends the four pool gauges, or nothing when no pool was set.
pub fn render(out: &mut String) {
    if let Some(pool) = POOL.get() {
        render_for(pool, out);
    }
}

/// The four gauges for `pool` (the global wrapper's body, separately testable).
pub fn render_for(pool: &PgPool, out: &mut String) {
    let size = pool.size();
    let idle = u32::try_from(pool.num_idle()).unwrap_or(u32::MAX).min(size);
    let max = Gauge::new(
        "kubeclaw_db_pool_max_connections",
        "Configured maximum size of the main Postgres connection pool.",
    );
    let open = Gauge::new(
        "kubeclaw_db_pool_connections",
        "Connections currently open in the main Postgres pool (idle plus in use).",
    );
    let idle_g = Gauge::new(
        "kubeclaw_db_pool_idle_connections",
        "Open connections in the main Postgres pool that are idle.",
    );
    let in_use = Gauge::new(
        "kubeclaw_db_pool_in_use_connections",
        "Open connections in the main Postgres pool that are checked out (size minus idle).",
    );
    max.set(f64::from(pool.options().get_max_connections()));
    open.set(f64::from(size));
    idle_g.set(f64::from(idle));
    in_use.set(f64::from(size - idle));
    for g in [&max, &open, &idle_g, &in_use] {
        g.render(out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::postgres::PgPoolOptions;

    #[tokio::test]
    async fn four_families_render_for_a_pool_without_a_server() {
        let pool = PgPoolOptions::new()
            .max_connections(7)
            .connect_lazy("postgres://u:p@127.0.0.1:1/db")
            .unwrap();
        let mut out = String::new();
        render_for(&pool, &mut out);
        for name in [
            "kubeclaw_db_pool_max_connections",
            "kubeclaw_db_pool_connections",
            "kubeclaw_db_pool_idle_connections",
            "kubeclaw_db_pool_in_use_connections",
        ] {
            assert!(out.contains(&format!("# HELP {name} ")), "{name}: {out}");
            assert!(
                out.contains(&format!("# TYPE {name} gauge\n")),
                "{name}: {out}"
            );
        }
        assert!(
            out.contains("kubeclaw_db_pool_max_connections 7\n"),
            "{out}"
        );
        assert!(out.contains("kubeclaw_db_pool_connections 0\n"), "{out}");
        assert!(
            out.contains("kubeclaw_db_pool_in_use_connections 0\n"),
            "{out}"
        );
    }

    #[test]
    fn nothing_renders_while_unset_in_this_process_unless_set() {
        // The global is shared by the whole test binary; this test only checks that render never panics and, when unset, is empty.
        let mut out = String::new();
        render(&mut out);
        if POOL.get().is_none() {
            assert!(out.is_empty());
        }
    }
}
