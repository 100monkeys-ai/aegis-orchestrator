-- Migration 221: what an operator sees of a node (AEGIS ADR-061, ADR-073 §7).
--
-- The registry records a node's region, hardware and tags, as its own
-- configuration names them. NULL: the node has not said.
--
-- A worker's heartbeat reports its CPU and its runs. Until now it always
-- reported 0, and a member that sends no heartbeat had the default 0, so no
-- stored figure was ever measured: they become NULL, which reads as not known.
--
-- A node that joined through the database alone had no registry record. Each
-- that is in the cluster gets one, `active` as migration 013 made those of its
-- time; the node fills it in when it next starts.
--
-- Forward-only and idempotent.

ALTER TABLE registered_nodes ADD COLUMN IF NOT EXISTS region TEXT;
ALTER TABLE registered_nodes ADD COLUMN IF NOT EXISTS hardware JSONB;
ALTER TABLE registered_nodes ADD COLUMN IF NOT EXISTS tags TEXT[] NOT NULL DEFAULT '{}';

ALTER TABLE cluster_nodes ALTER COLUMN cpu_utilization_percent DROP NOT NULL;
ALTER TABLE cluster_nodes ALTER COLUMN cpu_utilization_percent DROP DEFAULT;
ALTER TABLE cluster_nodes ALTER COLUMN active_executions DROP NOT NULL;
ALTER TABLE cluster_nodes ALTER COLUMN active_executions DROP DEFAULT;

UPDATE cluster_nodes
SET cpu_utilization_percent = NULL, active_executions = NULL
WHERE cpu_utilization_percent = 0 AND active_executions = 0;

INSERT INTO registered_nodes (node_id, role, registry_status, registered_at)
SELECT node_id, role, 'active', registered_at
FROM cluster_nodes
ON CONFLICT (node_id) DO NOTHING;
