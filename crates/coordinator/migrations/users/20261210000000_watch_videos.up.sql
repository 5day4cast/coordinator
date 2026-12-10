CREATE TABLE watch_video_channels (
    channel TEXT PRIMARY KEY NOT NULL CHECK (channel IN ('live', 'highlights')),
    curated INTEGER NOT NULL DEFAULT 0 CHECK (curated IN (0, 1)),
    updated_at TEXT NOT NULL
);

CREATE TABLE watch_video_selections (
    channel TEXT NOT NULL CHECK (channel IN ('live', 'highlights')),
    item_key TEXT NOT NULL,
    PRIMARY KEY (channel, item_key),
    FOREIGN KEY (channel) REFERENCES watch_video_channels(channel) ON DELETE CASCADE
);
