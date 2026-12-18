-- Migration 082: a git step owns its storage events
--
-- A git step (the clone, fetch, commit, push or diff of a repository
-- binding's volume) runs in a container whose FUSE mount is registered under
-- an id of the step's own, not an execution of the `executions` table, so
-- every storage event it raised broke `storage_events_execution_id_fkey` and
-- was lost (storage-faults (b), 2026-12-12). Its events name the step in a
-- column of their own; the step is not a row anywhere, so the column has no
-- foreign key. Exactly one owner is set on every event. Safe to run again.

ALTER TABLE storage_events
    ADD COLUMN IF NOT EXISTS git_step_id UUID;

ALTER TABLE storage_events
    DROP CONSTRAINT IF EXISTS storage_events_execution_context_check;

ALTER TABLE storage_events
    ADD CONSTRAINT storage_events_execution_context_check CHECK (
        num_nonnulls(execution_id, workflow_execution_id, git_step_id) = 1
    );

CREATE INDEX IF NOT EXISTS idx_storage_events_git_step_id
    ON storage_events (git_step_id)
    WHERE git_step_id IS NOT NULL;
