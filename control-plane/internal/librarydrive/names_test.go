package librarydrive

import (
	"errors"
	"fmt"
	"strings"
	"testing"
)

// A source is read-write unless its options hold the token ro. Red when declaredSources looks
// for "ro" as a substring, or stops cleaning the path.
func TestDeclaredSources(t *testing.T) {
	for _, tc := range []struct {
		mount, path string
		rw          bool
	}{
		{"/srv/a:/a", "/srv/a", true},
		{"/srv/a:/a:ro", "/srv/a", false},
		{"/srv/a:/a:rprivate,ro", "/srv/a", false},
		{"/srv/a:/a:rw", "/srv/a", true},
		{"/srv/a:/a:rprivate", "/srv/a", true},
		{"/srv//a/./:/a:ro", "/srv/a", false},
	} {
		got := declaredSources(Declarer{}, []string{tc.mount})
		if len(got) != 1 || got[0].path != tc.path || got[0].rw != tc.rw {
			t.Errorf("%q = %+v, want %s rw=%v", tc.mount, got, tc.path, tc.rw)
		}
	}
	if got := declaredSources(Declarer{}, []string{"vol:/a", "/srv/a"}); len(got) != 0 {
		t.Errorf("a named volume and an entry with no destination = %+v, want none", got)
	}
}

// The two rules between declared mounts (control-api.md §Library drives, "Which names are
// compared"). Red when judgeDeclared drops an arm, judges a pair or source of rest alone, refuses
// equal paths, or compares by string prefix.
func TestJudgeDeclared(t *testing.T) {
	app, preset := Declarer{Name: "Emu"}, Declarer{Preset: true, Name: "Shared"}
	const homes = "/srv/homes"
	for _, tc := range []struct {
		what, reason string
		set, rest    []string
	}{
		{"nothing nested", "", []string{"/srv/a:/a"}, []string{"/srv/b:/b"}},
		{"under another's read-write source", "mount_under_mount", []string{"/srv/a/x:/x:ro"}, []string{"/srv/a:/a"}},
		{"over another's source, read-write", "mount_under_mount", []string{"/srv/a:/a"}, []string{"/srv/a/x:/x:ro"}},
		{"nested in one write", "mount_under_mount", []string{"/srv/a:/a", "/srv/a/x:/x"}, nil},
		{"under a read-only source", "", []string{"/srv/a/x:/x"}, []string{"/srv/a:/a:ro"}},
		{"over another's source, read-only", "", []string{"/srv/a:/a:ro"}, []string{"/srv/a/x:/x"}},
		{"equal, both read-write", "", []string{"/srv/a:/a"}, []string{"/srv/a:/b"}},
		{"a name that only starts the same", "", []string{"/srv/ab:/a"}, []string{"/srv/a:/b"}},
		{"nested, but in neither entry it sets", "", []string{"/srv/c:/c"}, []string{"/srv/a:/a", "/srv/a/x:/x"}},
		{"at a homes root, read-only", "mount_overlaps_homes", []string{"/srv/homes:/h:ro"}, nil},
		{"under a homes root, read-only", "mount_overlaps_homes", []string{"/srv/homes/u:/h:ro"}, nil},
		{"over a homes root, read-write", "mount_overlaps_homes", []string{"/srv:/s"}, nil},
		{"over a homes root, read-only", "", []string{"/srv:/s:ro"}, nil},
		{"beside a homes root", "", []string{"/srv/homes2:/h"}, nil},
		{"at a homes root, but not one it sets", "", []string{"/srv/a:/a"}, []string{"/srv/homes:/h"}},
		{"both rules: the contract's order", "mount_under_mount", []string{"/srv/homes:/h", "/srv/homes/u:/u"}, nil},
	} {
		err := judgeDeclared(declaredSources(app, tc.set), declaredSources(preset, tc.rest), []homesRoot{{host: "gpu-1", path: homes}})
		var c ConflictError
		if tc.reason == "" && err != nil || tc.reason != "" && (!errors.As(err, &c) || c.Reason != tc.reason) {
			t.Errorf("%s: %v, want reason %q", tc.what, err, tc.reason)
		}
	}
	err := judgeDeclared(declaredSources(app, []string{"/srv/homes:/h"}), nil, []homesRoot{{host: "gpu-1", path: homes}})
	if err == nil || !strings.Contains(err.Error(), `/srv/homes of host "gpu-1"`) {
		t.Errorf("message %v does not name the host", err)
	}
	err = judgeDeclared(declaredSources(app, []string{"/srv/a/x:/x"}), declaredSources(preset, []string{"/srv/a:/a"}), nil)
	for _, want := range []string{`the app "Emu"`, `the runtime preset "Shared"`, "/srv/a/x", "under /srv/a,"} {
		if err == nil || !strings.Contains(err.Error(), want) {
			t.Errorf("message %v does not hold %q", err, want)
		}
	}
}

// Red when validAliases drops the length, the duplicate or a path rule.
func TestValidAliases(t *testing.T) {
	many := make([]string, 64)
	for i := range many {
		many[i] = fmt.Sprintf("/mnt/d%d", i)
	}
	for _, tc := range []struct {
		what    string
		aliases []string
		ok      bool
	}{
		{"none", nil, true},
		{"63", many[:63], true},
		{"64", many, false},
		{"one twice", []string{"/mnt/a", "/mnt/b", "/mnt/a"}, false},
		{"relative", []string{"mnt/a"}, false},
		{"a trailing slash", []string{"/mnt/a/"}, false},
		{"a colon", []string{"/mnt/a:b"}, false},
		{"a denied tree", []string{"/etc/games"}, false},
		{"over a runtime socket", []string{"/var"}, false},
	} {
		if err := validAliases("aliases", tc.aliases); (err == nil) != tc.ok {
			t.Errorf("%s: %v, want ok=%v", tc.what, err, tc.ok)
		}
	}
}
