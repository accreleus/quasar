-- Index LatestPerSession (admin session list telemetry poll). With
-- (session_id, source, ts_unix_ms DESC), a LATERAL LIMIT 1 probe per
-- (session, source) touches one index leaf even when a session has samples
-- from only one source or only 'native' samples.

BEGIN;

CREATE INDEX session_metrics_session_source_ts_idx
    ON session_metrics (session_id, source, ts_unix_ms DESC);

COMMIT;
