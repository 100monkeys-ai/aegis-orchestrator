-- ADR-158: a remote MCP server's credential template is metadata on the
-- binding, not a secret. The secret stays in OpenBao. scope 'tenant' uses
-- the existing scope column; this column holds the template JSON.
ALTER TABLE credential_bindings
    ADD COLUMN credential_template JSONB NULL;
