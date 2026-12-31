-- ADR-157 E3 (Update of 2026-12-25): one apply at a time on a provider's
-- server, across the members of the cluster.
--
-- A row is an apply that runs now. It is renewed while the apply runs and
-- removed when it is done; one that nobody renews counts for nothing once
-- held_until has passed.
--
-- Forward-only and idempotent.

CREATE TABLE IF NOT EXISTS provider_apply_holds (
    tenant_id  TEXT        NOT NULL,
    server     TEXT        NOT NULL,
    apply_id   UUID        NOT NULL,
    state_name TEXT        NOT NULL,
    version    INT         NOT NULL,
    held_until TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (tenant_id, server)
);
