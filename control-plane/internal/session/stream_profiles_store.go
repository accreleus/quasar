package session

// stream_profiles_store.go — the stream-profile (encode rung) store. A stream
// profile is one codec at one resolution/fps/bitrate; not user-facing, a user
// picks a launch profile, which lists rungs in preference order
// (launch_profiles_store.go).
//
// The legacy `codecs` JSONB column is still SELECTed and merged into
// Profile.Codecs: migration 0036 keeps the column and legacy rows so a
// code-level revert still finds its data. Nothing on the launch path reads it
// (`codec` is authoritative), and the admin write path never writes it, so a
// legacy row's NULL stays NULL for a rolled-back binary.

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"

	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/pgconn"

	"github.com/accreleus/quasar/control-plane/internal/profile"
)

// ErrProfileInUse: refuse-if-in-use, 409; the FK's ON DELETE RESTRICT
// (migration 0036) is the backstop, not this gate.
var ErrProfileInUse = errors.New("stream profile is in use")

// ErrProfileExists is returned when creating a stream profile whose id is taken.
var ErrProfileExists = errors.New("stream profile id already exists")

// streamProfileCols is the shared column list, kept in lockstep with
// scanStreamProfile's Scan order.
const streamProfileCols = `id, display_name, width, height, fps, h264_profile,
	       nominal_bitrate_kbps, min_offer_bandwidth_kbps, recommended_offer_bandwidth_kbps,
	       headroom_factor, abr_floor_kbps, max_startup_rtt_ms, min_decode_height,
	       high_refresh_display, hardware_encoder_required, browser_client, playout0_ms,
	       visibility, codecs, COALESCE(codec, ''), xmin::text`

// ListRungs returns every stream profile with codec IS NOT NULL, the set the
// admin surface edits. Legacy codec-less rows exist only for a code-level
// revert and are excluded here.
func (s *Store) ListRungs(ctx context.Context) ([]profile.Profile, error) {
	rows, err := s.pool.Query(ctx, `SELECT `+streamProfileCols+`
		FROM stream_profiles
		WHERE codec IS NOT NULL
		ORDER BY sort_order ASC, height DESC, fps DESC, id ASC`)
	if err != nil {
		return nil, fmt.Errorf("query rungs: %w", err)
	}
	defer rows.Close()

	out := []profile.Profile{}
	for rows.Next() {
		p, err := scanStreamProfile(rows)
		if err != nil {
			return nil, err
		}
		out = append(out, p)
	}
	if err := rows.Err(); err != nil {
		return nil, fmt.Errorf("rung rows: %w", err)
	}
	return out, nil
}

func (s *Store) GetStreamProfile(ctx context.Context, id string) (profile.Profile, error) {
	row := s.pool.QueryRow(ctx, `SELECT `+streamProfileCols+` FROM stream_profiles WHERE id = $1`, id)
	p, err := scanStreamProfile(row)
	if errors.Is(err, pgx.ErrNoRows) {
		return profile.Profile{}, ErrProfileUnknown
	}
	if err != nil {
		return profile.Profile{}, fmt.Errorf("get stream profile: %w", err)
	}
	return p, nil
}

// RungABRFloor returns the ABR floor (kbps) of the rung a session actually
// resolved to, so an admin-tuned per-rung floor is honored. A missing row
// returns (0, nil) so the caller skips evaluation.
func (s *Store) RungABRFloor(ctx context.Context, rungID string) (int32, error) {
	var floor int32
	err := s.pool.QueryRow(ctx, `SELECT abr_floor_kbps FROM stream_profiles WHERE id = $1`, rungID).Scan(&floor)
	if errors.Is(err, pgx.ErrNoRows) {
		return 0, nil
	}
	if err != nil {
		return 0, fmt.Errorf("read rung abr floor: %w", err)
	}
	return floor, nil
}

// StreamProfileUsedBy lists the launch profiles listing this rung and the
// number of non-terminal sessions currently using it; DeleteStreamProfile's
// 409 enforces the same predicate server-side. Terminal sessions are detached
// in the delete transaction so finished history never blocks deletion.
func (s *Store) StreamProfileUsedBy(ctx context.Context, id string) ([]ProfileRef, int, error) {
	rows, err := s.pool.Query(ctx, `
		SELECT lp.id, lp.display_name
		FROM launch_profile_rungs r
		JOIN launch_profiles lp ON lp.id = r.launch_profile_id
		WHERE r.stream_profile_id = $1
		ORDER BY lp.sort_order ASC, lp.id ASC
	`, id)
	if err != nil {
		return nil, 0, fmt.Errorf("query stream profile used_by: %w", err)
	}
	defer rows.Close()

	out := []ProfileRef{}
	for rows.Next() {
		var ref ProfileRef
		if err := rows.Scan(&ref.ID, &ref.DisplayName); err != nil {
			return nil, 0, fmt.Errorf("scan stream profile used_by: %w", err)
		}
		out = append(out, ref)
	}
	if err := rows.Err(); err != nil {
		return nil, 0, fmt.Errorf("iterate stream profile used_by: %w", err)
	}

	var sessions int
	if err := s.pool.QueryRow(ctx,
		`SELECT COUNT(*) FROM sessions WHERE stream_profile_id = $1 AND state NOT IN ('stopped', 'failed')`, id).Scan(&sessions); err != nil {
		return nil, 0, fmt.Errorf("count active sessions using rung: %w", err)
	}
	return out, sessions, nil
}

// StreamProfilesUsage returns every rung's referencing launch profiles and
// active (non-terminal) session count in two queries instead of N+1 scans.
func (s *Store) StreamProfilesUsage(ctx context.Context) (map[string][]ProfileRef, map[string]int, error) {
	usedBy := map[string][]ProfileRef{}
	rows, err := s.pool.Query(ctx, `
		SELECT r.stream_profile_id, lp.id, lp.display_name
		FROM launch_profile_rungs r
		JOIN launch_profiles lp ON lp.id = r.launch_profile_id
		ORDER BY lp.sort_order ASC, lp.id ASC
	`)
	if err != nil {
		return nil, nil, fmt.Errorf("query stream profiles used_by: %w", err)
	}
	for rows.Next() {
		var rungID string
		var ref ProfileRef
		if err := rows.Scan(&rungID, &ref.ID, &ref.DisplayName); err != nil {
			rows.Close()
			return nil, nil, fmt.Errorf("scan stream profiles used_by: %w", err)
		}
		usedBy[rungID] = append(usedBy[rungID], ref)
	}
	if err := rows.Err(); err != nil {
		rows.Close()
		return nil, nil, fmt.Errorf("iterate stream profiles used_by: %w", err)
	}
	rows.Close()

	sessions := map[string]int{}
	srows, err := s.pool.Query(ctx, `
		SELECT stream_profile_id, COUNT(*)
		FROM sessions
		WHERE stream_profile_id IS NOT NULL AND state NOT IN ('stopped', 'failed')
		GROUP BY stream_profile_id
	`)
	if err != nil {
		return nil, nil, fmt.Errorf("count active sessions by rung: %w", err)
	}
	defer srows.Close()
	for srows.Next() {
		var rungID string
		var count int
		if err := srows.Scan(&rungID, &count); err != nil {
			return nil, nil, fmt.Errorf("scan active session count: %w", err)
		}
		sessions[rungID] = count
	}
	if err := srows.Err(); err != nil {
		return nil, nil, fmt.Errorf("iterate active session counts: %w", err)
	}
	return usedBy, sessions, nil
}

// ProfileRef is a minimal reference to a profile object, used in "used by" lists.
type ProfileRef struct {
	ID          string `json:"id"`
	DisplayName string `json:"display_name"`
}

// CreateStreamProfile inserts a new rung. `codec` is required and is what makes
// the row a rung rather than a legacy carcass. Any orphaned rung-keyed decode
// failure history for the same id is purged atomically so recreating a retired
// rung id starts clean.
func (s *Store) CreateStreamProfile(ctx context.Context, p profile.Profile) (profile.Profile, error) {
	tx, err := s.pool.Begin(ctx)
	if err != nil {
		return profile.Profile{}, fmt.Errorf("begin create stream profile tx: %w", err)
	}
	defer tx.Rollback(ctx) //nolint:errcheck — no-op after commit

	row := tx.QueryRow(ctx, `
		INSERT INTO stream_profiles (
		    id, display_name, width, height, fps, h264_profile,
		    nominal_bitrate_kbps, min_offer_bandwidth_kbps, recommended_offer_bandwidth_kbps,
		    headroom_factor, abr_floor_kbps, max_startup_rtt_ms, min_decode_height,
		    high_refresh_display, hardware_encoder_required, browser_client, playout0_ms,
		    visibility, codec
		) VALUES (
		    $1, $2, $3, $4, $5, $6,
		    $7, $8, $9,
		    $10, $11, $12, $13,
		    $14, $15, $16, $17,
		    $18, $19
		)
		RETURNING `+streamProfileCols,
		p.ID, p.DisplayName, p.Width, p.Height, p.FPS, p.H264Profile,
		p.NominalBitrateKbps, p.MinOfferBandwidthKbps, p.RecommendedOfferBandwidthKbps,
		p.HeadroomFactor, p.ABRFloorKbps, p.MaxStartupRTTMs, p.MinDecodeHeight,
		string(p.HighRefreshDisplay), p.HardwareEncoderRequired, string(p.BrowserClient),
		p.Playout0Ms, string(p.Visibility), string(p.Codec))
	created, err := scanStreamProfile(row)
	if err != nil {
		if isUniqueViolationErr(err) {
			return profile.Profile{}, ErrProfileExists
		}
		return profile.Profile{}, fmt.Errorf("insert stream profile: %w", err)
	}
	if _, err := tx.Exec(ctx, `
		DELETE FROM user_device_profile_history
		WHERE profile_id = $1 AND codec <> ''
		  AND NOT EXISTS (SELECT 1 FROM launch_profiles WHERE id = $1)
	`, created.ID); err != nil {
		return profile.Profile{}, fmt.Errorf("clear orphaned rung decode history: %w", err)
	}
	if err := tx.Commit(ctx); err != nil {
		return profile.Profile{}, fmt.Errorf("commit create stream profile tx: %w", err)
	}
	return created, nil
}

// UpdateStreamProfile edits a rung. Never writes the legacy `codecs` column:
// leaving it untouched keeps a legacy row's NULL a NULL for a rolled-back binary.
func (s *Store) UpdateStreamProfile(ctx context.Context, p profile.Profile) (profile.Profile, error) {
	row := s.pool.QueryRow(ctx, `
		UPDATE stream_profiles
		SET display_name = $2,
		    width = $3,
		    height = $4,
		    fps = $5,
		    h264_profile = $6,
		    nominal_bitrate_kbps = $7,
		    min_offer_bandwidth_kbps = $8,
		    recommended_offer_bandwidth_kbps = $9,
		    headroom_factor = $10,
		    abr_floor_kbps = $11,
		    max_startup_rtt_ms = $12,
		    min_decode_height = $13,
		    high_refresh_display = $14,
		    hardware_encoder_required = $15,
		    browser_client = $16,
		    playout0_ms = $17,
		    visibility = $18,
		    codec = NULLIF($19, '')
		WHERE id = $1
		RETURNING `+streamProfileCols,
		p.ID, p.DisplayName, p.Width, p.Height, p.FPS, p.H264Profile,
		p.NominalBitrateKbps, p.MinOfferBandwidthKbps, p.RecommendedOfferBandwidthKbps,
		p.HeadroomFactor, p.ABRFloorKbps, p.MaxStartupRTTMs, p.MinDecodeHeight,
		string(p.HighRefreshDisplay), p.HardwareEncoderRequired, string(p.BrowserClient),
		p.Playout0Ms, string(p.Visibility), string(p.Codec))
	updated, err := scanStreamProfile(row)
	if errors.Is(err, pgx.ErrNoRows) {
		return profile.Profile{}, ErrProfileUnknown
	}
	if err != nil {
		return profile.Profile{}, fmt.Errorf("update stream profile: %w", err)
	}
	return updated, nil
}

// DeleteStreamProfile refuses while any launch profile lists it or any
// non-terminal session uses it. Terminal sessions have their stream_profile_id
// cleared in the same transaction (concrete stream columns and codec_decision
// stay intact) so the NO ACTION FK never blocks deleting an unused rung.
func (s *Store) DeleteStreamProfile(ctx context.Context, id string) error {
	_, _, err := s.deleteStreamProfile(ctx, id)
	return err
}

func (s *Store) deleteStreamProfile(ctx context.Context, id string) (profile.Profile, int64, error) {
	tx, err := s.pool.Begin(ctx)
	if err != nil {
		return profile.Profile{}, 0, fmt.Errorf("begin delete stream profile tx: %w", err)
	}
	defer tx.Rollback(ctx) //nolint:errcheck — no-op after commit

	// FOR UPDATE conflicts with FOR KEY SHARE on child FK checks and
	// UpdateSessionStream, serializing concurrent launches and chain edits
	// against this delete and capturing the exact deleted snapshot for audit.
	deleted, err := scanStreamProfile(tx.QueryRow(ctx,
		`SELECT `+streamProfileCols+` FROM stream_profiles WHERE id = $1 FOR UPDATE`, id))
	if errors.Is(err, pgx.ErrNoRows) {
		return profile.Profile{}, 0, ErrProfileUnknown
	}
	if err != nil {
		return profile.Profile{}, 0, fmt.Errorf("lock stream profile: %w", err)
	}

	// Check launch_profile_rungs first (indexed) so a listed rung never scans sessions.
	var inChain bool
	if err := tx.QueryRow(ctx,
		`SELECT EXISTS(SELECT 1 FROM launch_profile_rungs WHERE stream_profile_id = $1)`, id).Scan(&inChain); err != nil {
		return profile.Profile{}, 0, fmt.Errorf("check launch profile references: %w", err)
	}
	if inChain {
		return profile.Profile{}, 0, ErrProfileInUse
	}

	// Single read of sessions for this rung: check for non-terminal rows without
	// locking them (locking non-terminal rows here would invert lock order with
	// warm_steam.endHeldPlay) and collect terminal IDs for ordered locking below.
	rows, err := tx.Query(ctx,
		`SELECT id::text, state FROM sessions WHERE stream_profile_id = $1 ORDER BY id`, id)
	if err != nil {
		return profile.Profile{}, 0, fmt.Errorf("scan sessions using rung: %w", err)
	}
	var terminalIDs []string
	var hasActive bool
	for rows.Next() {
		var sid, state string
		if err := rows.Scan(&sid, &state); err != nil {
			rows.Close()
			return profile.Profile{}, 0, fmt.Errorf("scan session using rung: %w", err)
		}
		if !State(state).IsTerminal() {
			hasActive = true
			break
		}
		terminalIDs = append(terminalIDs, sid)
	}
	if err := rows.Err(); err != nil {
		rows.Close()
		return profile.Profile{}, 0, fmt.Errorf("iterate sessions using rung: %w", err)
	}
	rows.Close()
	if hasActive {
		return profile.Profile{}, 0, ErrProfileInUse
	}

	// Lock matching terminal rows in session-ID order (matching crud.deleteHost's
	// ORDER BY id FOR UPDATE) by PK before clearing their FK. Terminal states are
	// final (CanTransition), so clearing cannot race with a return to active.
	var cleared int64
	if len(terminalIDs) > 0 {
		tag, err := tx.Exec(ctx, `
			WITH locked AS (
				SELECT id FROM sessions
				WHERE id = ANY($1::uuid[]) AND stream_profile_id = $2 AND state IN ('stopped', 'failed')
				ORDER BY id
				FOR UPDATE
			)
			UPDATE sessions s SET stream_profile_id = NULL
			FROM locked
			WHERE s.id = locked.id
		`, terminalIDs, id)
		if err != nil {
			return profile.Profile{}, 0, fmt.Errorf("clear terminal session rung references: %w", err)
		}
		cleared = tag.RowsAffected()
	}

	if _, err := tx.Exec(ctx, `DELETE FROM stream_profiles WHERE id = $1`, id); err != nil {
		if isForeignKeyViolationErr(err) {
			return profile.Profile{}, 0, ErrProfileInUse
		}
		return profile.Profile{}, 0, fmt.Errorf("delete stream profile: %w", err)
	}

	// Purge rung-keyed decode failures so recreating the same ID later cannot
	// inherit bans from the retired rung.
	if _, err := tx.Exec(ctx, `
		DELETE FROM user_device_profile_history
		WHERE profile_id = $1 AND codec <> ''
		  AND NOT EXISTS (SELECT 1 FROM launch_profiles WHERE id = $1)
	`, id); err != nil {
		return profile.Profile{}, 0, fmt.Errorf("clear deleted rung decode history: %w", err)
	}

	if err := tx.Commit(ctx); err != nil {
		return profile.Profile{}, 0, fmt.Errorf("commit delete stream profile tx: %w", err)
	}
	return deleted, cleared, nil
}

func isForeignKeyViolationErr(err error) bool {
	var pgErr *pgconn.PgError
	return errors.As(err, &pgErr) && pgErr.Code == "23503"
}

func isLaunchProfileRungFKViolation(err error) bool {
	var pgErr *pgconn.PgError
	return errors.As(err, &pgErr) && pgErr.Code == "23503" &&
		pgErr.ConstraintName == "launch_profile_rungs_stream_profile_id_fkey"
}

type profileScanner interface {
	Scan(dest ...any) error
}

func scanStreamProfile(row profileScanner) (profile.Profile, error) {
	var p profile.Profile
	var highRefresh, browserClient, visibility, codec string
	var codecsRaw []byte
	if err := row.Scan(
		&p.ID, &p.DisplayName, &p.Width, &p.Height, &p.FPS, &p.H264Profile,
		&p.NominalBitrateKbps, &p.MinOfferBandwidthKbps, &p.RecommendedOfferBandwidthKbps,
		&p.HeadroomFactor, &p.ABRFloorKbps, &p.MaxStartupRTTMs, &p.MinDecodeHeight,
		&highRefresh, &p.HardwareEncoderRequired, &browserClient, &p.Playout0Ms,
		&visibility, &codecsRaw, &codec, &p.RowVersion,
	); err != nil {
		return profile.Profile{}, fmt.Errorf("scan stream profile: %w", err)
	}
	p.Codecs = mergeProfileCodecs(codecsRaw)
	p.Codec = profile.Codec(codec)
	p.HighRefreshDisplay = profile.DisplayReq(highRefresh)
	p.BrowserClient = profile.BrowserSupport(browserClient)
	p.Visibility = profile.Visibility(visibility)
	return p, nil
}

// defaultProfileCodecs is the in-code codec-preference list for a stream profile
// row with no persisted codecs (NULL column): single-sourced from
// profile.DefaultCodecs (ship-dark: h264 launchable, hevc/av1 future). Legacy,
// retained until the contract migration drops stream_profiles.codecs; migration
// 0036's fan-out encodes the same rule in SQL, which is why a NULL-codecs
// profile fans out to exactly one h264 rung.
func defaultProfileCodecs() []profile.CodecPref { return profile.DefaultCodecs() }

// mergeProfileCodecs resolves the stored stream_profiles.codecs JSONB against the
// in-code default: a NULL/empty column (existing rows, ship-dark) or an
// unparseable/empty value yields the default; a populated list is used verbatim.
func mergeProfileCodecs(raw []byte) []profile.CodecPref {
	if len(raw) == 0 {
		return defaultProfileCodecs()
	}
	var codecs []profile.CodecPref
	if err := json.Unmarshal(raw, &codecs); err != nil || len(codecs) == 0 {
		return defaultProfileCodecs()
	}
	return codecs
}
