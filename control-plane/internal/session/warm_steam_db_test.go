package session

// warm_steam_db_test.go — amendment 39 (#759), warm Steam, at the store and
// coordinator seams: the heartbeat, the claim and its races, park on exit,
// eviction, supersede and suppression, expiry, drains, the user-facing reads
// and shader progress. Semantics: control-api.md §Warm Steam.

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"sync"
	"testing"
	"time"

	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/pgxpool"

	"github.com/accreleus/quasar/control-plane/internal/agentws"
	"github.com/accreleus/quasar/control-plane/internal/storage"
)

// warmDispatcher records every command and answers parked_sessions_v1.
type warmDispatcher struct {
	mu       sync.Mutex
	parks    bool
	compat   bool // answers compat_tools_v1
	restream bool // adopt_restream_v1
	// acrossTransports answers adopt_restream_transport_v1 (amendment 106).
	acrossTransports bool
	// epochWithoutTransport is a command epoch whose connection lacks
	// adopt_restream_transport_v1 while the registry still reads the old one's.
	epochWithoutTransport bool
	// dropTransportAfterAssign marks the command epoch incapable right after
	// the next session_assign acks, exercising the session_start dispatch guard.
	dropTransportAfterAssign bool
	noEpoch                  bool // the agent's socket is gone: no command epoch to send on
	// blinkAfterAssign: once the next session_assign acks, one read finds no connection and
	// the next finds it back.
	blinkAfterAssign, blink bool
	// incapable is a connection that did not report terminal_home_cleanup_v1.
	incapable bool
	// downgradeSwap answers the FIRST swap ack as a lost frame and marks the
	// connection incapable: an agent that reconnects without home cleanup
	// between the swap's guard and its handoff.
	downgradeSwap bool
	// drives: the connection supports library drives. epochNoDrives: the epoch a command
	// is enqueued on does not, as after a reconnect by an older agent since scheduling.
	drives, epochNoDrives, dropDrivesAfterAssign bool
	// beforeBuild runs before an ordered command is built; what it returns runs after the send.
	beforeBuild func() (after func())
	// atEnqueue runs with an ordered command after its build and before it is recorded.
	atEnqueue func(cmd any)
	// reject answers one command kind: "assign" or "start" refused, "assign-ack"
	// or "start-ack" queued with its ack lost, or "swap" refused.
	reject  string
	assigns []agentws.SessionAssignCmd
	starts  []agentws.SessionStartCmd
	stops   []agentws.SessionStopCmd
	swaps   []agentws.SessionSwapAppCmd
	saw     chan string
}

func newWarmDispatcher(parks bool) *warmDispatcher {
	return &warmDispatcher{parks: parks, saw: make(chan string, 256)}
}

func (d *warmDispatcher) SupportsParkedSessions(string) bool {
	d.mu.Lock()
	defer d.mu.Unlock()
	return d.parks
}

func (d *warmDispatcher) SupportsAdoptRestream(string) bool {
	d.mu.Lock()
	defer d.mu.Unlock()
	return d.parks && d.restream
}

func (d *warmDispatcher) SupportsAdoptRestreamTransport(string) bool {
	d.mu.Lock()
	defer d.mu.Unlock()
	return d.parks && d.restream && d.acrossTransports
}

// setAcrossTransports makes the connection advertise adopt_restream_v1 and
// adopt_restream_transport_v1 (amendment 106).
func (d *warmDispatcher) setAcrossTransports() {
	d.mu.Lock()
	d.restream, d.acrossTransports = true, true
	d.mu.Unlock()
}

func (d *warmDispatcher) setRestream(v bool) {
	d.mu.Lock()
	d.restream = v
	d.mu.Unlock()
}

func (d *warmDispatcher) SupportsLibraryDrives(string) bool {
	d.mu.Lock()
	defer d.mu.Unlock()
	return d.drives
}

func (d *warmDispatcher) setDrives(host, epoch bool) {
	d.mu.Lock()
	d.drives, d.epochNoDrives = host, !epoch
	d.mu.Unlock()
}

func (d *warmDispatcher) setParks(v bool) {
	d.mu.Lock()
	d.parks = v
	d.mu.Unlock()
}

// setIncapable makes the current connection one without terminal_home_cleanup_v1.
func (d *warmDispatcher) setIncapable(v bool) {
	d.mu.Lock()
	d.incapable = v
	d.mu.Unlock()
}

// downgradeOnSwap marks the connection incapable when the next swap is sent:
// the agent reconnected without cleanup before the command left the control plane.
func (d *warmDispatcher) downgradeOnSwap() {
	d.mu.Lock()
	d.downgradeSwap = true
	d.mu.Unlock()
}

// consumeDowngrade answers the swap ack as a lost frame and flips the capability,
// reporting whether this call was the downgrade.
func (d *warmDispatcher) consumeDowngrade() bool {
	d.mu.Lock()
	defer d.mu.Unlock()
	if !d.downgradeSwap {
		return false
	}
	d.downgradeSwap, d.incapable = false, true
	return true
}

func (d *warmDispatcher) record(v any) {
	d.mu.Lock()
	kind := ""
	switch c := v.(type) {
	case agentws.SessionAssignCmd:
		kind = "assign"
		d.assigns = append(d.assigns, c)
	case agentws.SessionStartCmd:
		kind = "start"
		d.starts = append(d.starts, c)
	case agentws.SessionStopCmd:
		kind = "stop"
		d.stops = append(d.stops, c)
	case agentws.SessionSwapAppCmd:
		kind = "swap"
		d.swaps = append(d.swaps, c)
	}
	d.mu.Unlock()
	select {
	case d.saw <- kind:
	default:
	}
}

func (d *warmDispatcher) Send(_ string, v any) error { d.record(v); return nil }

// CurrentHomeCommandEpoch makes every managed-home dispatch take the
// cleanup-capable path, so holds are created and moved as in production.
func (d *warmDispatcher) CurrentHomeCommandEpoch(string) (agentws.HomeCommandEpoch, bool) {
	d.mu.Lock()
	defer d.mu.Unlock()
	if d.noEpoch || d.blink {
		d.blink = false
		return nil, false
	}
	return warmEpoch{d}, true
}

func (d *warmDispatcher) dropEpoch() {
	d.mu.Lock()
	d.noEpoch = true
	d.mu.Unlock()
}

type warmEpoch struct{ d *warmDispatcher }

func (e warmEpoch) SupportsHomeCleanup() bool {
	e.d.mu.Lock()
	defer e.d.mu.Unlock()
	return !e.d.incapable
}
func (e warmEpoch) SupportsParkedSessions() bool { return e.d.SupportsParkedSessions("") }
func (e warmEpoch) SupportsAdoptRestreamTransport() bool {
	ok := e.d.SupportsAdoptRestreamTransport("")
	e.d.mu.Lock()
	defer e.d.mu.Unlock()
	return ok && !e.d.epochWithoutTransport
}
func (e warmEpoch) SupportsCompatTools() bool { return e.d.compat }
func (e warmEpoch) Send(v any) (bool, error)  { e.d.record(v); return true, nil }
func (e warmEpoch) SendWithAck(_ context.Context, _ string, v any) (agentws.AckResult, bool, error) {
	e.d.record(v)
	switch v.(type) {
	case agentws.SessionAssignCmd:
		switch e.d.rejecting() {
		case "assign":
			return agentws.AckResult{OK: false, Error: "refused"}, true, nil
		case "assign-ack":
			return agentws.AckResult{}, true, errors.New("ack timeout")
		}
		e.d.mu.Lock()
		if e.d.dropTransportAfterAssign {
			e.d.dropTransportAfterAssign = false
			e.d.epochWithoutTransport = true
		}
		if e.d.blinkAfterAssign {
			e.d.blinkAfterAssign, e.d.blink = false, true
		}
		if e.d.dropDrivesAfterAssign {
			e.d.dropDrivesAfterAssign = false
			e.d.epochNoDrives = true
		}
		e.d.mu.Unlock()
	case agentws.SessionStartCmd:
		switch e.d.rejecting() {
		case "start":
			return agentws.AckResult{OK: false, Error: "refused"}, true, nil
		case "start-ack":
			return agentws.AckResult{}, true, errors.New("ack timeout")
		}
	case agentws.SessionSwapAppCmd:
		if e.d.consumeDowngrade() {
			return agentws.AckResult{}, false, errors.New("connection replaced before handoff")
		}
		if e.d.rejecting() == "swap" {
			return agentws.AckResult{OK: false, Error: "refused"}, true, nil
		}
	}
	return agentws.AckResult{OK: true}, true, nil
}

func (e warmEpoch) SupportsLibraryDrives() bool {
	e.d.mu.Lock()
	defer e.d.mu.Unlock()
	return e.d.drives && !e.d.epochNoDrives
}

// SendWithAckOrdered keeps agentws.Registry's order: build, enqueue, release, then the ack.
// atEnqueue runs between the build and the enqueue.
func (e warmEpoch) SendWithAckOrdered(ctx context.Context, id string, build func() (any, func(), error)) (agentws.AckResult, bool, error) {
	e.d.mu.Lock()
	before, hook := e.d.beforeBuild, e.d.atEnqueue
	e.d.mu.Unlock()
	if before != nil {
		defer before()()
	}
	v, release, err := build()
	if err != nil {
		return agentws.AckResult{}, false, err
	}
	if hook != nil {
		hook(v)
	}
	res, queued, err := e.SendWithAck(ctx, id, v)
	if release != nil {
		release()
	}
	return res, queued, err
}

func (d *warmDispatcher) SendWithAck(_ context.Context, _, _ string, v any) (agentws.AckResult, error) {
	d.record(v)
	if _, ok := v.(agentws.SessionStartCmd); ok {
		switch d.rejecting() {
		case "start":
			return agentws.AckResult{OK: false, Error: "refused"}, nil
		case "start-ack":
			return agentws.AckResult{}, context.DeadlineExceeded
		}
	}
	return agentws.AckResult{OK: true}, nil
}

func (d *warmDispatcher) rejecting() string {
	d.mu.Lock()
	defer d.mu.Unlock()
	return d.reject
}

func (d *warmDispatcher) setReject(kind string) {
	d.mu.Lock()
	d.reject = kind
	d.mu.Unlock()
}

func (d *warmDispatcher) waitFor(t *testing.T, kind string) {
	t.Helper()
	deadline := time.After(5 * time.Second)
	for {
		select {
		case k := <-d.saw:
			if k == kind {
				return
			}
		case <-deadline:
			t.Fatalf("timed out waiting for %s dispatch", kind)
		}
	}
}

func (d *warmDispatcher) assignFor(t *testing.T, sessionID string) agentws.SessionAssignCmd {
	t.Helper()
	deadline := time.Now().Add(5 * time.Second)
	for time.Now().Before(deadline) {
		d.mu.Lock()
		for _, a := range d.assigns {
			if a.SessionID == sessionID {
				d.mu.Unlock()
				return a
			}
		}
		d.mu.Unlock()
		time.Sleep(20 * time.Millisecond)
	}
	t.Fatalf("no assign for session %s", sessionID)
	return agentws.SessionAssignCmd{}
}

func (d *warmDispatcher) stopsFor(sessionID string) int {
	d.mu.Lock()
	defer d.mu.Unlock()
	n := 0
	for _, s := range d.stops {
		if s.SessionID == sessionID {
			n++
		}
	}
	return n
}

// waitStop polls until a session_stop for sessionID was sent, and returns its
// reason. The send follows the row's state change, so a read at the change races it.
func (d *warmDispatcher) waitStop(t *testing.T, sessionID string) string {
	t.Helper()
	deadline := time.Now().Add(5 * time.Second)
	for time.Now().Before(deadline) {
		if d.stopsFor(sessionID) > 0 {
			return d.stopReason(sessionID)
		}
		time.Sleep(20 * time.Millisecond)
	}
	t.Fatalf("no session_stop for session %s", sessionID)
	return ""
}

func (d *warmDispatcher) stopReason(sessionID string) string {
	d.mu.Lock()
	defer d.mu.Unlock()
	for _, s := range d.stops {
		if s.SessionID == sessionID {
			return s.Reason
		}
	}
	return ""
}

type warmFixture struct {
	seedIDs
	steam    string
	deviceID string
	pool     *pgxpool.Pool
	store    *Store
	disp     *warmDispatcher
	coord    *Coordinator
}

// newWarmFixture is the standard seed plus a managed-home Steam parent (two
// encode slots), the user's home for it on the seed host, a bound device, and
// warm Steam switched on.
func newWarmFixture(t *testing.T, slots int) *warmFixture {
	t.Helper()
	pool := testDB(t)
	s := seed(t, pool, slots)
	steam := seedSteamApp(t, pool, `{"image":"steam:1","env":{"STEAM_STARTUP_FLAGS":"-bigpicture"}}`)
	provisionHome(t, pool, s.userID, steam, s.hostID)
	f := &warmFixture{seedIDs: s, steam: steam, pool: pool, store: NewStore(pool), disp: newWarmDispatcher(true)}
	f.deviceID = seedDevice(t, pool, s.userID, "warm-dev")
	clearHoldsAtEnd(t, pool)
	setWarm(t, pool, true, "library_open", 10)
	f.coord = newTestCoordinator(t, f.store, f.disp, testLogger(), WithHomeProvider(storage.NewLocal(pool, testHomeRoot)))
	return f
}

// clearHoldsAtEnd drops every pending-home hold before the next test's
// truncate, which a held home refuses (QH001).
func clearHoldsAtEnd(t *testing.T, pool *pgxpool.Pool) {
	t.Cleanup(func() {
		_, _ = pool.Exec(context.Background(), `UPDATE managed_home_claims SET pending_home_session_id = NULL,
			pending_home_token = NULL, pending_home_started_at = NULL`)
	})
}

// ended stops a session and clears its hold, as the agent's qualified
// terminal report would.
func (f *warmFixture) ended(t *testing.T, id string) {
	t.Helper()
	must(t, exec(t, f.pool, `UPDATE sessions SET state = 'stopped', ended_at = now() WHERE id = $1::uuid`, id))
	must(t, exec(t, f.pool, `UPDATE managed_home_claims SET pending_home_session_id = NULL,
		pending_home_token = NULL, pending_home_started_at = NULL WHERE pending_home_session_id = $1::uuid`, id))
}

func seedDevice(t *testing.T, pool *pgxpool.Pool, userID, key string) string {
	t.Helper()
	var id string
	must(t, pool.QueryRow(context.Background(), `INSERT INTO user_devices (user_id, device_key)
		VALUES ($1::uuid, $2) RETURNING id::text`, userID, key).Scan(&id))
	return id
}

// setWarm writes the three instance settings and puts the shared singleton back.
func setWarm(t *testing.T, pool *pgxpool.Pool, enabled bool, rewarm string, idle int) {
	t.Helper()
	ctx := context.Background()
	must(t, exec(t, pool, `INSERT INTO instance_settings (id) VALUES (true) ON CONFLICT (id) DO NOTHING`))
	must(t, exec(t, pool, `UPDATE instance_settings SET steam_warm_enabled = $1, steam_warm_rewarm = $2,
		steam_warm_idle_minutes = $3 WHERE id = true`, enabled, rewarm, idle))
	t.Cleanup(func() {
		_, _ = pool.Exec(ctx, `UPDATE instance_settings SET steam_warm_enabled = false,
			steam_warm_rewarm = 'library_open', steam_warm_idle_minutes = 10 WHERE id = true`)
	})
}

// park runs a heartbeat, waits for the parked session's start and reports it
// running, as the agent would.
func (f *warmFixture) park(t *testing.T) string {
	t.Helper()
	f.coord.SteamWarmHeartbeat(context.Background(), f.userID, false, f.deviceID)
	id := f.parkedID(t)
	if id == "" {
		t.Fatal("heartbeat created no parked session")
	}
	f.disp.waitFor(t, "start")
	f.running(t, id)
	return id
}

// running writes what the agent's first running report stores, its folder binding included: a
// session that ends with a folder never bound detaches it (detachUnboundFolders).
func (f *warmFixture) running(t *testing.T, id string) {
	t.Helper()
	ctx := context.Background()
	must(t, pgx.BeginFunc(ctx, f.pool, func(tx pgx.Tx) error {
		if _, err := tx.Exec(ctx, `UPDATE sessions SET state = 'running', started_at = now() WHERE id = $1::uuid`, id); err != nil {
			return err
		}
		return markFoldersBound(ctx, tx, id)
	}))
}

// parkedID is the user's live parked session, "" when none.
func (f *warmFixture) parkedID(t *testing.T) string {
	t.Helper()
	k, err := f.store.liveParked(context.Background(), f.userID)
	if err != nil {
		t.Fatalf("read parked: %v", err)
	}
	return k.ID
}

type rowState struct {
	State, Detail, StopReason, Kind string
	GPUID                           string
	Slots                           int32
}

func readRow(t *testing.T, pool *pgxpool.Pool, id string) rowState {
	t.Helper()
	var r rowState
	var detail, reason, gpu *string
	must(t, pool.QueryRow(context.Background(), `SELECT state, state_detail, stop_reason, kind,
		gpu_id::text, reserved_encode_slots FROM sessions WHERE id = $1::uuid`, id).
		Scan(&r.State, &detail, &reason, &r.Kind, &gpu, &r.Slots))
	r.Detail, r.StopReason, r.GPUID = deref(detail), deref(reason), deref(gpu)
	return r
}

// insertParked writes a live parked row directly, for tests about reading or
// stopping one rather than creating it.
func insertParked(t *testing.T, pool *pgxpool.Pool, userID, appID, hostID, gpuID string, slots int, until string) string {
	t.Helper()
	var id string
	must(t, pool.QueryRow(context.Background(), `INSERT INTO sessions
		(user_id, app_id, host_id, gpu_id, state, width, height, fps, bitrate_kbps, h264_profile,
		 reserved_encode_slots, assigned_at, started_at, kind, parked_until)
		VALUES ($1::uuid, $2::uuid, $3::uuid, $4::uuid, 'running', 1920, 1080, 60, 12000,
		        'constrained-baseline', $5, now(), now(), 'parked', now() + $6::interval)
		RETURNING id::text`, userID, appID, hostID, gpuID, slots, until).Scan(&id))
	return id
}

func warmUser(t *testing.T, pool *pgxpool.Pool, name string) string {
	t.Helper()
	return seedUser(t, pool, name+"@test.local", name)
}

func countParked(t *testing.T, pool *pgxpool.Pool) int {
	t.Helper()
	var n int
	must(t, pool.QueryRow(context.Background(), `SELECT count(*) FROM sessions WHERE kind = 'parked'`).Scan(&n))
	return n
}

// --- the heartbeat --------------------------------------------------------------

func TestHeartbeatCreatesOneParkedSession(t *testing.T) {
	f := newWarmFixture(t, 4)
	ctx := context.Background()

	f.coord.SteamWarmHeartbeat(ctx, f.userID, false, f.deviceID)
	id := f.parkedID(t)
	if id == "" {
		t.Fatal("no parked session")
	}
	a := f.disp.assignFor(t, id)
	if a.Kind != KindParked || a.AdoptSessionID != "" {
		t.Errorf("assign kind=%q adopt=%q, want parked and no adoption", a.Kind, a.AdoptSessionID)
	}
	if got := envOf(t, a.App)["STEAM_STARTUP_FLAGS"]; got != "-silent" {
		t.Errorf("STEAM_STARTUP_FLAGS = %q, want -silent", got)
	}
	var app, device string
	var tokens int
	var minutes float64
	must(t, f.pool.QueryRow(ctx, `SELECT app_id::text, device_id::text,
		EXTRACT(EPOCH FROM parked_until - now()) / 60,
		(SELECT count(*) FROM session_tokens WHERE session_id = s.id)
		FROM sessions s WHERE id = $1::uuid`, id).Scan(&app, &device, &minutes, &tokens))
	if app != f.steam || device != f.deviceID || tokens != 0 {
		t.Errorf("parked row app=%s device=%s tokens=%d, want the Steam parent, the token's device, no token", app, device, tokens)
	}
	if minutes < 9 || minutes > 10.1 {
		t.Errorf("parked_until is %.1f min away, want steam_warm_idle_minutes (10)", minutes)
	}

	// A second heartbeat creates nothing and extends the deadline.
	must(t, exec(t, f.pool, `UPDATE sessions SET parked_until = now() + interval '1 minute' WHERE id = $1::uuid`, id))
	f.coord.SteamWarmHeartbeat(ctx, f.userID, false, f.deviceID)
	if n := countParked(t, f.pool); n != 1 {
		t.Fatalf("parked rows = %d after a second heartbeat, want 1", n)
	}
	must(t, f.pool.QueryRow(ctx, `SELECT EXTRACT(EPOCH FROM parked_until - now()) / 60 FROM sessions
		WHERE id = $1::uuid`, id).Scan(&minutes))
	if minutes < 9 {
		t.Errorf("heartbeat left parked_until %.1f min away, want it extended to 10", minutes)
	}
}

func TestHeartbeatCreatesNothingUnlessEveryRuleAllows(t *testing.T) {
	cases := []struct {
		name  string
		setup func(t *testing.T, f *warmFixture) (deviceID string)
	}{
		{"switch off", func(t *testing.T, f *warmFixture) string {
			setWarm(t, f.pool, false, "library_open", 10)
			return f.deviceID
		}},
		{"no home yet", func(t *testing.T, f *warmFixture) string {
			must(t, exec(t, f.pool, `DELETE FROM managed_home_claims; DELETE FROM user_homes`))
			return f.deviceID
		}},
		{"tombstoned home", func(t *testing.T, f *warmFixture) string {
			must(t, exec(t, f.pool, `UPDATE user_homes SET gc_after = now()`))
			return f.deviceID
		}},
		{"a live session", func(t *testing.T, f *warmFixture) string {
			if _, err := f.store.ScheduleAndCreate(context.Background(), launchParams(f.seedIDs)); err != nil {
				t.Fatalf("live session: %v", err)
			}
			return f.deviceID
		}},
		{"suppressed", func(t *testing.T, f *warmFixture) string {
			must(t, exec(t, f.pool, `UPDATE users SET steam_warm_suppressed = true`))
			return f.deviceID
		}},
		{"zero quota", func(t *testing.T, f *warmFixture) string {
			must(t, exec(t, f.pool, `UPDATE users SET max_concurrent_sessions = 0`))
			return f.deviceID
		}},
		{"unbound token", func(t *testing.T, f *warmFixture) string { return "" }},
		{"host without parked_sessions_v1", func(t *testing.T, f *warmFixture) string {
			f.disp.setParks(false)
			return f.deviceID
		}},
		{"two Steam parents", func(t *testing.T, f *warmFixture) string {
			var other string
			must(t, f.pool.QueryRow(context.Background(), `INSERT INTO apps
				(name, default_encode_slots, runtime_spec, managed_home, home_container_path, kind, library_provider)
				VALUES ('Steam 2', 2, '{}', true, '/home/quasar', 'launcher', 'steam') RETURNING id::text`).Scan(&other))
			entitleAll(t, f.pool, other)
			return f.deviceID
		}},
		{"cordoned host", func(t *testing.T, f *warmFixture) string {
			must(t, exec(t, f.pool, `UPDATE hosts SET status = 'draining'`))
			return f.deviceID
		}},
		{"no room", func(t *testing.T, f *warmFixture) string {
			must(t, exec(t, f.pool, `UPDATE gpus SET encode_slots_total = 1`))
			return f.deviceID
		}},
	}
	for _, c := range cases {
		t.Run(c.name, func(t *testing.T) {
			f := newWarmFixture(t, 4)
			dev := c.setup(t, f)
			f.coord.SteamWarmHeartbeat(context.Background(), f.userID, false, dev)
			if n := countParked(t, f.pool); n != 0 {
				t.Fatalf("parked rows = %d, want 0", n)
			}
		})
	}
}

// TestHeartbeatParksOnTheProfilePlayResolves (#1849): with the saved default hidden
// after a bad run, the park and the Play that claims it both skip to the next one.
func TestHeartbeatParksOnTheProfilePlayResolves(t *testing.T) {
	f := newWarmFixture(t, 4)
	ctx := context.Background()
	if _, err := f.store.UpdateUserProfilePreferences(ctx, f.userID, strptr("1440p60")); err != nil {
		t.Fatalf("save default: %v", err)
	}
	if _, err := f.store.UpdateProfilePolicy(ctx, strptr("720p60"), true, f.userID); err != nil {
		t.Fatalf("set global default: %v", err)
	}
	if err := f.store.RecordProfileOutcome(ctx, f.userID, "warm-dev", "1440p60", "", outcomeFail, strptr("presentation_degrading")); err != nil {
		t.Fatalf("record fail: %v", err)
	}

	parked, err := f.store.Get(ctx, f.park(t))
	if err != nil {
		t.Fatalf("get parked: %v", err)
	}
	res, err := f.coord.LaunchByProfile(ctx, f.userID, LaunchParams{AppID: f.steam, DeviceID: f.deviceID, Mic: true})
	if err != nil {
		t.Fatalf("play: %v", err)
	}
	if got, play := deref(parked.ProfileID), deref(res.Session.ProfileID); got != "720p60" || play != "720p60" {
		t.Errorf("parked on %q, Play resolved %q, want 720p60 for both", got, play)
	}
}

// Two heartbeats at once never leave two warm Steams (the user lock plus
// sessions_one_parked_per_user).
func TestConcurrentHeartbeatsCreateOneParkedSession(t *testing.T) {
	f := newWarmFixture(t, 8)
	var wg sync.WaitGroup
	for i := 0; i < 4; i++ {
		wg.Add(1)
		go func() {
			defer wg.Done()
			f.coord.SteamWarmHeartbeat(context.Background(), f.userID, false, f.deviceID)
		}()
	}
	wg.Wait()
	if n := countParked(t, f.pool); n != 1 {
		t.Fatalf("parked rows = %d, want 1", n)
	}
}

// --- the claim -------------------------------------------------------------------

func TestClaimAdoptsTheParkedSessionInOneTransaction(t *testing.T) {
	f := newWarmFixture(t, 4)
	ctx := context.Background()
	tile := seedTile(t, f.pool, f.steam, "Hades", "1145360")
	k := f.park(t)
	var holder string
	must(t, f.pool.QueryRow(ctx, `SELECT pending_home_session_id::text FROM managed_home_claims`).Scan(&holder))
	if holder != k {
		t.Fatalf("hold = %s, want the parked session's dispatch hold", holder)
	}
	parked := readRow(t, f.pool, k)
	hadClock := assignClockBegan(f.coord, k)

	res, err := f.coord.LaunchByProfile(ctx, f.userID, LaunchParams{AppID: tile, DeviceID: f.deviceID, Mic: true})
	if err != nil {
		t.Fatalf("claim launch: %v", err)
	}
	// The claim ends the parked row by SQL: nothing else drops its in-memory entries.
	if !hadClock || assignClockBegan(f.coord, k) {
		t.Errorf("parked session's assign-clock entry: before the claim %v, after it %v; want true then false",
			hadClock, assignClockBegan(f.coord, k))
	}
	play := res.Session
	if play.State != StateAssigned || deref(play.GPUID) != parked.GPUID || play.Kind != KindPlay {
		t.Errorf("play session state=%s gpu=%s kind=%s, want assigned on the parked GPU", play.State, deref(play.GPUID), play.Kind)
	}
	if res.SignalingToken == "" {
		t.Error("a claim still mints the play session's signaling token")
	}
	if got := readRow(t, f.pool, k); got.State != "stopped" || got.Detail != "claimed" || got.StopReason != "" {
		t.Errorf("parked row %+v, want stopped / claimed with no stop reason", got)
	}
	a := f.disp.assignFor(t, play.ID)
	if a.Kind != KindPlay || a.AdoptSessionID != k {
		t.Errorf("assign kind=%q adopt=%q, want play adopting %s", a.Kind, a.AdoptSessionID, k)
	}
	var playHome, parkedHome, adopts string
	must(t, f.pool.QueryRow(ctx, `SELECT COALESCE(p.managed_home_id::text, ''), COALESCE(k.managed_home_id::text, ''),
		COALESCE(p.adopt_session_id::text, '')
		FROM sessions p, sessions k WHERE p.id = $1::uuid AND k.id = $2::uuid`, play.ID, k).Scan(&playHome, &parkedHome, &adopts))
	if got := f.holder(t); got != k || playHome == "" || playHome != parkedHome || adopts != k {
		t.Errorf("hold=%s play home=%q parked home=%q adopts=%q, want the binding copied and the hold left on %s until the agent adopts",
			got, playHome, parkedHome, adopts, k)
	}
	// The play session's first report is the agent's adoption: the hold moves with it.
	f.coord.AgentState(ctx, f.hostID, agentws.SessionStateMsg{SessionID: play.ID, State: "starting"})
	if got := f.holder(t); got != play.ID {
		t.Errorf("hold = %s after the play session's first report, want %s", got, play.ID)
	}
	var reserved int32
	must(t, f.pool.QueryRow(ctx, `SELECT COALESCE(SUM(reserved_encode_slots), 0) FROM sessions
		WHERE gpu_id = $1::uuid AND state IN `+activeStatesSQL, parked.GPUID).Scan(&reserved))
	if reserved != play.ReservedSlots {
		t.Errorf("reserved slots = %d, want only the play session's %d", reserved, play.ReservedSlots)
	}
}

func TestTwoConcurrentClaimsAdoptOnce(t *testing.T) {
	f := newWarmFixture(t, 8)
	tile := seedTile(t, f.pool, f.steam, "Hades", "1145360")
	k := f.park(t)

	var wg sync.WaitGroup
	errs := make([]error, 2)
	for i, app := range []string{tile, f.steam} {
		wg.Add(1)
		go func() {
			defer wg.Done()
			_, errs[i] = f.coord.LaunchByProfile(context.Background(), f.userID,
				LaunchParams{AppID: app, DeviceID: f.deviceID, Mic: true})
		}()
	}
	wg.Wait()
	if (errs[0] == nil) == (errs[1] == nil) {
		t.Fatalf("errors = %v / %v, want exactly one claim to succeed", errs[0], errs[1])
	}
	var adopted int
	must(t, f.pool.QueryRow(context.Background(), `SELECT count(*) FROM sessions
		WHERE kind = 'play' AND state = 'assigned'`).Scan(&adopted))
	if adopted != 1 || readRow(t, f.pool, k).Detail != "claimed" {
		t.Fatalf("play sessions = %d, parked = %+v; want one play and the parked row claimed", adopted, readRow(t, f.pool, k))
	}
	// The loser is told the winner holds the home, never a Steam restart (amendment 59).
	loser := errs[0]
	if loser == nil {
		loser = errs[1]
	}
	var inUse *HomeInUseError
	if !errors.As(loser, &inUse) || inUse.SessionID == "" {
		t.Errorf("loser err = %v, want home_in_use naming the winner", loser)
	}
	if f.disp.stopReason(k) != "" {
		t.Error("the loser stopped the claimed session")
	}
}

type streamRow struct {
	Codec, H264Profile              string
	Width, Height, FPS, BitrateKbps int32
}

func readStream(t *testing.T, pool *pgxpool.Pool, id string) streamRow {
	t.Helper()
	var r streamRow
	must(t, pool.QueryRow(context.Background(), `SELECT codec, h264_profile, width, height, fps, bitrate_kbps
		FROM sessions WHERE id = $1::uuid`, id).Scan(&r.Codec, &r.H264Profile, &r.Width, &r.Height, &r.FPS, &r.BitrateKbps))
	return r
}

// The ratchet (amendment 59): a smaller, slower claim adopts the park; its park on
// exit keeps the size and fps the runtime was built with (from the adopted row), with
// the play's bitrate; and a third launch at the park's own size and fps adopts that.
func TestClaimAdoptsAcrossStreamSettingsAndTheReparkKeepsTheBuiltSize(t *testing.T) {
	f := newWarmFixture(t, 4)
	ctx := context.Background()
	f.disp.setRestream(true)
	tile := seedTile(t, f.pool, f.steam, "Hades", "1145360")
	k := f.park(t)
	built := readStream(t, f.pool, k)
	half := func(v int32) *int32 { h := v / 2; return &h }

	res, err := f.coord.LaunchByProfile(ctx, f.userID, LaunchParams{AppID: tile, DeviceID: f.deviceID, Mic: true,
		IsAdmin: true, Override: StreamOverride{Width: half(built.Width), Height: half(built.Height), FPS: half(built.FPS)}})
	if err != nil {
		t.Fatalf("smaller claim: %v", err)
	}
	play := res.Session.ID
	if got := readRow(t, f.pool, k); got.Detail != "claimed" || f.disp.stopReason(k) != "" {
		t.Fatalf("parked row %+v stop=%q, want claimed and not stopped", got, f.disp.stopReason(k))
	}
	if a := f.disp.assignFor(t, play); a.AdoptSessionID != k {
		t.Fatalf("assign adopts %q, want %s", a.AdoptSessionID, k)
	}
	small := readStream(t, f.pool, play)
	if small.Width != built.Width/2 || small.Height != built.Height/2 || small.FPS != built.FPS/2 {
		t.Fatalf("play stream %+v, want half of %+v", small, built)
	}

	f.disp.waitFor(t, "start")
	// The agent's first report adopts: the hold moves to the play session.
	f.coord.AgentState(ctx, f.hostID, agentws.SessionStateMsg{SessionID: play, State: "starting"})
	f.running(t, play)
	f.coord.AgentState(ctx, f.hostID, heldStop(play))
	again := f.parkedID(t)
	if again == "" {
		t.Fatal("no park on exit")
	}
	if got := readStream(t, f.pool, again); got.Width != built.Width || got.Height != built.Height ||
		got.FPS != built.FPS || got.BitrateKbps != small.BitrateKbps {
		t.Fatalf("re-parked stream %+v, want %dx%d@%d at the play's bitrate %d",
			got, built.Width, built.Height, built.FPS, small.BitrateKbps)
	}

	f.disp.waitFor(t, "start")
	f.coord.AgentState(ctx, f.hostID, agentws.SessionStateMsg{SessionID: again, State: "starting"})
	f.running(t, again)
	res, err = f.coord.LaunchByProfile(ctx, f.userID, LaunchParams{AppID: tile, DeviceID: f.deviceID, Mic: true})
	if err != nil {
		t.Fatalf("third launch, at the park's own size: %v", err)
	}
	if a := f.disp.assignFor(t, res.Session.ID); a.AdoptSessionID != again {
		t.Fatalf("third launch adopts %q, want the re-park %s", a.AdoptSessionID, again)
	}
	if got := readStream(t, f.pool, res.Session.ID); got.Width != built.Width || got.FPS != built.FPS {
		t.Errorf("third launch stream %+v, want the built %dx%d@%d", got, built.Width, built.Height, built.FPS)
	}
}

// A declined claim (the parked runtime's proof arrives while the play is live, as
// when the agent builds fresh) adopted nothing: its park on exit takes the play's
// own size, not the parked row's (amendment 59).
func TestADeclinedClaimsReparkTakesThePlaysOwnSize(t *testing.T) {
	f := newWarmFixture(t, 4)
	ctx := context.Background()
	f.disp.setRestream(true)
	tile := seedTile(t, f.pool, f.steam, "Hades", "1145360")
	k := f.park(t)
	built := readStream(t, f.pool, k)
	half := func(v int32) *int32 { h := v / 2; return &h }
	res, err := f.coord.LaunchByProfile(ctx, f.userID, LaunchParams{AppID: tile, DeviceID: f.deviceID, Mic: true,
		IsAdmin: true, Override: StreamOverride{Width: half(built.Width), Height: half(built.Height)}})
	if err != nil {
		t.Fatalf("claim: %v", err)
	}
	play := res.Session.ID
	f.disp.waitFor(t, "start")
	// The agent declined: the parked runtime's proof, then the fresh build's reports.
	f.coord.AgentState(ctx, f.hostID, agentws.SessionStateMsg{SessionID: k, State: "stopped", HomeCleanupQualified: true})
	var adopts *string
	must(t, f.pool.QueryRow(ctx, `SELECT adopt_session_id::text FROM sessions WHERE id = $1::uuid`, play).Scan(&adopts))
	if adopts != nil {
		t.Fatalf("declined play row still adopts %s", *adopts)
	}
	if got := f.holder(t); got != play {
		t.Fatalf("hold = %q, want passed to the live play %s", got, play)
	}
	f.coord.AgentState(ctx, f.hostID, agentws.SessionStateMsg{SessionID: play, State: "starting"})
	f.running(t, play)
	f.coord.AgentState(ctx, f.hostID, heldStop(play))
	again := f.parkedID(t)
	if again == "" {
		t.Fatal("no park on exit")
	}
	small := readStream(t, f.pool, play)
	if got := readStream(t, f.pool, again); got.Width != small.Width || got.Height != small.Height || got.FPS != small.FPS {
		t.Fatalf("re-park stream %+v, want the play's own %dx%d@%d", got, small.Width, small.Height, small.FPS)
	}
}

// #1161: a park is always WebRTC and no restream moves a runtime between transports, so a
// claim the stream plan sends over WebTransport supersedes the park (transport_differs), and
// the client's retry launches cold on WebTransport.
func TestAWebTransportClaimOnAWebRTCParkLaunchesCold(t *testing.T) {
	f := newWarmFixture(t, 4)
	ctx := context.Background()
	f.disp.setRestream(true)
	// The park is made with the device the launch probes from, so only the transport differs.
	caps := `{"bandwidth_kbps":50000,"rtt_ms":5,"max_decode_height":2160,"measured_at":"` +
		time.Now().UTC().Format(time.RFC3339) + `","codecs":{"h264":true},
		"webtransport":{"available":true,"datagrams":true},"webgpu":{"available":true},
		"webcodecs":{"h264":true,"opus_decode":true,"opus_encode":true}}`
	must(t, exec(t, f.pool, `UPDATE user_devices SET capabilities = $2::jsonb WHERE id = $1::uuid`, f.deviceID, caps))
	k := f.park(t)
	var parkTransport string
	must(t, f.pool.QueryRow(ctx, `SELECT transport FROM sessions WHERE id = $1::uuid`, k).Scan(&parkTransport))
	if parkTransport != transportWebRTC {
		t.Fatalf("park transport %q, want webrtc", parkTransport)
	}
	must(t, exec(t, f.pool, `UPDATE launch_profiles SET transport = 'webtransport'`))
	must(t, exec(t, f.pool, `UPDATE hosts SET transports = '["webrtc","webtransport"]', wt_port = 4433,
		wt_addresses = '["192.0.2.10"]',
		wt_certificates = jsonb_build_array(jsonb_build_object('sha256', $2::text,
			'not_before', now() - interval '1 day', 'not_after', now() + interval '10 days'))
		WHERE id = $1::uuid`, f.hostID, wtCertA))

	_, err := f.coord.LaunchByProfile(ctx, f.userID, LaunchParams{AppID: f.steam, DeviceID: f.deviceID, Mic: true})
	var refused *ParkedClaimRefusedError
	if !errors.As(err, &refused) || refused.Cause != causeTransportDiffers {
		t.Fatalf("err = %v, want a refused claim with cause transport_differs", err)
	}
	if r := f.disp.stopReason(k); r != StopReasonParkedSuperseded {
		t.Errorf("session_stop reason = %q, want parked_superseded", r)
	}

	// The retry, once the parked Steam has stopped: a cold launch on WebTransport.
	f.coord.AgentState(ctx, f.hostID, agentws.SessionStateMsg{SessionID: k, State: "stopped", HomeCleanupQualified: true})
	res, err := f.coord.LaunchByProfile(ctx, f.userID, LaunchParams{AppID: f.steam, DeviceID: f.deviceID, Mic: true})
	if err != nil {
		t.Fatalf("retry: %v", err)
	}
	if res.Session.Transport != transportWebTransport {
		t.Errorf("retry transport %q, want webtransport", res.Session.Transport)
	}
	if a := f.disp.assignFor(t, res.Session.ID); a.AdoptSessionID != "" {
		t.Errorf("retry adopts %q, want a cold launch", a.AdoptSessionID)
	}
}

// Amendment 106: on a host whose agent moves an adopted runtime between transports, the same
// WebTransport claim adopts the WebRTC park warm, and the log names the transport as restreamed.
func TestAWebTransportClaimAdoptsAWebRTCParkAcrossTransports(t *testing.T) {
	f := newWarmFixture(t, 4)
	ctx := context.Background()
	f.disp.setAcrossTransports()
	caps := `{"bandwidth_kbps":50000,"rtt_ms":5,"max_decode_height":2160,"measured_at":"` +
		time.Now().UTC().Format(time.RFC3339) + `","codecs":{"h264":true},
		"webtransport":{"available":true,"datagrams":true},"webgpu":{"available":true},
		"webcodecs":{"h264":true,"opus_decode":true,"opus_encode":true}}`
	must(t, exec(t, f.pool, `UPDATE user_devices SET capabilities = $2::jsonb WHERE id = $1::uuid`, f.deviceID, caps))
	k := f.park(t)
	f.enableWebTransport(t)

	res, err := f.coord.LaunchByProfile(ctx, f.userID, LaunchParams{AppID: f.steam, DeviceID: f.deviceID, Mic: true})
	if err != nil {
		t.Fatalf("claim: %v", err)
	}
	if res.Session.Transport != transportWebTransport {
		t.Errorf("claim transport %q, want webtransport", res.Session.Transport)
	}
	a := f.disp.assignFor(t, res.Session.ID)
	if a.AdoptSessionID != k {
		t.Errorf("claim adopts %q, want the park %s", a.AdoptSessionID, k)
	}
	if a.Transport != transportWebTransport || a.WTTokenHash == "" {
		t.Errorf("assign transport %q token %q, want webtransport with its first token", a.Transport, a.WTTokenHash)
	}
	if r := f.disp.stopReason(k); r != "" {
		t.Errorf("park stopped with %q, want it adopted", r)
	}
}

// #1214 council S-7: the claim read adopt_restream_transport_v1 on the host's connection,
// and the epoch that queues the assign is a downgraded agent's without it. The assign is not
// sent: that agent would adopt with no transport move.
func TestAWebTransportAdoptionIsNotSentOnAnEpochWithoutTheTransportCapability(t *testing.T) {
	f := newWarmFixture(t, 4)
	ctx := context.Background()
	f.disp.setAcrossTransports()
	caps := `{"bandwidth_kbps":50000,"rtt_ms":5,"max_decode_height":2160,"measured_at":"` +
		time.Now().UTC().Format(time.RFC3339) + `","codecs":{"h264":true},
		"webtransport":{"available":true,"datagrams":true},"webgpu":{"available":true},
		"webcodecs":{"h264":true,"opus_decode":true,"opus_encode":true}}`
	must(t, exec(t, f.pool, `UPDATE user_devices SET capabilities = $2::jsonb WHERE id = $1::uuid`, f.deviceID, caps))
	k := f.park(t)
	f.enableWebTransport(t)
	f.disp.mu.Lock()
	f.disp.epochWithoutTransport = true
	f.disp.mu.Unlock()

	res, err := f.coord.LaunchByProfile(ctx, f.userID, LaunchParams{AppID: f.steam, DeviceID: f.deviceID, Mic: true})
	if err != nil {
		t.Fatalf("claim: %v", err)
	}
	waitState(t, f, res.Session.ID, "failed")
	f.disp.mu.Lock()
	defer f.disp.mu.Unlock()
	for _, a := range f.disp.assigns {
		if a.SessionID == res.Session.ID {
			t.Fatalf("the assign adopting %s went out on an epoch that cannot move it", k)
		}
	}
}

// #1214 / amendment 106 dispatch guard: cross-transport adoption in BOTH
// directions (WebRTC park -> WebTransport claim, WebTransport park -> WebRTC
// claim, and WebTransport play -> WebRTC park on exit) is withheld at both
// session_assign and session_start when the dispatch connection lacks
// adopt_restream_transport_v1, and succeeds when the connection has it.
func TestCrossTransportAdoptDispatchGuard(t *testing.T) {
	ctx := context.Background()
	hasAssign := func(d *warmDispatcher, sid string) bool {
		d.mu.Lock()
		defer d.mu.Unlock()
		for _, a := range d.assigns {
			if a.SessionID == sid {
				return true
			}
		}
		return false
	}
	hasStart := func(d *warmDispatcher, sid string) bool {
		d.mu.Lock()
		defer d.mu.Unlock()
		for _, s := range d.starts {
			if s.SessionID == sid {
				return true
			}
		}
		return false
	}

	t.Run("WebRTC park -> WebTransport claim withheld at session_start on downgraded epoch", func(t *testing.T) {
		f := newWarmFixture(t, 4)
		f.disp.setAcrossTransports()
		caps := `{"bandwidth_kbps":50000,"rtt_ms":5,"max_decode_height":2160,"measured_at":"` +
			time.Now().UTC().Format(time.RFC3339) + `","codecs":{"h264":true},
			"webtransport":{"available":true,"datagrams":true},"webgpu":{"available":true},
			"webcodecs":{"h264":true,"opus_decode":true,"opus_encode":true}}`
		must(t, exec(t, f.pool, `UPDATE user_devices SET capabilities = $2::jsonb WHERE id = $1::uuid`, f.deviceID, caps))
		k := f.park(t)
		f.enableWebTransport(t)
		f.disp.mu.Lock()
		f.disp.dropTransportAfterAssign = true
		f.disp.mu.Unlock()

		res, err := f.coord.LaunchByProfile(ctx, f.userID, LaunchParams{AppID: f.steam, DeviceID: f.deviceID, Mic: true})
		if err != nil {
			t.Fatalf("claim: %v", err)
		}
		waitState(t, f, res.Session.ID, "failed")
		if !hasAssign(f.disp, res.Session.ID) {
			t.Fatalf("expected session_assign on the capable epoch before downgrade")
		}
		if hasStart(f.disp, res.Session.ID) {
			t.Fatalf("session_start for cross-transport claim adopting %s went out on an epoch without adopt_restream_transport_v1", k)
		}
	})

	t.Run("WebTransport play -> WebRTC park withheld at session_assign on downgraded epoch", func(t *testing.T) {
		f := newWarmFixture(t, 4)
		f.disp.setAcrossTransports()
		play := f.runningWebTransportTile(t)
		f.disp.mu.Lock()
		f.disp.epochWithoutTransport = true
		f.disp.mu.Unlock()

		f.coord.AgentState(ctx, f.hostID, heldStop(play))
		var parkID string
		must(t, f.pool.QueryRow(ctx, `SELECT id::text FROM sessions WHERE kind = 'parked' ORDER BY created_at DESC LIMIT 1`).Scan(&parkID))
		waitState(t, f, parkID, "failed")
		if hasAssign(f.disp, parkID) {
			t.Fatalf("park session_assign adopting WebTransport play %s went out on an epoch without adopt_restream_transport_v1", play)
		}
		if hasStart(f.disp, parkID) {
			t.Fatalf("park session_start went out after assign was withheld")
		}
		if r := f.disp.waitStop(t, play); r != "error" {
			t.Errorf("unadopted held play stop reason = %q, want error", r)
		}
	})

	t.Run("WebTransport play -> WebRTC park withheld at session_start on downgraded epoch", func(t *testing.T) {
		f := newWarmFixture(t, 4)
		f.disp.setAcrossTransports()
		play := f.runningWebTransportTile(t)
		f.disp.mu.Lock()
		f.disp.dropTransportAfterAssign = true
		f.disp.mu.Unlock()

		f.coord.AgentState(ctx, f.hostID, heldStop(play))
		var parkID string
		must(t, f.pool.QueryRow(ctx, `SELECT id::text FROM sessions WHERE kind = 'parked' ORDER BY created_at DESC LIMIT 1`).Scan(&parkID))
		waitState(t, f, parkID, "failed")
		if !hasAssign(f.disp, parkID) {
			t.Fatalf("expected park session_assign before downgrade")
		}
		if hasStart(f.disp, parkID) {
			t.Fatalf("park session_start adopting WebTransport play %s went out on an epoch without adopt_restream_transport_v1", play)
		}
	})

	t.Run("WebTransport park -> WebRTC claim supersedes without capability", func(t *testing.T) {
		f := newWarmFixture(t, 4)
		k := f.park(t)
		must(t, exec(t, f.pool, `UPDATE sessions SET transport = 'webtransport' WHERE id = $1::uuid`, k))
		_, err := f.coord.LaunchByProfile(ctx, f.userID, LaunchParams{AppID: f.steam, DeviceID: f.deviceID, Mic: true})
		var refused *ParkedClaimRefusedError
		if !errors.As(err, &refused) || refused.Cause != causeTransportDiffers {
			t.Fatalf("incapable err = %v, want ParkedClaimRefusedError(transport_differs)", err)
		}
		f.coord.AgentState(ctx, f.hostID, agentws.SessionStateMsg{SessionID: k, State: "stopped", HomeCleanupQualified: true})
		cold, err := f.coord.LaunchByProfile(ctx, f.userID, LaunchParams{AppID: f.steam, DeviceID: f.deviceID, Mic: true})
		if err != nil {
			t.Fatalf("cold retry: %v", err)
		}
		if a := f.disp.assignFor(t, cold.Session.ID); a.AdoptSessionID != "" {
			t.Fatalf("cold retry adopted %q, want fresh launch", a.AdoptSessionID)
		}
		f.disp.waitFor(t, "start")
	})

	t.Run("WebTransport park -> WebRTC claim adopts with capability", func(t *testing.T) {
		f := newWarmFixture(t, 4)
		f.disp.setAcrossTransports()
		k := f.park(t)
		must(t, exec(t, f.pool, `UPDATE sessions SET transport = 'webtransport' WHERE id = $1::uuid`, k))
		warm, err := f.coord.LaunchByProfile(ctx, f.userID, LaunchParams{AppID: f.steam, DeviceID: f.deviceID, Mic: true})
		if err != nil {
			t.Fatalf("capable claim: %v", err)
		}
		if a := f.disp.assignFor(t, warm.Session.ID); a.AdoptSessionID != k {
			t.Fatalf("capable claim adopted %q, want %s", a.AdoptSessionID, k)
		}
		f.disp.waitFor(t, "start")
		if !hasStart(f.disp, warm.Session.ID) {
			t.Fatalf("expected session_start for capable cross-transport claim")
		}
	})

	t.Run("WebTransport park -> WebRTC claim withheld at session_assign on downgraded epoch", func(t *testing.T) {
		f := newWarmFixture(t, 4)
		f.disp.setAcrossTransports()
		k := f.park(t)
		must(t, exec(t, f.pool, `UPDATE sessions SET transport = 'webtransport' WHERE id = $1::uuid`, k))
		f.disp.mu.Lock()
		f.disp.epochWithoutTransport = true
		f.disp.mu.Unlock()

		res, err := f.coord.LaunchByProfile(ctx, f.userID, LaunchParams{AppID: f.steam, DeviceID: f.deviceID, Mic: true})
		if err != nil {
			t.Fatalf("claim: %v", err)
		}
		waitState(t, f, res.Session.ID, "failed")
		if hasAssign(f.disp, res.Session.ID) {
			t.Fatalf("WebRTC claim session_assign adopting WebTransport park %s went out on an epoch without adopt_restream_transport_v1", k)
		}
	})
}

// Only a parked row a racing launch claimed reads as a lost claim (409 home_in_use);
// one stopped by expiry or eviction in the window is a Steam restart (503).
func TestAParkStoppedByExpiryInTheWindowIsASteamRestartNotHomeInUse(t *testing.T) {
	f := newWarmFixture(t, 4)
	k := f.park(t)
	afterParkedRead = func() {
		must(t, exec(t, f.pool, `UPDATE sessions SET state = 'stopped', state_detail = 'stop requested',
			stop_reason = $2, ended_at = now() WHERE id = $1::uuid`, k, StopReasonParkedExpired))
	}
	t.Cleanup(func() { afterParkedRead = nil })
	_, err := f.coord.LaunchByProfile(context.Background(), f.userID,
		LaunchParams{AppID: f.steam, DeviceID: f.deviceID, Mic: true})
	var refused *ParkedClaimRefusedError
	var inUse *HomeInUseError
	if !errors.As(err, &refused) || refused.Warming || errors.As(err, &inUse) {
		t.Fatalf("err = %v, want the retryable refused claim (steam_restarting), never home_in_use", err)
	}
}

// Without adopt_restream_v1 the same launch supersedes, and a park on exit
// copies the play row's stream as before.
func TestClaimWithoutRestreamSupersedesOnBitrate(t *testing.T) {
	f := newWarmFixture(t, 4)
	k := f.park(t)
	must(t, exec(t, f.pool, `UPDATE sessions SET bitrate_kbps = bitrate_kbps + 5000 WHERE id = $1::uuid`, k))
	_, err := f.coord.LaunchByProfile(context.Background(), f.userID,
		LaunchParams{AppID: f.steam, DeviceID: f.deviceID, Mic: true})
	var refused *ParkedClaimRefusedError
	if !errors.As(err, &refused) || refused.Cause != causeStreamDiffers {
		t.Fatalf("err = %v, want a refused claim with cause stream_differs", err)
	}
	if r := f.disp.stopReason(k); r != StopReasonParkedSuperseded {
		t.Errorf("session_stop reason = %q, want parked_superseded", r)
	}
}

func TestClaimRacingExpiryHasOneWinner(t *testing.T) {
	for i := 0; i < 5; i++ {
		t.Run(fmt.Sprint(i), func(t *testing.T) { claimRacingExpiry(t) })
	}
}

func claimRacingExpiry(t *testing.T) {
	f := newWarmFixture(t, 4)
	k := f.park(t)
	setWarm(t, f.pool, false, "library_open", 10) // expiry stops every parked session

	var wg sync.WaitGroup
	var launchErr error
	wg.Add(2)
	go func() {
		defer wg.Done()
		_, launchErr = f.coord.LaunchByProfile(context.Background(), f.userID,
			LaunchParams{AppID: f.steam, DeviceID: f.deviceID, Mic: true})
	}()
	go func() {
		defer wg.Done()
		_, _ = f.coord.ExpireParked(context.Background())
	}()
	wg.Wait()
	got := readRow(t, f.pool, k)
	var refused *ParkedClaimRefusedError
	switch {
	case launchErr == nil:
		if got.Detail != "claimed" || got.StopReason != "" {
			t.Fatalf("claim won but parked row is %+v", got)
		}
	case errors.As(launchErr, &refused):
		if got.State != "stopping" || got.StopReason != StopReasonParkedExpired {
			t.Fatalf("expiry won but parked row is %+v", got)
		}
	default:
		t.Fatalf("launch err = %v, want success or a refused claim", launchErr)
	}
}

func TestClaimRacingEvictionHasOneWinner(t *testing.T) {
	for i := 0; i < 5; i++ {
		t.Run(fmt.Sprint(i), func(t *testing.T) { claimRacingEviction(t) })
	}
}

func claimRacingEviction(t *testing.T) {
	f := newWarmFixture(t, 2) // the parked session fills the GPU
	k := f.park(t)
	other := warmUser(t, f.pool, "evictor")

	var wg sync.WaitGroup
	var claimErr error
	wg.Add(2)
	go func() {
		defer wg.Done()
		_, claimErr = f.coord.LaunchByProfile(context.Background(), f.userID,
			LaunchParams{AppID: f.steam, DeviceID: f.deviceID, Mic: true})
	}()
	go func() {
		defer wg.Done()
		_, _ = f.coord.Launch(context.Background(), other, f.appID, StreamOverride{})
	}()
	wg.Wait()
	got := readRow(t, f.pool, k)
	var refused *ParkedClaimRefusedError
	switch {
	case claimErr == nil:
		if got.Detail != "claimed" || got.StopReason != "" {
			t.Fatalf("claim won but parked row is %+v", got)
		}
	case errors.As(claimErr, &refused):
		if got.State != "stopping" || got.StopReason != StopReasonParkedEvicted {
			t.Fatalf("eviction won but parked row is %+v", got)
		}
	default:
		t.Fatalf("claim err = %v, want success or a refused claim", claimErr)
	}
}

func TestFailedClaimStopsTheParkedSessionAndRefusesWithCapacity(t *testing.T) {
	f := newWarmFixture(t, 4)
	k := f.park(t)
	// The parked runtime encodes another frame rate: check 4 fails.
	must(t, exec(t, f.pool, `UPDATE sessions SET fps = 30 WHERE id = $1::uuid`, k))

	_, err := f.coord.LaunchByProfile(context.Background(), f.userID,
		LaunchParams{AppID: f.steam, DeviceID: f.deviceID, Mic: true})
	var refused *ParkedClaimRefusedError
	if !errors.As(err, &refused) || !errors.Is(err, ErrCapacityExhausted) {
		t.Fatalf("err = %v, want a refused claim that reads as capacity_exhausted", err)
	}
	if got := readRow(t, f.pool, k); got.State != "stopping" || got.StopReason != StopReasonParkedSuperseded {
		t.Errorf("parked row %+v, want stopping / parked_superseded", got)
	}
	if r := f.disp.stopReason(k); r != StopReasonParkedSuperseded {
		t.Errorf("session_stop reason = %q, want parked_superseded", r)
	}
	var plays int
	must(t, f.pool.QueryRow(context.Background(), `SELECT count(*) FROM sessions WHERE kind = 'play'`).Scan(&plays))
	if plays != 0 {
		t.Errorf("play rows = %d, want none persisted for a refused launch", plays)
	}
}

// --- park on exit ----------------------------------------------------------------

func (f *warmFixture) runningTile(t *testing.T) string {
	t.Helper()
	tile := seedTile(t, f.pool, f.steam, "Hades", "1145360")
	res, err := f.coord.LaunchByProfile(context.Background(), f.userID, LaunchParams{AppID: tile, DeviceID: f.deviceID})
	if err != nil {
		t.Fatalf("launch tile: %v", err)
	}
	f.disp.waitFor(t, "start")
	f.running(t, res.Session.ID)
	return res.Session.ID
}

func heldStop(id string) agentws.SessionStateMsg {
	return agentws.SessionStateMsg{SessionID: id, State: "stopped", Detail: "game exited",
		RuntimeHeld: true, HomeCleanupQualified: true}
}

func TestParkOnExitParksTheHeldRuntime(t *testing.T) {
	f := newWarmFixture(t, 4)
	ctx := context.Background()
	play := f.runningTile(t)
	before := readRow(t, f.pool, play)

	f.coord.AgentState(ctx, f.hostID, heldStop(play))

	if got := readRow(t, f.pool, play); got.State != "stopped" || got.Detail != "game exited" {
		t.Fatalf("play row %+v, want stopped / game exited", got)
	}
	k := f.parkedID(t)
	if k == "" {
		t.Fatal("no parked session")
	}
	got := readRow(t, f.pool, k)
	if got.State != "assigned" || got.GPUID != before.GPUID || got.Slots != before.Slots {
		t.Errorf("parked row %+v, want assigned on gpu %s holding %d slots", got, before.GPUID, before.Slots)
	}
	var app string
	must(t, f.pool.QueryRow(ctx, `SELECT app_id::text FROM sessions WHERE id = $1::uuid`, k).Scan(&app))
	if got := f.holder(t); app != f.steam || got != play {
		t.Errorf("parked app=%s hold=%s, want the Steam parent and the hold kept on %s (not cleared as cleanup proof)", app, got, play)
	}
	a := f.disp.assignFor(t, k)
	if a.Kind != KindParked || a.AdoptSessionID != play || envOf(t, a.App)["STEAM_STARTUP_FLAGS"] != "-silent" {
		t.Errorf("assign kind=%q adopt=%q flags=%q, want parked adopting %s with -silent",
			a.Kind, a.AdoptSessionID, envOf(t, a.App)["STEAM_STARTUP_FLAGS"], play)
	}
	f.disp.waitFor(t, "start")
	f.coord.AgentState(ctx, f.hostID, agentws.SessionStateMsg{SessionID: k, State: "starting"})
	if got := f.holder(t); got != k {
		t.Errorf("hold = %s after the parked session's first report, want %s", got, k)
	}
}

// #1163: only WebRTC plays park on exit. Every park is inserted with the
// transport column's WebRTC default, and no restream moves a runtime between
// transports (#1161), so a WebTransport launch could never adopt a park a
// WebTransport play left behind. Such a play releases its runtime instead, and
// Steam stops with it; a WebRTC play still parks.
func TestParkOnExitIsWebRTCOnly(t *testing.T) {
	t.Run("a WebRTC play still parks", func(t *testing.T) {
		f := newWarmFixture(t, 4)
		play := f.runningTile(t)
		f.coord.AgentState(context.Background(), f.hostID, heldStop(play))
		if n := countParked(t, f.pool); n != 1 {
			t.Fatalf("parked rows = %d, want the WebRTC play's park", n)
		}
		if k := f.parkedID(t); k == "" || f.disp.assignFor(t, k).AdoptSessionID != play {
			t.Fatalf("park = %q, want a parked row adopting %s", k, play)
		}
	})

	t.Run("a WebTransport play does not park", func(t *testing.T) {
		f := newWarmFixture(t, 4)
		play := f.runningWebTransportTile(t)
		f.coord.AgentState(context.Background(), f.hostID, heldStop(play))
		if got := readRow(t, f.pool, play); got.State != "stopped" || got.StopReason != stopReasonRuntimeReleased {
			t.Fatalf("play row %+v, want stopped / %s", got, stopReasonRuntimeReleased)
		}
		if n := countParked(t, f.pool); n != 0 {
			t.Fatalf("parked rows = %d, want none: no launch can adopt a WebTransport play's park", n)
		}
		if r := f.disp.stopReason(play); r != "user_requested" {
			t.Errorf("session_stop reason = %q, want user_requested (the runtime is released, Steam stops)", r)
		}
	})

	t.Run("a WebTransport play parks on a host that adopts across transports", func(t *testing.T) {
		f := newWarmFixture(t, 4)
		f.disp.setAcrossTransports()
		play := f.runningWebTransportTile(t)
		f.coord.AgentState(context.Background(), f.hostID, heldStop(play))
		k := f.parkedID(t)
		if k == "" || f.disp.assignFor(t, k).AdoptSessionID != play {
			t.Fatalf("park = %q, want a parked row adopting %s (amendment 106)", k, play)
		}
		var transport string
		must(t, f.pool.QueryRow(context.Background(), `SELECT transport FROM sessions WHERE id = $1::uuid`, k).Scan(&transport))
		if transport != transportWebRTC {
			t.Errorf("park transport %q, want webrtc: every parked row is", transport)
		}
	})
}

// runningWebTransportTile launches the Steam app on a WebTransport profile and
// reports it running, as the agent would.
func (f *warmFixture) runningWebTransportTile(t *testing.T) string {
	t.Helper()
	ctx := context.Background()
	f.enableWebTransport(t)
	res, err := f.coord.LaunchByProfile(ctx, f.userID, LaunchParams{AppID: f.steam, DeviceID: f.deviceID})
	if err != nil {
		t.Fatalf("WebTransport launch: %v", err)
	}
	if res.Session.Transport != transportWebTransport {
		t.Fatalf("launch transport %q, want %s", res.Session.Transport, transportWebTransport)
	}
	f.disp.waitFor(t, "start")
	f.running(t, res.Session.ID)
	return res.Session.ID
}

// enableWebTransport makes the fixture's device and host able to stream on
// WebTransport and every launch profile ask for it.
func (f *warmFixture) enableWebTransport(t *testing.T) {
	t.Helper()
	caps := `{"bandwidth_kbps":50000,"rtt_ms":5,"max_decode_height":2160,"measured_at":"` +
		time.Now().UTC().Format(time.RFC3339) + `","codecs":{"h264":true},
		"webtransport":{"available":true,"datagrams":true},"webgpu":{"available":true},
		"webcodecs":{"h264":true,"opus_decode":true,"opus_encode":true}}`
	must(t, exec(t, f.pool, `UPDATE user_devices SET capabilities = $2::jsonb WHERE id = $1::uuid`, f.deviceID, caps))
	must(t, exec(t, f.pool, `UPDATE launch_profiles SET transport = 'webtransport'`))
	must(t, exec(t, f.pool, `UPDATE hosts SET transports = '["webrtc","webtransport"]', wt_port = 4433,
		wt_addresses = '["192.0.2.10"]',
		wt_certificates = jsonb_build_array(jsonb_build_object('sha256', $2::text,
			'not_before', now() - interval '1 day', 'not_after', now() + interval '10 days'))
		WHERE id = $1::uuid`, f.hostID, wtCertA))
}

// A library-open heartbeat parks nothing exactly when the launch it warms for would plan
// WebTransport, by the launch's own transport decision: every park is WebRTC-only, so such a
// launch would supersede it and cold-start Steam behind a 503 (#1163). Every arm where the
// launch plans WebRTC still parks.
func TestHeartbeatSkipsAUserWhoseLaunchWouldBeWebTransport(t *testing.T) {
	ctx := context.Background()
	for _, tc := range []struct {
		name   string
		setup  func(t *testing.T, f *warmFixture)
		parked int
	}{
		{"a WebTransport-capable device on a webtransport profile", func(t *testing.T, f *warmFixture) {}, 0},
		{"a device without WebTransport still parks", func(t *testing.T, f *warmFixture) {
			must(t, exec(t, f.pool, `UPDATE user_devices SET capabilities = capabilities - 'webtransport' WHERE id = $1::uuid`, f.deviceID))
		}, 1},
		{"a host with no WebTransport endpoint still parks", func(t *testing.T, f *warmFixture) {
			must(t, exec(t, f.pool, `UPDATE hosts SET transports = '["webrtc"]' WHERE id = $1::uuid`, f.hostID))
		}, 1},
		{"a device that cannot decode the codec over WebCodecs still parks", func(t *testing.T, f *warmFixture) {
			must(t, exec(t, f.pool, `UPDATE user_devices SET capabilities = capabilities || '{"webcodecs":{"opus_decode":true}}'
				WHERE id = $1::uuid`, f.deviceID))
		}, 1},
		{"an opt-in profile still parks", func(t *testing.T, f *warmFixture) {
			must(t, exec(t, f.pool, `UPDATE launch_profiles SET transport = 'webtransport_opt_in'`))
		}, 1},
		{"an opt-in profile on PyroWave prefer, with PyroWave eligible, parks nothing", func(t *testing.T, f *warmFixture) {
			f.enablePyroWavePrefer(t)
		}, 0},
		{"the same with PyroWave off still parks", func(t *testing.T, f *warmFixture) {
			f.enablePyroWavePrefer(t)
			must(t, exec(t, f.pool, `UPDATE launch_profiles SET pyrowave_mode = 'off'`))
		}, 1},
	} {
		t.Run(tc.name, func(t *testing.T) {
			f := newWarmFixture(t, 4)
			f.enableWebTransport(t)
			tc.setup(t, f)
			f.coord.SteamWarmHeartbeat(ctx, f.userID, false, f.deviceID)
			if n := countParked(t, f.pool); n != tc.parked {
				t.Fatalf("parked rows = %d, want %d", n, tc.parked)
			}
		})
	}
}

// Amendment 106: on a host whose agent adopts across transports the planned transport withholds
// nothing; only a launch that would want PyroWave on every GPU is still withheld.
func TestHeartbeatAcrossTransportsWithholdsOnlyPyroWave(t *testing.T) {
	ctx := context.Background()
	for _, tc := range []struct {
		name   string
		setup  func(t *testing.T, f *warmFixture)
		parked int
	}{
		{"a WebTransport-capable device on a webtransport profile parks", func(t *testing.T, f *warmFixture) {}, 1},
		{"an opt-in profile on PyroWave prefer, with PyroWave eligible, parks nothing", func(t *testing.T, f *warmFixture) {
			f.enablePyroWavePrefer(t)
		}, 0},
		{"the same with PyroWave off parks", func(t *testing.T, f *warmFixture) {
			f.enablePyroWavePrefer(t)
			must(t, exec(t, f.pool, `UPDATE launch_profiles SET pyrowave_mode = 'off'`))
		}, 1},
	} {
		t.Run(tc.name, func(t *testing.T) {
			f := newWarmFixture(t, 4)
			f.disp.setAcrossTransports()
			f.enableWebTransport(t)
			tc.setup(t, f)
			f.coord.SteamWarmHeartbeat(ctx, f.userID, false, f.deviceID)
			if n := countParked(t, f.pool); n != tc.parked {
				t.Fatalf("parked rows = %d, want %d", n, tc.parked)
			}
		})
	}
}

// #1224: on a mixed-GPU host (GPU 0 PyroWave-capable, GPU 1 not) the launch plans WebTransport
// on GPU 0 and WebRTC on GPU 1, so the park must land on GPU 1, where a WebRTC launch adopts it.
// GPU 1 has fewer free slots, so an unpinned park would take GPU 0.
func TestHeartbeatPinsTheParkToAWebRTCPlanningGPU(t *testing.T) {
	f := newWarmFixture(t, 4)
	f.enableWebTransport(t)
	f.enablePyroWavePrefer(t)
	must(t, exec(t, f.pool, `INSERT INTO gpus (host_id, index, vram_mb_total, encode_slots_total)
		VALUES ($1::uuid, 1, 16384, 3)`, f.hostID))
	must(t, exec(t, f.pool, `UPDATE gpus SET codecs = '["h264"]' WHERE host_id = $1::uuid AND index = 1`, f.hostID))

	f.coord.SteamWarmHeartbeat(context.Background(), f.userID, false, f.deviceID)

	var idx int32
	if err := f.pool.QueryRow(context.Background(), `SELECT g.index FROM sessions s JOIN gpus g ON g.id = s.gpu_id
		WHERE s.kind = 'parked'`).Scan(&idx); err != nil || idx != 1 {
		t.Fatalf("parked on gpu %v (err %v), want the WebRTC-planning GPU 1", idx, err)
	}
}

// enablePyroWavePrefer makes an Auto launch pick PyroWave, hence WebTransport, with no request
// switch: an opt-in profile on prefer, a GPU that passed its probe, a WebGPU device with a fresh
// fast link.
func (f *warmFixture) enablePyroWavePrefer(t *testing.T) {
	t.Helper()
	must(t, exec(t, f.pool, `UPDATE launch_profiles SET transport = 'webtransport_opt_in', pyrowave_mode = 'prefer'`))
	must(t, exec(t, f.pool, `UPDATE gpus SET codecs = '["h264","pyrowave"]' WHERE host_id = $1::uuid`, f.hostID))
	must(t, exec(t, f.pool, `UPDATE user_devices SET capabilities = capabilities ||
		'{"webgpu":{"available":true},"bandwidth_kbps":900000,"rtt_ms":2}' WHERE id = $1::uuid`, f.deviceID))
}

func TestParkOnExitReleasesWhenARuleSaysNo(t *testing.T) {
	cases := []struct {
		name  string
		setup func(t *testing.T, f *warmFixture)
	}{
		{"switch off", func(t *testing.T, f *warmFixture) { setWarm(t, f.pool, false, "library_open", 10) }},
		{"another live session", func(t *testing.T, f *warmFixture) {
			if _, err := f.store.ScheduleAndCreate(context.Background(), launchParams(f.seedIDs)); err != nil {
				t.Fatalf("second session: %v", err)
			}
		}},
		{"cordoned host", func(t *testing.T, f *warmFixture) {
			must(t, exec(t, f.pool, `UPDATE hosts SET status = 'draining'`))
		}},
		{"host without parked_sessions_v1", func(t *testing.T, f *warmFixture) { f.disp.setParks(false) }},
	}
	for _, c := range cases {
		t.Run(c.name, func(t *testing.T) {
			f := newWarmFixture(t, 4)
			play := f.runningTile(t)
			c.setup(t, f)
			f.coord.AgentState(context.Background(), f.hostID, heldStop(play))
			if got := readRow(t, f.pool, play); got.State != "stopped" {
				t.Fatalf("play row %+v, want stopped", got)
			}
			if n := countParked(t, f.pool); n != 0 {
				t.Errorf("parked rows = %d, want a release", n)
			}
			if f.disp.stopReason(play) == "" {
				t.Error("no session_stop for the ended id: the held runtime is never released")
			}
		})
	}
}

// A released runtime keeps the ended row's hold until the agent's qualified
// `stopped` for it (agent-api.md §session_state, runtime_held), and a same-home
// relaunch meanwhile gets the retryable 503, never home_conflict; after the
// proof it is admitted.
func TestReleasedHeldRuntimeAnswers503UntilTheQualifiedStop(t *testing.T) {
	f := newWarmFixture(t, 8)
	ctx := context.Background()
	play := f.runningTile(t)
	setWarm(t, f.pool, false, "library_open", 10) // a release, not a park

	f.coord.AgentState(ctx, f.hostID, heldStop(play))
	holder := func() string {
		var h *string
		must(t, f.pool.QueryRow(ctx, `SELECT pending_home_session_id::text FROM managed_home_claims`).Scan(&h))
		return deref(h)
	}
	if got := holder(); got != play {
		t.Fatalf("hold = %q after the runtime_held stop, want it kept on %s", got, play)
	}
	if got := readRow(t, f.pool, play); got.StopReason != stopReasonRuntimeReleased {
		t.Fatalf("released row %+v, want stop_reason runtime_released", got)
	}

	start := time.Now()
	_, err := f.coord.LaunchByProfile(ctx, f.userID, LaunchParams{AppID: f.steam, DeviceID: f.deviceID})
	var refused *ParkedClaimRefusedError
	if !errors.As(err, &refused) || refused.Warming || refused.HolderID != play {
		t.Fatalf("relaunch while released = %v, want the 503 refusal naming the held row privately", err)
	}
	if time.Since(start) > 2*time.Second {
		t.Errorf("relaunch waited %v on the hold, want an immediate 503", time.Since(start))
	}

	f.coord.AgentState(ctx, f.hostID, agentws.SessionStateMsg{SessionID: play, State: "stopped",
		Detail: "stopped", HomeCleanupQualified: true})
	res, err := f.coord.LaunchByProfile(ctx, f.userID, LaunchParams{AppID: f.steam, DeviceID: f.deviceID})
	if err != nil {
		t.Fatalf("relaunch after the cleanup proof: %v", err)
	}
	f.disp.assignFor(t, res.Session.ID)
	if got := holder(); got != res.Session.ID {
		t.Errorf("hold = %q, want the relaunched session %s", got, res.Session.ID)
	}
}

// --- eviction, supersede and suppression ------------------------------------------

func TestEvictionStopsOnlyTheOldestEligibleParkedSession(t *testing.T) {
	f := newWarmFixture(t, 4)
	ctx := context.Background()
	a, b, c := warmUser(t, f.pool, "a"), warmUser(t, f.pool, "b"), warmUser(t, f.pool, "c")
	older := insertParked(t, f.pool, a, f.steam, f.hostID, f.gpuID, 2, "10 minutes")
	must(t, exec(t, f.pool, `UPDATE sessions SET created_at = now() - interval '1 hour' WHERE id = $1::uuid`, older))
	newer := insertParked(t, f.pool, b, f.steam, f.hostID, f.gpuID, 2, "10 minutes")

	_, err := f.coord.Launch(ctx, c, f.appID, StreamOverride{})
	if !errors.Is(err, ErrCapacityExhausted) {
		t.Fatalf("launch onto a full GPU: err = %v, want capacity_exhausted (the attempt is still refused)", err)
	}
	if got := readRow(t, f.pool, older); got.State != "stopping" || got.StopReason != StopReasonParkedEvicted {
		t.Errorf("oldest parked %+v, want stopping / parked_evicted", got)
	}
	if got := readRow(t, f.pool, newer); got.State != "running" {
		t.Errorf("newer parked %+v, want untouched: one eviction per refused attempt", got)
	}
	// The retry gets the room once the evicted session is stopped.
	must(t, exec(t, f.pool, `UPDATE sessions SET state = 'stopped', ended_at = now() WHERE id = $1::uuid`, older))
	if _, err := f.coord.Launch(ctx, c, f.appID, StreamOverride{}); err != nil {
		t.Fatalf("retry after the eviction: %v", err)
	}
}

func TestHeartbeatNeverEvicts(t *testing.T) {
	f := newWarmFixture(t, 2)
	other := warmUser(t, f.pool, "other")
	theirs := insertParked(t, f.pool, other, f.steam, f.hostID, f.gpuID, 2, "10 minutes")
	f.coord.SteamWarmHeartbeat(context.Background(), f.userID, false, f.deviceID)
	if got := readRow(t, f.pool, theirs); got.State != "running" {
		t.Errorf("another user's parked session %+v, want untouched by a heartbeat", got)
	}
	if f.parkedID(t) != "" {
		t.Error("heartbeat parked with no room")
	}
}

func TestNonSteamLaunchSupersedesAndSuppresses(t *testing.T) {
	for _, rewarm := range []string{"library_open", "next_steam_launch"} {
		t.Run(rewarm, func(t *testing.T) {
			f := newWarmFixture(t, 4)
			ctx := context.Background()
			setWarm(t, f.pool, true, rewarm, 10)
			k := f.park(t)

			if _, err := f.coord.LaunchByProfile(ctx, f.userID, LaunchParams{AppID: f.appID, DeviceID: f.deviceID}); err != nil {
				t.Fatalf("non-Steam launch: %v", err)
			}
			if got := readRow(t, f.pool, k); got.State != "stopping" || got.StopReason != StopReasonParkedSuperseded {
				t.Errorf("parked row %+v, want stopping / parked_superseded", got)
			}
			var suppressed bool
			must(t, f.pool.QueryRow(ctx, `SELECT steam_warm_suppressed FROM users WHERE id = $1::uuid`, f.userID).Scan(&suppressed))
			if suppressed != (rewarm == "next_steam_launch") {
				t.Errorf("steam_warm_suppressed = %v under %s", suppressed, rewarm)
			}

			// The next Steam launch clears it.
			f.ended(t, k)
			if _, err := f.coord.LaunchByProfile(ctx, f.userID, LaunchParams{AppID: f.steam, DeviceID: f.deviceID}); err != nil {
				t.Fatalf("Steam launch: %v", err)
			}
			must(t, f.pool.QueryRow(ctx, `SELECT steam_warm_suppressed FROM users WHERE id = $1::uuid`, f.userID).Scan(&suppressed))
			if suppressed {
				t.Error("a Steam launch did not clear steam_warm_suppressed")
			}
		})
	}
}

func TestOwnParkedSessionInTheWayIsSupersededNotEvicted(t *testing.T) {
	f := newWarmFixture(t, 2)
	setWarm(t, f.pool, true, "next_steam_launch", 10)
	k := insertParked(t, f.pool, f.userID, f.steam, f.hostID, f.gpuID, 2, "10 minutes")
	must(t, exec(t, f.pool, `UPDATE gpus SET encode_slots_total = 2`))

	// The ordinary app needs a slot the caller's own parked session holds.
	if _, err := f.coord.Launch(context.Background(), f.userID, f.appID, StreamOverride{}); !errors.Is(err, ErrCapacityExhausted) {
		t.Fatalf("err = %v, want capacity_exhausted", err)
	}
	if got := readRow(t, f.pool, k); got.StopReason != StopReasonParkedSuperseded {
		t.Errorf("own parked row %+v, want parked_superseded", got)
	}
	var suppressed bool
	must(t, f.pool.QueryRow(context.Background(), `SELECT steam_warm_suppressed FROM users WHERE id = $1::uuid`, f.userID).Scan(&suppressed))
	if !suppressed {
		t.Error("superseding by eviction did not apply next_steam_launch")
	}
}

func TestSwapOutsideTheFamilySupersedes(t *testing.T) {
	f := newWarmFixture(t, 8)
	ctx := context.Background()
	sess, err := f.store.ScheduleAndCreate(ctx, launchParams(f.seedIDs))
	if err != nil {
		t.Fatalf("session: %v", err)
	}
	f.running(t, sess.ID)
	k := insertParked(t, f.pool, f.userID, f.steam, f.hostID, f.gpuID, 2, "10 minutes")
	var other string
	must(t, f.pool.QueryRow(ctx, `INSERT INTO apps (name, default_encode_slots) VALUES ('other', 1)
		RETURNING id::text`).Scan(&other))
	entitleAll(t, f.pool, other)

	if _, err := f.coord.Swap(ctx, sess.ID, other); err != nil {
		t.Fatalf("swap: %v", err)
	}
	if got := readRow(t, f.pool, k); got.StopReason != StopReasonParkedSuperseded {
		t.Errorf("parked row %+v, want parked_superseded after an accepted swap", got)
	}
}

// --- expiry and drains -------------------------------------------------------------

func TestExpireParkedStopsPastDeadlineThenEverythingWhenOff(t *testing.T) {
	f := newWarmFixture(t, 8)
	ctx := context.Background()
	u2 := warmUser(t, f.pool, "u2")
	past := insertParked(t, f.pool, f.userID, f.steam, f.hostID, f.gpuID, 2, "-1 minute")
	future := insertParked(t, f.pool, u2, f.steam, f.hostID, f.gpuID, 2, "10 minutes")

	if n, err := f.coord.ExpireParked(ctx); err != nil || n != 1 {
		t.Fatalf("expire = %d, %v; want 1", n, err)
	}
	if got := readRow(t, f.pool, past); got.State != "stopping" || got.StopReason != StopReasonParkedExpired {
		t.Errorf("past-deadline row %+v, want stopping / parked_expired", got)
	}
	if f.disp.stopReason(past) != StopReasonParkedExpired {
		t.Error("no parked_expired session_stop sent")
	}
	if got := readRow(t, f.pool, future); got.State != "running" {
		t.Errorf("in-deadline row %+v, want untouched", got)
	}

	setWarm(t, f.pool, false, "library_open", 10)
	if n, err := f.coord.ExpireParked(ctx); err != nil || n != 1 {
		t.Fatalf("expire with the switch off = %d, %v; want 1", n, err)
	}
	if got := readRow(t, f.pool, future); got.StopReason != StopReasonParkedExpired {
		t.Errorf("row %+v, want stopped while warm Steam is off", got)
	}
}

func TestGracefulDrainStopsOnlyParkedSessions(t *testing.T) {
	f := newWarmFixture(t, 8)
	ctx := context.Background()
	play, err := f.store.ScheduleAndCreate(ctx, launchParams(f.seedIDs))
	if err != nil {
		t.Fatalf("play: %v", err)
	}
	f.running(t, play.ID)
	k := insertParked(t, f.pool, warmUser(t, f.pool, "p"), f.steam, f.hostID, f.gpuID, 2, "10 minutes")

	if _, err := f.coord.DrainHost(ctx, f.hostID, false); err != nil {
		t.Fatalf("drain: %v", err)
	}
	if got := readRow(t, f.pool, k); got.State != "stopping" || got.StopReason != "host_draining" {
		t.Errorf("parked row %+v, want stopping / host_draining", got)
	}
	if got := readRow(t, f.pool, play.ID); got.State != "running" {
		t.Errorf("play row %+v, want left to end on its own", got)
	}
}

// --- what leaves a parked session out ----------------------------------------------

func TestUserListAndQuotaLeaveParkedSessionsOut(t *testing.T) {
	f := newWarmFixture(t, 8)
	ctx := context.Background()
	k := insertParked(t, f.pool, f.userID, f.steam, f.hostID, f.gpuID, 2, "10 minutes")

	list, _, err := f.store.ListByUser(ctx, f.userID, "", 50)
	if err != nil || len(list) != 0 {
		t.Fatalf("ListByUser = %d items, %v; want the parked session left out", len(list), err)
	}
	must(t, exec(t, f.pool, `UPDATE users SET max_concurrent_sessions = 1`))
	if _, err := f.store.ScheduleAndCreate(ctx, launchParams(f.seedIDs)); err != nil {
		t.Fatalf("launch at quota 1 beside a parked session: %v (a parked session is never counted)", err)
	}
	admin, _, err := f.store.ListAll(ctx, "", 50, AdminStateActive)
	if err != nil {
		t.Fatalf("ListAll: %v", err)
	}
	found := false
	for _, r := range admin {
		found = found || (r.ID == k && r.Kind == KindParked)
	}
	if !found {
		t.Error("admin list does not show the parked session with kind parked")
	}
}

func TestHomeInUseNeverNamesAParkedHolder(t *testing.T) {
	f := newWarmFixture(t, 8)
	k := insertParked(t, f.pool, f.userID, f.steam, f.hostID, f.gpuID, 2, "10 minutes")
	must(t, exec(t, f.pool, `UPDATE sessions SET state = 'stopping' WHERE id = $1::uuid`, k))

	conflict, err := f.store.HasLiveUserAppSession(context.Background(), f.userID, f.steam, "")
	if err != nil || conflict == nil {
		t.Fatalf("conflict = %v, %v; want the parked holder to block the home", conflict, err)
	}
	if conflict.SessionID != "" || !conflict.Stopping {
		t.Errorf("conflict = %+v, want no session id and stopping", conflict)
	}

	// The launch guard names it to LaunchByProfile only, which answers the 503.
	p := launchParams(f.seedIDs)
	p.AppID, p.HomeAppID, p.ManagedHome, p.NeedEncodeSlots = f.steam, f.steam, true, 2
	_, err = f.store.ScheduleAndCreate(context.Background(), p)
	var inUse *HomeInUseError
	if !errors.As(err, &inUse) || inUse.SessionID != "" || inUse.parkedID != k {
		t.Fatalf("launch guard err = %v (%+v), want an unnamed holder carrying the parked id", err, inUse)
	}
}

// --- shader progress -----------------------------------------------------------------

func TestLaunchProgressStoredClearedAndServed(t *testing.T) {
	f := newWarmFixture(t, 4)
	ctx := context.Background()
	sess, err := f.store.ScheduleAndCreate(ctx, launchParams(f.seedIDs))
	if err != nil {
		t.Fatalf("session: %v", err)
	}
	f.running(t, sess.ID)
	report := func(detail, progress string) {
		m := agentws.SessionStateMsg{SessionID: sess.ID, State: "running", Detail: detail}
		if progress != "" {
			m.LaunchProgress = json.RawMessage(progress)
		}
		f.coord.AgentState(ctx, f.hostID, m)
	}
	// Compared decoded: jsonb normalizes the stored text.
	stored := func() string {
		got, err := f.store.Get(ctx, sess.ID)
		if err != nil {
			t.Fatalf("get: %v", err)
		}
		if got.LaunchProgress == nil {
			return ""
		}
		var v struct {
			Step    string `json:"step"`
			Percent int    `json:"percent"`
		}
		must(t, json.Unmarshal(got.LaunchProgress, &v))
		return fmt.Sprintf("%s:%d", v.Step, v.Percent)
	}

	report(appDetailBooting, `{"step":"shaders","percent":42}`)
	if got := stored(); got != "shaders:42" {
		t.Fatalf("launch_progress = %s, want the accepted value", got)
	}
	for _, bad := range []string{
		`{"step":"compile","percent":1}`, `{"step":"shaders","percent":101}`,
		`{"step":"shaders","percent":4.5}`, `{"step":"shaders","percent":null}`,
		`{"step":"shaders","percent":5,"extra":1}`, `"shaders"`,
	} {
		report(appDetailBooting, bad)
		if got := stored(); got != "shaders:42" {
			t.Errorf("after %s launch_progress = %s, want the bad value dropped", bad, got)
		}
	}
	got, _ := f.store.Get(ctx, sess.ID)
	body, _ := json.Marshal(toSessionResp(got))
	var served map[string]any
	_ = json.Unmarshal(body, &served)
	if p, ok := served["launch_progress"].(map[string]any); !ok || p["percent"] != float64(42) || served["kind"] != "play" {
		t.Errorf("served launch_progress=%v kind=%v", served["launch_progress"], served["kind"])
	}

	report(appDetailPresented, "")
	if got := stored(); got != "" {
		t.Errorf("launch_progress = %s after app presented, want cleared", got)
	}
	report(appDetailPresented, `{"step":"shaders","percent":7}`)
	if got := stored(); got != "" {
		t.Errorf("launch_progress = %s stored outside app booting", got)
	}
	body, _ = json.Marshal(toSessionResp(Session{Kind: KindPlay}))
	_ = json.Unmarshal(body, &served)
	if v, ok := served["launch_progress"]; !ok || v != nil {
		t.Errorf("launch_progress serialized as %v (present=%v), want null", v, ok)
	}
}

// --- Steam dialogs -----------------------------------------------------------------

func TestSteamDialogsReachTheSteamAppOnlyAsTheFixedValue(t *testing.T) {
	f := newWarmFixture(t, 8)
	ctx := context.Background()
	must(t, exec(t, f.pool, `UPDATE apps SET runtime_spec = '{"image":"steam:1","env":{"QUASAR_STEAM_DIALOGS":"anything"}}'
		WHERE id = $1::uuid`, f.steam))

	launch := func() map[string]string {
		res, err := f.coord.LaunchByProfile(ctx, f.userID, LaunchParams{AppID: f.steam, DeviceID: f.deviceID})
		if err != nil {
			t.Fatalf("launch: %v", err)
		}
		env := envOf(t, f.disp.assignFor(t, res.Session.ID).App)
		f.ended(t, res.Session.ID)
		return env
	}
	if v, ok := launch()["QUASAR_STEAM_DIALOGS"]; ok {
		t.Errorf("QUASAR_STEAM_DIALOGS = %q with steam_dialogs show, want the key removed", v)
	}
	if _, err := f.store.SetSteamDialogs(ctx, f.userID, "dismiss_safe"); err != nil {
		t.Fatalf("set: %v", err)
	}
	if v := launch()["QUASAR_STEAM_DIALOGS"]; v != "dismiss_safe" {
		t.Errorf("QUASAR_STEAM_DIALOGS = %q, want dismiss_safe", v)
	}
	// A non-Steam app's spec is never touched.
	must(t, exec(t, f.pool, `UPDATE apps SET runtime_spec = '{"env":{"QUASAR_STEAM_DIALOGS":"x"}}' WHERE id = $1::uuid`, f.appID))
	res, err := f.coord.LaunchByProfile(ctx, f.userID, LaunchParams{AppID: f.appID, DeviceID: f.deviceID})
	if err != nil {
		t.Fatalf("launch ordinary app: %v", err)
	}
	if v := envOf(t, f.disp.assignFor(t, res.Session.ID).App)["QUASAR_STEAM_DIALOGS"]; v != "x" {
		t.Errorf("ordinary app env = %q, want its own spec untouched", v)
	}
}

// --- the in-place swap -------------------------------------------------------------

func TestTileToTileSwapAsksForInPlace(t *testing.T) {
	cases := []struct {
		name  string
		parks bool
		want  bool
	}{{"capable agent", true, true}, {"older agent", false, false}}
	for _, c := range cases {
		t.Run(c.name, func(t *testing.T) {
			f := newWarmFixture(t, 8)
			ctx := context.Background()
			f.disp.setParks(c.parks)
			hades := seedTile(t, f.pool, f.steam, "Hades", "1145360")
			celeste := seedTile(t, f.pool, f.steam, "Celeste", "504230")
			res, err := f.coord.LaunchByProfile(ctx, f.userID, LaunchParams{AppID: hades, DeviceID: f.deviceID})
			if err != nil {
				t.Fatalf("launch: %v", err)
			}
			f.disp.waitFor(t, "start")
			f.running(t, res.Session.ID)

			if _, err := f.coord.Swap(ctx, res.Session.ID, celeste); err != nil {
				t.Fatalf("swap: %v", err)
			}
			f.disp.waitFor(t, "swap")
			f.disp.mu.Lock()
			got := f.disp.swaps[len(f.disp.swaps)-1].InPlace
			f.disp.mu.Unlock()
			if got != c.want {
				t.Errorf("in_place = %v, want %v", got, c.want)
			}
		})
	}
}
