-- The cluster role an enrolment token admits (ADR-059).
--
-- A token names its node (migration 030) and, from here on, the role that node
-- attests under. `AttestNode` compares the two before it redeems the token.
--
-- Rows already stored keep NULL: nothing recorded which role they were issued
-- for, so none is guessed. Such a token is refused and stays unredeemed; the
-- operator issues a new one with `aegis node enrol-token --role`. A node that
-- is already admitted refreshes with its pinned key and needs no token.
--
-- The column is nullable, so no stored row can stop this migration.

ALTER TABLE cluster_enrolment_tokens
    ADD COLUMN role TEXT
        CONSTRAINT cluster_enrolment_tokens_role_check
        CHECK (role IN ('controller', 'worker', 'hybrid'));
