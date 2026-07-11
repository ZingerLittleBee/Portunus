-- 016-deployment-roster-foundations US3 (ADR 0008, T029): drop the
-- legacy monolithic `client_tokens` table.
--
-- V015 split it into `clients` (roster) + `client_credentials`
-- (hash-only credential rows) and backfilled both; the code cutover
-- (SqliteTokenStore + ClientEnrollmentStore) shipped in the same slice,
-- so nothing reads or writes `client_tokens` anymore. No foreign key
-- ever referenced it (client links are soft, by `client_id` value), so
-- a plain DROP is safe under `PRAGMA foreign_keys = ON`.

DROP TABLE client_tokens;
