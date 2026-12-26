-- AEGIS ADR-050 E10: an entry of a tenant's step cache belongs to a pool, and
-- a key is unique within its pool.
--
-- An entry saved before this goes to the pool `before-pools`, which no run
-- reads. Its row and its files leave with the eviction of entries unused for
-- `spec.ci.cache.evict_after_days`, and a run that misses it saves another.

ALTER TABLE ci_cache_entries
    ADD COLUMN IF NOT EXISTS pool TEXT NOT NULL DEFAULT 'before-pools';

ALTER TABLE ci_cache_entries
    ALTER COLUMN pool DROP DEFAULT;

ALTER TABLE ci_cache_entries
    DROP CONSTRAINT IF EXISTS ci_cache_entries_pkey;

ALTER TABLE ci_cache_entries
    ADD PRIMARY KEY (tenant_id, pool, key);
