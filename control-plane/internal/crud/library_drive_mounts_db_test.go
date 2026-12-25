package crud

import (
	"context"
	"net/http"
	"strings"
	"testing"
	"time"
)

// An app delete never takes the host row of a drive it retires. Red when RetireForApp leaves
// app_id to the FK's SET NULL: that second update of the drive row checks host_id again, so
// the delete waits here on the held host row. Beside a host delete, which holds the host and
// wants an ended session of the app, that wait is a deadlock (lock order: deleteHost).
func TestAppDeleteWithADriveNeverTakesItsHostRow(t *testing.T) {
	pool := testPool(t)
	s := &store{pool: pool}
	ids := seedBasic(t, pool)
	ctx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
	defer cancel()
	// Another package's truncate deletes apps first, which a live drive's CHECK refuses.
	t.Cleanup(func() { _, _ = pool.Exec(context.Background(), `DELETE FROM library_drives`) })
	var driveID string
	mustExec(t, pool.QueryRow(ctx, `INSERT INTO library_drives (name, app_id, host_id, host_path, container_path)
		VALUES ('Games', $1::uuid, $2::uuid, '/mnt/user/games', '/games') RETURNING id::text`, ids.appID, ids.hostID).Scan(&driveID))
	held, err := pool.Begin(ctx)
	mustExec(t, err)
	defer held.Rollback(context.Background()) //nolint:errcheck
	_, err = held.Exec(ctx, `SELECT 1 FROM hosts WHERE id=$1::uuid FOR UPDATE`, ids.hostID)
	mustExec(t, err)

	if _, err := s.deleteApp(ctx, "", ids.appID, false); err != nil {
		t.Fatalf("app delete beside a held host row: %v; want the drive retired without a wait", err)
	}
	var audited bool
	mustExec(t, pool.QueryRow(ctx, `SELECT EXISTS (SELECT 1 FROM admin_activity WHERE action='app.delete' AND target_id=$1
		AND details->'retired_library_drives' ? $2)`, ids.appID, driveID).Scan(&audited))
	if !audited {
		t.Error("the app.delete audit row does not name the drive it retired")
	}
	var kept bool
	mustExec(t, pool.QueryRow(ctx, `SELECT retired_at IS NOT NULL AND app_id IS NULL FROM library_drives WHERE id=$1::uuid`, driveID).Scan(&kept))
	if !kept {
		t.Fatal("the drive of a deleted app is not a retired root")
	}
}

// A `mounts` write through the app and preset doors is refused over a reserved library-drive
// root, and deleting an app retires its drives (control-api.md §Library drives). Red when
// createApp, updateApp or writePreset loses its librarydrive guard, or deleteApp its
// RetireForApp: the root would then be mounted by, or forgotten for, another app.
func TestMountWritesRespectReservedLibraryDriveRoots(t *testing.T) {
	pool := testDB(t)
	srv, authSvc := newTestServer(t, pool)
	ctx := context.Background()
	bearer := adminBearer(t, ctx, pool, authSvc, "admin@drive.test", "driveadmin")
	const under = "/mnt/user/games/roms:/roms:ro"

	created := func(what, url string, body map[string]any, key string) string {
		t.Helper()
		resp, got := post(t, srv.URL+url, body, bearer)
		if resp.StatusCode != http.StatusCreated {
			t.Fatalf("%s: want 201, got %d (%v)", what, resp.StatusCode, got)
		}
		return got[key].(map[string]any)["id"].(string)
	}
	refused := func(what string, resp *http.Response, got map[string]any) {
		t.Helper()
		e, _ := got["error"].(map[string]any)
		if resp.StatusCode != http.StatusConflict || e["code"] != "conflict" || e["reason"] != nil {
			t.Errorf("%s: want 409 conflict with no reason, got %d (%v)", what, resp.StatusCode, got)
		}
	}

	// With no drive on the instance the same writes are accepted, as before.
	appID := created("app before any drive", "/v1/apps",
		map[string]any{"name": "Emu", "runtime_spec": map[string]any{"image": "emu:1", "mounts": []string{under}}}, "app")
	presetID := created("preset before any drive", "/v1/admin/runtime-presets",
		map[string]any{"name": "Emu preset", "mounts": []string{under}}, "runtime_preset")
	if _, err := pool.Exec(ctx, `UPDATE apps SET runtime_spec = '{"image":"emu:1"}' WHERE id::text = $1`, appID); err != nil {
		t.Fatalf("clear app mounts: %v", err)
	}
	if _, err := pool.Exec(ctx, `UPDATE runtime_presets SET mounts = '[]' WHERE id::text = $1`, presetID); err != nil {
		t.Fatalf("clear preset mounts: %v", err)
	}

	var hostID, driveID string
	if err := pool.QueryRow(ctx, `INSERT INTO hosts (node_name, status, capacity_detection)
		VALUES ('drive-host', 'online', 'ok') RETURNING id::text`).Scan(&hostID); err != nil {
		t.Fatalf("seed host: %v", err)
	}
	// Another package's truncate deletes apps first, which a live drive's CHECK refuses.
	t.Cleanup(func() { _, _ = pool.Exec(context.Background(), `DELETE FROM library_drives`) })
	if err := pool.QueryRow(ctx, `INSERT INTO library_drives (name, app_id, host_id, host_path, container_path)
		VALUES ('Games', $1::uuid, $2::uuid, '/mnt/user/games', '/games') RETURNING id::text`, appID, hostID).Scan(&driveID); err != nil {
		t.Fatalf("seed drive: %v", err)
	}

	resp, got := post(t, srv.URL+"/v1/apps", map[string]any{"name": "Emu 2",
		"runtime_spec": map[string]any{"image": "emu:1", "mounts": []string{under}}}, bearer)
	refused("app create under the root", resp, got)
	resp, got = patch(t, srv.URL+"/v1/apps/"+appID, map[string]any{
		"runtime_spec": map[string]any{"image": "emu:1", "mounts": []string{"/mnt/user:/all:ro"}}}, bearer)
	refused("app patch above the root", resp, got)
	resp, got = post(t, srv.URL+"/v1/admin/runtime-presets", map[string]any{"name": "Emu preset 2", "mounts": []string{under}}, bearer)
	refused("preset create under the root", resp, got)
	resp, got = patch(t, srv.URL+"/v1/admin/runtime-presets/"+presetID, map[string]any{"mounts": []string{"/mnt/user/games:/g"}}, bearer)
	refused("preset patch at the root", resp, got)

	// Writes that name no reserved path are unaffected.
	if resp, got := patch(t, srv.URL+"/v1/apps/"+appID, map[string]any{"name": "Emu renamed"}, bearer); resp.StatusCode != http.StatusOK {
		t.Errorf("app patch without mounts: want 200, got %d (%v)", resp.StatusCode, got)
	}
	if resp, got := patch(t, srv.URL+"/v1/admin/runtime-presets/"+presetID,
		map[string]any{"mounts": []string{"/mnt/user/other:/other"}}, bearer); resp.StatusCode != http.StatusOK {
		t.Errorf("preset patch beside the root: want 200, got %d (%v)", resp.StatusCode, got)
	}

	// Deleting the app retires its drive; the root stays reserved.
	if resp := deleteReq(t, srv.URL+"/v1/apps/"+appID, bearer); resp.StatusCode != http.StatusNoContent {
		t.Fatalf("delete app: want 204, got %d", resp.StatusCode)
	}
	var retired, orphan bool
	if err := pool.QueryRow(ctx, `SELECT retired_at IS NOT NULL, app_id IS NULL FROM library_drives
		WHERE id::text = $1`, driveID).Scan(&retired, &orphan); err != nil {
		t.Fatalf("the drive row is gone after its app was deleted: %v", err)
	}
	if !retired || !orphan {
		t.Errorf("drive retired=%v app cleared=%v after the app delete, want both", retired, orphan)
	}
	resp, got = post(t, srv.URL+"/v1/admin/runtime-presets", map[string]any{"name": "Emu preset 3", "mounts": []string{under}}, bearer)
	refused("preset create under a retired drive's root", resp, got)
}

// Both doors refuse the two rules between declared mounts with their reason, only while a host
// has a reserved name, and compare what the write leaves (control-api.md §Library drives, "Which
// names are compared"). Red when a door drops its Declarer's id or name, or its error mapping the
// reason.
func TestMountWritesRespectTheDeclaredMountRules(t *testing.T) {
	t.Setenv("QUASAR_HOME_ROOT", "/data/homes")
	pool := testDB(t)
	srv, authSvc := newTestServer(t, pool)
	ctx := context.Background()
	bearer := adminBearer(t, ctx, pool, authSvc, "admin@mounts.test", "mountsadmin")
	const apps, presets = "/v1/apps", "/v1/admin/runtime-presets"
	app := func(name string, mounts ...string) map[string]any {
		return map[string]any{"name": name, "runtime_spec": map[string]any{"image": "emu:1", "mounts": mounts}}
	}
	preset := func(name string, mounts ...string) map[string]any {
		return map[string]any{"name": name, "mounts": mounts}
	}
	created := func(url string, body map[string]any, key string) string {
		t.Helper()
		resp, got := post(t, srv.URL+url, body, bearer)
		if resp.StatusCode != http.StatusCreated {
			t.Fatalf("POST %s %v: want 201, got %d (%v)", url, body, resp.StatusCode, got)
		}
		return got[key].(map[string]any)["id"].(string)
	}
	// With no drive every one of these is accepted.
	shared := created(presets, preset("Shared", "/srv/shared:/s"), "runtime_preset")
	emu := created(apps, app("Emu", "/srv/emu:/e"), "app")
	created(apps, app("Nested before", "/srv/shared/x:/x"), "app")
	created(presets, preset("Homes before", "/data/homes/u:/h:ro"), "runtime_preset")
	if _, err := pool.Exec(ctx, `DELETE FROM apps WHERE name = 'Nested before'`); err != nil {
		t.Fatal(err)
	}
	if _, err := pool.Exec(ctx, `DELETE FROM runtime_presets WHERE name = 'Homes before'`); err != nil {
		t.Fatal(err)
	}

	t.Cleanup(func() { _, _ = pool.Exec(context.Background(), `DELETE FROM library_drives`) })
	if _, err := pool.Exec(ctx, `WITH h AS (INSERT INTO hosts (node_name, status, capacity_detection)
			VALUES ('mounts-host', 'online', 'ok') RETURNING id)
		INSERT INTO library_drives (name, host_id, host_path, container_path, enabled, retired_at)
		SELECT 'Old', id, '/mnt/user/games', '/games', false, now() FROM h`); err != nil {
		t.Fatalf("seed retired drive: %v", err)
	}
	refused := func(what string, resp *http.Response, got map[string]any, reason string, names ...string) {
		t.Helper()
		e, _ := got["error"].(map[string]any)
		if resp.StatusCode != http.StatusConflict || e["code"] != "conflict" || e["reason"] != reason {
			t.Errorf("%s: want 409 conflict %s, got %d (%v)", what, reason, resp.StatusCode, got)
		}
		msg, _ := e["message"].(string)
		for _, name := range names {
			if !strings.Contains(msg, name) {
				t.Errorf("%s: message %q does not hold %q", what, msg, name)
			}
		}
	}
	resp, got := post(t, srv.URL+apps, app("Emu 2", "/srv/shared/roms:/r:ro"), bearer)
	refused("app create", resp, got, "mount_under_mount", `the app "Emu 2"`, `the runtime preset "Shared"`, "/srv/shared/roms")
	resp, got = patch(t, srv.URL+apps+"/"+emu, map[string]any{"runtime_spec": map[string]any{"image": "emu:1", "mounts": []string{"/srv/shared/roms:/r"}}}, bearer)
	refused("app patch", resp, got, "mount_under_mount", `the app "Emu"`)
	resp, got = post(t, srv.URL+presets, preset("P2", "/srv:/all"), bearer)
	refused("preset create", resp, got, "mount_under_mount", `the runtime preset "P2"`)
	resp, got = patch(t, srv.URL+presets+"/"+shared, map[string]any{"mounts": []string{"/srv/emu/x:/x"}}, bearer)
	refused("preset patch", resp, got, "mount_under_mount", `the runtime preset "Shared"`, `the app "Emu"`)
	resp, got = post(t, srv.URL+apps, app("Emu 3", "/data/homes/u:/h:ro"), bearer)
	refused("app create under the homes root", resp, got, "mount_overlaps_homes", "/data/homes")
	resp, got = patch(t, srv.URL+presets+"/"+shared, map[string]any{"mounts": []string{"/data:/d"}}, bearer)
	refused("preset patch over the homes root", resp, got, "mount_overlaps_homes", "/data/homes")

	// The row's own old mounts are gone, so each may move under them.
	if resp, got := patch(t, srv.URL+apps+"/"+emu, map[string]any{"runtime_spec": map[string]any{"image": "emu:1", "mounts": []string{"/srv/emu/sub:/e"}}}, bearer); resp.StatusCode != http.StatusOK {
		t.Errorf("app patch under its own old source: want 200, got %d (%v)", resp.StatusCode, got)
	}
	if resp, got := patch(t, srv.URL+presets+"/"+shared, map[string]any{"mounts": []string{"/srv/shared/sub:/s"}}, bearer); resp.StatusCode != http.StatusOK {
		t.Errorf("preset patch under its own old source: want 200, got %d (%v)", resp.StatusCode, got)
	}
}
