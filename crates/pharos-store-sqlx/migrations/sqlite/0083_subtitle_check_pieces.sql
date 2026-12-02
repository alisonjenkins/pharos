-- Spec 040 FR-026 (ADR-0163): a timing-only check's correction, piece by
-- piece. JSON array of {"from_ms", "offset_ms"}, keyed by the subtitle time
-- of each piece's first placed cue; a cue at subtitle time t takes the offset
-- of the last piece with from_ms <= t (the first piece for earlier cues).
-- NULL for every other row; ratio holds the track's one speed ratio.
ALTER TABLE subtitle_check ADD COLUMN pieces_json TEXT;
