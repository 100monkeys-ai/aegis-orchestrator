-- Migration 091: the workload identity registry (AEGIS ADR-164 W1, W12).
--
-- A tenant trusts an OIDC issuer (a CI system such as GitHub Actions, or
-- Carbon Forge) and binds claims of its tokens to a profile, a security
-- context and the vault paths the identity may read. Both are tenant data,
-- changed only by the approval-gated `aegis.identity.*` tools, each change
-- written with its `admin_audit_log` row in one transaction.
--
-- An issuer is unique per tenant by its exact `iss`; a binding is unique per
-- issuer by its name. An issuer is deleted only once it has no bindings, so
-- every binding's removal has its own audit row (RESTRICT, never CASCADE).
-- A binding's `revision` starts at 1 and moves on every put, so a token
-- naming an older revision is refused.
--
-- Forward-only, new tables only, and idempotent.

CREATE TABLE IF NOT EXISTS workload_identity_issuers (
    id                         UUID        PRIMARY KEY,
    tenant_id                  TEXT        NOT NULL,
    name                       TEXT        NOT NULL,
    issuer                     TEXT        NOT NULL,
    jwks_url                   TEXT        NOT NULL,
    kind                       TEXT        NOT NULL CHECK (kind IN ('github', 'generic')),
    audience                   TEXT        NOT NULL,
    algorithms                 TEXT[]      NOT NULL,
    max_token_lifetime_seconds INTEGER     NOT NULL DEFAULT 3600
        CHECK (max_token_lifetime_seconds BETWEEN 1 AND 3600),
    run_url_template           TEXT        NULL,
    status                     TEXT        NOT NULL DEFAULT 'active'
        CHECK (status IN ('active', 'disabled')),
    created_by                 TEXT        NOT NULL,
    created_at                 TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at                 TIMESTAMPTZ NOT NULL DEFAULT now(),
    CONSTRAINT workload_identity_issuers_tenant_issuer UNIQUE (tenant_id, issuer)
);

CREATE TABLE IF NOT EXISTS workload_identity_bindings (
    id                       UUID        PRIMARY KEY,
    issuer_id                UUID        NOT NULL
        REFERENCES workload_identity_issuers (id) ON DELETE RESTRICT,
    tenant_id                TEXT        NOT NULL,
    name                     TEXT        NOT NULL,
    claim_matches            JSONB       NOT NULL,
    allow_pull_request_refs  BOOLEAN     NOT NULL DEFAULT false,
    profile_id               UUID        NOT NULL,
    security_context         TEXT        NOT NULL,
    vault_paths              TEXT[]      NOT NULL DEFAULT '{}',
    token_ttl_seconds        INTEGER     NOT NULL DEFAULT 300
        CHECK (token_ttl_seconds BETWEEN 60 AND 900),
    status                   TEXT        NOT NULL DEFAULT 'active'
        CHECK (status IN ('active', 'disabled')),
    revision                 BIGINT      NOT NULL DEFAULT 1 CHECK (revision >= 1),
    created_by               TEXT        NOT NULL,
    created_at               TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at               TIMESTAMPTZ NOT NULL DEFAULT now(),
    CONSTRAINT workload_identity_bindings_issuer_name UNIQUE (issuer_id, name)
);

CREATE INDEX IF NOT EXISTS workload_identity_bindings_tenant
    ON workload_identity_bindings (tenant_id);
