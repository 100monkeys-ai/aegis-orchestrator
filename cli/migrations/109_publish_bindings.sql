-- Migration 109: a Carbon tree's publish bindings and a run's archive
-- renders (AEGIS ADR-174 D6, Update of 2026-12-22).
--
-- A publish binding lets the image builds of one Carbon tree's pipeline
-- runs push to a registry: the tree (by its Carbon Forge instance,
-- workspace and tree ids), the registry, the destination prefix its images
-- are pushed under, and the vault path in the tenant's own secrets whose
-- `username` and `password` fields are the push credential. It holds no
-- secret. It is tenant data, changed only by the approval-gated
-- `aegis.publish.binding.*` tools, each change written with its
-- `admin_audit_log` row in one transaction. Its name is unique in its
-- tenant; its `revision` starts at 1 and moves on every put.
--
-- A run's archive render is the commit Carbon Forge answered when the
-- run's `archive_render` step rendered its cut into the tree's git
-- archive. A build host tags the run's pushed images with it.
--
-- Forward-only, new tables only, and idempotent.

CREATE TABLE IF NOT EXISTS publish_bindings (
    id                  UUID        PRIMARY KEY,
    tenant_id           TEXT        NOT NULL,
    name                TEXT        NOT NULL,
    instance_id         UUID        NOT NULL,
    workspace_id        UUID        NOT NULL,
    tree_id             UUID        NOT NULL,
    registry            TEXT        NOT NULL,
    destination_prefix  TEXT        NOT NULL,
    vault_path          TEXT        NOT NULL,
    status              TEXT        NOT NULL DEFAULT 'active'
        CHECK (status IN ('active', 'disabled')),
    revision            BIGINT      NOT NULL DEFAULT 1 CHECK (revision >= 1),
    created_by          TEXT        NOT NULL,
    created_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    CONSTRAINT publish_bindings_tenant_name UNIQUE (tenant_id, name)
);

CREATE TABLE IF NOT EXISTS run_archive_renders (
    tenant_id     TEXT        NOT NULL,
    execution_id  UUID        NOT NULL,
    tree          TEXT        NOT NULL,
    cut           TEXT        NOT NULL,
    commit_sha    TEXT        NOT NULL,
    rendered_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (tenant_id, execution_id, tree, cut)
);
