-- 0122 — new installs default to WebTransport (amendment 105, #1218). Semantics: schema.md.
-- No data change: the first-boot seed creates the singleton row after every migration, so only a
-- new database takes this default; an existing row keeps its value.
ALTER TABLE instance_settings ALTER COLUMN default_transport SET DEFAULT 'webtransport';
