package images

import (
	"context"
	"testing"
)

// The catalog door: a manifest mount over a reserved library-drive root fails the install,
// a retired drive's root included (control-api.md §Library drives). Red when
// materializePreset loses its librarydrive.GuardMounts call.
func TestInstallRejectsAMountOverAReservedLibraryDriveRoot(t *testing.T) {
	env, hosts := newActionsEnv(t, "drive-host")
	ctx := context.Background()
	// TestInstallAcceptsSafeMount mounts the same path on the shared database.
	t.Cleanup(func() { _, _ = env.pool.Exec(context.Background(), `DELETE FROM library_drives`) })
	if _, err := env.pool.Exec(ctx, `INSERT INTO library_drives
		(name, host_id, host_path, container_path, enabled, retired_at)
		VALUES ('Old games', $1::uuid, '/opt/games', '/games', false, now())`, hosts[0]); err != nil {
		t.Fatalf("seed retired drive: %v", err)
	}
	seedCatalogRuntime(t, env, imgVer, imgDigest, "steam",
		`{"preset_name":"Steam","mounts":["/opt/games/roms:/roms:ro"]}`)

	if _, err := env.store.Install(ctx, imgID, false); err == nil {
		t.Fatal("Install accepted a mount under a reserved root")
	}
	if isInstalled(t, env, imgID) {
		t.Error("the refused install was not rolled back")
	}
	if _, ok := readManagedPreset(t, env, imgID); ok {
		t.Error("a managed preset was materialized over a reserved root")
	}

	// The root is what refused it: released, the same install is accepted.
	if _, err := env.pool.Exec(ctx, `DELETE FROM library_drives`); err != nil {
		t.Fatalf("release drive: %v", err)
	}
	if _, err := env.store.Install(ctx, imgID, false); err != nil {
		t.Fatalf("install once the root is released: %v", err)
	}
}
