// Package audit is the append-only admin activity log (admin_activity).
//
// Which call to use depends on the change being recorded:
//
//   - Access (a role, a disabled account, an entitlement), credentials (invite,
//     enrollment token, device sign-in or pairing, stored secret) and deletes
//     (including an accepted order to delete later) use RecordTx, in the
//     transaction that makes the change, inside the store function that owns it.
//     A failed audit insert fails the change: the row is often the only trace of
//     who did it, or of what was there. Clearing the admin home layout is a delete;
//     setting it is recorded the same way, because one function does both.
//   - Everything else (settings, starts, retries, reports) uses TryRecord after the
//     change: the state it describes can still be read back.
//   - An effect outside the database (an agent command, a file) never runs inside
//     the transaction. One that starts from a commit is ordered by that commit's row,
//     and what it achieved is a second row (RecordOutcome) naming the first one's id.
//     One that has already happened when the control plane hears of it is recorded at
//     once, its loss logged in full: platform.remove.host, storage.gc.confirm.
//     image.cleanup.removed uses RecordTx instead: a lost row withholds the ack, and the
//     host reports it again.
//   - The order behind every storage.gc.confirm has its own row (the home's, user's,
//     app's or host's delete), with one exception: the sweep of expired development
//     accounts (auth.ReapEphemeral) records nothing, since nobody ordered it.
//
// Rows are only ever inserted: no statement updates or deletes one.
package audit

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"log/slog"
	"strings"
	"time"

	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/pgxpool"
)

type Store struct{ pool *pgxpool.Pool }

func NewStore(pool *pgxpool.Pool) *Store { return &Store{pool: pool} }

type Item struct {
	ID          int64           `json:"id"`
	ActorUserID *string         `json:"actor_user_id"`
	Action      string          `json:"action"`
	TargetType  string          `json:"target_type"`
	TargetID    *string         `json:"target_id"`
	Details     json.RawMessage `json:"details"`
	CreatedAt   time.Time       `json:"created_at"`
	// ActorUsername is joined at read time, never stored: this table is
	// append-only, so a rename must show the current name. Nil when the actor row
	// is gone (no FK, deliberately) or the event had no actor.
	ActorUsername *string `json:"actor_username"`
	// Severity is derived from Action (severity.go), never stored.
	Severity string `json:"severity"`
	// Names maps every id this row references - its target, plus the
	// allowlisted ids inside Details - to that entity's display name. Resolved
	// at read time (names.go) and never stored, for the same reason
	// ActorUsername is; falls back to the name the emitter stamped into Details
	// when the entity has since been hard-deleted. Always non-nil, so a client
	// can index it without a guard; an id with no resolvable name is simply
	// absent.
	Names map[string]string `json:"names"`
}

// Recorder is the write seam handlers take. Named form of the anonymous
// interface the older handlers declare inline; both are *Store.
type Recorder interface {
	Record(ctx context.Context, actorUserID, action, targetType, targetID string, details map[string]any) error
}

// TryRecord records one row through rec and SWALLOWS a failure, logging it. Not for
// an access, credential or delete write (package doc). A nil rec is a no-op, which
// is what makes the auditor optional at construction. Named for that swallow — a
// caller that needs the error calls Record directly.
func TryRecord(ctx context.Context, rec Recorder, actor, action, targetType, targetID string, details map[string]any) {
	if rec == nil {
		return
	}
	if err := rec.Record(ctx, actor, action, targetType, targetID, details); err != nil {
		slog.Warn("record admin activity failed", "action", action, "err", err)
	}
}

// ListFilter narrows GET /v1/admin/activity. Every field zero is the
// unfiltered feed. semantics: control-api.md §UI v3 console
type ListFilter struct {
	Action      string     // prefix match
	ActorUserID string     // exact
	TargetType  string     // exact
	Since       *time.Time // created_at >=
	Q           string     // case-insensitive substring over action/target_id/actor username
}

// escapeLike neutralizes LIKE wildcards in operator input, so a literal `_`
// matches a literal `_`. Paired with ESCAPE '\' in every predicate below.
func escapeLike(v string) string {
	r := strings.NewReplacer(`\`, `\\`, "%", `\%`, "_", `\_`)
	return r.Replace(v)
}

// nilIfEmpty maps "" to a NULL parameter, which is how each predicate below
// turns itself off.
func nilIfEmpty(v string) *string {
	if v == "" {
		return nil
	}
	return &v
}

// maxDetailBytes mirrors migration 0028's
// CHECK (octet_length(details::text) <= 4096).
const maxDetailBytes = 4096

// renderedSize conservatively estimates what Postgres will measure. The CHECK
// counts `details::text` — jsonb's OWN rendering, not the bytes we send — and
// that rendering inserts a space after every `:` and every `,`, so a payload
// that fits here can still violate the constraint and turn an audit write into
// a 500 on the operation it was describing. Counting those two characters over
// the whole marshalled blob OVERCOUNTS (it also counts ones inside strings),
// which is the direction to be wrong in: shrinkToFit cuts a little early rather
// than let the database reject at insert time.
func renderedSize(marshalled []byte) int {
	return len(marshalled) +
		bytes.Count(marshalled, []byte{':'}) +
		bytes.Count(marshalled, []byte{','})
}

// Record appends one bounded, non-secret administrative action. Callers pass
// allowlisted details, never request bodies or credentials.
func (s *Store) Record(ctx context.Context, actorUserID, action, targetType, targetID string, details map[string]any) error {
	if s == nil || s.pool == nil {
		return nil
	}
	b, err := boundedDetails(details)
	if err != nil {
		return err
	}
	if _, err := s.pool.Exec(ctx, insertActivitySQL,
		actorUserID, action, targetType, TruncateBytes(targetID, maxTargetIDLen), b); err != nil {
		return fmt.Errorf("insert audit event: %w", err)
	}
	return nil
}

// RecordTx is Record inside a caller-owned transaction: a rolled-back change
// leaves no row, and a committed one always has one. The package doc says which
// writes must use it.
func RecordTx(ctx context.Context, tx pgx.Tx, actorUserID, action, targetType, targetID string, details map[string]any) error {
	_, err := RecordTxID(ctx, tx, actorUserID, action, targetType, targetID, details)
	return err
}

// RecordTxID is RecordTx for a change whose outcome is known only later: it
// returns the row's id, for the outcome's row to name as activity_id.
func RecordTxID(ctx context.Context, tx pgx.Tx, actorUserID, action, targetType, targetID string, details map[string]any) (int64, error) {
	b, err := boundedDetails(details)
	if err != nil {
		return 0, err
	}
	sp, err := tx.Begin(ctx)
	if err != nil {
		return 0, fmt.Errorf("begin audit savepoint: %w", err)
	}
	defer sp.Rollback(ctx) //nolint:errcheck
	var id int64
	if err := sp.QueryRow(ctx, insertActivitySQL+` RETURNING id`,
		actorUserID, action, targetType, TruncateBytes(targetID, maxTargetIDLen), b).Scan(&id); err != nil {
		slog.Warn("admin activity refused; its change stands", "action", action, "target_id", targetID, "err", err)
		return 0, nil
	}
	return id, sp.Commit(ctx)
}

// SetDetails rewrites a row's details.
func (s *Store) SetDetails(ctx context.Context, id int64, details []byte) error {
	_, err := s.pool.Exec(ctx, `UPDATE admin_activity SET details = $2::jsonb WHERE id = $1`, id, details)
	return err
}

// RecordOutcome records what a committed change, or a host, has already done.
// Nothing can take that back, so a client hanging up does not cost the row and a
// lost row leaves its facts in the log.
func RecordOutcome(ctx context.Context, pool *pgxpool.Pool, actorUserID, action, targetType, targetID string, details map[string]any) {
	_ = NewStore(pool).Record(context.WithoutCancel(ctx), actorUserID, action, targetType, targetID, details)
}

// maxTargetIDLen mirrors migration 0028's CHECK (length(target_id) <= 200). A
// profile id has no bound of its own, and an over-long one must not make its row
// impossible to delete.
const maxTargetIDLen = 200

const insertActivitySQL = `
	INSERT INTO admin_activity (actor_user_id, action, target_type, target_id, details)
	VALUES (NULLIF($1, '')::uuid, $2, $3, NULLIF($4, ''), $5::jsonb)
`

// boundedDetails marshals and bounds details, shared by Record and RecordTx.
//
// Two things used to lose a row here, and neither can now:
//
//   - A NUL byte, which Postgres' jsonb refuses whatever the row weighs, is
//     replaced before anything is measured (sanitizeDetails, #1209 A3).
//   - An oversized row is NOT refused: it is written cut down by shrinkToFit and
//     marked details_truncated. Refusing it meant TryRecord only logged the
//     loss, so the operation happened with no audit row at all (#1209).
func boundedDetails(details map[string]any) ([]byte, error) {
	if details == nil {
		details = map[string]any{}
	}
	details, _ = sanitizeDetails(details)
	b, err := json.Marshal(details)
	if err != nil {
		return nil, fmt.Errorf("marshal audit details: %w", err)
	}
	if renderedSize(b) <= maxDetailBytes {
		return b, nil
	}
	return shrinkToFit(details)
}

func (s *Store) List(ctx context.Context, cursor int64, limit int, f ListFilter) ([]Item, *int64, error) {
	if limit < 1 || limit > 100 {
		limit = 50
	}
	var action, q *string
	if f.Action != "" {
		v := escapeLike(f.Action) + "%"
		action = &v
	}
	if f.Q != "" {
		v := "%" + escapeLike(f.Q) + "%"
		q = &v
	}
	// The username join is also what ?q= searches, so it must be a LEFT JOIN:
	// an inner one would drop every row whose actor is gone or absent.
	rows, err := s.pool.Query(ctx, `
		SELECT a.id, a.actor_user_id::text, a.action, a.target_type, a.target_id,
		       a.details, a.created_at, u.username
		FROM admin_activity a
		LEFT JOIN users u ON u.id = a.actor_user_id
		WHERE ($1::bigint = 0 OR a.id < $1)
		  AND ($3::text IS NULL OR a.action LIKE $3 ESCAPE '\')
		  AND ($4::uuid IS NULL OR a.actor_user_id = $4::uuid)
		  AND ($5::text IS NULL OR a.target_type = $5)
		  AND ($6::timestamptz IS NULL OR a.created_at >= $6)
		  AND ($7::text IS NULL OR a.action ILIKE $7 ESCAPE '\'
		                        OR a.target_id ILIKE $7 ESCAPE '\'
		                        OR u.username ILIKE $7 ESCAPE '\')
		ORDER BY a.id DESC LIMIT $2
	`, cursor, limit+1, action, nilIfEmpty(f.ActorUserID), nilIfEmpty(f.TargetType), f.Since, q)
	if err != nil {
		return nil, nil, fmt.Errorf("list audit events: %w", err)
	}
	defer rows.Close()
	items := make([]Item, 0, limit)
	for rows.Next() {
		var item Item
		if err := rows.Scan(&item.ID, &item.ActorUserID, &item.Action, &item.TargetType,
			&item.TargetID, &item.Details, &item.CreatedAt, &item.ActorUsername); err != nil {
			return nil, nil, err
		}
		item.Severity = Severity(item.Action)
		items = append(items, item)
	}
	if err := rows.Err(); err != nil {
		return nil, nil, err
	}
	var next *int64
	if len(items) > limit {
		n := items[limit-1].ID
		next = &n
		items = items[:limit]
	}
	s.nameItems(ctx, items)
	return items, next, nil
}

// nameItems fills every row's Names. Trimming to the page FIRST matters: the
// over-fetched cursor probe row is discarded, so it must not cost a lookup.
//
// A resolution failure is SWALLOWED, logged, and leaves Names empty: a name is
// a convenience beside an id that is already on the row, and the audit log
// failing to render is a far worse outcome than rendering without names.
func (s *Store) nameItems(ctx context.Context, items []Item) {
	refs := collectRefs(items)
	var resolved map[ref]string
	if len(refs) > 0 {
		var err error
		if resolved, err = s.resolveNames(ctx, refs); err != nil {
			slog.Warn("resolve audit names failed", "err", err, "refs", len(refs))
			resolved = nil
		}
	}
	attachNames(items, resolved)
}
