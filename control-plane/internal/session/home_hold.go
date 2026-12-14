package session

import (
	"context"
	"errors"
	"fmt"

	"github.com/accreleus/quasar/control-plane/internal/agentws"
	"github.com/jackc/pgx/v5"
)

// HomeHoldDecision is private dispatch correlation. It is never serialized,
// logged or sent to the agent. Only Created holds may be released for a proven
// pre-handoff failure or an exact-epoch negative ack.
type HomeHoldDecision struct {
	Token     string
	Created   bool
	UserID    string
	AppID     string
	SessionID string
}

// errSwapSharedHoldLost: a swap that shares would have been dispatched without a
// hold on its Steam claim (the epoch lost cleanup, or the hold is gone). The swap
// is rejected so the user's retry re-enters GuardHomeForSwapWithHold, which takes
// the own and Steam holds together or, without cleanup, drops the share.
var errSwapSharedHoldLost = errors.New("the swap's shared Steam hold was released before handoff")

// ClearQualifiedHomeHolds consumes authenticated cleanup proof from the
// current cleanup-capable reporting connection. A missing historical session
// row is allowed; a present row must still belong to the reporting host.
// Claim rows are locked in canonical order and NULL-host claims stay held.
func (s *Store) ClearQualifiedHomeHolds(ctx context.Context, hostID, sessionID string) error {
	_, err := s.clearQualifiedHomeHolds(ctx, hostID, sessionID, nil)
	return err
}

// stopReasonProofUnapplied marks a terminal adopted runtime row whose qualified
// cleanup proof arrived on the wire but failed to apply in the DB, persisted on
// the next DB write for its live adopter so even a control-plane restart before
// ReconcilePendingHomes finishes cannot repark a smaller fresh build with the
// old runtime's dimensions. Cleared once the retried proof applies.
const stopReasonProofUnapplied = "proof_unapplied"

// clearQualifiedHomeHolds is ClearQualifiedHomeHolds reporting how many holds
// it released. stopInFlight (nil: never) says whether a row adopting sessionID is
// a failed adopter whose stop is still in flight (Coordinator.adopterStops).
func (s *Store) clearQualifiedHomeHolds(ctx context.Context, hostID, sessionID string, stopInFlight func(adopter string) bool) (int, error) {
	tx, err := s.pool.Begin(ctx)
	if err != nil {
		return 0, fmt.Errorf("begin home cleanup proof: %w", err)
	}
	defer tx.Rollback(ctx) //nolint:errcheck
	var owner *string
	err = tx.QueryRow(ctx, `SELECT host_id::text FROM sessions WHERE id=$1::uuid FOR UPDATE`, sessionID).Scan(&owner)
	if err != nil && !errors.Is(err, pgx.ErrNoRows) {
		return 0, fmt.Errorf("lock cleanup session: %w", err)
	}
	if err == nil && (owner == nil || *owner != hostID) {
		return 0, nil
	}
	// The hold passes to a live row adopting the ended runtime, or to a failed one
	// whose stop is still in flight (#1615). Candidates are locked before the
	// marker is read: failStart records it before failing the row, so a row read
	// as failed already has its marker.
	adoptRows, err := tx.Query(ctx, `SELECT id::text, state NOT IN ('stopped','failed') FROM sessions
		WHERE adopt_session_id=$1::uuid AND host_id=$2::uuid ORDER BY id FOR UPDATE`, sessionID, hostID)
	if err != nil {
		return 0, fmt.Errorf("lock adopting session: %w", err)
	}
	var adopter *string
	var adopterLive bool
	for adoptRows.Next() {
		var id string
		var live bool
		if err := adoptRows.Scan(&id, &live); err != nil {
			adoptRows.Close()
			return 0, fmt.Errorf("read adopting session: %w", err)
		}
		if adopter == nil && (live || (stopInFlight != nil && stopInFlight(id))) {
			adopter, adopterLive = &id, live
		}
	}
	if err := adoptRows.Err(); err != nil {
		adoptRows.Close()
		return 0, fmt.Errorf("read adopting sessions: %w", err)
	}
	adoptRows.Close()
	// A live adopter's runtime ended: the agent declined and builds fresh, so it adopts
	// nothing. A failed adopter keeps the link, which homeHoldRefusal reads as stopping.
	if adopter != nil && adopterLive {
		if _, err := tx.Exec(ctx, `UPDATE sessions SET adopt_session_id = NULL WHERE id = $1::uuid`, *adopter); err != nil {
			return 0, fmt.Errorf("clear declined adoption: %w", err)
		}
	}
	// Clear any unapplied-proof durability marker now that the proof is committing.
	if _, err := tx.Exec(ctx, `UPDATE sessions SET stop_reason = NULL
		WHERE id = $1::uuid AND host_id = $2::uuid AND stop_reason = $3`,
		sessionID, hostID, stopReasonProofUnapplied); err != nil {
		return 0, fmt.Errorf("clear proof-unapplied marker: %w", err)
	}
	rows, err := tx.Query(ctx, `SELECT user_id::text,canonical_app_id::text
		FROM managed_home_claims WHERE pending_home_session_id=$1::uuid
		ORDER BY user_id,canonical_app_id FOR UPDATE`, sessionID)
	if err != nil {
		return 0, fmt.Errorf("lock pending home claims: %w", err)
	}
	type key struct{ user, app string }
	var keys []key
	for rows.Next() {
		var k key
		if err := rows.Scan(&k.user, &k.app); err != nil {
			rows.Close()
			return 0, fmt.Errorf("read pending home claim: %w", err)
		}
		keys = append(keys, k)
	}
	if err := rows.Err(); err != nil {
		rows.Close()
		return 0, fmt.Errorf("read pending home claims: %w", err)
	}
	rows.Close()
	cleared := 0
	for _, k := range keys {
		if adopter != nil {
			if _, err := tx.Exec(ctx, `UPDATE managed_home_claims SET pending_home_session_id=$3::uuid
				WHERE user_id=$1::uuid AND canonical_app_id=$2::uuid
				  AND pending_home_session_id=$4::uuid AND host_id=$5::uuid`,
				k.user, k.app, *adopter, sessionID, hostID); err != nil {
				return 0, fmt.Errorf("pass home hold to adopter: %w", err)
			}
			continue
		}
		tag, err := tx.Exec(ctx, `UPDATE managed_home_claims SET pending_home_session_id=NULL,
			pending_home_token=NULL,pending_home_started_at=NULL
			WHERE user_id=$1::uuid AND canonical_app_id=$2::uuid
			  AND pending_home_session_id=$3::uuid AND host_id=$4::uuid`,
			k.user, k.app, sessionID, hostID)
		if err != nil {
			return 0, fmt.Errorf("apply qualified home cleanup: %w", err)
		}
		cleared += int(tag.RowsAffected())
	}
	if err := tx.Commit(ctx); err != nil {
		return 0, fmt.Errorf("commit home cleanup proof: %w", err)
	}
	return cleared, nil
}

// markUnappliedAdoptProof durably records on the terminal adopted runtime row
// that its qualified cleanup proof already arrived from hostID (but failed to
// apply in the DB) when its adopter reports state. Runs before the adopter's
// own transaction so lock order stays single-row on the runtime id.
func (s *Store) markUnappliedAdoptProof(ctx context.Context, hostID, adopterID string, unapplied []string) (string, error) {
	if !isValidUUID(hostID) || !isValidUUID(adopterID) || len(unapplied) == 0 {
		return "", nil
	}
	var adopts *string
	err := s.pool.QueryRow(ctx, `SELECT adopt_session_id::text FROM sessions
		WHERE id = $1::uuid AND host_id = $2::uuid`, adopterID, hostID).Scan(&adopts)
	if errors.Is(err, pgx.ErrNoRows) || err == nil && adopts == nil {
		return "", nil
	}
	if err != nil {
		return "", fmt.Errorf("read adopter runtime id: %w", err)
	}
	matched := false
	for _, id := range unapplied {
		if id == *adopts {
			matched = true
			break
		}
	}
	if !matched {
		return "", nil
	}
	if _, err := s.pool.Exec(ctx, `UPDATE sessions SET stop_reason = COALESCE(stop_reason, $3)
		WHERE id = $1::uuid AND host_id = $2::uuid AND state IN ('stopped','failed')`,
		*adopts, hostID, stopReasonProofUnapplied); err != nil {
		return "", fmt.Errorf("persist unapplied proof marker: %w", err)
	}
	return *adopts, nil
}

// HeldTerminalSessionIDsOnHost is the recovery scan after a capable register
// and on each capped retry tick. A lost terminal may have been followed by
// heartbeat reaping on the same connection, so this cannot be register-only.
// A runtime a live row is adopting is skipped while the adopter is still
// pending/assigned (stopping it would cold-start that row); once the adopter
// reaches starting/running/stopping, an unapplied declined-runtime proof may
// have left adopt_session_id pointing at a terminal or missing row after the
// home hold already moved, so that runtime id is included too (contract-safe
// no-op if the runtime was actually adopted, agent-api.md:1297-1300).
func (s *Store) HeldTerminalSessionIDsOnHost(ctx context.Context, hostID string) ([]string, error) {
	rows, err := s.pool.Query(ctx, `SELECT id FROM (
		SELECT c.pending_home_session_id::text AS id
		FROM managed_home_claims c
		LEFT JOIN sessions s ON s.id=c.pending_home_session_id
		WHERE c.host_id=$1::uuid AND c.pending_home_session_id IS NOT NULL
		  AND (s.id IS NULL OR s.state IN ('stopped','failed'))
		  AND NOT EXISTS (SELECT 1 FROM sessions a WHERE a.adopt_session_id=c.pending_home_session_id
		        AND a.state NOT IN ('stopped','failed'))
		UNION
		SELECT a.adopt_session_id::text AS id
		FROM sessions a
		LEFT JOIN sessions s ON s.id=a.adopt_session_id
		WHERE a.host_id=$1::uuid
		  AND a.adopt_session_id IS NOT NULL
		  AND a.state IN ('starting','running','stopping')
		  AND (s.id IS NULL OR s.state IN ('stopped','failed'))
	) t
	ORDER BY id`, hostID)
	if err != nil {
		return nil, fmt.Errorf("scan pending home cleanup: %w", err)
	}
	defer rows.Close()
	var ids []string
	for rows.Next() {
		var id string
		if err := rows.Scan(&id); err != nil {
			return nil, fmt.Errorf("read pending cleanup session: %w", err)
		}
		ids = append(ids, id)
	}
	if err := rows.Err(); err != nil {
		return nil, fmt.Errorf("read pending cleanup sessions: %w", err)
	}
	return ids, nil
}

// ReconcilePendingHomes asks the exact capable epoch to repeat stop until its
// qualified terminal arrives. A stop ack is deliberately ignored as proof.
// Running sessions are never stopped just to release a hold.
func (c *Coordinator) ReconcilePendingHomes(ctx context.Context, hostID string, epoch agentws.HomeCommandEpoch) {
	if epoch == nil || !epoch.SupportsHomeCleanup() {
		return
	}
	ids, err := c.store.HeldTerminalSessionIDsOnHost(ctx, hostID)
	if err != nil {
		c.log.Warn("pending home cleanup scan failed", "host_id", hostID, "err", err)
		return
	}
	for _, id := range ids {
		cmd := agentws.SessionStopCmd{Type: "session_stop", ID: newCmdID(), SessionID: id, Reason: "error"}
		if _, err := epoch.Send(cmd); err != nil {
			c.log.Warn("pending home cleanup retry failed", "host_id", hostID, "err", err)
			return
		}
	}
}

// setHomeDispatchHold runs with the session and claim locked, before the
// dispatch transaction commits. The same-session target keeps its first token.
func setHomeDispatchHold(ctx context.Context, tx pgx.Tx, userID, appID, sessionID string, capable bool, priorToken *string) (*HomeHoldDecision, error) {
	if !capable {
		if priorToken != nil {
			return nil, ErrHomeConflict
		}
		_, err := tx.Exec(ctx, `UPDATE managed_home_claims
			SET legacy_unprotected_dispatch=true
			WHERE user_id=$1::uuid AND canonical_app_id=$2::uuid`, userID, appID)
		if err != nil {
			return nil, fmt.Errorf("record unsupported home dispatch: %w", err)
		}
		return nil, nil
	}
	if priorToken != nil {
		return &HomeHoldDecision{Token: *priorToken, UserID: userID, AppID: appID, SessionID: sessionID}, nil
	}
	var token string
	err := tx.QueryRow(ctx, `UPDATE managed_home_claims SET
		pending_home_session_id=$3::uuid,pending_home_token=gen_random_uuid(),
		pending_home_started_at=now()
		WHERE user_id=$1::uuid AND canonical_app_id=$2::uuid
		  AND pending_home_token IS NULL
		RETURNING pending_home_token::text`, userID, appID, sessionID).Scan(&token)
	if err != nil {
		return nil, fmt.Errorf("hold managed home dispatch: %w", err)
	}
	return &HomeHoldDecision{Token: token, Created: true, UserID: userID, AppID: appID, SessionID: sessionID}, nil
}

// ClearNewHomeHold is only for a newly created hold whose command is proved
// to have had no home side effect. The token CAS cannot clear an older hold
// reused by a later same-session swap. It clears every claim held under the
// token: a sharing session's shared claim carries its own home's (holdSharedHome).
func (s *Store) ClearNewHomeHold(ctx context.Context, hold *HomeHoldDecision) error {
	if hold == nil || !hold.Created {
		return nil
	}
	_, err := s.pool.Exec(ctx, `UPDATE managed_home_claims SET
		pending_home_session_id=NULL,pending_home_token=NULL,pending_home_started_at=NULL
		WHERE user_id=$1::uuid
		  AND pending_home_session_id=$2::uuid AND pending_home_token=$3::uuid`,
		hold.UserID, hold.SessionID, hold.Token)
	if err != nil {
		return fmt.Errorf("release unstarted home operation: %w", err)
	}
	return nil
}

// ClearNewSharedHomeHold releases a hold THIS dispatch newly took on a swap
// target's shared Steam claim, and nothing else. It is separate from
// ClearNewHomeHold on purpose: that one is gated on the OWN hold's Created flag,
// and a swap back into a sharing app the session already holds reuses the own
// hold (Created=false) while taking a NEW Steam hold — under the same token, so
// a release by token alone would also drop the reused own hold, which no proof
// covers. The CAS is (session, token) on that one claim, so a hold it did not
// take, or one another dispatch has since moved, is left alone.
func (s *Store) ClearNewSharedHomeHold(ctx context.Context, hold *HomeHoldDecision) error {
	if hold == nil || !hold.Created {
		return nil
	}
	_, err := s.pool.Exec(ctx, `UPDATE managed_home_claims SET
		pending_home_session_id=NULL,pending_home_token=NULL,pending_home_started_at=NULL
		WHERE user_id=$1::uuid AND canonical_app_id=$2::uuid
		  AND pending_home_session_id=$3::uuid AND pending_home_token=$4::uuid`,
		hold.UserID, hold.AppID, hold.SessionID, hold.Token)
	if err != nil {
		return fmt.Errorf("release unstarted shared home operation: %w", err)
	}
	return nil
}

// RefreshSwapHomeHold changes only an unstarted swap's capability decision
// after its command epoch vanished before queue handoff. The session and claim
// remain locked in global order; an older reused hold cannot be downgraded to
// an unsupported connection. shared is the target's shared Steam identity: its
// Created flag says whether this swap took that claim's hold, and AppID names
// the home the dispatch mounts. A sharing swap is refused on a downgrade and on
// an upgrade that would carry the Steam mount without its hold, so the retry
// re-enters the swap guard afresh.
func (s *Store) RefreshSwapHomeHold(ctx context.Context, sessionID, userID, appID, hostID string, prior *HomeHoldDecision, capable bool, shared *HomeHoldDecision) (*HomeHoldDecision, error) {
	tx, err := s.pool.Begin(ctx)
	if err != nil {
		return nil, fmt.Errorf("begin swap epoch refresh: %w", err)
	}
	defer tx.Rollback(ctx) //nolint:errcheck
	var owner, host, state string
	var detail *string
	err = tx.QueryRow(ctx, `SELECT user_id::text,host_id::text,state,state_detail
		FROM sessions WHERE id=$1::uuid FOR UPDATE`, sessionID).Scan(&owner, &host, &state, &detail)
	if err != nil {
		return nil, fmt.Errorf("lock pending swap session: %w", err)
	}
	if owner != userID || host != hostID || state != "running" || detail == nil || *detail != swapDetailInProgress {
		return nil, ErrSessionNotSwappable
	}
	var claimHost, pendingSession, pendingToken *string
	var claimState string
	err = tx.QueryRow(ctx, `SELECT host_id::text,state,pending_home_session_id::text,pending_home_token::text
		FROM managed_home_claims WHERE user_id=$1::uuid AND canonical_app_id=$2::uuid FOR UPDATE`,
		userID, appID).Scan(&claimHost, &claimState, &pendingSession, &pendingToken)
	if err != nil {
		return nil, fmt.Errorf("lock pending swap claim: %w", err)
	}
	if claimHost == nil || *claimHost != hostID || claimState == "conflict" ||
		(pendingSession != nil && *pendingSession != sessionID) {
		return nil, ErrHomeConflict
	}
	if prior != nil && pendingToken != nil && *pendingToken != prior.Token {
		return nil, ErrHomeConflict
	}
	// A sharing swap mounts the Steam home only under its hold, which an epoch
	// without cleanup cannot take (#1253): refused, the retry re-enters the guard,
	// which runs the swap without the library.
	if !capable && shared != nil {
		return nil, errSwapSharedHoldLost
	}
	if !capable && pendingToken != nil {
		if prior == nil || !prior.Created {
			return nil, ErrHomeConflict
		}
		_, err = tx.Exec(ctx, `UPDATE managed_home_claims SET pending_home_session_id=NULL,
			pending_home_token=NULL,pending_home_started_at=NULL
			WHERE user_id=$1::uuid AND canonical_app_id=$2::uuid AND pending_home_token=$3::uuid`,
			userID, appID, prior.Token)
		if err != nil {
			return nil, fmt.Errorf("release unstarted swap hold: %w", err)
		}
		pendingToken = nil
	}
	// A capable connection would now dispatch the Steam mount, so the claim must
	// still carry this session's hold; nothing here re-takes it (the own claim's
	// hold is the only one this refresh may create). Refusing sends the retry
	// through GuardHomeForSwapWithHold, which takes both holds together.
	if capable && shared != nil {
		var sharedHolder *string
		err := tx.QueryRow(ctx, `SELECT pending_home_session_id::text FROM managed_home_claims
			WHERE user_id=$1::uuid AND canonical_app_id=$2::uuid FOR UPDATE`,
			userID, shared.AppID).Scan(&sharedHolder)
		if errors.Is(err, pgx.ErrNoRows) || (err == nil && (sharedHolder == nil || *sharedHolder != sessionID)) {
			return nil, errSwapSharedHoldLost
		}
		if err != nil {
			return nil, fmt.Errorf("read shared swap hold: %w", err)
		}
	}
	decision, err := setHomeDispatchHold(ctx, tx, userID, appID, sessionID, capable, pendingToken)
	if err != nil {
		return nil, err
	}
	if decision != nil && prior != nil && prior.Created && decision.Token == prior.Token {
		decision.Created = true
	}
	if err := tx.Commit(ctx); err != nil {
		return nil, err
	}
	return decision, nil
}
