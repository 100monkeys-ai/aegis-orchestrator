-- Migration 088: workflow execution blackboards stored flat, originals kept
-- (found 2026-12-13, when the store's contract test first ran on the real
-- schema).
--
-- A blackboard was saved in its struct's serde form, {"data": map}, and read
-- back flat (Blackboard::from_json), so the loaded map held a key "data"
-- with the previous map, real keys were set beside it (a completion merges
-- Temporal's final blackboard), and the next save wrapped the whole again.
-- Read on 2026-12-13: all 883 stored rows wrapped, 879 with real keys beside
-- a "data" key at some level, up to 15 levels deep. The code now saves the
-- flat map and reads only the flat map.
--
-- Here, every row's stored blackboard is first copied, as it was, to
-- workflow_execution_blackboard_pre_088, for audit or recomputation; nothing
-- reads it, and a later decision can drop it. Then each blackboard is
-- flattened: while a level is an object whose "data" is an object, the
-- flattened "data" below is overlaid by that level's own keys, so newer
-- values win over older ones, down to the bottom. A "data" that is not an
-- object is a value, and is left alone.
--
-- A wrapper and a user's own key "data" holding an object look alike. No
-- registered workflow definition, in any scope or version, writes a key
-- "data" (state names, result keys, update_blackboard keys; read
-- 2026-12-13), but a value of update_blackboard or a start request's initial
-- blackboard can carry a key decided at run time, which no definition
-- shows. Such a row is flattened like the rest; its original is in the copy.
--
-- Forward-only, additive and idempotent: the copy keeps the first original
-- it takes, and a row already flat is not changed. Every UPDATE carries a
-- WHERE clause (pg_strict); nothing needs a session (PgBouncer, transaction
-- mode). A copy goes with its execution.

CREATE TABLE IF NOT EXISTS workflow_execution_blackboard_pre_088 (
    execution_id UUID        PRIMARY KEY REFERENCES workflow_executions (id) ON DELETE CASCADE,
    blackboard   JSONB       NOT NULL,
    copied_at    TIMESTAMPTZ NOT NULL DEFAULT now()
);

INSERT INTO workflow_execution_blackboard_pre_088 (execution_id, blackboard)
SELECT id, blackboard FROM workflow_executions WHERE blackboard IS NOT NULL
ON CONFLICT (execution_id) DO NOTHING;

CREATE OR REPLACE FUNCTION aegis_088_flatten_blackboard(v JSONB) RETURNS JSONB
LANGUAGE plpgsql IMMUTABLE AS $$
BEGIN
    IF jsonb_typeof(v) = 'object' AND jsonb_typeof(v -> 'data') = 'object' THEN
        RETURN aegis_088_flatten_blackboard(v -> 'data') || (v - 'data');
    END IF;
    RETURN v;
END
$$;

UPDATE workflow_executions
SET blackboard = aegis_088_flatten_blackboard(blackboard)
WHERE jsonb_typeof(blackboard) = 'object'
  AND jsonb_typeof(blackboard -> 'data') = 'object';

DROP FUNCTION IF EXISTS aegis_088_flatten_blackboard(JSONB);
