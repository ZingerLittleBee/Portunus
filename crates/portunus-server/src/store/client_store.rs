//! 016-deployment-roster-foundations US3 (ADR 0008, T027) — roster +
//! credential access on the split schema.
//!
//! `clients` owns WHO a client is (id, name, address, lifecycle status,
//! generation counter, authority fence); `client_credentials` owns HOW
//! it authenticates (one hash-only row per generation, at most one
//! `active` / one `pending` per client). This module provides the
//! transaction-level helpers both `SqliteTokenStore` (bearer auth +
//! operator roster CRUD) and `ClientEnrollmentStore` (redeem/rotation)
//! compose into their own write transactions, so the FR-017 interim
//! flow — mint next generation directly Active, revoke the prior Active
//! in the same tx, advance counter + fence — has exactly one
//! implementation.
//!
//! FR-014: nothing outside this table pair may reference
//! `client_credentials`; grants and rules carry `clients.client_id`
//! values only (soft references, matching the existing convention).

use rusqlite::{OptionalExtension, Transaction};

use crate::store::{StoreError, map_rusqlite};

/// Mint a fresh credential id (opaque ULID).
fn new_credential_id() -> String {
    ulid::Ulid::new().to_string()
}

/// Insert a brand-new roster row plus its generation-1 Active
/// credential. The caller supplies `now` (RFC 3339) so every row in its
/// transaction carries one timestamp.
pub fn insert_new_client(
    tx: &Transaction<'_>,
    client_id: &str,
    client_name: &str,
    client_address: Option<&str>,
    token_hash: &str,
    now: &str,
) -> Result<(), StoreError> {
    tx.execute(
        "INSERT INTO clients (client_id, client_name, client_address, status,
                              next_generation, authority_fence, created_at, updated_at)
         VALUES (?, ?, ?, 'active', 2, 1, ?, ?)",
        rusqlite::params![client_id, client_name, client_address, now, now],
    )
    .map_err(map_rusqlite)?;
    tx.execute(
        "INSERT INTO client_credentials (credential_id, client_id, generation,
                                         token_hash, state, issued_at, revoked_at)
         VALUES (?, ?, 1, ?, 'active', ?, NULL)",
        rusqlite::params![new_credential_id(), client_id, token_hash, now],
    )
    .map_err(map_rusqlite)?;
    Ok(())
}

/// FR-017 interim rotation (research.md R-006): revoke the prior Active
/// credential and mint the next generation directly Active in the SAME
/// transaction, advancing `next_generation` and moving the authority
/// fence onto the new generation. Also re-activates a revoked roster
/// row (redeem of a re-enrollment un-revokes, matching the pre-split
/// `revoked_at = NULL` rotation). Returns `false` when no roster row
/// carries `client_id` (caller decides whether to re-materialize).
pub fn rotate_active_credential(
    tx: &Transaction<'_>,
    client_id: &str,
    new_token_hash: &str,
    client_address_hint: Option<&str>,
    now: &str,
) -> Result<bool, StoreError> {
    let next_generation: Option<i64> = tx
        .query_row(
            "SELECT next_generation FROM clients WHERE client_id = ?",
            rusqlite::params![client_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(map_rusqlite)?;
    let Some(generation) = next_generation else {
        return Ok(false);
    };
    tx.execute(
        "UPDATE client_credentials SET state = 'revoked', revoked_at = ?
         WHERE client_id = ? AND state = 'active'",
        rusqlite::params![now, client_id],
    )
    .map_err(map_rusqlite)?;
    tx.execute(
        "INSERT INTO client_credentials (credential_id, client_id, generation,
                                         token_hash, state, issued_at, revoked_at)
         VALUES (?, ?, ?, ?, 'active', ?, NULL)",
        rusqlite::params![
            new_credential_id(),
            client_id,
            generation,
            new_token_hash,
            now
        ],
    )
    .map_err(map_rusqlite)?;
    tx.execute(
        "UPDATE clients
         SET next_generation = ?, authority_fence = ?, status = 'active',
             updated_at = ?, client_address = COALESCE(?, client_address)
         WHERE client_id = ?",
        rusqlite::params![
            generation + 1,
            generation,
            now,
            client_address_hint,
            client_id
        ],
    )
    .map_err(map_rusqlite)?;
    Ok(true)
}

/// Revoke every matching Active roster row (and its Active credential)
/// in one transaction. `where_clause` must bind exactly one parameter
/// (`client_id = ?` or `client_name = ?`). Returns the number of roster
/// rows flipped.
fn revoke_where(
    tx: &Transaction<'_>,
    where_clause: &str,
    param: &str,
    now: &str,
) -> Result<usize, StoreError> {
    tx.execute(
        &format!(
            "UPDATE client_credentials SET state = 'revoked', revoked_at = ?
             WHERE state = 'active' AND client_id IN
                   (SELECT client_id FROM clients WHERE {where_clause} AND status = 'active')"
        ),
        rusqlite::params![now, param],
    )
    .map_err(map_rusqlite)?;
    tx.execute(
        &format!(
            "UPDATE clients SET status = 'revoked', updated_at = ?
             WHERE {where_clause} AND status = 'active'"
        ),
        rusqlite::params![now, param],
    )
    .map_err(map_rusqlite)
}

/// Revoke by stable id (idempotent; 0 when already revoked or unknown).
pub fn revoke_by_id(tx: &Transaction<'_>, client_id: &str, now: &str) -> Result<usize, StoreError> {
    revoke_where(tx, "client_id = ?", client_id, now)
}

/// Revoke every client under a display name (legacy name-keyed path).
pub fn revoke_by_name(
    tx: &Transaction<'_>,
    client_name: &str,
    now: &str,
) -> Result<usize, StoreError> {
    revoke_where(tx, "client_name = ?", client_name, now)
}
