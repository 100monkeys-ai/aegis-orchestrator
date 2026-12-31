-- Migration 191: the day a team's plan ended (AEGIS ADR-111, Update
-- `a-plan-ends-2026-12-23`, E1 to E3; aegis-architecture ITEM-189).
--
-- One row for a team that nothing pays for, or that something pays for
-- again: the day the daily job first saw it unpaid, the day it is suspended
-- if nothing pays by then, and the day something paid again. While the row
-- is open the team and the operators are told both days.
--
-- Forward-only, a new table only, and idempotent.

CREATE TABLE IF NOT EXISTS team_plan_ends (
    tenant_id      TEXT  PRIMARY KEY REFERENCES tenants(slug) ON DELETE CASCADE,
    ended_on       DATE  NOT NULL,
    closes_on      DATE  NOT NULL CHECK (closes_on > ended_on),
    paid_again_on  DATE
);
