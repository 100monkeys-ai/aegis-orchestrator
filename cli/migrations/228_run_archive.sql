-- Migration 228: a run that ended can be archived (aegis-architecture ITEM-201)
--
-- An archived run leaves the lists and keeps its record, its log and its
-- place in every other record. Who archived it, and when, is on the run
-- itself, and each change is a line of admin_audit_log.
--
-- Forward-only, new columns only, and idempotent. The indexes the lists of
-- archived runs read are built after the start (cli/src/daemon/later_indexes.rs).
--
-- It takes both tables until the migrations' shared transaction ends. While
-- it waits for one, every other request for that table waits behind it. So it
-- waits five seconds at most for what still reads them, a backup for example;
-- then no migration is applied, and the next start tries again.

SET LOCAL lock_timeout = '5s';

ALTER TABLE executions
    ADD COLUMN IF NOT EXISTS archived_at TIMESTAMPTZ,
    ADD COLUMN IF NOT EXISTS archived_by TEXT;

ALTER TABLE workflow_executions
    ADD COLUMN IF NOT EXISTS archived_at TIMESTAMPTZ,
    ADD COLUMN IF NOT EXISTS archived_by TEXT;

-- As the migrator sets it: the limit is not for the migrations after this.
SET LOCAL lock_timeout = 0;
