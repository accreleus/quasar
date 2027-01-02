package session

import (
	"context"
	"encoding/hex"
	"encoding/json"
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"
)

// The launch idempotency key (control-api.md §Launch idempotency key, #1866).

type idemAnswer struct {
	status    int
	code      string
	sessionID string
	state     string
	echo      *string
	hasEcho   bool // the session body has an idempotency_key member at all
	signaling bool
}

func launchRequestFor(base, tok string, body any, idem ...string) *http.Request {
	text, ok := body.(string)
	if !ok {
		b, _ := json.Marshal(body)
		text = string(b)
	}
	req, _ := http.NewRequest(http.MethodPost, base+"/v1/sessions", strings.NewReader(text))
	req.Header.Set("Authorization", "Bearer "+tok)
	if len(idem) > 0 {
		req.Header["Idempotency-Key"] = idem
	}
	return req
}

func readIdemAnswer(status int, body []byte) idemAnswer {
	var raw struct {
		Session   map[string]json.RawMessage `json:"session"`
		Signaling json.RawMessage            `json:"signaling"`
		Error     struct {
			Code string `json:"code"`
		} `json:"error"`
	}
	_ = json.Unmarshal(body, &raw)
	a := idemAnswer{status: status, code: raw.Error.Code, signaling: raw.Signaling != nil}
	_ = json.Unmarshal(raw.Session["id"], &a.sessionID)
	_ = json.Unmarshal(raw.Session["state"], &a.state)
	if k, ok := raw.Session["idempotency_key"]; ok {
		a.hasEcho = true
		_ = json.Unmarshal(k, &a.echo)
	}
	return a
}

// postLaunch posts a launch with the given Idempotency-Key header values (none: no header).
func postLaunch(base, tok string, body any, idem ...string) (idemAnswer, error) {
	resp, err := http.DefaultClient.Do(launchRequestFor(base, tok, body, idem...))
	if err != nil {
		return idemAnswer{}, err
	}
	defer resp.Body.Close()
	text, err := io.ReadAll(resp.Body)
	if err != nil {
		return idemAnswer{}, err
	}
	return readIdemAnswer(resp.StatusCode, text), nil
}

func launchKeyed(t *testing.T, base, tok string, body any, idem ...string) idemAnswer {
	t.Helper()
	a, err := postLaunch(base, tok, body, idem...)
	if err != nil {
		t.Fatalf("POST /v1/sessions: %v", err)
	}
	return a
}

const idemA = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa"

func TestLaunchIdempotencyKeyRepeatReturnsTheSession(t *testing.T) {
	f := newEntLaunchFixture(t, testDB(t))
	ctx := context.Background()
	body := map[string]any{"app_id": f.openAppID, "mic": true}

	first := launchKeyed(t, f.base, f.userTok, body, idemA)
	if first.status != http.StatusCreated || !first.signaling || first.echo == nil || *first.echo != idemA {
		t.Fatalf("first launch = %+v, want 201 with signaling and the key echoed", first)
	}

	// A repeat is not judged again: the entitlement the first launch needed is gone.
	must(t, execEnt(ctx, f.pool, `DELETE FROM entitlements WHERE app_id = $1::uuid`, f.openAppID))

	repeat := launchKeyed(t, f.base, f.userTok, body, idemA)
	if repeat.status != http.StatusOK || repeat.sessionID != first.sessionID || repeat.signaling {
		t.Fatalf("repeat = %+v, want 200 with session %s and no signaling", repeat, first.sessionID)
	}
	// The same launch as a JSON value: member order, whitespace, null for absent, false for absent.
	same := `{ "pyrowave": false, "profile_id": null, "mic": true,   "app_id": "` + f.openAppID + `" }`
	if a := launchKeyed(t, f.base, f.userTok, same, idemA); a.status != http.StatusOK || a.sessionID != first.sessionID {
		t.Fatalf("equal-valued repeat = %+v, want 200 with session %s", a, first.sessionID)
	}

	for name, different := range map[string]any{
		"mic absent":   map[string]any{"app_id": f.openAppID},
		"empty stream": map[string]any{"app_id": f.openAppID, "mic": true, "stream": map[string]any{}},
	} {
		if a := launchKeyed(t, f.base, f.userTok, different, idemA); a.status != http.StatusConflict || a.code != "idempotency_key_reused" {
			t.Fatalf("same key, %s = %+v, want 409 idempotency_key_reused", name, a)
		}
	}

	// The echo is on every session body: the read and the list.
	for _, path := range []string{"/v1/sessions/" + first.sessionID, "/v1/sessions"} {
		resp := doJSON(t, http.MethodGet, f.base+path, f.userTok, nil)
		text, _ := io.ReadAll(resp.Body)
		resp.Body.Close()
		if !strings.Contains(string(text), `"idempotency_key":"`+idemA+`"`) {
			t.Errorf("GET %s does not echo the key: %s", path, text)
		}
	}

	// The key outlives the session: a failed session is returned, not relaunched.
	must(t, execEnt(ctx, f.pool, `UPDATE sessions SET state='failed', ended_at=now() WHERE id=$1::uuid`, first.sessionID))
	if a := launchKeyed(t, f.base, f.userTok, body, idemA); a.status != http.StatusOK || a.sessionID != first.sessionID || a.state != "failed" {
		t.Fatalf("repeat after the session failed = %+v, want 200 with the failed session", a)
	}
	if n := sessionCount(t, f.pool); n != 1 {
		t.Fatalf("sessions = %d, want 1", n)
	}

	// Scope is (user, key): another user's same key is unrelated.
	entitleAll(t, f.pool, f.openAppID)
	other := launchKeyed(t, f.base, f.adminTok, body, idemA)
	if other.status != http.StatusCreated || other.sessionID == first.sessionID {
		t.Fatalf("another user's same key = %+v, want 201 with a new session", other)
	}
}

// Each launch is held after its first key read, so both reach the scheduling
// transaction with the key still free; the order says which is let go first.
// Without the read under the user lock in scheduleAttempt the second one fails
// on sessions_user_idempotency_key_uniq.
func TestLaunchIdempotencyKeyRaceMakesOneSession(t *testing.T) {
	for name, order := range map[string][]int{
		"first to arrive commits first":  {0, 1},
		"second to arrive commits first": {1, 0},
		"together":                       nil,
	} {
		t.Run(name, func(t *testing.T) {
			f := newEntLaunchFixture(t, testDB(t))
			const n = 2
			var gates [n]chan struct{}
			var open [n]sync.Once
			for i := range gates {
				gates[i] = make(chan struct{})
			}
			release := func(i int) { open[i].Do(func() { close(gates[i]) }) }
			arrived := make(chan struct{}, n)
			var next atomic.Int32
			afterParkedRead = func() {
				i := int(next.Add(1)) - 1
				arrived <- struct{}{}
				<-gates[i]
			}
			// Before the fixture's server closes, which waits for its requests.
			t.Cleanup(func() {
				afterParkedRead = nil
				for i := range gates {
					release(i)
				}
			})

			type result struct {
				a   idemAnswer
				err error
			}
			results := make(chan result, n)
			for range n {
				go func() {
					a, err := postLaunch(f.base, f.userTok, map[string]any{"app_id": f.openAppID}, idemA)
					results <- result{a, err}
				}()
			}
			wait := func(what string) result {
				select {
				case r := <-results:
					if r.err != nil {
						t.Fatalf("%s: %v", what, r.err)
					}
					return r
				case <-time.After(20 * time.Second):
					t.Fatalf("%s: no answer", what)
					return result{}
				}
			}
			for range n {
				select {
				case <-arrived:
				case <-time.After(20 * time.Second):
					t.Fatal("a launch never reached the hold after its first key read")
				}
			}

			var answers []idemAnswer
			if order == nil {
				release(0)
				release(1)
				answers = []idemAnswer{wait("first answer").a, wait("second answer").a}
			} else {
				release(order[0])
				winner := wait("the launch let go first").a
				if winner.status != http.StatusCreated {
					t.Fatalf("the launch let go first = %+v, want 201", winner)
				}
				release(order[1])
				loser := wait("the launch let go second").a
				if loser.status != http.StatusOK || loser.signaling {
					t.Fatalf("the launch let go second = %+v, want 200 with no signaling", loser)
				}
				answers = []idemAnswer{winner, loser}
			}

			created := 0
			for _, a := range answers {
				if a.status == http.StatusCreated {
					created++
				} else if a.status != http.StatusOK {
					t.Errorf("answer %+v, want 201 or 200", a)
				}
				if a.sessionID == "" || a.sessionID != answers[0].sessionID {
					t.Errorf("answer %+v does not name session %q", a, answers[0].sessionID)
				}
			}
			if created != 1 {
				t.Fatalf("answers = %+v, want exactly one 201", answers)
			}
			if got := sessionCount(t, f.pool); got != 1 {
				t.Fatalf("sessions = %d, want 1", got)
			}
		})
	}
}

// afterInsert runs fn once, right after the next launch commits its session row.
func afterInsert(t *testing.T, store *Store, fn func()) {
	t.Helper()
	prev := store.onWake.Load()
	var once sync.Once
	store.setWake(func(id string) {
		once.Do(fn)
		if prev != nil && *prev != nil {
			(*prev)(id)
		}
	})
}

// The client drops between the insert and the dispatch: a keyed launch goes on
// without it, so the repeat finds the session live.
func TestKeyedLaunchFinishesAfterItsClientIsGone(t *testing.T) {
	f := newEntLaunchFixture(t, testDB(t))
	body := map[string]any{"app_id": f.openAppID}

	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	afterInsert(t, f.store, cancel)
	rec := httptest.NewRecorder()
	f.handler.ServeHTTP(rec, launchRequestFor("", f.userTok, body, idemA).WithContext(ctx))
	gone := readIdemAnswer(rec.Code, rec.Body.Bytes())
	if ctx.Err() == nil {
		t.Fatal("the request context was never cancelled: the launch did not commit a session")
	}
	if gone.status != http.StatusCreated {
		t.Fatalf("launch whose client dropped after the insert = %+v, want 201", gone)
	}

	repeat := launchKeyed(t, f.base, f.userTok, body, idemA)
	if repeat.status != http.StatusOK || repeat.sessionID != gone.sessionID || repeat.state == "failed" || repeat.state == "stopped" {
		t.Fatalf("repeat = %+v, want 200 with session %s still live", repeat, gone.sessionID)
	}
}

// An error answered after the insert has bound the key, whatever its status:
// here the host stops encoding the asked codec between placement and the plan.
func TestLaunchFailedAfterTheInsertKeepsTheKey(t *testing.T) {
	f := newEntLaunchFixture(t, testDB(t))
	setHostCodecsRaw(t, f.pool, f.hostID, `["h264","av1"]`)
	seedChain(t, f.pool, "idem-av1", []chainRung{
		{id: "idem-av1-720", codec: "av1", w: 1280, h: 720, minBW: 6000},
		{id: "idem-h264-720", codec: "h264", w: 1280, h: 720, minBW: 6000},
	})
	allowLaunchProfiles(t, f.pool, f.openAppID, "idem-av1")
	body := map[string]any{"app_id": f.openAppID, "profile_id": "idem-av1", "stream": map[string]any{"codec": "av1"}}
	var hookErr error
	afterInsert(t, f.store, func() {
		_, hookErr = f.pool.Exec(context.Background(), `UPDATE hosts SET codecs = '["h264"]'::jsonb WHERE id = $1::uuid`, f.hostID)
	})

	// The admin's token: no device probe is seeded, and eligibility is not under test.
	refused := launchKeyed(t, f.base, f.adminTok, body, idemA)
	must(t, hookErr)
	if refused.status != http.StatusConflict || refused.code != "conflict" {
		t.Fatalf("launch = %+v, want 409 conflict", refused)
	}
	repeat := launchKeyed(t, f.base, f.adminTok, body, idemA)
	if repeat.status != http.StatusOK || repeat.state != "failed" {
		t.Fatalf("repeat = %+v, want 200 with the failed session", repeat)
	}
	if n := sessionCount(t, f.pool); n != 1 {
		t.Fatalf("sessions = %d, want 1", n)
	}
}

func TestKeyedLaunchClaimingAParkedSessionCarriesTheKey(t *testing.T) {
	w := newWarmServer(t)
	parked := w.park(t)
	body := map[string]any{"app_id": w.steam, "mic": true}

	first := launchKeyed(t, w.srv.URL, w.token, body, idemA)
	if first.status != http.StatusCreated || first.sessionID == parked || first.echo == nil || *first.echo != idemA {
		t.Fatalf("keyed launch over a parked session = %+v, want 201 with a new session carrying the key", first)
	}
	if a := w.disp.assignFor(t, first.sessionID); a.AdoptSessionID != parked {
		t.Fatalf("assign adopts %q, want the parked session %s", a.AdoptSessionID, parked)
	}
	var parkedHasKey bool
	must(t, w.pool.QueryRow(context.Background(),
		`SELECT idempotency_key IS NOT NULL FROM sessions WHERE id = $1::uuid`, parked).Scan(&parkedHasKey))
	if parkedHasKey {
		t.Error("the parked session took the launch's key")
	}
	if a := launchKeyed(t, w.srv.URL, w.token, body, idemA); a.status != http.StatusOK || a.sessionID != first.sessionID {
		t.Fatalf("repeat = %+v, want 200 with session %s", a, first.sessionID)
	}
}

func TestLaunchIdempotencyKeyRefusalDoesNotBindTheKey(t *testing.T) {
	f := newEntLaunchFixture(t, testDB(t))
	body := map[string]any{"app_id": f.appID} // no entitlement yet

	if a := launchKeyed(t, f.base, f.userTok, body, idemA); a.status != http.StatusForbidden {
		t.Fatalf("unentitled launch = %+v, want 403", a)
	}
	entitleAll(t, f.pool, f.appID)
	a := launchKeyed(t, f.base, f.userTok, body, idemA)
	if a.status != http.StatusCreated || a.echo == nil || *a.echo != idemA {
		t.Fatalf("same key after the refusal cleared = %+v, want 201", a)
	}
}

func TestLaunchIdempotencyKeyMalformedIs400(t *testing.T) {
	f := newEntLaunchFixture(t, testDB(t))
	body := map[string]any{"app_id": f.openAppID}
	for name, idem := range map[string][]string{
		"empty":     {""},
		"too short": {"abcdefghijklmno"},
		"too long":  {strings.Repeat("a", 65)},
		"bad char":  {"abcdefghijklmno!"},
		"quoted":    {`"` + idemA + `"`},
		"twice":     {idemA, idemA},
	} {
		if a := launchKeyed(t, f.base, f.userTok, body, idem...); a.status != http.StatusBadRequest || a.code != "validation_failed" {
			t.Errorf("%s: %+v, want 400 validation_failed", name, a)
		}
	}
	if n := sessionCount(t, f.pool); n != 0 {
		t.Fatalf("a malformed key launched %d session(s)", n)
	}
	for _, idem := range []string{strings.Repeat("a", 16), strings.Repeat("Z", 64), "AZaz09-_AZaz09-_"} {
		if a := launchKeyed(t, f.base, f.userTok, body, idem); a.status != http.StatusCreated {
			t.Errorf("%q: %+v, want 201", idem, a)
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
		if a.status != http.StatusCreated || !a.signaling || a.hasEcho {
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

// GET /v1/me advertises the capability a client reads before it repeats a launch.
func TestMeAdvertisesLaunchIdempotency(t *testing.T) {
	f := newEntLaunchFixture(t, testDB(t))
	resp := doJSON(t, http.MethodGet, f.base+"/v1/me", f.userTok, nil)
	defer resp.Body.Close()
	var me struct {
		Capability bool `json:"launch_idempotency_v1"`
	}
	if err := json.NewDecoder(resp.Body).Decode(&me); err != nil || !me.Capability {
		t.Fatalf("GET /v1/me: launch_idempotency_v1 = %v (%v), want true", me.Capability, err)
	}
}

// The digest is stored with every key. A renamed, reordered or re-tagged
// request member changes it, and every key bound before then answers 409.
func TestLaunchRequestDigestIsPinned(t *testing.T) {
	digest := func(body string) string {
		t.Helper()
		var r launchRequest
		if err := json.Unmarshal([]byte(body), &r); err != nil {
			t.Fatalf("%s: %v", body, err)
		}
		return hex.EncodeToString(r.digest())
	}
	const app = `"app_id":"11111111-1111-4111-8111-111111111111"`
	const want = "243daad52254dc9f35a6b7aeeafdad724a32be5d7d881e9b6595075de6cb65c9"
	full := `{"stream":{"codec":"av1","fps":60},"pyrowave":true,"transport":"webtransport",` +
		`"mic":true,"client_type":"native","profile_id":"1080p60",` + app + `}`
	if got := digest(full); got != want {
		t.Fatalf("digest = %s, want %s", got, want)
	}

	bare := digest(`{` + app + `}`)
	if got := digest(`{` + app + `,"profile_id":null,"mic":false,"pyrowave":false,"stream":null}`); got != bare {
		t.Error("null and false members changed the digest of a request without them")
	}
	if digest(`{`+app+`,"stream":{}}`) == bare {
		t.Error("an empty stream object digests like an absent one")
	}
}
