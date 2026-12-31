-- Migration 201: when a stored secret write was cleared of its value's digest
-- (AEGIS DEC-164 clause 7; aegis-architecture ITEM-466)
--
-- A request of aegis.secret.write no longer keeps a digest of the value it
-- writes. The fields of the stored ones are sealed under the tenant's Transit
-- key, which SQL cannot open, so the daemon clears them at its start and marks
-- each row here once it is done with it. NULL is a row the daemon still looks
-- at.
--
-- Forward-only, one new nullable column, and idempotent.

ALTER TABLE tool_approval_requests
    ADD COLUMN IF NOT EXISTS value_digest_cleared_at TIMESTAMPTZ NULL;
