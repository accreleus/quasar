package session

import (
	"context"
	"encoding/json"
	"net/http"
	"strings"
	"sync"
	"testing"
)

// The launch idempotency key (control-api.md §Launch idempotency key, #1866).

type idemAnswer struct {
	status    int
	code      string
	sessionID string
	state     string
	key       *string
	hasKey    bool // the session body has an idempotency_key member at all
	signaling bool
}

// launchKeyed posts a launch with the given Idempotency-Key header values (none: no header).
func launchKeyed(t *testing.T, base, tok string, body any, keys ...string) idemAnswer {
	t.Helper()
	var rdr *strings.Reader
	if s, ok := body.(string); ok {
		rdr = strings.NewReader(s)
	} else {
		b, _ := json.Marshal(body)
		rdr = strings.NewReader(string(b))
	}
	req, _ := http.NewRequest(http.MethodPost, base+"/v1/sessions", rdr)
	req.Header.Set("Authorization", "Bearer "+tok)
	if len(keys) > 0 {
		req.Header["Idempotency-Key"] = keys
	}
	resp, err := http.DefaultClient.Do(req)
	if err != nil {
		t.Fatalf("POST /v1/sessions: %v", err)
	}
	defer resp.Body.Close()
	var raw struct {
		Session   map[string]json.RawMessage `json:"session"`
		Signaling json.RawMessage            `json:"signaling"`
		Error     struct {
			Code string `json:"code"`
		} `json:"error"`
	}
	_ = json.NewDecoder(resp.Body).Decode(&raw)
	a := idemAnswer{status: resp.StatusCode, code: raw.Error.Code, signaling: raw.Signaling != nil}
	_ = json.Unmarshal(raw.Session["id"], &a.sessionID)
	_ = json.Unmarshal(raw.Session["state"], &a.state)
	if k, ok := raw.Session["idempotency_key"]; ok {
		a.hasKey = true
		_ = json.Unmarshal(k, &a.key)
	}
	return a
}

func sessionCount(t *testing.T, f entLaunchFixture) int {
	t.Helper()
	var n int
	must(t, f.pool.QueryRow(context.Background(), `SELECT count(*) FROM sessions`).Scan(&n))
	return n
}

const idemKeyA = "0f8fad5b-d9cb-469f-a165-70867728950e"

func TestLaunchIdempotencyKeyRepeatReturnsTheSession(t *testing.T) {
	f := newEntLaunchFixture(t, testDB(t))
	ctx := context.Background()
	body := map[string]any{"app_id": f.openAppID, "mic": true}

	first := launchKeyed(t, f.base, f.userTok, body, idemKeyA)
	if first.status != http.StatusCreated || !first.signaling || first.key == nil || *first.key != idemKeyA {
		t.Fatalf("first launch = %+v, want 201 with signaling and the key echoed", first)
	}

	// A repeat is not judged again: the entitlement the first launch needed is gone.
	must(t, execEnt(ctx, f.pool, `DELETE FROM entitlements WHERE app_id = $1::uuid`, f.openAppID))

	repeat := launchKeyed(t, f.base, f.userTok, body, idemKeyA)
	if repeat.status != http.StatusOK || repeat.sessionID != first.sessionID || repeat.signaling {
		t.Fatalf("repeat = %+v, want 200 with session %s and no signaling", repeat, first.sessionID)
	}
	// The same launch as a JSON value: other member order, other whitespace.
	reordered := `{ "mic": true,   "app_id": "` + f.openAppID + `" }`
	if a := launchKeyed(t, f.base, f.userTok, reordered, idemKeyA); a.status != http.StatusOK || a.sessionID != first.sessionID {
		t.Fatalf("reordered repeat = %+v, want 200 with session %s", a, first.sessionID)
	}

	different := map[string]any{"app_id": f.openAppID}
	if a := launchKeyed(t, f.base, f.userTok, different, idemKeyA); a.status != http.StatusConflict || a.code != "idempotency_key_reused" {
		t.Fatalf("same key, different body = %+v, want 409 idempotency_key_reused", a)
	}

	// The key outlives the session: an ended session is returned, not relaunched.
	must(t, execEnt(ctx, f.pool, `UPDATE sessions SET state='stopped', ended_at=now() WHERE id=$1::uuid`, first.sessionID))
	if a := launchKeyed(t, f.base, f.userTok, body, idemKeyA); a.status != http.StatusOK || a.sessionID != first.sessionID || a.state != "stopped" {
		t.Fatalf("repeat after the session ended = %+v, want 200 with the stopped session", a)
	}
	if n := sessionCount(t, f); n != 1 {
		t.Fatalf("sessions = %d, want 1", n)
	}

	// Scope is (user, key): another user's same key is unrelated.
	entitleAll(t, f.pool, f.openAppID)
	other := launchKeyed(t, f.base, f.adminTok, body, idemKeyA)
	if other.status != http.StatusCreated || other.sessionID == first.sessionID {
		t.Fatalf("another user's same key = %+v, want 201 with a new session", other)
	}
}

// Every launch is held after its first key read, so all of them reach the
// scheduling transaction with the key still free.
func TestLaunchIdempotencyKeyRaceMakesOneSession(t *testing.T) {
	f := newEntLaunchFixture(t, testDB(t))
	const n = 3 // below the smallest pgx pool (4): each waiter holds a connection
	var arrived sync.WaitGroup
	arrived.Add(n)
	release := make(chan struct{})
	afterParkedRead = func() { arrived.Done(); <-release }
	t.Cleanup(func() { afterParkedRead = nil })

	answers := make([]idemAnswer, n)
	var done sync.WaitGroup
	for i := range answers {
		done.Add(1)
		go func() {
			defer done.Done()
			answers[i] = launchKeyed(t, f.base, f.userTok, map[string]any{"app_id": f.openAppID}, idemKeyA)
		}()
	}
	arrived.Wait()
	close(release)
	done.Wait()

	created, replayed := 0, 0
	for _, a := range answers {
		switch a.status {
		case http.StatusCreated:
			created++
		case http.StatusOK:
			replayed++
		}
		if a.sessionID == "" || a.sessionID != answers[0].sessionID {
			t.Errorf("answer %+v does not name session %q", a, answers[0].sessionID)
		}
	}
	if created != 1 || replayed != n-1 {
		t.Fatalf("answers = %+v, want one 201 and %d 200", answers, n-1)
	}
	if got := sessionCount(t, f); got != 1 {
		t.Fatalf("sessions = %d, want 1", got)
	}
}

func TestLaunchIdempotencyKeyRefusalDoesNotBindTheKey(t *testing.T) {
	f := newEntLaunchFixture(t, testDB(t))
	body := map[string]any{"app_id": f.appID} // no entitlement yet

	if a := launchKeyed(t, f.base, f.userTok, body, idemKeyA); a.status != http.StatusForbidden {
		t.Fatalf("unentitled launch = %+v, want 403", a)
	}
	entitleAll(t, f.pool, f.appID)
	a := launchKeyed(t, f.base, f.userTok, body, idemKeyA)
	if a.status != http.StatusCreated || a.key == nil || *a.key != idemKeyA {
		t.Fatalf("same key after the refusal cleared = %+v, want 201", a)
	}
}

func TestLaunchIdempotencyKeyMalformedIs400(t *testing.T) {
	f := newEntLaunchFixture(t, testDB(t))
	body := map[string]any{"app_id": f.openAppID}
	for name, keys := range map[string][]string{
		"empty":     {""},
		"too short": {"abcdefghijklmno"},
		"too long":  {strings.Repeat("a", 65)},
		"bad char":  {"abcdefghijklmno!"},
		"twice":     {idemKeyA, idemKeyA},
	} {
		if a := launchKeyed(t, f.base, f.userTok, body, keys...); a.status != http.StatusBadRequest || a.code != "validation_failed" {
			t.Errorf("%s: %+v, want 400 validation_failed", name, a)
		}
	}
	if n := sessionCount(t, f); n != 0 {
		t.Fatalf("a malformed key launched %d session(s)", n)
	}
	for _, key := range []string{strings.Repeat("a", 16), strings.Repeat("Z", 64), "AZaz09-_AZaz09-_"} {
		if a := launchKeyed(t, f.base, f.userTok, body, key); a.status != http.StatusCreated {
			t.Errorf("key %q: %+v, want 201", key, a)
		}
	}
}

// No header is today's behaviour: every POST launches, and the body has no key member.
func TestLaunchWithoutIdempotencyKeyIsUnchanged(t *testing.T) {
	f := newEntLaunchFixture(t, testDB(t))
	body := map[string]any{"app_id": f.openAppID}

	one := launchKeyed(t, f.base, f.userTok, body)
	two := launchKeyed(t, f.base, f.userTok, body)
	for _, a := range []idemAnswer{one, two} {
		if a.status != http.StatusCreated || !a.signaling || a.hasKey {
			t.Fatalf("launch without a key = %+v, want 201 with signaling and no idempotency_key member", a)
		}
	}
	if one.sessionID == two.sessionID {
		t.Fatalf("two launches without a key returned one session %s", one.sessionID)
	}
	var keyed int
	must(t, f.pool.QueryRow(context.Background(),
		`SELECT count(*) FROM sessions WHERE idempotency_key IS NOT NULL OR idempotency_request_hash IS NOT NULL`).Scan(&keyed))
	if keyed != 0 {
		t.Fatalf("%d session(s) without a key carry key columns", keyed)
	}
}
