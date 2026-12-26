package session

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"log/slog"
	"strings"
	"sync/atomic"
	"time"

	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/pgconn"
	"github.com/jackc/pgx/v5/pgxpool"

	"github.com/accreleus/quasar/control-plane/internal/telemetry"
	"github.com/accreleus/quasar/control-plane/internal/wtendpoint"
)

// Lifecycle sentinels. Status codes and remedies are control-api.md §Errors;
// the notes here are only what the mapping cannot show.
var (
	ErrNotFound = errors.New("not found")
	// The key already names one of the user's sessions, made by a different request.
	ErrIdempotencyKeyReused = errors.New("idempotency key reused for a different launch")
	// No online GPU whose TOTALS could ever serve the launch: "nothing could",
	// not "everything is busy". 503 no_host_available.
	ErrNoHostAvailable = errors.New("no host available")
	// Totals suffice but derived availability does not. 503, retryable.
	ErrCapacityExhausted = errors.New("capacity exhausted")
	// The evidence-gated readiness filter is the sole reason nothing could be
	// placed (control-api.md "Evidence-gated readiness"). 503, retryable, with
	// no Retry-After: it clears when an admin acts, not on a timer.
	ErrHostNotReady         = errors.New("host not ready")
	ErrSessionQuotaExceeded = errors.New("session quota exceeded") // 409, retryable
	ErrProfileUnknown       = errors.New("unknown stream profile") // 400
	// Hard eligibility failure, or a non-user-facing profile without an
	// admin/explicit override. 409; the override is the documented escape.
	ErrProfileIneligible = errors.New("stream profile not eligible")
	// Not running, or a swap already in progress. 409.
	ErrSessionNotSwappable = errors.New("session not swappable")
	// The swap target needs more than the held reservation; swaps never resize. 409.
	ErrSwapExceedsReservation = errors.New("swap exceeds reservation")
	// Not permitted by the state machine (see CanTransition).
	ErrInvalidTransition = errors.New("invalid state transition")
	ErrHostNotDrainable  = errors.New("host not drainable") // offline: nothing to drain
	// Offline: its agent is not connected, and it returns online on reconnect.
	ErrHostNotResumable = errors.New("host not resumable")
	// The per-(user, home) single-writer invariant (P5-04). 409, retryable.
	ErrHomeInUse = errors.New("home already in use")
	// A derived tile launched with no live user_homes row for its PARENT on any
	// host. A refusal, never a provision: creating one would mount an empty
	// directory and reach `running` looking healthy.
	ErrHomeNotProvisioned = errors.New("home not provisioned for this app")
	// Known locations disagree or the canonical owner is uncertain. Operator
	// repair is required; retrying elsewhere could create a second home.
	ErrHomeConflict = errors.New("managed home location requires repair")
	// A tile borrows the parent's image, runtime, mounts and home, so launching
	// one IS running the parent and `enabled = false` must stop it.
	ErrParentDisabled = errors.New("the provider app this tile launches through is disabled")
	// Neither an ('all') nor a ('user', them) entitlement (§6.3). 403, not a 404
	// existence-leak: the caller already named a specific app. The authorization
	// boundary — the filtered GET /v1/apps is UX, and no role skips this (§6.5).
	ErrNotEntitled = errors.New("not entitled to this app")
	// A codec the placed GPU cannot produce. 409. Unreachable from a launch, where
	// the codec constraint gates placement; kept as the invariant's backstop and
	// for the cert bench's up-front check. Do not delete.
	ErrCodecUnsupportedByHost = errors.New("codec not supported by host encoder")
)

// HomeInUseError names the session already holding the home (§2.1/§2.2). It
// unwraps to ErrHomeInUse, so errors.Is and the status mapping are unchanged.
// The id earns a type because one lock is held by the PARENT's home, so a whole
// tile family 409s and a user who clicked a game would otherwise see only a
// generic failure.
type HomeInUseError struct {
	// SessionID is empty when the holder may not be named: a parked session
	// (control-api.md §Warm Steam). writeHomeInUse then omits it.
	SessionID string
	// parkedID / releasedID is that unnamed holder, a parked session or a
	// released held runtime, for the launch path's 503 (LaunchByProfile). Never
	// serialized.
	parkedID, releasedID string
	// Stopping: the session is already tearing down, so the caller only has to
	// retry in a moment (#434). It changes the message, never the code.
	Stopping bool
	// holderShares: the holder mounts this home as a shared home (a desktop
	// holding the Steam library). forShared: the refused launch wanted this home
	// as its shared home. Both change the message, never the code.
	holderShares, forShared bool
}

func (e *HomeInUseError) Error() string {
	return fmt.Sprintf("%v (session %s)", ErrHomeInUse, e.SessionID)
}

func (e *HomeInUseError) Unwrap() error { return ErrHomeInUse }

// ParentDisabledError carries the disabled parent's id and NAME, so the 409 can
// say which app to re-enable; a uuid is not actionable. Unwraps to
// ErrParentDisabled.
type ParentDisabledError struct {
	ParentAppID string
	ParentName  string
}

func (e *ParentDisabledError) Error() string {
	if e.ParentName != "" {
		return fmt.Sprintf("%v (%s)", ErrParentDisabled, e.ParentName)
	}
	return ErrParentDisabled.Error()
}

func (e *ParentDisabledError) Unwrap() error { return ErrParentDisabled }

// disabledParentName is "" when err is not a parent-disabled refusal.
func disabledParentName(err error) string {
	var pd *ParentDisabledError
	if errors.As(err, &pd) {
		return pd.ParentName
	}
	return ""
}

// conflictingSessionID is "" when err is not a home-in-use conflict naming one.
func conflictingSessionID(err error) string {
	var hiu *HomeInUseError
	if errors.As(err, &hiu) {
		return hiu.SessionID
	}
	return ""
}

// Store is the session data-access layer over the pgx pool.
type Store struct {
	pool   *pgxpool.Pool
	policy PlacementPolicy // default PolicySpread
	// vram is the live free-VRAM veto tuning (#383). The zero value has the veto
	// OFF, so a Store built without WithVramAdmission is fail-open, slots-only.
	vram VramAdmission
	// readiness is the evidence-gated readiness filter's freshness window.
	// NewStore always defaults it: unlike the veto, the gate has no off switch.
	readiness ReadinessAdmission
	// tel is a separate module on the same pool: this Store owns the sessions
	// table and the trust boundary, internal/telemetry owns observability storage
	// and its retention.
	tel telemetry.Store
	// onWake is wired by Coordinator to wake open SSE streams directly after any
	// successful session row write (outside locks / after commit).
	onWake atomic.Pointer[func(string)]
	// drivesSupported is wired by Coordinator: the host's current connection supports
	// library drives. Unset reads every host as unsupported.
	drivesSupported atomic.Pointer[func(string) bool]
}

func (s *Store) setWake(fn func(string)) {
	if s == nil {
		return
	}
	s.onWake.Store(&fn)
}

func (s *Store) notifyWake(sessionID string) {
	if s == nil || sessionID == "" {
		return
	}
	if fn := s.onWake.Load(); fn != nil && *fn != nil {
		(*fn)(sessionID)
	}
}

// NewStore defaults to PolicySpread with the live free-VRAM veto disabled.
func NewStore(pool *pgxpool.Pool, opts ...StoreOption) *Store {
	s := &Store{pool: pool, tel: telemetry.Postgres(pool)}
	for _, opt := range opts {
		opt(s)
	}
	// Normalize unconditionally, not just inside WithVramAdmission: the spread
	// ordering's freshness gate reads the staleness window even with the veto off,
	// and `make_interval(secs => 0)` would mark every sample stale.
	s.vram = s.vram.normalize()
	if !s.readiness.enabled() {
		s.readiness = ReadinessAdmission{StaleSecs: defaultReadinessStaleSecs}
	}
	return s
}

// Telemetry is the one telemetry surface; handlers and the coordinator go
// through it rather than session-shaped forwarding methods.
func (s *Store) Telemetry() telemetry.Store { return s.tel }

// LaunchApp is the scheduler/agent-facing view of an app row, resolved at launch.
// runtime_spec is opaque to the scheduler (agent-internal); the resource columns
// are what the scheduler reserves.
type LaunchApp struct {
	ID string
	// Kind is the app's OWN `kind` column ("game", "desktop" or "launcher") —
	// never the parent's, even for a derived tile: console.KindAllowsConsoleDefault
	// (the Go twin of console.Store.DirectApps' SQL) reads this plus ParentAppID
	// to decide console-default eligibility, which is about the picked row's own
	// identity, not what it borrows.
	Kind string
	// ParentAppID (migration 0044) is the provider app a DERIVED TILE borrows its
	// runtime from, "" for an ordinary app. When set, every executable field below
	// is ALREADY the parent's by the time GetLaunchApp returns.
	//
	// Never read it to re-derive the storage key; call homeAppID.
	ParentAppID string
	// The app's provider identity ("steam", appid). For a derived tile ExternalID
	// is the appid composeSteamFlags renders into STEAM_STARTUP_FLAGS, and
	// apps_derived_shape_ck guarantees both are non-empty. Observability only on
	// an ordinary app.
	ExternalSource     string
	ExternalID         string
	RuntimeSpec        json.RawMessage
	DefaultVramMB      int32
	DefaultEncodeSlots int32
	DefaultWidth       int32
	DefaultHeight      int32
	DefaultFPS         int32
	DefaultBitrateKbps int32
	DefaultProfileID   *string
	ProfilePolicy      string
	// Managed-home opt-in (apps.managed_home / apps.home_container_path).
	ManagedHome       bool
	HomeContainerPath string
	// RuntimePresetID is the preset this app inherited from, nil when it carries
	// everything itself (the byte-identical path). Logging only: the fields above
	// are already the merged effective values when GetLaunchApp returns.
	RuntimePresetID *string
	// SteamFamily: the effective runtime app is the Steam library provider, so
	// this is the Steam parent app or one of its tiles (amendment 39).
	SteamFamily bool
	// ShareSteamLibrary is the app's own switch (migration 0110), never a
	// parent's: a tile cannot carry it.
	ShareSteamLibrary bool
}

// Session is the domain view of a sessions row (the fields the lifecycle and the
// control-api responses need).
type Session struct {
	ID           string
	UserID       string
	AppID        string
	HostID       *string
	GPUID        *string
	GPUIndex     *int32 // local index of the reserved GPU; not persisted on the row
	State        State
	StateDetail  *string
	ErrorMessage *string
	// FailureCode (migration 0062) is the agent's machine-readable classification
	// of a terminal failure. It sits beside ErrorMessage, which stays operator
	// prose: the UI branches on this and reads that.
	FailureCode *string
	// AppLogTail (migration 0062) is the app container's last ~100 log lines,
	// newline-joined. The ONLY copy: app containers run with `--rm` (#463).
	AppLogTail *string
	// StopReason (migration 0101) is the session_stop reason recorded with the
	// move to `stopping`, nil when the control plane never stopped the session.
	// Not client-safe as is: see clientStopReason.
	StopReason *string
	HomeSeed   json.RawMessage
	// Kind is "play" or "parked" (amendment 39, migration 0105); every
	// user-facing read and count leaves parked rows out.
	Kind string
	// LaunchProgress is the agent's last accepted shader progress, nil
	// otherwise. Display only, never a lifecycle input.
	LaunchProgress json.RawMessage
	// AdoptSessionID is the runtime a dispatch asks the agent to adopt (a claim
	// or a park on exit). Not persisted.
	AdoptSessionID string
	// AdoptTransport is the assigned transport of the session AdoptSessionID
	// names (amendment 106). Not persisted.
	AdoptTransport string
	Width          int32
	Height         int32
	FPS            int32
	BitrateKbps    int32
	H264Profile    string
	// Codec is the session's resolved video codec (wire vocabulary), default
	// "h264". H264Profile applies to h264 only; the agent ignores it otherwise.
	Codec string
	// ProfileID is the LAUNCH PROFILE the session came from, nil for a
	// legacy/tier/override/console launch. It answers "what did the user pick".
	ProfileID *string
	// StreamProfileID is the RUNG the launch resolved to (migration 0036), nil
	// when none was resolved. It answers "what did they get", and since a rung
	// carries its own resolution the two can legitimately disagree — the concrete
	// Width/Height/FPS/BitrateKbps above are always the truth for a live session.
	StreamProfileID *string
	// CodecDecision (migration 0038) records HOW the rung above was resolved:
	// every rung walked, its rejecting clamp, and whether the dispatched one won
	// on merit, was forced, or is the floor. nil when no chain was walked.
	// Observability only; nothing reads it back server-side. Shape:
	// codec_decision.go's codecDecisionDoc.
	CodecDecision json.RawMessage
	// NegotiatedCodec is the wire codec the BROWSER reports decoding, normalised
	// at ingest, nil until reported. Disagreement with Codec is a silent-fallback
	// or mis-negotiated-m-line signal, which is why both are kept.
	NegotiatedCodec *string
	// Mic is the GRANTED state (migration 0049): request AND instance setting at
	// launch, sent as session_assign.stream.mic.
	Mic bool
	// DeviceID is the user_devices row the launching token was bound to
	// (migration 0020), nil for an unbound token or a clientless launch (console,
	// cert bench). It scopes this session's later probe and history reads; it is
	// no part of scheduling, the state machine or the agent wire.
	DeviceID      *string
	ReservedVram  int32
	ReservedSlots int32
	Playout0Ms    int32
	// Computed stream health, defaulting to "healthy", with an optional reason and
	// the timestamp of the last transition.
	HealthState     HealthState
	HealthReason    *string
	HealthChangedAt time.Time
	CreatedAt       time.Time
	AssignedAt      *time.Time
	StartedAt       *time.Time
	EndedAt         *time.Time
	// SharedHomeAppID is the Steam parent whose home this session also mounts
	// (migration 0110), nil otherwise.
	SharedHomeAppID *string
	// IdempotencyKey is the launch request's Idempotency-Key (migration 0126), nil for none.
	IdempotencyKey *string
	// Transport is webrtc | webtransport (migration 0111): what the stream plan chose at
	// launch. TransportReason says why a wanted WebTransport was not chosen;
	// TransportFallbackReason is the client's last reported fallback. semantics: control-api.md §Transport
	Transport               string
	TransportReason         *string
	TransportFallbackReason *string
	// PyroWave is sessions.pyrowave (migration 0115), nil before the stream plan wrote it;
	// PyroWaveSlot is sessions.pyrowave_slot, the scheduler's reservation.
	PyroWave     *PyroWaveRecord
	PyroWaveSlot bool
	// Lifecycle columns (migration 0123); read by deriveLifecycle.
	EndReason        *string
	AgentLifecycle   json.RawMessage
	Generation       int32
	SwapID           *string
	LastSwap         json.RawMessage
	Revision         int64
	RevealDeadlineAt *time.Time
	RevealReason     *string
	// driveFailed: the transition that returned this row ended it on a library drive. False on
	// every other read, a later report on that row included. Not persisted.
	driveFailed bool
	// transportUsable: reconnectEndpoint found an endpoint when the row was read. Set by
	// getServed only, false on every other read.
	transportUsable bool
	// wt is the first transport token, for the assign dispatch and the 201. Not persisted:
	// only its hash is, in session_tokens.
	wt *transportGrant
	// restream: what a claim's play stream changes on the adopted runtime.
	restream []string
	// mapsGETool: at placement, the launched game's per-game mapping named a GE tool. Not persisted.
	mapsGETool bool
	// notice is the launch notice's message, "" for none; noticeCode its code, "" for
	// steam_library_not_shared. Not persisted.
	notice, noticeCode string
}

// IsEntitled is a hand-copy of entitledSQL (internal/crud/store.go, the
// definition of record; session cannot import crud). The NON-transactional form,
// for the three sites with no transaction to sit inside: swapper.Swap,
// LaunchByProfile's ordering pre-check, and GET /v1/me/profiles?app_id=…
//
// NOT the authorization boundary, and no caller may treat it as one — that is
// scheduleAttempt's copy with FOR SHARE, inside the transaction that inserts the
// session. Never simplify the launch path onto it.
//
// Swap is checked even though §6.3 does not list it: swap replaces the app a
// live session runs, so without it the gate is defeated in two requests. Keyed
// on the SESSION OWNER, so an admin cannot launder their own entitlements into
// someone else's session.
func (s *Store) IsEntitled(ctx context.Context, userID, appID string) (bool, error) {
	var ok bool
	if err := s.pool.QueryRow(ctx, `
		SELECT EXISTS (
			SELECT 1 FROM apps
			WHERE apps.id = $1::uuid
			  AND EXISTS (
			      SELECT 1 FROM entitlements e
			      WHERE e.app_id = apps.id
			        AND (e.subject_type = 'all'
			             OR (e.subject_type = 'user' AND e.subject_id = $2::uuid)))
			  AND (apps.parent_app_id IS NULL OR EXISTS (
			      SELECT 1 FROM entitlements e
			      WHERE e.app_id = apps.parent_app_id
			        AND (e.subject_type = 'all'
			             OR (e.subject_type = 'user' AND e.subject_id = $2::uuid))))
		)`, appID, userID).Scan(&ok); err != nil {
		return false, fmt.Errorf("check entitlement: %w", err)
	}
	return ok, nil
}

// logIfDiscoverySuspended names the cause of the one genuinely misleading
// `404 app not found` (#534), in the log only. The response must stay a bare
// 404: POST /v1/sessions is the authorization boundary (control-api.md §6.5) and
// may never distinguish "does not exist" from "exists but you cannot have it".
// One extra query, on the 404 path only.
func (s *Store) logIfDiscoverySuspended(ctx context.Context, appID string) {
	var name string
	err := s.pool.QueryRow(ctx, `
		SELECT name FROM apps
		 WHERE id = $1::uuid AND enabled = false AND library_discovery_suspended = true
	`, appID).Scan(&name)
	if err != nil {
		return // absent, not suspended, or unreadable: nothing extra to say
	}
	slog.Warn("launch refused for a provider app the library-discovery reconciler suspended; "+
		"set library_discovery_enabled=true (PATCH /v1/admin/settings) to restore it",
		"app_id", appID, "app", name)
}

// GetLaunchApp resolves an enabled app for launch; ErrNotFound if
// absent/disabled. It is the only app-resolution step on every dispatch path, so
// the preset merge and the derived-tile resolution both belong here and
// everything downstream reads already-merged effective values.
//
// An app with no preset takes the untouched-bytes path: the LEFT JOIN yields no
// preset row and a.RuntimeSpec is the stored JSONB verbatim, with no
// decode/re-encode. Guarded by TestRuntimeSpecUnchangedWithoutPreset.
//
// A tile resolves its EFFECTIVE runtime app through the self-join, so
// RuntimeSpec/ManagedHome/HomeContainerPath and every resource and stream
// default come from the parent while name/artwork/entitlements/profile stay the
// tile's. The preset joins on the EFFECTIVE app's runtime_preset_id (a tile's own
// is NULL by apps_derived_shape_ck), so editing the parent changes every tile's
// next launch. A non-derived app is unaffected: no parent row, and every COALESCE
// takes its second argument.
func (s *Store) GetLaunchApp(ctx context.Context, appID string) (LaunchApp, error) {
	if !isValidUUID(appID) {
		return LaunchApp{}, ErrNotFound
	}
	var a LaunchApp
	var (
		parentID      *string
		presetID      *string
		presetImage   *string
		presetArgs    json.RawMessage
		presetEnv     json.RawMessage
		presetMounts  json.RawMessage
		presetHome    *bool
		presetPath    *string
		presetNetwork *string
	)
	var (
		parentEnabled *bool
		parentName    *string
	)
	err := s.pool.QueryRow(ctx, `
		SELECT apps.id::text, apps.kind, apps.parent_app_id::text,
		       parent.enabled, parent.name,
		       apps.external_source, apps.external_id,
		       COALESCE(parent.runtime_spec,          apps.runtime_spec),
		       COALESCE(parent.default_vram_mb,       apps.default_vram_mb),
		       COALESCE(parent.default_encode_slots,  apps.default_encode_slots),
		       COALESCE(parent.default_width,         apps.default_width),
		       COALESCE(parent.default_height,        apps.default_height),
		       COALESCE(parent.default_fps,           apps.default_fps),
		       COALESCE(parent.default_bitrate_kbps,  apps.default_bitrate_kbps),
		       COALESCE(parent.managed_home,          apps.managed_home),
		       COALESCE(parent.home_container_path,   apps.home_container_path),
		       -- NOT coalesced to the parent: which launch profile the user gets is
		       -- presentation/curation and lives on the tile (spec §1.2). It is
		       -- copied from the parent ONCE at tile creation and owned by the admin
		       -- thereafter, so reading it from the parent here would silently undo
		       -- every per-tile edit.
		       apps.default_profile_id, apps.profile_policy,
		       rp.id::text, rp.image, rp.args, rp.env, rp.mounts, rp.managed_home, rp.home_container_path,
		       rp.network,
		       COALESCE(parent.library_provider, apps.library_provider) = 'steam',
		       apps.share_steam_library
		FROM apps
		-- The effective runtime app. Self-join, LEFT so an ordinary app is unchanged.
		LEFT JOIN apps parent ON parent.id = apps.parent_app_id
		-- Joined on the EFFECTIVE app's preset: a derived tile's own
		-- runtime_preset_id is NULL by CHECK, so this is the parent's or nothing.
		LEFT JOIN runtime_presets rp ON rp.id = COALESCE(parent.runtime_preset_id, apps.runtime_preset_id)
		WHERE apps.id = $1::uuid AND apps.enabled = true
	`, appID).Scan(&a.ID, &a.Kind, &parentID,
		&parentEnabled, &parentName,
		&a.ExternalSource, &a.ExternalID,
		&a.RuntimeSpec,
		&a.DefaultVramMB, &a.DefaultEncodeSlots,
		&a.DefaultWidth, &a.DefaultHeight, &a.DefaultFPS, &a.DefaultBitrateKbps,
		&a.ManagedHome, &a.HomeContainerPath, &a.DefaultProfileID, &a.ProfilePolicy,
		&presetID, &presetImage, &presetArgs, &presetEnv, &presetMounts, &presetHome, &presetPath,
		&presetNetwork, &a.SteamFamily, &a.ShareSteamLibrary)
	if errors.Is(err, pgx.ErrNoRows) {
		s.logIfDiscoverySuspended(ctx, appID)
		return LaunchApp{}, ErrNotFound
	}
	if err != nil {
		return LaunchApp{}, fmt.Errorf("query app: %w", err)
	}
	a.ParentAppID = deref(parentID)

	// A disabled parent blocks its tiles — a documented deviation from §1.2's
	// table, which says which ROW a field is read from, not that the parent's
	// `enabled` is irrelevant: a tile has no independent existence, so an operator
	// taking the provider out of service would otherwise have every tile keep
	// launching that image against that home.
	//
	// Checked in Go, not as `AND parent.enabled` in the WHERE: a WHERE clause
	// collapses this into the same no-rows result as "no such app". Selecting
	// enabled+name costs the same query and yields a 409 naming the app.
	if parentEnabled != nil && !*parentEnabled {
		return LaunchApp{}, &ParentDisabledError{
			ParentAppID: a.ParentAppID,
			ParentName:  deref(parentName),
		}
	}

	// Validate the app's OWN runtime_spec.network above the no-preset return: a
	// malformed or disallowed value must fail the launch with a named error
	// whether or not a preset is attached, rather than being silently overwritten
	// by one or failing late in the agent's session_assign deserialization.
	// Read-only, so the byte-identical guarantee below is untouched.
	if err := validateRuntimeNetwork(a.RuntimeSpec); err != nil {
		return LaunchApp{}, fmt.Errorf("app %s: %w", appID, err)
	}

	if presetID == nil {
		return a, nil // stored spec returned verbatim
	}

	p := runtimePreset{
		ID:                *presetID,
		Image:             deref(presetImage),
		Args:              presetArgs,
		Env:               presetEnv,
		Mounts:            presetMounts,
		ManagedHome:       presetHome != nil && *presetHome,
		HomeContainerPath: deref(presetPath),
		Network:           deref(presetNetwork),
	}
	merged, err := mergeRuntimePreset(a.RuntimeSpec, p)
	if err != nil {
		return LaunchApp{}, fmt.Errorf("merge runtime preset %s: %w", p.ID, err)
	}
	a.RuntimeSpec = merged
	a.ManagedHome, a.HomeContainerPath = mergeManagedHome(a.ManagedHome, a.HomeContainerPath, p)
	a.RuntimePresetID = presetID
	return a, nil
}

// Get returns a session by id. ErrNotFound if absent.
func (s *Store) Get(ctx context.Context, id string) (Session, error) {
	if !isValidUUID(id) {
		return Session{}, ErrNotFound
	}
	return scanSession(s.pool.QueryRow(ctx, selectSessionSQL+` WHERE id = $1::uuid`, id))
}

// getServed is Get for a read that serves the session: the same statement also reads the host's
// WebTransport endpoint, for `reconnectable.transport`.
func (s *Store) getServed(ctx context.Context, id string) (Session, error) {
	if !isValidUUID(id) {
		return Session{}, ErrNotFound
	}
	var host wtendpoint.Row
	sess, err := scanSessionRow(s.pool.QueryRow(ctx, `
		SELECT s.*, `+wtendpoint.Columns+`
		FROM (`+selectSessionSQL+` WHERE id = $1::uuid) s
		LEFT JOIN hosts h ON h.id = s.host_id::uuid
	`, id), host.Dest()...)
	if errors.Is(err, pgx.ErrNoRows) {
		return Session{}, ErrNotFound
	}
	if err != nil {
		return Session{}, err
	}
	sess.transportUsable = reconnectEndpoint(sess, host.Host(), time.Now()) != nil
	return sess, nil
}

// ListByUser returns a user's sessions, newest first, with offset-cursor
// pagination (matching the crud store's scheme).
func (s *Store) ListByUser(ctx context.Context, userID, cursor string, limit int32) ([]Session, string, error) {
	if limit <= 0 {
		limit = 50
	}
	if limit > 1000 {
		limit = 1000
	}
	var offset int64
	if cursor != "" {
		fmt.Sscanf(cursor, "%d", &offset)
	}
	if !isValidUUID(userID) {
		return nil, "", nil
	}

	rows, err := s.pool.Query(ctx, selectSessionSQL+`
		WHERE user_id = $1::uuid AND kind = 'play'
		ORDER BY created_at DESC
		LIMIT $2 OFFSET $3
	`, userID, limit+1, offset)
	if err != nil {
		return nil, "", fmt.Errorf("query sessions: %w", err)
	}
	defer rows.Close()

	var out []Session
	for rows.Next() {
		sess, err := scanSessionRow(rows)
		if err != nil {
			return nil, "", err
		}
		out = append(out, sess)
	}
	if err := rows.Err(); err != nil {
		return nil, "", err
	}

	var next string
	if int32(len(out)) > limit {
		out = out[:limit]
		next = fmt.Sprintf("%d", offset+int64(limit))
	}
	return out, next, nil
}

// AdminSessionRow is a session plus the display names of the rows it references,
// for the admin oversight surface only. Every name is a pointer because the join
// that resolves it is a LEFT JOIN — see ListAll.
type AdminSessionRow struct {
	Session
	// Username is users.username; nil when the user row is gone.
	Username *string
	// AppName is apps.name; nil when the app row is gone.
	AppName *string
	// HostName is hosts.node_name; nil while the session is unassigned and when
	// the host row is gone. The one name routinely absent in normal operation.
	HostName *string
}

// ListAll returns all sessions across users, newest first, paginated, each
// carrying its user / app / host display names, for the admin oversight view.
//
// The join must stay layered rather than folded into `selectSessionSQL`: four
// read paths share that constant and scanSessionRow consumes it POSITIONALLY, so
// widening it changes what the others select and a scanner one column out of
// step mis-assigns rather than failing. The name columns are appended by the
// outer SELECT and taken as trailing variadic dests.
//
// LEFT, not inner: a session whose app or host row was deleted must still list
// with a null name rather than vanish from an operator's view. LIMIT/OFFSET stay
// INSIDE the subquery so the join touches one page, and the ORDER BY is repeated
// outside because a join does not preserve subquery ordering.
// nonTerminalStates backs ?state=active. One state wider than activeStatesSQL
// (resource.go, the reservation-holding set): `pending` holds no GPU but is a
// session an operator can see and stop. Do not substitute one for the other.
// semantics: control-api.md §UI v3 console
var nonTerminalStates = []string{"pending", "assigned", "starting", "running", "stopping"}

// AdminStateFilter is the optional ?state= narrowing on ListAll; AdminStateAll
// filters nothing, so an absent parameter takes the pre-amendment path.
type AdminStateFilter string

const (
	AdminStateAll    AdminStateFilter = "all"
	AdminStateActive AdminStateFilter = "active"
	AdminStateEnded  AdminStateFilter = "ended"
	AdminStateFailed AdminStateFilter = "failed"
)

// ParseAdminStateFilter maps the query vocabulary onto the filter. "" is `all`;
// an unrecognized value is refused, never silently widened to `all`.
func ParseAdminStateFilter(v string) (AdminStateFilter, bool) {
	switch AdminStateFilter(v) {
	case "":
		return AdminStateAll, true
	case AdminStateAll, AdminStateActive, AdminStateEnded, AdminStateFailed:
		return AdminStateFilter(v), true
	}
	return "", false
}

// states returns the SQL predicate's state list, or nil for "no filter".
func (f AdminStateFilter) states() []string {
	switch f {
	case AdminStateActive:
		return nonTerminalStates
	case AdminStateEnded:
		return []string{string(StateStopped)}
	case AdminStateFailed:
		return []string{string(StateFailed)}
	}
	return nil
}

// ListAll pages the whole fleet's sessions, newest first. The filter must stay
// inside the paged subquery: the limit+1 lookahead has to count filtered rows,
// or next_cursor pages past the end of a narrow filter.
func (s *Store) ListAll(ctx context.Context, cursor string, limit int32, filter AdminStateFilter) ([]AdminSessionRow, string, error) {
	if limit <= 0 {
		limit = 50
	}
	if limit > 1000 {
		limit = 1000
	}
	var offset int64
	if cursor != "" {
		fmt.Sscanf(cursor, "%d", &offset)
	}

	// $3 NULL for `all` keeps this one statement with no concatenated filter value.
	states := filter.states()
	rows, err := s.pool.Query(ctx, `
		SELECT s.*, u.username, a.name, h.node_name
		FROM (`+selectSessionSQL+`
			WHERE ($3::text[] IS NULL OR state = ANY($3::text[]))
			ORDER BY created_at DESC
			LIMIT $1 OFFSET $2
		) s
		LEFT JOIN users u ON u.id = s.user_id::uuid
		LEFT JOIN apps  a ON a.id = s.app_id::uuid
		LEFT JOIN hosts h ON h.id = s.host_id::uuid
		ORDER BY s.created_at DESC
	`, limit+1, offset, states)
	if err != nil {
		return nil, "", fmt.Errorf("query sessions: %w", err)
	}
	defer rows.Close()

	var out []AdminSessionRow
	for rows.Next() {
		var r AdminSessionRow
		sess, err := scanSessionRow(rows, &r.Username, &r.AppName, &r.HostName)
		if err != nil {
			return nil, "", err
		}
		r.Session = sess
		out = append(out, r)
	}
	if err := rows.Err(); err != nil {
		return nil, "", err
	}

	var next string
	if int32(len(out)) > limit {
		out = out[:limit]
		next = fmt.Sprintf("%d", offset+int64(limit))
	}
	return out, next, nil
}

// Transition moves a session to `to` in one transaction, validated against the
// state machine. It stamps started_at on running and ended_at on a terminal
// transition; the reservation releases implicitly, since availability derives
// from the active-state filter (State.HoldsReservation). errMsg applies only on
// failed. ErrInvalidTransition if the move is not permitted, ErrNotFound if the
// row is gone; a same-state report is an idempotent no-op.
func (s *Store) Transition(ctx context.Context, id string, to State, detail, errMsg *string) (Session, error) {
	return s.transition(ctx, id, "", nil, to, detail, errMsg, nil, nil, nil)
}

// TransitionFromHost is the authenticated agent variant. It checks the
// reporting host while the session row is locked, so a different agent cannot
// supply lifecycle or managed-home materialization evidence for this session.
// failureCode is written with a `failed` transition, never after it.
func (s *Store) TransitionFromHost(ctx context.Context, id, hostID string, to State, detail, errMsg, failureCode *string) (Session, error) {
	sess, _, err := s.transitionFromHost(ctx, id, hostID, to, detail, errMsg, failureCode, nil, nil, false)
	return sess, err
}

// transitionFromHost also records the agent's end_reason, first writer wins.
// probeAdopted is the ended (or missing) adopted runtime session id to probe
// with a one-shot session_stop after commit, fired on the adopter's first
// non-terminal transition or when its managed-home hold moves (empty otherwise).
// drive is the report's library_drive payload. proven: the report is itself the session's cleanup proof.
func (s *Store) transitionFromHost(ctx context.Context, id, hostID string, to State, detail, errMsg, failureCode, endReason *string, drive json.RawMessage, proven bool) (Session, string, error) {
	var sess Session
	var probeAdopted string
	var err error
	for attempt := 0; attempt < 3; attempt++ {
		sess, probeAdopted, err = s.transitionCore(ctx, id, hostID, nil, to, detail, errMsg, failureCode, nil, endReason, drive, !proven)
		var pgErr *pgconn.PgError
		if !errors.As(err, &pgErr) || pgErr.Code != "40P01" {
			return sess, probeAdopted, err
		}
	}
	return sess, probeAdopted, err
}

// rowGuard is the row state a caller decided a transition on, re-checked under
// the row lock so a swap or state change that commits in between cannot be acted on stale.
type rowGuard func(row lockedRow) bool

type lockedRow struct {
	state       State
	hostID      *string
	appID       string
	stateDetail *string
}

// stillStartingOn holds while the session is pre-running on hostID: the
// stuck-start watchdog must not fail a session that reached running (#1761).
func stillStartingOn(hostID string) rowGuard {
	return func(r lockedRow) bool {
		return (r.state == StateAssigned || r.state == StateStarting) && r.hostID != nil && *r.hostID == hostID
	}
}

var errSessionMoved = errors.New("session no longer in the state the transition was decided on")

// A non-nil only applies the transition while it still holds for the locked
// row, and is errSessionMoved otherwise. stopReason is recorded with a state
// change and never rewritten: a repeated stop keeps the first reason. endReason
// is recorded the same way, once the row is stopping or terminal.
func (s *Store) transition(ctx context.Context, id, reportHostID string, only rowGuard, to State, detail, errMsg, failureCode, stopReason, endReason *string) (Session, error) {
	sess, _, err := s.transitionCore(ctx, id, reportHostID, only, to, detail, errMsg, failureCode, stopReason, endReason, nil, true)
	return sess, err
}

// drive is an agent report's library_drive payload, read only under the rule below.
// proofOwed false says that ending an adopter here leaves nothing of its own on the host.
func (s *Store) transitionCore(ctx context.Context, id, reportHostID string, only rowGuard, to State, detail, errMsg, failureCode, stopReason, endReason *string, drive json.RawMessage, proofOwed bool) (Session, string, error) {
	if !isValidUUID(id) {
		return Session{}, "", ErrNotFound
	}
	tx, err := s.pool.Begin(ctx)
	if err != nil {
		return Session{}, "", fmt.Errorf("begin tx: %w", err)
	}
	defer tx.Rollback(ctx) //nolint:errcheck

	// An adopting row's report can update one claim twice (the hold move, then the
	// materialization), and the second update re-checks the claim's host, user and app keys. So
	// an adopter takes its host row before its own row (lock order: crud deleteHost); a user or
	// app delete locks this session before it takes the users or apps row.
	if reportHostID != "" {
		if _, err := tx.Exec(ctx, `SELECT 1 FROM hosts WHERE id = (SELECT host_id FROM sessions
			WHERE id = $1::uuid AND adopt_session_id IS NOT NULL) FOR KEY SHARE`, id); err != nil {
			return Session{}, "", fmt.Errorf("lock adopting session host: %w", err)
		}
	}
	var cur State
	var curDetail *string
	var assignedHost *string
	var sessionUser, sessionApp string
	var boundHome, boundDigest, adopts, curEndReason *string
	var driveSet []byte
	var curFailure *string
	err = tx.QueryRow(ctx, `SELECT state,state_detail,host_id::text,user_id::text,app_id::text,
		managed_home_id::text,managed_home_mount_sha256,adopt_session_id::text,library_drives,failure_code,end_reason
		FROM sessions WHERE id = $1::uuid FOR UPDATE`, id).
		Scan(&cur, &curDetail, &assignedHost, &sessionUser, &sessionApp, &boundHome, &boundDigest, &adopts, &driveSet, &curFailure, &curEndReason)
	if errors.Is(err, pgx.ErrNoRows) {
		return Session{}, "", ErrNotFound
	}
	if err != nil {
		return Session{}, "", fmt.Errorf("lock session: %w", err)
	}
	if reportHostID != "" && (assignedHost == nil || *assignedHost != reportHostID) {
		return Session{}, "", ErrNotFound
	}
	if only != nil && !only(lockedRow{state: cur, hostID: assignedHost, appID: sessionApp, stateDetail: curDetail}) {
		return Session{}, "", errSessionMoved
	}
	// A restart loses swapper.pendingSwaps but not this durable guard. A stop
	// request or any nonterminal agent detail cannot clear it: the target may
	// remain mounted through stopping while app_id still names the old app.
	// Terminal reports release protection through the GC state predicate;
	// explicit rollback/commit is handled by swapper while its target is known.
	if curDetail != nil && *curDetail == swapDetailInProgress && !to.IsTerminal() {
		detail = nil
	}

	// Teardown-race coercion (see CoerceReport): a `failed` report on an already
	// `stopping` row is a clean stop. Record `stopped`, keep non-SCTP evidence in
	// state_detail, discard the expected SCTP teardown signature, and clear errMsg
	// so the session is not user-visibly a failure.
	keep := reportHostID != "" && keepsNeverConnectedFailure(curEndReason, failureCode)
	if eff := CoerceReport(cur, to); eff != to && !keep {
		if errMsg != nil && *errMsg != "" && detail == nil && !isExpectedSCTPTeardown(*errMsg) {
			detail = errMsg
		}
		to = eff
		errMsg = nil
	}

	if !CanTransition(cur, to) {
		return Session{}, "", fmt.Errorf("%w: %s → %s", ErrInvalidTransition, cur, to)
	}

	// A drive failure code is written only with the transition that ends the row failed, and
	// an agent's only as library_drive_unavailable on a session that carries a drive
	// (control-api.md §Library drives, "At launch"). The public text is ours, never the agent's,
	// so a later report on a row that failed on a drive writes no detail (SetFailureDetail too).
	if isDriveFailureCode(curFailure) {
		detail = nil
	}
	driveFailure := false
	if isDriveFailureCode(failureCode) {
		fromAgent := reportHostID != ""
		if to != StateFailed || cur == to || (fromAgent && (*failureCode != failureDriveUnavailable || driveSet == nil)) {
			failureCode = nil
		} else {
			driveFailure = true
			detail = nil
			if fromAgent {
				set, _ := decodeDriveSet(driveSet)
				text := driveFailureText(set, drive)
				errMsg = &text
			}
		}
	}

	// Same-state reports update detail without churning lifecycle timestamps,
	// carrying launch sub-stages while the state stays `starting`.
	if cur == to && (detail != nil || endReason != nil) {
		// launch_progress lives only while the detail is `app booting`.
		_, err = tx.Exec(ctx, `UPDATE sessions SET state_detail = COALESCE($2, state_detail),
			launch_progress = CASE WHEN COALESCE($2, state_detail) = 'app booting' THEN launch_progress END,
			end_reason = CASE WHEN state IN ('stopping','stopped','failed') THEN COALESCE(end_reason, $3) ELSE end_reason END
			WHERE id = $1::uuid`, id, detail, endReason)
		if err != nil {
			return Session{}, "", fmt.Errorf("update state detail: %w", err)
		}
	} else if cur != to {
		_, err = tx.Exec(ctx, `
			UPDATE sessions SET
			    state         = $2,
			    state_detail  = CASE WHEN $9::boolean THEN NULL ELSE COALESCE($3, state_detail) END,
			    app_log_tail  = CASE WHEN $9::boolean THEN NULL ELSE app_log_tail END,
			    error_message = CASE WHEN $2 = 'failed' THEN $4 ELSE error_message END,
			    failure_code  = CASE WHEN $2 = 'failed' THEN COALESCE($6, failure_code) ELSE failure_code END,
			    stop_reason   = COALESCE(stop_reason, $5),
			    end_reason    = CASE WHEN $2 IN ('stopping','stopped','failed') THEN COALESCE(end_reason, $7) ELSE end_reason END,
			    launch_progress = CASE WHEN $2 = 'running' AND COALESCE($3, state_detail) = 'app booting'
			                           THEN launch_progress END,
			    started_at    = CASE WHEN $2 = 'running' AND started_at IS NULL THEN now() ELSE started_at END,
			    reveal_deadline_at = CASE WHEN $2 = 'running' AND kind = 'play' AND reveal_deadline_at IS NULL
			                              THEN now() + make_interval(secs => $8) ELSE reveal_deadline_at END,
			    ended_at      = CASE WHEN $2 IN ('stopped','failed') AND ended_at IS NULL THEN now() ELSE ended_at END,
			    adopter_stop_pending = adopter_stop_pending
			        OR ($10::boolean AND $2 IN ('stopped','failed') AND `+adopterOwesProofSQL+`)
			WHERE id = $1::uuid
		`, id, string(to), detail, errMsg, stopReason, failureCode, endReason, revealDeadline.Seconds(), driveFailure, proofOwed)
		if err != nil {
			return Session{}, "", fmt.Errorf("update state: %w", err)
		}
	}
	// The agent reports under an adopting id only once the runtime is adopted
	// or the old one has exited, so the hold moves here and not at the assign
	// (control-api.md §Warm Steam). A terminal first report proves neither.
	// Key the immediate adopted-runtime stop on the adopter's first non-terminal
	// transition (or a hold move) so apps without a managed home get the same
	// one-shot stop without repeating on later reports (#1794).
	var probeAdopted string
	if reportHostID != "" && adopts != nil && !to.IsTerminal() {
		tag, err := tx.Exec(ctx, `UPDATE managed_home_claims SET pending_home_session_id = $1::uuid
			WHERE pending_home_session_id = $2::uuid AND host_id = $3::uuid`, id, *adopts, reportHostID)
		if err != nil {
			return Session{}, "", fmt.Errorf("move adopted home hold: %w", err)
		}
		firstNonTerminal := (cur == StatePending || cur == StateAssigned) && to != cur && to != StateAssigned
		if firstNonTerminal || tag.RowsAffected() > 0 {
			var adoptedState State
			err := tx.QueryRow(ctx, `SELECT state FROM sessions WHERE id = $1::uuid`, *adopts).Scan(&adoptedState)
			if errors.Is(err, pgx.ErrNoRows) || (err == nil && adoptedState.IsTerminal()) {
				probeAdopted = *adopts
			} else if err != nil {
				return Session{}, "", fmt.Errorf("check adopted session state: %w", err)
			}
		}
	}
	if reportHostID != "" && cur != StateRunning && to == StateRunning {
		if err := materializeRunningHome(ctx, tx, sessionUser, sessionApp, reportHostID, boundHome, boundDigest); err != nil {
			return Session{}, "", err
		}
	}
	if driveSet != nil && cur != to {
		if to == StateRunning {
			err = markFoldersBound(ctx, tx, id)
		} else if to.IsTerminal() {
			err = detachUnboundFolders(ctx, tx, id)
		}
		if err != nil {
			return Session{}, "", err
		}
	}

	sess, err := scanSession(tx.QueryRow(ctx, selectSessionSQL+` WHERE id = $1::uuid`, id))
	if err != nil {
		return Session{}, "", err
	}
	if err := tx.Commit(ctx); err != nil {
		return Session{}, "", fmt.Errorf("commit: %w", err)
	}
	s.notifyWake(sess.ID)
	sess.driveFailed = driveFailure
	return sess, probeAdopted, nil
}

func isExpectedSCTPTeardown(message string) bool {
	return strings.Contains(strings.ToLower(message), "sctp association")
}

// SetFailureDetail records `failure_code` and the app container's log tail;
// either may be nil, and COALESCE leaves an unreported column untouched.
//
// Not state-guarded, and must not be: the agent reports this in the callback
// that carries the terminal state, so the live-session updaters' `state NOT IN
// ('stopped','failed')` predicate would match nothing and discard every log
// tail. Addressed by session id and idempotent.
//
// A row that failed on a library drive keeps its code and takes no agent text.
func (s *Store) SetFailureDetail(ctx context.Context, id string, failureCode, appLogTail *string) error {
	if !isValidUUID(id) {
		return ErrNotFound
	}
	tag, err := s.pool.Exec(ctx, `
		UPDATE sessions
		SET failure_code = COALESCE($2, failure_code),
		    app_log_tail = COALESCE($3, app_log_tail)
		WHERE id = $1::uuid AND failure_code IS DISTINCT FROM $4 AND failure_code IS DISTINCT FROM $5
	`, id, failureCode, appLogTail, failureDriveUnsupported, failureDriveUnavailable)
	if err != nil {
		return fmt.Errorf("set session failure detail: %w", err)
	}
	if tag.RowsAffected() > 0 {
		s.notifyWake(id)
	}
	return nil
}

// SetStateDetail updates state_detail without changing the top-level state; a
// swap rides as a detail within `running`. Applies only while non-terminal: a
// terminal session is immutable.
func (s *Store) SetStateDetail(ctx context.Context, id, detail string) error {
	if !isValidUUID(id) {
		return nil // no such row to update; mirrors the 0-rows-affected no-op below
	}
	tag, err := s.pool.Exec(ctx, `
		UPDATE sessions SET state_detail = $2,
		    launch_progress = CASE WHEN $2 = 'app booting' THEN launch_progress END
		WHERE id = $1::uuid AND state NOT IN ('stopped','failed')
	`, id, detail)
	if err != nil {
		return fmt.Errorf("set state_detail: %w", err)
	}
	if tag.RowsAffected() > 0 {
		s.notifyWake(id)
	}
	return nil
}

// CommitSwappedApp commits the target an agent proved it swapped to: the row's
// app_id, the Steam home the target mounts as its shared one (newSharedAppID,
// "" for none), and the release of the hold on a shared Steam home the swap
// away from. `swap complete` is reported only after the agent stopped the
// outgoing container and the new app presented, so the Steam data dir the old
// container mounted is unmounted by then: holding it until the session ends
// would lock the user out of their library for a desktop they already left
// (control-api.md §Storage, "A shared Steam library"). The state stays
// `running` and the reservation is unchanged; it applies only while `running`.
func (s *Store) CommitSwappedApp(ctx context.Context, id, newAppID, newSharedAppID, detail string) error {
	return s.commitSwap(ctx, id, newAppID, newSharedAppID, detail, swapCommit{})
}

// swapCommit is what a commit records for the lifecycle fields (#1760): the swap
// becomes the committed swap_id, the generation moves on and its reveal restarts,
// open at once when OpenReveal (a legacy agent's container swap).
// errSwapNotInProgress: the commit named a swap that is not the in-progress one.
var errSwapNotInProgress = errors.New("swap not in progress")

type swapCommit struct {
	SwapID     string
	OpenReveal bool
}

func (s *Store) commitSwap(ctx context.Context, id, newAppID, newSharedAppID, detail string, sc swapCommit) error {
	if !isValidUUID(id) {
		return nil // no such row to update; mirrors the 0-rows-affected no-op below
	}
	tx, err := s.pool.Begin(ctx)
	if err != nil {
		return fmt.Errorf("begin swapped app commit: %w", err)
	}
	defer tx.Rollback(ctx) //nolint:errcheck
	var userID string
	var oldShared *string
	err = tx.QueryRow(ctx, `SELECT user_id::text,shared_home_app_id::text FROM sessions
		WHERE id=$1::uuid AND state = 'running' FOR UPDATE`, id).Scan(&userID, &oldShared)
	if errors.Is(err, pgx.ErrNoRows) {
		return nil
	}
	if err != nil {
		return fmt.Errorf("lock swapped app: %w", err)
	}
	if oldShared != nil && (newSharedAppID == "" || *oldShared != newSharedAppID) {
		// Only this session's hold, and only on a Steam home the target does not
		// mount as its own (amendment 62): the CAS cannot release anyone else's.
		if _, err := tx.Exec(ctx, `UPDATE managed_home_claims SET pending_home_session_id=NULL,
			pending_home_token=NULL,pending_home_started_at=NULL
			WHERE user_id=$1::uuid AND canonical_app_id=$2::uuid AND pending_home_session_id=$3::uuid
			  AND NOT EXISTS (SELECT 1 FROM apps WHERE id=$4::uuid AND COALESCE(parent_app_id,id)=$2::uuid)`,
			userID, *oldShared, id, newAppID); err != nil {
			return fmt.Errorf("release swapped-out shared home hold: %w", err)
		}
	}
	tag, err := tx.Exec(ctx, `
		UPDATE sessions SET app_id = $2::uuid, shared_home_app_id = NULLIF($3, '')::uuid,
			state_detail = $4, launch_progress = NULL,
			generation = generation + 1,
			swap_id = NULLIF($5, '')::uuid,
			last_swap = CASE WHEN last_swap->>'swap_id' = $5
				THEN jsonb_set(jsonb_set(last_swap, '{outcome}', '"completed"'), '{generation}', to_jsonb(generation + 1))
				ELSE last_swap END,
			reveal_reason = CASE WHEN $6 THEN 'legacy' END,
			reveal_deadline_at = now() + make_interval(secs => $7)
		WHERE id = $1::uuid AND state = 'running'
		  AND ($5 = '' OR last_swap->>'outcome' = 'in_progress' AND last_swap->>'swap_id' = $5)
	`, id, newAppID, newSharedAppID, detail, sc.SwapID, sc.OpenReveal, revealDeadline.Seconds())
	if err != nil {
		return fmt.Errorf("commit swapped app: %w", err)
	}
	if tag.RowsAffected() == 0 {
		return errSwapNotInProgress // the shared-home release above rolls back with it
	}
	if err := tx.Commit(ctx); err != nil {
		return fmt.Errorf("commit swapped app: %w", err)
	}
	return nil
}

// reapSessions ends the sessions of hostID that `where` selects, releasing each
// reservation. It is the only writer of host_lost: every reap path goes through it.
//
// amendment 99 (#1697): a `stopping` row's teardown was already asked for, by a
// user, the control plane or the agent, so it ends as that stop would:
// `stopped`, its detail and error kept, never host_lost. Every other row is
// `failed`/host_lost with reason.
//
// The returned Sessions carry only ID, UserID, AppID, HostID, State and
// StateDetail: decoding more would let one unreadable row block the reap of the
// whole host. `where` is a literal of this file and may use $4 onward.
// endReason is recorded only on a row it fails; a stopping row keeps its own, else other.
//
// A `stopping` row it ends is held (teardown_held): its host was already tearing
// it down and may still be. That host's next session list, or its own end
// report, releases it (#1880).
func (s *Store) reapSessions(ctx context.Context, hostID, reason, endReason, where string, args ...any) ([]Session, error) {
	if !isValidUUID(hostID) {
		return nil, nil // no such host's sessions to reap
	}
	tx, err := s.pool.Begin(ctx)
	if err != nil {
		return nil, fmt.Errorf("reap sessions: %w", err)
	}
	defer tx.Rollback(ctx) //nolint:errcheck
	// Locked in id order (lock order: crud deleteHost).
	rows, err := tx.Query(ctx, `
		WITH t AS (SELECT id FROM sessions WHERE host_id = $1::uuid AND `+where+` ORDER BY id FOR UPDATE)
		UPDATE sessions SET
		    state         = CASE WHEN state = 'stopping' THEN 'stopped' ELSE 'failed' END,
		    state_detail  = CASE WHEN state = 'stopping' THEN state_detail ELSE 'host_lost' END,
		    error_message = CASE WHEN state = 'stopping' THEN error_message ELSE $2 END,
		    ended_at      = now(),
		    launch_progress = NULL,
		    end_reason    = CASE WHEN state = 'stopping' THEN COALESCE(end_reason, 'other') ELSE COALESCE(end_reason, $3) END,
		    adopter_stop_pending = adopter_stop_pending OR (`+adopterOwesProofSQL+`),
		    teardown_held = (sessions.state = 'stopping')
		FROM t WHERE sessions.id = t.id
		RETURNING sessions.id::text, user_id::text, app_id::text, host_id::text, state, state_detail`,
		append([]any{hostID, reason, endReason}, args...)...)
	if err != nil {
		return nil, fmt.Errorf("reap sessions: %w", err)
	}
	out, err := pgx.CollectRows(rows, func(row pgx.CollectableRow) (Session, error) {
		var sess Session
		err := row.Scan(&sess.ID, &sess.UserID, &sess.AppID, &sess.HostID, &sess.State, &sess.StateDetail)
		return sess, err
	})
	if err != nil {
		return nil, fmt.Errorf("reap sessions: %w", err)
	}
	ids := make([]string, len(out))
	for i, sess := range out {
		ids[i] = sess.ID
	}
	if err := detachUnboundFolders(ctx, tx, ids...); err != nil {
		return nil, err
	}
	if err := tx.Commit(ctx); err != nil {
		return nil, fmt.Errorf("reap sessions: %w", err)
	}
	return out, nil
}

// ReapHost ends every non-terminal session on a host (schema.md invariant #3: the
// control plane must not depend on a callback a dead agent cannot send).
func (s *Store) ReapHost(ctx context.Context, hostID, reason string) ([]Session, error) {
	return s.reapSessions(ctx, hostID, reason, EndReasonHostLost, `state NOT IN ('stopped','failed')`)
}

// ReapHostExceptRunning ends a host's non-terminal sessions EXCEPT the
// `running` ones (#128).
//
// A row reaches `running` only after the agent itself reported it (state.go), so
// on reconnect it is the agent's heartbeat — not this function — that decides
// whether it survived. Everything else non-terminal (assigned, starting,
// stopping) was mid-flight in a goroutine that died with the old connection and
// has no owner left to finish it.
//
// The `running` exclusion is the whole point: reaping those was one of the three
// independent reasons a session died on a control-plane restart.
// Returns the sessions it actually ended. The caller ends those through
// endReaped, and it must NOT touch the `running` rows this deliberately spared:
// forgetting a live session's relay entry closes its browser's signalling
// connection with "session is terminal" (#402's Forget path), which would end the
// very stream the grace window exists to preserve.
func (s *Store) ReapHostExceptRunning(ctx context.Context, hostID, reason, endReason string) ([]Session, error) {
	return s.reapSessions(ctx, hostID, reason, endReason, `state NOT IN ('stopped','failed','running')`)
}

// ReapHeartbeatMissing atomically terminalizes running rows and started stops
// omitted by an explicit heartbeat; pre-running stops remain launch-in-flight.
//
// The agent's own last report may have been lost (#1863). Nothing on the row tells a
// session nobody connected to from one that streamed, so the reason must stay
// session_lost, or a stopping row's own, never a guessed client_never_connected.
func (s *Store) ReapHeartbeatMissing(ctx context.Context, hostID string, running []string) ([]Session, error) {
	return s.reapSessions(ctx, hostID, "agent no longer running this session", EndReasonSessionLost,
		`(state = 'running' OR (state = 'stopping' AND started_at IS NOT NULL))
		  AND NOT (id::text = ANY($4::text[]))`, running)
}

// RunningSessionIDsOnHost lists only the `running` rows — the exact set the
// agent's heartbeat is authoritative over (#128).
func (s *Store) RunningSessionIDsOnHost(ctx context.Context, hostID string) ([]string, error) {
	if !isValidUUID(hostID) {
		return nil, nil
	}
	rows, err := s.pool.Query(ctx,
		`SELECT id::text FROM sessions WHERE host_id = $1::uuid AND state = 'running'`, hostID)
	if err != nil {
		return nil, fmt.Errorf("list running sessions on host: %w", err)
	}
	defer rows.Close()
	var out []string
	for rows.Next() {
		var id string
		if err := rows.Scan(&id); err != nil {
			return nil, fmt.Errorf("list running sessions on host: %w", err)
		}
		out = append(out, id)
	}
	return out, rows.Err()
}

// StoppingNeverStartedOnHost lists the host's `stopping` rows that never reached
// `running`: the ones the agent's heartbeat cannot vouch for either way.
func (s *Store) StoppingNeverStartedOnHost(ctx context.Context, hostID string) ([]string, error) {
	if !isValidUUID(hostID) {
		return nil, nil
	}
	rows, err := s.pool.Query(ctx, `
		SELECT id::text FROM sessions
		WHERE host_id = $1::uuid AND state = 'stopping' AND started_at IS NULL`, hostID)
	if err != nil {
		return nil, fmt.Errorf("list unstarted stopping sessions on host: %w", err)
	}
	ids, err := pgx.CollectRows(rows, pgx.RowTo[string])
	if err != nil {
		return nil, fmt.Errorf("list unstarted stopping sessions on host: %w", err)
	}
	return ids, nil
}

// EndUnstartedStop ends a `stopping` row that never reached `running` as
// `stopped`, keeping its stop reason. ErrNotFound when the row is no longer one.
func (s *Store) EndUnstartedStop(ctx context.Context, id string) (Session, error) {
	if !isValidUUID(id) {
		return Session{}, ErrNotFound
	}
	tx, err := s.pool.Begin(ctx)
	if err != nil {
		return Session{}, fmt.Errorf("end unstarted stop: %w", err)
	}
	defer tx.Rollback(ctx) //nolint:errcheck
	sess, err := scanSession(tx.QueryRow(ctx, `
		UPDATE sessions SET state = 'stopped', ended_at = now(), launch_progress = NULL
		WHERE id = $1::uuid AND state = 'stopping' AND started_at IS NULL
		RETURNING `+sessionCols, id))
	if err != nil {
		return sess, err
	}
	if err := detachUnboundFolders(ctx, tx, id); err != nil {
		return Session{}, err
	}
	if err := tx.Commit(ctx); err != nil {
		return Session{}, fmt.Errorf("end unstarted stop: %w", err)
	}
	s.notifyWake(sess.ID)
	return sess, nil
}

// Host mirrors the schema.md `hosts` columns; the response DTO is built from it.
type Host struct {
	ID             string
	NodeName       string
	Status         string // online|offline|draining
	AgentVersion   *string
	CPUCores       *int32
	MemMB          *int32
	LastRegistered *time.Time
	LastHeartbeat  *time.Time
}

// HostsWithActiveSessions lists every host that still owns a non-terminal
// session, with the heartbeat stamp the stale-host sweep measures from (#128).
//
// LastHeartbeat is nullable and IS null for a host that has never heartbeated,
// so the caller must fall back to the control plane's own boot time rather than
// treating a zero value as "ancient".
func (s *Store) HostsWithActiveSessions(ctx context.Context) ([]Host, error) {
	rows, err := s.pool.Query(ctx, `
		SELECT h.id::text, h.node_name, h.status, h.last_heartbeat_at
		FROM hosts h
		WHERE EXISTS (
		    SELECT 1 FROM sessions se
		    WHERE se.host_id = h.id AND se.state NOT IN ('stopped','failed')
		)`)
	if err != nil {
		return nil, fmt.Errorf("list hosts with active sessions: %w", err)
	}
	defer rows.Close()
	var out []Host
	for rows.Next() {
		var h Host
		if err := rows.Scan(&h.ID, &h.NodeName, &h.Status, &h.LastHeartbeat); err != nil {
			return nil, fmt.Errorf("scan host with active sessions: %w", err)
		}
		out = append(out, h)
	}
	return out, rows.Err()
}

// GetHost reads a host row. Returns ErrNotFound if absent.
func (s *Store) GetHost(ctx context.Context, hostID string) (Host, error) {
	if !isValidUUID(hostID) {
		return Host{}, ErrNotFound
	}
	var h Host
	err := s.pool.QueryRow(ctx, `
		SELECT id::text, node_name, status, agent_version, cpu_cores, mem_mb,
		       last_registered_at, last_heartbeat_at
		FROM hosts WHERE id = $1::uuid
	`, hostID).Scan(&h.ID, &h.NodeName, &h.Status, &h.AgentVersion,
		&h.CPUCores, &h.MemMB, &h.LastRegistered, &h.LastHeartbeat)
	if errors.Is(err, pgx.ErrNoRows) {
		return Host{}, ErrNotFound
	}
	if err != nil {
		return Host{}, fmt.Errorf("get host: %w", err)
	}
	return h, nil
}

// SetHostStatus is the unconditional write; the caller validates the transition.
func (s *Store) SetHostStatus(ctx context.Context, hostID, status string) error {
	if !isValidUUID(hostID) {
		return nil // no such host row to update
	}
	if _, err := s.pool.Exec(ctx,
		`UPDATE hosts SET status = CASE WHEN $2='offline' AND EXISTS (
			SELECT 1 FROM host_admission_restrictions ar WHERE ar.host_id=hosts.id
		) THEN 'draining' ELSE $2 END WHERE id = $1::uuid`, hostID, status,
	); err != nil {
		return fmt.Errorf("set host status: %w", err)
	}
	return nil
}

// NonTerminalSessionIDsOnHost is the set a force-drain stops.
func (s *Store) NonTerminalSessionIDsOnHost(ctx context.Context, hostID string) ([]string, error) {
	if !isValidUUID(hostID) {
		return nil, nil
	}
	rows, err := s.pool.Query(ctx, `
		SELECT id::text FROM sessions
		WHERE host_id = $1::uuid AND state NOT IN ('stopped','failed')
	`, hostID)
	if err != nil {
		return nil, fmt.Errorf("list host sessions: %w", err)
	}
	defer rows.Close()
	var ids []string
	for rows.Next() {
		var id string
		if err := rows.Scan(&id); err != nil {
			return nil, fmt.Errorf("scan host session id: %w", err)
		}
		ids = append(ids, id)
	}
	if err := rows.Err(); err != nil {
		return nil, fmt.Errorf("iterate host sessions: %w", err)
	}
	return ids, nil
}

// liveHomeSessionSQL asks whether this user already has a live session backed by
// this home. One statement shared by the LAUNCH guard (scheduler.go guard 2b) and
// the SWAP guard (HasLiveUserAppSession), so the two paths into the same
// corruption cannot disagree. Two load-bearing substitutions (§2):
//
//  1. Keys on `COALESCE(a.parent_app_id, a.id)` — homeAppID in SQL — never on
//     s.app_id, or a tile and its parent are different ids, the guard never fires
//     between them, and two Steam clients run on one steamapps tree (a mid-write
//     death marks the install unclean and forces a full checksum re-verify).
//
//  2. Compares the FAMILY: both sides are homeAppIDs, so tile-vs-sibling collides
//     as tile-vs-parent does. `s.app_id = $2` would catch only the parent.
//
//  3. A session also holds the home it mounts as a shared home
//     (sessions.shared_home_app_id): no two sessions ever mount one Steam data
//     dir at once, whichever of them owns it. The swapping session ($3) never
//     counts, through either home: the agent proves the outgoing container's
//     exit before the target starts (control-api.md §Storage, amendment 62).
//
//  4. A session that ended before its host said so still holds the home while
//     that host lists it (sessions.teardown_held): its container may still be
//     mounted.
//
// It returns the conflicting SESSION ID, not a count (§2.1's 409 body carries
// it), with its kind and whether it is stopping (homeInUse). $3 (excludeID) is
// "" at the launch call site, so the exclusion must stay a short-circuited text
// comparison: an unconditional `::uuid` cast would error on the empty string
// instead of being the always-true no-op that path needs.
const liveHomeSessionSQL = `
	SELECT s.id::text, s.kind, s.state = 'stopping', COALESCE(a.parent_app_id, a.id) <> $2::uuid,
	       s.teardown_held,
	       COALESCE((SELECT h.status IN ('online','draining') FROM hosts h WHERE h.id = s.host_id), false)
	FROM sessions s
	JOIN apps a ON a.id = s.app_id
	WHERE s.user_id = $1::uuid
	  AND (COALESCE(a.parent_app_id, a.id) = $2::uuid OR s.shared_home_app_id = $2::uuid)
	  AND ($3 = '' OR s.id != $3::uuid)
	  AND (s.state IN ('pending','assigned','starting','running','stopping') OR s.teardown_held)
	ORDER BY s.teardown_held
	LIMIT 1`

// HasLiveUserAppSession is the swap-path single-writer guard (P5-04): the
// conflict with an active session the user already has ON THE SAME HOME as
// homeAppID, other than excludeID, or nil. excludeID is the session being
// swapped, so a same-app swap of the only session is never blocked. Keyed on the
// home-owning app (see liveHomeSessionSQL), so a swap into a tile collides with
// its parent and its siblings.
func (s *Store) HasLiveUserAppSession(ctx context.Context, userID, homeAppID, excludeID string) (*HomeInUseError, error) {
	// The same per-user advisory lock the scheduler holds for launches. Without
	// it, a swap-into-C racing a launch-of-C could both pass and produce two home
	// writers. Xact-scoped, so this serializes against any in-flight
	// scheduleAttempt for the user.
	tx, err := s.pool.Begin(ctx)
	if err != nil {
		return nil, fmt.Errorf("begin swap-guard tx: %w", err)
	}
	defer tx.Rollback(ctx) //nolint:errcheck — no-op after commit

	if _, err := tx.Exec(ctx,
		`SELECT pg_advisory_xact_lock($1, hashtext($2::text))`, lockNamespaceUser, userID); err != nil {
		return nil, fmt.Errorf("swap-guard lock: %w", err)
	}

	conflict, err := homeInUse(ctx, tx, userID, homeAppID, excludeID)
	if err != nil {
		return nil, fmt.Errorf("has live user app session: %w", err)
	}
	if err := tx.Commit(ctx); err != nil {
		return nil, fmt.Errorf("commit swap-guard tx: %w", err)
	}
	return conflict, nil
}

// homeInUse runs liveHomeSessionSQL: nil when no live session holds the home. A
// parked holder is never named (control-api.md §Warm Steam, "Claim").
func homeInUse(ctx context.Context, q rowQuerier, userID, homeAppID, excludeID string) (*HomeInUseError, error) {
	var id, kind string
	var stopping, shares, held, connected bool
	err := q.QueryRow(ctx, liveHomeSessionSQL, userID, homeAppID, excludeID).Scan(&id, &kind, &stopping, &shares, &held, &connected)
	if errors.Is(err, pgx.ErrNoRows) {
		return nil, nil
	}
	if err != nil {
		return nil, err
	}
	if held {
		slog.WarnContext(ctx, "home refused: its last session ended, and the host has not finished ending it",
			"session_id", id, "user_id", userID, "home_app_id", homeAppID, "host_connected", connected)
		// Ended, so nothing to go to. A connected host frees it with its next
		// heartbeat or end report: waited out as a settling hold is.
		if connected {
			return nil, &homeHoldSettlingError{holder: id, teardown: true}
		}
		return nil, ErrHomeConflict
	}
	if kind == KindParked {
		return &HomeInUseError{Stopping: stopping, parkedID: id}, nil
	}
	return &HomeInUseError{SessionID: id, Stopping: stopping, holderShares: shares}, nil
}

// IdempotentReplayError names the session an earlier launch with the same key made.
type IdempotentReplayError struct{ SessionID string }

func (e *IdempotentReplayError) Error() string {
	return "launch already made session " + e.SessionID
}

// idempotentReplay answers a launch whose key this user has already used:
// *IdempotentReplayError for the same request, ErrIdempotencyKeyReused for a
// different one, nil for a free key. semantics: control-api.md §Launch idempotency key
func idempotentReplay(ctx context.Context, q rowQuerier, userID, key string, requestHash []byte) error {
	if key == "" {
		return nil
	}
	var id string
	var stored []byte
	err := q.QueryRow(ctx, `
		SELECT id::text, idempotency_request_hash FROM sessions
		WHERE user_id = $1::uuid AND idempotency_key = $2`, userID, key).Scan(&id, &stored)
	if errors.Is(err, pgx.ErrNoRows) {
		return nil
	}
	if err != nil {
		return fmt.Errorf("idempotency key lookup: %w", err)
	}
	if !bytes.Equal(stored, requestHash) {
		return ErrIdempotencyKeyReused
	}
	return &IdempotentReplayError{SessionID: id}
}

// rowQuerier is the QueryRow half of a pool or a transaction.
type rowQuerier interface {
	QueryRow(ctx context.Context, sql string, args ...any) pgx.Row
}

// HomeHostForApp returns the canonical owner for the pre-schedule tile pin, or
// "" when no home was ever recorded. The reservation transaction repeats this
// read; this first answer is only an early refusal/UX aid. It ignores a
// pending-home hold: whether a hold is in use, settling or stuck is decided,
// and waited for, only inside ScheduleAndCreate (#434).
//
// It is the pre-schedule half of §5: a derived tile provisions nothing, so a host
// with no home for (user, parent) has literally nothing to mount, and placing it
// anywhere else is not a degraded outcome but a guaranteed failure. "" here means
// the launch must be refused BEFORE placement with 409 home_not_provisioned —
// never fall back to letting the scheduler pick.
func (s *Store) HomeHostForApp(ctx context.Context, userID, homeAppID string) (string, error) {
	tx, err := s.pool.Begin(ctx)
	if err != nil {
		return "", fmt.Errorf("begin home owner read: %w", err)
	}
	defer tx.Rollback(ctx) //nolint:errcheck
	p := CreateParams{UserID: userID, AppID: homeAppID, ManagedHome: true}
	owner, _, err := homeClaimLocation(ctx, tx, p)
	if errors.Is(err, ErrHomeConflict) {
		if rollbackErr := tx.Rollback(ctx); rollbackErr != nil {
			return "", fmt.Errorf("rollback home owner read: %w", rollbackErr)
		}
		if diagnosisErr := s.persistHomeConflict(ctx, p); diagnosisErr != nil {
			return "", diagnosisErr
		}
	}
	return owner, err
}

// CanonicalAppName resolves the caller's requested app to the parent whose
// managed home it uses. Call only after the entitlement gate has passed.
func (s *Store) CanonicalAppName(ctx context.Context, appID string) (string, error) {
	if !isValidUUID(appID) {
		return "", ErrNotFound
	}
	var name string
	err := s.pool.QueryRow(ctx, `SELECT root.name FROM apps a JOIN apps root
		ON root.id=COALESCE(a.parent_app_id,a.id) WHERE a.id=$1::uuid`, appID).Scan(&name)
	if errors.Is(err, pgx.ErrNoRows) {
		return "", ErrNotFound
	}
	if err != nil {
		return "", fmt.Errorf("resolve canonical app name: %w", err)
	}
	return name, nil
}

// probeMaxAgeDays is the staleness cut for user_devices probes (AS-02). A probe
// whose measured_at is more than this many days old is treated as absent.
const probeMaxAgeDays = 30

// DeviceProbe is the parsed capability probe from user_devices.capabilities
// (schema.md §user_devices). Zero fields mean the capability was not measured.
type DeviceProbe struct {
	BandwidthKbps    int32
	RTTMs            int32
	MaxDecodeHeight  int32
	DisplayRefreshHz float64
	BrowserName      string // capabilities.browser.name; feeds profile eligibility only
	// ClientType is the native-client identity tag (capabilities.client_type),
	// "" for the web probe. Never an eligibility gate for the tier ladder; read
	// only by nativeHighEligible.
	ClientType string
	// H264DecodeProfiles is capabilities.decode.h264.profiles, empty when the
	// decode matrix is absent. Used solely by nativeHighEligible.
	H264DecodeProfiles []string
	// HEVC / AV1 are capabilities.codecs.{hevc,av1}: did the device advertise
	// hardware decode. Both false on an absent or stale probe, and the resolver
	// hard-gates those codecs on them being true (clamps 2+3).
	HEVC bool
	AV1  bool
	// H264Refused is a boolean false in capabilities.codecs.h264, the one value
	// that refuses H.264 (control-api.md §Codec resolution, amendment 35).
	H264Refused bool
	// WebTransport is capabilities.webtransport.available AND .datagrams.
	WebTransport bool
	// WebCodecs is capabilities.webcodecs: catalog codec spelling (h264|hevc|av1) plus
	// opus_decode, true only where the client proved isConfigSupported.
	WebCodecs map[string]bool
	// WebGPU is capabilities.webgpu.available (amendment 55).
	WebGPU bool
	// MeasuredAt is the server-stamped measured_at; RTTMsExact is rtt_ms unrounded, 0 when
	// absent. The PyroWave Auto rule reads both (a LAN rtt_ms under 1 rounds to 0).
	MeasuredAt time.Time
	RTTMsExact float64
}

// parseDeviceProbe projects user_devices.capabilities onto DeviceProbe. Missing,
// stale and unparseable all yield nil, an absent probe rather than an error: the
// caller degrades to the default tier rather than refusing a launch.
func parseDeviceProbe(rawCaps []byte) *DeviceProbe {
	var caps struct {
		BandwidthKbps   *float64 `json:"bandwidth_kbps"`
		RTTMs           *float64 `json:"rtt_ms"`
		MaxDecodeHeight *float64 `json:"max_decode_height"`
		MeasuredAt      string   `json:"measured_at"`
		Display         struct {
			RefreshHz *float64 `json:"refresh_hz"`
		} `json:"display"`
		// any, so a browser of the wrong shape loses its name, not the whole probe.
		Browser any `json:"browser"`
		// Optional native-client fields; the web probe omits them. Parsed
		// leniently: any absent or odd shape yields the zero value, not an error.
		ClientType string `json:"client_type"`
		Decode     struct {
			H264 struct {
				Profiles []string `json:"profiles"`
			} `json:"h264"`
		} `json:"decode"`
		// The probe uses the browser's "hevc" naming, not the wire "h265";
		// codec.go bridges the two vocabularies.
		Codecs struct {
			HEVC bool `json:"hevc"`
			AV1  bool `json:"av1"`
			// any, so a non-boolean h264 accepts H.264 instead of losing the whole probe.
			H264 any `json:"h264"`
		} `json:"codecs"`
		// any, so a wrong shape loses only this key, not the whole probe.
		WebTransport any `json:"webtransport"`
		WebCodecs    any `json:"webcodecs"`
		WebGPU       any `json:"webgpu"`
	}
	if err := json.Unmarshal(rawCaps, &caps); err != nil {
		// Malformed JSON: an absent probe, not an error worth propagating.
		return nil
	}

	// measured_at is server-stamped RFC3339; empty or unparseable counts as stale.
	if caps.MeasuredAt == "" {
		return nil
	}
	measuredAt, err := time.Parse(time.RFC3339, caps.MeasuredAt)
	if err != nil {
		return nil
	}
	if time.Since(measuredAt) > time.Duration(probeMaxAgeDays)*24*time.Hour {
		return nil // stale probe → no-op → default tier
	}

	p := &DeviceProbe{MeasuredAt: measuredAt}
	if caps.Display.RefreshHz != nil && *caps.Display.RefreshHz > 0 && *caps.Display.RefreshHz <= 1000 {
		p.DisplayRefreshHz = *caps.Display.RefreshHz
	}
	if caps.BandwidthKbps != nil {
		p.BandwidthKbps = int32(*caps.BandwidthKbps)
	}
	// Anything below 100 kbps is a probe artifact, not a measurement: no client
	// that can run WebRTC sits there (#146). Treat it as unmeasured so the ladder
	// falls back to the default instead of floor-tiering the user.
	if p.BandwidthKbps > 0 && p.BandwidthKbps < 100 {
		p.BandwidthKbps = 0
	}
	if caps.RTTMs != nil {
		p.RTTMs = int32(*caps.RTTMs)
		p.RTTMsExact = *caps.RTTMs
	}
	if caps.MaxDecodeHeight != nil {
		p.MaxDecodeHeight = int32(*caps.MaxDecodeHeight)
	}
	// client_type and the H.264 decode profiles, for native-high eligibility only.
	// Never affects freshness or the tier gate above.
	if b, ok := caps.Browser.(map[string]any); ok {
		p.BrowserName, _ = b["name"].(string)
	}
	p.ClientType = caps.ClientType
	p.H264DecodeProfiles = caps.Decode.H264.Profiles
	p.HEVC = caps.Codecs.HEVC
	p.AV1 = caps.Codecs.AV1
	p.H264Refused = caps.Codecs.H264 == false
	if wt, ok := caps.WebTransport.(map[string]any); ok {
		p.WebTransport = wt["available"] == true && wt["datagrams"] == true
	}
	if wc, ok := caps.WebCodecs.(map[string]any); ok {
		p.WebCodecs = make(map[string]bool, len(wc))
		for k, v := range wc {
			p.WebCodecs[k] = v == true
		}
	}
	if g, ok := caps.WebGPU.(map[string]any); ok {
		p.WebGPU = g["available"] == true
	}
	return p
}

// HostStreamCaps is the single-query projection of the host and placed-GPU
// capability columns read on every session launch (gatherStreamInputs). It
// replaces six sequential point reads against hosts and gpus while preserving
// each individual method's floor and degradation semantics.
type HostStreamCaps struct {
	HostCodecs        []string
	GPUCodecs         []string
	HostEncoder       hostEncoderCaps
	GPUDriverIdentity string
	WTHost            wtendpoint.Host
	HostFound         bool
}

// HostStreamCapabilities reads a host's codec set, hardware encoder flag,
// codec throughput hints, WebTransport endpoint columns, and (when gpuIndex is
// non-nil) the placed GPU's codec set and driver identity in one query.
// Missing rows and malformed columns fail safe asymmetrically: unknown codecs
// floor at ["h264"] (dispatching an unencodable codec is a dead session), while
// unknown encoder caps, pixel rates, and driver identity leave their clamps
// open (clamping on missing data would break hosts that have not reported yet).
func (s *Store) HostStreamCapabilities(ctx context.Context, hostID string, gpuIndex *int32) (HostStreamCaps, error) {
	fallback := HostStreamCaps{
		HostCodecs: []string{wireCodecH264},
		GPUCodecs:  []string{wireCodecH264},
	}
	if !isValidUUID(hostID) {
		return fallback, nil
	}
	var gpuArg any
	if gpuIndex != nil {
		gpuArg = *gpuIndex
	}
	var (
		hostCodecsRaw                       []byte
		enc                                 *string
		pixelRatesRaw                       []byte
		online                              bool
		transports, addresses, certificates []byte
		wtPort                              *int
		publicURL                           *string
		publicCert                          string
		gpuCodecsRaw                        []byte
		driverIdentity                      *string
	)
	err := s.pool.QueryRow(ctx, `
		SELECT h.codecs,
		       h.effective_settings ->> 'encoder',
		       h.codec_pixel_rates,
		       (h.status = 'online' AND h.agent_disconnected_at IS NULL),
		       h.transports, h.wt_port, h.wt_addresses, h.wt_certificates,
		       h.wt_public_url, h.wt_public_certificate,
		       CASE WHEN g.host_id IS NOT NULL THEN `+gpuCodecSetSQL("g", "h", true)+` END,
		       g.driver_identity
		FROM hosts h
		LEFT JOIN gpus g ON g.host_id = h.id AND g.index = $2
		WHERE h.id = $1::uuid
	`, hostID, gpuArg).Scan(
		&hostCodecsRaw, &enc, &pixelRatesRaw,
		&online, &transports, &wtPort, &addresses, &certificates, &publicURL, &publicCert,
		&gpuCodecsRaw, &driverIdentity,
	)
	if errors.Is(err, pgx.ErrNoRows) {
		return fallback, nil
	}
	if err != nil {
		return HostStreamCaps{}, fmt.Errorf("query host stream capabilities: %w", err)
	}

	out := HostStreamCaps{
		HostCodecs: []string{wireCodecH264},
		GPUCodecs:  []string{wireCodecH264},
		WTHost:     wtendpoint.DecodeHost(online, transports, wtPort, addresses, certificates, publicURL, publicCert),
		HostFound:  true,
	}
	if len(hostCodecsRaw) > 0 {
		var hc []string
		if json.Unmarshal(hostCodecsRaw, &hc) == nil && len(hc) > 0 {
			out.HostCodecs = hc
		}
	}
	if len(gpuCodecsRaw) > 0 {
		var gc []string
		if json.Unmarshal(gpuCodecsRaw, &gc) == nil {
			out.GPUCodecs = gc
		}
	}
	if enc != nil && *enc != "" {
		out.HostEncoder.Known = true
		out.HostEncoder.HardwareEncoder = *enc != "openh264"
		out.HostEncoder.Name = *enc
	}
	out.HostEncoder.PixelRates = parseCodecPixelRates(pixelRatesRaw)
	if driverIdentity != nil {
		out.GPUDriverIdentity = *driverIdentity
	}
	return out, nil
}

// GPUCodecs is the wire codec set gpuCodecSetSQL resolves for one GPU (#296
// amendment 12): its own reported set, or its host's when it reports none,
// falling back to ["h264"] when neither ever has. Feeds the stream plan (#303);
// SQL/Go twin is gpuCodecSetSQL/gpuCodecSet, guarded by TestGPUCodecSetMatchesSQL.
func (s *Store) GPUCodecs(ctx context.Context, hostID string, gpuIndex int32) ([]string, error) {
	if !isValidUUID(hostID) {
		return []string{wireCodecH264}, nil
	}
	var raw []byte
	err := s.pool.QueryRow(ctx, `
		SELECT `+gpuCodecSetSQL("g", "h", true)+`
		FROM gpus g JOIN hosts h ON h.id = g.host_id
		WHERE g.host_id = $1::uuid AND g.index = $2
	`, hostID, gpuIndex).Scan(&raw)
	if errors.Is(err, pgx.ErrNoRows) {
		return []string{wireCodecH264}, nil
	}
	if err != nil {
		return nil, fmt.Errorf("query gpu codecs: %w", err)
	}
	var codecs []string
	if err := json.Unmarshal(raw, &codecs); err != nil {
		return []string{wireCodecH264}, nil
	}
	return codecs, nil
}

// parseCodecPixelRates projects `capacity.codec_throughput` down to the one
// number the launch decision uses, split from the query so the tolerance rules
// are testable without a database. Tolerant per ENTRY, not per document: one
// malformed codec drops that codec to unknown and leaves the rest usable, rather
// than discarding a host's hints over a codec this control plane cannot parse.
func parseCodecPixelRates(raw []byte) map[string]float64 {
	if len(raw) == 0 {
		return nil
	}
	var doc map[string]struct {
		MaxPixelRateMpixS float64 `json:"max_pixel_rate_mpix_s"`
	}
	if err := json.Unmarshal(raw, &doc); err != nil || len(doc) == 0 {
		return nil
	}
	out := make(map[string]float64, len(doc))
	for codec, entry := range doc {
		// A non-positive rate means the agent could not vouch for this, never that
		// the encoder does zero pixels/s: dropping it keeps a zero-valued entry
		// from rejecting every rung of every chain.
		if entry.MaxPixelRateMpixS > 0 {
			out[codec] = entry.MaxPixelRateMpixS
		}
	}
	if len(out) == 0 {
		return nil
	}
	return out
}

// UpdateSessionCodec persists the resolved codec after placement, when
// resolution lifts a session above the inserted h264 floor. The caller writes
// only on a change, so the common h264 case issues no UPDATE.
func (s *Store) UpdateSessionCodec(ctx context.Context, id, codec string) error {
	if !isValidUUID(id) {
		return nil // no such row to update
	}
	tag, err := s.pool.Exec(ctx, `UPDATE sessions SET codec = $2 WHERE id = $1::uuid`, id, codec)
	if err != nil {
		return fmt.Errorf("update session codec: %w", err)
	}
	if tag.RowsAffected() > 0 {
		s.notifyWake(id)
	}
	return nil
}

// ApplyPyroWaveSwitch records an agent codec.switched on the session's PyroWave record:
// active, used, switch_reason, and wanted cleared by a step-down. A step-down also gives back
// the session's PyroWave slot: it never switches on again, so the GPU's slot would sit idle.
// semantics: control-api.md §The session's pyrowave, §The PyroWave ceiling
func (s *Store) ApplyPyroWaveSwitch(ctx context.Context, id string, active bool, reason string) error {
	if !isValidUUID(id) {
		return nil
	}
	tag, err := s.pool.Exec(ctx, `
		UPDATE sessions
		SET pyrowave = pyrowave || jsonb_build_object(
		        'active', $2::bool,
		        'used', COALESCE((pyrowave->>'used')::bool, false) OR $2::bool,
		        'switch_reason', $3::text,
		        'wanted', COALESCE((pyrowave->>'wanted')::bool, false)
		                  AND $3::text NOT IN ('rtt_too_high', 'congestion', 'client_decode_error', 'encoder_error')),
		    pyrowave_slot = pyrowave_slot
		                  AND $3::text NOT IN ('rtt_too_high', 'congestion', 'client_decode_error', 'encoder_error')
		WHERE id = $1::uuid AND pyrowave IS NOT NULL AND state NOT IN ('stopped', 'failed')
	`, id, active, reason)
	if err != nil {
		return fmt.Errorf("apply pyrowave switch: %w", err)
	}
	if tag.RowsAffected() > 0 {
		s.notifyWake(id)
	}
	return nil
}

// UpdateSessionNegotiatedCodec records the codec the BROWSER reports decoding
// (migration 0038). Untrusted telemetry input: the value must already have
// passed normaliseNegotiatedCodec. Guarded on a NON-TERMINAL session, as
// UpdateHealthState is — a terminal row is the historical record and a late POST
// from a browser flushing its buffer must not rewrite it. Callers write only on
// a change.
func (s *Store) UpdateSessionNegotiatedCodec(ctx context.Context, id, codec string) error {
	if !isValidUUID(id) {
		return nil // no such row to update
	}
	tag, err := s.pool.Exec(ctx, `
		UPDATE sessions SET negotiated_codec = $2
		WHERE id = $1::uuid AND state NOT IN ('stopped','failed')
	`, id, codec)
	if err != nil {
		return fmt.Errorf("update session negotiated codec: %w", err)
	}
	if tag.RowsAffected() > 0 {
		s.notifyWake(id)
	}
	return nil
}

// sessionCols is the column list shared by every session read and by INSERT ...
// RETURNING, kept in lockstep with scanSessionRow's Scan order.
const sessionCols = `id::text, user_id::text, app_id::text, host_id::text, gpu_id::text,
	state, state_detail, error_message,
	failure_code, app_log_tail, stop_reason, home_seed,
	kind, launch_progress,
	width, height, fps, bitrate_kbps, h264_profile,
	codec,
	profile_id,
	stream_profile_id,
	codec_decision, negotiated_codec,
	mic,
	device_id::text,
	reserved_vram_mb, reserved_encode_slots,
	playout0_ms,
	health_state, health_state_reason, health_state_changed_at,
	created_at, assigned_at, started_at, ended_at,
	shared_home_app_id::text,
	transport, transport_reason, transport_fallback_reason,
	pyrowave, pyrowave_slot,
	end_reason, agent_lifecycle, generation, swap_id::text, last_swap,
	revision, reveal_deadline_at, reveal_reason,
	idempotency_key`

// selectSessionSQL is the column list + FROM shared by all session reads.
const selectSessionSQL = `SELECT ` + sessionCols + ` FROM sessions`

// row is the common interface of pgx.Row and a row from pgx.Rows.
type row interface {
	Scan(dest ...any) error
}

func scanSession(r row) (Session, error) {
	sess, err := scanSessionRow(r)
	if errors.Is(err, pgx.ErrNoRows) {
		return Session{}, ErrNotFound
	}
	return sess, err
}

// LiveSessions backs the host-settings restart guard: a restart-class knob
// change is blocked unless confirmed while live sessions would be interrupted. A
// query error returns 0, fail-open, so a DB blip does not wedge admin edits.
func (s *Store) LiveSessions(hostID string) int {
	if !isValidUUID(hostID) {
		return 0
	}
	var n int
	err := s.pool.QueryRow(context.Background(),
		`SELECT count(*) FROM sessions WHERE host_id = $1::uuid AND state IN `+activeStatesSQL,
		hostID).Scan(&n)
	if err != nil {
		return 0
	}
	return n
}

// scanSessionRow scans sessionCols positionally, in lockstep with that constant.
// `extra` takes destinations a caller appended AFTER the shared list (today only
// ListAll's LEFT-JOINed names); keeping it variadic is what lets that query reuse
// selectSessionSQL verbatim rather than fork a drift-prone second column list.
func scanSessionRow(r row, extra ...any) (Session, error) {
	var s Session
	var st string
	var hs string
	var pyrowave []byte
	dest := []any{
		&s.ID, &s.UserID, &s.AppID, &s.HostID, &s.GPUID,
		&st, &s.StateDetail, &s.ErrorMessage,
		&s.FailureCode, &s.AppLogTail, &s.StopReason, &s.HomeSeed,
		&s.Kind, &s.LaunchProgress,
		&s.Width, &s.Height, &s.FPS, &s.BitrateKbps, &s.H264Profile,
		&s.Codec,
		&s.ProfileID,
		&s.StreamProfileID,
		&s.CodecDecision, &s.NegotiatedCodec,
		&s.Mic,
		&s.DeviceID,
		&s.ReservedVram, &s.ReservedSlots,
		&s.Playout0Ms,
		&hs, &s.HealthReason, &s.HealthChangedAt,
		&s.CreatedAt, &s.AssignedAt, &s.StartedAt, &s.EndedAt,
		&s.SharedHomeAppID,
		&s.Transport, &s.TransportReason, &s.TransportFallbackReason,
		&pyrowave, &s.PyroWaveSlot,
		&s.EndReason, &s.AgentLifecycle, &s.Generation, &s.SwapID, &s.LastSwap,
		&s.Revision, &s.RevealDeadlineAt, &s.RevealReason,
		&s.IdempotencyKey,
	}
	if err := r.Scan(append(dest, extra...)...); err != nil {
		return Session{}, err
	}
	if pyrowave != nil {
		// Written only by this server's plan and trace ingestion; an unreadable one reads as none.
		var rec PyroWaveRecord
		if json.Unmarshal(pyrowave, &rec) == nil {
			s.PyroWave = &rec
		}
	}
	s.State = State(st)
	s.HealthState = HealthState(hs)
	return s, nil
}

// UpdateHealthState stamps health_state_changed_at with an optional reason.
// Applies only while non-terminal: a terminal row is immutable, and the
// unsustainable→failed transition goes through the lifecycle path. Best-effort,
// decoupled by callers from the lifecycle transaction.
func (s *Store) UpdateHealthState(ctx context.Context, id string, hs HealthState, reason *string) error {
	if !isValidUUID(id) {
		return nil // no such row to update
	}
	tag, err := s.pool.Exec(ctx, `
		UPDATE sessions SET
			health_state = $2,
			health_state_reason = $3,
			health_state_changed_at = now()
		WHERE id = $1::uuid AND state NOT IN ('stopped','failed')
	`, id, string(hs), reason)
	if err != nil {
		return fmt.Errorf("update health state: %w", err)
	}
	if tag.RowsAffected() > 0 {
		s.notifyWake(id)
	}
	return nil
}
