package librarydrive

// names_db_test.go — reserved names, aliases included, against a real database (amendment 143).

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"slices"
	"strings"
	"testing"
	"time"

	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/pgconn"
)

const drivesPath = "/v1/admin/library-drives"

func (h *harness) post(name, hostPath, containerPath string, aliases ...string) (int, map[string]any, string) {
	h.t.Helper()
	b, _ := json.Marshal(map[string]any{"name": name, "app_id": h.steam, "host_id": h.host,
		"host_path": hostPath, "container_path": containerPath, "aliases": append([]string{}, aliases...)})
	return h.do("POST", drivesPath, h.admin, string(b))
}

func (h *harness) declareAliased(name, hostPath, containerPath string, aliases ...string) string {
	h.t.Helper()
	status, out, raw := h.post(name, hostPath, containerPath, aliases...)
	if status != http.StatusCreated {
		h.t.Fatalf("declare %s: %d %s", name, status, raw)
	}
	return out["id"].(string)
}

func (h *harness) patchAliases(id string, add, remove []string) (int, map[string]any, string) {
	h.t.Helper()
	body := map[string]any{}
	if add != nil {
		body["add_aliases"] = add
	}
	if remove != nil {
		body["remove_aliases"] = remove
	}
	b, _ := json.Marshal(body)
	return h.do("PATCH", drivesPath+"/"+id, h.admin, string(b))
}

func aliasesOf(out map[string]any) string { return fmt.Sprint(out["aliases"]) }

func message(out map[string]any) string {
	e, _ := out["error"].(map[string]any)
	m, _ := e["message"].(string)
	return m
}

// Red when handleCreate or handlePatch skips validAliases, the both-lists check or a key, or
// when an empty list stops counting as a present key.
func TestAliasListValidation(t *testing.T) {
	h := newHarness(t)
	id := h.declareAliased("Games", "/mnt/games", "/mnt/library", "/mnt/pool/games")
	for _, aliases := range [][]string{{"mnt/x"}, {"/mnt/x", "/mnt/x"}, {"/proc/x"}} {
		if status, out, raw := h.post("B", "/mnt/b", "/mnt/b", aliases...); status != 400 || out["error"].(map[string]any)["code"] != "validation_failed" {
			t.Errorf("POST aliases %v: %d %s, want 400", aliases, status, raw)
		}
	}
	for _, body := range []string{
		`{"aliases":["/mnt/x"]}`, `{"add_aliases":null}`, `{"add_aliases":[null]}`, `{"add_aliases":"/mnt/x"}`,
		`{"Add_Aliases":["/mnt/x"]}`, `{"add_aliases":["/mnt/x/"]}`, `{"remove_aliases":["x"]}`,
		`{"add_aliases":["/mnt/x","/mnt/x"]}`,
		`{"add_aliases":["/mnt/x"],"remove_aliases":["/mnt/x"]}`,
	} {
		if status, _, raw := h.do("PATCH", drivesPath+"/"+id, h.admin, body); status != 400 {
			t.Errorf("PATCH %s: %d %s, want 400", body, status, raw)
		}
	}
	if status, out, raw := h.patchAliases(id, []string{}, nil); status != 200 || aliasesOf(out) != "[/mnt/pool/games]" {
		t.Errorf("an empty add_aliases: %d %s, want 200 and no change", status, raw)
	}
}

// Red when an answer leaves aliases out or null, a list is not in byte order, or a retired
// drive's aliases stop being reserved.
func TestAliasesAreAnsweredAndReserved(t *testing.T) {
	h := newHarness(t)
	status, out, raw := h.post("Games", "/mnt/games", "/mnt/library", "/mnt/b/games", "/mnt/B/games", "/mnt/a/games")
	if status != http.StatusCreated || aliasesOf(out) != "[/mnt/B/games /mnt/a/games /mnt/b/games]" {
		t.Fatalf("create: %d %s, want the aliases in byte order", status, raw)
	}
	id := out["id"].(string)
	if rows := h.auditRows(); len(rows) != 1 || !strings.Contains(rows[0], `"aliases": ["/mnt/B/games", "/mnt/a/games", "/mnt/b/games"]`) {
		t.Errorf("create audit = %v, want the aliases", rows)
	}
	if _, out, raw := h.do("POST", drivesPath, h.admin, driveBody("None", h.steam, h.host, "/mnt/none", "/mnt/none")); aliasesOf(out) != "[]" {
		t.Errorf("a drive declared without aliases answers %s, want aliases []", raw)
	}
	if rows := h.auditRows(); strings.Contains(rows[len(rows)-1], "aliases") {
		t.Errorf("create audit of a drive with none = %s, want no aliases key", rows[len(rows)-1])
	}
	if status, _, _ := h.do("DELETE", drivesPath+"/"+id, h.admin, ""); status != http.StatusNoContent {
		t.Fatalf("retire: %d", status)
	}
	_, list, raw := h.do("GET", drivesPath, h.admin, "")
	retired, _ := list["retired"].([]any)
	if len(retired) != 1 || aliasesOf(retired[0].(map[string]any)) != "[/mnt/B/games /mnt/a/games /mnt/b/games]" {
		t.Errorf("retired = %s, want its aliases", raw)
	}
	names, err := ReservedRoots(context.Background(), h.pool, h.host)
	if want := []string{"/mnt/B/games", "/mnt/a/games", "/mnt/b/games", "/mnt/games", "/mnt/none"}; err != nil || !slices.Equal(names, want) {
		t.Errorf("reserved names = %v, %v, want %v", names, err, want)
	}
	if status, _, raw := h.do("POST", drivesPath+"/"+id+"/release", h.admin, ""); status != http.StatusNoContent {
		t.Fatalf("release: %d %s", status, raw)
	}
	for _, r := range h.auditRows() {
		if strings.Contains(r, id) && !strings.Contains(r, `"aliases": [`) {
			t.Errorf("audit row %s, want the drive's aliases", r)
		}
	}
	if status, _, raw := h.post("Again", "/mnt/a/games", "/mnt/again"); status != http.StatusCreated {
		t.Errorf("an alias of a released drive is still reserved: %d %s", status, raw)
	}
}

// Every rule a POST and an alias-adding PATCH hold an alias to, with its reason word and the path
// in the message. Red when checkNames drops a rule or judges the root alone, or when Patch does
// not call it.
func TestAliasRefusalsCarryTheirReason(t *testing.T) {
	t.Setenv("QUASAR_HOME_ROOT", "")
	h := newHarness(t)
	id := h.declare("Games", "/mnt/games", "/mnt/library")
	old := h.declareAliased("Old", "/mnt/old", "/mnt/old", "/mnt/oldname")
	h.do("DELETE", drivesPath+"/"+old, h.admin, "")
	h.exec(`INSERT INTO runtime_presets (name, image, mounts) VALUES ('p', 'img:1', '["/srv/shared/data:/data"]')`)
	h.exec(`INSERT INTO user_homes (user_id, app_id, host_id, provider, ref) VALUES ($1::uuid, $2::uuid, $3::uuid, 'local', '/data/moved/u1/steam')`,
		h.userID, h.steam, h.host)
	h.exec(`INSERT INTO host_settings (host_id, overrides) VALUES ($1::uuid, '{"home_root":"/data/homes/"}')`, h.host)
	h.session(h.host, "running", []string{"/mnt/busy/x"})

	for _, tc := range []struct{ what, alias, reason string }{
		{"under its own root", "/mnt/two/sub", "overlaps_root"},
		{"over its own root", "/mnt", "overlaps_root"},
		{"at a retired root", "/mnt/old", "overlaps_root"},
		{"under a retired drive's alias", "/mnt/oldname/x", "overlaps_root"},
		{"at an app's mount source", "/srv/roms", "overlaps_mount"},
		{"over a preset's mount source", "/srv/shared", "overlaps_mount"},
		{"at the host's homes root", "/data/homes", "overlaps_home"},
		{"under the host's homes root", "/data/homes/u2", "overlaps_home"},
		{"over a recorded managed home", "/data/moved", "overlaps_home"},
		{"over a source a runtime may hold", "/mnt/busy", "in_use"},
	} {
		status, out, _ := h.post("Two", "/mnt/two", "/mnt/two", tc.alias)
		h.refused("POST, "+tc.what, status, out, tc.reason)
		if !strings.Contains(message(out), tc.alias) {
			t.Errorf("POST, %s: message %q does not name %s", tc.what, message(out), tc.alias)
		}
		alias := strings.Replace(tc.alias, "/mnt/two", "/mnt/games", 1)
		status, out, _ = h.patchAliases(id, []string{alias}, nil)
		h.refused("PATCH, "+tc.what, status, out, tc.reason)
		if !strings.Contains(message(out), alias) {
			t.Errorf("PATCH, %s: message %q does not name %s", tc.what, message(out), alias)
		}
	}
	status, out, _ := h.post("Two", "/mnt/two", "/mnt/two", "/mnt/x", "/mnt/x/y")
	h.refused("two aliases that overlap", status, out, "overlaps_root")
	status, out, _ = h.post("Two", "/data/homes/drive", "/mnt/two")
	h.refused("a root under the homes root", status, out, "overlaps_home")
	// The reasons keep the contract's order whichever name breaks each: the second alias's
	// overlap comes before the first one's runtime.
	status, out, _ = h.post("Two", "/mnt/two", "/mnt/two", "/mnt/busy", "/mnt/old")
	h.refused("in_use and overlaps_root", status, out, "overlaps_root")

	var n int
	if h.scan(&n, `SELECT count(*) FROM library_drives WHERE name = 'Two' OR aliases <> '{}' AND id::text = $1`, id); n != 0 {
		t.Errorf("a refused write stored something: %d rows", n)
	}
	if status, _, raw := h.post("Two", "/mnt/two", "/mnt/two", "/mnt/twoname"); status != http.StatusCreated {
		t.Errorf("a clean alias: %d %s, want 201", status, raw)
	}
}

// Red when Patch compares a name it does not add, keeps a removed one in the way, refuses a
// removal, stores part of a refused change, or audits the lists wrong.
func TestPatchAddsAndRemovesAliases(t *testing.T) {
	h := newHarness(t)
	id := h.declareAliased("Games", "/mnt/games", "/mnt/library", "/mnt/pool/games")
	h.exec(`DELETE FROM admin_activity`)

	if status, out, raw := h.patchAliases(id, []string{"/mnt/pool/games"}, []string{"/mnt/never"}); status != 200 || aliasesOf(out) != "[/mnt/pool/games]" {
		t.Errorf("a repeat: %d %s", status, raw)
	}
	if rows := h.auditRows(); len(rows) != 0 {
		t.Errorf("a repeat was audited: %v", rows)
	}
	// The removed name is gone before the added one is compared, though it lies under it.
	if status, out, raw := h.patchAliases(id, []string{"/mnt/pool", "/mnt/a"}, []string{"/mnt/pool/games"}); status != 200 || aliasesOf(out) != "[/mnt/a /mnt/pool]" {
		t.Fatalf("remove and add: %d %s", status, raw)
	}
	rows := h.auditRows()
	if len(rows) != 1 || !strings.HasPrefix(rows[0], "library_drive.update "+id) || !strings.Contains(rows[0], `"name": "Games"`) ||
		!strings.Contains(rows[0], `"aliases": ["/mnt/a", "/mnt/pool"]`) || !strings.Contains(rows[0], `"previous_aliases": ["/mnt/pool/games"]`) {
		t.Errorf("audit = %v, want one update row with both lists", rows)
	}
	// Whole or not at all.
	status, out, _ := h.do("PATCH", drivesPath+"/"+id, h.admin,
		`{"name":"Renamed","enabled":false,"remove_aliases":["/mnt/a"],"add_aliases":["/srv/roms"]}`)
	h.refused("a rename with a refused alias", status, out, "overlaps_mount")
	var kept bool
	if h.scan(&kept, `SELECT name = 'Games' AND enabled AND aliases = '{/mnt/a,/mnt/pool}' FROM library_drives WHERE id::text = $1`, id); !kept {
		t.Error("a refused PATCH changed the drive")
	}
	// name_taken comes first, too_many_enabled last.
	h.declare("Other", "/mnt/other", "/mnt/other")
	status, out, _ = h.do("PATCH", drivesPath+"/"+id, h.admin, `{"name":"Other","add_aliases":["/srv/roms"]}`)
	h.refused("a taken name with a refused alias", status, out, "name_taken")
	h.do("PATCH", drivesPath+"/"+id, h.admin, `{"enabled":false}`)
	for i := range 3 {
		h.declare(fmt.Sprintf("D%d", i), fmt.Sprintf("/mnt/d%d", i), fmt.Sprintf("/mnt/c%d", i))
	}
	status, out, _ = h.do("PATCH", drivesPath+"/"+id, h.admin, `{"enabled":true,"add_aliases":["/srv/roms"]}`)
	h.refused("a fifth enable with a refused alias", status, out, "overlaps_mount")
	status, out, _ = h.do("PATCH", drivesPath+"/"+id, h.admin, `{"enabled":true,"add_aliases":["/mnt/fine"]}`)
	h.refused("a fifth enable with a clean alias", status, out, "too_many_enabled")

	// A removal is never refused, here beside a runtime with no record of its sources.
	h.session(h.host, "running", nil)
	if status, out, raw := h.patchAliases(id, nil, []string{"/mnt/a"}); status != 200 || aliasesOf(out) != "[/mnt/pool]" {
		t.Errorf("a removal beside an unrecorded runtime: %d %s", status, raw)
	}
	status, out, _ = h.patchAliases(id, []string{"/mnt/new"}, nil)
	h.refused("an add beside an unrecorded runtime", status, out, "in_use")
	h.do("DELETE", drivesPath+"/"+id, h.admin, "")
	if status, _, _ := h.patchAliases(id, []string{"/mnt/new"}, nil); status != http.StatusNotFound {
		t.Errorf("an add on a retired drive: %d, want 404", status)
	}
}

// 64 names a host, roots and aliases, live and retired, counted with the names the same PATCH
// removes already gone (erratum to amendment 143). Red when checkNames counts drives, or Patch
// hands it the removed names as held.
func TestNamesPerHostLimit(t *testing.T) {
	h := newHarness(t)
	id := h.declareAliased("Games", "/mnt/games", "/mnt/library", "/mnt/pool/games")
	h.exec(`INSERT INTO library_drives (name, host_id, host_path, aliases, container_path, enabled, retired_at)
		SELECT 'r' || n, $1::uuid, '/retired/r' || n, ARRAY['/retired/a' || n], '/mnt/r' || n, false, now()
		FROM generate_series(1, 30) n`, h.host)
	// 62 names. A drive with two aliases adds three.
	status, out, _ := h.post("B", "/mnt/b", "/mnt/b", "/mnt/b1", "/mnt/b2")
	h.refused("a POST of three names over 62", status, out, "too_many_roots")
	for _, want := range []string{"has 62 reserved names", "adds 3", "limit is 64", "Removing an alias", "releasing a retired drive"} {
		if !strings.Contains(message(out), want) {
			t.Errorf("message %q does not hold %q", message(out), want)
		}
	}
	if status, _, raw := h.patchAliases(id, []string{"/mnt/p1", "/mnt/p2"}, nil); status != 200 {
		t.Fatalf("the 63rd and 64th name: %d %s", status, raw)
	}
	status, out, _ = h.patchAliases(id, []string{"/mnt/p3"}, nil)
	h.refused("a 65th name", status, out, "too_many_roots")
	if status, out, raw := h.patchAliases(id, []string{"/mnt/p3"}, []string{"/mnt/p1"}); status != 200 || aliasesOf(out) != "[/mnt/p2 /mnt/p3 /mnt/pool/games]" {
		t.Errorf("one removed and one added on a full host: %d %s, want 200", status, raw)
	}
	status, out, _ = h.patchAliases(id, []string{"/mnt/p4", "/mnt/p5"}, []string{"/mnt/p2"})
	h.refused("one removed and two added on a full host", status, out, "too_many_roots")
	// Another host has its own 64.
	other := h.addHost("drive-host-2")
	if status, _, raw := h.do("POST", drivesPath, h.admin, driveBody("Far", h.steam, other, "/mnt/far", "/mnt/far")); status != http.StatusCreated {
		t.Errorf("a drive on another host: %d %s", status, raw)
	}
}

// A POST judges every declared mount, the first drive's included; a PATCH does not. Red when
// Create passes declaring as false, or Patch as true, or homesRoots reads one host only.
func TestDeclareJudgesTheDeclaredMounts(t *testing.T) {
	t.Setenv("QUASAR_HOME_ROOT", "")
	h := newHarness(t)
	id := h.declare("Games", "/mnt/games", "/mnt/library")
	other := h.addHost("drive-host-2")
	h.exec(`UPDATE hosts SET effective_settings = '{"home_root":"/data/homes"}' WHERE id = $1::uuid`, other)

	nest := func(mounts string) {
		h.exec(`DELETE FROM runtime_presets`)
		h.exec(`INSERT INTO runtime_presets (name, image, mounts) VALUES ('Shared', 'img:1', $1::jsonb)`, mounts)
	}
	nest(`["/srv:/all"]`) // over Steam's /srv/roms, read-write
	status, out, _ := h.post("Two", "/mnt/two", "/mnt/two")
	h.refused("a source under a read-write one", status, out, "mount_under_mount")
	for _, want := range []string{`the app "Steam"`, `the runtime preset "Shared"`, "/srv/roms", "/srv,"} {
		if !strings.Contains(message(out), want) {
			t.Errorf("message %q does not hold %q", message(out), want)
		}
	}
	if status, _, raw := h.patchAliases(id, []string{"/mnt/name1"}, nil); status != 200 {
		t.Errorf("a PATCH is not held to it: %d %s", status, raw)
	}
	nest(`["/data:/all"]`)
	status, out, _ = h.post("Two", "/mnt/two", "/mnt/two")
	h.refused("a read-write source over another host's homes root", status, out, "mount_overlaps_homes")
	if !strings.Contains(message(out), `/data/homes of host "drive-host-2"`) {
		t.Errorf("message %q does not name the host", message(out))
	}
	if status, _, raw := h.patchAliases(id, []string{"/mnt/name2"}, nil); status != 200 {
		t.Errorf("a PATCH is not held to it: %d %s", status, raw)
	}
	h.exec(`DELETE FROM library_drives`)
	status, out, _ = h.post("Two", "/mnt/two", "/mnt/two")
	h.refused("the first drive", status, out, "mount_overlaps_homes")
	nest(`["/data:/all:ro"]`)
	if status, _, raw := h.post("Two", "/mnt/two", "/mnt/two"); status != http.StatusCreated {
		t.Errorf("once the mount is read-only: %d %s, want 201", status, raw)
	}
}

// The stored override, then the host's reported value, then the control plane's own. Red when
// homesRoots skips one, takes a host with none for "/", or loses a host's name.
func TestHomesRootsFollowTheHostsPrecedence(t *testing.T) {
	h := newHarness(t)
	ctx := context.Background()
	other := h.addHost("drive-host-2")
	want := func(what, hostID string, roots ...string) {
		t.Helper()
		homes, err := homesRoots(ctx, h.pool, hostID)
		var got []string
		for _, home := range homes {
			got = append(got, home.host+" "+home.path)
		}
		if err != nil || !slices.Equal(got, roots) {
			t.Errorf("%s: %v, %v, want %v", what, got, err, roots)
		}
	}
	t.Setenv("QUASAR_HOME_ROOT", "")
	want("no host has one", "")
	t.Setenv("QUASAR_HOME_ROOT", "/env/homes/")
	want("the environment's", h.host, "drive-host-1 /env/homes")
	h.exec(`UPDATE hosts SET effective_settings = '{"home_root":"/reported/homes"}' WHERE id = $1::uuid`, h.host)
	want("the host's report", h.host, "drive-host-1 /reported/homes")
	want("every host", "", "drive-host-1 /reported/homes", "drive-host-2 /env/homes")
	h.exec(`INSERT INTO host_settings (host_id, overrides) VALUES ($1::uuid, '{"home_root":"/stored/homes"}')`, h.host)
	want("the stored override", h.host, "drive-host-1 /stored/homes")
	want("the other host", other, "drive-host-2 /env/homes")
	h.exec(`UPDATE hosts SET effective_settings = '[]' WHERE id = $1::uuid`, other)
	if _, err := homesRoots(ctx, h.pool, ""); err == nil || !strings.Contains(err.Error(), `"drive-host-2"`) {
		t.Errorf("settings that do not decode: %v, want an error that names the host", err)
	}
}

// While a drive exists, a mounts write is held to the two rules for what it sets and nothing
// else, with the row's stored mounts gone. Red when GuardMounts judges the rest among itself, or
// readDeclared keeps the row being written.
func TestGuardMountsJudgesOnlyWhatTheWriteSets(t *testing.T) {
	t.Setenv("QUASAR_HOME_ROOT", "/data/homes")
	h := newHarness(t)
	ctx := context.Background()
	h.declareAliased("Games", "/mnt/games", "/mnt/library", "/mnt/pool/games")
	var preset string
	h.scan(&preset, `INSERT INTO runtime_presets (name, image, mounts) VALUES ('Emu', 'img:1', '["/srv/emu:/emu"]') RETURNING id::text`)
	h.exec(`INSERT INTO apps (name, runtime_spec) VALUES ('Deep', '{"mounts":["/srv/emu/deep:/deep:ro"]}')`) // breaks a rule already
	h.exec(`UPDATE apps SET runtime_spec = '{"mounts":["/srv/mine:/m"]}' WHERE id = $1::uuid`, h.steam)
	guard := func(by Declarer, mounts ...string) error {
		tx, err := h.pool.Begin(ctx)
		if err != nil {
			t.Fatal(err)
		}
		defer tx.Rollback(ctx) //nolint:errcheck
		return GuardMounts(ctx, tx, by, mounts)
	}
	app, stored := Declarer{Name: "New"}, Declarer{ID: h.steam}
	for _, tc := range []struct {
		what   string
		by     Declarer
		mounts []string
		reason string
	}{
		{"beside a pair that breaks a rule", app, []string{"/srv/other:/o"}, ""},
		{"under the preset's", app, []string{"/srv/emu/x:/x:ro"}, "mount_under_mount"},
		{"over the app's, read-only", app, []string{"/srv/emu:/e:ro"}, ""},
		{"nested in itself", app, []string{"/srv/z:/z", "/srv/z/in:/i"}, "mount_under_mount"},
		{"under the homes root", app, []string{"/data/homes/u:/h:ro"}, "mount_overlaps_homes"},
		{"over the homes root", app, []string{"/data:/d"}, "mount_overlaps_homes"},
		{"over the homes root, read-only", app, []string{"/data:/d:ro"}, ""},
		{"the app's own, moved down", stored, []string{"/srv/mine/sub:/m"}, ""},
		{"under what another app has", app, []string{"/srv/mine/sub:/m"}, "mount_under_mount"},
		{"the preset's own, moved down", Declarer{Preset: true, ID: preset}, []string{"/srv/emu/deep/x:/x"}, ""},
	} {
		err := guard(tc.by, tc.mounts...)
		var c ConflictError
		if tc.reason == "" && err != nil || tc.reason != "" && (!errors.As(err, &c) || c.Reason != tc.reason) {
			t.Errorf("%s: %v, want reason %q", tc.what, err, tc.reason)
		}
	}
	// An update that sends no name is named from the row.
	if err := guard(stored, "/srv/emu/x:/x"); err == nil || !strings.Contains(err.Error(), `the app "Steam"`) {
		t.Errorf("message %v does not name the stored app", err)
	}
	if err := guard(app, "/mnt/pool/games/x:/x"); !errors.Is(err, ErrMountOverlapsRoot) {
		t.Errorf("a mount under an alias: %v, want ErrMountOverlapsRoot", err)
	}
}

type countingQuerier struct {
	Querier
	sent []string
}

func (c *countingQuerier) Exec(ctx context.Context, sql string, args ...any) (pgconn.CommandTag, error) {
	c.sent = append(c.sent, sql)
	return c.Querier.Exec(ctx, sql, args...)
}

func (c *countingQuerier) Query(ctx context.Context, sql string, args ...any) (pgx.Rows, error) {
	c.sent = append(c.sent, sql)
	return c.Querier.Query(ctx, sql, args...)
}

func (c *countingQuerier) QueryRow(ctx context.Context, sql string, args ...any) pgx.Row {
	c.sent = append(c.sent, sql)
	return c.Querier.QueryRow(ctx, sql, args...)
}

// With no drive a mounts write takes the lock, reads library_drives once and is accepted,
// whatever it nests; scheduling's read of a host's names stays one statement. Red when
// GuardMounts loses its early return.
func TestNoDriveReadsNothingMore(t *testing.T) {
	t.Setenv("QUASAR_HOME_ROOT", "/data/homes")
	h := newHarness(t)
	ctx := context.Background()
	tx, err := h.pool.Begin(ctx)
	if err != nil {
		t.Fatal(err)
	}
	defer tx.Rollback(ctx) //nolint:errcheck
	q := &countingQuerier{Querier: tx}
	if err := GuardMounts(ctx, q, Declarer{Name: "New"}, []string{"/srv:/s", "/srv/roms/x:/x", "/data/homes:/h"}); err != nil {
		t.Errorf("with no drive: %v, want accepted", err)
	}
	if len(q.sent) != 2 {
		t.Errorf("with no drive GuardMounts sent %d statements, want the lock and one read: %q", len(q.sent), q.sent)
	}
	q.sent = nil
	if names, err := ReservedRoots(ctx, q, h.host); err != nil || len(names) != 0 || len(q.sent) != 1 {
		t.Errorf("reserved names of a host with no drive = %v, %v in %d statements, want none in one", names, err, len(q.sent))
	}
}

// An alias-adding PATCH against a scheduling transaction, which holds the host row, records its
// mount sources and share-locks the drive rows. The PATCH waits on the host holding no drive row,
// then sees the session. Red when Patch locks the drive before the host (the share lock below then
// closes a cycle, 40P01) or takes no host lock (it never waits, and stores an alias in use).
func TestAliasPatchTakesTheHostBeforeTheDrive(t *testing.T) {
	h := newHarness(t)
	id := h.declare("Games", "/mnt/games", "/mnt/library")
	ctx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
	defer cancel()
	sched, err := h.pool.Begin(ctx)
	if err != nil {
		t.Fatal(err)
	}
	defer sched.Rollback(context.Background()) //nolint:errcheck
	if _, err := sched.Exec(ctx, `SELECT 1 FROM hosts WHERE id = $1::uuid FOR UPDATE`, h.host); err != nil {
		t.Fatal(err)
	}
	patched := make(chan error, 1)
	go func() {
		_, err := h.store.Patch(ctx, "", id, Change{AddAliases: []string{"/mnt/pool/games"}})
		patched <- err
	}()
	for waiting := false; !waiting; time.Sleep(10 * time.Millisecond) {
		if err := h.pool.QueryRow(ctx, `SELECT EXISTS (SELECT 1 FROM pg_stat_activity
			WHERE datname = current_database() AND wait_event_type = 'Lock')`).Scan(&waiting); err != nil {
			t.Fatalf("the PATCH never waited on the host row: %v", err)
		}
	}
	if _, err := sched.Exec(ctx, `SELECT 1 FROM library_drives WHERE host_id = $1::uuid FOR SHARE`, h.host); err != nil {
		t.Fatalf("scheduling's drive rows beside a waiting PATCH: %v", err)
	}
	if _, err := sched.Exec(ctx, `INSERT INTO sessions (user_id, app_id, host_id, gpu_id, state, width, height, fps, bitrate_kbps, mount_sources)
		VALUES ($1::uuid, $2::uuid, $3::uuid, $4::uuid, 'assigned', 1280, 720, 60, 6000, '{/mnt/pool/games/roms}')`,
		h.userID, h.steam, h.host, h.gpu); err != nil {
		t.Fatal(err)
	}
	if err := sched.Commit(ctx); err != nil {
		t.Fatal(err)
	}
	var c ConflictError
	if err := <-patched; !errors.As(err, &c) || c.Reason != "in_use" {
		t.Fatalf("the PATCH after the launch it waited on: %v, want in_use", err)
	}
}

// Red when RecordRefused names the wrong drive, reads another host's or a freed name, or loses
// its hourly limit or the lock that makes the limit hold for two reports at once.
func TestRecordRefusedNamesTheDeclaringDrive(t *testing.T) {
	h := newHarness(t)
	ctx := context.Background()
	other := h.addHost("drive-host-2")
	id := h.declareAliased("Games", "/mnt/games", "/mnt/library", "/mnt/pool/games")
	old := h.declareAliased("Old", "/mnt/old", "/mnt/old", "/mnt/oldname")
	h.do("DELETE", drivesPath+"/"+old, h.admin, "")
	h.exec(`DELETE FROM admin_activity`)
	const sess = "33333333-3333-4333-8333-333333333333"
	record := func(host, path, reason string) {
		t.Helper()
		if err := RecordRefused(ctx, h.pool, host, sess, path, reason); err != nil {
			t.Fatalf("RecordRefused %s: %v", path, err)
		}
	}
	rows := func(what string, n int) []string {
		t.Helper()
		got := h.auditRows()
		if len(got) != n {
			t.Fatalf("%s: %d rows, want %d: %v", what, len(got), n, got)
		}
		return got
	}
	record(h.host, "/mnt/pool/games", "root_in_use")
	got := rows("an alias", 1)[0]
	for _, want := range []string{"library_drive.refused " + id + " ", `"name": "Games"`, `"host_id": "` + h.host + `"`,
		`"path": "/mnt/pool/games"`, `"is_alias": true`, `"reason": "root_in_use"`, `"session_id": "` + sess + `"`} {
		if !strings.Contains(got, want) {
			t.Errorf("row %s does not hold %s", got, want)
		}
	}
	var system bool
	if h.scan(&system, `SELECT actor_user_id IS NULL AND target_type = 'library_drive' FROM admin_activity`); !system {
		t.Error("the row names an actor, or its target is no drive")
	}
	record(h.host, "/mnt/pool/games", "root_in_use")
	rows("the same again", 1)
	record(h.host, "/mnt/pool/games", "overlaps_host_root")
	rows("another reason", 2)
	record(h.host, "/mnt/old", "root_in_use")
	if got := rows("a retired drive's root", 3)[2]; !strings.Contains(got, "library_drive.refused "+old) || !strings.Contains(got, `"is_alias": false`) {
		t.Errorf("row = %s, want the retired drive and is_alias false", got)
	}
	for _, path := range []string{"/mnt/pool/games/x", "/mnt/pool", "/mnt/games/", "/nowhere"} {
		record(h.host, path, "root_in_use")
	}
	record(other, "/mnt/games", "root_in_use")
	rows("paths that are no name of the host", 3)
	h.exec(`UPDATE admin_activity SET created_at = now() - interval '61 minutes'`)
	record(h.host, "/mnt/pool/games", "root_in_use")
	rows("an hour later", 4)

	h.exec(`DELETE FROM admin_activity`)
	errs := make(chan error, 8)
	for range cap(errs) {
		go func() { errs <- RecordRefused(ctx, h.pool, h.host, sess, "/mnt/games", "root_in_use") }()
	}
	for range cap(errs) {
		if err := <-errs; err != nil {
			t.Error(err)
		}
	}
	rows("eight at once", 1)
}
