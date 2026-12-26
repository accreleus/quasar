package session

import (
	"context"
	"encoding/json"
	"net/http"
	"sync"
	"testing"
	"time"
)

// TestSignalingTokenOwnerOnly: an admin may read or stop another user's session
// but must not mint a token that attaches to its stream (#496, control-api.md).
func TestSignalingTokenOwnerOnly(t *testing.T) {
	t.Parallel()
	pool := testDB(t)
	srv, authSvc, store := newMetricsServer(t, pool)
	ctx := context.Background()
	_ = seed(t, pool, 4)
	owner, err := authSvc.Register(ctx, "owner@test.local", "owner", "quasar-fixture-pw-03")
	if err != nil {
		t.Fatalf("register owner: %v", err)
	}
	admin, err := authSvc.Register(ctx, "admin@test.local", "admin", "quasar-fixture-pw-01")
	if err != nil {
		t.Fatalf("register admin: %v", err)
	}
	if _, err := pool.Exec(ctx, `UPDATE users SET role='admin' WHERE id=$1`, admin.ID); err != nil {
		t.Fatalf("promote admin: %v", err)
	}
	s := currentSeed(t, pool)
	ownerSID := sessionForUser(t, store, s, owner.ID)
	adminSID := sessionForUser(t, store, s, admin.ID)
	ownerTok := loginTok(t, authSvc, "owner@test.local", "quasar-fixture-pw-03")
	adminTok := loginTok(t, authSvc, "admin@test.local", "quasar-fixture-pw-01")

	mint := func(sid, tok string) int {
		t.Helper()
		resp := doJSON(t, http.MethodPost, srv.URL+"/v1/sessions/"+sid+"/signaling-token", tok, nil)
		resp.Body.Close()
		return resp.StatusCode
	}

	if got := mint(ownerSID, adminTok); got != http.StatusNotFound {
		t.Fatalf("admin minting for another user's session: got %d want 404", got)
	}
	if got := mint(ownerSID, ownerTok); got != http.StatusCreated {
		t.Fatalf("owner minting: got %d want 201", got)
	}
	if got := mint(adminSID, adminTok); got != http.StatusCreated {
		t.Fatalf("admin minting for own session: got %d want 201", got)
	}
}

// A session that is stopping or already over answers 409 session_not_reconnectable even while
// its host agent is away, where a live one gets the retryable 503. `pending` passes the state
// check and is refused by the mint itself, the branch a stop landing in between also takes.
func TestSignalingTokenRefusedWhenNotReconnectable(t *testing.T) {
	t.Parallel()
	for _, tc := range []struct {
		state     string
		agentHere bool
		status    int
		code      string
	}{
		{"stopping", true, http.StatusConflict, "session_not_reconnectable"},
		{"stopping", false, http.StatusConflict, "session_not_reconnectable"},
		{"stopped", false, http.StatusConflict, "session_not_reconnectable"},
		{"failed", false, http.StatusConflict, "session_not_reconnectable"},
		{"pending", true, http.StatusConflict, "session_not_reconnectable"},
		{"running", false, http.StatusServiceUnavailable, "agent_not_connected"},
	} {
		name := tc.state + "/agent away"
		if tc.agentHere {
			name = tc.state + "/agent connected"
		}
		t.Run(name, func(t *testing.T) {
			f := newWTFixture(t, "webrtc")
			f.coord.agents = fakeAgents(tc.agentHere)
			sid := sessionForUser(t, f.store, currentSeed(t, f.pool), f.userID)
			must(t, exec(t, f.pool, `UPDATE sessions SET state = $2 WHERE id = $1::uuid`, sid, tc.state))
			before := len(tokenRows(t, f.pool, sid)["signaling"])

			resp := doJSON(t, http.MethodPost, f.srv.URL+"/v1/sessions/"+sid+"/signaling-token", f.userTok, nil)
			defer resp.Body.Close()
			var body map[string]any
			_ = json.NewDecoder(resp.Body).Decode(&body)
			if resp.StatusCode != tc.status || errCodeOf(body) != tc.code {
				t.Errorf("%d %v, want %d %s", resp.StatusCode, body, tc.status, tc.code)
			}
			if after := len(tokenRows(t, f.pool, sid)["signaling"]); after != before {
				t.Errorf("a refused mint left a token: %d rows, want %d", after, before)
			}
		})
	}
}

// insertSession writes a session row on the fixture's host in state, past the scheduler.
func (f *wtFixture) insertSession(t *testing.T, state State, transport string) string {
	t.Helper()
	var id string
	must(t, f.pool.QueryRow(context.Background(), `INSERT INTO sessions
		(user_id, app_id, host_id, gpu_id, state, width, height, fps, bitrate_kbps, transport)
		VALUES ($1::uuid, $2::uuid, $3::uuid, $4::uuid, $5, 1280, 720, 60, 6000, $6)
		RETURNING id::text`, f.userID, f.appID, f.hostID, currentSeed(t, f.pool).gpuID, string(state), transport).Scan(&id))
	return id
}

// TestReconnectableAgreesWithTheMints (#1848, #1857): `reconnectable` predicts what each token
// route answers, in every session state and every endpoint condition, on every session read.
func TestReconnectableAgreesWithTheMints(t *testing.T) {
	t.Parallel()
	mintable := map[State]bool{StateAssigned: true, StateStarting: true, StateRunning: true}
	for _, cond := range []struct {
		name      string
		transport string
		agentAway bool
		host      string // UPDATE hosts SET ...
		usable    bool
	}{
		{name: "usable endpoint", transport: "webtransport", usable: true},
		{name: "usable through an override", transport: "webtransport", usable: true,
			host: `wt_addresses = '[]', wt_public_url = 'https://play.example.com/wt', wt_public_certificate = 'public'`},
		{name: "endpoint never reported", transport: "webtransport",
			host: `transports = NULL, wt_port = NULL, wt_addresses = NULL, wt_certificates = NULL`},
		{name: "no address", transport: "webtransport", host: `wt_addresses = '[]'`},
		{name: "every certificate expired", transport: "webtransport",
			host: `wt_certificates = jsonb_build_array(jsonb_build_object('sha256', 'x',
				'not_before', now() - interval '20 days', 'not_after', now() - interval '1 day'))`},
		{name: "host row draining", transport: "webtransport", host: `status = 'draining'`},
		{name: "host row offline", transport: "webtransport", host: `status = 'offline', agent_disconnected_at = now()`},
		// A control-plane restart: the row still says online.
		{name: "agent away, row online", transport: "webtransport", agentAway: true},
		{name: "agent away, row offline", transport: "webtransport", agentAway: true,
			host: `status = 'offline', agent_disconnected_at = now()`},
		{name: "webrtc session", transport: "webrtc"},
	} {
		t.Run(cond.name, func(t *testing.T) {
			f := newWTFixture(t, "webtransport")
			f.coord.agents = fakeAgents(!cond.agentAway)
			f.coord.setHostUp(context.Background(), f.hostID, !cond.agentAway)
			// The owner is also an admin, so one user reads all three views.
			must(t, exec(t, f.pool, `UPDATE users SET role = 'admin' WHERE id = $1::uuid`, f.userID))
			tok := loginTok(t, f.authSvc, "wt@test.local", "quasar-fixture-pw-04")
			if cond.host != "" {
				must(t, exec(t, f.pool, `UPDATE hosts SET `+cond.host+` WHERE id = $1::uuid`, f.hostID))
			}
			type item struct {
				ID            string            `json:"id"`
				Reconnectable reconnectableResp `json:"reconnectable"`
			}
			read := func(path string) (out struct {
				Session item   `json:"session"`
				Items   []item `json:"items"`
			}) {
				t.Helper()
				resp := doJSON(t, http.MethodGet, f.srv.URL+path, tok, nil)
				defer resp.Body.Close()
				if err := json.NewDecoder(resp.Body).Decode(&out); err != nil || resp.StatusCode != http.StatusOK {
					t.Fatalf("GET %s: %d %v", path, resp.StatusCode, err)
				}
				return out
			}
			for _, state := range []State{StatePending, StateAssigned, StateStarting, StateRunning, StateStopping, StateStopped, StateFailed} {
				t.Run(string(state), func(t *testing.T) {
					sid := f.insertSession(t, state, cond.transport)
					views := map[string]reconnectableResp{"GET session": read("/v1/sessions/" + sid).Session.Reconnectable}
					for _, list := range []string{"/v1/sessions", "/v1/admin/sessions"} {
						for _, it := range read(list).Items {
							if it.ID == sid {
								views["GET "+list] = it.Reconnectable
							}
						}
					}
					if len(views) != 3 {
						t.Fatalf("the session is missing from a list: %v", views)
					}
					minted := func(route string) bool {
						resp := doJSON(t, http.MethodPost, f.srv.URL+"/v1/sessions/"+sid+"/"+route, tok, nil)
						resp.Body.Close()
						return resp.StatusCode == http.StatusCreated
					}
					mints := reconnectableResp{Signaling: minted("signaling-token"), Transport: minted("transport-token")}
					live := mintable[state] && !cond.agentAway
					if want := (reconnectableResp{Signaling: live, Transport: live && cond.usable}); mints != want {
						t.Errorf("the mints succeed %+v, want %+v", mints, want)
					}
					for view, got := range views {
						if got != mints {
							t.Errorf("%s says %+v, the mints succeed %+v", view, got, mints)
						}
					}
				})
			}
		})
	}
}

// The host's endpoint moves with no write to the session row, and a certificate expires with no
// write at all; each change `reconnectable.transport` serves is still a new revision (#1857).
func TestReconnectableTransportChangeIsANewRevision(t *testing.T) {
	f := newWTFixture(t, "webtransport")
	h := NewHandler(f.coord, f.store)
	f.coord.setHostUp(context.Background(), f.hostID, true)
	sid := f.insertSession(t, StateRunning, "webtransport")
	last := served(t, h, sid)
	if !last.Reconnectable.Transport {
		t.Fatalf("usable endpoint: %+v", last.Reconnectable)
	}
	for _, step := range []struct {
		host string
		want bool
	}{
		{`status = 'draining'`, false},
		{`status = 'online'`, true},
		{`wt_addresses = '[]'`, false},
		{`wt_public_url = 'https://play.example.com/wt', wt_public_certificate = 'public'`, true},
	} {
		must(t, exec(t, f.pool, `UPDATE hosts SET `+step.host+` WHERE id = $1::uuid`, f.hostID))
		got := served(t, h, sid)
		if got.Reconnectable.Transport != step.want || got.Revision <= last.Revision {
			t.Errorf("%s: transport %v rev %d -> %d, want %v and a new revision",
				step.host, got.Reconnectable.Transport, last.Revision, got.Revision, step.want)
		}
		if again := served(t, h, sid); again.Revision != got.Revision {
			t.Errorf("%s: an unchanged read moved the revision %d -> %d", step.host, got.Revision, again.Revision)
		}
		last = got
	}

	// No write moves this one: the certificate runs out between two reads.
	must(t, exec(t, f.pool, `UPDATE hosts SET wt_public_url = NULL, wt_addresses = '["192.0.2.10"]',
		wt_certificates = jsonb_build_array(jsonb_build_object('sha256', $2::text,
			'not_before', now() - interval '1 day', 'not_after', now() + interval '2 seconds'))
		WHERE id = $1::uuid`, f.hostID, wtCertA))
	if last = served(t, h, sid); !last.Reconnectable.Transport {
		t.Fatalf("certificate not yet expired: %+v", last.Reconnectable)
	}
	time.Sleep(2100 * time.Millisecond)
	if got := served(t, h, sid); got.Reconnectable.Transport || got.Revision <= last.Revision {
		t.Errorf("expired certificate: transport %v rev %d -> %d, want false and a new revision",
			got.Reconnectable.Transport, last.Revision, got.Revision)
	}
}

// With the database failing, a read never serves the moved value under the revision that served
// the old one (#1857).
func TestReconnectableTransportWhenTheRevisionCannotMove(t *testing.T) {
	f := newWTFixture(t, "webtransport")
	h := NewHandler(f.coord, f.store)
	ctx := context.Background()
	f.coord.setHostUp(ctx, f.hostID, true)
	sid := f.insertSession(t, StateRunning, "webtransport")
	old := served(t, h, sid)
	row, err := f.store.Get(ctx, sid)
	must(t, err)
	must(t, exec(t, f.pool, `UPDATE hosts SET status = 'draining' WHERE id = $1::uuid`, f.hostID))

	// The answer to a committed mutation: its follow-up read fails, and so does the bump.
	dead, kill := context.WithCancel(ctx)
	kill()
	if got := h.rereadSessionResp(dead, row); got.Revision != old.Revision || !got.Reconnectable.Transport {
		t.Errorf("mutation fallback: transport %v rev %d, want the old true at rev %d",
			got.Reconnectable.Transport, got.Revision, old.Revision)
	}

	// Readers of one change write once.
	for i, want := range []bool{true, false} {
		if wrote, err := f.store.bumpRevisionFrom(ctx, sid, old.Revision); err != nil || wrote != want {
			t.Errorf("bump %d from rev %d: wrote %v (%v), want %v", i+1, old.Revision, wrote, err, want)
		}
	}

	// A row older than one already served has no value of its own to fall back to.
	if got := served(t, h, sid); got.Revision <= old.Revision || got.Reconnectable.Transport {
		t.Fatalf("recovered read: transport %v rev %d", got.Reconnectable.Transport, got.Revision)
	}
	if _, _, err := f.coord.fenceTransportUsable(dead, row); err == nil {
		t.Error("an older row whose re-read failed was served")
	}
}

// Concurrent reads across a moving endpoint: one revision never serves both values.
func TestReconnectableTransportRevisionUnderConcurrentReads(t *testing.T) {
	f := newWTFixture(t, "webtransport")
	h := NewHandler(f.coord, f.store)
	f.coord.setHostUp(context.Background(), f.hostID, true)
	sid := f.insertSession(t, StateRunning, "webtransport")

	var mu sync.Mutex
	seen := map[int64]bool{}
	stop := make(chan struct{})
	var wg sync.WaitGroup
	for range 4 {
		wg.Add(1)
		go func() {
			defer wg.Done()
			for {
				select {
				case <-stop:
					return
				default:
				}
				_, resp, err := h.lockedSessionResp(context.Background(), sid)
				if err != nil {
					t.Errorf("read: %v", err)
					return
				}
				mu.Lock()
				if was, ok := seen[resp.Revision]; ok && was != resp.Reconnectable.Transport {
					t.Errorf("revision %d served transport %v and %v", resp.Revision, was, !was)
				}
				seen[resp.Revision] = resp.Reconnectable.Transport
				mu.Unlock()
			}
		}()
	}
	for i := range 40 {
		status := []string{"draining", "online"}[i%2]
		if err := exec(t, f.pool, `UPDATE hosts SET status = $2 WHERE id = $1::uuid`, f.hostID, status); err != nil {
			t.Errorf("flip the host: %v", err)
			break
		}
		time.Sleep(2 * time.Millisecond)
	}
	close(stop)
	wg.Wait()
	if len(seen) < 2 {
		t.Errorf("the reads saw %d revisions, want the endpoint's changes", len(seen))
	}
}
