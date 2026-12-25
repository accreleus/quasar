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

// repark ends play by its game's exit and returns the park that adopts it, once its assign is sent.
func (f *warmFixture) repark(t *testing.T, play string) string {
	t.Helper()
	f.coord.AgentState(context.Background(), f.hostID, heldStop(play))
	again := f.parkedID(t)
	if again == "" {
		t.Fatal("no park on exit")
	}
	f.disp.assignFor(t, again)
	f.disp.waitFor(t, "start")
	return again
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
	// The re-park may have been built fresh with the tool; a second take-over then runs it, though
	// neither its copied names nor its own assign has it.
	t.Run("a take-over of a park that is itself not known", func(t *testing.T) {
		f, _, play, later := takeOver(t, false)
		f.runs(t, play)
		again := f.repark(t, play)
		f.runs(t, again)
		must(t, exec(t, f.pool, `UPDATE compat_tools SET enabled = false WHERE steam_name = $1`, later))
		res, err := f.coord.LaunchByProfile(ctx, f.userID, LaunchParams{AppID: f.steam, DeviceID: f.deviceID, Mic: true})
		must(t, err)
		second := res.Session.ID
		if a := f.disp.assignFor(t, second); a.AdoptSessionID != again || a.CompatTools == nil || slices.Contains(a.CompatTools.Mount, later) {
			t.Fatalf("assign adopts %q with %+v, want %s without %s", a.AdoptSessionID, a.CompatTools, again, later)
		}
		f.disp.waitFor(t, "start")
		f.runs(t, second)
		cs, tool, stopped := f.remover(t, later)
		_, err = cs.ForceRemove(ctx, "", tool)
		must(t, err)
		if len(*stopped) != 0 || !f.removalPending(t, tool) {
			t.Fatalf("stopped %v, pending %v; want nothing stopped and the removal left pending", *stopped, f.removalPending(t, tool))
		}
		f.proof(play)
		must(t, cs.StopHolders(ctx))
		if !slices.Equal(*stopped, []string{second}) {
			t.Errorf("stopped %v after the proof, want the second take-over %s", *stopped, second)
		}
	})
	// A park would be younger than the mark, which would clear with the tool still mounted.
	t.Run("it does not park once the tool is being removed", func(t *testing.T) {
		f, _, play, later := takeOver(t, false)
		f.runs(t, play)
		cs, tool, _ := f.remover(t, later)
		_, err := cs.ForceRemove(ctx, "", tool)
		must(t, err)
		f.coord.AgentState(ctx, f.hostID, heldStop(play))
		if got := f.parkedID(t); got != "" {
			t.Errorf("the session parked as %s", got)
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
	before := f.disp.stopsFor(k)
	f.coord.ReconcilePendingHomesAtRegister(ctx, f.hostID, warmEpoch{f.disp})
	if after := f.disp.stopsFor(k); after <= before {
		t.Fatalf("the register scan did not ask for the parked id: %d stops before, %d after", before, after)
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
	game := func(t *testing.T, f *warmFixture) LaunchApp {
		t.Helper()
		app, err := f.store.GetLaunchApp(ctx, seedTile(t, f.pool, f.steam, "Hades", compatGameID))
		must(t, err)
		return app
	}
	var refused *CompatToolRejection
	t.Run("built fresh", func(t *testing.T) {
		f, k, play, _ := takeOver(t, false)
		f.proof(k)
		f.runs(t, play)
		if err := compatToolNotMounted(ctx, f.pool, play, game(t, f)); !errors.As(err, &refused) {
			t.Errorf("swap check = %v, want the refusal", err)
		}
	})
	t.Run("not known yet", func(t *testing.T) {
		f, _, play, _ := takeOver(t, false)
		f.runs(t, play)
		if err := compatToolNotMounted(ctx, f.pool, play, game(t, f)); !errors.As(err, &refused) {
			t.Errorf("swap check = %v, want the refusal", err)
		}
	})
	t.Run("in both lists", func(t *testing.T) {
		f, k, play, _ := takeOver(t, true)
		app := game(t, f)
		f.runs(t, play)
		if err := compatToolNotMounted(ctx, f.pool, play, app); err != nil {
			t.Errorf("swap check while not known = %v, want it admitted", err)
		}
		f.proof(k)
		if err := compatToolNotMounted(ctx, f.pool, play, app); err != nil {
			t.Errorf("swap check once built fresh = %v, want it admitted", err)
		}
	})
}

func TestAReparkOfAFreshBuildNamesWhatItMounts(t *testing.T) {
	ctx := context.Background()
	t.Run("proof before the park", func(t *testing.T) {
		f, k, play, later := takeOver(t, false)
		f.proof(k)
		f.runs(t, play)
		f.wantNames(t, "of the re-park", f.repark(t, play), later)
	})
	t.Run("proof after the park", func(t *testing.T) {
		f, k, play, later := takeOver(t, false)
		f.runs(t, play)
		again := f.repark(t, play)
		f.proof(k)
		f.wantNames(t, "of the re-park", again, later)
	})
	t.Run("proof that failed to apply", func(t *testing.T) {
		f, k, play, later := takeOver(t, false)
		canceled, cancel := context.WithCancel(ctx)
		cancel()
		f.coord.AgentState(canceled, f.hostID, agentws.SessionStateMsg{SessionID: k, State: "stopped", HomeCleanupQualified: true})
		f.runs(t, play)
		f.wantNames(t, "of the re-park", f.repark(t, play), later)
	})
	// The re-park may itself have been built fresh, so a claim needs the tool in both lists.
	t.Run("claimed before any proof", func(t *testing.T) {
		f, _, play, _ := takeOver(t, false)
		f.runs(t, play)
		again := f.repark(t, play)
		f.running(t, again)
		if !claimMissesTool(t, f, again) {
			t.Errorf("a claim for a game mapped to %s passes on a park whose assign did not carry it", geName)
		}
	})
	// Before its assign is recorded a warming park is not known to lack the tool: the claim waits.
	t.Run("claimed before its assign is recorded", func(t *testing.T) {
		f, _, play, _ := takeOver(t, false)
		f.runs(t, play)
		again := f.repark(t, play)
		must(t, exec(t, f.pool, `UPDATE sessions SET state = 'assigned', compat_tool_names_sent = NULL,
			compat_mapping_revision_sent = NULL WHERE id = $1::uuid`, again))
		if claimMissesTool(t, f, again) {
			t.Error("a claim on a warming park with no assign recorded fails check 6, want it left to finish")
		}
	})
}

// claimMissesTool runs claim check 6 on the park for a game mapped to geName.
func claimMissesTool(t *testing.T, f *warmFixture, parked string) bool {
	t.Helper()
	ctx := context.Background()
	p := CreateParams{AppID: seedTile(t, f.pool, f.steam, "Hades", compatGameID), claim: &parkedClaim{id: parked}}
	tx, err := f.pool.Begin(ctx)
	must(t, err)
	defer tx.Rollback(ctx) //nolint:errcheck
	missing, err := claimToolMissing(ctx, tx, p)
	must(t, err)
	return missing
}

// What the assign carried is on the row, so a control plane that restarts before the proof still
// learns the right names.
func TestAFreshBuildsNamesSurviveARestartBeforeTheProof(t *testing.T) {
	f, k, play, later := takeOver(t, false)
	ctx := context.Background()
	f.store, f.disp = NewStore(f.pool), newWarmDispatcher(true)
	f.coord = newTestCoordinator(t, f.store, f.disp, testLogger(), WithHomeProvider(storage.NewLocal(f.pool, testHomeRoot)))
	f.wantNames(t, "before the proof", play, geName)
	must(t, exec(t, f.pool, `UPDATE sessions SET compat_mapping_revision = 0 WHERE id = $1::uuid`, play))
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
