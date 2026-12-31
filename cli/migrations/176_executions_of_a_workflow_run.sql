-- Migration 176: an index of executions by the workflow run they are a step
-- of.
--
-- The run is named in the execution's stored input. The column
-- workflow_execution_id is never written, so its own index holds nothing.
--
-- Forward-only, idempotent and lossless: one index.

CREATE INDEX IF NOT EXISTS idx_executions_tenant_input_workflow_run
    ON executions (tenant_id, (input ->> 'workflow_execution_id'))
    WHERE input ->> 'workflow_execution_id' IS NOT NULL;
