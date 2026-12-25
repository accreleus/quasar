package images

import (
	"context"
	"encoding/json"
	"net/http"
	"strings"
	"testing"
)

// The catalog door: a manifest mount over a reserved library-drive root fails the install,
// a retired drive's root included (control-api.md §Library drives). Red when
// materializePreset loses its guardManagedMounts call.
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

// Install and update answer the drive refusals as 409 with their reason, and a sync that would
// write such a preset fails as a whole (its answer stays 200 with sync_error). The managed preset's
// own old mounts do not count. Red when writeActionError loses its ConflictError case, or
// guardManagedMounts its Declarer's ImageID.
func TestImageDoorsRespectTheDeclaredMountRules(t *testing.T) {
	t.Setenv("QUASAR_HOME_ROOT", "/data/homes")
	env, hosts := newActionsEnv(t, "drive-host")
	ctx := context.Background()
	t.Cleanup(func() { _, _ = env.pool.Exec(context.Background(), `DELETE FROM library_drives`) })
	if _, err := env.pool.Exec(ctx, `INSERT INTO library_drives
		(name, host_id, host_path, aliases, container_path, enabled, retired_at)
		VALUES ('Old games', $1::uuid, '/mnt/games', '{/mnt/pool/games}', '/games', false, now())`, hosts[0]); err != nil {
		t.Fatalf("seed retired drive: %v", err)
	}
	if _, err := env.pool.Exec(ctx, `INSERT INTO runtime_presets (name, image, mounts)
		VALUES ('Shared', 'img:1', '["/opt/shared:/s"]')`); err != nil {
		t.Fatal(err)
	}
	runtime := func(mount string) string { return `{"preset_name":"Steam","mounts":["` + mount + `"]}` }
	refused := func(what, action, reason, names string) {
		t.Helper()
		code, body := env.do(t, http.MethodPost, "/v1/admin/images/"+imgID+"/"+action, "")
		var got struct {
			Error struct{ Code, Reason, Message string } `json:"error"`
		}
		if err := json.Unmarshal(body, &got); err != nil {
			t.Fatalf("%s: %s: %v", what, body, err)
		}
		if code != http.StatusConflict || got.Error.Code != "conflict" || got.Error.Reason != reason || !strings.Contains(got.Error.Message, names) {
			t.Errorf("%s: got %d %s, want 409 conflict reason %q naming %s", what, code, body, reason, names)
		}
	}
	mounts := func(want string) {
		t.Helper()
		if p, _ := readManagedPreset(t, env, imgID); p.Mounts != `["`+want+`"]` {
			t.Errorf("managed preset mounts = %s, want %s", p.Mounts, want)
		}
	}

	seedCatalogRuntime(t, env, imgVer, imgDigest, "", runtime("/mnt/pool/games/roms:/roms:ro"))
	refused("install under an alias", "install", "", "one of its aliases")
	seedCatalogRuntime(t, env, imgVer, imgDigest, "", runtime("/opt/shared/roms:/roms:ro"))
	refused("install under a preset's source", "install", "mount_under_mount", `the runtime preset "Shared"`)
	seedCatalogRuntime(t, env, imgVer, imgDigest, "", runtime("/opt/mine:/m"))
	if code, body := env.do(t, http.MethodPost, "/v1/admin/images/"+imgID+"/install", ""); code != http.StatusCreated {
		t.Fatalf("a clean install: %d %s", code, body)
	}

	seedCatalogRuntime(t, env, imgVer2, imgDigest2, "", runtime("/data/homes/u:/h:ro"))
	refused("update under the homes root", "update", "mount_overlaps_homes", "/data/homes")
	mounts("/opt/mine:/m")
	seedCatalogRuntime(t, env, imgVer2, imgDigest2, "", runtime("/opt/mine/sub:/m"))
	if code, body := env.do(t, http.MethodPost, "/v1/admin/images/"+imgID+"/update", ""); code != http.StatusOK {
		t.Fatalf("an update under the image's own old source: %d %s", code, body)
	}

	manifest := steamManifestAtVersion(imgVer2, runtime("/opt/shared/roms:/roms:ro"))
	syncStore := NewStoreWithFetcher(env.pool, fixtureFetcher{data: []byte(manifest)})
	syncStore.SetLogger(testLog())
	got, err := syncStore.Sync(ctx)
	if err != nil {
		t.Fatalf("sync: %v", err)
	}
	if got.SyncError == nil || !strings.Contains(*got.SyncError, "/opt/shared/roms") {
		t.Errorf("sync_error = %v, want the mount it refused", got.SyncError)
	}
	mounts("/opt/mine/sub:/m")
}

// A sync that rewrites two managed presets is judged once, on what it leaves, whichever the
// manifest lists first. Red when upsert judges each image as it is written (the reader-first order
// is then refused against the owner's old mounts), or not at all.
func TestSyncJudgesTheMountsItLeaves(t *testing.T) {
	t.Setenv("QUASAR_HOME_ROOT", "")
	const reader, owner = "reader", "owner"
	for _, order := range [][2]string{{reader, owner}, {owner, reader}} {
		t.Run(order[0]+" first", func(t *testing.T) {
			env, hosts := newActionsEnv(t, "drive-host")
			ctx := context.Background()
			t.Cleanup(func() { _, _ = env.pool.Exec(context.Background(), `DELETE FROM library_drives`) })
			if _, err := env.pool.Exec(ctx, `INSERT INTO library_drives (name, host_id, host_path, container_path, enabled, retired_at)
				VALUES ('Old games', $1::uuid, '/mnt/games', '/games', false, now())`, hosts[0]); err != nil {
				t.Fatalf("seed retired drive: %v", err)
			}
			sync := func(mount map[string]string) string {
				t.Helper()
				var images []string
				for _, id := range order {
					images = append(images, `{"id":"`+id+`","display_name":"`+id+`","kind":"prebuilt","version":"`+imgVer+`",
						"registry_ref":"`+imgRef+`","runtime":{"mounts":["`+mount[id]+`"]}}`)
				}
				s := NewStoreWithFetcher(env.pool, fixtureFetcher{data: []byte(`{"manifest_version":1,"images":[` + strings.Join(images, ",") + `]}`)})
				s.SetLogger(testLog())
				got, err := s.Sync(ctx)
				if err != nil {
					t.Fatalf("sync: %v", err)
				}
				if got.SyncError == nil {
					return ""
				}
				return *got.SyncError
			}
			stored := func(what string, mount map[string]string) {
				t.Helper()
				for _, id := range order {
					if p, _ := readManagedPreset(t, env, id); p.Mounts != `["`+mount[id]+`"]` {
						t.Errorf("%s: %s mounts = %s, want %s", what, id, p.Mounts, mount[id])
					}
				}
			}

			for _, id := range order {
				seedCatalogRuntimeID(t, env, id, imgVer, imgDigest, "", `{}`)
				if _, err := env.pool.Exec(ctx, `INSERT INTO installed_images (image_id, version, registry_ref, lazy)
					VALUES ($1, $2, $3, true)`, id, imgVer, imgRef); err != nil {
					t.Fatal(err)
				}
			}
			before := map[string]string{reader: "/opt/a:/m", owner: "/opt/shared:/s"}
			if msg := sync(before); msg != "" {
				t.Fatalf("first sync: %s", msg)
			}
			stored("first sync", before)

			// Legal only with the owner's new mount: its old one holds the reader's new one.
			after := map[string]string{reader: "/opt/shared/roms:/m", owner: "/opt/own:/s"}
			if msg := sync(after); msg != "" {
				t.Fatalf("a sync whose end state is legal: %s", msg)
			}
			stored("legal sync", after)

			if msg := sync(map[string]string{reader: "/opt/x/roms:/m", owner: "/opt/x:/s"}); !strings.Contains(msg, "/opt/x/roms") {
				t.Errorf("a sync whose end state is not: sync_error %q, want the mount it refused", msg)
			}
			stored("refused sync", after)
		})
	}
}
