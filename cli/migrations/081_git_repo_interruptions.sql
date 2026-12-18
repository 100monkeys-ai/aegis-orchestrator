-- Migration 081: how often a git repository binding's clone or refresh was
-- interrupted by the death of the process running it.
--
-- A clone or refresh runs in the orchestrator process that started it; when
-- that process dies mid-step the binding was left `Cloning` or `Refreshing`
-- for ever. A sweep now finds such bindings once they are past every git
-- step's timeout, retries the clone or refresh once, and fails the binding
-- with the reason when it is interrupted again. This column counts the
-- interruptions; a save that leaves the binding neither `Cloning` nor
-- `Refreshing` clears it.
--
-- Existing rows start at zero. Forward-only. Running it again changes nothing.

ALTER TABLE git_repo_bindings
    ADD COLUMN IF NOT EXISTS interruptions INTEGER NOT NULL DEFAULT 0;
