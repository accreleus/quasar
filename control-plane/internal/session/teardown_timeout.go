package session

import (
	"context"
	"errors"
	"fmt"
	"maps"
	"slices"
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

// teardownHoldSQL keeps new sessions off a GPU while a session that ended before
// its host said so is still listed by that host (sessions.teardown_held). The
// whole GPU, not the one slot: what the unfinished teardown holds is unknown.
// In the pick, recheck and eviction queries only (teardownHold): the explanation reads must
// still count the GPU, so the refusal is capacity_exhausted, not no_host_available.
const teardownHoldSQL = ` AND NOT EXISTS (
	SELECT 1 FROM sessions th WHERE th.gpu_id = g.id AND th.teardown_held)`

// teardownHold is teardownHoldSQL for a pick, and nothing for a claim of a parked
// session: that normally starts no new runtime on the GPU; a declined adoption
// builds fresh there (control-api.md §Warm Steam).
func (c candidacy) teardownHold() string {
	if c.p.claim != nil {
		return ""
	}
	return teardownHoldSQL
}

// stopAge is how long this process has seen sessionID `stopping`, and whether it
// has. It starts no clock: the sweep does (sweepOverdueStops).
// shortcut: in memory, like stopInGrace; a restart restarts the clock. Agents
// reconnect after one, and that reap ends every `stopping` row first.
func (c *Coordinator) stopAge(sessionID string) (time.Duration, bool) {
	c.stopMu.Lock()
	at, ok := c.stopRequested[sessionID]
	c.stopMu.Unlock()
	return time.Since(at), ok
}

// stoppingRetryInterval is homeStoppingRetryAfterSeconds as a duration.
const stoppingRetryInterval = 2 * time.Second

// stoppingRetryAfter is the Retry-After for a refusal whose holder is `stopping`:
// the interval at which to ask again, or the whole seconds left until the sweep
// has ended the holder when that is fewer, rounded down, at least 1. "" names no
// holder. Not the time left itself: a client waits Retry-After out before it asks
// again, and most teardowns end in seconds.
func (c *Coordinator) stoppingRetryAfter(holder string) string {
	if c == nil || holder == "" {
		return ""
	}
	left := stoppingRetryInterval
	if age, seen := c.stopAge(holder); seen {
		left = min(left, teardownTimeout+teardownSweepInterval-age)
	}
	return strconv.Itoa(max(1, int(left/time.Second)))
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
// down, so the row is held until the host stops listing it or reports its end.
func (c *Coordinator) sweepOverdueStops(ctx context.Context) {
	ids, err := c.store.StoppingSessionIDs(ctx)
	if err != nil {
		c.log.Warn("teardown sweep: list stopping sessions failed", "err", err)
		return
	}
	for _, id := range ids {
		// A row this process did not see stop starts its clock here.
		c.noteStopRequested(id)
		if age, _ := c.stopAge(id); age < teardownTimeout {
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
	tx, err := s.pool.Begin(ctx)
	if err != nil {
		return Session{}, fmt.Errorf("end overdue stop: %w", err)
	}
	defer tx.Rollback(ctx) //nolint:errcheck
	sess, err := scanSession(tx.QueryRow(ctx, `
		UPDATE sessions SET state = 'stopped', state_detail = $2, ended_at = now(),
		    launch_progress = NULL, end_reason = COALESCE(end_reason, 'other'),
		    teardown_held = host_id IS NOT NULL,
		    adopter_stop_pending = adopter_stop_pending OR (`+adopterOwesProofSQL+`)
		WHERE id = $1::uuid AND state = 'stopping'
		RETURNING `+sessionCols, id, detailTeardownTimedOut))
	if err != nil {
		return sess, err
	}
	// Terminal in this transaction, so the library-drive folders it never bound are detached here.
	if err := detachUnboundFolders(ctx, tx, id); err != nil {
		return Session{}, err
	}
	if err := tx.Commit(ctx); err != nil {
		return Session{}, fmt.Errorf("end overdue stop: %w", err)
	}
	s.notifyWake(sess.ID)
	return sess, nil
}

// ReleaseTeardownHolds releases the host's held sessions that its heartbeat no
// longer lists, and returns their ids. A nil listed (unknown) releases none.
func (s *Store) ReleaseTeardownHolds(ctx context.Context, hostID string, listed []string) ([]string, error) {
	if listed == nil {
		return nil, nil
	}
	return s.releaseTeardownHolds(ctx, `NOT (id::text = ANY($2::text[]))`, hostID, listed)
}

// ReleaseTeardownHold releases the hold of the one session whose end its host
// reported itself.
func (s *Store) ReleaseTeardownHold(ctx context.Context, hostID, sessionID string) ([]string, error) {
	return s.releaseTeardownHolds(ctx, `id::text = $2`, hostID, sessionID)
}

// releaseTeardownHolds: `which` is a literal of this file over $2.
func (s *Store) releaseTeardownHolds(ctx context.Context, which, hostID string, arg any) ([]string, error) {
	if !isValidUUID(hostID) {
		return nil, nil
	}
	rows, err := s.pool.Query(ctx, `UPDATE sessions SET teardown_held = false
		WHERE host_id = $1::uuid AND teardown_held AND `+which+`
		RETURNING id::text`, hostID, arg)
	if err != nil {
		return nil, fmt.Errorf("release teardown holds: %w", err)
	}
	ids, err := pgx.CollectRows(rows, pgx.RowTo[string])
	if err != nil {
		return nil, fmt.Errorf("release teardown holds: %w", err)
	}
	return ids, nil
}

// teardownReleased logs each released hold and re-runs console auto-start, which
// the held home or GPU may have refused.
func (c *Coordinator) teardownReleased(hostID string, ids []string, err error) {
	if err != nil {
		c.log.Warn("release teardown holds failed", "host_id", hostID, "err", err)
		return
	}
	for _, id := range ids {
		c.log.Info("host finished a session that ended before it said so; its GPU and home are free",
			"host_id", hostID, "session_id", id)
	}
	// Not fireConsoleReeval: the row's end already ran it, and a second run
	// would record a user's stop again after the display had cleared it.
	if len(ids) > 0 && c.ConsoleRecheck != nil {
		go c.ConsoleRecheck(context.Background(), hostID)
	}
}

// logTeardownHolds names the held sessions when a launch is refused for capacity:
// a held GPU shows free slots, and nothing else in the log says why it took none.
// pinHost is the host the launch was pinned to, "" for none: then no hold is
// known to be the cause, and the line says only that they are in force.
func (c *Coordinator) logTeardownHolds(ctx context.Context, pinHost string) {
	msg := "launch refused for capacity on a host with a GPU held by a session that host has not finished ending"
	if pinHost == "" {
		msg = "launch refused for capacity; teardown holds in force"
	}
	for _, h := range c.teardownHoldsToLog(ctx, pinHost) {
		c.log.Warn(msg, "session_id", h.id, "host_id", h.host, "gpu_id", h.gpu, "held_s", h.heldSecs)
	}
}

type loggedHold struct {
	id, host, gpu string
	heldSecs      int
}

// teardownHoldsToLog is the holds on pinHost (every host for "") not returned in
// the last minute: a refused launch is retried every few seconds.
func (c *Coordinator) teardownHoldsToLog(ctx context.Context, pinHost string) []loggedHold {
	rows, err := c.store.pool.Query(ctx, `SELECT id::text, host_id::text, gpu_id::text,
		COALESCE(extract(epoch FROM now() - ended_at), 0)::int
		FROM sessions WHERE teardown_held AND host_id IS NOT NULL AND gpu_id IS NOT NULL
		  AND ($1::text = '' OR host_id::text = $1::text)`, pinHost)
	if err != nil {
		return nil
	}
	holds, err := pgx.CollectRows(rows, func(row pgx.CollectableRow) (loggedHold, error) {
		var h loggedHold
		err := row.Scan(&h.id, &h.host, &h.gpu, &h.heldSecs)
		return h, err
	})
	if err != nil {
		return nil
	}
	now := time.Now()
	c.stopMu.Lock()
	defer c.stopMu.Unlock()
	if c.holdLogged == nil {
		c.holdLogged = map[string]time.Time{}
	}
	maps.DeleteFunc(c.holdLogged, func(_ string, at time.Time) bool { return now.Sub(at) >= time.Minute })
	holds = slices.DeleteFunc(holds, func(h loggedHold) bool {
		_, recent := c.holdLogged[h.id]
		return recent
	})
	for _, h := range holds {
		c.holdLogged[h.id] = now
	}
	return holds
}
