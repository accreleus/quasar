package session

// cert_history_http_db_test.go — the menu (GET /v1/me/profiles), the launch gate
// and the dispatched rung (POST /v1/sessions) must agree on a device with
// client-performance history (PR #1743 review, F1–F5). Device-bound tokens, so
// every read is scoped the way a real client's is.

import (
	"context"
	"encoding/json"
	"net/http"
	"testing"
	"time"

	"github.com/accreleus/quasar/control-plane/internal/httpx"
)

func TestCertHistoryMenuAndLaunchAgree(t *testing.T) {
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
		menu       map[string]string // launch profile or rung id -> eligibility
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
			hostCodecs: `["h264"]`,
			fails:      []fail{{"1080p60", ""}},
			menu:       map[string]string{"1080p60": "ineligible"},
			launches:   []launch{{want: http.StatusConflict, wantCode: httpx.CodeProfileIneligible}},
		},
		{
			name:       "a retry-due presentation fail offers the chain as risky",
			hostCodecs: `["h264"]`,
			fails:      []fail{{"1080p60", ""}},
			failAge:    PresentationRetryAfter + time.Hour,
			menu:       map[string]string{"1080p60": "risky"},
			launches:   []launch{{want: http.StatusCreated, wantRung: "1080p60-h264"}},
		},
		{
			name:       "the recommendation skips a retry-due chain",
			hostCodecs: `["h264","h265"]`,
			probe:      map[string]any{"codecs": map[string]bool{"h264": true, "hevc": true, "av1": false}},
			fails:      []fail{{"duo", ""}}, // the recommended chain here
			failAge:    PresentationRetryAfter + time.Hour,
			menu:       map[string]string{"duo": "risky", "4k60": "eligible"},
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
