-- #1828: drop every presentation_degrading fail (host-caused ones cannot be told apart after the fact); they expire in 14 days anyway, and a genuinely slow client re-earns its fail on its next session.
BEGIN;

DELETE FROM user_device_profile_history
WHERE outcome = 'fail'
  AND codec = ''
  AND failure_reason = 'presentation_degrading';

COMMIT;
