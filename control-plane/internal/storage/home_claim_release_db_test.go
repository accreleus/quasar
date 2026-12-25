package storage

import (
	"bytes"
	"context"
	"errors"
	"net/http"
	"net/http/httptest"
	"testing"

	"github.com/jackc/pgx/v5/pgxpool"

	"github.com/accreleus/quasar/control-plane/internal/audit/audittest"
)

// forgetHostHoldingHome reproduces #379: a user's home lives on one host, and
// that host is forgotten the way DELETE /v1/hosts/{id} does it (tombstone its
// homes, then delete the row, whose trigger leaves the claim claim_owner_missing).
func forgetHostHoldingHome(t *testing.T, pool *pgxpool.Pool) (user, app, homeID string) {
	t.Helper()
	ctx := context.Background()
	user = seedUser(t, pool, "claim-release@test.local")
	app = seedApp(t, pool, "Claim Release")
	_, err := pool.Exec(ctx, `UPDATE apps SET managed_home=true,home_container_path='/home/quasar' WHERE id=$1::uuid`, app)
	must(t, err)
	host := seedHost(t, pool)
	homeID = insertHome(t, pool, user, app, host)
	_, err = pool.Exec(ctx, `INSERT INTO managed_home_claims (user_id,canonical_app_id,host_id,state,materialized_at)
		VALUES ($1::uuid,$2::uuid,$3::uuid,'materialized',now())`, user, app, host)
	must(t, err)
	_, err = pool.Exec(ctx, `UPDATE user_homes SET gc_after=now() WHERE host_id=$1::uuid`, host)
	must(t, err)
	_, err = pool.Exec(ctx, `DELETE FROM hosts WHERE id=$1::uuid`, host)
	must(t, err)
	return user, app, homeID
}

func releaseReq(user, app, reason string) ReleaseHomeClaimReq {
	return ReleaseHomeClaimReq{UserID: user, AppID: app, ExpectedState: "conflict", ExpectedConflictReason: reason}
}

func TestReleaseHomeClaimSettlesAForgottenHost(t *testing.T) {
	pool := testDB(t)
	ctx := context.Background()
	user, app, homeID := forgetHostHoldingHome(t, pool)
	mgr := NewLocal(pool, t.TempDir())

	var reason string
	must(t, pool.QueryRow(ctx, `SELECT conflict_reason FROM managed_home_claims WHERE user_id=$1::uuid`, user).Scan(&reason))
	if reason != "claim_owner_missing" {
		t.Fatalf("forgotten host left reason %q", reason)
	}

	// A stale read is refused and changes nothing.
	if _, err := mgr.ReleaseHomeClaim(ctx, releaseReq(user, app, "gc_pending")); !errors.Is(err, ErrClaimChanged) {
		t.Fatalf("stale expectation: %v", err)
	}
	released, err := mgr.ReleaseHomeClaim(ctx, releaseReq(user, app, "claim_owner_missing"))
	must(t, err)
	if released.RowsRemoved != 1 || released.CanonicalAppID != app || released.ConflictReason != "claim_owner_missing" {
		t.Fatalf("released = %+v", released)
	}
	var claims, homes int
	must(t, pool.QueryRow(ctx, `SELECT (SELECT COUNT(*) FROM managed_home_claims WHERE user_id=$1::uuid),
		(SELECT COUNT(*) FROM user_homes WHERE id=$2::uuid)`, user, homeID).Scan(&claims, &homes))
	if claims != 0 || homes != 0 {
		t.Fatalf("after release: claims=%d homes=%d", claims, homes)
	}
	// A second release finds nothing.
	if _, err := mgr.ReleaseHomeClaim(ctx, releaseReq(user, app, "claim_owner_missing")); !errors.Is(err, ErrClaimNotFound) {
		t.Fatalf("second release: %v", err)
	}
	// The user can get a home again: on a host that comes back, EnsureHome works.
	back := seedHostWithSecret(t, pool, "back", "s")
	if _, err := mgr.EnsureHome(ctx, user, app, back, "/home/quasar"); err != nil {
		t.Fatalf("EnsureHome after release: %v", err)
	}
}

func TestReleaseHomeClaimRefusesALiveLocationOrUse(t *testing.T) {
	pool := testDB(t)
	ctx := context.Background()
	user, app, _ := forgetHostHoldingHome(t, pool)
	mgr := NewLocal(pool, t.TempDir())

	// A copy recorded on a host that still exists is the rest of #347.
	other := seedHostWithSecret(t, pool, "other", "s")
	live := insertHome(t, pool, user, app, other)
	if _, err := mgr.ReleaseHomeClaim(ctx, releaseReq(user, app, "claim_owner_missing")); !errors.Is(err, ErrClaimNotReleasable) {
		t.Fatalf("live location: %v", err)
	}
	_, err := pool.Exec(ctx, `DELETE FROM user_homes WHERE id=$1::uuid`, live)
	must(t, err)

	// A pending home operation holds the claim.
	_, err = pool.Exec(ctx, `UPDATE managed_home_claims SET pending_home_session_id=$2::uuid,
		pending_home_token=$3::uuid,pending_home_started_at=now() WHERE user_id=$1::uuid`,
		user, "00000000-0000-4000-8000-000000000071", "00000000-0000-4000-8000-000000000072")
	must(t, err)
	if _, err := mgr.ReleaseHomeClaim(ctx, releaseReq(user, app, "claim_owner_missing")); !errors.Is(err, ErrClaimInUse) {
		t.Fatalf("pending hold: %v", err)
	}
	_, err = pool.Exec(ctx, `UPDATE managed_home_claims SET pending_home_session_id=NULL,
		pending_home_token=NULL,pending_home_started_at=NULL WHERE user_id=$1::uuid`, user)
	must(t, err)

	// A claim that still has an owner host is never released.
	owned := seedUser(t, pool, "claim-owned@test.local")
	_, err = pool.Exec(ctx, `INSERT INTO managed_home_claims (user_id,canonical_app_id,host_id,state,conflict_reason)
		VALUES ($1::uuid,$2::uuid,$3::uuid,'conflict','gc_pending')`, owned, app, other)
	must(t, err)
	if _, err := mgr.ReleaseHomeClaim(ctx, releaseReq(owned, app, "gc_pending")); !errors.Is(err, ErrClaimNotReleasable) {
		t.Fatalf("owned claim: %v", err)
	}
}

func TestReleaseHomeClaimEndpoint(t *testing.T) {
	pool := testDB(t)
	user, app, _ := forgetHostHoldingHome(t, pool)
	mgr := NewLocal(pool, t.TempDir())
	_, err := pool.Exec(context.Background(), `DELETE FROM admin_activity`)
	must(t, err)
	mux := http.NewServeMux()
	NewHandler(mgr).Register(mux, func(h http.Handler) http.Handler { return h }, func(h http.Handler) http.Handler { return h })
	post := func(body string) *httptest.ResponseRecorder {
		rr := httptest.NewRecorder()
		mux.ServeHTTP(rr, httptest.NewRequest("POST", "/v1/admin/storage/home-claims/release", bytes.NewBufferString(body)))
		return rr
	}
	good := `{"user_id":"` + user + `","app_id":"` + app + `","expected_state":"conflict","expected_conflict_reason":"claim_owner_missing","attestation":"host decommissioned, disk wiped"}`
	for body, want := range map[string]int{
		`{"user_id":"` + user + `","app_id":"` + app + `","expected_state":"conflict","expected_conflict_reason":"claim_owner_missing","attestation":"  "}`: http.StatusBadRequest,
		`{"user_id":"` + user + `","app_id":"` + app + `","expected_state":"conflict","expected_conflict_reason":"nope","attestation":"x"}`:                 http.StatusBadRequest,
		`{"user_id":"bad","app_id":"` + app + `","expected_state":"conflict","expected_conflict_reason":"claim_owner_missing","attestation":"x"}`:           http.StatusBadRequest,
		`{"user_id":"` + user + `","app_id":"` + app + `","expected_state":"conflict","expected_conflict_reason":"gc_pending","attestation":"x"}`:           http.StatusConflict,
		`{"extra":1}`: http.StatusBadRequest,
	} {
		if rr := post(body); rr.Code != want {
			t.Fatalf("%s = %d %s, want %d", body, rr.Code, rr.Body.String(), want)
		}
	}
	lift := audittest.Refuse(t, pool, "storage.home_claim.release")
	if rr := post(good); rr.Code != http.StatusInternalServerError {
		t.Fatalf("release with a failing audit write = %d, want 500", rr.Code)
	}
	lift()
	// 204, not 404: the refused release left the claim in place.
	if rr := post(good); rr.Code != http.StatusNoContent {
		t.Fatalf("release = %d %s", rr.Code, rr.Body.String())
	}
	var n int
	must(t, pool.QueryRow(context.Background(), `SELECT count(*) FROM admin_activity
		WHERE action = 'storage.home_claim.release' AND target_id = $1
		  AND details->>'attestation' = 'host decommissioned, disk wiped' AND details->>'rows_removed' = '1'
		  AND details->>'pending_home_operation_released' = 'false'`,
		user+"/"+app).Scan(&n))
	if n != 1 {
		t.Fatalf("%d release audit rows, want 1", n)
	}
	if rr := post(good); rr.Code != http.StatusNotFound {
		t.Fatalf("second release = %d", rr.Code)
	}
}

const (
	heldSession = "00000000-0000-4000-8000-000000000347"
	heldToken   = "00000000-0000-4000-8000-000000001347"
)

// holdClaims puts a hold on every claim of user, as a session that never proved its cleanup
// leaves it. Dropped at the end: a held home refuses the next test's truncate (QH001).
func holdClaims(t *testing.T, pool *pgxpool.Pool, user string) {
	t.Helper()
	_, err := pool.Exec(context.Background(), `UPDATE managed_home_claims SET pending_home_session_id=$2::uuid,
		pending_home_token=$3::uuid,pending_home_started_at=now() WHERE user_id=$1::uuid`, user, heldSession, heldToken)
	must(t, err)
	t.Cleanup(func() {
		_, _ = pool.Exec(context.Background(), `UPDATE managed_home_claims SET pending_home_session_id=NULL,
			pending_home_token=NULL,pending_home_started_at=NULL WHERE user_id=$1::uuid`, user)
	})
}

// claimAndHomes is every column of the user's one claim, the hold's three included, and of
// their home rows.
func claimAndHomes(t *testing.T, pool *pgxpool.Pool, user string) string {
	t.Helper()
	var s string
	must(t, pool.QueryRow(context.Background(), `SELECT c::text || ' homes: ' || COALESCE(
			(SELECT string_agg(h::text, ' ' ORDER BY h.id) FROM user_homes h WHERE h.user_id=c.user_id), 'none')
		FROM managed_home_claims c WHERE c.user_id=$1::uuid`, user).Scan(&s))
	return s
}

func heldReleaseReq(user, app, reason string) ReleaseHomeClaimReq {
	req := releaseReq(user, app, reason)
	req.ExpectedPendingHomeOperation = true
	return req
}

// Naming the hold ends the hold of a forgotten host and lifts no other refusal.
func TestReleaseNamingAHoldKeepsEveryOtherRefusal(t *testing.T) {
	pool := testDB(t)
	ctx := context.Background()
	user, app, _ := forgetHostHoldingHome(t, pool)
	other := seedHostWithSecret(t, pool, "other", "s")
	mgr := NewLocal(pool, t.TempDir())
	run := func(sql string, args ...any) {
		t.Helper()
		_, err := pool.Exec(ctx, sql, args...)
		must(t, err)
	}
	refused := func(when string, req ReleaseHomeClaimReq, want error) {
		t.Helper()
		before := claimAndHomes(t, pool, req.UserID)
		if _, err := mgr.ReleaseHomeClaim(ctx, req); !errors.Is(err, want) {
			t.Errorf("%s: release = %v, want %v", when, err, want)
		}
		if after := claimAndHomes(t, pool, req.UserID); after != before {
			t.Errorf("%s: the refused release changed\n%s\nto\n%s", when, before, after)
		}
	}

	refused("no hold where the admin read one", heldReleaseReq(user, app, "claim_owner_missing"), ErrClaimChanged)
	holdClaims(t, pool, user)
	refused("a hold the admin did not name", releaseReq(user, app, "claim_owner_missing"), ErrClaimInUse)

	sess := insertRunningSession(t, pool, user, app, other)
	refused("a live session", heldReleaseReq(user, app, "claim_owner_missing"), ErrClaimInUse)
	run(`UPDATE sessions SET state='stopped',ended_at=now(),teardown_held=true WHERE id=$1::uuid`, sess)
	refused("a session its host has not finished ending", heldReleaseReq(user, app, "claim_owner_missing"), ErrClaimInUse)
	run(`UPDATE sessions SET teardown_held=false WHERE id=$1::uuid`, sess)

	copyID := insertHome(t, pool, user, app, other)
	refused("a copy on a host that exists", heldReleaseReq(user, app, "claim_owner_missing"), ErrClaimNotReleasable)
	run(`DELETE FROM user_homes WHERE id=$1::uuid`, copyID)

	owned := seedUser(t, pool, "claim-held-owned@test.local")
	run(`INSERT INTO managed_home_claims (user_id,canonical_app_id,host_id,state,conflict_reason)
		VALUES ($1::uuid,$2::uuid,$3::uuid,'conflict','gc_pending')`, owned, app, other)
	holdClaims(t, pool, owned)
	refused("an owner host that exists", heldReleaseReq(owned, app, "gc_pending"), ErrClaimNotReleasable)

	// With every refusal gone, the same request releases the first claim.
	if _, err := mgr.ReleaseHomeClaim(ctx, heldReleaseReq(user, app, "claim_owner_missing")); err != nil {
		t.Fatalf("release of the forgotten host's held claim: %v", err)
	}
}

func TestReleaseHomeClaimEndpointEndsANamedHold(t *testing.T) {
	pool := testDB(t)
	user, app, _ := forgetHostHoldingHome(t, pool)
	holdClaims(t, pool, user)
	mux := http.NewServeMux()
	open := func(h http.Handler) http.Handler { return h }
	NewHandler(NewLocal(pool, t.TempDir())).Register(mux, open, open)
	post := func(field string) *httptest.ResponseRecorder {
		rr := httptest.NewRecorder()
		mux.ServeHTTP(rr, httptest.NewRequest("POST", "/v1/admin/storage/home-claims/release", bytes.NewBufferString(
			`{"user_id":"`+user+`","app_id":"`+app+`","expected_state":"conflict","expected_conflict_reason":"claim_owner_missing",`+
				field+`"attestation":"machine scrapped"}`)))
		return rr
	}
	before := claimAndHomes(t, pool, user)
	for _, field := range []string{``, `"expected_pending_home_operation":false,`} {
		if rr := post(field); rr.Code != http.StatusConflict || !bytes.Contains(rr.Body.Bytes(), []byte(`"home_in_use"`)) {
			t.Fatalf("release with %q = %d %s, want 409 home_in_use", field, rr.Code, rr.Body)
		}
	}
	const named = `"expected_pending_home_operation":true,`
	lift := audittest.Refuse(t, pool, "storage.home_claim.release")
	if rr := post(named); rr.Code != http.StatusInternalServerError {
		t.Fatalf("release with a failing audit write = %d, want 500", rr.Code)
	}
	if after := claimAndHomes(t, pool, user); after != before {
		t.Fatalf("a release without its audit record changed\n%s\nto\n%s", before, after)
	}
	lift()
	if rr := post(named); rr.Code != http.StatusNoContent {
		t.Fatalf("release = %d %s, want 204", rr.Code, rr.Body)
	}
	// The hold's session and token stay out of the record.
	var n int
	must(t, pool.QueryRow(context.Background(), `SELECT count(*) FROM admin_activity
		WHERE action='storage.home_claim.release' AND target_id=$1
		  AND details->>'pending_home_operation_released'='true'
		  AND strpos(details::text,$2)=0 AND strpos(details::text,$3)=0`,
		user+"/"+app, heldSession, heldToken).Scan(&n))
	if n != 1 {
		t.Fatalf("%d release audit rows that say the hold was ended and name neither its session nor its token, want 1", n)
	}
}
