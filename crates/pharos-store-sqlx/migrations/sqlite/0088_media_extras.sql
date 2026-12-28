-- FR-906 / ADR-0170 — extras of a film or show (trailers, featurettes, deleted
-- scenes). Nullable with no backfill: NULL extra_type means "not an extra",
-- which is every existing row. extra_owner is the owner's folder (not an id)
-- so a scan can classify an extra before its owner has a row (V1606).
ALTER TABLE media_items ADD COLUMN extra_type TEXT;
ALTER TABLE media_items ADD COLUMN extra_owner TEXT;
ALTER TABLE media_items ADD COLUMN extra_owner_stem TEXT;
CREATE INDEX idx_media_items_extra_owner ON media_items (extra_owner) WHERE extra_type IS NOT NULL;
