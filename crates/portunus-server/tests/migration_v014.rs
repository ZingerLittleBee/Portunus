//! 016-deployment-roster-foundations T018 — V014 migration: add
//! `rules.current_attempt_id`, narrow the `state_kind` CHECK to
//! ('pending','active','failed'), purge legacy 'removed' rows.
//!
//! The rebuild has two hazards the migration must survive with
//! `foreign_keys = ON` (the production migration connection's setting,
//! `store::configure_connection`):
//!   1. DROP TABLE rules performs an implicit DELETE that CASCADEs into
//!      `rule_targets` — children of surviving rules must be restored.
//!   2. Dropping the table deletes its `sqlite_sequence` row — the
//!      AUTOINCREMENT high-water mark must be preserved so RuleIds are
//!      never reissued (stale-status fencing depends on it).
//!
//! Same harness pattern as `migration_v011.rs`: apply prior migrations
//! directly so pre-migration data can be injected, then apply V014
//! inside a transaction (refinery runs each migration in one).

use rusqlite::Connection;

const MIGRATIONS_THROUGH_V013: &[(&str, &str)] = &[
    (
        "V001",
        include_str!("../src/store/migrations/V001__initial_schema.sql"),
    ),
    (
        "V002",
        include_str!("../src/store/migrations/V002__add_sni_pattern.sql"),
    ),
    (
        "V003",
        include_str!("../src/store/migrations/V003__add_rule_target_proxy_protocol.sql"),
    ),
    (
        "V004",
        include_str!("../src/store/migrations/V004__add_rule_runtime_columns.sql"),
    ),
    (
        "V005",
        include_str!("../src/store/migrations/V005__add_rate_limit_columns.sql"),
    ),
    (
        "V006",
        include_str!("../src/store/migrations/V006__add_local_password_auth.sql"),
    ),
    (
        "V007",
        include_str!("../src/store/migrations/V007__add_client_address.sql"),
    ),
    (
        "V008",
        include_str!("../src/store/migrations/V008__add_traffic_quotas.sql"),
    ),
    (
        "V009",
        include_str!("../src/store/migrations/V009__add_client_enrollments.sql"),
    ),
    (
        "V010",
        include_str!("../src/store/migrations/V010__add_server_settings.sql"),
    ),
    (
        "V011",
        include_str!("../src/store/migrations/V011__client_id.sql"),
    ),
    (
        "V012",
        include_str!("../src/store/migrations/V012__client_id_pk_flip.sql"),
    ),
    (
        "V013",
        include_str!("../src/store/migrations/V013__drop_user_credentials.sql"),
    ),
];

const V014: &str = include_str!("../src/store/migrations/V014__rule_attempt_correlation.sql");

fn pre_v014_conn() -> Connection {
    let conn = Connection::open_in_memory().unwrap();
    // Mirror the production migration connection (configure_connection):
    // the FK-cascade hazard only exists with enforcement ON.
    conn.pragma_update(None, "foreign_keys", "ON").unwrap();
    for (label, sql) in MIGRATIONS_THROUGH_V013 {
        conn.execute_batch(sql)
            .unwrap_or_else(|e| panic!("{label} failed: {e}"));
    }
    conn
}

fn apply_v014(conn: &Connection) {
    conn.execute_batch(&format!("BEGIN;\n{V014}\nCOMMIT;"))
        .unwrap_or_else(|e| panic!("V014 failed: {e}"));
}

fn insert_rule(conn: &Connection, id: i64, port: i64, state_kind: &str) {
    conn.execute(
        "INSERT INTO rules (id, listen_port, target_host, target_port, protocol,
                            owner_user_id, created_at, updated_at, client_name,
                            client_id, state_kind, sni_pattern, rl_bandwidth_in_bps)
         VALUES (?1, ?2, '10.0.0.1', 80, 'tcp', 'alice',
                 '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', 'edge-01',
                 '01JZK000000000000000000001', ?3, 'api.example.com', 1048576)",
        rusqlite::params![id, port, state_kind],
    )
    .unwrap();
}

fn seed(conn: &Connection) {
    conn.execute_batch(
        "INSERT INTO users (user_id, role, display_name, disabled, created_at)
         VALUES ('alice', 'user', 'Alice', 0, '2026-01-01T00:00:00Z');",
    )
    .unwrap();
    insert_rule(conn, 1, 8080, "active");
    insert_rule(conn, 2, 8081, "pending");
    insert_rule(conn, 3, 8082, "failed");
    // Legacy residue: a 'removed' row holding the highest RuleId ever
    // issued, with a multi-target child of its own.
    insert_rule(conn, 500, 8090, "removed");
    conn.execute_batch(
        "INSERT INTO rule_targets (rule_id, idx, host, port, priority, proxy_protocol)
         VALUES (1, 0, '10.0.0.2', 8443, 0, 'v2'),
                (1, 1, '10.0.0.3', 9443, 1, NULL),
                (500, 0, '10.9.9.9', 1234, 0, NULL);",
    )
    .unwrap();
}

#[test]
fn v014_purges_removed_rows_and_preserves_survivors_with_children() {
    let conn = pre_v014_conn();
    seed(&conn);
    apply_v014(&conn);

    // Removed row purged; the three live rows survive verbatim.
    let ids: Vec<i64> = conn
        .prepare("SELECT id FROM rules ORDER BY id")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(ids, vec![1, 2, 3]);

    // Column values (including the V002/V005 add-ons) copied intact.
    let (state, sni, bw): (String, String, i64) = conn
        .query_row(
            "SELECT state_kind, sni_pattern, rl_bandwidth_in_bps FROM rules WHERE id = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(state, "active");
    assert_eq!(sni, "api.example.com");
    assert_eq!(bw, 1_048_576);

    // New column exists and defaults to NULL.
    let attempt: Option<String> = conn
        .query_row(
            "SELECT current_attempt_id FROM rules WHERE id = 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(attempt, None);

    // Children restored despite the DROP-cascade; the purged rule's
    // child went with it.
    let targets: Vec<(i64, i64, Option<String>)> = conn
        .prepare("SELECT rule_id, idx, proxy_protocol FROM rule_targets ORDER BY rule_id, idx")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        targets,
        vec![(1, 0, Some("v2".into())), (1, 1, None), (500, 0, None)]
            .into_iter()
            .filter(|(rule_id, _, _)| *rule_id != 500)
            .collect::<Vec<_>>()
    );

    // FK still binds rule_targets to the rebuilt table.
    let fk_err = conn.execute(
        "INSERT INTO rule_targets (rule_id, idx, host, port, priority)
         VALUES (999, 0, 'x', 1, 0)",
        [],
    );
    assert!(fk_err.is_err(), "FK to rebuilt rules must be enforced");
}

#[test]
fn v014_narrows_state_kind_check() {
    let conn = pre_v014_conn();
    seed(&conn);
    apply_v014(&conn);

    let err = conn
        .execute("UPDATE rules SET state_kind = 'removed' WHERE id = 1", [])
        .unwrap_err();
    assert!(
        err.to_string().contains("CHECK"),
        "expected CHECK violation, got: {err}"
    );
}

#[test]
fn v014_never_reissues_a_rule_id() {
    let conn = pre_v014_conn();
    seed(&conn);
    apply_v014(&conn);

    // The purged 'removed' row held the high-water mark (500). A fresh
    // AUTOINCREMENT insert must land above it, not recycle 4..=500.
    conn.execute(
        "INSERT INTO rules (listen_port, target_host, target_port, protocol,
                            owner_user_id, created_at, updated_at)
         VALUES (8100, '10.0.0.1', 80, 'tcp', 'alice',
                 '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
        [],
    )
    .unwrap();
    let new_id: i64 = conn
        .query_row("SELECT max(id) FROM rules", [], |row| row.get(0))
        .unwrap();
    assert!(new_id > 500, "RuleId reissued: got {new_id}");
}

#[test]
fn v014_applies_cleanly_to_an_empty_database() {
    let conn = pre_v014_conn();
    apply_v014(&conn);

    // No sqlite_sequence row existed for 'rules'; inserts still work
    // and the new column is present.
    conn.execute_batch(
        "INSERT INTO users (user_id, role, display_name, disabled, created_at)
         VALUES ('alice', 'user', 'Alice', 0, '2026-01-01T00:00:00Z');",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO rules (listen_port, target_host, target_port, protocol,
                            owner_user_id, created_at, updated_at, current_attempt_id)
         VALUES (8080, '10.0.0.1', 80, 'tcp', 'alice',
                 '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '01JZKATTEMPT')",
        [],
    )
    .unwrap();
    let attempt: String = conn
        .query_row("SELECT current_attempt_id FROM rules", [], |row| row.get(0))
        .unwrap();
    assert_eq!(attempt, "01JZKATTEMPT");

    // All four rules indexes recreated on the rebuilt table.
    let index_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master
             WHERE type = 'index' AND tbl_name = 'rules'
               AND name IN ('rules_owner_idx', 'rules_listen_idx',
                            'rules_sni_lookup', 'rules_client_idx')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(index_count, 4);
}
