-- 016-deployment-roster-foundations US3 (ADR 0008, T026 —
-- contracts/migration-roster-split.md): split the client roster from
-- client credentials.
--
--   * `clients` owns WHO a client is: ClientId, display name, address,
--     lifecycle status, the monotone credential-generation counter and
--     the authority fence (highest generation allowed to hold a session).
--   * `client_credentials` owns HOW it authenticates: one row per
--     generation, hash-only, at most one `active` and one `pending` per
--     client (partial unique indexes).
--
-- Backfill maps every `client_tokens` row to one roster row + one
-- generation-1 credential. `client_tokens` is left untouched — readers
-- still exist mid-slice; V016 drops it after the code cutover.
-- `awaiting_enrollment` / `pending` are admitted by the CHECKs but
-- written by nothing in this slice (staged enrollment lands later).
-- Clients that appear only in billing tables (`traffic_*`) get NO
-- roster row — those ids are historical, never re-rostered.
--
-- Idempotency / crash-safety come from refinery's transactional version
-- gate: the whole file runs in one transaction and is never re-applied.

CREATE TABLE clients (
    client_id       TEXT    PRIMARY KEY,
    client_name     TEXT    NOT NULL,
    client_address  TEXT,
    status          TEXT    NOT NULL
                            CHECK (status IN ('awaiting_enrollment', 'active', 'revoked')),
    next_generation INTEGER NOT NULL CHECK (next_generation >= 1),
    authority_fence INTEGER NOT NULL CHECK (authority_fence >= 0),
    created_at      TEXT    NOT NULL,
    updated_at      TEXT    NOT NULL
) STRICT;

CREATE TABLE client_credentials (
    credential_id  TEXT    PRIMARY KEY,
    client_id      TEXT    NOT NULL REFERENCES clients(client_id) ON DELETE CASCADE,
    generation     INTEGER NOT NULL CHECK (generation >= 1),
    token_hash     TEXT    NOT NULL,
    state          TEXT    NOT NULL CHECK (state IN ('pending', 'active', 'revoked')),
    issued_at      TEXT    NOT NULL,
    revoked_at     TEXT,
    UNIQUE (client_id, generation)
) STRICT;

-- At most one active and at most one pending credential per client.
CREATE UNIQUE INDEX client_credentials_one_active
    ON client_credentials(client_id) WHERE state = 'active';
CREATE UNIQUE INDEX client_credentials_one_pending
    ON client_credentials(client_id) WHERE state = 'pending';
-- Bearer verification scans by hash; keep the lookup cheap.
CREATE INDEX client_credentials_hash_idx ON client_credentials(token_hash);

-- Backfill the roster: status active iff the token is unrevoked;
-- generation 1 already minted, so the next to mint is 2 and the fence
-- admits generation 1.
INSERT INTO clients (client_id, client_name, client_address, status,
                     next_generation, authority_fence, created_at, updated_at)
SELECT client_id,
       client_name,
       client_address,
       CASE WHEN revoked_at IS NULL THEN 'active' ELSE 'revoked' END,
       2,
       1,
       issued_at,
       issued_at
FROM client_tokens;

-- Backfill generation-1 credentials, state mirroring the roster status.
-- credential_id: fresh random 128-bit ULID (same construction as V011 —
-- first Crockford char forced into 0-7, remainder uppercase hex).
INSERT INTO client_credentials (credential_id, client_id, generation,
                                token_hash, state, issued_at, revoked_at)
SELECT substr('01234567', (random() & 7) + 1, 1) || substr(hex(randomblob(13)), 2),
       client_id,
       1,
       token_hash,
       CASE WHEN revoked_at IS NULL THEN 'active' ELSE 'revoked' END,
       issued_at,
       revoked_at
FROM client_tokens;
