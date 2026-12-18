-- Migration 075: the Workers and Pages kinds of the platform's Cloudflare
-- provider registration (AEGIS ADR-157 D11).
--
-- The `cloudflare` generator now also writes worker_route, worker_domain,
-- worker_settings, pages_project and pages_domain. The platform
-- registration migration 074 seeded offers every kind the generator
-- writes, so a workspace can declare its Workers and Pages as provider
-- states. No stored state changes: every kind it names is still offered.
--
-- Forward-only and idempotent.

UPDATE provider_registrations
SET kinds = '[
        {"kind": "dns_record",      "mode": "code", "tool": "execute", "generator": "cloudflare"},
        {"kind": "lb_monitor",      "mode": "code", "tool": "execute", "generator": "cloudflare"},
        {"kind": "lb_pool",         "mode": "code", "tool": "execute", "generator": "cloudflare"},
        {"kind": "load_balancer",   "mode": "code", "tool": "execute", "generator": "cloudflare"},
        {"kind": "worker_route",    "mode": "code", "tool": "execute", "generator": "cloudflare"},
        {"kind": "worker_domain",   "mode": "code", "tool": "execute", "generator": "cloudflare"},
        {"kind": "worker_settings", "mode": "code", "tool": "execute", "generator": "cloudflare"},
        {"kind": "pages_project",   "mode": "code", "tool": "execute", "generator": "cloudflare"},
        {"kind": "pages_domain",    "mode": "code", "tool": "execute", "generator": "cloudflare"}
    ]'::jsonb,
    updated_at = now()
WHERE tenant_id IS NULL
  AND name = 'cloudflare'
  AND kinds IS DISTINCT FROM '[
        {"kind": "dns_record",      "mode": "code", "tool": "execute", "generator": "cloudflare"},
        {"kind": "lb_monitor",      "mode": "code", "tool": "execute", "generator": "cloudflare"},
        {"kind": "lb_pool",         "mode": "code", "tool": "execute", "generator": "cloudflare"},
        {"kind": "load_balancer",   "mode": "code", "tool": "execute", "generator": "cloudflare"},
        {"kind": "worker_route",    "mode": "code", "tool": "execute", "generator": "cloudflare"},
        {"kind": "worker_domain",   "mode": "code", "tool": "execute", "generator": "cloudflare"},
        {"kind": "worker_settings", "mode": "code", "tool": "execute", "generator": "cloudflare"},
        {"kind": "pages_project",   "mode": "code", "tool": "execute", "generator": "cloudflare"},
        {"kind": "pages_domain",    "mode": "code", "tool": "execute", "generator": "cloudflare"}
    ]'::jsonb;
