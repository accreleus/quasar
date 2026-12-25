package crud

import (
	"context"
	"testing"

	"github.com/accreleus/quasar/control-plane/internal/audit/audittest"
)

// TestDeletesAndAccessChangesCommitWithTheirAuditRow (#1856): with the audit insert
// refused the change must not stand; with it allowed, exactly one row is written.
func TestDeletesAndAccessChangesCommitWithTheirAuditRow(t *testing.T) {
	ctx := context.Background()
	const (
		apps         = `SELECT count(*) FROM apps`
		hosts        = `SELECT count(*) FROM hosts`
		presets      = `SELECT count(*) FROM runtime_presets`
		entitlements = `SELECT count(*) FROM entitlements`
	)
	for _, tc := range []struct {
		action string
		rows   string // what the change adds to or removes from
		before int
		after  int
		setup  string // $1 = the app; returns the id the change acts on
		change func(s *store, ids basicIDs, id string) error
		target func(ids basicIDs, id string) string
	}{
		{
			action: "app.delete", rows: apps, before: 1, after: 0,
			change: func(s *store, ids basicIDs, _ string) error {
				_, err := s.deleteApp(ctx, ids.userID, ids.appID, false)
				return err
			},
			target: func(ids basicIDs, _ string) string { return ids.appID },
		},
		{
			action: "host.delete", rows: hosts, before: 1, after: 0,
			change: func(s *store, ids basicIDs, _ string) error {
				_, err := s.deleteHost(ctx, ids.userID, ids.hostID)
				return err
			},
			target: func(ids basicIDs, _ string) string { return ids.hostID },
		},
		{
			action: "runtime_preset.delete", rows: presets, before: 1, after: 0,
			setup: `INSERT INTO runtime_presets (name, image) SELECT 'p-' || $1::text, 'img' RETURNING id::text`,
			change: func(s *store, ids basicIDs, id string) error {
				return s.deleteRuntimePreset(ctx, ids.userID, id)
			},
			target: func(_ basicIDs, id string) string { return id },
		},
		{
			action: "app.entitlement.grant", rows: entitlements, before: 0, after: 1,
			change: func(s *store, ids basicIDs, _ string) error {
				_, err := s.grantEntitlement(ctx, ids.appID, "user", &ids.userID, &ids.userID)
				return err
			},
			target: func(ids basicIDs, _ string) string { return ids.appID },
		},
		{
			action: "app.entitlement.revoke", rows: entitlements, before: 1, after: 0,
			setup: `INSERT INTO entitlements (subject_type, app_id, granted_by) VALUES ('all', $1::uuid, 'admin') RETURNING id::text`,
			change: func(s *store, ids basicIDs, id string) error {
				_, err := s.revokeEntitlement(ctx, ids.userID, ids.appID, id)
				return err
			},
			target: func(ids basicIDs, _ string) string { return ids.appID },
		},
		{
			action: "app.entitlement.set_mode", rows: entitlements, before: 1, after: 0,
			setup: `WITH p AS (UPDATE apps SET library_provider = 'steam' WHERE id = $1::uuid RETURNING id)
				INSERT INTO entitlements (subject_type, app_id, granted_by) SELECT 'all', id, 'admin' FROM p RETURNING id::text`,
			change: func(s *store, ids basicIDs, _ string) error {
				_, _, _, _, err := s.setProviderEntitlementMode(ctx, "steam", entitlementModeNone, &ids.userID)
				return err
			},
			target: func(ids basicIDs, _ string) string { return ids.appID },
		},
	} {
		t.Run(tc.action, func(t *testing.T) {
			pool := testPool(t)
			s := &store{pool: pool}
			ids := seedBasic(t, pool)
			var id string
			if tc.setup != "" {
				mustExec(t, pool.QueryRow(ctx, tc.setup, ids.appID).Scan(&id))
			}
			count := func() (n int) {
				t.Helper()
				mustExec(t, pool.QueryRow(ctx, tc.rows).Scan(&n))
				return n
			}

			lift := audittest.Refuse(t, pool, tc.action)
			if err := tc.change(s, ids, id); err == nil {
				t.Error("the change succeeded without its audit record")
			}
			if n := count(); n != tc.before {
				t.Errorf("%d rows after the refused change, want %d", n, tc.before)
			}

			lift()
			mustExec(t, tc.change(s, ids, id))
			if n := count(); n != tc.after {
				t.Errorf("%d rows after the change, want %d", n, tc.after)
			}
			if n := audittest.Count(t, pool, tc.action, tc.target(ids, id)); n != 1 {
				t.Errorf("%d audit rows, want 1", n)
			}
		})
	}
}
