-- 016-deployment-roster-foundations US2 (research.md R-002 / R-009):
-- deployment-attempt correlation + retirement of the dead 'removed'
-- lifecycle state.
--
--   * `rules.current_attempt_id` — the ULID of the one in-flight
--     deployment attempt for this rule. Status reports are fenced
--     against it: a report whose request_id does not equal the
--     persisted current attempt is late/stale and is rejected. NULL
--     only for pre-upgrade rows until their next deploy/replay mints
--     an attempt.
--   * `state_kind` CHECK narrows to ('pending','active','failed').
--     'removed' rows were write-only residue (retirement now deletes
--     the row in the same transaction); any legacy rows are purged.
--
-- Narrowing a CHECK requires the SQLite table-rebuild dance (same
-- pattern as V012). Two hazards handled explicitly:
--
--   1. The migration connection runs with `foreign_keys = ON`, and
--      DROP TABLE then performs an implicit `DELETE FROM rules`,
--      which CASCADEs into `rule_targets`. The child rows are copied
--      aside first and restored after the rename (the FK clause in
--      `rule_targets` names `rules` literally, so it re-binds to the
--      rebuilt table).
--   2. Dropping the table deletes its `sqlite_sequence` row, which
--      would let AUTOINCREMENT reissue ids of previously deleted
--      rules. RuleIds are never reused (stale-status fencing depends
--      on it), so the sequence high-water mark is saved and restored.

DELETE FROM rules WHERE state_kind = 'removed';

CREATE TABLE _rule_targets_save AS SELECT * FROM rule_targets;

CREATE TABLE _rules_seq_save (seq INTEGER NOT NULL) STRICT;
INSERT INTO _rules_seq_save
    SELECT seq FROM sqlite_sequence WHERE name = 'rules';

CREATE TABLE rules_new (
    id                          INTEGER PRIMARY KEY AUTOINCREMENT,
    listen_port                 INTEGER NOT NULL CHECK (listen_port BETWEEN 1 AND 65535),
    listen_port_end             INTEGER          CHECK (listen_port_end IS NULL OR
                                                        listen_port_end BETWEEN listen_port AND 65535),
    target_host                 TEXT    NOT NULL,
    target_port                 INTEGER NOT NULL CHECK (target_port BETWEEN 1 AND 65535),
    target_port_end             INTEGER          CHECK (target_port_end IS NULL OR
                                                        target_port_end BETWEEN target_port AND 65535),
    protocol                    TEXT    NOT NULL DEFAULT 'tcp' CHECK (protocol IN ('tcp', 'udp')),
    owner_user_id               TEXT    NOT NULL REFERENCES users(user_id) ON DELETE CASCADE,
    health_check_interval_secs  INTEGER          CHECK (health_check_interval_secs IS NULL OR
                                                        health_check_interval_secs BETWEEN 1 AND 3600),
    created_at                  TEXT    NOT NULL,
    updated_at                  TEXT    NOT NULL,
    sni_pattern                 TEXT,
    client_name                 TEXT,
    prefer_ipv6                 INTEGER          CHECK (prefer_ipv6 IS NULL OR prefer_ipv6 IN (0, 1)),
    state_kind                  TEXT    NOT NULL DEFAULT 'pending'
                                                 CHECK (state_kind IN ('pending', 'active', 'failed')),
    state_reason                TEXT,
    rl_bandwidth_in_bps         INTEGER          CHECK (rl_bandwidth_in_bps        IS NULL OR rl_bandwidth_in_bps        > 0),
    rl_bandwidth_out_bps        INTEGER          CHECK (rl_bandwidth_out_bps       IS NULL OR rl_bandwidth_out_bps       > 0),
    rl_new_connections_per_sec  INTEGER          CHECK (rl_new_connections_per_sec IS NULL OR rl_new_connections_per_sec > 0),
    rl_concurrent_connections   INTEGER          CHECK (rl_concurrent_connections  IS NULL OR rl_concurrent_connections  > 0),
    rl_bandwidth_in_burst       INTEGER          CHECK (rl_bandwidth_in_burst      IS NULL OR rl_bandwidth_in_burst      > 0),
    rl_bandwidth_out_burst      INTEGER          CHECK (rl_bandwidth_out_burst     IS NULL OR rl_bandwidth_out_burst     > 0),
    rl_new_connections_burst    INTEGER          CHECK (rl_new_connections_burst   IS NULL OR rl_new_connections_burst   > 0),
    client_id                   TEXT,
    current_attempt_id          TEXT
) STRICT;

INSERT INTO rules_new (
    id, listen_port, listen_port_end, target_host, target_port,
    target_port_end, protocol, owner_user_id, health_check_interval_secs,
    created_at, updated_at, sni_pattern, client_name, prefer_ipv6,
    state_kind, state_reason, rl_bandwidth_in_bps, rl_bandwidth_out_bps,
    rl_new_connections_per_sec, rl_concurrent_connections,
    rl_bandwidth_in_burst, rl_bandwidth_out_burst,
    rl_new_connections_burst, client_id, current_attempt_id
)
SELECT
    id, listen_port, listen_port_end, target_host, target_port,
    target_port_end, protocol, owner_user_id, health_check_interval_secs,
    created_at, updated_at, sni_pattern, client_name, prefer_ipv6,
    state_kind, state_reason, rl_bandwidth_in_bps, rl_bandwidth_out_bps,
    rl_new_connections_per_sec, rl_concurrent_connections,
    rl_bandwidth_in_burst, rl_bandwidth_out_burst,
    rl_new_connections_burst, client_id, NULL
FROM rules;

DROP TABLE rules;
ALTER TABLE rules_new RENAME TO rules;

-- Restore children (the DROP's implicit DELETE cascaded them away).
DELETE FROM rule_targets;
INSERT INTO rule_targets (rule_id, idx, host, port, priority, proxy_protocol)
    SELECT rule_id, idx, host, port, priority, proxy_protocol
    FROM _rule_targets_save
    WHERE rule_id IN (SELECT id FROM rules);
DROP TABLE _rule_targets_save;

-- Restore the AUTOINCREMENT high-water mark (never reissue a RuleId).
UPDATE sqlite_sequence
    SET seq = (SELECT max(seq) FROM _rules_seq_save)
    WHERE name = 'rules'
      AND seq < (SELECT max(seq) FROM _rules_seq_save);
INSERT INTO sqlite_sequence (name, seq)
    SELECT 'rules', max(seq) FROM _rules_seq_save
    WHERE EXISTS (SELECT 1 FROM _rules_seq_save)
      AND NOT EXISTS (SELECT 1 FROM sqlite_sequence WHERE name = 'rules');
DROP TABLE _rules_seq_save;

CREATE INDEX rules_owner_idx  ON rules(owner_user_id);
CREATE INDEX rules_listen_idx ON rules(listen_port, listen_port_end);
CREATE INDEX rules_sni_lookup ON rules(listen_port, sni_pattern)
    WHERE sni_pattern IS NOT NULL;
CREATE INDEX rules_client_idx ON rules(client_id, listen_port);
