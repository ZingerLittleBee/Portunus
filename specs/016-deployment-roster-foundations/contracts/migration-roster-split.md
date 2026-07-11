# Contract: V014/V015 roster & credential split

## V014 (additive + backfill)

1. Creates `clients` and `client_credentials` exactly as in data-model.md,
   including the partial unique indexes (`one active`, `one pending` per
   client) and `UNIQUE(client_id, generation)`.
2. Backfills from `client_tokens`:
   - every row → one `clients` row: status `active` iff `revoked_at IS NULL`
     else `revoked`; `next_generation = 2`; `authority_fence = 1`;
   - every row → one `client_credentials` row: generation 1, same
     `token_hash`, state mirroring the roster status, timestamps carried over.
3. Leaves `client_tokens` untouched (readers may still exist mid-slice).
4. Idempotent and crash-safe under refinery's transactional version gate:
   re-running or crashing mid-migration never duplicates or loses a client.
5. Clients present only in billing tables (`traffic_*`) get **no** roster row.

## rules attempt migration (additive, same slice)

- Adds `current_attempt_id TEXT NULL` to `rules`.
- Narrows `state_kind` CHECK to `('pending','active','failed')` and deletes
  any legacy `removed` rows in the same transaction.

## V015 (destructive, post-cutover)

- Drops `client_tokens`. Ships only after every Rust reader/writer targets
  `clients`/`client_credentials`; the tree must build and pass tests between
  V014 and V015 landing.

## Invariants (tested)

- Round-trip: authentication by existing bearer succeeds identically before
  V014, between V014 and V015, and after V015 (SC-004).
- No foreign key anywhere references `client_credentials` (FR-014); grants
  and rules reference `clients.client_id` values only (as soft references,
  matching the existing convention).
- Migration runs on a copy of a real pre-upgrade `state.db` fixture with
  active + revoked clients, duplicate names, and billing-only client ids.
