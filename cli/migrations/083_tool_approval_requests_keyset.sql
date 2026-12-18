-- Migration 083: a person's approval list pages by keyset
--
-- A person's approval list pages newest first, ties by id, across every
-- status (`GET /v1/tool-approvals?limit=..&before=..`): this index answers
-- a page of it without reading the person's whole history.
CREATE INDEX IF NOT EXISTS idx_tool_approval_requests_user_keyset
    ON tool_approval_requests (tenant_id, user_sub, created_at DESC, id DESC);
