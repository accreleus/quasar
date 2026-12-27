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
	       visibility, codecs, COALESCE(codec, '')`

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
	if err != nil {
		return profile.Profile{}, ErrProfileUnknown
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

// ProfileRef is a minimal reference to a profile object, used in "used by" lists.
type ProfileRef struct {
	ID          string `json:"id"`
	DisplayName string `json:"display_name"`
}

// CreateStreamProfile inserts a new rung. `codec` is required and is what makes
// the row a rung rather than a legacy carcass.
func (s *Store) CreateStreamProfile(ctx context.Context, p profile.Profile) (profile.Profile, error) {
	row := s.pool.QueryRow(ctx, `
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
	if err != nil {
		return profile.Profile{}, ErrProfileUnknown
	}
	return updated, nil
}

// DeleteStreamProfile refuses while any launch profile lists it or any
// non-terminal session uses it. Terminal sessions have their stream_profile_id
// cleared in the same transaction (concrete stream columns and codec_decision
// stay intact) so the NO ACTION FK never blocks deleting an unused rung.
func (s *Store) DeleteStreamProfile(ctx context.Context, id string) error {
	_, err := s.deleteStreamProfile(ctx, id)
	return err
}

func (s *Store) deleteStreamProfile(ctx context.Context, id string) (int64, error) {
	tx, err := s.pool.Begin(ctx)
	if err != nil {
		return 0, fmt.Errorf("begin delete stream profile tx: %w", err)
	}
	defer tx.Rollback(ctx) //nolint:errcheck — no-op after commit

	// FOR UPDATE conflicts with Postgres's FOR KEY SHARE FK checks on child
	// tables (launch_profile_rungs, sessions), serializing concurrent launches
	// and chain edits against this delete.
	var lockedID string
	err = tx.QueryRow(ctx, `SELECT id FROM stream_profiles WHERE id = $1 FOR UPDATE`, id).Scan(&lockedID)
	if errors.Is(err, pgx.ErrNoRows) {
		return 0, ErrProfileUnknown
	}
	if err != nil {
		return 0, fmt.Errorf("lock stream profile: %w", err)
	}

	var inUse int
	if err := tx.QueryRow(ctx,
		`SELECT (SELECT COUNT(*) FROM launch_profile_rungs WHERE stream_profile_id = $1)
		      + (SELECT COUNT(*) FROM sessions WHERE stream_profile_id = $1 AND state NOT IN ('stopped', 'failed'))`,
		id).Scan(&inUse); err != nil {
		return 0, fmt.Errorf("count references to rung: %w", err)
	}
	if inUse > 0 {
		return 0, ErrProfileInUse
	}

	// Terminal states are final (CanTransition), so clearing their FK cannot
	// race with a session returning to active.
	tag, err := tx.Exec(ctx,
		`UPDATE sessions SET stream_profile_id = NULL WHERE stream_profile_id = $1 AND state IN ('stopped', 'failed')`,
		id)
	if err != nil {
		return 0, fmt.Errorf("clear terminal session rung references: %w", err)
	}

	if _, err := tx.Exec(ctx, `DELETE FROM stream_profiles WHERE id = $1`, id); err != nil {
		if isForeignKeyViolationErr(err) {
			return 0, ErrProfileInUse
		}
		return 0, fmt.Errorf("delete stream profile: %w", err)
	}
	if err := tx.Commit(ctx); err != nil {
		return 0, fmt.Errorf("commit delete stream profile tx: %w", err)
	}
	return tag.RowsAffected(), nil
}

func isForeignKeyViolationErr(err error) bool {
	var pgErr *pgconn.PgError
	return errors.As(err, &pgErr) && pgErr.Code == "23503"
}

func isStreamProfileFKViolation(err error) bool {
	var pgErr *pgconn.PgError
	return errors.As(err, &pgErr) && pgErr.Code == "23503" &&
		pgErr.ConstraintName == "sessions_stream_profile_id_fkey"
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
		&visibility, &codecsRaw, &codec,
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
