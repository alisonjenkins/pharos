-- 051 FR-902 (ADR-0173): guest passes for watching together. `id` is the
-- public half of the link; `secret_hash` is the SHA-256 of the 256-bit secret,
-- which is never stored. `root_token` is the hash id of the per-pass root
-- token whose child the guest's token is, so revoking the root ends the guest.
-- A minter's deletion removes their passes (and their tokens) with them.
CREATE TABLE IF NOT EXISTS guest_passes (
    id              TEXT    NOT NULL PRIMARY KEY,
    group_id        TEXT    NOT NULL,
    minter_id       BLOB    NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    secret_hash     TEXT    NOT NULL,
    name            TEXT    NOT NULL,
    created_at      INTEGER NOT NULL,
    expires_at      INTEGER NOT NULL,
    redeemed_at     INTEGER,
    device_id       TEXT,
    failed_attempts INTEGER NOT NULL DEFAULT 0,
    revoked_at      INTEGER,
    revoke_cause    TEXT,
    root_token      TEXT    NOT NULL
) STRICT;

CREATE INDEX IF NOT EXISTS idx_guest_passes_group ON guest_passes(group_id, created_at);
CREATE INDEX IF NOT EXISTS idx_guest_passes_minter ON guest_passes(minter_id, created_at);
