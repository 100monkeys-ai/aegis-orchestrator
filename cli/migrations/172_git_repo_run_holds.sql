-- Migration 172: which run uses a team's git repository (AEGIS ADR-136,
-- second Update of 2026-12-30)
--
-- A run holds its repositories from before its own record exists, so the hold
-- has no reference to one. A row counts until its run's record has ended; a
-- row whose run never came on record counts for as long as a start can take.
-- Every node reads it before a repository is removed.
--
-- Forward-only, a new table only, and idempotent.

CREATE TABLE IF NOT EXISTS git_repo_run_holds (
    binding_id  UUID        NOT NULL REFERENCES git_repo_bindings(id) ON DELETE CASCADE,
    run_id      UUID        NOT NULL,
    held_at     TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    PRIMARY KEY (binding_id, run_id)
);
