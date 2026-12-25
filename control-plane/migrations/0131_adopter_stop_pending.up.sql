-- 0131 (#1654): this row was to adopt another session's runtime, ended after its session_start
-- may have reached the agent, and has not had its own cleanup proof. While true, the adopted
-- runtime's proof passes the managed-home hold to this row instead of releasing it. Set by the
-- write that ends the row, cleared by the row's own proof (adopterOwesProofSQL in
-- internal/session/home_hold.go). Semantics: schema.md `sessions`.
-- A constant default: no table rewrite, no scan.
BEGIN;

ALTER TABLE sessions ADD COLUMN adopter_stop_pending BOOLEAN NOT NULL DEFAULT false;

COMMIT;
