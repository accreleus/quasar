package hostcfg

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"strconv"
	"time"

	"github.com/jackc/pgx/v5"

	"github.com/accreleus/quasar/control-plane/internal/admission"
)

// ErrIdleInventoryStale refuses a heartbeat from a socket that no longer owns
// the host's journal (displaced or ended). No approval is involved (#477).
var ErrIdleInventoryStale = errors.New("idle inventory heartbeat is not from the host's current journal connection")

// ErrIdleInventoryInvalid also discards the stored inventory: unknown, never idle.
var ErrIdleInventoryInvalid = errors.New("idle inventory heartbeat carried an invalid session list")

// ObserveIdleHeartbeat stores the agent's current-connection session list for
// operator wait reasons. A missing list is unknown, not an empty host.
func (s *Store) ObserveIdleHeartbeat(ctx context.Context, hostID, connectionID string, running []string) error {
	valid := len(running) <= 1024
	for _, id := range running {
		if id == "" || len(id) > 64 {
			valid = false
		}
	}
	var raw []byte
	var err error
	if valid && running != nil {
		raw, err = json.Marshal(running)
		if err != nil {
			return err
		}
	}
	tx, err := s.pool.Begin(ctx)
	if err != nil {
		return err
	}
	defer tx.Rollback(ctx) //nolint:errcheck
	if _, err := tx.Exec(ctx, `SELECT id FROM hosts WHERE id=$1::uuid FOR UPDATE`, hostID); err != nil {
		return err
	}
	var current *string
	if err := tx.QueryRow(ctx, `SELECT connection_incarnation::text FROM host_journal_reconciliation
		WHERE host_id=$1::uuid AND state IN ('pending','complete')`, hostID).Scan(&current); err != nil {
		return err
	}
	if current == nil || *current != connectionID {
		return ErrIdleInventoryStale
	}
	if running == nil || !valid {
		if _, err := tx.Exec(ctx, `DELETE FROM host_idle_inventory WHERE host_id=$1::uuid`, hostID); err != nil {
			return err
		}
		if err := tx.Commit(ctx); err != nil {
			return err
		}
		if !valid {
			return ErrIdleInventoryInvalid
		}
		return nil
	}
	if _, err := tx.Exec(ctx, `INSERT INTO host_idle_inventory(host_id,connection_incarnation,running_sessions)
		VALUES($1::uuid,$2::uuid,$3::jsonb) ON CONFLICT(host_id) DO UPDATE SET
		connection_incarnation=excluded.connection_incarnation,running_sessions=excluded.running_sessions,
		reported_at=now()`, hostID, connectionID, raw); err != nil {
		return err
	}
	return tx.Commit(ctx)
}

// BeginJournalReconciliation is called only for a newly authenticated RH05
// connection. It closes admission before any inventory page is considered.
func (s *Store) BeginJournalReconciliation(ctx context.Context, hostID, connectionID string) error {
	_, err := s.beginJournalReconciliation(ctx, hostID, connectionID, false)
	return err
}

// AdoptOrphanedJournal begins reconciliation on the host's live connection when
// no connection owns its pending journal: the state another process's boot
// leaves, which no reconnect will release (#515). A journal another connection
// owns is left alone; one this connection already owns is begun again, so a
// caller that could not send its inventory request can call again.
func (s *Store) AdoptOrphanedJournal(ctx context.Context, hostID, connectionID string) (bool, error) {
	return s.beginJournalReconciliation(ctx, hostID, connectionID, true)
}

func (s *Store) beginJournalReconciliation(ctx context.Context, hostID, connectionID string, orphanedOnly bool) (bool, error) {
	tx, err := s.pool.Begin(ctx)
	if err != nil {
		return false, err
	}
	defer tx.Rollback(ctx) //nolint:errcheck
	var status, boot string
	// Lock order: the boot row, then host rows in id order. fenceRH05Boot and
	// the fleet cordon restore (platform/apply_fleet_store.go) take hosts in
	// that order, so a re-fence must hold them all before this host's own row
	// or the two deadlock.
	if err := tx.QueryRow(ctx, `SELECT incarnation::text FROM rh05_control_boot WHERE id=true FOR UPDATE`).Scan(&boot); err != nil {
		return false, err
	}
	own := s.boot.Load()
	foreign := own != nil && *own != boot
	if foreign {
		if _, err := tx.Exec(ctx, `SELECT 1 FROM hosts ORDER BY id FOR UPDATE`); err != nil {
			return false, err
		}
	}
	if err := tx.QueryRow(ctx, `SELECT status FROM hosts WHERE id=$1::uuid FOR UPDATE`, hostID).Scan(&status); err != nil {
		return false, err
	}
	if orphanedOnly {
		var owner *string
		err := tx.QueryRow(ctx, `SELECT connection_incarnation::text FROM host_journal_reconciliation
			WHERE host_id=$1::uuid AND state='pending'`, hostID).Scan(&owner)
		if errors.Is(err, pgx.ErrNoRows) || err == nil && owner != nil && *owner != connectionID {
			return false, nil
		}
		if err != nil {
			return false, err
		}
	}
	// Another process booted against this database. No agent connection here
	// carries its incarnation, so no offer could ever match it: fence again
	// under this process's own before reconciling.
	// ponytail: two live control planes on one database take the boot row from
	// each other at every heartbeat; a boot lease with liveness is the upgrade
	// when the control plane runs replicated.
	if foreign {
		if err := fenceRH05Boot(ctx, tx, *own); err != nil {
			return false, err
		}
		boot = *own
	}
	if err := rotateHostReviewTokens(ctx, tx, hostID); err != nil {
		return false, err
	}
	// A same-boot waiting grant was never offered under the write-before-send
	// invariant. Fence it locally; an offered grant needs journal proof.
	if _, err := tx.Exec(ctx, `DELETE FROM host_admission_restrictions r USING host_config_approvals a
		WHERE r.host_id=$1::uuid AND r.host_id=a.host_id AND r.owner_kind='idle_apply'
		AND r.owner_id=a.id AND a.state='approved' AND a.boot_incarnation=$2::uuid`, hostID, boot); err != nil {
		return false, err
	}
	if _, err := tx.Exec(ctx, `UPDATE host_config_approvals SET state='revoked_unstarted'
		WHERE host_id=$1::uuid AND state='approved' AND boot_incarnation=$2::uuid`, hostID, boot); err != nil {
		return false, err
	}
	if _, err := tx.Exec(ctx, `UPDATE host_config_approvals SET state='cancel_pending'
		WHERE host_id=$1::uuid AND state='offered'`, hostID); err != nil {
		return false, err
	}
	if _, err := tx.Exec(ctx, `INSERT INTO host_journal_reconciliation(host_id,boot_incarnation,connection_incarnation,state)
		VALUES($1::uuid,$2::uuid,$3::uuid,'pending') ON CONFLICT(host_id) DO UPDATE SET
		boot_incarnation=excluded.boot_incarnation,connection_incarnation=excluded.connection_incarnation,
		state='pending',completed_at=NULL,continuation_cursor=NULL`, hostID, boot, connectionID); err != nil {
		return false, err
	}
	if _, err := tx.Exec(ctx, `DELETE FROM host_idle_inventory WHERE host_id=$1::uuid`, hostID); err != nil {
		return false, err
	}
	if _, err := tx.Exec(ctx, `INSERT INTO host_admission_restrictions(host_id,owner_kind,owner_id,reason)
		VALUES($1::uuid,'reconciliation','00000000-0000-0000-0000-000000000002'::uuid,'journal_reconciliation')
		ON CONFLICT(host_id,owner_kind,owner_id) DO UPDATE SET reason='journal_reconciliation'`, hostID); err != nil {
		return false, err
	}
	if status == "online" {
		if _, err := tx.Exec(ctx, `UPDATE hosts SET status='draining' WHERE id=$1::uuid`, hostID); err != nil {
			return false, err
		}
	}
	return true, tx.Commit(ctx)
}

// BeginCurrentJournalRefresh fences an unstarted offer on the authenticated
// current socket and opens a fresh complete inventory without disconnecting
// sessions. A quarantined or already pending inventory cannot be reset here.
func (s *Store) BeginCurrentJournalRefresh(ctx context.Context, hostID, connectionID string) (bool, error) {
	tx, err := s.pool.Begin(ctx)
	if err != nil {
		return false, err
	}
	defer tx.Rollback(ctx) //nolint:errcheck
	var status string
	if err := tx.QueryRow(ctx, `SELECT status FROM hosts WHERE id=$1::uuid FOR UPDATE`, hostID).Scan(&status); err != nil {
		return false, err
	}
	var current *string
	var gate string
	if err := tx.QueryRow(ctx, `SELECT connection_incarnation::text,state FROM host_journal_reconciliation
		WHERE host_id=$1::uuid FOR UPDATE`, hostID).Scan(&current, &gate); err != nil {
		return false, err
	}
	if current == nil || *current != connectionID || gate != "complete" {
		return false, tx.Commit(ctx)
	}
	if err := rotateHostReviewTokens(ctx, tx, hostID); err != nil {
		return false, err
	}
	if _, err := tx.Exec(ctx, `UPDATE host_config_approvals SET state='cancel_pending'
		WHERE host_id=$1::uuid AND state='offered'`, hostID); err != nil {
		return false, err
	}
	if _, err := tx.Exec(ctx, `UPDATE host_journal_reconciliation SET state='pending',completed_at=NULL,
		continuation_cursor=NULL WHERE host_id=$1::uuid`, hostID); err != nil {
		return false, err
	}
	if _, err := tx.Exec(ctx, `DELETE FROM host_idle_inventory WHERE host_id=$1::uuid`, hostID); err != nil {
		return false, err
	}
	if _, err := tx.Exec(ctx, `DELETE FROM host_journal_active_snapshots WHERE host_id=$1::uuid`, hostID); err != nil {
		return false, err
	}
	if _, err := tx.Exec(ctx, `INSERT INTO host_admission_restrictions(host_id,owner_kind,owner_id,reason)
		VALUES($1::uuid,'reconciliation','00000000-0000-0000-0000-000000000002'::uuid,'journal_reconciliation')
		ON CONFLICT(host_id,owner_kind,owner_id) DO UPDATE SET reason='journal_reconciliation'`, hostID); err != nil {
		return false, err
	}
	if status == "online" {
		if _, err := tx.Exec(ctx, `UPDATE hosts SET status='draining' WHERE id=$1::uuid`, hostID); err != nil {
			return false, err
		}
	}
	return true, tx.Commit(ctx)
}

// EndJournalConnection closes the authority of the disconnected authenticated
// socket. A queued capacity write cannot recreate its hardware evidence after
// this transaction, even if it was decoded before the socket closed.
func (s *Store) EndJournalConnection(ctx context.Context, hostID, connectionID string) error {
	tx, err := s.pool.Begin(ctx)
	if err != nil {
		return err
	}
	defer tx.Rollback(ctx) //nolint:errcheck
	if _, err := tx.Exec(ctx, `SELECT id FROM hosts WHERE id=$1::uuid FOR UPDATE`, hostID); err != nil {
		return err
	}
	var current *string
	if err := tx.QueryRow(ctx, `SELECT connection_incarnation::text FROM host_journal_reconciliation
		WHERE host_id=$1::uuid FOR UPDATE`, hostID).Scan(&current); err != nil {
		return err
	}
	if current == nil || *current != connectionID {
		return tx.Commit(ctx)
	}
	if _, err := tx.Exec(ctx, `UPDATE host_journal_reconciliation SET connection_incarnation=NULL,
		state='pending',completed_at=NULL,continuation_cursor=NULL WHERE host_id=$1::uuid`, hostID); err != nil {
		return err
	}
	if _, err := tx.Exec(ctx, `DELETE FROM host_hardware_evidence WHERE host_id=$1::uuid`, hostID); err != nil {
		return err
	}
	if _, err := tx.Exec(ctx, `DELETE FROM host_idle_inventory WHERE host_id=$1::uuid`, hostID); err != nil {
		return err
	}
	if _, err := tx.Exec(ctx, `DELETE FROM host_journal_active_snapshots WHERE host_id=$1::uuid`, hostID); err != nil {
		return err
	}
	if _, err := tx.Exec(ctx, `INSERT INTO host_admission_restrictions(host_id,owner_kind,owner_id,reason)
		VALUES($1::uuid,'reconciliation','00000000-0000-0000-0000-000000000002'::uuid,'journal_reconciliation')
		ON CONFLICT(host_id,owner_kind,owner_id) DO UPDATE SET reason='journal_reconciliation'`, hostID); err != nil {
		return err
	}
	if err := rotateHostReviewTokens(ctx, tx, hostID); err != nil {
		return err
	}
	if _, err := tx.Exec(ctx, `UPDATE host_config_approvals SET state='cancel_pending'
		WHERE host_id=$1::uuid AND state='offered'`, hostID); err != nil {
		return err
	}
	if _, err := tx.Exec(ctx, `DELETE FROM host_admission_restrictions r USING host_config_approvals a
		WHERE r.host_id=$1::uuid AND r.host_id=a.host_id AND r.owner_kind='idle_apply'
		AND r.owner_id=a.id AND a.state='approved'`, hostID); err != nil {
		return err
	}
	if _, err := tx.Exec(ctx, `UPDATE host_config_approvals SET state='superseded'
		WHERE host_id=$1::uuid AND state='approved'`, hostID); err != nil {
		return err
	}
	return tx.Commit(ctx)
}

// CompleteJournalReconciliation may be called only after the websocket reader
// has validated the complete bounded-page snapshot on the current authenticated
// connection. A started restart entry is reconstructed only when its durable
// identity matches a surviving offer or attempt; unknown entries quarantine.
func (s *Store) CompleteJournalReconciliation(ctx context.Context, hostID, connectionID string, restartEntries []JournalInventoryEntry, snapshots ...map[string]PolicySnapshot) error {
	tx, err := s.pool.Begin(ctx)
	if err != nil {
		return err
	}
	defer tx.Rollback(ctx) //nolint:errcheck
	var boot, status string
	var deliveryGate, live bool
	if err := tx.QueryRow(ctx, `SELECT status,config_policy_gate_connection IS NOT NULL,`+admission.HostIsLiveSQL+` FROM hosts WHERE id=$1::uuid FOR UPDATE`, hostID).Scan(&status, &deliveryGate, &live); err != nil {
		return err
	}
	if !deliveryGate {
		if err := rotateHostReviewTokens(ctx, tx, hostID); err != nil {
			return err
		}
	}
	if err := tx.QueryRow(ctx, `SELECT incarnation::text FROM rh05_control_boot WHERE id=true`).Scan(&boot); err != nil {
		return err
	}
	var gateBoot, gateConnection, gateState string
	if err := tx.QueryRow(ctx, `SELECT boot_incarnation::text,connection_incarnation::text,state
		FROM host_journal_reconciliation WHERE host_id=$1::uuid FOR UPDATE`, hostID).Scan(&gateBoot, &gateConnection, &gateState); err != nil {
		return err
	}
	if gateBoot != boot || gateConnection != connectionID || gateState != "pending" {
		return ErrApprovalSuperseded
	}
	if deliveryGate {
		return tx.Commit(ctx)
	}
	quarantine := false
	// Well-formed entries whose attempt the database has no record of: accepted
	// restored history passes and writes no attempt, the rest are listed (#1865).
	restored := map[string]bool{}
	unmatched := map[string]JournalInventoryEntry{}
	seen := make(map[string]JournalInventoryEntry, len(restartEntries))
	for _, entry := range restartEntries {
		// Every entry validates against the pre-apply row, so two for one
		// attempt must be the same report.
		if prior, ok := seen[entry.AttemptID]; ok && (prior.Sequence != entry.Sequence || prior.Phase != entry.Phase) {
			quarantine = true
			break
		}
		seen[entry.AttemptID] = entry
		if entry.HostID != hostID || entry.Scope != "restart" || !validPolicyDigest(entry.Digest) || entry.AttemptID == "" || entry.Group == "" || entry.Phase == "" || entry.Sequence == "" {
			quarantine = true
			break
		}
		ok, unknown, err := validateRestartInventoryEntry(ctx, tx, hostID, entry)
		if err != nil {
			return err
		}
		if ok {
			continue
		}
		if !unknown {
			quarantine = true
			break
		}
		if accepted, err := restoredHistoryAccepted(ctx, tx, hostID, entry); err != nil {
			return err
		} else if accepted {
			restored[entry.AttemptID] = true
		} else {
			unmatched[entry.AttemptID] = entry
		}
	}
	knownAccepted, err := tx.Query(ctx, `SELECT id::text FROM host_config_attempts
		WHERE host_id=$1::uuid AND scope='restart' AND started_at IS NOT NULL`, hostID)
	if err != nil {
		return err
	}
	for knownAccepted.Next() {
		var id string
		if err := knownAccepted.Scan(&id); err != nil {
			knownAccepted.Close()
			return err
		}
		if _, ok := seen[id]; !ok {
			quarantine = true
		}
	}
	err = knownAccepted.Err()
	knownAccepted.Close()
	if err != nil {
		return err
	}
	if err := listUnmatchedJournalEntries(ctx, tx, hostID, unmatched, quarantine); err != nil {
		return err
	}
	quarantine = quarantine || len(unmatched) > 0
	if quarantine {
		if _, err := tx.Exec(ctx, `UPDATE host_journal_reconciliation SET state='quarantined',completed_at=NULL WHERE host_id=$1::uuid`, hostID); err != nil {
			return err
		}
		if _, err := tx.Exec(ctx, `UPDATE host_admission_restrictions SET reason='journal_quarantine'
			WHERE host_id=$1::uuid AND owner_kind='reconciliation'`, hostID); err != nil {
			return err
		}
		return tx.Commit(ctx)
	}
	pending, err := tx.Query(ctx, `SELECT id::text FROM host_config_approvals
		WHERE host_id=$1::uuid AND state='cancel_pending'`, hostID)
	if err != nil {
		return err
	}
	var absent []string
	for pending.Next() {
		var id string
		if err := pending.Scan(&id); err != nil {
			pending.Close()
			return err
		}
		if _, ok := seen[id]; ok {
			// Durable acceptance won the race with cancellation. Reconstruct it
			// below; cancellation cannot revoke execution after fsync.
		} else {
			absent = append(absent, id)
		}
	}
	err = pending.Err()
	pending.Close()
	if err != nil {
		return err
	}
	if quarantine {
		if _, err := tx.Exec(ctx, `UPDATE host_journal_reconciliation SET state='quarantined',completed_at=NULL WHERE host_id=$1::uuid`, hostID); err != nil {
			return err
		}
		if _, err := tx.Exec(ctx, `UPDATE host_admission_restrictions SET reason='journal_quarantine'
			WHERE host_id=$1::uuid AND owner_kind='reconciliation'`, hostID); err != nil {
			return err
		}
		return tx.Commit(ctx)
	}
	for _, entry := range restartEntries {
		if restored[entry.AttemptID] {
			continue
		}
		active := false
		if len(snapshots) != 0 {
			current := snapshots[0][entry.Group]
			active = current.Kind == "verified" && current.Digest == entry.Digest
		}
		if err := applyRestartInventoryEntry(ctx, tx, hostID, connectionID, entry, active); err != nil {
			return err
		}
	}
	// The active group projection becomes usable only in the same transaction
	// that completes this authenticated current-connection inventory.
	if _, err := tx.Exec(ctx, `DELETE FROM host_journal_active_snapshots WHERE host_id=$1::uuid`, hostID); err != nil {
		return err
	}
	if len(snapshots) != 0 {
		for group, snapshot := range snapshots[0] {
			if snapshot.Kind != "seeded" && snapshot.Kind != "verified" || !validPolicyDigest(snapshot.Digest) {
				return ErrApprovalSuperseded
			}
			if _, err := tx.Exec(ctx, `INSERT INTO host_journal_active_snapshots(host_id,group_key,connection_incarnation,kind,digest)
				VALUES($1::uuid,$2,$3::uuid,$4,$5)`, hostID, group, connectionID, snapshot.Kind, snapshot.Digest); err != nil {
				return err
			}
		}
	}
	for _, id := range absent {
		if _, err := tx.Exec(ctx, `DELETE FROM host_reconcile_obligations WHERE host_id=$1::uuid AND kind='idle_apply' AND resource_key=$2`, hostID, id); err != nil {
			return err
		}
		if _, err := tx.Exec(ctx, `UPDATE host_config_attempts SET phase='revoked_unstarted',terminal_at=now()
			WHERE host_id=$1::uuid AND id=$2::uuid AND phase='offered' AND started_at IS NULL`, hostID, id); err != nil {
			return err
		}
		if _, err := tx.Exec(ctx, `UPDATE host_config_approvals SET state='revoked_unstarted'
			WHERE host_id=$1::uuid AND id=$2::uuid AND state='cancel_pending'`, hostID, id); err != nil {
			return err
		}
		if _, err := tx.Exec(ctx, `DELETE FROM host_admission_restrictions
			WHERE host_id=$1::uuid AND owner_kind='idle_apply' AND owner_id=$2::uuid`, hostID, id); err != nil {
			return err
		}
	}
	if _, err := tx.Exec(ctx, `UPDATE host_journal_reconciliation SET state='complete',completed_at=now(),continuation_cursor=NULL WHERE host_id=$1::uuid`, hostID); err != nil {
		return err
	}
	if _, err := tx.Exec(ctx, `DELETE FROM host_admission_restrictions WHERE host_id=$1::uuid AND owner_kind='reconciliation' AND owner_id='00000000-0000-0000-0000-000000000002'::uuid`, hostID); err != nil {
		return err
	}
	var held bool
	if err := tx.QueryRow(ctx, `SELECT EXISTS(SELECT 1 FROM host_admission_restrictions WHERE host_id=$1::uuid)`, hostID).Scan(&held); err != nil {
		return err
	}
	if held && status == "online" {
		status = "draining"
	} else if !held && status == "draining" {
		status = "offline"
		if live {
			status = "online"
		}
	}
	if _, err := tx.Exec(ctx, `UPDATE hosts SET status=$2 WHERE id=$1::uuid`, hostID, status); err != nil {
		return err
	}
	return tx.Commit(ctx)
}

// InventoryEntryContradictsRecord reports whether the database already knows
// attemptID under a different group or scope than the agent reported.
func (s *Store) InventoryEntryContradictsRecord(ctx context.Context, hostID, attemptID, group, scope string) (bool, error) {
	var contradicts bool
	err := s.pool.QueryRow(ctx, `SELECT EXISTS(SELECT 1 FROM host_config_attempts
			WHERE host_id=$1::uuid AND id=$2::uuid AND (group_key<>$3 OR scope<>$4))
		OR EXISTS(SELECT 1 FROM host_config_approvals
			WHERE host_id=$1::uuid AND id=$2::uuid AND group_key<>$3)`, hostID, attemptID, group, scope).Scan(&contradicts)
	return contradicts, err
}

type JournalInventoryEntry struct {
	AttemptID, HostID, Group, Digest, Scope, Phase, Sequence string
	Revision, GrantBoot, GrantConnection                     string
	ErrorCode                                                string
	VerifiedAt                                               *time.Time
}

// validateRestartInventoryEntry also reports unknown: a well-formed entry whose
// attempt has neither an attempt nor an approval row on this host.
func validateRestartInventoryEntry(ctx context.Context, tx pgx.Tx, hostID string, entry JournalInventoryEntry) (bool, bool, error) {
	seq, err := strconv.ParseInt(entry.Sequence, 10, 64)
	allowed := map[string]bool{"accepted": true, "activating": true, "awaiting_startup": true, "verifying": true,
		"failed": true, "recovery_verifying": true, "recovery_awaiting_startup": true, "applied": true,
		"recovered": true, "uncertain": true, "released": true}
	if err != nil || seq < 0 || strconv.FormatInt(seq, 10) != entry.Sequence ||
		!allowed[entry.Phase] || seq == 0 && entry.Phase != "failed" ||
		(entry.Phase == "applied" && entry.VerifiedAt == nil) ||
		entry.Revision == "" || entry.GrantBoot == "" || entry.GrantConnection == "" {
		return false, false, nil
	}
	revision, err := strconv.ParseInt(entry.Revision, 10, 64)
	if err != nil || revision < 0 || strconv.FormatInt(revision, 10) != entry.Revision {
		return false, false, nil
	}
	var group, digest, grantBoot string
	var grantConnection *string
	var oldRevision, oldSeq int64
	var phase string
	var terminalAt *time.Time
	err = tx.QueryRow(ctx, `SELECT group_key,approved_digest,approved_revision,boot_incarnation::text,
		grant_connection::text,phase,COALESCE(journal_sequence,-1),terminal_at FROM host_config_attempts
		WHERE host_id=$1::uuid AND id=$2::uuid`, hostID, entry.AttemptID).
		Scan(&group, &digest, &oldRevision, &grantBoot, &grantConnection, &phase, &oldSeq, &terminalAt)
	if err == nil {
		if terminalAt != nil && (seq != oldSeq || phase != entry.Phase) && (phase != "uncertain" || entry.Phase != "released" || seq <= oldSeq) {
			// terminal_at is never cleared, so only an exact replay of the
			// terminal entry passes; anything later quarantines rather than
			// resurrect the attempt under an already released hold. The one
			// move out of a final phase is an administrator's release.
			return false, false, nil
		}
		return group == entry.Group && digest == entry.Digest && oldRevision == revision && grantBoot == entry.GrantBoot &&
			grantConnection != nil && *grantConnection == entry.GrantConnection &&
			seq >= oldSeq && (seq != oldSeq || phase == entry.Phase), false, nil
	}
	if !errors.Is(err, pgx.ErrNoRows) {
		return false, false, err
	}
	var approvalGroup, approvalDigest, approvalBoot, approvalState string
	var approvalRevision int64
	err = tx.QueryRow(ctx, `SELECT group_key,approved_digest,revision,boot_incarnation::text,state
		FROM host_config_approvals WHERE host_id=$1::uuid AND id=$2::uuid`, hostID, entry.AttemptID).
		Scan(&approvalGroup, &approvalDigest, &approvalRevision, &approvalBoot, &approvalState)
	if errors.Is(err, pgx.ErrNoRows) {
		return false, true, nil
	}
	if err != nil {
		return false, false, err
	}
	var conflicting bool
	if err := tx.QueryRow(ctx, `SELECT EXISTS(SELECT 1 FROM host_config_attempts
		WHERE host_id=$1::uuid AND scope='restart' AND id<>$2::uuid AND terminal_at IS NULL)`, hostID, entry.AttemptID).Scan(&conflicting); err != nil {
		return false, false, err
	}
	if conflicting {
		return false, false, nil
	}
	return approvalGroup == entry.Group && approvalDigest == entry.Digest && approvalRevision == revision &&
		approvalBoot == entry.GrantBoot && (approvalState == "offered" || approvalState == "cancel_pending" || approvalState == "accepted") && seq > 0, false, nil
}

func applyRestartInventoryEntry(ctx context.Context, tx pgx.Tx, hostID, connectionID string, entry JournalInventoryEntry, active bool) error {
	seq, _ := strconv.ParseInt(entry.Sequence, 10, 64)
	revision, _ := strconv.ParseInt(entry.Revision, 10, 64)
	terminal := entry.Phase == "applied" || entry.Phase == "recovered" || entry.Phase == "uncertain" ||
		entry.Phase == "released" || entry.Phase == "revoked_unstarted" || entry.Phase == "failed" && seq == 0
	upsert, err := tx.Exec(ctx, `INSERT INTO host_config_attempts
		(id,host_id,group_key,approved_digest,approved_revision,scope,boot_incarnation,grant_connection,phase,journal_sequence,started_at,terminal_at,recovery_attempted,error_code)
		VALUES($1::uuid,$2::uuid,$3,$4,$5,'restart',$6::uuid,$7::uuid,$8,$9,
			CASE WHEN $9::bigint>0 THEN now() ELSE NULL END,CASE WHEN $10::boolean THEN now() ELSE NULL END,
			$8 IN ('recovery_verifying','recovery_awaiting_startup','recovered','uncertain'),NULLIF($11::text,''))
		ON CONFLICT(id) DO UPDATE SET phase=excluded.phase,journal_sequence=excluded.journal_sequence,
			started_at=COALESCE(host_config_attempts.started_at,excluded.started_at),
			terminal_at=COALESCE(host_config_attempts.terminal_at,excluded.terminal_at),
			recovery_attempted=host_config_attempts.recovery_attempted OR excluded.recovery_attempted,
			error_code=COALESCE(excluded.error_code,host_config_attempts.error_code)
		WHERE (host_config_attempts.terminal_at IS NULL OR host_config_attempts.phase='uncertain' AND excluded.phase='released')
			AND (host_config_attempts.journal_sequence IS NULL OR host_config_attempts.journal_sequence<$9::bigint)`,
		entry.AttemptID, hostID, entry.Group, entry.Digest, revision, entry.GrantBoot, entry.GrantConnection, entry.Phase, seq, terminal, safeIdleErrorCode(entry.ErrorCode))
	if err != nil {
		return err
	}
	if seq > 0 {
		if _, err := tx.Exec(ctx, `UPDATE host_config_approvals SET state='accepted' WHERE host_id=$1::uuid AND id=$2::uuid AND state IN ('offered','cancel_pending')`, hostID, entry.AttemptID); err != nil {
			return err
		}
		if _, err := tx.Exec(ctx, `DELETE FROM host_reconcile_obligations WHERE host_id=$1::uuid AND kind='idle_apply' AND resource_key=$2`, hostID, entry.AttemptID); err != nil {
			return err
		}
	} else if entry.Phase == "failed" {
		// A complete authenticated inventory can prove this offered grant never
		// started even if its live rejection report was lost before reconnect.
		changed, err := tx.Exec(ctx, `UPDATE host_config_approvals SET state='revoked_unstarted'
			WHERE host_id=$1::uuid AND id=$2::uuid AND state IN ('offered','cancel_pending')`, hostID, entry.AttemptID)
		if err != nil {
			return err
		}
		if changed.RowsAffected() > 0 {
			if err := rotateHostReviewTokens(ctx, tx, hostID); err != nil {
				return err
			}
		}
		if _, err := tx.Exec(ctx, `DELETE FROM host_reconcile_obligations
			WHERE host_id=$1::uuid AND kind='idle_apply' AND resource_key=$2`, hostID, entry.AttemptID); err != nil {
			return err
		}
	}
	// Holds and group status follow the phase the row now holds: an exact replay
	// repairs them, a phase that did not land on the row changes neither.
	var stored string
	if err := tx.QueryRow(ctx, `SELECT phase FROM host_config_attempts WHERE host_id=$1::uuid AND id=$2::uuid`,
		hostID, entry.AttemptID).Scan(&stored); err != nil {
		return err
	}
	if stored != entry.Phase {
		return nil
	}
	if entry.Phase == "applied" && active {
		if _, err := tx.Exec(ctx, `UPDATE host_setting_groups SET applied_revision=$3,applied_digest=$4,status='applied',
			evidence_connection=$5::uuid,evidence_at=$6 WHERE host_id=$1::uuid AND group_key=$2
			AND desired_revision=$3 AND desired_digest=$4`, hostID, entry.Group, revision, entry.Digest, connectionID, entry.VerifiedAt); err != nil {
			return err
		}
	}
	// Only the report that moves the row marks the group failed: a replay would
	// overwrite a later attempt that applied the same revision.
	if upsert.RowsAffected() > 0 && (entry.Phase == "recovered" || entry.Phase == "uncertain" || entry.Phase == "failed" || entry.Phase == "released") {
		status := "failed"
		if entry.Phase == "uncertain" {
			status = "uncertain"
		}
		if _, err := tx.Exec(ctx, `UPDATE host_setting_groups SET status=$3 WHERE host_id=$1::uuid AND group_key=$2
			AND desired_revision=$4 AND desired_digest=$5 AND ($6<>'released' OR status='uncertain')`, hostID, entry.Group, status, revision, entry.Digest, entry.Phase); err != nil {
			return err
		}
	}
	if entry.Phase == "uncertain" {
		if _, err := tx.Exec(ctx, `UPDATE host_admission_restrictions SET owner_kind='recovery',reason='configuration_recovery'
			WHERE host_id=$1::uuid AND owner_kind='idle_apply' AND owner_id=$2::uuid`, hostID, entry.AttemptID); err != nil {
			return err
		}
		// A restored ledger can hold the attempt without its restriction.
		if _, err := tx.Exec(ctx, `INSERT INTO host_admission_restrictions(host_id,owner_kind,owner_id,reason)
			VALUES($1::uuid,'recovery',$2::uuid,'configuration_recovery') ON CONFLICT DO NOTHING`, hostID, entry.AttemptID); err != nil {
			return err
		}
	} else if entry.Phase == "applied" && !active {
		// Amendment 86: a historical applied entry proves nothing about what runs
		// now, so the hold stays as a recovery hold that the one explicit repair
		// path ends, or a later inventory carrying the proof. An existing row is
		// converted, never inserted.
		if _, err := tx.Exec(ctx, `UPDATE host_admission_restrictions SET owner_kind='recovery',reason='configuration_recovery'
			WHERE host_id=$1::uuid AND owner_kind='idle_apply' AND owner_id=$2::uuid`, hostID, entry.AttemptID); err != nil {
			return err
		}
	} else if terminal && (entry.Phase != "applied" || active) {
		// An applied entry releases its hold only with the matching verified active
		// snapshot. A recovery row exists only for an uncertain or an unproven
		// applied attempt; a release ends it.
		if _, err := tx.Exec(ctx, `DELETE FROM host_admission_restrictions WHERE host_id=$1::uuid AND owner_kind IN ('idle_apply','recovery') AND owner_id=$2::uuid`, hostID, entry.AttemptID); err != nil {
			return err
		}
		if entry.Phase == "released" && upsert.RowsAffected() > 0 {
			// A resolved disruptive hold opens new approvals under fresh review IDs.
			if err := rotateHostReviewTokens(ctx, tx, hostID); err != nil {
				return err
			}
		}
	} else if !terminal {
		// A restored ledger can omit both an unfinished attempt and its
		// restriction (agent-api.md); the rebuilt attempt holds admission again.
		// failed with a sequence is unfinished: recovery follows it.
		if _, err := tx.Exec(ctx, `INSERT INTO host_admission_restrictions(host_id,owner_kind,owner_id,reason)
			VALUES($1::uuid,'idle_apply',$2::uuid,'idle_configuration') ON CONFLICT DO NOTHING`, hostID, entry.AttemptID); err != nil {
			return err
		}
	}
	return nil
}

// JournalGate protects readers that cannot distinguish a missing inventory
// page from an empty journal.
func (s *Store) JournalGate(ctx context.Context, hostID string) (string, error) {
	var state string
	err := s.pool.QueryRow(ctx, `SELECT state FROM host_journal_reconciliation WHERE host_id=$1::uuid`, hostID).Scan(&state)
	if errors.Is(err, pgx.ErrNoRows) {
		return "pending", nil
	}
	if err != nil {
		return "", fmt.Errorf("journal gate: %w", err)
	}
	return state, nil
}
