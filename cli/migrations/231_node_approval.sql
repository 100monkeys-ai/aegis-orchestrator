-- Migration 231: a new node waits for an operator's approval (AEGIS ADR-061,
-- Update of 2027-01-01).
--
-- `rejected` is a new status of the registry: an operator refused the node.
--
-- From here on only a node whose status is `active` is given work, so every
-- controller, worker and hybrid that is in the cluster now is made `active`,
-- whether or not the registry has a record of it, and so is every record that
-- reads `pending`. A decommissioned node stays out.
--
-- Forward-only. The change of the constraint only widens it.

ALTER TABLE registered_nodes DROP CONSTRAINT IF EXISTS registered_nodes_status_check;
ALTER TABLE registered_nodes ADD CONSTRAINT registered_nodes_status_check CHECK (
    registry_status IN ('pending', 'active', 'rejected', 'decommissioned')
);

INSERT INTO registered_nodes (node_id, role, registry_status, registered_at)
SELECT node_id, role, 'active', registered_at
FROM cluster_nodes
WHERE role IN ('controller', 'worker', 'hybrid')
ON CONFLICT (node_id) DO NOTHING;

UPDATE registered_nodes SET registry_status = 'active' WHERE registry_status = 'pending';
