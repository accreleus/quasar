package hostcfg

import (
	"context"
	"encoding/json"
	"errors"
	"strings"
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
	if _, err := store.ApproveIdleApply(ctx, hostID, "hardware", reviewedIdleApply(preview), ""); err != nil {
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

func reportHardware(t *testing.T, store *Store, hostID, connection string, gpus, readiness json.RawMessage) PolicyGroup {
	t.Helper()
	ctx := context.Background()
	if err := store.ObserveHardwareReport(ctx, hostID, connection, gpus, readiness); err != nil {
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

// The host's media probe on the applied encoder crashed and the vendor's own encoder passed.
var automaticHardwareFallback = json.RawMessage(`[{"id":"media_probe_gpu0","status":"pass","source":"host_probe","observed_at":"2026-09-23T16:01:00Z"},
	{"id":"encoder_fallback_gpu0","status":"warn","source":"host_probe","observed_at":null}]`)
var automaticHardwareFailed = json.RawMessage(`[{"id":"media_probe_gpu0","status":"fail","source":"host_probe","observed_at":"2026-09-23T16:02:00Z"}]`)

func appliedAutomaticHost(t *testing.T, gpus json.RawMessage) (*Store, string, string, []JournalInventoryEntry) {
	t.Helper()
	store, hostID, first, ctx := automaticHardwareReviewSetup(t)
	if err := store.ObserveHardwareReport(ctx, hostID, first, gpus, automaticHardwarePass); err != nil {
		t.Fatal(err)
	}
	connection := "00000000-0000-4000-8000-000000000339"
	entries := applyHardware(t, store, hostID, first, connection, nil)
	if group := reportHardware(t, store, hostID, connection, gpus, automaticHardwarePass); group.Status != "applied" || group.ApprovalPreview != nil {
		t.Fatalf("setup: %+v", group)
	}
	return store, hostID, connection, entries
}

// The saved choice is unchanged, only the facts are.
func TestAppliedAutomaticIsReofferedWhenItResolvesDifferently(t *testing.T) {
	for name, tc := range map[string]struct {
		before, after json.RawMessage
		readiness     json.RawMessage
		encoder       string
	}{
		"driver now excludes vulkan, probe passed on the fallback": {automaticHardwareNotExcluded, automaticHardwareExcluded, automaticHardwareFallback, "nvenc"},
		"driver no longer excludes vulkan":                         {automaticHardwareExcluded, automaticHardwareNotExcluded, automaticHardwarePass, "vulkan"},
	} {
		t.Run(name, func(t *testing.T) {
			store, hostID, connection, entries := appliedAutomaticHost(t, tc.before)
			before := storedHardwareGroup(t, store, hostID)
			group := reportHardware(t, store, hostID, connection, tc.after, tc.readiness)
			if group.Status != "pending" || offeredEncoder(group) != tc.encoder ||
				group.Remedy == nil || !strings.HasPrefix(*group.Remedy, "The host's hardware settings now resolve to different values") {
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
			if group := reportHardware(t, store, hostID, next, tc.after, automaticHardwarePass); group.Status != "applied" || group.ApprovalPreview != nil {
				t.Fatalf("approved resolution did not settle: %+v", group)
			}
		})
	}
}

func TestAppliedAutomaticIgnoresFactsThatDoNotChangeItsResolution(t *testing.T) {
	store, hostID, _, entries := appliedAutomaticHost(t, automaticHardwareNotExcluded)
	var active string
	if err := store.pool.QueryRow(context.Background(), `SELECT applied_digest FROM host_setting_groups
		WHERE host_id=$1::uuid AND group_key='hardware'`, hostID).Scan(&active); err != nil {
		t.Fatal(err)
	}
	// An upgraded agent reconnects with a new driver and facts this host never reported.
	next := "00000000-0000-4000-8000-000000000340"
	reconnectHardware(t, store, hostID, next, active, entries)
	upgraded := json.RawMessage(`[{"index":0,"vendor":"nvidia","render_node":"/dev/dri/by-path/pci-0000:01:00.0-render","driver_identity":"nvidia:999.1","encode_slots_total":5,"vulkan_encode_excluded":false,"codecs":["h264","h265"]}]`)
	if group := reportHardware(t, store, hostID, next, upgraded, automaticHardwarePass); group.Status != "applied" || group.ApprovalPreview != nil {
		t.Fatalf("agent upgrade reoffered an unchanged resolution: %+v", group)
	}
	// The fallback is the agent's own and temporary: Automatic still resolves to vulkan.
	if group := reportHardware(t, store, hostID, next, upgraded, automaticHardwareFallback); group.Status != "applied" || group.ApprovalPreview != nil {
		t.Fatalf("encoder fallback reoffered the approved choice: %+v", group)
	}
}

// The restored database records the Vulkan it applied before the dump. The host has
// since moved to NVENC at the same revision and its journal says so: when Automatic
// resolves to Vulkan again, the recorded application must not hide the change.
func TestRestoredAppliedAutomaticIsOfferedWhenTheHostVerifiablyRunsSomethingElse(t *testing.T) {
	store, hostID, connection, entries := appliedAutomaticHost(t, automaticHardwareNotExcluded)
	ctx := context.Background()
	var desired, applied *string
	if err := store.pool.QueryRow(ctx, `SELECT desired_digest,applied_digest FROM host_setting_groups
		WHERE host_id=$1::uuid AND group_key='hardware'`, hostID).Scan(&desired, &applied); err != nil {
		t.Fatal(err)
	}
	if group := reportHardware(t, store, hostID, connection, automaticHardwareExcluded, automaticHardwareFallback); offeredEncoder(group) != "nvenc" {
		t.Fatalf("setup: %+v", group)
	}
	entries = applyHardware(t, store, hostID, connection, "00000000-0000-4000-8000-000000000340", entries)
	nvenc := entries[len(entries)-1]
	// The restore: the group as dumped, and no record of the later attempt.
	if _, err := store.pool.Exec(ctx, `UPDATE host_setting_groups SET desired_digest=$2,applied_digest=$3,status='applied'
		WHERE host_id=$1::uuid AND group_key='hardware'`, hostID, desired, applied); err != nil {
		t.Fatal(err)
	}
	for _, table := range []string{"host_config_attempts", "host_config_approvals"} {
		if _, err := store.pool.Exec(ctx, `DELETE FROM `+table+` WHERE id=$1::uuid`, nvenc.AttemptID); err != nil {
			t.Fatal(err)
		}
	}
	reconnectHardware(t, store, hostID, "00000000-0000-4000-8000-000000000341", nvenc.Digest, entries)
	review, err := store.JournalReview(ctx, hostID)
	if err != nil || review.Review == nil {
		t.Fatalf("the unrecorded attempt is not reviewable: %+v %v", review, err)
	}
	if _, _, err := store.AcceptRestoredJournalHistory(ctx, hostID, *review.Review, ""); err != nil {
		t.Fatal(err)
	}
	accepted := "00000000-0000-4000-8000-000000000342"
	reconnectHardware(t, store, hostID, accepted, nvenc.Digest, entries)
	if gate := journalGate(t, store, hostID); gate != "complete" {
		t.Fatalf("journal gate = %s", gate)
	}
	group := reportHardware(t, store, hostID, accepted, automaticHardwareNotExcluded, automaticHardwarePass)
	if group.Status != "pending" || offeredEncoder(group) != "vulkan" {
		t.Fatalf("the recorded application hid a host on another configuration: %+v preview=%+v", group, group.ApprovalPreview)
	}

	// A seeded snapshot proves nothing either way: nothing is offered on it.
	seeded := "00000000-0000-4000-8000-000000000343"
	if err := store.BeginJournalReconciliation(ctx, hostID, seeded); err != nil {
		t.Fatal(err)
	}
	if err := store.CompleteJournalReconciliation(ctx, hostID, seeded, entries,
		map[string]PolicySnapshot{"hardware": {Kind: "seeded", Digest: nvenc.Digest}}); err != nil {
		t.Fatal(err)
	}
	if err := store.ObserveDeploymentSettings(ctx, hostID, seeded, json.RawMessage(`{"encoder":"nvenc","render_node":"","cuda_device":0}`)); err != nil {
		t.Fatal(err)
	}
	if group := reportHardware(t, store, hostID, seeded, automaticHardwareNotExcluded, automaticHardwarePass); group.Status != "applied" || group.ApprovalPreview != nil {
		t.Fatalf("offered without a verified snapshot: %+v", group)
	}
}

// The probe runs on the applied configuration. Where that cannot start, Automatic is
// unresolved, which is not a different resolution.
func TestAppliedAutomaticStaysAppliedWithoutAPassingProbe(t *testing.T) {
	store, hostID, connection, _ := appliedAutomaticHost(t, automaticHardwareNotExcluded)
	for name, gpus := range map[string]json.RawMessage{
		"driver excludes vulkan": automaticHardwareExcluded,
		"new render node":        json.RawMessage(`[{"index":0,"vendor":"nvidia","render_node":"/dev/dri/by-path/pci-0000:02:00.0-render","driver_identity":"nvidia:620.70.06","encode_slots_total":3}]`),
		"other vendor":           json.RawMessage(`[{"index":0,"vendor":"intel","render_node":"/dev/dri/by-path/pci-0000:01:00.0-render","driver_identity":"vk:anv:test","encode_slots_total":3}]`),
	} {
		if group := reportHardware(t, store, hostID, connection, gpus, automaticHardwareFailed); group.Status != "applied" || group.ApprovalPreview != nil {
			t.Fatalf("%s: offered without a passing probe: %+v", name, group)
		}
	}
}

// The applied values keep running until the new candidate is applied, so the operator
// read still names them, before and after the approval.
func TestReofferedAutomaticStillShowsTheAppliedValues(t *testing.T) {
	store, hostID, connection, _ := appliedAutomaticHost(t, automaticHardwareNotExcluded)
	ctx := context.Background()
	if _, err := store.pool.Exec(ctx, `UPDATE hosts SET effective_settings=
		'{"encoder":"nvenc","render_node":"/dev/dri/by-path/pci-0000:01:00.0-render","cuda_device":"0"}'::jsonb WHERE id=$1::uuid`, hostID); err != nil {
		t.Fatal(err)
	}
	reportHardware(t, store, hostID, connection, automaticHardwareExcluded, automaticHardwareFallback)
	dispatcher := &policyIdentityDispatcher{connection: connection}
	h := NewHandler(store, dispatcher, nil)
	encoder := func() (PolicyGroup, any) {
		t.Helper()
		view, err := store.GetPolicy(ctx, hostID)
		if err != nil {
			t.Fatal(err)
		}
		view = h.policyViewForConnection(ctx, hostID, view)
		return view.Groups["hardware"], view.Resolved["encoder"].(map[string]any)["value"]
	}
	if group, value := encoder(); group.Status != "pending" || group.Fresh || value != "vulkan" {
		t.Fatalf("reoffered group lost its applied encoder: %v %+v", value, group)
	}
	preview, err := store.PreviewIdleApply(ctx, hostID, "hardware")
	if err != nil {
		t.Fatal(err)
	}
	if _, err := store.ApproveIdleApply(ctx, hostID, "hardware", reviewedIdleApply(preview), ""); err != nil {
		t.Fatal(err)
	}
	if group, value := encoder(); group.Status != "pending" || value != "vulkan" {
		t.Fatalf("approved group lost its applied encoder: %v %+v", value, group)
	}
	dispatcher.connection = "00000000-0000-4000-8000-000000000341"
	if _, value := encoder(); value != nil {
		t.Fatalf("another connection's evidence shown as current: %v", value)
	}
}

// A fact that toggles must leave no row behind, and once it is back the verified
// configuration needs no approval, also when an approval was open meanwhile.
func TestTogglingFactLeavesTheAppliedAutomaticGroupAlone(t *testing.T) {
	store, hostID, connection, _ := appliedAutomaticHost(t, automaticHardwareNotExcluded)
	ctx := context.Background()
	before := storedHardwareGroup(t, store, hostID)
	for range 3 {
		if group := reportHardware(t, store, hostID, connection, automaticHardwareExcluded, automaticHardwareFallback); offeredEncoder(group) != "nvenc" {
			t.Fatalf("excluded: %+v", group)
		}
		if group := reportHardware(t, store, hostID, connection, automaticHardwareNotExcluded, automaticHardwarePass); group.Status != "applied" || group.ApprovalPreview != nil {
			t.Fatalf("back: %+v", group)
		}
	}
	if after := storedHardwareGroup(t, store, hostID); after != before {
		t.Fatalf("toggling wrote the group:\n%s\n%s", before, after)
	}

	reportHardware(t, store, hostID, connection, automaticHardwareExcluded, automaticHardwareFallback)
	preview, err := store.PreviewIdleApply(ctx, hostID, "hardware")
	if err != nil {
		t.Fatal(err)
	}
	approved, err := store.ApproveIdleApply(ctx, hostID, "hardware", reviewedIdleApply(preview), "")
	if err != nil {
		t.Fatal(err)
	}
	// While it waits, the open approval is the only one: no second offer.
	if group := reportHardware(t, store, hostID, connection, automaticHardwareExcluded, automaticHardwareFallback); group.Status != "pending" || group.ApprovalPreview != nil {
		t.Fatalf("a second candidate beside the open approval: %+v", group)
	}
	group := reportHardware(t, store, hostID, connection, automaticHardwareNotExcluded, automaticHardwarePass)
	if group.Status != "applied" || group.ApprovalPreview != nil || group.Remedy != nil ||
		group.EvidenceConnection == nil || *group.EvidenceConnection != connection ||
		group.DesiredDigest == nil || group.AppliedDigest == nil || *group.DesiredDigest != *group.AppliedDigest {
		t.Fatalf("verified configuration asks for an approval: %+v", group)
	}
	attempt, err := store.GetIdleApply(ctx, hostID, approved.AttemptID)
	if err != nil || attempt.Phase != "revoked_unstarted" || attempt.AdmissionRestricted {
		t.Fatalf("superseded approval: %+v %v", attempt, err)
	}
	if _, err := store.ApproveIdleApply(ctx, hostID, "hardware", reviewedIdleApply(preview), ""); !errors.Is(err, ErrApprovalSuperseded) {
		t.Fatalf("old review approved after the facts went back: %v", err)
	}
	if group := reportHardware(t, store, hostID, connection, automaticHardwareExcluded, automaticHardwareFallback); offeredEncoder(group) != "nvenc" {
		t.Fatalf("not offered again: %+v", group)
	}
}

func TestOfflineHostKeepsItsAppliedAutomaticGroup(t *testing.T) {
	store, hostID, connection, _ := appliedAutomaticHost(t, automaticHardwareNotExcluded)
	ctx := context.Background()
	reportHardware(t, store, hostID, connection, automaticHardwareExcluded, automaticHardwareFallback)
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
	reportHardware(t, store, hostID, connection, automaticHardwareNotExcluded, automaticHardwarePass)
	next := "00000000-0000-4000-8000-000000000339"
	applyHardware(t, store, hostID, connection, next, nil)
	if group := reportHardware(t, store, hostID, next, automaticHardwareExcluded, automaticHardwareFallback); group.Status != "applied" || group.ApprovalPreview != nil {
		t.Fatalf("explicit choice reoffered: %+v", group)
	}
}
