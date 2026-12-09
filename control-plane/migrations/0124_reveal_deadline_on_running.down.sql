BEGIN;

ALTER TABLE sessions
    ALTER COLUMN reveal_deadline_at SET DEFAULT now() + interval '180 seconds';

COMMIT;
