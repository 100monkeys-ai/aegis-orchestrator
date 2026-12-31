-- Migration 200: the notification_policy kind of the platform's Cloudflare
-- provider registration (AEGIS ADR-157 D11).
--
-- The `cloudflare` generator now also writes notification_policy: a mail when
-- a Load Balancing pool goes down or is back. The kind is added to the
-- platform registration migration 074 seeded; the kinds it has stay as they
-- are, and no stored state changes.
--
-- Forward-only and idempotent.

UPDATE provider_registrations
SET kinds = kinds || '[
        {"kind": "notification_policy", "mode": "code", "tool": "execute", "generator": "cloudflare"}
    ]'::jsonb,
    updated_at = now()
WHERE tenant_id IS NULL
  AND name = 'cloudflare'
  AND NOT kinds @> '[{"kind": "notification_policy"}]'::jsonb;
