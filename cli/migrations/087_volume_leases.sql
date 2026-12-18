-- Migration 087: volume_leases, one writer per volume across the cluster
-- (AEGIS ADR-036 Updates, storage step 3a, 2026-12-13).
--
-- Each core runs one AegisFSAL, and a volume can be mounted on two hosts at
-- once. Today every write goes straight to the filer, so that is safe. A
-- write-back queue (step 4) is safe only on the one host that holds the
-- volume's lease, so this table is that lease. It follows cluster_duties
-- (migration 058): acquire and renew are one UPDATE that succeeds only when
-- the lease has run out by the database clock, the volume is unheld, or this
-- very process holds it. `epoch` is the fencing token: it moves on every
-- change of holder and never on a renewal, so a flush made under a
-- superseded epoch is refused. A host creates a volume's row the first time
-- it mounts the volume (INSERT ... ON CONFLICT DO NOTHING).
--
-- Forward-only, additive and idempotent: running this again changes
-- nothing. Every UPDATE carries a WHERE clause (pg_strict), and none needs a
-- session (PgBouncer, transaction mode). A volume's row goes with the volume.

CREATE TABLE IF NOT EXISTS volume_leases (
    volume_id          UUID        PRIMARY KEY REFERENCES volumes (id) ON DELETE CASCADE,
    holder_node_id     UUID,
    holder_incarnation BIGINT,
    epoch              BIGINT      NOT NULL DEFAULT 0,
    lease_expires_at   TIMESTAMPTZ
);
