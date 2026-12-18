-- Migration 080: a person's tier is read when it is needed, never stored
-- beside a credential or a schedule.
--
-- `api_keys.zaru_tier` (migration 018) and `schedules.owner_zaru_tier`
-- (migration 048) held the person's tier as it was when the key or the
-- schedule was made, and every later call on the key and run of the
-- schedule was held to it, however the person's subscription or teams had
-- changed since. Every limit now reads the person's tier from their
-- subscription and their active teams (AEGIS ADR-081, Update of
-- 2026-12-12), so nothing reads either column. Forward-only. Running it
-- again changes nothing.

ALTER TABLE api_keys DROP COLUMN IF EXISTS zaru_tier;
ALTER TABLE schedules DROP COLUMN IF EXISTS owner_zaru_tier;
