-- Spec 051 G1 (FR-102, ADR-0167): the ids of the offline records each
-- user's item accepted, the newest 32 (OFFLINE_RECORD_HISTORY) kept in
-- order of acceptance (seq). A retry of any of them, whose answer was
-- lost, is refused as a repeat even after another device's record wrote the
-- row since, so it never counts a second play.
CREATE TABLE IF NOT EXISTS offline_record_history (
    user_id   BYTEA     NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    item_id   BIGINT    NOT NULL REFERENCES media_items(id) ON DELETE CASCADE,
    record_id BIGINT    NOT NULL,
    seq       BIGSERIAL NOT NULL,
    PRIMARY KEY (user_id, item_id, record_id)
);

-- The id each row already keeps is the first one accepted.
INSERT INTO offline_record_history (user_id, item_id, record_id)
    SELECT user_id, item_id, offline_record_id FROM user_data
    WHERE offline_record_id IS NOT NULL
    ON CONFLICT DO NOTHING;
