-- Migration 089: the profiles bounding a schedule's or a held call's profile.
--
-- A run carries its profile and the profiles bounding it (the starter's,
-- the definition's, the key's): a tool is admitted, and a connection used,
-- only when every one of them allows it. A schedule keeps them for its
-- fires, and a call held for approval keeps them for its approved re-run.
--
-- Nullable and not backfilled: a row with none is bounded by its profile
-- alone, as before.

ALTER TABLE schedules ADD COLUMN IF NOT EXISTS profile_bounds UUID[] NULL;
ALTER TABLE tool_approval_requests ADD COLUMN IF NOT EXISTS profile_bounds UUID[] NULL;
