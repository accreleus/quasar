package session

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/accreleus/quasar/control-plane/internal/agentws"
)

// #1760's control-plane test list, against a real Postgres.

func served(t *testing.T, h *Handler, id string) lifecycleResp {
	t.Helper()
	_, resp, err := h.lockedSessionResp(context.Background(), id)
	if err != nil {
		t.Fatalf("read: %v", err)
	}
	return resp.lifecycleResp
}

func compactJSON(raw json.RawMessage) string {
	var b bytes.Buffer
	_ = json.Compact(&b, raw)
	return b.String()
}

func lastSwapOf(t *testing.T, l lifecycleResp) map[string]any {
	t.Helper()
	var m map[string]any
	if err := json.Unmarshal(l.LastSwap, &m); err != nil {
		t.Fatalf("last_swap %s: %v", l.LastSwap, err)
	}
	return m
}

func swapCmd(t *testing.T, d *fakeDispatcher) agentws.SessionSwapAppCmd {
	t.Helper()
	var cmd agentws.SessionSwapAppCmd
	waitFor(t, func() bool {
		d.mu.Lock()
		defer d.mu.Unlock()
		if d.lastSwap != nil {
			cmd = *d.lastSwap
		}
		return d.lastSwap != nil
	})
	return cmd
}

func lifecycleFixture(t *testing.T) (*Store, *Coordinator, *Handler, *fakeDispatcher, seedIDs) {
	pool := testDB(t)
	store := NewStore(pool)
	s := seed(t, pool, 4)
	disp := newFakeDispatcher(true)
	coord := newTestCoordinator(t, store, disp, testLogger())
	return store, coord, &Handler{store: store, coord: coord}, disp, s
}

// Container swap from a legacy agent ends with ready_to_reveal true, on a new
// generation that names the committed swap.
func TestLifecycleContainerSwapEndsRevealed(t *testing.T) {
	t.Parallel()
	store, coord, h, disp, s := lifecycleFixture(t)
	ctx := context.Background()
	sess := runningSession(t, store, s)
	if served(t, h, sess.ID).ReadyToReveal {
		t.Fatal("revealed before anything opened it")
	}
	coord.AgentState(ctx, s.hostID, agentws.SessionStateMsg{SessionID: sess.ID, State: "running", Detail: "app presented"})
	before := served(t, h, sess.ID)
	if !before.ReadyToReveal || *before.RevealReason != "legacy" {
		t.Fatalf("app presented did not open the launch: %+v", before)
	}

	appB := insertApp(t, store.pool, "appB", 512, 1)
	if _, err := coord.Swap(ctx, sess.ID, appB); err != nil {
		t.Fatalf("swap: %v", err)
	}
	// A legacy connection is never sent the swap_id it would not understand.
	if cmd := swapCmd(t, disp); cmd.SwapID != "" {
		t.Fatalf("legacy dispatch carries swap_id %q", cmd.SwapID)
	}
	if ls := lastSwapOf(t, served(t, h, sess.ID)); !isValidUUID(ls["swap_id"].(string)) || ls["outcome"] != "in_progress" {
		t.Fatalf("last_swap while pending: %v", ls)
	}
	coord.AgentState(ctx, s.hostID, agentws.SessionStateMsg{SessionID: sess.ID, State: "running", Detail: "swap complete"})
	after := served(t, h, sess.ID)
	ls := lastSwapOf(t, after)
	if !after.ReadyToReveal || after.Generation != 2 || ls["outcome"] != "completed" || ls["generation"] != float64(2) {
		t.Fatalf("after commit: %+v last_swap %v", after, ls)
	}
	if after.Revision <= before.Revision {
		t.Fatalf("revision did not move: %d -> %d", before.Revision, after.Revision)
	}
}

// An in-place swap never serves the new generation revealed before its app presents.
func TestLifecycleInPlaceSwapWaitsForPresent(t *testing.T) {
	t.Parallel()
	store, coord, h, disp, s := lifecycleFixture(t)
	ctx := context.Background()
	sess := runningSession(t, store, s)
	coord.AgentState(ctx, s.hostID, agentws.SessionStateMsg{SessionID: sess.ID, State: "running", Detail: "app presented"})

	appB := insertApp(t, store.pool, "appB", 512, 1)
	if _, err := coord.Swap(ctx, sess.ID, appB); err != nil {
		t.Fatalf("swap: %v", err)
	}
	swapCmd(t, disp)
	coord.swapper.mu.Lock()
	coord.swapper.pendingInPlace[sess.ID] = true
	coord.swapper.mu.Unlock()
	coord.AgentState(ctx, s.hostID, agentws.SessionStateMsg{SessionID: sess.ID, State: "running", Detail: "swap complete"})
	coord.AgentState(ctx, s.hostID, agentws.SessionStateMsg{SessionID: sess.ID, State: "running", Detail: "app booting"})
	if got := served(t, h, sess.ID); got.Generation != 2 || got.ReadyToReveal {
		t.Fatalf("new generation revealed before present: %+v", got)
	}
	coord.AgentState(ctx, s.hostID, agentws.SessionStateMsg{SessionID: sess.ID, State: "running", Detail: "app presented"})
	if got := served(t, h, sess.ID); !got.ReadyToReveal {
		t.Fatalf("present did not reveal: %+v", got)
	}
}

// Rollback after `app presented` keeps the old generation revealed; a new swap
// after it gets its own swap_id.
func TestLifecycleRollbackThenNewSwap(t *testing.T) {
	t.Parallel()
	store, coord, h, disp, s := lifecycleFixture(t)
	ctx := context.Background()
	sess := runningSession(t, store, s)
	coord.AgentState(ctx, s.hostID, agentws.SessionStateMsg{SessionID: sess.ID, State: "running", Detail: "app presented"})
	appB := insertApp(t, store.pool, "appB", 512, 1)
	if _, err := coord.Swap(ctx, sess.ID, appB); err != nil {
		t.Fatalf("swap: %v", err)
	}
	swapCmd(t, disp)
	first := lastSwapOf(t, served(t, h, sess.ID))["swap_id"].(string)
	coord.AgentState(ctx, s.hostID, agentws.SessionStateMsg{SessionID: sess.ID, State: "running", Detail: "app presented"})
	coord.AgentState(ctx, s.hostID, agentws.SessionStateMsg{SessionID: sess.ID, State: "running",
		Detail: "swap failed; rolled back: boom"})
	got := served(t, h, sess.ID)
	if ls := lastSwapOf(t, got); !got.ReadyToReveal || got.Generation != 1 || ls["outcome"] != "rolled_back" || ls["swap_id"] != first {
		t.Fatalf("after rollback: %+v last_swap %v", got, ls)
	}

	disp.mu.Lock()
	disp.lastSwap, disp.lifecycleV1 = nil, true
	disp.mu.Unlock()
	if _, err := coord.Swap(ctx, sess.ID, appB); err != nil {
		t.Fatalf("second swap: %v", err)
	}
	second := swapCmd(t, disp).SwapID
	if !isValidUUID(second) || second == first {
		t.Fatalf("second swap_id %q (first %s)", second, first)
	}
	// A stamped dispatch never resolves by an unstamped report.
	coord.AgentState(ctx, s.hostID, agentws.SessionStateMsg{SessionID: sess.ID, State: "running", Detail: "swap complete"})
	if got := served(t, h, sess.ID); got.Generation != 1 {
		t.Fatalf("unstamped report resolved a stamped swap: %+v", got)
	}
	// A resolution stamped with the old swap is not this swap's.
	coord.AgentState(ctx, s.hostID, agentws.SessionStateMsg{SessionID: sess.ID, State: "running",
		Detail: "swap complete", SwapID: &first, LifecycleV1: true})
	if got := served(t, h, sess.ID); got.Generation != 1 {
		t.Fatalf("stale swap_id committed: %+v", got)
	}
	coord.AgentState(ctx, s.hostID, agentws.SessionStateMsg{SessionID: sess.ID, State: "running",
		Detail: "swap complete", SwapID: &second, LifecycleV1: true})
	if got := served(t, h, sess.ID); got.Generation != 2 || got.ReadyToReveal {
		t.Fatalf("v1 commit: %+v (a v1 agent's new generation waits for its snapshot)", got)
	}
}

// A v1 agent's snapshot is accepted only from the host's current connection with
// the committed swap_id, and served only while that connection lasts.
func TestLifecycleSnapshotFence(t *testing.T) {
	t.Parallel()
	store, coord, h, disp, s := lifecycleFixture(t)
	ctx := context.Background()
	sess := runningSession(t, store, s)
	snap := agentws.SessionLifecycleMsg{SessionID: sess.ID, Revealed: true, RevealReason: strptr("app_drawn"),
		AppLaunchState: strptr("game_running")}
	dropped := coord.life.dropped.Load()
	coord.AgentLifecycle(ctx, s.hostID, snap)
	if coord.life.dropped.Load() != dropped+1 {
		t.Fatal("snapshot with no current connection accepted")
	}
	coord.AgentReconnected(ctx, s.hostID)
	coord.AgentLifecycle(ctx, s.hostID, snap)
	if got := served(t, h, sess.ID); !got.ReadyToReveal || *got.RevealReason != "app_drawn" || *got.AppLaunchState != "game_running" {
		t.Fatalf("launch snapshot: %+v", got)
	}

	appB := insertApp(t, store.pool, "appB", 512, 1)
	disp.mu.Lock()
	disp.lifecycleV1 = true
	disp.mu.Unlock()
	if _, err := coord.Swap(ctx, sess.ID, appB); err != nil {
		t.Fatalf("swap: %v", err)
	}
	swapID := swapCmd(t, disp).SwapID
	// Stamped with the in-flight swap: dropped, never stored.
	dropped = coord.life.dropped.Load()
	pending := snap
	pending.SwapID = &swapID
	coord.AgentLifecycle(ctx, s.hostID, pending)
	if coord.life.dropped.Load() != dropped+1 {
		t.Fatal("snapshot stamped with the in-flight swap was not dropped")
	}
	coord.AgentState(ctx, s.hostID, agentws.SessionStateMsg{SessionID: sess.ID, State: "running",
		Detail: "swap complete", SwapID: &swapID, LifecycleV1: true})
	if got := served(t, h, sess.ID); got.ReadyToReveal {
		t.Fatalf("old generation's snapshot served after the commit: %+v", got)
	}
	pending.NeedsUser = &struct {
		Reason string `json:"reason"`
	}{"steam_guard"}
	coord.AgentLifecycle(ctx, s.hostID, pending)
	if got := served(t, h, sess.ID); !got.ReadyToReveal || compactJSON(got.NeedsUser) != `{"reason":"steam_guard"}` {
		t.Fatalf("committed stamp not served: %+v", got)
	}
	// Another host's agent cannot write it.
	other := "44444444-4444-4444-8444-444444444444"
	coord.AgentReconnected(ctx, other)
	dropped = coord.life.dropped.Load()
	coord.AgentLifecycle(ctx, other, pending)
	if coord.life.dropped.Load() != dropped+1 {
		t.Fatal("cross-host snapshot accepted")
	}
	// A reconnect makes the stored snapshot stale until the agent resends, but the
	// generation's reveal latch is kept (#1773).
	coord.AgentReconnected(ctx, s.hostID)
	if got := served(t, h, sess.ID); string(got.NeedsUser) != "null" {
		t.Fatalf("previous connection's snapshot served: %+v", got)
	} else if !got.ReadyToReveal || *got.LaunchPhase != "ready" {
		t.Fatalf("generation reveal latch lost on reconnect: %+v", got)
	}
}

// Agent connect and disconnect change `reconnectable` with no row column of their
// own; each must still be a new revision.
func TestLifecycleAgentDisconnectIsANewRevision(t *testing.T) {
	t.Parallel()
	store, coord, h, _, s := lifecycleFixture(t)
	ctx := context.Background()
	sess := runningSession(t, store, s)
	coord.AgentReconnected(ctx, s.hostID)
	up := served(t, h, sess.ID)
	if !up.Reconnectable.Signaling {
		t.Fatalf("connected agent: %+v", up.Reconnectable)
	}
	coord.HostDisconnected(ctx, s.hostID)
	down := served(t, h, sess.ID)
	if down.Reconnectable.Signaling || down.Revision <= up.Revision {
		t.Fatalf("disconnect: %+v rev %d -> %d", down.Reconnectable, up.Revision, down.Revision)
	}
}

// The reveal deadline opens a generation nobody else opened, as its own revision.
func TestLifecycleRevealDeadline(t *testing.T) {
	t.Parallel()
	store, _, h, _, s := lifecycleFixture(t)
	sess := runningSession(t, store, s)
	before := served(t, h, sess.ID)
	must(t, exec(t, store.pool, `UPDATE sessions SET reveal_deadline_at = now() - interval '1 second' WHERE id = $1::uuid`, sess.ID))
	got := served(t, h, sess.ID)
	if !got.ReadyToReveal || *got.RevealReason != "deadline" || got.Revision <= before.Revision+1 {
		t.Fatalf("deadline: %+v (rev before %d)", got, before.Revision)
	}
	if again := served(t, h, sess.ID); again.Revision != got.Revision {
		t.Fatalf("latched read rewrote the row: %d -> %d", got.Revision, again.Revision)
	}
}

// end_reason: the first writer of `stopping` wins; stop_reason is still served.
func TestLifecycleEndReasonFirstWriterWins(t *testing.T) {
	t.Parallel()
	store, coord, h, _, s := lifecycleFixture(t)
	ctx := context.Background()
	sess := runningSession(t, store, s)
	if _, err := coord.Stop(ctx, sess.ID, stopReasonUserRequested); err != nil {
		t.Fatalf("stop: %v", err)
	}
	coord.AgentState(ctx, s.hostID, agentws.SessionStateMsg{SessionID: sess.ID, State: "stopped",
		EndReason: strptr(EndReasonIdleTimeout)})
	if got := served(t, h, sess.ID); got.EndReason == nil || *got.EndReason != EndReasonUserStopped || got.LaunchPhase != nil {
		t.Fatalf("end_reason %v", deref(got.EndReason))
	}

	idle := runningSession(t, store, s)
	coord.AgentState(ctx, s.hostID, agentws.SessionStateMsg{SessionID: idle.ID, State: "stopping",
		EndReason: strptr(EndReasonIdleTimeout)})
	if got := served(t, h, idle.ID); *got.EndReason != EndReasonIdleTimeout {
		t.Fatalf("agent end_reason %v", deref(got.EndReason))
	}
}

// A resolution an agent replays after reconnecting is idempotent: once its swap is
// resolved it changes nothing.
func TestLifecycleReplayedSwapResolutionIsIgnored(t *testing.T) {
	t.Parallel()
	store, coord, h, disp, s := lifecycleFixture(t)
	ctx := context.Background()
	sess := runningSession(t, store, s)
	disp.mu.Lock()
	disp.lifecycleV1 = true
	disp.mu.Unlock()
	appB := insertApp(t, store.pool, "appB", 512, 1)
	if _, err := coord.Swap(ctx, sess.ID, appB); err != nil {
		t.Fatalf("swap: %v", err)
	}
	swapID := swapCmd(t, disp).SwapID
	if !isValidUUID(swapID) {
		t.Fatalf("expected valid swap_id on v1 dispatch, got %q", swapID)
	}
	done := agentws.SessionStateMsg{SessionID: sess.ID, State: "running", Detail: "swap complete", SwapID: &swapID, LifecycleV1: true}
	coord.AgentState(ctx, s.hostID, done)
	first := served(t, h, sess.ID)
	coord.AgentState(ctx, s.hostID, done)
	if again := served(t, h, sess.ID); again.Generation != 2 || again.Revision != first.Revision {
		t.Fatalf("replay changed the row: gen %d rev %d -> %d", again.Generation, first.Revision, again.Revision)
	}
}

// A session that ends mid-swap ends the swap with it; the ending report still
// drives state even when it does not carry the swap's stamp.
func TestLifecycleEndingReportMidSwap(t *testing.T) {
	t.Parallel()
	store, coord, h, disp, s := lifecycleFixture(t)
	ctx := context.Background()
	sess := runningSession(t, store, s)
	disp.mu.Lock()
	disp.lifecycleV1 = true
	disp.mu.Unlock()
	appB := insertApp(t, store.pool, "appB", 512, 1)
	if _, err := coord.Swap(ctx, sess.ID, appB); err != nil {
		t.Fatalf("swap: %v", err)
	}
	swapID := swapCmd(t, disp).SwapID
	// Admission is closed while the swap is in progress, whatever the detail says.
	must(t, exec(t, store.pool, `UPDATE sessions SET state_detail = 'app booting' WHERE id = $1::uuid`, sess.ID))
	if _, err := coord.Swap(ctx, sess.ID, appB); !errors.Is(err, ErrSessionNotSwappable) {
		t.Fatalf("second swap while one is in progress: %v", err)
	}
	coord.AgentState(ctx, s.hostID, agentws.SessionStateMsg{SessionID: sess.ID, State: "stopping", SwapID: &swapID,
		EndReason: strptr(EndReasonLaunchFailed), LifecycleV1: true})
	got := served(t, h, sess.ID)
	if ls := lastSwapOf(t, got); ls["outcome"] != "other" || got.EndReason == nil || *got.EndReason != EndReasonLaunchFailed {
		t.Fatalf("stamped stopping mid-swap: %+v last_swap %v", got, ls)
	}
	coord.AgentState(ctx, s.hostID, agentws.SessionStateMsg{SessionID: sess.ID, State: "stopped"})
	if fresh, _ := store.Get(ctx, sess.ID); fresh.State != StateStopped {
		t.Fatalf("unstamped stopped was dropped: %s", fresh.State)
	}
}

// The host-loss reaper writes host_lost only on a row it fails; a stopping row
// it ends keeps its own reason, or other.
func TestLifecycleHostLostOnlyOnFailedRows(t *testing.T) {
	t.Parallel()
	store, _, _, _, s := lifecycleFixture(t)
	ctx := context.Background()
	live := runningSession(t, store, s)
	stopping := runningSession(t, store, s)
	must(t, exec(t, store.pool, `UPDATE sessions SET state = 'stopping' WHERE id = $1::uuid`, stopping.ID))
	if _, err := store.ReapHost(ctx, s.hostID, "host lost"); err != nil {
		t.Fatalf("reap: %v", err)
	}
	for id, want := range map[string]string{live.ID: EndReasonHostLost, stopping.ID: EndReasonOther} {
		if got, _ := store.Get(ctx, id); deref(got.EndReason) != want {
			t.Errorf("%s (%s): end_reason %v, want %s", id, got.State, deref(got.EndReason), want)
		}
	}
}

// PATCH /v1/sessions/{id}/display must return the post-bump revision and an
// envelope byte-identical to a subsequent GET at that same revision.
func TestDisplayPatchMatchesGetAtSameRevision(t *testing.T) {
	t.Parallel()
	pool := testDB(t)
	srv, authSvc, store, _ := newDisplayServer(t, pool, true)
	ctx := context.Background()

	_ = seed(t, pool, 4)
	owner, err := authSvc.Register(ctx, "disprev@test.local", "disprev", "unrelated-pw-11")
	if err != nil {
		t.Fatalf("register owner: %v", err)
	}
	tok := loginTok(t, authSvc, "disprev@test.local", "unrelated-pw-11")
	sid := sessionForUser(t, store, currentSeed(t, pool), owner.ID)

	beforeResp := doJSON(t, "GET", srv.URL+"/v1/sessions/"+sid, tok, nil)
	before := decodeSessionResp(t, beforeResp)

	patchHTTP := doJSON(t, "PATCH", srv.URL+"/v1/sessions/"+sid+"/display", tok,
		map[string]any{"render_width": 640, "render_height": 360, "ui_scale": 1.5})
	if patchHTTP.StatusCode != 202 {
		t.Fatalf("PATCH display: got %d want 202", patchHTTP.StatusCode)
	}
	patchBody := decodeSessionResp(t, patchHTTP)

	getHTTP := doJSON(t, "GET", srv.URL+"/v1/sessions/"+sid, tok, nil)
	if getHTTP.StatusCode != 200 {
		t.Fatalf("GET session: got %d want 200", getHTTP.StatusCode)
	}
	getBody := decodeSessionResp(t, getHTTP)

	if patchBody.Revision <= before.Revision {
		t.Fatalf("PATCH returned pre-bump revision %d (before=%d)", patchBody.Revision, before.Revision)
	}
	if patchBody.Revision != getBody.Revision {
		t.Fatalf("PATCH revision %d != GET revision %d", patchBody.Revision, getBody.Revision)
	}
	pb, _ := json.Marshal(patchBody)
	gb, _ := json.Marshal(getBody)
	if !bytes.Equal(pb, gb) {
		t.Fatalf("PATCH envelope != GET envelope at rev %d:\npatch: %s\nget:   %s", patchBody.Revision, pb, gb)
	}
}

// A terminal session's envelope is pure-row: byte-identical before terminal
// cleanup forgets process-local maps, after cleanup, and after host disconnect.
func TestTerminalEnvelopePureRowAcrossCleanupAndHostDisconnect(t *testing.T) {
	t.Parallel()
	for _, termState := range []State{StateStopped, StateFailed} {
		t.Run(string(termState), func(t *testing.T) {
			store, coord, h, _, s := lifecycleFixture(t)
			ctx := context.Background()
			sess := runningSession(t, store, s)
			coord.AgentReconnected(ctx, s.hostID)

			bootS, capS := 90, 60
			snap := agentws.SessionLifecycleMsg{
				SessionID:       sess.ID,
				Revealed:        true,
				RevealReason:    strptr("app_drawn"),
				AppLaunchState:  strptr("game_running"),
				AppBootTimeoutS: &bootS,
				RevealCapS:      &capS,
			}
			snap.NeedsUser = &struct {
				Reason string `json:"reason"`
			}{"sign_in"}
			coord.AgentLifecycle(ctx, s.hostID, snap)
			coord.noteAppLaunchState(ctx, sess.ID, strptr("client_only"))
			rw, rh, scale := int32(640), int32(360), 1.5
			coord.changeDisplay(sess.ID, func() {
				coord.display.setSize(sess.ID, 1280, 720, sess.Width, sess.Height)
				coord.display.setRender(sess.ID, &rw, &rh, &scale)
			})

			// Move row terminal directly so we can observe the envelope BEFORE
			// afterTerminal forgets the process-local maps.
			termSess, err := store.Transition(ctx, sess.ID, termState, nil, nil)
			if err != nil {
				t.Fatalf("transition to %s: %v", termState, err)
			}

			readBytes := func() []byte {
				_, resp, err := h.lockedSessionResp(ctx, sess.ID)
				if err != nil {
					t.Fatalf("read: %v", err)
				}
				b, err := json.Marshal(resp)
				if err != nil {
					t.Fatalf("marshal: %v", err)
				}
				return b
			}

			beforeCleanup := readBytes()
			coord.afterTerminal(termSess, "agent")
			afterCleanup := readBytes()
			coord.HostDisconnected(ctx, s.hostID)
			afterDisconnect := readBytes()

			if !bytes.Equal(beforeCleanup, afterCleanup) {
				t.Fatalf("terminal envelope changed across cleanup:\nbefore: %s\nafter:  %s", beforeCleanup, afterCleanup)
			}
			if !bytes.Equal(afterCleanup, afterDisconnect) {
				t.Fatalf("terminal envelope changed across host disconnect:\nbefore: %s\nafter:  %s", afterCleanup, afterDisconnect)
			}
		})
	}
}

// A replayed resolution carrying a previous swap's swap_id must never commit or
// roll back a new swap, even before dispatchSwap runs or when unstamped; and
// once dispatchSwap sends a stamped frame, pendingStamped is sticky-true.
func TestLifecycleSwapFencingReplayBeforeDispatch(t *testing.T) {
	t.Parallel()
	store, coord, h, disp, s := lifecycleFixture(t)
	ctx := context.Background()
	sess := runningSession(t, store, s)
	appB := insertApp(t, store.pool, "appB", 512, 1)

	// 1) Swap when lifecycleV1=false (unstamped): a replayed report carrying a
	// different swap_id MUST still be dropped instead of committing/rolling back.
	if _, err := coord.Swap(ctx, sess.ID, appB); err != nil {
		t.Fatalf("swap 1: %v", err)
	}
	swapCmd(t, disp)
	staleID := "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa"
	coord.AgentState(ctx, s.hostID, agentws.SessionStateMsg{
		SessionID: sess.ID, State: "running", Detail: "swap complete",
		SwapID: &staleID, LifecycleV1: true,
	})
	if got := served(t, h, sess.ID); got.Generation != 1 {
		t.Fatalf("stale swap_id committed an unstamped swap: gen=%d", got.Generation)
	}
	coord.AgentState(ctx, s.hostID, agentws.SessionStateMsg{
		SessionID: sess.ID, State: "running", Detail: "swap failed; rolled back: old",
		SwapID: &staleID, LifecycleV1: true,
	})
	if ls := lastSwapOf(t, served(t, h, sess.ID)); ls["outcome"] != "in_progress" {
		t.Fatalf("stale swap_id rolled back an unstamped swap: %v", ls)
	}
	// Resolve swap 1 cleanly so we can start swap 2 on a v1 connection.
	coord.AgentState(ctx, s.hostID, agentws.SessionStateMsg{
		SessionID: sess.ID, State: "running", Detail: "swap complete",
	})
	if got := served(t, h, sess.ID); got.Generation != 2 {
		t.Fatalf("swap 1 did not commit: gen=%d", got.Generation)
	}

	// 2) Swap 2 with lifecycleV1=true: once dispatchSwap sends a stamped command,
	// pendingStamped becomes sticky-true so a later noteStamped(false) cannot clear it.
	disp.mu.Lock()
	disp.lastSwap, disp.lifecycleV1 = nil, true
	disp.mu.Unlock()
	if _, err := coord.Swap(ctx, sess.ID, appB); err != nil {
		t.Fatalf("swap 2: %v", err)
	}
	secondID := swapCmd(t, disp).SwapID
	if !isValidUUID(secondID) {
		t.Fatalf("expected stamped swap_id, got %q", secondID)
	}
	// Sticky-true: a later false must not downgrade it.
	coord.swapper.noteStamped(sess.ID, false)
	coord.AgentState(ctx, s.hostID, agentws.SessionStateMsg{
		SessionID: sess.ID, State: "running", Detail: "swap complete",
	})
	if got := served(t, h, sess.ID); got.Generation != 2 {
		t.Fatalf("unstamped report resolved swap after noteStamped(false): gen=%d", got.Generation)
	}
	coord.AgentState(ctx, s.hostID, agentws.SessionStateMsg{
		SessionID: sess.ID, State: "running", Detail: "swap complete",
		SwapID: &secondID, LifecycleV1: true,
	})
	if got := served(t, h, sess.ID); got.Generation != 3 {
		t.Fatalf("matching swap_id did not commit swap 2: gen=%d", got.Generation)
	}
}

type capabilityDropDispatcher struct {
	*fakeDispatcher
	mu     sync.Mutex
	values []bool
	block  chan struct{}
}

func (d *capabilityDropDispatcher) SupportsSessionLifecycle(string) bool {
	d.mu.Lock()
	if len(d.values) == 0 {
		d.mu.Unlock()
		return false
	}
	v := d.values[0]
	if len(d.values) > 1 {
		d.values = d.values[1:]
	}
	d.mu.Unlock()
	return v
}

func (d *capabilityDropDispatcher) SendWithAck(ctx context.Context, hostID, cmdID string, cmd any) (agentws.AckResult, error) {
	if d.block != nil {
		<-d.block
	}
	return d.fakeDispatcher.SendWithAck(ctx, hostID, cmdID, cmd)
}

// If the agent reconnects without session_lifecycle_v1 between Swap() and
// dispatchSwap sending the command, the command goes out unstamped and the
// legacy agent's unstamped "swap complete" must still commit the swap.
// Replayed reports carrying a different swap_id are still dropped in that window.
func TestLifecycleSwapCapabilityLostBeforeDispatch(t *testing.T) {
	t.Parallel()
	store, coord, h, baseDisp, s := lifecycleFixture(t)
	ctx := context.Background()
	sess := runningSession(t, store, s)
	appB := insertApp(t, store.pool, "appB", 512, 1)

	// Return true on the first capability check (if Swap eagerly checks), then
	// false when dispatchSwap sends the frame.
	block := make(chan struct{})
	dropDisp := &capabilityDropDispatcher{
		fakeDispatcher: baseDisp,
		values:         []bool{true, false},
		block:          block,
	}
	coord.swapper.dispatcher = dropDisp

	if _, err := coord.Swap(ctx, sess.ID, appB); err != nil {
		t.Fatalf("swap: %v", err)
	}
	// While dispatch is blocked: a replayed report with another swap_id must be dropped.
	staleID := "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb"
	coord.AgentState(ctx, s.hostID, agentws.SessionStateMsg{
		SessionID: sess.ID, State: "running", Detail: "swap complete",
		SwapID: &staleID, LifecycleV1: true,
	})
	if got := served(t, h, sess.ID); got.Generation != 1 {
		t.Fatalf("stale swap_id committed before dispatch: gen=%d", got.Generation)
	}
	close(block)

	// Wait for dispatchSwap to finish sending.
	cmd := swapCmd(t, baseDisp)
	if cmd.SwapID != "" {
		// Swap did not eagerly consume `true`, so dispatchSwap got `true` and
		// sent a stamped command. Commit it, then start swap 2 where the
		// downgraded connection returns `false` on dispatchSwap.
		coord.AgentState(ctx, s.hostID, agentws.SessionStateMsg{
			SessionID: sess.ID, State: "running", Detail: "swap complete",
			SwapID: &cmd.SwapID, LifecycleV1: true,
		})
		if got := served(t, h, sess.ID); got.Generation != 2 {
			t.Fatalf("first swap did not commit: gen=%d", got.Generation)
		}
		baseDisp.mu.Lock()
		baseDisp.lastSwap = nil
		baseDisp.mu.Unlock()
		if _, err := coord.Swap(ctx, sess.ID, appB); err != nil {
			t.Fatalf("second swap: %v", err)
		}
		cmd = swapCmd(t, baseDisp)
		if cmd.SwapID != "" {
			t.Fatalf("expected unstamped command after capability loss, got swap_id=%q", cmd.SwapID)
		}
		// Legacy agent sends unstamped "swap complete": must commit!
		coord.AgentState(ctx, s.hostID, agentws.SessionStateMsg{
			SessionID: sess.ID, State: "running", Detail: "swap complete",
		})
		if got := served(t, h, sess.ID); got.Generation != 3 {
			t.Fatalf("unstamped swap complete was dropped after unstamped dispatch: gen=%d", got.Generation)
		}
		return
	}
	// Command went out unstamped: legacy agent's unstamped "swap complete" must commit.
	coord.AgentState(ctx, s.hostID, agentws.SessionStateMsg{
		SessionID: sess.ID, State: "running", Detail: "swap complete",
	})
	if got := served(t, h, sess.ID); got.Generation != 2 {
		t.Fatalf("unstamped swap complete was dropped after capability lost before dispatch: gen=%d", got.Generation)
	}
}

// reveal_deadline_at starts only when a play session reaches running, never at
// INSERT or for parked sessions.
func TestRevealDeadlineStartsOnRunningNotInsert(t *testing.T) {
	t.Parallel()
	store, _, _, _, s := lifecycleFixture(t)
	ctx := context.Background()

	sess, err := store.ScheduleAndCreate(ctx, launchParams(s))
	if err != nil {
		t.Fatalf("schedule: %v", err)
	}
	if sess.RevealDeadlineAt != nil {
		t.Fatalf("assigned session already has reveal_deadline_at=%v", *sess.RevealDeadlineAt)
	}
	sess, err = store.Transition(ctx, sess.ID, StateStarting, nil, nil)
	if err != nil {
		t.Fatalf("starting: %v", err)
	}
	if sess.RevealDeadlineAt != nil {
		t.Fatalf("starting session already has reveal_deadline_at=%v", *sess.RevealDeadlineAt)
	}
	sess, err = store.Transition(ctx, sess.ID, StateRunning, nil, nil)
	if err != nil {
		t.Fatalf("running: %v", err)
	}
	if sess.RevealDeadlineAt == nil {
		t.Fatal("running play session missing reveal_deadline_at")
	}

	// A parked session transitioning to running never gets a reveal deadline.
	if _, err := store.Transition(ctx, sess.ID, StateStopped, nil, nil); err != nil {
		t.Fatalf("stop play: %v", err)
	}
	var parkedID string
	must(t, store.pool.QueryRow(ctx, `INSERT INTO sessions
		(user_id, app_id, host_id, gpu_id, state, width, height, fps, bitrate_kbps, kind, parked_until)
		VALUES ($1::uuid, $2::uuid, $3::uuid, $4::uuid, 'assigned', 1280, 720, 60, 6000, 'parked', now() + interval '5 minutes')
		RETURNING id::text`, s.userID, s.appID, s.hostID, s.gpuID).Scan(&parkedID))
	parked, err := store.Get(ctx, parkedID)
	if err != nil {
		t.Fatalf("get parked: %v", err)
	}
	if parked.RevealDeadlineAt != nil {
		t.Fatalf("assigned parked session has reveal_deadline_at=%v", *parked.RevealDeadlineAt)
	}
	parked, err = store.Transition(ctx, parked.ID, StateRunning, nil, nil)
	if err != nil {
		t.Fatalf("running parked: %v", err)
	}
	if parked.RevealDeadlineAt != nil {
		t.Fatalf("running parked session has reveal_deadline_at=%v", *parked.RevealDeadlineAt)
	}
}

// When the generation's agent_lifecycle snapshot already revealed the session,
// passing reveal_deadline_at must not write reveal_reason='deadline' or bump revision.
func TestRevealDeadlineSkipsAlreadyRevealedSnapshot(t *testing.T) {
	t.Parallel()
	store, coord, h, _, s := lifecycleFixture(t)
	ctx := context.Background()
	sess := runningSession(t, store, s)
	coord.AgentReconnected(ctx, s.hostID)
	coord.AgentLifecycle(ctx, s.hostID, agentws.SessionLifecycleMsg{
		SessionID:    sess.ID,
		Revealed:     true,
		RevealReason: strptr("app_drawn"),
	})
	must(t, exec(t, store.pool, `UPDATE sessions SET reveal_deadline_at = now() - interval '1 second' WHERE id = $1::uuid`, sess.ID))
	before, err := store.Get(ctx, sess.ID)
	if err != nil {
		t.Fatalf("get before: %v", err)
	}
	got := served(t, h, sess.ID)
	if !got.ReadyToReveal || deref(got.RevealReason) != "app_drawn" {
		t.Fatalf("unexpected reveal state: %+v", got)
	}
	after, err := store.Get(ctx, sess.ID)
	if err != nil {
		t.Fatalf("get after: %v", err)
	}
	if after.RevealReason != nil {
		t.Fatalf("latch wrote reveal_reason=%q on an already-revealed snapshot", *after.RevealReason)
	}
	if after.Revision != before.Revision {
		t.Fatalf("latch bumped revision %d -> %d on an already-revealed snapshot", before.Revision, after.Revision)
	}
}

// BumpRevisions only rewrites non-terminal sessions; terminal envelopes are pure-row.
func TestBumpRevisionsSkipsTerminalRows(t *testing.T) {
	t.Parallel()
	store, coord, _, _, s := lifecycleFixture(t)
	ctx := context.Background()

	run := runningSession(t, store, s)
	stopping := runningSession(t, store, s)
	stopping, err := store.Transition(ctx, stopping.ID, StateStopping, nil, nil)
	if err != nil {
		t.Fatalf("stopping: %v", err)
	}
	stopped := runningSession(t, store, s)
	stopped, err = store.Transition(ctx, stopped.ID, StateStopped, nil, nil)
	if err != nil {
		t.Fatalf("stopped: %v", err)
	}
	failed := runningSession(t, store, s)
	failed, err = store.Transition(ctx, failed.ID, StateFailed, nil, nil)
	if err != nil {
		t.Fatalf("failed: %v", err)
	}

	if err := coord.BumpRevisions(ctx); err != nil {
		t.Fatalf("BumpRevisions: %v", err)
	}

	for _, tc := range []struct {
		name      string
		id        string
		beforeRev int64
		wantBump  bool
	}{
		{"running", run.ID, run.Revision, true},
		{"stopping", stopping.ID, stopping.Revision, true},
		{"stopped", stopped.ID, stopped.Revision, false},
		{"failed", failed.ID, failed.Revision, false},
	} {
		got, err := store.Get(ctx, tc.id)
		if err != nil {
			t.Fatalf("get %s: %v", tc.name, err)
		}
		bumped := got.Revision > tc.beforeRev
		if bumped != tc.wantBump {
			t.Errorf("%s: rev %d -> %d (bumped=%v, want %v)", tc.name, tc.beforeRev, got.Revision, bumped, tc.wantBump)
		}
	}
}

// A slow write on session A never blocks a read on session B (even on the same
// host), and a slow host write on host 1 never blocks a read on host 2.
func TestLifecycleLockPerSessionAndPerHostIsolation(t *testing.T) {
	t.Parallel()
	store, coord, h, _, s1Seed := lifecycleFixture(t)
	ctx := context.Background()

	s1 := runningSession(t, store, s1Seed)
	s2 := runningSession(t, store, s1Seed)

	var host2, gpu2 string
	must(t, store.pool.QueryRow(ctx, `INSERT INTO hosts (node_name, status, capacity_detection)
		VALUES ('host-2','online','ok') RETURNING id::text`).Scan(&host2))
	must(t, store.pool.QueryRow(ctx, `INSERT INTO gpus (host_id, index, vram_mb_total, encode_slots_total)
		VALUES ($1, 0, 16384, 4) RETURNING id::text`, host2).Scan(&gpu2))
	var s3ID string
	must(t, store.pool.QueryRow(ctx, `INSERT INTO sessions
		(user_id, app_id, host_id, gpu_id, state, width, height, fps, bitrate_kbps)
		VALUES ($1::uuid, $2::uuid, $3::uuid, $4::uuid, 'running', 1280, 720, 60, 6000)
		RETURNING id::text`, s1Seed.userID, s1Seed.appID, host2, gpu2).Scan(&s3ID))

	// Warm the host cache on s2 and s3.
	if _, _, err := h.lockedSessionResp(ctx, s2.ID); err != nil {
		t.Fatalf("warm s2: %v", err)
	}
	if _, _, err := h.lockedSessionResp(ctx, s3ID); err != nil {
		t.Fatalf("warm s3: %v", err)
	}

	// 1. Hold s1's write lock: reading s2 on the same host must not block.
	unlockS1 := coord.life.sessLocks.lock(s1.ID)
	done := make(chan error, 1)
	go func() {
		_, _, err := h.lockedSessionResp(ctx, s2.ID)
		done <- err
	}()
	select {
	case err := <-done:
		if err != nil {
			unlockS1()
			t.Fatalf("read s2 while s1 locked: %v", err)
		}
	case <-time.After(time.Second):
		unlockS1()
		t.Fatal("read s2 blocked on s1's session lock")
	}
	unlockS1()

	// 2. Hold host1's write lock: reading s3 on host2 must not block.
	unlockH1 := coord.life.hostLocks.lock(s1Seed.hostID)
	done = make(chan error, 1)
	go func() {
		_, _, err := h.lockedSessionResp(ctx, s3ID)
		done <- err
	}()
	select {
	case err := <-done:
		if err != nil {
			unlockH1()
			t.Fatalf("read s3 on host2 while host1 locked: %v", err)
		}
	case <-time.After(time.Second):
		unlockH1()
		t.Fatal("read s3 on host2 blocked on host1's host lock")
	}
	unlockH1()

	// 3. Refcounted lock maps must be empty once all locks are released.
	coord.life.sessLocks.mu.Lock()
	sessEntries := len(coord.life.sessLocks.entries)
	coord.life.sessLocks.mu.Unlock()
	if sessEntries != 0 {
		t.Fatalf("sessLocks leaked %d entries", sessEntries)
	}
}

// Under concurrent writers (display, app_launch_state, host up/down, agent
// lifecycle) and readers, one revision never serves two different envelopes.
func TestLifecycleLockRevisionInvariantUnderConcurrency(t *testing.T) {
	t.Parallel()
	store, coord, h, _, s := lifecycleFixture(t)
	ctx := context.Background()
	sess := runningSession(t, store, s)
	coord.setHostUp(ctx, s.hostID, true)

	var seenMu sync.Mutex
	seen := map[int64]string{}
	var invariantErr error
	record := func(resp sessionResp) {
		b, err := json.Marshal(resp)
		if err != nil {
			return
		}
		seenMu.Lock()
		defer seenMu.Unlock()
		if prev, ok := seen[resp.Revision]; ok && prev != string(b) && invariantErr == nil {
			invariantErr = errors.New("revision " + string(b) + " != " + prev)
		}
		seen[resp.Revision] = string(b)
	}

	stop := make(chan struct{})
	var wg sync.WaitGroup
	// 4 concurrent readers.
	for i := 0; i < 4; i++ {
		wg.Add(1)
		go func() {
			defer wg.Done()
			for {
				select {
				case <-stop:
					return
				default:
				}
				if _, resp, err := h.lockedSessionResp(ctx, sess.ID); err == nil {
					record(resp)
				}
			}
		}()
	}
	// Concurrent display writer.
	wg.Add(1)
	go func() {
		defer wg.Done()
		for i := 0; i < 15; i++ {
			rw := int32(640 + (i%2)*320)
			rh := int32(360 + (i%2)*180)
			coord.changeDisplay(sess.ID, func() {
				coord.display.setRender(sess.ID, &rw, &rh, nil)
			})
		}
	}()
	// Concurrent app_launch_state writer.
	wg.Add(1)
	go func() {
		defer wg.Done()
		states := []string{"starting", "client_only", "game_running"}
		for i := 0; i < 15; i++ {
			st := states[i%len(states)]
			coord.noteAppLaunchState(ctx, sess.ID, &st)
		}
	}()
	// Concurrent host connect/disconnect + lifecycle snapshot writer.
	wg.Add(1)
	go func() {
		defer wg.Done()
		for i := 0; i < 10; i++ {
			coord.setHostUp(ctx, s.hostID, i%2 == 0)
			if i%2 == 0 {
				coord.AgentLifecycle(ctx, s.hostID, agentws.SessionLifecycleMsg{
					SessionID: sess.ID, Revealed: i >= 4, RevealReason: strptr("app_drawn"),
				})
			}
		}
	}()

	time.Sleep(300 * time.Millisecond)
	close(stop)
	wg.Wait()

	if invariantErr != nil {
		t.Fatalf("revision invariant violated under concurrency: %v", invariantErr)
	}
}

// Terminal cleanup must serialize against readers caching sessHost under the
// per-session lock, and terminal reads must never populate sessHost.
func TestLifecycleSetCachedHostDoesNotLeakAfterTerminalCleanup(t *testing.T) {
	t.Parallel()
	store, coord, h, _, s := lifecycleFixture(t)
	ctx := context.Background()
	sess := runningSession(t, store, s)
	key := strings.ToLower(sess.ID)

	// Hold the per-session read lock (as readSessionLifecycle does while reading
	// and caching the host for a live session). forgetAppLaunchState must wait
	// for the session lock so it cannot run before the reader finishes caching.
	unlockRead := coord.life.sessLocks.rlock(key)
	coord.life.setCachedHost(key, strings.ToLower(s.hostID))

	cleaned := make(chan struct{})
	go func() {
		coord.forgetAppLaunchState(sess.ID)
		close(cleaned)
	}()

	select {
	case <-cleaned:
		unlockRead()
		t.Fatal("forgetAppLaunchState did not wait for per-session read lock; a concurrent reader could leak sessHost")
	case <-time.After(50 * time.Millisecond):
		// Good: cleanup is blocked on the session lock.
	}
	unlockRead()
	select {
	case <-cleaned:
	case <-time.After(time.Second):
		t.Fatal("forgetAppLaunchState did not complete after read lock released")
	}
	if _, ok := coord.life.cachedHost(key); ok {
		t.Fatal("sessHost entry survived forgetAppLaunchState")
	}

	// Transition to terminal and read again: must never repopulate sessHost.
	if _, err := store.Transition(ctx, sess.ID, StateStopped, nil, nil); err != nil {
		t.Fatalf("stop: %v", err)
	}
	coord.forgetAppLaunchState(sess.ID)
	_ = served(t, h, sess.ID)
	if _, ok := coord.life.cachedHost(key); ok {
		t.Fatal("reading a terminal session populated sessHost")
	}
}
