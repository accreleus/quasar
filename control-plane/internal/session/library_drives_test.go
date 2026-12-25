package session

import (
	"encoding/json"
	"slices"
	"testing"

	"github.com/accreleus/quasar/control-plane/internal/agentws"
)

const (
	testDriveID  = "0b0e3f0a-6d0f-4a52-9d3c-3d1f4f6f0a01"
	testFolderID = "0b0e3f0a-6d0f-4a52-9d3c-3d1f4f6f0a02"
)

func testDrive() agentws.LibraryDriveBind {
	return agentws.LibraryDriveBind{ID: testDriveID, HostPath: "/mnt/games", Folder: testFolderID, ContainerPath: "/games"}
}

// A stored set is read back whole or not at all. Red when decodeDriveSet returns the entries
// it could read: a session would then be sent fewer drives than were recorded.
func TestDecodeDriveSet(t *testing.T) {
	one, _ := json.Marshal([]agentws.LibraryDriveBind{testDrive()})
	five, _ := json.Marshal(slices.Repeat([]agentws.LibraryDriveBind{testDrive()}, 5))
	noFolder := testDrive()
	noFolder.Folder = ""
	incomplete, _ := json.Marshal([]agentws.LibraryDriveBind{testDrive(), noFolder})
	for _, tc := range []struct {
		name    string
		raw     string
		want    int
		wantErr bool
	}{
		{"SQL NULL", "", 0, false},
		{"JSON null", "null", 0, false},
		{"one drive", string(one), 1, false},
		{"an empty array is never stored", "[]", 0, true},
		{"more than four", string(five), 0, true},
		{"one incomplete entry spoils the set", string(incomplete), 0, true},
		{"not an array", `{"id":"x"}`, 0, true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			set, err := decodeDriveSet([]byte(tc.raw))
			if (err != nil) != tc.wantErr || len(set) != tc.want {
				t.Errorf("decodeDriveSet = %+v, %v; want %d entries, error %v", set, err, tc.want, tc.wantErr)
			}
		})
	}
}

// Only the drive id and an enumerated reason are repeated from an agent's report. Red when
// driveFailureText echoes an agent's free text, which can carry a host path.
func TestDriveFailureText(t *testing.T) {
	set := []agentws.LibraryDriveBind{testDrive()}
	named := "Library drive " + testDriveID + " is not available (root_unsafe)."
	for _, tc := range []struct{ name, payload, want string }{
		{"a drive of the set and a listed reason", `{"id":"` + testDriveID + `","reason":"root_unsafe"}`, named},
		{"a reason outside the list", `{"id":"` + testDriveID + `","reason":"/mnt/games: permission denied"}`, driveUnreadableText},
		{"a drive outside the set", `{"id":"` + testFolderID + `","reason":"root_unsafe"}`, driveUnreadableText},
		{"absent", ``, driveUnreadableText},
		{"malformed", `"root_unsafe"`, driveUnreadableText},
	} {
		t.Run(tc.name, func(t *testing.T) {
			if got := driveFailureText(set, json.RawMessage(tc.payload)); got != tc.want {
				t.Errorf("driveFailureText = %q, want %q", got, tc.want)
			}
		})
	}
}

// Red when a session with no drive that waited on a withheld command is given a drive code.
func TestDriveWithheldCode(t *testing.T) {
	if got := driveWithheldCode(nil); got != "" {
		t.Errorf("no set: code %q, want none", got)
	}
	if got := driveWithheldCode([]agentws.LibraryDriveBind{testDrive()}); got != failureDriveUnsupported {
		t.Errorf("a set: code %q, want %q", got, failureDriveUnsupported)
	}
}

// Red when steamData prefers the session's own home over the Steam app it shares.
func TestSteamData(t *testing.T) {
	for _, tc := range []struct {
		name, home, shared string
		family             bool
		want               string
	}{
		{"Steam family", "steam", "", true, "steam"},
		{"sharing desktop", "desktop", "steam", false, "steam"},
		{"neither", "desktop", "", false, ""},
	} {
		if got := steamData(tc.home, tc.shared, tc.family); got != tc.want {
			t.Errorf("%s: steamData = %q, want %q", tc.name, got, tc.want)
		}
	}
}

// Red when mergeSources returns nil for no sources: mount_sources would then be stored NULL,
// which overlaps every path and refuses every drive declared on the host.
func TestMergeSources(t *testing.T) {
	if got := mergeSources(nil, nil); got == nil || len(got) != 0 {
		t.Errorf("mergeSources(nil, nil) = %#v, want an empty non-nil slice", got)
	}
	got := mergeSources([]string{"/srv/b", "/srv/a"}, []string{"/srv/a", "/srv/c"})
	if !slices.Equal(got, []string{"/srv/a", "/srv/b", "/srv/c"}) {
		t.Errorf("mergeSources = %v, want the sorted union", got)
	}
}
