package hostcfg

import (
	"context"
	"encoding/json"
	"errors"
	"net/http"
	"net/http/httptest"
	"reflect"
	"strings"
	"testing"
	"time"

	"github.com/jackc/pgx/v5/pgxpool"

	"github.com/accreleus/quasar/control-plane/internal/audit"
	"github.com/accreleus/quasar/control-plane/internal/auth"
)

type hostActivity struct {
	action, actor string
	details       map[string]any
}

// hostActivities is every admin-activity row about hostID, oldest first.
func hostActivities(t *testing.T, pool *pgxpool.Pool, hostID string) []hostActivity {
	t.Helper()
	rows, err := pool.Query(context.Background(), `SELECT action,COALESCE(actor_user_id::text,''),details FROM admin_activity
		WHERE target_type='host' AND target_id=$1 ORDER BY id`, hostID)
	if err != nil {
		t.Fatal(err)
	}
	defer rows.Close()
	var out []hostActivity
	for rows.Next() {
		var a hostActivity
		var raw []byte
		if err := rows.Scan(&a.action, &a.actor, &raw); err != nil {
			t.Fatal(err)
		}
		if err := json.Unmarshal(raw, &a.details); err != nil {
			t.Fatal(err)
		}
		out = append(out, a)
	}
	if err := rows.Err(); err != nil {
		t.Fatal(err)
	}
	return out
}

// #1869: each route leaves one row naming the admin, for the request that
// changed the host and for no refused or repeated one.
func TestHostPolicyAndIdleApplyRoutesAreAudited(t *testing.T) {
	pool := testPool(t)
	ctx := context.Background()
	store := NewStore(pool)
	hostID := seedHost(t, pool)
	confirmPolicyGroups(t, pool, hostID, "hardware", "idle_timeout_secs")

	if _, err := pool.Exec(ctx, `DELETE FROM users WHERE email='host-audit@t.local'`); err != nil {
		t.Fatal(err)
	}
	authSvc, err := auth.NewService(pool, auth.DefaultParams(), time.Hour)
	if err != nil {
		t.Fatal(err)
	}
	admin, err := authSvc.Register(ctx, "host-audit@t.local", "hostaudit", "password12345")
	if err != nil {
		t.Fatal(err)
	}
	if _, err := pool.Exec(ctx, `UPDATE users SET role='admin' WHERE id=$1::uuid`, admin.ID); err != nil {
		t.Fatal(err)
	}
	token, err := authSvc.Login(ctx, "host-audit@t.local", "password12345", "test")
	if err != nil {
		t.Fatal(err)
	}
	authHandler := auth.NewHandler(authSvc)
	mux := http.NewServeMux()
	NewHandler(store, &fakeDispatcher{}, fakeCounter(0), audit.NewStore(pool)).Register(mux, authHandler.RequireAuth, authHandler.RequireAdmin)
	base := "/v1/admin/hosts/" + hostID
	call := func(method, path, body string, want int) []byte {
		t.Helper()
		r := httptest.NewRequest(method, base+path, strings.NewReader(body))
		r.Header.Set("Authorization", "Bearer "+token.Plaintext)
		w := httptest.NewRecorder()
		mux.ServeHTTP(w, r)
		if w.Code != want {
			t.Fatalf("%s %s: %d %s, want %d", method, path, w.Code, w.Body.String(), want)
		}
		return w.Body.Bytes()
	}
	var want []hostActivity
	expect := func(step string) {
		t.Helper()
		if got := hostActivities(t, pool, hostID); !reflect.DeepEqual(got, want) {
			t.Fatalf("%s: activity %+v, want %+v", step, got, want)
		}
	}

	call(http.MethodPatch, "/policy", `{"expected_revision":"0","changes":{"idle_timeout_secs":{"source":"automatic"}}}`, http.StatusBadRequest)
	expect("an invalid edit")
	edit := `{"expected_revision":"0","changes":{"idle_timeout_secs":{"source":"explicit","value":900},"encoder":{"source":"explicit","value":"openh264"}}}`
	call(http.MethodPatch, "/policy", edit, http.StatusOK)
	want = append(want, hostActivity{"host.policy.update", admin.ID, map[string]any{
		"groups": []any{"hardware", "idle_timeout_secs"}, "keys": []any{"encoder", "idle_timeout_secs"}, "revision": "1"}})
	expect("an edit")
	call(http.MethodPatch, "/policy", edit, http.StatusConflict)
	expect("the same edit again")

	if _, err := store.StartRH05Boot(ctx); err != nil {
		t.Fatal(err)
	}
	completeEmptyHostJournal(t, store, hostID)
	preview, err := store.PreviewIdleApply(ctx, hostID, "hardware")
	if err != nil || preview == nil || !preview.Available {
		t.Fatalf("preview: %+v %v", preview, err)
	}
	approval := func(review ApprovalReview) string {
		body, err := json.Marshal(struct {
			Group string `json:"group"`
			ApprovalReview
		}{"hardware", review})
		if err != nil {
			t.Fatal(err)
		}
		return string(body)
	}
	review := reviewedIdleApply(preview)
	stale := review
	stale.ContentSHA256 = strings.Repeat("b", 64)
	call(http.MethodPost, "/idle-apply", approval(stale), http.StatusConflict)
	expect("a refused approval")
	var attempt IdleApplyAttempt
	if err := json.Unmarshal(call(http.MethodPost, "/idle-apply", approval(review), http.StatusAccepted), &attempt); err != nil {
		t.Fatal(err)
	}
	want = append(want, hostActivity{"host.idle_apply.approve", admin.ID, map[string]any{
		"group": "hardware", "attempt_id": attempt.AttemptID, "revision": "1", "content_sha256": preview.ContentSHA256}})
	expect("an approval")
	call(http.MethodPost, "/idle-apply", approval(review), http.StatusAccepted)
	expect("the same approval again")

	call(http.MethodPost, "/idle-apply/00000000-0000-4000-8000-0000000003ff/cancel", "", http.StatusNotFound)
	expect("a cancel of an unknown attempt")
	call(http.MethodPost, "/idle-apply/"+attempt.AttemptID+"/cancel", "", http.StatusOK)
	want = append(want, hostActivity{"host.idle_apply.cancel", admin.ID, map[string]any{
		"group": "hardware", "attempt_id": attempt.AttemptID, "phase": "revoked_unstarted"}})
	expect("a cancel")
	call(http.MethodPost, "/idle-apply/"+attempt.AttemptID+"/cancel", "", http.StatusOK)
	expect("the same cancel again")

	// The settings route saves through the same transaction and keeps its own action only.
	call(http.MethodPatch, "/settings", `{"overrides":{"idle_timeout_secs":600}}`, http.StatusOK)
	want = append(want, hostActivity{"host.settings.update", admin.ID, map[string]any{
		"keys": []any{"idle_timeout_secs"}, "restart_triggered": false}})
	expect("a settings edit")
}

func cancelActivities(t *testing.T, pool *pgxpool.Pool, hostID string) (out []hostActivity) {
	t.Helper()
	for _, a := range hostActivities(t, pool, hostID) {
		if a.action == "host.idle_apply.cancel" {
			out = append(out, a)
		}
	}
	return out
}

func TestCancellingAnOfferedIdleApplyIsAuditedOnce(t *testing.T) {
	pool := testPool(t)
	ctx := context.Background()
	store := NewStore(pool)
	hostID := seedHost(t, pool)
	_, offer := offerRestartAttempt(t, pool, store, hostID)
	for i := 0; i < 2; i++ {
		if got, err := store.CancelIdleApply(ctx, hostID, offer.AttemptID, releaseActor); err != nil || got.Phase != "cancel_pending" {
			t.Fatalf("cancel %d: %+v %v", i, got, err)
		}
	}
	want := []hostActivity{{"host.idle_apply.cancel", releaseActor, map[string]any{
		"group": "hardware", "attempt_id": offer.AttemptID, "phase": "cancel_pending"}}}
	if got := cancelActivities(t, pool, hostID); !reflect.DeepEqual(got, want) {
		t.Fatalf("activity %+v, want %+v", got, want)
	}
}

func TestARefusedIdleApplyCancelIsNotAudited(t *testing.T) {
	pool := testPool(t)
	ctx := context.Background()
	store := NewStore(pool)
	hostID := seedHost(t, pool)
	boot, offer := offerRestartAttempt(t, pool, store, hostID)
	if _, err := store.ObserveIdleState(ctx, hostID, offerConnection, liveReport(boot, offer, "accepted", "1")); err != nil {
		t.Fatal(err)
	}
	if _, err := store.CancelIdleApply(ctx, hostID, offer.AttemptID, releaseActor); !errors.Is(err, ErrIdleCancelTooLate) {
		t.Fatalf("cancel after acceptance: %v, want %v", err, ErrIdleCancelTooLate)
	}
	if got := cancelActivities(t, pool, hostID); len(got) != 0 {
		t.Fatalf("a refused cancel was audited: %+v", got)
	}
}

// A change and its row commit together: an audit write that fails changes nothing.
func TestHostPolicyChangesRollBackWhenTheAuditFails(t *testing.T) {
	pool := testPool(t)
	ctx := context.Background()
	store := NewStore(pool)
	hostID := seedHost(t, pool)
	confirmPolicyGroups(t, pool, hostID, "hardware")
	exec := func(sql string) {
		t.Helper()
		if _, err := pool.Exec(ctx, sql); err != nil {
			t.Fatal(err)
		}
	}
	// NOT VALID: this database holds rows other tests wrote.
	refuse := func() {
		t.Helper()
		exec(`ALTER TABLE admin_activity ADD CONSTRAINT test_refuse_host_audit CHECK (target_type <> 'host') NOT VALID`)
	}
	allow := func() {
		t.Helper()
		exec(`ALTER TABLE admin_activity DROP CONSTRAINT IF EXISTS test_refuse_host_audit`)
	}
	t.Cleanup(allow)
	edit := map[string]PolicyChoice{"encoder": {Source: "explicit", Value: "openh264"}}

	refuse()
	if _, err := store.SavePolicy(ctx, hostID, "0", edit, nil); err == nil {
		t.Fatal("an edit without its audit row was saved")
	}
	if got := currentRevision(t, store, hostID); got != "0" {
		t.Fatalf("revision %s after a failed audit, want 0", got)
	}
	allow()
	if _, err := store.SavePolicy(ctx, hostID, "0", edit, nil); err != nil {
		t.Fatal(err)
	}
	if _, err := store.StartRH05Boot(ctx); err != nil {
		t.Fatal(err)
	}
	completeEmptyHostJournal(t, store, hostID)
	preview, err := store.PreviewIdleApply(ctx, hostID, "hardware")
	if err != nil || preview == nil || !preview.Available {
		t.Fatalf("preview: %+v %v", preview, err)
	}

	refuse()
	if _, err := store.ApproveIdleApply(ctx, hostID, "hardware", reviewedIdleApply(preview), ""); err == nil {
		t.Fatal("an approval without its audit row was granted")
	}
	if got := holdKinds(t, pool, hostID); got != "" {
		t.Fatalf("holds %q after a failed audit, want none", got)
	}
	allow()
	approved, err := store.ApproveIdleApply(ctx, hostID, "hardware", reviewedIdleApply(preview), "")
	if err != nil {
		t.Fatal(err)
	}

	refuse()
	if _, err := store.CancelIdleApply(ctx, hostID, approved.AttemptID, ""); err == nil {
		t.Fatal("a cancel without its audit row was recorded")
	}
	if got, err := store.GetIdleApply(ctx, hostID, approved.AttemptID); err != nil || got.Phase != "waiting" || !got.AdmissionRestricted {
		t.Fatalf("attempt after a failed audit: %+v %v, want waiting and held", got, err)
	}
}
