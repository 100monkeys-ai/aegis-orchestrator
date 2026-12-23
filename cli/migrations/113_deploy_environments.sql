-- Migration 113: a tenant's deploy environments and the runs that entered
-- them (Carbon Forge ADR-0217 D3.9; AEGIS ADR-164 V1).
--
-- An environment is what a workflow state's `environment` names: its
-- reviewers, whether a run's own person may review it, its wait timer, what
-- may deploy to it (the trunk, cuts or lanes of a Carbon tree) and the
-- secret paths only a state that entered it reads. It holds no secret. It
-- is tenant data, changed only by the approval-gated `aegis.environment.*`
-- tools, each change written with its `admin_audit_log` row in one
-- transaction. Its name is unique in its tenant; its `revision` starts at 1
-- and moves on every put.
--
-- An entry is one run's arrival at one environment: the environment's
-- revision it arrived at, its review card, when its timer ends, and how it
-- was settled. The entries that entered are the environment's deployment
-- history, kept when the environment is deleted. `card_claimed_at` says
-- since when one of the run's states has been raising the card.
--
-- Forward-only, new tables only, and idempotent.

CREATE TABLE IF NOT EXISTS deploy_environments (
    id                   UUID        PRIMARY KEY,
    tenant_id            TEXT        NOT NULL,
    name                 TEXT        NOT NULL,
    reviewers            TEXT[]      NOT NULL DEFAULT '{}',
    prevent_self_review  BOOLEAN     NOT NULL DEFAULT FALSE,
    wait_minutes         INTEGER     NOT NULL DEFAULT 0
        CHECK (wait_minutes BETWEEN 0 AND 43200),
    deploys_from         TEXT[]      NOT NULL,
    secret_paths         TEXT[]      NOT NULL DEFAULT '{}',
    status               TEXT        NOT NULL DEFAULT 'active'
        CHECK (status IN ('active', 'disabled')),
    revision             BIGINT      NOT NULL DEFAULT 1 CHECK (revision >= 1),
    created_by           TEXT        NOT NULL,
    created_at           TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at           TIMESTAMPTZ NOT NULL DEFAULT now(),
    CONSTRAINT deploy_environments_tenant_name UNIQUE (tenant_id, name)
);

CREATE TABLE IF NOT EXISTS deploy_environment_entries (
    tenant_id             TEXT        NOT NULL,
    execution_id          UUID        NOT NULL,
    environment           TEXT        NOT NULL,
    environment_id        UUID        NOT NULL,
    environment_revision  BIGINT      NOT NULL,
    state_name            TEXT        NOT NULL,
    requested_at          TIMESTAMPTZ NOT NULL,
    ready_at              TIMESTAMPTZ NOT NULL,
    card_claimed_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    approval_id           UUID,
    status                TEXT        NOT NULL DEFAULT 'waiting'
        CHECK (status IN ('waiting', 'entered', 'refused')),
    reviewed_by           TEXT,
    settled_at            TIMESTAMPTZ,
    PRIMARY KEY (tenant_id, execution_id, environment)
);

CREATE INDEX IF NOT EXISTS deploy_environment_entries_history
    ON deploy_environment_entries (tenant_id, environment, settled_at DESC)
    WHERE status = 'entered';
