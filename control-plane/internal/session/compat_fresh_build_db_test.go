package session

// compat_fresh_build_db_test.go: the compat tools a take-over's row names once its agent declined
// the adoption and built the session fresh from the assign (#1911).
// Semantics: control-api.md §Compatibility tools, "Usable" and "Placement".

import (
	"context"
	"errors"
	"slices"
	"testing"

	"github.com/accreleus/quasar/control-plane/internal/agentws"
	"github.com/accreleus/quasar/control-plane/internal/compat"
	"github.com/accreleus/quasar/control-plane/internal/storage"
)

// takeOver claims a parked Steam that mounted only geName, on a host that installed later after
// the park. The assign carries later, and geName too when the host still has it.
func takeOver(t *testing.T, hostKeepsGE bool) (f *warmFixture, k, play, later string) {
	t.Helper()
	f = compatFixture(t, true)
	later = installGE(t, f)
	seedGETool(t, f.pool)
	if hostKeepsGE {
		hostHasTool(t, f.pool, f.hostID, true)
	}
	k = parkedMountedWith(t, f, geName)
	res, err := f.coord.LaunchByProfile(context.Background(), f.userID,
		LaunchParams{AppID: f.steam, DeviceID: f.deviceID, Mic: true})
	if err != nil {
		t.Fatalf("claim: %v", err)
	}
	play = res.Session.ID
	a := f.disp.assignFor(t, play)
	if a.AdoptSessionID != k || a.CompatTools == nil || !slices.Contains(a.CompatTools.Mount, later) ||
		slices.Contains(a.CompatTools.Mount, geName) != hostKeepsGE {
		t.Fatalf("assign adopts %q with %+v, want %s, %s mounted, and %s: %v", a.AdoptSessionID, a.CompatTools, k, later, geName, hostKeepsGE)
	}
	f.disp.waitFor(t, "start")
	return f, k, play, later
}

// runs is the play's first report, which moves the hold to it, and then running.
func (f *warmFixture) runs(t *testing.T, id string) {
	t.Helper()
	f.coord.AgentState(context.Background(), f.hostID, agentws.SessionStateMsg{SessionID: id, State: "starting"})
	f.running(t, id)
}

func (f *warmFixture) wantNames(t *testing.T, when, id string, want ...string) {
	t.Helper()
	if got := recordedNames(t, f, id); !slices.Equal(got, want) {
		t.Errorf("compat_tool_names %s = %v, want %v", when, got, want)
	}
}

// remover is a compat store whose force-remove records what it stops, and the id of a tool.
func (f *warmFixture) remover(t *testing.T, steamName string) (cs *compat.Store, toolID string, stopped *[]string) {
	t.Helper()
	stopped = new([]string)
	cs = compat.NewStore(f.pool)
	cs.Superseder = f.coord.SupersedeParked
	cs.Stopper = func(_ context.Context, id string) error { *stopped = append(*stopped, id); return nil }
	must(t, f.pool.QueryRow(context.Background(), `SELECT id::text FROM compat_tools WHERE steam_name = $1`, steamName).Scan(&toolID))
	return cs, toolID, stopped
}

func (f *warmFixture) removalPending(t *testing.T, toolID string) bool {
	t.Helper()
	var pending bool
	must(t, f.pool.QueryRow(context.Background(),
		`SELECT force_remove_pending_at IS NOT NULL FROM compat_tools WHERE id = $1::uuid`, toolID).Scan(&pending))
	return pending
}

func TestAForceRemoveStopsATakeOverThatWasBuiltFreshWithTheTool(t *testing.T) {
	ctx := context.Background()
	t.Run("removed once the fresh build is known", func(t *testing.T) {
		f, k, play, later := takeOver(t, false)
		f.proof(k)
		f.runs(t, play)
		cs, tool, stopped := f.remover(t, later)
		_, err := cs.ForceRemove(ctx, "", tool)
		must(t, err)
		if !slices.Equal(*stopped, []string{play}) {
			t.Errorf("stopped %v, want the fresh build %s", *stopped, play)
		}
	})
	// The agent held nothing to adopt, so the play's reports come before the parked id's proof.
	t.Run("removed before it is known", func(t *testing.T) {
		f, k, play, later := takeOver(t, false)
		f.runs(t, play)
		cs, tool, stopped := f.remover(t, later)
		_, err := cs.ForceRemove(ctx, "", tool)
		must(t, err)
		if len(*stopped) != 0 || !f.removalPending(t, tool) {
			t.Fatalf("stopped %v, pending %v; want nothing stopped and the removal left pending", *stopped, f.removalPending(t, tool))
		}
		f.proof(k)
		must(t, cs.StopHolders(ctx))
		if !slices.Equal(*stopped, []string{play}) {
			t.Errorf("stopped %v after the proof, want the fresh build %s", *stopped, play)
		}
	})
}

// An adoption that took place mounts what the parked Steam mounted, for its whole life and in the
// next park; a removal of a tool only its assign named waits for its end and never stops it.
func TestASuccessfulAdoptionKeepsTheCopiedNames(t *testing.T) {
	f, k, play, later := takeOver(t, false)
	ctx := context.Background()
	f.runs(t, play)
	// The register scan asks for the parked id; an adopted id is answered with an ack alone.
	f.coord.ReconcilePendingHomesAtRegister(ctx, f.hostID, warmEpoch{f.disp})
	if f.disp.stopsFor(k) == 0 {
		t.Fatal("the parked id was never asked for")
	}
	f.wantNames(t, "of an adopted session", play, geName)

	cs, tool, stopped := f.remover(t, later)
	_, err := cs.ForceRemove(ctx, "", tool)
	must(t, err)
	must(t, cs.StopHolders(ctx))
	if len(*stopped) != 0 {
		t.Errorf("stopped %v, but the adopted Steam never mounted %s", *stopped, later)
	}
	f.ended(t, play)
	must(t, cs.StopHolders(ctx))
	if f.removalPending(t, tool) {
		t.Error("the removal is still pending after the session ended")
	}
}

func TestASwapIntoAGameWhoseToolAFreshBuildLacksIsRefused(t *testing.T) {
	ctx := context.Background()
	check := func(t *testing.T, f *warmFixture, play string) error {
		t.Helper()
		app, err := f.store.GetLaunchApp(ctx, seedTile(t, f.pool, f.steam, "Hades", compatGameID))
		must(t, err)
		return compatToolNotMounted(ctx, f.pool, play, app)
	}
	var refused *CompatToolRejection
	t.Run("built fresh", func(t *testing.T) {
		f, k, play, _ := takeOver(t, false)
		f.proof(k)
		f.runs(t, play)
		if err := check(t, f, play); !errors.As(err, &refused) {
			t.Errorf("swap check = %v, want the refusal", err)
		}
	})
	t.Run("not known yet", func(t *testing.T) {
		f, _, play, _ := takeOver(t, false)
		f.runs(t, play)
		if err := check(t, f, play); !errors.As(err, &refused) {
			t.Errorf("swap check = %v, want the refusal", err)
		}
	})
	t.Run("in both lists", func(t *testing.T) {
		f, k, play, _ := takeOver(t, true)
		f.runs(t, play)
		if err := check(t, f, play); err != nil {
			t.Errorf("swap check while not known = %v, want it admitted", err)
		}
		f.proof(k)
		if err := check(t, f, play); err != nil {
			t.Errorf("swap check once built fresh = %v, want it admitted", err)
		}
	})
}

func TestAReparkOfAFreshBuildNamesWhatItMounts(t *testing.T) {
	ctx := context.Background()
	repark := func(t *testing.T, f *warmFixture, play string) string {
		t.Helper()
		f.coord.AgentState(ctx, f.hostID, heldStop(play))
		again := f.parkedID(t)
		if again == "" {
			t.Fatal("no park on exit")
		}
		f.disp.assignFor(t, again)
		return again
	}
	t.Run("proof before the park", func(t *testing.T) {
		f, k, play, later := takeOver(t, false)
		f.proof(k)
		f.runs(t, play)
		f.wantNames(t, "of the re-park", repark(t, f, play), later)
	})
	t.Run("proof after the park", func(t *testing.T) {
		f, k, play, later := takeOver(t, false)
		f.runs(t, play)
		again := repark(t, f, play)
		f.proof(k)
		f.wantNames(t, "of the re-park", again, later)
	})
	t.Run("proof that failed to apply", func(t *testing.T) {
		f, k, play, later := takeOver(t, false)
		canceled, cancel := context.WithCancel(ctx)
		cancel()
		f.coord.AgentState(canceled, f.hostID, agentws.SessionStateMsg{SessionID: k, State: "stopped", HomeCleanupQualified: true})
		f.runs(t, play)
		f.wantNames(t, "of the re-park", repark(t, f, play), later)
	})
	// The re-park may itself have been built fresh, so a claim needs the tool in both lists.
	t.Run("claimed before any proof", func(t *testing.T) {
		f, _, play, _ := takeOver(t, false)
		f.runs(t, play)
		again := repark(t, f, play)
		f.running(t, again)
		p := CreateParams{AppID: seedTile(t, f.pool, f.steam, "Hades", compatGameID), claim: &parkedClaim{id: again}}
		tx, err := f.pool.Begin(ctx)
		must(t, err)
		defer tx.Rollback(ctx) //nolint:errcheck
		missing, err := claimToolMissing(ctx, tx, p)
		must(t, err)
		if !missing {
			t.Errorf("a claim for a game mapped to %s passes on a park whose assign did not carry it", geName)
		}
	})
}

// What the assign carried is on the row, so a control plane that restarts before the proof still
// learns the right names.
func TestAFreshBuildsNamesSurviveARestartBeforeTheProof(t *testing.T) {
	f, k, play, later := takeOver(t, false)
	ctx := context.Background()
	f.store, f.disp = NewStore(f.pool), newWarmDispatcher(true)
	f.coord = newTestCoordinator(t, f.store, f.disp, testLogger(), WithHomeProvider(storage.NewLocal(f.pool, testHomeRoot)))
	f.wantNames(t, "before the proof", play, geName)
	f.proof(k)
	f.wantNames(t, "after the proof", play, later)
	var same bool
	must(t, f.pool.QueryRow(ctx, `SELECT adopt_session_id IS NULL AND compat_mapping_revision = compat_mapping_revision_sent
		FROM sessions WHERE id = $1::uuid`, play).Scan(&same))
	if !same {
		t.Error("the row still adopts, or kept the parked session's mapping revision")
	}
}

// The parked Steam died between the claim and the assign: the row adopts nothing any more, so the
// assign writes the names itself.
func TestAProofBeforeTheAssignLeavesTheNamesToTheAssign(t *testing.T) {
	f := newWarmFixture(t, 4)
	sess, k, spec := claimedLaunch(t, f, "504230")
	must(t, exec(t, f.pool, `UPDATE sessions SET compat_tool_names = ARRAY['GE-Proton9-1'] WHERE id = $1::uuid`, sess.ID))
	f.proof(k)
	f.coord.dispatchAssignStart(sess, spec, nil)
	f.disp.assignFor(t, sess.ID)
	f.wantNames(t, "after the assign", sess.ID, geName)
}
