-- Migration 075: MCP clients connected to Zaru by OAuth (Zaru ADR-0088 O6).
--
-- mcp_connections holds one row per person and MCP client they connected
-- through Keycloak: the person (`user_id`, the token's `sub`), the realm
-- that signed them in, the client (`client_id`, the token's `azp`) and its
-- name, and the workspace and profile the person chose for it in Zaru.
-- Nothing about the workspace or profile is in the client's token, so a
-- change here applies at the next call.
--
--   workspace_tenant_id  the person's own tenant at first, or a `t-{uuid}`
--                        team tenant they are an active member of (checked
--                        on every call; a connection whose person left is
--                        refused, never moved).
--   profile_id           none at first: the connection reaches none of the
--                        person's connections until one is chosen.
--   revoked_at           set by the person's revoke in Zaru; the row is kept.
--                        A token issued after it is a new connection.
--
-- One active (unrevoked) connection per person and client.
--
-- mcp_registered_clients records when the orchestrator first saw each
-- dynamically registered Keycloak client, for the purge of clients never
-- used within 24 hours.
--
-- New tables only; nothing existing changes. Idempotent.

CREATE TABLE IF NOT EXISTS mcp_connections (
    id UUID PRIMARY KEY,
    user_id TEXT NOT NULL,
    realm TEXT NOT NULL,
    client_id TEXT NOT NULL,
    client_name TEXT NOT NULL,
    workspace_tenant_id TEXT NOT NULL,
    profile_id UUID NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    last_used_at TIMESTAMPTZ NULL,
    revoked_at TIMESTAMPTZ NULL
);

CREATE UNIQUE INDEX IF NOT EXISTS mcp_connections_active_unique
    ON mcp_connections (user_id, client_id) WHERE revoked_at IS NULL;
CREATE INDEX IF NOT EXISTS mcp_connections_user ON mcp_connections (user_id);

CREATE TABLE IF NOT EXISTS mcp_registered_clients (
    realm TEXT NOT NULL,
    client_id TEXT NOT NULL,
    first_seen_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    PRIMARY KEY (realm, client_id)
);
