-- Migration 079: whether a git repository binding's clone is shallow.
--
-- Every clone was shallow (`depth = 1`). A run may now ask for a
-- repository's full history (`"history": "full"` on a repositories entry
-- naming a URL), which a delivery's ancestor gate reads (AEGIS ADR-157
-- Updates, L1), and the binding keeps that choice for its later fetches.
--
-- Existing rows were cloned shallow, so they get true. Forward-only.
-- Running it again changes nothing.

ALTER TABLE git_repo_bindings
    ADD COLUMN IF NOT EXISTS shallow BOOLEAN NOT NULL DEFAULT TRUE;
