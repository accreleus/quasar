package session

import (
	"context"
	"errors"
	"net/http"
	"net/http/httptest"
	"testing"

	"github.com/accreleus/quasar/control-plane/internal/crud"
	"github.com/accreleus/quasar/control-plane/internal/storage"
)

// forgotten_host_release_db_test.go: an admin ends the home hold a forgotten host left
// behind (#347, amendment 135), with real launches before and after it.

// forgetHost deletes the fixture's host through DELETE /v1/hosts/{id}.
func (f *warmFixture) forgetHost(t *testing.T) {
	t.Helper()
	mux := http.NewServeMux()
	open := func(next http.Handler) http.Handler { return next }
	crud.NewHandler(f.pool).Register(mux, open, open)
	rec := httptest.NewRecorder()
	mux.ServeHTTP(rec, httptest.NewRequest(http.MethodDelete, "/v1/hosts/"+f.hostID, nil))
	if rec.Code != http.StatusNoContent {
		t.Fatalf("delete host = %d %s, want 204", rec.Code, rec.Body)
	}
}

// releaseClaim is the admin's release of the user's claim on appID, read as a conflict with
// reason and with or without a hold.
func (f *warmFixture) releaseClaim(appID, reason string, held bool) error {
	_, err := storage.NewLocal(f.pool, testHomeRoot).ReleaseHomeClaim(context.Background(), storage.ReleaseHomeClaimReq{
		UserID: f.userID, AppID: appID, ExpectedState: "conflict", ExpectedConflictReason: reason,
		ExpectedPendingHomeOperation: held})
	return err
}

func (f *warmFixture) claimCount(t *testing.T) int {
	t.Helper()
	var n int
	must(t, f.pool.QueryRow(context.Background(), `SELECT count(*) FROM managed_home_claims`).Scan(&n))
	return n
}

// lostSession launches appID and loses it with its host: ended, its cleanup never proved.
func (f *warmFixture) lostSession(t *testing.T, appID string) string {
	t.Helper()
	id := f.startedLaunch(t, appID)
	must(t, exec(t, f.pool, `UPDATE sessions SET state = 'failed', ended_at = now() WHERE id = $1::uuid`, id))
	return id
}

func TestAReleasedHoldOfAForgottenHostLetsTheUserLaunchElsewhere(t *testing.T) {
	f := newWarmFixture(t, 8)
	lost := f.lostSession(t, f.steam)
	f.wantHolder(t, "after the host was lost", lost)
	f.forgetHost(t)
	host2, _ := addHost(t, f.pool, "host-2", 8)

	// The refused launch rewrites the conflict reason, so the first reading is stale.
	if _, err := f.launch(t, f.steam); !errors.Is(err, ErrHomeConflict) {
		t.Fatalf("launch before the release = %v, want home_conflict", err)
	}
	if err := f.releaseClaim(f.steam, "claim_owner_missing", true); !errors.Is(err, storage.ErrClaimChanged) {
		t.Fatalf("release with the reason read before that launch = %v, want claim changed", err)
	}
	f.wantHolder(t, "after the refused release", lost)
	if err := f.releaseClaim(f.steam, "legacy_location_uncertain", true); err != nil {
		t.Fatalf("release with the current reason: %v", err)
	}

	next := f.mustLaunch(t, f.steam).Session
	if deref(next.HostID) != host2 {
		t.Fatalf("launched on %s, want the other host %s", deref(next.HostID), host2)
	}
	f.disp.waitFor(t, "start")
	f.wantHolder(t, "after the launch on the other host", next.ID)

	// The forgotten machine enrolls again and proves the old session's cleanup. Sent as the
	// new claim's own host, so only the session id keeps the proof off the new hold.
	must(t, f.store.ClearQualifiedHomeHolds(context.Background(), host2, lost))
	f.wantHolder(t, "after the late proof for the lost session", next.ID)
}

// A desktop that shares the Steam library holds two claims under one session and one token.
func TestReleasingOneOfTwoClaimsHeldByALostDesktopLeavesTheOther(t *testing.T) {
	f := newWarmFixture(t, 8)
	desktop := seedDesktop(t, f, true)
	lost := f.lostSession(t, desktop)
	f.forgetHost(t)
	holder, token := f.claimHolder(t, f.steam)
	if own, ownToken := f.claimHolder(t, desktop); own != lost || holder != lost || token == "" || ownToken != token {
		t.Fatalf("holds own=%s/%s steam=%s/%s, want both held by %s under one token", own, ownToken, holder, token, lost)
	}

	if err := f.releaseClaim(desktop, "claim_owner_missing", true); err != nil {
		t.Fatalf("release the desktop's own home: %v", err)
	}
	if h, tok := f.claimHolder(t, f.steam); h != holder || tok != token || f.claimCount(t) != 1 {
		t.Fatalf("after releasing the desktop's home: Steam hold = %s/%s of %d claims, want it unchanged and alone", h, tok, f.claimCount(t))
	}
	if err := f.releaseClaim(f.steam, "claim_owner_missing", true); err != nil {
		t.Fatalf("release the Steam home: %v", err)
	}
	if n := f.claimCount(t); n != 0 {
		t.Fatalf("%d claims left after both releases, want 0", n)
	}
}
