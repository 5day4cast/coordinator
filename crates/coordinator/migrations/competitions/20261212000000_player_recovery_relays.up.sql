-- Player-chosen Nostr relays for recovery records (FCAST-21, Phase 2).
-- At most 3 wss:// relays per player; keyed by the player's hex Nostr pubkey.
CREATE TABLE player_recovery_relays (
    user_pubkey TEXT NOT NULL,
    relay_url TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    last_accepted_at INTEGER,
    last_error TEXT,
    PRIMARY KEY (user_pubkey, relay_url)
);

CREATE INDEX idx_player_recovery_relays_user ON player_recovery_relays(user_pubkey);
