package session

import (
	"bufio"
	"context"
	"encoding/json"
	"io"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/gorilla/websocket"
	"github.com/jackc/pgx/v5/pgxpool"

	"github.com/accreleus/quasar/control-plane/internal/agentws"
	"github.com/accreleus/quasar/control-plane/internal/auth"
	"github.com/accreleus/quasar/control-plane/internal/hostenroll"
	"github.com/accreleus/quasar/control-plane/internal/httpx"
	"github.com/accreleus/quasar/control-plane/internal/storage"
)

// #1214 round 2 (must 6): amendment 108 end_reason on held-stop writes and
// claimed parks. Asserts the stored DB column AND the served GET + SSE envelopes.
func TestEndReasonHeldStopAndClaimedPark(t *testing.T) {
	t.Parallel()
	pool := testDB(t)
	ctx := context.Background()
	authSvc, err := auth.NewService(pool, auth.DefaultParams(), time.Hour)
	if err != nil {
		t.Fatalf("auth service: %v", err)
	}
	store := NewStore(pool)
	disp := newWarmDispatcher(true)
	coord := newTestCoordinator(t, store, disp, testLogger(), WithHomeProvider(storage.NewLocal(pool, testHomeRoot)))
	coord.events.t = eventTimings{
		heartbeat: 300 * time.Millisecond, safety: 5 * time.Second, detect: 20 * time.Millisecond,
		writeDeadline: time.Second, holdMax: 2 * time.Second, perUser: 4,
	}

	mux := http.NewServeMux()
	authHandler := auth.NewHandler(authSvc)
	authHandler.Register(mux)
	handler := NewHandler(coord, store)
	handler.Register(mux, authHandler.RequireAuth, authHandler.RequireAdmin)
	srv := httptest.NewServer(httpx.Compress(mux))
	t.Cleanup(func() {
		coord.CloseEventStreams()
		srv.Close()
	})

	_ = seed(t, pool, 4)
	clearHoldsAtEnd(t, pool)
	u, err := authSvc.Register(ctx, "endreason@test.local", "endreason", "quasar-fixture-pw-07")
	if err != nil {
		t.Fatalf("register user: %v", err)
	}
	tok := loginTok(t, authSvc, "endreason@test.local", "quasar-fixture-pw-07")
	s := currentSeed(t, pool)
	coord.setHostUp(ctx, s.hostID, true)
	steam := seedSteamApp(t, pool, `{"image":"steam:1","env":{"STEAM_STARTUP_FLAGS":"-bigpicture"}}`)
	provisionHome(t, pool, u.ID, steam, s.hostID)
	devID := seedDevice(t, pool, u.ID, "warm-dev")
	setWarm(t, pool, true, "library_open", 10)

	readDBEndReason := func(id string) *string {
		t.Helper()
		var er *string
		if err := pool.QueryRow(ctx, `SELECT end_reason FROM sessions WHERE id = $1::uuid`, id).Scan(&er); err != nil {
			t.Fatalf("read end_reason for %s: %v", id, err)
		}
		return er
	}
	readGETEndReason := func(id string) *string {
		t.Helper()
		req, _ := http.NewRequest(http.MethodGet, srv.URL+"/v1/sessions/"+id, nil)
		req.Header.Set("Authorization", "Bearer "+tok)
		resp, err := srv.Client().Do(req)
		if err != nil {
			t.Fatalf("GET session %s: %v", id, err)
		}
		defer resp.Body.Close()
		if resp.StatusCode != http.StatusOK {
			t.Fatalf("GET session %s status = %d", id, resp.StatusCode)
		}
		var body struct {
			Session struct {
				EndReason *string `json:"end_reason"`
			} `json:"session"`
		}
		if err := json.NewDecoder(resp.Body).Decode(&body); err != nil {
			t.Fatalf("decode GET session %s: %v", id, err)
		}
		return body.Session.EndReason
	}
	readSSEEndReason := func(id string) *string {
		t.Helper()
		req, _ := http.NewRequest(http.MethodGet, srv.URL+"/v1/sessions/"+id+"/events", nil)
		req.Header.Set("Authorization", "Bearer "+tok)
		resp, err := srv.Client().Do(req)
		if err != nil {
			t.Fatalf("GET events %s: %v", id, err)
		}
		defer resp.Body.Close()
		if resp.StatusCode != http.StatusOK {
			t.Fatalf("GET events %s status = %d", id, resp.StatusCode)
		}
		sc := bufio.NewScanner(resp.Body)
		sc.Buffer(make([]byte, 64<<10), 1<<20)
		var evName, evData string
		for sc.Scan() {
			line := sc.Text()
			switch {
			case line == "":
				if evName == "session" && evData != "" {
					var env struct {
						Session struct {
							EndReason *string `json:"end_reason"`
						} `json:"session"`
					}
					if err := json.Unmarshal([]byte(evData), &env); err != nil {
						t.Fatalf("decode SSE session %s: %v", id, err)
					}
					return env.Session.EndReason
				}
				evName, evData = "", ""
			case strings.HasPrefix(line, "event: "):
				evName = strings.TrimPrefix(line, "event: ")
			case strings.HasPrefix(line, "data: "):
				evData = strings.TrimPrefix(line, "data: ")
			}
		}
		t.Fatalf("SSE stream for %s closed without a session event", id)
		return nil
	}

	// 1. Held-stop write preserves the agent's first typed end_reason (`game_exited`).
	play, err := coord.LaunchByProfile(ctx, u.ID, LaunchParams{AppID: steam, DeviceID: devID})
	if err != nil {
		t.Fatalf("launch play: %v", err)
	}
	disp.assignFor(t, play.Session.ID)
	coord.AgentState(ctx, s.hostID, agentws.SessionStateMsg{SessionID: play.Session.ID, State: "running"})

	coord.AgentState(ctx, s.hostID, agentws.SessionStateMsg{
		SessionID:   play.Session.ID,
		State:       "stopped",
		Detail:      "game exited",
		RuntimeHeld: true,
		EndReason:   strptr(EndReasonGameExited),
	})

	if got := deref(readDBEndReason(play.Session.ID)); got != EndReasonGameExited {
		t.Fatalf("held-stop DB end_reason = %q, want %q", got, EndReasonGameExited)
	}
	if got := deref(readGETEndReason(play.Session.ID)); got != EndReasonGameExited {
		t.Fatalf("held-stop GET end_reason = %q, want %q", got, EndReasonGameExited)
	}
	if got := deref(readSSEEndReason(play.Session.ID)); got != EndReasonGameExited {
		t.Fatalf("held-stop SSE end_reason = %q, want %q", got, EndReasonGameExited)
	}

	// 2. Claiming the resulting parked session persists `other` on the claimed parked row
	//    and serves `other` on its derived GET/SSE envelope.
	var parkID string
	waitFor(t, func() bool {
		err := pool.QueryRow(ctx,
			`SELECT id::text FROM sessions WHERE user_id = $1::uuid AND kind = 'parked' AND state NOT IN ('stopped','failed') LIMIT 1`,
			u.ID).Scan(&parkID)
		return err == nil && parkID != ""
	})
	disp.assignFor(t, parkID)
	coord.AgentState(ctx, s.hostID, agentws.SessionStateMsg{SessionID: parkID, State: "running"})

	claimedPlay, err := coord.LaunchByProfile(ctx, u.ID, LaunchParams{AppID: steam, DeviceID: devID})
	if err != nil {
		t.Fatalf("claim park: %v", err)
	}
	disp.assignFor(t, claimedPlay.Session.ID)

	if got := deref(readDBEndReason(parkID)); got != EndReasonOther {
		t.Fatalf("claimed park DB end_reason = %q, want %q", got, EndReasonOther)
	}
	// Check the single derive path (GET & SSE both serve from lockedSessionResp).
	_, parkResp, err := handler.lockedSessionResp(ctx, parkID)
	if err != nil {
		t.Fatalf("lockedSessionResp(park): %v", err)
	}
	if got := deref(parkResp.EndReason); got != EndReasonOther {
		t.Fatalf("claimed park derived GET/SSE end_reason = %q, want %q", got, EndReasonOther)
	}

	// 3. First writer wins: a user_stopped stopping row that then receives a held stop
	//    carrying game_exited keeps user_stopped in DB, GET, and SSE.
	coord.AgentState(ctx, s.hostID, agentws.SessionStateMsg{SessionID: claimedPlay.Session.ID, State: "running"})
	if _, err := coord.Stop(ctx, claimedPlay.Session.ID, stopReasonUserRequested); err != nil {
		t.Fatalf("user stop: %v", err)
	}
	coord.AgentState(ctx, s.hostID, agentws.SessionStateMsg{
		SessionID:   claimedPlay.Session.ID,
		State:       "stopped",
		Detail:      "game exited",
		RuntimeHeld: true,
		EndReason:   strptr(EndReasonGameExited),
	})
	if got := deref(readDBEndReason(claimedPlay.Session.ID)); got != EndReasonUserStopped {
		t.Fatalf("raced held-stop DB end_reason = %q, want %q", got, EndReasonUserStopped)
	}
	if got := deref(readGETEndReason(claimedPlay.Session.ID)); got != EndReasonUserStopped {
		t.Fatalf("raced held-stop GET end_reason = %q, want %q", got, EndReasonUserStopped)
	}
	if got := deref(readSSEEndReason(claimedPlay.Session.ID)); got != EndReasonUserStopped {
		t.Fatalf("raced held-stop SSE end_reason = %q, want %q", got, EndReasonUserStopped)
	}

	// 4. #1214 round 3 (must 6): a held stop with no end_reason stores `other`, the value
	//    GET and SSE serve, never SQL NULL. Its own user: the first one's runtime is still stopping.
	u2, err := authSvc.Register(ctx, "endreason2@test.local", "endreason2", "quasar-fixture-pw-07")
	if err != nil {
		t.Fatalf("register second user: %v", err)
	}
	tok = loginTok(t, authSvc, "endreason2@test.local", "quasar-fixture-pw-07")
	provisionHome(t, pool, u2.ID, steam, s.hostID)
	dev2 := seedDevice(t, pool, u2.ID, "warm-dev-2")
	bare, err := coord.LaunchByProfile(ctx, u2.ID, LaunchParams{AppID: steam, DeviceID: dev2})
	if err != nil {
		t.Fatalf("launch bare play: %v", err)
	}
	disp.assignFor(t, bare.Session.ID)
	coord.AgentState(ctx, s.hostID, agentws.SessionStateMsg{SessionID: bare.Session.ID, State: "running"})
	coord.AgentState(ctx, s.hostID, agentws.SessionStateMsg{
		SessionID:   bare.Session.ID,
		State:       "stopped",
		Detail:      "game exited",
		RuntimeHeld: true,
	})
	if got := readDBEndReason(bare.Session.ID); got == nil || *got != EndReasonOther {
		t.Fatalf("omitted-reason held-stop DB end_reason = %v, want %q", got, EndReasonOther)
	}
	if got := deref(readGETEndReason(bare.Session.ID)); got != EndReasonOther {
		t.Fatalf("omitted-reason held-stop GET end_reason = %q, want %q", got, EndReasonOther)
	}
	if got := deref(readSSEEndReason(bare.Session.ID)); got != EndReasonOther {
		t.Fatalf("omitted-reason held-stop SSE end_reason = %q, want %q", got, EndReasonOther)
	}
}

// realRegistryRaceDispatcher wraps a real *agentws.Registry and runs a hook
// once after CurrentHomeCommandEpoch returns the first epoch, deterministically
// exercising the check-to-enqueue replacement window against a live Registry.
type realRegistryRaceDispatcher struct {
	*agentws.Registry
	onFirstEpoch func()
	once         sync.Once
}

func (d *realRegistryRaceDispatcher) CurrentHomeCommandEpoch(hostID string) (agentws.HomeCommandEpoch, bool) {
	ep, ok := d.Registry.CurrentHomeCommandEpoch(hostID)
	if ok && d.onFirstEpoch != nil {
		d.once.Do(d.onFirstEpoch)
	}
	return ep, ok
}

// #1214 round 2: real-registry replacement test for the check-to-enqueue race
// in sendSessionStart, asserting no session_start leaks onto either socket and
// full failStart cleanup (failed row + adopter-stop record + session_stop on
// the replacement connection).
func TestCrossTransportStartRaceWithRealRegistryReplacement(t *testing.T) {
	t.Parallel()
	pool := testDB(t)
	ctx := context.Background()
	log := slog.New(slog.NewTextHandler(io.Discard, nil))
	reg := agentws.NewRegistry(log)
	wsHandler := agentws.NewHandler(pool, log, reg, nil, nil, nil, nil)
	t.Cleanup(wsHandler.Close)
	wsSrv := httptest.NewServer(wsHandler)
	t.Cleanup(wsSrv.Close)
	wsURL := "ws" + strings.TrimPrefix(wsSrv.URL, "http")

	// Mint a real enrollment token so agent 1 enrolls onto a real host row.
	var adminID string
	must(t, pool.QueryRow(ctx, `INSERT INTO users (email, username, password_hash, role)
		VALUES ('race-admin@test.local', 'race-admin', 'x', 'admin') RETURNING id::text`).Scan(&adminID))
	_, enrollTok, err := hostenroll.NewStore(pool).Mint(ctx, hostenroll.MintParams{CreatedBy: adminID})
	if err != nil {
		t.Fatalf("mint enrollment token: %v", err)
	}

	connectAgent := func(authPayload map[string]string, restreamTransport bool) (*websocket.Conn, string, string) {
		t.Helper()
		conn, _, err := websocket.DefaultDialer.Dial(wsURL, nil)
		if err != nil {
			t.Fatalf("dial agent ws: %v", err)
		}
		t.Cleanup(func() { _ = conn.Close() })
		if err := conn.WriteJSON(map[string]any{
			"type":                        "register",
			"node_name":                   "race-host",
			"agent_version":               "test",
			"auth":                        authPayload,
			"parked_sessions_v1":          true,
			"adopt_restream_v1":           true,
			"adopt_restream_transport_v1": restreamTransport,
		}); err != nil {
			t.Fatalf("write register: %v", err)
		}
		_ = conn.SetReadDeadline(time.Now().Add(5 * time.Second))
		var reply map[string]any
		if err := conn.ReadJSON(&reply); err != nil {
			t.Fatalf("read registered: %v", err)
		}
		if reply["type"] != "registered" {
			t.Fatalf("register reply = %+v, want registered", reply)
		}
		hostID, _ := reply["host_id"].(string)
		secret, _ := reply["node_secret"].(string)
		if err := conn.WriteJSON(map[string]any{
			"type": "capacity",
			"host": map[string]any{"cpu_cores": 8, "mem_mb": 32000},
			"gpus": []any{},
		}); err != nil {
			t.Fatalf("write capacity: %v", err)
		}
		waitFor(t, func() bool {
			return reg.IsConnected(hostID) && reg.SupportsAdoptRestreamTransport(hostID) == restreamTransport
		})
		waitForSavedCapacity(t, pool, hostID)
		return conn, hostID, secret
	}

	// Agent 1 registers with adopt_restream_transport_v1 = true.
	conn1, hostID, nodeSecret := connectAgent(map[string]string{"enrollment_token": enrollTok}, true)
	if !reg.SupportsAdoptRestreamTransport(hostID) {
		t.Fatal("agent 1 did not register adopt_restream_transport_v1")
	}

	// Seed user, GPU, app, parked session, and adopting WebTransport play session on hostID.
	var userID, gpuID, appID string
	must(t, pool.QueryRow(ctx, `INSERT INTO users (email, username, password_hash, role)
		VALUES ('race@test.local', 'race', 'x', 'user') RETURNING id::text`).Scan(&userID))
	must(t, pool.QueryRow(ctx, `INSERT INTO gpus (host_id, index, vram_mb_total, encode_slots_total)
		VALUES ($1::uuid, 0, 8192, 4) RETURNING id::text`, hostID).Scan(&gpuID))
	must(t, pool.QueryRow(ctx, `INSERT INTO apps (name, default_encode_slots) VALUES ('Steam', 1) RETURNING id::text`).Scan(&appID))
	var parkID, playID string
	must(t, pool.QueryRow(ctx, `INSERT INTO sessions
		(user_id, app_id, host_id, gpu_id, state, width, height, fps, bitrate_kbps, h264_profile, codec,
		 playout0_ms, reserved_encode_slots, kind, transport)
		VALUES ($1::uuid, $2::uuid, $3::uuid, $4::uuid, 'stopped', 1920, 1080, 60, 10000, 'constrained-baseline', 'h264',
		 20, 1, 'parked', 'webrtc') RETURNING id::text`, userID, appID, hostID, gpuID).Scan(&parkID))
	must(t, pool.QueryRow(ctx, `INSERT INTO sessions
		(user_id, app_id, host_id, gpu_id, state, width, height, fps, bitrate_kbps, h264_profile, codec,
		 playout0_ms, reserved_encode_slots, kind, transport, adopt_session_id)
		VALUES ($1::uuid, $2::uuid, $3::uuid, $4::uuid, 'assigned', 1920, 1080, 60, 10000, 'constrained-baseline', 'h264',
		 20, 1, 'play', 'webtransport', $5::uuid) RETURNING id::text`, userID, appID, hostID, gpuID, parkID).Scan(&playID))

	// Collector goroutines for commands received by agent 1 and agent 2.
	collect := func(conn *websocket.Conn) <-chan map[string]any {
		ch := make(chan map[string]any, 16)
		go func() {
			defer close(ch)
			for {
				_ = conn.SetReadDeadline(time.Now().Add(2 * time.Second))
				var msg map[string]any
				if err := conn.ReadJSON(&msg); err != nil {
					return
				}
				ch <- msg
			}
		}()
		return ch
	}
	msgs1 := collect(conn1)

	var conn2 *websocket.Conn
	var msgs2 <-chan map[string]any
	raceDisp := &realRegistryRaceDispatcher{
		Registry: reg,
		onFirstEpoch: func() {
			// Between epoch 1 lookup and SendWithAck enqueue, agent 2 reconnects
			// WITHOUT adopt_restream_transport_v1 and displaces agent 1 in the real Registry.
			conn2, _, _ = connectAgent(map[string]string{"host_id": hostID, "node_secret": nodeSecret}, false)
			msgs2 = collect(conn2)
		},
	}

	store := NewStore(pool)
	coord := newTestCoordinator(t, store, raceDisp, testLogger())
	sess, err := store.Get(ctx, playID)
	if err != nil {
		t.Fatalf("get play session: %v", err)
	}
	sess.AdoptSessionID = parkID
	sess.AdoptTransport = transportWebRTC

	if ok := coord.sendSessionStart(sess, hostID, true); ok {
		t.Fatal("sendSessionStart succeeded across replacement to incapable connection")
	}

	// Row must be failed with the exact cross-transport refusal.
	got, err := store.Get(ctx, playID)
	if err != nil {
		t.Fatalf("get play session after fail: %v", err)
	}
	if got.State != StateFailed {
		t.Fatalf("play state = %s, want failed", got.State)
	}
	if !strings.Contains(deref(got.ErrorMessage), "cannot adopt across transports") {
		t.Fatalf("error_message = %q, want cross-transport refusal", deref(got.ErrorMessage))
	}

	// Cleanup assertion 1: adopter stop recorded for the adopted runtime.
	if !coord.adopterStopMarked(parkID)(playID) {
		t.Fatal("noteAdopterStop did not record cleanup for the adopted runtime")
	}

	// Cleanup assertion 2: agent 2 receives session_stop for playID and NEVER receives session_start.
	var sawStopOn2 bool
	deadline := time.After(2 * time.Second)
	for !sawStopOn2 {
		select {
		case msg, ok := <-msgs2:
			if !ok {
				t.Fatal("agent 2 socket closed before session_stop arrived")
			}
			if msg["type"] == "session_start" {
				t.Fatalf("agent 2 unexpectedly received session_start: %+v", msg)
			}
			if msg["type"] == "session_stop" && msg["session_id"] == playID && msg["reason"] == "error" {
				sawStopOn2 = true
			}
		case <-deadline:
			t.Fatal("timed out waiting for session_stop cleanup on replacement agent 2")
		}
	}

	// Agent 1 (displaced before enqueue) must NEVER have received session_start.
	_ = conn1.Close()
	for msg := range msgs1 {
		if msg["type"] == "session_start" {
			t.Fatalf("displaced agent 1 unexpectedly received session_start: %+v", msg)
		}
	}
}

// hookedWarmDispatcher wraps warmDispatcher to observe ack-less sends (e.g. to
// verify that transitionFromHost has already committed before session_stop is sent).
type hookedWarmDispatcher struct {
	*warmDispatcher
	onSend func(v any)
}

func (d *hookedWarmDispatcher) Send(hostID string, v any) error {
	if d.onSend != nil {
		d.onSend(v)
	}
	return d.warmDispatcher.Send(hostID, v)
}

// #1214 round 5 (M1, M2, S1): if k1's declined-runtime proof fails to apply in
// the DB and p1 then reports `starting`:
//   - no `proof_unapplied` marker is written to sessions.stop_reason (M1);
//   - the hold moves to p1, and strictly after commit the CP sends session_stop{k1}
//     once on the current epoch (M2);
//   - the 30 s tick (ReconcilePendingHomes) does NOT repeat session_stop{k1} (S1);
//   - the register fallback (ReconcilePendingHomesAtRegister) DOES stop k1 once;
//   - k1's retried proof clears adopt_session_id and reparking p1 uses p1's size.
func TestUnappliedDeclineProofRecoversViaReconcileAndReparksAtPlaySize(t *testing.T) {
	t.Parallel()
	f := newWarmFixture(t, 4)
	ctx := context.Background()
	f.disp.setRestream(true)
	tile := seedTile(t, f.pool, f.steam, "Celeste", "504230")
	k1 := f.park(t)
	built := readStream(t, f.pool, k1)
	half := func(v int32) *int32 { h := v / 2; return &h }
	res, err := f.coord.LaunchByProfile(ctx, f.userID, LaunchParams{
		AppID: tile, DeviceID: f.deviceID, Mic: true, IsAdmin: true,
		Override: StreamOverride{Width: half(built.Width), Height: half(built.Height)},
	})
	if err != nil {
		t.Fatalf("claim: %v", err)
	}
	p1 := res.Session.ID
	f.disp.waitFor(t, "start")

	// Fail k1's qualified terminal proof apply with a cancelled context.
	canceledCtx, cancel := context.WithCancel(ctx)
	cancel()
	f.coord.AgentState(canceledCtx, f.hostID, agentws.SessionStateMsg{
		SessionID: k1, State: "stopped", HomeCleanupQualified: true,
	})

	// Verify session_stop{k1} is sent ONLY AFTER transitionFromHost commits.
	var sawCommittedAtStop bool
	f.coord.dispatcher = &hookedWarmDispatcher{
		warmDispatcher: f.disp,
		onSend: func(v any) {
			if cmd, ok := v.(agentws.SessionStopCmd); ok && cmd.SessionID == k1 {
				if readRow(t, f.pool, p1).State == string(StateStarting) && f.holder(t) == p1 {
					sawCommittedAtStop = true
				}
			}
		},
	}

	// p1 builds fresh and reports `starting`: hold moves to p1 and session_stop{k1}
	// is dispatched immediately after commit, while adopt_session_id still names k1.
	f.coord.AgentState(ctx, f.hostID, agentws.SessionStateMsg{SessionID: p1, State: "starting"})
	if got := readRow(t, f.pool, p1); got.State != string(StateStarting) {
		t.Fatalf("p1 state = %q, want starting", got.State)
	}
	if got := f.holder(t); got != p1 {
		t.Fatalf("hold = %q, want moved to p1 %s", got, p1)
	}
	if got := f.disp.stopsFor(k1); got != 1 {
		t.Fatalf("immediate session_stop count for k1 = %d, want 1", got)
	}
	if !sawCommittedAtStop {
		t.Fatal("session_stop{k1} was not dispatched after transitionFromHost committed")
	}
	// M1: no stop_reason marker is ever written on k1.
	var k1StopReason *string
	must(t, f.pool.QueryRow(ctx, `SELECT stop_reason FROM sessions WHERE id = $1::uuid`, k1).Scan(&k1StopReason))
	if k1StopReason != nil {
		t.Fatalf("k1 stop_reason = %q, want nil (no proof_unapplied marker)", *k1StopReason)
	}
	var adopts *string
	must(t, f.pool.QueryRow(ctx, `SELECT adopt_session_id::text FROM sessions WHERE id = $1::uuid`, p1).Scan(&adopts))
	if adopts == nil || *adopts != k1 {
		t.Fatalf("p1 adopt_session_id = %v, want %s before retried proof", adopts, k1)
	}

	// S1: the 30 s tick (ReconcilePendingHomes) does NOT send session_stop{k1}.
	f.coord.ReconcilePendingHomes(ctx, f.hostID, warmEpoch{f.disp})
	if got := f.disp.stopsFor(k1); got != 1 {
		t.Fatalf("30 s tick sent session_stop for k1: count = %d, want 1", got)
	}

	// Durable fallback: ReconcilePendingHomesAtRegister DOES find and stop k1.
	f.coord.ReconcilePendingHomesAtRegister(ctx, f.hostID, warmEpoch{f.disp})
	if got := f.disp.stopsFor(k1); got != 2 {
		t.Fatalf("ReconcilePendingHomesAtRegister did not stop k1: count = %d, want 2", got)
	}

	// k1's retried proof clears the adopt_session_id link.
	f.coord.AgentState(ctx, f.hostID, agentws.SessionStateMsg{
		SessionID: k1, State: "stopped", HomeCleanupQualified: true,
	})
	adopts = nil
	must(t, f.pool.QueryRow(ctx, `SELECT adopt_session_id::text FROM sessions WHERE id = $1::uuid`, p1).Scan(&adopts))
	if adopts != nil {
		t.Fatalf("k1 proof did not clear p1 adopt_session_id: still %s", *adopts)
	}

	// p1 reaches running and exits held: repark must use p1's smaller size, not k1's.
	f.running(t, p1)
	f.coord.AgentState(ctx, f.hostID, heldStop(p1))
	k2 := f.parkedID(t)
	if k2 == "" {
		t.Fatal("no repark on exit")
	}
	small := readStream(t, f.pool, p1)
	if got := readStream(t, f.pool, k2); got.Width != small.Width || got.Height != small.Height || got.FPS != small.FPS {
		t.Fatalf("repark stream %+v, want p1's %dx%d@%d (not k1's %dx%d@%d)",
			got, small.Width, small.Height, small.FPS, built.Width, built.Height, built.FPS)
	}
}

// #1214 round 5 (M1): in the live process (no restart), the in-memory
// unappliedProofs set guards endHeldPlay from reparking at k1's size even if
// p1 exits held before k1's retried proof arrives, with no DB stop_reason marker.
func TestLiveProcessUnappliedProofGuardsReparkWithoutStopReasonMarker(t *testing.T) {
	t.Parallel()
	f := newWarmFixture(t, 4)
	ctx := context.Background()
	f.disp.setRestream(true)
	tile := seedTile(t, f.pool, f.steam, "Dead Cells", "588650")
	k1 := f.park(t)
	built := readStream(t, f.pool, k1)
	half := func(v int32) *int32 { h := v / 2; return &h }
	res, err := f.coord.LaunchByProfile(ctx, f.userID, LaunchParams{
		AppID: tile, DeviceID: f.deviceID, Mic: true, IsAdmin: true,
		Override: StreamOverride{Width: half(built.Width), Height: half(built.Height)},
	})
	if err != nil {
		t.Fatalf("claim: %v", err)
	}
	p1 := res.Session.ID
	f.disp.waitFor(t, "start")

	canceledCtx, cancel := context.WithCancel(ctx)
	cancel()
	f.coord.AgentState(canceledCtx, f.hostID, agentws.SessionStateMsg{
		SessionID: k1, State: "stopped", HomeCleanupQualified: true,
	})
	f.coord.AgentState(ctx, f.hostID, agentws.SessionStateMsg{SessionID: p1, State: "starting"})
	f.running(t, p1)

	var k1StopReason *string
	must(t, f.pool.QueryRow(ctx, `SELECT stop_reason FROM sessions WHERE id = $1::uuid`, k1).Scan(&k1StopReason))
	if k1StopReason != nil {
		t.Fatalf("k1 stop_reason = %q, want nil", *k1StopReason)
	}

	// p1 exits held before k1's retried proof returns.
	f.coord.AgentState(ctx, f.hostID, heldStop(p1))
	k2 := f.parkedID(t)
	if k2 == "" {
		t.Fatal("no repark on exit")
	}
	small := readStream(t, f.pool, p1)
	if got := readStream(t, f.pool, k2); got.Width != small.Width || got.Height != small.Height || got.FPS != small.FPS {
		t.Fatalf("live-process repark stream %+v, want p1's %dx%d@%d (not k1's %dx%d@%d)",
			got, small.Width, small.Height, small.FPS, built.Width, built.Height, built.FPS)
	}
}

// #1214 round 5 (M2 / condition b): restart the control plane INSIDE the first
// window — after k1's proof apply fails and BEFORE p1's first report. All
// in-memory state is lost and k1 has no stop_reason marker. When p1 then
// reports `starting`, transitionFromHost moves the hold k1 -> p1 and
// immediately sends session_stop{k1}; the agent (which declined/retired k1)
// answers with k1's proof, clearing adopt_session_id, so p1 reparks at p1's
// size instead of k1's. Reverting the immediate stop leaves adopt_session_id
// pointing at k1 and makes p1 repark at k1's size (failing this test).
func TestUnappliedDeclineProofReparkGuardSurvivesControlPlaneRestart(t *testing.T) {
	t.Parallel()
	f := newWarmFixture(t, 4)
	ctx := context.Background()
	f.disp.setRestream(true)
	tile := seedTile(t, f.pool, f.steam, "Hollow Knight", "367520")
	k1 := f.park(t)
	built := readStream(t, f.pool, k1)
	half := func(v int32) *int32 { h := v / 2; return &h }
	res, err := f.coord.LaunchByProfile(ctx, f.userID, LaunchParams{
		AppID: tile, DeviceID: f.deviceID, Mic: true, IsAdmin: true,
		Override: StreamOverride{Width: half(built.Width), Height: half(built.Height)},
	})
	if err != nil {
		t.Fatalf("claim: %v", err)
	}
	p1 := res.Session.ID
	f.disp.waitFor(t, "start")

	// Fail k1's proof apply on the original coordinator while p1 is still `assigned`.
	canceledCtx, cancel := context.WithCancel(ctx)
	cancel()
	f.coord.AgentState(canceledCtx, f.hostID, agentws.SessionStateMsg{
		SessionID: k1, State: "stopped", HomeCleanupQualified: true,
	})

	// Simulate a control-plane restart INSIDE the first window (BEFORE p1's first report):
	// brand-new Coordinator and Store against the same DB. All in-memory state is gone.
	disp2 := newWarmDispatcher(true)
	disp2.setRestream(true)
	restarted := newTestCoordinator(t, NewStore(f.pool), disp2, testLogger(),
		WithHomeProvider(storage.NewLocal(f.pool, testHomeRoot)))

	// No DB stop_reason marker exists on k1.
	var k1StopReason *string
	must(t, f.pool.QueryRow(ctx, `SELECT stop_reason FROM sessions WHERE id = $1::uuid`, k1).Scan(&k1StopReason))
	if k1StopReason != nil {
		t.Fatalf("k1 stop_reason = %q, want nil", *k1StopReason)
	}

	// Agent reconnects while p1 is still `assigned`: register scan must skip k1
	// because stopping it while p1 is assigned would cold-start a healthy claim.
	restarted.ReconcilePendingHomesAtRegister(ctx, f.hostID, warmEpoch{disp2})
	if got := disp2.stopsFor(k1); got != 0 {
		t.Fatalf("register scan stopped k1 while p1 was still assigned: %d", got)
	}

	// p1's first report arrives on the restarted coordinator: transitionFromHost
	// moves the home hold k1 -> p1 and immediately sends session_stop{k1}.
	restarted.AgentState(ctx, f.hostID, agentws.SessionStateMsg{SessionID: p1, State: "starting"})
	if disp2.stopsFor(k1) > 0 {
		// The agent declined and retired k1, so it answers session_stop{k1} with k1's proof.
		restarted.AgentState(ctx, f.hostID, agentws.SessionStateMsg{
			SessionID: k1, State: "stopped", HomeCleanupQualified: true,
		})
	}

	// p1 reaches running and exits held: must repark at p1's size, NOT k1's.
	restarted.AgentState(ctx, f.hostID, agentws.SessionStateMsg{SessionID: p1, State: "running"})
	restarted.AgentState(ctx, f.hostID, heldStop(p1))
	k2 := f.parkedID(t)
	if k2 == "" {
		t.Fatal("restarted coordinator did not repark p1")
	}
	small := readStream(t, f.pool, p1)
	if got := readStream(t, f.pool, k2); got.Width != small.Width || got.Height != small.Height || got.FPS != small.FPS {
		t.Fatalf("post-restart repark stream %+v, want p1's %dx%d@%d (not k1's %dx%d@%d)",
			got, small.Width, small.Height, small.FPS, built.Width, built.Height, built.FPS)
	}
}

// #1214 round 5 (condition d / S1 & S2): on a healthy adopter:
//   - transitionFromHost sends session_stop{k1} ONLY when the hold UPDATE actually
//     moves rows (RowsAffected > 0), never on later non-terminal reports (S2);
//   - the 30 s tick (ReconcilePendingHomes) never sends session_stop{k1} for a
//     healthy adopter, while still stopping Branch 1 (unadopted terminal holds) (S1);
//   - register (ReconcilePendingHomesAtRegister) sends session_stop{k1} at most once.
func TestHealthyAdopterNoPeriodicStopAndMovedHoldSentOnce(t *testing.T) {
	t.Parallel()
	f := newWarmFixture(t, 4)
	ctx := context.Background()
	f.disp.setRestream(true)
	tile := seedTile(t, f.pool, f.steam, "Slay the Spire", "646570")
	k1 := f.park(t)
	res, err := f.coord.LaunchByProfile(ctx, f.userID, LaunchParams{
		AppID: tile, DeviceID: f.deviceID, Mic: true, IsAdmin: true,
	})
	if err != nil {
		t.Fatalf("claim: %v", err)
	}
	p1 := res.Session.ID
	f.disp.waitFor(t, "start")

	// First non-terminal report moves the hold k1 -> p1 (RowsAffected = 1): sends 1 stop.
	f.coord.AgentState(ctx, f.hostID, agentws.SessionStateMsg{SessionID: p1, State: "starting"})
	if got := f.disp.stopsFor(k1); got != 1 {
		t.Fatalf("after first report (hold moved): stops for k1 = %d, want 1", got)
	}

	// Subsequent non-terminal reports move 0 hold rows (RowsAffected = 0): no extra stop (S2).
	f.coord.AgentState(ctx, f.hostID, agentws.SessionStateMsg{SessionID: p1, State: "running"})
	f.coord.AgentState(ctx, f.hostID, agentws.SessionStateMsg{SessionID: p1, State: "running", Detail: appDetailPresented})
	if got := f.disp.stopsFor(k1); got != 1 {
		t.Fatalf("after subsequent reports (0 hold rows moved): stops for k1 = %d, want 1", got)
	}

	// Periodic 30 s ticks must NOT send session_stop{k1} for the healthy adopter (S1).
	for i := 0; i < 3; i++ {
		f.coord.ReconcilePendingHomes(ctx, f.hostID, warmEpoch{f.disp})
	}
	if got := f.disp.stopsFor(k1); got != 1 {
		t.Fatalf("periodic 30 s ticks stopped healthy adopter's k1: count = %d, want 1", got)
	}

	// Branch 1 still runs on the 30 s tick: an unadopted terminal hold on a second
	// user's home IS stopped by ReconcilePendingHomes.
	var u2 string
	must(t, f.pool.QueryRow(ctx, `INSERT INTO users (email, username, password_hash, role)
		VALUES ('branch1@test.local', 'branch1', 'x', 'user') RETURNING id::text`).Scan(&u2))
	provisionHome(t, f.pool, u2, f.steam, f.hostID)
	var orphanTerm string
	must(t, f.pool.QueryRow(ctx, `INSERT INTO sessions
		(user_id, app_id, host_id, gpu_id, state, width, height, fps, bitrate_kbps, h264_profile, codec,
		 playout0_ms, reserved_encode_slots, kind, ended_at)
		VALUES ($1::uuid, $2::uuid, $3::uuid, $4::uuid, 'stopped', 1920, 1080, 60, 10000, 'constrained-baseline', 'h264',
		 20, 1, 'play', now()) RETURNING id::text`, u2, f.steam, f.hostID, f.gpuID).Scan(&orphanTerm))
	must(t, exec(t, f.pool, `INSERT INTO managed_home_claims
		(user_id, canonical_app_id, host_id, state, materialized_at, pending_home_session_id, pending_home_token, pending_home_started_at)
		VALUES ($2::uuid, $3::uuid, $4::uuid, 'materialized', now(), $1::uuid, gen_random_uuid(), now())
		ON CONFLICT (user_id, canonical_app_id) DO UPDATE SET
			host_id = EXCLUDED.host_id,
			pending_home_session_id = EXCLUDED.pending_home_session_id,
			pending_home_token = EXCLUDED.pending_home_token,
			pending_home_started_at = EXCLUDED.pending_home_started_at`, orphanTerm, u2, f.steam, f.hostID))
	f.coord.ReconcilePendingHomes(ctx, f.hostID, warmEpoch{f.disp})
	if got := f.disp.stopsFor(orphanTerm); got != 1 {
		t.Fatalf("Branch 1 on 30 s tick did not stop unadopted terminal hold %s: count = %d, want 1", orphanTerm, got)
	}
	if got := f.disp.stopsFor(k1); got != 1 {
		t.Fatalf("Branch 1 tick also stopped healthy adopter's k1: count = %d, want 1", got)
	}

	// Register scan sends session_stop{k1} at most once (deduplicated UNION).
	f.coord.ReconcilePendingHomesAtRegister(ctx, f.hostID, warmEpoch{f.disp})
	if got := f.disp.stopsFor(k1); got != 2 {
		t.Fatalf("register scan stops for k1 = %d, want 2 (1 from hold move + 1 from register)", got)
	}

	// #1794: an adopting row with no managed-home claim row moving (0 rows
	// affected by the hold-move UPDATE) still probes its terminal adopted runtime
	// once on its first non-terminal report, and never repeats on later reports.
	var kOther, pOther string
	must(t, f.pool.QueryRow(ctx, `INSERT INTO sessions
		(user_id, app_id, host_id, gpu_id, state, width, height, fps, bitrate_kbps, h264_profile, codec,
		 playout0_ms, reserved_encode_slots, kind, ended_at)
		VALUES ($1::uuid, $2::uuid, $3::uuid, $4::uuid, 'stopped', 1920, 1080, 60, 10000, 'constrained-baseline', 'h264',
		 20, 1, 'parked', now()) RETURNING id::text`, u2, f.steam, f.hostID, f.gpuID).Scan(&kOther))
	must(t, f.pool.QueryRow(ctx, `INSERT INTO sessions
		(user_id, app_id, host_id, gpu_id, state, width, height, fps, bitrate_kbps, h264_profile, codec,
		 playout0_ms, reserved_encode_slots, kind, adopt_session_id)
		VALUES ($1::uuid, $2::uuid, $3::uuid, $4::uuid, 'assigned', 1920, 1080, 60, 10000, 'constrained-baseline', 'h264',
		 20, 1, 'play', $5::uuid) RETURNING id::text`, u2, f.steam, f.hostID, f.gpuID, kOther).Scan(&pOther))
	f.coord.AgentState(ctx, f.hostID, agentws.SessionStateMsg{SessionID: pOther, State: "starting"})
	if got := f.disp.stopsFor(kOther); got != 1 {
		t.Fatalf("first report with 0-row hold move stops for %s = %d, want 1", kOther, got)
	}
	f.coord.AgentState(ctx, f.hostID, agentws.SessionStateMsg{SessionID: pOther, State: "running"})
	f.coord.AgentState(ctx, f.hostID, agentws.SessionStateMsg{SessionID: pOther, State: "running", Detail: appDetailPresented})
	if got := f.disp.stopsFor(kOther); got != 1 {
		t.Fatalf("subsequent reports repeated stop for %s: count = %d, want 1", kOther, got)
	}

	// Never stop an adopted row that is still non-terminal.
	var kLive, pLive string
	must(t, f.pool.QueryRow(ctx, `INSERT INTO sessions
		(user_id, app_id, host_id, gpu_id, state, width, height, fps, bitrate_kbps, h264_profile, codec,
		 playout0_ms, reserved_encode_slots, kind)
		VALUES ($1::uuid, $2::uuid, $3::uuid, $4::uuid, 'running', 1920, 1080, 60, 10000, 'constrained-baseline', 'h264',
		 20, 1, 'parked') RETURNING id::text`, u2, f.steam, f.hostID, f.gpuID).Scan(&kLive))
	must(t, f.pool.QueryRow(ctx, `INSERT INTO sessions
		(user_id, app_id, host_id, gpu_id, state, width, height, fps, bitrate_kbps, h264_profile, codec,
		 playout0_ms, reserved_encode_slots, kind, adopt_session_id)
		VALUES ($1::uuid, $2::uuid, $3::uuid, $4::uuid, 'assigned', 1920, 1080, 60, 10000, 'constrained-baseline', 'h264',
		 20, 1, 'play', $5::uuid) RETURNING id::text`, u2, f.steam, f.hostID, f.gpuID, kLive).Scan(&pLive))
	f.coord.AgentState(ctx, f.hostID, agentws.SessionStateMsg{SessionID: pLive, State: "starting"})
	if got := f.disp.stopsFor(kLive); got != 0 {
		t.Fatalf("non-terminal adopted row %s was stopped: count = %d, want 0", kLive, got)
	}
}

// #1794: a Steam app with managed_home = false has no managed_home_claims row.
// Exercise the exact five-step interleaving across a control-plane restart:
//  1. Play p1 claims parked k1 at a smaller size, and the agent declines.
//  2. Applying k1's proof fails (a DB error).
//  3. The control plane restarts while p1 is assigned.
//  4. p1 reaches starting -> immediate session_stop{k1} is sent once after commit;
//     the agent answers with k1's proof, clearing adopt_session_id.
//  5. p1 exits held -> endHeldPlay reparks at p1's size, not k1's.
func TestNoManagedHomeDeclinedAdoptionImmediateStopAcrossRestart(t *testing.T) {
	t.Parallel()
	f := newWarmFixture(t, 4)
	ctx := context.Background()
	f.disp.setRestream(true)

	// Seed a Steam parent app with managed_home = false (no user_homes / no managed_home_claims).
	var steamNoHome string
	must(t, f.pool.QueryRow(ctx, `INSERT INTO apps
		(name, default_vram_mb, default_encode_slots, default_width, default_height,
		 default_fps, default_bitrate_kbps, runtime_spec, managed_home,
		 kind, library_provider)
		VALUES ('Steam-NoHome', 4096, 1, 1920, 1080, 60, 12000,
		        '{"image":"steam:1","env":{"STEAM_STARTUP_FLAGS":"-bigpicture"}}', false,
		        'launcher', 'steam')
		RETURNING id::text`).Scan(&steamNoHome))
	entitleAll(t, f.pool, steamNoHome)

	// Launch p0 and exit held so endHeldPlay creates parked k1 at 1920x1080 with 0 claim rows.
	p0Res, err := f.coord.LaunchByProfile(ctx, f.userID, LaunchParams{
		AppID: steamNoHome, DeviceID: f.deviceID, Mic: true, IsAdmin: true,
	})
	if err != nil {
		t.Fatalf("launch p0: %v", err)
	}
	f.disp.waitFor(t, "start")
	f.running(t, p0Res.Session.ID)
	f.coord.AgentState(ctx, f.hostID, heldStop(p0Res.Session.ID))
	k1 := f.parkedID(t)
	if k1 == "" {
		t.Fatal("p0 held stop did not park k1")
	}
	f.disp.waitFor(t, "start")
	f.running(t, k1)
	built := readStream(t, f.pool, k1)

	var claimRows int
	must(t, f.pool.QueryRow(ctx, `SELECT COUNT(*) FROM managed_home_claims
		WHERE user_id = $1::uuid AND canonical_app_id = $2::uuid`, f.userID, steamNoHome).Scan(&claimRows))
	if claimRows != 0 {
		t.Fatalf("managed_home_claims rows for managed_home=false app = %d, want 0", claimRows)
	}

	// Step 1: p1 claims k1 at a smaller size (960x540), and the agent declines.
	half := func(v int32) *int32 { h := v / 2; return &h }
	res, err := f.coord.LaunchByProfile(ctx, f.userID, LaunchParams{
		AppID: steamNoHome, DeviceID: f.deviceID, Mic: true, IsAdmin: true,
		Override: StreamOverride{Width: half(built.Width), Height: half(built.Height)},
	})
	if err != nil {
		t.Fatalf("claim k1: %v", err)
	}
	p1 := res.Session.ID
	f.disp.waitFor(t, "start")

	// Verify 0 claim rows and adopt_session_id = k1 while p1 is assigned.
	must(t, f.pool.QueryRow(ctx, `SELECT COUNT(*) FROM managed_home_claims
		WHERE user_id = $1::uuid AND canonical_app_id = $2::uuid`, f.userID, steamNoHome).Scan(&claimRows))
	if claimRows != 0 {
		t.Fatalf("managed_home_claims rows after claim = %d, want 0", claimRows)
	}
	var adopts *string
	must(t, f.pool.QueryRow(ctx, `SELECT adopt_session_id::text FROM sessions WHERE id = $1::uuid`, p1).Scan(&adopts))
	if adopts == nil || *adopts != k1 {
		t.Fatalf("p1 adopt_session_id = %v, want %s", adopts, k1)
	}

	// Step 2: applying k1's proof fails (DB error via cancelled context).
	canceledCtx, cancel := context.WithCancel(ctx)
	cancel()
	f.coord.AgentState(canceledCtx, f.hostID, agentws.SessionStateMsg{
		SessionID: k1, State: "stopped", HomeCleanupQualified: true,
	})

	// Step 3: control plane restarts while p1 is assigned (all in-memory state lost).
	disp2 := newWarmDispatcher(true)
	disp2.setRestream(true)
	restarted := newTestCoordinator(t, NewStore(f.pool), disp2, testLogger(),
		WithHomeProvider(storage.NewLocal(f.pool, testHomeRoot)))

	// Register scan must skip k1 while p1 is still assigned.
	restarted.ReconcilePendingHomesAtRegister(ctx, f.hostID, warmEpoch{disp2})
	if got := disp2.stopsFor(k1); got != 0 {
		t.Fatalf("register scan stopped k1 while p1 was still assigned: %d", got)
	}

	// Verify session_stop{k1} is dispatched only after transitionFromHost commits.
	var sawCommittedAtStop bool
	restarted.dispatcher = &hookedWarmDispatcher{
		warmDispatcher: disp2,
		onSend: func(v any) {
			if cmd, ok := v.(agentws.SessionStopCmd); ok && cmd.SessionID == k1 {
				if readRow(t, f.pool, p1).State == string(StateStarting) {
					sawCommittedAtStop = true
				}
			}
		},
	}

	// Step 4: p1 reaches starting -> immediate session_stop{k1} must be sent once.
	restarted.AgentState(ctx, f.hostID, agentws.SessionStateMsg{SessionID: p1, State: "starting"})
	stops := disp2.stopsFor(k1)
	if stops != 1 {
		t.Errorf("immediate session_stop count for k1 = %d, want 1", stops)
	}
	if stops > 0 {
		if !sawCommittedAtStop {
			t.Error("session_stop{k1} was not dispatched after transitionFromHost committed")
		}
		// Agent (having declined/retired k1) answers session_stop{k1} with k1's proof.
		restarted.AgentState(ctx, f.hostID, agentws.SessionStateMsg{
			SessionID: k1, State: "stopped", HomeCleanupQualified: true,
		})
		adopts = nil
		must(t, f.pool.QueryRow(ctx, `SELECT adopt_session_id::text FROM sessions WHERE id = $1::uuid`, p1).Scan(&adopts))
		if adopts != nil {
			t.Fatalf("k1 proof did not clear p1 adopt_session_id: still %s", *adopts)
		}
	}

	// Step 5: p1 runs (no repeating stop) and exits held -> reparks at p1's size, not k1's.
	restarted.AgentState(ctx, f.hostID, agentws.SessionStateMsg{SessionID: p1, State: "running"})
	restarted.AgentState(ctx, f.hostID, agentws.SessionStateMsg{SessionID: p1, State: "running", Detail: appDetailPresented})
	if got := disp2.stopsFor(k1); got != stops {
		t.Fatalf("subsequent non-terminal reports repeated session_stop{k1}: count = %d, want %d", got, stops)
	}
	restarted.AgentState(ctx, f.hostID, heldStop(p1))
	k2 := f.parkedID(t)
	if k2 == "" {
		t.Fatal("restarted coordinator did not repark p1")
	}
	small := readStream(t, f.pool, p1)
	if got := readStream(t, f.pool, k2); got.Width != small.Width || got.Height != small.Height || got.FPS != small.FPS {
		t.Fatalf("post-restart repark stream %+v, want p1's %dx%d@%d (not k1's %dx%d@%d)",
			got, small.Width, small.Height, small.FPS, built.Width, built.Height, built.FPS)
	}
}

// waitForSavedCapacity waits until the agent's capacity message (cpu_cores 8, no
// GPUs) is saved. Saving it deletes the host's unreferenced GPUs, so a test that
// seeds one earlier can lose it.
func waitForSavedCapacity(t *testing.T, pool *pgxpool.Pool, hostID string) {
	t.Helper()
	waitFor(t, func() bool {
		var saved bool
		err := pool.QueryRow(context.Background(),
			`SELECT cpu_cores = 8 FROM hosts WHERE id = $1::uuid`, hostID).Scan(&saved)
		return err == nil && saved
	})
}

// #1214 round 5 (M2): verify sendAdoptedRuntimeStop runs inside a real
// agentws.Handler session_state callback (holding Registry.withCurrent) without
// deadlocking and delivers session_stop{k1} on the reporting connection.
func TestMovedAdoptHoldStopOverRealRegistryDoesNotDeadlock(t *testing.T) {
	t.Parallel()
	pool := testDB(t)
	clearHoldsAtEnd(t, pool)
	ctx := context.Background()
	log := slog.New(slog.NewTextHandler(io.Discard, nil))
	reg := agentws.NewRegistry(log)
	store := NewStore(pool)
	coord := newTestCoordinator(t, store, reg, log)
	wsHandler := agentws.NewHandler(pool, log, reg, coord, nil, nil, nil)
	t.Cleanup(wsHandler.Close)
	wsSrv := httptest.NewServer(wsHandler)
	t.Cleanup(wsSrv.Close)
	wsURL := "ws" + strings.TrimPrefix(wsSrv.URL, "http")

	var adminID string
	must(t, pool.QueryRow(ctx, `INSERT INTO users (email, username, password_hash, role)
		VALUES ('move-admin@test.local', 'move-admin', 'x', 'admin') RETURNING id::text`).Scan(&adminID))
	_, enrollTok, err := hostenroll.NewStore(pool).Mint(ctx, hostenroll.MintParams{CreatedBy: adminID})
	if err != nil {
		t.Fatalf("mint enrollment token: %v", err)
	}

	conn, _, err := websocket.DefaultDialer.Dial(wsURL, nil)
	if err != nil {
		t.Fatalf("dial agent ws: %v", err)
	}
	t.Cleanup(func() { _ = conn.Close() })
	if err := conn.WriteJSON(map[string]any{
		"type":                     "register",
		"node_name":                "move-host",
		"agent_version":            "test",
		"auth":                     map[string]string{"enrollment_token": enrollTok},
		"terminal_home_cleanup_v1": true,
		"parked_sessions_v1":       true,
		"adopt_restream_v1":        true,
	}); err != nil {
		t.Fatalf("write register: %v", err)
	}
	_ = conn.SetReadDeadline(time.Now().Add(5 * time.Second))
	var reply map[string]any
	if err := conn.ReadJSON(&reply); err != nil {
		t.Fatalf("read registered: %v", err)
	}
	hostID, _ := reply["host_id"].(string)
	if err := conn.WriteJSON(map[string]any{
		"type": "capacity",
		"host": map[string]any{"cpu_cores": 8, "mem_mb": 32000},
		"gpus": []any{},
	}); err != nil {
		t.Fatalf("write capacity: %v", err)
	}
	waitFor(t, func() bool { return reg.IsConnected(hostID) })
	waitForSavedCapacity(t, pool, hostID)

	var userID, gpuID, appID, k1, p1 string
	must(t, pool.QueryRow(ctx, `INSERT INTO users (email, username, password_hash, role)
		VALUES ('move@test.local', 'move', 'x', 'user') RETURNING id::text`).Scan(&userID))
	must(t, pool.QueryRow(ctx, `INSERT INTO gpus (host_id, index, vram_mb_total, encode_slots_total)
		VALUES ($1::uuid, 0, 8192, 4) RETURNING id::text`, hostID).Scan(&gpuID))
	must(t, pool.QueryRow(ctx, `INSERT INTO apps (name, default_encode_slots, library_provider)
		VALUES ('Steam', 1, 'steam') RETURNING id::text`).Scan(&appID))
	provisionHome(t, pool, userID, appID, hostID)
	must(t, pool.QueryRow(ctx, `INSERT INTO sessions
		(user_id, app_id, host_id, gpu_id, state, width, height, fps, bitrate_kbps, h264_profile, codec,
		 playout0_ms, reserved_encode_slots, kind, ended_at)
		VALUES ($1::uuid, $2::uuid, $3::uuid, $4::uuid, 'stopped', 1920, 1080, 60, 10000, 'constrained-baseline', 'h264',
		 20, 1, 'parked', now()) RETURNING id::text`, userID, appID, hostID, gpuID).Scan(&k1))
	must(t, exec(t, pool, `INSERT INTO managed_home_claims
		(user_id, canonical_app_id, host_id, state, materialized_at, pending_home_session_id, pending_home_token, pending_home_started_at)
		VALUES ($2::uuid, $3::uuid, $4::uuid, 'materialized', now(), $1::uuid, gen_random_uuid(), now())
		ON CONFLICT (user_id, canonical_app_id) DO UPDATE SET
			host_id = EXCLUDED.host_id,
			pending_home_session_id = EXCLUDED.pending_home_session_id,
			pending_home_token = EXCLUDED.pending_home_token,
			pending_home_started_at = EXCLUDED.pending_home_started_at`, k1, userID, appID, hostID))
	must(t, pool.QueryRow(ctx, `INSERT INTO sessions
		(user_id, app_id, host_id, gpu_id, state, width, height, fps, bitrate_kbps, h264_profile, codec,
		 playout0_ms, reserved_encode_slots, kind, adopt_session_id)
		VALUES ($1::uuid, $2::uuid, $3::uuid, $4::uuid, 'assigned', 960, 540, 60, 10000, 'constrained-baseline', 'h264',
		 20, 1, 'play', $5::uuid) RETURNING id::text`, userID, appID, hostID, gpuID, k1).Scan(&p1))

	// Report p1 starting over the real WS; Handler invokes AgentState inside Registry.withCurrent.
	if err := conn.WriteJSON(map[string]any{
		"type":       "session_state",
		"session_id": p1,
		"state":      "starting",
	}); err != nil {
		t.Fatalf("write session_state: %v", err)
	}

	_ = conn.SetReadDeadline(time.Now().Add(5 * time.Second))
	for {
		var msg map[string]any
		if err := conn.ReadJSON(&msg); err != nil {
			t.Fatalf("waiting for session_stop{k1} over real WS: %v", err)
		}
		if msg["type"] == "session_stop" && msg["session_id"] == k1 {
			break
		}
	}
}

// #1804, the residual at endHeldPlay. The agent declined k1 and built p1 fresh and smaller, the
// control plane lost k1's proof and restarted, and p1's queued `stopped{runtime_held}` arrives
// before the one session_stop{k1} is answered. The agent's order is from node-agent/src/agent.rs:
// queued session reports first, then the stop's answer (ack, then the qualified terminal).
//
// The park is then made at k1's size: that assertion is the documented residual, and a fix that
// parks at p1's size must change it together with the comment at endHeldPlay. What must hold
// whatever the size: one live session on the home, the home held at every step, every report
// stored, and the row equal to what the agent built once its own compare has declined the park.
func TestQueuedHeldStopAheadOfTheDeclineProofParksOnceAndKeepsTheHold(t *testing.T) {
	t.Parallel()
	for name, runningAtRestart := range map[string]bool{
		"the stop is sent at the adopter's first report": false,
		"the stop is sent by the register scan":          true,
	} {
		t.Run(name, func(t *testing.T) {
			f := newWarmFixture(t, 4)
			ctx := context.Background()
			f.disp.setRestream(true)
			tile := seedTile(t, f.pool, f.steam, "Celeste", "504230")
			k1 := f.park(t)
			built := readStream(t, f.pool, k1)
			half := func(v int32) *int32 { h := v / 2; return &h }
			res, err := f.coord.LaunchByProfile(ctx, f.userID, LaunchParams{
				AppID: tile, DeviceID: f.deviceID, Mic: true, IsAdmin: true,
				Override: StreamOverride{Width: half(built.Width), Height: half(built.Height)},
			})
			if err != nil {
				t.Fatalf("claim: %v", err)
			}
			p1 := res.Session.ID
			f.disp.waitFor(t, "start")

			// k1's proof reaches the control plane and is not applied.
			canceledCtx, cancel := context.WithCancel(ctx)
			cancel()
			k1Proof := agentws.SessionStateMsg{SessionID: k1, State: "stopped", HomeCleanupQualified: true}
			f.coord.AgentState(canceledCtx, f.hostID, k1Proof)
			if runningAtRestart {
				// p1 runs before the outage; the answer to this report's stop is lost with it.
				f.coord.AgentState(ctx, f.hostID, agentws.SessionStateMsg{SessionID: p1, State: "starting"})
				f.coord.AgentState(ctx, f.hostID, agentws.SessionStateMsg{SessionID: p1, State: "running"})
			}

			// The control plane restarts: nothing in memory survives.
			disp := newWarmDispatcher(true)
			disp.setRestream(true)
			cp := newTestCoordinator(t, NewStore(f.pool), disp, testLogger(),
				WithHomeProvider(storage.NewLocal(f.pool, testHomeRoot)))
			held := func(step, want string) {
				t.Helper()
				if got := f.holder(t); got != want {
					t.Fatalf("%s: hold = %q, want %s", step, got, want)
				}
			}
			live := func(step string) {
				t.Helper()
				var n int
				must(t, f.pool.QueryRow(ctx, `SELECT count(*) FROM sessions
					WHERE user_id = $1::uuid AND state NOT IN ('stopped','failed')`, f.userID).Scan(&n))
				if n != 1 {
					t.Fatalf("%s: %d live sessions on the home, want 1", step, n)
				}
			}

			// The agent registers, then sends what it queued.
			cp.ReconcilePendingHomesAtRegister(ctx, f.hostID, warmEpoch{disp})
			if !runningAtRestart {
				cp.AgentState(ctx, f.hostID, agentws.SessionStateMsg{SessionID: p1, State: "starting"})
				cp.AgentState(ctx, f.hostID, agentws.SessionStateMsg{SessionID: p1, State: "running"})
			}
			if got := disp.stopsFor(k1); got != 1 {
				t.Fatalf("session_stop{k1} sent %d times before the held stop, want 1 (the bound is one round trip)", got)
			}
			held("before the held stop", p1)
			cp.AgentState(ctx, f.hostID, heldStop(p1))

			if got := readRow(t, f.pool, p1); got.State != "stopped" || got.Detail != "game exited" {
				t.Fatalf("p1 row %+v, want stopped / game exited", got)
			}
			k2 := f.parkedID(t)
			if k2 == "" {
				t.Fatal("no park on exit")
			}
			live("after the held stop")
			held("after the held stop", p1)
			if got := readStream(t, f.pool, k2); got.Width != built.Width || got.Height != built.Height || got.FPS != built.FPS {
				t.Fatalf("park stream %+v, want k1's %dx%d@%d: the #1804 residual no longer reproduces; "+
					"if that is a fix, update this assertion and the comment at endHeldPlay",
					got, built.Width, built.Height, built.FPS)
			}
			a := disp.assignFor(t, k2)
			if a.AdoptSessionID != p1 || a.Stream.Width != built.Width || a.Stream.Height != built.Height {
				t.Fatalf("park assign adopts %q at %dx%d, want %s at k1's %dx%d",
					a.AdoptSessionID, a.Stream.Width, a.Stream.Height, p1, built.Width, built.Height)
			}
			disp.waitFor(t, "start")

			// The stop's answer, one round trip late: it changes nothing.
			cp.AgentState(ctx, f.hostID, k1Proof)
			held("after k1's late proof", p1)
			if got := f.parkedID(t); got != k2 {
				t.Fatalf("live park = %q after k1's late proof, want %s", got, k2)
			}

			// The assign asks for more than p1's runtime was built with, so the agent declines it:
			// p1's proof first, then the fresh build's reports under k2 (agent-api.md, amendment 59).
			cp.AgentState(ctx, f.hostID, agentws.SessionStateMsg{SessionID: p1, State: "stopped", HomeCleanupQualified: true})
			held("after p1's proof", k2)
			cp.AgentState(ctx, f.hostID, agentws.SessionStateMsg{SessionID: k2, State: "starting"})
			cp.AgentState(ctx, f.hostID, agentws.SessionStateMsg{SessionID: k2, State: "running"})
			if got := readRow(t, f.pool, k2); got.State != "running" {
				t.Fatalf("k2 row %+v, want running", got)
			}
			live("after the fresh park")
			held("after the fresh park", k2)
			// The row now states what the agent built: the fresh park is at the assign's size.
			if got := readStream(t, f.pool, k2); got.Width != a.Stream.Width || got.Height != a.Stream.Height {
				t.Fatalf("park stream %+v, want the assign's %dx%d", got, a.Stream.Width, a.Stream.Height)
			}
		})
	}
}
