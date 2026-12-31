-- Spec 051 G1 (FR-102, ADR-0167): the id of the offline record that last
-- wrote this row, as the device sent it (the same on every send of one
-- record). A retry of a record the server already stored, whose answer was
-- lost, carries the same id and is refused, whatever time it carries, so it
-- never counts a second play. NULL when the row was not written by an
-- offline record that had an id (every row from before this migration).
ALTER TABLE user_data ADD COLUMN offline_record_id INTEGER;
