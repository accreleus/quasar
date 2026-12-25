package session

import (
	"context"
	"fmt"
	"strconv"
	"time"

	"github.com/accreleus/quasar/control-plane/internal/audit"
	"github.com/accreleus/quasar/control-plane/internal/profile"
)

// AS10-11 (#207) — per-(user, device, profile) client-performance
// certification history, behind eligibility's ReasonHistoricalClientPerfFailed
// (profile/eligibility.go). The browser classifies client health
// (clientHealth.ts); the control plane records a sustained outcome here, and
// on the next GET /v1/me/profiles a previously-failed profile goes ineligible.
//
// Latest-outcome-wins: one row per (user, device, profile, codec). A transient
// failure must never permanently ban a profile: a later sustained smooth run
// on the same rung clears it (RecordProfilePass), a presentation fail stops
// hiding its chain after PresentationRetryAfter, and any fail stops counting
// after ClientPerfFailureExpiry.
//
// Codec dimension (migration 0032): decode-side failures key on the wire
// codec actually streamed, so a broken h265 path never blanks h264. codec =
// '' is the profile-level verdict, the only one that blocks a whole chain; a
// codec fail makes only that codec's rung ineligible (ProfileFailures) and
// skips it at launch (clamp 4, RungFailures). Both read activeFailures.
//
// Feeds only eligibility/diagnostics, never server ABR.

// profileOutcome is the stored certification outcome for a (user, device, profile).
const (
	outcomePass = "pass"
	outcomeFail = "fail"
)

// RecordProfileOutcome writes a client-performance fail for (userID, deviceKey,
// profileID, codec), latest write wins. profileID is the resolved rung id for a
// decode-side fail and the launch profile id for a presentation (codec "") fail
// or a session with no rung. A pass goes through RecordProfilePass; outcome
// "pass" here is RecordProfilePass with no rung, kept for the legacy shape.
func (s *Store) RecordProfileOutcome(ctx context.Context, userID, deviceKey, profileID, codec, outcome string, failureReason *string) error {
	if outcome != outcomePass && outcome != outcomeFail {
		return fmt.Errorf("invalid outcome %q", outcome)
	}
	if outcome == outcomePass {
		return s.RecordProfilePass(ctx, userID, deviceKey, profileID, "", codec)
	}
	_, err := s.pool.Exec(ctx, `
		INSERT INTO user_device_profile_history (user_id, device_key, profile_id, codec, outcome, failure_reason)
		VALUES ($1::uuid, $2, $3, $4, $5, $6)
		ON CONFLICT (user_id, device_key, profile_id, codec) DO UPDATE
		    SET outcome        = EXCLUDED.outcome,
		        failure_reason = EXCLUDED.failure_reason,
		        updated_at     = now()
	`, userID, deviceKey, profileID, codec, outcome, failureReason)
	if err != nil {
		return fmt.Errorf("record profile outcome: %w", err)
	}
	return nil
}

// RecordProfilePass records a sustained smooth run of rungID (wire codec codec)
// launched from launchProfileID. It upserts the chain-level presentation pass
// (launchProfileID, ""), which clears a presentation fail, and clears only the
// decode fails this run is evidence for:
//
//   - the rung-level row (rungID, codec): the rung that actually played.
//   - the legacy (launchProfileID, codec) row, which bans every codec rung of the
//     chain, only when rungID is the chain's sole rung of that codec. Otherwise
//     the pass says nothing about the other rungs and the row expires.
//
// A pass never clears another rung of the same codec: clamp 4's fallback for a
// failed 4k60-av1 is 1440p60-av1, and its pass unbanning 4k60-av1 would loop
// fail, fallback, pass, unban, fail. rungID "" (a session with no resolved rung)
// clears only the legacy row, the shape such a session's fail was written in.
func (s *Store) RecordProfilePass(ctx context.Context, userID, deviceKey, launchProfileID, rungID, codec string) error {
	clearLegacy := rungID == ""
	if rungID != "" && codec != "" {
		// A failed read keeps the legacy row: it expires rather than being cleared
		// on evidence that may not cover it.
		if lp, err := s.GetLaunchProfile(ctx, launchProfileID); err == nil {
			same := rungsWithCodec(lp.Rungs, codec)
			clearLegacy = len(same) == 1 && same[0].ID == rungID
		}
	}
	_, err := s.pool.Exec(ctx, `
		WITH cleared AS (
			DELETE FROM user_device_profile_history
			WHERE user_id = $1::uuid AND device_key = $2 AND codec = $5 AND codec <> ''
			  AND (profile_id = $4 OR ($6 AND profile_id = $3))
		)
		INSERT INTO user_device_profile_history (user_id, device_key, profile_id, codec, outcome, failure_reason)
		VALUES ($1::uuid, $2, $3, '', 'pass', NULL)
		ON CONFLICT (user_id, device_key, profile_id, codec) DO UPDATE
		    SET outcome        = EXCLUDED.outcome,
		        failure_reason = EXCLUDED.failure_reason,
		        updated_at     = now()
	`, userID, deviceKey, launchProfileID, rungID, codec, clearLegacy)
	if err != nil {
		return fmt.Errorf("record profile pass: %w", err)
	}
	return nil
}

// ClientPerfFailureExpiry is how long a client-performance fail keeps counting.
// Past it, eligibility and clamp 4 ignore the row; the row itself is kept for
// diagnostics. Without it a single bad session banned a rung for good, because
// the only clearing write is a pass on the rung the ban hides. 14 days: two
// weeks of normal use, long enough that a device that truly cannot keep up
// fails again soon after it is offered the rung, short enough that a passing
// fault (a bad driver, a bad Wi-Fi week) heals on its own.
const ClientPerfFailureExpiry = 14 * 24 * time.Hour

// PresentationRetryAfter is how long a presentation fail hides its chain. Past
// it the chain is offered as risky until the fail clears or expires: only a run
// on that chain can write the clearing pass (#1830). A failing session renews
// updated_at on every sustained sample, so the chain is hidden again from its
// last one. Admins and launches with a stream size, fps, bitrate or
// h264_profile skip the gate and can renew it sooner. Decode fails get no
// retry: clamp 4 picks rungs unasked, and an undecodable one is a black stream.
const PresentationRetryAfter = 24 * time.Hour

// activeFailSQL is the predicate, on alias h, for a fail row that still counts:
// a fail younger than ClientPerfFailureExpiry. Only a pass on the failed rung
// clears a fail (RecordProfilePass deletes it). A pass on any other rung never
// does: clamp 4's fallback for a failed rung is a sibling codec at the same size
// or the same codec lower down, so letting its pass clear the fail would loop
// fail, fallback, pass, unban, fail.
var activeFailSQL = `h.outcome = 'fail'
	AND h.updated_at > now() - interval '` + strconv.Itoa(int(ClientPerfFailureExpiry/time.Hour)) + ` hours'`

// retryDueSQL, on alias h, splits the active presentation fails at PresentationRetryAfter.
var retryDueSQL = `h.updated_at <= now() - interval '` + strconv.Itoa(int(PresentationRetryAfter/time.Hour)) + ` hours'`

// ProfileFailures returns the active fails eligibility reads for (user, device),
// as separate sets so a launch profile and a rung that share an id cannot be
// confused: EvalInput.HistoricalFailures, HistoricalRungFailures and
// HistoricalRetryDue. deviceKey "" is the coarse per-user default.
//
//   - chains: launch profile ids with a presentation (codec "") fail. That is
//     codec- and resolution-independent, so the whole chain goes ineligible.
//   - retryDue: the same, once PresentationRetryAfter old; the chain is risky.
//   - rungs: rung ids with an active decode fail of the rung's current codec.
//     Only that rung goes ineligible, in every chain that lists it, so a chain
//     stays launchable through its other codecs (an H.264 decode fail at 1080p60
//     leaves the HEVC rungs of 1080p60, 1440p60 and 4k60 offered).
//
// A device that can decode nothing else is still refused: its other rungs fail
// codec_not_supported, so every rung is ineligible and so is the chain. A
// probe-less device has no codec set, so its HEVC/AV1 rungs stay "unknown";
// eligibility refuses its chain instead when every H.264 rung failed, because
// with no probe the launch dispatches only H.264 (profile.EvaluateLaunchProfile).
// Expired fails are ignored (activeFailSQL).
func (s *Store) ProfileFailures(ctx context.Context, userID, deviceKey string) (chains, rungs, retryDue map[string]bool, err error) {
	return s.activeFailures(ctx, userID, deviceKey)
}

// activeFailures reads the active fails for (user, device) once, for both
// eligibility (ProfileFailures) and clamp 4 (RungFailures), so the menu and the
// launch ban the same rungs. A decode row bans a rung only while the rung's
// CURRENT codec is the one that failed: a rung an admin re-codecs (H.264 to
// HEVC) is a different encode and starts clean. Two row shapes:
//   - keyed by the rung itself (0041).
//   - a pre-UI-P4 row keyed (launch profile, codec): it bans that chain's rungs
//     of the codec, wherever else they are listed.
func (s *Store) activeFailures(ctx context.Context, userID, deviceKey string) (chains, rungs, retryDue map[string]bool, err error) {
	rows, err := s.pool.Query(ctx, `
		SELECT h.profile_id, h.codec, ''::text AS rung_codec, `+retryDueSQL+` AS retry_due
		FROM user_device_profile_history h
		WHERE h.user_id = $1::uuid AND h.device_key = $2 AND h.codec = '' AND `+activeFailSQL+`
		UNION
		SELECT sp.id, h.codec, sp.codec::text, false
		FROM user_device_profile_history h
		JOIN stream_profiles sp ON sp.id = h.profile_id
		WHERE h.user_id = $1::uuid AND h.device_key = $2 AND h.codec <> ''
		  AND sp.codec IS NOT NULL AND `+activeFailSQL+`
		  AND EXISTS (SELECT 1 FROM launch_profile_rungs r WHERE r.stream_profile_id = sp.id)
		UNION
		SELECT r.stream_profile_id, h.codec, sp.codec::text, false
		FROM user_device_profile_history h
		JOIN launch_profile_rungs r ON r.launch_profile_id = h.profile_id
		JOIN stream_profiles sp ON sp.id = r.stream_profile_id
		WHERE h.user_id = $1::uuid AND h.device_key = $2 AND h.codec <> ''
		  AND sp.codec IS NOT NULL AND `+activeFailSQL+`
	`, userID, deviceKey)
	if err != nil {
		return nil, nil, nil, fmt.Errorf("query profile failures: %w", err)
	}
	defer rows.Close()

	chains, rungs, retryDue = map[string]bool{}, map[string]bool{}, map[string]bool{}
	for rows.Next() {
		var id, codec, rungCodec string
		var due bool
		if err := rows.Scan(&id, &codec, &rungCodec, &due); err != nil {
			return nil, nil, nil, fmt.Errorf("scan profile failure: %w", err)
		}
		if codec == "" {
			if due {
				retryDue[id] = true
			} else {
				chains[id] = true
			}
			continue
		}
		// catalogToWire is the hevc/h265 bridge: rows carry the wire codec.
		if wire, ok := catalogToWire(profile.Codec(rungCodec)); ok && wire == codec {
			rungs[id] = true
		}
	}
	if err := rows.Err(); err != nil {
		return nil, nil, nil, fmt.Errorf("iterate profile failures: %w", err)
	}
	return chains, rungs, retryDue, nil
}

// RungFailures returns the rung ids this (user, device) may not be given:
// clamp 4. It is activeFailures' rung set, the one eligibility reads, so a rung
// the menu shows as failed is never dispatched and the reverse. Keyed by rung
// id, so one read covers every chain of a launch; lp only short-circuits an
// empty chain. Presentation-side (codec "") fails are chain-level and feed only
// ProfileFailures.
func (s *Store) RungFailures(ctx context.Context, userID, deviceKey string, lp profile.LaunchProfile) (map[string]bool, error) {
	if len(lp.Rungs) == 0 {
		return nil, nil
	}
	_, rungs, _, err := s.activeFailures(ctx, userID, deviceKey)
	if err != nil {
		return nil, fmt.Errorf("rung failures: %w", err)
	}
	return rungs, nil
}

// ClearPerformanceFailures deletes every fail row of the user, on all devices,
// and returns how many. Pass rows restrict nothing and stay. The audit row, written
// when something was cleared, commits with the delete or neither does. ErrNotFound
// for an unknown user. semantics: control-api.md
// §DELETE /v1/admin/users/{id}/performance-history
func (s *Store) ClearPerformanceFailures(ctx context.Context, actorUserID, userID string) (int64, error) {
	if !isValidUUID(userID) {
		return 0, ErrNotFound
	}
	tx, err := s.pool.Begin(ctx)
	if err != nil {
		return 0, fmt.Errorf("begin clear performance failures: %w", err)
	}
	defer tx.Rollback(ctx) //nolint:errcheck
	var exists bool
	var cleared int64
	err = tx.QueryRow(ctx, `
		WITH cleared AS (
			DELETE FROM user_device_profile_history
			WHERE user_id = $1::uuid AND outcome = 'fail'
			RETURNING 1
		)
		SELECT EXISTS (SELECT 1 FROM users WHERE id = $1::uuid), (SELECT count(*) FROM cleared)
	`, userID).Scan(&exists, &cleared)
	if err != nil {
		return 0, fmt.Errorf("clear performance failures: %w", err)
	}
	if !exists {
		return 0, ErrNotFound
	}
	if cleared > 0 {
		if err := audit.RecordTx(ctx, tx, actorUserID, "user.performance_history_cleared", "user", userID,
			map[string]any{"cleared": cleared}); err != nil {
			return 0, err
		}
	}
	if err := tx.Commit(ctx); err != nil {
		return 0, fmt.Errorf("commit clear performance failures: %w", err)
	}
	return cleared, nil
}
