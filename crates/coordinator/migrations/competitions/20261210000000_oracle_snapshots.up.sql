-- Immutable post-attestation oracle snapshots plus pre-settlement block and reading-revision
-- history, preserved locally so operator scorecards, station reliability, and game analytics
-- read SQLite directly without waiting on the oracle or losing cleared block reasons.
CREATE TABLE IF NOT EXISTS competition_oracle_snapshots (
    event_id TEXT PRIMARY KEY NOT NULL REFERENCES competitions(id) ON DELETE CASCADE,
    signing_date INTEGER NOT NULL,
    readings_json TEXT NOT NULL DEFAULT '[]',
    lines_json TEXT NOT NULL DEFAULT '[]',
    scores_json TEXT NOT NULL DEFAULT '{}',
    entry_count INTEGER NOT NULL DEFAULT 0,
    attested INTEGER NOT NULL DEFAULT 0,
    finalized_at INTEGER,
    first_blocked_at INTEGER,
    last_blocked_at INTEGER,
    last_block_code TEXT,
    last_block_message TEXT,
    last_block_checked_at TEXT,
    block_count INTEGER NOT NULL DEFAULT 0,
    incomplete_pairs_json TEXT NOT NULL DEFAULT '[]',
    readings_revised_count INTEGER NOT NULL DEFAULT 0,
    revisions_json TEXT NOT NULL DEFAULT '[]',
    updated_at INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS competition_oracle_snapshots_finalized
    ON competition_oracle_snapshots (finalized_at);
