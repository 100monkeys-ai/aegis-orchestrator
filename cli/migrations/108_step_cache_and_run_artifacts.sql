-- AEGIS ADR-050, Update of 2026-12-21: a step's dependency cache (E7) and
-- its run artifacts (E8). Each row says where a tenant's kept archives are
-- in its persistent `ci-cache` or `run-artifacts` volume.

CREATE TABLE IF NOT EXISTS ci_cache_entries (
    tenant_id     TEXT        NOT NULL,
    key           TEXT        NOT NULL,
    location      TEXT        NOT NULL,
    paths         JSONB       NOT NULL,
    size_bytes    BIGINT      NOT NULL,
    saved_at      TIMESTAMPTZ NOT NULL,
    last_used_at  TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (tenant_id, key)
);

CREATE INDEX IF NOT EXISTS ci_cache_entries_by_use
    ON ci_cache_entries (tenant_id, last_used_at);

CREATE TABLE IF NOT EXISTS run_artifacts (
    tenant_id     TEXT        NOT NULL,
    execution_id  UUID        NOT NULL,
    state_name    TEXT        NOT NULL,
    step_name     TEXT        NOT NULL,
    name          TEXT        NOT NULL,
    location      TEXT        NOT NULL,
    paths         JSONB       NOT NULL,
    size_bytes    BIGINT      NOT NULL,
    created_at    TIMESTAMPTZ NOT NULL,
    expires_at    TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (tenant_id, execution_id, name)
);

CREATE INDEX IF NOT EXISTS run_artifacts_by_expiry
    ON run_artifacts (expires_at);
