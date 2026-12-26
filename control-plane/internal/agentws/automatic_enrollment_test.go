package agentws

import (
	"context"
	"testing"

	"github.com/accreleus/quasar/control-plane/internal/hostcfg"
)

func TestNewEnrollmentDefaultsSupportedHardwareToAutomatic(t *testing.T) {
	t.Parallel()
	pool := testPool(t)
	store := storeWithMintedTokens(pool, nil)
	ctx := context.Background()
	newHost, err := store.enrollHost(ctx, "automatic-new-host", "0.3.0", testEnrollmentToken)
	if err != nil {
		t.Fatal(err)
	}
	view, err := hostcfg.NewStore(pool).GetPolicy(ctx, newHost.HostID)
	if err != nil {
		t.Fatal(err)
	}
	if view.Choices["encoder"].Source != "deployment" || view.Groups["hardware"].Status != "upgrade_required" || view.Revision != "0" {
		t.Fatalf("unconfirmed host claimed automatic intent: %+v", view)
	}
	// Re-enrollment before capability confirmation must preserve the marker.
	if _, err := pool.Exec(ctx, `UPDATE hosts SET status='offline',agent_disconnected_at=now() WHERE id=$1::uuid`, newHost.HostID); err != nil {
		t.Fatal(err)
	}
	if _, err := store.enrollHost(ctx, "automatic-new-host", "0.3.1", boundEnrollmentToken(t, pool, "automatic-new-host")); err != nil {
		t.Fatal(err)
	}
	policy := hostcfg.NewStore(pool)
	connection := "00000000-0000-4000-8000-000000000340"
	if _, err := policy.BeginPolicyConnection(ctx, newHost.HostID, connection, map[string]int{"typed_settings": 2}, []string{"hardware"}, true); err != nil {
		t.Fatal(err)
	}
	if confirmed, err := policy.ConfirmPolicyGroups(ctx, newHost.HostID, "00000000-0000-4000-8000-000000000349", []string{"hardware"}); err != nil || confirmed {
		t.Fatalf("stale connection initialized policy: confirmed=%v err=%v", confirmed, err)
	}
	if confirmed, err := policy.ConfirmPolicyGroups(ctx, newHost.HostID, connection, []string{"hardware"}); err != nil || !confirmed {
		t.Fatalf("hardware capability echo: confirmed=%v err=%v", confirmed, err)
	}
	view, err = policy.GetPolicy(ctx, newHost.HostID)
	if err != nil {
		t.Fatal(err)
	}
	if view.Choices["encoder"].Source != "automatic" || view.Choices["render_node"].Source != "automatic" ||
		view.Choices["cuda_device"].Source != "deployment" || view.Revision != "0" || view.Groups["hardware"].Status != "pending" {
		t.Fatalf("confirmed new host policy = %+v", view)
	}
	// Re-enrollment after an operator edit does not restore the install choice.
	if _, err := hostcfg.NewStore(pool).SavePolicy(ctx, newHost.HostID, "0", map[string]hostcfg.PolicyChoice{
		"encoder": {Source: "deployment"},
	}, nil); err != nil {
		t.Fatal(err)
	}
	if _, err := pool.Exec(ctx, `UPDATE hosts SET status='offline',agent_disconnected_at=now() WHERE id=$1::uuid`, newHost.HostID); err != nil {
		t.Fatal(err)
	}
	if _, err := store.enrollHost(ctx, "automatic-new-host", "0.3.2", boundEnrollmentToken(t, pool, "automatic-new-host")); err != nil {
		t.Fatal(err)
	}
	view, err = hostcfg.NewStore(pool).GetPolicy(ctx, newHost.HostID)
	if err != nil {
		t.Fatal(err)
	}
	if view.Choices["encoder"].Source != "deployment" || view.Choices["render_node"].Source != "automatic" || view.Revision != "1" {
		t.Fatalf("re-enrollment rewrote policy: %+v", view)
	}
}

func TestNewEnrollmentSeedsUntouchedHardwareAfterUnrelatedTypedEdit(t *testing.T) {
	t.Parallel()
	pool := testPool(t)
	ctx := context.Background()
	store := storeWithMintedTokens(pool, nil)
	policy := hostcfg.NewStore(pool)
	host, err := store.enrollHost(ctx, "automatic-after-idle-edit", "0.3.0", testEnrollmentToken)
	if err != nil {
		t.Fatal(err)
	}
	connection := "00000000-0000-4000-8000-000000000342"
	if _, err := policy.BeginPolicyConnection(ctx, host.HostID, connection, map[string]int{"typed_settings": 2}, []string{"hardware", "idle_timeout_secs"}, true); err != nil {
		t.Fatal(err)
	}
	if ok, err := policy.ConfirmPolicyGroups(ctx, host.HostID, connection, []string{"idle_timeout_secs"}); err != nil || !ok {
		t.Fatalf("idle capability echo: ok=%v err=%v", ok, err)
	}
	if _, err := policy.SavePolicy(ctx, host.HostID, "0", map[string]hostcfg.PolicyChoice{
		"idle_timeout_secs": {Source: "explicit", Value: float64(900)},
	}, nil); err != nil {
		t.Fatalf("unrelated typed policy edit: %v", err)
	}
	before, err := policy.GetPolicy(ctx, host.HostID)
	if err != nil {
		t.Fatal(err)
	}
	if before.Revision != "1" || before.Groups["hardware"].Status != "upgrade_required" ||
		before.Choices["encoder"].Source != "deployment" {
		t.Fatalf("hardware marker before echo: global revision=%s group=%+v encoder=%+v",
			before.Revision, before.Groups["hardware"], before.Choices["encoder"])
	}
	if ok, err := policy.ConfirmPolicyGroups(ctx, host.HostID, connection, []string{"hardware", "idle_timeout_secs"}); err != nil || !ok {
		t.Fatalf("hardware capability echo: ok=%v err=%v", ok, err)
	}
	after, err := policy.GetPolicy(ctx, host.HostID)
	if err != nil {
		t.Fatal(err)
	}
	if after.Revision != "1" || after.Choices["idle_timeout_secs"].Source != "explicit" ||
		after.Choices["encoder"].Source != "automatic" || after.Choices["render_node"].Source != "automatic" ||
		after.Choices["cuda_device"].Source != "deployment" || after.Groups["hardware"].Status != "pending" {
		t.Fatalf("hardware after unrelated edit: global revision=%s group=%+v idle=%+v encoder=%+v render=%+v cuda=%+v",
			after.Revision, after.Groups["hardware"], after.Choices["idle_timeout_secs"],
			after.Choices["encoder"], after.Choices["render_node"], after.Choices["cuda_device"])
	}
}

func TestCapabilityEchoDoesNotInferAutomaticOnExistingOrEditedHost(t *testing.T) {
	t.Parallel()
	pool := testPool(t)
	ctx := context.Background()
	policy := hostcfg.NewStore(pool)
	store := storeWithMintedTokens(pool, nil)
	for _, tc := range []struct {
		name, hostID, want string
	}{
		{name: "legacy revision zero", hostID: seedHost(t, pool), want: "deployment"},
		{name: "fresh with legacy edit", want: "explicit"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			hostID := tc.hostID
			if hostID == "" {
				result, err := store.enrollHost(ctx, "automatic-edited-host", "0.3.0", testEnrollmentToken)
				if err != nil {
					t.Fatal(err)
				}
				hostID = result.HostID
				if _, err := policy.SaveLegacyPatch(ctx, hostID, map[string]any{"encoder": "va"}, nil); err != nil {
					t.Fatal(err)
				}
			}
			connection := "00000000-0000-4000-8000-000000000341"
			if _, err := policy.BeginPolicyConnection(ctx, hostID, connection, map[string]int{"typed_settings": 2}, []string{"hardware"}, true); err != nil {
				t.Fatal(err)
			}
			if confirmed, err := policy.ConfirmPolicyGroups(ctx, hostID, connection, []string{"hardware"}); err != nil || !confirmed {
				t.Fatalf("hardware capability echo: confirmed=%v err=%v", confirmed, err)
			}
			view, err := policy.GetPolicy(ctx, hostID)
			if err != nil {
				t.Fatal(err)
			}
			if view.Choices["encoder"].Source != tc.want || view.Choices["render_node"].Source != "deployment" {
				t.Fatalf("capability echo inferred intent for %s: %+v", tc.name, view)
			}
		})
	}
}
