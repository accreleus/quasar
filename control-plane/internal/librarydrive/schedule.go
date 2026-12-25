package librarydrive

import (
	"context"
	"errors"
	"fmt"
	"slices"

	"github.com/jackc/pgx/v5"

	"github.com/accreleus/quasar/control-plane/internal/agentws"
)

// Carry names a session for "Which sessions carry a drive" (control-api.md §Library drives).
// HomeAppID is the session's home-owning app, which is also its effective runtime app;
// SharedAppID is "" for a session that shares no Steam library.
type Carry struct {
	UserID, HostID, AppID, HomeAppID, SharedAppID string
}

// Skipped is a drive its owner is assigned that the session is scheduled without, under
// carry rule 5 (the app does not run as the drive's identity) or 6 (C is taken in the app).
type Skipped struct {
	DriveID string
	Rule    int
}

// envSQL is one key of an app's effective environment, merged as at launch (preset first, the
// app's value wins), NULL when unset. SQL twin of session.mergeRuntimePreset's env rule.
func envSQL(app, preset, key string) string {
	return "((CASE WHEN jsonb_typeof(" + preset + ".env)='object' THEN " + preset + ".env ELSE '{}'::jsonb END) || " +
		"(CASE WHEN jsonb_typeof(" + app + ".runtime_spec->'env')='object' THEN " + app + ".runtime_spec->'env' ELSE '{}'::jsonb END))->>'" + key + "'"
}

// identitySQL is carry rule 5 for provider app a (preset rp) and runtime app ra (preset rrp).
var identitySQL = `(a.id = ra.id OR (
	        ` + envSQL("a", "rp", "PUID") + ` IS NOT DISTINCT FROM ` + envSQL("ra", "rrp", "PUID") + `
	    AND ` + envSQL("a", "rp", "PGID") + ` IS NOT DISTINCT FROM ` + envSQL("ra", "rrp", "PGID") + `))`

// identityJoins joins provider app a to its preset, and to the runtime app (parameter %d)
// with its preset.
const identityJoins = `
	LEFT JOIN runtime_presets rp ON rp.id = a.runtime_preset_id
	JOIN apps ra ON ra.id = $%d::uuid
	LEFT JOIN runtime_presets rrp ON rrp.id = ra.runtime_preset_id`

// candidateSQL selects the drives rules 1 to 4 give a session, in container_path byte order,
// with rule 5's verdict. $1 host, $2 owner, $3 home app, $4 shared app or ”.
var candidateSQL = `
	SELECT d.id::text, d.host_path, d.container_path, d.app_id::text, ` + identitySQL + `
	FROM library_drives d JOIN apps a ON a.id = d.app_id` + fmt.Sprintf(identityJoins, 3) + `
	WHERE d.host_id = $1::uuid AND d.enabled AND d.retired_at IS NULL
	  AND (d.app_id = $3::uuid OR d.app_id = NULLIF($4, '')::uuid)
	  AND a.parent_app_id IS NULL AND a.library_provider = 'steam'
	  AND (a.managed_home OR COALESCE(rp.managed_home, false))
	  AND EXISTS (SELECT 1 FROM library_drive_assignments s WHERE s.drive_id = d.id
	              AND (s.subject_type = 'all' OR s.subject_id = $2::uuid))
	ORDER BY d.container_path COLLATE "C"`

// SameIdentity is carry rule 5 for a swap target: runtimeApp runs as providerApp's identity.
func SameIdentity(ctx context.Context, q Querier, providerApp, runtimeApp string) (bool, error) {
	var same bool
	err := q.QueryRow(ctx, `SELECT `+identitySQL+` FROM apps a`+fmt.Sprintf(identityJoins, 2)+`
		WHERE a.id = $1::uuid`, providerApp, runtimeApp).Scan(&same)
	if errors.Is(err, pgx.ErrNoRows) {
		return false, nil
	}
	return same, err
}

// carried applies rules 5 and 6 to the candidates. Both hold by construction for a session
// of the provider app itself, which is held to rule 6 when the drive is declared or enabled.
func carried(ctx context.Context, q Querier, c Carry, lock string) ([]agentws.LibraryDriveBind, []Skipped, error) {
	rows, err := q.Query(ctx, candidateSQL+lock, c.HostID, c.UserID, c.HomeAppID, c.SharedAppID)
	if err != nil {
		return nil, nil, fmt.Errorf("read carried library drives: %w", err)
	}
	type candidate struct {
		agentws.LibraryDriveBind
		appID    string
		identity bool
	}
	cands, err := pgx.CollectRows(rows, func(row pgx.CollectableRow) (candidate, error) {
		var d candidate
		err := row.Scan(&d.ID, &d.HostPath, &d.ContainerPath, &d.appID, &d.identity)
		return d, err
	})
	if err != nil {
		return nil, nil, fmt.Errorf("read carried library drives: %w", err)
	}
	var set []agentws.LibraryDriveBind
	var skipped []Skipped
	var runtime *providerApp
	for _, d := range cands {
		if d.appID == c.AppID {
			set = append(set, d.LibraryDriveBind)
			continue
		}
		if !d.identity {
			skipped = append(skipped, Skipped{DriveID: d.ID, Rule: 5})
			continue
		}
		if runtime == nil {
			app, err := readProviderApp(ctx, q, c.HomeAppID)
			if err != nil {
				return nil, nil, err
			}
			runtime = &app
		}
		if slices.ContainsFunc(append([]string{runtime.homePath}, runtime.dests...),
			func(dst string) bool { return Overlaps(d.ContainerPath, dst) }) {
			skipped = append(skipped, Skipped{DriveID: d.ID, Rule: 6})
			continue
		}
		set = append(set, d.LibraryDriveBind)
	}
	return set, skipped, nil
}

const folderSQL = `SELECT folder::text, bound_at IS NOT NULL FROM library_drive_folders
	WHERE drive_id = $1::uuid AND user_id = $2::uuid AND detached_at IS NULL`

// WouldCarry is the set a session would be scheduled with, for a comparison: it locks and
// mints nothing, and a drive on which the owner has no record that is not detached comes back
// with Folder "", which equals no recorded set (SameSet).
func WouldCarry(ctx context.Context, q Querier, c Carry) ([]agentws.LibraryDriveBind, error) {
	set, _, err := carried(ctx, q, c, "")
	if err != nil {
		return nil, err
	}
	for i := range set {
		err := q.QueryRow(ctx, folderSQL, set[i].ID, c.UserID).Scan(&set[i].Folder, &set[i].Created)
		if err != nil && !errors.Is(err, pgx.ErrNoRows) {
			return nil, fmt.Errorf("read library drive folder: %w", err)
		}
	}
	return set, nil
}

// WouldSkip is the drives rules 5 and 6 leave a session without. It locks and mints nothing.
func WouldSkip(ctx context.Context, q Querier, c Carry) ([]Skipped, error) {
	_, skipped, err := carried(ctx, q, c, "")
	return skipped, err
}

// Schedule computes a launch's scheduled set in its scheduling transaction, once the host row
// is locked: each drive row is share-locked so a release sees the session, and the owner's
// folder record is minted where there is none. Folder rows are locked in folder order, as a
// session transition locks them (lock order: crud deleteHost).
func Schedule(ctx context.Context, tx Querier, c Carry) ([]agentws.LibraryDriveBind, []Skipped, error) {
	set, skipped, err := carried(ctx, tx, c, " FOR SHARE OF d")
	if err != nil || len(set) == 0 {
		return nil, skipped, err
	}
	ids := make([]string, len(set))
	for i := range set {
		ids[i] = set[i].ID
	}
	// Lock first, insert only where there is none. A second round covers a record detached
	// between the insert and the locked read, and a folder UUID that collided.
	for attempt := 0; ; attempt++ {
		rows, err := tx.Query(ctx, `SELECT drive_id::text, folder::text, bound_at IS NOT NULL
			FROM library_drive_folders
			WHERE drive_id = ANY($1::uuid[]) AND user_id = $2::uuid AND detached_at IS NULL
			ORDER BY folder FOR UPDATE`, ids, c.UserID)
		if err != nil {
			return nil, nil, fmt.Errorf("lock library drive folders: %w", err)
		}
		var drive, folder string
		var bound bool
		found := 0
		for rows.Next() {
			if err := rows.Scan(&drive, &folder, &bound); err != nil {
				rows.Close()
				return nil, nil, fmt.Errorf("scan library drive folder: %w", err)
			}
			i := slices.Index(ids, drive)
			set[i].Folder, set[i].Created = folder, bound
			found++
		}
		rows.Close()
		if err := rows.Err(); err != nil {
			return nil, nil, fmt.Errorf("lock library drive folders: %w", err)
		}
		if found == len(set) {
			return set, skipped, nil
		}
		if attempt == 3 {
			return nil, nil, errors.New("could not mint a library drive folder")
		}
		if _, err := tx.Exec(ctx, `INSERT INTO library_drive_folders (drive_id, user_id)
			SELECT d, $2::uuid FROM unnest($1::uuid[]) d ON CONFLICT DO NOTHING`, ids, c.UserID); err != nil {
			return nil, nil, fmt.Errorf("mint library drive folder: %w", err)
		}
	}
}

// SameSet compares two sets by drive id and folder; `created` and the paths take no part.
func SameSet(a, b []agentws.LibraryDriveBind) bool {
	if len(a) != len(b) {
		return false
	}
	folders := make(map[string]string, len(a))
	for _, d := range a {
		folders[d.ID] = d.Folder
	}
	for _, d := range b {
		if f, ok := folders[d.ID]; !ok || f == "" || f != d.Folder {
			return false
		}
	}
	return true
}

// ReservedRoots is the host's reserved roots, retired ones included, for reserved_roots.
func ReservedRoots(ctx context.Context, q Querier, hostID string) ([]string, error) {
	return scanStrings(q.Query(ctx, `SELECT host_path FROM library_drives
		WHERE host_id = $1::uuid ORDER BY host_path COLLATE "C"`, hostID))
}

// HostsWithRoots lists every host that has a reserved root.
func HostsWithRoots(ctx context.Context, q Querier) ([]string, error) {
	return scanStrings(q.Query(ctx, `SELECT DISTINCT host_id::text FROM library_drives`))
}

// declaredSQL reads an app's effective declared mounts: its root app's and that app's preset's.
const declaredSQL = `SELECT COALESCE(rp.mounts, '[]'::jsonb), COALESCE(root.runtime_spec->'mounts', '[]'::jsonb)
	FROM apps a JOIN apps root ON root.id = COALESCE(a.parent_app_id, a.id)
	LEFT JOIN runtime_presets rp ON rp.id = root.runtime_preset_id
	WHERE a.id = $1::uuid`

func declaredMounts(ctx context.Context, q Querier, appID string) ([]string, error) {
	var preset, own []byte
	if err := q.QueryRow(ctx, declaredSQL, appID).Scan(&preset, &own); err != nil {
		return nil, fmt.Errorf("read declared mounts: %w", err)
	}
	return append(decodeMounts(preset), decodeMounts(own)...), nil
}

// DeclaredSources is the cleaned source of every mount declared on an app's runtime, read in
// the caller's transaction. A scheduling or swap-admitting transaction reads it after it holds
// the host row lock, so it and a drive POST each see the other.
func DeclaredSources(ctx context.Context, q Querier, appID string) ([]string, error) {
	mounts, err := declaredMounts(ctx, q, appID)
	return MountSources(mounts), err
}
