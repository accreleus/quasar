package session

// share_steam_library_db_test.go — #1001: a desktop app with share_steam_library
// mounts the user's Steam data dir. The invariant under test: no two sessions
// ever mount one Steam data dir at once. Semantics: control-api.md §Storage.

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"slices"
	"strings"
	"testing"
	"time"

	"github.com/accreleus/quasar/control-plane/internal/agentws"
	"github.com/accreleus/quasar/control-plane/internal/storage"
)

// seedDesktop adds a managed-home desktop app, with sharing on or off.
func seedDesktop(t *testing.T, f *warmFixture, share bool) string {
	t.Helper()
	var id string
	must(t, f.pool.QueryRow(context.Background(), `INSERT INTO apps
		(name, default_encode_slots, default_width, default_height, default_fps, default_bitrate_kbps,
		 runtime_spec, managed_home, home_container_path, kind, share_steam_library)
		VALUES ('KDE', 1, 1280, 720, 60, 6000, '{"image":"kde:1"}', true, '/home/quasar', 'desktop', $1)
		RETURNING id::text`, share).Scan(&id))
	entitleAll(t, f.pool, id)
	return id
}

func (f *warmFixture) launch(t *testing.T, appID string) (LaunchResult, error) {
	t.Helper()
	return f.coord.LaunchByProfile(context.Background(), f.userID, LaunchParams{AppID: appID, DeviceID: f.deviceID})
}

func (f *warmFixture) mustLaunch(t *testing.T, appID string) LaunchResult {
	t.Helper()
	res, err := f.launch(t, appID)
	if err != nil {
		t.Fatalf("launch %s: %v", appID, err)
	}
	return res
}

// mountsOf is the dispatched spec's mounts for a session.
func (f *warmFixture) mountsOf(t *testing.T, sessionID string) []string {
	t.Helper()
	var spec struct {
		Mounts []string `json:"mounts"`
	}
	if err := json.Unmarshal(f.disp.assignFor(t, sessionID).App, &spec); err != nil {
		t.Fatalf("parse dispatched spec: %v", err)
	}
	return spec.Mounts
}

func (f *warmFixture) homeRef(t *testing.T, appID, hostID string) string {
	t.Helper()
	var ref string
	must(t, f.pool.QueryRow(context.Background(), `SELECT ref FROM user_homes
		WHERE user_id=$1::uuid AND app_id=$2::uuid AND host_id=$3::uuid`, f.userID, appID, hostID).Scan(&ref))
	return ref
}

func (f *warmFixture) claimHolder(t *testing.T, appID string) (holder, token string) {
	t.Helper()
	var h, tok *string
	must(t, f.pool.QueryRow(context.Background(), `SELECT
		(SELECT pending_home_session_id::text FROM managed_home_claims WHERE user_id=$1::uuid AND canonical_app_id=$2::uuid),
		(SELECT pending_home_token::text FROM managed_home_claims WHERE user_id=$1::uuid AND canonical_app_id=$2::uuid)`,
		f.userID, appID).Scan(&h, &tok))
	return deref(h), deref(tok)
}

func assertShareRefusalReason(t *testing.T, logs *syncBuffer, reason string) {
	t.Helper()
	if !strings.Contains(logs.String(), `msg="Steam library not shared" reason=`+reason+" ") {
		t.Errorf("missing Steam library refusal log with reason=%s", reason)
	}
}

func TestSharingDesktopLogsProviderAndHomeRefusals(t *testing.T) {
	for _, tc := range []struct {
		reason string
		setup  func(*testing.T, *warmFixture)
	}{
		{"no_unique_steam_provider", func(t *testing.T, f *warmFixture) {
			must(t, exec(t, f.pool, `UPDATE apps SET library_provider='' WHERE id=$1::uuid`, f.steam))
		}},
		{"steam_home_location_conflict", func(t *testing.T, f *warmFixture) {
			must(t, exec(t, f.pool, `INSERT INTO managed_home_claims
				(user_id, canonical_app_id, state, conflict_reason)
				VALUES ($1::uuid, $2::uuid, 'conflict', 'claim_owner_missing')`, f.userID, f.steam))
		}},
		{"steam_home_claim_conflict", func(t *testing.T, f *warmFixture) {
			holder := f.startedLaunch(t, f.steam)
			must(t, exec(t, f.pool, `UPDATE sessions SET state='stopped', ended_at=now() - interval '3 minutes'
				WHERE id=$1::uuid`, holder))
		}},
	} {
		t.Run(tc.reason, func(t *testing.T) {
			f := newWarmFixture(t, 8)
			desktop := seedDesktop(t, f, true)
			tc.setup(t, f)
			logs := captureDefaultLogs(t)

			res := f.mustLaunch(t, desktop)
			if res.Notice != noticeSharedUnavailable || res.Session.SharedHomeAppID != nil {
				t.Fatalf("notice=%q shared=%v, want the unavailable notice and no share", res.Notice, res.Session.SharedHomeAppID)
			}
			assertShareRefusalReason(t, logs, tc.reason)
		})
	}
}

func TestSharingDesktopMountsTheSteamLibraryAndLocksTheSteamFamily(t *testing.T) {
	f := newWarmFixture(t, 8)
	desktop := seedDesktop(t, f, true)
	tile := seedTile(t, f.pool, f.steam, "Hades", "1145360")

	res := f.mustLaunch(t, desktop)
	if res.Notice != "" || res.Session.SharedHomeAppID == nil || *res.Session.SharedHomeAppID != f.steam {
		t.Fatalf("launch notice=%q shared=%v, want the Steam app shared and no notice", res.Notice, res.Session.SharedHomeAppID)
	}
	want := []string{
		f.homeRef(t, desktop, f.hostID) + ":/home/quasar:rw",
		f.homeRef(t, f.steam, f.hostID) + "/.local/share/Steam:/home/quasar/.local/share/Steam:rw",
	}
	if got := f.mountsOf(t, res.Session.ID); !slices.Equal(got[len(got)-2:], want) {
		t.Fatalf("mounts = %v, want the own home then the Steam data dir last: %v", got, want)
	}
	ownHolder, ownToken := f.claimHolder(t, desktop)
	steamHolder, steamToken := f.claimHolder(t, f.steam)
	if ownHolder != res.Session.ID || steamHolder != res.Session.ID || ownToken == "" || steamToken != ownToken {
		t.Fatalf("holds own=%s/%s steam=%s/%s, want both held by %s under one token",
			ownHolder, ownToken, steamHolder, steamToken, res.Session.ID)
	}

	// The Steam parent and a tile are refused while the desktop runs, naming it.
	for _, app := range []string{f.steam, tile} {
		_, err := f.launch(t, app)
		var inUse *HomeInUseError
		if !errors.As(err, &inUse) || inUse.SessionID != res.Session.ID {
			t.Fatalf("Steam family launch %s = %v, want home_in_use naming the desktop", app, err)
		}
		if msg := homeInUseMessage(err, "live"); msg != "Your Steam library is open in the desktop. Close the desktop first." {
			t.Errorf("message = %q", msg)
		}
	}
	// So is the swap guard.
	if conflict, err := f.store.HasLiveUserAppSession(context.Background(), f.userID, f.steam, ""); err != nil || conflict == nil {
		t.Fatalf("swap guard = %v, %v; want the sharing desktop to hold the Steam home", conflict, err)
	}
	// A second sharing desktop is refused too.
	other := seedDesktop(t, f, true)
	if _, err := f.launch(t, other); !errors.Is(err, ErrHomeInUse) {
		t.Fatalf("second sharing desktop = %v, want home_in_use", err)
	}

	// The tombstone guard protects the library while the desktop mounts it.
	var steamHome string
	must(t, f.pool.QueryRow(context.Background(), `SELECT id::text FROM user_homes WHERE app_id=$1::uuid`, f.steam).Scan(&steamHome))
	if _, err := storage.NewLocal(f.pool, testHomeRoot).TombstoneHome(context.Background(), "", steamHome); !errors.Is(err, storage.ErrHomeInUse) {
		t.Fatalf("tombstone of the shared Steam home = %v, want home in use", err)
	}

	// One proved-unstarted release clears both holds.
	if err := f.store.ClearNewHomeHold(context.Background(), &HomeHoldDecision{Token: ownToken, Created: true,
		UserID: f.userID, AppID: desktop, SessionID: res.Session.ID}); err != nil {
		t.Fatal(err)
	}
	if h, _ := f.claimHolder(t, f.steam); h != "" {
		t.Errorf("Steam hold = %q after ClearNewHomeHold, want cleared with the own hold", h)
	}

	// After the desktop ends, Steam launches again.
	f.ended(t, res.Session.ID)
	f.mustLaunch(t, tile)
}

func TestRunningSteamGameRefusesTheSharingDesktop(t *testing.T) {
	f := newWarmFixture(t, 8)
	desktop := seedDesktop(t, f, true)
	game := f.runningTile(t)

	_, err := f.launch(t, desktop)
	var inUse *HomeInUseError
	if !errors.As(err, &inUse) || inUse.SessionID != game {
		t.Fatalf("sharing desktop with a Steam game running = %v, want home_in_use naming the game", err)
	}
	if msg := homeInUseMessage(err, "live"); msg != "Close your Steam game first." {
		t.Errorf("message = %q", msg)
	}
	var n int
	must(t, f.pool.QueryRow(context.Background(), `SELECT count(*) FROM sessions WHERE app_id=$1::uuid`, desktop).Scan(&n))
	if n != 0 {
		t.Errorf("refused launch left %d desktop rows", n)
	}

	f.ended(t, game)
	f.mustLaunch(t, desktop)
}

func TestSharingDesktopSupersedesParkedSteamAndWaitsForItToStop(t *testing.T) {
	f := newWarmFixture(t, 8)
	desktop := seedDesktop(t, f, true)
	k := f.park(t)

	// Refused with the retryable 503 while the parked Steam stops.
	for i := 0; i < 2; i++ {
		_, err := f.launch(t, desktop)
		var refused *ParkedClaimRefusedError
		if !errors.As(err, &refused) || !errors.Is(err, ErrCapacityExhausted) {
			t.Fatalf("attempt %d = %v, want the 503 parked refusal", i, err)
		}
		if got := readRow(t, f.pool, k); got.State != "stopping" || got.StopReason != StopReasonParkedSuperseded {
			t.Fatalf("parked row %+v, want stopping / parked_superseded", got)
		}
	}

	// Stopped but not yet proved gone: the launch waits for the proof.
	must(t, exec(t, f.pool, `UPDATE sessions SET state='stopped', ended_at=now() WHERE id=$1::uuid`, k))
	if h, _ := f.claimHolder(t, f.steam); h != k {
		t.Fatalf("Steam hold = %q, want the parked session %s until its qualified stop", h, k)
	}
	go func() {
		time.Sleep(400 * time.Millisecond)
		_, _ = f.pool.Exec(context.Background(), `UPDATE managed_home_claims SET pending_home_session_id=NULL,
			pending_home_token=NULL, pending_home_started_at=NULL WHERE pending_home_session_id=$1::uuid`, k)
	}()
	start := time.Now()
	res := f.mustLaunch(t, desktop)
	if waited := time.Since(start); waited < 300*time.Millisecond {
		t.Errorf("launch took %v, want it to wait for the parked Steam's proof", waited)
	}
	if res.Session.SharedHomeAppID == nil {
		t.Error("the desktop launched without its Steam library")
	}
}

func TestSharingDesktopOnAnotherHostThanSteamOpensWithoutIt(t *testing.T) {
	f := newWarmFixture(t, 8)
	desktop := seedDesktop(t, f, true)
	host2, _ := addHost(t, f.pool, "host-2", 8)
	provisionHome(t, f.pool, f.userID, desktop, host2)
	logs := captureDefaultLogs(t)

	res := f.mustLaunch(t, desktop)
	if res.Notice != noticeSharedOtherHost || res.Session.SharedHomeAppID != nil {
		t.Fatalf("notice=%q shared=%v, want no sharing and the other-host notice", res.Notice, res.Session.SharedHomeAppID)
	}
	assertShareRefusalReason(t, logs, "steam_home_other_host")
	if deref(res.Session.HostID) != host2 {
		t.Errorf("desktop placed on %s, want its own home's host %s", deref(res.Session.HostID), host2)
	}
	for _, m := range f.mountsOf(t, res.Session.ID) {
		if strings.Contains(m, ".local/share/Steam") {
			t.Errorf("mount %q dispatched without sharing", m)
		}
	}
	if h, _ := f.claimHolder(t, f.steam); h != "" {
		t.Errorf("Steam hold = %q, want untouched", h)
	}
	// Steam stays launchable: nothing holds its home.
	f.mustLaunch(t, f.steam)
}

func TestSharingDesktopWithNoHomeIsPlacedOnTheSteamHost(t *testing.T) {
	f := newWarmFixture(t, 8)
	desktop := seedDesktop(t, f, true)
	host2, gpu2 := addHost(t, f.pool, "host-2", 8)
	// Move the Steam home to host-2 and load it, so spread placement alone would
	// pick the seed host.
	must(t, exec(t, f.pool, `DELETE FROM managed_home_claims; DELETE FROM user_homes`))
	provisionHome(t, f.pool, f.userID, f.steam, host2)
	insertParked(t, f.pool, warmUser(t, f.pool, "load"), f.steam, host2, gpu2, 4, "10 minutes")

	res := f.mustLaunch(t, desktop)
	if deref(res.Session.HostID) != host2 || res.Session.SharedHomeAppID == nil {
		t.Fatalf("placed on %s shared=%v, want the Steam home's host %s with sharing", deref(res.Session.HostID), res.Session.SharedHomeAppID, host2)
	}
}

func TestSharingDesktopCreatesTheSteamHomeWhenThereIsNone(t *testing.T) {
	f := newWarmFixture(t, 8)
	desktop := seedDesktop(t, f, true)
	must(t, exec(t, f.pool, `DELETE FROM managed_home_claims; DELETE FROM user_homes`))

	res := f.mustLaunch(t, desktop)
	if res.Session.SharedHomeAppID == nil || res.Notice != "" {
		t.Fatalf("shared=%v notice=%q, want the Steam library shared", res.Session.SharedHomeAppID, res.Notice)
	}
	mounts := f.mountsOf(t, res.Session.ID)
	steamRef := f.homeRef(t, f.steam, f.hostID)
	if !strings.HasPrefix(mounts[len(mounts)-1], steamRef+"/.local/share/Steam:") {
		t.Errorf("mounts = %v, want the new Steam home %s mounted", mounts, steamRef)
	}
	var claimHost string
	must(t, f.pool.QueryRow(context.Background(), `SELECT host_id::text FROM managed_home_claims
		WHERE canonical_app_id=$1::uuid`, f.steam).Scan(&claimHost))
	if claimHost != f.hostID {
		t.Errorf("Steam claim on %s, want the desktop's host %s", claimHost, f.hostID)
	}
}

func TestDesktopWithSharingOffIsUnchanged(t *testing.T) {
	f := newWarmFixture(t, 8)
	desktop := seedDesktop(t, f, false)
	game := f.runningTile(t)

	res := f.mustLaunch(t, desktop)
	if res.Notice != "" || res.Session.SharedHomeAppID != nil {
		t.Fatalf("notice=%q shared=%v, want neither", res.Notice, res.Session.SharedHomeAppID)
	}
	mounts := f.mountsOf(t, res.Session.ID)
	if len(mounts) != 1 || mounts[0] != f.homeRef(t, desktop, f.hostID)+":/home/quasar:rw" {
		t.Errorf("mounts = %v, want only the desktop's own home", mounts)
	}
	if h, _ := f.claimHolder(t, f.steam); h != game {
		t.Errorf("Steam hold = %q, want the game's own %s", h, game)
	}
}

func TestShareSteamLibraryIsRefusedOnATileOrAProvider(t *testing.T) {
	f := newWarmFixture(t, 8)
	tile := seedTile(t, f.pool, f.steam, "Hades", "1145360")
	for _, id := range []string{tile, f.steam} {
		if err := exec(t, f.pool, `UPDATE apps SET share_steam_library=true WHERE id=$1::uuid`, id); err == nil ||
			!strings.Contains(err.Error(), "apps_share_steam_library_ck") {
			t.Errorf("share_steam_library on %s: err = %v, want apps_share_steam_library_ck", id, err)
		}
	}
}

// The guard alone, with no hold: rows written directly, as a legacy agent that
// takes no holds would leave them.
func TestSingleWriterGuardCountsASharedHome(t *testing.T) {
	f := newWarmFixture(t, 8)
	desktop := seedDesktop(t, f, true)
	ctx := context.Background()
	var live string
	must(t, f.pool.QueryRow(ctx, `INSERT INTO sessions (user_id, app_id, host_id, gpu_id, state, width, height,
		fps, bitrate_kbps, h264_profile, reserved_encode_slots, assigned_at, started_at, shared_home_app_id)
		VALUES ($1::uuid, $2::uuid, $3::uuid, $4::uuid, 'running', 1280, 720, 60, 6000, 'constrained-baseline',
		        1, now(), now(), $5::uuid) RETURNING id::text`,
		f.userID, desktop, f.hostID, f.gpuID, f.steam).Scan(&live))

	p := launchParams(f.seedIDs)
	p.AppID, p.HomeAppID, p.ManagedHome = f.steam, f.steam, true
	_, err := f.store.ScheduleAndCreate(ctx, p)
	var inUse *HomeInUseError
	if !errors.As(err, &inUse) || inUse.SessionID != live || !inUse.holderShares {
		t.Fatalf("Steam launch beside a sharing desktop = %v, want home_in_use naming it", err)
	}
}

func TestSharingLaunchIsRefusedByALiveSteamSessionWithoutAHold(t *testing.T) {
	f := newWarmFixture(t, 8)
	desktop := seedDesktop(t, f, true)
	ctx := context.Background()
	var game string
	must(t, f.pool.QueryRow(ctx, `INSERT INTO sessions (user_id, app_id, host_id, gpu_id, state, width, height,
		fps, bitrate_kbps, h264_profile, reserved_encode_slots, assigned_at, started_at)
		VALUES ($1::uuid, $2::uuid, $3::uuid, $4::uuid, 'running', 1920, 1080, 60, 12000, 'constrained-baseline',
		        2, now(), now()) RETURNING id::text`, f.userID, f.steam, f.hostID, f.gpuID).Scan(&game))

	p := launchParams(f.seedIDs)
	p.AppID, p.HomeAppID, p.ManagedHome, p.SharedHomeAppID = desktop, desktop, true, f.steam
	_, err := f.store.ScheduleAndCreate(ctx, p)
	var inUse *HomeInUseError
	if !errors.As(err, &inUse) || inUse.SessionID != game || !inUse.forShared {
		t.Fatalf("sharing launch beside a Steam game = %v, want home_in_use naming the game", err)
	}
}

// #1880: a Steam session that ended before its host finished ending it still
// holds the Steam home, so a sharing desktop is refused. It does not open
// without the library.
func TestSharingLaunchIsRefusedWhileTheSteamHomeIsHeldByAnUnfinishedTeardown(t *testing.T) {
	f := newWarmFixture(t, 8)
	desktop := seedDesktop(t, f, true)
	ctx := context.Background()
	withHomeHoldSettleWait(t, 0)
	var game string
	must(t, f.pool.QueryRow(ctx, `INSERT INTO sessions (user_id, app_id, host_id, gpu_id, state, width, height,
		fps, bitrate_kbps, h264_profile, reserved_encode_slots, assigned_at, started_at)
		VALUES ($1::uuid, $2::uuid, $3::uuid, $4::uuid, 'running', 1920, 1080, 60, 12000, 'constrained-baseline',
		        2, now(), now()) RETURNING id::text`, f.userID, f.steam, f.hostID, f.gpuID).Scan(&game))
	_, err := f.pool.Exec(ctx, `UPDATE sessions SET state = 'stopped', ended_at = now(), end_reason = 'other',
		teardown_held = true WHERE id = $1::uuid`, game)
	must(t, err)

	p := launchParams(f.seedIDs)
	p.AppID, p.HomeAppID, p.ManagedHome, p.SharedHomeAppID = desktop, desktop, true, f.steam
	sess, err := f.store.ScheduleAndCreate(ctx, p)
	var settling *homeHoldSettlingError
	if !errors.Is(err, ErrHomeConflict) || !errors.As(err, &settling) || !settling.teardown || settling.holder != game {
		t.Fatalf("sharing launch beside a held Steam home = session %q, %v; want home_conflict naming %s as an unfinished teardown",
			sess.ID, err, game)
	}
}

// --- round 2: swaps, placement, pre-agent failure, hold-free storage guards ----

func (f *warmFixture) startedLaunch(t *testing.T, appID string) string {
	t.Helper()
	res := f.mustLaunch(t, appID)
	f.disp.waitFor(t, "start")
	f.running(t, res.Session.ID)
	return res.Session.ID
}

// #1232, amendment 62: a sharing desktop swaps back into the Steam family, and
// the commit keeps the Steam hold the target now mounts as its own home.
func TestSwapFromASharingDesktopIntoSteamKeepsTheSteamHold(t *testing.T) {
	for _, name := range []string{"parent", "tile"} {
		t.Run(name, func(t *testing.T) {
			f := newWarmFixture(t, 8)
			desktop := seedDesktop(t, f, true)
			must(t, exec(t, f.pool, `UPDATE apps SET default_encode_slots=2 WHERE id=$1::uuid`, desktop))
			target := f.steam
			if name == "tile" {
				target = seedTile(t, f.pool, f.steam, "Hades", "1145360")
			}
			sess := f.startedLaunch(t, desktop)

			if _, err := f.coord.Swap(context.Background(), sess, target); err != nil {
				t.Fatalf("swap of a sharing desktop into the Steam family: %v", err)
			}
			f.disp.waitFor(t, "swap")
			f.commitSwap(t, sess)
			if h, _ := f.claimHolder(t, f.steam); h != sess {
				t.Errorf("Steam hold = %q after the swap completed, want kept by %s", h, sess)
			}
			if got := f.sharingOf(t, sess); got != "" {
				t.Errorf("shared_home_app_id = %q after swapping into Steam, want NULL", got)
			}
		})
	}
}

// Another session's open library still refuses a swap into the Steam family or
// into a sharing app; only the swapping session is exempt from itself.
func TestSwapIsRefusedWhileAnotherSessionSharesTheLibrary(t *testing.T) {
	f := newWarmFixture(t, 8)
	sharing := seedDesktop(t, f, true)
	second := seedDesktop(t, f, true)
	mine := seedDesktop(t, f, false)
	must(t, exec(t, f.pool, `UPDATE apps SET default_encode_slots=2 WHERE id=$1::uuid`, mine))
	holder := f.startedLaunch(t, sharing)
	sess := f.startedLaunch(t, mine)

	for _, target := range []string{f.steam, second} {
		_, err := f.coord.Swap(context.Background(), sess, target)
		var inUse *HomeInUseError
		if !errors.As(err, &inUse) || inUse.SessionID != holder || homeInUseReason(err) != "steam_library_open_in_desktop" {
			t.Fatalf("swap into %s beside a sharing desktop = %v, want home_in_use steam_library_open_in_desktop naming %s", target, err, holder)
		}
		if got := readRow(t, f.pool, sess); got.Detail == swapDetailInProgress {
			t.Error("a refused swap left the session marked swapping")
		}
	}
}

// swapMounts is the last session_swap_app's mounts.
func (f *warmFixture) swapMounts(t *testing.T) []string {
	t.Helper()
	f.disp.mu.Lock()
	defer f.disp.mu.Unlock()
	if len(f.disp.swaps) == 0 {
		t.Fatal("no swap was dispatched")
	}
	var spec struct {
		Mounts []string `json:"mounts"`
	}
	if err := json.Unmarshal(f.disp.swaps[len(f.disp.swaps)-1].App, &spec); err != nil {
		t.Fatalf("parse swap spec: %v", err)
	}
	return spec.Mounts
}

// sharingOf is the session row's shared_home_app_id, "" for none.
func (f *warmFixture) sharingOf(t *testing.T, sessionID string) string {
	t.Helper()
	var shared *string
	must(t, f.pool.QueryRow(context.Background(),
		`SELECT shared_home_app_id::text FROM sessions WHERE id=$1::uuid`, sessionID).Scan(&shared))
	return deref(shared)
}

// commitSwap delivers the agent's "swap complete" for a session, as the agent
// does once the outgoing container is stopped and the new app has presented.
func (f *warmFixture) commitSwap(t *testing.T, sessionID string) {
	t.Helper()
	f.coord.AgentState(context.Background(), f.hostID,
		agentws.SessionStateMsg{SessionID: sessionID, State: "running", Detail: swapDetailComplete})
}

// waitSteamHold waits for the Steam claim's holder to become want, for the
// release paths that run on the swap's own goroutine.
func (f *warmFixture) waitSteamHold(t *testing.T, want string) {
	t.Helper()
	deadline := time.Now().Add(5 * time.Second)
	for time.Now().Before(deadline) {
		if h, _ := f.claimHolder(t, f.steam); h == want {
			return
		}
		time.Sleep(20 * time.Millisecond)
	}
	h, _ := f.claimHolder(t, f.steam)
	t.Fatalf("Steam hold = %q, want %q", h, want)
}

// steamClaimCount is the user's Steam claim rows (0 or 1).
func (f *warmFixture) steamClaimCount(t *testing.T) int {
	t.Helper()
	var n int
	must(t, f.pool.QueryRow(context.Background(), `SELECT count(*) FROM managed_home_claims
		WHERE user_id=$1::uuid AND canonical_app_id=$2::uuid`, f.userID, f.steam).Scan(&n))
	return n
}

// #1006: a sharing desktop reached by a swap mounts the library exactly as a
// launch of it does, and the session records the Steam home only once the agent
// has completed the swap.
func TestSwapIntoASharingDesktopMountsTheSteamLibrary(t *testing.T) {
	f := newWarmFixture(t, 8)
	desktop := seedDesktop(t, f, true)
	sess := f.startedLaunch(t, f.steam)

	if _, err := f.coord.Swap(context.Background(), sess, desktop); err != nil {
		t.Fatalf("swap into a sharing desktop: %v", err)
	}
	f.disp.waitFor(t, "swap")
	want := []string{
		f.homeRef(t, desktop, f.hostID) + ":/home/quasar:rw",
		f.homeRef(t, f.steam, f.hostID) + "/.local/share/Steam:/home/quasar/.local/share/Steam:rw",
	}
	if got := f.swapMounts(t); len(got) != len(want) || !slices.Equal(got, want) {
		t.Fatalf("swap mounts = %v, want the target's own home then the Steam data dir last: %v", got, want)
	}
	// One Steam at a time: both homes are held by this session while the swap is
	// in flight, so nothing else may take either.
	if h, _ := f.claimHolder(t, desktop); h != sess {
		t.Errorf("desktop hold = %q, want the swapping session %s", h, sess)
	}
	if h, _ := f.claimHolder(t, f.steam); h != sess {
		t.Errorf("Steam hold = %q, want the swapping session %s", h, sess)
	}
	// Nothing is claimed on the row until the agent proves the swap.
	if got := f.sharingOf(t, sess); got != "" {
		t.Errorf("shared_home_app_id = %s before the swap completed, want NULL", got)
	}

	f.commitSwap(t, sess)
	if got := f.sharingOf(t, sess); got != f.steam {
		t.Errorf("shared_home_app_id = %q after the swap, want %s", got, f.steam)
	}
	// The Steam family now reads as in use by the desktop, as after a launch.
	conflict, err := f.store.HasLiveUserAppSession(context.Background(), f.userID, f.steam, "")
	if err != nil || conflict == nil || conflict.SessionID != sess || !conflict.holderShares {
		t.Fatalf("Steam guard after the swap = %+v, %v; want home_in_use naming the desktop", conflict, err)
	}
}

// A live Steam game elsewhere refuses a swap into a sharing desktop, naming it.
func TestSwapIntoASharingDesktopIsRefusedWhileASteamGameRuns(t *testing.T) {
	f := newWarmFixture(t, 8)
	desktop := seedDesktop(t, f, true)
	mine := seedDesktop(t, f, false)
	sess := f.startedLaunch(t, mine)
	game := f.runningTile(t)

	_, err := f.coord.Swap(context.Background(), sess, desktop)
	var inUse *HomeInUseError
	if !errors.As(err, &inUse) || inUse.SessionID != game || homeInUseReason(err) != "steam_game_running" {
		t.Fatalf("swap into a sharing desktop beside a Steam game = %v, want home_in_use steam_game_running naming %s", err, game)
	}
	if msg := homeInUseMessage(err, "live"); msg != "Close your Steam game first." {
		t.Errorf("message = %q", msg)
	}
	if got := readRow(t, f.pool, sess); got.State != "running" || got.Detail == swapDetailInProgress {
		t.Errorf("refused swap left the session %+v", got)
	}
	var n int
	must(t, f.pool.QueryRow(context.Background(), `SELECT count(*) FROM sessions WHERE app_id=$1::uuid`, desktop).Scan(&n))
	if n != 0 {
		t.Errorf("refused swap left %d desktop session row(s)", n)
	}
}

// A parked Hot Loading Steam holds the library a swap target needs: it is
// superseded and the swap answers the retryable home_in_use, as a launch does.
func TestSwapIntoASharingDesktopSupersedesAParkedSteam(t *testing.T) {
	f := newWarmFixture(t, 8)
	desktop := seedDesktop(t, f, true)
	mine := seedDesktop(t, f, false)
	// Park first: warm Steam refuses to warm beside a live session of any kind.
	k := f.park(t)
	sess := f.startedLaunch(t, mine)

	_, err := f.coord.Swap(context.Background(), sess, desktop)
	var inUse *HomeInUseError
	if !errors.As(err, &inUse) || !inUse.Stopping || inUse.SessionID != "" || homeInUseReason(err) != "" {
		t.Fatalf("swap into a sharing desktop beside a parked Steam = %v, want home_in_use, stopping, unnamed", err)
	}
	if got := readRow(t, f.pool, k); got.State != "stopping" || got.StopReason != StopReasonParkedSuperseded {
		t.Fatalf("parked row %+v, want stopping / parked_superseded", got)
	}
	if got := readRow(t, f.pool, sess); got.Detail == swapDetailInProgress {
		t.Error("a superseded-parked refusal left the session marked swapping")
	}

	// Stopped and unheld, the retried swap takes the library.
	f.ended(t, k)
	if _, err := f.coord.Swap(context.Background(), sess, desktop); err != nil {
		t.Fatalf("retried swap after the parked Steam stopped: %v", err)
	}
	f.disp.waitFor(t, "swap")
	if got := f.swapMounts(t); !strings.Contains(strings.Join(got, " "), ".local/share/Steam") {
		t.Fatalf("retried swap mounts = %v, want the Steam data dir", got)
	}
}

// #1006: a console auto-start of a sharing desktop mounts the library too.
func TestConsoleAutoStartOfASharingDesktopMountsTheSteamLibrary(t *testing.T) {
	f := newWarmFixture(t, 8)
	desktop := seedDesktop(t, f, true)
	must(t, exec(t, f.pool, `UPDATE apps SET runtime_spec = runtime_spec || '{"direct_display":true}'::jsonb
		WHERE id = $1::uuid`, desktop))

	id, err := f.coord.LaunchConsoleSession(context.Background(), f.hostID, f.userID, desktop, "local_only", 1280, 720, 60)
	if err != nil {
		t.Fatalf("console auto-start of a sharing desktop: %v", err)
	}
	want := []string{
		f.homeRef(t, desktop, f.hostID) + ":/home/quasar:rw",
		f.homeRef(t, f.steam, f.hostID) + "/.local/share/Steam:/home/quasar/.local/share/Steam:rw",
	}
	if got := f.mountsOf(t, id); len(got) != len(want) || !slices.Equal(got, want) {
		t.Fatalf("console mounts = %v, want the own home then the Steam data dir last: %v", got, want)
	}
	if got := f.sharingOf(t, id); got != f.steam {
		t.Errorf("shared_home_app_id = %q, want %s", got, f.steam)
	}
	if conflict, err := f.store.HasLiveUserAppSession(context.Background(), f.userID, f.steam, ""); err != nil || conflict == nil {
		t.Fatalf("Steam guard after the console auto-start = %v, %v; want the auto-started desktop", conflict, err)
	}
}

// #1006: swapping away from a sharing desktop releases the Steam home's hold
// once the agent has completed the swap — the outgoing container is gone by
// then — instead of holding it until the session ends.
func TestSwapAwayFromASharingDesktopReleasesTheSteamHold(t *testing.T) {
	f := newWarmFixture(t, 8)
	desktop := seedDesktop(t, f, true)
	other := seedDesktop(t, f, false)
	sess := f.startedLaunch(t, desktop)
	if h, _ := f.claimHolder(t, f.steam); h != sess {
		t.Fatalf("Steam hold = %q, want the sharing desktop %s", h, sess)
	}

	if _, err := f.coord.Swap(context.Background(), sess, other); err != nil {
		t.Fatalf("swap away from a sharing desktop: %v", err)
	}
	f.disp.waitFor(t, "swap")
	for _, m := range f.swapMounts(t) {
		if strings.Contains(m, ".local/share/Steam") {
			t.Errorf("swap target mount %q: the target does not share", m)
		}
	}
	// The desktop still mounts the library until the agent reports the swap
	// complete, so the hold is still there.
	if h, _ := f.claimHolder(t, f.steam); h != sess {
		t.Errorf("Steam hold = %q before the swap completed, want it still held by %s", h, sess)
	}

	f.commitSwap(t, sess)
	if h, _ := f.claimHolder(t, f.steam); h != "" {
		t.Errorf("Steam hold = %q after the swap completed, want released", h)
	}
	if got := f.sharingOf(t, sess); got != "" {
		t.Errorf("shared_home_app_id = %q after swapping away, want NULL", got)
	}
	if conflict, err := f.store.HasLiveUserAppSession(context.Background(), f.userID, f.steam, ""); err != nil || conflict != nil {
		t.Fatalf("Steam guard after swapping away = %v, %v; want nothing holding the Steam home", conflict, err)
	}
}

// A Steam home on another host is not this swap's to touch: the share is
// dropped inside the guard, before anything is stopped or refused for it. Driven
// at the swapper, because a coordinator Swap into any non-Steam app separately
// supersedes the owner's parked Steam (control-api.md §Warm Steam, "Non-Steam
// apps") — a different, documented rule, which must not hide what this one does.
func TestSwapIntoASharingDesktopOnAnotherHostThanSteamRunsWithoutIt(t *testing.T) {
	f := newWarmFixture(t, 8)
	desktop := seedDesktop(t, f, true)
	mine := seedDesktop(t, f, false)
	// Launched while host-1 is the only host: spread placement, not the test,
	// decides the session's host otherwise.
	sess := f.startedLaunch(t, mine)
	host2, gpu2 := addHost(t, f.pool, "host-2", 8)
	// The user's Steam side lives on host 2: its claim, its home, and a parked
	// Steam holding the claim there (a launch of another app does not touch it,
	// and warm Steam will not warm beside a live session, so it is written here).
	k := insertParked(t, f.pool, f.userID, f.steam, host2, gpu2, 2, "10 minutes")
	must(t, exec(t, f.pool, `UPDATE user_homes SET host_id=$3::uuid WHERE user_id=$1::uuid AND app_id=$2::uuid`,
		f.userID, f.steam, host2))
	must(t, exec(t, f.pool, `INSERT INTO managed_home_claims
		(user_id, canonical_app_id, host_id, state, pending_home_session_id, pending_home_token, pending_home_started_at)
		VALUES ($1::uuid, $2::uuid, $3::uuid, 'reserved', $4::uuid, gen_random_uuid(), now())
		ON CONFLICT (user_id, canonical_app_id) DO UPDATE SET host_id=EXCLUDED.host_id,
			pending_home_session_id=EXCLUDED.pending_home_session_id, pending_home_token=EXCLUDED.pending_home_token,
			pending_home_started_at=EXCLUDED.pending_home_started_at`, f.userID, f.steam, host2, k))
	if h, _ := f.claimHolder(t, f.steam); h != k {
		t.Fatalf("Steam hold = %q, want the parked Steam %s", h, k)
	}
	swapped, err := f.coord.swapper.Swap(context.Background(), sess, desktop)
	if err != nil {
		t.Fatalf("swap into a sharing desktop whose Steam home is on another host: %v", err)
	}
	f.disp.waitFor(t, "swap")
	for _, m := range f.swapMounts(t) {
		if strings.Contains(m, ".local/share/Steam") {
			t.Errorf("swap target mount %q: the library is on another host", m)
		}
	}
	// Nothing of the user's Steam side was stopped, refused or re-homed for a
	// library this swap was never going to mount.
	if n := f.disp.stopsFor(k); n != 0 {
		t.Errorf("dispatched %d stop(s) for the parked Steam %s", n, k)
	}
	if got := readRow(t, f.pool, k); got.State != "running" || got.StopReason != "" {
		t.Errorf("parked row %+v, want it left running and untouched", got)
	}
	if h, _ := f.claimHolder(t, f.steam); h != k {
		t.Errorf("Steam hold = %q, want the parked Steam %s untouched", h, k)
	}
	f.commitSwap(t, swapped.ID)
	if got := f.sharingOf(t, sess); got != "" {
		t.Errorf("shared_home_app_id = %q after the swap, want NULL", got)
	}
}

// A swap back into a sharing desktop the session already holds reuses the own
// hold but takes a NEW Steam hold; a pre-agent failure must release the Steam
// one, and leave the reused own one alone. Both proven-no-side-effect paths:
// the agent's explicit rejection, and a target spec that cannot be built.
func TestSwapBackIntoASharingDesktopReleasesItsNewSteamHold(t *testing.T) {
	for _, tc := range []struct {
		name      string
		breakSwap func(t *testing.T, f *warmFixture, sess, desktop string)
	}{
		{"agent rejection", func(t *testing.T, f *warmFixture, sess, desktop string) {
			f.disp.setReject("swap")
			if _, err := f.coord.Swap(context.Background(), sess, desktop); err != nil {
				t.Fatalf("swap back into the sharing desktop: %v", err)
			}
			f.disp.waitFor(t, "swap")
			f.waitSteamHold(t, "") // released on the dispatch goroutine
			// The goroutine writes the rejected detail after the hold release: wait for that last write.
			for deadline := time.Now().Add(5 * time.Second); readRow(t, f.pool, sess).Detail != swapDetailRejected && time.Now().Before(deadline); {
				time.Sleep(20 * time.Millisecond)
			}
		}},
		{"target spec failure", func(t *testing.T, f *warmFixture, sess, desktop string) {
			must(t, exec(t, f.pool, `UPDATE apps SET home_container_path='home' WHERE id=$1::uuid`, desktop))
			if _, err := f.coord.Swap(context.Background(), sess, desktop); err == nil {
				t.Fatal("swap into a target whose home mount cannot be built succeeded")
			}
			if h, _ := f.claimHolder(t, f.steam); h != "" {
				t.Errorf("Steam hold = %q after the spec failed, want released", h)
			}
		}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			f := newWarmFixture(t, 8)
			desktop := seedDesktop(t, f, true)
			other := seedDesktop(t, f, false)
			sess := f.startedLaunch(t, desktop)

			// Away and committed: the Steam hold goes, the desktop's own hold stays.
			if _, err := f.coord.Swap(context.Background(), sess, other); err != nil {
				t.Fatalf("swap away from the sharing desktop: %v", err)
			}
			f.disp.waitFor(t, "swap")
			f.commitSwap(t, sess)
			if h, _ := f.claimHolder(t, f.steam); h != "" {
				t.Fatalf("Steam hold = %q after swapping away, want released", h)
			}
			if h, _ := f.claimHolder(t, desktop); h != sess {
				t.Fatalf("desktop hold = %q, want the session's own reused hold %s", h, sess)
			}

			tc.breakSwap(t, f, sess, desktop)

			// The reused own hold is not this swap's to release: no proof covers
			// the container that mounted it before.
			if h, _ := f.claimHolder(t, desktop); h != sess {
				t.Errorf("desktop hold = %q after the failed swap back, want the reused own hold kept", h)
			}
			if got := readRow(t, f.pool, sess); got.Detail != swapDetailRejected {
				t.Errorf("session detail = %q after the failed swap, want %q", got.Detail, swapDetailRejected)
			}
		})
	}
}

// A swap that never reaches the agent releases the unused Steam claim its guard
// created, so it cannot pin the user's Steam to that host with no data there.
func TestSwapThatNeverReachesTheAgentReleasesAnUnusedSteamClaim(t *testing.T) {
	f := newWarmFixture(t, 8)
	desktop := seedDesktop(t, f, true)
	mine := seedDesktop(t, f, false)
	// No Steam home yet: the guard provisions the claim, and nothing backs it.
	must(t, exec(t, f.pool, `DELETE FROM managed_home_claims; DELETE FROM user_homes`))
	sess := f.startedLaunch(t, mine)
	if n := f.steamClaimCount(t); n != 0 {
		t.Fatalf("Steam claims = %d before the swap, want none", n)
	}
	must(t, exec(t, f.pool, `UPDATE apps SET home_container_path='home' WHERE id=$1::uuid`, desktop))

	if _, err := f.coord.Swap(context.Background(), sess, desktop); err == nil {
		t.Fatal("swap into a target whose home mount cannot be built succeeded")
	}
	if n := f.steamClaimCount(t); n != 0 {
		t.Errorf("Steam claims = %d after a swap that never reached the agent, want the unused claim released", n)
	}
}

// A failed swap's unused-claim cleanup does not delete a Steam claim another of
// the user's sessions may be about to mount: that session's swap target exists
// only in memory until its commit, and on a connection that takes no holds
// nothing on the claim itself marks it.
func TestUnusedClaimCleanupKeepsAClaimASwappingSessionTargets(t *testing.T) {
	f := newWarmFixture(t, 8)
	mine := seedDesktop(t, f, false)
	other := seedDesktop(t, f, false)
	a := f.startedLaunch(t, mine)
	b := f.startedLaunch(t, other)
	ctx := context.Background()
	// No Steam home: the claim exists only as a reservation, backed by nothing.
	must(t, exec(t, f.pool, `DELETE FROM managed_home_claims WHERE canonical_app_id=$1::uuid`, f.steam))
	must(t, exec(t, f.pool, `DELETE FROM user_homes WHERE app_id=$1::uuid`, f.steam))

	// B's swap into Steam commits its guard and has not dispatched; the
	// connection takes no holds, so only the durable `swapping` state marks it.
	app, err := f.store.GetLaunchApp(ctx, f.steam)
	must(t, err)
	if _, err := f.store.GuardHomeForSwapWithHold(ctx, b, f.userID, app, f.hostID, false, ""); err != nil {
		t.Fatalf("guard B's swap: %v", err)
	}
	if n := f.steamClaimCount(t); n != 1 {
		t.Fatalf("Steam claims = %d after B's guard, want the reservation it took", n)
	}
	if got := readRow(t, f.pool, b); got.Detail != swapDetailInProgress {
		t.Fatalf("B detail = %q, want %q", got.Detail, swapDetailInProgress)
	}

	// A's own failed swap cleans up the same Steam claim: it survives while B's
	// swap is unresolved.
	if err := f.store.releaseUnusedSwapSharedClaim(ctx, a, f.steam); err != nil {
		t.Fatalf("cleanup beside B's pending swap: %v", err)
	}
	if n := f.steamClaimCount(t); n != 1 {
		t.Errorf("Steam claims = %d, want the claim B may mount kept", n)
	}

	// Resolved, the same cleanup deletes it: the guard is the only thing that held it.
	must(t, exec(t, f.pool, `UPDATE sessions SET state_detail=NULL WHERE id=$1::uuid`, b))
	if err := f.store.releaseUnusedSwapSharedClaim(ctx, a, f.steam); err != nil {
		t.Fatalf("cleanup after B's swap resolved: %v", err)
	}
	if n := f.steamClaimCount(t); n != 0 {
		t.Errorf("Steam claims = %d after B's swap resolved, want the unused claim released", n)
	}
}

// #1253: a swap into a sharing desktop owns the Steam claim from its guard
// through its hold. An epoch without cleanup can take none and the row records
// the share only at the commit, so there the swap runs without the library.
func TestSwapIntoASharingDesktopSharesOnlyWithAHold(t *testing.T) {
	for _, capable := range []bool{true, false} {
		t.Run(fmt.Sprintf("capable=%v", capable), func(t *testing.T) {
			f := newWarmFixture(t, 8)
			sharingA := seedDesktop(t, f, true)
			sharingB := seedDesktop(t, f, true)
			a := f.startedLaunch(t, seedDesktop(t, f, false))
			b := f.startedLaunch(t, seedDesktop(t, f, false))
			ctx := context.Background()
			if !capable { // a legacy agent's launches took no holds
				must(t, exec(t, f.pool, `UPDATE managed_home_claims SET pending_home_session_id=NULL,
					pending_home_token=NULL, pending_home_started_at=NULL`))
			}
			appA, err := f.store.GetLaunchApp(ctx, sharingA)
			must(t, err)
			appB, err := f.store.GetLaunchApp(ctx, sharingB)
			must(t, err)
			logs := captureDefaultLogs(t)
			guard, err := f.store.GuardHomeForSwapWithHold(ctx, a, f.userID, appA, f.hostID, capable, f.steam)
			must(t, err)
			guardB, errB := f.store.GuardHomeForSwapWithHold(ctx, b, f.userID, appB, f.hostID, capable, f.steam)
			p := launchParams(f.seedIDs)
			p.AppID, p.HomeAppID, p.ManagedHome = f.steam, f.steam, true
			_, errSteam := f.store.ScheduleAndCreate(ctx, p)

			if capable {
				if guard.sharedID != f.steam {
					t.Fatalf("capable guard shared %q, want the Steam home", guard.sharedID)
				}
				for name, err := range map[string]error{"sharing swap": errB, "steam launch": errSteam} {
					var inUse *HomeInUseError
					if !errors.As(err, &inUse) || inUse.SessionID != a {
						t.Errorf("%s beside A's swap = %v, want home_in_use naming %s", name, err, a)
					}
				}
				return
			}
			if guard.sharedID != "" || guard.notice != noticeSharedUnavailable || guard.sharedHold != nil {
				t.Fatalf("legacy guard = %+v, want no share and the notice", guard)
			}
			assertShareRefusalReason(t, logs, "agent_cannot_hold")
			if h, _ := f.claimHolder(t, f.steam); h != "" {
				t.Errorf("Steam hold = %q after a legacy swap, want none", h)
			}
			if errB != nil || guardB.sharedID != "" {
				t.Errorf("second legacy sharing swap = %+v, %v; want admitted without the library", guardB, errB)
			}
			if errSteam != nil {
				t.Errorf("Steam launch beside legacy swaps that do not share = %v, want admitted", errSteam)
			}
		})
	}
}

// #1253 review: the claim's sticky legacy_unprotected_dispatch is history, not
// a capability. A pre-0090 Steam claim beside a capable swap into an unmanaged
// app refuses nothing.
func TestSwapIntoAnUnmanagedAppBesideALegacyMarkedSteamClaimRefusesNothing(t *testing.T) {
	f := newWarmFixture(t, 8)
	ctx := context.Background()
	a := f.startedLaunch(t, seedDesktop(t, f, false))
	var unmanaged string
	must(t, f.pool.QueryRow(ctx, `INSERT INTO apps (name, default_encode_slots, default_width, default_height,
		default_fps, default_bitrate_kbps, runtime_spec) VALUES ('Plain', 1, 1280, 720, 60, 6000, '{"image":"plain:1"}')
		RETURNING id::text`).Scan(&unmanaged))
	entitleAll(t, f.pool, unmanaged)
	must(t, exec(t, f.pool, `UPDATE managed_home_claims SET legacy_unprotected_dispatch=true`))
	unmanagedApp, err := f.store.GetLaunchApp(ctx, unmanaged)
	must(t, err)
	must(t, f.store.GuardPlacementForSwap(ctx, a, unmanagedApp, f.hostID))

	p := launchParams(f.seedIDs)
	p.AppID, p.HomeAppID, p.ManagedHome = f.steam, f.steam, true
	if _, err := f.store.ScheduleAndCreate(ctx, p); err != nil {
		t.Fatalf("Steam launch beside a swap into an unmanaged app = %v, want admitted", err)
	}
}

// The refusal a sharing swap's Steam hold gives ends with the swap: a rejected
// swap and a failed session release it, and a Steam launch is admitted.
func TestSharingSwapRefusalEndsWithTheSwap(t *testing.T) {
	for _, end := range []string{"rejected", "failed"} {
		t.Run(end, func(t *testing.T) {
			f := newWarmFixture(t, 8)
			desktop := seedDesktop(t, f, true)
			sess := f.startedLaunch(t, seedDesktop(t, f, false))
			ctx := context.Background()
			if end == "rejected" {
				f.disp.setReject("swap")
			}
			if _, err := f.coord.Swap(ctx, sess, desktop); err != nil {
				t.Fatalf("swap into a sharing desktop: %v", err)
			}
			f.disp.waitFor(t, "swap")
			if end == "failed" {
				f.coord.AgentState(ctx, f.hostID, agentws.SessionStateMsg{SessionID: sess, State: "failed",
					HomeCleanupQualified: true})
			}
			f.waitSteamHold(t, "")

			p := launchParams(f.seedIDs)
			p.AppID, p.HomeAppID, p.ManagedHome = f.steam, f.steam, true
			if _, err := f.store.ScheduleAndCreate(ctx, p); err != nil {
				t.Fatalf("Steam launch after the swap %s = %v, want admitted", end, err)
			}
		})
	}
}

// #1253 review (own home): the swap guard repeats the single-writer check under
// the user lock, so a Steam session admitted after the swapper's own check, on
// an epoch whose launches leave no hold, still refuses a swap into Steam.
func TestSwapGuardRechecksTheOwnHomeUnderTheUserLock(t *testing.T) {
	f := newWarmFixture(t, 8)
	ctx := context.Background()
	sess := f.startedLaunch(t, seedDesktop(t, f, false))
	must(t, exec(t, f.pool, `UPDATE managed_home_claims SET pending_home_session_id=NULL,
		pending_home_token=NULL, pending_home_started_at=NULL`))
	var game string
	must(t, f.pool.QueryRow(ctx, `INSERT INTO sessions (user_id, app_id, host_id, gpu_id, state, width, height,
		fps, bitrate_kbps, h264_profile, reserved_encode_slots, assigned_at, started_at)
		VALUES ($1::uuid, $2::uuid, $3::uuid, $4::uuid, 'running', 1280, 720, 60, 6000, 'constrained-baseline',
		        1, now(), now()) RETURNING id::text`, f.userID, f.steam, f.hostID, f.gpuID).Scan(&game))
	app, err := f.store.GetLaunchApp(ctx, seedTile(t, f.pool, f.steam, "Hades", "1145360"))
	must(t, err)

	_, err = f.store.GuardHomeForSwapWithHold(ctx, sess, f.userID, app, f.hostID, false, "")
	var inUse *HomeInUseError
	if !errors.As(err, &inUse) || inUse.SessionID != game {
		t.Fatalf("swap into Steam beside a live Steam game = %v, want home_in_use naming %s", err, game)
	}
}

// #1246: after game -> desktop -> game swaps the session holds the Steam and
// desktop claims. Once it ends, by a stop or by a park on exit that a desktop
// launch then supersedes, a desktop launch minutes later shares the library.
func TestDesktopStartAfterGameDesktopGameSwapsSharesTheLibrary(t *testing.T) {
	for _, end := range []string{"stop", "park on exit"} {
		t.Run(end, func(t *testing.T) {
			f := newWarmFixture(t, 8)
			desktop := seedDesktop(t, f, true)
			must(t, exec(t, f.pool, `UPDATE apps SET default_encode_slots=2 WHERE id=$1::uuid`, desktop))
			ctx := context.Background()
			s := f.runningTile(t)
			var tile string
			must(t, f.pool.QueryRow(ctx, `SELECT app_id::text FROM sessions WHERE id=$1::uuid`, s).Scan(&tile))
			for _, target := range []string{desktop, tile} {
				if _, err := f.coord.Swap(ctx, s, target); err != nil {
					t.Fatalf("swap into %s: %v", target, err)
				}
				f.disp.waitFor(t, "swap")
				f.commitSwap(t, s)
			}
			ender := s
			if end == "stop" {
				if _, err := f.coord.Stop(ctx, s, "user_requested"); err != nil {
					t.Fatalf("stop: %v", err)
				}
			} else {
				f.coord.AgentState(ctx, f.hostID, heldStop(s))
				ender = f.parkedID(t)
				f.disp.waitFor(t, "start")
				f.coord.AgentState(ctx, f.hostID, agentws.SessionStateMsg{SessionID: ender, State: "running"})
				if _, err := f.launch(t, desktop); err == nil {
					t.Fatalf("desktop launch beside the parked Steam = %v, want it superseded and refused", err)
				}
			}
			f.coord.AgentState(ctx, f.hostID, agentws.SessionStateMsg{SessionID: ender, State: "stopped", HomeCleanupQualified: true})
			must(t, exec(t, f.pool, `UPDATE sessions SET ended_at=now()-interval '5 minutes' WHERE ended_at IS NOT NULL`))

			res := f.mustLaunch(t, desktop)
			if res.Notice != "" || f.sharingOf(t, res.Session.ID) != f.steam {
				t.Fatalf("desktop launch notice=%q shared=%q, want the library shared", res.Notice, f.sharingOf(t, res.Session.ID))
			}
		})
	}
}

// #1246, the order where the first desktop start replaces the parked row before
// that row's first report: the Steam hold stays on the ended game's id, and
// only the pending-home reconcile's stop for that id, answered by the agent with
// its qualified terminal (a retired id, agent.rs SessionStop), releases it.
func TestDesktopStartAfterAParkReplacedBeforeItsFirstReportSharesTheLibrary(t *testing.T) {
	f := newWarmFixture(t, 8)
	desktop := seedDesktop(t, f, true)
	ctx := context.Background()
	game := f.runningTile(t)
	f.coord.AgentState(ctx, f.hostID, heldStop(game))
	parked := f.parkedID(t)
	f.disp.waitFor(t, "start")
	if _, err := f.launch(t, desktop); err == nil {
		t.Fatal("desktop launch beside the parked Steam was admitted, want it superseded and refused")
	}
	f.coord.AgentState(ctx, f.hostID, agentws.SessionStateMsg{SessionID: parked, State: "stopped", HomeCleanupQualified: true})
	if h, _ := f.claimHolder(t, f.steam); h != game {
		t.Fatalf("Steam hold = %q after the parked row ended unreported, want still the game's %s", h, game)
	}

	epoch, _ := f.disp.CurrentHomeCommandEpoch(f.hostID)
	before := f.disp.stopsFor(game)
	f.coord.ReconcilePendingHomes(ctx, f.hostID, epoch)
	if f.disp.stopsFor(game) == before {
		t.Fatalf("no reconcile stop for the stranded holder %s", game)
	}
	f.coord.AgentState(ctx, f.hostID, agentws.SessionStateMsg{SessionID: game, State: "stopped", HomeCleanupQualified: true})
	must(t, exec(t, f.pool, `UPDATE sessions SET ended_at=now()-interval '5 minutes' WHERE ended_at IS NOT NULL`))

	res := f.mustLaunch(t, desktop)
	if res.Notice != "" || f.sharingOf(t, res.Session.ID) != f.steam {
		t.Fatalf("desktop launch notice=%q shared=%q, want the library shared", res.Notice, f.sharingOf(t, res.Session.ID))
	}
}

// A console auto-start that fails before the agent releases the unused Steam
// claim it created, as the same failure does on a launch.
func TestFailedConsoleAutoStartReleasesAnUnusedSteamClaim(t *testing.T) {
	f := newWarmFixture(t, 8)
	desktop := seedDesktop(t, f, true)
	// Direct-display, and an own home mount that cannot be built.
	must(t, exec(t, f.pool, `UPDATE apps SET runtime_spec = runtime_spec || '{"direct_display":true}'::jsonb,
		home_container_path='home' WHERE id=$1::uuid`, desktop))
	must(t, exec(t, f.pool, `DELETE FROM managed_home_claims; DELETE FROM user_homes`))

	if _, err := f.coord.LaunchConsoleSession(context.Background(), f.hostID, f.userID, desktop,
		"local_only", 1280, 720, 60); err == nil {
		t.Fatal("console auto-start with an unbuildable home mount succeeded")
	}
	var state string
	must(t, f.pool.QueryRow(context.Background(), `SELECT state FROM sessions WHERE app_id=$1::uuid`, desktop).Scan(&state))
	if state != string(StateFailed) {
		t.Fatalf("session state %s, want failed before the agent", state)
	}
	if n := f.steamClaimCount(t); n != 0 {
		t.Errorf("Steam claims = %d after a failed console auto-start, want the unused claim released", n)
	}
}

// #1232, amendment 62: a sharing session swaps into another sharing app and
// keeps its Steam hold.
func TestSwapIntoAnotherSharingDesktopKeepsTheSteamHold(t *testing.T) {
	f := newWarmFixture(t, 8)
	first := seedDesktop(t, f, true)
	second := seedDesktop(t, f, true)
	sess := f.startedLaunch(t, first)

	if _, err := f.coord.Swap(context.Background(), sess, second); err != nil {
		t.Fatalf("swap into a second sharing desktop: %v", err)
	}
	f.disp.waitFor(t, "swap")
	if got := f.swapMounts(t); !strings.Contains(strings.Join(got, " "), ".local/share/Steam") {
		t.Fatalf("swap mounts = %v, want the Steam data dir", got)
	}
	f.commitSwap(t, sess)
	if h, _ := f.claimHolder(t, f.steam); h != sess {
		t.Errorf("Steam hold = %q after the swap completed, want kept by %s", h, sess)
	}
	if got := f.sharingOf(t, sess); got != f.steam {
		t.Errorf("shared_home_app_id = %q, want %s", got, f.steam)
	}
}

func TestSharingDesktopNeverCreatesASteamHomeWhereSteamCannotRun(t *testing.T) {
	f := newWarmFixture(t, 8)
	desktop := seedDesktop(t, f, true)
	host2, _ := addHost(t, f.pool, "host-2", 8)
	must(t, exec(t, f.pool, `DELETE FROM managed_home_claims; DELETE FROM user_homes`))
	must(t, exec(t, f.pool, `INSERT INTO app_placement (app_id, mode) VALUES ($1::uuid, 'fixed')
		ON CONFLICT (app_id) DO UPDATE SET mode='fixed'`, f.steam))
	must(t, exec(t, f.pool, `INSERT INTO app_placement_hosts (app_id, host_id) VALUES ($1::uuid, $2::uuid)`, f.steam, host2))
	provisionHome(t, f.pool, f.userID, desktop, f.hostID)
	logs := captureDefaultLogs(t)

	res := f.mustLaunch(t, desktop)
	if res.Notice != noticeSharedUnavailable || res.Session.SharedHomeAppID != nil {
		t.Fatalf("notice=%q shared=%v, want no sharing and the notice: Steam may not run on this host", res.Notice, res.Session.SharedHomeAppID)
	}
	assertShareRefusalReason(t, logs, "steam_placement_excludes_host")
	var claims, homes int
	must(t, f.pool.QueryRow(context.Background(), `SELECT
		(SELECT count(*) FROM managed_home_claims WHERE canonical_app_id=$1::uuid),
		(SELECT count(*) FROM user_homes WHERE app_id=$1::uuid)`, f.steam).Scan(&claims, &homes))
	if claims != 0 || homes != 0 {
		t.Errorf("Steam claims=%d homes=%d, want none created on a host Steam's placement excludes", claims, homes)
	}
}

func TestFailedSharingLaunchReleasesOnlyAnUnusedSteamClaim(t *testing.T) {
	steamClaims := func(t *testing.T, f *warmFixture) int {
		var n int
		must(t, f.pool.QueryRow(context.Background(), `SELECT count(*) FROM managed_home_claims
			WHERE canonical_app_id=$1::uuid`, f.steam).Scan(&n))
		return n
	}
	for _, tc := range []struct {
		name       string
		steamHome  bool
		wantClaims int
	}{{"created by this launch", false, 0}, {"over an existing Steam home", true, 1}} {
		t.Run(tc.name, func(t *testing.T) {
			f := newWarmFixture(t, 8)
			desktop := seedDesktop(t, f, true)
			if !tc.steamHome {
				must(t, exec(t, f.pool, `DELETE FROM managed_home_claims; DELETE FROM user_homes`))
			}
			// The desktop's own home mount fails after placement committed both claims.
			must(t, exec(t, f.pool, `UPDATE apps SET home_container_path='home' WHERE id=$1::uuid`, desktop))
			if _, err := f.launch(t, desktop); err == nil {
				t.Fatal("launch with a relative home path succeeded")
			}
			var state string
			must(t, f.pool.QueryRow(context.Background(), `SELECT state FROM sessions WHERE app_id=$1::uuid`, desktop).Scan(&state))
			if state != string(StateFailed) {
				t.Fatalf("session state %s, want failed before the agent", state)
			}
			if n := steamClaims(t, f); n != tc.wantClaims {
				t.Errorf("Steam claims = %d, want %d", n, tc.wantClaims)
			}
		})
	}
}

// insertSharingSession writes a live sharing desktop session with no hold, as a
// dispatch that was not cleanup-capable leaves it.
func (f *warmFixture) insertSharingSession(t *testing.T, desktop string) string {
	t.Helper()
	var id string
	must(t, f.pool.QueryRow(context.Background(), `INSERT INTO sessions (user_id, app_id, host_id, gpu_id, state,
		width, height, fps, bitrate_kbps, h264_profile, reserved_encode_slots, assigned_at, started_at, shared_home_app_id)
		VALUES ($1::uuid, $2::uuid, $3::uuid, $4::uuid, 'running', 1280, 720, 60, 6000, 'constrained-baseline',
		        1, now(), now(), $5::uuid) RETURNING id::text`,
		f.userID, desktop, f.hostID, f.gpuID, f.steam).Scan(&id))
	return id
}

func (f *warmFixture) steamHomeID(t *testing.T) string {
	t.Helper()
	var id string
	must(t, f.pool.QueryRow(context.Background(), `SELECT id::text FROM user_homes WHERE app_id=$1::uuid`, f.steam).Scan(&id))
	return id
}

func TestTombstoneRefusesASharedHomeWithoutAHold(t *testing.T) {
	f := newWarmFixture(t, 8)
	f.insertSharingSession(t, seedDesktop(t, f, true))
	_, err := storage.NewLocal(f.pool, testHomeRoot).TombstoneHome(context.Background(), "", f.steamHomeID(t))
	if !errors.Is(err, storage.ErrHomeInUse) {
		t.Fatalf("tombstone of a shared Steam home = %v, want home in use", err)
	}
}

func TestClaimReleaseRefusesASharedHomeWithoutAHold(t *testing.T) {
	f := newWarmFixture(t, 8)
	must(t, exec(t, f.pool, `INSERT INTO managed_home_claims (user_id, canonical_app_id, host_id, state, conflict_reason)
		VALUES ($1::uuid, $2::uuid, NULL, 'conflict', 'claim_owner_missing')`, f.userID, f.steam))
	f.insertSharingSession(t, seedDesktop(t, f, true))
	_, err := storage.NewLocal(f.pool, testHomeRoot).ReleaseHomeClaim(context.Background(), storage.ReleaseHomeClaimReq{
		UserID: f.userID, AppID: f.steam, ExpectedState: "conflict", ExpectedConflictReason: "claim_owner_missing"})
	if !errors.Is(err, storage.ErrClaimInUse) {
		t.Fatalf("release of a shared Steam claim = %v, want claim in use", err)
	}
}

func TestGCConfirmKeepsTheClaimOfASharedHome(t *testing.T) {
	f := newWarmFixture(t, 8)
	home := f.steamHomeID(t)
	must(t, exec(t, f.pool, `UPDATE user_homes SET gc_after = now() - interval '2 days' WHERE id=$1::uuid`, home))
	must(t, exec(t, f.pool, `INSERT INTO managed_home_claims (user_id, canonical_app_id, host_id, state, conflict_reason)
		VALUES ($1::uuid, $2::uuid, $3::uuid, 'conflict', 'gc_pending')`, f.userID, f.steam, f.hostID))
	f.insertSharingSession(t, seedDesktop(t, f, true))
	if _, err := storage.NewLocal(f.pool, testHomeRoot).GCConfirm(context.Background(), f.hostID, []string{home}); err != nil {
		t.Fatalf("gc confirm: %v", err)
	}
	var n int
	must(t, f.pool.QueryRow(context.Background(), `SELECT count(*) FROM managed_home_claims WHERE canonical_app_id=$1::uuid`, f.steam).Scan(&n))
	if n != 1 {
		t.Errorf("Steam claims = %d after GC confirm, want the claim kept while a session shares the home", n)
	}
}
