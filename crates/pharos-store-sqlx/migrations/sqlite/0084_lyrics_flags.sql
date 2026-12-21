-- 051 FR-303: a listener's flag on a song's lyrics ("wrong song" or "out of
-- time"). One row per song, user and reason, so flagging twice does nothing
-- more. Nothing reads these to change what plays (FR-304): they only feed the
-- admin list, which an admin clears per song.
CREATE TABLE IF NOT EXISTS lyrics_flags (
    item_id    INTEGER NOT NULL REFERENCES media_items(id) ON DELETE CASCADE,
    user_id    BLOB    NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    -- 'wrong_song' | 'out_of_time'
    reason     TEXT    NOT NULL CHECK (reason IN ('wrong_song', 'out_of_time')),
    flagged_at INTEGER NOT NULL,
    PRIMARY KEY (item_id, user_id, reason)
) STRICT;

-- The admin list: newest first.
CREATE INDEX IF NOT EXISTS idx_lyrics_flags_recent ON lyrics_flags(flagged_at DESC);
