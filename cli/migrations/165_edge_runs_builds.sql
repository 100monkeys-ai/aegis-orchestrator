-- Whether an edge daemon was enrolled with a token made for a machine that runs
-- its workspace's builds (zaru ITEM-907, DEC-117 clause 10). The labels chosen
-- with it are the machine's tags.
--
-- A machine enrolled before this column runs none until it is enrolled again.
--
-- Forward-only and lossless: one column with a default.

ALTER TABLE edge_daemons ADD COLUMN IF NOT EXISTS runs_builds BOOLEAN NOT NULL DEFAULT FALSE;
