package session

import (
	"context"
	"encoding/json"
	"io"
	"net/http"
	"net/http/httptest"
	"strconv"
	"strings"
	"testing"
	"time"

	"github.com/accreleus/quasar/control-plane/internal/auth"
)

// Amendment 121: control-api.md §attachment.

func triState(b *bool) string {
	if b == nil {
		return "null"
	}
	return strconv.FormatBool(*b)
}

// The contract's state table, row by row.
func TestDeriveAttachment(t *testing.T) {
	socket := lifecycleLocal{Attached: true, AttachedDevice: "dev"}
	none := lifecycleLocal{}
	for _, tc := range []struct {
		name  string
		s     Session
		local lifecycleLocal
		want  string
	}{
		{"pending", Session{State: StatePending}, socket, "false"},
		{"assigned with a socket", Session{State: StateAssigned}, socket, "true"},
		{"starting with a socket", Session{State: StateStarting}, socket, "true"},
		{"running with a socket", Session{State: StateRunning}, socket, "true"},
		{"running with no socket", Session{State: StateRunning}, none, "false"},
		{"webtransport, client fell back to a socket", Session{State: StateRunning, Transport: transportWebTransport}, socket, "true"},
		{"webtransport, no socket", Session{State: StateRunning, Transport: transportWebTransport}, none, "null"},
		{"webtransport, assigned, no socket", Session{State: StateAssigned, Transport: transportWebTransport}, none, "null"},
		{"webtransport, pending", Session{State: StatePending, Transport: transportWebTransport}, none, "false"},
		{"parked", Session{State: StateRunning, Kind: "parked"}, socket, "false"},
		{"parked webtransport", Session{State: StateRunning, Kind: "parked", Transport: transportWebTransport}, none, "false"},
		{"stopping, socket still closing", Session{State: StateStopping}, socket, "false"},
		{"stopping webtransport", Session{State: StateStopping, Transport: transportWebTransport}, none, "false"},
		{"stopped", Session{State: StateStopped}, socket, "false"},
		{"failed", Session{State: StateFailed}, socket, "false"},
	} {
		got := deriveAttachment(tc.s, tc.local)
		if triState(got.Attached) != tc.want {
			t.Errorf("%s: attached = %s, want %s", tc.name, triState(got.Attached), tc.want)
		}
		if got.ThisDevice != nil {
			t.Errorf("%s: this_device = %v before any caller was applied", tc.name, *got.ThisDevice)
		}
		if tc.want != "true" && got.device != "" {
			t.Errorf("%s: kept a device with attached = %s", tc.name, tc.want)
		}
	}
}

// this_device is a comparison only for the owner, and only when both sides have a binding.
func TestAttachmentForCaller(t *testing.T) {
	yes, no := true, false
	for _, tc := range []struct {
		name                         string
		attached                     *bool
		device, caller, callerDevice string
		want                         string
	}{
		{"owner on the attached device", &yes, "dev-a", "owner", "dev-a", "true"},
		{"owner, same device id in another case", &yes, "DEV-A", "owner", "dev-a", "true"},
		{"owner on another device", &yes, "dev-a", "owner", "dev-b", "false"},
		{"owner with no device binding", &yes, "dev-a", "owner", "", "null"},
		{"attached token had no device binding", &yes, "", "owner", "dev-b", "null"},
		{"neither side bound", &yes, "", "owner", "", "null"},
		{"admin reading another user's session", &yes, "dev-a", "admin", "dev-z", "null"},
		{"admin whose device id equals the attached one", &yes, "dev-a", "admin", "dev-a", "null"},
		{"nobody attached", &no, "", "owner", "dev-a", "null"},
		{"unknown (webtransport)", nil, "", "owner", "dev-a", "null"},
		{"no caller", &yes, "dev-a", "", "", "null"},
	} {
		a := attachmentResp{Attached: tc.attached, device: tc.device}
		a.forCaller(tc.caller, tc.callerDevice, "owner")
		if triState(a.ThisDevice) != tc.want {
			t.Errorf("%s: this_device = %s, want %s", tc.name, triState(a.ThisDevice), tc.want)
		}
	}
}

// attached follows the relay's current socket through attach, takeover, a host
// disconnect, a restart and the session's end; each change is a new revision.
func TestAttachmentFollowsTheSocket(t *testing.T) {
	store, coord, h, _, s := lifecycleFixture(t)
	ctx := context.Background()
	sess := runningSession(t, store, s)
	current := func() bool { return true }
	read := func(what, wantAttached, wantDevice string) lifecycleResp {
		t.Helper()
		got := served(t, h, sess.ID)
		if triState(got.Attachment.Attached) != wantAttached || got.Attachment.device != wantDevice {
			t.Fatalf("%s: attached = %s device %q, want %s %q", what,
				triState(got.Attachment.Attached), got.Attachment.device, wantAttached, wantDevice)
		}
		return got
	}

	before := read("no client yet", "false", "")
	detachA := coord.ClientAttached(sess.ID, "dev-a", current)
	a := read("first socket", "true", "dev-a")
	if a.Revision <= before.Revision {
		t.Fatalf("attach kept revision %d (was %d)", a.Revision, before.Revision)
	}

	// Takeover: the later socket is current at once, and the displaced one closing changes nothing.
	detachB := coord.ClientAttached(sess.ID, "dev-b", current)
	b := read("takeover", "true", "dev-b")
	if b.Revision <= a.Revision {
		t.Fatalf("takeover kept revision %d (was %d)", b.Revision, a.Revision)
	}
	detachA()
	if got := read("displaced socket closed", "true", "dev-b"); got.Revision != b.Revision {
		t.Fatalf("a displaced socket's close moved the revision %d -> %d", b.Revision, got.Revision)
	}

	// A socket the relay no longer holds when it reports in records nothing.
	detachLate := coord.ClientAttached(sess.ID, "dev-late", func() bool { return false })
	read("late loser of a register race", "true", "dev-b")
	detachLate()
	read("late loser closed", "true", "dev-b")

	// The host agent's connection is not the client's socket.
	coord.AgentReconnected(ctx, s.hostID)
	coord.HostDisconnected(ctx, s.hostID)
	held := read("host agent disconnected", "true", "dev-b")
	if held.Reconnectable.Signaling {
		t.Fatalf("the agent still reads connected: %+v", held.Reconnectable)
	}

	// A new process holds no socket.
	restarted := &Handler{store: store, coord: newTestCoordinator(t, store, newFakeDispatcher(true), testLogger())}
	if got := served(t, restarted, sess.ID); triState(got.Attachment.Attached) != "false" {
		t.Fatalf("after a restart: attached = %s, want false", triState(got.Attachment.Attached))
	}

	detachB()
	if got := read("socket closed", "false", ""); got.Revision <= held.Revision {
		t.Fatalf("detach kept revision %d (was %d)", got.Revision, held.Revision)
	}

	// Stopping and ended read false while a socket is still closing.
	detachC := coord.ClientAttached(sess.ID, "dev-a", current)
	defer detachC()
	read("re-attached", "true", "dev-a")
	if _, err := store.Transition(ctx, sess.ID, StateStopping, nil, nil); err != nil {
		t.Fatalf("-> stopping: %v", err)
	}
	read("stopping", "false", "")
	if _, err := store.Transition(ctx, sess.ID, StateStopped, nil, nil); err != nil {
		t.Fatalf("-> stopped: %v", err)
	}
	read("stopped", "false", "")
}

// A signaling token remembers the device that minted it; a deleted device reads as none.
func TestSignalingTokenCarriesItsDevice(t *testing.T) {
	pool := testDB(t)
	store := NewStore(pool)
	s := seed(t, pool, 4)
	ctx := context.Background()
	var device string
	must(t, pool.QueryRow(ctx, `INSERT INTO user_devices (user_id, device_key) VALUES ($1::uuid, 'k-1867')
		RETURNING id::text`, s.userID).Scan(&device))

	// The launch's own token.
	p := launchParams(s)
	p.DeviceID = device
	launchTok, err := newSignalingToken(time.Now())
	must(t, err)
	p.TokenHash, p.TokenExpires = launchTok.Hash, launchTok.ExpiresAt
	sess, err := store.ScheduleAndCreate(ctx, p)
	must(t, err)
	if _, got, err := store.ConsumeSignalingToken(ctx, launchTok.Plaintext); err != nil || got != device {
		t.Fatalf("launch token: device %q err %v, want %q", got, err, device)
	}

	for _, tc := range []struct{ name, mintAs, want string }{
		{"bound caller", device, device},
		{"unbound caller", "", ""},
		{"malformed binding", "not-a-uuid", ""},
		{"a device that no longer exists", "00000000-0000-4000-8000-000000000000", ""},
	} {
		tok, err := store.MintSignalingToken(ctx, sess.ID, tc.mintAs)
		if err != nil {
			t.Fatalf("%s: mint: %v", tc.name, err)
		}
		if _, got, err := store.ConsumeSignalingToken(ctx, tok.Plaintext); err != nil || got != tc.want {
			t.Fatalf("%s: device %q err %v, want %q", tc.name, got, err, tc.want)
		}
	}

	// Deleted between the mint and the attach.
	tok, err := store.MintSignalingToken(ctx, sess.ID, device)
	must(t, err)
	_, err = pool.Exec(ctx, `DELETE FROM user_devices WHERE id = $1::uuid`, device)
	must(t, err)
	if _, got, err := store.ConsumeSignalingToken(ctx, tok.Plaintext); err != nil || got != "" {
		t.Fatalf("token of a deleted device: device %q err %v, want none", got, err)
	}
}

// Every caller gets its own this_device, and no session read carries a device's id, key,
// name or user agent, for the owner or for an admin.
func TestAttachmentNeverServesADeviceIdentity(t *testing.T) {
	pool := testDB(t)
	ctx := t.Context()
	store := NewStore(pool)
	s := seed(t, pool, 4)
	authSvc, err := auth.NewService(pool, auth.DefaultParams(), time.Hour)
	must(t, err)
	_, owner := registerUser(t, ctx, authSvc, "att@test.local", "attuser")
	_, admin := registerUser(t, ctx, authSvc, "attadmin@test.local", "attadmin")
	_, err = pool.Exec(ctx, `UPDATE users SET role = 'admin' WHERE id = $1::uuid`, admin)
	must(t, err)
	login := func(email, userAgent, deviceKey string) string {
		t.Helper()
		tok, err := authSvc.LoginWithDevice(ctx, email, "password12345", userAgent, deviceKey)
		if err != nil {
			t.Fatalf("login %s on %s: %v", email, deviceKey, err)
		}
		return tok.Plaintext
	}
	tokA := login("att@test.local", "AlphaAgent/1", "key-alpha-1867")
	tokB := login("att@test.local", "BetaAgent/1", "key-beta-1867")
	unbound, err := authSvc.Login(ctx, "att@test.local", "password12345", "GammaAgent/1")
	must(t, err)
	tokAdmin := login("attadmin@test.local", "AdminAgent/1", "key-admin-1867")
	deviceOf := func(userID, key string) string {
		t.Helper()
		var id string
		must(t, pool.QueryRow(ctx, `SELECT id::text FROM user_devices WHERE user_id = $1::uuid AND device_key = $2`,
			userID, key).Scan(&id))
		return id
	}
	devA, devB, devAdmin := deviceOf(owner, "key-alpha-1867"), deviceOf(owner, "key-beta-1867"), deviceOf(admin, "key-admin-1867")
	_, err = pool.Exec(ctx, `UPDATE user_devices SET name = 'Beta Living Room' WHERE id = $1::uuid`, devB)
	must(t, err)

	s.userID = owner
	sess := runningSession(t, store, s)
	coord := newTestCoordinator(t, store, newFakeDispatcher(true), testLogger())
	authHandler := auth.NewHandler(authSvc)
	mux := http.NewServeMux()
	NewHandler(coord, store).Register(mux, authHandler.RequireAuth, authHandler.RequireAdmin)
	srv := httptest.NewServer(mux)
	t.Cleanup(srv.Close)
	do := func(method, path, bearer string) (int, string) {
		t.Helper()
		req, err := http.NewRequestWithContext(ctx, method, srv.URL+path, nil)
		must(t, err)
		req.Header.Set("Authorization", "Bearer "+bearer)
		resp, err := srv.Client().Do(req)
		must(t, err)
		defer resp.Body.Close()
		body, err := io.ReadAll(resp.Body)
		must(t, err)
		return resp.StatusCode, string(body)
	}

	// Device B mints over HTTP and its socket attaches.
	code, body := do(http.MethodPost, "/v1/sessions/"+sess.ID+"/signaling-token", tokB)
	if code != http.StatusCreated {
		t.Fatalf("mint as device B: %d %s", code, body)
	}
	var minted struct {
		Signaling struct{ Token string }
	}
	must(t, json.Unmarshal([]byte(body), &minted))
	_, attachedDevice, err := store.ConsumeSignalingToken(ctx, minted.Signaling.Token)
	must(t, err)
	if attachedDevice != devB {
		t.Fatalf("the token minted by device B carries %q, want %q", attachedDevice, devB)
	}
	defer coord.ClientAttached(sess.ID, attachedDevice, func() bool { return true })()

	identities := []string{devA, devB, devAdmin, "key-alpha-1867", "key-beta-1867", "key-admin-1867",
		"AlphaAgent", "BetaAgent", "GammaAgent", "AdminAgent", "Beta Living Room"}
	const ownSessions, adminSessions = "/v1/sessions", "/v1/admin/sessions"
	for _, tc := range []struct {
		who, bearer, want string
		paths             []string
	}{
		{"the attached device", tokB, `"attachment":{"attached":true,"this_device":true}`, []string{"/v1/sessions/" + sess.ID, ownSessions}},
		{"the owner's other device", tokA, `"attachment":{"attached":true,"this_device":false}`, []string{"/v1/sessions/" + sess.ID, ownSessions}},
		{"the owner with no device binding", unbound.Plaintext, `"attachment":{"attached":true,"this_device":null}`, []string{"/v1/sessions/" + sess.ID, ownSessions}},
		{"an admin", tokAdmin, `"attachment":{"attached":true,"this_device":null}`, []string{"/v1/sessions/" + sess.ID, adminSessions}},
	} {
		for _, path := range tc.paths {
			code, body := do(http.MethodGet, path, tc.bearer)
			if code != http.StatusOK {
				t.Fatalf("%s GET %s: %d %s", tc.who, path, code, body)
			}
			if !strings.Contains(body, tc.want) {
				t.Errorf("%s GET %s: want %s in %s", tc.who, path, tc.want, body)
			}
			for _, identity := range identities {
				if strings.Contains(body, identity) {
					t.Errorf("%s GET %s: the body carries a device identity %q: %s", tc.who, path, identity, body)
				}
			}
		}
	}
}
