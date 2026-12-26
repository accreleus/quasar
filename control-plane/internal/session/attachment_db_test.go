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

	"github.com/accreleus/quasar/control-plane/internal/agentws"
	"github.com/accreleus/quasar/control-plane/internal/auth"
)

// Amendment 121: control-api.md §attachment, agent-api.md §media_client.

func triState(b *bool) string {
	if b == nil {
		return "null"
	}
	return strconv.FormatBool(*b)
}

// The contract's state table, row by row.
func TestDeriveAttachment(t *testing.T) {
	t.Parallel()
	socket := lifecycleLocal{Attached: true, AttachedDevice: "dev"}
	none := lifecycleLocal{}
	reporting := lifecycleLocal{ClientKnown: true}
	reported := lifecycleLocal{Attached: true, AttachedDevice: "dev", ClientKnown: true}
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
		{"webtransport, the host reported no client", Session{State: StateRunning, Transport: transportWebTransport}, reporting, "false"},
		{"webtransport, assigned, the host reported no client", Session{State: StateAssigned, Transport: transportWebTransport}, reporting, "false"},
		{"webtransport, the host reported a client", Session{State: StateRunning, Transport: transportWebTransport}, reported, "true"},
		{"webtransport, stopping, the host reported a client", Session{State: StateStopping, Transport: transportWebTransport}, reported, "false"},
		{"webtransport, parked, the host reported a client", Session{State: StateRunning, Kind: "parked", Transport: transportWebTransport}, reported, "false"},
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
	t.Parallel()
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

// fakeRelay holds one session's current socket, as agentws.RelayBus does.
type fakeRelay struct {
	coord     *Coordinator
	sessionID string
	held      string
	n         int
}

func (r *fakeRelay) current() string { return r.held }

// register makes a new socket current without recording it; the returned id names it.
func (r *fakeRelay) register() string {
	r.n++
	r.held = "socket-" + strconv.Itoa(r.n)
	return r.held
}

// unregister drops id, as RelayBus.Unregister: a no-op for a displaced socket.
func (r *fakeRelay) unregister(id string) {
	if r.held == id {
		r.held = ""
	}
}

// attach is a socket's whole life in the signaling handler's order.
func (r *fakeRelay) attach(deviceID string) (detach func()) {
	id := r.register()
	settle := r.coord.ClientAttached(r.sessionID, id, deviceID, r.current)
	return func() {
		r.unregister(id)
		settle()
	}
}

// attached follows the relay's current socket through attach, takeover, a host
// disconnect, a restart and the session's end; each change is a new revision.
func TestAttachmentFollowsTheSocket(t *testing.T) {
	t.Parallel()
	store, coord, h, _, s := lifecycleFixture(t)
	ctx := context.Background()
	sess := runningSession(t, store, s)
	relay := &fakeRelay{coord: coord, sessionID: sess.ID}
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
	detachA := relay.attach("dev-a")
	a := read("first socket", "true", "dev-a")
	if a.Revision <= before.Revision {
		t.Fatalf("attach kept revision %d (was %d)", a.Revision, before.Revision)
	}

	// Takeover: the later socket is current at once, and the displaced one closing changes nothing.
	detachB := relay.attach("dev-b")
	b := read("takeover", "true", "dev-b")
	if b.Revision <= a.Revision {
		t.Fatalf("takeover kept revision %d (was %d)", b.Revision, a.Revision)
	}
	detachA()
	if got := read("displaced socket closed", "true", "dev-b"); got.Revision != b.Revision {
		t.Fatalf("a displaced socket's close moved the revision %d -> %d", b.Revision, got.Revision)
	}

	// A socket the relay no longer holds when it reports in records nothing.
	detachLate := coord.ClientAttached(sess.ID, "late", "dev-late", relay.current)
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
	detachC := relay.attach("dev-a")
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

// The two sockets of a takeover record from two goroutines: whichever order they run in, the
// takeover never reads as nobody attached, and no socket outlives itself in the record.
func TestAttachmentTakeoverInAnyOrder(t *testing.T) {
	t.Parallel()
	store, coord, h, _, s := lifecycleFixture(t)
	sess := runningSession(t, store, s)
	relay := &fakeRelay{coord: coord, sessionID: sess.ID}
	want := func(what, attached, device string) {
		t.Helper()
		got := served(t, h, sess.ID).Attachment
		if triState(got.Attached) != attached || got.device != device {
			t.Fatalf("%s: attached = %s device %q, want %s %q", what, triState(got.Attached), got.device, attached, device)
		}
	}

	detachA := relay.attach("dev-a")
	b := relay.register()
	detachA()
	want("A's detach ran before B recorded itself", "true", "dev-a")
	settleB := coord.ClientAttached(sess.ID, b, "dev-b", relay.current)
	want("B recorded", "true", "dev-b")

	// C displaces B and is gone before its own record runs.
	c := relay.register()
	relay.unregister(b)
	settleB()
	relay.unregister(c)
	settleC := coord.ClientAttached(sess.ID, c, "dev-c", relay.current)
	want("C came and went", "false", "")
	settleC()
	want("C's detach", "false", "")
}

// A change whose revision bump fails is undone, so no value is served under a revision that
// served another; a client whose device cannot be read reads unknown, not the old "no client".
func TestAttachmentWhenTheDatabaseFails(t *testing.T) {
	t.Parallel()
	store, coord, h, _, s := lifecycleFixture(t)
	ctx := context.Background()
	sess := runningSession(t, store, s)
	_, err := store.pool.Exec(ctx, `UPDATE sessions SET transport = 'webtransport' WHERE id = $1::uuid`, sess.ID)
	must(t, err)
	grant, err := store.MintTransportToken(ctx, sess.ID, "")
	must(t, err)
	report := func(ctx context.Context, state, hash string) {
		coord.AgentMediaClient(ctx, s.hostID, agentws.MediaClientMsg{
			SessionID: sess.ID, Transport: "webtransport", State: state, TokenHash: hash})
	}
	read := func(what, want string) lifecycleResp {
		t.Helper()
		got := served(t, h, sess.ID)
		if triState(got.Attachment.Attached) != want {
			t.Fatalf("%s: attached = %s, want %s", what, triState(got.Attachment.Attached), want)
		}
		return got
	}
	unreadable, cancel := context.WithCancel(ctx)
	cancel()

	coord.AgentReconnected(ctx, s.hostID)
	report(ctx, "detached", "")
	none := read("no client", "false")
	report(unreadable, "attached", grant.Hash)
	unknown := read("an attached whose device read failed", "null")
	if unknown.Revision <= none.Revision {
		t.Fatalf("a failed device read kept revision %d (was %d)", unknown.Revision, none.Revision)
	}
	report(ctx, "attached", grant.Hash)
	on := read("the client attached", "true")
	report(unreadable, "detached", grant.Hash)
	off := read("a detached needs no device", "false")
	if off.Revision <= on.Revision {
		t.Fatalf("detached kept revision %d (was %d)", off.Revision, on.Revision)
	}

	coord.cancel() // every bump fails from here on
	report(ctx, "attached", grant.Hash)
	if got := read("an attached whose bump failed", "false"); got.Revision != off.Revision {
		t.Fatalf("revision moved %d -> %d", off.Revision, got.Revision)
	}
	relay := &fakeRelay{coord: coord, sessionID: sess.ID}
	relay.attach("dev-a")
	if got := read("a socket whose bump failed", "false"); got.Revision != off.Revision {
		t.Fatalf("revision moved %d -> %d", off.Revision, got.Revision)
	}
}

// A socket that closes while one revision write fails is still recorded as gone.
// Red when: settle() in ClientAttached is called once instead of retried.
func TestAttachmentRetriesAFailedRevisionBump(t *testing.T) {
	t.Parallel()
	store, coord, h, _, s := lifecycleFixture(t)
	ctx := context.Background()
	sess := runningSession(t, store, s)
	detach := (&fakeRelay{coord: coord, sessionID: sess.ID}).attach("dev-a")
	before := served(t, h, sess.ID)
	if triState(before.Attachment.Attached) != "true" {
		t.Fatalf("attached = %s, want true", triState(before.Attachment.Attached))
	}

	// nextval survives the rollback, so exactly the first write fails.
	const undo = `DROP TRIGGER IF EXISTS fail_once_1867 ON sessions;
		DROP FUNCTION IF EXISTS fail_once_1867(); DROP SEQUENCE IF EXISTS fail_once_1867_seq`
	t.Cleanup(func() { _, _ = store.pool.Exec(context.Background(), undo) })
	_, err := store.pool.Exec(ctx, undo+`;
		CREATE SEQUENCE fail_once_1867_seq;
		CREATE FUNCTION fail_once_1867() RETURNS trigger LANGUAGE plpgsql AS $$
		BEGIN
			IF nextval('fail_once_1867_seq') = 1 THEN RAISE EXCEPTION 'first write fails'; END IF;
			RETURN NEW;
		END $$;
		CREATE TRIGGER fail_once_1867 BEFORE UPDATE ON sessions FOR EACH ROW EXECUTE FUNCTION fail_once_1867()`)
	must(t, err)

	detach()
	after := served(t, h, sess.ID)
	if triState(after.Attachment.Attached) != "false" || after.Revision <= before.Revision {
		t.Fatalf("after the retry: attached = %s revision %d, want false and more than %d",
			triState(after.Attachment.Attached), after.Revision, before.Revision)
	}
}

// A WebTransport session's attachment follows its host's media_client reports.
func TestAttachmentFollowsTheWebTransportClient(t *testing.T) {
	t.Parallel()
	store, coord, h, _, s := lifecycleFixture(t)
	ctx := context.Background()
	sess := runningSession(t, store, s)
	_, err := store.pool.Exec(ctx, `UPDATE sessions SET transport = 'webtransport' WHERE id = $1::uuid`, sess.ID)
	must(t, err)
	var device string
	must(t, store.pool.QueryRow(ctx, `INSERT INTO user_devices (user_id, device_key) VALUES ($1::uuid, 'k-wt-1867')
		RETURNING id::text`, s.userID).Scan(&device))
	bound, err := store.MintTransportToken(ctx, sess.ID, device)
	must(t, err)
	unbound, err := store.MintTransportToken(ctx, sess.ID, "")
	must(t, err)
	report := func(host, state, hash string) {
		coord.AgentMediaClient(ctx, host, agentws.MediaClientMsg{
			SessionID: sess.ID, Transport: "webtransport", State: state, TokenHash: hash})
	}
	read := func(what, wantAttached, wantDevice string) lifecycleResp {
		t.Helper()
		got := served(t, h, sess.ID)
		if triState(got.Attachment.Attached) != wantAttached || got.Attachment.device != wantDevice {
			t.Fatalf("%s: attached = %s device %q, want %s %q", what,
				triState(got.Attachment.Attached), got.Attachment.device, wantAttached, wantDevice)
		}
		return got
	}
	unchanged := func(what string, was lifecycleResp, wantDevice string) {
		t.Helper()
		if got := read(what, "true", wantDevice); got.Revision != was.Revision {
			t.Fatalf("%s moved the revision %d -> %d", what, was.Revision, got.Revision)
		}
	}

	read("the host never connected", "null", "")
	report(s.hostID, "attached", bound.Hash)
	read("a report with no current connection", "null", "")

	// Unknown until the host reports on the session over its current connection.
	coord.AgentReconnected(ctx, s.hostID)
	unknown := read("connected, no report yet", "null", "")
	report(s.hostID, "detached", bound.Hash)
	if got := read("a detached for a client never reported", "null", ""); got.Revision != unknown.Revision {
		t.Fatalf("a detached that names no kept client moved the revision %d -> %d", unknown.Revision, got.Revision)
	}
	report(s.hostID, "detached", "")
	none := read("reported with no client", "false", "")
	if none.Revision <= unknown.Revision {
		t.Fatalf("the first report kept revision %d (was %d)", none.Revision, unknown.Revision)
	}
	report(s.hostID, "attached", bound.Hash)
	a := read("client attached", "true", device)
	if a.Revision <= none.Revision {
		t.Fatalf("attach kept revision %d (was %d)", a.Revision, none.Revision)
	}
	report(s.hostID, "attached", bound.Hash)
	unchanged("a repeated attached", a, device)

	// Takeover: attached for the new token, and the displaced connection's detached is late.
	report(s.hostID, "attached", unbound.Hash)
	b := read("takeover", "true", "")
	if b.Revision <= a.Revision {
		t.Fatalf("takeover kept revision %d (was %d)", b.Revision, a.Revision)
	}
	report(s.hostID, "detached", bound.Hash)
	unchanged("the displaced connection's detached", b, "")

	// Dropped: unknown values, a hash that is not lowercase hex, a host that does not hold the session.
	for _, m := range []agentws.MediaClientMsg{
		{SessionID: sess.ID, Transport: "webrtc", State: "attached", TokenHash: bound.Hash},
		{SessionID: sess.ID, Transport: "webtransport", State: "gone", TokenHash: unbound.Hash},
		{SessionID: sess.ID, Transport: "webtransport", State: "attached", TokenHash: strings.ToUpper(bound.Hash)},
		{SessionID: sess.ID, Transport: "webtransport", State: "detached", TokenHash: "short"},
		{SessionID: sess.ID, Transport: "webtransport", State: "attached", TokenHash: ""},
	} {
		coord.AgentMediaClient(ctx, s.hostID, m)
	}
	report("00000000-0000-4000-8000-000000000001", "attached", bound.Hash)
	unchanged("dropped reports", b, "")

	// A hash that is no transport token of the session is an attach under no device.
	report(s.hostID, "attached", hashToken("never minted"))
	read("an unknown token", "true", "")

	// The host's agent connection ends: unknown again, and never false, until the agent
	// reports on the session over the next connection.
	coord.HostDisconnected(ctx, s.hostID)
	read("host agent disconnected", "null", "")
	coord.AgentReconnected(ctx, s.hostID)
	read("reconnected, before the report", "null", "")
	report(s.hostID, "attached", bound.Hash)
	wt := read("reported again", "true", device)

	// Both kinds of client: the later attach governs, and its detach falls back to the other.
	relay := &fakeRelay{coord: coord, sessionID: sess.ID}
	detach := relay.attach("dev-socket")
	read("a signaling socket attached later", "true", "dev-socket")
	report(s.hostID, "attached", unbound.Hash)
	read("a WebTransport client attached later still", "true", "")
	report(s.hostID, "detached", unbound.Hash)
	read("the later WebTransport client left, the socket stays", "true", "dev-socket")
	detach()
	read("the socket closed too", "false", "")
	report(s.hostID, "attached", bound.Hash)
	detach = relay.attach("dev-socket")
	detach()
	if got := read("the later socket closed, the WebTransport client stays", "true", device); got.Revision <= wt.Revision {
		t.Fatalf("the socket closing kept revision %d", got.Revision)
	}

	report(s.hostID, "detached", bound.Hash)
	if got := read("the client left", "false", ""); got.Revision <= wt.Revision {
		t.Fatalf("detached kept revision %d (was %d)", got.Revision, wt.Revision)
	}

	// An ended session keeps no client, and takes none.
	report(s.hostID, "attached", bound.Hash)
	if _, err := store.Transition(ctx, sess.ID, StateStopping, nil, nil); err != nil {
		t.Fatalf("-> stopping: %v", err)
	}
	read("stopping", "false", "")
	report(s.hostID, "attached", unbound.Hash)
	coord.life.stateMu.RLock()
	kept := coord.life.wtClients[strings.ToLower(sess.ID)].tokenHash
	coord.life.stateMu.RUnlock()
	if kept != bound.Hash {
		t.Fatalf("a stopping session took a new client: %q", kept)
	}
	report(s.hostID, "detached", bound.Hash)
	coord.life.stateMu.RLock()
	kept = coord.life.wtClients[strings.ToLower(sess.ID)].tokenHash
	coord.life.stateMu.RUnlock()
	if kept != bound.Hash {
		t.Fatal("a stopping session's detached was not dropped")
	}
}

// A signaling token remembers the device that minted it; a deleted device reads as none.
func TestSignalingTokenCarriesItsDevice(t *testing.T) {
	t.Parallel()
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
	if _, got, _, err := store.ConsumeSignalingToken(ctx, launchTok.Plaintext); err != nil || got != device {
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
		if _, got, _, err := store.ConsumeSignalingToken(ctx, tok.Plaintext); err != nil || got != tc.want {
			t.Fatalf("%s: device %q err %v, want %q", tc.name, got, err, tc.want)
		}
	}

	// Deleted between the mint and the attach.
	tok, err := store.MintSignalingToken(ctx, sess.ID, device)
	must(t, err)
	_, err = pool.Exec(ctx, `DELETE FROM user_devices WHERE id = $1::uuid`, device)
	must(t, err)
	if _, got, _, err := store.ConsumeSignalingToken(ctx, tok.Plaintext); err != nil || got != "" {
		t.Fatalf("token of a deleted device: device %q err %v, want none", got, err)
	}
}

// Every caller gets its own this_device, and no session read carries a device's id, key,
// name or user agent, for the owner or for an admin.
func TestAttachmentNeverServesADeviceIdentity(t *testing.T) {
	t.Parallel()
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
	_, attachedDevice, _, err := store.ConsumeSignalingToken(ctx, minted.Signaling.Token)
	must(t, err)
	if attachedDevice != devB {
		t.Fatalf("the token minted by device B carries %q, want %q", attachedDevice, devB)
	}
	relay := &fakeRelay{coord: coord, sessionID: sess.ID}
	defer relay.attach(attachedDevice)()

	identities := []string{devA, devB, devAdmin, "key-alpha-1867", "key-beta-1867", "key-admin-1867",
		"AlphaAgent", "BetaAgent", "GammaAgent", "AdminAgent", "Beta Living Room"}
	const ownSessions, adminSessions = "/v1/sessions", "/v1/admin/sessions"
	type reader struct {
		who, bearer, want string
		paths             []string
	}
	readers := func(attached, other string) []reader {
		const is, isNot, unknown = `"attachment":{"attached":true,"this_device":true}`,
			`"attachment":{"attached":true,"this_device":false}`, `"attachment":{"attached":true,"this_device":null}`
		return []reader{
			{"the attached device", attached, is, []string{"/v1/sessions/" + sess.ID, ownSessions}},
			{"the owner's other device", other, isNot, []string{"/v1/sessions/" + sess.ID, ownSessions}},
			{"the owner with no device binding", unbound.Plaintext, unknown, []string{"/v1/sessions/" + sess.ID, ownSessions}},
			{"an admin", tokAdmin, unknown, []string{"/v1/sessions/" + sess.ID, adminSessions}},
		}
	}
	check := func(cases []reader) {
		t.Helper()
		for _, tc := range cases {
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
	check(readers(tokB, tokA))

	// The same session over WebTransport: device A's transport token, reported by the host
	// after the socket attached. The token's hash and plaintext are identities too.
	_, err = pool.Exec(ctx, `UPDATE sessions SET transport = 'webtransport' WHERE id = $1::uuid`, sess.ID)
	must(t, err)
	grant, err := store.MintTransportToken(ctx, sess.ID, devA)
	must(t, err)
	coord.AgentReconnected(ctx, s.hostID)
	coord.AgentMediaClient(ctx, s.hostID, agentws.MediaClientMsg{
		SessionID: sess.ID, Transport: "webtransport", State: "attached", TokenHash: grant.Hash})
	identities = append(identities, grant.Hash, grant.Plaintext)
	check(readers(tokA, tokB))
}
