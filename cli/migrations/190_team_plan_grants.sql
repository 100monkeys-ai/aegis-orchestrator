-- Migration 190: the plans operators give teams by hand (AEGIS ADR-111,
-- Update `plan-by-hand-2026-12-23`; aegis-architecture ITEM-335).
--
-- A team whose plan is agreed in a contract or an invoice, not by a card,
-- is given Business or Enterprise until a day, with a reason. The day is
-- the last one the plan holds, in UTC. Every given plan stays on record: a
-- replaced or ended one keeps its row with who closed it, when and why. A
-- team has at most one that is not closed.
--
-- Nothing of Stripe reads or writes this table, and giving or ending a plan
-- writes nothing to `tenant_subscriptions`. Each act is written with its
-- `admin_audit_log` row in one transaction.
--
-- Forward-only, a new table only, and idempotent.

CREATE TABLE IF NOT EXISTS team_plan_grants (
    id             UUID        PRIMARY KEY,
    tenant_id      TEXT        NOT NULL CHECK (tenant_id LIKE 't-%'),
    tier           TEXT        NOT NULL CHECK (tier IN ('business', 'enterprise')),
    until_date     DATE        NOT NULL,
    reason         TEXT        NOT NULL CHECK (btrim(reason) <> ''),
    given_by       TEXT        NOT NULL,
    given_by_name  TEXT,
    given_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    ended_at       TIMESTAMPTZ,
    ended_by       TEXT,
    ended_by_name  TEXT,
    end_reason     TEXT,
    CONSTRAINT team_plan_grants_end_is_whole CHECK (
        (ended_at IS NULL) = (ended_by IS NULL)
        AND (ended_at IS NULL) = (end_reason IS NULL)
    )
);

CREATE UNIQUE INDEX IF NOT EXISTS team_plan_grants_one_per_team
    ON team_plan_grants (tenant_id) WHERE ended_at IS NULL;

CREATE INDEX IF NOT EXISTS team_plan_grants_history
    ON team_plan_grants (tenant_id, given_at DESC);
