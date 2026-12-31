-- Copyright (c) 2026 100monkeys.ai
-- SPDX-License-Identifier: AGPL-3.0
--
-- Migration 207: the orchestrator's security contexts (AEGIS DEC-168 C2).
--
-- One store for the contexts a run is attested in, shared by every node of
-- the database. A global context has no tenant: `source = config` for those
-- of `spec.security_contexts`, from the configuration file and the global
-- configuration layer (written at start, removed once no longer declared),
-- `source = builtin` for built-ins. A tenant's own context carries its
-- `tenant_id` and `source = api`; where a global has the same name, the
-- global is the one used. `cli_egress` (ADR-167 D11.3) is stored for the
-- gateway's policy (C3).
--
-- Forward-only and idempotent: one new table. No existing row is changed.

CREATE TABLE IF NOT EXISTS security_contexts (
    id            UUID        PRIMARY KEY,
    tenant_id     TEXT,
    name          TEXT        NOT NULL CHECK (length(name) BETWEEN 1 AND 128),
    description   TEXT        NOT NULL DEFAULT '',
    capabilities  JSONB       NOT NULL DEFAULT '[]'::jsonb,
    deny_list     JSONB       NOT NULL DEFAULT '[]'::jsonb,
    cli_egress    TEXT        NOT NULL DEFAULT 'none'
        CHECK (cli_egress IN ('none', 'open')),
    source        TEXT        NOT NULL
        CHECK (source IN ('builtin', 'config', 'api')),
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    version       INTEGER     NOT NULL DEFAULT 1 CHECK (version >= 1),
    -- Globals are builtin or config; a tenant's own rows are api.
    CONSTRAINT security_contexts_source_scope CHECK (
        (tenant_id IS NULL AND source IN ('builtin', 'config'))
        OR (tenant_id IS NOT NULL AND source = 'api')
    )
);

CREATE UNIQUE INDEX IF NOT EXISTS security_contexts_global_name
    ON security_contexts (name) WHERE tenant_id IS NULL;

CREATE UNIQUE INDEX IF NOT EXISTS security_contexts_tenant_name
    ON security_contexts (tenant_id, name) WHERE tenant_id IS NOT NULL;
