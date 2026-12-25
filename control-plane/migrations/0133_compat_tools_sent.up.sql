-- 0133 (#1911): the compatibility tools and mapping revision last sent with this session's
-- session_assign. An adopting row keeps the names it copied in compat_tool_names until the
-- adopted runtime's cleanup proof says its agent built it fresh; that write
-- (clearQualifiedHomeHolds in internal/session/home_hold.go) then takes these.
-- Semantics: schema.md `sessions`. Two nullable columns: no table rewrite, no scan, no backfill.
BEGIN;

ALTER TABLE sessions
    ADD COLUMN compat_tool_names_sent TEXT[] NULL,
    ADD COLUMN compat_mapping_revision_sent BIGINT NULL;

COMMIT;
