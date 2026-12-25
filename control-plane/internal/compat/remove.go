package compat

import (
	"context"
	"errors"
	"fmt"
	"log/slog"
	"time"

	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/pgconn"

	"github.com/accreleus/quasar/control-plane/internal/audit"
)

var (
	// ErrNotDeletable: the conditional DELETE removed nothing (DELETE /v1/admin/compat-tools/{id}).
	ErrNotDeletable = errors.New("compat tool cannot be deleted")
	// ErrValve: Quasar installs no Valve build, so there is nothing to force-remove.
	ErrValve = errors.New("a Valve build is not installed by Quasar")
)

// liveHolder is true for a live session created at or before the tool's force_remove_pending_at
// that mounts the tool's Steam name (t is the compat_tools row, s a sessions row).
const liveHolder = `t.steam_name IS NOT NULL AND s.compat_tool_names @> ARRAY[t.steam_name]
	AND s.state NOT IN ('stopped','failed')`

// mayHold is liveHolder or a live session that mounts the tool only if an agent declined an
// adoption and built fresh, which no report says until the adopted runtime's cleanup proof
// (#1911): its own adoption, or that of the row it adopts, whose runtime it may have taken over.
// Such a session is waited on, never stopped: it may not mount the tool.
const mayHold = `t.steam_name IS NOT NULL AND s.state NOT IN ('stopped','failed') AND (
	s.compat_tool_names @> ARRAY[t.steam_name]
	OR (s.adopt_session_id IS NOT NULL AND s.compat_tool_names_sent @> ARRAY[t.steam_name])
	OR EXISTS (SELECT 1 FROM sessions k WHERE k.id = s.adopt_session_id AND k.adopt_session_id IS NOT NULL
	           AND k.compat_tool_names_sent @> ARRAY[t.steam_name]))`

// Delete is DELETE /v1/admin/compat-tools/{id}: a never-enabled GE row, or a stuck pin_conflict
// nothing uses, removed by one conditional statement after the row lock (control-api.md
// §Compatibility tools). A removed pin_conflict row is replaced by the shipped entry in the same
// transaction.
func (s *Store) Delete(ctx context.Context, actorID, id string) error {
	tx, err := s.pool.Begin(ctx)
	if err != nil {
		return err
	}
	defer tx.Rollback(ctx) //nolint:errcheck
	if err := tx.QueryRow(ctx, `SELECT 1 FROM compat_tools WHERE id = $1::uuid FOR UPDATE`, id).Scan(new(int)); errors.Is(err, pgx.ErrNoRows) {
		return ErrNotFound
	} else if err != nil {
		return err
	}
	var tag, sha string
	var wasPin bool
	err = tx.QueryRow(ctx, `
		DELETE FROM compat_tools t
		WHERE t.id = $1::uuid AND t.family = 'ge' AND NOT t.enabled AND (
		    (t.first_enabled_at IS NULL AND NOT t.recommended)
		 OR (t.pin_conflict
		     AND NOT EXISTS (SELECT 1 FROM compat_tool_mappings m WHERE m.tool_id = t.id)
		     AND NOT EXISTS (SELECT 1 FROM instance_settings i WHERE i.compat_tool_default_id = t.id)
		     AND NOT EXISTS (SELECT 1 FROM host_compat_tools h WHERE h.sha512 = t.asset_sha512)
		     AND NOT EXISTS (SELECT 1 FROM sessions s WHERE `+mayHold+`)))
		RETURNING t.tag, t.asset_sha512, t.pin_conflict`, id).Scan(&tag, &sha, &wasPin)
	var pgErr *pgconn.PgError
	switch {
	case errors.Is(err, pgx.ErrNoRows), errors.As(err, &pgErr) && pgErr.Code == "23503":
		return ErrNotDeletable
	case err != nil:
		return err
	}
	if wasPin {
		for _, r := range recommended {
			if r.Tag != tag {
				continue
			}
			if _, err := tx.Exec(ctx, `INSERT INTO compat_tools (family, source, tag, steam_name, display_name, recommended,
				asset_name, asset_size_bytes, asset_sha512) VALUES ('ge', 'recommended', $1, $2, $2, true, $3, $4, $5)
				ON CONFLICT DO NOTHING`, r.Tag, r.SteamName, r.Asset, r.SizeBytes, r.SHA512); err != nil {
				return fmt.Errorf("insert the shipped entry: %w", err)
			}
		}
	}
	if err := audit.RecordTx(ctx, tx, actorID, "compat_tool.delete", "compat_tool", id,
		map[string]any{"tag": tag, "sha512": sha, "host_ids": []string{}}); err != nil {
		return err
	}
	return tx.Commit(ctx)
}

// Removed is what an accepted force-remove changed.
type Removed struct {
	Tag, SHA512     *string
	MappingsCleared int
	DefaultCleared  bool
	SessionsStopped int
	StoppedIDs      []string // the sessions the first pass stopped
	HostIDs         []string
}

// ForceRemove is POST /v1/admin/compat-tools/{id}/force-remove. One transaction, in the lock order
// of control-api.md §Usable: instance_settings, the tool row, the mappings, then the parked
// sessions. The stop step runs after commit; a failure there is retried by StopHolders. The audit
// row commits with the removal and gains the stopped sessions after the stop step.
func (s *Store) ForceRemove(ctx context.Context, actorID, id string) (Removed, error) {
	var out Removed
	tx, err := s.pool.Begin(ctx)
	if err != nil {
		return out, err
	}
	defer tx.Rollback(ctx) //nolint:errcheck
	if _, err := tx.Exec(ctx, `INSERT INTO instance_settings (id) VALUES (true) ON CONFLICT DO NOTHING`); err != nil {
		return out, err
	}
	var def *string
	if err := tx.QueryRow(ctx, `SELECT compat_tool_default_id::text FROM instance_settings WHERE id = true FOR UPDATE`).Scan(&def); err != nil {
		return out, fmt.Errorf("lock instance settings: %w", err)
	}
	var family string
	err = tx.QueryRow(ctx, `SELECT family, tag, asset_sha512 FROM compat_tools WHERE id = $1::uuid FOR UPDATE`, id).
		Scan(&family, &out.Tag, &out.SHA512)
	if errors.Is(err, pgx.ErrNoRows) {
		return out, ErrNotFound
	}
	if err != nil {
		return out, err
	}
	if family != "ge" {
		return out, ErrValve
	}
	del, err := tx.Exec(ctx, `DELETE FROM compat_tool_mappings WHERE tool_id = $1::uuid`, id)
	if err != nil {
		return out, err
	}
	out.MappingsCleared = int(del.RowsAffected())
	if out.DefaultCleared = def != nil && *def == id; out.DefaultCleared {
		if _, err := tx.Exec(ctx, `UPDATE instance_settings SET compat_tool_default_id = NULL WHERE id = true`); err != nil {
			return out, err
		}
	}
	if _, err := tx.Exec(ctx, `UPDATE compat_tools SET enabled = false, name_conflict = false WHERE id = $1::uuid`, id); err != nil {
		return out, err
	}
	after, err := s.supersede(ctx, tx)
	if err != nil {
		return out, err
	}
	rows, err := tx.Query(ctx, `SELECT id::text FROM hosts ORDER BY id`)
	if err != nil {
		return out, err
	}
	if out.HostIDs, err = pgx.CollectRows(rows, pgx.RowTo[string]); err != nil {
		return out, err
	}
	details := map[string]any{"tag": out.Tag, "sha512": out.SHA512, "mappings_cleared": out.MappingsCleared,
		"default_cleared": out.DefaultCleared, "host_count": len(out.HostIDs)}
	audit.CapIDs(details, "host_ids", out.HostIDs)
	activityID, err := audit.RecordTxID(ctx, tx, actorID, "compat_tool.force_remove", "compat_tool", id, details)
	if err != nil {
		return out, err
	}
	// Last, so a session created before the mark is one a launch committed before this lock.
	if _, err := tx.Exec(ctx, `UPDATE compat_tools SET force_remove_pending_at = clock_timestamp() WHERE id = $1::uuid`, id); err != nil {
		return out, err
	}
	if err := tx.Commit(ctx); err != nil {
		return out, err
	}
	after()
	// The removal stands, so a client hanging up must not cut its stops off.
	ctx = context.WithoutCancel(ctx)
	outcome := map[string]any{"activity_id": activityID}
	if out.StoppedIDs, err = s.stopTool(ctx, id); err != nil {
		outcome["sessions_stop_failed"] = true
		slog.Warn("compat tools: force-remove stop step incomplete; it is retried", "tool_id", id, "err", err)
	}
	out.SessionsStopped = len(out.StoppedIDs)
	outcome["sessions_stopped"] = out.SessionsStopped
	audit.CapIDs(outcome, "stopped_session_ids", out.StoppedIDs)
	audit.RecordOutcome(ctx, s.pool, actorID, "compat_tool.sessions_stopped", "compat_tool", id, outcome)
	return out, nil
}

// stopTool ends the live sessions that mounted the tool before its mark, then clears the mark once
// none remain that hold it or may (mayHold). A session already stopping is waited on, not stopped
// again. It returns the ids it stopped.
func (s *Store) stopTool(ctx context.Context, id string) ([]string, error) {
	if s.Stopper == nil {
		return nil, errors.New("no session stopper wired")
	}
	rows, err := s.pool.Query(ctx, `SELECT s.id::text, s.state FROM sessions s
		JOIN compat_tools t ON t.id = $1::uuid AND t.force_remove_pending_at IS NOT NULL
		WHERE `+liveHolder+` AND s.created_at <= t.force_remove_pending_at`, id)
	if err != nil {
		return nil, err
	}
	type held struct{ id, state string }
	live, err := pgx.CollectRows(rows, func(r pgx.CollectableRow) (h held, err error) { return h, r.Scan(&h.id, &h.state) })
	if err != nil {
		return nil, err
	}
	var stopped []string
	var errs error
	for _, h := range live {
		if h.state == "stopping" {
			continue
		}
		if err := s.Stopper(ctx, h.id); err != nil {
			errs = errors.Join(errs, fmt.Errorf("stop session %s: %w", h.id, err))
			continue
		}
		stopped = append(stopped, h.id)
	}
	if errs != nil {
		return stopped, errs
	}
	_, err = s.pool.Exec(ctx, `UPDATE compat_tools t SET force_remove_pending_at = NULL
		WHERE t.id = $1::uuid AND t.force_remove_pending_at IS NOT NULL
		  AND NOT EXISTS (SELECT 1 FROM sessions s WHERE `+mayHold+` AND s.created_at <= t.force_remove_pending_at)`, id)
	return stopped, err
}

// stuckAfter is how long a force-remove may stay pending before the stop loop warns about it.
const stuckAfter = 10 * time.Minute

// StopHolders re-runs the stop step for every tool with a force-remove pending, and warns about
// one that has been pending longer than stuckAfter.
func (s *Store) StopHolders(ctx context.Context) error {
	rows, err := s.pool.Query(ctx, `SELECT id::text, now() - force_remove_pending_at > $1::interval
		FROM compat_tools WHERE force_remove_pending_at IS NOT NULL`, stuckAfter.String())
	if err != nil {
		return err
	}
	type pending struct {
		id      string
		overdue bool
	}
	tools, err := pgx.CollectRows(rows, func(r pgx.CollectableRow) (p pending, err error) { return p, r.Scan(&p.id, &p.overdue) })
	if err != nil {
		return err
	}
	var errs error
	for _, t := range tools {
		if _, err := s.stopTool(ctx, t.id); err != nil {
			errs = errors.Join(errs, err)
		}
		if t.overdue {
			s.warnStuck(ctx, t.id)
		}
	}
	return errs
}

// warnStuck logs the holders a force-remove still waits on, so an unbounded retry is not silent.
func (s *Store) warnStuck(ctx context.Context, id string) {
	var n int
	var oldest *string
	if err := s.pool.QueryRow(ctx, `SELECT count(*), (array_agg(s.id::text ORDER BY s.created_at))[1]
		FROM sessions s JOIN compat_tools t ON t.id = $1::uuid
		WHERE `+mayHold+` AND s.created_at <= t.force_remove_pending_at`, id).Scan(&n, &oldest); err != nil || n == 0 {
		return
	}
	slog.Warn("compat tools: a force-remove has waited over "+stuckAfter.String()+" for sessions to end",
		"tool_id", id, "holders", n, "oldest_holder", *oldest)
}

// RunStopLoop retries the stop step at startup and every interval until ctx ends, so a crash
// between the force-remove commit and the stops loses nothing.
func (s *Store) RunStopLoop(ctx context.Context, every time.Duration) {
	t := time.NewTicker(every)
	defer t.Stop()
	for {
		if err := s.StopHolders(ctx); err != nil {
			slog.Warn("compat tools: force-remove stop step failed", "err", err)
		}
		select {
		case <-ctx.Done():
			return
		case <-t.C:
		}
	}
}
