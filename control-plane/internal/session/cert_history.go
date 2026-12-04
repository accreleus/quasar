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
// on the same codec clears it, and a fail stops counting after
// ClientPerfFailureExpiry.
//
// Codec dimension (migration 0032): decode-side failures key on the wire
// codec actually streamed, so a broken h265 path never blanks h264. codec =
// '' is the profile-level verdict, the only one that blocks a whole chain; a
// codec fail makes only that codec's rung ineligible (ProfileFailures) and
// skips it at launch (clamp 4, RungFailures). Both read decodeFailures.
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
// a fail younger than ClientPerfFailureExpiry. Only a pass on the same codec
// clears a fail (RecordProfileOutcome deletes it). A pass on another codec never
// does: clamp 4's fallback for a failed rung is usually a sibling codec at the
// same size, so letting its pass clear the fail would loop fail, fallback, pass,
// unban, fail.
var activeFailSQL = `h.outcome = 'fail'
	AND h.updated_at > now() - interval '` + strconv.Itoa(int(ClientPerfFailureExpiry/time.Hour)) + ` hours'`

// ProfileFailures returns the ids eligibility must hard-fail for (user,
// device): the input to EvalInput.HistoricalFailures. deviceKey "" is the
// coarse per-user default. It holds two kinds of id:
//
//   - a launch profile id, for a profile-level (codec ”) fail. That is the
//     presentation side, codec- and resolution-independent, so the whole chain
//     goes ineligible.
//   - a rung id, for a decode-side fail of one codec (decodeFailures). Only
//     that rung goes ineligible, in every chain that lists it, so a chain stays
//     launchable through its other codecs (an H.264 decode fail at 1080p60
//     leaves the HEVC rungs of 1080p60, 1440p60 and 4k60 offered).
//
// A device that can decode nothing else is still refused: its other rungs fail
// codec_not_supported, so every rung is ineligible and so is the chain.
// Expired fails are ignored (activeFailSQL).
func (s *Store) ProfileFailures(ctx context.Context, userID, deviceKey string) (map[string]bool, error) {
	chains, rungs, err := s.decodeFailures(ctx, userID, deviceKey)
	if err != nil {
		return nil, err
	}
	for id := range rungs {
		chains[id] = true
	}
	return chains, nil
}

// decodeFailures reads the active fails for (user, device) once, for both
// eligibility (ProfileFailures) and clamp 4 (RungFailures), so the menu and the
// launch ban the same rungs. chains holds launch profile ids with a
// presentation (codec ”) fail. rungs holds rung ids with a decode fail: a row
// keyed by the rung itself, or a pre-UI-P4 row keyed (launch profile, codec),
// which bans that chain's rungs of the codec wherever else they are listed.
func (s *Store) decodeFailures(ctx context.Context, userID, deviceKey string) (chains, rungs map[string]bool, err error) {
	rows, err := s.pool.Query(ctx, `
		SELECT h.profile_id, h.codec, false AS legacy, ''::text AS rung_codec
		FROM user_device_profile_history h
		WHERE h.user_id = $1::uuid AND h.device_key = $2 AND `+activeFailSQL+`
		  AND (h.codec = '' OR EXISTS (
		      SELECT 1 FROM launch_profile_rungs r WHERE r.stream_profile_id = h.profile_id))
		UNION
		SELECT r.stream_profile_id, h.codec, true, sp.codec::text
		FROM user_device_profile_history h
		JOIN launch_profile_rungs r ON r.launch_profile_id = h.profile_id
		JOIN stream_profiles sp ON sp.id = r.stream_profile_id
		WHERE h.user_id = $1::uuid AND h.device_key = $2 AND h.codec <> ''
		  AND sp.codec IS NOT NULL AND `+activeFailSQL+`
	`, userID, deviceKey)
	if err != nil {
		return nil, nil, fmt.Errorf("query profile failures: %w", err)
	}
	defer rows.Close()

	chains, rungs = map[string]bool{}, map[string]bool{}
	for rows.Next() {
		var id, codec, rungCodec string
		var legacy bool
		if err := rows.Scan(&id, &codec, &legacy, &rungCodec); err != nil {
			return nil, nil, fmt.Errorf("scan profile failure: %w", err)
		}
		switch {
		case codec == "":
			chains[id] = true
		case !legacy:
			rungs[id] = true
		default:
			// A legacy row bans only the chain's rungs of the failed codec.
			if wire, ok := catalogToWire(profile.Codec(rungCodec)); ok && wire == codec {
				rungs[id] = true
			}
		}
	}
	if err := rows.Err(); err != nil {
		return nil, nil, fmt.Errorf("iterate profile failures: %w", err)
	}
	return chains, rungs, nil
}

// RungFailures returns the rung ids this (user, device) may not be given:
// clamp 4. It is decodeFailures' rung set, the one eligibility reads, so a rung
// the menu shows as failed is never dispatched and the reverse. Keyed by rung
// id, so the set covers every chain; lp only short-circuits an empty chain.
// Presentation-side (codec ”) fails are chain-level and feed only
// ProfileFailures.
func (s *Store) RungFailures(ctx context.Context, userID, deviceKey string, lp profile.LaunchProfile) (map[string]bool, error) {
	if len(lp.Rungs) == 0 {
		return nil, nil
	}
	_, rungs, err := s.decodeFailures(ctx, userID, deviceKey)
	if err != nil {
		return nil, fmt.Errorf("rung failures: %w", err)
	}
	return rungs, nil
}
