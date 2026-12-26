package agentws

import (
	"context"
	"fmt"
	"io"
	"log/slog"
	"strconv"
	"testing"
	"time"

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
	t.Parallel()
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
	t.Parallel()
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
	t.Parallel()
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
	t.Parallel()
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

// #1875 over the socket: the database was restored to before every gop edit of an
// agent whose journal took gop up to revision 7. The next edit must reach the
// agent above that mark, and the agent's acceptance must be recorded.
func TestRestoredHostTakesTheNextEditAboveTheAgentMark(t *testing.T) {
	t.Parallel()
	pool := testPool(t)
	store := hostcfg.NewStore(pool)
	ctx := context.Background()
	h := NewHandler(pool, slog.New(slog.NewTextHandler(io.Discard, nil)), nil, nil, nil, store, nil)
	t.Cleanup(h.Close)
	const mark = 7
	agent, _ := connectTypedAgentAt(t, pool, h, hostcfg.NextSessionPolicyGroups(), nil,
		map[string]string{"idle_timeout_secs": "0", "gop": strconv.Itoa(mark)})
	view, err := store.GetPolicy(ctx, agent.hostID)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := store.SavePolicy(ctx, agent.hostID, view.Revision, map[string]hostcfg.PolicyChoice{
		"gop": {Source: "explicit", Value: policyExplicit["gop"]},
	}, nil); err != nil {
		t.Fatal(err)
	}
	offer := agent.collectOffers(t, 1)["gop"]
	// The agent answers stale_revision below its mark and revision_conflict at it.
	if revision, err := strconv.ParseInt(fmt.Sprint(offer["revision"]), 10, 64); err != nil || revision <= mark {
		t.Fatalf("offer revision %v is not above the agent's mark %d (%v)", offer["revision"], mark, err)
	}
	agent.send(t, map[string]any{
		"type": "config_policy_state", "attempt_id": offer["attempt_id"], "host_id": agent.hostID,
		"group": "gop", "revision": offer["revision"], "content_sha256": offer["content_sha256"], "scope": "next_session",
		"grant_boot_incarnation": offer["boot_incarnation"], "grant_connection_incarnation": offer["connection_incarnation"],
		"journal_sequence": "1", "phase": "applied", "active_scope": "next_session", "error": nil,
		"evidence": map[string]any{
			"revision": offer["revision"], "content_sha256": offer["content_sha256"], "resolved_settings": offer["resolved_settings"],
			"agent_process_id": "4242", "observed_at": time.Now().UTC().Format(time.RFC3339), "evidence_ids": []string{},
		},
	})
	waitUntil(t, "the agent's acceptance recorded", func() bool {
		view, err := store.GetPolicy(ctx, agent.hostID)
		return err == nil && view.Groups["gop"].Status == "applied" && view.Groups["gop"].DesiredRevision == fmt.Sprint(offer["revision"])
	})
}
