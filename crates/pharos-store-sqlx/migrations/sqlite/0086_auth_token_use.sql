-- Spec 051 G8 (FR-801, ADR-0169): what Settings → Devices shows for each
-- signed-in device. `client` is the app that signed in, as the sign-in
-- described itself (bounded, see pharos-server services::auth::client_label);
-- `last_used_at` is unix seconds of the token's latest use, written at most
-- once per few minutes per token so a stream of requests is not a stream of
-- writes. NULL on every row from before this migration: "not known yet".
ALTER TABLE auth_tokens ADD COLUMN client TEXT;
ALTER TABLE auth_tokens ADD COLUMN last_used_at INTEGER;
