-- 137_workflow_step_logs.sql
--
-- What a run's container steps print, kept while they run (AEGIS ADR-050 E5;
-- zaru ITEM-2054). Each try of a step has one row and one log; a log is read
-- by position, by whichever node is asked. A step's secrets are taken out
-- before anything is written here.
--
-- execution_id has no foreign key, as execution_events has none (028): a step
-- never fails for its log. A daily sweep removes output 14 days after its try
-- ended, and that of runs that are gone.

CREATE TABLE IF NOT EXISTS workflow_step_tries (
    -- The log's id.
    id             UUID        PRIMARY KEY,
    execution_id   UUID        NOT NULL,
    tenant_id      TEXT        NOT NULL,
    state_name     TEXT        NOT NULL,
    step_name      TEXT        NOT NULL,
    -- How often the run has entered the state, and the try's number in it.
    visit          INTEGER     NOT NULL,
    attempt        INTEGER     NOT NULL,
    -- The worker's call the try is for: a step sent again names the same one.
    call           TEXT,
    phase          TEXT        NOT NULL,
    phase_since    TIMESTAMPTZ NOT NULL DEFAULT now(),
    server_id      TEXT        NOT NULL,
    server_name    TEXT        NOT NULL,
    container_id   TEXT,
    image          TEXT        NOT NULL,
    cpu_millis     INTEGER,
    memory         TEXT,
    accepted_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    started_at     TIMESTAMPTZ,
    ended_at       TIMESTAMPTZ,
    exit_code      INTEGER,
    error          TEXT,
    -- The log's length, and how much of it is not kept.
    written        BIGINT      NOT NULL DEFAULT 0,
    left_out       BIGINT      NOT NULL DEFAULT 0,
    -- How much of the step's own streams the log was told.
    stdout_told    BIGINT      NOT NULL DEFAULT 0,
    stderr_told    BIGINT      NOT NULL DEFAULT 0,
    output_expired BOOLEAN     NOT NULL DEFAULT false,
    UNIQUE (execution_id, state_name, step_name, visit, attempt)
);

-- The sweep reads the tries whose output is still kept.
CREATE INDEX IF NOT EXISTS idx_workflow_step_tries_kept
    ON workflow_step_tries (accepted_at) WHERE NOT output_expired;

CREATE TABLE IF NOT EXISTS workflow_step_output (
    log_id     UUID        NOT NULL REFERENCES workflow_step_tries (id) ON DELETE CASCADE,
    -- The position of its first byte in the log.
    at         BIGINT      NOT NULL,
    stream     TEXT        NOT NULL CHECK (stream IN ('aegis', 'stdout', 'stderr')),
    bytes      INTEGER     NOT NULL,
    text       TEXT        NOT NULL,
    printed_at TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (log_id, at)
);
