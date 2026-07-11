# Contract: /v1 operator-surface invariance

The `/v1` HTTP routes, CLI commands, Web UI, and edge protobuf are frozen.
The pre-existing operator test suite must pass unmodified except where it
covers a delta below (SC-005). Explicitly pinned non-changes:

- `DELETE /v1/rules/...` for an absent rule keeps HTTP 404 and CLI exit 8;
  FR-016 idempotency is internal to the retirement operation.
- Response shapes, field names, and status codes of every endpoint.
- Prometheus metric names/labels, except series produced by rejected stats
  (delta 5 removes `_unknown`-owner series for retired/unknown rules).
- Enrollment URI format and redemption responses (FR-017 is storage-level).

## The six permitted deltas (FR-015)

1. Grant-revoke and user-delete cascades now converge connected clients
   (REMOVE command / exact-session disconnect) — previously store-only.
2. Status reports from superseded attempts/sessions are ignored.
3. Pending rules are replayed on reconnect.
4. A push whose send provably failed stays Pending (was: deleted).
5. Late statistics for unknown/retired rules are rejected (no recreated
   cache entries, no `_unknown`-owner metric series).
6. Manual rule deletion now clears the traffic-aggregator baseline and
   owner-cap state, matching the other retirement paths.

Each delta ships with its characterization-test update in the same change.
