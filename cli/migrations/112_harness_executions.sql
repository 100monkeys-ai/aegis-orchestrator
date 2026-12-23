-- Migration 112: harness children (AEGIS ADR-172 D1; zaru ITEM-915)
--
-- An execution of kind `harness`: a coding-agent harness run in a container
-- of this deployment through the container step machinery. `parent` says who
-- started it (a person, an execution, a state of a workflow run or another
-- harness child); `root_person` and `root_run` are the person and the
-- workflow run at the root of its tree, where there is one. `profile` is the
-- profile as it was at the spawn; it names where a key is kept, never a key.
-- A parent is no foreign key: it is a row of one of three tables, or a
-- person.
--
-- A child's storage events name the child in a column of their own, as a git
-- step's do (migration 082): its id is no row of `executions`. Exactly one
-- owner is set on every event. Forward-only and lossless; safe to run again.

CREATE TABLE IF NOT EXISTS harness_executions (
    id                     UUID        PRIMARY KEY,
    tenant_id              TEXT        NOT NULL,
    parent                 JSONB       NOT NULL,
    root_person            TEXT,
    root_run               UUID,
    security_context_name  TEXT        NOT NULL,
    profile                JSONB       NOT NULL,
    image                  TEXT        NOT NULL,
    task                   TEXT        NOT NULL,
    working_volume_id      UUID        NOT NULL,
    node_id                TEXT        NOT NULL,
    endpoint               JSONB,
    state                  TEXT        NOT NULL
        CHECK (state IN ('running', 'succeeded', 'failed')),
    exit_code              INTEGER,
    error                  TEXT,
    usage                  JSONB       NOT NULL,
    started_at             TIMESTAMPTZ NOT NULL,
    ended_at               TIMESTAMPTZ,
    CHECK ((state = 'running') = (ended_at IS NULL))
);

CREATE INDEX IF NOT EXISTS harness_executions_by_tenant
    ON harness_executions (tenant_id, started_at DESC);

CREATE INDEX IF NOT EXISTS harness_executions_running
    ON harness_executions (node_id, started_at)
    WHERE state = 'running';

ALTER TABLE storage_events
    ADD COLUMN IF NOT EXISTS harness_execution_id UUID;

ALTER TABLE storage_events
    DROP CONSTRAINT IF EXISTS storage_events_execution_context_check;

ALTER TABLE storage_events
    ADD CONSTRAINT storage_events_execution_context_check CHECK (
        num_nonnulls(
            execution_id, workflow_execution_id, git_step_id, user_id, harness_execution_id
        ) = 1
    );

CREATE INDEX IF NOT EXISTS idx_storage_events_harness_execution_id
    ON storage_events (harness_execution_id)
    WHERE harness_execution_id IS NOT NULL;
