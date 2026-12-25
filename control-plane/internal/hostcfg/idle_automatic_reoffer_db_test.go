package hostcfg

import (
	"context"
	"encoding/json"
	"errors"
	"testing"
	"time"
)

// applyHardware takes the reviewed candidate through the whole approval flow, up to
// the agent's applied report, and then reconnects as the restarted agent does.
func applyHardware(t *testing.T, store *Store, hostID, connection, next string, entries []JournalInventoryEntry) []JournalInventoryEntry {
	t.Helper()
	ctx := context.Background()
	preview, err := store.PreviewIdleApply(ctx, hostID, "hardware")
	if err != nil || preview == nil || !preview.Available {
		t.Fatalf("candidate: %+v %v", preview, err)
	}
	if _, err := store.ApproveIdleApply(ctx, hostID, "hardware", reviewedIdleApply(preview)); err != nil {
		t.Fatal(err)
	}
	if err := store.ObserveIdleHeartbeat(ctx, hostID, connection, []string{}); err != nil {
		t.Fatal(err)
	}
	if _, err := store.pool.Exec(ctx, `UPDATE hosts SET source_preparation='{"steam":{"images":[]}}'::jsonb,
		source_preparation_reported_at=now(),last_registered_at=now()-interval '1 minute' WHERE id=$1::uuid`, hostID); err != nil {
		t.Fatal(err)
	}
	offer, err := store.NextIdleOffer(ctx, hostID, preview.ApprovalBootIncarnation, connection)
	if err != nil || offer == nil {
		t.Fatalf("offer: %+v %v", offer, err)
	}
	now := time.Now().UTC()
	entry := restartInventoryEntry(hostID, preview.ApprovalBootIncarnation, offer, "applied", "4")
	entry.GrantConnection = connection
	entry.VerifiedAt = &now
	entries = append(entries, entry)
	reconnectHardware(t, store, hostID, next, offer.ContentSHA256, entries)
	return entries
}

func reconnectHardware(t *testing.T, store *Store, hostID, connection, active string, entries []JournalInventoryEntry) {
	t.Helper()
	ctx := context.Background()
	if err := store.BeginJournalReconciliation(ctx, hostID, connection); err != nil {
		t.Fatal(err)
	}
	if err := store.CompleteJournalReconciliation(ctx, hostID, connection, entries,
		map[string]PolicySnapshot{"hardware": {Kind: "verified", Digest: active}}); err != nil {
		t.Fatal(err)
	}
	if err := store.ObserveDeploymentSettings(ctx, hostID, connection, json.RawMessage(`{"encoder":"nvenc","render_node":"","cuda_device":0}`)); err != nil {
		t.Fatal(err)
	}
}

func reportHardware(t *testing.T, store *Store, hostID, connection string, gpus json.RawMessage) PolicyGroup {
	t.Helper()
	ctx := context.Background()
	if err := store.ObserveHardwareReport(ctx, hostID, connection, gpus, automaticHardwarePass); err != nil {
		t.Fatal(err)
	}
	view, err := store.GetPolicy(ctx, hostID)
	if err != nil {
		t.Fatal(err)
	}
	return view.Groups["hardware"]
}

func offeredEncoder(group PolicyGroup) any {
	preview, _ := group.ApprovalPreview.(*ApprovalPreview)
	if preview == nil || !preview.Available {
		return nil
	}
	return preview.Resolved["encoder"]
}

func storedHardwareGroup(t *testing.T, store *Store, hostID string) string {
	t.Helper()
	var row string
	if err := store.pool.QueryRow(context.Background(), `SELECT row_to_json(g)::text FROM host_setting_groups g
		WHERE host_id=$1::uuid AND group_key='hardware'`, hostID).Scan(&row); err != nil {
		t.Fatal(err)
	}
	return row
}

func appliedVulkanHost(t *testing.T) (*Store, string, string, []JournalInventoryEntry) {
	t.Helper()
	store, hostID, first, ctx := automaticHardwareReviewSetup(t)
	if err := store.ObserveHardwareReport(ctx, hostID, first, automaticHardwareNotExcluded, automaticHardwarePass); err != nil {
		t.Fatal(err)
	}
	connection := "00000000-0000-4000-8000-000000000339"
	entries := applyHardware(t, store, hostID, first, connection, nil)
	if group := reportHardware(t, store, hostID, connection, automaticHardwareNotExcluded); group.Status != "applied" || group.ApprovalPreview != nil {
		t.Fatalf("setup: %+v", group)
	}
	return store, hostID, connection, entries
}

// The saved choice is unchanged, only the facts are.
func TestAppliedAutomaticIsReofferedWhenItResolvesDifferently(t *testing.T) {
	for name, report := range map[string]struct {
		gpus    string
		encoder string
		node    string
	}{
		"driver excludes vulkan": {string(automaticHardwareExcluded), "nvenc", "/dev/dri/by-path/pci-0000:01:00.0-render"},
		"new render node":        {`[{"index":0,"vendor":"nvidia","render_node":"/dev/dri/by-path/pci-0000:02:00.0-render","driver_identity":"nvidia:620.70.06","encode_slots_total":3}]`, "vulkan", "/dev/dri/by-path/pci-0000:02:00.0-render"},
		"other vendor":           {`[{"index":0,"vendor":"intel","render_node":"/dev/dri/by-path/pci-0000:01:00.0-render","driver_identity":"vk:anv:test","encode_slots_total":3}]`, "va", "/dev/dri/by-path/pci-0000:01:00.0-render"},
	} {
		t.Run(name, func(t *testing.T) {
			store, hostID, connection, entries := appliedVulkanHost(t)
			before := storedHardwareGroup(t, store, hostID)
			group := reportHardware(t, store, hostID, connection, json.RawMessage(report.gpus))
			if group.Status != "pending" || offeredEncoder(group) != report.encoder ||
				group.ApprovalPreview.(*ApprovalPreview).Resolved["render_node"] != report.node {
				t.Fatalf("not reoffered: %+v preview=%+v", group, group.ApprovalPreview)
			}
			if after := storedHardwareGroup(t, store, hostID); after != before {
				t.Fatalf("a report alone changed the group:\n%s\n%s", before, after)
			}
			var live int
			if err := store.pool.QueryRow(context.Background(), `SELECT count(*) FROM host_config_approvals
				WHERE host_id=$1::uuid AND state<>'accepted'`, hostID).Scan(&live); err != nil || live != 0 {
				t.Fatalf("an approval appeared without an admin: %d %v", live, err)
			}
			next := "00000000-0000-4000-8000-000000000340"
			applyHardware(t, store, hostID, connection, next, entries)
			if group := reportHardware(t, store, hostID, next, json.RawMessage(report.gpus)); group.Status != "applied" || group.ApprovalPreview != nil {
				t.Fatalf("approved resolution did not settle: %+v", group)
			}
		})
	}
}

func TestAppliedAutomaticIgnoresFactsThatDoNotChangeItsResolution(t *testing.T) {
	store, hostID, _, entries := appliedVulkanHost(t)
	var active string
	if err := store.pool.QueryRow(context.Background(), `SELECT applied_digest FROM host_setting_groups
		WHERE host_id=$1::uuid AND group_key='hardware'`, hostID).Scan(&active); err != nil {
		t.Fatal(err)
	}
	// An upgraded agent reconnects with a new driver and facts this host never reported.
	next := "00000000-0000-4000-8000-000000000340"
	reconnectHardware(t, store, hostID, next, active, entries)
	upgraded := json.RawMessage(`[{"index":0,"vendor":"nvidia","render_node":"/dev/dri/by-path/pci-0000:01:00.0-render","driver_identity":"nvidia:999.1","encode_slots_total":5,"vulkan_encode_excluded":false,"codecs":["h264","h265"]}]`)
	if group := reportHardware(t, store, hostID, next, upgraded); group.Status != "applied" || group.ApprovalPreview != nil {
		t.Fatalf("agent upgrade reoffered an unchanged resolution: %+v", group)
	}
	// A GPU on its fallback encoder still passes its probe and is not excluded.
	if _, err := store.pool.Exec(context.Background(), `UPDATE hosts SET effective_settings='{"encoder":"nvenc"}'::jsonb WHERE id=$1::uuid`, hostID); err != nil {
		t.Fatal(err)
	}
	if group := reportHardware(t, store, hostID, next, upgraded); group.Status != "applied" || group.ApprovalPreview != nil {
		t.Fatalf("encoder fallback reoffered the approved choice: %+v", group)
	}
	// A failed probe leaves Automatic unresolved, which is not a different resolution.
	failed := json.RawMessage(`[{"id":"media_probe_gpu0","status":"fail","source":"host_probe","observed_at":"2026-09-23T16:02:00Z"}]`)
	if err := store.ObserveHardwareReport(context.Background(), hostID, next, automaticHardwareExcluded, failed); err != nil {
		t.Fatal(err)
	}
	if view, err := store.GetPolicy(context.Background(), hostID); err != nil || view.Groups["hardware"].Status != "applied" {
		t.Fatalf("unresolved Automatic changed the applied group: %+v %v", view.Groups["hardware"], err)
	}
}

// A fact that toggles must leave no row behind, and once it is back the verified
// configuration needs no approval, also when an approval was open meanwhile.
func TestTogglingFactLeavesTheAppliedAutomaticGroupAlone(t *testing.T) {
	store, hostID, connection, _ := appliedVulkanHost(t)
	ctx := context.Background()
	before := storedHardwareGroup(t, store, hostID)
	for range 3 {
		if group := reportHardware(t, store, hostID, connection, automaticHardwareExcluded); offeredEncoder(group) != "nvenc" {
			t.Fatalf("excluded: %+v", group)
		}
		if group := reportHardware(t, store, hostID, connection, automaticHardwareNotExcluded); group.Status != "applied" || group.ApprovalPreview != nil {
			t.Fatalf("back: %+v", group)
		}
	}
	if after := storedHardwareGroup(t, store, hostID); after != before {
		t.Fatalf("toggling wrote the group:\n%s\n%s", before, after)
	}

	reportHardware(t, store, hostID, connection, automaticHardwareExcluded)
	preview, err := store.PreviewIdleApply(ctx, hostID, "hardware")
	if err != nil {
		t.Fatal(err)
	}
	approved, err := store.ApproveIdleApply(ctx, hostID, "hardware", reviewedIdleApply(preview))
	if err != nil {
		t.Fatal(err)
	}
	// While it waits, the open approval is the only one: no second offer.
	if group := reportHardware(t, store, hostID, connection, automaticHardwareExcluded); group.Status != "pending" || group.ApprovalPreview != nil {
		t.Fatalf("a second candidate beside the open approval: %+v", group)
	}
	group := reportHardware(t, store, hostID, connection, automaticHardwareNotExcluded)
	if group.Status != "applied" || group.ApprovalPreview != nil || group.Remedy != nil ||
		group.EvidenceConnection == nil || *group.EvidenceConnection != connection ||
		group.DesiredDigest == nil || group.AppliedDigest == nil || *group.DesiredDigest != *group.AppliedDigest {
		t.Fatalf("verified configuration asks for an approval: %+v", group)
	}
	attempt, err := store.GetIdleApply(ctx, hostID, approved.AttemptID)
	if err != nil || attempt.Phase != "revoked_unstarted" || attempt.AdmissionRestricted {
		t.Fatalf("superseded approval: %+v %v", attempt, err)
	}
	if _, err := store.ApproveIdleApply(ctx, hostID, "hardware", reviewedIdleApply(preview)); !errors.Is(err, ErrApprovalSuperseded) {
		t.Fatalf("old review approved after the facts went back: %v", err)
	}
	if group := reportHardware(t, store, hostID, connection, automaticHardwareExcluded); offeredEncoder(group) != "nvenc" {
		t.Fatalf("not offered again: %+v", group)
	}
}

func TestOfflineHostKeepsItsAppliedAutomaticGroup(t *testing.T) {
	store, hostID, connection, _ := appliedVulkanHost(t)
	ctx := context.Background()
	reportHardware(t, store, hostID, connection, automaticHardwareExcluded)
	if err := store.EndJournalConnection(ctx, hostID, connection); err != nil {
		t.Fatal(err)
	}
	view, err := store.GetPolicy(ctx, hostID)
	if group := view.Groups["hardware"]; err != nil || group.Status != "applied" || group.ApprovalPreview != nil {
		t.Fatalf("offline host offered: %+v %v", group, err)
	}
}

// Every key explicit: no reported fact changes the choice.
func TestAppliedExplicitHardwareIsNeverReoffered(t *testing.T) {
	store, hostID, connection := setupHardwareReviewHost(t, map[string]PolicyChoice{
		"encoder":     {Source: "explicit", Value: "vulkan"},
		"render_node": {Source: "explicit", Value: "/dev/dri/by-path/pci-0000:01:00.0-render"},
		"cuda_device": {Source: "explicit", Value: float64(0)},
	}, json.RawMessage(`{"encoder":"nvenc","render_node":"","cuda_device":0}`))
	reportHardware(t, store, hostID, connection, automaticHardwareNotExcluded)
	next := "00000000-0000-4000-8000-000000000339"
	applyHardware(t, store, hostID, connection, next, nil)
	if group := reportHardware(t, store, hostID, next, automaticHardwareExcluded); group.Status != "applied" || group.ApprovalPreview != nil {
		t.Fatalf("explicit choice reoffered: %+v", group)
	}
}
