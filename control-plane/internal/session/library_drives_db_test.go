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
	"sync/atomic"
	"testing"
	"time"

	"github.com/jackc/pgx/v5/pgconn"
	"github.com/jackc/pgx/v5/pgxpool"

	"github.com/accreleus/quasar/control-plane/internal/agentws"
	"github.com/accreleus/quasar/control-plane/internal/httpx"
	"github.com/accreleus/quasar/control-plane/internal/librarydrive"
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

	// Red when driveSkipDecided blames drives for a launch pinned to a host that is offline.
	must(t, exec(t, f.pool, `UPDATE hosts SET status = 'offline' WHERE id = $1::uuid`, f.hostID))
	if _, err := f.launch(t, f.steam); err == nil || errors.As(err, &rej) {
		t.Errorf("launch pinned to an offline host with a root = %v, want a refusal with no drive reason", err)
	}
	must(t, exec(t, f.pool, `UPDATE hosts SET status = 'online' WHERE id = $1::uuid`, f.hostID))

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

// A command whose reserved-roots list cannot be read is not sent on any connection, and the
// session ends with the fixed text; one that carries a drive to a connection without support
// keeps the drive code. Red when sendHomeBoundAssign or sendSessionStart writes a text of its
// own, or when sendSessionStart stops asking drivesEpoch.
// An install with no drive pays for the same read, with an old agent too: it gets the same
// text and no drive code, and the next launch works.
func TestACommandWhoseReservedRootsCannotBeReadIsNotSent(t *testing.T) {
	for _, tc := range []struct {
		what, kind string
		nth        int  // the ordered command whose list cannot be read
		drop       bool // the start's connection does not support drives
		text, code string
		noDrive    bool // the install never declared a drive
		oldAgent   bool // no connection supports drives
	}{
		{what: "session_assign, no drive on the install", kind: "assign", nth: 1, text: hostStateUnreadText, noDrive: true},
		{what: "session_start, no drive on the install", kind: "start", nth: 2, text: hostStateUnreadText, noDrive: true},
		{what: "session_assign, no drive and an old agent", kind: "assign", nth: 1, text: hostStateUnreadText, noDrive: true, oldAgent: true},
		{what: "session_start, no drive and an old agent", kind: "start", nth: 2, text: hostStateUnreadText, noDrive: true, oldAgent: true},
		{"session_assign", "assign", 1, false, hostStateUnreadText, "", false, false},
		{"session_start", "start", 2, false, hostStateUnreadText, "", false, false},
		{"session_start without drive support", "start", 2, true, driveUnsupportedText, failureDriveUnsupported, false, false},
	} {
		t.Run(tc.what, func(t *testing.T) {
			f := newWarmFixture(t, 8)
			f.disp.setDrives(!tc.oldAgent, !tc.oldAgent)
			if !tc.noDrive {
				seedDrive(t, f)
			}
			rename := func(from, to string) {
				if _, err := f.pool.Exec(context.Background(), `ALTER TABLE library_drives RENAME COLUMN `+from+` TO `+to); err != nil {
					t.Errorf("rename %s: %v", from, err)
				}
			}
			commands := 0
			f.disp.mu.Lock()
			f.disp.dropDrivesAfterAssign = tc.drop
			f.disp.beforeBuild = func() func() {
				if commands++; commands != tc.nth {
					return func() {}
				}
				rename("host_path", "host_path_unread")
				return func() { rename("host_path_unread", "host_path") }
			}
			f.disp.mu.Unlock()
			id := f.mustLaunch(t, f.steam).Session.ID
			waitState(t, f, id, "failed")
			if got := f.get(t, id); deref(got.ErrorMessage) != tc.text || deref(got.FailureCode) != tc.code {
				t.Errorf("failed row error=%q failure_code=%q, want %q and %q",
					deref(got.ErrorMessage), deref(got.FailureCode), tc.text, tc.code)
			}
			if n := f.sent(tc.kind, id); n != 0 {
				t.Errorf("%ss sent = %d, want none", tc.kind, n)
			}
			// Nothing was sent to the host, so nothing is held: trying again works at once.
			if tc.noDrive && tc.kind == "assign" {
				f.mustLaunch(t, f.steam)
				f.disp.waitFor(t, "start")
			}
		})
	}
}

// Checked means sent. On a connection without drive support, "this host has no reserved root"
// still holds when session_assign, session_start or session_swap_app enters the queue: the
// host row's key share is kept until then, and a drive POST takes that row FOR UPDATE first.
// The order is forced by the lock itself: FOR UPDATE NOWAIT at the moment of the enqueue.
// Red when sendAppCommand calls release() before it returns the built command.
func TestCheckedMeansSent(t *testing.T) {
	ctx := context.Background()
	f := newWarmFixture(t, 8)
	f.disp.setDrives(false, false)
	epoch, _ := f.disp.CurrentHomeCommandEpoch(f.hostID)
	declare := func() error { // a drive POST's first step on its host
		_, err := f.pool.Exec(ctx, `SELECT 1 FROM hosts WHERE id = $1::uuid FOR UPDATE NOWAIT`, f.hostID)
		return err
	}
	hook := func(fn func(any)) {
		f.disp.mu.Lock()
		f.disp.atEnqueue = fn
		f.disp.mu.Unlock()
	}
	for name, cmd := range map[string]any{
		"session_assign":   agentws.SessionAssignCmd{Type: "session_assign", ID: "c", SessionID: "checked-assign"},
		"session_start":    agentws.SessionStartCmd{Type: "session_start", ID: "c", SessionID: "checked-start"},
		"session_swap_app": agentws.SessionSwapAppCmd{Type: "session_swap_app", ID: "c", SessionID: "checked-swap"},
	} {
		var atEnqueue error
		hook(func(any) { atEnqueue = declare() })
		res, queued, err := f.store.sendAppCommand(ctx, epoch, f.hostID, "c", func([]string, bool) any { return cmd })
		if err != nil || !queued || !res.OK {
			t.Fatalf("%s: sent = (%+v, queued=%v, %v), want it queued and acknowledged", name, res, queued, err)
		}
		var pgErr *pgconn.PgError
		if !errors.As(atEnqueue, &pgErr) || pgErr.Code != "55P03" {
			t.Errorf("%s: a declaration on the host could start as the command entered the queue (lock attempt: %v); want it held off (55P03)", name, atEnqueue)
		}
		// Nothing is held for the acknowledgment.
		if err := declare(); err != nil {
			t.Errorf("%s: the host row is still locked after the send: %v", name, err)
		}
	}

	// With a root on the host the command is withheld and nothing is queued.
	seedDrive(t, f)
	hook(func(any) { t.Error("a command reached the queue of a connection without drive support") })
	_, queued, err := f.store.sendAppCommand(ctx, epoch, f.hostID, "c", func([]string, bool) any {
		return agentws.SessionStartCmd{Type: "session_start", ID: "c", SessionID: "withheld"}
	})
	if !errors.Is(err, errDriveCommandWithheld) || queued {
		t.Errorf("with a root: (queued=%v, %v), want it withheld", queued, err)
	}
	hook(nil)
}

// A blocked host row costs only the command that needs it: the read under the host's gate gives up
// well before the ack deadline, so the acks of other sessions on the host are not held up.
// Red when sendAppCommand reads on the caller's ctx.
func TestABlockedRootsReadGivesUpBeforeTheAckDeadline(t *testing.T) {
	f := newWarmFixture(t, 8)
	ctx, cancel := context.WithTimeout(context.Background(), 2*rootsReadTimeout)
	defer cancel()
	epoch, _ := f.disp.CurrentHomeCommandEpoch(f.hostID)
	tx, err := f.pool.Begin(ctx)
	must(t, err)
	defer func() { _ = tx.Rollback(context.Background()) }()
	_, err = tx.Exec(ctx, `SELECT 1 FROM hosts WHERE id = $1::uuid FOR UPDATE`, f.hostID)
	must(t, err)
	_, queued, err := f.store.sendAppCommand(ctx, epoch, f.hostID, "c", func([]string, bool) any {
		return agentws.SessionStartCmd{Type: "session_start", ID: "c", SessionID: "blocked"}
	})
	if !errors.Is(err, errReservedRootsUnread) || queued {
		t.Errorf("behind a locked host row: (queued=%v, %v), want it unsent for unread roots", queued, err)
	}
	if ctx.Err() != nil {
		t.Error("the read used up the caller's whole deadline")
	}
}

// A connection that is gone at sendSessionStart's first look may be back, without drive support
// and with a root declared, by the time of the send: the start still goes through the ordered
// queue, which checks both. Red when `ordered` starts as false there.
func TestAStartAfterAReconnectStaysOrdered(t *testing.T) {
	f := newWarmFixture(t, 8)
	var ordered atomic.Int32
	f.disp.mu.Lock()
	f.disp.blinkAfterAssign = true
	f.disp.atEnqueue = func(cmd any) {
		if _, ok := cmd.(agentws.SessionStartCmd); ok {
			ordered.Add(1)
		}
	}
	f.disp.mu.Unlock()
	f.mustLaunch(t, f.steam)
	f.disp.waitFor(t, "start")
	if n := ordered.Load(); n != 1 {
		t.Errorf("starts sent through the ordered queue = %d, want 1", n)
	}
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
		if _, _, err := f.store.transitionFromHost(ctx, id, f.hostID, StateFailed, &detail, &agentText, &code, nil, nil, false); err != nil {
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

	// Red when reapSessions stops calling detachUnboundFolders.
	t.Run("its host is reaped", func(t *testing.T) {
		f, drive := newDriveFixture(t)
		f.mustLaunch(t, f.steam)
		f.disp.waitFor(t, "start")
		if _, err := f.store.ReapHost(ctx, f.hostID, "host agent connection lost"); err != nil {
			t.Fatalf("reap: %v", err)
		}
		if folders := f.foldersOf(t, drive); len(folders) != 1 || folders[0].Bound || !folders[0].Detached {
			t.Fatalf("folder records after the reap = %+v, want the one record detached", folders)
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

// wantRelease asserts that a release of the retired drive is refused in_use, or accepted.
func (f *warmFixture) wantRelease(t *testing.T, when, drive string, accepted bool) {
	t.Helper()
	err := librarydrive.NewStore(f.pool).Release(context.Background(), "", drive)
	var refused librarydrive.ConflictError
	if inUse := errors.As(err, &refused) && refused.Reason == "in_use"; accepted && err != nil || !accepted && !inUse {
		t.Fatalf("release %s = %v, want accepted=%v or in_use", when, err, accepted)
	}
}

// A failed adopter whose stop nobody answered may have the drive's folder mounted. No hold
// names it here, so its durable mark alone refuses the release, on any coordinator.
// Red when mayRunSQL loses adopter_stop_pending, or, on the stop count, when the reconcile
// scan loses owedAdopterStopsSQL and a lost stop reserves the root for good.
func TestAReleaseWaitsForAFailedAdoptersOwnProof(t *testing.T) {
	f, drive := newDriveFixture(t)
	ctx := context.Background()
	k, q := f.lostStartAck(t)
	if set := f.driveSetOf(t, q); len(set) != 1 || set[0].ID != drive {
		t.Fatalf("the adopter's set = %+v, want the one drive", set)
	}
	f.proof(k)
	f.clearHolds(t)
	must(t, librarydrive.NewStore(f.pool).Retire(ctx, "", drive))
	f.wantRelease(t, "with the failed adopter's stop pending", drive, false)

	f.restart(t)
	f.wantRelease(t, "on the restarted control plane", drive, false)
	f.coord.ReconcilePendingHomes(ctx, f.hostID, warmEpoch{f.disp})
	if n := f.disp.stopsFor(q); n != 1 {
		t.Fatalf("reconcile sent %d stops for an adopter no hold names, want 1", n)
	}
	f.proof(q)
	f.wantRelease(t, "after the failed adopter's own proof", drive, true)
}

// A session the teardown bound ended while its host still lists it may have the folder mounted.
// Red when mayRunSQL loses teardown_held.
func TestAReleaseWaitsForAHeldTeardown(t *testing.T) {
	f, drive := newDriveFixture(t)
	ctx := context.Background()
	id := f.startedLaunch(t, f.steam)
	if _, err := f.coord.Stop(ctx, id, "user_requested"); err != nil {
		t.Fatalf("stop: %v", err)
	}
	if _, err := f.store.EndOverdueStop(ctx, id); err != nil {
		t.Fatalf("end the overdue stop: %v", err)
	}
	f.clearHolds(t)
	must(t, librarydrive.NewStore(f.pool).Retire(ctx, "", drive))
	f.wantRelease(t, "with the teardown held", drive, false)

	f.restart(t)
	if _, err := f.store.ReleaseTeardownHolds(ctx, f.hostID, []string{id}); err != nil {
		t.Fatalf("heartbeat that lists the session: %v", err)
	}
	f.wantRelease(t, "on the restarted control plane, the host still listing it", drive, false)
	if ids, err := f.store.ReleaseTeardownHolds(ctx, f.hostID, []string{}); err != nil || !slices.Equal(ids, []string{id}) {
		t.Fatalf("released teardown holds = %v, %v, want %s", ids, err, id)
	}
	f.wantRelease(t, "once the host no longer lists it", drive, true)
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
	// Red on the code when the scheduler sets the message without it: the 201 then answers
	// steam_library_not_shared.
	if res.Notice != noticeDriveNotUsed || res.NoticeCode != noticeCodeLibraryDriveNotUsed || len(f.driveSetOf(t, res.Session.ID)) != 0 {
		t.Errorf("notice=%q code=%q set=%+v, want the library_drive_not_used notice and no drive",
			res.Notice, res.NoticeCode, f.driveSetOf(t, res.Session.ID))
	}
	out := logs.String()
	if !strings.Contains(out, "session_id="+res.Session.ID) || !strings.Contains(out, "drive_id="+drive) ||
		!strings.Contains(out, "rule=5") || strings.Contains(out, driveRoot) {
		t.Errorf("log %q, want session, drive id and rule 5, and no path", out)
	}
}

// A tile that adopts a Steam parked with no drive says so when rule 6 skips the one its owner
// has since been assigned. Red when scheduleDrives answers a claim with no skipped drive.
func TestAClaimWithoutItsDriveCarriesTheNotice(t *testing.T) {
	f := newWarmFixture(t, 8)
	f.disp.setDrives(true, true)
	tile := seedTile(t, f.pool, f.steam, "Hades", "1145360")
	k := f.park(t)
	seedDrive(t, f)
	must(t, exec(t, f.pool, `UPDATE apps SET runtime_spec = runtime_spec || '{"mounts":["/srv/x:/games/x"]}'
		WHERE id = $1::uuid`, f.steam))
	res, err := f.coord.LaunchByProfile(context.Background(), f.userID, LaunchParams{AppID: tile, DeviceID: f.deviceID, Mic: true})
	if err != nil {
		t.Fatalf("claim: %v", err)
	}
	if a := f.disp.assignFor(t, res.Session.ID); a.AdoptSessionID != k {
		t.Fatalf("assign adopts %q, want the parked %s", a.AdoptSessionID, k)
	}
	if res.Notice != noticeDriveNotUsed || res.NoticeCode != noticeCodeLibraryDriveNotUsed {
		t.Errorf("notice=%q code=%q, want the library_drive_not_used notice", res.Notice, res.NoticeCode)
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

// Sources are known from birth: a row able to hold a runtime is never inserted with a NULL
// mount record, which reads as bound to every path and refuses every drive POST on its host.
// Red when the park-on-exit INSERT in endHeldPlay stops writing mount_sources.
func TestAParkedRowRecordsItsMountSources(t *testing.T) {
	ctx := context.Background()
	f, _ := newDriveFixture(t)
	play := f.runningTile(t)
	f.coord.AgentState(ctx, f.hostID, heldStop(play))
	k := f.parkedID(t)
	if k == "" {
		t.Fatal("no parked session")
	}
	var known, covers bool
	must(t, f.pool.QueryRow(ctx, `SELECT k.mount_sources IS NOT NULL, COALESCE(k.mount_sources @> p.mount_sources, false)
		FROM sessions k, sessions p WHERE k.id = $1::uuid AND p.id = $2::uuid`, k, play).Scan(&known, &covers))
	if !known || !covers {
		t.Errorf("parked row: mount record known=%v, covers the adopted runtime's=%v; want both", known, covers)
	}
	_, err := librarydrive.NewStore(f.pool).Create(ctx, "", librarydrive.Write{Name: "More", AppID: f.steam,
		HostID: f.hostID, HostPath: "/mnt/more", ContainerPath: "/more", Enabled: true})
	var refused librarydrive.ConflictError
	if errors.As(err, &refused) && refused.Reason == "in_use" {
		t.Errorf("a root nothing mounts was refused in_use beside a parked session: %v", err)
	}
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
		// The guard claims the Steam home before it reads the drives; a refusal commits none of it.
		written := func() (claims, holds int, sources string) {
			must(t, f.pool.QueryRow(ctx, `SELECT count(*), count(pending_home_session_id) FROM managed_home_claims`).Scan(&claims, &holds))
			must(t, f.pool.QueryRow(ctx, `SELECT mount_sources::text FROM sessions WHERE id = $1::uuid`, sess).Scan(&sources))
			return
		}
		claims, holds, sources := written()
		if _, err := f.coord.Swap(ctx, sess, f.steam); !errors.Is(err, ErrSessionNotSwappable) {
			t.Fatalf("swap into Steam = %v, want session_not_swappable", err)
		}
		if c, h, src := written(); c != claims || h != holds || src != sources {
			t.Errorf("after the refused swap: %d claims, %d holds, sources %s; want %d, %d, %s", c, h, src, claims, holds, sources)
		}
		// The drive is what refused it: disabled, the same swap is admitted.
		must(t, exec(t, f.pool, `UPDATE library_drives SET enabled = false WHERE id = $1::uuid`, drive))
		if _, err := f.coord.Swap(ctx, sess, f.steam); err != nil {
			t.Fatalf("swap into Steam with the drive disabled: %v", err)
		}
	})
}

// An unknown mount record (NULL, which overlaps every root) stays unknown when a runtime is
// adopted or a source is added. Red when adoptRuntime, the dispatch bind or the placement
// guard concatenates without mountSourcesPlus: in Postgres NULL || array is the array, so the row reads as known
// and a root can be declared over a mount its runtime still holds.
func TestAnUnknownMountRecordStaysUnknown(t *testing.T) {
	ctx := context.Background()
	unknown := func(t *testing.T, pool *pgxpool.Pool, id string) bool {
		t.Helper()
		var null bool
		must(t, pool.QueryRow(ctx, `SELECT mount_sources IS NULL FROM sessions WHERE id = $1::uuid`, id).Scan(&null))
		return null
	}
	forget := func(t *testing.T, pool *pgxpool.Pool, id string) {
		t.Helper()
		must(t, exec(t, pool, `UPDATE sessions SET mount_sources = NULL WHERE id = $1::uuid`, id))
	}

	t.Run("a claim of a parked runtime", func(t *testing.T) {
		f, _ := newDriveFixture(t)
		tile := seedTile(t, f.pool, f.steam, "Hades", "1145360")
		k := f.park(t)
		forget(t, f.pool, k)
		res, err := f.coord.LaunchByProfile(ctx, f.userID, LaunchParams{AppID: tile, DeviceID: f.deviceID, Mic: true})
		if err != nil {
			t.Fatalf("claim: %v", err)
		}
		if !unknown(t, f.pool, res.Session.ID) {
			t.Error("the claiming row's mount record reads as known; the parked runtime's was unknown")
		}
	})
	t.Run("a park at game exit", func(t *testing.T) {
		f, _ := newDriveFixture(t)
		play := f.runningTile(t)
		forget(t, f.pool, play)
		f.coord.AgentState(ctx, f.hostID, heldStop(play))
		k := f.parkedID(t)
		if k == "" {
			t.Fatal("no parked session")
		}
		if !unknown(t, f.pool, k) {
			t.Error("the parked row's mount record reads as known; the ended play's was unknown")
		}
	})
	t.Run("a dispatch bind", func(t *testing.T) {
		pool := testDB(t)
		s := seed(t, pool, 2)
		appID := seedManagedApp(t, pool, `{}`)
		seedHome(t, pool, s.userID, appID, s.hostID)
		store := NewStore(pool)
		p := managedLaunchParams(s, appID)
		p.PinHostID = s.hostID
		sess, err := store.ScheduleAndCreate(ctx, p)
		must(t, err)
		var ref string
		must(t, pool.QueryRow(ctx, `SELECT ref FROM user_homes WHERE user_id=$1::uuid AND app_id=$2::uuid`, s.userID, appID).Scan(&ref))
		forget(t, pool, sess.ID)
		must(t, store.BindManagedHomeDispatch(ctx, sess.ID, []byte(`{"mounts":["`+extraMount+`","`+ref+`:/home/quasar:rw"]}`)))
		if !unknown(t, pool, sess.ID) {
			t.Error("the dispatch bind made an unknown mount record known")
		}
	})
	t.Run("a swap guard", func(t *testing.T) {
		pool := testDB(t)
		s := seed(t, pool, 4)
		store := NewStore(pool)
		sess := runningSession(t, store, s)
		target := insertApp(t, pool, "target", 512, 1)
		must(t, exec(t, pool, `UPDATE apps SET runtime_spec = $2::jsonb WHERE id = $1::uuid`, target, `{"image":"target:1","mounts":["`+extraMount+`"]}`))
		app, err := store.GetLaunchApp(ctx, target)
		must(t, err)
		forget(t, pool, sess.ID)
		must(t, store.GuardPlacementForSwap(ctx, sess.ID, app, s.hostID))
		if !unknown(t, pool, sess.ID) {
			t.Error("the swap guard made an unknown mount record known")
		}
	})
}

// Red when profileHostCaps binds the drive gate beside placementGate, which has it: the first
// parameter is then unreferenced (42P18) and every profile menu loses its host codecs.
func TestHostCapsWithADriveBlockedHost(t *testing.T) {
	f := newWarmFixture(t, 8) // the connection does not support drives
	seedDrive(t, f)
	for _, appID := range []string{f.steam, ""} {
		if _, err := f.store.profileHostCaps(context.Background(), f.userID, appID); err != nil {
			t.Errorf("host caps for app %q with a drive-blocked host: %v", appID, err)
		}
	}
}

// Red when a session with no drive is told about drives after a failed roots read, or when a
// session that carries one loses the drive text.
func TestDriveWithheldText(t *testing.T) {
	carries := []agentws.LibraryDriveBind{{ID: "d"}}
	for _, tc := range []struct {
		set      []agentws.LibraryDriveBind
		rootsErr error
		want     string
	}{
		{nil, errors.New("read failed"), hostStateUnreadText},
		{nil, nil, driveUnsupportedText},
		{carries, errors.New("read failed"), driveUnsupportedText},
	} {
		if got := driveWithheldText(tc.set, tc.rootsErr); got != tc.want {
			t.Errorf("driveWithheldText(%d drives, %v) = %q, want %q", len(tc.set), tc.rootsErr, got, tc.want)
		}
	}
}

// sessionWrites is a session row's update count (sessions.revision) and its mount record.
func sessionWrites(t *testing.T, pool *pgxpool.Pool, id string) (int64, []string) {
	t.Helper()
	var revision int64
	var sources []string
	must(t, pool.QueryRow(context.Background(), `SELECT revision, mount_sources FROM sessions WHERE id = $1::uuid`, id).Scan(&revision, &sources))
	return revision, sources
}

const extraMount, extraSource = "/srv/roms:/roms:ro", "/srv/roms"

// The dispatch bind records the mount sources in its one update of the session row. Red when
// it records them in a second update: Postgres then checks the row's foreign keys again and
// takes its host row after the session row, 40P01 beside a host delete (lock order: crud
// deleteHost). An instance with no drive pays for that too.
func TestDispatchBindUpdatesTheSessionRowOnce(t *testing.T) {
	pool := testDB(t)
	s := seed(t, pool, 2)
	appID := seedManagedApp(t, pool, `{}`)
	seedHome(t, pool, s.userID, appID, s.hostID)
	store := NewStore(pool)
	ctx := context.Background()
	p := managedLaunchParams(s, appID)
	p.PinHostID = s.hostID
	sess, err := store.ScheduleAndCreate(ctx, p)
	must(t, err)
	var ref string
	must(t, pool.QueryRow(ctx, `SELECT ref FROM user_homes WHERE user_id=$1::uuid AND app_id=$2::uuid`, s.userID, appID).Scan(&ref))
	before, _ := sessionWrites(t, pool, sess.ID)
	must(t, store.BindManagedHomeDispatch(ctx, sess.ID, []byte(`{"mounts":["`+extraMount+`","`+ref+`:/home/quasar:rw"]}`)))
	after, sources := sessionWrites(t, pool, sess.ID)
	if after != before+1 || !slices.Contains(sources, extraSource) {
		t.Fatalf("the bind took revision %d to %d with sources %v; want one update that records %s", before, after, sources, extraSource)
	}
}

// Each swap guard records the target's mount sources in its one update of the session row.
// Red when swapDrives writes them itself (a second update, as above).
func TestSwapGuardsUpdateTheSessionRowOnce(t *testing.T) {
	ctx := context.Background()
	spec := `{"image":"target:1","mounts":["` + extraMount + `"]}`
	check := func(t *testing.T, pool *pgxpool.Pool, id string, before int64) {
		t.Helper()
		after, sources := sessionWrites(t, pool, id)
		if after != before+1 || !slices.Contains(sources, extraSource) {
			t.Fatalf("the guard took revision %d to %d with sources %v; want one update that records %s", before, after, sources, extraSource)
		}
	}
	t.Run("unmanaged target", func(t *testing.T) {
		pool := testDB(t)
		s := seed(t, pool, 4)
		store := NewStore(pool)
		sess := runningSession(t, store, s)
		target := insertApp(t, pool, "target", 512, 1)
		must(t, exec(t, pool, `UPDATE apps SET runtime_spec = $2::jsonb WHERE id = $1::uuid`, target, spec))
		app, err := store.GetLaunchApp(ctx, target)
		must(t, err)
		before, _ := sessionWrites(t, pool, sess.ID)
		must(t, store.GuardPlacementForSwap(ctx, sess.ID, app, s.hostID))
		check(t, pool, sess.ID, before)
	})
	t.Run("managed target", func(t *testing.T) {
		pool := testDB(t)
		s := seed(t, pool, 4)
		store := NewStore(pool)
		sess := runningSession(t, store, s)
		target := seedManagedApp(t, pool, spec)
		seedHome(t, pool, s.userID, target, s.hostID)
		app, err := store.GetLaunchApp(ctx, target)
		must(t, err)
		before, _ := sessionWrites(t, pool, sess.ID)
		guard, err := store.GuardHomeForSwapWithHold(ctx, sess.ID, s.userID, app, s.hostID, true, "")
		must(t, err)
		if guard.hold != nil {
			t.Cleanup(func() { _ = store.ClearNewHomeHold(context.Background(), guard.hold) })
		}
		check(t, pool, sess.ID, before)
	})
}

// The unmanaged swap guard takes the host row before the session row, as the managed one does
// (TestSwapHomeGuardWaitsOnAHostDelete). Red when it locks the session first and the host
// later, in any mode: it then holds the session the delete asks for while it waits on the
// delete's host row, 40P01. Red when it takes no host lock: it never waits, and a drive POST
// could commit a root between its read of the target's mounts and its commit.
func TestSwapPlacementGuardWaitsOnAHostDelete(t *testing.T) {
	pool := testDB(t)
	s := seed(t, pool, 4)
	store := NewStore(pool)
	ctx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
	defer cancel()
	sess := runningSession(t, store, s)
	app, err := store.GetLaunchApp(ctx, insertApp(t, pool, "target", 512, 1))
	must(t, err)

	del := hostDeleteHeld(t, ctx, pool, s.hostID)
	guarded := make(chan error, 1)
	go func() { guarded <- store.GuardPlacementForSwap(ctx, sess.ID, app, s.hostID) }()
	untilBlockedOnALock(t, ctx, pool, "the swap guard")
	refuseForLiveSessions(t, ctx, del, s.hostID, "a swap guard")
	if err := <-guarded; err != nil {
		t.Fatalf("swap guard beside a host delete: %v", err)
	}
}

// Red when ReservedRoots leaves out the aliases, or a retired drive's.
func TestReservedRootsOnTheWireHoldTheAliases(t *testing.T) {
	f, drive := newDriveFixture(t)
	must(t, exec(t, f.pool, `UPDATE library_drives SET aliases = '{/mnt/a/games,/mnt/pool/games}' WHERE id = $1::uuid`, drive))
	must(t, exec(t, f.pool, `INSERT INTO library_drives (name, host_id, host_path, aliases, container_path, enabled, retired_at)
		VALUES ('Old', $1::uuid, '/mnt/old', '{/mnt/b/old}', '/old', false, now())`, f.hostID))
	id := f.mustLaunch(t, f.steam).Session.ID
	f.disp.waitFor(t, "start")
	a := f.disp.assignFor(t, id)
	if want := []string{"/mnt/a/games", "/mnt/b/old", driveRoot, "/mnt/old", "/mnt/pool/games"}; !slices.Equal(a.ReservedRoots, want) {
		t.Errorf("reserved_roots = %v, want %v", a.ReservedRoots, want)
	}
	if len(a.LibraryDrives) != 1 || a.LibraryDrives[0].HostPath != driveRoot {
		t.Errorf("library_drives = %+v, want the root alone: an alias is never bound", a.LibraryDrives)
	}
}

// The path an agent refused goes to the activity log, on the drive that declared it, and never to
// the user. Red when AgentState stops calling recordDriveRefused, calls it for a report the
// transition discards (a stored failure code is not enough), or driveFailureText names the path or the other drive.
func TestAnAgentsRefusedNameIsRecordedForTheAdmin(t *testing.T) {
	ctx := context.Background()
	text := "library drive unavailable"
	report := func(f *warmFixture, id, payload string) {
		code := failureDriveUnavailable
		f.coord.AgentState(ctx, f.hostID, agentws.SessionStateMsg{SessionID: id, State: "failed",
			Error: &text, ReasonCode: &code, LibraryDrive: json.RawMessage(payload)})
	}
	launched := func(t *testing.T, f *warmFixture) string {
		t.Helper()
		must(t, exec(t, f.pool, `DELETE FROM admin_activity WHERE action = 'library_drive.refused'`))
		id := f.mustLaunch(t, f.steam).Session.ID
		f.disp.waitFor(t, "start")
		return id
	}
	refusals := func(t *testing.T, f *warmFixture) (n int) {
		t.Helper()
		must(t, f.pool.QueryRow(ctx, `SELECT count(*) FROM admin_activity WHERE action = 'library_drive.refused'`).Scan(&n))
		return n
	}

	t.Run("another drive's alias, without waiting for the row", func(t *testing.T) {
		f, drive := newDriveFixture(t)
		var old string
		must(t, f.pool.QueryRow(ctx, `INSERT INTO library_drives (name, host_id, host_path, aliases, container_path, enabled, retired_at)
			VALUES ('Old', $1::uuid, '/mnt/old', '{/mnt/pool/old}', '/old', false, now()) RETURNING id::text`, f.hostID).Scan(&old))
		id := launched(t, f)

		// Holds up the refused row alone: this fixture has no audit recorder, so no session.failed
		// row is written, which AgentState does write inline. Red when recordDriveRefused loses its
		// goroutine.
		held, err := f.pool.Begin(ctx)
		must(t, err)
		defer held.Rollback(ctx) //nolint:errcheck
		_, err = held.Exec(ctx, `LOCK TABLE admin_activity IN ACCESS EXCLUSIVE MODE`)
		must(t, err)
		handled := make(chan struct{})
		go func() {
			defer close(handled)
			report(f, id, `{"id":"`+drive+`","reason":"root_in_use","path":"/mnt/pool/old"}`)
		}()
		select {
		case <-handled:
		case <-time.After(10 * time.Second):
			t.Fatal("the failed report waits for the refused row")
		}
		got := f.get(t, id)
		if want := "Library drive " + drive + " is not available (root_in_use)."; got.State != StateFailed || deref(got.ErrorMessage) != want {
			t.Errorf("row state=%s error=%q, want failed and %q", got.State, deref(got.ErrorMessage), want)
		}
		must(t, held.Rollback(ctx))
		deadline := time.Now().Add(10 * time.Second)
		for refusals(t, f) == 0 && time.Now().Before(deadline) {
			time.Sleep(10 * time.Millisecond)
		}
		var ok bool
		must(t, f.pool.QueryRow(ctx, `SELECT count(*) = 1 AND bool_and(actor_user_id IS NULL AND target_id = $1
				AND details->>'path' = '/mnt/pool/old' AND (details->>'is_alias')::boolean AND details->>'session_id' = $2)
			FROM admin_activity WHERE action = 'library_drive.refused'`, old, id).Scan(&ok))
		if !ok {
			t.Error("no single refused row that names the retired drive, its alias and the session")
		}
	})
	// AgentState drops a report for a row it reads as ended, so the row fails between that read and
	// the transition, which then discards the classification.
	t.Run("a session another report failed on a drive first", func(t *testing.T) {
		f, drive := newDriveFixture(t)
		id := launched(t, f)
		wait, cancel := context.WithTimeout(ctx, 15*time.Second)
		defer cancel()
		first, err := f.pool.Begin(wait)
		must(t, err)
		defer first.Rollback(ctx) //nolint:errcheck
		_, err = first.Exec(wait, `UPDATE sessions SET state = 'failed', ended_at = now(), failure_code = $2 WHERE id = $1::uuid`,
			id, failureDriveUnavailable)
		must(t, err)
		handled := make(chan struct{})
		go func() {
			defer close(handled)
			report(f, id, `{"id":"`+drive+`","reason":"root_in_use","path":"`+driveRoot+`"}`)
		}()
		untilBlockedOnALock(t, wait, f.pool, "the second report")
		must(t, first.Commit(wait))
		select {
		case <-handled:
		case <-wait.Done():
			t.Fatal("the second report was never handled")
		}
		time.Sleep(200 * time.Millisecond)
		if n := refusals(t, f); n != 0 {
			t.Errorf("%d refused rows for a report on a row that had failed, want none", n)
		}
	})
	// recordDriveRefused returns before it starts anything for each of these.
	for what, payload := range map[string]string{
		"a reason that carries no path": `{"id":"%s","reason":"marker_missing","path":"/mnt/games"}`,
		"no path":                       `{"id":"%s","reason":"root_in_use"}`,
		"a path that is no string":      `{"id":"%s","reason":"root_in_use","path":7}`,
	} {
		t.Run(what, func(t *testing.T) {
			f, drive := newDriveFixture(t)
			id := launched(t, f)
			report(f, id, strings.Replace(payload, "%s", drive, 1))
			got := f.get(t, id)
			if msg := deref(got.ErrorMessage); got.State != StateFailed || !strings.HasPrefix(msg, "Library drive "+drive+" is not available (") {
				t.Errorf("row state=%s error=%q, want failed with the drive's text", got.State, msg)
			}
			time.Sleep(200 * time.Millisecond)
			if n := refusals(t, f); n != 0 {
				t.Errorf("%d refused rows, want none", n)
			}
		})
	}
	t.Run("a session that carries no drive", func(t *testing.T) {
		f, drive := newDriveFixture(t)
		must(t, exec(t, f.pool, `UPDATE library_drives SET enabled = false`))
		id := launched(t, f)
		report(f, id, `{"id":"`+drive+`","reason":"root_in_use","path":"`+driveRoot+`"}`)
		time.Sleep(200 * time.Millisecond)
		if n := refusals(t, f); n != 0 {
			t.Errorf("%d refused rows for a report whose classification is discarded, want none", n)
		}
	})
}
