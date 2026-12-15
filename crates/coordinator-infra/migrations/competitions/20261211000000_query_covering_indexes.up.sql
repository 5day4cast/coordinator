-- Covering and partial indexes for hot background, metrics, and list queries so SQLite
-- reads small status/timestamp keys instead of walking large JSON/contract overflow pages.

-- store_counts() and signing_retention::paid_out_since() without scanning prepared_json.
CREATE INDEX IF NOT EXISTS payout_jobs_status_by_entry
    ON payout_jobs (entry_id, completed_at, failed_at, attempts, created_at);

-- store_counts(), payout_jobs failed subquery, paid_out_since(), and payout_stats CTEs.
CREATE INDEX IF NOT EXISTS payouts_status_by_entry
    ON payouts (entry_id, succeed_at, failed_at);

-- get_competition_detail(), get_competitions_selected(), list_summaries(), store_counts(),
-- paid_out_since(), and queued_store paid-entry counts without scanning keymeld_escrow_policy.
CREATE INDEX IF NOT EXISTS entries_event_summary
    ON entries (event_id, id, ticket_id, signed_at, public_nonces IS NOT NULL);

-- store_counts() ticket status counts and ticket joins for paid_at/reserved_at/settled_at.
CREATE INDEX IF NOT EXISTS tickets_status_by_id
    ON tickets (id, paid_at, reserved_at, settled_at);

-- Reserved unpaid/unsettled ticket polling without scanning historical tickets.
CREATE INDEX IF NOT EXISTS tickets_open_reserved
    ON tickets (id)
    WHERE reserved_at IS NOT NULL
      AND settled_at IS NULL
      AND invoice_cancelled_at IS NULL
      AND payment_request IS NOT NULL;

-- pending_ark_swaps() without scanning escrow_tap_tree.
CREATE INDEX IF NOT EXISTS ticket_ark_escrows_pending_swaps
    ON ticket_ark_escrows (ticket_id, ticket_hash, swap_id, escrow_address)
    WHERE swap_id IS NOT NULL AND funded_at IS NULL;

-- automatic_payout_candidates() without scanning historical signed contracts.
CREATE INDEX IF NOT EXISTS competitions_automatic_payout_candidates
    ON competitions (id)
    WHERE kind != 'queued'
      AND (attestation IS NOT NULL OR expiry_broadcasted_at IS NOT NULL)
      AND signed_contract IS NOT NULL
      AND funding_confirmed_at IS NOT NULL
      AND cancelled_at IS NULL
      AND completed_at IS NULL
      AND failed_at IS NULL;

-- active_competition_ids() without scanning completed competitions.
CREATE INDEX IF NOT EXISTS competitions_uncompleted
    ON competitions (
        id,
        cancelled_at,
        funding_confirmed_at,
        funding_broadcasted_at,
        kind,
        pools_formed_at
    )
    WHERE completed_at IS NULL;

-- get_competitions_pending_cleanup() without scanning active/completed competitions.
CREATE INDEX IF NOT EXISTS competitions_cleanup_candidates
    ON competitions (id)
    WHERE failed_at IS NOT NULL
       OR cancelled_at IS NOT NULL
       OR (kind = 'queued' AND pools_formed_at IS NOT NULL);

-- recovery_records_to_retire() in (settled_at, d_tag) order without scanning event_json.
CREATE INDEX IF NOT EXISTS recovery_outbox_retire_candidates
    ON recovery_outbox (settled_at, d_tag)
    WHERE settled_at IS NOT NULL
      AND published_at IS NOT NULL
      AND (deleted_at IS NULL OR created_at > deleted_at);

-- recovery_wallets_to_restore() and settle_recovery_wallets() without scanning event_json.
CREATE INDEX IF NOT EXISTS recovery_outbox_wallets
    ON recovery_outbox (kind, deleted_at, settled_at, user_pubkey)
    WHERE kind = 'wallet';

-- Unsettled entry existence checks for wallet settlement/restoration.
CREATE INDEX IF NOT EXISTS recovery_outbox_unsettled_entries
    ON recovery_outbox (user_pubkey)
    WHERE kind = 'entry' AND settled_at IS NULL AND deleted_at IS NULL;

-- recovery_counts() and recovery_outbox_depth() without scanning event_json.
CREATE INDEX IF NOT EXISTS recovery_outbox_status_counts
    ON recovery_outbox (kind, deleted_at, settled_at, published_at, deletion_published_at);

-- Queue-to-pool lookup for queued competition paid-entry counts.
CREATE INDEX IF NOT EXISTS competition_pools_by_parent
    ON competition_pools (parent_id, competition_id);
