package auth

// Device sign-in by QR code (amendment 102, #1720). semantics: control-api.md §Device sign-in.
// The device_code is never stored, logged, audited or put in an error: only its hash.

import (
	"context"
	"crypto/rand"
	"errors"
	"fmt"
	"net"
	"net/http"
	"regexp"
	"strconv"
	"strings"
	"time"
	"unicode"
	"unicode/utf8"

	"github.com/jackc/pgx/v5"

	"github.com/accreleus/quasar/control-plane/internal/audit"
	"github.com/accreleus/quasar/control-plane/internal/httpx"
	"github.com/accreleus/quasar/control-plane/internal/ratelimit"
)

const (
	deviceSignInTTLSecs    = 600
	deviceSignInInterval   = 5
	maxPendingDeviceSignIn = 1000
	userCodeAlphabet       = "BCDFGHJKLMNPQRSTVWXZ"
	userCodeLen            = 8
	maxUserCodeInput       = 32

	deviceStartRefill    = 60 * time.Second
	devicePollMissRefill = 6 * time.Second
	deviceUserCodeWindow = 10 * time.Minute
)

var (
	platformRe      = regexp.MustCompile(`^[a-z0-9._-]{1,32}$`)
	strictVersionRe = regexp.MustCompile(`^[0-9]{1,9}\.[0-9]{1,9}\.[0-9]{1,9}$`)
)

// --- start -------------------------------------------------------------------

func (h *Handler) handleDeviceStart(w http.ResponseWriter, r *http.Request) {
	if h.refusePlaintext(w, r, "POST /v1/auth/device/start") {
		return
	}
	if !h.deviceStart.allow(ratelimit.PrefixKey(r, h.trustedProxies)) {
		writeRateLimited(w, deviceStartRefill)
		return
	}
	var req struct {
		DeviceKey       string  `json:"device_key"`
		DeviceName      string  `json:"device_name"`
		Platform        string  `json:"platform"`
		ClientVersion   *string `json:"client_version"`
		ContractVersion string  `json:"contract_version"`
	}
	if !decodeJSON(w, r, &req) {
		return
	}
	name := strings.TrimSpace(req.DeviceName)
	if msg := validateDeviceStart(req.DeviceKey, name, req.Platform, req.ClientVersion); msg != "" {
		httpx.WriteError(w, http.StatusBadRequest, httpx.CodeValidationFailed, msg)
		return
	}
	cv := ""
	if req.ClientVersion != nil {
		cv = *req.ClientVersion
	}
	if decideClientVersion(cv, h.minClientVersion) == versionGate {
		h.writeClientTooOld(w)
		return
	}
	ip := ratelimit.ClientIP(r, h.trustedProxies)
	if net.ParseIP(ip) == nil {
		httpx.WriteError(w, http.StatusInternalServerError, httpx.CodeInternal, "could not start device sign-in")
		return
	}

	deviceCode, userCode, err := h.svc.store.startDeviceSignIn(r.Context(), req.DeviceKey, name, req.Platform, req.ClientVersion, ip)
	switch {
	case errors.Is(err, errTooManyPending):
		writeRateLimited(w, deviceStartRefill)
		return
	case err != nil:
		h.log.Error("device sign-in start failed", "err", err)
		httpx.WriteError(w, http.StatusInternalServerError, httpx.CodeInternal, "could not start device sign-in")
		return
	}
	uri := h.verificationBase(r) + "/app/device"
	w.Header().Set("Cache-Control", "no-store")
	httpx.WriteJSON(w, http.StatusOK, map[string]any{
		"device_code":               deviceCode,
		"user_code":                 hyphenate(userCode),
		"verification_uri":          uri,
		"verification_uri_complete": uri + "#code=" + hyphenate(userCode),
		"expires_in":                deviceSignInTTLSecs,
		"interval":                  deviceSignInInterval,
	})
}

func validateDeviceStart(key, name, platform string, clientVersion *string) string {
	if n := utf8.RuneCountInString(key); n < 1 || n > 128 {
		return "device_key must be 1-128 characters"
	}
	if n := utf8.RuneCountInString(name); n < 1 || n > 64 {
		return "device_name must be 1-64 characters"
	}
	for _, c := range name {
		// Refuses Cc, Cf, Zl, Zp, Co and Cn (unassigned) by allowing only the rest.
		if !unicode.In(c, unicode.L, unicode.M, unicode.N, unicode.P, unicode.S, unicode.Zs) {
			return "device_name contains a character that is not allowed"
		}
	}
	if !platformRe.MatchString(platform) {
		return "platform must be 1-32 characters from [a-z0-9._-]"
	}
	if clientVersion != nil && !strictVersionRe.MatchString(*clientVersion) {
		return "client_version must be MAJOR.MINOR.PATCH"
	}
	return ""
}

// verificationBase is PUBLIC_BASE_URL when set, else https:// plus the first
// X-Forwarded-Host from a trusted proxy, else Host. Differs from signalingURL on purpose.
func (h *Handler) verificationBase(r *http.Request) string {
	if h.publicBaseURL != "" {
		return h.publicBaseURL
	}
	host := r.Host
	if _, trusted := ratelimit.DirectPeer(r, h.trustedProxies); trusted {
		xf, _, _ := strings.Cut(r.Header.Get("X-Forwarded-Host"), ",")
		if xf = strings.TrimSpace(xf); xf != "" {
			host = xf
		}
	}
	return "https://" + host
}

// WithPublicBaseURL sets PUBLIC_BASE_URL, the base of the device sign-in links.
func (h *Handler) WithPublicBaseURL(base string) *Handler {
	h.publicBaseURL = strings.TrimRight(base, "/")
	return h
}

var errTooManyPending = errors.New("too many pending device sign-ins")

func (s *store) startDeviceSignIn(ctx context.Context, deviceKey, name, platform string, clientVersion *string, ip string) (deviceCode, userCode string, err error) {
	// Soft cap: counted, then inserted, not serialised (the contract allows overshoot).
	var pending int
	if err := s.pool.QueryRow(ctx, `
		SELECT count(*) FROM device_sign_ins WHERE state = 'pending' AND expires_at > now()
	`).Scan(&pending); err != nil {
		return "", "", fmt.Errorf("count pending device sign-ins: %w", err)
	}
	if pending >= maxPendingDeviceSignIn {
		return "", "", errTooManyPending
	}
	for range 10 {
		code, hash, err := generateToken()
		if err != nil {
			return "", "", err
		}
		uc, err := newUserCode()
		if err != nil {
			return "", "", err
		}
		// ON CONFLICT DO NOTHING: a unique violation would abort; draw again instead.
		ct, err := s.pool.Exec(ctx, `
			INSERT INTO device_sign_ins (device_code_hash, user_code, device_key, stated_device_name,
				stated_platform, stated_client_version, requested_ip, expires_at)
			VALUES ($1, $2, $3, $4, $5, $6, $7::inet, now() + make_interval(secs => $8))
			ON CONFLICT (user_code) DO NOTHING
		`, hash, uc, deviceKey, name, platform, clientVersion, ip, deviceSignInTTLSecs)
		if err != nil {
			return "", "", fmt.Errorf("insert device sign-in: %w", err)
		}
		if ct.RowsAffected() == 1 {
			return code, uc, nil
		}
	}
	return "", "", errors.New("no free user_code after 10 draws")
}

// newUserCode draws 8 letters uniformly from userCodeAlphabet (rejection sampling).
func newUserCode() (string, error) {
	const limit = 256 - 256%len(userCodeAlphabet)
	out := make([]byte, 0, userCodeLen)
	buf := make([]byte, 16)
	for len(out) < userCodeLen {
		if _, err := rand.Read(buf); err != nil {
			return "", fmt.Errorf("draw user_code: %w", err)
		}
		for _, b := range buf {
			if int(b) < limit && len(out) < userCodeLen {
				out = append(out, userCodeAlphabet[int(b)%len(userCodeAlphabet)])
			}
		}
	}
	return string(out), nil
}

func hyphenate(uc string) string { return uc[:4] + "-" + uc[4:] }

// normaliseUserCode upper-cases, drops hyphens and whitespace, and accepts only
// exactly 8 alphabet letters.
func normaliseUserCode(in string) (string, bool) {
	if utf8.RuneCountInString(in) > maxUserCodeInput {
		return "", false
	}
	var b strings.Builder
	for _, c := range strings.ToUpper(in) {
		if c == '-' || unicode.IsSpace(c) {
			continue
		}
		if !strings.ContainsRune(userCodeAlphabet, c) {
			return "", false
		}
		b.WriteRune(c)
	}
	if b.Len() != userCodeLen {
		return "", false
	}
	return b.String(), true
}

func writeRateLimited(w http.ResponseWriter, retryAfter time.Duration) {
	w.Header().Set("Retry-After", strconv.Itoa(int(retryAfter.Seconds())))
	httpx.WriteError(w, http.StatusTooManyRequests, httpx.CodeRateLimited, "too many attempts; try again later")
}

// --- poll --------------------------------------------------------------------

type pollOutcome int

const (
	pollUnknown pollOutcome = iota
	pollSlowDown
	pollPending
	pollDenied
	pollExpired
	pollIssued
)

// signInRow is what the audit records of a sign-in carry.
type signInRow struct {
	id, userID, deviceName, platform, requestedIP string
}

func (row signInRow) auditDetails() map[string]any {
	return map[string]any{
		"stated_device_name": row.deviceName,
		"stated_platform":    row.platform,
		"requested_ip":       row.requestedIP,
	}
}

type pollResult struct {
	outcome  pollOutcome
	interval int    // slow_down
	token    Token  // issued
	deviceID string // issued
	row      signInRow
	pairing  bool // the device_code is a pairing's (amendment 103)
}

func (h *Handler) handleDeviceToken(w http.ResponseWriter, r *http.Request) {
	if h.refusePlaintext(w, r, "POST /v1/auth/device/token") {
		return
	}
	var req struct {
		DeviceCode *string `json:"device_code"`
	}
	if !decodeJSON(w, r, &req) {
		return
	}
	if req.DeviceCode == nil {
		httpx.WriteError(w, http.StatusBadRequest, httpx.CodeValidationFailed, "device_code is required")
		return
	}
	res, err := h.svc.pollDeviceSignIn(r.Context(), hashToken(*req.DeviceCode), r.UserAgent())
	if err != nil {
		h.log.Error("device sign-in poll failed", "err", err)
		httpx.WriteError(w, http.StatusInternalServerError, httpx.CodeInternal, "could not poll device sign-in")
		return
	}
	switch res.outcome {
	case pollUnknown:
		if !h.devicePollMiss.allow(ratelimit.PrefixKey(r, h.trustedProxies)) {
			writeRateLimited(w, devicePollMissRefill)
			return
		}
		httpx.WriteError(w, http.StatusBadRequest, httpx.CodeExpiredToken, "this sign-in has expired; start again")
	case pollSlowDown:
		httpx.WriteJSON(w, http.StatusBadRequest, map[string]any{
			"error":    map[string]any{"code": httpx.CodeSlowDown, "message": "polling too fast"},
			"interval": res.interval,
		})
	case pollPending:
		httpx.WriteError(w, http.StatusBadRequest, httpx.CodeAuthorizationPending, "waiting for the user to approve this device")
	case pollDenied:
		httpx.WriteError(w, http.StatusBadRequest, httpx.CodeAccessDenied, "the sign-in was refused")
	case pollExpired:
		httpx.WriteError(w, http.StatusBadRequest, httpx.CodeExpiredToken, "this sign-in has expired; start again")
	case pollIssued:
		details := res.row.auditDetails()
		details["device_id"] = res.deviceID
		action, target := "device_sign_in.issued", "device_sign_in"
		if res.pairing {
			action, target = "device_pairing.issued", "device_pairing"
		}
		audit.TryRecord(r.Context(), h.auditor, res.row.userID, action, target, res.row.id, details)
		resp := map[string]any{
			"access_token": res.token.Plaintext,
			"token_type":   "Bearer",
			"expires_at":   res.token.ExpiresAt,
			"user":         toBrief(res.token.User),
		}
		if h.minClientVersion != "" {
			resp["min_client_version"] = h.minClientVersion
		}
		if h.latestClientVersion != "" {
			resp["latest_client_version"] = h.latestClientVersion
		}
		w.Header().Set("Cache-Control", "no-store")
		httpx.WriteJSON(w, http.StatusOK, resp)
	}
}

// lockedSignIn is a sign-in row as read after its lock was granted.
type lockedSignIn struct {
	signInRow
	state     string
	live      bool // expires_at is still ahead, by the clock read after the lock
	pollable  bool // the poll throttle lets a poll through now
	interval  int
	deviceKey string
}

const (
	lockByHash     = `SELECT id::text FROM device_sign_ins WHERE device_code_hash = $1 FOR UPDATE`
	lockByUserCode = `SELECT id::text FROM device_sign_ins WHERE user_code = $1 FOR UPDATE`
	lockByID       = `SELECT id::text FROM device_sign_ins WHERE id = $1::uuid FOR UPDATE`
)

// lockSignIn locks one sign-in row (lockSQL is one of the lockBy queries), then
// reads it in a second statement. Every decision on a row is taken from this read:
// a statement that waited on the lock answers from its pre-lock snapshot and clock.
// A caller that also locks the user row takes it first. pgx.ErrNoRows: no such row.
func lockSignIn(ctx context.Context, tx pgx.Tx, lockSQL, key string) (lockedSignIn, error) {
	var l lockedSignIn
	if err := tx.QueryRow(ctx, lockSQL, key).Scan(&l.id); err != nil {
		return l, err
	}
	var userID *string
	err := tx.QueryRow(ctx, `
		SELECT state, expires_at > clock_timestamp(),
		       last_polled_at IS NULL
		         OR last_polled_at <= clock_timestamp() - make_interval(secs => interval_secs - 1),
		       interval_secs, user_id::text, device_key, stated_device_name, stated_platform,
		       host(requested_ip)
		FROM device_sign_ins WHERE id = $1::uuid
	`, l.id).Scan(&l.state, &l.live, &l.pollable, &l.interval, &userID, &l.deviceKey,
		&l.deviceName, &l.platform, &l.requestedIP)
	if userID != nil {
		l.userID = *userID
	}
	return l, err
}

// pollDeviceSignIn commits the throttle on its own, then, for an approved row,
// runs the issue transaction.
func (s *Service) pollDeviceSignIn(ctx context.Context, hash, userAgent string) (pollResult, error) {
	tx, err := s.store.pool.Begin(ctx)
	if err != nil {
		return pollResult{}, fmt.Errorf("begin device sign-in poll: %w", err)
	}
	defer tx.Rollback(ctx) //nolint:errcheck — no-op after commit
	l, err := lockSignIn(ctx, tx, lockByHash, hash)
	if errors.Is(err, pgx.ErrNoRows) {
		return s.pollPairing(ctx, tx, hash, userAgent)
	}
	if err != nil {
		return pollResult{}, fmt.Errorf("device sign-in throttle: %w", err)
	}
	res := pollResult{row: l.signInRow}
	if slow, err := throttle(ctx, tx, signInThrottle, l.id, l.pollable, l.interval, &res); err != nil || slow {
		return res, err
	}
	switch {
	case l.state == "pending" && l.live:
		res.outcome = pollPending
		return res, nil
	case l.state == "denied":
		res.outcome = pollDenied
		return res, nil
	case l.state != "approved" || !l.live:
		res.outcome = pollExpired
		return res, nil
	}
	return s.issueDeviceSignIn(ctx, res, userAgent)
}

type throttleSQL struct{ raise, stamp string }

var signInThrottle = throttleSQL{
	raise: `UPDATE device_sign_ins SET interval_secs = $2 WHERE id = $1::uuid`,
	stamp: `UPDATE device_sign_ins SET last_polled_at = clock_timestamp() WHERE id = $1::uuid`,
}

// throttle applies the poll throttle to a locked row and commits tx. slow=true:
// res is the slow_down answer (+5 s up to 60 s), and nothing else is answered.
func throttle(ctx context.Context, tx pgx.Tx, q throttleSQL, id string, pollable bool, interval int, res *pollResult) (slow bool, err error) {
	if !pollable {
		res.outcome, res.interval = pollSlowDown, interval
		if interval < 60 {
			res.interval += 5
			if _, err := tx.Exec(ctx, q.raise, id, res.interval); err != nil {
				return true, fmt.Errorf("device poll slow_down: %w", err)
			}
		}
		return true, tx.Commit(ctx)
	}
	if _, err := tx.Exec(ctx, q.stamp, id); err != nil {
		return false, fmt.Errorf("device poll throttle: %w", err)
	}
	if err := tx.Commit(ctx); err != nil {
		return false, fmt.Errorf("commit device poll throttle: %w", err)
	}
	return false, nil
}

// mintDeviceToken upserts the device and mints its token, as a password login does,
// with via_device_sign_in = true. A new device row is untrusted and named as stated;
// an existing one keeps both.
func (s *Service) mintDeviceToken(ctx context.Context, tx pgx.Tx, u User, deviceKey, deviceName, userAgent string) (string, Token, error) {
	var ua *string
	if userAgent != "" {
		ua = &userAgent
	}
	var deviceID string
	if err := tx.QueryRow(ctx, `
		INSERT INTO user_devices (user_id, device_key, user_agent, name)
		VALUES ($1::uuid, $2, $3, $4)
		ON CONFLICT (user_id, device_key) DO UPDATE
		    SET last_seen_at = now(),
		        user_agent   = COALESCE(EXCLUDED.user_agent, user_devices.user_agent)
		RETURNING id::text
	`, u.ID, deviceKey, ua, deviceName).Scan(&deviceID); err != nil {
		return "", Token{}, fmt.Errorf("upsert signed-in device: %w", err)
	}
	plaintext, tokenHash, err := generateToken()
	if err != nil {
		return "", Token{}, err
	}
	expiresAt := time.Now().Add(s.tokenTTL)
	if _, err := tx.Exec(ctx, `
		INSERT INTO auth_tokens (user_id, token_hash, expires_at, user_agent, device_id, via_device_sign_in)
		VALUES ($1::uuid, $2, $3, $4, $5::uuid, true)
	`, u.ID, tokenHash, expiresAt, ua, deviceID); err != nil {
		return "", Token{}, fmt.Errorf("insert device token: %w", err)
	}
	return deviceID, Token{Plaintext: plaintext, ExpiresAt: expiresAt, User: u}, nil
}

// lockUser takes the user row (FOR SHARE) and reads it in a second statement, the
// first step of the lock order. pgx.ErrNoRows: the user is gone.
func lockUser(ctx context.Context, tx pgx.Tx, userID string) (User, bool, error) {
	var u User
	var disabled bool
	if _, err := tx.Exec(ctx, `SELECT 1 FROM users WHERE id = $1::uuid FOR SHARE`, userID); err != nil {
		return u, false, fmt.Errorf("lock user: %w", err)
	}
	err := tx.QueryRow(ctx, `
		SELECT id::text, email, username, role, created_at, disabled_at IS NOT NULL
		FROM users WHERE id = $1::uuid
	`, userID).Scan(&u.ID, &u.Email, &u.Username, &u.Role, &u.CreatedAt, &disabled)
	return u, disabled, err
}

// issueDeviceSignIn is the approved → issued transaction: the user row, then the
// sign-in row, then the decision. res.row.userID is the approver, fixed once approved.
func (s *Service) issueDeviceSignIn(ctx context.Context, res pollResult, userAgent string) (pollResult, error) {
	tx, err := s.store.pool.Begin(ctx)
	if err != nil {
		return res, fmt.Errorf("begin device sign-in issue: %w", err)
	}
	defer tx.Rollback(ctx) //nolint:errcheck — no-op after commit

	u, disabled, err := lockUser(ctx, tx, res.row.userID)
	if errors.Is(err, pgx.ErrNoRows) {
		res.outcome = pollExpired
		return res, nil
	}
	if err != nil {
		return res, fmt.Errorf("read approving user: %w", err)
	}
	l, err := lockSignIn(ctx, tx, lockByID, res.row.id)
	if errors.Is(err, pgx.ErrNoRows) {
		res.outcome = pollExpired
		return res, nil
	}
	if err != nil {
		return res, fmt.Errorf("lock device sign-in: %w", err)
	}
	res.row = l.signInRow
	switch {
	case l.state == "denied":
		res.outcome = pollDenied
		return res, nil
	case l.state != "approved" || !l.live || l.userID != u.ID:
		res.outcome = pollExpired
		return res, nil
	case disabled:
		if _, err := tx.Exec(ctx, `UPDATE device_sign_ins SET state = 'denied' WHERE id = $1::uuid`, l.id); err != nil {
			return res, fmt.Errorf("deny for disabled account: %w", err)
		}
		res.outcome = pollDenied
		return res, tx.Commit(ctx)
	}
	if _, err := tx.Exec(ctx, `UPDATE device_sign_ins SET state = 'issued', issued_at = clock_timestamp() WHERE id = $1::uuid`,
		l.id); err != nil {
		return res, fmt.Errorf("issue device sign-in: %w", err)
	}
	if res.deviceID, res.token, err = s.mintDeviceToken(ctx, tx, u, l.deviceKey, l.deviceName, userAgent); err != nil {
		return res, err
	}
	if err := tx.Commit(ctx); err != nil {
		return res, fmt.Errorf("commit device sign-in issue: %w", err)
	}
	res.outcome = pollIssued
	return res, nil
}

// --- look-up, approve, deny --------------------------------------------------

// requireFreshSession refuses a token minted by a device sign-in or more than 15
// minutes ago. Composed inside RequireAuth.
func (h *Handler) requireFreshSession(next http.Handler) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		f, ok := r.Context().Value(tokenCtxKey).(tokenFacts)
		if !ok {
			httpx.WriteError(w, http.StatusUnauthorized, httpx.CodeUnauthorized, "authentication required")
			return
		}
		if f.viaDeviceSignIn || !f.fresh {
			writeReauthenticate(w)
			return
		}
		next.ServeHTTP(w, r)
	})
}

func writeReauthenticate(w http.ResponseWriter) {
	httpx.WriteError(w, http.StatusForbidden, httpx.CodeReauthenticationRequired,
		"sign in again with your password to approve a device")
}

// userCodeRequest applies the shared refusal order after the freshness check:
// 429 when the caller's failure budget is spent, then 400 for a malformed code.
// On true it holds a reservation on the budget: the caller must defer releaseCode.
// Reserving first bounds concurrent misses, not only sequential ones.
func (h *Handler) userCodeRequest(w http.ResponseWriter, r *http.Request) (User, string, bool) {
	user, _ := UserFromContext(r.Context())
	if !h.deviceUserCodeKO.ReserveAttempt(user.ID) {
		writeRateLimited(w, deviceUserCodeWindow)
		return User{}, "", false
	}
	var req struct {
		UserCode string `json:"user_code"`
	}
	if !decodeJSON(w, r, &req) {
		h.deviceUserCodeKO.Release(user.ID)
		return User{}, "", false
	}
	code, ok := normaliseUserCode(req.UserCode)
	if !ok {
		h.deviceUserCodeKO.Release(user.ID)
		httpx.WriteError(w, http.StatusBadRequest, httpx.CodeValidationFailed,
			"user_code must be 8 letters, as shown on the device")
		return User{}, "", false
	}
	return user, code, true
}

func (h *Handler) notPending(w http.ResponseWriter, userID string) {
	h.deviceUserCodeKO.Failure(userID)
	httpx.WriteError(w, http.StatusNotFound, httpx.CodeNotFound, "no pending sign-in has this code")
}

func (h *Handler) handleDeviceLookup(w http.ResponseWriter, r *http.Request) {
	user, code, ok := h.userCodeRequest(w, r)
	if !ok {
		return
	}
	defer h.deviceUserCodeKO.Release(user.ID)
	var (
		name, platform, ip    string
		clientVersion         *string
		requestedAt, expireAt time.Time
	)
	err := h.svc.store.pool.QueryRow(r.Context(), `
		SELECT stated_device_name, stated_platform, stated_client_version, host(requested_ip),
		       requested_at, expires_at
		FROM device_sign_ins
		WHERE user_code = $1 AND state = 'pending' AND expires_at > now()
	`, code).Scan(&name, &platform, &clientVersion, &ip, &requestedAt, &expireAt)
	if errors.Is(err, pgx.ErrNoRows) {
		h.notPending(w, user.ID)
		return
	}
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, httpx.CodeInternal, "could not look up the sign-in")
		return
	}
	httpx.WriteJSON(w, http.StatusOK, map[string]any{"device_sign_in": map[string]any{
		"user_code":             hyphenate(code),
		"account_username":      user.Username,
		"stated_device_name":    name,
		"stated_platform":       platform,
		"stated_client_version": clientVersion,
		"requested_ip":          ip,
		"requested_at":          requestedAt.UTC(),
		"expires_at":            expireAt.UTC(),
	}})
}

func (h *Handler) handleDeviceApprove(w http.ResponseWriter, r *http.Request) {
	user, code, ok := h.userCodeRequest(w, r)
	if !ok {
		return
	}
	defer h.deviceUserCodeKO.Release(user.ID)
	f, _ := r.Context().Value(tokenCtxKey).(tokenFacts)
	row, err := h.svc.store.approveDeviceSignIn(r.Context(), user.ID, f.hash, code)
	h.decided(w, r, user.ID, row, err, "device_sign_in.approved")
}

func (h *Handler) handleDeviceDeny(w http.ResponseWriter, r *http.Request) {
	user, code, ok := h.userCodeRequest(w, r)
	if !ok {
		return
	}
	defer h.deviceUserCodeKO.Release(user.ID)
	row, err := h.svc.store.denyDeviceSignIn(r.Context(), user.ID, code)
	h.decided(w, r, user.ID, row, err, "device_sign_in.denied")
}

func (h *Handler) decided(w http.ResponseWriter, r *http.Request, userID string, row signInRow, err error, action string) {
	switch {
	case errors.Is(err, pgx.ErrNoRows):
		h.notPending(w, userID)
	case errors.Is(err, ErrUserNotFound):
		httpx.WriteError(w, http.StatusUnauthorized, httpx.CodeUnauthorized, "invalid or expired token")
	case errors.Is(err, errNotFresh):
		writeReauthenticate(w)
	case err != nil:
		httpx.WriteError(w, http.StatusInternalServerError, httpx.CodeInternal, "could not record the decision")
	default:
		audit.TryRecord(r.Context(), h.auditor, userID, action, "device_sign_in", row.id, row.auditDetails())
		w.WriteHeader(http.StatusNoContent)
	}
}

// decide is the user_code's one transition out of pending, on the locked row.
// A row that is not pending answers pgx.ErrNoRows, as an unknown code does.
func decide(ctx context.Context, tx pgx.Tx, code, userID, to string) (signInRow, error) {
	l, err := lockSignIn(ctx, tx, lockByUserCode, code)
	if err != nil {
		return signInRow{}, err
	}
	if l.state != "pending" || !l.live {
		return signInRow{}, pgx.ErrNoRows
	}
	_, err = tx.Exec(ctx, `
		UPDATE device_sign_ins SET state = $3, user_id = $2::uuid, decided_at = clock_timestamp()
		WHERE id = $1::uuid
	`, l.id, userID, to)
	return l.signInRow, err
}

func (s *store) denyDeviceSignIn(ctx context.Context, userID, code string) (signInRow, error) {
	tx, err := s.pool.Begin(ctx)
	if err != nil {
		return signInRow{}, err
	}
	defer tx.Rollback(ctx) //nolint:errcheck — no-op after commit
	row, err := decide(ctx, tx, code, userID, "denied")
	if err != nil {
		return signInRow{}, err
	}
	return row, tx.Commit(ctx)
}

var errNotFresh = errors.New("session not fresh")

// approveDeviceSignIn locks the user row, re-checks the presented token, then decides.
// The re-check must be its own statement: one that waited on the lock keeps its
// pre-lock snapshot and would miss a password change's revocation (race).
func (s *store) approveDeviceSignIn(ctx context.Context, userID, tokenHash, code string) (signInRow, error) {
	tx, err := s.pool.Begin(ctx)
	if err != nil {
		return signInRow{}, err
	}
	defer tx.Rollback(ctx) //nolint:errcheck — no-op after commit
	if _, err := tx.Exec(ctx, `SELECT 1 FROM users WHERE id = $1::uuid FOR SHARE`, userID); err != nil {
		return signInRow{}, err
	}
	var fresh bool
	err = tx.QueryRow(ctx, `
		SELECT NOT t.via_device_sign_in AND t.created_at > clock_timestamp() - interval '15 minutes'
		FROM auth_tokens t JOIN users u ON u.id = t.user_id
		WHERE t.token_hash = $2 AND t.user_id = $1::uuid AND t.revoked_at IS NULL
		  AND t.expires_at > clock_timestamp() AND u.disabled_at IS NULL
	`, userID, tokenHash).Scan(&fresh)
	if errors.Is(err, pgx.ErrNoRows) {
		return signInRow{}, ErrUserNotFound
	}
	if err != nil {
		return signInRow{}, err
	}
	if !fresh {
		return signInRow{}, errNotFresh
	}
	row, err := decide(ctx, tx, code, userID, "approved")
	if err != nil {
		return signInRow{}, err
	}
	return row, tx.Commit(ctx)
}

// SweepDeviceSignIns deletes sign-ins more than 1 hour past expires_at; the
// auth.token_janitor job drives it.
func (s *Service) SweepDeviceSignIns(ctx context.Context) (int64, error) {
	tag, err := s.store.pool.Exec(ctx, `DELETE FROM device_sign_ins WHERE expires_at < now() - interval '1 hour'`)
	if err != nil {
		return 0, fmt.Errorf("sweep device sign-ins: %w", err)
	}
	return tag.RowsAffected(), nil
}
