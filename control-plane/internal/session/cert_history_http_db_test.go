package session

// cert_history_http_db_test.go — the menu (GET /v1/me/profiles), the launch gate
// and the dispatched rung (POST /v1/sessions) must agree on a device with
// client-performance history (PR #1743 review, F1–F5). Device-bound tokens, so
// every read is scoped the way a real client's is.

import (
	"context"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"testing"
	"time"

	"github.com/accreleus/quasar/control-plane/internal/audit"
	"github.com/accreleus/quasar/control-plane/internal/auth"
	"github.com/accreleus/quasar/control-plane/internal/httpx"
)

func TestCertHistoryMenuAndLaunchAgree(t *testing.T) {
	t.Parallel()
	type launch struct {
		codec    string // explicit stream.codec; "" is Auto
		admin    bool
		profile  string // default 1080p60
		implicit bool   // no profile_id: the server picks
		want     int
		wantCode string // error code, on a non-201
		wantRung string // rung dispatched, on 201; "" for an implicit launch
	}
	type fail struct{ id, codec string }
	cases := []struct {
		name       string
		hostCodecs string
		probe      map[string]any // nil: the device has no fresh probe
		fails      []fail
		failAge    time.Duration
		savedPref  string            // the account's default launch profile
		menu       map[string]string // launch profile or rung id -> eligibility
		retryDue   string            // launch profile whose first reason is the recorded fail
		launches   []launch
	}{
		{
			// The Apple TV: one 1080p60-h264 fail on an HEVC device and an HEVC host.
			name:       "hevc device keeps its hevc rungs after an h264 fail",
			hostCodecs: `["h264","h265"]`,
			probe:      map[string]any{"codecs": map[string]bool{"h264": true, "hevc": true, "av1": false}},
			fails:      []fail{{"1080p60-h264", "h264"}},
			menu: map[string]string{
				"1080p60-hevc": "eligible", "1440p60-hevc": "eligible", "4k60-hevc": "eligible",
				"1080p60-h264": "ineligible",
			},
			launches: []launch{
				{want: http.StatusCreated, wantRung: "1080p60-hevc"},
				{profile: "4k60", want: http.StatusCreated, wantRung: "4k60-hevc"},
				{codec: "h265", want: http.StatusCreated, wantRung: "1080p60-hevc"},
				{codec: "h264", want: http.StatusConflict, wantCode: httpx.CodeProfileIneligible},
				// No av1 rung: 400 before any 409.
				{codec: "av1", want: http.StatusBadRequest, wantCode: httpx.CodeValidationFailed},
				{implicit: true, want: http.StatusCreated},
				// The admin's own device carries the same fail: the retest bypasses it.
				{codec: "h264", admin: true, want: http.StatusCreated, wantRung: "1080p60-h264"},
			},
		},
		{
			name:       "h264-only device is refused, not floored",
			hostCodecs: `["h264","h265"]`,
			probe:      map[string]any{"codecs": map[string]bool{"h264": true, "hevc": false, "av1": false}},
			fails:      []fail{{"1080p60-h264", "h264"}},
			menu:       map[string]string{"1080p60": "ineligible", "4k60": "ineligible"},
			launches: []launch{
				{want: http.StatusConflict, wantCode: httpx.CodeProfileIneligible},
				{codec: "h264", admin: true, want: http.StatusCreated, wantRung: "1080p60-h264"},
			},
		},
		{
			// F2a: the gate reads the same host capability as the menu. Without
			// it the HEVC rung passed the gate and the walk floored onto the
			// failed H.264 rung.
			name:       "host without hevc refuses at the gate",
			hostCodecs: `["h264"]`,
			probe:      map[string]any{"codecs": map[string]bool{"h264": true, "hevc": true, "av1": false}},
			fails:      []fail{{"1080p60-h264", "h264"}},
			menu:       map[string]string{"1080p60": "ineligible", "1080p60-hevc": "ineligible"},
			launches: []launch{
				{want: http.StatusConflict, wantCode: httpx.CodeProfileIneligible},
				// An explicit codec the host cannot encode keeps placement's answer.
				{codec: "h265", want: http.StatusServiceUnavailable, wantCode: httpx.CodeNoHostAvailable},
			},
		},
		{
			// R9: a host fault and a history fault at once. The gate runs before
			// placement, so the 409 wins over the 503.
			name:       "history fault beats host fault",
			hostCodecs: `["h264"]`,
			probe:      map[string]any{"codecs": map[string]bool{"h264": true, "hevc": true, "av1": false}},
			fails:      []fail{{"1080p60-h264", "h264"}, {"1080p60-hevc", "h265"}},
			menu:       map[string]string{"1080p60": "ineligible"},
			launches: []launch{
				{codec: "h265", want: http.StatusConflict, wantCode: httpx.CodeProfileIneligible},
				{want: http.StatusConflict, wantCode: httpx.CodeProfileIneligible},
			},
		},
		{
			// F5 (contract-compatible part): a stale probe dispatches only H.264,
			// so a chain whose every H.264 rung failed is refused.
			name:       "probe-less device with an h264 fail is refused",
			hostCodecs: `["h264","h265"]`,
			probe:      nil,
			fails:      []fail{{"1080p60-h264", "h264"}},
			menu:       map[string]string{"1080p60": "ineligible", "1440p60": "ineligible", "4k60": "ineligible"},
			launches: []launch{
				{want: http.StatusConflict, wantCode: httpx.CodeProfileIneligible},
				{codec: "h264", admin: true, want: http.StatusCreated, wantRung: "1080p60-h264"},
			},
		},
		{
			// F3: an explicit codec is judged on the rung clamp 0 dispatches, the
			// first rung of that codec, not on any rung of it.
			name:       "explicit codec is judged on its first rung",
			hostCodecs: `["h264","h265"]`,
			probe:      map[string]any{"codecs": map[string]bool{"h264": true, "hevc": true, "av1": false}},
			fails:      []fail{{"duo-hevc-2160", "h265"}},
			menu:       map[string]string{"duo": "risky", "duo-hevc-2160": "ineligible", "duo-hevc-1080": "eligible"},
			launches: []launch{
				{profile: "duo", codec: "h265", want: http.StatusConflict, wantCode: httpx.CodeProfileIneligible},
				{profile: "duo", want: http.StatusCreated, wantRung: "duo-hevc-1080"},
				{profile: "duo", codec: "h265", admin: true, want: http.StatusCreated, wantRung: "duo-hevc-2160"},
			},
		},
		{
			name:       "a fresh presentation fail hides the chain",
			hostCodecs: `["h264","h265"]`,
			probe:      map[string]any{"codecs": map[string]bool{"h264": true, "hevc": true, "av1": false}},
			fails:      []fail{{"1080p60", ""}},
			menu:       map[string]string{"1080p60": "ineligible", "1080p60-hevc": "eligible", "4k60": "eligible"},
			launches: []launch{
				{want: http.StatusConflict, wantCode: httpx.CodeProfileIneligible},
				{profile: "4k60", want: http.StatusCreated, wantRung: "4k60-hevc"},
			},
		},
		{
			// With no fresh probe the recommendation is the conservative default
			// (1080p60) whatever its verdict, so the implicit launch retries it.
			name:       "a retry-due chain is risky and launchable without a probe",
			hostCodecs: `["h264"]`,
			fails:      []fail{{"1080p60", ""}},
			failAge:    PresentationRetryAfter + time.Hour,
			menu:       map[string]string{"1080p60": "risky"},
			retryDue:   "1080p60",
			launches: []launch{
				{want: http.StatusCreated, wantRung: "1080p60-h264"},
				{implicit: true, want: http.StatusCreated, wantRung: "1080p60-h264"},
			},
		},
		{
			name:       "a saved default on a retry-due chain launches it",
			hostCodecs: `["h264","h265"]`,
			probe:      map[string]any{"codecs": map[string]bool{"h264": true, "hevc": true, "av1": false}},
			fails:      []fail{{"1440p60", ""}},
			failAge:    PresentationRetryAfter + time.Hour,
			savedPref:  "1440p60",
			menu:       map[string]string{"1440p60": "risky"},
			retryDue:   "1440p60",
			launches:   []launch{{implicit: true, want: http.StatusCreated, wantRung: "1440p60-hevc"}},
		},
		{
			name:       "the recommendation skips a retry-due chain",
			hostCodecs: `["h264","h265"]`,
			probe:      map[string]any{"codecs": map[string]bool{"h264": true, "hevc": true, "av1": false}},
			fails:      []fail{{"duo", ""}}, // the recommended chain here
			failAge:    PresentationRetryAfter + time.Hour,
			menu:       map[string]string{"duo": "risky", "4k60": "eligible"},
			retryDue:   "duo",
			launches: []launch{
				{implicit: true, want: http.StatusCreated, wantRung: "4k60-hevc"},
				{profile: "duo", want: http.StatusCreated, wantRung: "duo-hevc-2160"},
			},
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			pool := testDB(t)
			srv, authSvc, store := newMetricsServer(t, pool)
			ctx := context.Background()
			_, appID, hostID := seed1080pApp(t, pool)
			setHostCodecs(t, pool, hostID, tc.hostCodecs)
			appleTVChains(t, pool)
			seedChain(t, pool, "duo", []chainRung{
				{id: "duo-hevc-2160", codec: "hevc", w: 3840, h: 2160},
				{id: "duo-hevc-1080", codec: "hevc", w: 1920, h: 1080},
				{id: "duo-h264", codec: "h264", w: 1920, h: 1080},
			})

			const pass = "quasar-fixture-pw-08"
			u, err := authSvc.Register(ctx, "cert@test.local", "certuser", pass)
			if err != nil {
				t.Fatalf("register: %v", err)
			}
			a, err := authSvc.Register(ctx, "certadmin@test.local", "certadmin", pass)
			if err != nil {
				t.Fatalf("register admin: %v", err)
			}
			if _, err := pool.Exec(ctx, `UPDATE users SET role = 'admin' WHERE id = $1::uuid`, a.ID); err != nil {
				t.Fatalf("promote admin: %v", err)
			}
			userTok := loginTokWithDevice(t, authSvc, "cert@test.local", pass, "tv")
			adminTok := loginTokWithDevice(t, authSvc, "certadmin@test.local", pass, "tv")

			// The admin's own device carries the same probe and the same fails, so an
			// admin 201 shows the bypass rather than a clean device.
			failed := map[string]bool{}
			for _, uid := range []string{u.ID, a.ID} {
				caps := goodLinkCaps()
				for k, v := range tc.probe {
					caps[k] = v
				}
				if tc.probe == nil {
					caps["codecs"] = map[string]bool{"h264": true, "hevc": true, "av1": true}
					caps["measured_at"] = time.Now().Add(-31 * 24 * time.Hour).UTC().Format(time.RFC3339)
				}
				seedDeviceCaps(t, pool, uid, "tv", caps, time.Now())
				for _, f := range tc.fails {
					if err := store.RecordProfileOutcome(ctx, uid, "tv", f.id, f.codec, outcomeFail, strptr("decode_degrading")); err != nil {
						t.Fatalf("record fail %s: %v", f.id, err)
					}
					failed[f.id] = true
				}
			}

			if _, err := pool.Exec(ctx, `UPDATE user_device_profile_history SET updated_at = now() - $1::interval`, tc.failAge.String()); err != nil {
				t.Fatalf("age fails: %v", err)
			}
			if tc.savedPref != "" {
				if _, err := store.UpdateUserProfilePreferences(ctx, u.ID, &tc.savedPref); err != nil {
					t.Fatalf("save default profile: %v", err)
				}
			}

			resp, body := getProfiles(t, srv.URL+"/v1/me/profiles?app_id="+appID, userTok)
			if resp.StatusCode != http.StatusOK {
				t.Fatalf("GET /v1/me/profiles = %d", resp.StatusCode)
			}
			for id, want := range tc.menu {
				got := ""
				if lp := launchProfileByID(body, id); lp != nil {
					got = lp.Eligibility
				} else if r := rungByID(body, id); r != nil {
					got = r.Eligibility
				}
				if got != want {
					t.Errorf("menu %s = %q, want %q", id, got, want)
				}
			}
			if tc.retryDue != "" {
				lp := launchProfileByID(body, tc.retryDue)
				if lp == nil || len(lp.Reasons) == 0 || lp.Reasons[0].Code != "historical_client_performance_failed" {
					t.Errorf("menu %s = %+v, want the recorded fail as its first reason", tc.retryDue, lp)
				}
			}

			for _, l := range tc.launches {
				tok := userTok
				if l.admin {
					tok = adminTok
				}
				req := map[string]any{"app_id": appID}
				if !l.implicit {
					req["profile_id"] = "1080p60"
					if l.profile != "" {
						req["profile_id"] = l.profile
					}
				}
				if l.codec != "" {
					req["stream"] = map[string]any{"codec": l.codec}
				}
				resp := doJSON(t, "POST", srv.URL+"/v1/sessions", tok, req)
				var out struct {
					Session struct {
						ID string `json:"id"`
					} `json:"session"`
					Error struct {
						Code string `json:"code"`
					} `json:"error"`
				}
				decErr := json.NewDecoder(resp.Body).Decode(&out)
				_ = resp.Body.Close()
				if resp.StatusCode != l.want {
					t.Errorf("launch %+v = %d (%s), want %d", l, resp.StatusCode, out.Error.Code, l.want)
					continue
				}
				if l.want != http.StatusCreated {
					if out.Error.Code != l.wantCode {
						t.Errorf("launch %+v code = %q, want %q", l, out.Error.Code, l.wantCode)
					}
					continue
				}
				if decErr != nil {
					t.Fatalf("decode launch body: %v", decErr)
				}
				sess, err := store.Get(ctx, out.Session.ID)
				if err != nil {
					t.Fatalf("get session: %v", err)
				}
				rungID := deref(sess.StreamProfileID)
				if l.wantRung != "" && rungID != l.wantRung {
					t.Errorf("launch %+v dispatched rung %q, want %q", l, rungID, l.wantRung)
				}
				if !l.admin && failed[rungID] {
					t.Errorf("launch %+v dispatched the failed rung %q", l, rungID)
				}
				rung, err := store.GetStreamProfile(ctx, rungID)
				if err != nil {
					t.Fatalf("launch %+v: rung %q: %v", l, rungID, err)
				}
				wire, _ := catalogToWire(rung.Codec)
				if sess.Width != rung.Width || sess.Height != rung.Height || sess.FPS != rung.FPS || sess.Codec != wire {
					t.Errorf("launch %+v streams %dx%d@%d %s, rung %s is %dx%d@%d %s", l,
						sess.Width, sess.Height, sess.FPS, sess.Codec, rung.ID, rung.Width, rung.Height, rung.FPS, wire)
				}
				stopSessionRow(t, pool, sess.ID)
			}
		})
	}
}

// TestAdminClearPerformanceHistory (#1830, amendment 119): the reset is
// admin-only, reaches every device and codec of that user and no one else's, and
// the hidden chain is offered on the next menu read.
func TestAdminClearPerformanceHistory(t *testing.T) {
	t.Parallel()
	pool := testDB(t)
	ctx := context.Background()
	authSvc, err := auth.NewService(pool, auth.DefaultParams(), time.Hour)
	if err != nil {
		t.Fatalf("auth service: %v", err)
	}
	store := NewStore(pool)
	mux := http.NewServeMux()
	ah := auth.NewHandler(authSvc)
	NewHandler(newTestCoordinator(t, store, newFakeDispatcher(true), testLogger()), store, audit.NewStore(pool)).
		Register(mux, ah.RequireAuth, ah.RequireAdmin)
	srv := httptest.NewServer(mux)
	defer srv.Close()
	appleTVChains(t, pool)

	const pass = "quasar-fixture-pw-08"
	ids := map[string]string{}
	for _, name := range []string{"admin", "target", "other"} {
		u, err := authSvc.Register(ctx, name+"@test.local", name, pass)
		if err != nil {
			t.Fatalf("register %s: %v", name, err)
		}
		ids[name] = u.ID
		seedDeviceProbe(t, pool, u.ID, "tv", true, false, time.Now())
	}
	if _, err := pool.Exec(ctx, `UPDATE users SET role = 'admin' WHERE id = $1::uuid`, ids["admin"]); err != nil {
		t.Fatalf("promote admin: %v", err)
	}
	adminTok := loginTokWithDevice(t, authSvc, "admin@test.local", pass, "tv")
	userTok := loginTokWithDevice(t, authSvc, "target@test.local", pass, "tv")

	for _, f := range []struct{ user, device, id, codec string }{
		{"target", "tv", "1080p60", ""},
		{"target", "tv", "4k60-hevc", "h265"},
		{"target", "phone", "4k60", ""},
		{"other", "tv", "1080p60", ""},
	} {
		if err := store.RecordProfileOutcome(ctx, ids[f.user], f.device, f.id, f.codec, outcomeFail, strptr("presentation_degrading")); err != nil {
			t.Fatalf("record fail: %v", err)
		}
	}
	if err := store.RecordProfilePass(ctx, ids["target"], "tv", "1440p60", "1440p60-hevc", "h265"); err != nil {
		t.Fatalf("record pass: %v", err)
	}
	// One of the fails has expired: the reset takes it too.
	if _, err := pool.Exec(ctx, `UPDATE user_device_profile_history SET updated_at = now() - interval '20 days' WHERE device_key = 'phone'`); err != nil {
		t.Fatalf("expire a fail: %v", err)
	}

	menu := func() string {
		t.Helper()
		resp, body := getProfiles(t, srv.URL+"/v1/me/profiles", userTok)
		if resp.StatusCode != http.StatusOK {
			t.Fatalf("GET /v1/me/profiles = %d", resp.StatusCode)
		}
		lp := launchProfileByID(body, "1080p60")
		if lp == nil {
			t.Fatal("1080p60 missing from the menu")
		}
		return lp.Eligibility
	}
	clear := func(tok, id string, wantStatus int, wantCleared int64) {
		t.Helper()
		resp := doJSON(t, "DELETE", srv.URL+"/v1/admin/users/"+id+"/performance-history", tok, nil)
		defer func() { _ = resp.Body.Close() }()
		if resp.StatusCode != wantStatus {
			t.Fatalf("clear %s = %d, want %d", id, resp.StatusCode, wantStatus)
		}
		if wantStatus != http.StatusOK {
			return
		}
		var out struct {
			Cleared *int64 `json:"cleared"`
		}
		if err := json.NewDecoder(resp.Body).Decode(&out); err != nil || out.Cleared == nil {
			t.Fatalf("clear %s body: cleared missing (err %v)", id, err)
		}
		if *out.Cleared != wantCleared {
			t.Fatalf("clear %s = %d rows, want %d", id, *out.Cleared, wantCleared)
		}
	}
	rows := func(user, outcome string) (n int) {
		t.Helper()
		if err := pool.QueryRow(ctx, `SELECT count(*) FROM user_device_profile_history WHERE user_id = $1::uuid AND outcome = $2`,
			ids[user], outcome).Scan(&n); err != nil {
			t.Fatalf("count history: %v", err)
		}
		return n
	}

	if got := menu(); got != "ineligible" {
		t.Fatalf("menu before the reset = %q, want ineligible", got)
	}
	clear("", ids["target"], http.StatusUnauthorized, 0)
	clear(userTok, ids["target"], http.StatusForbidden, 0)
	clear(adminTok, "00000000-0000-4000-8000-000000000000", http.StatusNotFound, 0)
	clear(adminTok, "not-a-uuid", http.StatusNotFound, 0)
	if n := rows("target", outcomeFail); n != 3 {
		t.Fatalf("refused calls left %d fails, want 3", n)
	}

	// An actor the audit insert cannot store fails the insert: nothing is cleared.
	if _, err := store.ClearPerformanceFailures(ctx, "not-a-uuid", ids["target"]); err == nil {
		t.Fatal("a failed audit write was ignored")
	}
	if n := rows("target", outcomeFail); n != 3 {
		t.Fatalf("a failed audit write left %d fails, want 3", n)
	}

	clear(adminTok, ids["target"], http.StatusOK, 3)
	if got := menu(); got != "eligible" {
		t.Errorf("menu after the reset = %q, want eligible", got)
	}
	clear(adminTok, ids["target"], http.StatusOK, 0)
	if p, o := rows("target", outcomePass), rows("other", outcomeFail); p != 1 || o != 1 {
		t.Errorf("after the reset: target passes %d, other user's fails %d; want 1 and 1", p, o)
	}

	// One row: the refused calls and the empty second one record nothing.
	var n int
	var actor, details string
	if err := pool.QueryRow(ctx, `SELECT count(*), coalesce(min(actor_user_id::text), ''), coalesce(min(details::text), '')
		FROM admin_activity WHERE action = 'user.performance_history_cleared' AND target_type = 'user' AND target_id = $1`,
		ids["target"]).Scan(&n, &actor, &details); err != nil {
		t.Fatalf("read activity: %v", err)
	}
	if n != 1 || actor != ids["admin"] || details != `{"cleared": 3}` {
		t.Errorf("activity = %d row(s), actor %s, details %s; want one by the admin with cleared 3", n, actor, details)
	}

	// Another admin's history is no exception.
	if _, err := pool.Exec(ctx, `UPDATE users SET role = 'admin' WHERE id = $1::uuid`, ids["other"]); err != nil {
		t.Fatalf("promote other: %v", err)
	}
	clear(adminTok, ids["other"], http.StatusOK, 1)
}
