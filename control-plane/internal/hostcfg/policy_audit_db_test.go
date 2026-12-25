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
	// Upper-case ids in the URLs: a row still carries them as stored.
	base := "/v1/admin/hosts/" + strings.ToUpper(hostID)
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
	call(http.MethodPost, "/idle-apply/"+strings.ToUpper(attempt.AttemptID)+"/cancel", "", http.StatusOK)
	want = append(want, hostActivity{"host.idle_apply.cancel", admin.ID, map[string]any{
		"group": "hardware", "attempt_id": attempt.AttemptID, "phase": "revoked_unstarted"}})
	expect("a cancel")
	call(http.MethodPost, "/idle-apply/"+attempt.AttemptID+"/cancel", "", http.StatusOK)
	expect("the same cancel again")

	// The settings route saves through the same transaction and keeps its own action only.
	base = "/v1/admin/hosts/" + hostID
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

// An edit that ends an open approval names it; the next edit, which ends none, does not.
func TestAPolicyEditNamesTheApprovalItEnds(t *testing.T) {
	for state, open := range map[string]func(*testing.T, *pgxpool.Pool, *Store, string) string{
		"waiting": waitingIdleApply,
		"offered": func(t *testing.T, pool *pgxpool.Pool, store *Store, hostID string) string {
			_, offer := offerRestartAttempt(t, pool, store, hostID)
			return offer.AttemptID
		},
	} {
		t.Run(state, func(t *testing.T) {
			pool := testPool(t)
			store := NewStore(pool)
			hostID := seedHost(t, pool)
			attemptID := open(t, pool, store, hostID)
			for _, revision := range []string{"1", "2"} {
				if _, err := store.SavePolicy(context.Background(), hostID, revision, map[string]PolicyChoice{"encoder": {Source: "explicit", Value: "va"}}, nil); err != nil {
					t.Fatal(err)
				}
			}
			rows := hostActivities(t, pool, hostID)
			want := []hostActivity{
				{"host.policy.update", "", map[string]any{"groups": []any{"hardware"}, "keys": []any{"encoder"}, "revision": "2", "revoked_attempt_id": attemptID}},
				{"host.policy.update", "", map[string]any{"groups": []any{"hardware"}, "keys": []any{"encoder"}, "revision": "3"}},
			}
			if len(rows) < 2 || !reflect.DeepEqual(rows[len(rows)-2:], want) {
				t.Fatalf("activity %+v, want it to end %+v", rows, want)
			}
		})
	}
}

// waitingIdleApply saves an encoder choice as revision 1 and approves it.
func waitingIdleApply(t *testing.T, pool *pgxpool.Pool, store *Store, hostID string) string {
	t.Helper()
	ctx := context.Background()
	confirmPolicyGroups(t, pool, hostID, "hardware")
	if _, err := store.SavePolicy(ctx, hostID, "0", map[string]PolicyChoice{"encoder": {Source: "explicit", Value: "openh264"}}, nil); err != nil {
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
	approved, err := store.ApproveIdleApply(ctx, hostID, "hardware", reviewedIdleApply(preview), "")
	if err != nil {
		t.Fatal(err)
	}
	return approved.AttemptID
}

// On a pool of one connection an audit write outside the transaction waits for
// the connection the transaction holds. ApproveIdleApply is covered by
// TestIdleApprovalUsesOneConnectionForLockedReview.
func TestPolicySaveAndIdleCancelAuditOnTheirOwnConnection(t *testing.T) {
	pool := testPool(t)
	hostID := seedHost(t, pool)
	config := pool.Config()
	config.MaxConns = 1
	one, err := pgxpool.NewWithConfig(context.Background(), config)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(one.Close)
	limited := NewStore(one)
	attemptID := waitingIdleApply(t, pool, NewStore(pool), hostID)
	deadline := func() context.Context {
		ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
		t.Cleanup(cancel)
		return ctx
	}
	if got, err := limited.CancelIdleApply(deadline(), hostID, attemptID, ""); err != nil || got.Phase != "revoked_unstarted" {
		t.Fatalf("cancel on one connection: %+v %v", got, err)
	}
	if view, err := limited.SavePolicy(deadline(), hostID, "1", map[string]PolicyChoice{"encoder": {Source: "explicit", Value: "va"}}, nil); err != nil || view.Revision != "2" {
		t.Fatalf("save on one connection: %+v %v", view, err)
	}
	var actions []string
	for _, a := range hostActivities(t, pool, hostID) {
		actions = append(actions, a.action)
	}
	if want := []string{"host.policy.update", "host.idle_apply.approve", "host.idle_apply.cancel", "host.policy.update"}; !reflect.DeepEqual(actions, want) {
		t.Fatalf("activity %v, want %v", actions, want)
	}
}

// hostAuditFault makes every audit write about a host fail, until allow.
func hostAuditFault(t *testing.T, pool *pgxpool.Pool) (refuse, allow func()) {
	t.Helper()
	exec := func(sql string) {
		t.Helper()
		if _, err := pool.Exec(context.Background(), sql); err != nil {
			t.Fatal(err)
		}
	}
	// NOT VALID: this database holds rows other tests wrote.
	refuse = func() {
		t.Helper()
		exec(`ALTER TABLE admin_activity ADD CONSTRAINT test_refuse_host_audit CHECK (target_type <> 'host') NOT VALID`)
	}
	allow = func() {
		t.Helper()
		exec(`ALTER TABLE admin_activity DROP CONSTRAINT IF EXISTS test_refuse_host_audit`)
	}
	allow() // a killed earlier run may have left it
	t.Cleanup(allow)
	return refuse, allow
}

// A caller's mistake is a 400 or a 409 that says so; a database fault is a 500
// that keeps its text out of the answer.
func TestPolicyPatchSeparatesARefusedEditFromADatabaseFault(t *testing.T) {
	pool := testPool(t)
	store := NewStore(pool)
	hostID := seedHost(t, pool)
	confirmPolicyGroups(t, pool, hostID, "hardware", "home_root")
	refuse, allow := hostAuditFault(t, pool)
	mux := policyMux(NewHandler(store, &fakeDispatcher{}, nil))
	choice := func(key string, value any) map[string]PolicyChoice {
		return map[string]PolicyChoice{key: {Source: "explicit", Value: value}}
	}
	good := choice("encoder", "openh264")
	for name, tc := range map[string]struct {
		host, revision string
		changes        map[string]PolicyChoice
		status         int
		code           string
	}{
		"no changes":                         {hostID, "0", nil, http.StatusBadRequest, "validation_failed"},
		"a revision that is not canonical":   {hostID, "00", good, http.StatusBadRequest, "validation_failed"},
		"a source the key does not support":  {hostID, "0", map[string]PolicyChoice{"home_root": {Source: "automatic"}}, http.StatusBadRequest, "unsupported_source"},
		"a root the stored host rules out":   {hostID, "0", choice("home_root", "/srv/homes"), http.StatusBadRequest, "validation_failed"},
		"a string the database cannot store": {hostID, "0", choice("render_node", "a\x00b"), http.StatusBadRequest, "validation_failed"},
		"a malformed host id":                {"h1", "0", good, http.StatusBadRequest, "validation_failed"},
		"an unknown host":                    {"00000000-0000-4000-8000-0000000003ff", "0", good, http.StatusNotFound, "not_found"},
		"a stale revision":                   {hostID, "7", good, http.StatusConflict, "stale_revision"},
		"a group the agent does not own":     {hostID, "0", choice("gop", 90), http.StatusConflict, "upgrade_required"},
	} {
		if rr := patchPolicy(t, mux, tc.host, tc.revision, tc.changes); rr.Code != tc.status || errorCode(t, rr) != tc.code {
			t.Errorf("%s: %d %s, want %d %s", name, rr.Code, rr.Body.String(), tc.status, tc.code)
		}
	}
	refuse()
	rr := patchPolicy(t, mux, hostID, "0", good)
	allow()
	if rr.Code != http.StatusInternalServerError || !strings.Contains(rr.Body.String(), "could not save host policy") || strings.Contains(rr.Body.String(), "test_refuse") {
		t.Fatalf("a database fault: %d %s, want 500 without the database's text", rr.Code, rr.Body.String())
	}
	if rr := patchPolicy(t, mux, hostID, "0", good); rr.Code != http.StatusOK {
		t.Fatalf("after the fault: %d %s", rr.Code, rr.Body.String())
	}
}

// A change and its row commit together: an audit write that fails changes nothing.
func TestHostPolicyChangesRollBackWhenTheAuditFails(t *testing.T) {
	pool := testPool(t)
	ctx := context.Background()
	store := NewStore(pool)
	hostID := seedHost(t, pool)
	confirmPolicyGroups(t, pool, hostID, "hardware")
	refuse, allow := hostAuditFault(t, pool)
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
