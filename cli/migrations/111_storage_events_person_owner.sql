-- Migration 111: a person owns the storage events of their own volume
--
-- `FileOperationsService` reads, lists and creates directories on a
-- person's volume through `AegisFSAL`'s `*_for_user` operations (AEGIS
-- ADR-079 SD2, DEC-79 CLAUSE-722; aegis-architecture ITEM-177). Their
-- `FileRead`, `DirectoryListed` and `FileCreated` events name the person and
-- no execution, workflow execution or git step, so migration 082's CHECK
-- refused every one of them and they were lost from the audit trail. The
-- person gets an owner column of their own (the Keycloak subject, as
-- `VolumeOwnership::Persistent { owner }` holds it; no foreign key, a person
-- is no row here), and exactly one of the four owners is set on every event.
-- Forward-only and lossless: one nullable column, the CHECK widened. Safe to
-- run again.

ALTER TABLE storage_events
    ADD COLUMN IF NOT EXISTS user_id TEXT;

ALTER TABLE storage_events
    DROP CONSTRAINT IF EXISTS storage_events_execution_context_check;

ALTER TABLE storage_events
    ADD CONSTRAINT storage_events_execution_context_check CHECK (
        num_nonnulls(execution_id, workflow_execution_id, git_step_id, user_id) = 1
    );

CREATE INDEX IF NOT EXISTS idx_storage_events_user_id
    ON storage_events (user_id)
    WHERE user_id IS NOT NULL;
