-- Passkey-sealed nsec copies (FCAST-26) and pre-first-paid-entry recovery key save tracking.
CREATE TABLE user_passkeys (
    nostr_pubkey TEXT NOT NULL,
    credential_id TEXT NOT NULL,
    sealed_nsec TEXT NOT NULL,
    label TEXT,
    created_at INTEGER NOT NULL,
    PRIMARY KEY (nostr_pubkey, credential_id)
);

CREATE INDEX idx_user_passkeys_pubkey ON user_passkeys(nostr_pubkey);

ALTER TABLE user ADD COLUMN recovery_key_saved_at INTEGER;
