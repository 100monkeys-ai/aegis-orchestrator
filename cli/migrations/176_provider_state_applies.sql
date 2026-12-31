-- Migration 176: the applies of provider states (AEGIS ADR-157 D11).
--
-- One row per person, version of a state and the tools it was applied through:
-- person_sub is who the apply acted for, whose credential its calls carried;
-- calls_sha256 is the digest of the server, the tools and the identities the
-- apply called. An apply writes it after its approval and before its first
-- call. A plan through a workspace's own registration calls that
-- registration's tools only where its own person's row exists.
--
-- Forward-only and idempotent.

CREATE TABLE IF NOT EXISTS provider_state_applies (
    tenant_id     TEXT        NOT NULL,
    person_sub    TEXT        NOT NULL,
    state_name    TEXT        NOT NULL,
    version       INTEGER     NOT NULL CHECK (version >= 1),
    calls_sha256  TEXT        NOT NULL,
    applied_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (tenant_id, person_sub, state_name, version, calls_sha256)
);
