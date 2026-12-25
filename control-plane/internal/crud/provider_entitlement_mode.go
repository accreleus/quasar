// #465: wizard entitlement-mode wire. EnsureProviderApp (internal/images/
// provider_app.go) grants subject_type='all' unconditionally on create and
// deliberately takes no mode parameter there (see that file) — the wizard's
// "who can see this" step runs after the app already exists, often as a
// separate request. This is that later call.
//
// Not layered on the generic grant/revoke surface (entitlements.go, keyed by
// app id) because the wizard only has the provider name, not an app_id — the
// provider app is created off-thread by the settings PATCH's
// EnsureLibraryProviders side effect. This endpoint resolves provider name to
// app id and applies the whole all/user/none state atomically server-side, or
// stores it for EnsureProviderApp when the app does not exist yet (#490).
package crud

import (
	"context"
	"errors"
	"fmt"
	"log/slog"
	"net/http"
	"strings"

	"github.com/jackc/pgx/v5"

	"github.com/accreleus/quasar/control-plane/internal/audit"
	"github.com/accreleus/quasar/control-plane/internal/httpx"
	"github.com/accreleus/quasar/control-plane/internal/images"
)

// The ProviderEntitlementMode vocabulary (control-api.md §Provider entitlement mode).
const (
	entitlementModeAll  = "all"
	entitlementModeUser = "user"
	entitlementModeNone = "none"
)

func validEntitlementMode(mode string) bool {
	switch mode {
	case entitlementModeAll, entitlementModeUser, entitlementModeNone:
		return true
	default:
		return false
	}
}

// findProviderAppID resolves a library_provider name to its app id, matching
// EnsureProviderApp's own normalization (lower-cased, trimmed). ErrNotFound
// covers both "no such provider" and "not enabled yet" — indistinguishable
// from the apps table alone.
//
// ORDER BY created_at ASC, id ASC: library_provider has no unique index
// (operators can set it by hand), so this picks a row deterministically if
// more than one app ever carries the same value.
func findProviderAppID(ctx context.Context, tx pgx.Tx, provider string) (string, error) {
	var appID string
	err := tx.QueryRow(ctx, `
		SELECT id::text FROM apps
		WHERE lower(library_provider) = lower($1)
		ORDER BY created_at ASC, id ASC
		LIMIT 1
	`, provider).Scan(&appID)
	if errors.Is(err, pgx.ErrNoRows) {
		return "", ErrNotFound
	}
	if err != nil {
		return "", fmt.Errorf("find provider app for %q: %w", provider, err)
	}
	return appID, nil
}

// setProviderEntitlementMode replaces the provider app's entire entitlement
// set with what mode implies: "all" -> one ('all', NULL) row; "user" -> one
// ('user', actorID) row (the acting admin, not a passed-in subject); "none" ->
// zero rows.
//
// Replace, not merge: this is a mode (radio button), not an incremental grant
// — setting "all" after hand-granting three users removes those grants, since
// 'all' subsumes them (control-api.md). Delete-then-insert in one transaction,
// same pattern as setAppLaunchProfiles, so a partial write can't leave the app
// over- or under-entitled.
//
// No app yet but a catalog image claims the provider: the mode is stored for
// EnsureProviderApp to apply at create and pending is true (amendment 21, #490).
// ErrNotFound only when neither exists.
//
// A non-empty appID means the mode committed, even alongside an error: only the
// read-back of items can fail after the commit. row is then its audit row.
func (s *store) setProviderEntitlementMode(ctx context.Context, provider, mode string, actorID *string) (appID string, items []Entitlement, pending bool, row auditRow, err error) {
	tx, err := s.pool.Begin(ctx)
	if err != nil {
		return "", nil, false, auditRow{}, fmt.Errorf("begin set provider entitlement mode: %w", err)
	}
	defer tx.Rollback(ctx) //nolint:errcheck — no-op after commit

	// Without it the app could be created with 'all' between our existence
	// check and the stored-mode write.
	if err := images.LockProviderApp(ctx, tx, provider); err != nil {
		return "", nil, false, auditRow{}, err
	}

	appID, err = findProviderAppID(ctx, tx, provider)
	if errors.Is(err, ErrNotFound) {
		var known bool
		if err := tx.QueryRow(ctx,
			`SELECT EXISTS (SELECT 1 FROM image_catalog WHERE lower(library_provider) = $1)`, provider).Scan(&known); err != nil {
			return "", nil, false, auditRow{}, fmt.Errorf("check catalog for provider %q: %w", provider, err)
		}
		if !known {
			return "", nil, false, auditRow{}, ErrNotFound
		}
		if _, err := tx.Exec(ctx, `
			INSERT INTO pending_provider_entitlement_modes (provider, mode, requested_by)
			VALUES ($1, $2, $3::uuid)
			ON CONFLICT (provider) DO UPDATE
			   SET mode = EXCLUDED.mode, requested_by = EXCLUDED.requested_by, requested_at = now()
		`, provider, mode, actorID); err != nil {
			return "", nil, false, auditRow{}, fmt.Errorf("store entitlement mode for %q: %w", provider, err)
		}
		if err := audit.RecordTx(ctx, tx, derefOr(actorID, ""), "app.entitlement.set_mode", "library_provider", provider,
			map[string]any{"provider": provider, "mode": mode, "pending": true}); err != nil {
			return "", nil, false, auditRow{}, err
		}
		if err := tx.Commit(ctx); err != nil {
			return "", nil, false, auditRow{}, fmt.Errorf("commit stored entitlement mode for %q: %w", provider, err)
		}
		return "", nil, true, auditRow{}, nil
	}
	if err != nil {
		return "", nil, false, auditRow{}, err
	}

	// A request stored before the app appeared is superseded by this one.
	if _, err := tx.Exec(ctx, `DELETE FROM pending_provider_entitlement_modes WHERE provider = $1`, provider); err != nil {
		return "", nil, false, auditRow{}, fmt.Errorf("clear stored entitlement mode for %q: %w", provider, err)
	}
	if _, err := tx.Exec(ctx, `DELETE FROM entitlements WHERE app_id::text = $1`, appID); err != nil {
		return "", nil, false, auditRow{}, fmt.Errorf("clear provider app entitlements for %q: %w", provider, err)
	}

	itemCount := 1
	switch mode {
	case entitlementModeAll:
		if _, err := tx.Exec(ctx, `
			INSERT INTO entitlements (subject_type, subject_id, app_id, granted_by, granted_by_user)
			VALUES ('all', NULL, $1::uuid, 'admin', $2::uuid)
		`, appID, actorID); err != nil {
			return "", nil, false, auditRow{}, fmt.Errorf("grant all-users entitlement for %q: %w", provider, err)
		}
	case entitlementModeUser:
		if actorID == nil {
			// Unreachable via HTTP (RequireAuth guarantees an identity); guarded so
			// a NULL subject_id fails here, not on the entitlements CHECK constraint.
			return "", nil, false, auditRow{}, fmt.Errorf("set provider entitlement mode to user: no acting admin in context")
		}
		if _, err := tx.Exec(ctx, `
			INSERT INTO entitlements (subject_type, subject_id, app_id, granted_by, granted_by_user)
			VALUES ('user', $2::uuid, $1::uuid, 'admin', $2::uuid)
		`, appID, actorID); err != nil {
			return "", nil, false, auditRow{}, fmt.Errorf("grant self-only entitlement for %q: %w", provider, err)
		}
	case entitlementModeNone:
		// Nothing to insert — the DELETE above already leaves it unentitled.
		itemCount = 0
	default:
		return "", nil, false, auditRow{}, fmt.Errorf("set provider entitlement mode: invalid mode %q", mode)
	}

	row.details = map[string]any{"provider": provider, "mode": mode, "item_count": itemCount}
	if row.id, err = audit.RecordTxID(ctx, tx, derefOr(actorID, ""), "app.entitlement.set_mode", "app", appID, row.details); err != nil {
		return "", nil, false, auditRow{}, err
	}
	if err := tx.Commit(ctx); err != nil {
		return "", nil, false, auditRow{}, fmt.Errorf("commit provider entitlement mode for %q: %w", provider, err)
	}

	rows, err := s.pool.Query(ctx, entitlementSelect+` WHERE e.app_id::text = $1
		ORDER BY (e.subject_type = 'all') DESC, u.username ASC, e.created_at ASC`, appID)
	if err != nil {
		return appID, nil, false, row, fmt.Errorf("read back provider entitlements for %q: %w", provider, err)
	}
	items, err = scanEntitlements(rows)
	if err != nil {
		return appID, nil, false, row, err
	}
	return appID, items, false, row, nil
}

// --- handler -------------------------------------------------------------

func (h *Handler) handleSetProviderEntitlementMode(w http.ResponseWriter, r *http.Request) {
	// Lower-cased to match EnsureProviderApp's normalization, echoed back the
	// same way so a caller never sees two spellings of one provider.
	provider := strings.ToLower(strings.TrimSpace(r.PathValue("provider")))
	if provider == "" {
		httpx.WriteError(w, http.StatusBadRequest, httpx.CodeValidationFailed, "provider must not be empty")
		return
	}
	var req struct {
		Mode string `json:"mode"`
	}
	if !decodeJSON(w, r, &req) {
		return
	}
	if !validEntitlementMode(req.Mode) {
		httpx.WriteError(w, http.StatusBadRequest, httpx.CodeValidationFailed,
			"mode must be all, user, or none")
		return
	}

	actor := actorID(r)
	appID, items, pending, row, err := h.store.setProviderEntitlementMode(r.Context(), provider, req.Mode, actor)
	if appID != "" {
		if err != nil {
			// The mode is in force, so this is a success with nothing to list: a
			// 500 would invite a retry of a change that already happened.
			slog.Warn("entitlement mode committed; read-back failed", "provider", provider, "err", err)
			items, err = []Entitlement{}, nil
		}
		// Committed, whatever the read-back said: the sweep must not depend on it.
		// "all" removes nobody's access to the provider app, so it stops nothing.
		if req.Mode != entitlementModeAll {
			h.endUnentitledSessions(r, appID, row)
		}
	}
	switch {
	case errors.Is(err, ErrNotFound):
		httpx.WriteError(w, http.StatusNotFound, httpx.CodeNotFound,
			"no library provider named "+provider+" in the image catalog")
		return
	case err != nil:
		httpx.WriteError(w, http.StatusInternalServerError, httpx.CodeInternal, "could not set entitlement mode")
		return
	}

	if pending {
		httpx.WriteJSON(w, http.StatusAccepted, map[string]any{
			"pending_entitlement_mode": map[string]any{
				"provider": provider,
				"mode":     req.Mode,
			},
		})
		return
	}

	httpx.WriteJSON(w, http.StatusOK, map[string]any{
		"entitlement_mode": map[string]any{
			"provider": provider,
			"app_id":   appID,
			"mode":     req.Mode,
			"items":    items,
		},
	})
}
