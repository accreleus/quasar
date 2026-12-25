-- 0131 (#1654): the control plane told this failed adopter's runtime to stop and has no cleanup
-- proof for it yet. While true, the adopted runtime's proof passes the managed-home hold to this
-- row instead of releasing it. Set by failStart, cleared by the row's own proof
-- (internal/session/home_hold.go). Semantics: schema.md `sessions`.
-- A constant default: no table rewrite, no scan.
BEGIN;

ALTER TABLE sessions ADD COLUMN adopter_stop_pending BOOLEAN NOT NULL DEFAULT false;

COMMIT;
