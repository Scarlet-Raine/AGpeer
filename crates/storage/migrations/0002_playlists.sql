-- Playlist download jobs: a wanted track list (from a link, a pasted list, or a
-- file) mapped onto Soulseek downloads.
--
-- A playlist is one job; each track carries its own state so a single
-- unavailable track never fails the rest. Timestamps are RFC3339 text (UTC),
-- ids are UUID text, like the rest of the schema.

CREATE TABLE IF NOT EXISTS playlists (
    id            TEXT PRIMARY KEY,
    name          TEXT NOT NULL,
    source        TEXT NOT NULL,
    source_kind   TEXT NOT NULL,
    state         TEXT NOT NULL,
    options       TEXT NOT NULL DEFAULT '{}',
    error         TEXT,
    created_at    TEXT NOT NULL,
    updated_at    TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_playlists_state ON playlists (state);
CREATE INDEX IF NOT EXISTS idx_playlists_updated ON playlists (updated_at);

CREATE TABLE IF NOT EXISTS playlist_tracks (
    playlist_id  TEXT NOT NULL,
    track_index  INTEGER NOT NULL,
    artist       TEXT NOT NULL DEFAULT '',
    title        TEXT NOT NULL,
    album        TEXT,
    duration     INTEGER,
    source_url   TEXT,
    state        TEXT NOT NULL,
    query        TEXT,
    attempts     INTEGER NOT NULL DEFAULT 0,
    -- scored candidates (best first) and the one being used, as JSON
    candidates   TEXT NOT NULL DEFAULT '[]',
    selected     TEXT,
    transfer_id  TEXT,
    file         TEXT,
    error        TEXT,
    updated_at   TEXT NOT NULL,
    PRIMARY KEY (playlist_id, track_index)
);

CREATE INDEX IF NOT EXISTS idx_playlist_tracks_playlist
    ON playlist_tracks (playlist_id, track_index);
