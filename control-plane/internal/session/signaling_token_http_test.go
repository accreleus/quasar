package session

import (
	"context"
	"encoding/json"
	"net/http"
	"testing"
)

// TestSignalingTokenOwnerOnly: an admin may read or stop another user's session
// but must not mint a token that attaches to its stream (#496, control-api.md).
func TestSignalingTokenOwnerOnly(t *testing.T) {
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
