package session

import (
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"testing"
	"time"

	"github.com/accreleus/quasar/control-plane/internal/auth"
	"github.com/accreleus/quasar/control-plane/internal/httpx"
)

func TestDeleteSessionAnswersBeforeWriteTimeoutWhenAgentDoesNotAck(t *testing.T) {
	t.Parallel()
	pool := testDB(t)
	ctx := t.Context()
	store := NewStore(pool)
	s := seed(t, pool, 1)
	authSvc, err := auth.NewService(pool, auth.DefaultParams(), time.Hour)
	must(t, err)
	token, userID := registerUser(t, ctx, authSvc, "stop@test.local", "stopuser")
	s.userID = userID
	sess := runningSession(t, store, s)
	disp := &ackSilentDispatcher{}
	coord := newTestCoordinator(t, store, disp, testLogger())
	mux := http.NewServeMux()
	NewHandler(coord, store).Register(mux, auth.NewHandler(authSvc).RequireAuth)
	srv := httptest.NewUnstartedServer(mux)
	srv.Config.WriteTimeout = httpx.WriteTimeout
	srv.Start()
	t.Cleanup(srv.Close)

	req, err := http.NewRequestWithContext(ctx, http.MethodDelete, srv.URL+"/v1/sessions/"+sess.ID, nil)
	must(t, err)
	req.Header.Set("Authorization", "Bearer "+token)
	client := srv.Client()
	client.Timeout = 2 * srv.Config.WriteTimeout
	resp, err := client.Do(req)
	if err != nil {
		t.Fatalf("DELETE returned no response before the server write deadline: %v", err)
	}
	defer resp.Body.Close()
	if resp.StatusCode != http.StatusAccepted {
		t.Fatalf("DELETE status = %d, want 202", resp.StatusCode)
	}
	var body struct{ Session sessionResp }
	must(t, json.NewDecoder(resp.Body).Decode(&body))
	if body.Session.ID != sess.ID || body.Session.State != string(StateStopping) {
		t.Fatalf("DELETE session = %s (%s), want %s (stopping)", body.Session.ID, body.Session.State, sess.ID)
	}
	disp.mu.Lock()
	waits := disp.waits
	disp.mu.Unlock()
	if waits != 1 {
		t.Fatalf("stop ack waits = %d, want 1", waits)
	}

	coord.HostDisconnected(ctx, s.hostID)
	got, err := store.Get(ctx, sess.ID)
	must(t, err)
	if got.State != StateStopped || deref(got.StateDetail) != "stop requested" || got.ErrorMessage != nil {
		t.Fatalf("session after disconnect = %s (%q), error %v, want stopped (stop requested)", got.State, deref(got.StateDetail), got.ErrorMessage)
	}
}
