-- Migration 189: a rate-limit window an earlier override left open stays open
--
-- Each window is now the user's override, else the tenant's, else the tier's
-- (AEGIS ADR-072 §4). Until then the rows of the first level that had any
-- were the whole policy: a user's hid the tenant's, and a window they did not
-- name had no limit. Read by the new rule, those rows would put a limit on
-- windows that had none (aegis-architecture ITEM-320).
--
-- So each tenant or user with an override for a resource gets a row for every
-- window it did not name, with a limit no use reaches. A user's rows go on
-- hiding the tenant's. A row whose bucket is no window never was an override
-- and gets none. An operator who wants a limit there saves one over it, or
-- deletes the row for the level below.
--
-- The limit is 10^12: JavaScript holds it exactly, and the per-minute limiter
-- reads it as the most it can count.
--
-- Forward-only: rows are added, none is changed. Run again at once, it adds
-- none.

INSERT INTO rate_limit_overrides
    (tenant_id, user_id, resource_type, bucket, limit_value)
SELECT held.tenant_id, held.user_id, held.resource_type, w.bucket, 1000000000000
FROM (
    SELECT DISTINCT tenant_id, user_id, resource_type
    FROM rate_limit_overrides
    WHERE bucket IN ('per_minute', 'hourly', 'daily', 'weekly', 'monthly')
) held
CROSS JOIN (
    VALUES ('per_minute'), ('hourly'), ('daily'), ('weekly'), ('monthly')
) AS w(bucket)
ON CONFLICT (tenant_id, user_id, resource_type, bucket) DO NOTHING;
