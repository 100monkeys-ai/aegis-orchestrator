-- Migration 232: a provider state keeps the version of its registration it was
-- stored with (AEGIS ADR-157, M11).
--
-- provider_registration_versions holds every version of a registration, as its
-- row was. A state names one by the registration's id, its version and the
-- digest of what it maps, so a later version changes nothing the state does;
-- storing the state again names the version that stands then. The versions of a
-- removed registration stay.
--
-- The tables keep this themselves, so it also holds for a migration that
-- changes a platform registration and for a server of the release before, which
-- name no version: a changed row becomes the next version, each version is
-- kept, and a state stored without one gets the version that stands.
--
-- What is stored now: each registration's row is kept as the version it has,
-- and each state, active or archived, is pinned to its registration as it
-- stands. Which version an older state was stored with is not known. A state
-- whose registration is gone names none.
--
-- Forward-only, additive and idempotent; no row is removed.

CREATE TABLE IF NOT EXISTS provider_registration_versions (
    id             UUID        NOT NULL,
    version        INTEGER     NOT NULL CHECK (version >= 1),
    tenant_id      TEXT        NULL,
    name           TEXT        NOT NULL,
    server         TEXT        NOT NULL,
    connection     TEXT        NULL,
    rights         JSONB       NULL,
    description    TEXT        NULL,
    kinds          JSONB       NOT NULL,
    created_by     TEXT        NOT NULL,
    created_at     TIMESTAMPTZ NOT NULL,
    updated_by     TEXT        NULL,
    updated_by_at  TIMESTAMPTZ NULL,
    updated_at     TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (id, version)
);

ALTER TABLE provider_states ADD COLUMN IF NOT EXISTS registration_id      UUID    NULL;
ALTER TABLE provider_states ADD COLUMN IF NOT EXISTS registration_version INTEGER NULL;
ALTER TABLE provider_states ADD COLUMN IF NOT EXISTS registration_sha256  TEXT    NULL;

ALTER TABLE provider_states DROP CONSTRAINT IF EXISTS provider_states_registration_is_whole;
ALTER TABLE provider_states ADD CONSTRAINT provider_states_registration_is_whole
    CHECK (num_nulls(registration_id, registration_version, registration_sha256) IN (0, 3));

-- The digest of what a registration maps: its name, server, connection, rights
-- and kinds.
CREATE OR REPLACE FUNCTION provider_registration_sha256(TEXT, TEXT, TEXT, JSONB, JSONB)
RETURNS TEXT LANGUAGE sql STABLE AS $$
    SELECT encode(
        sha256(convert_to(jsonb_build_array($1, $2, $3, $4, $5)::text, 'UTF8')),
        'hex'
    )
$$;

CREATE OR REPLACE FUNCTION provider_registrations_next_version() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.version = OLD.version
       AND (NEW.name, NEW.server, NEW.connection, NEW.rights, NEW.description, NEW.kinds)
           IS DISTINCT FROM
           (OLD.name, OLD.server, OLD.connection, OLD.rights, OLD.description, OLD.kinds)
    THEN
        NEW.version := OLD.version + 1;
    END IF;
    RETURN NEW;
END
$$;

DROP TRIGGER IF EXISTS provider_registrations_next_version ON provider_registrations;
CREATE TRIGGER provider_registrations_next_version
    BEFORE UPDATE ON provider_registrations
    FOR EACH ROW EXECUTE FUNCTION provider_registrations_next_version();

CREATE OR REPLACE FUNCTION provider_registrations_keep_version() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO provider_registration_versions
        (id, version, tenant_id, name, server, connection, rights, description, kinds,
         created_by, created_at, updated_by, updated_by_at, updated_at)
    VALUES
        (NEW.id, NEW.version, NEW.tenant_id, NEW.name, NEW.server, NEW.connection, NEW.rights,
         NEW.description, NEW.kinds, NEW.created_by, NEW.created_at, NEW.updated_by,
         NEW.updated_by_at, NEW.updated_at)
    ON CONFLICT DO NOTHING;
    RETURN NULL;
END
$$;

DROP TRIGGER IF EXISTS provider_registrations_keep_version ON provider_registrations;
CREATE TRIGGER provider_registrations_keep_version
    AFTER INSERT OR UPDATE ON provider_registrations
    FOR EACH ROW EXECUTE FUNCTION provider_registrations_keep_version();

-- The workspace's own registration of the name, else the platform's.
CREATE OR REPLACE FUNCTION provider_states_pin_registration() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    SELECT r.id, r.version,
           provider_registration_sha256(r.name, r.server, r.connection, r.rights, r.kinds)
      INTO NEW.registration_id, NEW.registration_version, NEW.registration_sha256
      FROM provider_registrations AS r
     WHERE r.name = NEW.spec->>'provider'
       AND (r.tenant_id IS NULL OR r.tenant_id = NEW.tenant_id)
     ORDER BY r.tenant_id IS NULL
     LIMIT 1;
    RETURN NEW;
END
$$;

DROP TRIGGER IF EXISTS provider_states_pin_registration ON provider_states;
CREATE TRIGGER provider_states_pin_registration
    BEFORE INSERT ON provider_states
    FOR EACH ROW WHEN (NEW.registration_id IS NULL)
    EXECUTE FUNCTION provider_states_pin_registration();

INSERT INTO provider_registration_versions
    (id, version, tenant_id, name, server, connection, rights, description, kinds,
     created_by, created_at, updated_by, updated_by_at, updated_at)
SELECT id, version, tenant_id, name, server, connection, rights, description, kinds,
       created_by, created_at, updated_by, updated_by_at, updated_at
  FROM provider_registrations
ON CONFLICT DO NOTHING;

UPDATE provider_states AS s
   SET (registration_id, registration_version, registration_sha256) = (
       SELECT r.id, r.version,
              provider_registration_sha256(r.name, r.server, r.connection, r.rights, r.kinds)
         FROM provider_registrations AS r
        WHERE r.name = s.spec->>'provider'
          AND (r.tenant_id IS NULL OR r.tenant_id = s.tenant_id)
        ORDER BY r.tenant_id IS NULL
        LIMIT 1)
 WHERE s.registration_id IS NULL;
