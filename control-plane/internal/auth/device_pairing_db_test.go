package auth

import (
	"context"
	"fmt"
	"math/rand/v2"
	"net/http"
	"regexp"
	"strings"
	"sync"
	"testing"
	"time"
)

var qrURLRe = regexp.MustCompile(`^https://[^/?#]+/app/device-pair#pair=([A-Za-z0-9_-]{43})$`)

type pairing struct{ id, secret string }

func (e *deviceEnv) startPairing(tok string) pairing {
	e.t.Helper()
	resp, body := e.post("/v1/auth/device/pairings", nil, tok)
	if resp.StatusCode != http.StatusCreated {
		e.t.Fatalf("start pairing: %d %v", resp.StatusCode, body)
	}
	m := qrURLRe.FindStringSubmatch(body["qr"].(map[string]any)["url"].(string))
	if m == nil {
		e.t.Fatalf("qr url: %v", body["qr"])
	}
	return pairing{body["pairing"].(map[string]any)["id"].(string), m[1]}
}

func (e *deviceEnv) redeem(secret, name string) (*http.Response, map[string]any) {
	e.t.Helper()
	return e.post("/v1/auth/device/redeem", map[string]any{
		"pairing_secret": secret, "device_key": "phone-" + name, "device_name": name, "platform": "ios",
	}, "")
}

// redeemed starts a pairing and redeems it; it returns the phone's device_code and match code.
func (e *deviceEnv) redeemed(tok string) (pairing, string, string) {
	e.t.Helper()
	p := e.startPairing(tok)
	resp, body := e.redeem(p.secret, "Ada's iPhone")
	if resp.StatusCode != 200 {
		e.t.Fatalf("redeem: %d %v", resp.StatusCode, body)
	}
	return p, body["device_code"].(string), body["match_code"].(string)
}

func (e *deviceEnv) pairingGet(id, tok string) (*http.Response, map[string]any) {
	e.t.Helper()
	resp, body := get(e.t, e.srv.URL+"/v1/auth/device/pairings/"+id, tok)
	if p, ok := body["pairing"].(map[string]any); ok {
		return resp, p
	}
	return resp, body
}

func (e *deviceEnv) pairingPost(id, verb, tok string, body any) (*http.Response, map[string]any) {
	e.t.Helper()
	return e.post("/v1/auth/device/pairings/"+id+"/"+verb, body, tok)
}

func (e *deviceEnv) pairPollNow(dc string) (*http.Response, map[string]any) {
	e.t.Helper()
	e.exec(`UPDATE device_pairings SET last_polled_at = NULL WHERE device_code_hash = $1`, hashToken(dc))
	return e.poll(dc)
}

func (e *deviceEnv) pairingCol(id, col string) string {
	e.t.Helper()
	var v *string
	if err := e.pool.QueryRow(context.Background(), `SELECT `+col+`::text FROM device_pairings WHERE id = $1::uuid`, id).Scan(&v); err != nil {
		e.t.Fatalf("%s: %v", col, err)
	}
	if v == nil {
		return ""
	}
	return *v
}

func otherCode(c string) string {
	if c == "0000" {
		return "0001"
	}
	return "0000"
}

func TestPairingFlow(t *testing.T) {
	e := newDeviceEnv(t, "")
	uid, tok := e.user("owner", true) // an admin owner: the phone still gets role user

	resp, body := e.post("/v1/auth/device/pairings", nil, tok)
	if resp.StatusCode != 201 || resp.Header.Get("Cache-Control") != "no-store" {
		t.Fatalf("start: %d %v", resp.StatusCode, body)
	}
	pw := body["pairing"].(map[string]any)
	if pw["state"] != "pending" || pw["account_username"] != "owner" || pw["interval"] != float64(2) ||
		pw["device"] != nil || pw["match_attempts_left"] != float64(3) || pw["contest"] != nil ||
		pw["issued_device_id"] != nil || pw["denied_reason"] != nil {
		t.Fatalf("start pairing body: %v", pw)
	}
	m := qrURLRe.FindStringSubmatch(body["qr"].(map[string]any)["url"].(string))
	if m == nil || !strings.HasPrefix(body["qr"].(map[string]any)["url"].(string), "https://"+strings.TrimPrefix(e.srv.URL, "https://")+"/") {
		t.Fatalf("qr: %v", body["qr"])
	}
	qrExp, _ := time.Parse(time.RFC3339Nano, body["qr"].(map[string]any)["expires_at"].(string))
	pExp, _ := time.Parse(time.RFC3339Nano, pw["expires_at"].(string))
	if d := time.Until(qrExp); d < 50*time.Second || d > 61*time.Second {
		t.Fatalf("qr lives %v, want 60 s", d)
	}
	if d := time.Until(pExp); d < 590*time.Second || d > 601*time.Second {
		t.Fatalf("pairing lives %v, want 600 s", d)
	}
	p := pairing{pw["id"].(string), m[1]}

	resp, body = e.redeem(p.secret, "Ada's iPhone")
	if resp.StatusCode != 200 || resp.Header.Get("Cache-Control") != "no-store" {
		t.Fatalf("redeem: %d %v", resp.StatusCode, body)
	}
	dc, mc := body["device_code"].(string), body["match_code"].(string)
	if len(dc) != 43 || !matchCodeRe.MatchString(mc) || body["interval"] != float64(5) ||
		body["expires_in"].(float64) < 590 || body["expires_in"].(float64) > 600 {
		t.Fatalf("redeem body: %v", body)
	}

	resp, got := e.pairingGet(p.id, tok)
	dev, _ := got["device"].(map[string]any)
	if resp.StatusCode != 200 || got["state"] != "redeemed" || dev["stated_device_name"] != "Ada's iPhone" ||
		dev["stated_platform"] != "ios" || dev["requested_ip"] != "127.0.0.1" || dev["stated_client_version"] != nil {
		t.Fatalf("screen poll after redeem: %d %v", resp.StatusCode, got)
	}
	if _, leaked := dev["match_code"]; leaked {
		t.Fatal("the screen was served the match code")
	}
	if _, leaked := got["match_code"]; leaked {
		t.Fatal("the screen was served the match code")
	}

	resp, body = e.poll(dc)
	want(t, "phone poll while redeemed", resp, body, 400, "authorization_pending")
	resp, body = e.pairingPost(p.id, "approve", tok, map[string]any{"match_code": otherCode(mc)})
	if resp.StatusCode != 409 || errCode(body) != "match_code_mismatch" || body["attempts_left"] != float64(2) {
		t.Fatalf("wrong code: %d %v", resp.StatusCode, body)
	}
	resp, body = e.pairingPost(p.id, "approve", tok, map[string]any{"match_code": "12a4"})
	want(t, "malformed code", resp, body, 400, "validation_failed")
	resp, body = e.pairingPost(p.id, "approve", tok, map[string]any{"match_code": mc})
	want(t, "approve", resp, body, 204, "")
	if _, got = e.pairingGet(p.id, tok); got["state"] != "approved" || got["match_attempts_left"] != float64(2) {
		t.Fatalf("after approve: %v", got)
	}

	resp, body = e.pairPollNow(dc)
	if resp.StatusCode != 200 || body["user"].(map[string]any)["role"] != "admin" {
		t.Fatalf("issuing poll: %d %v", resp.StatusCode, body)
	}
	phoneTok := body["access_token"].(string)
	resp, body = get(t, e.srv.URL+"/v1/users", phoneTok)
	want(t, "phone token on an admin route", resp, body, 403, "forbidden")
	resp, body = e.post("/v1/auth/device/pairings", nil, phoneTok)
	want(t, "phone token starting a pairing", resp, body, 403, "reauthentication_required")

	_, got = e.pairingGet(p.id, tok)
	var devID string
	if err := e.pool.QueryRow(context.Background(), `SELECT d.id::text FROM auth_tokens t JOIN user_devices d ON d.id = t.device_id
		WHERE t.token_hash = $1 AND t.via_device_sign_in AND d.name = 'Ada''s iPhone' AND NOT d.trusted`, hashToken(phoneTok)).Scan(&devID); err != nil {
		t.Fatalf("phone token is not a device-bound via_device_sign_in token: %v", err)
	}
	if got["state"] != "issued" || got["issued_device_id"] != devID {
		t.Fatalf("after issue: %v", got)
	}
	resp, body = e.pairPollNow(dc)
	want(t, "poll after issue", resp, body, 400, "expired_token")

	if n := e.count(`SELECT count(*) FROM admin_activity WHERE target_type = 'device_pairing' AND actor_user_id = $1::uuid
		AND action IN ('device_pairing.approved','device_pairing.issued')`, uid); n != 2 {
		t.Fatalf("audit rows: %d, want approved and issued", n)
	}
	assertNoPairingSecrets(t, e, p.secret, dc)
}

func assertNoPairingSecrets(t *testing.T, e *deviceEnv, secrets ...string) {
	t.Helper()
	logs := e.logs.String()
	if logs == "" {
		t.Fatal("no logs captured; the check proves nothing")
	}
	for _, s := range secrets {
		if strings.Contains(logs, s) {
			t.Fatal("a pairing secret or device_code appears in the logs")
		}
		if e.count(`SELECT count(*) FROM admin_activity WHERE details::text LIKE '%' || $1 || '%' OR details::text LIKE '%' || $2 || '%'`,
			s, hashToken(s)) != 0 {
			t.Fatal("a secret or its hash appears in an audit record")
		}
		if e.count(`SELECT count(*) FROM device_pairings p WHERE row_to_json(p)::text LIKE '%' || $1 || '%'`, s) != 0 {
			t.Fatal("a secret is stored in plaintext")
		}
	}
}

// Concurrent wrong codes: exactly three are counted, the third denies.
func TestPairingThreeWrongCodesUnderConcurrency(t *testing.T) {
	e := newDeviceEnv(t, "")
	_, tok := e.user("strikes", false)
	p, dc, mc := e.redeemed(tok)
	const n = 12
	var wg sync.WaitGroup
	var mu sync.Mutex
	left := map[float64]int{}
	conflicts := 0
	gate := make(chan struct{})
	for range n {
		wg.Add(1)
		go func() {
			defer wg.Done()
			<-gate
			r, b := post(t, e.srv.URL+"/v1/auth/device/pairings/"+p.id+"/approve", map[string]any{"match_code": otherCode(mc)}, tok)
			mu.Lock()
			defer mu.Unlock()
			switch {
			case r.StatusCode == 409 && errCode(b) == "match_code_mismatch":
				left[b["attempts_left"].(float64)]++
			case r.StatusCode == 409 && errCode(b) == "conflict":
				conflicts++
			default:
				t.Errorf("wrong code: %d %v", r.StatusCode, b)
			}
		}()
	}
	close(gate)
	wg.Wait()
	if len(left) != 3 || left[2] != 1 || left[1] != 1 || left[0] != 1 || conflicts != n-3 {
		t.Fatalf("mismatches by attempts_left %v, conflicts %d; want exactly one each of 2, 1, 0", left, conflicts)
	}
	if e.pairingCol(p.id, "state") != "denied" || e.pairingCol(p.id, "denied_reason") != "match_failed" {
		t.Fatal("the third wrong code must deny with match_failed")
	}
	resp, body := e.pairingPost(p.id, "approve", tok, map[string]any{"match_code": mc})
	want(t, "right code after three wrong", resp, body, 409, "conflict")
	resp, body = e.pairPollNow(dc)
	want(t, "phone poll after match_failed", resp, body, 400, "access_denied")
	if e.count(`SELECT count(*) FROM admin_activity WHERE action = 'device_pairing.denied' AND details->>'denied_reason' = 'match_failed'`) != 1 {
		t.Fatal("match_failed not audited exactly once")
	}
}

func TestPairingContest(t *testing.T) {
	e := newDeviceEnv(t, "")
	_, tok := e.user("contest", false)
	p, dc, _ := e.redeemed(tok)
	resp, body := e.redeem(p.secret, "Mallory's phone")
	want(t, "second redeem", resp, body, 400, "expired_token")
	_, got := e.pairingGet(p.id, tok)
	c, _ := got["contest"].(map[string]any)
	if got["state"] != "denied" || got["denied_reason"] != "contested" || c["stated_device_name"] != "Mallory's phone" ||
		c["requested_ip"] != "127.0.0.1" || c["contested_at"] == nil {
		t.Fatalf("after contest: %v", got)
	}
	resp, body = e.pairPollNow(dc)
	want(t, "first phone after contest", resp, body, 400, "access_denied")
	resp, body = e.redeem(p.secret, "Third phone")
	want(t, "third redeem", resp, body, 400, "expired_token")
	if _, got = e.pairingGet(p.id, tok); got["contest"].(map[string]any)["stated_device_name"] != "Mallory's phone" {
		t.Fatal("the first contest must be kept")
	}
	if e.count(`SELECT count(*) FROM admin_activity WHERE action = 'device_pairing.contested'`) != 1 {
		t.Fatal("contest not audited exactly once")
	}

	// A contest after the issue changes nothing but is recorded, so the screen can offer Revoke.
	p, dc, mc := e.redeemed(tok)
	resp, body = e.pairingPost(p.id, "approve", tok, map[string]any{"match_code": mc})
	want(t, "approve", resp, body, 204, "")
	if resp, body = e.pairPollNow(dc); resp.StatusCode != 200 {
		t.Fatalf("issue: %d %v", resp.StatusCode, body)
	}
	resp, body = e.redeem(p.secret, "Late copier")
	want(t, "redeem after issue", resp, body, 400, "expired_token")
	_, got = e.pairingGet(p.id, tok)
	if got["state"] != "issued" || got["issued_device_id"] == nil || got["contest"] == nil {
		t.Fatalf("contest after issue: %v", got)
	}
}

func TestPairingRefreshRotatesSecret(t *testing.T) {
	e := newDeviceEnv(t, "")
	_, tok := e.user("rotate", false)
	p := e.startPairing(tok)
	resp, body := e.pairingPost(p.id, "refresh", tok, nil)
	want(t, "refresh at once", resp, body, 429, "rate_limited")
	if ra := resp.Header.Get("Retry-After"); ra == "" || ra == "0" || len(ra) > 2 {
		t.Fatalf("Retry-After: %q", ra)
	}
	e.exec(`UPDATE device_pairings SET qr_issued_at = now() - interval '11 seconds' WHERE id = $1::uuid`, p.id)
	resp, body = e.pairingPost(p.id, "refresh", tok, nil)
	if resp.StatusCode != 200 || resp.Header.Get("Cache-Control") != "no-store" {
		t.Fatalf("refresh: %d %v", resp.StatusCode, body)
	}
	m := qrURLRe.FindStringSubmatch(body["qr"].(map[string]any)["url"].(string))
	if m == nil || m[1] == p.secret {
		t.Fatalf("refresh must hand out a new secret: %v", body)
	}
	resp, body = e.redeem(p.secret, "old")
	want(t, "the replaced secret", resp, body, 400, "expired_token")
	resp, body = e.redeem(m[1], "new")
	if resp.StatusCode != 200 {
		t.Fatalf("the new secret: %d %v", resp.StatusCode, body)
	}
	resp, body = e.pairingPost(p.id, "refresh", tok, nil)
	want(t, "refresh after redeem", resp, body, 409, "conflict")

	// Capped at the pairing's expires_at.
	p = e.startPairing(tok)
	e.exec(`UPDATE device_pairings SET qr_issued_at = now() - interval '11 seconds', expires_at = now() + interval '20 seconds' WHERE id = $1::uuid`, p.id)
	resp, body = e.pairingPost(p.id, "refresh", tok, nil)
	_, got := e.pairingGet(p.id, tok)
	if resp.StatusCode != 200 || body["qr"].(map[string]any)["expires_at"] != got["expires_at"] {
		t.Fatalf("capped refresh: %v vs pairing %v", body, got["expires_at"])
	}

	// A secret past qr_expires_at no longer redeems; the pairing stays pending.
	p = e.startPairing(tok)
	e.exec(`UPDATE device_pairings SET qr_expires_at = now() - interval '1 second' WHERE id = $1::uuid`, p.id)
	resp, body = e.redeem(p.secret, "late")
	want(t, "expired secret", resp, body, 400, "expired_token")
	if _, got = e.pairingGet(p.id, tok); got["state"] != "pending" {
		t.Fatalf("pairing after an expired secret: %v", got)
	}
}

// Only the starting token reads, refreshes, approves or denies; the same user's other token gets 404.
func TestPairingBoundToStartingToken(t *testing.T) {
	e := newDeviceEnv(t, "")
	_, tok := e.user("bound", false)
	tok2, err := e.svc.Login(context.Background(), "bound@device.test", devicePW, "")
	if err != nil {
		t.Fatal(err)
	}
	_, stranger := e.user("stranger", false)
	p, _, mc := e.redeemed(tok)
	for _, other := range []string{tok2.Plaintext, stranger} {
		resp, body := e.pairingGet(p.id, other)
		want(t, "read with another token", resp, body, 404, "not_found")
		for verb, b := range map[string]any{"refresh": nil, "approve": map[string]any{"match_code": mc}, "deny": nil} {
			resp, body = e.pairingPost(p.id, verb, other, b)
			want(t, verb+" with another token", resp, body, 404, "not_found")
		}
	}
	resp, body := e.pairingGet("not-a-uuid", tok)
	want(t, "malformed id", resp, body, 404, "not_found")
	if e.pairingCol(p.id, "state") != "redeemed" || e.pairingCol(p.id, "match_attempts") != "0" {
		t.Fatal("another token changed the pairing")
	}

	// Start needs a fresh normal session.
	e.exec(`UPDATE auth_tokens SET created_at = now() - interval '16 minutes' WHERE token_hash = $1`, hashToken(tok2.Plaintext))
	resp, body = e.post("/v1/auth/device/pairings", nil, tok2.Plaintext)
	want(t, "start with a stale token", resp, body, 403, "reauthentication_required")
	resp, body = e.post("/v1/auth/device/pairings", nil, "")
	want(t, "start without a token", resp, body, 401, "unauthorized")
}

func TestPairingDeny(t *testing.T) {
	e := newDeviceEnv(t, "")
	_, tok := e.user("denier", false)

	p := e.startPairing(tok) // cancel: no audit, the secret then dies
	resp, body := e.pairingPost(p.id, "deny", tok, nil)
	want(t, "cancel", resp, body, 204, "")
	resp, body = e.redeem(p.secret, "after cancel")
	want(t, "redeem after cancel", resp, body, 400, "expired_token")
	resp, body = e.pairingPost(p.id, "deny", tok, nil)
	want(t, "deny twice", resp, body, 409, "conflict")

	p, dc, _ := e.redeemed(tok)
	resp, body = e.pairingPost(p.id, "deny", tok, nil)
	want(t, "deny redeemed", resp, body, 204, "")
	resp, body = e.pairPollNow(dc)
	want(t, "phone after deny", resp, body, 400, "access_denied")

	p, dc, mc := e.redeemed(tok) // withdraw an approval the phone has not collected
	resp, body = e.pairingPost(p.id, "approve", tok, map[string]any{"match_code": mc})
	want(t, "approve", resp, body, 204, "")
	resp, body = e.pairingPost(p.id, "deny", tok, nil)
	want(t, "withdraw", resp, body, 204, "")
	resp, body = e.pairPollNow(dc)
	want(t, "phone after withdraw", resp, body, 400, "access_denied")
	if e.count(`SELECT count(*) FROM admin_activity WHERE action = 'device_pairing.denied' AND details->>'denied_reason' = 'owner'`) != 2 {
		t.Fatal("want two owner denials audited (redeemed and approved), none for the cancel")
	}
}

func TestPairingExpiryAndStartingTokenEnd(t *testing.T) {
	e := newDeviceEnv(t, "")
	_, tok := e.user("ender", false)
	p, dc, mc := e.redeemed(tok)
	e.exec(`UPDATE device_pairings SET expires_at = now() - interval '1 second' WHERE id = $1::uuid`, p.id)
	_, got := e.pairingGet(p.id, tok)
	if got["state"] != "expired" {
		t.Fatalf("past expires_at reads %v", got["state"])
	}
	resp, body := e.pairingPost(p.id, "approve", tok, map[string]any{"match_code": mc})
	want(t, "approve expired", resp, body, 409, "conflict")
	resp, body = e.pairPollNow(dc)
	want(t, "phone after expiry", resp, body, 400, "expired_token")

	// The starting token logs out: every pairing it started is expired from then on.
	_, tok2 := e.user("ender2", false)
	p, dc, _ = e.redeemed(tok2)
	if r, _ := e.post("/v1/auth/logout", nil, tok2); r.StatusCode != 204 {
		t.Fatalf("logout: %d", r.StatusCode)
	}
	resp, body = e.pairPollNow(dc)
	want(t, "phone after the screen logged out", resp, body, 400, "expired_token")
	resp, body = e.redeem(p.secret, "again")
	want(t, "redeem after logout", resp, body, 400, "expired_token") // a redeemed row: recorded, not contested
	if e.pairingCol(p.id, "state") != "redeemed" {
		t.Fatal("an ended pairing must not be written by a later redeem")
	}
}

func TestPairingPasswordChangeSweeps(t *testing.T) {
	e := newDeviceEnv(t, "")
	_, tok := e.user("pwsweep", false)
	pending := e.startPairing(tok)
	p, dc, mc := e.redeemed(tok)
	resp, body := e.pairingPost(p.id, "approve", tok, map[string]any{"match_code": mc})
	want(t, "approve", resp, body, 204, "")
	resp, body = e.post("/v1/me/password", map[string]any{"current_password": devicePW, "new_password": "another-pw-for-1727"}, tok)
	want(t, "change password", resp, body, 204, "")
	if e.pairingCol(p.id, "state") != "expired" || e.pairingCol(pending.id, "state") != "expired" {
		t.Fatal("the password change must expire every live pairing")
	}
	resp, body = e.pairPollNow(dc)
	want(t, "phone after password change", resp, body, 400, "expired_token")
}

func TestPairingDisabledOwnerDenies(t *testing.T) {
	e := newDeviceEnv(t, "")
	uid, tok := e.user("disowner", false)
	p, dc, mc := e.redeemed(tok)
	resp, body := e.pairingPost(p.id, "approve", tok, map[string]any{"match_code": mc})
	want(t, "approve", resp, body, 204, "")
	e.exec(`UPDATE users SET disabled_at = now() WHERE id = $1::uuid`, uid)
	resp, body = e.pairPollNow(dc)
	want(t, "poll for a disabled owner", resp, body, 400, "access_denied")
	if e.pairingCol(p.id, "denied_reason") != "account_disabled" || e.count(`SELECT count(*) FROM auth_tokens WHERE via_device_sign_in`) != 0 {
		t.Fatal("want account_disabled and no token")
	}
}

func TestPairingStartLimitsAndBase(t *testing.T) {
	e := newDeviceEnv(t, "")
	_, tok := e.user("limits", false)
	for range 3 {
		e.startPairing(tok)
	}
	resp, body := e.post("/v1/auth/device/pairings", nil, tok)
	want(t, "fourth live pairing", resp, body, 429, "rate_limited")
	e.exec(`UPDATE device_pairings SET state = 'denied', denied_reason = 'owner'`)
	e.startPairing(tok) // fifth start
	resp, body = e.post("/v1/auth/device/pairings", nil, tok)
	want(t, "sixth start in a minute", resp, body, 429, "rate_limited")
	if resp.Header.Get("Retry-After") != "60" {
		t.Fatalf("Retry-After: %q", resp.Header.Get("Retry-After"))
	}

	e.h.pairingStart = newLoginLimiter(1000, time.Millisecond)
	e.exec(`UPDATE device_pairings SET state = 'denied', denied_reason = 'owner'`)
	e.h.pairingPoll = newLoginLimiter(2, time.Minute) // the screen poll limit, scaled down
	p := e.startPairing(tok)
	e.pairingGet(p.id, tok)
	e.pairingGet(p.id, tok)
	resp, body = e.pairingGet(p.id, tok)
	want(t, "screen poll over its limit", resp, body, 429, "rate_limited")
	e.h.WithPublicBaseURL("http://quasar.example.com")
	resp, body = e.post("/v1/auth/device/pairings", nil, tok)
	want(t, "http PUBLIC_BASE_URL", resp, body, 409, "conflict")
	e.h.WithPublicBaseURL("https://quasar.example.com:8443/some/path/")
	resp, body = e.post("/v1/auth/device/pairings", nil, tok)
	if resp.StatusCode != 201 || !strings.HasPrefix(body["qr"].(map[string]any)["url"].(string), "https://quasar.example.com:8443/app/device-pair#pair=") {
		t.Fatalf("https PUBLIC_BASE_URL, path dropped: %d %v", resp.StatusCode, body)
	}
}

func TestPairingRedeemLimitAndValidation(t *testing.T) {
	e := newDeviceEnv(t, "2.0.0")
	_, tok := e.user("redeemer", false)
	for i := range 10 {
		resp, body := e.redeem(fmt.Sprintf("%043d", i), "guess")
		want(t, "unknown secret", resp, body, 400, "expired_token")
	}
	resp, body := e.redeem(strings.Repeat("A", 43), "guess")
	want(t, "11th unknown secret", resp, body, 429, "rate_limited")
	if resp.Header.Get("Retry-After") != "6" {
		t.Fatalf("Retry-After: %q", resp.Header.Get("Retry-After"))
	}
	p := e.startPairing(tok) // a binding redeem is never refused by the limit
	resp, body = e.redeem(p.secret, "real")
	if resp.StatusCode != 200 {
		t.Fatalf("binding redeem with a spent budget: %d %v", resp.StatusCode, body)
	}

	ok := map[string]any{"pairing_secret": strings.Repeat("B", 43), "device_key": "k", "device_name": "n", "platform": "ios"}
	for name, mut := range map[string][2]any{
		"short secret": {"pairing_secret", strings.Repeat("B", 42)},
		"bad secret":   {"pairing_secret", strings.Repeat("B", 42) + "="},
		"bidi name":    {"device_name", "n‮"},
		"bad platform": {"platform", "iOS"},
		"bad version":  {"client_version", "1.2"},
	} {
		b := map[string]any{}
		for k, v := range ok {
			b[k] = v
		}
		b[mut[0].(string)] = mut[1]
		resp, body = e.post("/v1/auth/device/redeem", b, "")
		want(t, name, resp, body, 400, "validation_failed")
	}
	ok["client_version"] = "1.9.9"
	resp, body = e.post("/v1/auth/device/redeem", ok, "")
	if resp.StatusCode != 426 || errCode(body) != "client_too_old" {
		t.Fatalf("old client: %d %v", resp.StatusCode, body)
	}
}

// --- races, against Postgres --------------------------------------------------

// An approve that waited on the pairing's lock past expires_at finds it expired.
func TestPairingApproveAfterDeadlineRefused(t *testing.T) {
	e := newDeviceEnv(t, "")
	_, tok := e.user("lateapprove", false)
	p, _, mc := e.redeemed(tok)
	e.exec(`UPDATE device_pairings SET expires_at = clock_timestamp() + interval '400 milliseconds' WHERE id = $1::uuid`, p.id)
	ctx := context.Background()
	tx, err := e.pool.Begin(ctx)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := tx.Exec(ctx, `SELECT 1 FROM device_pairings WHERE id = $1::uuid FOR UPDATE`, p.id); err != nil {
		t.Fatal(err)
	}
	done := make(chan int)
	go func() {
		r, _ := post(t, e.srv.URL+"/v1/auth/device/pairings/"+p.id+"/approve", map[string]any{"match_code": mc}, tok)
		done <- r.StatusCode
	}()
	waitPast()
	_ = tx.Rollback(ctx)
	if st := <-done; st != 409 || e.pairingCol(p.id, "state") != "redeemed" {
		t.Fatalf("approve that waited past expires_at: %d, state %s; want 409 and nothing written", st, e.pairingCol(p.id, "state"))
	}
}

// Approve racing a second redeem: the contest always wins in the end, and no token is minted.
func TestPairingApproveRacesContest(t *testing.T) {
	e := newDeviceEnv(t, "")
	e.h.pairingStart = newLoginLimiter(1000, time.Millisecond)
	_, tok := e.user("racecontest", false)
	for round := range 15 {
		p, dc, mc := e.redeemed(tok)
		var wg sync.WaitGroup
		var approve int
		gate := make(chan struct{})
		wg.Add(2)
		go func() {
			defer wg.Done()
			<-gate
			r, _ := post(t, e.srv.URL+"/v1/auth/device/pairings/"+p.id+"/approve", map[string]any{"match_code": mc}, tok)
			approve = r.StatusCode
		}()
		go func() {
			defer wg.Done()
			<-gate
			post(t, e.srv.URL+"/v1/auth/device/redeem", map[string]any{"pairing_secret": p.secret, "device_key": "x", "device_name": "copier", "platform": "ios"}, "")
		}()
		close(gate)
		wg.Wait()
		if (approve != 204 && approve != 409) || e.pairingCol(p.id, "denied_reason") != "contested" {
			t.Fatalf("round %d: approve %d, reason %q; want the contest to deny", round, approve, e.pairingCol(p.id, "denied_reason"))
		}
		if resp, body := e.pairPollNow(dc); errCode(body) != "access_denied" {
			t.Fatalf("round %d: phone poll %d %v", round, resp.StatusCode, body)
		}
		e.exec(`DELETE FROM device_pairings WHERE id = $1::uuid`, p.id) // stay under the live cap
	}
}

// Approve racing a password change: never an approval that survives the change.
func TestPairingApproveRacesPasswordChange(t *testing.T) {
	e := newDeviceEnv(t, "")
	uid, _ := e.user("racepair", false)
	ctx := context.Background()
	bad := 0
	for round := range 60 {
		tok, hash, err := generateToken()
		if err != nil {
			t.Fatal(err)
		}
		var tokenID string
		if err := e.pool.QueryRow(ctx, `INSERT INTO auth_tokens (user_id, token_hash, expires_at) VALUES ($1::uuid, $2, now() + interval '1 hour') RETURNING id::text`,
			uid, hash).Scan(&tokenID); err != nil {
			t.Fatal(err)
		}
		secret, secretHash, _ := generateToken()
		pr, err := e.svc.store.startPairing(ctx, uid, tokenID, secretHash)
		if err != nil {
			t.Fatal(err)
		}
		rr, err := e.svc.store.redeemPairing(ctx, hashToken(secret), "k", "phone", "ios", nil, "10.0.0.1")
		if err != nil || rr.outcome != redeemBound {
			t.Fatalf("redeem: %v %v", rr.outcome, err)
		}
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
			r, b := post(t, e.srv.URL+"/v1/auth/device/pairings/"+pr.id+"/approve", map[string]any{"match_code": rr.matchCode}, tok)
			if r.StatusCode != 204 && r.StatusCode != 401 {
				t.Errorf("approve during a password change: %d %v", r.StatusCode, b)
			}
		}()
		close(gate)
		wg.Wait()
		if e.pairingCol(pr.id, "state") == "approved" {
			bad++
		}
	}
	if bad != 0 {
		t.Fatalf("%d of 60 rounds left an approval standing after the password change", bad)
	}
}

// The phone's poll racing the owner's deny: a token is minted only if the deny lost.
func TestPairingIssueRacesDeny(t *testing.T) {
	e := newDeviceEnv(t, "")
	e.h.pairingStart = newLoginLimiter(1000, time.Millisecond)
	_, tok := e.user("racedeny", false)
	for round := range 15 {
		p, dc, mc := e.redeemed(tok)
		if r, b := e.pairingPost(p.id, "approve", tok, map[string]any{"match_code": mc}); r.StatusCode != 204 {
			t.Fatalf("approve: %d %v", r.StatusCode, b)
		}
		e.exec(`UPDATE device_pairings SET last_polled_at = NULL WHERE id = $1::uuid`, p.id)
		var wg sync.WaitGroup
		var poll, deny int
		gate := make(chan struct{})
		wg.Add(2)
		go func() {
			defer wg.Done()
			<-gate
			r, _ := post(t, e.srv.URL+"/v1/auth/device/token", map[string]any{"device_code": dc}, "")
			poll = r.StatusCode
		}()
		go func() {
			defer wg.Done()
			<-gate
			r, _ := post(t, e.srv.URL+"/v1/auth/device/pairings/"+p.id+"/deny", nil, tok)
			deny = r.StatusCode
		}()
		close(gate)
		wg.Wait()
		st := e.pairingCol(p.id, "state")
		switch {
		case poll == 200 && deny == 409 && st == "issued":
		case poll == 400 && deny == 204 && st == "denied":
		default:
			t.Fatalf("round %d: poll %d, deny %d, state %s: want exactly one winner", round, poll, deny, st)
		}
		e.exec(`DELETE FROM device_pairings WHERE id = $1::uuid`, p.id)
	}
}

// A redeem racing a refresh: the old secret binds only if the refresh lost.
func TestPairingRedeemRacesRefresh(t *testing.T) {
	e := newDeviceEnv(t, "")
	e.h.pairingStart = newLoginLimiter(1000, time.Millisecond)
	e.h.redeemMiss = newLoginLimiter(1000, time.Millisecond)
	_, tok := e.user("racerefresh", false)
	for round := range 15 {
		p := e.startPairing(tok)
		e.exec(`UPDATE device_pairings SET qr_issued_at = now() - interval '11 seconds' WHERE id = $1::uuid`, p.id)
		var wg sync.WaitGroup
		var redeem, refresh int
		gate := make(chan struct{})
		wg.Add(2)
		go func() {
			defer wg.Done()
			<-gate
			r, _ := post(t, e.srv.URL+"/v1/auth/device/redeem", map[string]any{"pairing_secret": p.secret, "device_key": "k", "device_name": "phone", "platform": "ios"}, "")
			redeem = r.StatusCode
		}()
		go func() {
			defer wg.Done()
			<-gate
			r, _ := post(t, e.srv.URL+"/v1/auth/device/pairings/"+p.id+"/refresh", nil, tok)
			refresh = r.StatusCode
		}()
		close(gate)
		wg.Wait()
		if !(redeem == 200 && refresh == 409) && !(redeem == 400 && refresh == 200) {
			t.Fatalf("round %d: redeem %d, refresh %d: want exactly one winner", round, redeem, refresh)
		}
		e.exec(`DELETE FROM device_pairings WHERE id = $1::uuid`, p.id)
	}
}

func TestSweepDevicePairings(t *testing.T) {
	e := newDeviceEnv(t, "")
	uid, tok := e.user("janitor", false)
	_ = tok
	e.exec(`INSERT INTO device_pairings (user_id, started_by_token_id, qr_secret_hash, qr_expires_at, expires_at)
		SELECT $1::uuid, t.id, h, now(), e FROM auth_tokens t,
		  (VALUES ('a', now() - interval '61 minutes'), ('b', now() - interval '59 minutes')) v(h, e)
		WHERE t.user_id = $1::uuid`, uid)
	n, err := e.svc.SweepDevicePairings(context.Background())
	if err != nil || n != 1 || e.count(`SELECT count(*) FROM device_pairings WHERE qr_secret_hash = 'b'`) != 1 {
		t.Fatalf("sweep = (%d, %v), want 1 and the recent row kept", n, err)
	}
}

func TestDevicePairingForeignKeyIndexes(t *testing.T) {
	pool := testDB(t)
	for _, definition := range []string{
		"USING btree (user_id)",
		"USING btree (started_by_token_id)",
		"USING btree (issued_device_id) WHERE (issued_device_id IS NOT NULL)",
	} {
		var indexed bool
		err := pool.QueryRow(context.Background(), `SELECT EXISTS (
			SELECT 1 FROM pg_indexes WHERE schemaname = current_schema() AND tablename = 'device_pairings'
			AND indexdef LIKE $1
		)`, "% "+definition).Scan(&indexed)
		if err != nil {
			t.Fatal(err)
		}
		if !indexed {
			t.Errorf("device_pairings missing index %s", definition)
		}
	}
}

// The starting token ends (logout, device revoke) between lockPairing's read and the
// transition write, which neither lock covers: every move must lose, and the poll
// must answer expired_token with no token minted.
func TestPairingMovesLoseToStartingTokenEnd(t *testing.T) {
	e := newDeviceEnv(t, "")
	ctx := context.Background()
	codeHash := hashToken("phone-device-code")
	cases := []struct {
		name, from, sql string
		args            func(id string) []any
	}{
		{"refresh", "pending", moveRefresh, func(id string) []any { return []any{id, hashToken("new")} }},
		{"bind", "pending", moveBind, func(id string) []any {
			return []any{id, codeHash, "k", "phone", "ios", nil, "10.0.0.1", "1234"}
		}},
		{"deny", "pending", moveDeny, func(id string) []any { return []any{id} }},
		{"approve", "redeemed", moveApprove, func(id string) []any { return []any{id} }},
		{"mismatch", "redeemed", moveMismatch, func(id string) []any { return []any{id, 1} }},
		{"contest", "redeemed", moveContest, func(id string) []any { return []any{id, map[string]any{"stated_device_name": "x"}} }},
		{"issue", "approved", moveIssue, func(id string) []any { return []any{id} }},
		{"disabled deny", "approved", moveDisabledDeny, func(id string) []any { return []any{id} }},
	}
	for i, c := range cases {
		_, tok := e.user(fmt.Sprintf("ender%d", i), false)
		var p pairing
		switch c.from {
		case "pending":
			p = e.startPairing(tok)
		default:
			var mc string
			p, _, mc = e.redeemed(tok)
			if c.from == "approved" {
				if r, b := e.pairingPost(p.id, "approve", tok, map[string]any{"match_code": mc}); r.StatusCode != 204 {
					t.Fatalf("%s: approve: %d %v", c.name, r.StatusCode, b)
				}
			}
		}
		tx, err := e.pool.Begin(ctx)
		if err != nil {
			t.Fatal(err)
		}
		row, err := lockPairing(ctx, tx, pairingLockByID, p.id)
		if err != nil || !row.live || row.state != c.from {
			t.Fatalf("%s: locked read %+v, %v", c.name, row, err)
		}
		e.exec(`UPDATE auth_tokens SET revoked_at = now() WHERE token_hash = $1`, hashToken(tok))
		ok, err := move(ctx, tx, c.sql, c.args(p.id)...)
		_ = tx.Rollback(ctx)
		if err != nil || ok {
			t.Fatalf("%s: the move took the row after the starting token ended (ok=%v, %v)", c.name, ok, err)
		}
	}

	// The whole poll: approved, then the screen logs out; expired_token, nothing minted.
	_, tok := e.user("enderpoll", false)
	p, dc, mc := e.redeemed(tok)
	if r, b := e.pairingPost(p.id, "approve", tok, map[string]any{"match_code": mc}); r.StatusCode != 204 {
		t.Fatalf("approve: %d %v", r.StatusCode, b)
	}
	e.exec(`UPDATE auth_tokens SET revoked_at = now() WHERE token_hash = $1`, hashToken(tok))
	resp, body := e.pairPollNow(dc)
	want(t, "poll after the starting token ended", resp, body, 400, "expired_token")
	if e.count(`SELECT count(*) FROM auth_tokens WHERE via_device_sign_in`) != 0 || e.pairingCol(p.id, "state") != "approved" {
		t.Fatal("a token was minted, or the pairing written, for a pairing whose screen token had ended")
	}
}
