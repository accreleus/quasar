-- #1828: drop presentation_degrading fail rows written by host-caused runs since v0.2.0; they expire in 14 days anyway.
BEGIN;

DELETE FROM user_device_profile_history
WHERE outcome = 'fail'
  AND codec = ''
  AND failure_reason = 'presentation_degrading';

COMMIT;
