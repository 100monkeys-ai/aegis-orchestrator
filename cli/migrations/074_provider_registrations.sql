-- Migration 074: provider registrations (AEGIS ADR-157 D11, the Update of
-- 2026-12-07).
--
-- A ProviderState's spec.provider names a registration: the MCP server its
-- calls go to and its resource kinds, each mapped to that server's read,
-- create, update and delete tools (mode "tools") or to its code tool with a
-- generator built into the orchestrator (mode "code"). A row with no
-- tenant_id is a platform registration, offered to every workspace; a row
-- with one belongs to that workspace alone.
--
-- Cloudflare, the provider every stored ProviderState names, is seeded as
-- the first platform registration with the four kinds its generator
-- writes, so every stored state keeps validating with no change to it.
--
-- Forward-only and idempotent.

CREATE TABLE IF NOT EXISTS provider_registrations (
    id           UUID        PRIMARY KEY,
    tenant_id    TEXT        NULL,
    name         TEXT        NOT NULL CHECK (name ~ '^[a-z0-9][a-z0-9.-]{0,62}$'),
    server       TEXT        NOT NULL,
    description  TEXT        NULL,
    kinds        JSONB       NOT NULL,
    created_by   TEXT        NOT NULL,
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at   TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE UNIQUE INDEX IF NOT EXISTS provider_registrations_platform_name
    ON provider_registrations (name) WHERE tenant_id IS NULL;

CREATE UNIQUE INDEX IF NOT EXISTS provider_registrations_workspace_name
    ON provider_registrations (tenant_id, name) WHERE tenant_id IS NOT NULL;

INSERT INTO provider_registrations (id, tenant_id, name, server, description, kinds, created_by)
VALUES (
    'c1f0a7e2-5b3d-4c8e-9f11-0e7a2d6b4c74',
    NULL,
    'cloudflare',
    'cloudflare',
    'Cloudflare, through its own MCP server in code mode',
    '[
        {"kind": "dns_record",    "mode": "code", "tool": "execute", "generator": "cloudflare"},
        {"kind": "lb_monitor",    "mode": "code", "tool": "execute", "generator": "cloudflare"},
        {"kind": "lb_pool",       "mode": "code", "tool": "execute", "generator": "cloudflare"},
        {"kind": "load_balancer", "mode": "code", "tool": "execute", "generator": "cloudflare"}
    ]'::jsonb,
    'migration 074'
)
ON CONFLICT DO NOTHING;
