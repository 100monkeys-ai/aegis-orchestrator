-- ADR-117 §C edge revocation (DEC-117 clauses 4 and 6, DEC-97 clause 7,
-- DEC-111 clause 8; aegis-architecture ITEM-12, zaru ITEM-1475).
--
-- * edge_daemons.revoked_at — a revoked edge keeps its row (stored tenant
--   state is never removed) and is refused on every call; NULL is enrolled.
-- * edge_token_blacklist — NodeSecurityTokens refused before they expire:
--   `sha256:<hex>` names one token (the one a key rotation was presented
--   with), `node:<uuid>` every token issued to a revoked edge. An entry is
--   inert once `expires_at` passes and is pruned on later writes.
--
-- Forward-only and lossless: one nullable column and one new table.

ALTER TABLE edge_daemons ADD COLUMN IF NOT EXISTS revoked_at TIMESTAMPTZ;

CREATE TABLE IF NOT EXISTS edge_token_blacklist (
    token_id   TEXT PRIMARY KEY,
    node_id    UUID NOT NULL,
    expires_at TIMESTAMPTZ NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX IF NOT EXISTS edge_token_blacklist_expires_idx
    ON edge_token_blacklist(expires_at);
