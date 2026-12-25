package session

import (
	"context"
	"net/http"
	"testing"
	"time"

	"github.com/accreleus/quasar/control-plane/internal/agentws"
)

// #1880: a row `stopping` past the bound is ended, and held while its host lists it.
// semantics: control-api.md §Session lifecycle fields, "The teardown bound"

// stopBegan backdates when this process saw id go `stopping`.
func (c *Coordinator) stopBegan(id string, ago time.Duration) {
	c.stopMu.Lock()
	c.stopRequested[id] = time.Now().Add(-ago)
	c.stopMu.Unlock()
}

func (r reapServer) held(t *testing.T, id string) bool {
	t.Helper()
	var held bool
	must(t, r.pool.QueryRow(context.Background(),
		`SELECT teardown_held FROM sessions WHERE id = $1::uuid`, id).Scan(&held))
	return held
}

// placed reports whether a launch of the seeded plain app finds a GPU.
func (r reapServer) placed(t *testing.T) bool {
	t.Helper()
	p := launchParams(r.s)
	p.UserID = r.userID
	sess, err := r.store.ScheduleAndCreate(context.Background(), p)
	if err != nil {
		return false
	}
	_, err = r.store.Transition(context.Background(), sess.ID, StateFailed, nil, strptr("test: done"))
	must(t, err)
	return true
}

func TestTeardownSweepEndsAStuckStoppingRowAndHoldsIt(t *testing.T) {
	r := newReapServer(t, "teardown@test.local", "teardownuser")
	ctx := context.Background()
	app := seedManagedApp(t, r.pool, `{"image":"teardown:1"}`)
	provisionHome(t, r.pool, r.userID, app, r.s.hostID)
	holder := r.running(t, app, true)
	if status, state := r.delete(t, holder.ID); status != http.StatusAccepted || state != string(StateStopping) {
		t.Fatalf("DELETE: %d %s, want 202 stopping", status, state)
	}

	// Inside the bound the sweep leaves it alone.
	r.coord.sweepOverdueStops(ctx)
	r.want(t, "inside the bound", holder.ID, StateStopping, EndReasonUserStopped, "", 0)

	// The host never reports the end.
	r.coord.stopBegan(holder.ID, teardownTimeout)
	r.coord.sweepOverdueStops(ctx)
	r.want(t, "past the bound", holder.ID, StateStopped, EndReasonUserStopped, "", 0)
	got, err := r.store.Get(ctx, holder.ID)
	must(t, err)
	if deref(got.StateDetail) != detailTeardownTimedOut || got.EndedAt == nil {
		t.Errorf("state_detail %q, ended_at %v; want %q and an end time", deref(got.StateDetail), got.EndedAt, detailTeardownTimedOut)
	}
	if !r.held(t, holder.ID) {
		t.Fatal("the ended row is not held")
	}

	// A relaunch at the bound: the home is not handed out, and neither is the GPU.
	refused := func(when string) {
		t.Helper()
		resp, body := launchHTTP(t, r.srv.URL, r.token, app)
		if resp.StatusCode != http.StatusConflict || body.Error.Code != "home_conflict" {
			t.Errorf("%s: same-home launch = %d %q, want 409 home_conflict", when, resp.StatusCode, body.Error.Code)
		}
		if resp.Header.Get("Retry-After") != "" {
			t.Errorf("%s: a held home does not clear by waiting, Retry-After %q", when, resp.Header.Get("Retry-After"))
		}
		if r.placed(t) {
			t.Errorf("%s: a session was placed on the GPU the stuck teardown still holds", when)
		}
	}
	refused("after the sweep")

	// The host still lists it: still held.
	r.coord.AgentHeartbeat(ctx, r.s.hostID, []string{holder.ID})
	refused("after a heartbeat that lists it")

	// A late report changes nothing in the record.
	late := "teardown finished late"
	r.coord.AgentState(ctx, r.s.hostID, agentws.SessionStateMsg{SessionID: holder.ID, State: "failed", Error: &late})
	r.coord.AgentState(ctx, r.s.hostID, agentws.SessionStateMsg{SessionID: holder.ID, State: "stopped"})
	r.want(t, "after a late report", holder.ID, StateStopped, EndReasonUserStopped, "", 0)
	if got, err := r.store.Get(ctx, holder.ID); err != nil || deref(got.StateDetail) != detailTeardownTimedOut {
		t.Errorf("a late report rewrote the row: %q, %v", deref(got.StateDetail), err)
	}

	// An unknown list releases nothing; a list without it releases the hold.
	r.coord.AgentHeartbeat(ctx, r.s.hostID, nil)
	if !r.held(t, holder.ID) {
		t.Fatal("a heartbeat with no session list released the hold")
	}
	r.coord.AgentHeartbeat(ctx, r.s.hostID, []string{})
	if r.held(t, holder.ID) {
		t.Fatal("the hold outlived a heartbeat that no longer lists the session")
	}
	if !r.placed(t) {
		t.Error("the GPU takes no session after the hold was released")
	}
	if _, body := launchHTTP(t, r.srv.URL, r.token, app); body.Error.Code == "home_conflict" || body.Error.Code == "home_in_use" {
		t.Errorf("the home is still refused after the hold was released: %q", body.Error.Code)
	}
}

// A row with no host holds nothing.
func TestTeardownSweepHoldsNothingForARowWithNoHost(t *testing.T) {
	r := newReapServer(t, "teardownnohost@test.local", "teardownnohost")
	ctx := context.Background()
	sess := r.running(t, r.s.appID, false)
	_, err := r.pool.Exec(ctx, `UPDATE sessions SET state = 'stopping', host_id = NULL WHERE id = $1::uuid`, sess.ID)
	must(t, err)
	r.coord.stopBegan(sess.ID, teardownTimeout)
	r.coord.sweepOverdueStops(ctx)
	got, err := r.store.Get(ctx, sess.ID)
	must(t, err)
	if got.State != StateStopped || r.held(t, sess.ID) {
		t.Errorf("row = %s, held %v; want stopped and not held", got.State, r.held(t, sess.ID))
	}
}

func TestStoppingRetryAfterNeverPointsPastTheBound(t *testing.T) {
	r := newReapServer(t, "teardownretry@test.local", "teardownretry")
	app := seedManagedApp(t, r.pool, `{"image":"teardown:1"}`)
	provisionHome(t, r.pool, r.userID, app, r.s.hostID)
	holder := r.running(t, app, true)
	r.reapStopping(holder.ID)

	retryAfter := func() string {
		t.Helper()
		resp, body := launchHTTP(t, r.srv.URL, r.token, app)
		if resp.StatusCode != http.StatusConflict || body.Error.Code != "home_in_use" {
			t.Fatalf("launch during the teardown: %d %q, want 409 home_in_use", resp.StatusCode, body.Error.Code)
		}
		return resp.Header.Get("Retry-After")
	}
	if got := retryAfter(); got != homeStoppingRetryAfterSeconds {
		t.Errorf("at the start Retry-After = %q, want the interval %q", got, homeStoppingRetryAfterSeconds)
	}
	r.coord.stopBegan(holder.ID, teardownTimeout-10*time.Second)
	if got := retryAfter(); got != homeStoppingRetryAfterSeconds {
		t.Errorf("10 s before the bound Retry-After = %q, want the interval %q", got, homeStoppingRetryAfterSeconds)
	}
	r.coord.stopBegan(holder.ID, teardownTimeout+teardownSweepInterval-500*time.Millisecond)
	if got := retryAfter(); got != "1" {
		t.Errorf("half a second before the holder is ended Retry-After = %q, want 1", got)
	}
	r.coord.stopBegan(holder.ID, 2*teardownTimeout)
	if got := retryAfter(); got != "1" {
		t.Errorf("past the bound, before the sweep, Retry-After = %q, want 1", got)
	}
}

func TestStoppingRetryAfterNamesNoHolder(t *testing.T) {
	var none *Coordinator
	if got := none.stoppingRetryAfter("s"); got != "" {
		t.Errorf("no coordinator: %q, want none", got)
	}
	c := &Coordinator{stopRequested: map[string]time.Time{}}
	if got := c.stoppingRetryAfter(""); got != "" || len(c.stopRequested) != 0 {
		t.Errorf("no holder: %q with %d clocks started, want none", got, len(c.stopRequested))
	}
}
