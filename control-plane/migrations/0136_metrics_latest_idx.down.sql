-- Reverse of 0135_metrics_latest_idx.up.sql.

BEGIN;

DROP INDEX IF EXISTS session_metrics_session_source_ts_idx;

COMMIT;
