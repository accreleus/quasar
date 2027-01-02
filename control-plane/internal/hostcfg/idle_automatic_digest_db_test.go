package hostcfg

import (
	"context"
	"encoding/json"
	"testing"
)

func automaticHardwareReviewSetup(t *testing.T) (*Store, string, string, context.Context) {
	pool := testPool(t)
	store := NewStore(pool)
	hostID := seedHost(t, pool)
	confirmPolicyGroups(t, pool, hostID, "hardware")
	ctx := context.Background()
	if _, err := store.SavePolicy(ctx, hostID, "0", map[string]PolicyChoice{
		"encoder": {Source: "automatic"}, "render_node": {Source: "automatic"},
	}, nil); err != nil {
		t.Fatal(err)
	}
	if _, err := store.StartRH05Boot(ctx); err != nil {
		t.Fatal(err)
	}
	completeEmptyHostJournal(t, store, hostID)
	if _, err := pool.Exec(ctx, `UPDATE hosts SET last_registered_at=now()-interval '1 minute' WHERE id=$1::uuid`, hostID); err != nil {
		t.Fatal(err)
	}
	connection := "00000000-0000-4000-8000-000000000338"
	if err := store.ObserveDeploymentSettings(ctx, hostID, connection, json.RawMessage(`{"encoder":"nvenc","render_node":"","cuda_device":0}`)); err != nil {
		t.Fatal(err)
	}
	return store, hostID, connection, ctx
}

var automaticHardwarePass = json.RawMessage(`[{"id":"media_probe_gpu0","status":"pass","source":"host_probe","observed_at":"2026-09-23T16:00:00Z"}]`)
var automaticHardwareNotExcluded = json.RawMessage(`[{"index":0,"vendor":"nvidia","render_node":"/dev/dri/by-path/pci-0000:01:00.0-render","driver_identity":"nvidia:620.70.06","encode_slots_total":3}]`)
var automaticHardwareExcluded = json.RawMessage(`[{"index":0,"vendor":"nvidia","render_node":"/dev/dri/by-path/pci-0000:01:00.0-render","driver_identity":"nvidia:620.70.06","encode_slots_total":3,"vulkan_encode_excluded":true}]`)

// Approve Automatic while the flag is absent (old agent: vulkan), then the flag
// flips to true (agent upgrade on 620.70.06) and supersedes the approval. With no
// new SavePolicy, the admin must be able to review the nvenc candidate.
func TestFlagFlipAfterApprovalLeavesAutomaticReviewable(t *testing.T) {
	store, hostID, connection, ctx := automaticHardwareReviewSetup(t)
	if err := store.ObserveHardwareReport(ctx, hostID, connection, automaticHardwareNotExcluded, automaticHardwarePass); err != nil {
		t.Fatal(err)
	}
	preview, err := store.PreviewIdleApply(ctx, hostID, "hardware")
	if err != nil || preview == nil || preview.Resolved["encoder"] != "vulkan" {
		t.Fatalf("setup preview %+v %v", preview, err)
	}
	approved, err := store.ApproveIdleApply(ctx, hostID, "hardware", reviewedIdleApply(preview), "")
	if err != nil {
		t.Fatal(err)
	}
	if err := store.ObserveHardwareReport(ctx, hostID, connection, automaticHardwareExcluded, automaticHardwarePass); err != nil {
		t.Fatal(err)
	}
	cur, err := store.GetIdleApply(ctx, hostID, approved.AttemptID)
	if err != nil || cur.Phase != "revoked_unstarted" {
		t.Fatalf("not superseded: %+v %v", cur, err)
	}
	preview, err = store.PreviewIdleApply(ctx, hostID, "hardware")
	if err != nil || preview == nil || !preview.Available || preview.Resolved["encoder"] != "nvenc" {
		t.Fatalf("after flag flip, Automatic is not reviewable without a new SavePolicy: preview=%+v err=%v", preview, err)
	}
}

// New agent + old control plane: the old CP bound desired_digest to the vulkan
// candidate and the agent rejected it (group failed). After the CP upgrades, the
// nvenc candidate must be reviewable without a new SavePolicy.
func TestFailedVulkanCandidateThenUpgradedCPLeavesAutomaticReviewable(t *testing.T) {
	store, hostID, connection, ctx := automaticHardwareReviewSetup(t)
	if err := store.ObserveHardwareReport(ctx, hostID, connection, automaticHardwareNotExcluded, automaticHardwarePass); err != nil {
		t.Fatal(err)
	}
	preview, err := store.PreviewIdleApply(ctx, hostID, "hardware")
	if err != nil || preview == nil || preview.Resolved["encoder"] != "vulkan" {
		t.Fatalf("setup preview %+v %v", preview, err)
	}
	approved, err := store.ApproveIdleApply(ctx, hostID, "hardware", reviewedIdleApply(preview), "")
	if err != nil {
		t.Fatal(err)
	}
	// Stand-in for the agent's resolved_mismatch rejection being recorded.
	for _, q := range []string{
		`UPDATE host_config_approvals SET state='superseded' WHERE id=$1::uuid`,
		`DELETE FROM host_admission_restrictions WHERE owner_id=$1::uuid`,
	} {
		if _, err := store.pool.Exec(ctx, q, approved.AttemptID); err != nil {
			t.Fatal(err)
		}
	}
	if _, err := store.pool.Exec(ctx, `UPDATE host_setting_groups SET status='failed' WHERE host_id=$1::uuid AND group_key='hardware'`, hostID); err != nil {
		t.Fatal(err)
	}
	var digest *string
	_ = store.pool.QueryRow(ctx, `SELECT desired_digest FROM host_setting_groups WHERE host_id=$1::uuid AND group_key='hardware'`, hostID).Scan(&digest)
	t.Logf("desired_digest after failure: %v", digest != nil)
	if err := store.ObserveHardwareReport(ctx, hostID, connection, automaticHardwareExcluded, automaticHardwarePass); err != nil {
		t.Fatal(err)
	}
	preview, err = store.PreviewIdleApply(ctx, hostID, "hardware")
	if err != nil || preview == nil || !preview.Available || preview.Resolved["encoder"] != "nvenc" {
		t.Fatalf("failed vulkan candidate + flag true: Automatic is not reviewable without a new SavePolicy: preview=%+v err=%v", preview, err)
	}
}

// Non-Automatic groups keep the desired_digest check: a stale stored digest
// must still be rejected by PreviewIdleApply.
func TestNonAutomaticGroupWithStaleDesiredDigestStillRejected(t *testing.T) {
	pool := testPool(t)
	store := NewStore(pool)
	hostID := seedHost(t, pool)
	confirmPolicyGroups(t, pool, hostID, "hardware")
	ctx := context.Background()
	if _, err := store.SavePolicy(ctx, hostID, "0", map[string]PolicyChoice{
		"encoder":     {Source: "explicit", Value: "nvenc"},
		"render_node": {Source: "explicit", Value: ""},
		"cuda_device": {Source: "explicit", Value: float64(0)},
	}, nil); err != nil {
		t.Fatal(err)
	}
	if _, err := store.StartRH05Boot(ctx); err != nil {
		t.Fatal(err)
	}
	completeEmptyHostJournal(t, store, hostID)
	connection := "00000000-0000-4000-8000-000000000338"
	if err := store.ObserveDeploymentSettings(ctx, hostID, connection, json.RawMessage(`{"encoder":"va","render_node":"","cuda_device":0}`)); err != nil {
		t.Fatal(err)
	}
	preview, err := store.PreviewIdleApply(ctx, hostID, "hardware")
	if err != nil || preview == nil || !preview.Available || preview.Resolved["encoder"] != "nvenc" {
		t.Fatalf("setup explicit preview %+v %v", preview, err)
	}
	stale := "0000000000000000000000000000000000000000000000000000000000000000"
	if _, err := pool.Exec(ctx, `UPDATE host_setting_groups SET desired_digest=$2 WHERE host_id=$1::uuid AND group_key='hardware'`, hostID, stale); err != nil {
		t.Fatal(err)
	}
	preview, err = store.PreviewIdleApply(ctx, hostID, "hardware")
	if err != nil || preview != nil {
		t.Fatalf("non-Automatic group with stale desired_digest was not rejected: preview=%+v err=%v", preview, err)
	}
}
