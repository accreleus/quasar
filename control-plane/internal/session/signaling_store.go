package session

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"fmt"
	"time"

	"github.com/jackc/pgx/v5"
)

var (
	// ErrTokenInvalid is returned when the signaling token is not found, has
	// expired, or has already been consumed. Mapped to WS close 4401.
	ErrTokenInvalid = errors.New("signaling token invalid, expired, or already used")
	// ErrSessionTerminal is returned when the session is already stopped or failed.
	// Mapped to WS close 4404.
	ErrSessionTerminal = errors.New("session is terminal")
	// ErrSessionNotReady is returned when the session has no host assigned yet
	// (state pending). The client should retry shortly. Mapped to WS close 4409.
	ErrSessionNotReady = errors.New("session not yet assigned to a host")
)

// ConsumeSignalingToken hashes plaintext, validates TTL and single-use,
// atomically stamps consumed_at, and returns the session, the user_devices id the
// token was minted under ("" when it had no device binding) and when it was
// minted, its place in the session's mint order. FOR UPDATE on the
// token ensures two concurrent WS connects with the same token cannot both
// succeed. FOR SHARE on the session row serialises against Store.transition's
// FOR UPDATE, so a stop cannot commit between the state read and the consume.
//
// Only kind = 'signaling' rows are redeemable here: a transport token (schema.md session_tokens
// kind) is a different credential and answers ErrTokenInvalid exactly like an unknown one.
//
// Lock order is session row, then token row: app, host and user deletion lock
// `sessions` and cascade into `session_tokens`, and the reverse order here
// would deadlock against them. So the token is first read unlocked, only to
// learn its session, and validated again once it is locked.
func (s *Store) ConsumeSignalingToken(ctx context.Context, plaintext string) (Session, string, time.Time, error) {
	h := sha256.Sum256([]byte(plaintext))
	hash := hex.EncodeToString(h[:])

	tx, err := s.pool.Begin(ctx)
	if err != nil {
		return Session{}, "", time.Time{}, fmt.Errorf("begin tx: %w", err)
	}
	defer tx.Rollback(ctx) //nolint:errcheck

	var state State
	var hostID *string
	var expired, consumed bool
	var sessionID, deviceID string
	var mintedAt time.Time
	err = tx.QueryRow(ctx, `SELECT session_id::text FROM session_tokens WHERE token_hash = $1 AND kind = 'signaling'`, hash).Scan(&sessionID)
	if err == nil {
		err = tx.QueryRow(ctx, `SELECT state, host_id::text FROM sessions WHERE id = $1::uuid FOR SHARE`, sessionID).
			Scan(&state, &hostID)
	}
	if err == nil {
		err = tx.QueryRow(ctx, `
			SELECT expires_at < now(), consumed_at IS NOT NULL, COALESCE(device_id::text, ''), created_at
			FROM session_tokens WHERE token_hash = $1 AND kind = 'signaling' FOR UPDATE
		`, hash).Scan(&expired, &consumed, &deviceID, &mintedAt)
	}
	// No row at any step: an unknown token, or one deleted with its session.
	if errors.Is(err, pgx.ErrNoRows) {
		return Session{}, "", time.Time{}, ErrTokenInvalid
	}
	if err != nil {
		return Session{}, "", time.Time{}, fmt.Errorf("lookup token: %w", err)
	}

	if expired || consumed {
		return Session{}, "", time.Time{}, ErrTokenInvalid
	}
	// Stopping too: MintSignalingToken refuses it, and a token minted before the
	// stop must not attach to a stream that is being ended.
	if state.IsTerminal() || state == StateStopping {
		return Session{}, "", time.Time{}, ErrSessionTerminal
	}
	if hostID == nil {
		return Session{}, "", time.Time{}, ErrSessionNotReady
	}

	_, err = tx.Exec(ctx, `
		UPDATE session_tokens SET consumed_at = now()
		WHERE token_hash = $1 AND kind = 'signaling'
	`, hash)
	if err != nil {
		return Session{}, "", time.Time{}, fmt.Errorf("consume token: %w", err)
	}

	sess, err := scanSession(tx.QueryRow(ctx, selectSessionSQL+` WHERE id = $1::uuid`, sessionID))
	if err != nil {
		return Session{}, "", time.Time{}, err
	}
	if err := tx.Commit(ctx); err != nil {
		return Session{}, "", time.Time{}, fmt.Errorf("commit: %w", err)
	}
	return sess, deviceID, mintedAt, nil
}

// MintSignalingToken creates another independently single-use token for a live
// session. Ownership is checked by the HTTP handler before this method is called.
// deviceID is the caller's token binding ("" or malformed: none), kept on the row.
//
// created_at is the mint order the relay decides takeovers by (schema.md session_tokens), so it
// must grow with every mint even when the clock steps back.
func (s *Store) MintSignalingToken(ctx context.Context, sessionID, deviceID string) (signalingToken, error) {
	if !isValidUUID(deviceID) {
		deviceID = ""
	}
	if !isValidUUID(sessionID) {
		return signalingToken{}, ErrSessionTerminal
	}
	token, err := newSignalingToken(time.Now())
	if err != nil {
		return signalingToken{}, err
	}
	tag, err := s.pool.Exec(ctx, `
		INSERT INTO session_tokens (session_id, token_hash, expires_at, kind, device_id, created_at)
		SELECT id, $2, $3, 'signaling', (SELECT d.id FROM user_devices d WHERE d.id = NULLIF($5, '')::uuid), GREATEST(now(), (
			SELECT max(t.created_at) + interval '1 microsecond' FROM session_tokens t
			WHERE t.session_id = sessions.id
		)) FROM sessions
		WHERE id = $1::uuid AND state = ANY($4)
	`, sessionID, token.Hash, token.ExpiresAt, tokenMintStates, deviceID)
	if err != nil {
		return signalingToken{}, fmt.Errorf("insert signaling token: %w", err)
	}
	if tag.RowsAffected() == 0 {
		return signalingToken{}, ErrSessionTerminal
	}
	return token, nil
}

// MintTransportToken creates a WebTransport token (kind 'transport') for a live session. The
// agent, not this table, enforces its single use, so consumed_at stays NULL. Ownership is
// checked by the caller. deviceID is the minting bearer token's device, "" for none.
func (s *Store) MintTransportToken(ctx context.Context, sessionID, deviceID string) (transportGrant, error) {
	if !isValidUUID(sessionID) {
		return transportGrant{}, ErrSessionTerminal
	}
	token, err := newSignalingToken(time.Now())
	if err != nil {
		return transportGrant{}, err
	}
	tag, err := s.pool.Exec(ctx, `
		INSERT INTO session_tokens (session_id, token_hash, expires_at, kind, device_id)
		SELECT id, $2, $3, 'transport', (SELECT d.id FROM user_devices d WHERE d.id = NULLIF($5, '')::uuid) FROM sessions
		WHERE id = $1::uuid AND state = ANY($4)
	`, sessionID, token.Hash, token.ExpiresAt, tokenMintStates, deviceID)
	if err != nil {
		return transportGrant{}, fmt.Errorf("insert transport token: %w", err)
	}
	if tag.RowsAffected() == 0 {
		return transportGrant{}, ErrSessionTerminal
	}
	return token, nil
}

// SetTransportFallbackReason records why the client last fell back from WebTransport. Terminal
// sessions keep the reason they ended with.
func (s *Store) SetTransportFallbackReason(ctx context.Context, sessionID, reason string) error {
	if !isValidUUID(sessionID) {
		return nil
	}
	tag, err := s.pool.Exec(ctx, `
		UPDATE sessions SET transport_fallback_reason = $2
		WHERE id = $1::uuid AND state NOT IN ('stopped', 'failed')
	`, sessionID, reason)
	if err != nil {
		return fmt.Errorf("set transport fallback reason: %w", err)
	}
	if tag.RowsAffected() > 0 {
		s.notifyWake(sessionID)
	}
	return nil
}
