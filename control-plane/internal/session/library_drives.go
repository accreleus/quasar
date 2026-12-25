// library_drives.go is the session half of library drives (accreleus/quasar#1831;
// control-api.md §Library drives). The scheduled set on sessions.library_drives is written
// once, by the transaction that schedules the row, and is the authority from then on.
package session

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"path"
	"slices"
	"time"

	"github.com/jackc/pgx/v5"

	"github.com/accreleus/quasar/control-plane/internal/agentws"
	"github.com/accreleus/quasar/control-plane/internal/librarydrive"
)

// The two drive failure codes (schema.md sessions.failure_code). Unsupported is the control
// plane's alone; unavailable is accepted from an agent only under transitionCore's rule.
const (
	failureDriveUnsupported = "library_drive_unsupported"
	failureDriveUnavailable = "library_drive_unavailable"

	driveUnsupportedText = "This host's agent does not support library drives."
	driveUnreadableText  = "A library drive is not available."
	hostStateUnreadText  = "The host's state could not be read. Try again."

	// noticeDriveNotUsed is the launch 201's notice message for code library_drive_not_used.
	noticeDriveNotUsed = "A library drive is not used in this app"
)

// driveReasons is agent-api.md §session_assign, library_drives, "The failure".
var driveReasons = []string{
	"invalid", "overlaps_host_root", "overlaps_mount", "not_allowed", "identity", "root_unsafe",
	"marker_missing", "root_in_use", "folder_exists", "folder_missing", "folder_unsafe",
	"folder_failed", "helper_failed", "bind_failed", "bind_unverified", "changed",
}

func isDriveFailureCode(code *string) bool {
	return code != nil && (*code == failureDriveUnsupported || *code == failureDriveUnavailable)
}

// decodeDriveSet reads sessions.library_drives back whole or not at all: a session is never
// sent fewer drives than were recorded. NULL is the empty set.
func decodeDriveSet(raw []byte) ([]agentws.LibraryDriveBind, error) {
	if len(raw) == 0 || bytes.Equal(raw, []byte("null")) {
		return nil, nil
	}
	var set []agentws.LibraryDriveBind
	if err := json.Unmarshal(raw, &set); err != nil {
		return nil, fmt.Errorf("decode scheduled library drives: %w", err)
	}
	if len(set) == 0 || len(set) > 4 {
		return nil, errors.New("scheduled library drives: not 1 to 4 entries")
	}
	for _, d := range set {
		if !isValidUUID(d.ID) || !isValidUUID(d.Folder) || d.HostPath == "" || d.ContainerPath == "" {
			return nil, errors.New("scheduled library drives: an incomplete descriptor")
		}
	}
	return set, nil
}

// driveFailureText is the public text of an accepted library_drive_unavailable. Only the id
// and the reason word are taken from the agent, and only when they check out.
func driveFailureText(set []agentws.LibraryDriveBind, payload json.RawMessage) string {
	var p struct {
		ID     string `json:"id"`
		Reason string `json:"reason"`
	}
	if json.Unmarshal(payload, &p) != nil || !slices.Contains(driveReasons, p.Reason) ||
		!slices.ContainsFunc(set, func(d agentws.LibraryDriveBind) bool { return d.ID == p.ID }) {
		return driveUnreadableText
	}
	return fmt.Sprintf("Library drive %s is not available (%s).", p.ID, p.Reason)
}

// recordDriveRefused puts the reserved name an agent refused in the activity log, for the two
// reasons that carry one. On its own goroutine: the session's terminal event is held until the
// report is handled and must not wait for this. A path that is not a string is no path.
func (c *Coordinator) recordDriveRefused(hostID, sessionID string, payload json.RawMessage) {
	var p struct {
		Path   string `json:"path"`
		Reason string `json:"reason"`
	}
	if json.Unmarshal(payload, &p) != nil || p.Path == "" || (p.Reason != "overlaps_host_root" && p.Reason != "root_in_use") {
		return
	}
	go func() {
		ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
		defer cancel()
		if err := librarydrive.RecordRefused(ctx, c.store.pool, hostID, sessionID, p.Path, p.Reason); err != nil {
			c.log.Error("library drive refusal not recorded", "session_id", sessionID, "path", p.Path, "reason", p.Reason, "err", err)
		}
	}()
}

func (p CreateParams) driveCarry(hostID string) librarydrive.Carry {
	return librarydrive.Carry{UserID: p.UserID, HostID: hostID, AppID: p.AppID, HomeAppID: p.homeAppID(), SharedAppID: p.SharedHomeAppID}
}

// driveSupported is the in-memory drive support of a host's current connection; false until
// a coordinator wires its dispatcher.
func (s *Store) driveSupported(hostID string) bool {
	fn := s.drivesSupported.Load()
	return fn != nil && (*fn)(hostID)
}

// driveBlockedHosts are the hosts that hold a reserved root while their connection does not
// support drives: no session is scheduled there, because that agent protects no root.
func (s *Store) driveBlockedHosts(ctx context.Context, q librarydrive.Querier) ([]string, error) {
	hosts, err := librarydrive.HostsWithRoots(ctx, q)
	if err != nil {
		return nil, fmt.Errorf("read hosts with library drive roots: %w", err)
	}
	return slices.DeleteFunc(hosts, s.driveSupported), nil
}

// scheduleDrives runs in the scheduling transaction once the host row is locked and the
// shared home is decided. It returns the scheduled set as the JSONB to store (nil for none,
// never []), the mount sources known now, and the drives left out under carry rule 5 or 6.
// blocked: a root was declared on this host after the candidate pick and its connection does
// not support drives; the caller retries.
func (s *Store) scheduleDrives(ctx context.Context, tx pgx.Tx, p CreateParams, hostID string) (set []byte, sources []string, skipped []librarydrive.Skipped, blocked bool, err error) {
	roots, err := librarydrive.ReservedRoots(ctx, tx, hostID)
	if err != nil {
		return nil, nil, nil, false, fmt.Errorf("read reserved roots: %w", err)
	}
	if len(roots) > 0 && !s.driveSupported(hostID) {
		return nil, nil, nil, true, nil
	}
	// The dispatched spec was read before this transaction; the declared mounts are read
	// again under the host lock, and both are recorded so the record covers the command.
	declared, err := librarydrive.DeclaredSources(ctx, tx, p.AppID)
	if err != nil {
		return nil, nil, nil, false, err
	}
	sources = mergeSources(declared, librarydrive.MountSources(p.AppMounts))
	if len(roots) == 0 {
		return nil, sources, nil, false, nil
	}
	if p.claim != nil {
		// A claim copies the adopted runtime's set (adoptRuntime); only the notice is decided here.
		skipped, err = librarydrive.WouldSkip(ctx, tx, p.driveCarry(hostID))
		return nil, sources, skipped, false, err
	}
	drives, skipped, err := librarydrive.Schedule(ctx, tx, p.driveCarry(hostID))
	if err != nil || len(drives) == 0 {
		return nil, sources, skipped, false, err
	}
	set, err = json.Marshal(drives)
	return set, sources, skipped, false, err
}

func mergeSources(a, b []string) []string {
	out := append(slices.Clone(a), b...)
	slices.Sort(out)
	out = slices.Compact(out)
	if out == nil {
		out = []string{}
	}
	return out
}

// mountSourcesPlus is the SQL for sessions.mount_sources column col extended by the array add.
// NULL (unknown, overlapping every path) must stay NULL, and in Postgres NULL || array is the
// array. guarded by TestAnUnknownMountRecordStaysUnknown
func mountSourcesPlus(col, add string) string {
	return "CASE WHEN " + col + " IS NULL THEN NULL ELSE ARRAY(SELECT DISTINCT u FROM unnest(" + col + " || " + add + ") u ORDER BY u) END"
}

// appendMountSources extends sessions.mount_sources before a command carrying those sources is
// enqueued. A transaction that already updated the row folds mountSourcesPlus into that update
// instead: a second update takes the row's host (lock order: crud deleteHost).
func appendMountSources(ctx context.Context, q librarydrive.Querier, sessionID string, sources []string) error {
	if len(sources) == 0 {
		return nil
	}
	_, err := q.Exec(ctx, `UPDATE sessions SET mount_sources = `+mountSourcesPlus("mount_sources", "$2::text[]")+`
		WHERE id = $1::uuid AND mount_sources IS NOT NULL AND NOT mount_sources @> $2::text[]`, sessionID, sources)
	if err != nil {
		return fmt.Errorf("record mount sources: %w", err)
	}
	return nil
}

// foldersOfSQL locks, in folder order (lock order: crud deleteHost), the folder rows the
// sessions in $1 carry that match cond; %s is a condition on session s, set entry e and row f.
const foldersOfSQL = `WITH t AS (
		SELECT f.folder FROM library_drive_folders f
		WHERE %s AND f.folder IN (
			SELECT (e->>'folder')::uuid FROM sessions s, jsonb_array_elements(s.library_drives) e
			WHERE s.id = ANY($1::uuid[]) AND %s)
		ORDER BY f.folder FOR UPDATE)
	UPDATE library_drive_folders f SET %s FROM t WHERE f.folder = t.folder`

// markFoldersBound stamps bound_at in the transaction that stores a session's first running.
func markFoldersBound(ctx context.Context, tx pgx.Tx, sessionID string) error {
	_, err := tx.Exec(ctx, fmt.Sprintf(foldersOfSQL, "f.bound_at IS NULL", "true", "bound_at = now()"), []string{sessionID})
	if err != nil {
		return fmt.Errorf("mark library drive folders bound: %w", err)
	}
	return nil
}

// detachUnboundFolders runs in the transaction that makes sessions terminal: a folder sent
// with created false that never reached running may or may not exist on the host, so its
// record is detached and never scheduled again. managed_home_id is the durable sign that an
// assign was handed to a connection: the dispatch bind sets it before the first send.
func detachUnboundFolders(ctx context.Context, q librarydrive.Querier, sessionIDs ...string) error {
	if len(sessionIDs) == 0 {
		return nil
	}
	_, err := q.Exec(ctx, fmt.Sprintf(foldersOfSQL, "f.bound_at IS NULL AND f.detached_at IS NULL",
		"s.managed_home_id IS NOT NULL AND s.state IN ('stopped','failed') AND e->>'created' = 'false'",
		"detached_at = now()"), sessionIDs)
	if err != nil {
		return fmt.Errorf("detach unbound library drive folders: %w", err)
	}
	return nil
}

// hostRoots reports a reserved root on the host. Fail-closed: a list that cannot be read
// answers true with the error. It is an early refusal only, before anything is held for the
// command: what a connection is sent is decided by sendAppCommand.
func (s *Store) hostRoots(ctx context.Context, hostID string) (bool, error) {
	roots, err := librarydrive.ReservedRoots(ctx, s.pool, hostID)
	return err != nil || len(roots) > 0, err
}

func (s *Store) hostHasRoots(ctx context.Context, hostID string) bool {
	has, _ := s.hostRoots(ctx, hostID)
	return has
}

// driveWithheldText is the public text for a withheld command. A session with no drive on a
// host whose roots could not be read is not told about drives the host may not have.
func driveWithheldText(set []agentws.LibraryDriveBind, rootsErr error) string {
	if len(set) == 0 && rootsErr != nil {
		return hostStateUnreadText
	}
	return driveUnsupportedText
}

// driveWithheldCode is the failure_code of a session that waited for a command its host's
// connection cannot be sent: a drive code only when it carries a drive.
func driveWithheldCode(set []agentws.LibraryDriveBind) string {
	if len(set) > 0 {
		return failureDriveUnsupported
	}
	return ""
}

// driveSet reads a session's scheduled set. It is immutable, so a plain read is exact.
func (s *Store) driveSet(ctx context.Context, sessionID string) ([]agentws.LibraryDriveBind, error) {
	var raw []byte
	if err := s.pool.QueryRow(ctx, `SELECT library_drives FROM sessions WHERE id = $1::uuid`, sessionID).Scan(&raw); err != nil {
		return nil, fmt.Errorf("read scheduled library drives: %w", err)
	}
	return decodeDriveSet(raw)
}

// errDriveCommandWithheld: the host has a reserved root and the connection does not support
// drives, so no command that builds an app container is sent on it.
var errDriveCommandWithheld = errors.New("the agent connection does not support library drives")

// errReservedRootsUnread: the host's reserved roots could not be read, so the command is not
// sent (fail-closed).
var errReservedRootsUnread = errors.New("the host's reserved roots could not be read")

// sendAppCommand's database work runs under the host's lifecycle gate, which acks for the host's
// other sessions wait behind: rootsReadTimeout bounds its read, releaseTimeout its rollback.
const (
	rootsReadTimeout = 3 * time.Second
	releaseTimeout   = 5 * time.Second
)

// orderedEpoch is a command epoch with an ordered queue; every agentws.Registry epoch is one.
type orderedEpoch interface {
	SupportsLibraryDrives() bool
	SendWithAckOrdered(ctx context.Context, id string, build func() (any, func(), error)) (agentws.AckResult, bool, error)
}

// drivesEpoch: the epoch is sent reserved_roots and library_drives.
func drivesEpoch(epoch agentws.HomeCommandEpoch) bool {
	e, ok := epoch.(orderedEpoch)
	return ok && e.SupportsLibraryDrives()
}

// sendAppCommand is the one way session_assign, session_start and session_swap_app enter a
// connection's queue (control-api.md §Library drives, "Reserved roots"). Under the host's
// lifecycle gate it takes a key share on the host row, which a drive POST takes FOR UPDATE, reads
// the host's reserved roots and builds the command; the key share is kept until the frame is
// queued. A connection that supports drives is so sent the lists in the order they were read.
// One that does not is sent the command only while the host has no reserved root, and that
// still holds when the frame enters the queue: errDriveCommandWithheld otherwise, with nothing
// queued. Lock order (crud deleteHost): the gate, then the host row; both are released before
// the ack wait. The caller holds no database lock, is on no agent callback, and passes a ctx
// with a deadline: the host's callbacks wait while this one reads.
// guarded by TestCheckedMeansSent
func (s *Store) sendAppCommand(ctx context.Context, epoch agentws.HomeCommandEpoch, hostID, id string, build func(roots []string, drives bool) any) (agentws.AckResult, bool, error) {
	ordered, ok := epoch.(orderedEpoch)
	if !ok {
		// shortcut: an epoch with no ordered queue is checked, not ordered; only test doubles
		// have none. Give a new production epoch SendWithAckOrdered.
		roots, err := librarydrive.ReservedRoots(ctx, s.pool, hostID)
		if err != nil {
			return agentws.AckResult{}, false, fmt.Errorf("%w: %w", errReservedRootsUnread, err)
		}
		if len(roots) > 0 {
			return agentws.AckResult{}, false, errDriveCommandWithheld
		}
		return epoch.SendWithAck(ctx, id, build(nil, false))
	}
	drives := ordered.SupportsLibraryDrives()
	return ordered.SendWithAckOrdered(ctx, id, func() (any, func(), error) {
		ctx, cancel := context.WithTimeout(ctx, rootsReadTimeout)
		defer cancel()
		tx, err := s.pool.Begin(ctx)
		if err != nil {
			return nil, nil, fmt.Errorf("%w: %w", errReservedRootsUnread, err)
		}
		release := func() {
			rctx, done := context.WithTimeout(context.WithoutCancel(ctx), releaseTimeout)
			defer done()
			_ = tx.Rollback(rctx)
		}
		var locked string
		var roots []string
		err = tx.QueryRow(ctx, `SELECT id::text FROM hosts WHERE id = $1::uuid FOR KEY SHARE`, hostID).Scan(&locked)
		if err == nil {
			roots, err = librarydrive.ReservedRoots(ctx, tx, hostID)
		}
		if err != nil {
			release()
			return nil, nil, fmt.Errorf("%w: %w", errReservedRootsUnread, err)
		}
		if len(roots) > 0 && !drives {
			release()
			return nil, nil, errDriveCommandWithheld
		}
		return build(roots, drives), release, nil
	})
}

// swapDrives is the drive half of swap admission (control-api.md §Library drives, "Swaps").
// It runs in the guard transaction once the target's sharing is decided and takes no lock: the
// guard holds a key share on the host row, taken before the session row, while this reads the
// target's mounts. It returns their sources, which the guard records in its one update of the
// session row (mountSourcesPlus). A refusal is ErrSessionNotSwappable and rolls the guard
// back, so nothing it claimed is kept.
func swapDrives(ctx context.Context, tx pgx.Tx, sessionID, hostID string, app LaunchApp, sharedApp string) ([]string, error) {
	var raw []byte
	var userID, curHome string
	var curShared *string
	var curSteam bool
	err := tx.QueryRow(ctx, `SELECT s.library_drives, s.user_id::text, COALESCE(a.parent_app_id, a.id)::text,
			s.shared_home_app_id::text, COALESCE(p.library_provider, a.library_provider, '') = 'steam'
		FROM sessions s JOIN apps a ON a.id = s.app_id LEFT JOIN apps p ON p.id = a.parent_app_id
		WHERE s.id = $1::uuid`, sessionID).Scan(&raw, &userID, &curHome, &curShared, &curSteam)
	if err != nil {
		return nil, fmt.Errorf("read swap session drives: %w", err)
	}
	set, err := decodeDriveSet(raw)
	if err != nil {
		return nil, ErrSessionNotSwappable
	}
	declared, err := librarydrive.DeclaredSources(ctx, tx, app.ID)
	if err != nil {
		return nil, err
	}
	mounts := librarydrive.SpecMounts(app.RuntimeSpec)
	sources := mergeSources(declared, librarydrive.MountSources(mounts))
	if len(set) == 0 {
		target, err := librarydrive.WouldCarry(ctx, tx, librarydrive.Carry{
			UserID: userID, HostID: hostID, AppID: app.ID, HomeAppID: homeAppID(app), SharedAppID: sharedApp})
		if err != nil {
			return nil, err
		}
		// The target would reach Steam without a drive its owner is assigned.
		if len(target) > 0 {
			return nil, ErrSessionNotSwappable
		}
		return sources, nil
	}
	// The session keeps its set, so the target must mount the same Steam data and fit the
	// set: the drive's identity (rule 5) and no destination at a drive's container path.
	data := steamData(curHome, deref(curShared), curSteam)
	if data == "" || data != steamData(homeAppID(app), sharedApp, app.SteamFamily) {
		return nil, ErrSessionNotSwappable
	}
	same, err := librarydrive.SameIdentity(ctx, tx, data, homeAppID(app))
	if err != nil {
		return nil, err
	}
	if !same {
		return nil, ErrSessionNotSwappable
	}
	dests := librarydrive.MountDests(mounts)
	if app.ManagedHome {
		// The shared Steam mount sits under the home path, so the home path covers it.
		dests = append(dests, path.Clean(app.HomeContainerPath))
	}
	for _, d := range set {
		for _, dst := range dests {
			if librarydrive.Overlaps(d.ContainerPath, dst) {
				return nil, ErrSessionNotSwappable
			}
		}
	}
	return sources, nil
}

// steamData is the app whose home a session mounts under rule 1: the shared Steam app, else
// the home-owning app of a Steam-family session, else none.
func steamData(homeApp, sharedApp string, steamFamily bool) string {
	switch {
	case sharedApp != "":
		return sharedApp
	case steamFamily:
		return homeApp
	}
	return ""
}

// dispatcherDrives is drive support on one command epoch, or on the host's current
// connection when there is no epoch that can say.
func dispatcherDrives(d Dispatcher, hostID string, epoch agentws.HomeCommandEpoch) bool {
	if e, ok := epoch.(interface{ SupportsLibraryDrives() bool }); ok {
		return e.SupportsLibraryDrives()
	}
	r, ok := d.(interface{ SupportsLibraryDrives(string) bool })
	return ok && r.SupportsLibraryDrives(hostID)
}
