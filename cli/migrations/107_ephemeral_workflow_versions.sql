-- AEGIS ADR-173 D2, D4 to D7: an inline spec's ephemeral workflow version.
--
-- A version an inline spec registers is held in `workflows` like any other,
-- marked `ephemeral`, under the name the dispatch gives (`<tree
-- path>/<pipeline>`) and the sha256 version it claims, with the spec's own
-- bytes in `yaml_source`, AEGIS's sha256 of them, and who registered it.
-- Named workflows keep their DNS-label names and semantic versions; only an
-- ephemeral row takes the other shape. A stimulus receipt keeps the version
-- its run started (D7). Like every migration, it can run again and change
-- nothing.

ALTER TABLE workflows
    ADD COLUMN IF NOT EXISTS ephemeral BOOLEAN NOT NULL DEFAULT false,
    ADD COLUMN IF NOT EXISTS content_sha256 TEXT,
    ADD COLUMN IF NOT EXISTS registered_by TEXT;

ALTER TABLE workflows DROP CONSTRAINT IF EXISTS workflows_name_format;
ALTER TABLE workflows ADD CONSTRAINT workflows_name_format CHECK (
    (NOT ephemeral AND name ~ '^[a-z0-9]([-a-z0-9]*[a-z0-9])?$')
    OR (ephemeral AND length(name) BETWEEN 1 AND 512 AND position('@' IN name) = 0)
);

ALTER TABLE workflows DROP CONSTRAINT IF EXISTS workflows_version_format;
ALTER TABLE workflows ADD CONSTRAINT workflows_version_format CHECK (
    (NOT ephemeral AND version ~ '^\d+\.\d+\.\d+$')
    OR (ephemeral AND version ~ '^[0-9a-f]{64}$')
);

ALTER TABLE workflows DROP CONSTRAINT IF EXISTS workflows_ephemeral_shape;
ALTER TABLE workflows ADD CONSTRAINT workflows_ephemeral_shape CHECK (
    NOT ephemeral
    OR (
        scope = 'tenant'
        AND content_sha256 ~ '^[0-9a-f]{64}$'
        AND registered_by IS NOT NULL
    )
);

ALTER TABLE workflow_definitions DROP CONSTRAINT IF EXISTS workflow_definitions_name_format;
ALTER TABLE workflow_definitions ADD CONSTRAINT workflow_definitions_name_format CHECK (
    name ~ '^[a-z0-9]([-a-z0-9]*[a-z0-9])?$'
    OR (
        version ~ '^[0-9a-f]{64}$'
        AND length(name) BETWEEN 1 AND 512
        AND position('@' IN name) = 0
    )
);

ALTER TABLE stimulus_receipts ADD COLUMN IF NOT EXISTS workflow TEXT;
