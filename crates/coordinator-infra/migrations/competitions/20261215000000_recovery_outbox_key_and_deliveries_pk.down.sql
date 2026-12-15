-- Down migration restores the prior 4-column recovery_deliveries PK and 3-kind recovery_outbox CHECK.
CREATE TABLE recovery_deliveries_old (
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

INSERT OR IGNORE INTO recovery_deliveries_old (
    d_tag, relay_url, version, is_deletion, relay_class, user_pubkey,
    accepted_at, attempts, next_attempt_at, last_error
)
SELECT
    d_tag, relay_url, version, is_deletion, relay_class,
    CASE WHEN user_pubkey = '' THEN NULL ELSE user_pubkey END,
    accepted_at, attempts, next_attempt_at, last_error
FROM recovery_deliveries;

DROP TABLE recovery_deliveries;
ALTER TABLE recovery_deliveries_old RENAME TO recovery_deliveries;

CREATE INDEX idx_recovery_deliveries_due
    ON recovery_deliveries(relay_class, next_attempt_at)
    WHERE accepted_at IS NULL;

CREATE INDEX idx_recovery_deliveries_relay_accepted
    ON recovery_deliveries(relay_url, d_tag)
    WHERE accepted_at IS NOT NULL;
