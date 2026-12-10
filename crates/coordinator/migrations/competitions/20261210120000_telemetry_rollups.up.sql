-- Anonymous hourly aggregate counts of scrubbed browser telemetry signals (page views,
-- workflow marks, JS error signatures, HTMX failures/slow calls). Stores zero IPs, zero
-- session ids, zero request ids, and zero user keys.
CREATE TABLE IF NOT EXISTS telemetry_rollups (
    hour_ts INTEGER NOT NULL,
    kind TEXT NOT NULL,
    key TEXT NOT NULL,
    count INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (hour_ts, kind, key)
);

CREATE INDEX IF NOT EXISTS telemetry_rollups_by_hour
    ON telemetry_rollups (hour_ts);
