-- Migration 098: a git repository binding's note.
--
-- What a binding is for, in its owner's words; its label stays the
-- directory it mounts at. Optional, so every existing binding is kept as
-- it is.
--
-- Forward-only and idempotent.

ALTER TABLE git_repo_bindings ADD COLUMN IF NOT EXISTS note TEXT NULL;
