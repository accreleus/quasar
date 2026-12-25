package librarydrive

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"

	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/pgconn"
)

// driveLock is the drive lock's pg_advisory_xact_lock key ("qld"). Twin: auth libraryDriveAdvisoryLock.
const driveLock int64 = 0x71_6c64

// Querier is a pool or a transaction.
type Querier interface {
	Exec(ctx context.Context, sql string, args ...any) (pgconn.CommandTag, error)
	Query(ctx context.Context, sql string, args ...any) (pgx.Rows, error)
	QueryRow(ctx context.Context, sql string, args ...any) pgx.Row
}

// ErrMountOverlapsRoot: a declared mount source overlaps a reserved root (409 conflict).
var ErrMountOverlapsRoot = errors.New("a mount source is equal to, under or containing a library drive root")

// Lock takes the drive lock for the transaction: every drive write, every write of `mounts`
// on an app or a runtime preset, and every app, host and user delete (auth.deleteUser takes
// it by key). It comes after any provider-app lock and before every other lock (lock order:
// crud deleteHost); a scheduling transaction never takes it.
func Lock(ctx context.Context, tx Querier) error {
	if _, err := tx.Exec(ctx, `SELECT pg_advisory_xact_lock($1)`, driveLock); err != nil {
		return fmt.Errorf("take the drive lock: %w", err)
	}
	return nil
}

// GuardMounts takes the drive lock and refuses a mounts write whose source overlaps a
// reserved root of any host, retired roots included: a declared mount is tied to no host.
func GuardMounts(ctx context.Context, tx Querier, mounts []string) error {
	if err := Lock(ctx, tx); err != nil {
		return err
	}
	sources := MountSources(mounts)
	if len(sources) == 0 {
		return nil
	}
	roots, err := scanStrings(tx.Query(ctx, `SELECT DISTINCT host_path FROM library_drives`))
	if err != nil {
		return fmt.Errorf("read reserved roots: %w", err)
	}
	for _, root := range roots {
		for _, src := range sources {
			if Overlaps(src, root) {
				return ErrMountOverlapsRoot
			}
		}
	}
	return nil
}

// GuardSpecMounts is GuardMounts for a runtime_spec being written.
func GuardSpecMounts(ctx context.Context, tx Querier, spec json.RawMessage) error {
	return GuardMounts(ctx, tx, SpecMounts(spec))
}

// RetireForApp retires the drives of an app that is being deleted, so their roots stay
// reserved, and returns their ids. The caller holds the drive lock and the app lock. One
// update per row, and app_id is cleared here: left to the FK's SET NULL, the second update
// would take the row's host after the row (lock order: crud deleteHost).
func RetireForApp(ctx context.Context, tx Querier, appID string) ([]string, error) {
	ids, err := scanStrings(tx.Query(ctx, `UPDATE library_drives
		SET retired_at = COALESCE(retired_at, now()), app_id = NULL
		WHERE app_id = $1::uuid RETURNING id::text`, appID))
	if err != nil {
		return nil, fmt.Errorf("retire library drives: %w", err)
	}
	if _, err := tx.Exec(ctx, `DELETE FROM library_drive_assignments WHERE drive_id = ANY($1::uuid[])`, ids); err != nil {
		return nil, fmt.Errorf("delete drive assignments: %w", err)
	}
	return ids, nil
}

func scanStrings(rows pgx.Rows, err error) ([]string, error) {
	if err != nil {
		return nil, err
	}
	return pgx.CollectRows(rows, pgx.RowTo[string])
}
