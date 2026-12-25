package agentws

import (
	"context"
	"testing"

	"github.com/accreleus/quasar/control-plane/internal/hostcfg"
)

// savedIdleTimeout leaves the harness host's database holding idle_timeout_secs
// at revision 1, as a dump taken before the agent's later changes would.
func (x *inventoryHarness) savedIdleTimeout(t *testing.T) {
	t.Helper()
	ctx := context.Background()
	if _, err := x.pool.Exec(ctx, `UPDATE hosts SET config_policy_confirmed_groups='["idle_timeout_secs"]'::jsonb,
		config_policy_ever_owned_groups='["idle_timeout_secs"]'::jsonb WHERE id=$1::uuid`, x.hostID); err != nil {
		t.Fatal(err)
	}
	if _, err := x.store.SavePolicy(ctx, x.hostID, "0", map[string]hostcfg.PolicyChoice{
		"idle_timeout_secs": {Source: "explicit", Value: float64(900)},
	}, nil); err != nil {
		t.Fatal(err)
	}
}

// #1875. The page is the agent's own shape (node-agent policy.rs inventory_page):
// one high-water entry per group it ever accepted, idle_timeout_secs always present.
func TestInventoryHighWaterAboveARestoredDatabaseAdvancesItsRevisions(t *testing.T) {
	x := newInventoryHarness(t)
	x.savedIdleTimeout(t)
	ctx := context.Background()
	page := x.page(t, "00000000-0000-4000-8000-000000000306", nil, nil,
		map[string]string{"idle_timeout_secs": "5", "gop": "3"}, []ConfigPolicyStateMsg{})
	if err := x.h.acceptPolicyInventoryPage(ctx, x.c, page); err != nil {
		t.Fatal(err)
	}
	if x.c.policyInventoryBlocked.Load() {
		t.Fatal("an adoptable high-water mark blocked the inventory")
	}
	view, err := x.store.GetPolicy(ctx, x.hostID)
	if err != nil {
		t.Fatal(err)
	}
	// The agent refuses revision < 5 for this group (stale_revision); 6 passes.
	if group := view.Groups["idle_timeout_secs"]; view.Revision != "6" || group.DesiredRevision != "6" || group.Status != "pending" {
		t.Fatalf("revision=%s group=%+v, want both at 6 and pending", view.Revision, group)
	}
	if gate, err := x.store.JournalGate(ctx, x.hostID); err != nil || gate != "complete" {
		t.Fatalf("journal gate = %q, err=%v", gate, err)
	}
}

// The database was restored below the mark and edited up to it before the agent
// came back: the journal holds other choices at revision 1 (revision_conflict).
func TestInventoryAtTheMarkWithOtherJournaledChoicesAdvancesTheRevision(t *testing.T) {
	x := newInventoryHarness(t)
	x.savedIdleTimeout(t)
	ctx := context.Background()
	page := x.page(t, "00000000-0000-4000-8000-000000000306", nil, nil, map[string]string{"idle_timeout_secs": "1"},
		[]ConfigPolicyStateMsg{x.entry(1, "idle_timeout_secs", "next_session")})
	if err := x.h.acceptPolicyInventoryPage(ctx, x.c, page); err != nil {
		t.Fatal(err)
	}
	view, err := x.store.GetPolicy(ctx, x.hostID)
	if err != nil {
		t.Fatal(err)
	}
	if group := view.Groups["idle_timeout_secs"]; view.Revision != "2" || group.DesiredRevision != "2" || group.Status != "pending" {
		t.Fatalf("revision=%s group=%+v, want both at 2 and pending", view.Revision, group)
	}
}

// An ordinary reconnect: the journal's entry at the mark is the database's own candidate.
func TestInventoryAtTheMarkWithTheSameJournaledChoicesChangesNothing(t *testing.T) {
	x := newInventoryHarness(t)
	x.savedIdleTimeout(t)
	ctx := context.Background()
	before, err := x.store.GetPolicy(ctx, x.hostID)
	if err != nil {
		t.Fatal(err)
	}
	entry := x.entry(1, "idle_timeout_secs", "next_session")
	entry.ContentSHA256 = *before.Groups["idle_timeout_secs"].DesiredDigest
	page := x.page(t, "00000000-0000-4000-8000-000000000306", nil, nil, map[string]string{"idle_timeout_secs": "1"},
		[]ConfigPolicyStateMsg{entry})
	if err := x.h.acceptPolicyInventoryPage(ctx, x.c, page); err != nil {
		t.Fatal(err)
	}
	view, err := x.store.GetPolicy(ctx, x.hostID)
	if err != nil {
		t.Fatal(err)
	}
	if group := view.Groups["idle_timeout_secs"]; view.Revision != "1" || group.DesiredRevision != "1" {
		t.Fatalf("revision=%s group=%+v, want nothing moved", view.Revision, group)
	}
}

func TestInventoryHighWaterNearTheEndOfBigintKeepsTheJournalGated(t *testing.T) {
	for _, mark := range []string{"9223372036854775806", "18446744073709551615"} {
		t.Run(mark, func(t *testing.T) {
			x := newInventoryHarness(t)
			x.savedIdleTimeout(t)
			ctx := context.Background()
			page := x.page(t, "00000000-0000-4000-8000-000000000306", nil, nil,
				map[string]string{"idle_timeout_secs": mark}, []ConfigPolicyStateMsg{})
			if err := x.h.acceptPolicyInventoryPage(ctx, x.c, page); err != nil {
				t.Fatal(err)
			}
			if !x.c.policyInventoryUnknown || !x.c.policyInventoryBlocked.Load() {
				t.Fatalf("unknown=%v blocked=%v", x.c.policyInventoryUnknown, x.c.policyInventoryBlocked.Load())
			}
			x.assertStillRestricted(t)
			view, err := x.store.GetPolicy(ctx, x.hostID)
			if err != nil {
				t.Fatal(err)
			}
			if group := view.Groups["idle_timeout_secs"]; view.Revision != "1" || group.DesiredRevision != "1" {
				t.Fatalf("revision=%s group=%+v, want nothing moved", view.Revision, group)
			}
		})
	}
}
