package session

import (
	"context"
	"errors"
	"net/http"
	"testing"
	"time"

	"github.com/accreleus/quasar/control-plane/internal/agentws"
	"github.com/accreleus/quasar/control-plane/internal/httpx"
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

// place launches the seeded plain app on the one GPU and ends it again; the
// error is the refusal.
func (r reapServer) place(t *testing.T) error {
	t.Helper()
	p := launchParams(r.s)
	p.UserID = r.userID
	sess, err := r.store.ScheduleAndCreate(context.Background(), p)
	if err != nil {
		return err
	}
	_, err = r.store.Transition(context.Background(), sess.ID, StateFailed, nil, strptr("test: done"))
	must(t, err)
	return nil
}

// gpuHolds is what the admin GPU read shows as holding the one GPU.
func (r reapServer) gpuHolds(t *testing.T) []TeardownHold {
	t.Helper()
	gpus, err := r.store.GPUAvailability(context.Background(), r.s.hostID)
	must(t, err)
	if len(gpus) != 1 || gpus[0].TeardownHolds == nil {
		t.Fatalf("GPU read = %+v, want one GPU with a non-nil hold list", gpus)
	}
	return gpus[0].TeardownHolds
}

// heldNow asserts that neither the home nor the GPU of the ended session id is
// handed out, and that an admin can see why.
func (r reapServer) heldNow(t *testing.T, when, app, id string) {
	t.Helper()
	if !r.held(t, id) {
		t.Fatalf("%s: the ended row is not held", when)
	}
	resp, body := launchHTTP(t, r.srv.URL, r.token, app)
	if resp.StatusCode != http.StatusConflict || body.Error.Code != "home_conflict" ||
		body.Raw["reason"] != httpx.ReasonTeardownPending {
		t.Errorf("%s: same-home launch = %d %q reason %v, want 409 home_conflict %s",
			when, resp.StatusCode, body.Error.Code, body.Raw["reason"], httpx.ReasonTeardownPending)
	}
	// One GPU, held: busy (503 capacity_exhausted with Retry-After), not absent,
	// and refused by the pick: one attempt, not the recheck's retry loop.
	attempts := 0
	attemptObserver = func(int) { attempts++ }
	err := r.place(t)
	attemptObserver = nil
	if !errors.Is(err, ErrCapacityExhausted) || attempts != 1 {
		t.Errorf("%s: launch onto the held GPU = %v in %d attempts, want capacity_exhausted in one", when, err, attempts)
	}
	if holds := r.gpuHolds(t); len(holds) != 1 || holds[0].SessionID != id || holds[0].Since == "" {
		t.Errorf("%s: GPU read shows holds %+v, want the one session %s with its end time", when, holds, id)
	}
}

// freeNow asserts the opposite.
func (r reapServer) freeNow(t *testing.T, when, app, id string) {
	t.Helper()
	if r.held(t, id) {
		t.Fatalf("%s: the row is still held", when)
	}
	if err := r.place(t); err != nil {
		t.Errorf("%s: the GPU takes no session: %v", when, err)
	}
	if _, body := launchHTTP(t, r.srv.URL, r.token, app); body.Error.Code == "home_conflict" || body.Error.Code == "home_in_use" {
		t.Errorf("%s: the home is still refused: %q", when, body.Error.Code)
	}
	if holds := r.gpuHolds(t); len(holds) != 0 {
		t.Errorf("%s: GPU read still shows holds %+v", when, holds)
	}
}

func TestTeardownSweepEndsAStuckStoppingRowAndHoldsIt(t *testing.T) {
	r := newReapServer(t, "teardown@test.local", "teardownuser")
	ctx := context.Background()
	withHomeHoldSettleWait(t, 50*time.Millisecond)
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
	r.heldNow(t, "after the sweep", app, holder.ID)

	// The host still lists it, or sends no list: still held.
	r.coord.AgentHeartbeat(ctx, r.s.hostID, []string{holder.ID})
	r.heldNow(t, "after a heartbeat that lists it", app, holder.ID)
	r.coord.AgentHeartbeat(ctx, r.s.hostID, nil)
	r.heldNow(t, "after a heartbeat with no session list", app, holder.ID)

	r.coord.AgentHeartbeat(ctx, r.s.hostID, []string{})
	r.freeNow(t, "after a heartbeat that no longer lists it", app, holder.ID)
}

// The host's own end report frees the hold without waiting for a heartbeat, and
// changes nothing in the record.
func TestTeardownHoldEndsWithTheHostsOwnEndReport(t *testing.T) {
	r := newReapServer(t, "teardownlate@test.local", "teardownlate")
	ctx := context.Background()
	withHomeHoldSettleWait(t, 50*time.Millisecond)
	app := seedManagedApp(t, r.pool, `{"image":"teardown:1"}`)
	provisionHome(t, r.pool, r.userID, app, r.s.hostID)
	holder := r.running(t, app, true)
	r.delete(t, holder.ID)
	r.coord.stopBegan(holder.ID, teardownTimeout)
	r.coord.sweepOverdueStops(ctx)
	r.heldNow(t, "after the sweep", app, holder.ID)

	// Not an end: nothing is released.
	r.coord.AgentState(ctx, r.s.hostID, agentws.SessionStateMsg{SessionID: holder.ID, State: "stopping"})
	r.heldNow(t, "after a late stopping report", app, holder.ID)

	r.coord.AgentState(ctx, r.s.hostID, agentws.SessionStateMsg{SessionID: holder.ID, State: "stopped"})
	r.want(t, "after the late end report", holder.ID, StateStopped, EndReasonUserStopped, "", 0)
	if got, err := r.store.Get(ctx, holder.ID); err != nil || deref(got.StateDetail) != detailTeardownTimedOut {
		t.Errorf("the late report rewrote the row: %q, %v", deref(got.StateDetail), err)
	}
	r.freeNow(t, "after the late end report", app, holder.ID)
}

// A `stopping` row that a reconnect ends (amendment 99) is held like one the
// sweep ended: the agent that reconnected may still be tearing it down. An
// agent that restarted lists nothing, and its first heartbeat frees it.
func TestAStoppingRowEndedByAReconnectIsHeldWhileItsHostListsIt(t *testing.T) {
	r := newReapServer(t, "teardownreap@test.local", "teardownreap")
	ctx := context.Background()
	withHomeHoldSettleWait(t, 50*time.Millisecond)
	app := seedManagedApp(t, r.pool, `{"image":"teardown:1"}`)
	provisionHome(t, r.pool, r.userID, app, r.s.hostID)
	holder := r.running(t, app, true)
	r.delete(t, holder.ID)

	r.coord.AgentReconnected(ctx, r.s.hostID)
	r.want(t, "after the reconnect", holder.ID, StateStopped, EndReasonUserStopped, "", 0)
	r.heldNow(t, "after the reconnect", app, holder.ID)
	r.coord.AgentHeartbeat(ctx, r.s.hostID, []string{holder.ID})
	r.heldNow(t, "after a heartbeat that lists it", app, holder.ID)

	r.coord.AgentHeartbeat(ctx, r.s.hostID, []string{})
	r.freeNow(t, "after the first heartbeat that lists nothing", app, holder.ID)
}

// A row the reap fails was not being torn down: it holds nothing.
func TestARunningRowEndedByAReapIsNotHeld(t *testing.T) {
	r := newReapServer(t, "teardownlost@test.local", "teardownlost")
	sess := r.running(t, r.s.appID, false)
	reaped, err := r.store.ReapHost(context.Background(), r.s.hostID, "host lost")
	must(t, err)
	if len(reaped) != 1 || r.held(t, sess.ID) {
		t.Errorf("reaped %d rows, held %v; want the one row, failed and not held", len(reaped), r.held(t, sess.ID))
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

// A claim of a parked session starts no new runtime, so a hold on its GPU does
// not refuse it, and the warm Steam is adopted, not stopped.
func TestAClaimOfAParkedSessionPassesATeardownHoldOnItsGPU(t *testing.T) {
	f := newWarmFixture(t, 4)
	ctx := context.Background()
	tile := seedTile(t, f.pool, f.steam, "Hades", "1145360")
	k := f.park(t)
	var other string
	must(t, f.pool.QueryRow(ctx, `INSERT INTO sessions (user_id, app_id, host_id, gpu_id, state, width, height,
		fps, bitrate_kbps, h264_profile, reserved_encode_slots, assigned_at, started_at)
		VALUES ($1::uuid, $2::uuid, $3::uuid, $4::uuid, 'running', 1920, 1080, 60, 12000, 'constrained-baseline',
		        1, now(), now()) RETURNING id::text`, f.userID, f.appID, f.hostID, f.gpuID).Scan(&other))
	must(t, exec(t, f.pool, `UPDATE sessions SET state = 'stopped', ended_at = now(), end_reason = 'other',
		teardown_held = true WHERE id = $1::uuid`, other))

	res, err := f.coord.LaunchByProfile(ctx, f.userID, LaunchParams{AppID: tile, DeviceID: f.deviceID, Mic: true})
	if err != nil {
		t.Fatalf("claim on a GPU with a teardown hold: %v", err)
	}
	if a := f.disp.assignFor(t, res.Session.ID); a.AdoptSessionID != k {
		t.Errorf("assign adopts %q, want the parked session %s", a.AdoptSessionID, k)
	}
	if got := readRow(t, f.pool, k); got.State != "stopped" || got.Detail != "claimed" {
		t.Errorf("parked row %+v, want stopped / claimed", got)
	}
	if r := f.disp.stopReason(k); r != "" {
		t.Errorf("session_stop for the parked session, reason %q; want none", r)
	}
}

// The hold log names only the refused launch's pinned host, and each hold once a minute.
func TestTeardownHoldsAreLoggedForThePinnedHostOnceAMinute(t *testing.T) {
	r := newReapServer(t, "holdlog@test.local", "holdloguser")
	ctx := context.Background()
	sess := r.running(t, r.s.appID, false)
	must(t, exec(t, r.pool, `UPDATE sessions SET state = 'stopped', ended_at = now(), end_reason = 'other',
		teardown_held = true WHERE id = $1::uuid`, sess.ID))

	if got := r.coord.teardownHoldsToLog(ctx, "00000000-0000-4000-8000-000000001880"); len(got) != 0 {
		t.Fatalf("a launch pinned to another host is told of %+v", got)
	}
	got := r.coord.teardownHoldsToLog(ctx, r.s.hostID)
	if len(got) != 1 || got[0].id != sess.ID || got[0].host != r.s.hostID {
		t.Fatalf("holds for the pinned host = %+v, want the one session %s", got, sess.ID)
	}
	if again := r.coord.teardownHoldsToLog(ctx, ""); len(again) != 0 {
		t.Fatalf("the same hold is named again within a minute: %+v", again)
	}
	r.coord.stopMu.Lock()
	r.coord.holdLogged[sess.ID] = time.Now().Add(-time.Minute)
	r.coord.stopMu.Unlock()
	if later := r.coord.teardownHoldsToLog(ctx, ""); len(later) != 1 {
		t.Fatalf("an unpinned launch a minute later is told of %+v, want the hold", later)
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
	// Rounded down: 2 here would point past the bound.
	r.coord.stopBegan(holder.ID, teardownTimeout+teardownSweepInterval-1500*time.Millisecond)
	if got := retryAfter(); got != "1" {
		t.Errorf("1.5 s before the holder is ended Retry-After = %q, want 1", got)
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
	// A holder this process did not see stop: the interval, and no clock started.
	if got := c.stoppingRetryAfter("s"); got != homeStoppingRetryAfterSeconds || len(c.stopRequested) != 0 {
		t.Errorf("unseen holder: %q with %d clocks started, want %s and none", got, len(c.stopRequested), homeStoppingRetryAfterSeconds)
	}
}
