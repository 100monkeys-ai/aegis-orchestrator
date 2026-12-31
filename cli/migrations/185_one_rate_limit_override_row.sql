-- Migration 185: one rate-limit override row for a tenant or user, resource and window
--
-- Migration 002's UNIQUE (tenant_id, user_id, resource_type, bucket) never
-- matched: its CHECK makes exactly one of tenant_id and user_id NULL on every
-- row, and PostgreSQL holds two NULLs distinct unless told otherwise. So
-- `RateLimitOverrideRepository::upsert` inserted a second row where it meant
-- to update the first, and the policy resolver read either (AEGIS ADR-072
-- §4; aegis-architecture ITEM-319).
--
-- Of each such group the newest row stays: it holds the value an operator
-- saved last. The constraint then holds NULLs equal (PostgreSQL 15 or later),
-- and the ON CONFLICT of a core of either version matches it. The constraint
-- is dropped first, so its lock keeps a row from being added in between.
-- Forward-only. Safe to run again.

ALTER TABLE rate_limit_overrides
    DROP CONSTRAINT IF EXISTS rate_limit_overrides_unique;

DELETE FROM rate_limit_overrides older
USING rate_limit_overrides newer
WHERE older.tenant_id IS NOT DISTINCT FROM newer.tenant_id
  AND older.user_id IS NOT DISTINCT FROM newer.user_id
  AND older.resource_type = newer.resource_type
  AND older.bucket = newer.bucket
  AND (older.updated_at, older.created_at, older.id)
      < (newer.updated_at, newer.created_at, newer.id);

ALTER TABLE rate_limit_overrides
    ADD CONSTRAINT rate_limit_overrides_unique
    UNIQUE NULLS NOT DISTINCT (tenant_id, user_id, resource_type, bucket);
