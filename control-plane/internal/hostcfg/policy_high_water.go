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

// AdvancePolicyPastHighWater moves a database that is behind the agent's journal,
// which only a restored one is, past it (agent-api.md "Durable start, restart
// recovery, and database restore"). The agent refuses an offer below a group's
// high-water revision, so the host revision and every group behind its mark take
// one fresh revision above every mark, with digests recomputed. Saved sources and
// values do not change, and an uncertain group is left to its recovery hold.
// Only the connection that owns the pending journal gate may write.
func (s *Store) AdvancePolicyPastHighWater(ctx context.Context, hostID, connectionID string, highWater map[string]string) (bool, error) {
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
	type behindGroup struct{ key, scope, status string }
	var behind []behindGroup
	for rows.Next() {
		var group behindGroup
		var desired int64
		if err := rows.Scan(&group.key, &desired, &group.scope, &group.status); err != nil {
			rows.Close()
			return false, err
		}
		if desired < marks[group.key] && group.status != "uncertain" {
			behind = append(behind, group)
		}
	}
	err = rows.Err()
	rows.Close()
	if err != nil {
		return false, err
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
	if len(behind) > 0 {
		choices, err := loadPolicyChoices(ctx, tx, hostID)
		if err != nil {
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
			if err := setGroupDesired(ctx, tx, hostID, group.key, group.scope, status, next, digest); err != nil {
				return false, err
			}
		}
	}
	return true, tx.Commit(ctx)
}
