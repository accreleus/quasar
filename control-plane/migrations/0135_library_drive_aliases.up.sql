-- #1831: aliases of a library drive's root (schema.md "0135", amendment 143). Additive: one
-- defaulted column, no backfill.
-- Number: 0135 or the next free one at landing, above 0132. Every migration with a lower number
-- (0133 and 0134 are other changes') must be in the same build or an earlier one: a database
-- already at this number skips lower ones.
-- Not an edit of 0132: a database that ran 0132 would never get the column.
BEGIN;

ALTER TABLE library_drives
    ADD COLUMN aliases TEXT[] NOT NULL DEFAULT '{}' CHECK (cardinality(aliases) <= 63);

COMMIT;
