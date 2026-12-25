package library

import (
	"bytes"
	"encoding/json"
	"os"
	"reflect"
	"strings"
	"testing"
)

func TestParseScanMount(t *testing.T) {
	maxPath := "/" + strings.Repeat("a", scanMaxPathBytes-1)
	overASCII := "/" + strings.Repeat("a", scanMaxPathBytes)
	// 2048 two-byte runes + '/' = 4097 bytes, under 4096 runes: verifies byte length, not rune count.
	overUTF8 := "/" + strings.Repeat("é", scanMaxPathBytes/2)

	valid := []struct {
		raw string
		src string
		dst string
	}{
		{"/mnt/games:/games", "/mnt/games", "/games"},
		{"/mnt/games:/games:ro", "/mnt/games", "/games"},
		{"/mnt/games:/games:rw,z", "/mnt/games", "/games"},
		{"/mnt/games:/games:", "/mnt/games", "/games"},
		{maxPath + ":" + maxPath + ":ro", maxPath, maxPath},
	}
	for _, tc := range valid {
		got, ok := parseScanMount(tc.raw)
		if !ok || got.Source != tc.src || got.Destination != tc.dst {
			t.Errorf("parseScanMount(%q) = (%+v, %v), want ({%q %q}, true)", tc.raw, got, ok, tc.src, tc.dst)
		}
	}

	invalid := []string{
		"",
		"/mnt/games",
		":/games",
		"/mnt/games:",
		"relative:/games",
		"/mnt/games:relative",
		"relative:relative",
		" /mnt/games:/games",
		"/mnt/games: /games",
		"/mnt/games:/games:ro:extra",
		"/mnt/games\x00:/games",
		"/mnt/games:/games\x00",
		"/mnt/games:/games\n",
		overASCII + ":/games",
		"/mnt/games:" + overASCII,
		overUTF8 + ":/games",
		"/mnt/games:" + overUTF8,
	}
	for _, raw := range invalid {
		if got, ok := parseScanMount(raw); ok {
			t.Errorf("parseScanMount(%q) = (%+v, true), want skipped", raw, got)
		}
	}
}

func TestExtractScanMountsOrderCapAndFiltering(t *testing.T) {
	// Preset first, then app; malformed/non-string entries skipped without consuming cap slots;
	// first 16 valid mounts kept and the rest dropped.
	preset := json.RawMessage(`[
		"not-a-mount",
		123,
		"rel:/dst",
		"/p/1:/p1:ro",
		"/p/2:/p2",
		"/p/3:/p3:rw",
		"/p/4:/p4",
		"/p/5:/p5",
		"/p/6:/p6",
		"/p/7:/p7",
		"/p/8:/p8",
		"/p/9:/p9",
		"/p/10:/p10"
	]`)
	app := json.RawMessage(`{"mounts":[
		null,
		"/a/bad:rel",
		"/a/1:/a1:ro",
		"/a/2:/a2",
		"/a/3:/a3",
		"/a/4:/a4",
		"/a/5:/a5",
		"/a/6:/a6",
		"/a/7:/a7",
		"/a/8:/a8"
	]}`)

	got := extractScanMounts(preset, app)
	if len(got) != scanMaxMounts {
		t.Fatalf("len(extractScanMounts) = %d, want %d", len(got), scanMaxMounts)
	}
	want := []ScanMount{
		{Source: "/p/1", Destination: "/p1"},
		{Source: "/p/2", Destination: "/p2"},
		{Source: "/p/3", Destination: "/p3"},
		{Source: "/p/4", Destination: "/p4"},
		{Source: "/p/5", Destination: "/p5"},
		{Source: "/p/6", Destination: "/p6"},
		{Source: "/p/7", Destination: "/p7"},
		{Source: "/p/8", Destination: "/p8"},
		{Source: "/p/9", Destination: "/p9"},
		{Source: "/p/10", Destination: "/p10"},
		{Source: "/a/1", Destination: "/a1"},
		{Source: "/a/2", Destination: "/a2"},
		{Source: "/a/3", Destination: "/a3"},
		{Source: "/a/4", Destination: "/a4"},
		{Source: "/a/5", Destination: "/a5"},
		{Source: "/a/6", Destination: "/a6"},
	}
	if !reflect.DeepEqual(got, want) {
		t.Errorf("extractScanMounts = %+v\nwant %+v", got, want)
	}

	// Empty or all-invalid yields nil so omitempty drops scan_mounts from the JSON wire.
	if got := extractScanMounts(nil, json.RawMessage(`{"mounts":["bad","rel:/x"]}`)); got != nil {
		t.Errorf("all-invalid mounts = %#v, want nil", got)
	}
	if got := extractScanMounts(json.RawMessage(`[]`), json.RawMessage(`{}`)); got != nil {
		t.Errorf("empty mounts = %#v, want nil", got)
	}
}

func TestScanTaskV115FixtureRoundTrip(t *testing.T) {
	raw, err := os.ReadFile("../../../testdata/library/scan-task-v115.json")
	must(t, err)

	var task PendingScan
	must(t, json.Unmarshal(raw, &task))
	if task.HomeContainerPath != "/home/quasar" {
		t.Errorf("home_container_path = %q, want /home/quasar", task.HomeContainerPath)
	}
	if len(task.ScanMounts) != 2 {
		t.Fatalf("len(scan_mounts) = %d, want 2", len(task.ScanMounts))
	}

	remarshaled, err := json.MarshalIndent(task, "", "  ")
	must(t, err)
	remarshaled = append(remarshaled, '\n')
	if !bytes.Equal(remarshaled, raw) {
		t.Errorf("round-trip mismatch:\ngot:\n%s\nwant:\n%s", remarshaled, raw)
	}
}

func TestOldShapeScanReportDecodes(t *testing.T) {
	raw := `{"scan_id":"11111111-2222-4333-8444-555555555555","ok":true,"entries":[{"external_id":"620","name":"Portal 2","install_dir":"Portal 2","size_on_disk":1234,"state_flags":4}]}`
	var rep ScanReport
	must(t, json.Unmarshal([]byte(raw), &rep))
	if rep.ScanID != "11111111-2222-4333-8444-555555555555" || !rep.OK || rep.Incomplete || len(rep.Entries) != 1 {
		t.Errorf("decoded old-shape report = %+v", rep)
	}
}
