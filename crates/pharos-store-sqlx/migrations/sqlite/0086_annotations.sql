-- 051 (FR-504, FR-505, FR-905): a user's bookmarks, highlights and notes.
-- A book's place is the reader's opaque `locator` (position_ms NULL); an
-- audiobook track's place is `position_ms`, a time in that track (locator
-- empty). Rows go with their user and their item.
CREATE TABLE IF NOT EXISTS annotations (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    user_id     BLOB    NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    item_id     INTEGER NOT NULL REFERENCES media_items(id) ON DELETE CASCADE,
    kind        TEXT    NOT NULL CHECK (kind IN ('bookmark', 'highlight', 'note')),
    -- Opaque to the server; 1 KiB at most (the server refuses more).
    locator     TEXT    NOT NULL,
    position_ms INTEGER,
    end_locator TEXT,
    quote       TEXT,
    note        TEXT,
    -- Unix milliseconds.
    created_at  INTEGER NOT NULL,
    updated_at  INTEGER NOT NULL,
    -- The annotation a fold (V1391) copied this one from: the first
    -- copy's own origin, else its id. A fold skips a row whose origin
    -- is already on the item, so a copy edited since is not copied again.
    -- No foreign key: the source goes when its item is swept.
    origin_id   INTEGER
) STRICT;

CREATE INDEX IF NOT EXISTS idx_annotations_user_item ON annotations(user_id, item_id, created_at);
