package auth

import (
	"bytes"
	"context"
	"fmt"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync"
	"testing"
	"time"

	"math/rand/v2"

	"github.com/jackc/pgx/v5/pgxpool"

	"github.com/accreleus/quasar/control-plane/internal/audit"
	"github.com/accreleus/quasar/control-plane/internal/httpx"
	"github.com/accreleus/quasar/control-plane/internal/ratelimit"
)

const devicePW = "quasar-device-pw-1720"

type deviceEnv struct {
	t    *testing.T
	srv  *httptest.Server
	pool *pgxpool.Pool
	svc  *Service
	h    *Handler
	logs *syncBuffer
}

type syncBuffer struct {
	mu sync.Mutex
	b  bytes.Buffer
}

func (s *syncBuffer) Write(p []byte) (int, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.b.Write(p)
}

func (s *syncBuffer) String() string {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.b.String()
}

func newDeviceEnv(t *testing.T, minClient string) *deviceEnv {
	t.Helper()
	pool := testDB(t)
	if _, err := pool.Exec(context.Background(), `DELETE FROM admin_activity; DELETE FROM device_sign_ins`); err != nil {
		t.Fatalf("clear: %v", err)
	}
	svc := testService(t, pool)
	logs := &syncBuffer{}
	log := slog.New(slog.NewTextHandler(logs, &slog.HandlerOptions{Level: slog.LevelDebug}))
	h := NewHandler(svc, audit.NewStore(pool)).WithVersionPolicy(minClient, "").WithLogger(log)
	mux := http.NewServeMux()
	h.Register(mux)
	// The access log too, so the device_code check covers every log line a request makes.
	srv := httptest.NewTLSServer(httpx.RequestLog(mux, log, httpx.AccessLogAll, nil))
	t.Cleanup(srv.Close)
	return &deviceEnv{t: t, srv: srv, pool: pool, svc: svc, h: h, logs: logs}
}

// user registers an account (admin when admin) and returns its id and a fresh token.
func (e *deviceEnv) user(name string, admin bool) (string, string) {
	e.t.Helper()
	ctx := context.Background()
	u, err := e.svc.Register(ctx, name+"@device.test", name, devicePW)
	if err != nil {
		e.t.Fatalf("register: %v", err)
	}
	if admin {
		if _, err := e.pool.Exec(ctx, `UPDATE users SET role = 'admin' WHERE id = $1::uuid`, u.ID); err != nil {
			e.t.Fatalf("promote: %v", err)
		}
	}
	tok, err := e.svc.Login(ctx, name+"@device.test", devicePW, "")
	if err != nil {
		e.t.Fatalf("login: %v", err)
	}
	return u.ID, tok.Plaintext
}

func (e *deviceEnv) post(path string, body any, bearer string) (*http.Response, map[string]any) {
	e.t.Helper()
	return post(e.t, e.srv.URL+path, body, bearer)
}

type started struct{ deviceCode, userCode string }

func (e *deviceEnv) start() started {
	e.t.Helper()
	resp, body := e.post("/v1/auth/device/start", map[string]any{
		"device_key": "tv-key-1", "device_name": "Living-room TV", "platform": "tvos", "client_version": "1.4.0",
	}, "")
	if resp.StatusCode != http.StatusOK {
		e.t.Fatalf("start: %d %v", resp.StatusCode, body)
	}
	return started{body["device_code"].(string), body["user_code"].(string)}
}

func (e *deviceEnv) poll(dc string) (*http.Response, map[string]any) {
	e.t.Helper()
	return e.post("/v1/auth/device/token", map[string]any{"device_code": dc}, "")
}

// pollNow clears the poll throttle first, as if interval seconds had passed.
func (e *deviceEnv) pollNow(dc string) (*http.Response, map[string]any) {
	e.t.Helper()
	e.exec(`UPDATE device_sign_ins SET last_polled_at = NULL WHERE device_code_hash = $1`, hashToken(dc))
	return e.poll(dc)
}

func (e *deviceEnv) exec(sql string, args ...any) {
	e.t.Helper()
	if _, err := e.pool.Exec(context.Background(), sql, args...); err != nil {
		e.t.Fatalf("exec %q: %v", sql, err)
	}
}

func (e *deviceEnv) state(uc string) string {
	e.t.Helper()
	var s string
	if err := e.pool.QueryRow(context.Background(),
		`SELECT state FROM device_sign_ins WHERE user_code = $1`, strings.ReplaceAll(uc, "-", "")).Scan(&s); err != nil {
		e.t.Fatalf("state: %v", err)
	}
	return s
}

func (e *deviceEnv) count(sql string, args ...any) int {
	e.t.Helper()
	var n int
	if err := e.pool.QueryRow(context.Background(), sql, args...).Scan(&n); err != nil {
		e.t.Fatalf("count %q: %v", sql, err)
	}
	return n
}

func want(t *testing.T, what string, resp *http.Response, body map[string]any, status int, code string) {
	t.Helper()
	if resp.StatusCode != status || errCode(body) != code {
		t.Fatalf("%s: want %d %q, got %d %v", what, status, code, resp.StatusCode, body)
	}
}

func TestDeviceSignInFlow(t *testing.T) {
	e := newDeviceEnv(t, "")
	uid, tok := e.user("ada", false)

	resp, body := e.post("/v1/auth/device/start", map[string]any{
		"device_key": "tv-key-1", "device_name": "  Living-room TV ", "platform": "tvos",
	}, "")
	if resp.StatusCode != http.StatusOK || resp.Header.Get("Cache-Control") != "no-store" {
		t.Fatalf("start: %d %q %v", resp.StatusCode, resp.Header.Get("Cache-Control"), body)
	}
	dc, uc := body["device_code"].(string), body["user_code"].(string)
	if len(dc) != 43 || len(uc) != 9 || uc[4] != '-' {
		t.Fatalf("codes: %q %q", dc, uc)
	}
	base := "https://" + strings.TrimPrefix(e.srv.URL, "https://")
	if body["verification_uri"] != base+"/app/device" || body["verification_uri_complete"] != base+"/app/device#code="+uc ||
		body["expires_in"] != float64(600) || body["interval"] != float64(5) {
		t.Fatalf("start body: %v", body)
	}

	resp, body = e.poll(dc)
	want(t, "first poll", resp, body, 400, "authorization_pending")

	resp, body = e.post("/v1/auth/device/lookup", map[string]any{"user_code": strings.ToLower(strings.Replace(uc, "-", " ", 1))}, tok)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("lookup: %d %v", resp.StatusCode, body)
	}
	got := body["device_sign_in"].(map[string]any)
	if got["user_code"] != uc || got["account_username"] != "ada" || got["stated_device_name"] != "Living-room TV" ||
		got["stated_platform"] != "tvos" || got["stated_client_version"] != nil || got["requested_ip"] != "127.0.0.1" {
		t.Fatalf("lookup body: %v", got)
	}

	resp, body = e.post("/v1/auth/device/approve", map[string]any{"user_code": uc}, tok)
	want(t, "approve", resp, body, 204, "")
	resp, body = e.post("/v1/auth/device/approve", map[string]any{"user_code": uc}, tok)
	want(t, "second approve", resp, body, 404, "not_found")

	resp, body = e.pollNow(dc)
	if resp.StatusCode != http.StatusOK || resp.Header.Get("Cache-Control") != "no-store" {
		t.Fatalf("issuing poll: %d %v", resp.StatusCode, body)
	}
	devTok := body["access_token"].(string)
	if u := body["user"].(map[string]any); u["id"] != uid || u["role"] != "user" || body["token_type"] != "Bearer" {
		t.Fatalf("issued body: %v", body)
	}
	if e.state(uc) != "issued" {
		t.Fatalf("state after issue: %s", e.state(uc))
	}
	resp, _ = get(t, e.srv.URL+"/v1/me", devTok)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("device token on /v1/me: %d", resp.StatusCode)
	}
	if e.count(`SELECT count(*) FROM auth_tokens t JOIN user_devices d ON d.id = t.device_id
		WHERE t.token_hash = $1 AND t.via_device_sign_in AND d.name = 'Living-room TV' AND NOT d.trusted
		  AND d.device_key = 'tv-key-1' AND t.expires_at > now() + interval '59 minutes'`, hashToken(devTok)) != 1 {
		t.Fatal("issued token is not a device-bound via_device_sign_in token with the login lifetime")
	}

	resp, body = e.pollNow(dc)
	want(t, "poll after issue", resp, body, 400, "expired_token")

	// Revocation through DELETE /v1/me/devices/{id}: devices.TestDeviceSignInTokenDiesWithItsDevice.

	var actions []string
	rows, err := e.pool.Query(context.Background(),
		`SELECT action || ':' || actor_user_id::text || ':' || target_type FROM admin_activity ORDER BY id`)
	if err != nil {
		t.Fatal(err)
	}
	for rows.Next() {
		var a string
		_ = rows.Scan(&a)
		actions = append(actions, a)
	}
	if err := rows.Err(); err != nil {
		t.Fatal(err)
	}
	if strings.Join(actions, ",") != "device_sign_in.approved:"+uid+":device_sign_in,device_sign_in.issued:"+uid+":device_sign_in" {
		t.Fatalf("audit: %v", actions)
	}
	assertNoDeviceCode(t, e, dc)
}

// assertNoDeviceCode checks the plaintext device_code reached no log line, audit
// record or stored column.
func assertNoDeviceCode(t *testing.T, e *deviceEnv, dc string) {
	t.Helper()
	if strings.Contains(e.logs.String(), dc) {
		t.Fatal("device_code appears in the logs")
	}
	if e.logs.String() == "" {
		t.Fatal("no logs captured; the check proves nothing")
	}
	if n := e.count(`SELECT count(*) FROM admin_activity WHERE details::text LIKE '%' || $1 || '%'
		OR details::text LIKE '%' || $2 || '%'`, dc, hashToken(dc)); n != 0 {
		t.Fatal("device_code or its hash appears in an audit record")
	}
	if n := e.count(`SELECT count(*) FROM device_sign_ins d WHERE row_to_json(d)::text LIKE '%' || $1 || '%'`, dc); n != 0 {
		t.Fatal("device_code is stored in plaintext")
	}
}

func TestDeviceSignInAdminApproverGetsUserRole(t *testing.T) {
	e := newDeviceEnv(t, "")
	_, adminTok := e.user("root", true)
	s := e.start()
	resp, body := e.post("/v1/auth/device/approve", map[string]any{"user_code": s.userCode}, adminTok)
	want(t, "approve", resp, body, 204, "")
	resp, body = e.pollNow(s.deviceCode)
	if resp.StatusCode != 200 {
		t.Fatalf("poll: %d %v", resp.StatusCode, body)
	}
	devTok := body["access_token"].(string)
	if body["user"].(map[string]any)["role"] != "admin" {
		t.Fatalf("served role must stay real: %v", body)
	}

	if u, _, err := e.svc.Authenticate(context.Background(), devTok); err != nil || u.Role != RoleUser {
		t.Fatalf("Service.Authenticate on a device token: role %q, %v; want user", u.Role, err)
	}
	resp, body = get(t, e.srv.URL+"/v1/users", devTok)
	want(t, "device token on admin route", resp, body, 403, "forbidden")
	resp, _ = get(t, e.srv.URL+"/v1/users", adminTok)
	if resp.StatusCode != 200 {
		t.Fatalf("admin's own token on admin route: %d", resp.StatusCode)
	}
	resp, body = get(t, e.srv.URL+"/v1/me", devTok)
	if resp.StatusCode != 200 || body["user"].(map[string]any)["role"] != "admin" {
		t.Fatalf("/v1/me keeps the real role: %d %v", resp.StatusCode, body)
	}

	// A device-signed-in token cannot approve further devices, however fresh.
	s2 := e.start()
	for _, p := range []string{"lookup", "approve", "deny"} {
		resp, body = e.post("/v1/auth/device/"+p, map[string]any{"user_code": s2.userCode}, devTok)
		want(t, p+" with device token", resp, body, 403, "reauthentication_required")
	}
}

func TestDeviceSignInNeedsFreshSession(t *testing.T) {
	e := newDeviceEnv(t, "")
	_, tok := e.user("stale", false)
	s := e.start()
	resp, body := e.post("/v1/auth/device/lookup", map[string]any{"user_code": s.userCode}, "")
	want(t, "no token", resp, body, 401, "unauthorized")
	e.exec(`UPDATE auth_tokens SET created_at = now() - interval '16 minutes' WHERE token_hash = $1`, hashToken(tok))
	for _, p := range []string{"lookup", "approve", "deny"} {
		// A malformed code proves the 403 is decided before the body is read.
		resp, body = e.post("/v1/auth/device/"+p, map[string]any{"user_code": "x"}, tok)
		want(t, p+" stale token", resp, body, 403, "reauthentication_required")
	}
	e.exec(`UPDATE auth_tokens SET created_at = now() - interval '14 minutes' WHERE token_hash = $1`, hashToken(tok))
	resp, body = e.post("/v1/auth/device/lookup", map[string]any{"user_code": s.userCode}, tok)
	if resp.StatusCode != 200 {
		t.Fatalf("14-minute-old token: %d %v", resp.StatusCode, body)
	}
}

func TestDeviceSignInDenyAndExpiry(t *testing.T) {
	e := newDeviceEnv(t, "")
	uid, tok := e.user("den", false)

	s := e.start()
	resp, body := e.post("/v1/auth/device/deny", map[string]any{"user_code": s.userCode}, tok)
	want(t, "deny", resp, body, 204, "")
	resp, body = e.pollNow(s.deviceCode)
	want(t, "denied poll", resp, body, 400, "access_denied")
	if e.count(`SELECT count(*) FROM admin_activity WHERE action = 'device_sign_in.denied' AND actor_user_id = $1::uuid`, uid) != 1 {
		t.Fatal("deny not audited")
	}

	// Pending past expires_at: expired for every read and write.
	s = e.start()
	e.exec(`UPDATE device_sign_ins SET expires_at = now() - interval '1 second' WHERE user_code = $1`, strings.ReplaceAll(s.userCode, "-", ""))
	resp, body = e.pollNow(s.deviceCode)
	want(t, "expired pending poll", resp, body, 400, "expired_token")
	for _, p := range []string{"lookup", "approve", "deny"} {
		resp, body = e.post("/v1/auth/device/"+p, map[string]any{"user_code": s.userCode}, tok)
		want(t, p+" expired", resp, body, 404, "not_found")
	}

	// Approved, then expired before collection.
	_, tok2 := e.user("den2", false)
	s = e.start()
	resp, body = e.post("/v1/auth/device/approve", map[string]any{"user_code": s.userCode}, tok2)
	want(t, "approve", resp, body, 204, "")
	e.exec(`UPDATE device_sign_ins SET expires_at = now() - interval '1 second' WHERE user_code = $1`, strings.ReplaceAll(s.userCode, "-", ""))
	resp, body = e.pollNow(s.deviceCode)
	want(t, "expired approved poll", resp, body, 400, "expired_token")
	assertNoDeviceCode(t, e, s.deviceCode)
}

func TestDeviceSignInPasswordChangeExpiresApproval(t *testing.T) {
	e := newDeviceEnv(t, "")
	_, tok := e.user("pw", false)
	s := e.start()
	resp, body := e.post("/v1/auth/device/approve", map[string]any{"user_code": s.userCode}, tok)
	want(t, "approve", resp, body, 204, "")
	resp, body = e.post("/v1/me/password", map[string]any{"current_password": devicePW, "new_password": "a-brand-new-pw-1720"}, tok)
	want(t, "change password", resp, body, 204, "")
	if e.state(s.userCode) != "expired" {
		t.Fatalf("state after password change: %s", e.state(s.userCode))
	}
	resp, body = e.pollNow(s.deviceCode)
	want(t, "poll after password change", resp, body, 400, "expired_token")
}

func TestDeviceSignInDisabledAccountDenies(t *testing.T) {
	e := newDeviceEnv(t, "")
	uid, tok := e.user("dis", false)
	s := e.start()
	resp, body := e.post("/v1/auth/device/approve", map[string]any{"user_code": s.userCode}, tok)
	want(t, "approve", resp, body, 204, "")
	e.exec(`UPDATE users SET disabled_at = now() WHERE id = $1::uuid`, uid)
	resp, body = e.pollNow(s.deviceCode)
	want(t, "poll for disabled account", resp, body, 400, "access_denied")
	if e.state(s.userCode) != "denied" || e.count(`SELECT count(*) FROM auth_tokens WHERE via_device_sign_in`) != 0 ||
		e.count(`SELECT count(*) FROM admin_activity WHERE action <> 'device_sign_in.approved'`) != 0 {
		t.Fatal("a disabled account's approval must deny, mint nothing and audit nothing")
	}

	// Deleting the user cascades; the next poll is expired_token.
	s = e.start()
	_, tok2 := e.user("gone", false)
	resp, body = e.post("/v1/auth/device/approve", map[string]any{"user_code": s.userCode}, tok2)
	want(t, "approve", resp, body, 204, "")
	e.exec(`DELETE FROM users WHERE username = 'gone'`)
	resp, body = e.pollNow(s.deviceCode)
	want(t, "poll after user delete", resp, body, 400, "expired_token")
}

func TestDeviceSignInSlowDown(t *testing.T) {
	e := newDeviceEnv(t, "")
	_, tok := e.user("slow", false)
	s := e.start()
	resp, body := e.poll(s.deviceCode)
	want(t, "first poll", resp, body, 400, "authorization_pending")
	for _, iv := range []float64{10, 15, 20} {
		resp, body = e.poll(s.deviceCode)
		want(t, "fast poll", resp, body, 400, "slow_down")
		if body["interval"] != iv {
			t.Fatalf("slow_down interval: want %v, got %v", iv, body["interval"])
		}
	}
	// A too-fast poll learns nothing, approval included.
	resp, body = e.post("/v1/auth/device/approve", map[string]any{"user_code": s.userCode}, tok)
	want(t, "approve", resp, body, 204, "")
	resp, body = e.poll(s.deviceCode)
	want(t, "fast poll after approve", resp, body, 400, "slow_down")

	// Capped at 60, and the cap writes nothing.
	e.exec(`UPDATE device_sign_ins SET interval_secs = 60 WHERE device_code_hash = $1`, hashToken(s.deviceCode))
	for range 2 {
		resp, body = e.poll(s.deviceCode)
		if errCode(body) != "slow_down" || body["interval"] != float64(60) {
			t.Fatalf("capped slow_down: %d %v", resp.StatusCode, body)
		}
	}

	// interval less 1 s of tolerance: 59 s after the last poll is enough at 60.
	e.exec(`UPDATE device_sign_ins SET last_polled_at = now() - interval '59 seconds' WHERE device_code_hash = $1`, hashToken(s.deviceCode))
	resp, body = e.poll(s.deviceCode)
	if resp.StatusCode != 200 {
		t.Fatalf("poll within tolerance: %d %v", resp.StatusCode, body)
	}
}

// Many concurrent polls of one approved sign-in mint exactly one token.
func TestDeviceSignInConcurrentPollsMintOnce(t *testing.T) {
	e := newDeviceEnv(t, "")
	_, tok := e.user("race", false)
	s := e.start()
	resp, body := e.post("/v1/auth/device/approve", map[string]any{"user_code": s.userCode}, tok)
	want(t, "approve", resp, body, 204, "")

	// Straight at the issue transaction, past the throttle, so this test guards
	// the conditional approved -> issued write itself.
	var row pollResult
	if err := e.pool.QueryRow(context.Background(), `SELECT id::text, user_id::text, stated_device_name FROM device_sign_ins WHERE user_code = $1`,
		strings.ReplaceAll(s.userCode, "-", "")).Scan(&row.row.id, &row.row.userID, &row.row.deviceName); err != nil {
		t.Fatal(err)
	}
	const n = 16
	var wg sync.WaitGroup
	results := make([]pollOutcome, n)
	gate := make(chan struct{})
	for i := range n {
		wg.Add(1)
		go func() {
			defer wg.Done()
			<-gate
			res, err := e.svc.issueDeviceSignIn(context.Background(), row, "")
			if err != nil {
				t.Errorf("issue: %v", err)
			}
			results[i] = res.outcome
		}()
	}
	close(gate)
	wg.Wait()
	issued := 0
	for _, o := range results {
		if o == pollIssued {
			issued++
		}
	}
	if issued != 1 || e.count(`SELECT count(*) FROM auth_tokens WHERE via_device_sign_in`) != 1 {
		t.Fatalf("concurrent issue minted %d (tokens %d), want exactly 1", issued,
			e.count(`SELECT count(*) FROM auth_tokens WHERE via_device_sign_in`))
	}

	// Through HTTP too: the throttle plus the conditional write.
	s = e.start()
	resp, body = e.post("/v1/auth/device/approve", map[string]any{"user_code": s.userCode}, tok)
	want(t, "approve", resp, body, 204, "")
	statuses := make([]int, n)
	gate = make(chan struct{})
	for i := range n {
		wg.Add(1)
		go func() {
			defer wg.Done()
			<-gate
			r, _ := post(t, e.srv.URL+"/v1/auth/device/token", map[string]any{"device_code": s.deviceCode}, "")
			statuses[i] = r.StatusCode
		}()
	}
	close(gate)
	wg.Wait()
	ok := 0
	for _, st := range statuses {
		if st == 200 {
			ok++
		}
	}
	if ok != 1 || e.count(`SELECT count(*) FROM auth_tokens WHERE via_device_sign_in`) != 2 {
		t.Fatalf("concurrent HTTP polls: %d got a token, want 1 (%v)", ok, statuses)
	}
}

// An approve racing a deny: exactly one wins, and the row says which.
func TestDeviceSignInApproveRacesDeny(t *testing.T) {
	e := newDeviceEnv(t, "")
	e.h.deviceStart = newLoginLimiter(1000, time.Millisecond)
	e.h.deviceUserCodeKO = ratelimit.NewFailureLimiter(1000, time.Minute, 16) // the loser is charged each round
	_, tokA := e.user("appr", false)
	_, tokD := e.user("deny", false)
	for round := range 10 {
		s := e.start()
		var wg sync.WaitGroup
		var approve, deny int
		gate := make(chan struct{})
		wg.Add(2)
		go func() {
			defer wg.Done()
			<-gate
			r, _ := post(t, e.srv.URL+"/v1/auth/device/approve", map[string]any{"user_code": s.userCode}, tokA)
			approve = r.StatusCode
		}()
		go func() {
			defer wg.Done()
			<-gate
			r, _ := post(t, e.srv.URL+"/v1/auth/device/deny", map[string]any{"user_code": s.userCode}, tokD)
			deny = r.StatusCode
		}()
		close(gate)
		wg.Wait()
		st := e.state(s.userCode)
		switch {
		case approve == 204 && deny == 404 && st == "approved":
		case approve == 404 && deny == 204 && st == "denied":
		default:
			t.Fatalf("round %d: approve %d, deny %d, state %s: want exactly one winner", round, approve, deny, st)
		}
	}
}

func TestDeviceSignInUserCodeFailureBudget(t *testing.T) {
	e := newDeviceEnv(t, "")
	_, tok := e.user("guess", false)
	s := e.start()
	for _, bad := range []string{"BCDF-GHJ", "AAAA-AAAA", strings.Repeat("B", 33), "BCDF-GHJK-B"} {
		resp, body := e.post("/v1/auth/device/lookup", map[string]any{"user_code": bad}, tok)
		want(t, "malformed "+bad, resp, body, 400, "validation_failed")
	}
	// Malformed codes are not charged: five well-formed misses still answer 404.
	misses := []string{"lookup", "approve", "deny", "lookup", "approve"}
	for _, p := range misses {
		resp, body := e.post("/v1/auth/device/"+p, map[string]any{"user_code": "ZZZZ-ZZZZ"}, tok)
		want(t, p+" miss", resp, body, 404, "not_found")
	}
	resp, body := e.post("/v1/auth/device/lookup", map[string]any{"user_code": s.userCode}, tok)
	want(t, "spent budget", resp, body, 429, "rate_limited")
	if resp.Header.Get("Retry-After") != "600" {
		t.Fatalf("Retry-After: %q", resp.Header.Get("Retry-After"))
	}
	// Per user: another account is unaffected.
	_, tok2 := e.user("other", false)
	resp, body = e.post("/v1/auth/device/lookup", map[string]any{"user_code": s.userCode}, tok2)
	if resp.StatusCode != 200 {
		t.Fatalf("other user: %d %v", resp.StatusCode, body)
	}
}

func TestDeviceSignInStartLimits(t *testing.T) {
	e := newDeviceEnv(t, "")
	for range 5 {
		e.start()
	}
	resp, body := e.post("/v1/auth/device/start", map[string]any{"device_key": "k", "device_name": "n", "platform": "p"}, "")
	want(t, "sixth start", resp, body, 429, "rate_limited")
	if resp.Header.Get("Retry-After") != "60" {
		t.Fatalf("Retry-After: %q", resp.Header.Get("Retry-After"))
	}

	// The instance-wide cap of 1000 live pending rows.
	e.h.deviceStart = newLoginLimiter(1000, time.Millisecond)
	e.exec(`INSERT INTO device_sign_ins (device_code_hash, user_code, device_key, stated_device_name, stated_platform, requested_ip, expires_at)
		SELECT md5(i::text), translate(lpad(i::text, 8, '0'), '0123456789', 'BCDFGHJKLM'), 'k', 'n', 'p', '10.0.0.1', now() + interval '10 minutes'
		FROM generate_series(1, 995) i`)
	before := e.count(`SELECT count(*) FROM device_sign_ins`)
	resp, body = e.post("/v1/auth/device/start", map[string]any{"device_key": "k", "device_name": "n", "platform": "p"}, "")
	want(t, "at the pending cap", resp, body, 429, "rate_limited")
	if e.count(`SELECT count(*) FROM device_sign_ins`) != before {
		t.Fatal("refused start wrote a row")
	}
	e.exec(`UPDATE device_sign_ins SET expires_at = now() - interval '1 second' WHERE device_key = 'k'`)
	resp, body = e.post("/v1/auth/device/start", map[string]any{"device_key": "k", "device_name": "n", "platform": "p"}, "")
	if resp.StatusCode != 200 {
		t.Fatalf("start after the pending rows expired: %d %v", resp.StatusCode, body)
	}
}

func TestDeviceSignInUnknownDeviceCodeLimit(t *testing.T) {
	e := newDeviceEnv(t, "")
	s := e.start()
	for i := range 10 {
		resp, body := e.poll("unknown-" + strings.Repeat("x", i))
		want(t, "unknown poll", resp, body, 400, "expired_token")
	}
	resp, body := e.poll("unknown-again")
	want(t, "11th unknown poll", resp, body, 429, "rate_limited")
	if resp.Header.Get("Retry-After") != "6" {
		t.Fatalf("Retry-After: %q", resp.Header.Get("Retry-After"))
	}
	// Charged only by unknown codes: a real one still polls.
	resp, body = e.poll(s.deviceCode)
	want(t, "known poll", resp, body, 400, "authorization_pending")
}

func TestDeviceSignInUnknownDeviceCodeLimitBySource(t *testing.T) {
	h := NewHandler(testService(t, testDB(t)), nil)
	mux := http.NewServeMux()
	h.Register(mux)
	poll := func(addr string) int {
		r := httptest.NewRequest(http.MethodPost, "https://example.test/v1/auth/device/token",
			strings.NewReader(`{"device_code":"unknown"}`))
		r.RemoteAddr = addr
		w := httptest.NewRecorder()
		mux.ServeHTTP(w, r)
		return w.Code
	}
	for _, tc := range []struct {
		name, first, sameSource, otherSource string
	}{
		{"IPv6 prefix", "[2001:db8:1:2::1]:5000", "[2001:db8:1:2::2]:5001", "[2001:db8:1:3::1]:5000"},
		{"IPv4 address", "192.0.2.1:5000", "192.0.2.1:5001", "192.0.2.2:5000"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			for i := range 10 {
				if got := poll(tc.first); got != http.StatusBadRequest {
					t.Fatalf("poll %d status = %d, want 400", i+1, got)
				}
			}
			if got := poll(tc.sameSource); got != http.StatusTooManyRequests {
				t.Errorf("same source status = %d, want 429", got)
			}
			if got := poll(tc.otherSource); got != http.StatusBadRequest {
				t.Errorf("other source status = %d, want 400", got)
			}
		})
	}
}

func TestDeviceSignInStartValidationAndGate(t *testing.T) {
	e := newDeviceEnv(t, "2.0.0")
	e.h.deviceStart = newLoginLimiter(1000, time.Millisecond)
	ok := map[string]any{"device_key": "k", "device_name": "TV", "platform": "tvos"}
	with := func(k string, v any) map[string]any {
		m := map[string]any{}
		for a, b := range ok {
			m[a] = b
		}
		if v == nil {
			delete(m, k)
		} else {
			m[k] = v
		}
		return m
	}
	for name, body := range map[string]map[string]any{
		"no key":          with("device_key", nil),
		"long key":        with("device_key", strings.Repeat("k", 129)),
		"blank name":      with("device_name", "   "),
		"long name":       with("device_name", strings.Repeat("n", 65)),
		"bidi override":   with("device_name", "TV\u202e"),
		"control char":    with("device_name", "T\x07V"),
		"line separator":  with("device_name", "T\u2028V"),
		"private use":     with("device_name", "T\ue000V"),
		"unassigned":      with("device_name", "T\U000E0080V"),
		"upper platform":  with("platform", "TVOS"),
		"loose version":   with("client_version", "1.2"),
		"unknown field":   with("evil", "x"),
		"empty version":   with("client_version", ""),
		"version garbage": with("client_version", "1.2.3-beta"),
	} {
		resp, b := e.post("/v1/auth/device/start", body, "")
		want(t, name, resp, b, 400, "validation_failed")
	}
	resp, b := e.post("/v1/auth/device/start", with("client_version", "1.9.9"), "")
	if resp.StatusCode != 426 || errCode(b) != "client_too_old" || b["min_client_version"] != "2.0.0" {
		t.Fatalf("old client: %d %v", resp.StatusCode, b)
	}
	if e.count(`SELECT count(*) FROM device_sign_ins`) != 0 {
		t.Fatal("a refused start wrote a row")
	}
	resp, b = e.post("/v1/auth/device/start", with("device_name", "Wohnzimmer-Fernseher 📺"), "")
	if resp.StatusCode != 200 {
		t.Fatalf("no version, emoji name: %d %v", resp.StatusCode, b)
	}
	resp, b = e.post("/v1/auth/device/token", map[string]any{}, "")
	want(t, "poll without device_code", resp, b, 400, "validation_failed")
}

func TestDeviceSignInRefusedOverPlainHTTP(t *testing.T) {
	e := newDeviceEnv(t, "")
	mux := http.NewServeMux()
	e.h.Register(mux)
	plain := httptest.NewServer(mux)
	defer plain.Close()
	for _, p := range []string{"start", "token"} {
		r, err := http.Post(plain.URL+"/v1/auth/device/"+p, "application/json", strings.NewReader(`{}`))
		if err != nil {
			t.Fatal(err)
		}
		r.Body.Close()
		if r.StatusCode != 403 {
			t.Fatalf("%s over plain HTTP: %d", p, r.StatusCode)
		}
	}
}

func TestSweepDeviceSignIns(t *testing.T) {
	e := newDeviceEnv(t, "")
	e.exec(`INSERT INTO device_sign_ins (device_code_hash, user_code, device_key, stated_device_name, stated_platform, requested_ip, expires_at)
		VALUES ('a', 'BBBBBBBB', 'k', 'n', 'p', '10.0.0.1', now() - interval '61 minutes'),
		       ('b', 'CCCCCCCC', 'k', 'n', 'p', '10.0.0.1', now() - interval '59 minutes')`)
	n, err := e.svc.SweepDeviceSignIns(context.Background())
	if err != nil || n != 1 || e.count(`SELECT count(*) FROM device_sign_ins WHERE device_code_hash = 'b'`) != 1 {
		t.Fatalf("sweep = (%d, %v), want 1 and the recent row kept", n, err)
	}
}

// A password change racing an approve: either the change commits first and the
// approve is refused, or the approve commits first and the sweep expires it.
// Never an approval that survives the change.
func TestDeviceSignInApproveRacesPasswordChange(t *testing.T) {
	e := newDeviceEnv(t, "")
	e.h.deviceStart = newLoginLimiter(1000, time.Millisecond)
	uid, _ := e.user("racepw", false)
	ctx := context.Background()
	bad := 0
	for round := range 100 {
		s := e.start()
		tok, hash, err := generateToken()
		if err != nil {
			t.Fatal(err)
		}
		e.exec(`INSERT INTO auth_tokens (user_id, token_hash, expires_at) VALUES ($1::uuid, $2, now() + interval '1 hour')`, uid, hash)
		var cur string
		if err := e.pool.QueryRow(ctx, `SELECT password_hash FROM users WHERE id = $1::uuid`, uid).Scan(&cur); err != nil {
			t.Fatal(err)
		}
		var wg sync.WaitGroup
		gate := make(chan struct{})
		wg.Add(2)
		go func() {
			defer wg.Done()
			<-gate
			time.Sleep(time.Duration(rand.IntN(4000)) * time.Microsecond)
			if err := e.svc.store.rotatePassword(ctx, uid, cur, fmt.Sprintf("rotated-%d", round)); err != nil {
				t.Errorf("rotate: %v", err)
			}
		}()
		go func() {
			defer wg.Done()
			<-gate
			time.Sleep(time.Duration(rand.IntN(4000)) * time.Microsecond)
			r, body := post(t, e.srv.URL+"/v1/auth/device/approve", map[string]any{"user_code": s.userCode}, tok)
			if r.StatusCode != 204 && r.StatusCode != 401 {
				t.Errorf("approve during a password change: %d %v; want 204 or 401", r.StatusCode, body)
			}
		}()
		close(gate)
		wg.Wait()
		if e.state(s.userCode) == "approved" {
			bad++
		}
	}
	if bad != 0 {
		t.Fatalf("%d of 100 rounds left an approval standing after the password change", bad)
	}
}

// Concurrent misses on one account: at most 5 reach the look-up.
func TestDeviceSignInConcurrentMissesBounded(t *testing.T) {
	e := newDeviceEnv(t, "")
	_, tok := e.user("burst", false)
	const n = 30
	var wg sync.WaitGroup
	var mu sync.Mutex
	codes := map[int]int{}
	gate := make(chan struct{})
	for range n {
		wg.Add(1)
		go func() {
			defer wg.Done()
			<-gate
			r, _ := post(t, e.srv.URL+"/v1/auth/device/lookup", map[string]any{"user_code": "ZZZZ-ZZZZ"}, tok)
			mu.Lock()
			codes[r.StatusCode]++
			mu.Unlock()
		}()
	}
	close(gate)
	wg.Wait()
	if codes[404] > 5 || codes[404]+codes[429] != n {
		t.Fatalf("parallel misses: %v; want at most 5 reaching the look-up (404), the rest 429", codes)
	}
}

// holdRow locks a sign-in row in its own transaction until release is called;
// commit=false rolls back, the case where a waiter sees no new row version.
func (e *deviceEnv) holdRow(uc, sql string) (release func(commit bool)) {
	e.t.Helper()
	ctx := context.Background()
	tx, err := e.pool.Begin(ctx)
	if err != nil {
		e.t.Fatal(err)
	}
	if _, err := tx.Exec(ctx, sql, strings.ReplaceAll(uc, "-", "")); err != nil {
		e.t.Fatal(err)
	}
	return func(commit bool) {
		if commit {
			_ = tx.Commit(ctx)
		} else {
			_ = tx.Rollback(ctx)
		}
	}
}

const lockRowSQL = `SELECT 1 FROM device_sign_ins WHERE user_code = $1 FOR UPDATE`

// expireSoon sets expires_at 400 ms ahead; waitPast sleeps until it is behind.
func (e *deviceEnv) expireSoon(uc string) {
	e.exec(`UPDATE device_sign_ins SET expires_at = clock_timestamp() + interval '400 milliseconds' WHERE user_code = $1`,
		strings.ReplaceAll(uc, "-", ""))
}

func waitPast() { time.Sleep(900 * time.Millisecond) }

// A decision that waited on the row lock past expires_at must find the row expired.
func TestDeviceSignInApproveAfterDeadlineRefused(t *testing.T) {
	e := newDeviceEnv(t, "")
	_, tok := e.user("late", false)
	for _, path := range []string{"approve", "deny"} {
		s := e.start()
		e.expireSoon(s.userCode)
		release := e.holdRow(s.userCode, lockRowSQL)
		done := make(chan int)
		go func() {
			r, _ := post(t, e.srv.URL+"/v1/auth/device/"+path, map[string]any{"user_code": s.userCode}, tok)
			done <- r.StatusCode
		}()
		waitPast()
		release(false)
		if st := <-done; st != 404 || e.state(s.userCode) != "pending" {
			t.Fatalf("%s that waited past expires_at: %d, state %s; want 404 and the row untouched", path, st, e.state(s.userCode))
		}
	}
}

func TestDeviceSignInIssueAfterDeadlineRefused(t *testing.T) {
	e := newDeviceEnv(t, "")
	uid, tok := e.user("lateissue", false)
	s := e.start()
	resp, body := e.post("/v1/auth/device/approve", map[string]any{"user_code": s.userCode}, tok)
	want(t, "approve", resp, body, 204, "")
	var row pollResult
	if err := e.pool.QueryRow(context.Background(), `SELECT id::text FROM device_sign_ins WHERE user_code = $1`,
		strings.ReplaceAll(s.userCode, "-", "")).Scan(&row.row.id); err != nil {
		t.Fatal(err)
	}
	row.row.userID = uid
	e.expireSoon(s.userCode)
	release := e.holdRow(s.userCode, lockRowSQL)
	done := make(chan pollOutcome)
	go func() {
		res, err := e.svc.issueDeviceSignIn(context.Background(), row, "")
		if err != nil {
			t.Errorf("issue: %v", err)
		}
		done <- res.outcome
	}()
	waitPast()
	release(false)
	if o := <-done; o != pollExpired || e.count(`SELECT count(*) FROM auth_tokens WHERE via_device_sign_in`) != 0 {
		t.Fatalf("issue that waited past expires_at: outcome %d; want expired and no token", o)
	}
}

// An approval past expires_at whose account is now disabled is expired, not denied.
func TestDeviceSignInDisabledButExpiredIsExpired(t *testing.T) {
	e := newDeviceEnv(t, "")
	uid, tok := e.user("disexp", false)
	s := e.start()
	resp, body := e.post("/v1/auth/device/approve", map[string]any{"user_code": s.userCode}, tok)
	want(t, "approve", resp, body, 204, "")
	e.exec(`UPDATE users SET disabled_at = now() WHERE id = $1::uuid`, uid)
	e.exec(`UPDATE device_sign_ins SET expires_at = now() - interval '1 second' WHERE user_code = $1`, strings.ReplaceAll(s.userCode, "-", ""))
	var row pollResult
	if err := e.pool.QueryRow(context.Background(), `SELECT id::text FROM device_sign_ins WHERE user_code = $1`,
		strings.ReplaceAll(s.userCode, "-", "")).Scan(&row.row.id); err != nil {
		t.Fatal(err)
	}
	row.row.userID = uid
	res, err := e.svc.issueDeviceSignIn(context.Background(), row, "")
	if err != nil || res.outcome != pollExpired || e.state(s.userCode) != "approved" {
		t.Fatalf("disabled and expired: outcome %d, state %s, %v; want expired with nothing written", res.outcome, e.state(s.userCode), err)
	}
}

// A slow_down that waited on a concurrent raise to 60 answers 60, not its snapshot's 55.
func TestDeviceSignInSlowDownAfterConcurrentRaise(t *testing.T) {
	e := newDeviceEnv(t, "")
	s := e.start()
	e.exec(`UPDATE device_sign_ins SET interval_secs = 55, last_polled_at = now() WHERE device_code_hash = $1`, hashToken(s.deviceCode))
	release := e.holdRow(s.userCode, `UPDATE device_sign_ins SET interval_secs = 60 WHERE user_code = $1`)
	done := make(chan map[string]any)
	go func() {
		_, body := e.poll(s.deviceCode)
		done <- body
	}()
	time.Sleep(300 * time.Millisecond)
	release(true)
	body := <-done
	if errCode(body) != "slow_down" || body["interval"] != float64(60) {
		t.Fatalf("slow_down after a concurrent raise: %v; want interval 60", body)
	}
}
