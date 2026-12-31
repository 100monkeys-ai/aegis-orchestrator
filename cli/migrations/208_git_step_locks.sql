-- Migration 208: one git step on a volume at a time, on every node (AEGIS
-- ADR-136, fourth Update of 2026-12-31)
--
-- A git step on a volume took a lock in its own process, so two nodes could
-- each run one on the same tree. The lock is a row here: a step takes it
-- before it starts and deletes it when it ends. A row whose node died is
-- taken over once `lapses_at` has passed, which is later than its step's
-- container can still be running.
--
-- A run's holds (`git_repo_run_holds`, migration 172) are now taken for
-- every workspace's repositories and released by their run, hence the index.
--
-- Forward-only, a new table and a new index only, and idempotent.

CREATE TABLE IF NOT EXISTS git_step_locks (
    volume_id  UUID        PRIMARY KEY,
    holder     UUID        NOT NULL,
    taken_at   TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    lapses_at  TIMESTAMPTZ NOT NULL
);

CREATE INDEX IF NOT EXISTS git_repo_run_holds_run
    ON git_repo_run_holds (run_id);
