package settings

import (
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"regexp"
	"strings"
	"testing"
)

func TestZoneOptions(t *testing.T) {
	tab := filepath.Join(t.TempDir(), "zone.tab")
	content := "# comment\nGB\t+513030\tEurope/London\nXX\t+0\tNot/AZone\nJP\t+353916\tAsia/Tokyo\tnote\n"
	if err := os.WriteFile(tab, []byte(content), 0o600); err != nil {
		t.Fatal(err)
	}
	var got []string
	for _, o := range zoneOptions(tab) {
		got = append(got, o.Value)
	}
	want, _ := json.Marshal([]string{"Asia/Tokyo", "Europe/London", "UTC"})
	if have, _ := json.Marshal(got); string(have) != string(want) {
		t.Fatalf("zones = %s, want %s", have, want)
	}
	if zoneOptions(filepath.Join(t.TempDir(), "absent")) != nil {
		t.Fatal("no zone.tab must give no options")
	}
}

// The limits are the contract's (openapi.yaml SettingsDescriptor).
func TestDescriptorShape(t *testing.T) {
	zones := zoneOptions(zoneTab)
	if len(zones) < 100 || len(zones) > 1000 {
		t.Fatalf("%d zone options from %s", len(zones), zoneTab)
	}
	d := buildDescriptor(zones)
	idShape := regexp.MustCompile(`^[a-z0-9][a-z0-9_.-]{0,63}$`)
	var ids []string
	for _, g := range d.Groups {
		if !idShape.MatchString(g.ID) || g.Title == "" || len(g.Title) > 64 || len(g.Description) > 280 || len(g.Fields) == 0 {
			t.Errorf("group %q breaks the contract limits", g.ID)
		}
		for _, f := range g.Fields {
			ids = append(ids, f.ID)
			if f.Resource != "region_input" || !idShape.MatchString(f.ID) || f.Label == "" || len(f.Label) > 64 || len(f.Help) > 280 {
				t.Errorf("field %q breaks the contract limits", f.ID)
			}
			c := f.Constraints
			if f.Kind == "number" && (c == nil || c.Min == nil || c.Max == nil) {
				t.Errorf("number field %q needs min and max", f.ID)
			}
			if f.Kind == "choice" && len(f.Options) == 0 && (c == nil || c.Pattern == "") {
				t.Errorf("choice field %q needs options or a pattern", f.ID)
			}
		}
	}
	want := []string{"region.timezone", "region.language", "region.region_format", "input.match_cursor",
		"input.mouse_sensitivity", "input.raw_mouse", "input.flip_scroll", "input.nintendo_layout"}
	have, _ := json.Marshal(ids)
	if w, _ := json.Marshal(want); string(have) != string(w) {
		t.Errorf("field ids = %s, want %s", have, w)
	}
	for _, o := range d.Groups[1].Fields[0].Options {
		if !ValidMatchCursor(o.Value) {
			t.Errorf("match_cursor offers %q, which the typed route refuses", o.Value)
		}
	}
	if d.Revision == "" || len(d.Revision) > 64 || d.Revision != buildDescriptor(zones).Revision {
		t.Errorf("revision %q must be stable", d.Revision)
	}
	if d.Revision == buildDescriptor(zones[1:]).Revision {
		t.Error("revision must change with the content")
	}
}

func TestDescriptorResponse(t *testing.T) {
	w := httptest.NewRecorder()
	handleDescriptor(w, httptest.NewRequest(http.MethodGet, "/v1/settings/descriptor", nil))
	if w.Code != http.StatusOK || w.Header().Get("Cache-Control") != "no-store" {
		t.Fatalf("status %d, Cache-Control %q", w.Code, w.Header().Get("Cache-Control"))
	}
	var d descriptor
	if err := json.Unmarshal(w.Body.Bytes(), &d); err != nil || len(d.Groups) != 2 {
		t.Fatalf("body %s: %v", w.Body.String(), err)
	}
}

// Dev and prod control-plane images must both ship /usr/share/zoneinfo/zone.tab
// so the descriptor's timezone options agree across builds.
func TestDevControlDockerfileInstallsTZData(t *testing.T) {
	raw, err := os.ReadFile(filepath.Join("..", "..", "..", "deploy", "Dockerfile.control"))
	if err != nil {
		t.Fatalf("read deploy/Dockerfile.control: %v", err)
	}
	if !strings.Contains(string(raw), "tzdata") {
		t.Fatal("deploy/Dockerfile.control does not install tzdata")
	}
}
