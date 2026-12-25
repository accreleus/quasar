package library

import (
	"context"
	"testing"

	"github.com/accreleus/quasar/control-plane/internal/audit/audittest"
)

// #1856: an Ignore revokes entitlements, so it does not stand without its audit row.
func TestSetRuleRollsBackWhenAuditFails(t *testing.T) {
	pool := testDB(t)
	f := newFixture(t, pool)
	ctx := context.Background()
	entries := []ReportEntry{{ExternalID: "517710", Name: "Redout: Enhanced Edition"}}
	_, err := f.store.Reconcile(ctx, f.claimedScan(t, f.user), f.host, entries, nil, testInterval)
	must(t, err)
	must(t, execT(ctx, pool, `DELETE FROM admin_activity`))

	lift := audittest.Refuse(t, pool, "app.library.rule.set")
	if _, err := f.store.SetRule(ctx, f.parent, SourceSteam, "517710", RuleIgnore, "", &f.user); err == nil {
		t.Error("the Ignore succeeded without its audit record")
	}
	tileID, enabled, _ := f.tile(t, "517710")
	if _, has := f.entitlementGrantedBy(t, f.user, tileID); !enabled || !has {
		t.Errorf("after the refused Ignore: tile enabled = %v, entitlement kept = %v, want both", enabled, has)
	}

	lift()
	_, err = f.store.SetRule(ctx, f.parent, SourceSteam, "517710", RuleIgnore, "", &f.user)
	must(t, err)
	lift = audittest.Refuse(t, pool, "app.library.rule.delete")
	if err := f.store.DeleteRule(ctx, f.parent, SourceSteam, "517710", &f.user); err == nil {
		t.Error("the rule was deleted without its audit record")
	}
	if n := countT(t, pool, `SELECT count(*) FROM library_appid_rules WHERE parent_app_id=$1::uuid`, f.parent); n != 1 {
		t.Errorf("%d rules after the refused delete, want 1", n)
	}
	lift()
	must(t, f.store.DeleteRule(ctx, f.parent, SourceSteam, "517710", &f.user))
	for _, action := range []string{"app.library.rule.set", "app.library.rule.delete"} {
		if n := audittest.Count(t, pool, action, f.parent); n != 1 {
			t.Errorf("%d %s rows, want 1", n, action)
		}
	}
}
