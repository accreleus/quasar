-- #1831: library drives (schema.md §library_drives). Additive: three new tables and two
-- nullable session columns; no backfill, so every existing session reads both NULL.
BEGIN;

CREATE TABLE library_drives (
    id             UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    name           TEXT NOT NULL CHECK (char_length(name) BETWEEN 1 AND 64),
    app_id         UUID REFERENCES apps(id) ON DELETE SET NULL,
    host_id        UUID NOT NULL REFERENCES hosts(id) ON DELETE CASCADE,
    host_path      TEXT NOT NULL CHECK (octet_length(host_path) <= 1024 AND host_path ~ '^/' AND host_path <> '/'),
    container_path TEXT NOT NULL CHECK (octet_length(container_path) <= 1024 AND container_path ~ '^(/[A-Za-z0-9._-]+)+$'),
    enabled        BOOLEAN NOT NULL DEFAULT true,
    retired_at     TIMESTAMPTZ,
    created_at     TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at     TIMESTAMPTZ NOT NULL DEFAULT now(),
    CONSTRAINT library_drives_retired_ck CHECK (retired_at IS NOT NULL OR app_id IS NOT NULL)
);

CREATE UNIQUE INDEX library_drives_host_path_uk ON library_drives (host_id, host_path);
CREATE UNIQUE INDEX library_drives_container_path_uk ON library_drives (app_id, host_id, container_path) WHERE retired_at IS NULL;
CREATE UNIQUE INDEX library_drives_name_uk ON library_drives (app_id, host_id, name) WHERE retired_at IS NULL;

CREATE TRIGGER library_drives_set_updated_at BEFORE UPDATE ON library_drives
    FOR EACH ROW EXECUTE FUNCTION set_updated_at();

CREATE TABLE library_drive_assignments (
    drive_id     UUID NOT NULL REFERENCES library_drives(id) ON DELETE CASCADE,
    subject_type TEXT NOT NULL CHECK (subject_type IN ('user','all')),
    subject_id   UUID REFERENCES users(id) ON DELETE CASCADE,
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    CONSTRAINT library_drive_assignments_subject_shape_ck
        CHECK ((subject_type = 'all') = (subject_id IS NULL))
);

CREATE UNIQUE INDEX library_drive_assignments_all_uk ON library_drive_assignments (drive_id) WHERE subject_type = 'all';
CREATE UNIQUE INDEX library_drive_assignments_user_uk ON library_drive_assignments (drive_id, subject_id) WHERE subject_type = 'user';
CREATE INDEX library_drive_assignments_subject_idx ON library_drive_assignments (subject_id);

CREATE TABLE library_drive_folders (
    folder      UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    drive_id    UUID NOT NULL REFERENCES library_drives(id) ON DELETE CASCADE,
    user_id     UUID REFERENCES users(id) ON DELETE SET NULL,
    bound_at    TIMESTAMPTZ,
    detached_at TIMESTAMPTZ,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE UNIQUE INDEX library_drive_folders_user_uk ON library_drive_folders (drive_id, user_id) WHERE user_id IS NOT NULL AND detached_at IS NULL;
CREATE INDEX library_drive_folders_user_idx ON library_drive_folders (user_id);

ALTER TABLE sessions
    ADD COLUMN library_drives JSONB,
    ADD COLUMN mount_sources  TEXT[];

COMMIT;
