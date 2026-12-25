package images

import (
	"context"
	"crypto/rand"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"

	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/pgconn"

	"github.com/accreleus/quasar/control-plane/internal/audit"
)

// dbExecutor is the narrow surface both *pgxpool.Pool and pgx.Tx satisfy, so
// register reconciliation (ensure.go) can run its upsert-loop-plus-demote
// sequence inside one transaction while every other caller keeps passing the
// pool directly.
type dbExecutor interface {
	Exec(ctx context.Context, sql string, args ...any) (pgconn.CommandTag, error)
	QueryRow(ctx context.Context, sql string, args ...any) pgx.Row
	Query(ctx context.Context, sql string, args ...any) (pgx.Rows, error)
}

// host_images persistence, shared by the Ensurer (writer, from image_state and
// register reconciliation) and Store.Envelope (reader, hosts[]).
//
// Every write is guarded by `WHERE EXISTS (SELECT 1 FROM image_catalog …)`
// rather than catching the FK violation: agent-api.md says an unknown
// image_id is dropped, not stored, and an FK error would need string-matching
// to tell apart from a real DB failure.

// hostImageStates are the states host_images accepts (migration 0055 CHECK).
// Anything else is dropped rather than surfacing as a DB error. `building` is
// accepted for the P4 template-build amendment even though no P2 agent sends it.

// maxStoredImageError bounds any error message written into host_images.error,
// independent of any bound the agentws wire layer applies: sendEnsure's
// ack{ok:false} path reads res.Error from our own ack decode, which never
// passes through the handler's image_state validation.
const maxStoredImageError = 300

func truncateImageError(s string) string {
	return audit.TruncateBytes(s, maxStoredImageError)
}

var hostImageStates = map[string]bool{
	"absent":   true,
	"pulling":  true,
	"building": true,
	"ready":    true,
	"failed":   true,
}

// lockReportingHost takes the host row before a report's host_images and history rows (lock
// order: crud deleteHost); a first row's FK takes it anyway.
func lockReportingHost(ctx context.Context, db dbExecutor, hostID string) error {
	err := db.QueryRow(ctx, `SELECT 1 FROM hosts WHERE id::text = $1 FOR KEY SHARE`, hostID).Scan(new(int))
	if errors.Is(err, pgx.ErrNoRows) {
		return nil // deleted: the upsert's FK refuses the report
	}
	return err
}

// upsertHostImage records one (host, image) presence report. bytes is a
// pointer so "unknown" stays NULL, never a fabricated 0. Returns whether a row
// was actually written — false means the image_id isn't in image_catalog and
// the report was dropped.
//
// bytes is state-dependent, not a flat COALESCE: 'absent' clears it to NULL (a
// prior download's size is now wrong, not merely unknown); 'ready' stores
// exactly what was reported, NULL if the agent sent none, rather than
// carrying forward a stale mid-pull figure; every other state COALESCEs so an
// omitted bytes on a progress report doesn't erase the last known figure.
func upsertHostImage(ctx context.Context, db dbExecutor, hostID, imageID, version, state, errMsg string, bytes *int64) (bool, error) {
	tag, err := db.Exec(ctx, `
		INSERT INTO host_images (host_id, image_id, version, state, error, bytes, updated_at)
		SELECT $1::uuid, $2, $3, $4, $5, $6, now()
		WHERE EXISTS (SELECT 1 FROM image_catalog WHERE id = $2)
		ON CONFLICT (host_id, image_id) DO UPDATE SET
			version    = EXCLUDED.version,
			state      = EXCLUDED.state,
			error      = EXCLUDED.error,
			bytes      = CASE
				WHEN EXCLUDED.state = 'absent' THEN NULL
				WHEN EXCLUDED.state = 'ready'  THEN EXCLUDED.bytes
				ELSE COALESCE(EXCLUDED.bytes, host_images.bytes)
			END,
			updated_at = now()
	`, hostID, imageID, version, state, errMsg, bytes)
	if err != nil {
		return false, fmt.Errorf("upsert host_images host=%s image=%s: %w", hostID, imageID, err)
	}
	return tag.RowsAffected() > 0, nil
}

// successfulVersionWouldChange reports whether a ready current adoption would
// advance this host's retained version set. Call it in the same transaction as
// recordSuccessfulVersion, then publish the identity change after commit.
func successfulVersionWouldChange(ctx context.Context, db dbExecutor, hostID, imageID, version string) (bool, error) {
	var currentVersion string
	err := db.QueryRow(ctx, `SELECT current_version FROM host_image_success_history
		WHERE host_id=$1::uuid AND image_id=$2`, hostID, imageID).Scan(&currentVersion)
	if err != nil && !errors.Is(err, pgx.ErrNoRows) {
		return false, err
	}
	if err == nil && currentVersion == version {
		return false, nil
	}
	var matchingAdoption bool
	if err := db.QueryRow(ctx, `SELECT EXISTS(SELECT 1 FROM installed_images
		WHERE image_id=$1 AND version=$2)`, imageID, version).Scan(&matchingAdoption); err != nil {
		return false, err
	}
	return matchingAdoption, nil
}

// recordSuccessfulVersion advances retention history only for a current,
// adopted immutable version the authenticated agent reports ready. The
// identity includes frozen registry or template build inputs. A same-version
// reinstall with different bits is ambiguous on the agent wire and therefore
// cannot replace verified history. The caller uses the same transaction as inventory
// ingestion so history cannot advance if that observation rolls back.
func recordSuccessfulVersion(ctx context.Context, db dbExecutor, hostID, imageID, version string) error {
	if version == "" {
		return nil
	}
	_, err := db.Exec(ctx, `
		INSERT INTO host_image_success_history
		    (host_id,image_id,current_version,current_identity,previous_version,previous_identity,verified_at)
		SELECT $1::uuid, ii.image_id, ii.version,
		       jsonb_build_object('registry_ref',ii.registry_ref,'local_tag',ii.local_tag,
		         'context_repo',ii.context_repo,'context_sha',ii.context_sha,
		         'dockerfile',ii.dockerfile,'build_args',ii.build_args),
		       NULL, NULL, now()
		FROM installed_images ii
		WHERE ii.image_id=$2 AND ii.version=$3
		ON CONFLICT (host_id,image_id) DO UPDATE SET
		  previous_version=CASE
		    WHEN host_image_success_history.current_version<>EXCLUDED.current_version
		    THEN host_image_success_history.current_version
		    ELSE host_image_success_history.previous_version END,
		  previous_identity=CASE
		    WHEN host_image_success_history.current_version<>EXCLUDED.current_version
		    THEN host_image_success_history.current_identity
		    ELSE host_image_success_history.previous_identity END,
		  current_version=CASE
		    WHEN host_image_success_history.current_version<>EXCLUDED.current_version
		    THEN EXCLUDED.current_version ELSE host_image_success_history.current_version END,
		  current_identity=CASE
		    WHEN host_image_success_history.current_version<>EXCLUDED.current_version
		    THEN EXCLUDED.current_identity ELSE host_image_success_history.current_identity END,
		  verified_at=CASE
		    WHEN host_image_success_history.current_version<>EXCLUDED.current_version
		      OR host_image_success_history.current_identity=EXCLUDED.current_identity
		    THEN EXCLUDED.verified_at ELSE host_image_success_history.verified_at END
	`, hostID, imageID, version)
	if err != nil {
		return fmt.Errorf("record successful image version host=%s image=%s: %w", hostID, imageID, err)
	}
	return nil
}

// demoteUnreportedImages makes a new connection's inventory authoritative for
// the states named by the caller. An omitted ready image is absent for launch;
// omitted pulling/building is no longer current-connection progress and must
// be dispatchable again. Older agents without inventory demote only progress,
// retaining their signed legacy ready behavior. Version is kept for diagnosis.
//
// Returns the demoted ids so the caller can also clear their retry-failure
// counters.
func demoteUnreportedImages(ctx context.Context, db dbExecutor, hostID string, reported, states []string) ([]string, error) {
	if reported == nil {
		reported = []string{}
	}
	rows, err := db.Query(ctx, `
		UPDATE host_images
		   SET state = 'absent', error = '', updated_at = now()
		 WHERE host_id = $1::uuid
		   AND state = ANY($3::text[])
		   AND image_id <> ALL($2::text[])
		RETURNING image_id
	`, hostID, reported, states)
	if err != nil {
		return nil, fmt.Errorf("demote unreported host_images for host=%s: %w", hostID, err)
	}
	defer rows.Close()
	var demoted []string
	for rows.Next() {
		var id string
		if err := rows.Scan(&id); err != nil {
			return nil, fmt.Errorf("scan demoted host_images row for host=%s: %w", hostID, err)
		}
		demoted = append(demoted, id)
	}
	if err := rows.Err(); err != nil {
		return nil, fmt.Errorf("iterate demoted host_images for host=%s: %w", hostID, err)
	}
	return demoted, nil
}

// hostHasImage: version equality is part of the test — a host holding the
// previous version must be re-ensured.
func hostHasImage(ctx context.Context, db dbExecutor, hostID, imageID, version string) (bool, error) {
	var ok bool
	if err := db.QueryRow(ctx, `
		SELECT EXISTS (
			SELECT 1 FROM host_images
			WHERE host_id = $1::uuid AND image_id = $2 AND state = 'ready' AND version = $3
		)`, hostID, imageID, version).Scan(&ok); err != nil {
		return false, fmt.Errorf("read host_images host=%s image=%s: %w", hostID, imageID, err)
	}
	return ok, nil
}

// imageRemoving is the durable gate shared by operator Retry and delayed
// preparation dispatch. Missing rows are idle until a cleanup attempt creates
// its fence; a database error fails closed.
func imageRemoving(ctx context.Context, db dbExecutor, hostID, imageID string) (bool, error) {
	var removing bool
	err := db.QueryRow(ctx, `SELECT EXISTS(SELECT 1 FROM host_image_operation_fences
		WHERE host_id=$1::uuid AND image_id=$2 AND state='removing')`, hostID, imageID).Scan(&removing)
	if err != nil {
		return false, fmt.Errorf("read image operation fence host=%s image=%s: %w", hostID, imageID, err)
	}
	return removing, nil
}

// A normal reconciliation never restarts a failed current-version pull. Its
// bounded retry ladder owns that work; after exhaustion only an explicit
// operator Retry may re-arm it. A newer adopted version is new work and may
// proceed independently of the old failure.
func hostNeedsImage(ctx context.Context, db dbExecutor, hostID, imageID, version string) (bool, error) {
	var state, currentVersion string
	err := db.QueryRow(ctx, `SELECT state,version FROM host_images
		WHERE host_id=$1::uuid AND image_id=$2`, hostID, imageID).Scan(&state, &currentVersion)
	if errors.Is(err, pgx.ErrNoRows) {
		return true, nil
	}
	if err != nil {
		return false, fmt.Errorf("read host image requirement host=%s image=%s: %w", hostID, imageID, err)
	}
	if currentVersion == "" && (state == "ready" || state == "failed" || state == "pulling" || state == "building") {
		// A legacy agent cannot label its progress with a version. Treat it as
		// current only on this connection; register reconciliation demotes old
		// progress before the next connection's ensure scan.
		return false, nil
	}
	if currentVersion == version && (state == "ready" || state == "pulling" || state == "building" || state == "failed") {
		return false, nil
	}
	return true, nil
}

// installedImage is one row of the ensure set: an adopted image plus what the
// agent needs to make it present — a registry ref (image_ensure) or a build
// context (image_build). Exactly one of RegistryRef/LocalTag is non-empty for
// any dispatched row; the ensure worker branches on LocalTag, not Kind (Kind
// is for logging only).
type installedImage struct {
	ImageID     string
	Version     string
	RegistryRef string // prebuilt: digest-form ref frozen at adoption
	Kind        string // "prebuilt" | "template", for logging
	LocalTag    string // template: CP-assigned build tag frozen at adoption
	ContextRepo string // template: "owner/name" build-context repo, frozen at adoption
	ContextSHA  string // template: commit sha the build context is pinned to, frozen at adoption
	Dockerfile  string // template: manifest dockerfile path, frozen at adoption
	BuildArgs   json.RawMessage
}

// installedNonLazyQuery is the SELECT installedNonLazy and adoptionFor share.
// Every build-defining input is read from installed_images (frozen at
// adoption), never live image_catalog — the template twin of the #440
// fleet-split bug: a later sync could otherwise rebuild different bits under
// the adopted version. The join supplies only ic.kind, for logging; the build
// never reads the catalog once an adoption exists. An empty frozen ContextSHA
// shouldn't normally occur (Install/Update refuse an unresolved one), but
// every dispatch site treats it as "skip and log", never a panic.
const installedNonLazyQuery = `
	SELECT ii.image_id, ii.version, ii.registry_ref, ic.kind, ii.local_tag,
	       ii.context_repo, ii.context_sha, ii.dockerfile, ii.build_args
	FROM installed_images ii
	JOIN image_catalog ic ON ic.id = ii.image_id`

// scanInstalledImage scans one row of installedNonLazyQuery's column list.
func scanInstalledImage(row pgx.Row) (installedImage, error) {
	var (
		ii        installedImage
		buildArgs []byte
	)
	if err := row.Scan(&ii.ImageID, &ii.Version, &ii.RegistryRef, &ii.Kind, &ii.LocalTag,
		&ii.ContextRepo, &ii.ContextSHA, &ii.Dockerfile, &buildArgs); err != nil {
		return installedImage{}, err
	}
	ii.BuildArgs = buildArgs
	return ii, nil
}

// installedNonLazy lists the images this instance has adopted eagerly. A lazy
// row is excluded (pulled/built on demand), and so is a row with neither a
// concrete registry_ref nor local_tag (a defensive floor — Install refuses an
// unresolved digest/context).
//
// registry_ref/local_tag come from installed_images, not image_catalog: both
// catalog columns move on every sync, but the version dispatched is the
// adopted version frozen at install. Reading the catalog's columns would let a
// sync move the ref out from under an unchanged version, splitting the fleet.
func installedNonLazy(ctx context.Context, db dbExecutor) ([]installedImage, error) {
	rows, err := db.Query(ctx, installedNonLazyQuery+`
		WHERE ii.lazy = false
		  AND (
		        (ii.registry_ref IS NOT NULL AND ii.registry_ref <> '')
		     OR (ii.local_tag IS NOT NULL AND ii.local_tag <> '')
		      )
		ORDER BY ii.image_id
	`)
	if err != nil {
		return nil, fmt.Errorf("query installed_images: %w", err)
	}
	defer rows.Close()
	var out []installedImage
	for rows.Next() {
		ii, err := scanInstalledImage(rows)
		if err != nil {
			return nil, fmt.Errorf("scan installed_images row: %w", err)
		}
		out = append(out, ii)
	}
	if err := rows.Err(); err != nil {
		return nil, fmt.Errorf("iterate installed_images: %w", err)
	}
	return out, nil
}

// requiredImagesForHost derives RH05 preparation intent from committed app
// placement and the immutable adoption reference. The DISTINCT/EXISTS form is
// the union across canonical and derived apps sharing one adopted image. A
// custom app participates by referring to the same adopted image; an image
// not in installed_images is unmanaged and receives no command. Offline hosts
// retain the same durable requirement for their next authenticated reconnect.
func requiredImagesForHost(ctx context.Context, db dbExecutor, hostID string) ([]installedImage, error) {
	// The effective-image expression is also used by crud.appPlacementView;
	// status and dispatch must choose the same app override/preset fallback.
	rows, err := db.Query(ctx, installedNonLazyQuery+`
		WHERE ii.lazy = false
		  AND EXISTS (SELECT 1 FROM hosts h WHERE h.id=$1::uuid)
		  AND ((ii.registry_ref IS NOT NULL AND ii.registry_ref <> '')
		    OR (ii.local_tag IS NOT NULL AND ii.local_tag <> ''))
		  AND EXISTS (
		    SELECT 1 FROM apps a
		    JOIN apps effective ON effective.id=COALESCE(a.parent_app_id,a.id)
		    JOIN app_placement ap ON ap.app_id=effective.id
		    LEFT JOIN runtime_presets rp ON rp.id=effective.runtime_preset_id
		    CROSS JOIN LATERAL (SELECT CASE
		      WHEN jsonb_typeof(effective.runtime_spec->'image')='string'
		        AND effective.runtime_spec->>'image'<>''
		      THEN effective.runtime_spec->>'image' ELSE NULLIF(rp.image,'') END AS image_ref) effective_image
		    WHERE a.enabled AND effective.enabled
		      AND (effective_image.image_ref=ii.registry_ref
		        OR effective_image.image_ref=ii.local_tag)
		      AND (ap.mode='all_eligible' OR EXISTS (
		        SELECT 1 FROM app_placement_hosts aph
		        WHERE aph.app_id=ap.app_id AND aph.host_id=$1::uuid)))
		ORDER BY ii.image_id`, hostID)
	if err != nil {
		return nil, fmt.Errorf("query required images for host=%s: %w", hostID, err)
	}
	defer rows.Close()
	var out []installedImage
	for rows.Next() {
		img, err := scanInstalledImage(rows)
		if err != nil {
			return nil, fmt.Errorf("scan required image host=%s: %w", hostID, err)
		}
		out = append(out, img)
	}
	if err := rows.Err(); err != nil {
		return nil, fmt.Errorf("iterate required images host=%s: %w", hostID, err)
	}
	return out, nil
}

func requiredAdoptionForHost(ctx context.Context, db dbExecutor, hostID, imageID string) (installedImage, bool, error) {
	images, err := requiredImagesForHost(ctx, db, hostID)
	if err != nil {
		return installedImage{}, false, err
	}
	for _, img := range images {
		if img.ImageID == imageID {
			return img, true, nil
		}
	}
	return installedImage{}, false, nil
}

// adoptionState is what adoptionFor reports about one image's current adoption.
type adoptionState int

const (
	adoptionActive adoptionState = iota // adopted, non-lazy, with a concrete ref to pull
	adoptionLazy                        // adopted but not eagerly pushed (lazy, or no concrete ref)
	adoptionAbsent                      // no installed_images row: desired state is "not present"
)

// adoptionFor reads the current adoption for imageID. The ensure worker calls
// this immediately before dispatching, so an ensure queued behind another op
// reflects the adoption as it is now — an image uninstalled meanwhile
// resolves to adoptionAbsent (becomes a remove), never a resurrection.
func adoptionFor(ctx context.Context, db dbExecutor, imageID string) (installedImage, adoptionState, error) {
	// installedNonLazyQuery doesn't carry `lazy` (already filtered lazy=false);
	// read it separately so a lazy row reports as adoptionLazy with no third
	// query shape.
	var lazy bool
	err := db.QueryRow(ctx, `SELECT lazy FROM installed_images WHERE image_id = $1`, imageID).Scan(&lazy)
	if errors.Is(err, pgx.ErrNoRows) {
		return installedImage{}, adoptionAbsent, nil
	}
	if err != nil {
		return installedImage{}, adoptionAbsent, fmt.Errorf("read adoption lazy image=%s: %w", imageID, err)
	}
	if lazy {
		return installedImage{}, adoptionLazy, nil
	}
	ii, err := scanInstalledImage(db.QueryRow(ctx, installedNonLazyQuery+` WHERE ii.image_id = $1`, imageID))
	if errors.Is(err, pgx.ErrNoRows) {
		return installedImage{}, adoptionAbsent, nil
	}
	if err != nil {
		return installedImage{}, adoptionAbsent, fmt.Errorf("read adoption image=%s: %w", imageID, err)
	}
	if ii.RegistryRef == "" && ii.LocalTag == "" {
		return installedImage{}, adoptionLazy, nil // nothing concrete to dispatch; treat like lazy
	}
	return ii, adoptionActive, nil
}

// newCmdID generates a command id for ack correlation (agent-api.md requires
// only per-connection uniqueness). Returns an error rather than swallowing
// one: an ignored rand.Read failure would yield colliding all-zero ids and
// cross-command ack confusion.
func newCmdID() (string, error) {
	b := make([]byte, 12)
	if _, err := rand.Read(b); err != nil {
		return "", fmt.Errorf("generate command id: %w", err)
	}
	return hex.EncodeToString(b), nil
}
