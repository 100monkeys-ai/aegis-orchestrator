-- Migration 203: since when a volume is being deleted (zaru ITEM-2003)
--
-- A volume stays in 'deleting' until the storage has removed its files. With
-- the time that began, core can report how long the oldest one has waited.
--
-- Several statements set the status, some beside changes of other tables, so
-- the table itself keeps the time: set when a volume gets to 'deleting', kept
-- while it stays there, NULL in every other status. A volume in deletion now
-- has no known start and is dated from this migration.
--
-- Forward-only: one new nullable column and its trigger, and idempotent.

ALTER TABLE volumes ADD COLUMN IF NOT EXISTS deleting_since TIMESTAMPTZ NULL;

CREATE OR REPLACE FUNCTION volumes_keep_deleting_since() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.status = '"deleting"'::jsonb THEN
        NEW.deleting_since := COALESCE(NEW.deleting_since, now());
    ELSE
        NEW.deleting_since := NULL;
    END IF;
    RETURN NEW;
END
$$;

DROP TRIGGER IF EXISTS volumes_keep_deleting_since ON volumes;
CREATE TRIGGER volumes_keep_deleting_since
    BEFORE INSERT OR UPDATE OF status ON volumes
    FOR EACH ROW EXECUTE FUNCTION volumes_keep_deleting_since();

UPDATE volumes
SET deleting_since = now()
WHERE status @> '"deleting"'::jsonb AND deleting_since IS NULL;
