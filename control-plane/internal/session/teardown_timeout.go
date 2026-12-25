package session

import (
	"context"
	"errors"
	"fmt"
	"math"
	"strconv"
	"time"

	"github.com/jackc/pgx/v5"
)

// The teardown bound (#1880; semantics: control-api.md §Session lifecycle fields,
// amendment 124).
const (
	// agentTeardownBound is node-agent's session::teardown::TEARDOWN_BOUND. The
	// margin covers the agent's forced container stop, one heartbeat and delivery.
	agentTeardownBound = 90 * time.Second
	teardownTimeout    = agentTeardownBound + 30*time.Second

	teardownSweepInterval = 5 * time.Second

	// detailTeardownTimedOut is the state_detail of a row the sweep ended.
	detailTeardownTimedOut = "teardown_timed_out"
)

// teardownHoldSQL keeps new sessions off a GPU while a session the sweep ended is
// still listed by its host (sessions.teardown_held). The whole GPU, not the one
// slot: what the stuck teardown still holds on it is unknown.
const teardownHoldSQL = ` AND NOT EXISTS (
	SELECT 1 FROM sessions th WHERE th.gpu_id = g.id AND th.teardown_held)`

// stopAge is how long this process has seen sessionID `stopping`. A row it did
// not see stop starts its clock at this call.
// shortcut: in memory, like stopInGrace; a restart restarts the clock. Agents
// reconnect after one, and that reap ends every `stopping` row first.
func (c *Coordinator) stopAge(sessionID string) time.Duration {
	c.noteStopRequested(sessionID)
	c.stopMu.Lock()
	at := c.stopRequested[sessionID]
	c.stopMu.Unlock()
	return time.Since(at)
}

// stoppingRetryInterval is homeStoppingRetryAfterSeconds as a duration.
const stoppingRetryInterval = 2 * time.Second

// stoppingRetryAfter is the Retry-After for a refusal whose holder is `stopping`:
// the interval at which to ask again, or the whole seconds until the sweep has
// ended the holder when that is sooner, at least 1. "" names no holder.
// Not the time left itself: a client waits Retry-After out before it asks again,
// and most teardowns end in seconds.
func (c *Coordinator) stoppingRetryAfter(holder string) string {
	if c == nil || holder == "" {
		return ""
	}
	left := min(stoppingRetryInterval, teardownTimeout+teardownSweepInterval-c.stopAge(holder))
	return strconv.Itoa(max(1, int(math.Ceil(left.Seconds()))))
}

// RunTeardownSweep ends rows `stopping` past teardownTimeout until ctx is
// cancelled. Its own ticker: RunStaleSweep's is switched off by a zero grace.
func (c *Coordinator) RunTeardownSweep(ctx context.Context) {
	t := time.NewTicker(teardownSweepInterval)
	defer t.Stop()
	for {
		select {
		case <-ctx.Done():
			return
		case <-t.C:
			c.sweepOverdueStops(ctx)
		}
	}
}

// sweepOverdueStops ends each overdue `stopping` row as the stop that was asked
// for would have (`stopped`, amendment 99). Its host may still be tearing it
// down, so the row is held until a heartbeat no longer lists it (AgentHeartbeat).
func (c *Coordinator) sweepOverdueStops(ctx context.Context) {
	ids, err := c.store.StoppingSessionIDs(ctx)
	if err != nil {
		c.log.Warn("teardown sweep: list stopping sessions failed", "err", err)
		return
	}
	for _, id := range ids {
		if c.stopAge(id) < teardownTimeout {
			continue
		}
		sess, err := c.store.EndOverdueStop(ctx, id)
		if errors.Is(err, ErrNotFound) {
			continue // its own report landed first
		}
		if err != nil {
			c.log.Warn("teardown sweep: end failed", "session_id", id, "err", err)
			continue
		}
		c.log.Warn("session still stopping past the teardown bound; ended it",
			"session_id", id, "host_id", deref(sess.HostID), "bound_s", int(teardownTimeout.Seconds()))
		c.endReaped(ctx, []Session{sess}, "teardown_timeout", "teardown did not finish within the bound")
	}
}

// StoppingSessionIDs lists every `stopping` row.
func (s *Store) StoppingSessionIDs(ctx context.Context) ([]string, error) {
	rows, err := s.pool.Query(ctx, `SELECT id::text FROM sessions WHERE state = 'stopping'`)
	if err != nil {
		return nil, fmt.Errorf("list stopping sessions: %w", err)
	}
	ids, err := pgx.CollectRows(rows, pgx.RowTo[string])
	if err != nil {
		return nil, fmt.Errorf("list stopping sessions: %w", err)
	}
	return ids, nil
}

// EndOverdueStop ends a `stopping` row as `stopped` with detailTeardownTimedOut,
// holding it (teardown_held) when it has a host. ErrNotFound when the row is no
// longer `stopping`.
func (s *Store) EndOverdueStop(ctx context.Context, id string) (Session, error) {
	if !isValidUUID(id) {
		return Session{}, ErrNotFound
	}
	sess, err := scanSession(s.pool.QueryRow(ctx, `
		UPDATE sessions SET state = 'stopped', state_detail = $2, ended_at = now(),
		    launch_progress = NULL, end_reason = COALESCE(end_reason, 'other'),
		    teardown_held = host_id IS NOT NULL
		WHERE id = $1::uuid AND state = 'stopping'
		RETURNING `+sessionCols, id, detailTeardownTimedOut))
	if err == nil {
		s.notifyWake(sess.ID)
	}
	return sess, err
}

// ReleaseTeardownHolds releases the host's held sessions that its heartbeat no
// longer lists, and returns how many. A nil listed (unknown) releases none.
func (s *Store) ReleaseTeardownHolds(ctx context.Context, hostID string, listed []string) (int64, error) {
	if !isValidUUID(hostID) || listed == nil {
		return 0, nil
	}
	tag, err := s.pool.Exec(ctx, `UPDATE sessions SET teardown_held = false
		WHERE host_id = $1::uuid AND teardown_held AND NOT (id::text = ANY($2::text[]))`, hostID, listed)
	if err != nil {
		return 0, fmt.Errorf("release teardown holds: %w", err)
	}
	return tag.RowsAffected(), nil
}
