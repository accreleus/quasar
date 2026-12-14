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

	"github.com/accreleus/quasar/control-plane/internal/agentws"
	"github.com/accreleus/quasar/control-plane/internal/auth"
	"github.com/accreleus/quasar/control-plane/internal/hostenroll"
	"github.com/accreleus/quasar/control-plane/internal/httpx"
	"github.com/accreleus/quasar/control-plane/internal/storage"
)

// #1214 round 2 (must 6): amendment 108 end_reason on held-stop writes and
// claimed parks. Asserts the stored DB column AND the served GET + SSE envelopes.
func TestEndReasonHeldStopAndClaimedPark(t *testing.T) {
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
