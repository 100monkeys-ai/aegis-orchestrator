-- Migration 173: who opened a Studio session (AEGIS ADR-136, third Update of
-- 2026-12-30)
--
-- The removal of a former member's repository ends that person's open sessions
-- on it and nobody else's. While an open session has no person, the repository
-- counts as in use.
--
-- In a team's workspace only the owner of a session's volume opens one on it,
-- so an open session stored before this is given that person. In a company's
-- workspace a colleague may have opened it: it stays without.
--
-- Forward-only, loses nothing, and idempotent.

ALTER TABLE canvas_sessions ADD COLUMN IF NOT EXISTS person TEXT NULL;

UPDATE canvas_sessions s
SET person = v.owner_user_id
FROM volumes v
WHERE v.id = s.workspace_volume_id
  AND s.person IS NULL
  AND s.status <> 'Terminated'
  AND v.owner_user_id IS NOT NULL
  AND EXISTS (SELECT 1 FROM teams t WHERE t.tenant_id = s.tenant_id);
