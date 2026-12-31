-- Migration 175: who wrote a provider registration last (AEGIS DEC-159
-- clause 3).
--
-- created_by stays the person who stored the name first. updated_by is the
-- person of the latest write, and updated_by_at the updated_at of the write
-- that named them. The two times differ when a later write did not say whose
-- it was, as one by a server of the release before this column does: who
-- wrote the row last is then not known, and the store answers it so.
--
-- A row that was never replaced was last written by who created it. Of any
-- other row stored before, it is not known until it is stored again.
--
-- Forward-only, idempotent and lossless: two nullable columns.

ALTER TABLE provider_registrations ADD COLUMN IF NOT EXISTS updated_by    TEXT;
ALTER TABLE provider_registrations ADD COLUMN IF NOT EXISTS updated_by_at TIMESTAMPTZ;

UPDATE provider_registrations
   SET updated_by = created_by, updated_by_at = updated_at
 WHERE updated_by IS NULL AND updated_at = created_at;
