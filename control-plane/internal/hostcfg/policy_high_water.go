package hostcfg

import (
	"context"
	"errors"
	"math"
	"strconv"

	"github.com/jackc/pgx/v5"
)

// ErrRevisionAdvanceUnsafe refuses an agent high-water mark this database cannot
// adopt. Nothing is written; the caller keeps the journal gate pending
// (schema.md, restore reconciliation).
var ErrRevisionAdvanceUnsafe = errors.New("agent revision high-water mark cannot be adopted")

// maxRevisionAdvance bounds one adoption. The agent's marks are its own claim, so
// a broken or hostile journal must never walk a host's counter to the end of
// BIGINT, where no later save could take a revision.
const maxRevisionAdvance = int64(1) << 32

// JournaledCandidate is what one entry of the agent's journal holds at a revision.
type JournaledCandidate struct{ Group, Revision, Digest string }

// AdvancePolicyPastHighWater moves a database that is behind the agent's journal,
// which only a restored one is, past it (agent-api.md "Durable start, restart
// recovery, and database restore"). The agent refuses an offer below a group's
// high-water revision (stale_revision), and one at it whose choices its journal
// does not hold there (revision_conflict). So the host revision and every such
// group take one fresh revision above every mark, with digests recomputed. Saved
// sources and values do not change, and an uncertain group is left to its
// recovery hold. Only the connection that owns the pending journal gate may write.
func (s *Store) AdvancePolicyPastHighWater(ctx context.Context, hostID, connectionID string, highWater map[string]string, journaled map[JournaledCandidate]bool) (bool, error) {
	marks := make(map[string]int64, len(highWater))
	var top int64
	for group, raw := range highWater {
		mark, err := strconv.ParseUint(raw, 10, 64)
		if err != nil || mark >= math.MaxInt64 {
			return false, ErrRevisionAdvanceUnsafe
		}
		marks[group] = int64(mark)
		top = max(top, int64(mark))
	}
	if top == 0 {
		return false, nil
	}
	tx, err := s.pool.Begin(ctx)
	if err != nil {
		return false, err
	}
	defer tx.Rollback(ctx) //nolint:errcheck
	// Lock order as savePolicy: host row, policy revision, then group rows.
	if _, err := tx.Exec(ctx, `SELECT id FROM hosts WHERE id=$1::uuid FOR UPDATE`, hostID); err != nil {
		return false, err
	}
	var owner *string
	var gate string
	err = tx.QueryRow(ctx, `SELECT connection_incarnation::text,state FROM host_journal_reconciliation
		WHERE host_id=$1::uuid FOR UPDATE`, hostID).Scan(&owner, &gate)
	if errors.Is(err, pgx.ErrNoRows) || err == nil && (owner == nil || *owner != connectionID || gate != "pending") {
		return false, nil
	}
	if err != nil {
		return false, err
	}
	var current int64
	if err := tx.QueryRow(ctx, `SELECT revision FROM host_policy_revisions WHERE host_id=$1::uuid FOR UPDATE`, hostID).Scan(&current); err != nil {
		return false, err
	}
	rows, err := tx.Query(ctx, `SELECT group_key,desired_revision,scope,status FROM host_setting_groups
		WHERE host_id=$1::uuid ORDER BY group_key FOR UPDATE`, hostID)
	if err != nil {
		return false, err
	}
	type groupRow struct {
		key, scope, status string
		desired            int64
	}
	var groups []groupRow
	for rows.Next() {
		var group groupRow
		if err := rows.Scan(&group.key, &group.desired, &group.scope, &group.status); err != nil {
			rows.Close()
			return false, err
		}
		groups = append(groups, group)
	}
	err = rows.Err()
	rows.Close()
	if err != nil {
		return false, err
	}
	choices, err := loadPolicyChoices(ctx, tx, hostID)
	if err != nil {
		return false, err
	}
	var behind []groupRow
	for _, group := range groups {
		mark := marks[group.key]
		// No offer of revision 0 can differ from the journaled one: every choice is deployment.
		if group.status == "uncertain" || group.desired > mark || mark == 0 {
			continue
		}
		if group.desired == mark && top <= current {
			// At its mark with the host revision not behind: an ordinary reconnect unless
			// the journal holds other choices there. Only a group whose every key is
			// explicit can be told apart, its digest being a function of the choices alone.
			digest, err := desiredGroupDigest(group.key, group.scope, group.desired, choices)
			if err != nil {
				return false, err
			}
			if digest == nil || !groupFullyExplicit(group.key, choices) ||
				journaled[JournaledCandidate{Group: group.key, Revision: strconv.FormatInt(group.desired, 10), Digest: *digest}] {
				continue
			}
		}
		behind = append(behind, group)
	}
	if current >= top && len(behind) == 0 {
		return false, nil
	}
	if top-current > maxRevisionAdvance || current == math.MaxInt64 {
		return false, ErrRevisionAdvanceUnsafe
	}
	next := max(current, top) + 1
	if _, err := tx.Exec(ctx, `UPDATE host_policy_revisions SET revision=$2,updated_at=now(),updated_by=NULL WHERE host_id=$1::uuid`, hostID, next); err != nil {
		return false, err
	}
	for _, group := range behind {
		digest, err := desiredGroupDigest(group.key, group.scope, next, choices)
		if err != nil {
			return false, err
		}
		status := "pending"
		if group.status == "upgrade_required" {
			status = group.status
		}
		if _, err := setGroupDesired(ctx, tx, hostID, group.key, group.scope, status, next, digest); err != nil {
			return false, err
		}
	}
	return true, tx.Commit(ctx)
}

// groupFullyExplicit: every catalog key of the group is saved explicit, so
// desiredGroupDigest is the digest an offer of it carries.
func groupFullyExplicit(group string, choices map[string]PolicyChoice) bool {
	for _, key := range PolicyGroupKeys(group) {
		if choices[key].Source != "explicit" {
			return false
		}
	}
	return true
}
