-- AEGIS ADR-169 D2, Update of 2026-12-19 on a run's context: every
-- workflow run records its security context, determined in the database
-- alone, and the column is NOT NULL.
--
-- Active-active (ADR-152): during a rolling deploy a member still on an
-- image from before migration 104 inserts runs through the old column set,
-- naming no context. A BEFORE INSERT OR UPDATE trigger fills a NULL
-- context by the rule below, so every stored row is valid when it is
-- written. The trigger is dropped by a later migration once no image from
-- before migration 104 can write.
--
-- The rule, the one a start records with:
--
-- - a run of the system tenant: aegis-system-operator;
-- - a run a person started, by the starter's recorded identity kind: a
--   consumer's tier context, an operator's aegis-system-operator, a
--   tenant user's aegis-tenant-user;
-- - a row from before the kind was recorded (migration 097) naming its
--   starter: the starter's tier context;
-- - any other run (a service account's, a workload's, none): its tenant's
--   own tier context, a person's own tenant its person's tier, any other
--   tenant its active or trialing subscription's tier, else free;
-- - the consumer pool, which has no tier of its own: zaru-free, the
--   narrowest context.
--
-- A person's tier is the highest of their own active or trialing
-- subscription and their active teams' tiers; the system and enterprise
-- tiers are enterprise to a person.

-- The rank of a tier name, so tiers compare.
CREATE OR REPLACE FUNCTION aegis_tier_rank(tier TEXT) RETURNS INT
LANGUAGE sql IMMUTABLE AS $$
    SELECT CASE lower(tier)
        WHEN 'pro' THEN 1
        WHEN 'business' THEN 2
        WHEN 'enterprise' THEN 3
        WHEN 'system' THEN 4
        ELSE 0
    END
$$;

-- The tier context of a person, by their user id (`sub`).
CREATE OR REPLACE FUNCTION aegis_person_tier_context(person TEXT) RETURNS TEXT
LANGUAGE sql STABLE AS $$
    SELECT CASE GREATEST(
        COALESCE((
            SELECT aegis_tier_rank(s.tier) FROM tenant_subscriptions s
            WHERE s.tenant_id = 'u-' || replace(person, '-', '')
              AND s.status IN ('active', 'trialing')
        ), 0),
        COALESCE((
            SELECT max(aegis_tier_rank(t.tier)) FROM team_memberships m
            JOIN teams t ON t.id = m.team_id
            WHERE m.user_id = person AND m.status = 'active' AND t.status = 'active'
        ), 0)
    )
        WHEN 1 THEN 'zaru-pro'
        WHEN 2 THEN 'zaru-business'
        WHEN 3 THEN 'zaru-enterprise'
        WHEN 4 THEN 'zaru-enterprise'
        ELSE 'zaru-free'
    END
$$;

-- The user id of a person's own tenant (`u-<32 hex>`), or NULL.
CREATE OR REPLACE FUNCTION aegis_personal_tenant_person(tenant TEXT) RETURNS TEXT
LANGUAGE sql IMMUTABLE AS $$
    SELECT CASE WHEN tenant ~ '^u-[0-9a-fA-F]{32}$' THEN
        substr(tenant, 3, 8) || '-' || substr(tenant, 11, 4) || '-' || substr(tenant, 15, 4)
            || '-' || substr(tenant, 19, 4) || '-' || substr(tenant, 23, 12)
    END
$$;

-- The context of a run of `tenant` started by `starter`, of the recorded
-- identity kind `kind` (the orchestrator's IdentityKind as JSON).
CREATE OR REPLACE FUNCTION workflow_run_security_context(
    tenant TEXT,
    starter TEXT,
    kind JSONB
) RETURNS TEXT
LANGUAGE sql STABLE AS $$
    SELECT CASE
        WHEN tenant = 'aegis-system' THEN 'aegis-system-operator'
        WHEN kind ? 'ConsumerUser' THEN 'zaru-' || lower(kind -> 'ConsumerUser' ->> 'zaru_tier')
        WHEN kind ? 'Operator' THEN 'aegis-system-operator'
        WHEN kind ? 'TenantUser' THEN 'aegis-tenant-user'
        WHEN kind IS NULL AND starter IS NOT NULL THEN aegis_person_tier_context(starter)
        WHEN tenant = 'zaru-consumer' THEN 'zaru-free'
        WHEN aegis_personal_tenant_person(tenant) IS NOT NULL
            THEN aegis_person_tier_context(aegis_personal_tenant_person(tenant))
        ELSE (
            SELECT CASE aegis_tier_rank(COALESCE((
                SELECT s.tier FROM tenant_subscriptions s
                WHERE s.tenant_id = tenant AND s.status IN ('active', 'trialing')
            ), 'free'))
                WHEN 1 THEN 'zaru-pro'
                WHEN 2 THEN 'zaru-business'
                WHEN 3 THEN 'zaru-enterprise'
                WHEN 4 THEN 'aegis-system-operator'
                ELSE 'zaru-free'
            END
        )
    END
$$;

-- A row written naming no context gets the one the rule gives.
CREATE OR REPLACE FUNCTION workflow_executions_fill_security_context() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.security_context_name IS NULL THEN
        NEW.security_context_name := workflow_run_security_context(
            NEW.tenant_id, NEW.initiating_user_sub, NEW.initiating_identity_kind
        );
    END IF;
    RETURN NEW;
END
$$;

DROP TRIGGER IF EXISTS workflow_executions_fill_security_context ON workflow_executions;
CREATE TRIGGER workflow_executions_fill_security_context
    BEFORE INSERT OR UPDATE ON workflow_executions
    FOR EACH ROW EXECUTE FUNCTION workflow_executions_fill_security_context();

UPDATE workflow_executions
SET security_context_name =
    workflow_run_security_context(tenant_id, initiating_user_sub, initiating_identity_kind)
WHERE security_context_name IS NULL;

ALTER TABLE workflow_executions ALTER COLUMN security_context_name SET NOT NULL;
