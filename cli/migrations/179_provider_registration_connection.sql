-- Migration 179: the connection a provider registration names (AEGIS ADR-157,
-- the Update of 2026-12-30).
--
-- A kind may be mapped to a REST API that is stored at the gateway for
-- everybody. Such an API holds no credential: its calls carry the connection
-- the acting person chose, of the provider named here. Only a platform
-- registration, a row with no tenant_id, names one.
--
-- The connection 'github-app' holds an App's key. Its registration also says
-- what the short-lived tokens fetched with that key may do.
--
-- No stored row changes. Forward-only and idempotent.

ALTER TABLE provider_registrations
    ADD COLUMN IF NOT EXISTS connection TEXT NULL;

ALTER TABLE provider_registrations
    DROP CONSTRAINT IF EXISTS provider_registrations_connection_is_the_platforms;

ALTER TABLE provider_registrations
    ADD CONSTRAINT provider_registrations_connection_is_the_platforms
    CHECK (connection IS NULL OR tenant_id IS NULL);

ALTER TABLE provider_registrations
    ADD COLUMN IF NOT EXISTS rights JSONB NULL;

ALTER TABLE provider_registrations
    DROP CONSTRAINT IF EXISTS provider_registrations_rights_are_an_apps;

ALTER TABLE provider_registrations
    ADD CONSTRAINT provider_registrations_rights_are_an_apps
    CHECK ((rights IS NOT NULL) = (connection IS NOT DISTINCT FROM 'github-app'));
