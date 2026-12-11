-- Per-(record, relay, version) delivery tracking for operator and player-chosen relays (FCAST-22).
CREATE TABLE recovery_deliveries (
    d_tag TEXT NOT NULL,
    relay_url TEXT NOT NULL,
    version INTEGER NOT NULL,
    is_deletion INTEGER NOT NULL DEFAULT 0,
    relay_class TEXT NOT NULL DEFAULT 'operator',
    user_pubkey TEXT,
    accepted_at INTEGER,
    attempts INTEGER NOT NULL DEFAULT 0,
    next_attempt_at INTEGER NOT NULL DEFAULT 0,
    last_error TEXT,
    PRIMARY KEY (d_tag, relay_url, version, is_deletion)
);

CREATE INDEX idx_recovery_deliveries_due
    ON recovery_deliveries(relay_class, next_attempt_at)
    WHERE accepted_at IS NULL;

CREATE INDEX idx_recovery_deliveries_relay_accepted
    ON recovery_deliveries(relay_url, d_tag)
    WHERE accepted_at IS NOT NULL;

-- Backfill existing accepted_relays JSON entries into recovery_deliveries.
INSERT OR IGNORE INTO recovery_deliveries
    (d_tag, relay_url, version, is_deletion, relay_class, user_pubkey, accepted_at, attempts, next_attempt_at)
SELECT
    r.d_tag,
    a.value,
    CASE WHEN r.deleted_at IS NOT NULL THEN r.deleted_at ELSE r.created_at END,
    CASE WHEN r.deleted_at IS NOT NULL THEN 1 ELSE 0 END,
    'operator',
    r.user_pubkey,
    COALESCE(r.published_at, r.created_at),
    r.attempts,
    r.next_attempt_at
FROM recovery_outbox r, json_each(r.accepted_relays) a;
