//! 016-deployment-roster-foundations T030 — V015/V016 migration: split
//! the client roster (`clients`) from client credentials
//! (`client_credentials`), backfill from `client_tokens`, then drop the
//! legacy table once the code cutover is in place.
//!
//! Same harness pattern as `migration_v014.rs`: apply prior migrations
//! directly so pre-migration data can be injected, then apply V015/V016
//! inside a transaction each (refinery runs each migration in one).
//! Idempotency / crash-safety of the pair is validated through the real
//! `Store::open` path, which is what refinery's version gate guards.

use std::sync::Arc;

use portunus_auth::Authenticator;
use portunus_core::ClientName;
use portunus_server::store::{Store, token_store::SqliteTokenStore};
use rusqlite::Connection;
use tempfile::tempdir;

const MIGRATIONS_THROUGH_V014: &[(&str, &str)] = &[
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
    (
        "V014",
        include_str!("../src/store/migrations/V014__rule_attempt_correlation.sql"),
    ),
];

const V015: &str = include_str!("../src/store/migrations/V015__roster_credentials_split.sql");
const V016: &str = include_str!("../src/store/migrations/V016__drop_client_tokens.sql");

const ID_ACTIVE: &str = "01JZK000000000000000000001";
const ID_REVOKED: &str = "01JZK000000000000000000002";
const ID_DUP_A: &str = "01JZK000000000000000000003";
const ID_DUP_B: &str = "01JZK000000000000000000004";
/// Appears only in `traffic_quotas` — a billing artifact whose client
/// row was deleted long ago. Must NOT be re-rostered.
const ID_BILLING_ONLY: &str = "01JZK000000000000000000005";

fn pre_v015_conn() -> Connection {
    let conn = Connection::open_in_memory().unwrap();
    // Mirror the production migration connection (configure_connection).
    conn.pragma_update(None, "foreign_keys", "ON").unwrap();
    for (label, sql) in MIGRATIONS_THROUGH_V014 {
        conn.execute_batch(sql)
            .unwrap_or_else(|e| panic!("{label} failed: {e}"));
    }
    conn
}

fn apply(conn: &Connection, label: &str, sql: &str) {
    conn.execute_batch(&format!("BEGIN;\n{sql}\nCOMMIT;"))
        .unwrap_or_else(|e| panic!("{label} failed: {e}"));
}

/// Four token rows — one live (with address), one revoked, two sharing
/// a display name — plus a quota row for a fifth, token-less client id.
fn seed(conn: &Connection) {
    conn.execute_batch(&format!(
        "INSERT INTO client_tokens
             (client_id, client_name, token_hash, issued_at, revoked_at, client_address)
         VALUES
             ('{ID_ACTIVE}',  'edge-a', 'hash-a', '2026-01-01T00:00:00Z', NULL,
              'edge-a.example:7443'),
             ('{ID_REVOKED}', 'edge-b', 'hash-b', '2026-01-02T00:00:00Z',
              '2026-02-01T00:00:00Z', NULL),
             ('{ID_DUP_A}',   'dup',    'hash-c', '2026-01-03T00:00:00Z', NULL, NULL),
             ('{ID_DUP_B}',   'dup',    'hash-d', '2026-01-04T00:00:00Z', NULL, NULL);

         INSERT INTO traffic_quotas
             (user_id, client_id, client_name, monthly_bytes, billing_anchor,
              current_period_started_at, created_at, updated_at)
         VALUES ('alice', '{ID_BILLING_ONLY}', 'ghost', 1000000, 1, 1748736000,
                 1748736000, 1748736000);"
    ))
    .unwrap();
}

#[test]
fn v015_backfills_roster_and_gen1_credentials() {
    let conn = pre_v015_conn();
    seed(&conn);
    apply(&conn, "V015", V015);

    // Exactly the four token-holding clients are rostered — the
    // billing-only id gets no roster row.
    let ids: Vec<String> = conn
        .prepare("SELECT client_id FROM clients ORDER BY client_id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(ids, vec![ID_ACTIVE, ID_REVOKED, ID_DUP_A, ID_DUP_B]);

    // Live token → active roster row; generation counter and authority
    // fence positioned so generation 1 is current and 2 is next.
    let (name, address, status, next_gen, fence): (String, Option<String>, String, i64, i64) = conn
        .query_row(
            "SELECT client_name, client_address, status, next_generation, authority_fence
             FROM clients WHERE client_id = ?",
            [ID_ACTIVE],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .unwrap();
    assert_eq!(name, "edge-a");
    assert_eq!(address.as_deref(), Some("edge-a.example:7443"));
    assert_eq!(status, "active");
    assert_eq!(next_gen, 2);
    assert_eq!(fence, 1);

    // Revoked token → revoked roster row.
    let status: String = conn
        .query_row(
            "SELECT status FROM clients WHERE client_id = ?",
            [ID_REVOKED],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(status, "revoked");

    // Duplicate display names both survive under distinct ids.
    let dups: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM clients WHERE client_name = 'dup'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(dups, 2);

    // One generation-1 credential per client, hash preserved verbatim
    // (this IS the auth continuity guarantee — verify compares hashes),
    // state and revoked_at mirroring the token row.
    let creds: Vec<(String, i64, String, String, Option<String>)> = conn
        .prepare(
            "SELECT client_id, generation, token_hash, state, revoked_at
             FROM client_credentials ORDER BY client_id",
        )
        .unwrap()
        .query_map([], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        creds,
        vec![
            (ID_ACTIVE.into(), 1, "hash-a".into(), "active".into(), None),
            (
                ID_REVOKED.into(),
                1,
                "hash-b".into(),
                "revoked".into(),
                Some("2026-02-01T00:00:00Z".into())
            ),
            (ID_DUP_A.into(), 1, "hash-c".into(), "active".into(), None),
            (ID_DUP_B.into(), 1, "hash-d".into(), "active".into(), None),
        ]
    );

    // Partial unique indexes: a second active (or second pending)
    // credential for one client must be rejected.
    for state in ["active", "pending"] {
        conn.execute(
            "INSERT INTO client_credentials
                 (credential_id, client_id, generation, token_hash, state, issued_at)
             VALUES ('CRED-PENDING-SEED', ?, 7, 'hash-x', 'pending', '2026-03-01T00:00:00Z')
             ON CONFLICT DO NOTHING",
            [ID_REVOKED],
        )
        .unwrap();
        let err = conn.execute(
            &format!(
                "INSERT INTO client_credentials
                     (credential_id, client_id, generation, token_hash, state, issued_at)
                 VALUES ('CRED-{state}', ?, 9, 'hash-y', '{state}', '2026-03-02T00:00:00Z')"
            ),
            [if state == "active" {
                ID_ACTIVE
            } else {
                ID_REVOKED
            }],
        );
        assert!(err.is_err(), "second {state} credential must be rejected");
    }
}

/// FR-014: no foreign key anywhere in the schema may target
/// `client_credentials` — grants and rules bind to `clients.client_id`
/// values only (soft references).
#[test]
fn no_foreign_key_references_client_credentials() {
    let conn = pre_v015_conn();
    seed(&conn);
    apply(&conn, "V015", V015);
    apply(&conn, "V016", V016);

    let tables: Vec<String> = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table'")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    for table in tables {
        let refs: Vec<String> = conn
            .prepare(&format!("PRAGMA foreign_key_list({table})"))
            .unwrap()
            .query_map([], |r| r.get::<_, String>(2))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(
            !refs.iter().any(|t| t == "client_credentials"),
            "FR-014 violated: table {table} has a FK onto client_credentials"
        );
    }
}

#[test]
fn v016_drops_client_tokens_and_keeps_roster_data() {
    let conn = pre_v015_conn();
    seed(&conn);
    apply(&conn, "V015", V015);
    apply(&conn, "V016", V016);

    let legacy_exists: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master
                           WHERE type = 'table' AND name = 'client_tokens')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(!legacy_exists, "client_tokens must be dropped by V016");

    // The split data outlives the drop; the pre-migration token's hash
    // is still the live credential for the surviving client.
    let hash: String = conn
        .query_row(
            "SELECT token_hash FROM client_credentials WHERE client_id = ? AND state = 'active'",
            [ID_ACTIVE],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(hash, "hash-a");
    let rostered: i64 = conn
        .query_row("SELECT COUNT(*) FROM clients", [], |r| r.get(0))
        .unwrap();
    assert_eq!(rostered, 4);
}

/// The real production path: `Store::open` runs V001..V016 under
/// refinery's version gate. A token issued on the migrated schema keeps
/// verifying across a re-open (which must be a no-op migration-wise).
#[test]
fn store_open_lands_at_v16_and_reopen_keeps_auth_working() {
    let dir = tempdir().unwrap();
    let token = {
        let store = Arc::new(Store::open(dir.path()).expect("fresh open"));
        assert_eq!(store.schema_version().unwrap(), 16);
        let tokens = SqliteTokenStore::new(Arc::clone(&store));
        let token = tokens
            .issue_with_address(ClientName::new("edge-roster").unwrap(), None)
            .unwrap();
        tokens.verify(&token).expect("verify on fresh schema");
        token
    };

    // Re-open: refinery's version gate must treat V015/V016 as applied.
    let store = Arc::new(Store::open(dir.path()).expect("re-open"));
    assert_eq!(store.schema_version().unwrap(), 16);
    let tokens = SqliteTokenStore::new(store);
    let identity = tokens.verify(&token).expect("verify after re-open");
    assert_eq!(identity.client_name.as_str(), "edge-roster");
}
