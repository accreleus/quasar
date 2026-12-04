package session

import (
	"context"
	"fmt"
	"strconv"
	"time"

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
// clears or supersedes it, and a fail stops counting after
// ClientPerfFailureExpiry.
//
// Codec dimension (migration 0032): decode-side failures key on the wire
// codec actually streamed, so a broken h265 path never blanks h264. codec =
// '' is the profile-level verdict, the only one that blocks a whole chain; a
// codec fail makes only that codec's rungs ineligible (ProfileFailures) and
// skips them at launch (clamp 4, RungFailures).
//
// Feeds only eligibility/diagnostics, never server ABR.

// profileOutcome is the stored certification outcome for a (user, device, profile).
const (
	outcomePass = "pass"
	outcomeFail = "fail"
)

// RecordProfileOutcome upserts the latest client-performance outcome for
// (userID, deviceKey, profileID). outcome must be "pass" or "fail";
// failureReason is nil for a pass. Latest write wins.
//
// codec scoping (0032): a fail with a non-empty codec lands in that codec's
// row only. A pass upserts the profile-level row AND deletes the fail row for
// the codec that ran — a sustained smooth h265 run clears the h265 suspect
// mark while leaving other codecs' fails standing.
func (s *Store) RecordProfileOutcome(ctx context.Context, userID, deviceKey, profileID, codec, outcome string, failureReason *string) error {
	if outcome != outcomePass && outcome != outcomeFail {
		return fmt.Errorf("invalid outcome %q", outcome)
	}
	if outcome == outcomeFail {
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
	// Pass: clear the codec-scoped fail, then upsert the profile-level pass
	// row, in one statement so both commit together. UI-P4: must clear both
	// shapes — the legacy (launch profile, codec) row and the rung-level rows
	// for every rung of that profile using this codec — or a permanent ban
	// would stand on a device that just demonstrated it works.
	_, err := s.pool.Exec(ctx, `
		WITH cleared AS (
			DELETE FROM user_device_profile_history
			WHERE user_id = $1::uuid AND device_key = $2 AND codec = $4 AND codec <> ''
			  AND (
			      profile_id = $3
			      OR profile_id IN (
			          SELECT stream_profile_id FROM launch_profile_rungs
			          WHERE launch_profile_id = $3
			      )
			  )
		)
		INSERT INTO user_device_profile_history (user_id, device_key, profile_id, codec, outcome, failure_reason)
		VALUES ($1::uuid, $2, $3, '', 'pass', NULL)
		ON CONFLICT (user_id, device_key, profile_id, codec) DO UPDATE
		    SET outcome        = EXCLUDED.outcome,
		        failure_reason = EXCLUDED.failure_reason,
		        updated_at     = now()
	`, userID, deviceKey, profileID, codec)
	if err != nil {
		return fmt.Errorf("record profile outcome: %w", err)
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

// activeFailSQL is the predicate, on alias h, for a fail row that still counts:
// a fail, younger than ClientPerfFailureExpiry, and not superseded by a later
// pass on a rung of the same resolution and frame rate, whatever its codec.
// Rung-level pass rows are written by EvaluateClientHealth next to the
// launch-profile pass; a launch-profile pass does not supersede, since it does
// not say which rung ran. (A same-codec pass deletes the fail outright, see
// RecordProfileOutcome.) A profile-level fail is cleared by its own pass
// overwriting the row.
var activeFailSQL = `h.outcome = 'fail'
	AND h.updated_at > now() - interval '` + strconv.Itoa(int(ClientPerfFailureExpiry/time.Hour)) + ` hours'
	AND NOT EXISTS (
	    SELECT 1
	    FROM user_device_profile_history p
	    WHERE p.user_id = h.user_id AND p.device_key = h.device_key
	      AND p.outcome = 'pass' AND p.updated_at > h.updated_at
	      AND EXISTS (
	          SELECT 1
	          FROM stream_profiles ps
	          JOIN stream_profiles fs ON fs.id = h.profile_id
	          WHERE ps.id = p.profile_id
	            AND ps.width = fs.width AND ps.height = fs.height AND ps.fps = fs.fps
	            AND EXISTS (SELECT 1 FROM launch_profile_rungs r WHERE r.stream_profile_id = ps.id)
	      )
	)`

// ProfileFailures returns the ids eligibility must hard-fail for (user,
// device): the input to EvalInput.HistoricalFailures. deviceKey "" is the
// coarse per-user default. It holds two kinds of id:
//
//   - a launch profile id, for a profile-level (codec ”) fail. That is the
//     presentation side, codec- and resolution-independent, so the whole chain
//     goes ineligible.
//   - a rung id, for a decode-side fail of one codec. Only that rung goes
//     ineligible, in every chain that lists it, so a chain stays launchable
//     through its other codecs (an H.264 decode fail at 1080p60 leaves the HEVC
//     rungs of 1080p60, 1440p60 and 4k60 offered). A legacy row keyed
//     (launch profile, codec) yields that chain's rungs of that codec.
//
// A device that can decode nothing else is still refused: its other rungs fail
// codec_not_supported, so every rung is ineligible and so is the chain.
// Expired and superseded fails are ignored (activeFailSQL).
func (s *Store) ProfileFailures(ctx context.Context, userID, deviceKey string) (map[string]bool, error) {
	rows, err := s.pool.Query(ctx, `
		SELECT h.profile_id, h.codec, ''::text
		FROM user_device_profile_history h
		WHERE h.user_id = $1::uuid AND h.device_key = $2 AND `+activeFailSQL+`
		  AND (h.codec = '' OR EXISTS (
		      SELECT 1 FROM launch_profile_rungs r WHERE r.stream_profile_id = h.profile_id))
		UNION
		SELECT r.stream_profile_id, h.codec, COALESCE(sp.codec::text, '')
		FROM user_device_profile_history h
		JOIN launch_profile_rungs r ON r.launch_profile_id = h.profile_id
		JOIN stream_profiles sp ON sp.id = r.stream_profile_id
		WHERE h.user_id = $1::uuid AND h.device_key = $2 AND h.codec <> '' AND `+activeFailSQL+`
	`, userID, deviceKey)
	if err != nil {
		return nil, fmt.Errorf("query profile failures: %w", err)
	}
	defer rows.Close()

	out := make(map[string]bool)
	for rows.Next() {
		var id, codec, rungCodec string
		if err := rows.Scan(&id, &codec, &rungCodec); err != nil {
			return nil, fmt.Errorf("scan profile failure: %w", err)
		}
		// A legacy (launch profile, codec) row bans only that chain's rungs of the codec.
		if rungCodec != "" {
			if wire, ok := catalogToWire(profile.Codec(rungCodec)); !ok || wire != codec {
				continue
			}
		}
		out[id] = true
	}
	if err := rows.Err(); err != nil {
		return nil, fmt.Errorf("iterate profile failures: %w", err)
	}
	return out, nil
}

// RungFailures returns the rung ids this (user, device) may not be given, for
// one launch profile — UI-P4 clamp 4. Grain changed because
// user_device_profile_history keys (user_id, device_key, profile_id, codec)
// (migration 0032) is wrong-grained under launch profiles: two rungs may
// share a codec at different resolutions, and decode failure is resolution-
// dependent (why MinDecodeHeight exists) — a failure on an AV1 4K rung must
// not clamp the AV1 1080p rung of the same profile.
//
// Union of rung-level rows (profile_id = rung id, bans that rung) and legacy
// rows (profile_id = launch profile id + non-empty codec, bans every rung of
// that profile using that codec). Presentation-side fails/passes write the
// launch-profile-level row (codec = ”), feeding ProfileFailures separately.
func (s *Store) RungFailures(ctx context.Context, userID, deviceKey string, lp profile.LaunchProfile) (map[string]bool, error) {
	if len(lp.Rungs) == 0 {
		return nil, nil
	}
	rungIDs := make([]string, 0, len(lp.Rungs))
	for _, r := range lp.Rungs {
		rungIDs = append(rungIDs, r.ID)
	}

	rows, err := s.pool.Query(ctx, `
		SELECT h.profile_id, h.codec
		FROM user_device_profile_history h
		WHERE h.user_id = $1::uuid AND h.device_key = $2
		  AND h.codec <> '' AND `+activeFailSQL+`
		  AND (h.profile_id = $3 OR h.profile_id = ANY($4))
	`, userID, deviceKey, lp.ID, rungIDs)
	if err != nil {
		return nil, fmt.Errorf("query rung failures: %w", err)
	}
	defer rows.Close()

	bannedCodecs := make(map[string]bool)
	out := make(map[string]bool)
	for rows.Next() {
		var pid, codec string
		if err := rows.Scan(&pid, &codec); err != nil {
			return nil, fmt.Errorf("scan rung failure: %w", err)
		}
		if pid == lp.ID {
			bannedCodecs[codec] = true
			continue
		}
		out[pid] = true
	}
	if err := rows.Err(); err != nil {
		return nil, fmt.Errorf("iterate rung failures: %w", err)
	}
	if len(bannedCodecs) > 0 {
		for _, r := range lp.Rungs {
			if wire, ok := catalogToWire(r.Codec); ok && bannedCodecs[wire] {
				out[r.ID] = true
			}
		}
	}
	return out, nil
}
