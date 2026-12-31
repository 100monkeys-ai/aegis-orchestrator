-- Migration 209: the network layer's events (AEGIS ADR-169 D11)
--
-- Every connection a container of a run makes goes through the network
-- layer, which decides it. Each decision is an event: a connection allowed,
-- one denied with its reason, one closed with its byte counts, and a name
-- the run's DNS refused. Each is a row here, written once and never changed.
--
-- `execution_id` is the run: a workflow execution, an agent execution, or
-- the run of a harness child or an image build, so it refers to no one
-- table. `kind` is the event's name. `host` and `port` are the
-- connection's, or the refused name with no port. `event` is the whole
-- event as the event bus carries it, with the rule matched, the resolved
-- address, the TLS mode, the reason, the byte counts and the count of a
-- refused name.
--
-- Forward-only; nothing stored is moved. Safe to run again.

CREATE TABLE IF NOT EXISTS network_events (
    id                BIGINT      GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    tenant_id         TEXT        NOT NULL,
    execution_id      UUID        NOT NULL,
    state_name        TEXT,
    container_role    TEXT        NOT NULL,
    workload_identity TEXT,
    kind              TEXT        NOT NULL CHECK (kind IN (
                          'NetworkConnectionAllowed',
                          'NetworkConnectionDenied',
                          'NetworkConnectionClosed',
                          'NetworkDnsDenied')),
    host              TEXT,
    port              INTEGER,
    occurred_at       TIMESTAMPTZ NOT NULL,
    event             JSONB       NOT NULL,
    stored_at         TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS network_events_of_a_run
    ON network_events (execution_id, id);

CREATE INDEX IF NOT EXISTS network_events_of_a_tenant
    ON network_events (tenant_id, occurred_at);
