package librarydrive

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"path"
	"slices"
	"strings"

	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/pgxpool"

	"github.com/accreleus/quasar/control-plane/internal/hostcfg"
)

// This file is the control plane's rows of "Which names are compared" (control-api.md §Library
// drives). A host's reserved names are its drives' roots and their aliases, retired drives included.

// namesSQL is every reserved name of library_drives d, one row each.
const namesSQL = `library_drives d, unnest(array_prepend(d.host_path, d.aliases)) n`

// Declarer is the app or runtime preset whose mounts a write sets. ID is "" on a create;
// ImageID names a managed preset instead. Name may be "" when the row holds it.
type Declarer struct {
	Preset            bool
	ID, ImageID, Name string
}

func (d Declarer) String() string {
	if d.Preset {
		return fmt.Sprintf("the runtime preset %q", d.Name)
	}
	return fmt.Sprintf("the app %q", d.Name)
}

func (d Declarer) same(o Declarer) bool {
	return d.Preset == o.Preset && ((d.ID != "" && d.ID == o.ID) || (d.ImageID != "" && d.ImageID == o.ImageID))
}

// declaredSource is the cleaned source of one `mounts` entry of an app or a runtime preset.
type declaredSource struct {
	by   Declarer
	path string
	rw   bool
}

func declaredSources(by Declarer, mounts []string) []declaredSource {
	var out []declaredSource
	for _, m := range mounts {
		parts := strings.SplitN(m, ":", 3)
		if len(parts) < 2 || !strings.HasPrefix(parts[0], "/") {
			continue
		}
		rw := true
		if len(parts) == 3 {
			rw = !slices.ContainsFunc(strings.Split(parts[2], ","), func(o string) bool { return strings.TrimSpace(o) == "ro" })
		}
		out = append(out, declaredSource{by: by, path: path.Clean(parts[0]), rw: rw})
	}
	return out
}

// readDeclared returns the declared sources of every app and runtime preset, enabled or not,
// except those of the row being written, and that row's stored name.
func readDeclared(ctx context.Context, tx Querier, writing Declarer) ([]declaredSource, string, error) {
	// Whole specs, read through SpecMounts: a `Mounts` key is a mount to a Go reader.
	rows, err := tx.Query(ctx, `SELECT false, id::text, '', name, runtime_spec FROM apps
			WHERE runtime_spec <> '{}'::jsonb OR id::text = $1
		UNION ALL SELECT true, id::text, COALESCE(managed_image_id, ''), name, jsonb_build_object('mounts', mounts)
			FROM runtime_presets WHERE mounts <> '[]'::jsonb OR id::text = $1
		ORDER BY 1, 4, 2`, writing.ID)
	if err != nil {
		return nil, "", fmt.Errorf("read declared mounts: %w", err)
	}
	var out []declaredSource
	var storedName string
	var by Declarer
	var spec []byte
	if _, err := pgx.ForEachRow(rows, []any{&by.Preset, &by.ID, &by.ImageID, &by.Name, &spec}, func() error {
		if by.same(writing) {
			storedName = by.Name
			return nil
		}
		out = append(out, declaredSources(by, SpecMounts(json.RawMessage(spec)))...)
		return nil
	}); err != nil {
		return nil, "", fmt.Errorf("read declared mounts: %w", err)
	}
	return out, storedName, nil
}

// homesRoot is a host's cleaned effective homes root; host is its node name.
type homesRoot struct{ host, path string }

// homesRoots are the homes roots of host hostID, or of every host when it is "", by node name; a
// host without one is left out.
func homesRoots(ctx context.Context, tx Querier, hostID string) ([]homesRoot, error) {
	rows, err := tx.Query(ctx, `SELECT h.node_name, s.overrides, h.effective_settings
		FROM hosts h LEFT JOIN host_settings s ON s.host_id = h.id
		WHERE $1 = '' OR h.id::text = $1 ORDER BY h.node_name`, hostID)
	if err != nil {
		return nil, fmt.Errorf("read homes roots: %w", err)
	}
	var out []homesRoot
	var host string
	var overrides, effective []byte
	if _, err := pgx.ForEachRow(rows, []any{&host, &overrides, &effective}, func() error {
		root, err := hostcfg.ResolveHomeRoot(overrides, effective, hostcfg.HomeRootEnv())
		if err != nil {
			return fmt.Errorf("host %q: %w", host, err)
		}
		if strings.HasPrefix(root, "/") {
			out = append(out, homesRoot{host: host, path: path.Clean(root)})
		}
		return nil
	}); err != nil {
		return nil, fmt.Errorf("read homes roots: %w", err)
	}
	return out, nil
}

// judgeDeclared applies mount_under_mount, then mount_overlaps_homes, to every pair and every
// source that includes one of set. guarded by TestJudgeDeclared
func judgeDeclared(set, rest []declaredSource, homes []homesRoot) error {
	nested := func(in, over declaredSource) error {
		if !over.rw || in.path == over.path || !under(over.path, in.path) {
			return nil
		}
		return conflict("mount_under_mount", fmt.Sprintf("%s mounts %s, which is under %s, mounted read-write by %s",
			in.by, in.path, over.path, over.by))
	}
	all := append(slices.Clone(set), rest...)
	for _, a := range set {
		for _, b := range all {
			if err := nested(a, b); err != nil {
				return err
			}
			if err := nested(b, a); err != nil {
				return err
			}
		}
	}
	for _, m := range set {
		for _, home := range homes {
			if under(home.path, m.path) || (m.rw && under(m.path, home.path)) {
				return conflict("mount_overlaps_homes", fmt.Sprintf("%s mounts %s, which overlaps the homes root %s of host %q", m.by, m.path, home.path, home.host))
			}
		}
	}
	return nil
}

// GuardMounts takes the drive lock and refuses a write of by's mounts that overlaps a reserved
// name of any host (a declared mount is tied to no host) or, while there is one, breaks a rule
// between declared mounts. With no drive on any host it reads library_drives and nothing else.
// guarded by TestNoDriveReadsNothingMore
func GuardMounts(ctx context.Context, tx Querier, by Declarer, mounts []string) error {
	if err := Lock(ctx, tx); err != nil {
		return err
	}
	set := declaredSources(by, mounts)
	if len(set) == 0 {
		return nil
	}
	names, err := scanStrings(tx.Query(ctx, `SELECT DISTINCT n FROM `+namesSQL))
	if err != nil {
		return fmt.Errorf("read reserved names: %w", err)
	}
	if len(names) == 0 {
		return nil
	}
	for _, name := range names {
		for _, m := range set {
			if Overlaps(m.path, name) {
				return ErrMountOverlapsRoot
			}
		}
	}
	rest, storedName, err := readDeclared(ctx, tx, by)
	if err != nil {
		return err
	}
	if by.Name == "" {
		for i := range set {
			set[i].by.Name = storedName
		}
	}
	homes, err := homesRoots(ctx, tx, "")
	if err != nil {
		return err
	}
	return judgeDeclared(set, rest, homes)
}

// GuardSpecMounts is GuardMounts for an app's runtime_spec being written.
func GuardSpecMounts(ctx context.Context, tx Querier, by Declarer, spec json.RawMessage) error {
	return GuardMounts(ctx, tx, by, SpecMounts(spec))
}

// newName is a reserved name a drive write adds; what is how a refusal's message names it.
type newName struct{ what, path string }

func aliasNames(aliases []string) []newName {
	out := make([]newName, len(aliases))
	for i, a := range aliases {
		out[i] = newName{what: fmt.Sprintf("alias %q", a), path: a}
	}
	return out
}

// checkNames holds the names a drive write adds to every rule, reason by reason in the
// contract's order, under the drive lock and the host's row lock. held are the host's other
// reserved names, less the removed ones the write gives up. declaring is a POST, which is also
// held to the rules between declared mounts.
func checkNames(ctx context.Context, tx Querier, hostID string, held []string, added []newName, removed int, declaring bool) error {
	for i, n := range added {
		for _, other := range held {
			if Overlaps(n.path, other) {
				return conflict("overlaps_root", n.what+" overlaps another library drive root or alias on this host, which may be a retired one's")
			}
		}
		for _, other := range added[:i] {
			if Overlaps(n.path, other.path) {
				return conflict("overlaps_root", n.what+" overlaps this drive's own "+other.what)
			}
		}
	}
	declared, _, err := readDeclared(ctx, tx, Declarer{})
	if err != nil {
		return err
	}
	for _, n := range added {
		for _, m := range declared {
			if Overlaps(n.path, m.path) {
				return conflict("overlaps_mount", fmt.Sprintf("%s overlaps %s, the source of a mount declared on %s", n.what, m.path, m.by))
			}
		}
	}
	homes, err := homesRoots(ctx, tx, hostID)
	if err != nil {
		return err
	}
	for _, n := range added {
		for _, home := range homes {
			if Overlaps(n.path, home.path) {
				return conflict("overlaps_home", fmt.Sprintf("%s overlaps the host's homes root %s", n.what, home.path))
			}
		}
		var recorded bool
		if err := tx.QueryRow(ctx, `SELECT EXISTS (SELECT 1 FROM user_homes
			WHERE host_id = $1::uuid AND provider = 'local' AND `+sqlOverlaps("ref", "$2::text")+`)`,
			hostID, n.path).Scan(&recorded); err != nil {
			return fmt.Errorf("read managed homes: %w", err)
		}
		if recorded {
			return conflict("overlaps_home", n.what+" overlaps a managed home recorded for this host")
		}
	}
	if declaring {
		if homes, err = homesRoots(ctx, tx, ""); err != nil {
			return err
		}
		if err := judgeDeclared(declared, nil, homes); err != nil {
			return err
		}
	}
	for _, n := range added {
		if err := checkNotInUse(ctx, tx, boundSQL,
			"a runtime on this host may still be bound to a path that overlaps "+n.what, hostID, n.path); err != nil {
			return err
		}
	}
	if len(held)+len(added) > maxNamesPerHost {
		gives := ""
		if removed > 0 {
			gives = fmt.Sprintf(" and removes %d", removed)
		}
		return conflict("too_many_roots", fmt.Sprintf("the host has %d reserved names (drive roots and their aliases) and this write adds %d%s; the limit is %d. Removing an alias frees its name, and releasing a retired drive frees its root and aliases",
			len(held)+removed, len(added), gives, maxNamesPerHost))
	}
	return nil
}

// RecordRefused writes one library_drive.refused row when path is a reserved name of the host:
// the drive that declared it is the target, whichever drive the failed session carried. At most
// one an hour for the same drive, path and reason. A path that is no reserved name (any more)
// writes nothing. Not a drive write, so it takes no drive lock and no row lock.
func RecordRefused(ctx context.Context, pool *pgxpool.Pool, hostID, sessionID, path, reason string) error {
	tx, err := pool.Begin(ctx)
	if err != nil {
		return fmt.Errorf("begin drive refusal: %w", err)
	}
	defer tx.Rollback(ctx) //nolint:errcheck
	var id, name string
	var isAlias bool
	err = tx.QueryRow(ctx, `SELECT d.id::text, d.name, n <> d.host_path FROM `+namesSQL+`
		WHERE d.host_id = $1::uuid AND n = $2`, hostID, path).Scan(&id, &name, &isAlias)
	if errors.Is(err, pgx.ErrNoRows) {
		return nil
	}
	if err != nil {
		return fmt.Errorf("read refused drive: %w", err)
	}
	// Two sessions that fail together must write one row. The key is this drive's alone and is
	// the only lock taken, so it is in no lock order.
	if _, err := tx.Exec(ctx, `SELECT pg_advisory_xact_lock(hashtextextended('library_drive.refused:' || $1::text, 0))`, id); err != nil {
		return fmt.Errorf("lock drive refusals: %w", err)
	}
	var recent bool
	if err := tx.QueryRow(ctx, `SELECT EXISTS (SELECT 1 FROM admin_activity
		WHERE created_at > now() - interval '1 hour' AND action = 'library_drive.refused' AND target_id = $1
		  AND details->>'path' = $2 AND details->>'reason' = $3)`, id, path, reason).Scan(&recent); err != nil {
		return fmt.Errorf("read recent drive refusals: %w", err)
	}
	if recent {
		return nil
	}
	if err := recordTx(ctx, tx, "", "refused", id, map[string]any{"name": name, "host_id": hostID,
		"path": path, "is_alias": isAlias, "reason": reason, "session_id": sessionID}); err != nil {
		return err
	}
	return tx.Commit(ctx)
}
