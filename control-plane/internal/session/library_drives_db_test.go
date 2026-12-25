package session

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"net/http"
	"net/http/httptest"
	"slices"
	"strings"
	"testing"
	"time"

	"github.com/accreleus/quasar/control-plane/internal/agentws"
	"github.com/accreleus/quasar/control-plane/internal/httpx"
)

// Library drives, session half (control-api.md §Library drives). Each test names the
// reversion that turns it red.

const driveRoot, driveMount = "/mnt/games", "/games"

// seedDrive declares an enabled drive on the fixture's Steam app, assigned to everyone, as
// the admin routes would leave it.
func seedDrive(t *testing.T, f *warmFixture) string {
	t.Helper()
	var id string
	must(t, f.pool.QueryRow(context.Background(), `INSERT INTO library_drives
		(name, app_id, host_id, host_path, container_path)
		VALUES ('Games', $1::uuid, $2::uuid, $3, $4) RETURNING id::text`,
		f.steam, f.hostID, driveRoot, driveMount).Scan(&id))
	must(t, exec(t, f.pool, `INSERT INTO library_drive_assignments (drive_id, subject_type)
		VALUES ($1::uuid, 'all')`, id))
	// Another package's reset deletes apps before hosts, which a live drive's CHECK refuses.
	t.Cleanup(func() { _, _ = f.pool.Exec(context.Background(), `DELETE FROM library_drives`) })
	return id
}

// newDriveFixture is the warm fixture with a connection that supports drives and one drive.
func newDriveFixture(t *testing.T) (*warmFixture, string) {
	t.Helper()
	f := newWarmFixture(t, 8)
	f.disp.setDrives(true, true)
	return f, seedDrive(t, f)
}

func (f *warmFixture) driveSetOf(t *testing.T, sessionID string) []agentws.LibraryDriveBind {
	t.Helper()
	set, err := f.store.driveSet(context.Background(), sessionID)
	if err != nil {
		t.Fatalf("read scheduled set of %s: %v", sessionID, err)
	}
	return set
}

type folderRow struct {
	Folder          string
	Bound, Detached bool
}

// foldersOf is the user's folder records on a drive, oldest first.
func (f *warmFixture) foldersOf(t *testing.T, drive string) []folderRow {
	t.Helper()
	rows, err := f.pool.Query(context.Background(), `SELECT folder::text, bound_at IS NOT NULL, detached_at IS NOT NULL
		FROM library_drive_folders WHERE drive_id = $1::uuid AND user_id = $2::uuid
		ORDER BY created_at, folder`, drive, f.userID)
	must(t, err)
	defer rows.Close()
	var out []folderRow
	for rows.Next() {
		var r folderRow
		must(t, rows.Scan(&r.Folder, &r.Bound, &r.Detached))
		out = append(out, r)
	}
	must(t, rows.Err())
	return out
}

func (f *warmFixture) clearHolds(t *testing.T) {
	t.Helper()
	must(t, exec(t, f.pool, `UPDATE managed_home_claims SET pending_home_session_id = NULL,
		pending_home_token = NULL, pending_home_started_at = NULL`))
}

// sent counts the commands of one kind recorded for a session.
func (f *warmFixture) sent(kind, sessionID string) int {
	f.disp.mu.Lock()
	defer f.disp.mu.Unlock()
	n := 0
	switch kind {
	case "assign":
		for _, c := range f.disp.assigns {
			if c.SessionID == sessionID {
				n++
			}
		}
	case "start":
		for _, c := range f.disp.starts {
			if c.SessionID == sessionID {
				n++
			}
		}
	case "swap":
		for _, c := range f.disp.swaps {
			if c.SessionID == sessionID {
				n++
			}
		}
	}
	return n
}

func (f *warmFixture) lastSwap(t *testing.T) agentws.SessionSwapAppCmd {
	t.Helper()
	f.disp.mu.Lock()
	defer f.disp.mu.Unlock()
	if len(f.disp.swaps) == 0 {
		t.Fatal("no swap was dispatched")
	}
	return f.disp.swaps[len(f.disp.swaps)-1]
}

func (f *warmFixture) get(t *testing.T, id string) Session {
	t.Helper()
	sess, err := f.store.Get(context.Background(), id)
	if err != nil {
		t.Fatalf("get %s: %v", id, err)
	}
	return sess
}

func hasDriveFields(t *testing.T, cmd any) bool {
	t.Helper()
	wire, err := json.Marshal(cmd)
	must(t, err)
	return bytes.Contains(wire, []byte(`"library_drives"`)) || bytes.Contains(wire, []byte(`"reserved_roots"`))
}

// An instance with no drive behaves as before, whether or not the agent supports drives.
// Red when a drive field loses omitempty, when scheduleDrives writes a set with no root on
// the host, or when a command is withheld from a host that has no reserved root.
func TestAnInstanceWithNoDriveBehavesAsBefore(t *testing.T) {
	for _, supports := range []bool{false, true} {
		name := "old agent"
		if supports {
			name = "agent with library_drives_v1"
		}
		t.Run(name, func(t *testing.T) {
			f := newWarmFixture(t, 8)
			f.disp.setDrives(supports, supports)
			tile := seedTile(t, f.pool, f.steam, "Hades", "1145360")

			res := f.mustLaunch(t, f.steam)
			f.disp.waitFor(t, "start")
			if res.Notice != "" {
				t.Errorf("notice = %q, want none", res.Notice)
			}
			if hasDriveFields(t, f.disp.assignFor(t, res.Session.ID)) {
				t.Error("session_assign carries a drive field on an instance with no drive")
			}
			var noSet bool
			must(t, f.pool.QueryRow(context.Background(), `SELECT library_drives IS NULL FROM sessions
				WHERE id = $1::uuid`, res.Session.ID).Scan(&noSet))
			if !noSet {
				t.Error("sessions.library_drives is not NULL")
			}
			f.running(t, res.Session.ID)
			if _, err := f.coord.Swap(context.Background(), res.Session.ID, tile); err != nil {
				t.Fatalf("swap on a host with no reserved root: %v", err)
			}
			f.disp.waitFor(t, "swap")
			if hasDriveFields(t, f.lastSwap(t)) {
				t.Error("session_swap_app carries reserved_roots on an instance with no drive")
			}
			if got := f.get(t, res.Session.ID); got.State != StateRunning || got.FailureCode != nil {
				t.Errorf("session state=%s failure_code=%v, want running and no code", got.State, got.FailureCode)
			}
		})
	}
}

// Red when scheduleAttempt stops storing the set or the sources, when sendHomeBoundAssign
// stops copying the set and the roots onto the wire, or when the dispatch bind stops
// appending the home mount's source.
func TestLaunchSchedulesTheDriveSetAndSendsItWithTheReservedRoots(t *testing.T) {
	f, drive := newDriveFixture(t)
	ctx := context.Background()

	res := f.mustLaunch(t, f.steam)
	f.disp.waitFor(t, "start")

	set := f.driveSetOf(t, res.Session.ID)
	if len(set) != 1 || set[0].ID != drive || set[0].HostPath != driveRoot || set[0].ContainerPath != driveMount ||
		!isValidUUID(set[0].Folder) || set[0].Created {
		t.Fatalf("scheduled set = %+v, want the one drive with a minted folder and created false", set)
	}
	if folders := f.foldersOf(t, drive); len(folders) != 1 || folders[0].Folder != set[0].Folder {
		t.Fatalf("folder records = %+v, want the one the set names", folders)
	}
	a := f.disp.assignFor(t, res.Session.ID)
	if !slices.Equal(a.LibraryDrives, set) || !slices.Equal(a.ReservedRoots, []string{driveRoot}) {
		t.Errorf("assign library_drives=%+v reserved_roots=%v, want the stored set and [%s]", a.LibraryDrives, a.ReservedRoots, driveRoot)
	}
	if res.Notice != "" {
		t.Errorf("notice = %q, want none for a session that carries its drive", res.Notice)
	}
	var known bool
	var sources []string
	must(t, f.pool.QueryRow(ctx, `SELECT mount_sources IS NOT NULL, COALESCE(mount_sources, '{}')
		FROM sessions WHERE id = $1::uuid`, res.Session.ID).Scan(&known, &sources))
	if home := f.homeRef(t, f.steam, f.hostID); !known || !slices.Contains(sources, home) {
		t.Errorf("mount_sources = %v (known %v), want the dispatched home source %s", sources, known, home)
	}
}

// Red when the scheduler's candidacy loses driveGate, or when writeNoHostAvailable
// loses its DriveUnsupportedRejection branch.
func TestPlacementSkipsAHostWithARootWhoseConnectionDoesNotSupportDrives(t *testing.T) {
	f := newWarmFixture(t, 8) // the connection does not support drives
	seedDrive(t, f)
	ctx := context.Background()

	// Steam's home pins the launch to the skipped host.
	_, err := f.launch(t, f.steam)
	var rej *DriveUnsupportedRejection
	if !errors.Is(err, ErrNoHostAvailable) || !errors.As(err, &rej) {
		t.Fatalf("pinned launch = %v, want no_host_available carrying DriveUnsupportedRejection", err)
	}
	rec := httptest.NewRecorder()
	writeNoHostAvailable(rec, err)
	var body struct {
		Error struct{ Code, Reason string } `json:"error"`
	}
	must(t, json.Unmarshal(rec.Body.Bytes(), &body))
	if rec.Code != http.StatusServiceUnavailable || body.Error.Code != httpx.CodeNoHostAvailable ||
		body.Error.Reason != httpx.ReasonLibraryDrivesUnsupported {
		t.Errorf("answer %d %+v, want 503 no_host_available reason library_drives_unsupported", rec.Code, body.Error)
	}

	// An unpinned launch is refused the same way while the skipped host is the only one...
	if _, err := f.store.ScheduleAndCreate(ctx, launchParams(f.seedIDs)); !errors.As(err, &rej) {
		t.Fatalf("unpinned launch on a fleet of one skipped host = %v, want DriveUnsupportedRejection", err)
	}
	var rows int
	must(t, f.pool.QueryRow(ctx, `SELECT count(*) FROM sessions`).Scan(&rows))
	if rows != 0 {
		t.Fatalf("session rows = %d, want none scheduled on the skipped host", rows)
	}
	// ...and lands on a host with no root, which is unaffected.
	other, _ := seedSecondHost(t, f.pool, 16384, 2)
	sess, err := f.store.ScheduleAndCreate(ctx, launchParams(f.seedIDs))
	if err != nil || deref(sess.HostID) != other {
		t.Fatalf("launch with a second host = %v on %s, want it placed on the host with no root (%s)", err, deref(sess.HostID), other)
	}
	must(t, exec(t, f.pool, `UPDATE sessions SET state = 'stopped', ended_at = now() WHERE id = $1::uuid`, sess.ID))
	// A connection that supports drives makes the first host a candidate again.
	f.disp.setDrives(true, true)
	must(t, exec(t, f.pool, `UPDATE hosts SET status = 'draining' WHERE id = $1::uuid`, other))
	sess, err = f.store.ScheduleAndCreate(ctx, launchParams(f.seedIDs))
	if err != nil || deref(sess.HostID) != f.hostID {
		t.Fatalf("launch once the connection supports drives = %v on %s, want %s", err, deref(sess.HostID), f.hostID)
	}
}

// The support test is made each time a command is enqueued. Red when sendHomeBoundAssign,
// sendSessionStart, Swap, dispatchSwap, claimParked or endHeldPlay loses its drive gate.
func TestNoAppCommandGoesToAConnectionWithoutDriveSupportOnAHostWithARoot(t *testing.T) {
	ctx := context.Background()
	failedWith := func(t *testing.T, f *warmFixture, id string, code string) {
		t.Helper()
		waitState(t, f, id, "failed")
		got := f.get(t, id)
		if deref(got.FailureCode) != code || deref(got.ErrorMessage) != driveUnsupportedText {
			t.Errorf("failed row failure_code=%q error=%q, want %q and %q",
				deref(got.FailureCode), deref(got.ErrorMessage), code, driveUnsupportedText)
		}
	}

	t.Run("session_assign", func(t *testing.T) {
		f, _ := newDriveFixture(t)
		f.disp.setDrives(true, false) // an older agent reconnected after scheduling
		res := f.mustLaunch(t, f.steam)
		failedWith(t, f, res.Session.ID, failureDriveUnsupported)
		var bound bool
		must(t, f.pool.QueryRow(ctx, `SELECT managed_home_id IS NOT NULL FROM sessions WHERE id = $1::uuid`,
			res.Session.ID).Scan(&bound))
		if n := f.sent("assign", res.Session.ID); n != 0 || bound {
			t.Errorf("assigns sent = %d, home bound = %v; want no command and nothing held", n, bound)
		}
	})

	t.Run("session_assign for a session with no drive", func(t *testing.T) {
		f, drive := newDriveFixture(t)
		must(t, exec(t, f.pool, `UPDATE library_drives SET enabled = false WHERE id = $1::uuid`, drive))
		f.disp.setDrives(true, false)
		res := f.mustLaunch(t, f.steam)
		failedWith(t, f, res.Session.ID, "") // a disabled drive's root is still reserved
		if n := f.sent("assign", res.Session.ID); n != 0 {
			t.Errorf("assigns sent = %d, want none", n)
		}
	})

	t.Run("a park's session_assign", func(t *testing.T) {
		f, _ := newDriveFixture(t)
		f.disp.setDrives(true, false)
		f.coord.SteamWarmHeartbeat(ctx, f.userID, false, f.deviceID)
		var parked string
		must(t, f.pool.QueryRow(ctx, `SELECT id::text FROM sessions WHERE kind = 'parked'`).Scan(&parked))
		failedWith(t, f, parked, failureDriveUnsupported)
		if n := f.sent("assign", parked); n != 0 {
			t.Errorf("assigns sent for the park = %d, want none", n)
		}
	})

	t.Run("session_start", func(t *testing.T) {
		f, drive := newDriveFixture(t)
		f.disp.mu.Lock()
		f.disp.dropDrivesAfterAssign = true // the assign's connection is replaced before the start
		f.disp.mu.Unlock()
		res := f.mustLaunch(t, f.steam)
		failedWith(t, f, res.Session.ID, failureDriveUnsupported)
		if a, s := f.sent("assign", res.Session.ID), f.sent("start", res.Session.ID); a != 1 || s != 0 {
			t.Errorf("assigns = %d starts = %d, want the assign and no start", a, s)
		}
		// The folder was sent with created false and never ran.
		if folders := f.foldersOf(t, drive); len(folders) != 1 || !folders[0].Detached {
			t.Errorf("folder records = %+v, want the one record detached", folders)
		}
	})

	t.Run("session_swap_app", func(t *testing.T) {
		f, _ := newDriveFixture(t)
		tile := seedTile(t, f.pool, f.steam, "Hades", "1145360")
		sess := f.startedLaunch(t, f.steam)
		f.disp.setDrives(false, false)
		if _, err := f.coord.Swap(ctx, sess, tile); !errors.Is(err, ErrSessionNotSwappable) {
			t.Fatalf("swap = %v, want session_not_swappable", err)
		}
		// The running session is not stopped for it.
		if got := readRow(t, f.pool, sess); got.State != "running" || got.Detail == swapDetailInProgress ||
			f.sent("swap", sess) != 0 || f.disp.stopsFor(sess) != 0 {
			t.Errorf("row %+v swaps=%d stops=%d, want it left running with nothing sent", got, f.sent("swap", sess), f.disp.stopsFor(sess))
		}
	})

	t.Run("session_swap_app, connection replaced after admission", func(t *testing.T) {
		f, _ := newDriveFixture(t)
		tile := seedTile(t, f.pool, f.steam, "Hades", "1145360")
		sess := f.startedLaunch(t, f.steam)
		f.disp.setDrives(true, false)
		if _, err := f.coord.Swap(ctx, sess, tile); err != nil {
			t.Fatalf("swap admission: %v", err)
		}
		deadline := time.Now().Add(5 * time.Second)
		for readRow(t, f.pool, sess).Detail == swapDetailInProgress && time.Now().Before(deadline) {
			time.Sleep(20 * time.Millisecond)
		}
		if got := readRow(t, f.pool, sess); got.State != "running" || got.Detail == swapDetailInProgress || f.sent("swap", sess) != 0 {
			t.Errorf("row %+v swaps=%d, want the swap rejected with no command sent", got, f.sent("swap", sess))
		}
	})

	t.Run("claim", func(t *testing.T) {
		f, _ := newDriveFixture(t)
		tile := seedTile(t, f.pool, f.steam, "Hades", "1145360")
		k := f.park(t)
		f.disp.setDrives(false, false)
		_, err := f.coord.LaunchByProfile(ctx, f.userID, LaunchParams{AppID: tile, DeviceID: f.deviceID, Mic: true})
		var refused *ParkedClaimRefusedError
		if !errors.As(err, &refused) || refused.Warming || refused.Cause != causeHostUnavailable {
			t.Fatalf("claim = %v, want its third check to fail (%s)", err, causeHostUnavailable)
		}
		if got := readRow(t, f.pool, k); got.StopReason != StopReasonParkedSuperseded {
			t.Errorf("parked row %+v, want it superseded", got)
		}
	})

	t.Run("park on exit", func(t *testing.T) {
		f, _ := newDriveFixture(t)
		play := f.runningTile(t)
		f.disp.setDrives(false, false)
		f.coord.AgentState(ctx, f.hostID, heldStop(play))
		if got := readRow(t, f.pool, play); got.State != "stopped" {
			t.Fatalf("play row %+v, want stopped", got)
		}
		if n := countParked(t, f.pool); n != 0 || f.disp.stopReason(play) == "" {
			t.Errorf("parked rows = %d, stop reason %q; want the runtime released by a session_stop", n, f.disp.stopReason(play))
		}
	})
}

// Red when transitionCore's drive-code rule is removed (the agent's code and text are then
// stored as sent), or when driveFailureText stops checking the id against the set.
func TestAnAgentsDriveFailureIsAcceptedOnlyForASessionThatCarriesTheDrive(t *testing.T) {
	ctx := context.Background()
	agentText, tail := "bind mount /mnt/games/x failed", "app log"
	report := func(f *warmFixture, id, code string, payload string) {
		f.coord.AgentState(ctx, f.hostID, agentws.SessionStateMsg{SessionID: id, State: "failed",
			Detail: "agent detail", Error: &agentText, ReasonCode: &code, AppLogTail: &tail,
			LibraryDrive: json.RawMessage(payload)})
	}
	launched := func(t *testing.T, f *warmFixture) string {
		t.Helper()
		res := f.mustLaunch(t, f.steam)
		f.disp.waitFor(t, "start")
		return res.Session.ID
	}
	accepted := func(t *testing.T, got Session, text string) {
		t.Helper()
		if got.State != StateFailed || deref(got.FailureCode) != failureDriveUnavailable || deref(got.ErrorMessage) != text ||
			got.StateDetail != nil || got.AppLogTail != nil {
			t.Errorf("row state=%s code=%q error=%q detail=%v tail=%v; want failed, %s, %q and no agent text",
				got.State, deref(got.FailureCode), deref(got.ErrorMessage), got.StateDetail, got.AppLogTail,
				failureDriveUnavailable, text)
		}
	}

	t.Run("accepted with the drive and the reason", func(t *testing.T) {
		f, drive := newDriveFixture(t)
		id := launched(t, f)
		report(f, id, failureDriveUnavailable, `{"id":"`+drive+`","reason":"marker_missing"}`)
		accepted(t, f.get(t, id), "Library drive "+drive+" is not available (marker_missing).")
	})
	// Red when transitionCore's same-state branch writes state_detail on a row that failed on a
	// drive, or SetFailureDetail loses its failure_code guard (the code and the tail land).
	t.Run("a later failure report writes nothing over it", func(t *testing.T) {
		f, drive := newDriveFixture(t)
		id := launched(t, f)
		report(f, id, failureDriveUnavailable, `{"id":"`+drive+`","reason":"marker_missing"}`)
		detail, code := "agent detail", "app_exited"
		if _, _, err := f.store.transitionFromHost(ctx, id, f.hostID, StateFailed, &detail, &agentText, &code, nil, nil); err != nil {
			t.Fatal(err)
		}
		if err := f.store.SetFailureDetail(ctx, id, &code, &tail); err != nil {
			t.Fatal(err)
		}
		accepted(t, f.get(t, id), "Library drive "+drive+" is not available (marker_missing).")
	})
	t.Run("a reason outside the list is not repeated", func(t *testing.T) {
		f, drive := newDriveFixture(t)
		id := launched(t, f)
		report(f, id, failureDriveUnavailable, `{"id":"`+drive+`","reason":"/mnt/games is gone"}`)
		accepted(t, f.get(t, id), driveUnreadableText)
	})
	t.Run("a drive outside the set is not named", func(t *testing.T) {
		f, _ := newDriveFixture(t)
		id := launched(t, f)
		report(f, id, failureDriveUnavailable, `{"id":"`+newUUID(t, f.pool)+`","reason":"marker_missing"}`)
		accepted(t, f.get(t, id), driveUnreadableText)
	})
	t.Run("library_drive_unsupported is never an agent's", func(t *testing.T) {
		f, drive := newDriveFixture(t)
		id := launched(t, f)
		report(f, id, failureDriveUnsupported, `{"id":"`+drive+`","reason":"marker_missing"}`)
		if got := f.get(t, id); got.State != StateFailed || got.FailureCode != nil || deref(got.ErrorMessage) != agentText {
			t.Errorf("row state=%s code=%v error=%q, want failed with the code discarded", got.State, got.FailureCode, deref(got.ErrorMessage))
		}
	})
	t.Run("discarded for a session with no drive", func(t *testing.T) {
		f := newWarmFixture(t, 8)
		id := launched(t, f)
		report(f, id, failureDriveUnavailable, `{"id":"`+newUUID(t, f.pool)+`","reason":"marker_missing"}`)
		if got := f.get(t, id); got.State != StateFailed || got.FailureCode != nil || deref(got.ErrorMessage) != agentText {
			t.Errorf("row state=%s code=%v error=%q, want failed with the code discarded", got.State, got.FailureCode, deref(got.ErrorMessage))
		}
	})
}

// Red when transitionCore stops calling markFoldersBound at the first running, or
// detachUnboundFolders at a terminal transition (the second launch then reuses a folder that
// may or may not exist on the host).
func TestAFolderIsBoundAtFirstRunningAndDetachedWhenItNeverRan(t *testing.T) {
	ctx := context.Background()

	t.Run("never ran", func(t *testing.T) {
		f, drive := newDriveFixture(t)
		res := f.mustLaunch(t, f.steam)
		f.disp.waitFor(t, "start")
		first := f.driveSetOf(t, res.Session.ID)[0].Folder
		f.coord.AgentState(ctx, f.hostID, agentws.SessionStateMsg{SessionID: res.Session.ID, State: "failed"})
		if folders := f.foldersOf(t, drive); len(folders) != 1 || folders[0].Bound || !folders[0].Detached {
			t.Fatalf("folder records after the failure = %+v, want the one record detached", folders)
		}
		f.clearHolds(t)

		again := f.mustLaunch(t, f.steam)
		set := f.driveSetOf(t, again.Session.ID)
		if len(set) != 1 || set[0].Folder == first || set[0].Created {
			t.Errorf("second launch's set = %+v, want a new folder (not %s) with created false", set, first)
		}
	})

	t.Run("ran", func(t *testing.T) {
		f, drive := newDriveFixture(t)
		res := f.mustLaunch(t, f.steam)
		f.disp.waitFor(t, "start")
		first := f.driveSetOf(t, res.Session.ID)[0].Folder
		for _, state := range []string{"starting", "running"} {
			f.coord.AgentState(ctx, f.hostID, agentws.SessionStateMsg{SessionID: res.Session.ID, State: state})
		}
		if folders := f.foldersOf(t, drive); len(folders) != 1 || !folders[0].Bound {
			t.Fatalf("folder records at running = %+v, want the one record bound", folders)
		}
		f.coord.AgentState(ctx, f.hostID, agentws.SessionStateMsg{SessionID: res.Session.ID, State: "stopped", HomeCleanupQualified: true})
		if folders := f.foldersOf(t, drive); len(folders) != 1 || folders[0].Detached {
			t.Fatalf("folder records after the stop = %+v, want the bound record kept", folders)
		}
		f.clearHolds(t)

		again := f.mustLaunch(t, f.steam)
		set := f.driveSetOf(t, again.Session.ID)
		if len(set) != 1 || set[0].Folder != first || !set[0].Created {
			t.Errorf("second launch's set = %+v, want the same folder %s with created true", set, first)
		}
	})
}

// Rule 5: a sharing desktop that does not run as the drive's identity is scheduled without
// the drive, and says so. Red when scheduleAttempt stops raising the notice for a skipped
// drive, or logs a path.
func TestALaunchWithoutItsDriveCarriesTheNoticeAndLogsNoPath(t *testing.T) {
	f, drive := newDriveFixture(t)
	desktop := seedDesktop(t, f, true)
	must(t, exec(t, f.pool, `UPDATE apps SET runtime_spec = '{"image":"kde:1","env":{"PUID":"1001"}}'
		WHERE id = $1::uuid`, desktop))
	logs := captureDefaultLogs(t)

	res := f.mustLaunch(t, desktop)
	if res.Session.SharedHomeAppID == nil {
		t.Fatal("the desktop does not share the Steam library, so no drive was a candidate")
	}
	if res.Notice != noticeDriveNotUsed || len(f.driveSetOf(t, res.Session.ID)) != 0 {
		t.Errorf("notice=%q set=%+v, want the library_drive_not_used notice and no drive",
			res.Notice, f.driveSetOf(t, res.Session.ID))
	}
	out := logs.String()
	if !strings.Contains(out, "session_id="+res.Session.ID) || !strings.Contains(out, "drive_id="+drive) ||
		!strings.Contains(out, "rule=5") || strings.Contains(out, driveRoot) {
		t.Errorf("log %q, want session, drive id and rule 5, and no path", out)
	}
}

// Claim check 7 and the set a claim keeps. Red when claimParked stops comparing the sets
// (a claim then adopts a runtime built with other drives), when adoptRuntime stops copying
// the set, or when WouldCarry mints a folder for the comparison.
func TestAClaimNeedsTheParkedRuntimesDriveSet(t *testing.T) {
	ctx := context.Background()
	claim := func(f *warmFixture, tile string) (LaunchResult, error) {
		return f.coord.LaunchByProfile(ctx, f.userID, LaunchParams{AppID: tile, DeviceID: f.deviceID, Mic: true})
	}

	t.Run("same set", func(t *testing.T) {
		f, _ := newDriveFixture(t)
		tile := seedTile(t, f.pool, f.steam, "Hades", "1145360")
		k := f.park(t)
		parked := f.driveSetOf(t, k)
		res, err := claim(f, tile)
		if err != nil {
			t.Fatalf("claim: %v", err)
		}
		got := f.driveSetOf(t, res.Session.ID)
		if len(got) != 1 || got[0].ID != parked[0].ID || got[0].Folder != parked[0].Folder || !got[0].Created {
			t.Errorf("claimed session's set = %+v, want the parked set %+v with created true", got, parked)
		}
		if a := f.disp.assignFor(t, res.Session.ID); a.AdoptSessionID != k || !slices.Equal(a.LibraryDrives, got) {
			t.Errorf("assign adopts %q with %+v, want %s and the copied set", a.AdoptSessionID, a.LibraryDrives, k)
		}
	})

	for _, tc := range []struct{ name, change string }{
		{"drive disabled since the park", `UPDATE library_drives SET enabled = false`},
		{"the owner's folder record detached", `UPDATE library_drive_folders SET detached_at = now()`},
	} {
		t.Run(tc.name, func(t *testing.T) {
			f, drive := newDriveFixture(t)
			tile := seedTile(t, f.pool, f.steam, "Hades", "1145360")
			k := f.park(t)
			must(t, exec(t, f.pool, tc.change))
			_, err := claim(f, tile)
			var refused *ParkedClaimRefusedError
			if !errors.As(err, &refused) || refused.Warming || refused.Cause != causeDrivesDiffer {
				t.Fatalf("claim = %v, want a superseding refusal with cause %q", err, causeDrivesDiffer)
			}
			if got := readRow(t, f.pool, k); got.StopReason != StopReasonParkedSuperseded {
				t.Errorf("parked row %+v, want it superseded", got)
			}
			if folders := f.foldersOf(t, drive); len(folders) != 1 {
				t.Errorf("folder records = %+v, want none minted by the comparison", folders)
			}
		})
	}
}

// Red when endHeldPlay stops asking parkKeepsDrives (a runtime is then parked with drives
// the next claim would not carry), or when the park stops copying the set.
func TestParkOnExitNeedsTheSameDriveSet(t *testing.T) {
	ctx := context.Background()

	t.Run("same set parks and keeps it", func(t *testing.T) {
		f, _ := newDriveFixture(t)
		play := f.runningTile(t)
		ended := f.driveSetOf(t, play)
		f.coord.AgentState(ctx, f.hostID, heldStop(play))
		k := f.parkedID(t)
		if k == "" {
			t.Fatal("no parked session")
		}
		got := f.driveSetOf(t, k)
		if len(ended) != 1 || len(got) != 1 || got[0].ID != ended[0].ID || got[0].Folder != ended[0].Folder || !got[0].Created {
			t.Errorf("parked set = %+v, want the ended play's %+v with created true", got, ended)
		}
	})

	t.Run("a different set releases", func(t *testing.T) {
		f, _ := newDriveFixture(t)
		play := f.runningTile(t)
		must(t, exec(t, f.pool, `UPDATE library_drives SET enabled = false`))
		f.coord.AgentState(ctx, f.hostID, heldStop(play))
		if n := countParked(t, f.pool); n != 0 || f.disp.stopReason(play) == "" {
			t.Errorf("parked rows = %d, stop reason %q; want the runtime released", n, f.disp.stopReason(play))
		}
	})
}

// Red when parkAllowed loses its driveFailed term: a missing disk is then probed by a new
// parked session on every heartbeat.
func TestHeartbeatBacksOffAfterAParkedSessionFailedOnADrive(t *testing.T) {
	f, _ := newDriveFixture(t)
	ctx := context.Background()
	failed := insertParked(t, f.pool, f.userID, f.steam, f.hostID, f.gpuID, 2, "10 minutes")
	must(t, exec(t, f.pool, `UPDATE sessions SET state = 'failed', failure_code = $2,
		ended_at = now() - interval '4 minutes' WHERE id = $1::uuid`, failed, failureDriveUnavailable))

	f.coord.SteamWarmHeartbeat(ctx, f.userID, false, f.deviceID)
	if k := f.parkedID(t); k != "" {
		t.Fatalf("heartbeat parked %s within five minutes of a drive failure", k)
	}
	must(t, exec(t, f.pool, `UPDATE sessions SET ended_at = now() - interval '6 minutes' WHERE id = $1::uuid`, failed))
	f.coord.SteamWarmHeartbeat(ctx, f.userID, false, f.deviceID)
	if f.parkedID(t) == "" {
		t.Fatal("heartbeat created no parked session once five minutes had passed")
	}
}

// Swaps keep the scheduled set (control-api.md §Library drives, "Swaps"). Red when either
// swap guard stops calling swapDrives, or when dispatchSwap stops sending reserved_roots.
func TestASwapKeepsTheDriveSetOrIsRefused(t *testing.T) {
	ctx := context.Background()

	t.Run("same Steam data", func(t *testing.T) {
		f, _ := newDriveFixture(t)
		tile := seedTile(t, f.pool, f.steam, "Hades", "1145360")
		sess := f.startedLaunch(t, f.steam)
		before := f.driveSetOf(t, sess)
		if _, err := f.coord.Swap(ctx, sess, tile); err != nil {
			t.Fatalf("swap within the Steam family: %v", err)
		}
		f.disp.waitFor(t, "swap")
		if cmd := f.lastSwap(t); !slices.Equal(cmd.ReservedRoots, []string{driveRoot}) {
			t.Errorf("swap reserved_roots = %v, want [%s]", cmd.ReservedRoots, driveRoot)
		}
		if after := f.driveSetOf(t, sess); !slices.Equal(after, before) {
			t.Errorf("set after the swap = %+v, want it unchanged from %+v", after, before)
		}
	})

	t.Run("a session with a drive into an app with no Steam data", func(t *testing.T) {
		f, _ := newDriveFixture(t)
		sess := f.startedLaunch(t, f.steam)
		if _, err := f.coord.Swap(ctx, sess, f.appID); !errors.Is(err, ErrSessionNotSwappable) {
			t.Fatalf("swap = %v, want session_not_swappable", err)
		}
		if got := readRow(t, f.pool, sess); got.Detail == swapDetailInProgress || f.sent("swap", sess) != 0 {
			t.Errorf("row %+v, want no swap begun and nothing sent", got)
		}
	})

	t.Run("a session with no drive into an app that would carry one", func(t *testing.T) {
		f, drive := newDriveFixture(t)
		desktop := seedDesktop(t, f, false)
		must(t, exec(t, f.pool, `UPDATE apps SET default_encode_slots = 2 WHERE id = $1::uuid`, desktop))
		sess := f.startedLaunch(t, desktop)
		if set := f.driveSetOf(t, sess); len(set) != 0 {
			t.Fatalf("a desktop that shares nothing was scheduled with %+v", set)
		}
		if _, err := f.coord.Swap(ctx, sess, f.steam); !errors.Is(err, ErrSessionNotSwappable) {
			t.Fatalf("swap into Steam = %v, want session_not_swappable", err)
		}
		// The drive is what refused it: disabled, the same swap is admitted.
		must(t, exec(t, f.pool, `UPDATE library_drives SET enabled = false WHERE id = $1::uuid`, drive))
		if _, err := f.coord.Swap(ctx, sess, f.steam); err != nil {
			t.Fatalf("swap into Steam with the drive disabled: %v", err)
		}
	})
}
