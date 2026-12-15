ALTER TABLE user DROP COLUMN recovery_key_saved_at;
DROP INDEX IF EXISTS idx_user_passkeys_pubkey;
DROP TABLE IF EXISTS user_passkeys;
