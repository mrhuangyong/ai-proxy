-- Persist the reason a Codex account's token refresh failed, so the UI can
-- show *why* a channel is expired (e.g. invalid_refresh_token after the local
-- CLI rotated the shared token) instead of a bare status tag.
ALTER TABLE codex_accounts ADD COLUMN last_error TEXT;
