package session

import (
	"context"
	"errors"
	"fmt"
	"log/slog"
	"slices"
	"time"

	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/pgconn"
)

// CreateParams are the resolved inputs to a launch: the owner, the app, the
// (already defaulted) stream parameters, the resources to reserve, and the
// minted signaling-token hash.
type CreateParams struct {
	UserID      string
	AppID       string
	Width       int32
	Height      int32
	FPS         int32
	BitrateKbps int32
	H264Profile string
	// Wire vocabulary; empty is the h264 floor (the INSERT coalesces). The launch
	// path inserts the floor and lifts sessions.codec after placement, since the
	// host-codec clamp needs the placed host.
	Codec string
	// The GRANTED mic state, resolved by the caller before it reaches here.
	// Console/local_only launches never set it: no WebRTC pipeline.
	Mic bool
	// DeviceID is the user_devices id the caller's token is bound to, "" for an
	// unbound token or a clientless launch (console, cert bench). Persisted as
	// NULL when empty; read back as Session.DeviceID.
	DeviceID string
	// The selected launch-profile id, "" for a legacy/tier/override launch.
	// Persisted as NULL when empty.
	ProfileID  string
	Playout0Ms int32
	// The only per-GPU resource a launch reserves (#383): declared per-app VRAM
	// was never a cap and under-declaring silently oversubscribed. Live free VRAM
	// is an independent advisory veto on top — see vramVetoSQL.
	NeedEncodeSlots int32
	// SkipVramVeto omits the veto (#383 §4.4). Console auto-start only: a launch
	// failure feeds consoleBackoff, so after consoleBackoffMaxRetries a transient
	// veto would permanently kill the local console with only an error log. The
	// cert bench must NOT set it — a VRAM-pressured host is a real finding.
	SkipVramVeto bool
	// NoHomeSettleWait refuses a settling home hold at once (#477). Console
	// auto-start only: it runs on the agent's read loop, the path the clearing
	// proof arrives on, so the wait cannot succeed. The proof re-runs auto-start.
	NoHomeSettleWait bool
	TokenHash        string
	TokenExpires     time.Time
	// PyroWaveCandidate: the launch may want PyroWave, so the INSERT takes one of the GPU's
	// PyroWave slots when one is free (control-api.md §The PyroWave ceiling).
	PyroWaveCandidate bool
	// The EFFECTIVE runtime app's opt-in to persistent home storage (P5-02); true
	// makes scheduleAttempt enforce the P5-04 single-writer guard. Must come from
	// LaunchApp.ManagedHome, never apps.managed_home: a tile's own column is false
	// by apps_derived_shape_ck, so copying it switches the guard off for exactly
	// the apps it protects.
	ManagedHome bool
	// The identity a launch's home is provisioned, locked and placed under: the
	// PARENT for a tile, the app itself otherwise; empty falls back to AppID. Kept
	// separate because AppID is what the session row records and what entitlement
	// authorizes, and collapsing them breaks either per-tile entitlement or the
	// single-writer guard.
	HomeAppID string
	// SharedHomeAppID is the Steam parent whose home this launch also mounts
	// (a sharing desktop, #1001), "" for none. scheduleAttempt holds that home's
	// single-writer lock and claim as well as the launch's own, and clears it
	// when the two homes cannot be on one host (resolveSharedHome).
	SharedHomeAppID string
	// The effective runtime app's image ref, for the image placement filter.
	// Empty, or any image that is not an installed catalog entry, disables it.
	AppImage string
	// PinHostID restricts the scheduler to one host's GPUs. Placement policy and
	// capacity within it are unchanged.
	PinHostID string
	// homePinned: PinHostID is the host that already holds this user's managed
	// home (scheduleAttempt), not a caller's pin. Set by the scheduler only.
	homePinned bool
	// PinGPUIndex narrows PinHostID to one GPU (the cert bench); ignored without
	// a host pin, since an index is per host.
	PinGPUIndex *int32
	// RequireCodec is the codec constraint (#304; control-api.md "Admission
	// control" gate (c)), wire vocabulary, "" for none. Not what the row is
	// inserted with; that is Codec.
	RequireCodec string
	// CodecPreference is an Auto launch's codec preference (#305;
	// codecPreference in rung.go), wire vocabulary, best first. An ORDER BY key
	// in the candidate query only: never a filter, never in the re-check, the
	// totals probe or a diagnostic. Empty renders nothing.
	CodecPreference []string
	// CompatGameID is the Steam appid of the game this launch names ("" for none). A per-game GE
	// compat-tool mapping on it restricts placement to hosts where the tool is usable.
	CompatGameID string
	// Kind is KindParked for a warm Steam (amendment 39); "" is a play.
	Kind string
	// AppMounts are the mounts of the runtime spec this launch will dispatch, read before
	// the scheduling transaction; their sources are recorded on sessions.mount_sources.
	AppMounts []string
	// driveBlocked are the hosts placement skips: a reserved library-drive root and a
	// connection that does not support drives. Set by scheduleAttempt only.
	driveBlocked []string
	// IdempotencyKey and IdempotencyHash are the launch request's key and body
	// digest (control-api.md §Launch idempotency key); "" for none.
	IdempotencyKey  string
	IdempotencyHash []byte
	// claim adopts the caller's parked session (control-api.md §Warm Steam,
	// "Claim"). The stream fields above are then what the launch resolved on the
	// parked session's GPU.
	claim *parkedClaim
}

// parkedClaim names the parked session a launch tries to adopt. hostParks and
// restream are the in-memory parked_sessions_v1 and adopt_restream_v1 answers
// for its host, read before the transaction.
type parkedClaim struct {
	id        string
	hostParks bool
	restream  bool
	// restreamTransport is adopt_restream_transport_v1 (amendment 106) for that host.
	restreamTransport bool
	// transport is what the launch's stream plan chose on the parked GPU.
	transport string
}

// sameHolder is the session whose home hold a launch may pass: the parked
// session it claims.
func (p CreateParams) sameHolder() []string {
	if p.claim == nil {
		return nil
	}
	return []string{p.claim.id}
}

// homeAppID is the storage key for this launch. Every storage-keyed site on this
// path goes through it rather than p.AppID.
func (p CreateParams) homeAppID() string {
	if p.HomeAppID != "" {
		return p.HomeAppID
	}
	return p.AppID
}

// sharedParams is the shared home as a launch of its own, for the home helpers.
func (p CreateParams) sharedParams() CreateParams {
	return CreateParams{UserID: p.UserID, AppID: p.SharedHomeAppID, HomeAppID: p.SharedHomeAppID, ManagedHome: true}
}

// maxPlacementAttempts bounds the retry loop. A retry happens only when the
// chosen GPU fills between the unlocked pick and its lock, so each retry makes
// progress and the loop ends once nothing fits (ErrCapacityExhausted). The bound
// is a backstop against pathological churn, far above any real fleet's GPU count.
const maxPlacementAttempts = 50

// schedulableBindingSQL mirrors the agent's binding resolver (bind_assignment):
// once effective settings are reported, hardware work goes only to the GPU whose
// render node and vendor can realize that host configuration. An empty or absent
// render_node (jsonb ->> yields NULL; a fresh deploy leaves QUASAR_RENDER_NODE
// unset) means unpinned — any vendor-compatible GPU — and the agent adopts the
// scheduled GPU's node; the two resolvers must not diverge. A non-empty value
// exact-matches, so 'software' stays unschedulable for hardware encoders.
// The vulkan arm resolves by render node alone (#268): bind_gpu sets no ordinal
// for Vulkan — the compositor creates the GstVulkanDevice from the bound render
// node — and every vendor with a Vulkan encoder qualifies, so it tests neither
// g.index nor g.vendor. The agent numbers GPUs by DRM card position, so a host
// whose only usable GPU sits at index 1 must still schedule.
const schedulableBindingSQL = ` AND (
	COALESCE(h.effective_settings->>'encoder', '') = ''
	OR h.effective_settings->>'encoder' = 'openh264'
	OR (h.effective_settings->>'encoder' = 'va'
		AND lower(g.vendor) IN ('amd','intel')
		AND (COALESCE(h.effective_settings->>'render_node', '') = ''
			OR g.render_node = h.effective_settings->>'render_node'
			OR g.device_path = h.effective_settings->>'render_node'))
	OR (h.effective_settings->>'encoder' = 'nvenc'
		AND lower(g.vendor) = 'nvidia'
		AND (COALESCE(h.effective_settings->>'render_node', '') = ''
			OR g.render_node = h.effective_settings->>'render_node'
			OR g.device_path = h.effective_settings->>'render_node'))
	OR (h.effective_settings->>'encoder' = 'vulkan'
		AND (COALESCE(h.effective_settings->>'render_node', '') = ''
			OR g.render_node = h.effective_settings->>'render_node'
			OR g.device_path = h.effective_settings->>'render_node'))
)`

// Advisory-lock namespaces: pg_advisory_xact_lock keys are scoped by the class,
// so a user-id and a gpu-id hash that collide as ints still take distinct locks.
// A launch must always take lockNamespaceUser, then lockNamespaceApp, then
// lockNamespaceGPU — that total class order is what makes them deadlock-free.
// 3 is jobs, 4 the image ref (images, crud).
const (
	lockNamespaceUser = 1
	lockNamespaceGPU  = 2
	lockNamespaceApp  = 5 // exclusive in crud deleteApp, shared in lockAppsShared
)

// lockAppsShared keeps every app in ids from being deleted until tx ends. Its caller takes
// app key shares and then home claims; deleteApp takes the claims and then the app row, so
// without this lock the two deadlock.
func lockAppsShared(ctx context.Context, tx pgx.Tx, ids ...string) error {
	if _, err := tx.Exec(ctx, `SELECT pg_advisory_xact_lock_shared($1, k) FROM (
		SELECT DISTINCT hashtext(id) AS k FROM unnest($2::text[]) id WHERE id <> '' ORDER BY 1) t`,
		lockNamespaceApp, ids); err != nil {
		return fmt.Errorf("lock apps: %w", err)
	}
	return nil
}

// entitledAppIDs lists the apps a launch of appID needs an entitlement to: a derived tile's
// parent, then appID. Read here, not taken from CreateParams.HomeAppID, so a caller that
// leaves that unset cannot skip the parent.
func entitledAppIDs(ctx context.Context, tx pgx.Tx, appID string) ([]string, error) {
	var parentID *string
	if err := tx.QueryRow(ctx, `SELECT parent_app_id::text FROM apps WHERE id=$1::uuid`, appID).Scan(&parentID); err != nil {
		return nil, fmt.Errorf("read launch app parent: %w", err)
	}
	if parentID != nil {
		return []string{*parentID, appID}, nil
	}
	return []string{appID}, nil
}

// requireEntitled answers ErrNotEntitled unless userID is entitled to every app in ids. A
// hand-copy of entitledSQL (internal/crud/store.go, the definition of record), because
// session cannot import crud. No role arm, ever (§6.5): an admin grants themselves the
// entitlement via POST /v1/admin/apps/{id}/entitlements, leaving an audit row.
//
// The params are cast, not the columns, so entitlements_all_uk / entitlements_user_uk stay
// usable.
func requireEntitled(ctx context.Context, tx pgx.Tx, userID string, ids []string, lock bool) error {
	sql := `
			SELECT 1 FROM entitlements e
			WHERE e.app_id = $1::uuid
			  AND (e.subject_type = 'all'
			       OR (e.subject_type = 'user' AND e.subject_id = $2::uuid))
			LIMIT 1`
	if lock {
		sql += `
			FOR SHARE`
	}
	for _, id := range ids {
		var one int
		err := tx.QueryRow(ctx, sql, id, userID).Scan(&one)
		if errors.Is(err, pgx.ErrNoRows) {
			return ErrNotEntitled
		}
		if err != nil {
			return fmt.Errorf("check entitlement: %w", err)
		}
	}
	return nil
}

// attemptObserver reports each attempt's 0-based index; test-only, nil in
// production. It makes a pick/re-check predicate divergence loud instead of
// silent — see TestPickAndRecheckAgree.
var attemptObserver func(attempt int)

// ScheduleAndCreate picks an online host+GPU whose derived availability
// satisfies the request, ranked by the Store's PlacementPolicy, reserves
// transactionally and inserts as `assigned`. On rejection it persists no row;
// gate order and error semantics are control-api.md §Admission control.
//
// Availability is derived from the sum of reservations held by active sessions
// (schema.md §gpus) — a launch reserves by INSERTing a sessions row, never by
// UPDATEing gpus — so availability itself cannot be locked. Two advisory locks,
// each held for one attempt's transaction, make it race-free: per-user, so a
// user's concurrent launches cannot race the quota COUNT, and per-GPU, so two
// launches on one GPU cannot both pass availability and overcommit it.
// Different users and different GPUs never contend.
//
// The GPU lock is taken after an unlocked pick, so the GPU can fill in between
// and the under-lock re-check retries. The user lock is always acquired first —
// a consistent class order, so the two cannot deadlock.
//
// A refusal by a settling home hold (homeHoldRefusal, #434) is waited out for
// up to homeHoldSettleWait, holding no lock, then the launch is retried whole.
func (s *Store) ScheduleAndCreate(ctx context.Context, p CreateParams) (Session, error) {
	var settleUntil time.Time
	for {
		sess, err := s.schedulePlacement(ctx, p)
		var settling *homeHoldSettlingError
		if errors.As(err, &settling) && !p.NoHomeSettleWait {
			if settleUntil.IsZero() {
				settleUntil = time.Now().Add(homeHoldSettleWait)
			}
			if s.awaitHomeHoldRelease(ctx, p, settling.holder, settleUntil) {
				continue
			}
			if !settling.teardown {
				err = ErrHomeConflict
			}
		}
		// An unfinished teardown is no fault of the claim: nothing to diagnose.
		if p.ManagedHome && errors.Is(err, ErrHomeConflict) && (settling == nil || !settling.teardown) {
			if diagnosisErr := s.persistHomeConflict(ctx, p); diagnosisErr != nil {
				return Session{}, diagnosisErr
			}
		}
		if err == nil {
			s.notifyWake(sess.ID)
		}
		return sess, err
	}
}

// schedulePlacement retries scheduleAttempt under same-GPU contention, and when
// an attempt loses a deadlock (#553).
func (s *Store) schedulePlacement(ctx context.Context, p CreateParams) (Session, error) {
	for attempt := 0; attempt < maxPlacementAttempts; attempt++ {
		if attemptObserver != nil {
			attemptObserver(attempt)
		}
		sess, retry, err := s.scheduleAttempt(ctx, p)
		// Whichever statement lost the deadlock, the attempt never committed and
		// its rollback broke the cycle. An attempt must keep every effect inside
		// its transaction for this retry to be safe.
		var pgErr *pgconn.PgError
		if errors.As(err, &pgErr) && pgErr.Code == "40P01" {
			continue
		}
		if !retry {
			return sess, err
		}
	}
	// Retry budget exhausted under sustained contention: report the retryable
	// "busy" code.
	return Session{}, withCodecConstraint(p, ErrCapacityExhausted)
}

// scheduleAttempt runs one placement transaction. It returns retry=true (with a
// nil error) when the chosen GPU filled between pick and lock and the caller
// should try again from scratch; otherwise it returns the created session or a
// terminal error.
func (s *Store) scheduleAttempt(ctx context.Context, p CreateParams) (_ Session, retry bool, _ error) {
	tx, err := s.pool.Begin(ctx)
	if err != nil {
		return Session{}, false, fmt.Errorf("begin tx: %w", err)
	}
	defer tx.Rollback(ctx) //nolint:errcheck

	// (1) Per-user lock: makes the quota check below race-free. Released with the tx.
	if _, err := tx.Exec(ctx,
		`SELECT pg_advisory_xact_lock($1, hashtext($2::text))`, lockNamespaceUser, p.UserID,
	); err != nil {
		return Session{}, false, fmt.Errorf("lock user: %w", err)
	}
	if p.driveBlocked, err = s.driveBlockedHosts(ctx, tx); err != nil {
		return Session{}, false, err
	}

	// Under the user lock a racing launch with the same key has committed or not
	// begun, so this read decides; sessions_user_idempotency_key_uniq guarantees
	// it. Before every gate: a repeat must not be refused by the session it made.
	if err := idempotentReplay(ctx, tx, p.UserID, p.IdempotencyKey, p.IdempotencyHash); err != nil {
		return Session{}, false, err
	}

	// Keep the parent and launched tile alive through entitlement and reservation.
	appIDs := []string{p.homeAppID()}
	if p.AppID != p.homeAppID() {
		appIDs = append(appIDs, p.AppID)
	}
	if err := lockAppsShared(ctx, tx, append([]string{p.SharedHomeAppID}, appIDs...)...); err != nil {
		return Session{}, false, err
	}
	for _, appID := range appIDs {
		var lockedID string
		if err := tx.QueryRow(ctx, `SELECT id::text FROM apps WHERE id=$1::uuid FOR KEY SHARE`, appID).Scan(&lockedID); err != nil {
			return Session{}, false, fmt.Errorf("lock launch app: %w", err)
		}
	}

	// (1b) Entitlement, before the quota check and placement: authorization precedes
	// resource accounting. Not the enforcement: that is (5b), which must read it again under
	// FOR SHARE once this transaction holds the host row.
	entitledIDs, err := entitledAppIDs(ctx, tx, p.AppID)
	if err != nil {
		return Session{}, false, err
	}
	if err := requireEntitled(ctx, tx, p.UserID, entitledIDs, false); err != nil {
		return Session{}, false, err
	}
	if p.ManagedHome {
		owner, err := homeClaimOwner(ctx, tx, p, p.sameHolder()...)
		if err != nil {
			return Session{}, false, err
		}
		if owner != "" {
			if p.PinHostID != "" && p.PinHostID != owner {
				return Session{}, false, ErrHomeConflict
			}
			// A fixed selection that excludes the only safe home location needs
			// the repair-required home explanation, rather than a generic empty
			// fleet message. The final placement lock below still decides the race.
			selected, err := placementIncludes(ctx, tx, p.homeAppID(), owner)
			if err != nil {
				return Session{}, false, err
			}
			if !selected {
				return Session{}, false, ErrHomeConflict
			}
			p.PinHostID = owner
			p.homePinned = true
		}
	}

	var sharedNotice string
	if p.SharedHomeAppID != "" {
		if sharedNotice, err = resolveSharedHome(ctx, tx, &p); err != nil {
			return Session{}, false, err
		}
	}

	// (2) Per-user concurrent-session quota (contract gate #1, before capacity).
	// "active" includes pending on top of the reservation set, so a user cannot
	// evade the cap by launching faster than the scheduler places.
	var userLimit, activeCount int32
	if err := tx.QueryRow(ctx,
		`SELECT max_concurrent_sessions FROM users WHERE id = $1::uuid`, p.UserID,
	).Scan(&userLimit); err != nil {
		return Session{}, false, fmt.Errorf("read user quota: %w", err)
	}
	if err := tx.QueryRow(ctx, `
		SELECT COUNT(*) FROM sessions
		WHERE user_id = $1::uuid AND kind = 'play'
		  AND state IN ('pending','assigned','starting','running')
	`, p.UserID).Scan(&activeCount); err != nil {
		return Session{}, false, fmt.Errorf("count active sessions: %w", err)
	}
	if activeCount >= userLimit {
		return Session{}, false, ErrSessionQuotaExceeded
	}

	// (2a) Warm Steam, under the user lock so a heartbeat cannot race a launch
	// or another heartbeat into a second live session.
	var parkedMinutes int32
	if p.Kind == KindParked {
		if parkedMinutes, err = parkAllowed(ctx, tx, p.UserID); err != nil {
			return Session{}, false, err
		}
	}
	var claimed *claimedParked
	if p.claim != nil {
		if claimed, err = claimParked(ctx, tx, p); errors.Is(err, errClaimLost) {
			return Session{}, false, claimLostAnswer(ctx, tx, p)
		} else if err != nil {
			return Session{}, false, err
		}
		// The adopted runtime is already on that GPU, so its memory is not new.
		p.PinHostID, p.PinGPUIndex, p.SkipVramVeto = claimed.hostID, &claimed.gpuIndex, true
	}

	// (2b) Per-(user, home) single-writer guard for managed-home apps (P5-04),
	// serialized by the per-user lock above. Both halves are load-bearing: the
	// gate reads the EFFECTIVE app's managed_home (see CreateParams.ManagedHome),
	// and the key is p.homeAppID() compared over the whole family
	// (liveHomeSessionSQL) so parent-vs-tile and tile-vs-sibling-tile both
	// collide. Two Steam clients on one steamapps tree is the corruption at stake.
	//
	// excludeID is "": a launch excludes nothing, unlike the swap path.
	// The 409 body carries the live session's id so the client can link to it
	// (§2.1). A holder already stopping only needs a moment (#434).
	if p.ManagedHome {
		conflict, err := homeInUse(ctx, tx, p.UserID, p.homeAppID(), "")
		if err != nil {
			return Session{}, false, fmt.Errorf("count same-home sessions: %w", err)
		}
		if conflict != nil {
			return Session{}, false, conflict
		}
	}
	if p.SharedHomeAppID != "" {
		conflict, err := homeInUse(ctx, tx, p.UserID, p.SharedHomeAppID, "")
		if err != nil {
			return Session{}, false, fmt.Errorf("count shared-home sessions: %w", err)
		}
		if conflict != nil {
			conflict.forShared = true
			return Session{}, false, conflict
		}
	}

	// (3) Pick the best candidate GPU by policy (contract gate #2) — an unlocked
	// read of derived availability across `online` hosts only, so draining and
	// offline hosts are never chosen. The gates, parameters and placeholder
	// indices come from `candidacy` (admission_query.go), the same object the
	// under-lock re-check and the rejection classifier use.
	veto := s.vramVeto(p)
	cand := candidacy{p: p, veto: veto, readiness: s.readiness}

	candidateSQL, candidateArgs := cand.candidateQuery(s.policy)
	var gpuID, hostID string
	var gpuIndex int32
	err = tx.QueryRow(ctx, candidateSQL, candidateArgs...).Scan(&gpuID, &hostID, &gpuIndex)
	if errors.Is(err, pgx.ErrNoRows) {
		if claimed != nil {
			return Session{}, false, &ParkedClaimRefusedError{HolderID: p.claim.id, Cause: causeNoRoom} // check 5
		}
		return Session{}, false, classifyReject(ctx, tx, cand)
	}
	if err != nil {
		return Session{}, false, fmt.Errorf("pick gpu: %w", err)
	}

	// (4) Per-GPU lock: serializes launches on THIS gpu only.
	if _, err := tx.Exec(ctx,
		`SELECT pg_advisory_xact_lock($1, hashtext($2::text))`, lockNamespaceGPU, gpuID,
	); err != nil {
		return Session{}, false, fmt.Errorf("lock gpu: %w", err)
	}

	// (5) Re-derive THIS gpu's availability under the lock, in a fresh statement so
	// the READ COMMITTED snapshot is taken after it. A launch that reserved here
	// and released its lock first is now visible; if it took the room, retry.
	//
	// The gates come from the SAME candidacy as the pick above, only numbered
	// differently. That identity is what makes the retry loop terminate — see
	// TestPickAndRecheckAgree.
	recheckSQL, recheckArgs := cand.recheckQuery(gpuID)
	var fits bool
	err = tx.QueryRow(ctx, recheckSQL, recheckArgs...).Scan(&fits)
	if errors.Is(err, pgx.ErrNoRows) {
		return Session{}, true, nil // inventory changed after candidate selection
	}
	if err != nil {
		return Session{}, false, fmt.Errorf("recheck gpu: %w", err)
	}
	if !fits {
		return Session{}, true, nil // raced; retry from scratch
	}
	// (5b) The authorization boundary; LaunchByProfile's pre-check and (1b) only order the
	// errors. It lives here because scheduleAttempt is the single chokepoint every created
	// session passes through, the operator-triggered paths included.
	//
	// FOR SHARE, never a plain EXISTS: under READ COMMITTED the check and the INSERT could
	// straddle a revoke's commit. After the host row, never before it: a scan report holds
	// the host while it revokes (lock order: crud deleteHost); guarded by
	// TestLaunchAndPruningReportDoNotDeadlock.
	if err := requireEntitled(ctx, tx, p.UserID, entitledIDs, true); err != nil {
		return Session{}, false, err
	}
	// A placement edit takes this same row FOR UPDATE. Holding FOR SHARE through
	// reservation means removal can commit either before this check (and we
	// refuse) or after this session commits (already accepted sessions finish).
	placementAllowed, err := placementSelectedForHost(ctx, tx, p.homeAppID(), hostID)
	if errors.Is(err, pgx.ErrNoRows) || (err == nil && !placementAllowed) {
		return Session{}, true, nil
	}
	if err != nil {
		return Session{}, false, fmt.Errorf("lock app placement: %w", err)
	}
	imageAvailable, err := lockRequiredImageFence(ctx, tx, hostID, p.AppImage)
	if err != nil {
		return Session{}, false, err
	}
	if !imageAvailable {
		return Session{}, true, nil
	}
	if err := claimSelectedHome(ctx, tx, p, hostID, p.sameHolder()...); err != nil {
		return Session{}, false, err
	}
	if p.SharedHomeAppID != "" {
		notice, err := claimSharedHome(ctx, tx, &p, hostID)
		if err != nil {
			return Session{}, false, err
		}
		if notice != "" {
			sharedNotice = notice
		}
	}

	// After the host row lock and the shared-home decision: the scheduled set, written once.
	driveSet, mountSources, skippedDrives, driveBlocked, err := s.scheduleDrives(ctx, tx, p, hostID)
	if err != nil {
		return Session{}, false, err
	}
	if driveBlocked {
		return Session{}, true, nil // a root was declared here since the pick; the next pick skips the host
	}

	// The dispatch must know this even when its own read of the mapping fails (fitCompatTools).
	var mapsGETool bool
	if p.CompatGameID != "" {
		if err := tx.QueryRow(ctx, `SELECT EXISTS (
			SELECT 1 FROM compat_tool_mappings m JOIN compat_tools t ON t.id = m.tool_id
			WHERE m.provider = 'steam' AND m.external_id = $1 AND t.family = 'ge')`,
			p.CompatGameID).Scan(&mapsGETool); err != nil {
			return Session{}, false, fmt.Errorf("read mapped compat tool: %w", err)
		}
	}

	// A malformed device id is dropped, not fatal: it scopes later reads and is
	// never an authorization input, but the ::uuid cast below would 500 on it.
	deviceID := p.DeviceID
	if !isValidUUID(deviceID) {
		deviceID = ""
	}

	// (6) Insert placed + reserved, as `assigned`: the reservation exists by this
	// row's active state being counted in the availability sums above, and the
	// per-GPU lock keeps anyone else from reserving here until we commit.
	//
	// reserved_vram_mb is absent from the column list, taking its DEFAULT 0: #383
	// removed declared VRAM from admission. The column stays for historical rows.
	sess, err := scanSession(tx.QueryRow(ctx, `
		INSERT INTO sessions (
		    user_id, app_id, host_id, gpu_id, state,
		    width, height, fps, bitrate_kbps, h264_profile,
		    codec,
		    profile_id,
		    playout0_ms,
		    reserved_encode_slots,
		    signaling_token_hash, signaling_token_expires_at,
		    mic,
		    device_id,
		    assigned_at,
		    kind, parked_until,
		    shared_home_app_id,
		    pyrowave_slot,
		    library_drives, mount_sources,
		    idempotency_key, idempotency_request_hash
		) VALUES (
		    $1, $2, $3, $4, 'assigned',
		    $5, $6, $7, $8, $9,
		    COALESCE(NULLIF($15, ''), 'h264'),
		    NULLIF($14, ''),
		    $10,
		    $11,
		    NULLIF($12, ''), $13,
		    $16,
		    NULLIF($17, '')::uuid,
		    now(),
		    COALESCE(NULLIF($18, ''), 'play'),
		    CASE WHEN $18 = 'parked' THEN now() + make_interval(mins => $19::int) END,
		    NULLIF($20, '')::uuid,
		    -- Counted under the GPU row lock the recheck took: two launches cannot both
		    -- take the last slot.
		    $21::bool AND $4::uuid IS NOT NULL AND (
		        SELECT count(*) FROM sessions x
		        WHERE x.gpu_id = $4::uuid AND x.pyrowave_slot AND x.state IN `+activeStatesSQL+`
		    ) < COALESCE((SELECT pyrowave_max_per_gpu FROM instance_settings WHERE id = true), 1),
		    $22::jsonb, $23::text[],
		    NULLIF($24, ''), CASE WHEN $24 <> '' THEN $25::bytea END
		)
		RETURNING `+sessionCols,
		p.UserID, p.AppID, hostID, gpuID,
		p.Width, p.Height, p.FPS, p.BitrateKbps, p.H264Profile,
		p.Playout0Ms,
		p.NeedEncodeSlots,
		p.TokenHash, p.TokenExpires,
		p.ProfileID,
		p.Codec,
		p.Mic,
		deviceID,
		p.Kind, parkedMinutes,
		p.SharedHomeAppID,
		p.PyroWaveCandidate,
		driveSet, mountSources,
		p.IdempotencyKey, p.IdempotencyHash,
	))
	var pgErr *pgconn.PgError
	if errors.As(err, &pgErr) && pgErr.ConstraintName == "sessions_one_parked_per_user" {
		return Session{}, false, errParkRefused
	}
	if err != nil {
		return Session{}, false, fmt.Errorf("insert session: %w", err)
	}
	if claimed != nil {
		if err := adoptRuntime(ctx, tx, claimed.id, sess.ID); err != nil {
			return Session{}, false, err
		}
	}
	// Internal launches omit browser signaling; only persist a minted token.
	if p.TokenHash != "" {
		if _, err := tx.Exec(ctx, `
			INSERT INTO session_tokens (session_id, token_hash, expires_at, device_id)
			VALUES ($1, $2, $3, NULLIF($4, '')::uuid)
		`, sess.ID, p.TokenHash, p.TokenExpires, deviceID); err != nil {
			return Session{}, false, fmt.Errorf("insert signaling token: %w", err)
		}
	}

	commitCtx := ctx
	if p.IdempotencyKey != "" {
		// A commit cancelled mid-flight can still land: the key would be bound to a
		// row this request never dispatches and never fails.
		var cancel context.CancelFunc
		commitCtx, cancel = context.WithTimeout(context.WithoutCancel(ctx), keyedLaunchFinishTimeout)
		defer cancel()
	}
	if err := tx.Commit(commitCtx); err != nil {
		return Session{}, false, fmt.Errorf("commit: %w", err)
	}

	sess.GPUIndex = &gpuIndex
	sess.notice = sharedNotice
	for _, skipped := range skippedDrives {
		slog.Info("session scheduled without a library drive its owner is assigned",
			"session_id", sess.ID, "drive_id", skipped.DriveID, "rule", skipped.Rule)
		sess.notice, sess.noticeCode = noticeDriveNotUsed, noticeCodeLibraryDriveNotUsed
	}
	sess.mapsGETool = mapsGETool
	if claimed != nil {
		sess.restream = claimed.restream
		sess.AdoptTransport = claimed.transport
	}
	return sess, false, nil
}

// vramVeto resolves one launch's veto config: the Store's normalized tuning, or
// the veto off when the caller bypasses it. Returning a value rather than
// branching per use site keeps pick, re-check and classifyReject on one set of
// numbers.
func (s *Store) vramVeto(p CreateParams) VramAdmission {
	if p.SkipVramVeto {
		return VramAdmission{}.normalize()
	}
	return s.vram
}

// CodecConstraintRejection lets a codec-constrained no_host_available or
// capacity_exhausted name its codec. It unwraps to the refusal it wraps, so
// errors.Is/As and the status mapping are unchanged.
type CodecConstraintRejection struct {
	err   error
	Codec string // wire vocabulary
}

func (e *CodecConstraintRejection) Error() string {
	return fmt.Sprintf("%v (codec constraint %s)", e.err, e.Codec)
}

func (e *CodecConstraintRejection) Unwrap() error { return e.err }

// withCodecConstraint wraps only the two refusals that name the codec; a
// readiness refusal must name nothing (control-api.md "Evidence-gated readiness").
func withCodecConstraint(p CreateParams, err error) error {
	if p.RequireCodec == "" ||
		!(errors.Is(err, ErrNoHostAvailable) || errors.Is(err, ErrCapacityExhausted)) {
		return err
	}
	return &CodecConstraintRejection{err: err, Codec: p.RequireCodec}
}

func classifyReject(ctx context.Context, tx pgx.Tx, cand candidacy) error {
	return withCodecConstraint(cand.p, classifyRejectPlain(ctx, tx, cand))
}

// classifyRejectPlain splits the contract's two 503s: no online GPU whose TOTALS fit
// ⇒ ErrNoHostAvailable, vs totals fit but availability does not ⇒
// ErrCapacityExhausted (retryable). The codec constraint is in the totals probe,
// so every capable GPU busy is capacity_exhausted and none at all is
// no_host_available.
//
// The totals check must stay slots-only. The VRAM floor here contradicts §4.1's
// structural abstain (a GPU with vram_mb_total <= floor is never vetoed, so it
// is servable) and was proved wrong live on an APU host reporting a 512 MB UMA
// carve-out against the 1024 MB default floor: ordinary slot exhaustion came
// back as a non-retryable no_host_available.
func classifyRejectPlain(ctx context.Context, tx pgx.Tx, cand candidacy) error {
	// The image gate DOES belong here, unlike the VRAM floor: a fleet where no
	// host has the app's managed image ready genuinely cannot serve the launch.
	// totalsQuery encodes both that inclusion and the veto's exclusion.
	totalsSQL, classifyArgs := cand.totalsQuery()
	var totalsFit bool
	if err := tx.QueryRow(ctx, totalsSQL, classifyArgs...).Scan(&totalsFit); err != nil {
		return fmt.Errorf("classify rejection: %w", err)
	}
	if !totalsFit {
		rej := noHostRejection(ctx, tx, cand.p.AppImage)
		if compatRej := compatToolRejection(ctx, tx, cand, rej); compatRej != nil {
			return compatRej
		}
		if cand.p.homePinned {
			// Only a host that is gone or offline: a draining one is connected and
			// comes back by itself, so it keeps the generic text.
			var connected bool
			err := tx.QueryRow(ctx, `SELECT EXISTS (SELECT 1 FROM hosts WHERE id = $1::uuid AND status <> 'offline')`,
				cand.p.PinHostID).Scan(&connected)
			if err == nil && !connected {
				return &HomeHostOfflineRejection{err: rej}
			}
		}
		if driveSkipDecided(ctx, tx, cand) {
			return &DriveUnsupportedRejection{err: rej}
		}
		return rej
	}
	// Readiness is diagnosed here, in the position of the veto diagnostic and
	// never inside totalsQuery, and only claims the refusal when it is the sole
	// reason: a ready host that is full is capacity_exhausted even when some
	// other host is blocked, because the caller's remedy is still to retry.
	if cand.readiness.enabled() {
		if err := readinessRejection(ctx, tx, cand); err != nil {
			return err
		}
	}
	// Totals fit, so something transient refused it. If the veto did, attach the
	// numbers: otherwise a misconfigured floor is indistinguishable from plain
	// slot exhaustion and becomes an unexplainable 503.
	if cand.veto.enabled() {
		if cands, err := vetoedCandidates(ctx, tx, cand); err == nil && len(cands) > 0 {
			return &VramVetoRejection{err: ErrCapacityExhausted, Veto: cand.veto, Candidates: cands}
		}
	}
	return ErrCapacityExhausted
}

// ReadinessBlockedCandidate is one GPU the readiness gate excluded that would
// otherwise have been picked, with which scope did it.
type ReadinessBlockedCandidate struct {
	GPUID      string
	HostID     string
	GPUIndex   int32
	BlockHost  bool
	BlockHomes bool
	GPUBlocked bool
}

// NoHostRejection carries fleet counts for a no_host_available refusal (#288):
// the window right after an agent (re)connects, where its host is registered
// but not yet placeable (agentws/store.go marks capacity_detection='unavailable'
// and gpus.reported=false on register/reconnect, cleared by the agent's first
// capacity report). It unwraps to ErrNoHostAvailable, so errors.Is and the HTTP
// status mapping are unchanged; the detail is for the launcher's structured log
// only — the response must still name no host.
type NoHostRejection struct {
	err                     error
	OnlineHosts             int
	HostsCapacityNotOK      int // online hosts with capacity_detection != 'ok'
	GPUsUnreported          int // online hosts' GPUs with reported = false
	HostsRecentlyRegistered int // online hosts with last_registered_at within 15s
	// Online hosts whose managed image for this launch reports `failed`; the
	// cause is that host_images row's error (GET /v1/admin/images hosts[].error).
	HostsImageFailed int
}

func (e *NoHostRejection) Error() string {
	return fmt.Sprintf("%v (%d online host(s), %d awaiting capacity, %d unreported GPU(s), %d registered <15s ago, %d with the app image failed)",
		e.err, e.OnlineHosts, e.HostsCapacityNotOK, e.GPUsUnreported, e.HostsRecentlyRegistered, e.HostsImageFailed)
}

func (e *NoHostRejection) Unwrap() error { return e.err }

// CompatToolRejection marks a no_host_available refusal whose sole cause is the launched game's
// per-game GE tool: no online host can run it yet. Tool is the tag; Usable is false when the tool
// is disabled or marked, so no host will ever have it. It names no host.
type CompatToolRejection struct {
	err    error
	Tool   string
	Usable bool
	// Swap marks a swap's refusal: the session's carried table has no entry for the game, which no
	// retry changes.
	Swap bool
}

func (e *CompatToolRejection) Error() string {
	return fmt.Sprintf("%v (compat tool %s, usable=%t)", e.err, e.Tool, e.Usable)
}

func (e *CompatToolRejection) Unwrap() error { return e.err }

// compatToolRejection returns the compat_tool_missing refusal when the compat gate is the only
// reason the totals probe failed (the same probe without it fits), nil otherwise, and nil on a query
// failure so the generic refusal stands.
func compatToolRejection(ctx context.Context, tx pgx.Tx, cand candidacy, rej error) error {
	if cand.p.CompatGameID == "" {
		return nil
	}
	gameID := cand.p.CompatGameID
	cand.p.CompatGameID = ""
	sql, args := cand.totalsQuery()
	var fits bool
	if tx.QueryRow(ctx, sql, args...).Scan(&fits) != nil || !fits {
		return nil
	}
	r := &CompatToolRejection{err: rej}
	if tx.QueryRow(ctx, `
		SELECT t.tag, t.enabled AND NOT t.name_conflict AND NOT t.pin_conflict
		FROM compat_tool_mappings m JOIN compat_tools t ON t.id = m.tool_id
		WHERE m.provider = 'steam' AND m.external_id = $1 AND t.family = 'ge'`,
		gameID).Scan(&r.Tool, &r.Usable) != nil {
		return nil
	}
	return r
}

// HomeHostOfflineRejection marks a no_host_available refusal whose cause is that
// the user's managed home is claimed by a host that is offline or gone (a host that
// was never enrolled again after a restore reads the same). It unwraps to the
// plain rejection, so errors.Is and the fleet-count log are unchanged; only the
// response text differs. It names no host.
type HomeHostOfflineRejection struct{ err error }

func (e *HomeHostOfflineRejection) Error() string {
	return fmt.Sprintf("%v (the host that holds the user's home is not online)", e.err)
}

func (e *HomeHostOfflineRejection) Unwrap() error { return e.err }

// DriveUnsupportedRejection marks a no_host_available refusal for a launch pinned to a host
// that placement skips for its library-drive roots, or one that found no host and skipped at
// least one for that cause (control-api.md §Library drives). It names no host.
type DriveUnsupportedRejection struct{ err error }

func (e *DriveUnsupportedRejection) Error() string {
	return fmt.Sprintf("%v (a host with a library drive root has an agent without drive support)", e.err)
}

func (e *DriveUnsupportedRejection) Unwrap() error { return e.err }

// driveSkipDecided: the launch is pinned to a skipped host, or the fleet's totals would fit
// it with the skipped hosts counted. An offline host is skipped for nothing: a launch pinned
// to one is not blamed on drives. Fail-open on its own query failure: only a reason is lost.
func driveSkipDecided(ctx context.Context, tx pgx.Tx, cand candidacy) bool {
	if len(cand.p.driveBlocked) == 0 {
		return false
	}
	if slices.Contains(cand.p.driveBlocked, cand.p.PinHostID) {
		var online bool
		return tx.QueryRow(ctx, `SELECT EXISTS (SELECT 1 FROM hosts h
			WHERE h.id = $1::uuid AND h.status = 'online'`+liveHostSQL+`)`, cand.p.PinHostID).Scan(&online) == nil && online
	}
	cand.p.driveBlocked = nil
	totalsSQL, args := cand.totalsQuery()
	var fit bool
	return tx.QueryRow(ctx, totalsSQL, args...).Scan(&fit) == nil && fit
}

// noHostRejection attaches fleet counts to ErrNoHostAvailable so the launcher
// can log why nothing fit. Fail-open on its own query failure: a wrong log
// beats a wrong refusal, so a query error falls back to the plain error.
// "Online" is placement's: status online and no recorded disconnect (liveHostSQL).
func noHostRejection(ctx context.Context, tx pgx.Tx, appImage string) error {
	rej := &NoHostRejection{err: ErrNoHostAvailable}
	err := tx.QueryRow(ctx, `
		SELECT
			(SELECT COUNT(*) FROM hosts h WHERE h.status = 'online'`+liveHostSQL+`),
			(SELECT COUNT(*) FROM hosts h WHERE h.status = 'online'`+liveHostSQL+` AND h.capacity_detection != 'ok'),
			(SELECT COUNT(*) FROM gpus g JOIN hosts h ON h.id = g.host_id
			  WHERE h.status = 'online'`+liveHostSQL+` AND NOT g.reported),
			(SELECT COUNT(*) FROM hosts h
			  WHERE h.status = 'online'`+liveHostSQL+` AND h.last_registered_at > now() - interval '15 seconds'),
			(SELECT COUNT(DISTINCT hi.host_id) FROM host_images hi
			   JOIN installed_images ii ON ii.image_id = hi.image_id
			   JOIN hosts h ON h.id = hi.host_id
			  WHERE h.status = 'online'`+liveHostSQL+` AND hi.state = 'failed'
			    AND $1::text <> '' AND (ii.registry_ref = $1::text OR ii.local_tag = $1::text))
	`, appImage).Scan(&rej.OnlineHosts, &rej.HostsCapacityNotOK, &rej.GPUsUnreported, &rej.HostsRecentlyRegistered, &rej.HostsImageFailed)
	if err != nil {
		return ErrNoHostAvailable
	}
	return rej
}

// HostNotReadyRejection carries the per-GPU evidence for a readiness refusal. It
// unwraps to ErrHostNotReady, so the status mapping is unchanged; the detail is
// for the launcher's structured log and never for the response, which must name
// no check, scope, GPU or host.
type HostNotReadyRejection struct {
	err        error
	Candidates []ReadinessBlockedCandidate
}

func (e *HostNotReadyRejection) Error() string {
	return fmt.Sprintf("%v (the readiness gate excluded %d otherwise-eligible GPU(s))", e.err, len(e.Candidates))
}

func (e *HostNotReadyRejection) Unwrap() error { return e.err }

// readinessRejection returns the host_not_ready refusal when readiness is the
// sole reason nothing was placed, and nil otherwise — including on its own
// query failure, where falling through to the existing classification is the
// fail-open choice: a wrong code is worse than a coarse one.
//
// Two facts decide it. The gate excluded a GPU that would otherwise have been
// picked (readinessDiagQuery), and no GPU the gate leaves eligible could serve
// the request at all (readinessTotalsQuery). The second is what keeps "a ready
// host is full while another is blocked" at capacity_exhausted.
func readinessRejection(ctx context.Context, tx pgx.Tx, cand candidacy) error {
	diagSQL, diagArgs := cand.readinessDiagQuery()
	rows, err := tx.Query(ctx, diagSQL, diagArgs...)
	if err != nil {
		return nil
	}
	defer rows.Close()
	var blocked []ReadinessBlockedCandidate
	for rows.Next() {
		var c ReadinessBlockedCandidate
		if err := rows.Scan(&c.GPUID, &c.HostID, &c.GPUIndex,
			&c.BlockHost, &c.BlockHomes, &c.GPUBlocked); err != nil {
			return nil
		}
		blocked = append(blocked, c)
	}
	if rows.Err() != nil || len(blocked) == 0 {
		return nil
	}

	totalsSQL, totalsArgs := cand.readinessTotalsQuery()
	var eligibleFit bool
	if err := tx.QueryRow(ctx, totalsSQL, totalsArgs...).Scan(&eligibleFit); err != nil || eligibleFit {
		return nil
	}
	return &HostNotReadyRejection{err: ErrHostNotReady, Candidates: blocked}
}

// VramVetoCandidate is one GPU that had free encode slots and was refused by the
// veto: the numbers that tell a misconfigured floor from a really-full GPU.
type VramVetoCandidate struct {
	GPUID       string
	HostID      string
	GPUIndex    int32
	VramMBTotal int32
	VramMBFree  *int32     // nil ⇒ unknown (then the veto abstained, not vetoed)
	SampledAt   *time.Time // nil ⇒ never sampled
	SampleAgeMs *int64     // nil ⇒ never sampled
	InflightN   int32      // sessions inside the debit's grace window
	DebitMB     int32      // InflightN × the per-session estimate
}

// VramVetoRejection carries the per-GPU evidence for a veto-caused rejection. It
// unwraps to ErrCapacityExhausted so errors.Is checks and the HTTP status mapping
// are unchanged; the detail is for the launcher's structured log.
type VramVetoRejection struct {
	err        error
	Veto       VramAdmission
	Candidates []VramVetoCandidate
}

func (e *VramVetoRejection) Error() string {
	return fmt.Sprintf("%v (live free-VRAM veto refused %d candidate GPU(s), floor %d MB)",
		e.err, len(e.Candidates), e.Veto.MinFreeMB)
}

func (e *VramVetoRejection) Unwrap() error { return e.err }

// vetoedCandidates lists the GPUs that pass every admission gate except the
// veto. It runs only after a failed pick, so a non-empty result is conclusive:
// slots were available, so the veto refused.
func vetoedCandidates(ctx context.Context, tx pgx.Tx, cand candidacy) ([]VramVetoCandidate, error) {
	// The pin and image gates apply here too, or a GPU excluded by image
	// readiness is reported as VRAM-vetoed and sends an operator hunting a memory
	// problem that does not exist. vetoDiagQuery binds only what its statement
	// references (Postgres rejects an unreferenced bind), so the debit is applied
	// in Go below.
	diagSQL, args := cand.vetoDiagQuery()
	rows, err := tx.Query(ctx, diagSQL, args...)
	if err != nil {
		return nil, fmt.Errorf("veto diagnosis: %w", err)
	}
	defer rows.Close()

	var out []VramVetoCandidate
	for rows.Next() {
		var c VramVetoCandidate
		if err := rows.Scan(&c.GPUID, &c.HostID, &c.GPUIndex, &c.VramMBTotal,
			&c.VramMBFree, &c.SampledAt, &c.SampleAgeMs, &c.InflightN); err != nil {
			return nil, fmt.Errorf("scan veto diagnosis: %w", err)
		}
		c.DebitMB = c.InflightN * cand.veto.InflightMB
		out = append(out, c)
	}
	if err := rows.Err(); err != nil {
		return nil, fmt.Errorf("iterate veto diagnosis: %w", err)
	}
	return out, nil
}
