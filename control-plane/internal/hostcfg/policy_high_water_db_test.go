package hostcfg

import (
	"context"
	"errors"
	"strings"
	"testing"

	"github.com/jackc/pgx/v5/pgxpool"
)

// highWaterHost is a host whose database holds idle_timeout_secs at revision 1
// and whose journal gate is pending on the returned connection.
func highWaterHost(t *testing.T) (*pgxpool.Pool, *Store, string, string) {
	t.Helper()
	pool := testPool(t)
	store := NewStore(pool)
	hostID := seedHost(t, pool)
	confirmPolicyGroups(t, pool, hostID, "idle_timeout_secs")
	ctx := context.Background()
	if _, err := store.SavePolicy(ctx, hostID, "0", map[string]PolicyChoice{
		"idle_timeout_secs": {Source: "explicit", Value: float64(900)},
	}, nil); err != nil {
		t.Fatal(err)
	}
	if _, err := store.StartRH05Boot(ctx); err != nil {
		t.Fatal(err)
	}
	connection := "00000000-0000-4000-8000-000000001875"
	if err := store.BeginJournalReconciliation(ctx, hostID, connection); err != nil {
		t.Fatal(err)
	}
	return pool, store, hostID, connection
}

func idleGroup(t *testing.T, store *Store, hostID string) (string, PolicyGroup) {
	t.Helper()
	view, err := store.GetPolicy(context.Background(), hostID)
	if err != nil {
		t.Fatal(err)
	}
	return view.Revision, view.Groups["idle_timeout_secs"]
}

// #1875: a restored database is behind the agent's journal, and the agent refuses
// an offer below its per-group mark.
func TestRestoredDatabaseTakesARevisionAboveTheAgentHighWater(t *testing.T) {
	pool, store, hostID, connection := highWaterHost(t)
	ctx := context.Background()
	_, before := idleGroup(t, store, hostID)
	marks := map[string]string{"idle_timeout_secs": "7", "gop": "9"}

	advanced, err := store.AdvancePolicyPastHighWater(ctx, hostID, connection, marks, nil)
	if err != nil || !advanced {
		t.Fatalf("advance: advanced=%v err=%v", advanced, err)
	}
	revision, group := idleGroup(t, store, hostID)
	if revision != "10" || group.DesiredRevision != "10" || group.Status != "pending" {
		t.Fatalf("revision=%s group=%+v, want both at 10 and pending", revision, group)
	}
	if group.DesiredDigest == nil || before.DesiredDigest == nil || *group.DesiredDigest == *before.DesiredDigest {
		t.Fatalf("digest was not recomputed for the new revision: before=%v after=%v", before.DesiredDigest, group.DesiredDigest)
	}
	var obligation int64
	if err := pool.QueryRow(ctx, `SELECT revision FROM host_reconcile_obligations
		WHERE host_id=$1::uuid AND kind='setting' AND resource_key='idle_timeout_secs'`, hostID).Scan(&obligation); err != nil || obligation != 10 {
		t.Fatalf("obligation revision=%d err=%v", obligation, err)
	}
	var value float64
	if err := pool.QueryRow(ctx, `SELECT explicit_value::text::float8 FROM host_setting_choices
		WHERE host_id=$1::uuid AND key='idle_timeout_secs'`, hostID).Scan(&value); err != nil || value != 900 {
		t.Fatalf("saved value changed: %v err=%v", value, err)
	}

	again, err := store.AdvancePolicyPastHighWater(ctx, hostID, connection, marks, nil)
	if err != nil || again {
		t.Fatalf("repeat advance: advanced=%v err=%v", again, err)
	}
	if revision, _ := idleGroup(t, store, hostID); revision != "10" {
		t.Fatalf("repeat moved the revision to %s", revision)
	}
	// The next change lands above every mark, gop's included.
	view, err := store.SavePolicy(ctx, hostID, "10", map[string]PolicyChoice{
		"idle_timeout_secs": {Source: "explicit", Value: float64(600)},
	}, nil)
	if err != nil || view.Groups["idle_timeout_secs"].DesiredRevision != "11" {
		t.Fatalf("next change: %+v err=%v", view.Groups["idle_timeout_secs"], err)
	}
}

// An ordinary reconnect: the journal holds the database's own candidate at the mark.
func TestAgentHighWaterNotAheadChangesNothing(t *testing.T) {
	_, store, hostID, connection := highWaterHost(t)
	_, group := idleGroup(t, store, hostID)
	journal := map[JournaledCandidate]bool{{Group: "idle_timeout_secs", Revision: "1", Digest: *group.DesiredDigest}: true}
	advanced, err := store.AdvancePolicyPastHighWater(context.Background(), hostID, connection,
		map[string]string{"idle_timeout_secs": "1", "gop": "0"}, journal)
	if err != nil || advanced {
		t.Fatalf("advanced=%v err=%v", advanced, err)
	}
	if revision, group := idleGroup(t, store, hostID); revision != "1" || group.DesiredRevision != "1" {
		t.Fatalf("revision=%s group=%+v", revision, group)
	}
}

// Restored below the mark, then edited up to it before the agent came back: the
// journal holds other choices at that revision and the agent answers
// revision_conflict. A mark without any entry there is no ordinary host either.
func TestRestoredDatabaseEditedUpToTheAgentMarkTakesAFreshRevision(t *testing.T) {
	for name, journal := range map[string]map[JournaledCandidate]bool{
		"other choices journaled": {{Group: "idle_timeout_secs", Revision: "1", Digest: strings.Repeat("b", 64)}: true},
		"no entry at the mark":    nil,
	} {
		t.Run(name, func(t *testing.T) {
			_, store, hostID, connection := highWaterHost(t)
			ctx := context.Background()
			marks := map[string]string{"idle_timeout_secs": "1"}
			advanced, err := store.AdvancePolicyPastHighWater(ctx, hostID, connection, marks, journal)
			if err != nil || !advanced {
				t.Fatalf("advanced=%v err=%v", advanced, err)
			}
			if revision, group := idleGroup(t, store, hostID); revision != "2" || group.DesiredRevision != "2" || group.Status != "pending" {
				t.Fatalf("revision=%s group=%+v, want both at 2 and pending", revision, group)
			}
			if again, err := store.AdvancePolicyPastHighWater(ctx, hostID, connection, marks, journal); err != nil || again {
				t.Fatalf("repeat: advanced=%v err=%v", again, err)
			}
		})
	}
}

// Another group's mark above the host revision means a restore: every group at
// its own mark moves too, even one whose journal entry matches.
func TestGroupAtItsMarkMovesWhenAnotherGroupHoldsAHigherMark(t *testing.T) {
	_, store, hostID, connection := highWaterHost(t)
	_, group := idleGroup(t, store, hostID)
	journal := map[JournaledCandidate]bool{{Group: "idle_timeout_secs", Revision: "1", Digest: *group.DesiredDigest}: true}
	advanced, err := store.AdvancePolicyPastHighWater(context.Background(), hostID, connection,
		map[string]string{"idle_timeout_secs": "1", "gop": "5"}, journal)
	if err != nil || !advanced {
		t.Fatalf("advanced=%v err=%v", advanced, err)
	}
	if revision, group := idleGroup(t, store, hostID); revision != "6" || group.DesiredRevision != "6" || group.Status != "pending" {
		t.Fatalf("revision=%s group=%+v, want both at 6 and pending", revision, group)
	}
}

// A deployment choice resolves on the agent's baseline, so the journal's digest
// cannot say whether its choices differ: such a group at its mark is left alone.
func TestGroupAtItsMarkWithoutEveryChoiceExplicitIsNotRenumbered(t *testing.T) {
	_, store, hostID, connection := highWaterHost(t)
	ctx := context.Background()
	if _, err := store.SavePolicy(ctx, hostID, "1", map[string]PolicyChoice{"idle_timeout_secs": {Source: "deployment"}}, nil); err != nil {
		t.Fatal(err)
	}
	advanced, err := store.AdvancePolicyPastHighWater(ctx, hostID, connection, map[string]string{"idle_timeout_secs": "2"}, nil)
	if err != nil || advanced {
		t.Fatalf("advanced=%v err=%v", advanced, err)
	}
}

func TestUnadoptableAgentHighWaterWritesNothing(t *testing.T) {
	_, store, hostID, connection := highWaterHost(t)
	ctx := context.Background()
	for _, mark := range []string{
		"4294967298",           // one past the bound above revision 1
		"9223372036854775806",  // would leave no later revision
		"9223372036854775807",  // BIGINT max
		"18446744073709551615", // the agent's u64 max
	} {
		advanced, err := store.AdvancePolicyPastHighWater(ctx, hostID, connection, map[string]string{"idle_timeout_secs": mark}, nil)
		if !errors.Is(err, ErrRevisionAdvanceUnsafe) || advanced {
			t.Fatalf("mark %s: advanced=%v err=%v", mark, advanced, err)
		}
		if revision, group := idleGroup(t, store, hostID); revision != "1" || group.DesiredRevision != "1" {
			t.Fatalf("mark %s moved revisions: revision=%s group=%+v", mark, revision, group)
		}
	}
	// The bound itself is adoptable.
	if advanced, err := store.AdvancePolicyPastHighWater(ctx, hostID, connection, map[string]string{"idle_timeout_secs": "4294967297"}, nil); err != nil || !advanced {
		t.Fatalf("mark at the bound: advanced=%v err=%v", advanced, err)
	}
}

func TestHighWaterAdvanceNeedsTheJournalOwnerAndSkipsAnUncertainGroup(t *testing.T) {
	pool, store, hostID, connection := highWaterHost(t)
	ctx := context.Background()
	marks := map[string]string{"idle_timeout_secs": "7"}
	other := "00000000-0000-4000-8000-000000001876"
	if advanced, err := store.AdvancePolicyPastHighWater(ctx, hostID, other, marks, nil); err != nil || advanced {
		t.Fatalf("a connection that does not own the journal advanced it: advanced=%v err=%v", advanced, err)
	}
	if _, err := pool.Exec(ctx, `UPDATE host_setting_groups SET status='uncertain' WHERE host_id=$1::uuid`, hostID); err != nil {
		t.Fatal(err)
	}
	if advanced, err := store.AdvancePolicyPastHighWater(ctx, hostID, connection, marks, nil); err != nil || !advanced {
		t.Fatalf("advanced=%v err=%v", advanced, err)
	}
	revision, group := idleGroup(t, store, hostID)
	if revision != "8" || group.DesiredRevision != "1" || group.Status != "uncertain" {
		t.Fatalf("revision=%s group=%+v, want the host revision at 8 and the uncertain group untouched", revision, group)
	}
	if advanced, err := store.AdvancePolicyPastHighWater(ctx, hostID, connection, marks, nil); err != nil || advanced {
		t.Fatalf("repeat with an uncertain group behind: advanced=%v err=%v", advanced, err)
	}
}
