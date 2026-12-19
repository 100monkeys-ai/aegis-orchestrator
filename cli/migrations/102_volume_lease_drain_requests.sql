-- Migration 102: a volume's lease carries drain requests (AEGIS ADR-036
-- Updates, storage step 4, approved 2026-12-13).
--
-- Under its volume's lease (087) a host queues the volume's writes in memory
-- and flushes them at fsync, a threshold, unmount and step end. Another host
-- that is about to read or mount the volume asks for a drain here first: it
-- sets wanted_until, and the holder, which reads it on every renewal, drains
-- its queue, writes through while wanted_until is in the future, and stamps
-- drained_at. The asking host reads once drained_at is at or after the
-- moment it asked, or once no live holder remains. Until step 3b routes a
-- host's operations to the holder, this is how another host reads every
-- write made before it asked.
--
-- Forward-only, additive and idempotent: two nullable columns, no default
-- rewritten, nothing read until the code that writes them ships.

ALTER TABLE volume_leases ADD COLUMN IF NOT EXISTS wanted_until TIMESTAMPTZ;
ALTER TABLE volume_leases ADD COLUMN IF NOT EXISTS drained_at   TIMESTAMPTZ;
