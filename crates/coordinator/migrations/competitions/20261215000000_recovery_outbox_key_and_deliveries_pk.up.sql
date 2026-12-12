-- 1. Rebuild `recovery_outbox` so `kind` allows 'key' (passkey recovery records) alongside
--    'wallet', 'entry', and 'competition', preserving every row, column, and index.
-- 2. Rebuild `recovery_deliveries` so its primary key partitions deliveries by
--    `(d_tag, relay_url, version, is_deletion, relay_class, user_pubkey)` with
--    `user_pubkey TEXT NOT NULL DEFAULT ''` (operator rows use ''), preventing cross-tenant
--    delivery suppression and operator/player relay state collisions.

CREATE TABLE recovery_outbox_new (
    d_tag TEXT PRIMARY KEY NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('wallet', 'key', 'entry', 'competition')),
    user_pubkey TEXT,
    competition_id TEXT,
    content_sha256 TEXT NOT NULL,
    event_json TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    attempts INTEGER NOT NULL DEFAULT 0,
    next_attempt_at INTEGER NOT NULL,
    accepted_relays TEXT NOT NULL DEFAULT '[]',
    published_at INTEGER,
    last_error TEXT,
    settled_at INTEGER,
    deleted_at INTEGER,
    deletion_json TEXT,
    deletion_published_at INTEGER
);

INSERT INTO recovery_outbox_new (
    d_tag, kind, user_pubkey, competition_id, content_sha256, event_json, created_at,
    attempts, next_attempt_at, accepted_relays, published_at, last_error,
    settled_at, deleted_at, deletion_json, deletion_published_at
)
SELECT
    d_tag, kind, user_pubkey, competition_id, content_sha256, event_json, created_at,
    attempts, next_attempt_at, accepted_relays, published_at, last_error,
    settled_at, deleted_at, deletion_json, deletion_published_at
FROM recovery_outbox;

DROP TABLE recovery_outbox;
ALTER TABLE recovery_outbox_new RENAME TO recovery_outbox;

CREATE INDEX recovery_outbox_due ON recovery_outbox(next_attempt_at) WHERE published_at IS NULL;
CREATE INDEX recovery_outbox_user ON recovery_outbox(user_pubkey);
CREATE INDEX recovery_outbox_competition ON recovery_outbox(competition_id);
CREATE INDEX recovery_outbox_settled ON recovery_outbox(settled_at)
    WHERE settled_at IS NOT NULL AND deleted_at IS NULL;
CREATE INDEX recovery_outbox_deletions_due ON recovery_outbox(next_attempt_at)
    WHERE deleted_at IS NOT NULL AND deletion_published_at IS NULL;
CREATE INDEX recovery_outbox_retire_candidates
    ON recovery_outbox (settled_at, d_tag)
    WHERE settled_at IS NOT NULL
      AND published_at IS NOT NULL
      AND (deleted_at IS NULL OR created_at > deleted_at);
CREATE INDEX recovery_outbox_wallets
    ON recovery_outbox (kind, deleted_at, settled_at, user_pubkey)
    WHERE kind = 'wallet';
CREATE INDEX recovery_outbox_unsettled_entries
    ON recovery_outbox (user_pubkey)
    WHERE kind = 'entry' AND settled_at IS NULL AND deleted_at IS NULL;
CREATE INDEX recovery_outbox_status_counts
    ON recovery_outbox (kind, deleted_at, settled_at, published_at, deletion_published_at);

CREATE TABLE recovery_deliveries_new (
    d_tag TEXT NOT NULL,
    relay_url TEXT NOT NULL,
    version INTEGER NOT NULL,
    is_deletion INTEGER NOT NULL DEFAULT 0,
    relay_class TEXT NOT NULL DEFAULT 'operator',
    user_pubkey TEXT NOT NULL DEFAULT '',
    accepted_at INTEGER,
    attempts INTEGER NOT NULL DEFAULT 0,
    next_attempt_at INTEGER NOT NULL DEFAULT 0,
    last_error TEXT,
    PRIMARY KEY (d_tag, relay_url, version, is_deletion, relay_class, user_pubkey)
);

INSERT OR IGNORE INTO recovery_deliveries_new (
    d_tag, relay_url, version, is_deletion, relay_class, user_pubkey,
    accepted_at, attempts, next_attempt_at, last_error
)
SELECT
    d_tag,
    relay_url,
    version,
    is_deletion,
    relay_class,
    CASE WHEN relay_class = 'operator' THEN '' ELSE COALESCE(user_pubkey, '') END,
    accepted_at,
    attempts,
    next_attempt_at,
    last_error
FROM recovery_deliveries;

DROP TABLE recovery_deliveries;
ALTER TABLE recovery_deliveries_new RENAME TO recovery_deliveries;

CREATE INDEX idx_recovery_deliveries_due
    ON recovery_deliveries(relay_class, next_attempt_at)
    WHERE accepted_at IS NULL;

CREATE INDEX idx_recovery_deliveries_relay_accepted
    ON recovery_deliveries(relay_class, relay_url, d_tag)
    WHERE accepted_at IS NOT NULL;

CREATE INDEX idx_recovery_deliveries_player
    ON recovery_deliveries(relay_class, user_pubkey, relay_url);
