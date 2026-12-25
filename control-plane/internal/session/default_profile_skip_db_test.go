package session

// default_profile_skip_db_test.go — a launch with no profile_id skips a saved or
// global default this device cannot run (#1849; control-api.md §Launch by profile,
// amendment 129), over HTTP so the 409 and the session body are the client's.

import (
	"context"
	"encoding/json"
	"net/http"
	"testing"
	"time"

	"github.com/accreleus/quasar/control-plane/internal/httpx"
)

func TestImplicitLaunchSkipsADefaultTheDeviceCannotRun(t *testing.T) {
	pool := testDB(t)
	srv, authSvc, store := newMetricsServer(t, pool)
	ctx := context.Background()
	_, appID, hostID := seed1080pApp(t, pool)
	setHostCodecs(t, pool, hostID, `["h264","h265","av1"]`)

	// Only these chains, in recommendation order (sort_order ties break on id). The
	// probe decodes H.264 and AV1, so soft's HEVC top rung makes it risky.
	must(t, exec(t, pool, `DELETE FROM launch_profile_rungs`))
	must(t, exec(t, pool, `DELETE FROM launch_profiles`))
	for id, top := range map[string]string{"1080p60": "", "global": "", "other": "", "pref": "av1", "soft": "hevc"} {
		rungs := []chainRung{{id: id + "-h264", codec: "h264", w: 1920, h: 1080}}
		if top != "" {
			rungs = append([]chainRung{{id: id + "-" + top, codec: top, w: 1920, h: 1080}}, rungs...)
		}
		seedChain(t, pool, id, rungs)
	}

	const pass = "quasar-fixture-pw-08"
	u, err := authSvc.Register(ctx, "skip@test.local", "skipuser", pass)
	if err != nil {
		t.Fatalf("register: %v", err)
	}
	a, err := authSvc.Register(ctx, "skipadmin@test.local", "skipadmin", pass)
	if err != nil {
		t.Fatalf("register admin: %v", err)
	}
	must(t, exec(t, pool, `UPDATE users SET role = 'admin' WHERE id = $1::uuid`, a.ID))
	userTok := loginTokWithDevice(t, authSvc, "skip@test.local", pass, "tv")
	phoneTok := loginTokWithDevice(t, authSvc, "skip@test.local", pass, "phone")
	adminTok := loginTokWithDevice(t, authSvc, "skipadmin@test.local", pass, "tv")

	const recommended = "1080p60"
	codec := func(c string) map[string]any { return map[string]any{"stream": map[string]any{"codec": c}} }
	type fail struct{ id, codec string }
	held := func(ids ...string) (out []fail) { // hidden after a presentation fail
		for _, id := range ids {
			out = append(out, fail{id, ""})
		}
		return out
	}
	cases := []struct {
		name         string
		pref, global string
		overridesOff bool
		policy, pin  string // app; "" is inherit
		allow        []string
		staleProbe   bool
		fails        []fail // on device tv, for the user and the admin
		failAge      time.Duration
		internal     string // made internal after it was saved
		breakRead    string // SQL that breaks one launch-path read
		repairRead   string
		tok          string         // default the user's token on tv
		body         map[string]any // besides app_id
		want         string         // the session's profile_id; "" is 409 profile_ineligible, no row
		whenCleared  string         // what the same launch starts once the fails are gone
	}{
		{name: "preference held, global fine", pref: "pref", global: "global", fails: held("pref"), want: "global", whenCleared: "pref"},
		{name: "both held", pref: "pref", global: "global", fails: held("pref", "global"), want: recommended, whenCleared: "pref"},
		{name: "no preference, global held", global: "global", fails: held("global"), want: recommended, whenCleared: "global"},
		{name: "preference outside the allow-list, global held", pref: "pref", global: "global", allow: []string{"global", "other"}, fails: held("global"), want: "other"},
		{name: "risky preference", pref: "soft", global: "global", want: "soft"},
		{name: "retry-due preference", pref: "pref", global: "global", fails: held("pref"), failAge: PresentationRetryAfter + time.Hour, want: "pref"},
		{name: "overrides off, global held", pref: "pref", global: "global", overridesOff: true, fails: held("global"), want: recommended, whenCleared: "global"},
		{name: "prefer pin held", policy: "prefer", pin: "other", pref: "pref", global: "global", fails: held("other")},
		{name: "force pin held", policy: "force", pin: "other", pref: "pref", global: "global", fails: held("other")},
		{name: "admin, preference held", tok: adminTok, pref: "pref", global: "global", fails: held("pref"), want: "pref"},
		{name: "explicit profile held", pref: "global", fails: held("pref"), body: map[string]any{"profile_id": "pref"}},
		{name: "no probe, the recommendation's fallback held", pref: "pref", staleProbe: true, fails: held("pref", recommended)},
		{name: "every H.264 rung failed, stale probe", pref: "pref", global: "global", staleProbe: true, fails: []fail{{"pref-h264", "h264"}}, want: "global"},
		{name: "every H.264 rung failed, stale probe, explicit av1", pref: "pref", global: "global", staleProbe: true, fails: []fail{{"pref-h264", "h264"}}, body: codec("av1"), want: "pref"},
		{name: "preference held, explicit codec", pref: "pref", global: "global", fails: held("pref"), body: codec("av1")},
		{name: "empty stream block is no stream block", pref: "pref", global: "global", fails: held("pref"), body: map[string]any{"stream": map[string]any{}}, want: "global"},
		{name: "preference no longer user-facing", pref: "pref", global: "global", internal: "pref", want: "global"},
		{name: "preference no longer user-facing, explicit codec", pref: "pref", global: "global", internal: "pref", body: codec("h264"), want: "global"},
		{name: "global no longer user-facing", global: "global", internal: "global", want: recommended},
		{name: "admin, preference no longer user-facing", tok: adminTok, pref: "pref", global: "global", internal: "pref", want: "pref"},
		{name: "held on another device", tok: phoneTok, pref: "pref", global: "global", fails: held("pref"), want: "pref"},
		{
			name: "history read fails", pref: "pref", global: "global", fails: held("pref"), want: "pref",
			breakRead:  `ALTER TABLE user_device_profile_history RENAME TO user_device_profile_history_off`,
			repairRead: `ALTER TABLE user_device_profile_history_off RENAME TO user_device_profile_history`,
		},
		{
			name: "probe read fails", pref: "pref", global: "global", fails: held("pref"), want: "pref",
			breakRead:  `ALTER TABLE user_devices RENAME COLUMN capabilities TO capabilities_off`,
			repairRead: `ALTER TABLE user_devices RENAME COLUMN capabilities_off TO capabilities`,
		},
	}

	orNil := func(s string) *string {
		if s == "" {
			return nil
		}
		return &s
	}
	rows := func() (n int) {
		must(t, pool.QueryRow(ctx, `SELECT count(*) FROM sessions`).Scan(&n))
		return n
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			must(t, exec(t, pool, `UPDATE launch_profiles SET visibility = 'user'`))
			must(t, exec(t, pool, `DELETE FROM user_device_profile_history`))
			if _, err := store.UpdateProfilePolicy(ctx, orNil(tc.global), !tc.overridesOff, a.ID); err != nil {
				t.Fatalf("set policy: %v", err)
			}
			policy := tc.policy
			if policy == "" {
				policy = "inherit"
			}
			setAppProfilePolicy(t, pool, appID, policy, orNil(tc.pin))
			allowLaunchProfiles(t, pool, appID, tc.allow...)
			for _, uid := range []string{u.ID, a.ID} {
				if _, err := store.UpdateUserProfilePreferences(ctx, uid, orNil(tc.pref)); err != nil {
					t.Fatalf("save default: %v", err)
				}
				for _, dev := range []string{"tv", "phone"} {
					caps := goodLinkCaps()
					caps["codecs"] = map[string]bool{"h264": true, "hevc": false, "av1": true}
					if tc.staleProbe {
						caps["measured_at"] = time.Now().Add(-31 * 24 * time.Hour).UTC().Format(time.RFC3339)
					}
					seedDeviceCaps(t, pool, uid, dev, caps, time.Now())
				}
				for _, f := range tc.fails {
					if err := store.RecordProfileOutcome(ctx, uid, "tv", f.id, f.codec, outcomeFail, strptr("presentation_degrading")); err != nil {
						t.Fatalf("record fail %s: %v", f.id, err)
					}
				}
			}
			must(t, exec(t, pool, `UPDATE user_device_profile_history SET updated_at = now() - $1::interval`, tc.failAge.String()))
			must(t, exec(t, pool, `UPDATE launch_profiles SET visibility = 'internal' WHERE id = $1`, tc.internal))

			tok := tc.tok
			if tok == "" {
				tok = userTok
			}
			body := map[string]any{"app_id": appID}
			for k, v := range tc.body {
				body[k] = v
			}
			launch := func(want string) {
				t.Helper()
				before := rows()
				resp := doJSON(t, http.MethodPost, srv.URL+"/v1/sessions", tok, body)
				defer resp.Body.Close()
				var out struct {
					Session struct {
						ID        string `json:"id"`
						ProfileID string `json:"profile_id"`
					} `json:"session"`
					Error struct {
						Code string `json:"code"`
					} `json:"error"`
				}
				if err := json.NewDecoder(resp.Body).Decode(&out); err != nil {
					t.Fatalf("decode: %v", err)
				}
				if want == "" {
					if resp.StatusCode != http.StatusConflict || out.Error.Code != httpx.CodeProfileIneligible {
						t.Errorf("launch = %d %q on %q, want 409 %s", resp.StatusCode, out.Error.Code, out.Session.ProfileID, httpx.CodeProfileIneligible)
					}
					if n := rows(); n != before {
						t.Errorf("a refused launch left %d session row(s)", n-before)
					}
					return
				}
				if resp.StatusCode != http.StatusCreated {
					t.Fatalf("launch = %d %q, want 201 on %q", resp.StatusCode, out.Error.Code, want)
				}
				stopSessionRow(t, pool, out.Session.ID)
				if out.Session.ProfileID != want {
					t.Errorf("launched %q, want %q", out.Session.ProfileID, want)
				}
			}

			if tc.breakRead != "" {
				must(t, exec(t, pool, tc.breakRead))
				defer func() { must(t, exec(t, pool, tc.repairRead)) }()
			}
			launch(tc.want)
			// The skip writes nothing, so the default applies again by itself.
			if tc.whenCleared != "" {
				must(t, exec(t, pool, `DELETE FROM user_device_profile_history`))
				launch(tc.whenCleared)
			}
			prefs, err := store.GetUserProfilePreferences(ctx, u.ID)
			if err != nil || deref(prefs.DefaultProfileID) != tc.pref {
				t.Errorf("stored default = %q (%v), want %q unchanged", deref(prefs.DefaultProfileID), err, tc.pref)
			}
		})
	}
}
