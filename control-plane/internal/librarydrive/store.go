package librarydrive

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"path"
	"slices"
	"time"

	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/pgxpool"

	"github.com/accreleus/quasar/control-plane/internal/audit"
	"github.com/accreleus/quasar/control-plane/internal/managedhome"
)

// ErrNotFound: no such drive, app, host or user; a retired drive on the routes that refuse one.
var ErrNotFound = errors.New("library drive: not found")

// ConflictError is a 409 conflict. Reason is the contract's word for the refusal
// (control-api.md §Library drives, "Admin routes"); the first that applies is reported.
type ConflictError struct{ Reason, Message string }

func (e ConflictError) Error() string { return e.Message }

func conflict(reason, message string) error { return ConflictError{Reason: reason, Message: message} }

// InvalidError is a 400 validation_failed found only once the rows are read.
type InvalidError string

func (e InvalidError) Error() string { return string(e) }

// Subject is one assignment in the entitlement's subject vocabulary.
type Subject struct {
	Type     string  `json:"subject_type"`
	ID       *string `json:"subject_id"`
	Username *string `json:"subject_username"`
}

// Drive is LibraryDrive (control-api.md §Library drives). Admin-only: it holds a host path.
type Drive struct {
	ID            string    `json:"id"`
	Name          string    `json:"name"`
	AppID         string    `json:"app_id"`
	AppName       string    `json:"app_name"`
	HostID        string    `json:"host_id"`
	HostNodeName  string    `json:"host_node_name"`
	HostPath      string    `json:"host_path"`
	Aliases       []string  `json:"aliases"` // byte order, never nil
	ContainerPath string    `json:"container_path"`
	Enabled       bool      `json:"enabled"`
	Supported     bool      `json:"supported"`
	Subjects      []Subject `json:"subjects"`
	CreatedAt     time.Time `json:"created_at"`
	UpdatedAt     time.Time `json:"updated_at"`
}

// RetiredRoot is a retired drive's row: its names stay reserved until it is released.
type RetiredRoot struct {
	ID           string    `json:"id"`
	Name         string    `json:"name"`
	HostID       string    `json:"host_id"`
	HostNodeName string    `json:"host_node_name"`
	HostPath     string    `json:"host_path"`
	Aliases      []string  `json:"aliases"`
	RetiredAt    time.Time `json:"retired_at"`
}

// Folder is one minted folder and whose it is.
type Folder struct {
	Folder     string     `json:"folder"`
	UserID     *string    `json:"user_id"`
	Username   *string    `json:"username"`
	CreatedAt  time.Time  `json:"created_at"`
	DetachedAt *time.Time `json:"detached_at"`
}

// Write is LibraryDriveWrite, already past path rules 1 to 6, the name rule and the alias list's.
type Write struct {
	Name, AppID, HostID, HostPath, ContainerPath string
	Aliases                                      []string
	Enabled                                      bool
}

// Change is LibraryDrivePatch, validated as Write is; no name is in both lists.
type Change struct {
	Name                      *string
	Enabled                   *bool
	AddAliases, RemoveAliases []string
}

type Store struct{ pool *pgxpool.Pool }

func NewStore(pool *pgxpool.Pool) *Store { return &Store{pool: pool} }

const driveSelect = `SELECT d.id::text, d.name, d.app_id::text, a.name, d.host_id::text, h.node_name,
		d.host_path, d.aliases, d.container_path, d.enabled, d.created_at, d.updated_at,
		COALESCE((SELECT json_agg(json_build_object('subject_type', s.subject_type,
				'subject_id', s.subject_id::text, 'subject_username', u.username)
				ORDER BY (s.subject_type = 'all') DESC, u.username)
			FROM library_drive_assignments s LEFT JOIN users u ON u.id = s.subject_id
			WHERE s.drive_id = d.id), '[]'::json)
	FROM library_drives d JOIN apps a ON a.id = d.app_id JOIN hosts h ON h.id = d.host_id
	WHERE d.retired_at IS NULL`

func scanDrive(row pgx.CollectableRow) (Drive, error) {
	var d Drive
	var subjects []byte
	if err := row.Scan(&d.ID, &d.Name, &d.AppID, &d.AppName, &d.HostID, &d.HostNodeName,
		&d.HostPath, &d.Aliases, &d.ContainerPath, &d.Enabled, &d.CreatedAt, &d.UpdatedAt, &subjects); err != nil {
		return Drive{}, err
	}
	return d, json.Unmarshal(subjects, &d.Subjects)
}

func getDrive(ctx context.Context, q Querier, id string) (Drive, error) {
	rows, err := q.Query(ctx, driveSelect+` AND d.id = $1::uuid`, id)
	if err != nil {
		return Drive{}, fmt.Errorf("read library drive: %w", err)
	}
	d, err := pgx.CollectExactlyOneRow(rows, scanDrive)
	if errors.Is(err, pgx.ErrNoRows) {
		return Drive{}, ErrNotFound
	}
	return d, err
}

// List returns the drives and the retired roots, in the order the contract states.
func (s *Store) List(ctx context.Context) ([]Drive, []RetiredRoot, error) {
	rows, err := s.pool.Query(ctx, driveSelect+` ORDER BY a.name, h.node_name, d.name`)
	if err != nil {
		return nil, nil, fmt.Errorf("list library drives: %w", err)
	}
	drives, err := pgx.CollectRows(rows, scanDrive)
	if err != nil {
		return nil, nil, fmt.Errorf("list library drives: %w", err)
	}
	rows, err = s.pool.Query(ctx, `SELECT d.id::text, d.name, d.host_id::text, h.node_name, d.host_path, d.aliases, d.retired_at
		FROM library_drives d JOIN hosts h ON h.id = d.host_id
		WHERE d.retired_at IS NOT NULL ORDER BY h.node_name, d.host_path`)
	if err != nil {
		return nil, nil, fmt.Errorf("list retired roots: %w", err)
	}
	retired, err := pgx.CollectRows(rows, func(row pgx.CollectableRow) (RetiredRoot, error) {
		var r RetiredRoot
		err := row.Scan(&r.ID, &r.Name, &r.HostID, &r.HostNodeName, &r.HostPath, &r.Aliases, &r.RetiredAt)
		return r, err
	})
	if err != nil {
		return nil, nil, fmt.Errorf("list retired roots: %w", err)
	}
	return drives, retired, nil
}

// providerApp is what a drive needs to know of its app.
type providerApp struct {
	provider bool // a root Steam provider app with an effective managed home
	homePath string
	dests    []string
}

func readProviderApp(ctx context.Context, q Querier, appID string) (providerApp, error) {
	var rootSteam, managed bool
	var homePath string
	var presetManaged *bool
	var presetPath *string
	var presetMounts, ownMounts []byte
	err := q.QueryRow(ctx, `SELECT a.parent_app_id IS NULL AND a.library_provider = 'steam',
			a.managed_home, a.home_container_path, rp.managed_home, rp.home_container_path,
			COALESCE(rp.mounts, '[]'::jsonb), COALESCE(a.runtime_spec->'mounts', '[]'::jsonb)
		FROM apps a LEFT JOIN runtime_presets rp ON rp.id = a.runtime_preset_id
		WHERE a.id = $1::uuid`, appID).
		Scan(&rootSteam, &managed, &homePath, &presetManaged, &presetPath, &presetMounts, &ownMounts)
	if errors.Is(err, pgx.ErrNoRows) {
		return providerApp{}, ErrNotFound
	}
	if err != nil {
		return providerApp{}, fmt.Errorf("read drive app: %w", err)
	}
	if presetManaged != nil {
		preset := ""
		if presetPath != nil {
			preset = *presetPath
		}
		managed, homePath = managedhome.Merge(managed, homePath, *presetManaged, preset)
	}
	return providerApp{
		provider: rootSteam && managed,
		homePath: path.Clean(homePath),
		dests:    MountDests(append(decodeMounts(presetMounts), decodeMounts(ownMounts)...)),
	}, nil
}

// checkCollides: C against the provider app's home container path and declared destinations.
func checkCollides(app providerApp, containerPath string) error {
	for _, dst := range append([]string{app.homePath}, app.dests...) {
		if Overlaps(containerPath, dst) {
			return conflict("container_path_collides", "container_path overlaps the app's home container path or the destination of a mount declared on the app or its runtime preset")
		}
	}
	return nil
}

// checkEnabledCount refuses a fifth enabled drive of the pair. except is the drive being
// enabled, "" on a POST.
func checkEnabledCount(ctx context.Context, tx Querier, appID, hostID, except string) error {
	var n int
	if err := tx.QueryRow(ctx, `SELECT count(*) FROM library_drives
		WHERE app_id = $1::uuid AND host_id = $2::uuid AND enabled AND retired_at IS NULL
		  AND id::text <> $3`, appID, hostID, except).Scan(&n); err != nil {
		return fmt.Errorf("count enabled drives: %w", err)
	}
	if n >= maxEnabledPerApp {
		return conflict("too_many_enabled", fmt.Sprintf("the app already has %d enabled drives on this host", maxEnabledPerApp))
	}
	return nil
}

// mayRunSQL is true while session s may still have a runtime, and so its mounts, on its host:
// it is not over, its host has not said it finished ending it (teardown_held), it is an ended
// adopter that owes its own cleanup proof (adopter_stop_pending), or a cleanup hold names it.
// Durable columns only, so a control-plane restart changes no answer. Twin: the checks of
// migrations/0132_library_drives.down.sql.
const mayRunSQL = `(s.state NOT IN ('stopped','failed') OR s.teardown_held OR s.adopter_stop_pending
		OR EXISTS (SELECT 1 FROM managed_home_claims c WHERE c.pending_home_session_id = s.id))`

// clearsItselfSQL is the part of mayRunSQL that waiting clears. An ended session's proof gets
// the time a settling hold gets (session.homeHoldSettleWindow); one overdue may never come.
const clearsItselfSQL = `(s.state NOT IN ('stopped','failed') OR s.teardown_held
		OR COALESCE(s.ended_at, s.updated_at) > now() - interval '2 minutes')`

// boundSQL: session s on host $1 has a source overlapping $2. NULL mount_sources counts as
// bound to every path.
var boundSQL = `s.host_id = $1::uuid AND (s.mount_sources IS NULL
		OR EXISTS (SELECT 1 FROM unnest(s.mount_sources) src WHERE ` + sqlOverlaps("src", "$2::text") + `))`

// orphanHoldSQL: a cleanup hold on host $1 names a session whose row is gone. A claim with no
// host lost it to a host delete, so its runtime was on no host that still has a row: every
// refusal here is about host $1 alone. guarded by TestARefusalIsAboutOneHost
const orphanHoldSQL = `EXISTS (
		SELECT 1 FROM managed_home_claims c
		WHERE c.pending_home_session_id IS NOT NULL AND c.host_id = $1::uuid
		  AND NOT EXISTS (SELECT 1 FROM sessions s WHERE s.id = c.pending_home_session_id))`

// checkNotInUse refuses while a runtime of the sessions `which` picks ($1 the host, $2 arg) may
// still run, or while a hold on the host names no session row. One statement, so a session that
// ends between two reads is not missed.
func checkNotInUse(ctx context.Context, tx Querier, which, what, hostID, arg string) error {
	var held, clears bool
	if err := tx.QueryRow(ctx, `SELECT count(*) > 0 OR `+orphanHoldSQL+`,
			COALESCE(bool_and(`+clearsItselfSQL+`), false) AND NOT `+orphanHoldSQL+`
		FROM sessions s WHERE `+which+` AND `+mayRunSQL, hostID, arg).Scan(&held, &clears); err != nil {
		return fmt.Errorf("read runtimes in use: %w", err)
	}
	switch {
	case !held:
		return nil
	case clears:
		return conflict("in_use", what+"; "+inUseClears)
	}
	return conflict("in_use", what+"; "+inUseUnproven)
}

const (
	inUseClears   = "it clears by itself once that runtime's cleanup is proven, so retry later"
	inUseUnproven = "that runtime's session is over but its cleanup was never proven: only its agent's proof clears this"
)

// recordTx writes a drive write's audit row in its transaction, all five kinds: a drive says
// which users reach which host path. guarded by TestDriveWritesCommitWithTheirAuditRow
func recordTx(ctx context.Context, tx pgx.Tx, actorID, action, id string, details map[string]any) error {
	return audit.RecordTx(ctx, tx, actorID, "library_drive."+action, "library_drive", id, details)
}

// withAliases adds a drive's aliases to an audit row's details when it has any.
func withAliases(details map[string]any, aliases []string) map[string]any {
	if len(aliases) > 0 {
		audit.CapIDs(details, "aliases", aliases)
	}
	return details
}

// Create declares a drive. It takes the drive lock, then the host's row FOR UPDATE, so it and
// a transaction that holds any lock on the host row (scheduling, a swap guard, a reserved-roots
// read) each see the other. A weaker mode here would let a key share read stale roots.
func (s *Store) Create(ctx context.Context, actorID string, w Write) (Drive, error) {
	tx, err := s.pool.Begin(ctx)
	if err != nil {
		return Drive{}, fmt.Errorf("begin drive create: %w", err)
	}
	defer tx.Rollback(ctx) //nolint:errcheck
	if err := Lock(ctx, tx); err != nil {
		return Drive{}, err
	}
	var hostID string
	err = tx.QueryRow(ctx, `SELECT id::text FROM hosts WHERE id = $1::uuid FOR UPDATE`, w.HostID).Scan(&hostID)
	if errors.Is(err, pgx.ErrNoRows) {
		return Drive{}, ErrNotFound
	}
	if err != nil {
		return Drive{}, fmt.Errorf("lock drive host: %w", err)
	}
	app, err := readProviderApp(ctx, tx, w.AppID)
	if err != nil {
		return Drive{}, err
	}
	if !app.provider {
		return Drive{}, InvalidError("app_id must name a root Steam provider app with a managed home")
	}
	rows, err := tx.Query(ctx, `SELECT name, container_path FROM library_drives
		WHERE app_id = $1::uuid AND host_id = $2::uuid AND retired_at IS NULL`, w.AppID, w.HostID)
	if err != nil {
		return Drive{}, fmt.Errorf("read sibling drives: %w", err)
	}
	var name, containerPath string
	var nameTaken, pathTaken bool
	for rows.Next() {
		if err := rows.Scan(&name, &containerPath); err != nil {
			rows.Close()
			return Drive{}, fmt.Errorf("scan sibling drive: %w", err)
		}
		nameTaken = nameTaken || name == w.Name
		pathTaken = pathTaken || Overlaps(w.ContainerPath, containerPath)
	}
	rows.Close()
	if err := rows.Err(); err != nil {
		return Drive{}, fmt.Errorf("read sibling drives: %w", err)
	}
	// The contract's order: the first refusal that applies is the one reported.
	if nameTaken {
		return Drive{}, conflict("name_taken", "the app already has a drive with this name on this host")
	}
	if pathTaken {
		return Drive{}, conflict("container_path_taken", "container_path overlaps another drive of the app on this host")
	}
	if err := checkCollides(app, w.ContainerPath); err != nil {
		return Drive{}, err
	}
	held, err := ReservedRoots(ctx, tx, w.HostID)
	if err != nil {
		return Drive{}, fmt.Errorf("read reserved names: %w", err)
	}
	aliases := append([]string{}, w.Aliases...)
	slices.Sort(aliases)
	added := append([]newName{{what: "host_path", path: w.HostPath}}, aliasNames(aliases)...)
	if err := checkNames(ctx, tx, w.HostID, held, added, 0, true); err != nil {
		return Drive{}, err
	}
	if w.Enabled {
		if err := checkEnabledCount(ctx, tx, w.AppID, w.HostID, ""); err != nil {
			return Drive{}, err
		}
	}
	var id string
	err = tx.QueryRow(ctx, `INSERT INTO library_drives (name, app_id, host_id, host_path, container_path, enabled, aliases)
		VALUES ($1, $2::uuid, $3::uuid, $4, $5, $6, $7::text[]) RETURNING id::text`,
		w.Name, w.AppID, w.HostID, w.HostPath, w.ContainerPath, w.Enabled, aliases).Scan(&id)
	if err != nil {
		return Drive{}, fmt.Errorf("insert library drive: %w", err)
	}
	d, err := getDrive(ctx, tx, id)
	if err != nil {
		return Drive{}, err
	}
	if err := recordTx(ctx, tx, actorID, "create", id, withAliases(map[string]any{
		"name": d.Name, "app_id": d.AppID, "host_id": d.HostID,
		"host_path": d.HostPath, "container_path": d.ContainerPath, "enabled": d.Enabled}, d.Aliases)); err != nil {
		return Drive{}, err
	}
	return d, tx.Commit(ctx)
}

// Patch changes name, enabled and the aliases, whole or not at all. A repeat of the current
// values writes nothing; the audit row of a change holds the changed fields with their previous
// values. Adding an alias takes the host's row FOR UPDATE before the drive's, for Create's reason
// and in scheduling's order. guarded by TestAliasPatchTakesTheHostBeforeTheDrive
func (s *Store) Patch(ctx context.Context, actorID, id string, c Change) (Drive, error) {
	tx, err := s.pool.Begin(ctx)
	if err != nil {
		return Drive{}, fmt.Errorf("begin drive update: %w", err)
	}
	defer tx.Rollback(ctx) //nolint:errcheck
	if err := Lock(ctx, tx); err != nil {
		return Drive{}, err
	}
	if len(c.AddAliases) > 0 {
		var locked string
		err := tx.QueryRow(ctx, `SELECT id::text FROM hosts WHERE id = (SELECT host_id FROM library_drives
			WHERE id = $1::uuid AND retired_at IS NULL) FOR UPDATE`, id).Scan(&locked)
		if errors.Is(err, pgx.ErrNoRows) {
			return Drive{}, ErrNotFound
		}
		if err != nil {
			return Drive{}, fmt.Errorf("lock drive host: %w", err)
		}
	}
	var curName, appID, hostID, containerPath string
	var curEnabled bool
	var curAliases []string
	err = tx.QueryRow(ctx, `SELECT name, enabled, app_id::text, host_id::text, container_path, aliases
		FROM library_drives WHERE id = $1::uuid AND retired_at IS NULL FOR UPDATE`, id).
		Scan(&curName, &curEnabled, &appID, &hostID, &containerPath, &curAliases)
	if errors.Is(err, pgx.ErrNoRows) {
		return Drive{}, ErrNotFound
	}
	if err != nil {
		return Drive{}, fmt.Errorf("lock library drive: %w", err)
	}
	details := map[string]any{}
	newName, newEnabled := curName, curEnabled
	if c.Name != nil && *c.Name != curName {
		newName = *c.Name
		details["name"], details["previous_name"] = newName, curName
	}
	if c.Enabled != nil && *c.Enabled != curEnabled {
		newEnabled = *c.Enabled
		details["enabled"], details["previous_enabled"] = newEnabled, curEnabled
	}
	isCurrent := func(a string) bool { return slices.Contains(curAliases, a) }
	isRemoved := func(a string) bool { return slices.Contains(c.RemoveAliases, a) }
	added := slices.DeleteFunc(slices.Clone(c.AddAliases), isCurrent)
	kept := slices.DeleteFunc(slices.Clone(curAliases), isRemoved)
	aliases := append(slices.Clone(kept), added...)
	slices.Sort(aliases)
	slices.Sort(added)
	if removed := len(curAliases) - len(kept); len(added)+removed > 0 {
		audit.CapIDs(details, "aliases", aliases)
		audit.CapIDs(details, "previous_aliases", curAliases)
	}
	if len(details) == 0 {
		return getDrive(ctx, tx, id)
	}
	// Every audit row names its drive; previous_name says whether the name changed.
	details["name"] = newName
	if newName != curName {
		var taken bool
		if err := tx.QueryRow(ctx, `SELECT EXISTS (SELECT 1 FROM library_drives
			WHERE app_id = $1::uuid AND host_id = $2::uuid AND name = $3 AND retired_at IS NULL AND id <> $4::uuid)`,
			appID, hostID, newName, id).Scan(&taken); err != nil {
			return Drive{}, fmt.Errorf("read sibling drive names: %w", err)
		}
		if taken {
			return Drive{}, conflict("name_taken", "the app already has a drive with this name on this host")
		}
	}
	// Disabling is always accepted; only an enable re-runs these checks. The count comes after
	// the aliases' refusals (the contract's order).
	enabling := newEnabled && !curEnabled
	if enabling {
		app, err := readProviderApp(ctx, tx, appID)
		if err != nil {
			return Drive{}, err
		}
		if err := checkCollides(app, containerPath); err != nil {
			return Drive{}, err
		}
	}
	if len(added) > 0 {
		held, err := ReservedRoots(ctx, tx, hostID)
		if err != nil {
			return Drive{}, fmt.Errorf("read reserved names: %w", err)
		}
		// No two names of a host are equal, so a removed alias takes out its own entry only.
		held = slices.DeleteFunc(held, func(n string) bool { return isCurrent(n) && isRemoved(n) })
		if err := checkNames(ctx, tx, hostID, held, aliasNames(added), len(curAliases)-len(kept), false); err != nil {
			return Drive{}, err
		}
	}
	if enabling {
		if err := checkEnabledCount(ctx, tx, appID, hostID, id); err != nil {
			return Drive{}, err
		}
	}
	if _, err := tx.Exec(ctx, `UPDATE library_drives SET name = $2, enabled = $3, aliases = $4::text[]
		WHERE id = $1::uuid`, id, newName, newEnabled, aliases); err != nil {
		return Drive{}, fmt.Errorf("update library drive: %w", err)
	}
	d, err := getDrive(ctx, tx, id)
	if err != nil {
		return Drive{}, err
	}
	if err := recordTx(ctx, tx, actorID, "update", id, details); err != nil {
		return Drive{}, err
	}
	return d, tx.Commit(ctx)
}

// Retire is DELETE: the row stays as a retired root and keeps its names reserved.
func (s *Store) Retire(ctx context.Context, actorID, id string) error {
	tx, err := s.pool.Begin(ctx)
	if err != nil {
		return fmt.Errorf("begin drive retire: %w", err)
	}
	defer tx.Rollback(ctx) //nolint:errcheck
	if err := Lock(ctx, tx); err != nil {
		return err
	}
	var name, appID, hostID, hostPath, containerPath string
	var aliases []string
	err = tx.QueryRow(ctx, `UPDATE library_drives SET retired_at = now()
		WHERE id = $1::uuid AND retired_at IS NULL
		RETURNING name, app_id::text, host_id::text, host_path, container_path, aliases`, id).
		Scan(&name, &appID, &hostID, &hostPath, &containerPath, &aliases)
	if errors.Is(err, pgx.ErrNoRows) {
		return ErrNotFound
	}
	if err != nil {
		return fmt.Errorf("retire library drive: %w", err)
	}
	if _, err := tx.Exec(ctx, `DELETE FROM library_drive_assignments WHERE drive_id = $1::uuid`, id); err != nil {
		return fmt.Errorf("delete drive assignments: %w", err)
	}
	if err := recordTx(ctx, tx, actorID, "delete", id, withAliases(map[string]any{"name": name, "app_id": appID,
		"host_id": hostID, "host_path": hostPath, "container_path": containerPath}, aliases)); err != nil {
		return err
	}
	return tx.Commit(ctx)
}

// Release forgets a retired root and its folder records. It locks the drive's row before it
// reads the sessions, and a scheduling transaction locks each drive row it puts in a set, so
// each sees the other.
func (s *Store) Release(ctx context.Context, actorID, id string) error {
	tx, err := s.pool.Begin(ctx)
	if err != nil {
		return fmt.Errorf("begin drive release: %w", err)
	}
	defer tx.Rollback(ctx) //nolint:errcheck
	if err := Lock(ctx, tx); err != nil {
		return err
	}
	var name, hostID, hostPath string
	var retired bool
	var aliases []string
	err = tx.QueryRow(ctx, `SELECT name, host_id::text, host_path, retired_at IS NOT NULL, aliases
		FROM library_drives WHERE id = $1::uuid FOR UPDATE`, id).Scan(&name, &hostID, &hostPath, &retired, &aliases)
	if errors.Is(err, pgx.ErrNoRows) {
		return ErrNotFound
	}
	if err != nil {
		return fmt.Errorf("lock library drive: %w", err)
	}
	if !retired {
		return conflict("not_retired", "the drive is not retired; delete it first")
	}
	if err := checkNotInUse(ctx, tx, `s.library_drives @> jsonb_build_array(jsonb_build_object('id', $2::text))`,
		"a runtime may still hold the drive", hostID, id); err != nil {
		return err
	}
	var folders int
	if err := tx.QueryRow(ctx, `SELECT count(*) FROM library_drive_folders WHERE drive_id = $1::uuid`, id).Scan(&folders); err != nil {
		return fmt.Errorf("count drive folders: %w", err)
	}
	if _, err := tx.Exec(ctx, `DELETE FROM library_drives WHERE id = $1::uuid`, id); err != nil {
		return fmt.Errorf("release library drive: %w", err)
	}
	if err := recordTx(ctx, tx, actorID, "release", id, withAliases(map[string]any{"name": name, "host_id": hostID,
		"host_path": hostPath, "folders": folders}, aliases)); err != nil {
		return err
	}
	return tx.Commit(ctx)
}

// subjectKey is a subject as the audit row and the set comparison name it: "all" or the user id.
func subjectKey(s Subject) string {
	if s.ID == nil {
		return "all"
	}
	return *s.ID
}

// Assign replaces the drive's subjects as a whole. A repeat of the current set writes nothing.
func (s *Store) Assign(ctx context.Context, actorID, id string, subjects []Subject) (Drive, error) {
	tx, err := s.pool.Begin(ctx)
	if err != nil {
		return Drive{}, fmt.Errorf("begin drive assign: %w", err)
	}
	defer tx.Rollback(ctx) //nolint:errcheck
	if err := Lock(ctx, tx); err != nil {
		return Drive{}, err
	}
	var locked string
	err = tx.QueryRow(ctx, `SELECT id::text FROM library_drives
		WHERE id = $1::uuid AND retired_at IS NULL FOR UPDATE`, id).Scan(&locked)
	if errors.Is(err, pgx.ErrNoRows) {
		return Drive{}, ErrNotFound
	}
	if err != nil {
		return Drive{}, fmt.Errorf("lock library drive: %w", err)
	}
	want := []string{}
	users := []string{}
	for _, sub := range subjects {
		want = append(want, subjectKey(sub))
		if sub.ID != nil {
			users = append(users, *sub.ID)
		}
	}
	slices.Sort(want)
	// Key shares before the assignment rows: the insert below takes them, and a user delete
	// holds its users row when its cascade takes that user's assignment rows.
	var known int
	if err := tx.QueryRow(ctx, `SELECT count(*) FROM (SELECT 1 FROM users
		WHERE id = ANY($1::uuid[]) ORDER BY id FOR KEY SHARE) u`, users).Scan(&known); err != nil {
		return Drive{}, fmt.Errorf("read drive subjects: %w", err)
	}
	if known != len(users) {
		return Drive{}, ErrNotFound
	}
	have, err := scanStrings(tx.Query(ctx, `SELECT COALESCE(subject_id::text, 'all')
		FROM library_drive_assignments WHERE drive_id = $1::uuid ORDER BY 1`, id))
	if err != nil {
		return Drive{}, fmt.Errorf("read drive assignments: %w", err)
	}
	slices.Sort(have)
	if !slices.Equal(have, want) {
		if _, err := tx.Exec(ctx, `DELETE FROM library_drive_assignments WHERE drive_id = $1::uuid`, id); err != nil {
			return Drive{}, fmt.Errorf("clear drive assignments: %w", err)
		}
		if _, err := tx.Exec(ctx, `INSERT INTO library_drive_assignments (drive_id, subject_type, subject_id)
			SELECT $1::uuid, CASE WHEN k = 'all' THEN 'all' ELSE 'user' END, NULLIF(k, 'all')::uuid
			FROM unnest($2::text[]) k`, id, want); err != nil {
			return Drive{}, fmt.Errorf("write drive assignments: %w", err)
		}
		details := map[string]any{}
		audit.CapIDs(details, "subjects", want)
		audit.CapIDs(details, "previous_subjects", have)
		if err := recordTx(ctx, tx, actorID, "assign", id, details); err != nil {
			return Drive{}, err
		}
	}
	d, err := getDrive(ctx, tx, id)
	if err != nil {
		return Drive{}, err
	}
	return d, tx.Commit(ctx)
}

// Folders lists the folders minted on a drive, retired or not: by username, then the folders
// of no user by created_at.
func (s *Store) Folders(ctx context.Context, id string) ([]Folder, error) {
	rows, err := s.pool.Query(ctx, `SELECT f.folder::text, f.user_id::text, u.username, f.created_at, f.detached_at
		FROM library_drives d
		LEFT JOIN library_drive_folders f ON f.drive_id = d.id
		LEFT JOIN users u ON u.id = f.user_id
		WHERE d.id = $1::uuid
		ORDER BY u.username NULLS LAST, f.created_at`, id)
	if err != nil {
		return nil, fmt.Errorf("list drive folders: %w", err)
	}
	found := false
	out := []Folder{}
	var folder *string
	var f Folder
	var created *time.Time
	defer rows.Close()
	for rows.Next() {
		if err := rows.Scan(&folder, &f.UserID, &f.Username, &created, &f.DetachedAt); err != nil {
			return nil, fmt.Errorf("scan drive folder: %w", err)
		}
		found = true
		if folder != nil {
			f.Folder, f.CreatedAt = *folder, *created
			out = append(out, f)
		}
	}
	if err := rows.Err(); err != nil {
		return nil, fmt.Errorf("list drive folders: %w", err)
	}
	if !found {
		return nil, ErrNotFound
	}
	return out, nil
}
