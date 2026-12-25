// warm_steam.go — warm Steam (amendment 39, #759): parked sessions, the claim,
// park on exit, eviction and expiry. Semantics: control-api.md §Warm Steam.
package session

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"log/slog"
	"slices"

	"github.com/jackc/pgx/v5"

	"github.com/accreleus/quasar/control-plane/internal/agentws"
	"github.com/accreleus/quasar/control-plane/internal/librarydrive"
	"github.com/accreleus/quasar/control-plane/internal/profile"
)

const (
	KindPlay   = "play"
	KindParked = "parked"

	// session_stop reasons that stop a parked session. Recorded in stop_reason
	// and never served (clientStopReason).
	StopReasonParkedExpired    = "parked_expired"
	StopReasonParkedEvicted    = "parked_evicted"
	StopReasonParkedSuperseded = "parked_superseded"
	// stopReasonRuntimeReleased marks a play row whose held runtime the control
	// plane released; the launch path reads it while the cleanup proof is owed.
	stopReasonRuntimeReleased = "runtime_released"
	// parkCooldown keeps a heartbeat from re-parking into room an eviction freed
	// for a refused launch's retry.
	parkCooldown = "5 minutes"

	rewarmNextSteamLaunch = "next_steam_launch"
	parkedSteamFlags      = "-silent"
	claimedDetail         = "claimed"
	steamDialogsEnvKey    = "QUASAR_STEAM_DIALOGS"
	steamDialogsDismiss   = "dismiss_safe"
	// parkedClaimRetryAfterSeconds: the parked Steam is stopping and holds the
	// home only for its stop window, and the web client already retries.
	parkedClaimRetryAfterSeconds = "2"
)

// errParkRefused: a rule refused a parked session. The heartbeat swallows it.
var errParkRefused = errors.New("no parked session allowed now")

// ParkedClaimRefusedError is a launch that must wait for a warm-Steam runtime:
// a parked session it could not adopt (being stopped, or still warming), or a
// released held runtime whose cleanup proof is owed. That runtime holds the
// home, so the launch answers capacity_exhausted with Retry-After: 2 rather than
// home_in_use naming a session the caller cannot see.
type ParkedClaimRefusedError struct {
	HolderID string
	// Warming: the parked session is not yet running and is left to finish.
	Warming bool
	// Cause is the failed check of a superseded claim, for the log.
	Cause string
}

func (e *ParkedClaimRefusedError) Error() string {
	if e.Warming {
		return "parked session is still starting"
	}
	return "a warm-Steam runtime still holds the home; it is stopping"
}

func (e *ParkedClaimRefusedError) Unwrap() error { return ErrCapacityExhausted }

// warmSteam is the instance_settings half of the feature, read per request.
type warmSteam struct {
	Enabled     bool
	Rewarm      string
	IdleMinutes int
}

// readWarmSteam reads the three settings; a missing singleton reads as off.
func readWarmSteam(ctx context.Context, q rowQuerier) (warmSteam, error) {
	var w warmSteam
	err := q.QueryRow(ctx, `SELECT steam_warm_enabled, steam_warm_rewarm, steam_warm_idle_minutes
		FROM instance_settings WHERE id = true`).Scan(&w.Enabled, &w.Rewarm, &w.IdleMinutes)
	if errors.Is(err, pgx.ErrNoRows) {
		return warmSteam{Rewarm: "library_open", IdleMinutes: 10}, nil
	}
	if err != nil {
		return warmSteam{}, fmt.Errorf("read warm steam settings: %w", err)
	}
	return w, nil
}

// dispatcherParks is parked_sessions_v1 on one command epoch, or on the host's
// current connection when there is no epoch that can say.
func dispatcherParks(d Dispatcher, hostID string, epoch agentws.HomeCommandEpoch) bool {
	if e, ok := epoch.(interface{ SupportsParkedSessions() bool }); ok {
		return e.SupportsParkedSessions()
	}
	p, ok := d.(interface{ SupportsParkedSessions(string) bool })
	return ok && p.SupportsParkedSessions(hostID)
}

func (c *Coordinator) hostParks(hostID string) bool {
	return dispatcherParks(c.dispatcher, hostID, nil)
}

// hostRestreams is adopt_restream_v1 on the host's current connection (amendment 59).
func (c *Coordinator) hostRestreams(hostID string) bool {
	r, ok := c.dispatcher.(interface{ SupportsAdoptRestream(string) bool })
	return ok && r.SupportsAdoptRestream(hostID)
}

// hostRestreamsTransport is adopt_restream_transport_v1 on the host's current connection
// (amendment 106): an adoption also moves the runtime to the play session's transport.
func (c *Coordinator) hostRestreamsTransport(hostID string) bool {
	return dispatcherRestreamsTransport(c.dispatcher, hostID, nil)
}

// dispatcherRestreamsTransport is adopt_restream_transport_v1 on one command epoch, or on
// the host's current connection when there is no epoch that can say.
func dispatcherRestreamsTransport(d Dispatcher, hostID string, epoch agentws.HomeCommandEpoch) bool {
	if e, ok := epoch.(interface{ SupportsAdoptRestreamTransport() bool }); ok {
		return e.SupportsAdoptRestreamTransport()
	}
	r, ok := d.(interface{ SupportsAdoptRestreamTransport(string) bool })
	return ok && r.SupportsAdoptRestreamTransport(hostID)
}

func (c *Coordinator) epochParks(hostID string, epoch agentws.HomeCommandEpoch) bool {
	return dispatcherParks(c.dispatcher, hostID, epoch)
}

// warmOn is steam_warm_enabled for a dispatch; a failed read is off.
func (c *Coordinator) warmOn() bool {
	w, err := readWarmSteam(c.ctx, c.store.pool)
	if err != nil {
		c.log.Warn("warm steam: settings read failed at dispatch; sending no kind", "err", err)
	}
	return err == nil && w.Enabled
}

// wireAssign fits an assign to its connection. kind goes only where
// parked_sessions_v1 was advertised and only while warm Steam is on (with it
// off no runtime is held); adoption only where advertised. False means the
// assign cannot be sent: a parked session, or an adoption, to a connection
// that cannot take it, failing closed rather than orphaning the runtime.
func wireAssign(a agentws.SessionAssignCmd, parks, warmOn bool) (agentws.SessionAssignCmd, bool) {
	if !parks && a.AdoptSessionID != "" {
		return a, false
	}
	if a.Kind == KindParked && (!parks || !warmOn) {
		return a, false
	}
	switch {
	case !parks || !warmOn:
		a.Kind = ""
	case a.Kind == "":
		a.Kind = KindPlay
	}
	return a, true
}

// --- the library heartbeat ----------------------------------------------------

// SteamWarmHeartbeat is PUT /v1/me/steam-warm: start a parked session when
// every rule allows one, then extend the caller's parked_until. It reports
// nothing: the route always answers 204.
func (c *Coordinator) SteamWarmHeartbeat(ctx context.Context, userID string, isAdmin bool, deviceID string) {
	w, err := readWarmSteam(ctx, c.store.pool)
	if err != nil {
		c.log.Warn("warm steam: settings read failed", "err", err)
		return
	}
	if w.Enabled && deviceID != "" {
		appID, err := c.store.warmSteamApp(ctx, userID)
		switch {
		case err != nil:
			c.log.Warn("warm steam: eligibility read failed", "user_id", userID, "err", err)
		case appID != "":
			_, err := c.LaunchByProfile(ctx, userID, LaunchParams{
				AppID: appID, IsAdmin: isAdmin, DeviceID: deviceID, Mic: true, parked: true,
			})
			if err != nil {
				c.log.Debug("warm steam: no parked session", "user_id", userID, "err", err)
			}
		}
	}
	// Extend only a parked session that still qualifies; stop the rest.
	if _, err := c.stopParked(ctx, StopReasonParkedSuperseded, parkedFilter{UserID: userID, Unqualified: true}); err != nil {
		c.log.Warn("warm steam: stopping an unqualified parked session failed", "user_id", userID, "err", err)
	}
	if _, err := c.store.pool.Exec(ctx, `UPDATE sessions
		SET parked_until = now() + make_interval(mins => $2::int)
		WHERE user_id = $1::uuid AND kind = 'parked' AND state IN ('pending','assigned','starting','running')`,
		userID, w.IdleMinutes); err != nil {
		c.log.Warn("warm steam: parked_until extend failed", "user_id", userID, "err", err)
	}
}

// launchWouldPlanWebTransport is the heartbeat's "would a launch for this user adopt a park?":
// it runs the launch's own stream plan (gatherStreamInputs + planStream, so planTransport and the
// PyroWave intent) as a play on the home's host, once per GPU. A WebRTC-only park is useless to a
// launch that plans WebTransport (#1163), so the second result (withhold) is true only when every
// GPU plans WebTransport. The first result is a GPU pin, returned only on a truly mixed host —
// at least one GPU plans WebTransport AND at least one plans WebRTC — where the park is pinned to
// the first GPU a WebRTC launch plans, so it never parks where a WebTransport launch cannot adopt
// it (#1224). On a host where every GPU plans WebRTC there is no pin, exactly as before the pin:
// the park is unpinned and the scheduler places it on a GPU with room. Anything that fails to read
// or plan is "no" (park, unpinned), so a park is only ever withheld on a positive answer. The
// PyroWave slot is assumed free, as for a claim (claimCandidate).
//
// On a host whose connection advertised adopt_restream_transport_v1 (amendment 106) a launch adopts
// across transports, so the planned transport withholds nothing: only a launch that would want
// PyroWave (session_assign.pyrowave.wanted) is withheld and pinned as above, because a park is
// never built for a PyroWave grant and the agent adopts it warm for one only then.
// shortcut: the profile resolved is the Steam parent's default; a tile pinned to another profile
// is not seen, and a user withheld here still gets no warm; on a mixed host with two or more
// adoptable GPUs the single PinGPUIndex takes the first even if it is full or blocked, so the park
// is then not placed.
func (c *Coordinator) launchWouldPlanWebTransport(ctx context.Context, p CreateParams, hostID string,
	chain profile.LaunchProfile, lp LaunchParams, ov StreamOverride, env ProbeEnvelope, source string,
) (*int32, bool) {
	// planTransport can only answer WebTransport (and so PyroWave) for these two; skip the reads
	// for the rest.
	if chain.Transport != transportWebTransport && chain.Transport != transportOptIn {
		return nil, false
	}
	acrossTransports := c.hostRestreamsTransport(hostID)
	rows, err := c.store.pool.Query(ctx, `SELECT index FROM gpus WHERE host_id = $1::uuid ORDER BY index`, hostID)
	if err != nil {
		c.log.Warn("warm steam: gpu list read failed, parking without a transport check", "host_id", hostID, "err", err)
		return nil, false
	}
	var gpus []int32
	for rows.Next() {
		var idx int32
		if err := rows.Scan(&idx); err != nil {
			rows.Close()
			return nil, false // a partial GPU list must not withhold the park
		}
		gpus = append(gpus, idx)
	}
	rows.Close()
	if rows.Err() != nil || len(gpus) == 0 {
		return nil, false
	}
	lp.parked = false
	// Plan every GPU, then decide from the whole set: pin only on a truly mixed
	// host (at least one GPU plans WebTransport AND at least one plans WebRTC),
	// so a host where every GPU plans WebRTC parks unpinned, as before the pin,
	// and a host where every GPU plans WebTransport still withholds the park.
	var (
		hasUnadoptable bool
		adoptableIdx   int32
		haveAdoptable  bool
	)
	for _, idx := range gpus {
		prov := Session{
			UserID: p.UserID, AppID: p.AppID, HostID: &hostID, GPUIndex: &idx,
			Width: p.Width, Height: p.Height, FPS: p.FPS, BitrateKbps: p.BitrateKbps,
			H264Profile: p.H264Profile, Codec: wireCodecH264, Playout0Ms: p.Playout0Ms,
			PyroWaveSlot: true,
		}
		if lp.DeviceID != "" {
			prov.DeviceID = &lp.DeviceID
		}
		plan, err := planStream(c.gatherStreamInputs(ctx, &prov, chain, lp, ov, env, source))
		if err != nil {
			return nil, false
		}
		unadoptable := plan.Update.Transport == transportWebTransport
		if acrossTransports {
			g := plan.PyroWave.grant()
			unadoptable = unadoptable && g != nil && g.Wanted
		}
		if unadoptable {
			hasUnadoptable = true
			continue
		}
		if !haveAdoptable {
			adoptableIdx = idx
			haveAdoptable = true
		}
	}
	switch {
	case haveAdoptable && hasUnadoptable:
		return &adoptableIdx, false
	case haveAdoptable:
		return nil, false
	default:
		return nil, true
	}
}

// warmSteamApp is the Steam parent app a heartbeat would warm for this user,
// or "" when a rule outside the scheduling transaction refuses: not exactly
// one visible Steam parent, no managed home for it yet, a live session of any
// kind, suppression, or a zero quota. The transaction rechecks the racy ones.
// The visibility predicate is entitledSQL (internal/crud) for a parent app.
func (s *Store) warmSteamApp(ctx context.Context, userID string) (string, error) {
	if !isValidUUID(userID) {
		return "", nil
	}
	var (
		n                 int
		appID             *string
		hasHome, busy, ok bool
	)
	err := s.pool.QueryRow(ctx, `
		WITH steam AS (
			SELECT a.id FROM apps a
			WHERE a.enabled AND a.parent_app_id IS NULL AND a.library_provider = 'steam'
			  AND EXISTS (SELECT 1 FROM entitlements e WHERE e.app_id = a.id
			        AND (e.subject_type = 'all' OR (e.subject_type = 'user' AND e.subject_id = $1::uuid)))
		)
		SELECT (SELECT count(*) FROM steam), (SELECT id::text FROM steam LIMIT 1),
		       EXISTS (SELECT 1 FROM user_homes uh JOIN steam ON steam.id = uh.app_id
		               WHERE uh.user_id = u.id AND uh.gc_after IS NULL),
		       EXISTS (SELECT 1 FROM sessions s WHERE s.user_id = u.id AND s.state NOT IN ('stopped','failed')),
		       NOT u.steam_warm_suppressed AND u.max_concurrent_sessions > 0 AND u.disabled_at IS NULL
		FROM users u WHERE u.id = $1::uuid`, userID).Scan(&n, &appID, &hasHome, &busy, &ok)
	if errors.Is(err, pgx.ErrNoRows) {
		return "", nil
	}
	if err != nil {
		return "", fmt.Errorf("read warm steam eligibility: %w", err)
	}
	if n != 1 || !hasHome || busy || !ok {
		return "", nil
	}
	return *appID, nil
}

// parkAllowed is the heartbeat's recheck under the user lock: the switch, no
// live session of any kind, no suppression. Returns the idle minutes.
func parkAllowed(ctx context.Context, tx pgx.Tx, userID string) (int32, error) {
	w, err := readWarmSteam(ctx, tx)
	if err != nil {
		return 0, err
	}
	// driveFailed: a parked session failed on a drive in the last 5 minutes, so a missing disk
	// is not probed once a minute (control-api.md §Library drives, "Hot Loading").
	var busy, suppressed, evicted, driveFailed bool
	if err := tx.QueryRow(ctx, `SELECT
		EXISTS (SELECT 1 FROM sessions WHERE user_id = $1::uuid AND state NOT IN ('stopped','failed')),
		steam_warm_suppressed,
		EXISTS (SELECT 1 FROM sessions WHERE user_id = $1::uuid AND kind = 'parked'
		        AND stop_reason = 'parked_evicted' AND COALESCE(ended_at, now()) > now() - $2::interval),
		EXISTS (SELECT 1 FROM sessions WHERE user_id = $1::uuid AND kind = 'parked' AND state = 'failed'
		        AND failure_code = ANY($3::text[]) AND ended_at > now() - interval '5 minutes')
		FROM users WHERE id = $1::uuid`, userID, parkCooldown,
		[]string{failureDriveUnavailable, failureDriveUnsupported}).Scan(&busy, &suppressed, &evicted, &driveFailed); err != nil {
		return 0, fmt.Errorf("recheck warm steam: %w", err)
	}
	if !w.Enabled || busy || suppressed || evicted || driveFailed {
		return 0, errParkRefused
	}
	return int32(w.IdleMinutes), nil
}

// parkedSpec is the dispatch spec of a parked session: its Steam parent's,
// with Steam started -silent.
func (c *Coordinator) parkedSpec(ctx context.Context, app LaunchApp, userID, hostID string) ([]byte, error) {
	spec, err := c.resolveHomeSpec(ctx, app, userID, hostID)
	if err != nil {
		return nil, err
	}
	return injectSteamFlags(spec, parkedSteamFlags)
}

// applySteamDialogs sets QUASAR_STEAM_DIALOGS=dismiss_safe on a Steam-family
// spec when the user chose it, and removes the key otherwise. Only the fixed
// value ever reaches the app. A spec without the key and with `show` is left
// byte-identical.
func (c *Coordinator) applySteamDialogs(ctx context.Context, spec []byte, userID string) ([]byte, error) {
	dialogs, err := c.store.GetSteamDialogs(ctx, userID)
	if err != nil {
		return nil, err
	}
	if dialogs == steamDialogsDismiss {
		v := steamDialogsDismiss
		return setSpecEnv(spec, steamDialogsEnvKey, &v)
	}
	var probe struct {
		Env map[string]json.RawMessage `json:"env"`
	}
	if json.Unmarshal(spec, &probe) != nil || probe.Env[steamDialogsEnvKey] == nil {
		return spec, nil
	}
	return setSpecEnv(spec, steamDialogsEnvKey, nil)
}

// --- the claim ----------------------------------------------------------------

// parkedRef is the caller's live parked session, as a launch first reads it.
type parkedRef struct {
	ID       string
	AppID    string
	HostID   string
	GPUIndex int32
}

// liveParked is the user's non-terminal parked session, zero when none.
func (s *Store) liveParked(ctx context.Context, userID string) (parkedRef, error) {
	var k parkedRef
	var host *string
	var idx *int32
	err := s.pool.QueryRow(ctx, `SELECT s.id::text, s.app_id::text, s.host_id::text, g.index
		FROM sessions s LEFT JOIN gpus g ON g.id = s.gpu_id
		WHERE s.user_id = $1::uuid AND s.kind = 'parked'
		  AND s.state IN ('pending','assigned','starting','running','stopping')`, userID).
		Scan(&k.ID, &k.AppID, &host, &idx)
	if errors.Is(err, pgx.ErrNoRows) {
		return parkedRef{}, nil
	}
	if err != nil {
		return parkedRef{}, fmt.Errorf("read parked session: %w", err)
	}
	k.HostID = deref(host)
	if idx != nil {
		k.GPUIndex = *idx
	}
	return k, nil
}

type claimedParked struct {
	id       string
	hostID   string
	gpuIndex int32
	// restream names what the play stream changes on the adopted runtime
	// (amendment 59), for the "claim adopted" log.
	restream []string
	// transport is the claimed parked row's assigned transport (amendment 106).
	transport string
}

// Claim causes, logged with a superseded claim and never served
// (control-api.md §Warm Steam "Claim", amendment 59).
const (
	causeNotRunning       = "not_running"
	causeExpired          = "expired"
	causeHostUnavailable  = "host_unavailable"
	causeMicDiffers       = "mic_differs"
	causeSizeLarger       = "size_larger"
	causeFPSHigher        = "fps_higher"
	causeCodecUnsupported = "codec_unsupported"
	causeTransportDiffers = "transport_differs"
	causeStreamDiffers    = "stream_differs"
	causeNoRoom           = "no_room"
	causeCompatTool       = "compat_tool"
	causeDrivesDiffer     = "library_drives_differ"
)

// claimStream is the part of a stream that claim check 4 compares. Codec is
// never "": callers normalise the h264 default.
type claimStream struct {
	Codec                           string
	Transport                       string // webrtc | webtransport
	Width, Height, FPS, BitrateKbps int32
	H264Profile                     string
	Mic                             bool
}

// parkedFacts is what a claim reads under the parked row's lock.
type parkedFacts struct {
	Family     bool // check 1: the caller's, the launched app's home app, kind parked
	State      State
	Claimed    bool // state_detail "claimed": a racing launch adopted it
	InDeadline bool
	HostUp     bool // check 3, parked_sessions_v1 included
	Restream   bool // adopt_restream_v1 on that connection
	// RestreamTransport: adopt_restream_transport_v1 on that connection (amendment 106).
	RestreamTransport bool
	// CodecGated: that GPU cannot encode the launch's codec (part of check 4).
	CodecGated bool
	// ToolMissing: check 6 fails, the launch's mapped GE tool is not mounted in the parked
	// Steam or a tool it was started with is no longer usable.
	ToolMissing bool
	// DrivesDiffer: check 7 fails, the parked scheduled set is not the set this launch would
	// be scheduled with on that host.
	DrivesDiffer bool
	Stream       claimStream
}

type claimOutcome int

const (
	claimAdopt claimOutcome = iota
	claimWarming
	claimSupersede
	// claimLost: a racing launch claimed it first (the row is already terminal).
	claimLost
)

type claimVerdict struct {
	Outcome  claimOutcome
	Cause    string   // claimSupersede: the first failing check; "" for check 1
	Restream []string // claimAdopt: what differs from the parked stream
}

// decideClaim is claim checks 1–4, 6 and 7 (control-api.md §Warm Steam "Claim"); check 5 is the
// pinned placement that follows.
func decideClaim(k parkedFacts, launch claimStream) claimVerdict {
	if k.State.IsTerminal() && k.Claimed {
		return claimVerdict{Outcome: claimLost}
	}
	cause4, restream := claimCheck4(k.Stream, launch, k.Restream, k.RestreamTransport, k.CodecGated)
	warmingState := k.State == StatePending || k.State == StateAssigned || k.State == StateStarting
	switch {
	case !k.Family:
		return claimVerdict{Outcome: claimSupersede}
	case k.InDeadline && k.HostUp && cause4 == "" && !k.ToolMissing && !k.DrivesDiffer && warmingState:
		// Only check 2 failing on a session still warming leaves it to finish.
		return claimVerdict{Outcome: claimWarming}
	case k.State != StateRunning:
		return claimVerdict{Outcome: claimSupersede, Cause: causeNotRunning}
	case !k.InDeadline:
		return claimVerdict{Outcome: claimSupersede, Cause: causeExpired}
	case !k.HostUp:
		return claimVerdict{Outcome: claimSupersede, Cause: causeHostUnavailable}
	case cause4 != "":
		return claimVerdict{Outcome: claimSupersede, Cause: cause4}
	case k.ToolMissing:
		return claimVerdict{Outcome: claimSupersede, Cause: causeCompatTool}
	case k.DrivesDiffer:
		return claimVerdict{Outcome: claimSupersede, Cause: causeDrivesDiffer}
	}
	return claimVerdict{Outcome: claimAdopt, Restream: restream}
}

// claimCheck4 compares the launch's stream with the parked one. Without
// adopt_restream_v1 only the size may be smaller; with it codec, H.264 profile,
// bitrate and a lower fps follow the launch too (amendment 59). With
// adopt_restream_transport_v1 the transport follows too (amendment 106).
func claimCheck4(parked, launch claimStream, restream, transport, codecGated bool) (cause string, changed []string) {
	switch {
	case launch.Mic != parked.Mic:
		return causeMicDiffers, nil
	case launch.Width > parked.Width || launch.Height > parked.Height:
		return causeSizeLarger, nil
	case launch.FPS > parked.FPS:
		return causeFPSHigher, nil
	case codecGated:
		return causeCodecUnsupported, nil
	// Without amendment 106 no restream moves a runtime between transports (#1161).
	case launch.Transport != parked.Transport && !transport:
		return causeTransportDiffers, nil
	}
	for _, d := range []struct {
		name string
		diff bool
	}{
		{"size", launch.Width != parked.Width || launch.Height != parked.Height},
		{"fps", launch.FPS != parked.FPS},
		{"bitrate", launch.BitrateKbps != parked.BitrateKbps},
		{"codec", launch.Codec != parked.Codec},
		{"h264_profile", launch.H264Profile != parked.H264Profile},
		{"transport", launch.Transport != parked.Transport},
	} {
		if d.diff {
			changed = append(changed, d.name)
		}
	}
	if !restream && len(changed) > 0 && (len(changed) > 1 || changed[0] != "size") {
		return causeStreamDiffers, nil
	}
	return "", changed
}

// errClaimLost: the parked session was claimed by a racing launch. Not a
// supersede; the launch is answered by the home guard (claimLostAnswer).
var errClaimLost = fmt.Errorf("parked session already claimed: %w", ErrCapacityExhausted)

// claimParked share-locks the compat tools, locks the parked row and runs claim checks 1–4 and 6 (decideClaim); on
// success it moves the row to stopped "claimed", releasing its reservation, so
// check 5 is the pinned placement that follows in the same transaction. The
// checks do not read steam_warm_enabled: with the switch off a claim still
// adopts, and the expiry job stops whatever is left within 60 s.
func claimParked(ctx context.Context, tx pgx.Tx, p CreateParams) (*claimedParked, error) {
	k := claimedParked{id: p.claim.id}
	toolMissing, err := claimToolMissing(ctx, tx, p)
	if err != nil {
		return nil, err
	}
	// The parked row's GPU lock and host row before the row itself, in the recheck's order and
	// mode (GPU lock, host FOR UPDATE): locking the row first deadlocks with crud deleteHost,
	// and a weaker host lock here would deadlock two claims at the recheck's upgrade.
	if _, err := tx.Exec(ctx, `SELECT pg_advisory_xact_lock($2, hashtext(gpu_id::text)) FROM sessions WHERE id = $1::uuid`,
		k.id, lockNamespaceGPU); err != nil {
		return nil, fmt.Errorf("lock parked gpu: %w", err)
	}
	if _, err := tx.Exec(ctx, `SELECT 1 FROM hosts WHERE id = (SELECT host_id FROM sessions WHERE id = $1::uuid) FOR UPDATE`, k.id); err != nil {
		return nil, fmt.Errorf("lock parked host: %w", err)
	}
	f, err := readParkedFacts(ctx, tx, &k, p, true)
	if errors.Is(err, pgx.ErrNoRows) {
		return nil, &ParkedClaimRefusedError{HolderID: k.id}
	}
	if err != nil {
		return nil, fmt.Errorf("lock parked session: %w", err)
	}
	// A host that cannot be told its reserved roots is sent no assign, an adoption's included.
	f.HostUp = f.HostUp && p.claim.hostParks && !slices.Contains(p.driveBlocked, k.hostID)
	f.Restream, f.RestreamTransport, f.ToolMissing = p.claim.restream, p.claim.restreamTransport, toolMissing
	if f.DrivesDiffer, err = claimDrivesDiffer(ctx, tx, p, k); err != nil {
		return nil, err
	}
	v := decideClaim(f, launchClaimStream(p))
	switch v.Outcome {
	case claimLost:
		return nil, errClaimLost
	case claimWarming:
		return nil, &ParkedClaimRefusedError{HolderID: k.id, Warming: true}
	case claimSupersede:
		return nil, &ParkedClaimRefusedError{HolderID: k.id, Cause: v.Cause}
	}
	if _, err := tx.Exec(ctx, `UPDATE sessions SET state = 'stopped', state_detail = $2,
		ended_at = now(), launch_progress = NULL,
		end_reason = COALESCE(end_reason, $3) WHERE id = $1::uuid`, k.id, claimedDetail, EndReasonOther); err != nil {
		return nil, fmt.Errorf("claim parked session: %w", err)
	}
	k.restream = v.Restream
	k.transport = f.Stream.Transport
	return &k, nil
}

// claimDrivesDiffer is claim check 7, on the locked parked row. It mints nothing: a drive the
// owner has no folder on yet makes the sets unequal (control-api.md §Library drives, "Hot Loading").
func claimDrivesDiffer(ctx context.Context, tx pgx.Tx, p CreateParams, k claimedParked) (bool, error) {
	var raw []byte
	if err := tx.QueryRow(ctx, `SELECT library_drives FROM sessions WHERE id = $1::uuid`, k.id).Scan(&raw); err != nil {
		return false, fmt.Errorf("read parked library drives: %w", err)
	}
	parked, err := decodeDriveSet(raw)
	if err != nil {
		return true, nil
	}
	want, err := librarydrive.WouldCarry(ctx, tx, p.driveCarry(k.hostID))
	if err != nil {
		return false, err
	}
	return !librarydrive.SameSet(parked, want), nil
}

// parkKeepsDrives is park-on-exit's drive condition, decided in the transaction that ends the
// play session: the ended session's set is the set a parked session of that owner would be
// scheduled with now, and the host can be sent the park's assign.
func (s *Store) parkKeepsDrives(ctx context.Context, tx pgx.Tx, sessionID, userID, hostID string) (bool, error) {
	roots, err := librarydrive.ReservedRoots(ctx, tx, hostID)
	if err != nil {
		return false, fmt.Errorf("read reserved roots: %w", err)
	}
	if len(roots) == 0 {
		return true, nil
	}
	if !s.driveSupported(hostID) {
		return false, nil
	}
	var raw []byte
	var root string
	if err := tx.QueryRow(ctx, `SELECT s.library_drives, COALESCE(a.parent_app_id, a.id)::text
		FROM sessions s JOIN apps a ON a.id = s.app_id WHERE s.id = $1::uuid`, sessionID).Scan(&raw, &root); err != nil {
		return false, fmt.Errorf("read ended session library drives: %w", err)
	}
	set, err := decodeDriveSet(raw)
	if err != nil {
		return false, nil
	}
	want, err := librarydrive.WouldCarry(ctx, tx, librarydrive.Carry{UserID: userID, HostID: hostID, AppID: root, HomeAppID: root})
	if err != nil {
		return false, err
	}
	return librarydrive.SameSet(set, want), nil
}

// claimToolMissing is claim check 6. It share-locks, by id and before any session lock, the
// compat_tools rows the parked session mounted and the one the launched game's mapping names, then
// reports whether a mounted tool is gone or unusable or the mapped GE tool was not mounted. A
// mapped tool that is not usable names no tool (the launch maps nothing to it).
// A park still warming whose names, or for one that adopts whose sent names, are not recorded yet
// (NULL: its dispatch writes them) is not known to lack anything, so check 6 passes and the warming
// rule leaves it to finish; a running park with NULL names mounts nothing.
// Check 6 runs before check 5 (the placement), so a launch failing both logs compat_tool.
// A park that still adopts may have been built fresh, so the mapped tool must also be in what its
// assign carried (#1911).
// The parked names are read unlocked: only clearQualifiedHomeHolds changes a running session's, and
// it takes the user lock this transaction holds.
// semantics: control-api.md §Compatibility tools, "Hot Loading"; lock order §Usable.
func claimToolMissing(ctx context.Context, tx pgx.Tx, p CreateParams) (bool, error) {
	var names []string
	var mappedID *string
	var unrecorded, mappedSent bool
	err := tx.QueryRow(ctx, `
		SELECT COALESCE(k.compat_tool_names, '{}'), m.tool_id::text,
		       (k.compat_tool_names IS NULL OR (k.adopt_session_id IS NOT NULL AND k.compat_tool_names_sent IS NULL))
		         AND k.state IN ('pending','assigned','starting') AND k.parked_until > now(),
		       k.adopt_session_id IS NULL OR COALESCE(mt.steam_name = ANY(k.compat_tool_names_sent), false)
		FROM sessions k
		LEFT JOIN apps a ON a.id = $2::uuid AND a.parent_app_id IS NOT NULL AND a.external_source = 'steam'
		LEFT JOIN compat_tool_mappings m ON m.provider = 'steam' AND m.external_id = a.external_id
		LEFT JOIN compat_tools mt ON mt.id = m.tool_id
		WHERE k.id = $1::uuid`, p.claim.id, p.AppID).Scan(&names, &mappedID, &unrecorded, &mappedSent)
	if errors.Is(err, pgx.ErrNoRows) {
		return false, nil // claimParked's locked read answers a missing row
	}
	if err != nil {
		return false, fmt.Errorf("read parked compat tools: %w", err)
	}
	if unrecorded {
		return false, nil
	}
	rows, err := tx.Query(ctx, `
		SELECT steam_name, family, enabled AND NOT name_conflict AND NOT pin_conflict, COALESCE(id = $1::uuid, false)
		FROM compat_tools WHERE id = $1::uuid OR steam_name = ANY($2::text[]) ORDER BY id FOR SHARE`, mappedID, names)
	if err != nil {
		return false, fmt.Errorf("lock compat tools: %w", err)
	}
	defer rows.Close()
	mounted := make(map[string]bool, len(names))
	for _, n := range names {
		mounted[n] = true
	}
	found, missing := 0, false
	for rows.Next() {
		var name *string
		var family string
		var usable, mapped bool
		if err := rows.Scan(&name, &family, &usable, &mapped); err != nil {
			return false, fmt.Errorf("read compat tool: %w", err)
		}
		switch {
		case name != nil && mounted[*name]:
			found++
			missing = missing || !usable || (mapped && !mappedSent)
		case usable && family == "ge": // the mapped GE tool, not mounted (or never installed)
			missing = true
		}
	}
	if err := rows.Err(); err != nil {
		return false, fmt.Errorf("read compat tools: %w", err)
	}
	return missing || found < len(names), nil
}

// readParkedFacts reads what claim checks 1–4 compare, locking the row for a claim.
// k gets the row's host and GPU index.
func readParkedFacts(ctx context.Context, q rowQuerier, k *claimedParked, p CreateParams, lock bool) (parkedFacts, error) {
	var f parkedFacts
	sql := `
		SELECT k.host_id::text, g.index, k.state, COALESCE(k.state_detail, '') = $4, k.parked_until > now(),
		       k.user_id = $2::uuid AND k.app_id = $3::uuid AND k.kind = 'parked',
		       h.status = 'online' AND h.agent_disconnected_at IS NULL
		       AND NOT EXISTS (SELECT 1 FROM host_admission_restrictions ar WHERE ar.host_id = h.id),
		       k.codec, k.width, k.height, k.fps, k.bitrate_kbps, k.h264_profile, k.mic, k.transport
		FROM sessions k JOIN gpus g ON g.id = k.gpu_id JOIN hosts h ON h.id = k.host_id
		WHERE k.id = $1::uuid`
	if lock {
		sql += ` FOR UPDATE OF k`
	}
	err := q.QueryRow(ctx, sql, k.id, p.UserID, p.homeAppID(), claimedDetail).
		Scan(&k.hostID, &k.gpuIndex, &f.State, &f.Claimed, &f.InDeadline, &f.Family, &f.HostUp,
			&f.Stream.Codec, &f.Stream.Width, &f.Stream.Height, &f.Stream.FPS, &f.Stream.BitrateKbps,
			&f.Stream.H264Profile, &f.Stream.Mic, &f.Stream.Transport)
	return f, err
}

func launchClaimStream(p CreateParams) claimStream {
	s := claimStream{Codec: codecOrH264(p.Codec), Transport: transportWebRTC, Width: p.Width, Height: p.Height, FPS: p.FPS,
		BitrateKbps: p.BitrateKbps, H264Profile: p.H264Profile, Mic: p.Mic}
	if p.claim != nil && p.claim.transport != "" {
		s.Transport = p.claim.transport
	}
	return s
}

// codecGatedCause is the cause a launch whose codec the parked GPU cannot encode
// supersedes with: the first failing check in contract order, which may come
// before check 4's codec gate. Unlocked: it only names the log line.
func (s *Store) codecGatedCause(ctx context.Context, p CreateParams, k parkedRef, hostParks, restream bool) string {
	ref := claimedParked{id: k.ID}
	f, err := readParkedFacts(ctx, s.pool, &ref, p, false)
	if err != nil {
		return causeCodecUnsupported
	}
	f.HostUp, f.Restream, f.CodecGated = f.HostUp && hostParks, restream, true
	if v := decideClaim(f, launchClaimStream(p)); v.Cause != "" {
		return v.Cause
	}
	return causeCodecUnsupported
}

// claimLostAnswer answers a launch whose claim a racing launch won: home_in_use
// naming the winner while it holds the home, never steam_restarting.
func claimLostAnswer(ctx context.Context, tx pgx.Tx, p CreateParams) error {
	conflict, err := homeInUse(ctx, tx, p.UserID, p.homeAppID(), "")
	if err != nil {
		return fmt.Errorf("count same-home sessions: %w", err)
	}
	if conflict != nil && conflict.SessionID != "" {
		return conflict
	}
	return errClaimLost
}

// adoptedByLive reports whether a non-terminal row adopts id's runtime. Until
// it ends, id is neither an orphan nor a hold to reconcile.
func (s *Store) adoptedByLive(ctx context.Context, id string) bool {
	var ok bool
	err := s.pool.QueryRow(ctx, `SELECT EXISTS (SELECT 1 FROM sessions WHERE adopt_session_id = $1::uuid
		AND state NOT IN ('stopped','failed'))`, id).Scan(&ok)
	return err == nil && ok
}

// adoptRuntime records that row `to` adopts the runtime of `from` and copies
// its managed-home binding and mounted compat tools, in the caller's transaction. The hold stays on
// `from` until `to`'s first agent report (transition) or `from`'s cleanup
// proof (clearQualifiedHomeHolds): an assign alone adopts nothing.
//
// The scheduled library drives are copied with every `created` true, and the mount sources the
// runtime was built with are kept beside the row's own (schema.md sessions.library_drives,
// mount_sources): an unknown record (NULL) on either row stays unknown.
func adoptRuntime(ctx context.Context, tx pgx.Tx, from, to string) error {
	if _, err := tx.Exec(ctx, `UPDATE sessions t SET adopt_session_id = f.id,
		    managed_home_id = f.managed_home_id, managed_home_mount_sha256 = f.managed_home_mount_sha256,
		    compat_tool_names = f.compat_tool_names, compat_mapping_revision = f.compat_mapping_revision,
		    library_drives = (SELECT jsonb_agg(e.d || '{"created": true}'::jsonb ORDER BY e.n)
		                      FROM jsonb_array_elements(f.library_drives) WITH ORDINALITY AS e(d, n)),
		    mount_sources = CASE WHEN t.mount_sources IS NULL THEN NULL
		                         ELSE `+mountSourcesPlus("f.mount_sources", "t.mount_sources")+` END
		FROM sessions f WHERE f.id = $1::uuid AND t.id = $2::uuid`, from, to); err != nil {
		return fmt.Errorf("record adoption: %w", err)
	}
	return nil
}

// --- stopping parked sessions -------------------------------------------------

type parkedStop struct{ id, hostID, userID string }

// parkedFilter narrows stopParked; an empty field matches every row.
type parkedFilter struct {
	ID, HostID, UserID string
	ExceptApp          string // keep this Steam family
	// Expired: parked_until has passed, or the Steam parent is disabled.
	Expired bool
	// Unqualified: the parent is no longer enabled and visible to the user, or
	// the user's quota is 0.
	Unqualified bool
}

// orNil turns "" into SQL NULL, the "no filter" of stopParked.
func orNil(v string) any {
	if v == "" {
		return nil
	}
	return v
}

// stopParkedWhere moves the matching live parked rows to `stopping` with
// reason, in one statement.
func (s *Store) stopParkedWhere(ctx context.Context, reason string, f parkedFilter) ([]parkedStop, error) {
	return stopParkedIn(ctx, s.pool, reason, f)
}

// querier is the Query half of a pool or a transaction.
type querier interface {
	Query(ctx context.Context, sql string, args ...any) (pgx.Rows, error)
}

func stopParkedIn(ctx context.Context, q querier, reason string, f parkedFilter) ([]parkedStop, error) {
	// The CTE locks the rows in id order, so two writers stopping overlapping sets cannot deadlock.
	rows, err := q.Query(ctx, `WITH t AS (SELECT id FROM sessions
		WHERE kind = 'parked' AND state IN ('pending','assigned','starting','running')
		  AND ($2::uuid IS NULL OR id = $2::uuid)
		  AND ($3::uuid IS NULL OR host_id = $3::uuid)
		  AND ($4::uuid IS NULL OR user_id = $4::uuid)
		  AND ($5::uuid IS NULL OR app_id <> $5::uuid)
		  AND (NOT $6::boolean OR parked_until <= now()
		       OR NOT EXISTS (SELECT 1 FROM apps a WHERE a.id = sessions.app_id AND a.enabled))
		  AND (NOT $7::boolean OR NOT EXISTS (
		        SELECT 1 FROM apps a JOIN users u ON u.id = sessions.user_id
		        WHERE a.id = sessions.app_id AND a.enabled AND a.library_provider = 'steam'
		          AND u.max_concurrent_sessions > 0
		          AND EXISTS (SELECT 1 FROM entitlements e WHERE e.app_id = a.id
		                AND (e.subject_type = 'all' OR (e.subject_type = 'user' AND e.subject_id = sessions.user_id)))))
		ORDER BY id FOR UPDATE)
		UPDATE sessions SET state = 'stopping', state_detail = 'stop requested',
		    stop_reason = COALESCE(stop_reason, $1), launch_progress = NULL
		FROM t WHERE sessions.id = t.id
		RETURNING sessions.id::text, COALESCE(sessions.host_id::text, ''), sessions.user_id::text`,
		reason, orNil(f.ID), orNil(f.HostID), orNil(f.UserID), orNil(f.ExceptApp), f.Expired, f.Unqualified)
	if err != nil {
		return nil, fmt.Errorf("stop parked sessions: %w", err)
	}
	var out []parkedStop
	for rows.Next() {
		var k parkedStop
		if err := rows.Scan(&k.id, &k.hostID, &k.userID); err != nil {
			rows.Close()
			return nil, fmt.Errorf("stop parked sessions: %w", err)
		}
		out = append(out, k)
	}
	rows.Close()
	return out, rows.Err()
}

// sendParkedStops tells each agent to tear down. Send, not SendWithAck: some
// callers run on an agent read loop, and AgentHeartbeat re-sends a lost stop.
func (c *Coordinator) sendParkedStops(stops []parkedStop, reason string) {
	for _, k := range stops {
		c.noteStopRequested(k.id)
		if k.hostID == "" {
			continue
		}
		cmd := agentws.SessionStopCmd{Type: "session_stop", ID: newCmdID(), SessionID: k.id, Reason: reason}
		if err := c.dispatcher.Send(k.hostID, cmd); err != nil {
			c.log.Warn("parked session stop dispatch failed", "session_id", k.id, "err", err)
		}
	}
}

func (c *Coordinator) stopParked(ctx context.Context, reason string, f parkedFilter) (int, error) {
	stops, err := c.store.stopParkedWhere(ctx, reason, f)
	if err != nil {
		return 0, err
	}
	c.sendParkedStops(stops, reason)
	return len(stops), nil
}

// ExpireParked is the session.parked_expire job: stop every parked session
// past parked_until or whose Steam parent is disabled, and every one while the
// switch is off.
func (c *Coordinator) ExpireParked(ctx context.Context) (int, error) {
	w, err := readWarmSteam(ctx, c.store.pool)
	if err != nil {
		return 0, err
	}
	return c.stopParked(ctx, StopReasonParkedExpired, parkedFilter{Expired: w.Enabled})
}

// betweenParkOnEndClears is a test seam: it runs after the first clear, before the parked stop, where a claim can still commit.
var betweenParkOnEndClears func()

// SupersedeParked makes sure no Steam that predates an effective mapping change survives it, inside
// tx: it clears park_on_end on the live play sessions, stops every live parked session, then clears
// park_on_end again. A park made from a play session that ends, and a play that claims a parked
// session, are each caught by the statement that starts after they commit. The returned func sends
// the stops after the commit; there is no warm-start suppression, so the next heartbeat re-parks on
// the new mapping. semantics: control-api.md §Compatibility tools, "Hot Loading".
func (c *Coordinator) SupersedeParked(ctx context.Context, tx pgx.Tx) (func(), error) {
	if err := noParkOnEnd(ctx, tx); err != nil {
		return nil, err
	}
	if betweenParkOnEndClears != nil {
		betweenParkOnEndClears()
	}
	stops, err := stopParkedIn(ctx, tx, StopReasonParkedSuperseded, parkedFilter{})
	if err != nil {
		return nil, err
	}
	if err := noParkOnEnd(ctx, tx); err != nil {
		return nil, err
	}
	return func() { c.sendParkedStops(stops, StopReasonParkedSuperseded) }, nil
}

// noParkOnEnd locks the live play sessions in id order and stops endHeldPlay from parking them.
func noParkOnEnd(ctx context.Context, tx pgx.Tx) error {
	if _, err := tx.Exec(ctx, `WITH t AS (SELECT id FROM sessions
		WHERE kind = 'play' AND park_on_end AND state NOT IN ('stopped','failed') ORDER BY id FOR UPDATE)
		UPDATE sessions SET park_on_end = false FROM t WHERE sessions.id = t.id`); err != nil {
		return fmt.Errorf("clear park on end: %w", err)
	}
	return nil
}

// StopParkedOnHost stops a host's parked sessions as a drain or an apply
// cordons it: they are nobody's session to wait for.
func (c *Coordinator) StopParkedOnHost(ctx context.Context, hostID string) error {
	if !isValidUUID(hostID) {
		return nil
	}
	_, err := c.stopParked(ctx, "host_draining", parkedFilter{HostID: hostID})
	return err
}

// supersedeParked stops the user's parked session unless it belongs to the
// Steam family keepHomeApp (a Steam parent's id; "" keeps none), and suppresses
// warm starts when steam_warm_rewarm says so. onlyID narrows it to one row.
func (c *Coordinator) supersedeParked(ctx context.Context, userID, keepHomeApp, onlyID string) {
	if !isValidUUID(userID) {
		return
	}
	stops, err := c.store.stopParkedWhere(ctx, StopReasonParkedSuperseded,
		parkedFilter{UserID: userID, ExceptApp: keepHomeApp, ID: onlyID})
	if err != nil {
		c.log.Warn("warm steam: supersede failed", "user_id", userID, "err", err)
		return
	}
	if len(stops) == 0 {
		return
	}
	c.sendParkedStops(stops, StopReasonParkedSuperseded)
	w, err := readWarmSteam(ctx, c.store.pool)
	if err == nil && w.Rewarm == rewarmNextSteamLaunch {
		_, err = c.store.pool.Exec(ctx, `UPDATE users SET steam_warm_suppressed = true WHERE id = $1::uuid`, userID)
	}
	if err != nil {
		c.log.Warn("warm steam: suppression write failed", "user_id", userID, "err", err)
	}
}

// afterLaunchAdmitted applies the two warm-Steam side effects of an admitted
// launch into app: a Steam launch clears suppression, and anything outside the
// parked session's family supersedes it. Always run: the launch's earlier
// parked-session read is outside the user lock and can be stale.
func (c *Coordinator) afterLaunchAdmitted(ctx context.Context, userID string, app LaunchApp) {
	keep := ""
	if app.SteamFamily {
		keep = homeAppID(app)
		if _, err := c.store.pool.Exec(ctx, `UPDATE users SET steam_warm_suppressed = false
			WHERE id = $1::uuid AND steam_warm_suppressed`, userID); err != nil {
			c.log.Warn("warm steam: suppression clear failed", "user_id", userID, "err", err)
		}
	}
	c.supersedeParked(ctx, userID, keep, "")
}

// --- eviction -----------------------------------------------------------------

// evictParkedFor stops the oldest parked session whose released reservation
// would let p fit. The caller still refuses its own attempt.
func (c *Coordinator) evictParkedFor(ctx context.Context, p CreateParams) {
	if p.ManagedHome && p.PinHostID == "" {
		if owner, err := c.store.HomeHostForApp(ctx, p.UserID, p.homeAppID()); err == nil && owner != "" {
			p.PinHostID = owner
		}
	}
	// No eviction on a host placement skips for its library-drive roots.
	var err error
	if p.driveBlocked, err = c.store.driveBlockedHosts(ctx, c.store.pool); err != nil {
		c.log.Warn("warm steam: eviction query failed", "err", err)
		return
	}
	cand := candidacy{p: p, readiness: c.store.readiness}
	q, args := cand.evictionQuery()
	var id, owner string
	err = c.store.pool.QueryRow(ctx, q, args...).Scan(&id, &owner)
	if errors.Is(err, pgx.ErrNoRows) {
		return
	}
	if err != nil {
		c.log.Warn("warm steam: eviction query failed", "err", err)
		return
	}
	if owner == p.UserID {
		c.supersedeParked(ctx, p.UserID, "", id)
		return
	}
	if _, err := c.stopParked(ctx, StopReasonParkedEvicted, parkedFilter{ID: id}); err != nil {
		c.log.Warn("warm steam: eviction failed", "session_id", id, "err", err)
	}
}

// --- park on exit ---------------------------------------------------------------

// endHeldRuntime handles a `stopped` report with runtime_held: it ends the play
// session and, in the same transaction, parks its runtime or releases it. A
// release leaves the hold on the ended row; only the agent's later qualified
// `stopped` clears it. Runs on the agent's read loop, so it sends without
// waiting for acks.
func (c *Coordinator) endHeldRuntime(ctx context.Context, hostID string, m agentws.SessionStateMsg) {
	var detail *string
	if m.Detail != "" {
		detail = &m.Detail
	}
	ended, parked, err := c.store.endHeldPlay(ctx, hostID, m.SessionID, detail, agentEndReason(m.EndReason),
		c.hostParks(hostID), c.hostRestreams(hostID), c.hostRestreamsTransport(hostID), c.unappliedProofsForHost(hostID))
	if errors.Is(err, ErrNotFound) {
		c.log.Warn("ignoring session state from non-owner host", "session_id", m.SessionID)
		return
	}
	if err != nil {
		c.log.Error("apply held-runtime stop failed", "session_id", m.SessionID, "err", err)
	}
	if ended != nil {
		c.afterTerminal(*ended, "agent")
	}
	if parked == nil {
		// "user_requested": the user's game exit ended it; the reason is informational.
		cmd := agentws.SessionStopCmd{Type: "session_stop", ID: newCmdID(), SessionID: m.SessionID, Reason: "user_requested"}
		if err := c.dispatcher.Send(hostID, cmd); err != nil {
			c.log.Warn("held runtime release dispatch failed", "session_id", m.SessionID, "err", err)
		}
		return
	}
	c.log.Info("session parked", "session_id", parked.ID, "adopts", m.SessionID, "host_id", hostID)
	parked.AdoptSessionID = m.SessionID
	if ended != nil {
		parked.AdoptTransport = ended.Transport
	}
	go c.dispatchParked(*parked)
}

// dispatchParked sends a parked row its assign and start.
func (c *Coordinator) dispatchParked(k Session) {
	app, err := c.store.GetLaunchApp(c.ctx, k.AppID)
	if err != nil || k.HostID == nil {
		c.failBeforeAgent(k.ID, k.AdoptSessionID, k.HostID, fmt.Sprintf("parked session app: %v", err))
		return
	}
	spec, err := c.parkedSpec(c.ctx, app, k.UserID, *k.HostID)
	if err != nil {
		c.failBeforeAgent(k.ID, k.AdoptSessionID, k.HostID, fmt.Sprintf("home mount: %v", err))
		return
	}
	expected := expectedHomeDispatch(app)
	c.dispatchAssignStart(k, spec, &expected)
}

// endHeldPlay stores the play session's `stopped` and decides the park in one
// transaction: a parked row for the Steam parent on the same GPU, taking the
// ended session's reservation and home binding (the hold follows at its first
// report, adoptRuntime). ended is nil when the row was already terminal;
// parked is nil for a release, including every WebTransport play on a host
// without adopt_restream_transport_v1 (a park is WebRTC-only, amendment 106).
// With restream (adopt_restream_v1) the parked
// row keeps the size and fps of the row the ended session adopted, the size
// the runtime was built with (amendment 59).
func (s *Store) endHeldPlay(ctx context.Context, hostID, sessionID string, detail, endReason *string, hostParks, restream, restreamTransport bool, unappliedProofs []string) (ended, parked *Session, err error) {
	if !isValidUUID(sessionID) {
		return nil, nil, ErrNotFound
	}
	if unappliedProofs == nil {
		unappliedProofs = []string{}
	}
	tx, err := s.pool.Begin(ctx)
	if err != nil {
		return nil, nil, fmt.Errorf("begin held stop: %w", err)
	}
	defer tx.Rollback(ctx) //nolint:errcheck

	// User lock first, as scheduleAttempt takes it: a heartbeat cannot then
	// create a second parked session beside this one.
	var userID string
	if err := tx.QueryRow(ctx, `SELECT user_id::text FROM sessions WHERE id = $1::uuid`, sessionID).Scan(&userID); err != nil {
		if errors.Is(err, pgx.ErrNoRows) {
			return nil, nil, ErrNotFound
		}
		return nil, nil, fmt.Errorf("read held session: %w", err)
	}
	if _, err := tx.Exec(ctx, `SELECT pg_advisory_xact_lock($1, hashtext($2::text))`, lockNamespaceUser, userID); err != nil {
		return nil, nil, fmt.Errorf("lock user: %w", err)
	}
	// Host row before the session row (lock order: crud deleteHost); the park's insert takes it anyway.
	if _, err := tx.Exec(ctx, `SELECT 1 FROM hosts WHERE id::text = $1 FOR KEY SHARE`, hostID); err != nil {
		return nil, nil, fmt.Errorf("lock held session host: %w", err)
	}
	var cur State
	var kind string
	var host *string
	var parkOnEnd bool
	var transport string
	if err := tx.QueryRow(ctx, `SELECT state, kind, host_id::text, park_on_end, transport FROM sessions WHERE id = $1::uuid FOR UPDATE`,
		sessionID).Scan(&cur, &kind, &host, &parkOnEnd, &transport); err != nil {
		return nil, nil, fmt.Errorf("lock held session: %w", err)
	}
	if host == nil || *host != hostID {
		return nil, nil, ErrNotFound
	}
	if cur.IsTerminal() {
		return nil, nil, nil
	}
	end, err := scanSession(tx.QueryRow(ctx, `UPDATE sessions SET state = 'stopped',
		    state_detail = COALESCE($2, state_detail), launch_progress = NULL,
		    ended_at = COALESCE(ended_at, now()),
		    end_reason = COALESCE(end_reason, $3, $4),
		    adopter_stop_pending = adopter_stop_pending OR (`+adopterOwesProofSQL+`),
		    compat_tool_names = CASE WHEN adopt_session_id::text = ANY($5::text[])
		                             THEN compat_tool_names_sent ELSE compat_tool_names END,
		    compat_mapping_revision = CASE WHEN adopt_session_id::text = ANY($5::text[])
		                                   THEN compat_mapping_revision_sent ELSE compat_mapping_revision END
		WHERE id = $1::uuid RETURNING `+sessionCols, sessionID, detail, endReason, EndReasonOther, unappliedProofs))
	if err != nil {
		return nil, nil, fmt.Errorf("stop held session: %w", err)
	}
	if err := detachUnboundFolders(ctx, tx, sessionID); err != nil {
		return nil, nil, err
	}

	w, err := readWarmSteam(ctx, tx)
	if err != nil {
		return nil, nil, err
	}
	// A stopping row was stopped by the control plane: never parked. The agent sends no stopping
	// before a held stop (agent-api.md §session_state). park_on_end is cleared by SupersedeParked.
	//
	// A WebTransport play parks only on a host with adopt_restream_transport_v1 (amendment 106):
	// every park is inserted with the transport column's WebRTC default, and without it no
	// restream moves a runtime between transports (#1161), so no WebTransport launch could ever
	// adopt it (#1163). The runtime is released and Steam stops with it.
	parkable := w.Enabled && hostParks && cur == StateRunning && kind == KindPlay && parkOnEnd
	if parkable && transport == transportWebTransport && !restreamTransport {
		slog.Info("warm steam: not parking a WebTransport play; no WebTransport launch can adopt a WebRTC-only park",
			"session_id", sessionID)
		parkable = false
	}
	if parkable {
		if parkable, err = s.parkKeepsDrives(ctx, tx, sessionID, userID, hostID); err != nil {
			return nil, nil, err
		}
	}
	if !parkable {
		if err := releaseHeld(ctx, tx, sessionID); err != nil {
			return nil, nil, err
		}
		return &end, nil, nil
	}
	// A savepoint, so a failed park still stores the stop. The parent must be a
	// visible Steam parent, the user must hold nothing else live, and the host
	// must be online and uncordoned.
	//
	// The src join excludes runtime ids in unappliedProofs (live-process in-memory
	// set) so a declined adoption whose proof failed to apply cannot repark a
	// smaller fresh build at the old runtime's size.
	//
	// Residual, wrong park size (#1804; the park's compat tools are wrong too, until k's proof is
	// applied, and once p has ended nothing asks for it again): a proof of k this process never
	// applied and no longer remembers (a failed apply and then a restart, or a proof the agent wrote to a
	// connection that was already gone) is asked for again with one session_stop{k}, at the
	// adopter's first report (#1794) or by the register scan. A held stop that gets here before
	// that answer, as the reports an agent queued during an outage do, parks at k's size. The
	// agent's own compare then declines the park and builds it fresh at k's size (control-api.md
	// §Park on exit): one cold Steam start, after which the row states what was built. Never two
	// runtimes on the home, never an unheld home:
	// TestQueuedHeldStopAheadOfTheDeclineProofParksOnceAndKeepsTheHold.
	// This must not wait for the answer: it runs on the read loop that would read it, and an
	// adopted k is answered with an ack alone, which a retired k's proof only follows. Parking
	// at p's size while unanswered would undersize the park of every adoption that did happen.
	// A fix needs the agent to report what it built.
	sp, err := tx.Begin(ctx)
	if err != nil {
		return nil, nil, fmt.Errorf("begin park: %w", err)
	}
	// mount_sources is written with the row, never left NULL: NULL reads as bound to every
	// path (schema.md sessions.mount_sources). These are the sources a fresh build of the parent
	// would mount, read under the host row lock; adoptRuntime adds the adopted runtime's.
	// guarded by TestAParkedRowRecordsItsMountSources
	var k Session
	declared, err := librarydrive.DeclaredSources(ctx, sp, end.AppID)
	if err == nil {
		k, err = scanSession(sp.QueryRow(ctx, `
		INSERT INTO sessions (
		    user_id, app_id, host_id, gpu_id, state,
		    width, height, fps, bitrate_kbps, h264_profile, codec,
		    profile_id, stream_profile_id, playout0_ms, reserved_encode_slots,
		    mic, device_id, assigned_at, kind, parked_until, mount_sources)
		SELECT p.user_id, root.id, p.host_id, p.gpu_id, 'assigned',
		       COALESCE(src.width, p.width), COALESCE(src.height, p.height), COALESCE(src.fps, p.fps),
		       p.bitrate_kbps, p.h264_profile, p.codec,
		       p.profile_id, p.stream_profile_id, p.playout0_ms, p.reserved_encode_slots,
		       p.mic, p.device_id, now(), 'parked', now() + make_interval(mins => $2::int), $5::text[]
		FROM sessions p
		JOIN apps a ON a.id = p.app_id
		JOIN apps root ON root.id = COALESCE(a.parent_app_id, a.id)
		JOIN hosts h ON h.id = p.host_id
		LEFT JOIN sessions src ON src.id = p.adopt_session_id AND $3::boolean
		  AND NOT (src.id::text = ANY($4::text[]))
		WHERE p.id = $1::uuid
		  AND root.enabled AND root.library_provider = 'steam'
		  AND EXISTS (SELECT 1 FROM entitlements e WHERE e.app_id = root.id
		        AND (e.subject_type = 'all' OR (e.subject_type = 'user' AND e.subject_id = p.user_id))
		        FOR SHARE)
		  AND NOT EXISTS (SELECT 1 FROM sessions o WHERE o.user_id = p.user_id AND o.id <> p.id
		        AND o.state NOT IN ('stopped','failed'))
		  AND h.status = 'online' AND h.agent_disconnected_at IS NULL
		  AND NOT EXISTS (SELECT 1 FROM host_admission_restrictions ar WHERE ar.host_id = h.id)
		RETURNING `+sessionCols, sessionID, w.IdleMinutes, restream, unappliedProofs, mergeSources(declared, nil)))
	}
	if err == nil {
		err = adoptRuntime(ctx, sp, sessionID, k.ID)
	}
	if err == nil {
		err = sp.QueryRow(ctx, `SELECT index FROM gpus WHERE id = $1::uuid`, deref(k.GPUID)).Scan(&k.GPUIndex)
	}
	if err == nil {
		err = sp.Commit(ctx)
	}
	if err == nil {
		if err := tx.Commit(ctx); err != nil {
			return nil, nil, fmt.Errorf("commit held stop: %w", err)
		}
		return &end, &k, nil
	}
	if !errors.Is(err, ErrNotFound) {
		_ = sp.Rollback(ctx)
		slog.Warn("park on exit failed; releasing the runtime", "session_id", sessionID, "err", err)
	}
	if err := releaseHeld(ctx, tx, sessionID); err != nil {
		return nil, nil, err
	}
	return &end, nil, nil
}

// releaseHeld marks the ended row runtime_released, so a relaunch onto its
// still-held home answers 503 until the cleanup proof, then commits.
func releaseHeld(ctx context.Context, tx pgx.Tx, sessionID string) error {
	if err := markReleased(ctx, tx, sessionID); err != nil {
		return err
	}
	if err := tx.Commit(ctx); err != nil {
		return fmt.Errorf("commit held stop: %w", err)
	}
	return nil
}

// markReleased writes runtime_released over any earlier reason but the served
// entitlement_revoked: a user stop racing the game exit must not lose the marker
// (schema.md, sessions.stop_reason).
func markReleased(ctx context.Context, tx pgx.Tx, sessionID string) error {
	if _, err := tx.Exec(ctx, `UPDATE sessions SET stop_reason = CASE
		    WHEN stop_reason = $3 THEN stop_reason ELSE $2 END
		WHERE id = $1::uuid`, sessionID, stopReasonRuntimeReleased, StopReasonEntitlementRevoked); err != nil {
		return fmt.Errorf("mark released runtime: %w", err)
	}
	return nil
}

// failBeforeAgent fails a session before the agent adopted anything for it.
// The hold is still on the runtime it was to adopt, which only that runtime's
// own cleanup proof clears; the stop here is a best-effort hurry, and the
// heartbeat and ReconcilePendingHomes repeat it once no live row adopts it.
//
// A stop in its grace owns the session's outcome (amendment 88, #1451): a
// command the agent refused then — an assign refused for an id the stop already
// retired, or for its own reason while the stop was in flight — ends the session
// as that stop, never as a failure (no error_message, no `session failed`, no
// session.failed audit). The dispatch is abandoned here, so the row is ended
// here too where the agent cannot report it (#940).
func (c *Coordinator) failBeforeAgent(sessionID, adoptID string, hostID *string, reason string) {
	c.failBeforeAgentCoded(sessionID, adoptID, hostID, reason, "")
}

func (c *Coordinator) failBeforeAgentCoded(sessionID, adoptID string, hostID *string, reason, code string) {
	stopped := c.stopInGrace(sessionID)
	if stopped {
		c.log.Info("launch abandoned during a stop; not failing the session",
			"session_id", sessionID, "reason", reason)
	} else {
		c.failSessionOwing(sessionID, nil, reason, nil, "", code, false) // no session_start was sent
	}
	if err := c.store.releaseUnusedSharedClaim(context.Background(), sessionID); err != nil {
		c.log.Warn("releasing an unused shared home claim failed", "session_id", sessionID, "err", err)
	}
	if adoptID != "" && hostID != nil {
		cmd := agentws.SessionStopCmd{Type: "session_stop", ID: newCmdID(), SessionID: adoptID, Reason: "error"}
		if err := c.dispatcher.Send(*hostID, cmd); err != nil {
			c.log.Warn("stopping an unadopted runtime failed", "session_id", adoptID, "err", err)
		}
	}
	if stopped {
		c.endUnsentStopOnHost(sessionID, hostID)
	}
}

// --- shader progress ------------------------------------------------------------

// validLaunchProgress accepts exactly {"step":"shaders","percent":<0–100>}.
func validLaunchProgress(raw json.RawMessage) (json.RawMessage, bool) {
	var keys map[string]json.RawMessage
	if json.Unmarshal(raw, &keys) != nil || len(keys) != 2 {
		return nil, false
	}
	var step string
	var percent *int // a pointer, so null is refused rather than read as 0
	if json.Unmarshal(keys["step"], &step) != nil || step != "shaders" ||
		json.Unmarshal(keys["percent"], &percent) != nil || percent == nil || *percent < 0 || *percent > 100 {
		return nil, false
	}
	out, _ := json.Marshal(map[string]any{"step": step, "percent": *percent})
	return out, true
}

// SetLaunchProgress stores accepted shader progress while the session is still
// booting on hostID; any other row is left alone.
func (s *Store) SetLaunchProgress(ctx context.Context, id, hostID string, progress json.RawMessage) error {
	if !isValidUUID(id) || !isValidUUID(hostID) {
		return nil
	}
	tag, err := s.pool.Exec(ctx, `UPDATE sessions SET launch_progress = $3
		WHERE id = $1::uuid AND host_id = $2::uuid AND state = 'running' AND state_detail = $4`,
		id, hostID, []byte(progress), appDetailBooting)
	if err != nil {
		return fmt.Errorf("set launch progress: %w", err)
	}
	if tag.RowsAffected() > 0 {
		s.notifyWake(id)
	}
	return nil
}

// evictionQuery finds the oldest live parked session on a GPU this launch could
// use whose released reservation would make room. The candidacy gates minus
// the live-VRAM veto, which the parked session's own memory would satisfy.
func (c candidacy) evictionQuery() (string, []any) {
	a := &argset{}
	slotsIdx := a.add(c.p.NeedEncodeSlots)
	pin := c.pinGate(a)
	image := c.imageGate(a, "\n\t\t  AND ")
	gate := c.readinessGate(a, "\n\t\t  AND ")
	codec := c.codecGate(a, "\n\t\t  AND ")
	placement := c.placementGate(a)

	return `
		SELECT k.id::text, k.user_id::text
		FROM sessions k
		JOIN gpus g ON g.id = k.gpu_id
		JOIN hosts h ON h.id = g.host_id
		WHERE k.kind = 'parked' AND k.state IN ('assigned','starting','running')
		  AND h.status = 'online' AND h.capacity_detection = 'ok' AND h.config_policy_gate_connection IS NULL AND g.reported` + unrestrictedHostSQL + liveHostSQL + consoleAccessHoldSQL + teardownHoldSQL + schedulableBindingSQL + pin + image + gate + codec + placement + `
		  AND g.encode_slots_total + k.reserved_encode_slots
		        - COALESCE((SELECT SUM(x.reserved_encode_slots) FROM sessions x
		                    WHERE x.gpu_id = g.id AND x.state IN ` + activeStatesSQL + `), 0) >= $` + fmt.Sprint(slotsIdx) + `
		ORDER BY k.created_at, k.id
		LIMIT 1
	`, a.args()
}
