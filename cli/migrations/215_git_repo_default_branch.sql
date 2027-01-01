-- Migration 215: the default branch of a git repository binding's remote, as
-- the binding's last clone or refresh of a branch learned it (AEGIS ADR-081,
-- Update of 2026-12-31).
--
-- NULL is "not learned yet", so every existing binding is kept as it is. A
-- binding made without a ref has git_ref_type 'branch' and an empty
-- git_ref_value until its first clone stores the branch's name.
--
-- Forward-only and idempotent.

ALTER TABLE git_repo_bindings ADD COLUMN IF NOT EXISTS remote_default_branch TEXT NULL;
