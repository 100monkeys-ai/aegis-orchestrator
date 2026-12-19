-- Migration 100: the workflow version that admitted a run's call.
--
-- A workflow run's gated call is decided by its registered manifest
-- version: a call the manifest declares `unattended` is allowed without a
-- person, and its request names that version, {workflow_id, version}.
--
-- Nullable and not backfilled: a request a person's choice decided has none.

ALTER TABLE tool_approval_requests ADD COLUMN IF NOT EXISTS admitted_by JSONB NULL;
