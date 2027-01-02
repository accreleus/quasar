package session

import (
	"context"
	"encoding/json"
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/accreleus/quasar/control-plane/internal/auth"
	"github.com/accreleus/quasar/control-plane/internal/crud"
	"github.com/accreleus/quasar/control-plane/internal/library"
)

// TestClaimPendingHomeContainerPathMatchesLaunchMerge verifies that
// library.Store.ClaimPending computes the exact same home_container_path as
// session.Store.GetLaunchApp across preset and no-preset combinations.
func TestClaimPendingHomeContainerPathMatchesLaunchMerge(t *testing.T) {
	t.Parallel()
	pool := testDB(t)
	ctx := context.Background()
	sessStore := NewStore(pool)
	libStore := library.NewStore(pool)

	var userID, hostID string
	must(t, pool.QueryRow(ctx, `INSERT INTO users (email, username, password_hash, role)
		VALUES ('merge-u@t.local', 'merge-u', 'x', 'user') RETURNING id::text`).Scan(&userID))
	must(t, pool.QueryRow(ctx, `INSERT INTO hosts (node_name, status)
		VALUES ('host-merge', 'online') RETURNING id::text`).Scan(&hostID))

	cases := []struct {
		name       string
		appPath    string
		withPreset bool
		presetPath string
		want       string
	}{
		{"no preset, default path", "/home/quasar", false, "", "/home/quasar"},
		{"no preset, custom app path", "/home/custom-app", false, "", "/home/custom-app"},
		{"preset custom, app at default", "/home/quasar", true, "/home/from-preset", "/home/from-preset"},
		{"preset custom, app custom overrides", "/home/app-wins", true, "/home/from-preset", "/home/app-wins"},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			var presetID *string
			if tc.withPreset {
				var pid string
				must(t, pool.QueryRow(ctx, `INSERT INTO runtime_presets (name, image, managed_home, home_container_path)
					VALUES ($1, 'steam:test', true, $2) RETURNING id::text`,
					"preset-"+tc.name, tc.presetPath).Scan(&pid))
				presetID = &pid
				t.Cleanup(func() {
					_, _ = pool.Exec(context.Background(), `UPDATE apps SET runtime_preset_id = NULL WHERE runtime_preset_id = $1::uuid`, pid)
					_, _ = pool.Exec(context.Background(), `DELETE FROM runtime_presets WHERE id = $1::uuid`, pid)
				})
			}

			var appID string
			must(t, pool.QueryRow(ctx, `INSERT INTO apps
				(name, library_provider, managed_home, home_container_path, runtime_preset_id,
				 default_vram_mb, default_encode_slots, default_width, default_height, default_fps, default_bitrate_kbps)
				VALUES ($1, 'steam', true, $2, $3::uuid, 1024, 1, 1280, 720, 60, 6000)
				RETURNING id::text`, "Steam-"+tc.name, tc.appPath, presetID).Scan(&appID))
			must(t, execEnt(ctx, pool, `INSERT INTO user_homes (user_id, app_id, host_id, provider, ref)
				VALUES ($1::uuid, $2::uuid, $3::uuid, 'local', '/homes/' || $2)`, userID, appID, hostID))
			must(t, execEnt(ctx, pool, `INSERT INTO library_scans (user_id, app_id, host_id, state)
				VALUES ($1::uuid, $2::uuid, $3::uuid, 'pending')`, userID, appID, hostID))

			launchApp, err := sessStore.GetLaunchApp(ctx, appID)
			must(t, err)
			claimed, err := libStore.ClaimPending(ctx, hostID)
			must(t, err)
			if len(claimed) != 1 {
				t.Fatalf("claimed %d scans, want 1", len(claimed))
			}
			if claimed[0].HomeContainerPath != launchApp.HomeContainerPath {
				t.Errorf("ClaimPending home_container_path = %q, launch GetLaunchApp = %q",
					claimed[0].HomeContainerPath, launchApp.HomeContainerPath)
			}
			if claimed[0].HomeContainerPath != tc.want {
				t.Errorf("home_container_path = %q, want %q", claimed[0].HomeContainerPath, tc.want)
			}
		})
	}
}

// TestMountFoundTileEntitlementBoundaries checks amendment 115's end-to-end
// entitlement rules across library, crud, and session HTTP surfaces:
//   - scan_mounts is sent only to users entitled to the provider app;
//   - a mount-found tile is listed for U (observed), not V (entitled, unobserved), not W (unentitled);
//   - GET /v1/apps/{tile} returns 200 for U (with no host path) and 404 for V and W;
//   - POST /v1/sessions for the tile is refused (403) for V and W and not 403 for U;
//   - revoking the provider app from U hides the tile and refuses launch although
//     the tile's granted_by='provider' entitlement row remains.
func TestMountFoundTileEntitlementBoundaries(t *testing.T) {
	t.Parallel()
	pool := testDB(t)
	ctx := context.Background()

	authSvc, err := auth.NewService(pool, auth.DefaultParams(), time.Hour)
	must(t, err)
	sessStore := NewStore(pool)
	coord := newTestCoordinator(t, sessStore, newFakeDispatcher(true), testLogger())
	mux := http.NewServeMux()
	authH := auth.NewHandler(authSvc)
	authH.Register(mux)
	crud.NewHandler(pool).Register(mux, authH.RequireAuth, authH.RequireAdmin)
	NewHandler(coord, sessStore).Register(mux, authH.RequireAuth, authH.RequireAdmin)
	srv := httptest.NewServer(mux)
	t.Cleanup(srv.Close)

	mkUser := func(name string) (id, tok string) {
		t.Helper()
		email := name + "@t.local"
		const pw = "quasar-fixture-pw-08"
		if _, err := authSvc.Register(ctx, email, name, pw); err != nil {
			t.Fatalf("register %s: %v", name, err)
		}
		tok = loginTok(t, authSvc, email, pw)
		must(t, pool.QueryRow(ctx, `SELECT id::text FROM users WHERE email = $1`, email).Scan(&id))
		return id, tok
	}
	userU, tokU := mkUser("mount-u")
	userV, tokV := mkUser("mount-v")
	userW, tokW := mkUser("mount-w")

	var hostID string
	must(t, pool.QueryRow(ctx, `INSERT INTO hosts (node_name, status, capacity_detection)
		VALUES ('host-mount-ent', 'online', 'ok') RETURNING id::text`).Scan(&hostID))
	must(t, execEnt(ctx, pool, `INSERT INTO gpus (host_id, index, vram_mb_total, encode_slots_total)
		VALUES ($1::uuid, 0, 16384, 8)`, hostID))

	// Provider app A with a host mount. U and V hold user grants; W does not.
	var parentID string
	must(t, pool.QueryRow(ctx, `INSERT INTO apps
		(name, library_provider, managed_home, runtime_spec,
		 default_vram_mb, default_encode_slots, default_width, default_height, default_fps, default_bitrate_kbps)
		VALUES ('Steam', 'steam', true, '{"mounts":["/mnt/games/lib2:/games:ro"]}'::jsonb,
		        1024, 1, 1280, 720, 60, 6000)
		RETURNING id::text`).Scan(&parentID))
	for _, u := range []string{userU, userV} {
		must(t, execEnt(ctx, pool, `INSERT INTO entitlements (subject_type, subject_id, app_id, granted_by)
			VALUES ('user', $1::uuid, $2::uuid, 'admin')`, u, parentID))
	}
	for _, u := range []string{userU, userV, userW} {
		must(t, execEnt(ctx, pool, `INSERT INTO user_homes (user_id, app_id, host_id, provider, ref)
			VALUES ($1::uuid, $2::uuid, $3::uuid, 'local', '/homes/' || $1)`, u, parentID, hostID))
	}

	libStore := library.NewStore(pool)
	claimFor := func(userID string) library.PendingScan {
		t.Helper()
		must(t, execEnt(ctx, pool, `INSERT INTO library_scans (user_id, app_id, host_id, state)
			VALUES ($1::uuid, $2::uuid, $3::uuid, 'pending')`, userID, parentID, hostID))
		claimed, err := libStore.ClaimPending(ctx, hostID)
		must(t, err)
		if len(claimed) != 1 {
			t.Fatalf("claimed %d scans for %s, want 1", len(claimed), userID)
		}
		return claimed[0]
	}

	// U and V receive scan_mounts; W does not.
	scanU := claimFor(userU)
	if len(scanU.ScanMounts) != 1 || scanU.ScanMounts[0].Source != "/mnt/games/lib2" {
		t.Fatalf("U scan_mounts = %+v, want [/mnt/games/lib2 -> /games]", scanU.ScanMounts)
	}
	scanV := claimFor(userV)
	if len(scanV.ScanMounts) != 1 {
		t.Fatalf("V scan_mounts = %+v, want 1 mount", scanV.ScanMounts)
	}
	scanW := claimFor(userW)
	if len(scanW.ScanMounts) != 0 {
		t.Fatalf("W scan_mounts = %+v, want omitted (unentitled)", scanW.ScanMounts)
	}

	// U's scan finds a game on the mount; V and W report no games (never had observations).
	_, err = libStore.ReconcileReport(ctx, hostID, library.ScanReport{
		ScanID:  scanU.ScanID,
		OK:      true,
		Entries: []library.ReportEntry{{ExternalID: "517710", Name: "Redout: Enhanced Edition"}},
	}, nil, 6*time.Hour)
	must(t, err)
	_, err = libStore.ReconcileReport(ctx, hostID, library.ScanReport{ScanID: scanV.ScanID, OK: true}, nil, 6*time.Hour)
	must(t, err)
	_, err = libStore.ReconcileReport(ctx, hostID, library.ScanReport{ScanID: scanW.ScanID, OK: true}, nil, 6*time.Hour)
	must(t, err)

	var tileID string
	must(t, pool.QueryRow(ctx, `SELECT id::text FROM apps
		WHERE parent_app_id = $1::uuid AND external_id = '517710'`, parentID).Scan(&tileID))

	listHasTile := func(tok string) (bool, string) {
		t.Helper()
		resp := doJSON(t, "GET", srv.URL+"/v1/apps", tok, nil)
		defer resp.Body.Close()
		raw, err := io.ReadAll(resp.Body)
		must(t, err)
		if resp.StatusCode != http.StatusOK {
			t.Fatalf("GET /v1/apps = %d: %s", resp.StatusCode, raw)
		}
		var body struct {
			Items []struct {
				ID string `json:"id"`
			} `json:"items"`
		}
		must(t, json.Unmarshal(raw, &body))
		for _, a := range body.Items {
			if a.ID == tileID {
				return true, string(raw)
			}
		}
		return false, string(raw)
	}
	getTile := func(tok string) (int, string) {
		t.Helper()
		resp := doJSON(t, "GET", srv.URL+"/v1/apps/"+tileID, tok, nil)
		defer resp.Body.Close()
		raw, err := io.ReadAll(resp.Body)
		must(t, err)
		return resp.StatusCode, string(raw)
	}

	// List: visible for U only, and no host path appears in the response.
	hasU, rawListU := listHasTile(tokU)
	if !hasU {
		t.Fatal("mount-found tile missing from GET /v1/apps for observed user U")
	}
	if strings.Contains(rawListU, "/mnt/games") || strings.Contains(rawListU, "scan_mounts") {
		t.Errorf("GET /v1/apps leaked mount path to non-admin: %s", rawListU)
	}
	if hasV, _ := listHasTile(tokV); hasV {
		t.Error("mount-found tile listed for entitled-but-unobserved user V")
	}
	if hasW, _ := listHasTile(tokW); hasW {
		t.Error("mount-found tile listed for unentitled user W")
	}

	// Detail: 200 (no host path) for U; 404 for V and W.
	statusU, rawTileU := getTile(tokU)
	if statusU != http.StatusOK {
		t.Errorf("GET /v1/apps/{tile} for U = %d, want 200", statusU)
	}
	if strings.Contains(rawTileU, "/mnt/games") || strings.Contains(rawTileU, "scan_mounts") {
		t.Errorf("GET /v1/apps/{tile} leaked mount path to non-admin: %s", rawTileU)
	}
	if statusV, _ := getTile(tokV); statusV != http.StatusNotFound {
		t.Errorf("GET /v1/apps/{tile} for V = %d, want 404", statusV)
	}
	if statusW, _ := getTile(tokW); statusW != http.StatusNotFound {
		t.Errorf("GET /v1/apps/{tile} for W = %d, want 404", statusW)
	}

	// Launch: refused (403) for V and W; not 403 for U.
	if st, _ := launchStatus(t, srv.URL, tokV, tileID); st != http.StatusForbidden {
		t.Errorf("POST /v1/sessions for V = %d, want 403", st)
	}
	if st, _ := launchStatus(t, srv.URL, tokW, tileID); st != http.StatusForbidden {
		t.Errorf("POST /v1/sessions for W = %d, want 403", st)
	}
	if st, code := launchStatus(t, srv.URL, tokU, tileID); st == http.StatusForbidden {
		t.Errorf("POST /v1/sessions for U = 403 (%s), want permitted", code)
	}

	// Revoke provider app A from U: provider grant on tile T remains, yet tile T is
	// hidden from U everywhere and future scans omit scan_mounts.
	must(t, execEnt(ctx, pool, `DELETE FROM entitlements
		WHERE app_id = $1::uuid AND subject_type = 'user' AND subject_id = $2::uuid`, parentID, userU))
	var providerGrantCount int
	must(t, pool.QueryRow(ctx, `SELECT count(*) FROM entitlements
		WHERE app_id = $1::uuid AND subject_type = 'user' AND subject_id = $2::uuid AND granted_by = 'provider'`,
		tileID, userU).Scan(&providerGrantCount))
	if providerGrantCount != 1 {
		t.Fatalf("provider grant on tile after parent revoke = %d, want 1", providerGrantCount)
	}
	if hasU, _ := listHasTile(tokU); hasU {
		t.Error("tile still listed for U after provider app entitlement was revoked")
	}
	if st, _ := getTile(tokU); st != http.StatusNotFound {
		t.Errorf("GET /v1/apps/{tile} for U after parent revoke = %d, want 404", st)
	}
	if st, _ := launchStatus(t, srv.URL, tokU, tileID); st != http.StatusForbidden {
		t.Errorf("POST /v1/sessions for U after parent revoke = %d, want 403", st)
	}
	scanUAfter := claimFor(userU)
	if len(scanUAfter.ScanMounts) != 0 {
		t.Errorf("U scan_mounts after parent revoke = %+v, want omitted", scanUAfter.ScanMounts)
	}
}
