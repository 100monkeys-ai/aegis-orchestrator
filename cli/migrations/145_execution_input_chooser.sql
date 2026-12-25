-- Migration 145: whether who chose an execution's input is not known
-- (AEGIS ADR-164, zaru Q-127)
--
-- An agent started from a run, or from another agent, keeps in its own input
-- whether who chose it is known. An execution from before this migration that
-- is not finished was started without it, so it says that it is not known: a
-- root step of what it starts asks. A workflow's agent state is left as it
-- is, since its run says it.
--
-- Forward-only, and idempotent.

UPDATE executions
SET input = jsonb_set(
    input,
    '{input}',
    CASE
        WHEN jsonb_typeof(input -> 'input') = 'object' THEN input -> 'input'
        ELSE jsonb_build_object('input', input -> 'input')
    END || '{"input_chooser_unknown": true}'::jsonb
)
WHERE status IN ('pending', 'running')
  AND input ->> 'workflow_execution_id' IS NULL
  AND input ? 'input';
