//! The `kubeclaw_restore` DDL of migration 0094 and of `restore.sh` must be the same statement
//! (docs/specs/2026-12-01-v2-data-governance.md 5 and 14): the script creates the table for a dump older than 0094, and a later
//! migration run must find the identical table. The text between `-- BEGIN kubeclaw_restore` and `-- END kubeclaw_restore` is compared
//! after whitespace normalisation.

fn between_markers(text: &str, what: &str) -> String {
    let begin = "-- BEGIN kubeclaw_restore";
    let end = "-- END kubeclaw_restore";
    assert_eq!(
        text.matches(begin).count(),
        1,
        "{what}: exactly one BEGIN marker"
    );
    assert_eq!(
        text.matches(end).count(),
        1,
        "{what}: exactly one END marker"
    );
    let from = text.find(begin).unwrap() + begin.len();
    let to = text.find(end).unwrap();
    assert!(from < to, "{what}: BEGIN before END");
    text[from..to]
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn read(rel: &str) -> String {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(rel);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

#[test]
fn restore_sh_creates_the_same_table_as_migration_0094() {
    let migration = between_markers(
        &read("migrations/0094_data_governance.sql"),
        "migration 0094",
    );
    let script = between_markers(
        &read("../../deploy/components/postgres-backup/restore.sh"),
        "restore.sh",
    );
    assert!(
        migration.starts_with("CREATE TABLE IF NOT EXISTS kubeclaw_restore ("),
        "{migration}"
    );
    assert_eq!(
        migration, script,
        "restore.sh and migration 0094 must create kubeclaw_restore identically"
    );
}

#[test]
fn restore_sh_writes_the_marker_after_pg_restore_and_before_commit_with_a_quoted_variable() {
    let s = read("../../deploy/components/postgres-backup/restore.sh");
    let restore = s
        .find("pg_restore --no-owner -f -")
        .expect("pg_restore call");
    let marker = s.find("-- BEGIN kubeclaw_restore").expect("marker DDL");
    let insert = s
        .find(
            "INSERT INTO kubeclaw_restore (restored_at, dump) VALUES (clock_timestamp(), :'dump')",
        )
        .expect("marker insert, psql-quoted variable");
    let check = s
        .find("IF to_regclass('public._sqlx_migrations') IS NULL")
        .expect("in-transaction check");
    let commit = s.find("'COMMIT;'").expect("COMMIT");
    assert!(
        restore < marker && marker < insert && insert < check && check < commit,
        "order: pg_restore, DDL, insert, check, COMMIT"
    );
    assert!(
        s.contains("-v dump=\"$file\""),
        "the file name reaches SQL only as a psql variable"
    );
}
