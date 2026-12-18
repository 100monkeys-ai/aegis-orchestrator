-- Migration 092: the token exchange's replay guard (AEGIS ADR-164 W3, W12).
--
-- A subject token (a CI job's OIDC JWT) is exchanged at most once. Each
-- exchange inserts the token's `(issuer, jti)` before it issues anything; a
-- conflict refuses the token as replayed. The table is shared by every core
-- member, so a token exchanged on one is refused on all the others.
--
-- A row is kept until 60 seconds after its token expires (`expires_at`),
-- past which the token itself is refused as expired; the
-- `workload-identity-jti-gc` duty then deletes it.
--
-- Forward-only, new objects only, and idempotent.

CREATE TABLE IF NOT EXISTS workload_identity_subject_jtis (
    issuer_id  UUID        NOT NULL
        REFERENCES workload_identity_issuers (id) ON DELETE CASCADE,
    jti        TEXT        NOT NULL,
    expires_at TIMESTAMPTZ NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (issuer_id, jti)
);

CREATE INDEX IF NOT EXISTS workload_identity_subject_jtis_expires_at
    ON workload_identity_subject_jtis (expires_at);
