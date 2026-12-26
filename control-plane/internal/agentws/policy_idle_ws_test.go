package agentws

import (
	"context"
	"encoding/json"
	"fmt"
	"io"
	"log/slog"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/accreleus/quasar/control-plane/internal/hostcfg"
	"github.com/gorilla/websocket"
)

// Once the durable current-connection journal and legacy map are complete,
// a reviewed idle offer must not depend on an in-memory delivery ID.
func TestIdleOfferAfterCompletedCurrentJournal(t *testing.T) {
	t.Parallel()
	pool := testPool(t)
	store := hostcfg.NewStore(pool)
	hostID := seedHost(t, pool)
	ctx := context.Background()
	connection := "00000000-0000-4000-8000-000000000213"
	if _, err := store.BeginPolicyConnection(ctx, hostID, connection,
		map[string]int{"typed_settings": 2, "execution_journal": 1, "idle_apply": 1},
		[]string{"hardware", "idle_timeout_secs"}, true); err != nil {
		t.Fatal(err)
	}
	if _, err := store.ConfirmPolicyGroups(ctx, hostID, connection, []string{"hardware", "idle_timeout_secs"}); err != nil {
		t.Fatal(err)
	}
	if _, err := store.SavePolicy(ctx, hostID, "0", map[string]hostcfg.PolicyChoice{
		"encoder": {Source: "explicit", Value: "openh264"},
	}, nil); err != nil {
		t.Fatal(err)
	}
	boot, err := store.StartRH05Boot(ctx)
	if err != nil {
		t.Fatal(err)
	}
	if err := store.BeginJournalReconciliation(ctx, hostID, connection); err != nil {
		t.Fatal(err)
	}
	if ok, err := store.SetInitialDelivery(ctx, hostID, connection, "00000000-0000-4000-8000-000000000214"); err != nil || !ok {
		t.Fatalf("set initial map delivery: ok=%v err=%v", ok, err)
	}
	if ok, err := store.AcknowledgeInitialDelivery(ctx, hostID, connection, "00000000-0000-4000-8000-000000000214"); err != nil || !ok {
		t.Fatalf("ack initial map: ok=%v err=%v", ok, err)
	}
	if err := store.CompleteJournalReconciliation(ctx, hostID, connection, nil,
		map[string]hostcfg.PolicySnapshot{"hardware": {Kind: "seeded", Digest: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}}); err != nil {
		t.Fatal(err)
	}
	if err := store.ObserveDeploymentSettings(ctx, hostID, connection,
		json.RawMessage(`{"encoder":"openh264","render_node":"","cuda_device":0}`)); err != nil {
		t.Fatal(err)
	}
	if err := store.ObserveIdleHeartbeat(ctx, hostID, connection, []string{}); err != nil {
		t.Fatal(err)
	}
	if _, err := pool.Exec(ctx, `UPDATE hosts SET source_preparation='{"steam":{"images":[]}}'::jsonb,
		source_preparation_reported_at=now(),last_registered_at=now()-interval '1 minute' WHERE id=$1::uuid`, hostID); err != nil {
		t.Fatal(err)
	}
	preview, err := store.PreviewIdleApply(ctx, hostID, "hardware")
	if err != nil || preview == nil || !preview.Available {
		t.Fatalf("preview: %+v %v", preview, err)
	}
	if _, err := store.ApproveIdleApply(ctx, hostID, "hardware", hostcfg.ApprovalReview{
		ExpectedRevision: preview.Revision, ContentSHA256: preview.ContentSHA256,
		PrerequisitesSHA256: preview.PrerequisitesSHA256, Prerequisites: preview.Prerequisites,
		ApprovalBootIncarnation: preview.ApprovalBootIncarnation, ApprovalReviewID: preview.ApprovalReviewID,
		ExpiresAt: time.Now().UTC().Add(time.Minute),
	}, ""); err != nil {
		t.Fatal(err)
	}
	log := slog.New(slog.NewTextHandler(io.Discard, nil))
	registry := NewRegistry(log)
	h := NewHandler(pool, log, registry, nil, nil, store, nil, boot)
	t.Cleanup(h.Close)
	c := newConn(hostID, nil)
	c.policyTyped = true
	c.policyIdle = true
	c.policyAcknowledged.Store(true)
	c.policyInventoryDone.Store(true)
	c.bootIncarnation = h.bootIncarnation
	c.connectionIncarnation = connection
	registry.add(c)
	t.Cleanup(func() { registry.remove(c) })
	h.offerIdlePolicy(ctx, c)
	select {
	case raw := <-c.out:
		var offer map[string]any
		if err := json.Unmarshal(raw, &offer); err != nil || offer["type"] != "config_policy_offer" {
			t.Fatalf("idle offer = %+v, err=%v", offer, err)
		}
	default:
		t.Fatal("durably ready idle approval was not offered")
	}
}

// A restart-scope report is checked against the durable idle journal before
// its sequence is cached, so fabricated attempt ids cannot grow the connection.
func TestFabricatedRestartAttemptsAreNotCached(t *testing.T) {
	t.Parallel()
	pool := testPool(t)
	store := hostcfg.NewStore(pool)
	ctx := context.Background()
	boot, err := store.StartRH05Boot(ctx)
	if err != nil {
		t.Fatal(err)
	}
	log := slog.New(slog.NewTextHandler(io.Discard, nil))
	registry := NewRegistry(log)
	h := NewHandler(pool, log, registry, nil, nil, store, nil, boot)
	t.Cleanup(h.Close)
	srv := httptest.NewServer(h)
	t.Cleanup(srv.Close)
	ws, _, err := websocket.DefaultDialer.Dial("ws"+strings.TrimPrefix(srv.URL, "http"), nil)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = ws.Close() })
	_ = ws.SetReadDeadline(time.Now().Add(10 * time.Second))
	if err := ws.WriteJSON(map[string]any{
		"type": "register", "node_name": "fabricated-restart-test", "agent_version": "test",
		"auth":                   map[string]string{"enrollment_token": testEnrollmentToken},
		"config_policy_versions": map[string]int{"typed_settings": 2, "execution_journal": 1, "deployment_baseline": 1, "idle_apply": 1},
		"config_policy_groups":   []string{"hardware"},
	}); err != nil {
		t.Fatal(err)
	}
	var registered map[string]any
	if err := ws.ReadJSON(&registered); err != nil {
		t.Fatal(err)
	}
	hostID, _ := registered["host_id"].(string)
	if hostID == "" {
		t.Fatalf("registered without host id: %+v", registered)
	}
	if err := ws.WriteJSON(map[string]any{
		"type": "capacity", "host": map[string]any{"cpu_cores": 8, "mem_mb": 32000},
		"gpus":                          []map[string]any{{"index": 0, "vendor": "nvidia", "model": "test", "vram_mb_total": 16384, "encode_slots_total": 2}},
		"config_policy_accepted_groups": []string{"hardware"},
	}); err != nil {
		t.Fatal(err)
	}
	attemptID := "0000abcd-0000-4000-8000-000000000501"
	grantConnection := "00000000-0000-4000-8000-000000000502"
	digest := strings.Repeat("a", 64)
	if _, err := pool.Exec(ctx, `INSERT INTO host_config_approvals(id,host_id,group_key,revision,approved_digest,prerequisites_digest,boot_incarnation,review_id,expires_at,state)
		VALUES($1::uuid,$2::uuid,'hardware',1,$3,$3,$4::uuid,'00000000-0000-4000-8000-000000000503',now()+interval '1 hour','offered')`,
		attemptID, hostID, digest, boot); err != nil {
		t.Fatal(err)
	}
	if _, err := pool.Exec(ctx, `INSERT INTO host_config_attempts(id,host_id,group_key,approved_digest,approved_revision,scope,boot_incarnation,grant_connection,phase)
		VALUES($1::uuid,$2::uuid,'hardware',$3,1,'restart',$4::uuid,$5::uuid,'offered')`,
		attemptID, hostID, digest, boot, grantConnection); err != nil {
		t.Fatal(err)
	}
	// A live report applies only after this connection's journal (#656). This
	// test answers no inventory request, so it completes the opened gate itself.
	for deadline := time.Now().Add(5 * time.Second); ; time.Sleep(10 * time.Millisecond) {
		tag, err := pool.Exec(ctx, `UPDATE host_journal_reconciliation SET state='complete'
			WHERE host_id=$1::uuid AND state='pending' AND connection_incarnation IS NOT NULL`, hostID)
		if err != nil {
			t.Fatal(err)
		}
		if tag.RowsAffected() == 1 {
			break
		}
		if time.Now().After(deadline) {
			t.Fatal("this connection never opened its journal gate")
		}
	}
	report := func(id, connection string) ConfigPolicyStateMsg {
		return ConfigPolicyStateMsg{
			Type: "config_policy_state", AttemptID: id, HostID: hostID, Group: "hardware", Revision: "1",
			ContentSHA256: digest, Scope: "restart", GrantBootIncarnation: boot,
			GrantConnectionIncarnation: connection, JournalSequence: "1", Phase: "accepted",
		}
	}
	for i := range 3 {
		if err := ws.WriteJSON(report(fmt.Sprintf("00000000-0000-4000-8000-%012d", 600+i), grantConnection)); err != nil {
			t.Fatal(err)
		}
	}
	// The real attempt under a grant connection it was never offered on.
	if err := ws.WriteJSON(report(attemptID, "00000000-0000-4000-8000-000000000504")); err != nil {
		t.Fatal(err)
	}
	// Other spellings of the real id: a ::uuid cast resolves each to its row,
	// and each would be its own cache key.
	for _, alias := range []string{strings.ToUpper(attemptID), "{" + attemptID + "}", strings.ReplaceAll(attemptID, "-", "")} {
		if err := ws.WriteJSON(report(alias, grantConnection)); err != nil {
			t.Fatal(err)
		}
	}
	if err := ws.WriteJSON(report(attemptID, grantConnection)); err != nil {
		t.Fatal(err)
	}
	// Frames are handled in order, so the valid one landing means all were read.
	deadline := time.Now().Add(5 * time.Second)
	for {
		var phase string
		if err := pool.QueryRow(ctx, `SELECT phase FROM host_config_attempts WHERE id=$1::uuid`, attemptID).Scan(&phase); err != nil {
			t.Fatal(err)
		}
		if phase == "accepted" {
			break
		}
		if time.Now().After(deadline) {
			t.Fatalf("valid restart report not observed: phase=%q", phase)
		}
		time.Sleep(10 * time.Millisecond)
	}
	c, ok := registry.get(hostID)
	if !ok {
		t.Fatal("connection gone")
	}
	if _, cached := c.policySequence[attemptID]; !cached || len(c.policySequence) != 1 || len(c.policySequenceContent) != 1 {
		t.Fatalf("sequence cache holds %d/%d entries, want only the valid attempt", len(c.policySequence), len(c.policySequenceContent))
	}
}

// A restart report that arrives before this connection's journal is applied is
// dropped whole: cached, it would make the page carrying the same attempt at the
// same sequence conflict (the report has a type, the entry none) and drop the
// connection (#656).
func TestARestartReportBeforeTheJournalLeavesThePageToApply(t *testing.T) {
	t.Parallel()
	pool := testPool(t)
	store := hostcfg.NewStore(pool)
	ctx := context.Background()
	boot, err := store.StartRH05Boot(ctx)
	if err != nil {
		t.Fatal(err)
	}
	log := slog.New(slog.NewTextHandler(io.Discard, nil))
	registry := NewRegistry(log)
	h := NewHandler(pool, log, registry, nil, nil, store, nil, boot)
	t.Cleanup(h.Close)
	srv := httptest.NewServer(h)
	t.Cleanup(srv.Close)
	ws, _, err := websocket.DefaultDialer.Dial("ws"+strings.TrimPrefix(srv.URL, "http"), nil)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = ws.Close() })
	agent := typedAgent{ws: ws}
	agent.send(t, map[string]any{
		"type": "register", "node_name": "journal-pending-656", "agent_version": "test",
		"auth":                   map[string]string{"enrollment_token": boundEnrollmentToken(t, pool, "journal-pending-656")},
		"config_policy_versions": map[string]int{"typed_settings": 2, "execution_journal": 1, "deployment_baseline": 1, "idle_apply": 1},
		"config_policy_groups":   []string{"hardware", "idle_timeout_secs"},
	})
	registered := agent.readUntil(t, "registered")
	agent.hostID, _ = registered["host_id"].(string)
	// A next-session group lets the legacy-map acknowledgement open the delivery gate.
	var echo []string
	snapshots := map[string]any{}
	for _, group := range registered["config_policy_groups"].([]any) {
		echo = append(echo, group.(string))
		snapshots[group.(string)] = map[string]string{"kind": "seeded", "digest": strings.Repeat("a", 64)}
	}
	attemptID := "0000abcd-0000-4000-8000-000000000656"
	grantConnection := "00000000-0000-4000-8000-000000000657"
	digest := strings.Repeat("b", 64)
	if _, err := pool.Exec(ctx, `INSERT INTO host_config_approvals(id,host_id,group_key,revision,approved_digest,prerequisites_digest,boot_incarnation,review_id,expires_at,state)
		VALUES($1::uuid,$2::uuid,'hardware',1,$3,$3,$4::uuid,'00000000-0000-4000-8000-000000000658',now()+interval '1 hour','accepted')`,
		attemptID, agent.hostID, digest, boot); err != nil {
		t.Fatal(err)
	}
	if _, err := pool.Exec(ctx, `INSERT INTO host_config_attempts(id,host_id,group_key,approved_digest,approved_revision,scope,boot_incarnation,grant_connection,phase,journal_sequence,started_at)
		VALUES($1::uuid,$2::uuid,'hardware',$3,1,'restart',$4::uuid,$5::uuid,'accepted',1,now())`,
		attemptID, agent.hostID, digest, boot, grantConnection); err != nil {
		t.Fatal(err)
	}
	capacity := map[string]any{
		"type": "capacity", "host": map[string]any{"cpu_cores": 8, "mem_mb": 32000},
		"gpus":                          []map[string]any{{"index": 0, "vendor": "nvidia", "model": "test", "vram_mb_total": 16384, "encode_slots_total": 2}},
		"config_policy_accepted_groups": echo, "deployment_settings": policyBaseline(),
	}
	agent.send(t, capacity)
	request := agent.readUntil(t, "config_policy_journal_inventory_request")
	entry := map[string]any{
		"attempt_id": attemptID, "host_id": agent.hostID, "group": "hardware", "revision": "1",
		"content_sha256": digest, "scope": "restart", "grant_boot_incarnation": boot,
		"grant_connection_incarnation": grantConnection, "journal_sequence": "2", "phase": "awaiting_startup",
	}
	report := map[string]any{"type": "config_policy_state"}
	for k, v := range entry {
		report[k] = v
	}
	agent.send(t, report)
	agent.send(t, map[string]any{
		"type": "config_policy_journal_inventory_page", "inventory_id": request["inventory_id"],
		"snapshot_id": "00000000-0000-4000-8000-000000000659", "cursor": nil, "next_cursor": nil,
		"revision_high_water": map[string]string{"hardware": "1"},
		"active_snapshots":    snapshots,
		"entries":             []any{entry},
	})
	delivery := agent.readUntil(t, "config_update")
	for delivery["settings_delivery_id"] == nil {
		delivery = agent.readUntil(t, "config_update")
	}
	capacity["config_policy_legacy_map_applied_id"] = delivery["settings_delivery_id"]
	agent.send(t, capacity)
	waitUntil(t, "the journal to complete on this connection", func() bool {
		gate, err := store.JournalGate(ctx, agent.hostID)
		return err == nil && gate == "complete"
	})
	if !registry.IsConnected(agent.hostID) {
		t.Fatal("the connection was dropped")
	}
	var phase string
	var seq int64
	if err := pool.QueryRow(ctx, `SELECT phase,journal_sequence FROM host_config_attempts WHERE id=$1::uuid`, attemptID).Scan(&phase, &seq); err != nil || phase != "awaiting_startup" || seq != 2 {
		t.Fatalf("attempt = %s/%d (%v), want the page's awaiting_startup/2", phase, seq, err)
	}
}
