-- Migration 162: the d1_database and r2_bucket kinds of the platform's
-- Cloudflare provider registration (AEGIS ADR-157 D11).
--
-- The `cloudflare` generator now also writes d1_database and r2_bucket: a D1
-- database and an R2 bucket, found by name and created, never deleted. The
-- kinds are added to the platform registration migration 074 seeded; the
-- kinds it has stay as they are, and no stored state changes.
--
-- Forward-only and idempotent.

UPDATE provider_registrations
SET kinds = kinds || '[
        {"kind": "d1_database", "mode": "code", "tool": "execute", "generator": "cloudflare"},
        {"kind": "r2_bucket",   "mode": "code", "tool": "execute", "generator": "cloudflare"}
    ]'::jsonb,
    updated_at = now()
WHERE tenant_id IS NULL
  AND name = 'cloudflare'
  AND NOT kinds @> '[{"kind": "d1_database"}]'::jsonb;
