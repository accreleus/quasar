package auth

// Reverse QR sign-in (amendment 103, #1727). semantics: control-api.md §Reverse QR sign-in.
// Every decision on a pairing is taken from lockPairing's read, made after the row lock was
// granted; a caller that also locks the user row takes it first. The pairing_secret and the
// device_code are stored only hashed and never logged, audited or put in an error.

import (
	"context"
	"crypto/rand"
	"crypto/subtle"
	"errors"
	"fmt"
	"math/big"
	"net"
	"net/http"
	"net/url"
	"regexp"
	"strings"
	"time"

	"github.com/jackc/pgx/v5"

	"github.com/accreleus/quasar/control-plane/internal/audit"
	"github.com/accreleus/quasar/control-plane/internal/httpx"
	"github.com/accreleus/quasar/control-plane/internal/ratelimit"
)

const (
	pairingScreenInterval = 2
	pairingMaxLive        = 3
	pairingMaxMatch       = 3

	pairingStartRefill = 60 * time.Second
	pairingPollRefill  = 500 * time.Millisecond // 120 per user per minute
	redeemMissRefill   = 6 * time.Second
)

var (
	pairingSecretRe = regexp.MustCompile(`^[A-Za-z0-9_-]{43}$`)
	matchCodeRe     = regexp.MustCompile(`^[0-9]{4}$`)
)

// pairingLive is the one live predicate (control-api.md §Reverse QR sign-in, "States"),
// on the clock read when it is evaluated.
const pairingLive = `(p.state IN ('pending','redeemed','approved') AND p.expires_at > clock_timestamp()
	AND EXISTS (SELECT 1 FROM auth_tokens t WHERE t.id = p.started_by_token_id
	            AND t.revoked_at IS NULL AND t.expires_at > clock_timestamp()))`

const pairingReadSQL = `
	SELECT p.id::text, p.user_id::text, p.started_by_token_id::text, u.username, p.state, ` + pairingLive + `,
	       p.qr_expires_at > clock_timestamp(), p.qr_expires_at,
	       GREATEST(0, ceil(extract(epoch FROM p.qr_issued_at + interval '10 seconds' - clock_timestamp())))::int,
	       p.expires_at, GREATEST(0, ceil(extract(epoch FROM p.expires_at - clock_timestamp())))::int,
	       COALESCE(p.device_key, ''), COALESCE(p.stated_device_name, ''), COALESCE(p.stated_platform, ''),
	       p.stated_client_version, COALESCE(host(p.requested_ip), ''), COALESCE(p.match_code, ''),
	       p.match_attempts, p.redeemed_at, p.contested_at, p.contest, p.issued_device_id::text,
	       p.denied_reason, p.interval_secs,
	       p.last_polled_at IS NULL
	         OR p.last_polled_at <= clock_timestamp() - make_interval(secs => p.interval_secs - 1)
	FROM device_pairings p JOIN users u ON u.id = p.user_id
	WHERE p.id = $1::uuid`

const (
	pairingLockOwned    = `SELECT id::text FROM device_pairings WHERE id = $1::uuid AND started_by_token_id = $2::uuid FOR UPDATE`
	pairingLockBySecret = `SELECT id::text FROM device_pairings WHERE qr_secret_hash = $1 FOR UPDATE`
	pairingLockByCode   = `SELECT id::text FROM device_pairings WHERE device_code_hash = $1 FOR UPDATE`
	pairingLockByID     = `SELECT id::text FROM device_pairings WHERE id = $1::uuid FOR UPDATE`
)

// Transitions out of a live state. Each is conditional on its from-state and on
// pairingLive, which reads auth_tokens itself: the pairing lock does not cover the
// starting token, which a logout or device revoke can end at any time, so a write
// by id alone would act on a pairing that died after lockPairing's read.
// Zero rows: the move lost. auth_tokens is never locked (rotatePassword takes it
// before the pairings; locking it here would invert that order).
const (
	moveRefresh = `UPDATE device_pairings p
		SET qr_secret_hash = $2, qr_issued_at = clock_timestamp(),
		    qr_expires_at = LEAST(clock_timestamp() + interval '60 seconds', p.expires_at)
		WHERE p.id = $1::uuid AND p.state = 'pending' AND ` + pairingLive + ` RETURNING p.qr_expires_at`
	moveApprove = `UPDATE device_pairings p SET state = 'approved', decided_at = clock_timestamp()
		WHERE p.id = $1::uuid AND p.state = 'redeemed' AND ` + pairingLive
	moveMismatch = `UPDATE device_pairings p
		SET match_attempts = $2::int,
		    state = CASE WHEN $2::int >= 3 THEN 'denied' ELSE p.state END,
		    denied_reason = CASE WHEN $2::int >= 3 THEN 'match_failed' END,
		    decided_at = CASE WHEN $2::int >= 3 THEN clock_timestamp() END
		WHERE p.id = $1::uuid AND p.state = 'redeemed' AND ` + pairingLive
	moveDeny = `UPDATE device_pairings p SET state = 'denied', denied_reason = 'owner', decided_at = clock_timestamp()
		WHERE p.id = $1::uuid AND p.state IN ('pending','redeemed','approved') AND ` + pairingLive
	moveBind = `UPDATE device_pairings p
		SET state = 'redeemed', device_code_hash = $2, device_key = $3, stated_device_name = $4,
		    stated_platform = $5, stated_client_version = $6, requested_ip = $7::inet,
		    match_code = $8, redeemed_at = clock_timestamp()
		WHERE p.id = $1::uuid AND p.state = 'pending' AND p.qr_expires_at > clock_timestamp() AND ` + pairingLive
	moveContest = `UPDATE device_pairings p
		SET state = 'denied', denied_reason = 'contested', decided_at = clock_timestamp(),
		    contested_at = clock_timestamp(), contest = $2
		WHERE p.id = $1::uuid AND p.state IN ('redeemed','approved') AND ` + pairingLive
	moveIssue = `UPDATE device_pairings p SET state = 'issued', issued_at = clock_timestamp()
		WHERE p.id = $1::uuid AND p.state = 'approved' AND ` + pairingLive
	moveDisabledDeny = `UPDATE device_pairings p
		SET state = 'denied', denied_reason = 'account_disabled', decided_at = clock_timestamp()
		WHERE p.id = $1::uuid AND p.state = 'approved' AND ` + pairingLive
)

// move runs one transition write and reports whether it took the row.
func move(ctx context.Context, tx pgx.Tx, sql string, args ...any) (bool, error) {
	tag, err := tx.Exec(ctx, sql, args...)
	return tag.RowsAffected() == 1, err
}

var pairingThrottle = throttleSQL{
	raise: `UPDATE device_pairings SET interval_secs = $2 WHERE id = $1::uuid`,
	stamp: `UPDATE device_pairings SET last_polled_at = clock_timestamp() WHERE id = $1::uuid`,
}

// pairingRow is a pairing as read by pairingReadSQL. signInRow carries the owner and
// the redeemed device's stated fields, which its audit records name.
type pairingRow struct {
	signInRow
	tokenID        string
	username       string
	state          string
	live           bool
	qrLive         bool
	qrExpiresAt    time.Time
	refreshWait    int // seconds until a refresh is allowed
	expiresAt      time.Time
	expiresIn      int
	deviceKey      string
	clientVersion  *string
	matchCode      string
	matchAttempts  int
	redeemedAt     *time.Time
	contestedAt    *time.Time
	contest        map[string]any
	issuedDeviceID *string
	deniedReason   *string
	interval       int
	pollable       bool
}

func readPairing(ctx context.Context, q interface {
	QueryRow(context.Context, string, ...any) pgx.Row
}, id string) (pairingRow, error) {
	var p pairingRow
	err := q.QueryRow(ctx, pairingReadSQL, id).Scan(&p.id, &p.userID, &p.tokenID, &p.username, &p.state, &p.live,
		&p.qrLive, &p.qrExpiresAt, &p.refreshWait, &p.expiresAt, &p.expiresIn,
		&p.deviceKey, &p.deviceName, &p.platform, &p.clientVersion, &p.requestedIP, &p.matchCode,
		&p.matchAttempts, &p.redeemedAt, &p.contestedAt, &p.contest, &p.issuedDeviceID,
		&p.deniedReason, &p.interval, &p.pollable)
	return p, err
}

// lockPairing locks one pairing row, then reads it in a second statement, so no
// decision comes from a pre-lock snapshot or clock. pgx.ErrNoRows: no such row.
func lockPairing(ctx context.Context, tx pgx.Tx, lockSQL string, args ...any) (pairingRow, error) {
	var id string
	if err := tx.QueryRow(ctx, lockSQL, args...).Scan(&id); err != nil {
		return pairingRow{}, err
	}
	return readPairing(ctx, tx, id)
}

// effectiveState reads a live-state row that is not live as expired.
func (p pairingRow) effectiveState() string {
	switch p.state {
	case "pending", "redeemed", "approved":
		if !p.live {
			return "expired"
		}
	}
	return p.state
}

func (p pairingRow) wire() map[string]any {
	var device, contest any
	if p.redeemedAt != nil {
		device = map[string]any{
			"stated_device_name":    p.deviceName,
			"stated_platform":       p.platform,
			"stated_client_version": p.clientVersion,
			"requested_ip":          p.requestedIP,
			"redeemed_at":           p.redeemedAt.UTC(),
		}
	}
	if p.contestedAt != nil {
		contest = map[string]any{
			"stated_device_name": p.contest["stated_device_name"],
			"stated_platform":    p.contest["stated_platform"],
			"requested_ip":       p.contest["requested_ip"],
			"contested_at":       p.contestedAt.UTC(),
		}
	}
	return map[string]any{
		"id":                  p.id,
		"state":               p.effectiveState(),
		"account_username":    p.username,
		"expires_at":          p.expiresAt.UTC(),
		"interval":            pairingScreenInterval,
		"device":              device,
		"match_attempts_left": pairingMaxMatch - p.matchAttempts,
		"contest":             contest,
		"issued_device_id":    p.issuedDeviceID,
		"denied_reason":       p.deniedReason,
	}
}

var (
	errPairingNotFound = errors.New("pairing not found")
	errPairingConflict = errors.New("pairing not in a state this move accepts")
	errTooManyPairings = errors.New("too many live pairings")
)

// --- the screen ----------------------------------------------------------------

// pairingBase is the QR URL's https origin; false when PUBLIC_BASE_URL is set but
// not https, which start answers with 409.
func (h *Handler) pairingBase(r *http.Request) (string, bool) {
	if h.publicBaseURL == "" {
		return h.verificationBase(r), true
	}
	u, err := url.Parse(h.publicBaseURL)
	if err != nil || u.Scheme != "https" || u.Host == "" {
		return "", false
	}
	return "https://" + u.Host, true
}

const httpBaseMessage = "Signing in a phone needs PUBLIC_BASE_URL to be an https URL. Ask the admin to set it."

func qrWire(base, secret string, expiresAt time.Time) map[string]any {
	return map[string]any{"url": base + "/app/device-pair#pair=" + secret, "expires_at": expiresAt.UTC()}
}

func (h *Handler) handlePairingStart(w http.ResponseWriter, r *http.Request) {
	user, _ := UserFromContext(r.Context())
	f, _ := r.Context().Value(tokenCtxKey).(tokenFacts)
	base, ok := h.pairingBase(r)
	if !ok {
		httpx.WriteError(w, http.StatusConflict, httpx.CodeConflict, httpBaseMessage)
		return
	}
	if !h.pairingStart.allow(user.ID) {
		writeRateLimited(w, pairingStartRefill)
		return
	}
	secret, secretHash, err := generateToken()
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, httpx.CodeInternal, "could not start pairing")
		return
	}
	p, err := h.svc.store.startPairing(r.Context(), user.ID, f.id, secretHash)
	switch {
	case errors.Is(err, errTooManyPairings):
		writeRateLimited(w, pairingStartRefill)
		return
	case err != nil:
		h.log.Error("device pairing start failed", "err", err)
		httpx.WriteError(w, http.StatusInternalServerError, httpx.CodeInternal, "could not start pairing")
		return
	}
	w.Header().Set("Cache-Control", "no-store")
	httpx.WriteJSON(w, http.StatusCreated, map[string]any{"pairing": p.wire(), "qr": qrWire(base, secret, p.qrExpiresAt)})
}

func (s *store) startPairing(ctx context.Context, userID, tokenID, secretHash string) (pairingRow, error) {
	// Soft cap: counted, then inserted, not serialised (the contract allows overshoot).
	var live int
	if err := s.pool.QueryRow(ctx, `SELECT count(*) FROM device_pairings p WHERE p.user_id = $1::uuid AND `+pairingLive,
		userID).Scan(&live); err != nil {
		return pairingRow{}, fmt.Errorf("count live pairings: %w", err)
	}
	if live >= pairingMaxLive {
		return pairingRow{}, errTooManyPairings
	}
	var id string
	if err := s.pool.QueryRow(ctx, `
		INSERT INTO device_pairings (user_id, started_by_token_id, qr_secret_hash, qr_expires_at, expires_at)
		VALUES ($1::uuid, $2::uuid, $3, now() + interval '60 seconds', now() + interval '600 seconds')
		RETURNING id::text
	`, userID, tokenID, secretHash).Scan(&id); err != nil {
		return pairingRow{}, fmt.Errorf("insert pairing: %w", err)
	}
	return readPairing(ctx, s.pool, id)
}

// ownedPairing answers 404 for a malformed id; the store answers it for any pairing
// another token started.
func ownedPairing(w http.ResponseWriter, r *http.Request) (string, tokenFacts, bool) {
	f, _ := r.Context().Value(tokenCtxKey).(tokenFacts)
	id := r.PathValue("id")
	if !isUUID(id) {
		httpx.WriteError(w, http.StatusNotFound, httpx.CodeNotFound, "no such pairing")
		return "", f, false
	}
	return id, f, true
}

func (h *Handler) pairingError(w http.ResponseWriter, err error) {
	switch {
	case errors.Is(err, errPairingNotFound):
		httpx.WriteError(w, http.StatusNotFound, httpx.CodeNotFound, "no such pairing")
	case errors.Is(err, errPairingConflict):
		httpx.WriteError(w, http.StatusConflict, httpx.CodeConflict, "this pairing has ended or is not waiting for that step")
	case errors.Is(err, ErrUserNotFound):
		httpx.WriteError(w, http.StatusUnauthorized, httpx.CodeUnauthorized, "invalid or expired token")
	default:
		h.log.Error("device pairing failed", "err", err)
		httpx.WriteError(w, http.StatusInternalServerError, httpx.CodeInternal, "could not update the pairing")
	}
}

func (h *Handler) handlePairingGet(w http.ResponseWriter, r *http.Request) {
	user, _ := UserFromContext(r.Context())
	if !h.pairingPoll.allow(user.ID) {
		writeRateLimited(w, time.Second)
		return
	}
	id, f, ok := ownedPairing(w, r)
	if !ok {
		return
	}
	p, err := readPairing(r.Context(), h.svc.store.pool, id)
	if errors.Is(err, pgx.ErrNoRows) || (err == nil && p.tokenID != f.id) {
		err = errPairingNotFound
	}
	if err != nil {
		h.pairingError(w, err)
		return
	}
	httpx.WriteJSON(w, http.StatusOK, map[string]any{"pairing": p.wire()})
}

type refreshTooSoon struct{ wait int }

func (e refreshTooSoon) Error() string { return "refresh too soon" }

func (h *Handler) handlePairingRefresh(w http.ResponseWriter, r *http.Request) {
	id, f, ok := ownedPairing(w, r)
	if !ok {
		return
	}
	base, ok := h.pairingBase(r)
	if !ok {
		httpx.WriteError(w, http.StatusConflict, httpx.CodeConflict, httpBaseMessage)
		return
	}
	secret, secretHash, err := generateToken()
	if err != nil {
		h.pairingError(w, err)
		return
	}
	qrExpires, err := h.svc.store.refreshPairing(r.Context(), id, f.id, secretHash)
	var soon refreshTooSoon
	if errors.As(err, &soon) {
		writeRateLimited(w, time.Duration(soon.wait)*time.Second)
		return
	}
	if err != nil {
		h.pairingError(w, err)
		return
	}
	w.Header().Set("Cache-Control", "no-store")
	httpx.WriteJSON(w, http.StatusOK, map[string]any{"qr": qrWire(base, secret, qrExpires)})
}

func (s *store) refreshPairing(ctx context.Context, id, tokenID, secretHash string) (time.Time, error) {
	tx, err := s.pool.Begin(ctx)
	if err != nil {
		return time.Time{}, err
	}
	defer tx.Rollback(ctx) //nolint:errcheck — no-op after commit
	p, err := lockPairing(ctx, tx, pairingLockOwned, id, tokenID)
	if errors.Is(err, pgx.ErrNoRows) {
		return time.Time{}, errPairingNotFound
	}
	if err != nil {
		return time.Time{}, err
	}
	if p.effectiveState() != "pending" {
		return time.Time{}, errPairingConflict
	}
	if p.refreshWait > 0 {
		return time.Time{}, refreshTooSoon{p.refreshWait}
	}
	var qrExpires time.Time
	err = tx.QueryRow(ctx, moveRefresh, p.id, secretHash).Scan(&qrExpires)
	if errors.Is(err, pgx.ErrNoRows) {
		return time.Time{}, errPairingConflict
	}
	if err != nil {
		return time.Time{}, err
	}
	return qrExpires, tx.Commit(ctx)
}

func (h *Handler) handlePairingApprove(w http.ResponseWriter, r *http.Request) {
	id, f, ok := ownedPairing(w, r)
	if !ok {
		return
	}
	var req struct {
		MatchCode string `json:"match_code"`
	}
	if !decodeJSON(w, r, &req) {
		return
	}
	if !matchCodeRe.MatchString(req.MatchCode) {
		httpx.WriteError(w, http.StatusBadRequest, httpx.CodeValidationFailed, "match_code must be the 4 digits the phone shows")
		return
	}
	user, _ := UserFromContext(r.Context())
	left, err := h.svc.store.approvePairing(r.Context(), user.ID, f.id, id, req.MatchCode)
	if err != nil {
		h.pairingError(w, err)
		return
	}
	if left < 0 {
		w.WriteHeader(http.StatusNoContent)
		return
	}
	httpx.WriteJSON(w, http.StatusConflict, map[string]any{
		"error":         map[string]any{"code": httpx.CodeMatchCodeMismatch, "message": "that code does not match the phone"},
		"attempts_left": left,
	})
}

// approvePairing compares the match code under the pairing's lock. left is -1 on a
// match, else the attempts left after this wrong code (0: now denied).
func (s *store) approvePairing(ctx context.Context, userID, tokenID, id, code string) (int, error) {
	tx, err := s.pool.Begin(ctx)
	if err != nil {
		return 0, err
	}
	defer tx.Rollback(ctx) //nolint:errcheck — no-op after commit
	if _, err := tx.Exec(ctx, `SELECT 1 FROM users WHERE id = $1::uuid FOR SHARE`, userID); err != nil {
		return 0, err
	}
	// Its own statement, after the lock: it must see a revocation that committed during the wait.
	var one int
	err = tx.QueryRow(ctx, `
		SELECT 1 FROM auth_tokens t JOIN users u ON u.id = t.user_id
		WHERE t.id = $1::uuid AND t.revoked_at IS NULL AND t.expires_at > clock_timestamp() AND u.disabled_at IS NULL
	`, tokenID).Scan(&one)
	if errors.Is(err, pgx.ErrNoRows) {
		return 0, ErrUserNotFound
	}
	if err != nil {
		return 0, err
	}
	p, err := lockPairing(ctx, tx, pairingLockOwned, id, tokenID)
	if errors.Is(err, pgx.ErrNoRows) {
		return 0, errPairingNotFound
	}
	if err != nil {
		return 0, err
	}
	if p.effectiveState() != "redeemed" {
		return 0, errPairingConflict
	}
	if subtle.ConstantTimeCompare([]byte(code), []byte(p.matchCode)) == 1 {
		ok, err := move(ctx, tx, moveApprove, p.id)
		if err != nil || !ok {
			return 0, conflictUnless(err)
		}
		if err := audit.RecordTx(ctx, tx, p.userID, "device_pairing.approved", "device_pairing", p.id, p.auditDetails()); err != nil {
			return 0, err
		}
		return -1, tx.Commit(ctx)
	}
	attempts := p.matchAttempts + 1
	ok, err := move(ctx, tx, moveMismatch, p.id, attempts)
	if err != nil || !ok {
		return 0, conflictUnless(err)
	}
	left := pairingMaxMatch - attempts
	if left == 0 {
		if err := recordPairingDenied(ctx, tx, p, "match_failed"); err != nil {
			return 0, err
		}
	}
	return left, tx.Commit(ctx)
}

func recordPairingDenied(ctx context.Context, tx pgx.Tx, p pairingRow, reason string) error {
	details := p.auditDetails()
	details["denied_reason"] = reason
	return audit.RecordTx(ctx, tx, p.userID, "device_pairing.denied", "device_pairing", p.id, details)
}

// conflictUnless is the answer for a transition write that took no row: 409.
func conflictUnless(err error) error {
	if err != nil {
		return err
	}
	return errPairingConflict
}

func (h *Handler) handlePairingDeny(w http.ResponseWriter, r *http.Request) {
	id, f, ok := ownedPairing(w, r)
	if !ok {
		return
	}
	if err := h.svc.store.denyPairing(r.Context(), id, f.id); err != nil {
		h.pairingError(w, err)
		return
	}
	w.WriteHeader(http.StatusNoContent)
}

func (s *store) denyPairing(ctx context.Context, id, tokenID string) error {
	tx, err := s.pool.Begin(ctx)
	if err != nil {
		return err
	}
	defer tx.Rollback(ctx) //nolint:errcheck — no-op after commit
	p, err := lockPairing(ctx, tx, pairingLockOwned, id, tokenID)
	if errors.Is(err, pgx.ErrNoRows) {
		return errPairingNotFound
	}
	if err != nil {
		return err
	}
	switch p.effectiveState() {
	case "pending", "redeemed", "approved":
	default:
		return errPairingConflict
	}
	if ok, err := move(ctx, tx, moveDeny, p.id); err != nil || !ok {
		return conflictUnless(err)
	}
	if p.state != "pending" { // a cancel of a pending pairing writes nothing
		if err := recordPairingDenied(ctx, tx, p, "owner"); err != nil {
			return err
		}
	}
	return tx.Commit(ctx)
}

// --- the phone -------------------------------------------------------------------

type redeemOutcome int

const (
	redeemMiss redeemOutcome = iota
	redeemBound
	redeemContested
)

type redeemResult struct {
	outcome    redeemOutcome
	deviceCode string
	matchCode  string
	expiresIn  int
	row        pairingRow
	contest    map[string]any
	recorded   bool // this redeem recorded the pairing's contest
	charged    bool // counts against the source's redeem budget
}

func (h *Handler) handleDeviceRedeem(w http.ResponseWriter, r *http.Request) {
	if h.refusePlaintext(w, r, "POST /v1/auth/device/redeem") {
		return
	}
	var req struct {
		PairingSecret   string  `json:"pairing_secret"`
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
	msg := validateDeviceStart(req.DeviceKey, name, req.Platform, req.ClientVersion)
	if !pairingSecretRe.MatchString(req.PairingSecret) {
		msg = "pairing_secret must be the 43 characters from the QR code"
	}
	if msg != "" {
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
		httpx.WriteError(w, http.StatusInternalServerError, httpx.CodeInternal, "could not redeem")
		return
	}
	res, err := h.svc.store.redeemPairing(r.Context(), hashToken(req.PairingSecret), req.DeviceKey, name, req.Platform, req.ClientVersion, ip)
	if err != nil {
		h.log.Error("device pairing redeem failed", "err", err)
		httpx.WriteError(w, http.StatusInternalServerError, httpx.CodeInternal, "could not redeem")
		return
	}
	if res.outcome == redeemBound {
		w.Header().Set("Cache-Control", "no-store")
		httpx.WriteJSON(w, http.StatusOK, map[string]any{
			"device_code": res.deviceCode,
			"match_code":  res.matchCode,
			"expires_in":  res.expiresIn,
			"interval":    deviceSignInInterval,
		})
		return
	}
	if res.charged && !h.redeemMiss.allow(ratelimit.PrefixKey(r, h.trustedProxies)) {
		writeRateLimited(w, redeemMissRefill)
		return
	}
	httpx.WriteError(w, http.StatusBadRequest, httpx.CodeExpiredToken, "this code has expired or was already used; scan the code on the screen again")
}

func (s *store) redeemPairing(ctx context.Context, secretHash, deviceKey, name, platform string, clientVersion *string, ip string) (redeemResult, error) {
	tx, err := s.pool.Begin(ctx)
	if err != nil {
		return redeemResult{}, err
	}
	defer tx.Rollback(ctx) //nolint:errcheck — no-op after commit
	p, err := lockPairing(ctx, tx, pairingLockBySecret, secretHash)
	if errors.Is(err, pgx.ErrNoRows) {
		return redeemResult{outcome: redeemMiss, charged: true}, nil
	}
	if err != nil {
		return redeemResult{}, err
	}
	res := redeemResult{row: p}
	switch {
	case p.state == "pending" && p.live && p.qrLive:
		code, codeHash, err := generateToken()
		if err != nil {
			return redeemResult{}, err
		}
		match, err := newMatchCode()
		if err != nil {
			return redeemResult{}, err
		}
		ok, err := move(ctx, tx, moveBind, p.id, codeHash, deviceKey, name, platform, clientVersion, ip, match)
		if err != nil {
			return redeemResult{}, fmt.Errorf("bind pairing: %w", err)
		}
		if !ok { // the pairing died after the read: never redeemed, a charged miss
			return redeemResult{outcome: redeemMiss, charged: true}, nil
		}
		res.outcome, res.deviceCode, res.matchCode, res.expiresIn = redeemBound, code, match, p.expiresIn
	case p.redeemedAt != nil:
		res.outcome = redeemContested
		res.contest = map[string]any{"stated_device_name": name, "stated_platform": platform, "requested_ip": ip}
		live := p.live && (p.state == "redeemed" || p.state == "approved")
		if live { // neither device gets a token
			ok, err := move(ctx, tx, moveContest, p.id, res.contest)
			if err != nil {
				return redeemResult{}, fmt.Errorf("contest pairing: %w", err)
			}
			if ok {
				res.recorded = true
				break
			}
			// The pairing died after the read: record the contest as on any ended row.
			if p, err = readPairing(ctx, tx, p.id); err != nil {
				return redeemResult{}, err
			}
			res.row = p
		}
		switch {
		case p.contestedAt == nil:
			_, err = tx.Exec(ctx, `UPDATE device_pairings SET contested_at = clock_timestamp(), contest = $2 WHERE id = $1::uuid`,
				p.id, res.contest)
			res.recorded, res.charged = true, true
		default:
			res.charged = true
		}
		if err != nil {
			return redeemResult{}, fmt.Errorf("contest pairing: %w", err)
		}
	default: // never redeemed: an expired secret, a cancelled or swept pending pairing
		res.outcome, res.charged = redeemMiss, true
		return res, nil
	}
	if res.recorded {
		details := res.row.auditDetails()
		details["contest"] = res.contest
		if err := audit.RecordTx(ctx, tx, res.row.userID, "device_pairing.contested", "device_pairing", res.row.id, details); err != nil {
			return redeemResult{}, err
		}
	}
	return res, tx.Commit(ctx)
}

func newMatchCode() (string, error) {
	n, err := rand.Int(rand.Reader, big.NewInt(10000))
	if err != nil {
		return "", fmt.Errorf("draw match code: %w", err)
	}
	return fmt.Sprintf("%04d", n.Int64()), nil
}

// pollPairing continues the phone's poll (in tx, from pollDeviceSignIn) for a
// device_code that names no device sign-in.
func (s *Service) pollPairing(ctx context.Context, tx pgx.Tx, hash, userAgent string) (pollResult, error) {
	p, err := lockPairing(ctx, tx, pairingLockByCode, hash)
	if errors.Is(err, pgx.ErrNoRows) {
		return pollResult{outcome: pollUnknown}, nil
	}
	if err != nil {
		return pollResult{}, fmt.Errorf("pairing poll: %w", err)
	}
	res := pollResult{row: p.signInRow}
	if slow, err := throttle(ctx, tx, pairingThrottle, p.id, p.pollable, p.interval, &res); err != nil || slow {
		return res, err
	}
	switch p.effectiveState() {
	case "redeemed":
		res.outcome = pollPending
	case "denied":
		res.outcome = pollDenied
	case "approved":
		return s.issuePairing(ctx, res, userAgent)
	default:
		res.outcome = pollExpired
	}
	return res, nil
}

// issuePairing is the approved → issued transaction: the owner's row, then the pairing row.
func (s *Service) issuePairing(ctx context.Context, res pollResult, userAgent string) (pollResult, error) {
	tx, err := s.store.pool.Begin(ctx)
	if err != nil {
		return res, fmt.Errorf("begin pairing issue: %w", err)
	}
	defer tx.Rollback(ctx) //nolint:errcheck — no-op after commit
	u, disabled, err := lockUser(ctx, tx, res.row.userID)
	if errors.Is(err, pgx.ErrNoRows) {
		res.outcome = pollExpired
		return res, nil
	}
	if err != nil {
		return res, err
	}
	p, err := lockPairing(ctx, tx, pairingLockByID, res.row.id)
	if errors.Is(err, pgx.ErrNoRows) {
		res.outcome = pollExpired
		return res, nil
	}
	if err != nil {
		return res, fmt.Errorf("lock pairing: %w", err)
	}
	res.row = p.signInRow
	switch st := p.effectiveState(); {
	case st == "denied":
		res.outcome = pollDenied
		return res, nil
	case st != "approved":
		res.outcome = pollExpired
		return res, nil
	case disabled:
		ok, err := move(ctx, tx, moveDisabledDeny, p.id)
		if err != nil {
			return res, fmt.Errorf("deny pairing for disabled account: %w", err)
		}
		if !ok {
			return s.lostIssue(ctx, tx, res)
		}
		res.outcome = pollDenied
		return res, tx.Commit(ctx)
	}
	// The approved → issued write comes before the mint: no token unless it took the row.
	ok, err := move(ctx, tx, moveIssue, p.id)
	if err != nil {
		return res, fmt.Errorf("issue pairing: %w", err)
	}
	if !ok {
		return s.lostIssue(ctx, tx, res)
	}
	if res.deviceID, res.token, err = s.mintDeviceToken(ctx, tx, u, p.deviceKey, p.deviceName, userAgent); err != nil {
		return res, err
	}
	if _, err := tx.Exec(ctx, `UPDATE device_pairings SET issued_device_id = $2::uuid WHERE id = $1::uuid`,
		p.id, res.deviceID); err != nil {
		return res, fmt.Errorf("record issued device: %w", err)
	}
	if err := recordIssued(ctx, tx, "device_pairing", res); err != nil {
		return res, err
	}
	if err := tx.Commit(ctx); err != nil {
		return res, fmt.Errorf("commit pairing issue: %w", err)
	}
	res.outcome = pollIssued
	return res, nil
}

// lostIssue answers a poll whose transition write took no row, for the state the
// re-read finds: denied → access_denied, anything else → expired_token.
func (s *Service) lostIssue(ctx context.Context, tx pgx.Tx, res pollResult) (pollResult, error) {
	p, err := readPairing(ctx, tx, res.row.id)
	if err != nil && !errors.Is(err, pgx.ErrNoRows) {
		return res, err
	}
	res.outcome = pollExpired
	if err == nil && p.effectiveState() == "denied" {
		res.outcome = pollDenied
	}
	return res, nil
}

// SweepDevicePairings deletes pairings more than 1 hour past expires_at; the
// auth.token_janitor job drives it.
func (s *Service) SweepDevicePairings(ctx context.Context) (int64, error) {
	tag, err := s.store.pool.Exec(ctx, `DELETE FROM device_pairings WHERE expires_at < now() - interval '1 hour'`)
	if err != nil {
		return 0, fmt.Errorf("sweep device pairings: %w", err)
	}
	return tag.RowsAffected(), nil
}

// isUUID reports whether s is a canonical 8-4-4-4-12 hex uuid; a malformed path id
// is a 404, not a cast error.
func isUUID(s string) bool {
	if len(s) != 36 {
		return false
	}
	for i, c := range s {
		if i == 8 || i == 13 || i == 18 || i == 23 {
			if c != '-' {
				return false
			}
			continue
		}
		if !((c >= '0' && c <= '9') || (c >= 'a' && c <= 'f') || (c >= 'A' && c <= 'F')) {
			return false
		}
	}
	return true
}
