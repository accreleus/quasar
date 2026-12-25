package library

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"os"
	"reflect"
	"strings"
	"testing"
	"time"
)

func insertPresetForTest(t *testing.T, f fixture, name string, mountsJSON string, managedHome bool, homePath string) string {
	t.Helper()
	ctx := context.Background()
	var id string
	must(t, f.pool.QueryRow(ctx, `
		INSERT INTO runtime_presets (name, image, mounts, managed_home, home_container_path)
		VALUES ($1, 'steam:test', $2::jsonb, $3, $4)
		RETURNING id::text
	`, name, mountsJSON, managedHome, homePath).Scan(&id))
	t.Cleanup(func() {
		_, _ = f.pool.Exec(context.Background(), `UPDATE apps SET runtime_preset_id = NULL WHERE runtime_preset_id = $1::uuid`, id)
		_, _ = f.pool.Exec(context.Background(), `DELETE FROM runtime_presets WHERE id = $1::uuid`, id)
	})
	return id
}

func enqueueScanForTest(t *testing.T, f fixture, userID string) string {
	t.Helper()
	var id string
	must(t, f.pool.QueryRow(context.Background(), `
		INSERT INTO library_scans (user_id, app_id, host_id, state)
		VALUES ($1::uuid, $2::uuid, $3::uuid, 'pending')
		RETURNING id::text
	`, userID, f.parent, f.host).Scan(&id))
	return id
}

// TestClaimPendingScanMountsPresetOrderCapMalformedAndNoDispatchMounts verifies
// amendment 115's ClaimPending mount assembly: preset mounts before app mounts,
// first 16 valid mounts kept, malformed/relative/>4096-byte entries skipped,
// and dispatch-injected mounts (home, compat tools) never included.
func TestClaimPendingScanMountsPresetOrderCapMalformedAndNoDispatchMounts(t *testing.T) {
	pool := testDB(t)
	f := newFixture(t, pool)
	ctx := context.Background()

	// Grant the user access to the provider app so scan_mounts is emitted.
	must(t, execT(ctx, pool, `INSERT INTO entitlements (subject_type, subject_id, app_id, granted_by)
		VALUES ('user', $1::uuid, $2::uuid, 'admin')`, f.user, f.parent))

	// Seed a real compat tool on this host to prove dispatch-injected compat mounts
	// never appear in scan_mounts (nor does the user_homes row ref).
	must(t, execT(ctx, pool, `
		INSERT INTO host_compat_tools (host_id, name, tag, sha512, bytes)
		VALUES ($1::uuid, 'GE-Proton9-20', 'GE-Proton9-20', $2, 1024)
	`, f.host, strings.Repeat("a", 128)))

	overUTF8 := "/" + strings.Repeat("é", scanMaxPathBytes/2) // 4097 bytes, 2049 runes
	overASCII := "/" + strings.Repeat("x", scanMaxPathBytes)
	presetMounts := []any{
		"no-colon",
		"relative/src:/games",
		"/mnt/bad:relative/dst",
		overUTF8 + ":/over-utf8",
		"/mnt/ok:" + overASCII,
		12345,
	}
	for i := 1; i <= 10; i++ {
		presetMounts = append(presetMounts, fmt.Sprintf("/mnt/preset-%02d:/preset-%02d:ro", i, i))
	}
	presetJSON, err := json.Marshal(presetMounts)
	must(t, err)
	presetID := insertPresetForTest(t, f, "steam-scan-mounts-test", string(presetJSON), true, "/home/preset-steam")

	appMounts := []any{
		":/empty-src",
		"/empty-dst:",
		"/mnt/colon:/dst:ro:bogus",
	}
	for i := 1; i <= 10; i++ {
		appMounts = append(appMounts, fmt.Sprintf("/mnt/app-%02d:/app-%02d:rw", i, i))
	}
	appSpec, err := json.Marshal(map[string]any{"mounts": appMounts})
	must(t, err)

	must(t, execT(ctx, pool, `
		UPDATE apps SET runtime_preset_id = $1::uuid, runtime_spec = $2::jsonb
		 WHERE id = $3::uuid
	`, presetID, string(appSpec), f.parent))

	enqueueScanForTest(t, f, f.user)
	claimed, err := f.store.ClaimPending(ctx, f.host)
	must(t, err)
	if len(claimed) != 1 {
		t.Fatalf("claimed %d scans, want 1", len(claimed))
	}
	got := claimed[0]

	// home_container_path took the preset's path because the app is at schema default.
	if got.HomeContainerPath != "/home/preset-steam" {
		t.Errorf("home_container_path = %q, want /home/preset-steam", got.HomeContainerPath)
	}
	// First 16 valid mounts: 10 from preset, then 6 from app; app-07..10 dropped.
	if len(got.ScanMounts) != scanMaxMounts {
		t.Fatalf("len(scan_mounts) = %d, want %d (%+v)", len(got.ScanMounts), scanMaxMounts, got.ScanMounts)
	}
	want := make([]ScanMount, 0, scanMaxMounts)
	for i := 1; i <= 10; i++ {
		want = append(want, ScanMount{
			Source:      fmt.Sprintf("/mnt/preset-%02d", i),
			Destination: fmt.Sprintf("/preset-%02d", i),
		})
	}
	for i := 1; i <= 6; i++ {
		want = append(want, ScanMount{
			Source:      fmt.Sprintf("/mnt/app-%02d", i),
			Destination: fmt.Sprintf("/app-%02d", i),
		})
	}
	if !reflect.DeepEqual(got.ScanMounts, want) {
		t.Errorf("scan_mounts =\n%+v\nwant:\n%+v", got.ScanMounts, want)
	}
	// Dispatch-injected mounts (managed home /homes/opaque-a, compat tools) must be absent.
	for _, m := range got.ScanMounts {
		if strings.Contains(m.Source, "opaque-a") || strings.Contains(m.Destination, "compatibilitytools") {
			t.Errorf("dispatch-injected mount leaked into scan_mounts: %+v", m)
		}
	}
}

// TestClaimPendingMatchesSharedV115Fixture asserts that marshaling ClaimPending's
// output for a realistic preset+app mount configuration matches
// testdata/library/scan-task-v115.json byte-for-byte.
func TestClaimPendingMatchesSharedV115Fixture(t *testing.T) {
	pool := testDB(t)
	f := newFixture(t, pool)
	ctx := context.Background()

	must(t, execT(ctx, pool, `UPDATE user_homes SET ref = '/var/lib/quasar/homes/opaque-user-home'
		WHERE user_id = $1::uuid AND app_id = $2::uuid AND host_id = $3::uuid`, f.user, f.parent, f.host))
	must(t, execT(ctx, pool, `INSERT INTO entitlements (subject_type, app_id, granted_by)
		VALUES ('all', $1::uuid, 'admin')`, f.parent))

	presetID := insertPresetForTest(t, f, "steam-v115-fixture", `["/mnt/games/steam-library:/games:ro"]`, true, "/home/quasar")
	must(t, execT(ctx, pool, `
		UPDATE apps SET runtime_preset_id = $1::uuid,
		       runtime_spec = '{"mounts":["/mnt/nvme/steamapps:/home/quasar/.local/share/Steam/steamapps:rw"]}'::jsonb
		 WHERE id = $2::uuid
	`, presetID, f.parent))

	const fixedScanID = "11111111-2222-4333-8444-555555555555"
	must(t, execT(ctx, pool, `
		INSERT INTO library_scans (id, user_id, app_id, host_id, state)
		VALUES ($1::uuid, $2::uuid, $3::uuid, $4::uuid, 'pending')
	`, fixedScanID, f.user, f.parent, f.host))

	claimed, err := f.store.ClaimPending(ctx, f.host)
	must(t, err)
	if len(claimed) != 1 {
		t.Fatalf("claimed %d scans, want 1", len(claimed))
	}
	got, err := json.MarshalIndent(claimed[0], "", "  ")
	must(t, err)
	got = append(got, '\n')

	want, err := os.ReadFile("../../../testdata/library/scan-task-v115.json")
	must(t, err)
	if !bytes.Equal(got, want) {
		t.Errorf("ClaimPending output differs from testdata/library/scan-task-v115.json:\ngot:\n%s\nwant:\n%s", got, want)
	}
}

// TestClaimPendingNoMountAppByteIdenticalExceptHomeContainerPath verifies that an
// app with no declared mounts emits the exact pre-amendment-115 JSON wire shape
// with only home_container_path added (and scan_mounts completely absent).
func TestClaimPendingNoMountAppByteIdenticalExceptHomeContainerPath(t *testing.T) {
	pool := testDB(t)
	f := newFixture(t, pool)
	ctx := context.Background()

	must(t, execT(ctx, pool, `INSERT INTO entitlements (subject_type, app_id, granted_by)
		VALUES ('all', $1::uuid, 'admin')`, f.parent))

	scanID := enqueueScanForTest(t, f, f.user)
	claimed, err := f.store.ClaimPending(ctx, f.host)
	must(t, err)
	if len(claimed) != 1 {
		t.Fatalf("claimed %d scans, want 1", len(claimed))
	}
	gotBytes, err := json.Marshal(claimed[0])
	must(t, err)

	// Pre-v115 wire shape plus only home_container_path.
	type legacyWithHome struct {
		ScanID            string   `json:"scan_id"`
		RootPath          string   `json:"root_path"`
		RelativeRoots     []string `json:"relative_roots"`
		MaxEntries        int      `json:"max_entries"`
		MaxManifestBytes  int64    `json:"max_manifest_bytes"`
		HomeContainerPath string   `json:"home_container_path"`
	}
	wantBytes, err := json.Marshal(legacyWithHome{
		ScanID:            scanID,
		RootPath:          "/homes/opaque-a",
		RelativeRoots:     steamRelativeRoots,
		MaxEntries:        scanMaxEntries,
		MaxManifestBytes:  scanMaxManifestBytes,
		HomeContainerPath: "/home/quasar",
	})
	must(t, err)
	if !bytes.Equal(gotBytes, wantBytes) {
		t.Errorf("no-mount PendingScan JSON =\n%s\nwant:\n%s", gotBytes, wantBytes)
	}
	if bytes.Contains(gotBytes, []byte("scan_mounts")) {
		t.Errorf("no-mount PendingScan must omit scan_mounts: %s", gotBytes)
	}
}

// TestClaimPendingScanMountsEntitlementGate verifies that scan_mounts is emitted
// only while the scanned user holds the provider app's entitlement — covering both
// a 'user' grant being revoked and 'all' mode being switched off.
func TestClaimPendingScanMountsEntitlementGate(t *testing.T) {
	pool := testDB(t)
	f := newFixture(t, pool)
	ctx := context.Background()

	must(t, execT(ctx, pool, `
		UPDATE apps SET runtime_spec = '{"mounts":["/mnt/games/lib2:/games:ro"]}'::jsonb
		 WHERE id = $1::uuid
	`, f.parent))

	claimOne := func() PendingScan {
		t.Helper()
		// Close any previous open scan so a fresh pending row can be queued.
		must(t, execT(ctx, pool, `UPDATE library_scans SET state = 'reported', reported_at = now()
			WHERE state IN ('pending', 'claimed')`))
		enqueueScanForTest(t, f, f.user)
		claimed, err := f.store.ClaimPending(ctx, f.host)
		must(t, err)
		if len(claimed) != 1 {
			t.Fatalf("claimed %d scans, want 1", len(claimed))
		}
		return claimed[0]
	}

	// 1. No grant at all: home_container_path present, scan_mounts omitted.
	got := claimOne()
	if got.HomeContainerPath != "/home/quasar" {
		t.Errorf("unentitled: home_container_path = %q, want /home/quasar", got.HomeContainerPath)
	}
	if len(got.ScanMounts) != 0 {
		t.Errorf("unentitled: scan_mounts = %+v, want omitted", got.ScanMounts)
	}

	// 2. User grant added: scan_mounts present.
	must(t, execT(ctx, pool, `INSERT INTO entitlements (subject_type, subject_id, app_id, granted_by)
		VALUES ('user', $1::uuid, $2::uuid, 'admin')`, f.user, f.parent))
	got = claimOne()
	if len(got.ScanMounts) != 1 || got.ScanMounts[0].Source != "/mnt/games/lib2" {
		t.Errorf("with user grant: scan_mounts = %+v, want [/mnt/games/lib2 -> /games]", got.ScanMounts)
	}

	// 3. User grant revoked: scan_mounts omitted again.
	must(t, execT(ctx, pool, `DELETE FROM entitlements WHERE app_id = $1::uuid AND subject_type = 'user' AND subject_id = $2::uuid`,
		f.parent, f.user))
	got = claimOne()
	if len(got.ScanMounts) != 0 {
		t.Errorf("after user grant revoked: scan_mounts = %+v, want omitted", got.ScanMounts)
	}

	// 4. 'all' mode enabled: scan_mounts present.
	must(t, execT(ctx, pool, `INSERT INTO entitlements (subject_type, app_id, granted_by)
		VALUES ('all', $1::uuid, 'admin')`, f.parent))
	got = claimOne()
	if len(got.ScanMounts) != 1 {
		t.Errorf("with 'all' mode: scan_mounts = %+v, want 1 mount", got.ScanMounts)
	}

	// 5. 'all' mode switched off: scan_mounts omitted again.
	must(t, execT(ctx, pool, `DELETE FROM entitlements WHERE app_id = $1::uuid AND subject_type = 'all'`, f.parent))
	got = claimOne()
	if len(got.ScanMounts) != 0 {
		t.Errorf("after 'all' mode switched off: scan_mounts = %+v, want omitted", got.ScanMounts)
	}

	// 6. Disabled provider app with an entitled user still emits scan_mounts:
	// amendment 115 gates scan_mounts on the §6.3 entitlement predicate alone,
	// and apps.enabled plays no part.
	must(t, execT(ctx, pool, `INSERT INTO entitlements (subject_type, subject_id, app_id, granted_by)
		VALUES ('user', $1::uuid, $2::uuid, 'admin')`, f.user, f.parent))
	must(t, execT(ctx, pool, `UPDATE apps SET enabled = false WHERE id = $1::uuid`, f.parent))
	got = claimOne()
	if len(got.ScanMounts) != 1 || got.ScanMounts[0].Source != "/mnt/games/lib2" {
		t.Errorf("disabled provider app with entitled user: scan_mounts = %+v, want [/mnt/games/lib2 -> /games]", got.ScanMounts)
	}
}

// TestIncompleteReportPrunesAndRevokesNothing mirrors TestCappedReportPrunesAndRevokesNothing:
// an incomplete report observes and grants what it lists (and clears a missing mark on a
// listed game), while marking, pruning, confirming, and revoking nothing it omits.
// A subsequent report without incomplete behaves exactly as today.
func TestIncompleteReportPrunesAndRevokesNothing(t *testing.T) {
	pool := testDB(t)
	f := newFixture(t, pool)
	ctx := context.Background()

	redout := ReportEntry{ExternalID: "517710", Name: "Redout: Enhanced Edition"}
	portal := ReportEntry{ExternalID: "620", Name: "Portal 2"}
	tiny := ReportEntry{ExternalID: "3179810", Name: "Tiny Dangerous Dungeons Remake"}
	added := ReportEntry{ExternalID: "400", Name: "Portal"}

	// Seed three observed games.
	_, err := f.store.Reconcile(ctx, f.claimedScan(t, f.user), f.host, []ReportEntry{redout, portal, tiny}, nil, testInterval)
	must(t, err)
	portalTile, _, _ := f.tile(t, "620")
	tinyTile, _, _ := f.tile(t, "3179810")

	// Mark tiny as missing on an earlier complete scan, and advance time past testInterval
	// so any complete scan omitting tiny would confirm-prune and revoke it.
	_, err = f.store.Reconcile(ctx, f.claimedScan(t, f.user), f.host, []ReportEntry{redout, portal}, nil, testInterval)
	must(t, err)
	f.timePasses(t, testInterval)
	var tinyMarkedAt *time.Time
	must(t, pool.QueryRow(ctx, `SELECT missing_since FROM library_observations
		WHERE user_id=$1::uuid AND external_id='3179810'`, f.user).Scan(&tinyMarkedAt))
	if tinyMarkedAt == nil {
		t.Fatal("tiny should have been marked missing before the incomplete report")
	}
	// Also mark redout as missing so we prove an incomplete report that LISTS redout clears its mark.
	must(t, execT(ctx, pool, `UPDATE library_observations SET missing_since = now() - interval '1 hour'
		WHERE user_id=$1::uuid AND external_id='517710'`, f.user))

	// Drive the incomplete report over the real HTTP handler to also verify JSON decoding and logging.
	var logs bytes.Buffer
	set := &fakeSettings{enabled: true}
	h := NewHandler(f.store, testStorageManager(f, set), set, NewAppDetails(false, quietLogger()),
		newTestResolver(set), slog.New(slog.NewJSONHandler(&logs, nil)))
	mux := http.NewServeMux()
	h.Register(mux, func(next http.Handler) http.Handler { return next })
	srv := httptest.NewServer(mux)
	t.Cleanup(srv.Close)

	// Incomplete report lists redout (previously marked) and added (brand new), omitting
	// portal (unmarked) and tiny (already marked past testInterval).
	resp := agentReq(t, "POST", srv.URL+"/v1/agent/library/scan-report", f.nodeName, f.secret,
		ScanReport{
			ScanID:     f.claimedScan(t, f.user),
			OK:         true,
			Incomplete: true,
			Entries:    []ReportEntry{redout, added},
		})
	resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("incomplete scan-report HTTP status = %d, want 200", resp.StatusCode)
	}

	// 1. Newly listed game was observed, published, and granted.
	addedTile, _, ok := f.tile(t, "400")
	if !ok {
		t.Fatal("incomplete report did not publish a newly listed game")
	}
	if _, has := f.entitlementGrantedBy(t, f.user, addedTile); !has {
		t.Error("incomplete report did not grant the newly listed game")
	}
	// 2. Previously-marked game that WAS listed cleared its missing mark.
	var redoutMark *time.Time
	must(t, pool.QueryRow(ctx, `SELECT missing_since FROM library_observations
		WHERE user_id=$1::uuid AND external_id='517710'`, f.user).Scan(&redoutMark))
	if redoutMark != nil {
		t.Errorf("listed game kept missing_since = %v, want NULL", redoutMark)
	}
	// 3. Unmarked omitted game (portal) was neither marked, pruned, nor revoked.
	var portalMark *time.Time
	must(t, pool.QueryRow(ctx, `SELECT missing_since FROM library_observations
		WHERE user_id=$1::uuid AND external_id='620'`, f.user).Scan(&portalMark))
	if portalMark != nil {
		t.Errorf("incomplete report marked omitted portal missing: %v", portalMark)
	}
	if _, has := f.entitlementGrantedBy(t, f.user, portalTile); !has {
		t.Error("incomplete report revoked portal entitlement")
	}
	// 4. Already-marked omitted game (tiny, past testInterval) kept its exact mark and entitlement.
	var tinyMarkAfter *time.Time
	must(t, pool.QueryRow(ctx, `SELECT missing_since FROM library_observations
		WHERE user_id=$1::uuid AND external_id='3179810'`, f.user).Scan(&tinyMarkAfter))
	if tinyMarkAfter == nil || !tinyMarkAfter.Equal(*tinyMarkedAt) {
		t.Errorf("already-marked omitted tiny: missing_since = %v, want preserved %v", tinyMarkAfter, tinyMarkedAt)
	}
	if _, has := f.entitlementGrantedBy(t, f.user, tinyTile); !has {
		t.Error("incomplete report revoked already-marked tiny entitlement")
	}
	// 5. Log line warned about incomplete without leaking any mount path.
	logText := logs.String()
	if !strings.Contains(logText, `"level":"WARN"`) || !strings.Contains(logText, "incomplete") {
		t.Errorf("expected WARN log for incomplete report, got: %s", logText)
	}
	if strings.Contains(logText, "/mnt/") || strings.Contains(logText, "/homes/") {
		t.Errorf("incomplete report log must not carry paths: %s", logText)
	}

	// 6. A subsequent old-shape report (no `incomplete` key in JSON) behaves exactly as today:
	// confirms tiny's prune/revoke immediately (already past interval) and marks portal;
	// a second complete report after testInterval prunes and revokes portal too.
	oldBody := fmt.Sprintf(`{"scan_id":%q,"ok":true,"entries":[{"external_id":"517710","name":"Redout: Enhanced Edition"},{"external_id":"400","name":"Portal"}]}`,
		f.claimedScan(t, f.user))
	req, err := http.NewRequest("POST", srv.URL+"/v1/agent/library/scan-report", strings.NewReader(oldBody))
	must(t, err)
	req.Header.Set("Authorization", "Bearer "+f.secret)
	req.Header.Set("X-Quasar-Node", f.nodeName)
	req.Header.Set("Content-Type", "application/json")
	resp2, err := http.DefaultClient.Do(req)
	must(t, err)
	resp2.Body.Close()
	if resp2.StatusCode != http.StatusOK {
		t.Fatalf("old-shape scan-report HTTP status = %d, want 200", resp2.StatusCode)
	}
	if _, has := f.entitlementGrantedBy(t, f.user, tinyTile); has {
		t.Error("complete old-shape report did not confirm-revoke already-marked tiny")
	}
	f.timePasses(t, testInterval)
	_, err = f.store.Reconcile(ctx, f.claimedScan(t, f.user), f.host, []ReportEntry{redout, added}, nil, testInterval)
	must(t, err)
	if _, has := f.entitlementGrantedBy(t, f.user, portalTile); has {
		t.Error("confirming complete report did not revoke omitted portal")
	}
}

// TestEmptyIncompleteReportOverKnownLibraryTakesEmptyReportRule verifies that an
// empty report with incomplete:true over existing observations still takes
// amendment 25's empty-report rule first: the scan is marked failed and the
// existing library observations and entitlements survive untouched.
func TestEmptyIncompleteReportOverKnownLibraryTakesEmptyReportRule(t *testing.T) {
	pool := testDB(t)
	f := newFixture(t, pool)
	ctx := context.Background()

	_, err := f.store.Reconcile(ctx, f.claimedScan(t, f.user), f.host, []ReportEntry{
		{ExternalID: "620", Name: "Portal 2"},
	}, nil, testInterval)
	must(t, err)
	portalTile, _, _ := f.tile(t, "620")

	scanID := f.claimedScan(t, f.user)
	res, err := f.store.ReconcileReport(ctx, f.host, ScanReport{
		ScanID:     scanID,
		OK:         true,
		Incomplete: true,
		Entries:    nil,
	}, nil, testInterval)
	must(t, err)
	if res.Revoked != 0 || res.Pruned != 0 || res.Missing != 0 {
		t.Errorf("empty incomplete report modified library: %+v", res)
	}
	if _, has := f.entitlementGrantedBy(t, f.user, portalTile); !has {
		t.Error("empty incomplete report revoked an entitlement")
	}
	if n := countT(t, pool, `SELECT count(*) FROM library_observations WHERE user_id=$1::uuid`, f.user); n != 1 {
		t.Errorf("observations after empty incomplete report = %d, want 1", n)
	}
	var state, errMsg string
	must(t, pool.QueryRow(ctx, `SELECT state, error FROM library_scans WHERE id=$1::uuid`, scanID).Scan(&state, &errMsg))
	if state != "failed" || errMsg == "" {
		t.Errorf("scan state=%q error=%q; want failed with empty-report reason (amendment 25 first)", state, errMsg)
	}
}
