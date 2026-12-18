-- Migration 099: every connected client says what it is for, and the CLI's sign-ins are
-- among them (security-audits/018).
--
-- `note` is required. A connection made before this migration keeps its row
-- and is given "<client name>, <date it was made>"; its sign-in notice
-- counts as seen, so no person is shown a notice for a client they already
-- had. `kind` is `mcp` (an OAuth MCP client, one per person and client) or
-- `cli` (an `aegis-cli` browser sign-in, one per Keycloak session
-- `session_id`, with no workspace and no profile). Forward-only: no row is
-- removed, and applied again it changes nothing.

ALTER TABLE mcp_connections ADD COLUMN IF NOT EXISTS note TEXT NULL;
ALTER TABLE mcp_connections ADD COLUMN IF NOT EXISTS kind TEXT NOT NULL DEFAULT 'mcp';
ALTER TABLE mcp_connections ADD COLUMN IF NOT EXISTS session_id TEXT NULL;
ALTER TABLE mcp_connections ADD COLUMN IF NOT EXISTS noticed_at TIMESTAMPTZ NULL;

UPDATE mcp_connections
   SET note = client_name || ', ' || to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD'),
       noticed_at = COALESCE(noticed_at, NOW())
 WHERE note IS NULL;

ALTER TABLE mcp_connections ALTER COLUMN note SET NOT NULL;
ALTER TABLE mcp_connections ALTER COLUMN workspace_tenant_id DROP NOT NULL;

-- One active MCP connection per person and client, as before; one active
-- CLI connection per Keycloak session.
DROP INDEX IF EXISTS mcp_connections_active_unique;
CREATE UNIQUE INDEX IF NOT EXISTS mcp_connections_active_client_unique
    ON mcp_connections (user_id, client_id) WHERE revoked_at IS NULL AND kind = 'mcp';
CREATE UNIQUE INDEX IF NOT EXISTS mcp_connections_active_session_unique
    ON mcp_connections (session_id) WHERE revoked_at IS NULL AND kind = 'cli';
