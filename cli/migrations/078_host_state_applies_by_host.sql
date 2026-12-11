-- ADR-157 D6, Update of 2026-12-11: an apply split by host.
--
-- The host each cluster member runs on: the edge daemon on its own host,
-- so an apply of that host is handed to a member off it.
CREATE TABLE IF NOT EXISTS cluster_member_hosts (
    node_id    UUID PRIMARY KEY,
    host_edge  UUID NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- Every host of an apply, once: (apply, host) is the idempotency key.
CREATE TABLE IF NOT EXISTS host_state_host_applies (
    apply_id      UUID NOT NULL,
    host          TEXT NOT NULL,
    tenant_id     TEXT NOT NULL,
    state_name    TEXT NOT NULL,
    version       INT  NOT NULL,
    executor      UUID NOT NULL,
    principal     TEXT NOT NULL,
    status        TEXT NOT NULL CHECK (status IN ('pending', 'running', 'applied', 'failed')),
    report        JSONB,
    error         TEXT,
    attempts      INT  NOT NULL DEFAULT 0,
    claimed_until TIMESTAMPTZ,
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    finished_at   TIMESTAMPTZ,
    PRIMARY KEY (apply_id, host)
);
CREATE INDEX IF NOT EXISTS idx_host_state_host_applies_executor
    ON host_state_host_applies (executor, status);

-- The version of each state each host last applied: written only when the
-- host's apply succeeded.
CREATE TABLE IF NOT EXISTS host_state_applied_versions (
    tenant_id  TEXT NOT NULL,
    state_name TEXT NOT NULL,
    host       TEXT NOT NULL,
    version    INT  NOT NULL,
    apply_id   UUID NOT NULL,
    applied_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (tenant_id, state_name, host)
);
