package librarydrive

// store_db_test.go — library drives against a real database (make test-db).
// Semantics: control-api.md §Library drives. Each test names the reversion that makes it red.

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"slices"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/jackc/pgx/v5/pgxpool"

	"github.com/accreleus/quasar/control-plane/internal/agentws"
	"github.com/accreleus/quasar/control-plane/internal/audit/audittest"
	"github.com/accreleus/quasar/control-plane/internal/auth"
	"github.com/accreleus/quasar/control-plane/internal/migrate"
	"github.com/accreleus/quasar/control-plane/migrations"
)

const clearHolds = `UPDATE managed_home_claims SET pending_home_session_id = NULL,
	pending_home_token = NULL, pending_home_started_at = NULL`

func testDB(t *testing.T) *pgxpool.Pool {
	t.Helper()
	dbURL := os.Getenv("TEST_DATABASE_URL")
	if dbURL == "" {
		t.Skip("TEST_DATABASE_URL not set; skipping DB integration test")
	}
	if err := migrate.Run(migrations.FS, dbURL); err != nil {
		t.Fatalf("migrate: %v", err)
	}
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	pool, err := pgxpool.New(ctx, dbURL)
	if err != nil {
		t.Fatalf("connect: %v", err)
	}
	// Hosts take their drives, assignments and folders with them (cascade).
	if _, err := pool.Exec(ctx, clearHolds+`;
		DELETE FROM session_metrics; DELETE FROM user_homes; DELETE FROM sessions;
		DELETE FROM gpus; DELETE FROM hosts; DELETE FROM apps; DELETE FROM runtime_presets;
		DELETE FROM admin_activity; DELETE FROM auth_tokens; DELETE FROM users`); err != nil {
		pool.Close()
		t.Fatalf("reset: %v", err)
	}
	t.Cleanup(pool.Close)
	// The drives go too: another package's reset deletes apps before hosts, which a live
	// drive's CHECK (library_drives_retired_ck) refuses.
	t.Cleanup(func() { _, _ = pool.Exec(context.Background(), clearHolds+`; DELETE FROM library_drives`) })
	return pool
}

type harness struct {
	t      *testing.T
	pool   *pgxpool.Pool
	store  *Store
	srv    *httptest.Server
	admin  string // tokens
	user   string
	userID string
	steam  string // the root Steam provider app, managed home at /home/quasar, one mount
	plain  string // an app that is no provider
	host   string
	gpu    string

	mu        sync.Mutex
	supported map[string]bool
}

func (h *harness) SupportsLibraryDrives(hostID string) bool {
	h.mu.Lock()
	defer h.mu.Unlock()
	return h.supported[hostID]
}

func newHarness(t *testing.T) *harness {
	t.Helper()
	pool := testDB(t)
	ctx := context.Background()
	h := &harness{t: t, pool: pool, store: NewStore(pool), supported: map[string]bool{}}
	svc, err := auth.NewService(pool, auth.DefaultParams(), time.Hour)
	if err != nil {
		t.Fatal(err)
	}
	login := func(name, role string) (string, string) {
		u, err := svc.Register(ctx, name+"@t.local", name, "password12345")
		if err != nil {
			t.Fatal(err)
		}
		h.exec(`UPDATE users SET role = $2 WHERE id::text = $1`, u.ID, role)
		tok, err := svc.Login(ctx, name+"@t.local", "password12345", "test")
		if err != nil {
			t.Fatal(err)
		}
		return tok.Plaintext, u.ID
	}
	h.admin, _ = login("dadmin", "admin")
	h.user, h.userID = login("duser", "user")
	h.scan(&h.steam, `INSERT INTO apps (name, default_vram_mb, default_encode_slots, default_width, default_height,
			default_fps, default_bitrate_kbps, runtime_spec, managed_home, home_container_path, kind, library_provider)
		VALUES ('Steam', 4096, 2, 1920, 1080, 60, 12000, '{"image":"steam:1","mounts":["/srv/roms:/roms:ro"]}',
			true, '/home/quasar', 'launcher', 'steam') RETURNING id::text`)
	h.scan(&h.plain, `INSERT INTO apps (name, default_vram_mb, default_encode_slots, default_width, default_height,
			default_fps, default_bitrate_kbps) VALUES ('Plain', 1024, 1, 1280, 720, 60, 6000) RETURNING id::text`)
	h.host = h.addHost("drive-host-1")
	h.scan(&h.gpu, `INSERT INTO gpus (host_id, index, vram_mb_total, encode_slots_total)
		VALUES ($1::uuid, 0, 16384, 8) RETURNING id::text`, h.host)

	ah := auth.NewHandler(svc)
	mux := http.NewServeMux()
	NewHandler(h.store, h).Register(mux, func(next http.Handler) http.Handler {
		return ah.RequireAuth(ah.RequireAdmin(next))
	})
	h.srv = httptest.NewServer(mux)
	t.Cleanup(h.srv.Close)
	return h
}

func (h *harness) exec(sql string, args ...any) {
	h.t.Helper()
	if _, err := h.pool.Exec(context.Background(), sql, args...); err != nil {
		h.t.Fatalf("%s: %v", sql, err)
	}
}

func (h *harness) scan(dst any, sql string, args ...any) {
	h.t.Helper()
	if err := h.pool.QueryRow(context.Background(), sql, args...).Scan(dst); err != nil {
		h.t.Fatalf("%s: %v", sql, err)
	}
}

func (h *harness) addHost(name string) string {
	h.t.Helper()
	var id string
	h.scan(&id, `INSERT INTO hosts (node_name, status, capacity_detection) VALUES ($1, 'online', 'ok') RETURNING id::text`, name)
	return id
}

// do answers the status, the decoded JSON object (nil when the body is none) and the raw body.
func (h *harness) do(method, path, token, body string) (int, map[string]any, string) {
	h.t.Helper()
	req, _ := http.NewRequest(method, h.srv.URL+path, strings.NewReader(body))
	if token != "" {
		req.Header.Set("Authorization", "Bearer "+token)
	}
	resp, err := http.DefaultClient.Do(req)
	if err != nil {
		h.t.Fatal(err)
	}
	defer resp.Body.Close()
	raw, _ := io.ReadAll(resp.Body)
	var out map[string]any
	_ = json.Unmarshal(raw, &out)
	return resp.StatusCode, out, strings.TrimSpace(string(raw))
}

func driveBody(name, app, host, hostPath, containerPath string) string {
	b, _ := json.Marshal(map[string]any{"name": name, "app_id": app, "host_id": host,
		"host_path": hostPath, "container_path": containerPath})
	return string(b)
}

// declare POSTs a drive of the Steam app on the harness host and returns its id.
func (h *harness) declare(name, hostPath, containerPath string) string {
	h.t.Helper()
	status, out, raw := h.do("POST", "/v1/admin/library-drives", h.admin, driveBody(name, h.steam, h.host, hostPath, containerPath))
	if status != http.StatusCreated {
		h.t.Fatalf("declare %s: %d %s", name, status, raw)
	}
	return out["id"].(string)
}

// refused asserts a 409 conflict with the given reason word.
func (h *harness) refused(what string, status int, out map[string]any, reason string) {
	h.t.Helper()
	e, _ := out["error"].(map[string]any)
	if status != http.StatusConflict || e["code"] != "conflict" || e["reason"] != reason {
		h.t.Errorf("%s: got %d %v, want 409 conflict reason %q", what, status, out, reason)
	}
}

func (h *harness) auditRows() []string {
	h.t.Helper()
	rows, err := h.pool.Query(context.Background(),
		`SELECT action || ' ' || target_id || ' ' || details::text FROM admin_activity ORDER BY id`)
	if err != nil {
		h.t.Fatal(err)
	}
	defer rows.Close()
	var out []string
	for rows.Next() {
		var l string
		if err := rows.Scan(&l); err != nil {
			h.t.Fatal(err)
		}
		out = append(out, l)
	}
	if err := rows.Err(); err != nil {
		h.t.Fatal(err)
	}
	return out
}

// session inserts a session row on host with the given state, recorded mount sources (nil for
// NULL, a row from before the migration) and scheduled set (nil for none).
func (h *harness) session(host, state string, sources []string, drives ...string) string {
	h.t.Helper()
	var set any
	if len(drives) > 0 {
		binds := make([]agentws.LibraryDriveBind, len(drives))
		for i, d := range drives {
			binds[i] = agentws.LibraryDriveBind{ID: d, HostPath: "/x", Folder: "00000000-0000-4000-8000-000000000001", ContainerPath: "/c"}
		}
		raw, _ := json.Marshal(binds)
		set = string(raw)
	}
	gpu := h.gpu
	if host != h.host {
		h.scan(&gpu, `INSERT INTO gpus (host_id, index, vram_mb_total, encode_slots_total)
			VALUES ($1::uuid, 0, 16384, 8) RETURNING id::text`, host)
	}
	var id string
	h.scan(&id, `INSERT INTO sessions (user_id, app_id, host_id, gpu_id, state, width, height, fps, bitrate_kbps,
			mount_sources, library_drives)
		VALUES ($1::uuid, $2::uuid, $3::uuid, $4::uuid, $5, 1280, 720, 60, 6000, $6::text[], $7::jsonb)
		RETURNING id::text`, h.userID, h.steam, host, gpu, state, sources, set)
	return id
}

// hold makes sessionID the historical session of an unresolved cleanup hold on the harness host.
func (h *harness) hold(sessionID string) {
	h.t.Helper()
	h.exec(`INSERT INTO managed_home_claims (user_id, canonical_app_id, host_id, state,
			pending_home_session_id, pending_home_token, pending_home_started_at)
		VALUES ($1::uuid, $2::uuid, $3::uuid, 'reserved', $4::uuid, gen_random_uuid(), now())
		ON CONFLICT (user_id, canonical_app_id) DO UPDATE SET pending_home_session_id = EXCLUDED.pending_home_session_id,
			pending_home_token = EXCLUDED.pending_home_token, pending_home_started_at = EXCLUDED.pending_home_started_at`,
		h.userID, h.steam, h.host, sessionID)
}

// mark sets one of the durable columns that keep an ended session's runtime in question.
func (h *harness) mark(sessionID, column string) {
	h.t.Helper()
	h.exec(`UPDATE sessions SET `+column+` = true WHERE id = $1::uuid`, sessionID)
}

// reset drops every session, hold and drive, keeping the apps, the host and the users.
func (h *harness) reset() {
	h.t.Helper()
	h.exec(clearHolds)
	h.exec(`DELETE FROM managed_home_claims`)
	h.exec(`DELETE FROM sessions`)
	h.exec(`DELETE FROM library_drives`)
	h.exec(`DELETE FROM admin_activity`)
}

const missingSession = "11111111-1111-4111-8111-111111111111"

// Red when a route is registered without the admin middleware.
func TestRoutesAreAdminOnly(t *testing.T) {
	h := newHarness(t)
	id := h.declare("Games", "/mnt/games", "/mnt/library")
	for _, r := range [][2]string{
		{"GET", "/v1/admin/library-drives"},
		{"POST", "/v1/admin/library-drives"},
		{"PATCH", "/v1/admin/library-drives/" + id},
		{"DELETE", "/v1/admin/library-drives/" + id},
		{"POST", "/v1/admin/library-drives/" + id + "/release"},
		{"PUT", "/v1/admin/library-drives/" + id + "/assignments"},
		{"GET", "/v1/admin/library-drives/" + id + "/folders"},
	} {
		if status, _, _ := h.do(r[0], r[1], "", `{}`); status != http.StatusUnauthorized {
			t.Errorf("%s %s without a token: %d, want 401", r[0], r[1], status)
		}
		if status, _, _ := h.do(r[0], r[1], h.user, `{}`); status != http.StatusForbidden {
			t.Errorf("%s %s as a non-admin: %d, want 403", r[0], r[1], status)
		}
	}
	var live int
	h.scan(&live, `SELECT count(*) FROM library_drives WHERE retired_at IS NULL`)
	if live != 1 {
		t.Errorf("a refused request changed the drive: %d live drives", live)
	}
}

// Red when either list serializes as null.
func TestListOnAnInstanceWithNoDrive(t *testing.T) {
	h := newHarness(t)
	status, _, raw := h.do("GET", "/v1/admin/library-drives", h.admin, "")
	if status != http.StatusOK || raw != `{"items":[],"retired":[]}` {
		t.Errorf("got %d %s", status, raw)
	}
}

// Every 400 and 404 of the POST. Red when a rule is dropped from handleCreate or Create.
func TestCreateValidation(t *testing.T) {
	h := newHarness(t)
	ok := map[string]any{"name": "Games", "app_id": h.steam, "host_id": h.host, "host_path": "/mnt/games", "container_path": "/mnt/library"}
	with := func(k string, v any) string {
		m := map[string]any{}
		for key, val := range ok {
			m[key] = val
		}
		if v == nil {
			delete(m, k)
		} else {
			m[k] = v
		}
		b, _ := json.Marshal(m)
		return string(b)
	}
	const gone = "22222222-2222-4222-8222-222222222222"
	for _, tc := range []struct {
		what, body string
		status     int
		code       string
	}{
		{"malformed", `{`, 400, "validation_failed"},
		{"unknown key", with("subjects", []string{}), 400, "validation_failed"},
		{"a key in another case", strings.Replace(with("enabled", false), `"enabled"`, `"Enabled"`, 1), 400, "validation_failed"},
		{"trailing data", with("name", "Games") + `{}`, 400, "validation_failed"},
		{"wrong type", with("enabled", "yes"), 400, "validation_failed"},
		{"missing name", with("name", nil), 400, "validation_failed"},
		{"missing host_path", with("host_path", nil), 400, "validation_failed"},
		{"name with a trailing space", with("name", "Games "), 400, "validation_failed"},
		{"host_path with ..", with("host_path", "/mnt/../games"), 400, "validation_failed"},
		{"host_path under a denied root", with("host_path", "/etc/games"), 400, "validation_failed"},
		{"host_path with a colon", with("host_path", "/mnt/a:b"), 400, "validation_failed"},
		{"container_path outside the grammar", with("container_path", "/mnt/my library"), 400, "validation_failed"},
		{"container_path in a reserved tree", with("container_path", "/usr/games"), 400, "validation_failed"},
		{"an uppercase app id", with("app_id", strings.ToUpper(h.steam)), 400, "validation_failed"},
		{"an app that is no provider", with("app_id", h.plain), 400, "validation_failed"},
		{"no such app", with("app_id", gone), 404, "not_found"},
		{"no such host", with("host_id", gone), 404, "not_found"},
	} {
		status, out, raw := h.do("POST", "/v1/admin/library-drives", h.admin, tc.body)
		e, _ := out["error"].(map[string]any)
		if status != tc.status || e["code"] != tc.code {
			t.Errorf("%s: got %d %s, want %d %s", tc.what, status, raw, tc.status, tc.code)
		}
	}
	var n int
	h.scan(&n, `SELECT count(*) FROM library_drives`)
	if n != 0 {
		t.Errorf("a refused POST wrote %d drives", n)
	}
}

// The 201 is the bare LibraryDrive. Red when the body is wrapped in a key, when supported is
// not read from the connection, or when the create is not audited.
func TestCreateAnswersTheBareDriveAndAudits(t *testing.T) {
	h := newHarness(t)
	status, out, raw := h.do("POST", "/v1/admin/library-drives", h.admin, driveBody("Games", h.steam, h.host, "/mnt/games", "/mnt/library"))
	if status != http.StatusCreated {
		t.Fatalf("got %d %s", status, raw)
	}
	want := map[string]any{"name": "Games", "app_id": h.steam, "app_name": "Steam", "host_id": h.host,
		"host_node_name": "drive-host-1", "host_path": "/mnt/games", "container_path": "/mnt/library",
		"enabled": true, "supported": false}
	for k, v := range want {
		if out[k] != v {
			t.Errorf("%s = %v, want %v", k, out[k], v)
		}
	}
	if subjects, ok := out["subjects"].([]any); !ok || len(subjects) != 0 {
		t.Errorf("subjects = %v, want []", out["subjects"])
	}
	id, _ := out["id"].(string)
	rows := h.auditRows()
	if len(rows) != 1 || !strings.HasPrefix(rows[0], "library_drive.create "+id+" ") ||
		!strings.Contains(rows[0], `"host_path": "/mnt/games"`) || !strings.Contains(rows[0], `"container_path": "/mnt/library"`) {
		t.Errorf("audit = %v", rows)
	}
	h.mu.Lock()
	h.supported[h.host] = true
	h.mu.Unlock()
	_, list, _ := h.do("GET", "/v1/admin/library-drives", h.admin, "")
	if items, _ := list["items"].([]any); len(items) != 1 || items[0].(map[string]any)["supported"] != true {
		t.Errorf("supported is not the connection's: %v", list)
	}
}

// Each 409 of the POST with its reason word, and the order between two that both apply.
// Red when a check is dropped from Create or checkNames, or when their order changes.
func TestCreateRefusalsCarryTheirReason(t *testing.T) {
	h := newHarness(t)
	post := func(name, hostPath, containerPath string) (int, map[string]any) {
		status, out, _ := h.do("POST", "/v1/admin/library-drives", h.admin, driveBody(name, h.steam, h.host, hostPath, containerPath))
		return status, out
	}
	h.declare("Games", "/mnt/games", "/mnt/library")
	retired := h.declare("Old", "/mnt/old", "/mnt/old")
	if status, _, _ := h.do("DELETE", "/v1/admin/library-drives/"+retired, h.admin, ""); status != http.StatusNoContent {
		t.Fatalf("retire: %d", status)
	}
	h.exec(`INSERT INTO runtime_presets (name, image, mounts) VALUES ('p', 'img:1', '["/srv/shared/data:/data"]')`)
	// Go's decoder reads this key as mounts; red when readDeclared reads runtime_spec->'mounts' only.
	h.exec(`INSERT INTO apps (name, runtime_spec) VALUES ('caps', '{"image":"img:1","Mounts":["/srv/caps:/caps"]}')`)
	h.exec(`INSERT INTO user_homes (user_id, app_id, host_id, provider, ref) VALUES ($1::uuid, $2::uuid, $3::uuid, 'local', '/srv/homes/u1/steam')`,
		h.userID, h.steam, h.host)

	for _, tc := range []struct{ what, name, hostPath, containerPath, reason string }{
		{"the name", "Games", "/mnt/b", "/mnt/b", "name_taken"},
		{"C equal to a sibling's", "B", "/mnt/b", "/mnt/library", "container_path_taken"},
		{"C under a sibling's", "B", "/mnt/b", "/mnt/library/sub", "container_path_taken"},
		{"C containing a sibling's", "B", "/mnt/b", "/mnt", "container_path_taken"},
		{"C under the home", "B", "/mnt/b", "/home/quasar/library", "container_path_collides"},
		{"C containing the home", "B", "/mnt/b", "/home", "container_path_collides"},
		{"C at a declared destination", "B", "/mnt/b", "/roms", "container_path_collides"},
		{"H under a root", "B", "/mnt/games/sub", "/mnt/b", "overlaps_root"},
		{"H containing a root", "B", "/mnt", "/mnt/b", "overlaps_root"},
		{"H at a retired root", "B", "/mnt/old", "/mnt/b", "overlaps_root"},
		{"H under an app's mount source", "B", "/srv/roms/sub", "/mnt/b", "overlaps_mount"},
		{"H containing a preset's mount source", "B", "/srv/shared", "/mnt/b", "overlaps_mount"},
		{"H under a source under a Mounts key", "B", "/srv/caps/sub", "/mnt/b", "overlaps_mount"},
		{"H containing a managed home", "B", "/srv/homes", "/mnt/b", "overlaps_home"},
		// The order: the first that applies is the one reported.
		{"name before root", "Games", "/mnt/games", "/mnt/b", "name_taken"},
		{"container_path before root", "B", "/mnt/games", "/home/quasar/x", "container_path_collides"},
		{"mount before home", "B", "/srv", "/mnt/b", "overlaps_mount"},
	} {
		status, out := post(tc.name, tc.hostPath, tc.containerPath)
		h.refused(tc.what, status, out, tc.reason)
	}

	// A sibling name and a component-wise neighbour are not refused.
	if status, out := post("Games 2", "/mnt/games2", "/mnt/library2"); status != http.StatusCreated {
		t.Errorf("a neighbouring root and container path: %d %v", status, out)
	}

	// The fifth enabled drive of the pair, and the 65th root of the host.
	h.reset()
	for i := range 4 {
		h.declare(fmt.Sprintf("D%d", i), fmt.Sprintf("/mnt/d%d", i), fmt.Sprintf("/mnt/c%d", i))
	}
	status, out := post("D4", "/mnt/d4", "/mnt/c4")
	h.refused("a fifth enabled drive", status, out, "too_many_enabled")
	body, _ := json.Marshal(map[string]any{"name": "D4", "app_id": h.steam, "host_id": h.host,
		"host_path": "/mnt/d4", "container_path": "/mnt/c4", "enabled": false})
	if status, _, raw := h.do("POST", "/v1/admin/library-drives", h.admin, string(body)); status != http.StatusCreated {
		t.Errorf("a fifth drive declared disabled: %d %s", status, raw)
	}
	h.exec(`INSERT INTO library_drives (name, host_id, host_path, container_path, enabled, retired_at)
		SELECT 'r' || n, $1::uuid, '/retired/r' || n, '/mnt/r' || n, false, now() FROM generate_series(1, 59) n`, h.host)
	body, _ = json.Marshal(map[string]any{"name": "D65", "app_id": h.steam, "host_id": h.host,
		"host_path": "/mnt/d65", "container_path": "/mnt/c65", "enabled": false})
	status, out, _ = h.do("POST", "/v1/admin/library-drives", h.admin, string(body))
	h.refused("a 65th root", status, out, "too_many_roots")
}

// Reserved roots, rule 2: every case in which a runtime on the host may still be bound to a
// source that overlaps H, and its neighbours that are not one.
// Red when boundSQL loses its NULL arm or its host, mayRunSQL its hold arm, or checkNotInUse
// orphanHoldSQL.
func TestDeclareRefusedWhileARuntimeMayStillBeBound(t *testing.T) {
	h := newHarness(t)
	other := h.addHost("drive-host-2")
	for _, tc := range []struct {
		what    string
		setup   func()
		refused bool
	}{
		{"a live session whose source is under H", func() { h.session(h.host, "running", []string{"/mnt/games/sub"}) }, true},
		{"a live session whose source contains H", func() { h.session(h.host, "assigned", []string{"/mnt"}) }, true},
		{"a stopping session at H", func() { h.session(h.host, "stopping", []string{"/mnt/games"}) }, true},
		{"a live session with no record", func() { h.session(h.host, "running", nil) }, true},
		{"an ended session held for cleanup", func() { h.hold(h.session(h.host, "stopped", []string{"/mnt/games"})) }, true},
		{"an ended held session with no record", func() { h.hold(h.session(h.host, "failed", nil)) }, true},
		{"a hold whose session row is missing", func() { h.hold(missingSession) }, true},
		// Red when mayRunSQL loses teardown_held or adopter_stop_pending.
		{"an ended session its host still lists", func() { h.mark(h.session(h.host, "stopped", []string{"/mnt/games"}), "teardown_held") }, true},
		{"a failed adopter that owes its proof", func() { h.mark(h.session(h.host, "failed", []string{"/mnt/games"}), "adopter_stop_pending") }, true},
		{"a failed adopter that owes its proof, with another source", func() { h.mark(h.session(h.host, "failed", []string{"/srv/other"}), "adopter_stop_pending") }, false},
		{"an ended session that holds nothing", func() { h.session(h.host, "stopped", []string{"/mnt/games"}) }, false},
		{"an ended session with no record that holds nothing", func() { h.session(h.host, "failed", nil) }, false},
		{"a live session on another host", func() { h.session(other, "running", []string{"/mnt/games"}) }, false},
		{"a live session with another source", func() { h.session(h.host, "running", []string{"/mnt/gamesx", "/srv/other"}) }, false},
		{"a live session that mounts nothing", func() { h.session(h.host, "running", []string{}) }, false},
		{"an ended held session with another source", func() { h.hold(h.session(h.host, "stopped", []string{"/srv/other"})) }, false},
	} {
		h.reset()
		tc.setup()
		status, out, raw := h.do("POST", "/v1/admin/library-drives", h.admin, driveBody("Games", h.steam, h.host, "/mnt/games", "/mnt/library"))
		if tc.refused {
			h.refused(tc.what, status, out, "in_use")
		} else if status != http.StatusCreated {
			t.Errorf("%s: got %d %s, want 201", tc.what, status, raw)
		}
	}
}

// Nothing on another host, and no claim without a host, refuses a declaration or a release.
// Red when orphanHoldSQL takes back `OR c.host_id IS NULL`.
func TestARefusalIsAboutOneHost(t *testing.T) {
	h := newHarness(t)
	other := h.addHost("drive-host-2")
	id := h.declare("Games", "/mnt/games", "/mnt/library")
	if status, _, raw := h.do("DELETE", "/v1/admin/library-drives/"+id, h.admin, ""); status != http.StatusNoContent {
		t.Fatalf("retire: %d %s", status, raw)
	}
	// What a host delete leaves: the claim keeps its hold and loses its host, the session row is gone.
	h.hold(missingSession)
	h.exec(`UPDATE managed_home_claims SET host_id = NULL, state = 'conflict', conflict_reason = 'claim_owner_missing'`)
	// A second user's hold on the other host, its session row missing too.
	h.exec(`INSERT INTO managed_home_claims (user_id, canonical_app_id, host_id, state,
			pending_home_session_id, pending_home_token, pending_home_started_at)
		SELECT u.id, $1::uuid, $2::uuid, 'reserved', gen_random_uuid(), gen_random_uuid(), now()
		FROM users u WHERE u.username = 'dadmin'`, h.steam, other)
	h.session(other, "running", nil)

	if status, _, raw := h.do("POST", "/v1/admin/library-drives", h.admin, driveBody("More", h.steam, h.host, "/mnt/more", "/mnt/more")); status != http.StatusCreated {
		t.Errorf("a declaration on a host nothing is bound on: got %d %s, want 201", status, raw)
	}
	if status, _, raw := h.do("POST", "/v1/admin/library-drives/"+id+"/release", h.admin, ""); status != http.StatusNoContent {
		t.Errorf("a release on a host nothing is bound on: got %d %s, want 204", status, raw)
	}
	status, out, _ := h.do("POST", "/v1/admin/library-drives", h.admin, driveBody("Far", h.steam, other, "/mnt/far", "/mnt/far"))
	h.refused("the other host, where the hold and the unrecorded session are", status, out, "in_use")
}

// Red when Patch stops reporting a no-op, audits one, or drops an enable check.
func TestPatchRenamesEnablesAndRefuses(t *testing.T) {
	h := newHarness(t)
	id := h.declare("Games", "/mnt/games", "/mnt/library")
	h.declare("Other", "/mnt/other", "/mnt/other")
	patch := func(drive, body string) (int, map[string]any) {
		status, out, _ := h.do("PATCH", "/v1/admin/library-drives/"+drive, h.admin, body)
		return status, out
	}
	h.exec(`DELETE FROM admin_activity`)

	if status, out := patch(id, `{"name":"Fast disk","enabled":false}`); status != 200 || out["name"] != "Fast disk" || out["enabled"] != false {
		t.Fatalf("rename and disable: %d %v", status, out)
	}
	if status, out := patch(id, `{"name":"Fast disk","enabled":false}`); status != 200 || out["id"] != id {
		t.Errorf("a repeat: %d %v", status, out)
	}
	rows := h.auditRows()
	if len(rows) != 1 || !strings.HasPrefix(rows[0], "library_drive.update "+id) ||
		!strings.Contains(rows[0], `"previous_name": "Games"`) || !strings.Contains(rows[0], `"previous_enabled": true`) {
		t.Errorf("audit = %v, want one update row with the previous values", rows)
	}

	status, out := patch(id, `{"name":"Other"}`)
	h.refused("a taken name", status, out, "name_taken")
	// Red on the two null bodies when decodeBody stops refusing a null (Go reads it as absent).
	for _, body := range []string{`{}`, `{"host_path":"/mnt/x"}`, `{"name":" x"}`, `{"enabled":"no"}`,
		`{"name":null,"enabled":true}`, `{"enabled":null}`,
		// Red when clean stops comparing keys: Go matches them without case.
		`{"ENABLED":false}`, `{"name":"Fast disk","Enabled":false}`} {
		if status, _ := patch(id, body); status != http.StatusBadRequest {
			t.Errorf("PATCH %s: %d, want 400", body, status)
		}
	}
	// Red when Patch stamps name only on a rename: an enable-only row then names no drive.
	h.exec(`DELETE FROM admin_activity`)
	if status, _ := patch(id, `{"enabled":true}`); status != 200 {
		t.Fatalf("an enable: %d, want 200", status)
	}
	if rows := h.auditRows(); len(rows) != 1 || !strings.Contains(rows[0], `"name": "Fast disk"`) || strings.Contains(rows[0], "previous_name") {
		t.Errorf("audit of an enable = %v, want one row with the name and no previous_name", rows)
	}
	if status, _ := patch(id, `{"enabled":false}`); status != 200 {
		t.Fatalf("a disable: %d, want 200", status)
	}

	// An enable re-runs both checks; a disable never does.
	h.exec(`UPDATE apps SET runtime_spec = '{"image":"steam:1","mounts":["/srv/roms:/mnt/library/roms"]}' WHERE id = $1::uuid`, h.steam)
	status, out = patch(id, `{"enabled":true}`)
	h.refused("an enable onto a declared destination", status, out, "container_path_collides")
	h.exec(`UPDATE apps SET runtime_spec = '{"image":"steam:1"}' WHERE id = $1::uuid`, h.steam)
	for i := range 3 {
		h.declare(fmt.Sprintf("D%d", i), fmt.Sprintf("/mnt/d%d", i), fmt.Sprintf("/mnt/c%d", i))
	}
	status, out = patch(id, `{"enabled":true}`)
	h.refused("a fifth enabled drive", status, out, "too_many_enabled")
	var other string
	h.scan(&other, `SELECT id::text FROM library_drives WHERE name = 'Other'`)
	if status, _ := patch(other, `{"enabled":false}`); status != 200 {
		t.Errorf("a disable: %d, want 200", status)
	}
	if status, _ := patch(id, `{"enabled":true}`); status != 200 {
		t.Errorf("an enable once there is room: %d, want 200", status)
	}

	h.do("DELETE", "/v1/admin/library-drives/"+id, h.admin, "")
	if status, _ := patch(id, `{"enabled":false}`); status != http.StatusNotFound {
		t.Errorf("PATCH of a retired drive: %d, want 404", status)
	}
	if status, _ := patch("not-a-uuid", `{"enabled":false}`); status != http.StatusNotFound {
		t.Errorf("PATCH of a malformed id: %d, want 404", status)
	}
}

// Red when Assign audits a repeat, accepts an unknown user, or handleAssign loosens a shape.
func TestAssignReplacesTheSubjects(t *testing.T) {
	h := newHarness(t)
	id := h.declare("Games", "/mnt/games", "/mnt/library")
	h.exec(`DELETE FROM admin_activity`)
	put := func(body string) (int, map[string]any) {
		status, out, _ := h.do("PUT", "/v1/admin/library-drives/"+id+"/assignments", h.admin, body)
		return status, out
	}
	both := `{"subjects":[{"subject_type":"user","subject_id":"` + h.userID + `"},{"subject_type":"all"}]}`
	status, out := put(both)
	subjects, _ := out["subjects"].([]any)
	if status != 200 || len(subjects) != 2 || subjects[0].(map[string]any)["subject_type"] != "all" ||
		subjects[1].(map[string]any)["subject_username"] != "duser" {
		t.Fatalf("assign: %d %v", status, out)
	}
	if status, _ := put(both); status != 200 {
		t.Errorf("a repeat: %d", status)
	}
	if rows := h.auditRows(); len(rows) != 1 || !strings.HasPrefix(rows[0], "library_drive.assign "+id) ||
		!strings.Contains(rows[0], `"previous_subjects": []`) {
		t.Errorf("audit = %v, want one assign row", rows)
	}
	for what, body := range map[string]string{
		"no list":          `{}`,
		"a duplicate":      `{"subjects":[{"subject_type":"all"},{"subject_type":"all"}]}`,
		"all with an id":   `{"subjects":[{"subject_type":"all","subject_id":"` + h.userID + `"}]}`,
		"all with a null":  `{"subjects":[{"subject_type":"all","subject_id":null}]}`,
		"a null list":      `{"subjects":null}`,
		"user without id":  `{"subjects":[{"subject_type":"user"}]}`,
		"an unknown type":  `{"subjects":[{"subject_type":"group","subject_id":"` + h.userID + `"}]}`,
		"a list in caps":   `{"Subjects":[]}`,
		"a type in caps":   `{"subjects":[{"SUBJECT_TYPE":"all"}]}`,
		"an id in caps":    `{"subjects":[{"subject_type":"user","Subject_ID":"` + h.userID + `"}]}`,
		"an unknown key":   `{"subjects":[{"subject_type":"all","note":"x"}]}`,
		"more than 500":    `{"subjects":[` + strings.TrimSuffix(strings.Repeat(`{"subject_type":"all"},`, 501), ",") + `]}`,
		"a malformed uuid": `{"subjects":[{"subject_type":"user","subject_id":"nope"}]}`,
	} {
		if status, _ := put(body); status != http.StatusBadRequest {
			t.Errorf("%s: %d, want 400", what, status)
		}
	}
	if status, _ := put(`{"subjects":[{"subject_type":"user","subject_id":"` + missingSession + `"}]}`); status != http.StatusNotFound {
		t.Errorf("a subject that is no user: %d, want 404", status)
	}
	// Unassigning keeps the folder record.
	h.exec(`INSERT INTO library_drive_folders (drive_id, user_id) VALUES ($1::uuid, $2::uuid)`, id, h.userID)
	if status, out := put(`{"subjects":[]}`); status != 200 || len(out["subjects"].([]any)) != 0 {
		t.Errorf("unassign: %d %v", status, out)
	}
	var folders int
	h.scan(&folders, `SELECT count(*) FROM library_drive_folders WHERE drive_id = $1::uuid`, id)
	if folders != 1 {
		t.Errorf("unassigning dropped the folder record")
	}
}

// A delete retires and keeps the root reserved; only the release forgets it, and it is refused
// while a runtime may still hold the drive, the missing historical row included.
// The two messages of in_use: which refusal waiting clears, and which it does not.
// Red when clearsItselfSQL loses an arm, or checkNotInUse its `case clears`.
func TestInUseSaysWhetherItClearsByItself(t *testing.T) {
	h := newHarness(t)
	ended := func(ago string) string {
		id := h.session(h.host, "stopped", []string{"/mnt/games"})
		h.exec(`UPDATE sessions SET ended_at = now() - $2::interval WHERE id = $1::uuid`, id, ago)
		return id
	}
	for _, tc := range []struct {
		what, want string
		setup      func()
	}{
		{"a live session", inUseClears, func() { h.session(h.host, "running", []string{"/mnt/games"}) }},
		{"a hold whose proof is on its way", inUseClears, func() { h.hold(ended("10 seconds")) }},
		{"an old session its host still lists", inUseClears, func() { h.mark(ended("1 hour"), "teardown_held") }},
		{"a hold awaiting repair", inUseUnproven, func() { h.hold(ended("1 hour")) }},
		{"a hold whose session row is missing", inUseUnproven, func() { h.hold(missingSession) }},
		{"a live session beside a hold awaiting repair", inUseUnproven, func() {
			h.hold(ended("1 hour"))
			h.session(h.host, "running", []string{"/mnt/games"})
		}},
	} {
		h.reset()
		tc.setup()
		status, out, _ := h.do("POST", "/v1/admin/library-drives", h.admin, driveBody("Games", h.steam, h.host, "/mnt/games", "/mnt/library"))
		h.refused(tc.what, status, out, "in_use")
		e, _ := out["error"].(map[string]any)
		if msg, _ := e["message"].(string); !strings.HasSuffix(msg, tc.want) {
			t.Errorf("%s: message %q, want it to end %q", tc.what, msg, tc.want)
		}
	}
}

// Red when Retire deletes the row, when Release drops its held read or orphanHoldSQL, or when
// Release accepts a live drive.
func TestDeleteRetiresAndReleaseForgets(t *testing.T) {
	h := newHarness(t)
	id := h.declare("Games", "/mnt/games", "/mnt/library")
	h.do("PUT", "/v1/admin/library-drives/"+id+"/assignments", h.admin, `{"subjects":[{"subject_type":"all"}]}`)
	h.exec(`INSERT INTO library_drive_folders (drive_id, user_id) VALUES ($1::uuid, $2::uuid)`, id, h.userID)
	path := "/v1/admin/library-drives/" + id

	status, out, _ := h.do("POST", path+"/release", h.admin, "")
	h.refused("releasing a live drive", status, out, "not_retired")

	live := h.session(h.host, "running", []string{}, id)
	if status, _, raw := h.do("DELETE", path, h.admin, ""); status != http.StatusNoContent {
		t.Fatalf("a delete has no in-use refusal: %d %s", status, raw)
	}
	_, list, _ := h.do("GET", "/v1/admin/library-drives", h.admin, "")
	retired, _ := list["retired"].([]any)
	if len(list["items"].([]any)) != 0 || len(retired) != 1 || retired[0].(map[string]any)["host_path"] != "/mnt/games" {
		t.Errorf("after the delete: %v", list)
	}
	var assignments int
	h.scan(&assignments, `SELECT count(*) FROM library_drive_assignments WHERE drive_id = $1::uuid`, id)
	if assignments != 0 {
		t.Errorf("a retired drive kept %d assignments", assignments)
	}
	for _, r := range [][3]string{{"PATCH", path, `{"enabled":true}`}, {"DELETE", path, ""}, {"PUT", path + "/assignments", `{"subjects":[]}`}} {
		if status, _, _ := h.do(r[0], r[1], h.admin, r[2]); status != http.StatusNotFound {
			t.Errorf("%s of a retired drive: %d, want 404", r[0], status)
		}
	}
	if status, folders, _ := h.do("GET", path+"/folders", h.admin, ""); status != 200 || len(folders["items"].([]any)) != 1 {
		t.Errorf("folders of a retired drive: %d %v", status, folders)
	}
	status, out, _ = h.do("POST", "/v1/admin/library-drives", h.admin, driveBody("Again", h.steam, h.host, "/mnt/games", "/mnt/again"))
	h.refused("a retired root is still reserved", status, out, "overlaps_root")

	release := func(what string, held bool) {
		t.Helper()
		status, out, raw := h.do("POST", path+"/release", h.admin, "")
		if held {
			h.refused(what, status, out, "in_use")
		} else if status != http.StatusNoContent {
			t.Errorf("%s: got %d %s, want 204", what, status, raw)
		}
	}
	release("a live session names the drive", true)
	h.exec(`UPDATE sessions SET state = 'stopped', ended_at = now() WHERE id = $1::uuid`, live)
	h.hold(live)
	release("its ended session is still held for cleanup", true)
	h.hold(missingSession)
	release("a hold on the host names a session whose row is missing", true)
	h.exec(clearHolds)
	// Red when Release stops reading mayRunSQL's two columns.
	for _, column := range []string{"teardown_held", "adopter_stop_pending"} {
		h.mark(live, column)
		release("its ended session has "+column, true)
		h.exec(`UPDATE sessions SET `+column+` = false WHERE id = $1::uuid`, live)
	}
	// Another drive's live session does not hold this one.
	h.session(h.host, "running", []string{}, missingSession)
	release("nothing holds it", false)

	rows := h.auditRows()
	last := rows[len(rows)-1]
	if !strings.HasPrefix(last, "library_drive.release "+id) || !strings.Contains(last, `"folders": 1`) || !strings.Contains(last, `"host_path": "/mnt/games"`) {
		t.Errorf("release audit = %s", last)
	}
	var left int
	h.scan(&left, `SELECT (SELECT count(*) FROM library_drives) + (SELECT count(*) FROM library_drive_folders)`)
	if left != 0 {
		t.Errorf("a release left %d drive and folder rows", left)
	}
	if status, _, _ := h.do("POST", path+"/release", h.admin, ""); status != http.StatusNotFound {
		t.Errorf("a second release: %d, want 404", status)
	}
	if status, _, raw := h.do("POST", "/v1/admin/library-drives", h.admin, driveBody("Again", h.steam, h.host, "/mnt/games", "/mnt/again")); status != http.StatusCreated {
		t.Errorf("a released root can be declared again: %d %s", status, raw)
	}
}

// All five drive writes and their audit row are one transaction (#1856): a write whose row
// cannot be stored is not made, and the repeat records one row.
// Red for a write whose recordTx is replaced by a record after the commit.
func TestDriveWritesCommitWithTheirAuditRow(t *testing.T) {
	h := newHarness(t)
	ctx := context.Background()
	w := Write{Name: "Games", AppID: h.steam, HostID: h.host, HostPath: "/mnt/games", ContainerPath: "/mnt/library", Enabled: true}
	var id string
	renamed := "Fast disk"
	for _, tc := range []struct {
		action string
		write  func() error
		made   string // true once the write is stored; $1 is the drive's id
	}{
		{"create", func() error {
			d, err := h.store.Create(ctx, "", w)
			if err == nil {
				id = d.ID
			}
			return err
		}, `SELECT EXISTS (SELECT 1 FROM library_drives WHERE $1::text = '' OR id::text = $1::text)`},
		{"update", func() error { _, err := h.store.Patch(ctx, "", id, Change{Name: &renamed}); return err },
			`SELECT name = 'Fast disk' FROM library_drives WHERE id::text = $1::text`},
		{"assign", func() error { _, err := h.store.Assign(ctx, "", id, []Subject{{Type: "all"}}); return err },
			`SELECT EXISTS (SELECT 1 FROM library_drive_assignments WHERE drive_id::text = $1::text)`},
		{"delete", func() error { return h.store.Retire(ctx, "", id) },
			`SELECT retired_at IS NOT NULL FROM library_drives WHERE id::text = $1::text`},
		{"release", func() error { return h.store.Release(ctx, "", id) },
			`SELECT NOT EXISTS (SELECT 1 FROM library_drives WHERE id::text = $1::text)`},
	} {
		var made bool
		lift := audittest.Refuse(t, h.pool, "library_drive."+tc.action)
		if err := tc.write(); err == nil {
			t.Fatalf("%s with its audit row refused succeeded", tc.action)
		}
		if h.scan(&made, tc.made, id); made {
			t.Errorf("%s was stored without its audit row", tc.action)
		}
		lift()
		if err := tc.write(); err != nil {
			t.Fatalf("%s: %v", tc.action, err)
		}
		if h.scan(&made, tc.made, id); !made {
			t.Errorf("%s was not stored", tc.action)
		}
		if n := audittest.Count(t, h.pool, "library_drive."+tc.action, id); n != 1 {
			t.Errorf("%s has %d audit rows, want 1", tc.action, n)
		}
	}
}

// Red when Folders changes its order or hides a detached or ownerless folder.
func TestFoldersListsWhoseEachIs(t *testing.T) {
	h := newHarness(t)
	id := h.declare("Games", "/mnt/games", "/mnt/library")
	if status, out, _ := h.do("GET", "/v1/admin/library-drives/"+id+"/folders", h.admin, ""); status != 200 || len(out["items"].([]any)) != 0 {
		t.Fatalf("a drive with no folder: %d %v", status, out)
	}
	var admin string
	h.scan(&admin, `SELECT id::text FROM users WHERE username = 'dadmin'`)
	h.exec(`INSERT INTO library_drive_folders (drive_id, user_id, detached_at) VALUES ($1::uuid, $2::uuid, now())`, id, h.userID)
	h.exec(`INSERT INTO library_drive_folders (drive_id, user_id) VALUES ($1::uuid, $2::uuid)`, id, h.userID)
	h.exec(`INSERT INTO library_drive_folders (drive_id, user_id) VALUES ($1::uuid, $2::uuid)`, id, admin)
	h.exec(`INSERT INTO library_drive_folders (drive_id, user_id) VALUES ($1::uuid, NULL)`, id)
	_, out, _ := h.do("GET", "/v1/admin/library-drives/"+id+"/folders", h.admin, "")
	items, _ := out["items"].([]any)
	var got []string
	detached := 0
	for _, it := range items {
		m := it.(map[string]any)
		name, _ := m["username"].(string)
		got = append(got, name)
		if m["detached_at"] != nil {
			detached++
		}
	}
	if !slices.Equal(got, []string{"dadmin", "duser", "duser", ""}) || detached != 1 {
		t.Errorf("folders = %v (%d detached), want dadmin, duser twice with one detached, then the folder of no user", got, detached)
	}
	if status, _, _ := h.do("GET", "/v1/admin/library-drives/"+missingSession+"/folders", h.admin, ""); status != http.StatusNotFound {
		t.Errorf("folders of no drive: %d, want 404", status)
	}
}

// Assign takes the key share on its users before any assignment row. Red when it deletes the
// rows first: a user delete holds its users row while its cascade takes that user's assignment
// rows, so Assign then holds a row the delete wants while it waits on the delete, 40P01. The
// real deleteUser takes the drive lock too; this pins the row order that holds without it.
func TestAssignLocksItsUsersBeforeTheAssignments(t *testing.T) {
	h := newHarness(t)
	id := h.declare("Games", "/mnt/games", "/mnt/library")
	ctx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
	defer cancel()
	user := Subject{Type: "user", ID: &h.userID}
	if _, err := h.store.Assign(ctx, "", id, []Subject{user}); err != nil {
		t.Fatal(err)
	}
	// A user delete from its DELETE on: the users row, then the cascade.
	del, err := h.pool.Begin(ctx)
	if err != nil {
		t.Fatal(err)
	}
	defer del.Rollback(context.Background()) //nolint:errcheck
	if _, err := del.Exec(ctx, `SELECT 1 FROM users WHERE id = $1::uuid FOR UPDATE`, h.userID); err != nil {
		t.Fatal(err)
	}
	assigned := make(chan error, 1)
	go func() {
		_, err := h.store.Assign(ctx, "", id, []Subject{user, {Type: "all"}})
		assigned <- err
	}()
	for waiting := false; !waiting; time.Sleep(10 * time.Millisecond) {
		if err := h.pool.QueryRow(ctx, `SELECT EXISTS (SELECT 1 FROM pg_stat_activity
			WHERE datname = current_database() AND wait_event_type = 'Lock')`).Scan(&waiting); err != nil {
			t.Fatalf("the assign never waited on the delete's users row: %v", err)
		}
	}
	if _, err := del.Exec(ctx, `DELETE FROM library_drive_assignments WHERE subject_id = $1::uuid`, h.userID); err != nil {
		t.Fatalf("the user delete's cascade beside an assign: %v", err)
	}
	if err := del.Rollback(ctx); err != nil {
		t.Fatal(err)
	}
	if err := <-assigned; err != nil {
		t.Fatalf("assign beside a user delete: %v", err)
	}
}

// Lock order against a host delete (host row, then the cascade to its drive rows): the POST
// takes the host row before any drive row, so it waits holding only the advisory drive lock.
// The real deleteHost takes that lock too; this pins the row order that holds without it.
// Red when Create reads the host's drives FOR UPDATE, or inserts, before it locks the host row.
func TestDrivePostWaitsOnAHostDelete(t *testing.T) {
	h := newHarness(t)
	h.declare("Games", "/mnt/games", "/mnt/library") // the cascade needs a stored row to lock
	ctx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
	defer cancel()
	del, err := h.pool.Begin(ctx)
	if err != nil {
		t.Fatal(err)
	}
	defer del.Rollback(ctx) //nolint:errcheck
	// crud's deleteHost, its two statements on the host in its order.
	if _, err := del.Exec(ctx, `SELECT node_name FROM hosts WHERE id::text = $1 FOR UPDATE`, h.host); err != nil {
		t.Fatal(err)
	}
	posted := make(chan error, 1)
	go func() {
		_, err := h.store.Create(ctx, "", Write{Name: "B", AppID: h.steam, HostID: h.host, HostPath: "/mnt/b", ContainerPath: "/mnt/b", Enabled: true})
		posted <- err
	}()
	deadline := time.Now().Add(10 * time.Second)
	for waiting := false; !waiting; {
		if time.Now().After(deadline) {
			t.Fatal("the POST never waited on the delete's host row lock")
		}
		_ = h.pool.QueryRow(ctx, `SELECT EXISTS (SELECT 1 FROM pg_stat_activity
			WHERE datname = current_database() AND wait_event_type = 'Lock')`).Scan(&waiting)
		time.Sleep(10 * time.Millisecond)
	}
	if _, err := del.Exec(ctx, `DELETE FROM hosts WHERE id::text = $1`, h.host); err != nil {
		t.Fatalf("delete a host while a drive is being declared on it: %v", err)
	}
	if err := del.Commit(ctx); err != nil {
		t.Fatal(err)
	}
	if err := <-posted; !errors.Is(err, ErrNotFound) {
		t.Fatalf("a POST on a host deleted under it: %v, want ErrNotFound", err)
	}
}

// A mounts write through any door is refused over a reserved root of any host, a retired one
// included, and is today's write when there is none.
// Red when GuardMounts reads only live drives, or compares by string prefix.
func TestGuardMountsRefusesAReservedRoot(t *testing.T) {
	h := newHarness(t)
	ctx := context.Background()
	guard := func(mounts ...string) error {
		tx, err := h.pool.Begin(ctx)
		if err != nil {
			t.Fatal(err)
		}
		defer tx.Rollback(ctx) //nolint:errcheck
		return GuardMounts(ctx, tx, Declarer{}, mounts)
	}
	if err := guard("/mnt/games/sub:/x"); err != nil {
		t.Fatalf("with no drive: %v", err)
	}
	id := h.declare("Games", "/mnt/games", "/mnt/library")
	h.do("DELETE", "/v1/admin/library-drives/"+id, h.admin, "")
	for _, m := range []string{"/mnt/games:/x", "/mnt/games/sub:/x:ro", "/mnt:/x", "/mnt//games/:/x"} {
		if err := guard("/srv/ok:/ok", m); !errors.Is(err, ErrMountOverlapsRoot) {
			t.Errorf("mount %q over a retired root: %v, want ErrMountOverlapsRoot", m, err)
		}
	}
	for _, m := range []string{"/mnt/gamesx:/x", "vol:/mnt/games", "/srv/games:/mnt/games"} {
		if err := guard(m); err != nil {
			t.Errorf("mount %q: %v, want accepted", m, err)
		}
	}
	if err := GuardSpecMounts(ctx, h.pool, Declarer{}, json.RawMessage(`{"mounts":["/mnt/games:/x"]}`)); !errors.Is(err, ErrMountOverlapsRoot) {
		t.Errorf("a runtime_spec over a root: %v", err)
	}
}

// An app delete retires its drives, so the root stays reserved with no app.
// Red when RetireForApp is not called before the DELETE (library_drives_retired_ck refuses the
// FK's SET NULL) or when it deletes the rows. Red when RetireForApp leaves app_id to the FK's
// SET NULL: that second update of the row takes its host row after it (lock order).
func TestAppDeleteRetiresItsDrives(t *testing.T) {
	h := newHarness(t)
	id := h.declare("Games", "/mnt/games", "/mnt/library")
	h.do("PUT", "/v1/admin/library-drives/"+id+"/assignments", h.admin, `{"subjects":[{"subject_type":"all"}]}`)
	ctx := context.Background()
	tx, err := h.pool.Begin(ctx)
	if err != nil {
		t.Fatal(err)
	}
	defer tx.Rollback(ctx) //nolint:errcheck
	if err := Lock(ctx, tx); err != nil {
		t.Fatal(err)
	}
	ids, err := RetireForApp(ctx, tx, h.steam)
	if err != nil || !slices.Equal(ids, []string{id}) {
		t.Fatalf("RetireForApp = %v, %v, want the drive", ids, err)
	}
	var cleared bool
	if err := tx.QueryRow(ctx, `SELECT app_id IS NULL FROM library_drives WHERE id = $1::uuid`, id).Scan(&cleared); err != nil || !cleared {
		t.Fatalf("app_id cleared by the retire = %v, %v; the FK would update the row a second time", cleared, err)
	}
	if _, err := tx.Exec(ctx, `DELETE FROM apps WHERE id = $1::uuid`, h.steam); err != nil {
		t.Fatalf("delete the app: %v", err)
	}
	if err := tx.Commit(ctx); err != nil {
		t.Fatal(err)
	}
	_, list, _ := h.do("GET", "/v1/admin/library-drives", h.admin, "")
	if retired, _ := list["retired"].([]any); len(retired) != 1 || len(list["items"].([]any)) != 0 {
		t.Errorf("after the app delete: %v", list)
	}
	roots, err := ReservedRoots(ctx, h.pool, h.host)
	if err != nil || !slices.Equal(roots, []string{"/mnt/games"}) {
		t.Errorf("reserved roots = %v, %v", roots, err)
	}
}

// carry seeds one assigned drive and answers what Schedule and WouldCarry give.
type carryFixture struct {
	*harness
	drive string
}

func newCarryFixture(t *testing.T) carryFixture {
	h := newHarness(t)
	id := h.declare("Games", "/mnt/games", "/mnt/library")
	h.do("PUT", "/v1/admin/library-drives/"+id+"/assignments", h.admin, `{"subjects":[{"subject_type":"user","subject_id":"`+h.userID+`"}]}`)
	return carryFixture{h, id}
}

func (f carryFixture) schedule(c Carry) ([]agentws.LibraryDriveBind, []Skipped) {
	f.t.Helper()
	ctx := context.Background()
	tx, err := f.pool.Begin(ctx)
	if err != nil {
		f.t.Fatal(err)
	}
	defer tx.Rollback(ctx) //nolint:errcheck
	set, skipped, err := Schedule(ctx, tx, c)
	if err != nil {
		f.t.Fatalf("schedule: %v", err)
	}
	if err := tx.Commit(ctx); err != nil {
		f.t.Fatal(err)
	}
	return set, skipped
}

func (f carryFixture) folders() int {
	var n int
	f.scan(&n, `SELECT count(*) FROM library_drive_folders`)
	return n
}

// "Which sessions carry a drive", rules 1 to 4, and that a comparison mints nothing.
// Red when candidateSQL drops a rule, or when WouldCarry inserts a folder.
func TestWhichSessionsCarryADrive(t *testing.T) {
	f := newCarryFixture(t)
	ctx := context.Background()
	own := Carry{UserID: f.userID, HostID: f.host, AppID: f.steam, HomeAppID: f.steam}

	would, err := WouldCarry(ctx, f.pool, own)
	if err != nil || len(would) != 1 || would[0].Folder != "" || f.folders() != 0 {
		t.Fatalf("WouldCarry before any launch = %v, %v with %d folders; want the drive with no folder and none minted", would, err, f.folders())
	}
	set, skipped := f.schedule(own)
	if len(set) != 1 || len(skipped) != 0 || set[0].ID != f.drive || set[0].HostPath != "/mnt/games" ||
		set[0].ContainerPath != "/mnt/library" || set[0].Folder == "" || set[0].Created {
		t.Fatalf("scheduled set = %+v, skipped %v", set, skipped)
	}
	again, _ := f.schedule(own)
	if again[0].Folder != set[0].Folder || f.folders() != 1 {
		t.Errorf("a second launch minted again: %v then %v", set, again)
	}
	would, _ = WouldCarry(ctx, f.pool, own)
	if !SameSet(would, set) {
		t.Errorf("WouldCarry %v is not the scheduled set %v", would, set)
	}

	// created follows bound_at; a detached record is never scheduled again.
	f.exec(`UPDATE library_drive_folders SET bound_at = now()`)
	if bound, _ := f.schedule(own); !bound[0].Created {
		t.Errorf("created is false for a bound folder")
	}
	f.exec(`UPDATE library_drive_folders SET detached_at = now()`)
	fresh, _ := f.schedule(own)
	if fresh[0].Folder == set[0].Folder || fresh[0].Created || f.folders() != 2 {
		t.Errorf("a detached folder was scheduled again: %v", fresh)
	}

	admin := ""
	f.scan(&admin, `SELECT id::text FROM users WHERE username = 'dadmin'`)
	other := f.addHost("drive-host-2")
	var tile string
	f.scan(&tile, `INSERT INTO apps (name, parent_app_id, external_source, external_id, origin, kind, default_vram_mb, default_encode_slots)
		VALUES ('Game', $1::uuid, 'steam', '440', 'discovered', 'game', 0, 1) RETURNING id::text`, f.steam)
	none := func(what string, c Carry) {
		t.Helper()
		if set, skipped := f.schedule(c); len(set) != 0 || len(skipped) != 0 {
			t.Errorf("%s carries %v (skipped %v), want nothing", what, set, skipped)
		}
	}
	if set, _ := f.schedule(Carry{UserID: f.userID, HostID: f.host, AppID: tile, HomeAppID: f.steam}); len(set) != 1 {
		t.Errorf("rule 1: a derived tile of the app carries %v", set)
	}
	none("rule 1: an app with another home", Carry{UserID: f.userID, HostID: f.host, AppID: f.plain, HomeAppID: f.plain})
	none("rule 2: another host", Carry{UserID: f.userID, HostID: other, AppID: f.steam, HomeAppID: f.steam})
	none("rule 4: a user who is no subject", Carry{UserID: admin, HostID: f.host, AppID: f.steam, HomeAppID: f.steam})
	f.exec(`UPDATE library_drives SET enabled = false`)
	none("rule 3: a disabled drive", own)
	f.exec(`UPDATE library_drives SET enabled = true`)
	f.exec(`UPDATE apps SET managed_home = false WHERE id = $1::uuid`, f.steam)
	none("rule 3: an app with no managed home", own)
	f.exec(`UPDATE apps SET managed_home = true WHERE id = $1::uuid`, f.steam)
	f.do("PUT", "/v1/admin/library-drives/"+f.drive+"/assignments", f.admin, `{"subjects":[{"subject_type":"all"}]}`)
	if set, _ := f.schedule(Carry{UserID: admin, HostID: f.host, AppID: f.steam, HomeAppID: f.steam}); len(set) != 1 {
		t.Errorf("rule 4: the all subject carries %v", set)
	}
	f.do("DELETE", "/v1/admin/library-drives/"+f.drive, f.admin, "")
	none("rule 3: a retired drive", own)
}

// The set is in container_path byte order. Red when candidateSQL orders by name or by the
// database collation.
func TestScheduledSetIsInContainerPathOrder(t *testing.T) {
	f := newCarryFixture(t)
	for _, c := range []string{"/mnt/b", "/mnt/B", "/mnt/a"} {
		id := f.declare("d"+c[5:]+c[5:], "/srv"+c, c)
		f.do("PUT", "/v1/admin/library-drives/"+id+"/assignments", f.admin, `{"subjects":[{"subject_type":"all"}]}`)
	}
	set, _ := f.schedule(Carry{UserID: f.userID, HostID: f.host, AppID: f.steam, HomeAppID: f.steam})
	var got []string
	for _, d := range set {
		got = append(got, d.ContainerPath)
	}
	if want := []string{"/mnt/B", "/mnt/a", "/mnt/b", "/mnt/library"}; !slices.Equal(got, want) {
		t.Errorf("order = %v, want %v", got, want)
	}
}

// Rules 5 and 6 for a sharing desktop: it is scheduled without the drive, and the drive is
// named with its rule. Red when carried drops the identity or the destination check.
func TestSharingDesktopCarriesOnlyWithTheDrivesIdentityAndAFreePath(t *testing.T) {
	f := newCarryFixture(t)
	var desk string
	f.scan(&desk, `INSERT INTO apps (name, default_vram_mb, default_encode_slots, default_width, default_height,
			default_fps, default_bitrate_kbps, runtime_spec, managed_home, home_container_path)
		VALUES ('Desktop', 1024, 1, 1280, 720, 60, 6000, '{"image":"desk:1"}', true, '/home/desk') RETURNING id::text`)
	sharing := Carry{UserID: f.userID, HostID: f.host, AppID: desk, HomeAppID: desk, SharedAppID: f.steam}
	spec := func(app, s string) { f.exec(`UPDATE apps SET runtime_spec = $2::jsonb WHERE id = $1::uuid`, app, s) }

	if set, skipped := f.schedule(sharing); len(set) != 1 || len(skipped) != 0 {
		t.Fatalf("both identities unset: set %v skipped %v", set, skipped)
	}
	if set, _ := f.schedule(Carry{UserID: f.userID, HostID: f.host, AppID: desk, HomeAppID: desk}); len(set) != 0 {
		t.Errorf("a sharing desktop that runs without the library carries %v", set)
	}
	for _, tc := range []struct {
		what, steam, desk string
		rule              int
	}{
		{"the desktop sets PUID", `{"image":"steam:1"}`, `{"image":"desk:1","env":{"PUID":"1001"}}`, 5},
		{"only the provider sets PGID", `{"image":"steam:1","env":{"PGID":"1000"}}`, `{"image":"desk:1"}`, 5},
		{"they differ", `{"image":"steam:1","env":{"PUID":"1000","PGID":"1000"}}`, `{"image":"desk:1","env":{"PUID":"1000","PGID":"1001"}}`, 5},
		{"equal values", `{"image":"steam:1","env":{"PUID":"1000","PGID":"1000"}}`, `{"image":"desk:1","env":{"PUID":"1000","PGID":"1000"}}`, 0},
		{"a mount at C", `{"image":"steam:1"}`, `{"image":"desk:1","mounts":["/srv/desk:/mnt/library"]}`, 6},
		{"a mount under C", `{"image":"steam:1"}`, `{"image":"desk:1","mounts":["/srv/desk:/mnt/library/x"]}`, 6},
		{"a mount beside C", `{"image":"steam:1"}`, `{"image":"desk:1","mounts":["/srv/desk:/mnt/libraryx"]}`, 0},
	} {
		spec(f.steam, tc.steam)
		spec(desk, tc.desk)
		set, skipped := f.schedule(sharing)
		switch {
		case tc.rule == 0 && (len(set) != 1 || len(skipped) != 0):
			t.Errorf("%s: set %v skipped %v, want the drive carried", tc.what, set, skipped)
		case tc.rule != 0 && (len(set) != 0 || len(skipped) != 1 || skipped[0].DriveID != f.drive || skipped[0].Rule != tc.rule):
			t.Errorf("%s: set %v skipped %v, want the drive skipped under rule %d", tc.what, set, skipped, tc.rule)
		}
	}
	// The desktop's home path is a destination too.
	spec(desk, `{"image":"desk:1"}`)
	f.exec(`UPDATE apps SET home_container_path = '/mnt/library/home' WHERE id = $1::uuid`, desk)
	if set, skipped := f.schedule(sharing); len(set) != 0 || len(skipped) != 1 || skipped[0].Rule != 6 {
		t.Errorf("C containing the desktop's home: set %v skipped %v", set, skipped)
	}
}

// Two launches that mint at once end with one folder. The scheduler serializes one user's
// launches on the user lock; this drives Schedule directly, without it.
// Red when the mint is a plain INSERT (a unique violation) or when the loser does not read the
// winner's record (two folders, or an empty one).
func TestConcurrentLaunchesMintOneFolder(t *testing.T) {
	f := newCarryFixture(t)
	ctx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
	defer cancel()
	own := Carry{UserID: f.userID, HostID: f.host, AppID: f.steam, HomeAppID: f.steam}
	const launches = 4
	start := make(chan struct{})
	folders := make(chan string, launches)
	errs := make(chan error, launches)
	for range launches {
		go func() {
			tx, err := f.pool.Begin(ctx)
			if err != nil {
				errs <- err
				return
			}
			defer tx.Rollback(ctx) //nolint:errcheck
			<-start
			set, _, err := Schedule(ctx, tx, own)
			if err == nil && len(set) != 1 {
				err = fmt.Errorf("scheduled %d drives", len(set))
			}
			if err == nil {
				err = tx.Commit(ctx)
			}
			if err != nil {
				errs <- err
				return
			}
			folders <- set[0].Folder
		}()
	}
	close(start)
	var first string
	for range launches {
		select {
		case err := <-errs:
			t.Fatalf("a concurrent launch failed: %v", err)
		case folder := <-folders:
			if first == "" {
				first = folder
			}
			if folder == "" || folder != first {
				t.Errorf("launches were given folders %q and %q", first, folder)
			}
		}
	}
	if n := f.folders(); n != 1 {
		t.Errorf("%d folder records, want 1", n)
	}
}
