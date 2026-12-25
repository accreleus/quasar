package session

import (
	"context"
	"errors"
	"fmt"
	"log/slog"
	"time"

	"github.com/jackc/pgx/v5"
)

// homeClaimOwner is the read-only candidate hint under the per-user advisory
// lock. The actual row lock/insert comes after host, placement and image-fence
// locks. Any known null or divergent location is an operator conflict,
// including tombstoned rows whose backing data has not been proved absent.
// A pending-home hold by another session refuses as homeHoldRefusal decides.
func homeClaimOwner(ctx context.Context, tx pgx.Tx, p CreateParams, sameSession ...string) (string, error) {
	owner, holder, err := homeClaimLocation(ctx, tx, p)
	if err != nil || holder == "" || (len(sameSession) > 0 && holder == sameSession[0]) {
		return owner, err
	}
	return "", homeHoldRefusal(ctx, tx, holder, owner, p.homeAppID())
}

// homeClaimLocation is homeClaimOwner without the pending-home hold: the
// owner host plus the holding session ID, or "" for none. Only advisory
// pre-schedule reads use it directly; the reservation transaction always
// rechecks the hold.
func homeClaimLocation(ctx context.Context, tx pgx.Tx, p CreateParams) (owner, holder string, _ error) {
	if !p.ManagedHome {
		return "", "", nil
	}
	var hostCount int
	var unknown bool
	var tombstoned bool
	var soleHost *string
	err := tx.QueryRow(ctx, `
		SELECT COUNT(DISTINCT uh.host_id), COALESCE(BOOL_OR(uh.host_id IS NULL), false),
		       COALESCE(BOOL_OR(uh.gc_after IS NOT NULL), false), MIN(uh.host_id::text)
		FROM user_homes uh
		JOIN apps a ON a.id=uh.app_id
		WHERE uh.user_id=$1::uuid AND COALESCE(a.parent_app_id,a.id)=$2::uuid
	`, p.UserID, p.homeAppID()).Scan(&hostCount, &unknown, &tombstoned, &soleHost)
	if err != nil {
		return "", "", fmt.Errorf("read legacy home locations: %w", err)
	}
	if hostCount > 1 || unknown || tombstoned {
		return "", "", ErrHomeConflict
	}
	var hostID *string
	var state string
	var pendingSession *string
	err = tx.QueryRow(ctx, `
		SELECT host_id::text, state, pending_home_session_id::text FROM managed_home_claims
		WHERE user_id=$1::uuid AND canonical_app_id=$2::uuid
	`, p.UserID, p.homeAppID()).Scan(&hostID, &state, &pendingSession)
	if errors.Is(err, pgx.ErrNoRows) {
		if hostCount == 1 && soleHost != nil {
			return *soleHost, "", nil
		}
		return "", "", nil
	}
	if err != nil {
		return "", "", fmt.Errorf("read canonical home claim: %w", err)
	}
	if state == "conflict" || hostID == nil {
		return "", "", ErrHomeConflict
	}
	if hostCount == 1 && soleHost != nil && *soleHost != *hostID {
		return "", "", ErrHomeConflict
	}
	if pendingSession != nil {
		holder = *pendingSession
	}
	return *hostID, holder, nil
}

// The pending-home hold outlives its session row: only the agent's qualified
// terminal clears it (home_hold.go), and that proof can trail the session's
// own terminal state by a moment (#434). A relaunch in that gap is not a case
// for operator review, so a hold by another session is refused by what its
// holder is doing:
//
//   - holder still live (pending … stopping): the single-writer rule's
//     retryable home_in_use, naming the holder. It is the caller's own session
//     (claims are per user), the same answer gate 2b gives without a hold.
//   - holder terminal on the claim's host, that host connected, and ended
//     within homeHoldSettleWindow: the hold is settling. ScheduleAndCreate waits
//     up to homeHoldSettleWait for the proof, then falls back to home_conflict,
//     which the contract fixes for a hold (control-api.md, the 0090 hold).
//   - anything else — no holder row, holder on another host, host offline, or
//     proof overdue: the hold will not clear by itself, so home_conflict.
//
// None of these is persisted: persistHomeConflict records location evidence
// only, never a hold.
const homeHoldSettleWindow = 2 * time.Minute

// homeHoldSettleWait bounds one launch's wait for a settling hold. A variable
// so tests can shorten it.
var homeHoldSettleWait = 10 * time.Second

const homeHoldPollInterval = 200 * time.Millisecond

// homeHoldSettlingError is a home_conflict that waiting may resolve. It
// unwraps to ErrHomeConflict, so every caller that does not wait answers as
// before. teardown: the holder is a session its host has not finished ending
// (sessions.teardown_held); the refusal keeps this type so the handler can say so.
type homeHoldSettlingError struct {
	holder   string
	teardown bool
}

func (e *homeHoldSettlingError) Error() string { return ErrHomeConflict.Error() }
func (e *homeHoldSettlingError) Unwrap() error { return ErrHomeConflict }

func homeHoldRefusal(ctx context.Context, tx pgx.Tx, holder, claimHost, claimApp string) error {
	var state State
	var host *string
	var connected, recent bool
	var kind string
	var released, shares, held bool
	// A hold on a runtime that a row adopts answers as that row while it lives.
	// Once it ended unadopted the runtime is being released, timed from its end, as is
	// a failed adopter holding it with its stop in flight (one that never ran: a
	// successful adopter keeps adopt_session_id and settles like any ended holder).
	err := tx.QueryRow(ctx, `SELECT s.id::text, s.state, s.host_id::text,
		COALESCE(h.status IN ('online','draining'), false),
		COALESCE(a.ended_at, k.ended_at, k.updated_at) > now() - ($2::int * interval '1 second'), s.kind,
		COALESCE(k.stop_reason = $3, false) OR a.id IS NOT NULL
		  OR (k.state IN ('stopped','failed') AND k.adopt_session_id IS NOT NULL AND k.started_at IS NULL),
		COALESCE(s.shared_home_app_id = $4::uuid, false), s.teardown_held OR COALESCE(a.teardown_held, false)
		FROM sessions k
		LEFT JOIN sessions a ON a.adopt_session_id = k.id
		JOIN sessions s ON s.id = CASE WHEN a.state NOT IN ('stopped','failed') THEN a.id ELSE k.id END
		LEFT JOIN hosts h ON h.id=s.host_id
		WHERE k.id=$1::uuid`, holder, int(homeHoldSettleWindow/time.Second), stopReasonRuntimeReleased, claimApp).
		Scan(&holder, &state, &host, &connected, &recent, &kind, &released, &shares, &held)
	if errors.Is(err, pgx.ErrNoRows) {
		return ErrHomeConflict
	}
	if err != nil {
		return fmt.Errorf("read home hold session: %w", err)
	}
	switch {
	case !state.IsTerminal():
		if kind == KindParked { // never named (control-api.md §Warm Steam)
			return &HomeInUseError{Stopping: state == StateStopping, parkedID: holder}
		}
		return &HomeInUseError{SessionID: holder, Stopping: state == StateStopping, holderShares: shares}
	case host != nil && *host == claimHost && connected && held:
		// Not bounded by the settle window: the host still lists the session.
		return &homeHoldSettlingError{holder: holder, teardown: true}
	case host != nil && *host == claimHost && connected && recent && released:
		// A released held runtime: Steam is shutting down (control-api.md §Warm
		// Steam, "Park on exit"), so the launch path answers 503, never a conflict.
		return &HomeInUseError{Stopping: true, releasedID: holder}
	case host != nil && *host == claimHost && connected && recent:
		return &homeHoldSettlingError{holder: holder}
	default:
		return ErrHomeConflict
	}
}

// awaitHomeHoldRelease polls, outside any transaction, until holder no longer
// holds any of the user's claims nor a teardown hold (true) or until passes (false). A sharing
// session holds two, and one qualified terminal clears both together.
func (s *Store) awaitHomeHoldRelease(ctx context.Context, p CreateParams, holder string, until time.Time) bool {
	for {
		var held bool
		err := s.pool.QueryRow(ctx, `SELECT EXISTS (SELECT 1 FROM managed_home_claims
			WHERE user_id=$1::uuid AND pending_home_session_id=$2::uuid)
			OR EXISTS (SELECT 1 FROM sessions WHERE id=$2::uuid AND teardown_held)`,
			p.UserID, holder).Scan(&held)
		if err != nil {
			return false
		}
		if !held {
			return true
		}
		wait := time.Until(until)
		if wait <= 0 {
			return false
		}
		if wait > homeHoldPollInterval {
			wait = homeHoldPollInterval
		}
		select {
		case <-ctx.Done():
			return false
		case <-time.After(wait):
		}
	}
}

// claimSelectedHome runs after the GPU and host have been rechecked and before
// the session row is inserted, in the same transaction. Rollback discards a
// first reservation. After commit, even a failed dispatch leaves the claim.
func claimSelectedHome(ctx context.Context, tx pgx.Tx, p CreateParams, hostID string, sameSession ...string) error {
	if !p.ManagedHome {
		return nil
	}
	// Claim ownership precedes every user_homes row lock. A running callback
	// takes session → claim → home; reversing the latter two here deadlocks a
	// concurrent materialization. A later legacy-row conflict rolls this first
	// reservation back with the surrounding session transaction.
	_, err := tx.Exec(ctx, `
		INSERT INTO managed_home_claims
		    (user_id, canonical_app_id, host_id, state)
		VALUES ($1::uuid, $2::uuid, $3::uuid, 'reserved')
		ON CONFLICT (user_id, canonical_app_id) DO NOTHING
	`, p.UserID, p.homeAppID(), hostID)
	if err != nil {
		return fmt.Errorf("reserve canonical home: %w", err)
	}
	var owner *string
	var state string
	var pendingSession *string
	err = tx.QueryRow(ctx, `
		SELECT host_id::text, state, pending_home_session_id::text FROM managed_home_claims
		WHERE user_id=$1::uuid AND canonical_app_id=$2::uuid
		FOR UPDATE
	`, p.UserID, p.homeAppID()).Scan(&owner, &state, &pendingSession)
	if err != nil {
		return fmt.Errorf("verify canonical home claim: %w", err)
	}
	if state == "conflict" || owner == nil || *owner != hostID {
		return ErrHomeConflict
	}
	if pendingSession != nil && (len(sameSession) == 0 || *pendingSession != sameSession[0]) {
		return homeHoldRefusal(ctx, tx, *pendingSession, hostID, p.homeAppID())
	}
	// Lock every recorded location after the candidate was selected. Tombstone
	// and GC writers then serialize with this decision; a stale unlocked hint
	// cannot authorize a second host while a legacy row changes underneath it.
	rows, err := tx.Query(ctx, `
		SELECT uh.host_id::text,uh.gc_after IS NOT NULL
		FROM user_homes uh JOIN apps a ON a.id=uh.app_id
		WHERE uh.user_id=$1::uuid AND COALESCE(a.parent_app_id,a.id)=$2::uuid
		ORDER BY uh.id FOR UPDATE OF uh
	`, p.UserID, p.homeAppID())
	if err != nil {
		return fmt.Errorf("lock legacy home locations: %w", err)
	}
	defer rows.Close()
	legacyHosts := make(map[string]struct{})
	var unknown bool
	var tombstoned bool
	for rows.Next() {
		var legacyHost *string
		var rowTombstoned bool
		if err := rows.Scan(&legacyHost, &rowTombstoned); err != nil {
			return fmt.Errorf("scan legacy home location: %w", err)
		}
		if legacyHost == nil {
			unknown = true
		} else {
			legacyHosts[*legacyHost] = struct{}{}
		}
		tombstoned = tombstoned || rowTombstoned
	}
	if err := rows.Err(); err != nil {
		return fmt.Errorf("read legacy home locations: %w", err)
	}
	if len(legacyHosts) > 1 || unknown || tombstoned || (len(legacyHosts) == 1 && !hasHomeHost(legacyHosts, hostID)) {
		return ErrHomeConflict
	}
	return nil
}

// Notices for a sharing launch that runs without its shared home
// (control-api.md §Storage, steam_library_not_shared).
const (
	noticeSharedOtherHost   = "Your Steam library is on another host"
	noticeSharedUnavailable = "Your Steam library could not be shared with this desktop"
)

// resolveSharedHome runs under the user lock, after the launch's own home has
// set any pin. The shared home must be on the launch's host: a launch with no
// host yet is pinned to it, and one that cannot get there drops the shared
// home and returns the notice. A shared home with no location yet is claimed
// on the placed host by claimSharedHome.
func resolveSharedHome(ctx context.Context, tx pgx.Tx, p *CreateParams) (string, error) {
	owner, _, err := homeClaimLocation(ctx, tx, p.sharedParams())
	if errors.Is(err, ErrHomeConflict) {
		slog.InfoContext(ctx, "Steam library not shared", "reason", "steam_home_location_conflict",
			"app_id", p.AppID, "user_id", p.UserID, "shared_home_app_id", p.SharedHomeAppID)
		p.SharedHomeAppID = ""
		return noticeSharedUnavailable, nil
	}
	if err != nil || owner == "" || p.PinHostID == owner {
		return "", err
	}
	if p.PinHostID == "" {
		selected, err := placementIncludes(ctx, tx, p.homeAppID(), owner)
		if err != nil {
			return "", err
		}
		if selected {
			p.PinHostID, p.homePinned = owner, true
			return "", nil
		}
	}
	slog.InfoContext(ctx, "Steam library not shared", "reason", "steam_home_other_host",
		"app_id", p.AppID, "user_id", p.UserID, "shared_home_app_id", p.SharedHomeAppID, "steam_home_host_id", owner)
	p.SharedHomeAppID = ""
	return noticeSharedOtherHost, nil
}

// claimSharedHome claims the shared home on hostID after the launch's own
// claim, in the same transaction and lock order (own claim, own homes, shared
// claim, shared homes; schema.md 0090, amendment 53). A hold still in use or settling refuses the launch as
// it would a launch of that home; a home needing operator review is dropped,
// with the notice, inside a savepoint so nothing it wrote survives.
//
// sameSession is the swapping session on the swap path: it already holds this
// claim when it was a Steam session, and its own hold is not a conflict with
// itself. A launch passes none.
func claimSharedHome(ctx context.Context, tx pgx.Tx, p *CreateParams, hostID string, sameSession ...string) (string, error) {
	var sessionID string
	if len(sameSession) > 0 {
		sessionID = sameSession[0]
	}
	sp, err := tx.Begin(ctx)
	if err != nil {
		return "", fmt.Errorf("begin shared home claim: %w", err)
	}
	defer sp.Rollback(ctx) //nolint:errcheck
	// A first Steam claim goes only where Steam itself may run, or the next
	// Steam launch meets a home its placement excludes: home_conflict.
	owner, holder, err := homeClaimLocation(ctx, sp, p.sharedParams())
	if err == nil && owner == "" {
		selected, err := placementSelectedForHost(ctx, sp, p.SharedHomeAppID, hostID)
		if err != nil && !errors.Is(err, pgx.ErrNoRows) {
			return "", fmt.Errorf("check shared home placement: %w", err)
		}
		if !selected {
			slog.InfoContext(ctx, "Steam library not shared", "reason", "steam_placement_excludes_host",
				"app_id", p.AppID, "user_id", p.UserID, "session_id", sessionID, "shared_home_app_id", p.SharedHomeAppID, "host_id", hostID)
			p.SharedHomeAppID = ""
			return noticeSharedUnavailable, nil
		}
	}
	err = claimSelectedHome(ctx, sp, p.sharedParams(), hostID, sameSession...)
	var settling *homeHoldSettlingError
	var inUse *HomeInUseError
	switch {
	case errors.As(err, &settling):
		return "", err
	case errors.As(err, &inUse):
		inUse.forShared = true
		return "", inUse
	case errors.Is(err, ErrHomeConflict):
		if err := sp.Rollback(ctx); err != nil {
			return "", fmt.Errorf("roll back shared home claim: %w", err)
		}
		slog.InfoContext(ctx, "Steam library not shared", "reason", "steam_home_claim_conflict",
			"app_id", p.AppID, "user_id", p.UserID, "session_id", sessionID, "shared_home_app_id", p.SharedHomeAppID,
			"host_id", hostID, "pending_home_session_id", holder)
		p.SharedHomeAppID = ""
		return noticeSharedUnavailable, nil
	case err != nil:
		return "", err
	}
	if err := sp.Commit(ctx); err != nil {
		return "", fmt.Errorf("release shared home claim savepoint: %w", err)
	}
	return "", nil
}

// releaseUnusedSharedClaim deletes the shared-home claim of a session that
// failed before the agent when nothing stands behind it: no home row in the
// family, no hold and no live session using it. Kept, such a claim would pin
// the user's Steam to this host with no data there. Under the user lock, as
// placement takes claims.
func (s *Store) releaseUnusedSharedClaim(ctx context.Context, sessionID string) error {
	if !isValidUUID(sessionID) {
		return nil
	}
	var userID string
	var shared *string
	err := s.pool.QueryRow(ctx, `SELECT user_id::text, shared_home_app_id::text FROM sessions
		WHERE id=$1::uuid AND state IN ('stopped','failed')`, sessionID).Scan(&userID, &shared)
	if errors.Is(err, pgx.ErrNoRows) || (err == nil && shared == nil) {
		return nil
	}
	if err != nil {
		return fmt.Errorf("read failed session: %w", err)
	}
	return s.deleteUnusedSharedClaim(ctx, userID, *shared, sessionID)
}

// releaseUnusedSwapSharedClaim is releaseUnusedSharedClaim for a swap whose
// target never reached the agent. The session is still running the old app, so
// its row still carries the OLD app's shared_home_app_id: the Steam home comes
// from the swap's own guard instead. The safety predicates are the same — a
// claim that now has a home row, a hold, or a live session using it stays.
func (s *Store) releaseUnusedSwapSharedClaim(ctx context.Context, sessionID, sharedApp string) error {
	if sharedApp == "" || !isValidUUID(sessionID) {
		return nil
	}
	var userID string
	err := s.pool.QueryRow(ctx, `SELECT user_id::text FROM sessions WHERE id=$1::uuid`, sessionID).Scan(&userID)
	if errors.Is(err, pgx.ErrNoRows) {
		return nil
	}
	if err != nil {
		return fmt.Errorf("read swap session: %w", err)
	}
	return s.deleteUnusedSharedClaim(ctx, userID, sharedApp, sessionID)
}

// deleteUnusedSharedClaim deletes userID's claim on sharedApp if, and only if,
// it is reserved with no hold, the family has no home row, and no live session
// uses it. Under the user lock, as placement takes claims.
//
// sessionID is the caller's session, and it is the one session excluded from
// the last check: another session of the user in the durable `swapping` state
// may have this home as the target of a swap whose dispatch is still in memory
// (on a connection that takes no holds), so the claim is not provably unused
// while that swap is unresolved.
func (s *Store) deleteUnusedSharedClaim(ctx context.Context, userID, sharedApp, sessionID string) error {
	tx, err := s.pool.Begin(ctx)
	if err != nil {
		return fmt.Errorf("begin shared claim release: %w", err)
	}
	defer tx.Rollback(ctx) //nolint:errcheck
	if _, err := tx.Exec(ctx, `SELECT pg_advisory_xact_lock($1, hashtext($2::text))`, lockNamespaceUser, userID); err != nil {
		return fmt.Errorf("lock shared claim user: %w", err)
	}
	if _, err := tx.Exec(ctx, `DELETE FROM managed_home_claims c
		WHERE c.user_id=$1::uuid AND c.canonical_app_id=$2::uuid
		  AND c.state='reserved' AND c.pending_home_token IS NULL
		  AND NOT EXISTS (SELECT 1 FROM user_homes uh JOIN apps a ON a.id=uh.app_id
		        WHERE uh.user_id=c.user_id AND COALESCE(a.parent_app_id,a.id)=c.canonical_app_id)
		  AND NOT EXISTS (SELECT 1 FROM sessions s JOIN apps a ON a.id=s.app_id
		        WHERE s.user_id=c.user_id AND s.state NOT IN ('stopped','failed')
		          AND (COALESCE(a.parent_app_id,a.id)=c.canonical_app_id OR s.shared_home_app_id=c.canonical_app_id))
		  AND NOT EXISTS (SELECT 1 FROM sessions w
		        WHERE w.user_id=c.user_id AND w.id <> $3::uuid
		          AND w.state = 'running' AND w.state_detail = $4)`,
		userID, sharedApp, sessionID, swapDetailInProgress); err != nil {
		return fmt.Errorf("release unused shared claim: %w", err)
	}
	return tx.Commit(ctx)
}

// placementIncludes is the unlocked placement read: whether appID's placement
// selects hostID. The reservation's placementSelectedForHost decides the race.
func placementIncludes(ctx context.Context, tx pgx.Tx, appID, hostID string) (bool, error) {
	var selected bool
	if err := tx.QueryRow(ctx, `SELECT mode='all_eligible' OR EXISTS (
		SELECT 1 FROM app_placement_hosts
		WHERE app_id=ap.app_id AND host_id=$2::uuid)
		FROM app_placement ap WHERE app_id=$1::uuid`, appID, hostID).Scan(&selected); err != nil {
		return false, fmt.Errorf("check home owner placement: %w", err)
	}
	return selected, nil
}

func hasHomeHost(hosts map[string]struct{}, id string) bool {
	_, found := hosts[id]
	return found
}

// persistHomeConflict runs after a refused reservation's transaction has
// rolled back. A conflict discovered inside that transaction cannot be stored
// there: rolling the refused reservation back would erase the diagnosis too.
// The read of legacy locations takes no row locks; the claim is the only row
// locked or written, preserving claim → home for concurrent callbacks/GC.
func (s *Store) persistHomeConflict(ctx context.Context, p CreateParams) error {
	if !p.ManagedHome {
		return nil
	}
	tx, err := s.pool.Begin(ctx)
	if err != nil {
		return fmt.Errorf("begin home conflict diagnosis: %w", err)
	}
	defer tx.Rollback(ctx) //nolint:errcheck
	if _, err := tx.Exec(ctx, `SELECT pg_advisory_xact_lock($1,hashtext($2::text))`, lockNamespaceUser, p.UserID); err != nil {
		return fmt.Errorf("lock home conflict user: %w", err)
	}
	var owner *string
	var previous *string
	err = tx.QueryRow(ctx, `SELECT host_id::text,conflict_reason FROM managed_home_claims
		WHERE user_id=$1::uuid AND canonical_app_id=$2::uuid FOR UPDATE`, p.UserID, p.homeAppID()).
		Scan(&owner, &previous)
	if err != nil && !errors.Is(err, pgx.ErrNoRows) {
		return fmt.Errorf("lock home conflict claim: %w", err)
	}
	claimExists := err == nil
	var hostCount int
	var unknown, tombstoned bool
	var soleHost *string
	err = tx.QueryRow(ctx, `SELECT COUNT(DISTINCT uh.host_id),
		COALESCE(BOOL_OR(uh.host_id IS NULL),false),
		COALESCE(BOOL_OR(uh.gc_after IS NOT NULL),false),MIN(uh.host_id::text)
		FROM user_homes uh JOIN apps a ON a.id=uh.app_id
		WHERE uh.user_id=$1::uuid AND COALESCE(a.parent_app_id,a.id)=$2::uuid`,
		p.UserID, p.homeAppID()).Scan(&hostCount, &unknown, &tombstoned, &soleHost)
	if err != nil {
		return fmt.Errorf("read known home conflict locations: %w", err)
	}
	reason := ""
	switch {
	case unknown:
		reason = "legacy_location_uncertain"
	case hostCount > 1:
		reason = "location_mismatch"
	case hostCount == 1 && claimExists && owner != nil && soleHost != nil && *owner != *soleHost:
		reason = "location_mismatch"
	case claimExists && owner == nil:
		reason = "claim_owner_missing"
	case tombstoned:
		reason = "gc_pending"
	}
	if reason == "" {
		return nil
	}
	// Earlier divergent/unknown evidence outranks a later missing owner or GC
	// mark. Never erase historical materialized_at when changing the state.
	if previous != nil {
		switch *previous {
		case "legacy_location_uncertain", "location_mismatch":
			reason = *previous
		case "claim_owner_missing":
			if reason == "gc_pending" {
				reason = *previous
			}
		}
	}
	if claimExists {
		_, err = tx.Exec(ctx, `UPDATE managed_home_claims SET state='conflict',conflict_reason=$3
			WHERE user_id=$1::uuid AND canonical_app_id=$2::uuid`, p.UserID, p.homeAppID(), reason)
	} else {
		var claimHost *string
		if hostCount == 1 && !unknown {
			claimHost = soleHost
		}
		_, err = tx.Exec(ctx, `INSERT INTO managed_home_claims
			(user_id,canonical_app_id,host_id,state,conflict_reason)
			VALUES ($1::uuid,$2::uuid,$3::uuid,'conflict',$4)
			ON CONFLICT (user_id,canonical_app_id) DO NOTHING`, p.UserID, p.homeAppID(), claimHost, reason)
	}
	if err != nil {
		return fmt.Errorf("persist home conflict diagnosis: %w", err)
	}
	return tx.Commit(ctx)
}

// GuardHomeForSwap applies the same canonical host constraint to an existing
// session whose executable app changes without a new GPU reservation. It does
// not move a home. A first claim committed here remains protective if a later
// mount or agent operation fails, because that failure is not proof of absence.
func (s *Store) GuardHomeForSwap(ctx context.Context, sessionID, userID string, app LaunchApp, hostID string) error {
	_, err := s.GuardHomeForSwapWithHold(ctx, sessionID, userID, app, hostID, false, "")
	return err
}

// swapHomeGuard is what GuardHomeForSwapWithHold took for a swap target: the
// target's own hold, the Steam home the target also mounts (sharedID, "" when it
// shares nothing), the hold this guard newly took on that Steam claim
// (sharedHold, nil when it took none — a claim the session already held keeps
// its own), and why a requested shared home was not taken (notice, for the log —
// a swap response carries no notice).
type swapHomeGuard struct {
	hold       *HomeHoldDecision
	sharedID   string
	sharedHold *HomeHoldDecision
	notice     string
}

// GuardHomeForSwapWithHold creates a cleanup-capable target hold in the same
// transaction as the durable swap guard. A prior same-session hold is reused.
//
// sharedApp is the Steam parent the target's own shared_home_app_id should make
// it mount (0 or 1). It is claimed, checked and held here, in the same
// transaction and the same lock order a launch takes (own claim, own homes,
// shared claim, shared homes; schema.md 0090): "this target shares, and the
// Steam home is free for it" is therefore one decision — a concurrent launch
// cannot slip between a separate check, claim and the swap, and a share that
// this host cannot take is dropped before anything is stopped or refused for it.
// The session is excluded from the shared claim's hold refusal: a Steam-family
// session swapping into a sharing desktop already holds that claim itself, and
// the shared home it mounts is the same library.
func (s *Store) GuardHomeForSwapWithHold(ctx context.Context, sessionID, userID string, app LaunchApp, hostID string, capable bool, sharedApp string) (swapHomeGuard, error) {
	if !app.ManagedHome {
		return swapHomeGuard{}, nil
	}
	p := CreateParams{UserID: userID, AppID: app.ID, HomeAppID: homeAppID(app), ManagedHome: true,
		SharedHomeAppID: sharedApp}
	tx, err := s.pool.Begin(ctx)
	if err != nil {
		return swapHomeGuard{}, fmt.Errorf("begin swap home claim: %w", err)
	}
	defer tx.Rollback(ctx) //nolint:errcheck
	// User lock, app locks, then host row, then session row: scheduleAttempt's and endHeldPlay's order.
	// The host row precedes the session row (lock order: crud deleteHost); a first home
	// claim's FK takes it anyway.
	if _, err := tx.Exec(ctx, `SELECT pg_advisory_xact_lock($1, hashtext($2::text))`, lockNamespaceUser, userID); err != nil {
		return swapHomeGuard{}, fmt.Errorf("lock swap user: %w", err)
	}
	if err := lockAppsShared(ctx, tx, p.homeAppID(), p.AppID, p.SharedHomeAppID); err != nil {
		return swapHomeGuard{}, err
	}
	if _, err := tx.Exec(ctx, `SELECT 1 FROM hosts WHERE id::text = $1 FOR KEY SHARE`, hostID); err != nil {
		return swapHomeGuard{}, fmt.Errorf("lock swap host: %w", err)
	}
	// Existing-session operations lock session before claim before home. This
	// row is also the durable swap guard's owner; the in-memory target map may
	// disappear on restart, so it cannot be the sole GC protection.
	var lockedUser, lockedHost, lockedState string
	var lockedDetail *string
	if err := tx.QueryRow(ctx, `SELECT user_id::text,host_id::text,state,state_detail
		FROM sessions WHERE id=$1::uuid FOR UPDATE`, sessionID).
		Scan(&lockedUser, &lockedHost, &lockedState, &lockedDetail); err != nil {
		return swapHomeGuard{}, fmt.Errorf("lock swap session: %w", err)
	}
	if lockedUser != userID || lockedHost != hostID || lockedState != "running" ||
		(lockedDetail != nil && *lockedDetail == swapDetailInProgress) {
		return swapHomeGuard{}, ErrSessionNotSwappable
	}
	appIDs := []string{p.homeAppID()}
	if p.AppID != p.homeAppID() {
		appIDs = append(appIDs, p.AppID)
	}
	for _, appID := range appIDs {
		var lockedID string
		if err := tx.QueryRow(ctx, `SELECT id::text FROM apps WHERE id=$1::uuid FOR KEY SHARE`, appID).Scan(&lockedID); err != nil {
			return swapHomeGuard{}, fmt.Errorf("lock swap app: %w", err)
		}
	}
	selected, err := placementSelectedForHost(ctx, tx, p.homeAppID(), hostID)
	if err != nil {
		return swapHomeGuard{}, fmt.Errorf("check swap placement: %w", err)
	}
	if !selected {
		return swapHomeGuard{}, ErrHomeConflict
	}
	// The swapper's HasLiveUserAppSession ran in its own transaction; repeated
	// here under the user lock, a launch admitted since cannot slip past it.
	if conflict, err := homeInUse(ctx, tx, userID, p.homeAppID(), sessionID); err != nil || conflict != nil {
		if err != nil {
			return swapHomeGuard{}, fmt.Errorf("count own home sessions: %w", err)
		}
		return swapHomeGuard{}, conflict
	}
	owner, err := homeClaimOwner(ctx, tx, p, sessionID)
	if err != nil {
		return swapHomeGuard{}, s.finishRefusedSwapHome(ctx, tx, p, err)
	}
	if owner == "" && app.IsDerived() {
		return swapHomeGuard{}, ErrHomeNotProvisioned
	}
	if owner != "" && owner != hostID {
		return swapHomeGuard{}, ErrHomeNotProvisioned
	}
	if err := compatToolNotMounted(ctx, tx, sessionID, app); err != nil {
		return swapHomeGuard{}, err
	}
	if err := claimSelectedHome(ctx, tx, p, hostID, sessionID); err != nil {
		return swapHomeGuard{}, s.finishRefusedSwapHome(ctx, tx, p, err)
	}
	// The target's shared home, beside its own. claimSharedHome drops the share
	// (leaving p.SharedHomeAppID "") with the notice for a Steam home this host
	// cannot mount — another host, operator review, or a hold that will not clear
	// by itself — so nothing below refuses or supersedes anything for a library
	// this swap is not going to mount. A live holder is a refusal, naming it.
	notice := ""
	if !capable && p.SharedHomeAppID != "" {
		// No hold is possible and the row records the share only at commit, so
		// nothing would own the Steam claim until then (#1253): run without it.
		slog.InfoContext(ctx, "Steam library not shared", "reason", "agent_cannot_hold",
			"app_id", app.ID, "user_id", userID, "session_id", sessionID, "shared_home_app_id", p.SharedHomeAppID, "host_id", hostID)
		p.SharedHomeAppID, notice = "", noticeSharedUnavailable
	}
	if p.SharedHomeAppID != "" {
		if notice, err = claimSharedHome(ctx, tx, &p, hostID, sessionID); err != nil {
			var settling *homeHoldSettlingError
			if errors.As(err, &settling) {
				// A swap never waits for a settling Steam hold (amendment 60):
				// it answers 409 home_conflict at once.
				return swapHomeGuard{}, ErrHomeConflict
			}
			return swapHomeGuard{}, err
		}
	}
	// One Steam at a time, as a launch guards it in its placement transaction:
	// only for a share that applies here, and only after claimSharedHome decided
	// it does. The swapping session never counts against itself.
	if p.SharedHomeAppID != "" {
		conflict, err := homeInUse(ctx, tx, userID, p.SharedHomeAppID, sessionID)
		if err != nil {
			return swapHomeGuard{}, fmt.Errorf("count shared home sessions: %w", err)
		}
		if conflict != nil {
			conflict.forShared = true
			return swapHomeGuard{}, conflict
		}
	}
	sources, err := swapDrives(ctx, tx, sessionID, hostID, app, p.SharedHomeAppID)
	if err != nil {
		return swapHomeGuard{}, err
	}
	var priorToken *string
	if err := tx.QueryRow(ctx, `SELECT pending_home_token::text FROM managed_home_claims
		WHERE user_id=$1::uuid AND canonical_app_id=$2::uuid`, userID, p.homeAppID()).Scan(&priorToken); err != nil {
		return swapHomeGuard{}, fmt.Errorf("read swap home hold: %w", err)
	}
	decision, err := setHomeDispatchHold(ctx, tx, userID, p.homeAppID(), sessionID, capable, priorToken)
	if err != nil {
		return swapHomeGuard{}, err
	}
	var sharedHold *HomeHoldDecision
	if p.SharedHomeAppID != "" {
		// Under the target's own token, as the dispatch binding holds it: one
		// qualified terminal or one ClearNewHomeHold then releases both.
		var pending *string
		if err := tx.QueryRow(ctx, `SELECT pending_home_session_id::text FROM managed_home_claims
			WHERE user_id=$1::uuid AND canonical_app_id=$2::uuid FOR UPDATE`,
			userID, p.SharedHomeAppID).Scan(&pending); err != nil {
			return swapHomeGuard{}, fmt.Errorf("read shared swap home hold: %w", err)
		}
		created, err := holdSharedHome(ctx, tx, userID, p.SharedHomeAppID, sessionID, decision, pending)
		if err != nil {
			return swapHomeGuard{}, err
		}
		// Recorded whenever the target shares, held by this guard or not: Created
		// says whether THIS guard took the hold (only that may be released on a
		// proven pre-handoff failure, and only that gives the epoch refresh a
		// token), while the record itself is the swap's Steam identity, which an
		// unsupported connection still needs.
		token := ""
		if decision != nil {
			token = decision.Token
		}
		sharedHold = &HomeHoldDecision{Token: token, Created: created,
			UserID: userID, AppID: p.SharedHomeAppID, SessionID: sessionID}
	}
	tag, err := tx.Exec(ctx, `UPDATE sessions SET state_detail=$2, launch_progress=NULL, `+beginSwapSQL+`,
		mount_sources = `+mountSourcesPlus("mount_sources", "$4::text[]")+`
		WHERE id=$1::uuid AND `+swapAdmitSQL, sessionID, swapDetailInProgress, app.ID, sources)
	if err != nil {
		return swapHomeGuard{}, fmt.Errorf("persist pending swap guard: %w", err)
	}
	if tag.RowsAffected() == 0 {
		return swapHomeGuard{}, ErrSessionNotSwappable
	}
	if err := tx.Commit(ctx); err != nil {
		return swapHomeGuard{}, err
	}
	return swapHomeGuard{hold: decision, sharedID: p.SharedHomeAppID, sharedHold: sharedHold, notice: notice}, nil
}

func (s *Store) finishRefusedSwapHome(ctx context.Context, tx pgx.Tx, p CreateParams, guardErr error) error {
	if !errors.Is(guardErr, ErrHomeConflict) {
		return guardErr
	}
	if err := tx.Rollback(ctx); err != nil {
		return fmt.Errorf("rollback refused swap claim: %w", err)
	}
	if err := s.persistHomeConflict(ctx, p); err != nil {
		return err
	}
	return guardErr
}
