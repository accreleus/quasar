package librarydrive

import (
	"slices"
	"strings"
	"testing"

	"github.com/accreleus/quasar/control-plane/internal/agentws"
)

// Path rules 1, 2, 4 and 5. Red when ValidHostPath drops any one check.
func TestValidHostPath(t *testing.T) {
	for _, tc := range []struct {
		path string
		ok   bool
	}{
		{"/mnt/games", true},
		{"/mnt/games/steam library", true},
		{"/mnt/a.b_c-d", true},
		{"mnt/games", false},   // rule 1: absolute
		{"/", false},           // rule 1: not the root
		{"/mnt/games/", false}, // rule 1: no trailing slash
		{"/mnt//games", false}, // rule 1: no empty component
		{"/mnt/./games", false},
		{"/mnt/../games", false},
		{"/" + strings.Repeat("a", 1024), false}, // rule 1: 1024 bytes
		{"/mnt/a:b", false},                      // rule 2
		{"/mnt/a,b", false},
		{`/mnt/a\b`, false},
		{"/mnt/a\nb", false},
		{"/mnt/a\x7fb", false},
		{"/proc/self", false}, // rule 4: a denied root
		{"/var", false},       // rule 5: contains a runtime socket
		{"/var/run/docker.sock", false},
	} {
		if err := ValidHostPath(tc.path); (err == nil) != tc.ok {
			t.Errorf("ValidHostPath(%q) = %v, want ok=%v", tc.path, err, tc.ok)
		}
	}
}

// Path rules 1, 3 and 6. Red when the grammar or the reserved-tree list is loosened.
func TestValidContainerPath(t *testing.T) {
	for _, tc := range []struct {
		path string
		ok   bool
	}{
		{"/mnt/library", true},
		{"/games", true},
		{"/opt/games", true},
		{"/mnt/lib rary", false}, // rule 3: the grammar
		{"/mnt/lib\"rary", false},
		{"/mnt/library/", false},
		{"/", false},
		{"/etc", false}, // rule 6
		{"/etc/steam", false},
		{"/opt/quasar", false},
		{"/opt/quasar/x", false},
		{"/opt", false}, // contains /opt/quasar
		{"/host-usr/lib", false},
		{"/run/user", false},
	} {
		if err := ValidContainerPath(tc.path); (err == nil) != tc.ok {
			t.Errorf("ValidContainerPath(%q) = %v, want ok=%v", tc.path, err, tc.ok)
		}
	}
}

// The name rule: never trimmed. Red when ValidName trims or counts bytes.
func TestValidName(t *testing.T) {
	for _, tc := range []struct {
		name string
		ok   bool
	}{
		{"Games", true},
		{"Fast disk 2", true},
		{strings.Repeat("é", 64), true}, // 64 scalar values, 128 bytes
		{strings.Repeat("a", 65), false},
		{"", false},
		{" Games", false},
		{"Games ", false},
		{"Games\u00a0", false},
		{"\u3000Games", false},
		{"Ga\tmes", false},
		{"Ga\u0085mes", false},
		{"\xff", false},
	} {
		if err := ValidName(tc.name); (err == nil) != tc.ok {
			t.Errorf("ValidName(%q) = %v, want ok=%v", tc.name, err, tc.ok)
		}
	}
}

// "Equal to, containing or under", by whole components.
func TestOverlaps(t *testing.T) {
	for _, tc := range []struct {
		a, b string
		want bool
	}{
		{"/mnt/a", "/mnt/a", true},
		{"/mnt/a", "/mnt/a/b", true},
		{"/mnt/a/b", "/mnt/a", true},
		{"/mnt/a", "/mnt/ab", false},
		{"/mnt/a", "/mnt/b", false},
		{"/", "/mnt/a", true},
	} {
		if got := Overlaps(tc.a, tc.b); got != tc.want {
			t.Errorf("Overlaps(%q, %q) = %v, want %v", tc.a, tc.b, got, tc.want)
		}
	}
}

// A declared source is compared after the mount policy's cleaning, so every accepted spelling
// compares as the path it names; a named volume has no host path.
func TestMountSourcesAndDests(t *testing.T) {
	mounts := []string{"/mnt//games/:/games:ro", "/mnt/./saves:/saves", "steam-vol:/data", "/mnt/games:/other", "bad"}
	if got, want := MountSources(mounts), []string{"/mnt/games", "/mnt/saves"}; !slices.Equal(got, want) {
		t.Errorf("MountSources = %v, want %v", got, want)
	}
	if got, want := MountDests(mounts), []string{"/data", "/games", "/other", "/saves"}; !slices.Equal(got, want) {
		t.Errorf("MountDests = %v, want %v", got, want)
	}
	if got := MountSources(nil); got == nil || len(got) != 0 {
		t.Errorf("MountSources(nil) = %#v, want an empty non-nil list", got)
	}
	if got := SpecMounts([]byte(`{"mounts":["/a:/b", 7, {"x":1}]}`)); !slices.Equal(got, []string{"/a:/b"}) {
		t.Errorf("SpecMounts = %v", got)
	}
	// Red when SpecMounts decodes into a struct: Go then takes the last key that matches
	// without case, and the mount under the exact key is never checked against a root.
	if got := MountSources(SpecMounts([]byte(`{"mounts":["/a:/b"],"Mounts":[]}`))); !slices.Equal(got, []string{"/a"}) {
		t.Errorf("SpecMounts with a second key in another case = %v, want the exact key's mount kept", got)
	}
}

// Sets are compared by drive id and folder; created and the paths take no part, and a drive
// with no folder record (Folder "") equals nothing. Red when SameSet compares ids alone.
func TestSameSet(t *testing.T) {
	bind := func(id, folder string, created bool) agentws.LibraryDriveBind {
		return agentws.LibraryDriveBind{ID: id, Folder: folder, Created: created, HostPath: "/h/" + id, ContainerPath: "/c/" + id}
	}
	a := []agentws.LibraryDriveBind{bind("d1", "f1", true), bind("d2", "f2", true)}
	for _, tc := range []struct {
		name string
		b    []agentws.LibraryDriveBind
		want bool
	}{
		{"same, other order and created", []agentws.LibraryDriveBind{bind("d2", "f2", false), bind("d1", "f1", false)}, true},
		{"another folder", []agentws.LibraryDriveBind{bind("d1", "f1", true), bind("d2", "f9", true)}, false},
		{"no folder record", []agentws.LibraryDriveBind{bind("d1", "f1", true), bind("d2", "", false)}, false},
		{"another drive", []agentws.LibraryDriveBind{bind("d1", "f1", true), bind("d3", "f2", true)}, false},
		{"fewer", []agentws.LibraryDriveBind{bind("d1", "f1", true)}, false},
	} {
		if got := SameSet(a, tc.b); got != tc.want {
			t.Errorf("%s: SameSet = %v, want %v", tc.name, got, tc.want)
		}
	}
	if !SameSet(nil, nil) {
		t.Error("two empty sets must be equal")
	}
}
