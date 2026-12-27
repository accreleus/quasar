package session

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/pgxpool"

	"github.com/accreleus/quasar/control-plane/internal/audit"
	"github.com/accreleus/quasar/control-plane/internal/auth"
	"github.com/accreleus/quasar/control-plane/internal/profile"
)

func seedUnreferencedRung(t *testing.T, pool *pgxpool.Pool, id string) {
	t.Helper()
	seedCustomRung(t, pool, id, profile.CodecH264, 1920, 1080, 60, 12000, 4000)
}

func seedCustomRung(t *testing.T, pool *pgxpool.Pool, id string, codec profile.Codec, w, h, fps, bitrate, floor int32) {
	t.Helper()
	must(t, exec(t, pool, `
		INSERT INTO stream_profiles (
		    id, display_name, width, height, fps, h264_profile,
		    nominal_bitrate_kbps, min_offer_bandwidth_kbps, recommended_offer_bandwidth_kbps,
		    headroom_factor, abr_floor_kbps, max_startup_rtt_ms, min_decode_height,
		    high_refresh_display, hardware_encoder_required, browser_client, playout0_ms,
		    visibility, sort_order, codec)
		VALUES ($1, $2, $3, $4, $5, 'high',
		        $6, $6, $6, 1.5, $7, 0, $4,
		        'none', false, 'recommended', 50, 'internal', 5, $8)`,
		id, "Test Rung "+id, w, h, fps, bitrate, floor, string(codec)))
	t.Cleanup(func() {
		_, _ = pool.Exec(context.Background(), `UPDATE sessions SET stream_profile_id = NULL WHERE stream_profile_id = $1`, id)
		_, _ = pool.Exec(context.Background(), `DELETE FROM launch_profile_rungs WHERE stream_profile_id = $1`, id)
		_, _ = pool.Exec(context.Background(), `DELETE FROM user_device_profile_history WHERE profile_id = $1`, id)
		_, _ = pool.Exec(context.Background(), `DELETE FROM stream_profiles WHERE id = $1`, id)
	})
}

func seedTestLaunchChain(t *testing.T, pool *pgxpool.Pool, id string, rungIDs []string) {
	t.Helper()
	must(t, exec(t, pool, `
		INSERT INTO launch_profiles (id, display_name, description, visibility, sort_order, transport)
		VALUES ($1, $2, '', 'user', 50, 'webrtc')`, id, "Chain "+id))
	for i, rid := range rungIDs {
		must(t, exec(t, pool, `
			INSERT INTO launch_profile_rungs (launch_profile_id, stream_profile_id, position)
			VALUES ($1, $2, $3)`, id, rid, i+1))
	}
	t.Cleanup(func() {
		_, _ = pool.Exec(context.Background(), `UPDATE sessions SET profile_id = NULL WHERE profile_id = $1`, id)
		_, _ = pool.Exec(context.Background(), `DELETE FROM user_device_profile_history WHERE profile_id = $1`, id)
		_, _ = pool.Exec(context.Background(), `DELETE FROM launch_profile_rungs WHERE launch_profile_id = $1`, id)
		_, _ = pool.Exec(context.Background(), `DELETE FROM launch_profiles WHERE id = $1`, id)
	})
}

func newAuditedAdminServer(t *testing.T, pool *pgxpool.Pool) (string, string, *Coordinator, *Store, *fakeDispatcher) {
	t.Helper()
	authSvc, err := auth.NewService(pool, auth.DefaultParams(), time.Hour)
	if err != nil {
		t.Fatalf("auth service: %v", err)
	}
	store := NewStore(pool)
	disp := newFakeDispatcher(true)
	coord := newTestCoordinator(t, store, disp, testLogger())
	mux := http.NewServeMux()
	authHandler := auth.NewHandler(authSvc)
	authHandler.Register(mux)
	NewHandler(coord, store, audit.NewStore(pool)).Register(mux, authHandler.RequireAuth, authHandler.RequireAdmin)
	srv := httptest.NewServer(mux)
	t.Cleanup(srv.Close)
	return srv.URL, captureAdminToken(t, pool, authSvc), coord, store, disp
}

// waitForLockWait polls pg_stat_activity on a dedicated connection until a
// backend executing a query containing querySubstr is waiting on a lock,
// proving deterministic interleaving without fixed sleeps or pool starvation.
func waitForLockWait(t *testing.T, pool *pgxpool.Pool, querySubstr string) {
	t.Helper()
	conn, err := pgx.Connect(context.Background(), pool.Config().ConnString())
	if err != nil {
		t.Fatalf("connect lock observer: %v", err)
	}
	defer conn.Close(context.Background())

	deadline := time.Now().Add(5 * time.Second)
	for time.Now().Before(deadline) {
		var waiting bool
		err := conn.QueryRow(context.Background(), `
			SELECT EXISTS (
				SELECT 1 FROM pg_stat_activity
				WHERE datname = current_database()
				  AND pid <> pg_backend_pid()
				  AND wait_event_type = 'Lock'
				  AND query ILIKE '%' || $1 || '%'
			)`, querySubstr).Scan(&waiting)
		if err == nil && waiting {
			return
		}
		time.Sleep(10 * time.Millisecond)
	}
	t.Fatalf("timed out waiting for lock wait on query containing %q", querySubstr)
}

func dialDedicatedTx(t *testing.T, pool *pgxpool.Pool) (*pgx.Conn, pgx.Tx) {
	t.Helper()
	ctx := context.Background()
	conn, err := pgx.Connect(ctx, pool.Config().ConnString())
	if err != nil {
		t.Fatalf("connect dedicated conn: %v", err)
	}
	tx, err := conn.Begin(ctx)
	if err != nil {
		conn.Close(ctx)
		t.Fatalf("begin dedicated tx: %v", err)
	}
	t.Cleanup(func() {
		_ = tx.Rollback(context.Background())
		_ = conn.Close(context.Background())
	})
	return conn, tx
}

// TestDeleteStreamProfileWithTerminalSessions verifies #1936: once a rung leaves
// every launch profile and has no non-terminal sessions, deleting it succeeds
// while preserving terminal session rows, detail/history/telemetry/health/cert
// reads, and recording the detached count + rung snapshot in admin_activity.
func TestDeleteStreamProfileWithTerminalSessions(t *testing.T) {
	pool := testDB(t)
	ctx := context.Background()
	s := seed(t, pool, 4)
	base, adminTok, coord, store, _ := newAuditedAdminServer(t, pool)

	const rungID = "del-term-h264"
	seedUnreferencedRung(t, pool, rungID)

	decision := `{"result_rung":"del-term-h264","result_codec":"h264","override":null,"floor":false,"considered":[{"rung_id":"del-term-h264","codec":"h264","rejected_by":null,"selected":true,"clamps_bypassed":false}]}`

	var stoppedID, failedID string
	must(t, pool.QueryRow(ctx, `
		INSERT INTO sessions (user_id, app_id, host_id, gpu_id, state,
		    width, height, fps, bitrate_kbps, h264_profile, codec,
		    profile_id, stream_profile_id, codec_decision, playout0_ms, reserved_encode_slots, ended_at)
		VALUES ($1::uuid, $2::uuid, $3::uuid, $4::uuid, 'stopped',
		        1920, 1080, 60, 12000, 'constrained-baseline', 'h264',
		        '1080p60', $5, $6::jsonb, 50, 0, now())
		RETURNING id::text`,
		s.userID, s.appID, s.hostID, s.gpuID, rungID, decision).Scan(&stoppedID))
	must(t, pool.QueryRow(ctx, `
		INSERT INTO sessions (user_id, app_id, host_id, gpu_id, state,
		    width, height, fps, bitrate_kbps, h264_profile, codec,
		    profile_id, stream_profile_id, codec_decision, playout0_ms, reserved_encode_slots, ended_at)
		VALUES ($1::uuid, $2::uuid, $3::uuid, $4::uuid, 'failed',
		        1920, 1080, 60, 12000, 'constrained-baseline', 'h264',
		        '1080p60', $5, $6::jsonb, 50, 0, now())
		RETURNING id::text`,
		s.userID, s.appID, s.hostID, s.gpuID, rungID, decision).Scan(&failedID))

	// Seed a telemetry sample and an encoder certification row for the rung.
	must(t, exec(t, pool, `
		INSERT INTO session_metrics (session_id, source, ts_unix_ms, metrics)
		VALUES ($1::uuid, 'agent', $2, '{"fps":60,"abr_setpoint_kbps":8000}'::jsonb)`, stoppedID, time.Now().UnixMilli()))
	if err := store.UpsertEncoderCert(ctx, EncoderCertRow{
		HostID: s.hostID, GPUIndex: 0, Encoder: "vulkan",
		ProfileID: "1080p60", StreamProfileID: rungID,
		Width: 1920, Height: 1080, FPS: 60, BitrateKbps: 12000,
		Verdict: VerdictOK, EncodeP50: 3.0, EncodeP95: 4.5, EncodeMax: 6.0,
		OutputFPS: 60.0, DropRate: 0, LiveWriteStable: true,
		SampleWindowMs: 10000, SampleCount: 10, MeasuredAt: time.Now(),
	}); err != nil {
		t.Fatalf("seed cert row: %v", err)
	}

	// Both StreamProfileUsedBy and the list endpoint's batch StreamProfilesUsage
	// must report 0 active sessions for terminal-only history.
	usedBy, sessions, err := store.StreamProfileUsedBy(ctx, rungID)
	if err != nil {
		t.Fatalf("StreamProfileUsedBy: %v", err)
	}
	if len(usedBy) != 0 || sessions != 0 {
		t.Fatalf("used_by=%v sessions=%d, want empty/0 for terminal-only references", usedBy, sessions)
	}
	listResp := doJSON(t, http.MethodGet, base+"/v1/admin/stream-profiles", adminTok, nil)
	listBody, _ := io.ReadAll(listResp.Body)
	listResp.Body.Close()
	if listResp.StatusCode != http.StatusOK {
		t.Fatalf("GET /v1/admin/stream-profiles = %d (%s), want 200", listResp.StatusCode, string(listBody))
	}
	var listDoc struct {
		Items []struct {
			ID           string       `json:"id"`
			UsedBy       []ProfileRef `json:"used_by"`
			SessionCount int          `json:"session_count"`
		} `json:"items"`
	}
	if err := json.Unmarshal(listBody, &listDoc); err != nil {
		t.Fatalf("unmarshal list stream profiles: %v", err)
	}
	foundRung := false
	for _, it := range listDoc.Items {
		if it.ID == rungID {
			foundRung = true
			if len(it.UsedBy) != 0 || it.SessionCount != 0 {
				t.Fatalf("list endpoint reported used_by=%v session_count=%d for terminal-only rung, want empty/0", it.UsedBy, it.SessionCount)
			}
		}
	}
	if !foundRung {
		t.Fatalf("rung %s missing from GET /v1/admin/stream-profiles", rungID)
	}

	// DELETE succeeds with 204.
	resp := doJSON(t, http.MethodDelete, base+"/v1/admin/stream-profiles/"+rungID, adminTok, nil)
	rawBody, _ := io.ReadAll(resp.Body)
	resp.Body.Close()
	if resp.StatusCode != http.StatusNoContent {
		t.Fatalf("DELETE terminal-only rung = %d (%s), want 204", resp.StatusCode, string(rawBody))
	}

	// Both terminal session rows survive with stream_profile_id cleared, concrete
	// settings intact, and codec_decision.result_rung equal to the deleted rung id.
	for _, sid := range []string{stoppedID, failedID} {
		got, err := store.Get(ctx, sid)
		if err != nil {
			t.Fatalf("session %s missing after rung delete: %v", sid, err)
		}
		if got.StreamProfileID != nil {
			t.Errorf("session %s stream_profile_id = %v, want nil", sid, *got.StreamProfileID)
		}
		if got.Width != 1920 || got.Height != 1080 || got.FPS != 60 || got.BitrateKbps != 12000 || got.Codec != "h264" {
			t.Errorf("session %s concrete settings altered: %dx%d@%d %dkbps %s", sid, got.Width, got.Height, got.FPS, got.BitrateKbps, got.Codec)
		}
		if got.ProfileID == nil || *got.ProfileID != "1080p60" {
			t.Errorf("session %s profile_id = %v, want 1080p60", sid, got.ProfileID)
		}
		var dec struct {
			ResultRung string `json:"result_rung"`
		}
		if err := json.Unmarshal(got.CodecDecision, &dec); err != nil {
			t.Fatalf("unmarshal session %s codec_decision: %v", sid, err)
		}
		if dec.ResultRung != rungID {
			t.Errorf("session %s codec_decision.result_rung = %q, want %q", sid, dec.ResultRung, rungID)
		}
	}

	// Session detail, admin history, telemetry, and trace responses all parse
	// cleanly and return the preserved session data.
	{
		r := doJSON(t, http.MethodGet, base+"/v1/sessions/"+stoppedID, adminTok, nil)
		body, _ := io.ReadAll(r.Body)
		r.Body.Close()
		if r.StatusCode != http.StatusOK {
			t.Fatalf("GET /v1/sessions/%s = %d (%s), want 200", stoppedID, r.StatusCode, string(body))
		}
		var detail struct {
			Session struct {
				ID              string  `json:"id"`
				StreamProfileID *string `json:"stream_profile_id"`
				Stream          struct {
					Width       int32  `json:"width"`
					Height      int32  `json:"height"`
					FPS         int32  `json:"fps"`
					BitrateKbps int32  `json:"bitrate_kbps"`
					Codec       string `json:"codec"`
				} `json:"stream"`
				CodecDecision struct {
					ResultRung string `json:"result_rung"`
				} `json:"codec_decision"`
			} `json:"session"`
		}
		if err := json.Unmarshal(body, &detail); err != nil {
			t.Fatalf("unmarshal session detail: %v", err)
		}
		ds := detail.Session
		if ds.ID != stoppedID || ds.StreamProfileID != nil || ds.Stream.Width != 1920 || ds.Stream.Height != 1080 || ds.Stream.FPS != 60 || ds.Stream.Codec != "h264" || ds.CodecDecision.ResultRung != rungID {
			t.Errorf("unexpected session detail body: %s", string(body))
		}
	}
	{
		r := doJSON(t, http.MethodGet, base+"/v1/admin/sessions", adminTok, nil)
		body, _ := io.ReadAll(r.Body)
		r.Body.Close()
		if r.StatusCode != http.StatusOK {
			t.Fatalf("GET /v1/admin/sessions = %d (%s), want 200", r.StatusCode, string(body))
		}
		var hist struct {
			Items []struct {
				ID              string  `json:"id"`
				StreamProfileID *string `json:"stream_profile_id"`
			} `json:"items"`
		}
		if err := json.Unmarshal(body, &hist); err != nil {
			t.Fatalf("unmarshal admin sessions: %v", err)
		}
		found := false
		for _, item := range hist.Items {
			if item.ID == stoppedID {
				found = true
				if item.StreamProfileID != nil {
					t.Errorf("admin session list stream_profile_id = %q, want nil", *item.StreamProfileID)
				}
			}
		}
		if !found {
			t.Errorf("stopped session %s missing from /v1/admin/sessions", stoppedID)
		}
	}
	{
		r := doJSON(t, http.MethodGet, base+"/v1/admin/sessions/"+stoppedID+"/metrics", adminTok, nil)
		body, _ := io.ReadAll(r.Body)
		r.Body.Close()
		if r.StatusCode != http.StatusOK {
			t.Fatalf("GET metrics = %d (%s), want 200", r.StatusCode, string(body))
		}
		var mdoc struct {
			Items []map[string]any `json:"items"`
		}
		if err := json.Unmarshal(body, &mdoc); err != nil {
			t.Fatalf("unmarshal metrics: %v", err)
		}
		if len(mdoc.Items) != 1 {
			t.Errorf("metrics item count = %d, want 1 (body=%s)", len(mdoc.Items), string(body))
		}
	}
	{
		r := doJSON(t, http.MethodGet, base+"/v1/admin/sessions/"+stoppedID+"/trace", adminTok, nil)
		body, _ := io.ReadAll(r.Body)
		r.Body.Close()
		if r.StatusCode != http.StatusOK {
			t.Fatalf("GET trace = %d (%s), want 200", r.StatusCode, string(body))
		}
		var tdoc map[string]any
		if err := json.Unmarshal(body, &tdoc); err != nil {
			t.Fatalf("unmarshal trace: %v", err)
		}
		if tdoc["session_id"] != stoppedID {
			t.Errorf("trace session_id = %v, want %s (body=%s)", tdoc["session_id"], stoppedID, string(body))
		}
	}

	// Health evaluation must not panic or error on a session whose rung was cleared.
	coord.health.evaluateHealth(ctx, stoppedID, healthSignal{kbps: 1000}, nil)
	coord.health.EvaluateClientHealth(ctx, stoppedID, ClientHealthSample{Class: ClientHealthSmooth})
	// Certification reads succeed and the deleted rung's cert row cascaded away.
	certs, err := store.GetEncoderCerts(ctx, s.hostID, CertFilter{})
	if err != nil {
		t.Fatalf("GetEncoderCerts after rung delete: %v", err)
	}
	for _, c := range certs {
		if c.StreamProfileID == rungID {
			t.Errorf("cert row for deleted rung %s survived cascade", rungID)
		}
	}

	// Audit log captures the detached terminal session count and rung snapshot.
	var detailsRaw []byte
	if err := pool.QueryRow(ctx, `
		SELECT details FROM admin_activity
		WHERE action = 'stream_profile.delete' AND target_id = $1
		ORDER BY created_at DESC LIMIT 1`, rungID).Scan(&detailsRaw); err != nil {
		t.Fatalf("read stream_profile.delete audit row: %v", err)
	}
	var details map[string]any
	if err := json.Unmarshal(detailsRaw, &details); err != nil {
		t.Fatalf("unmarshal audit details: %v", err)
	}
	if got := details["cleared_terminal_sessions"]; got != float64(2) {
		t.Errorf("audit cleared_terminal_sessions = %v, want 2 (details=%s)", got, string(detailsRaw))
	}
	if got := details["codec"]; got != "h264" {
		t.Errorf("audit codec = %v, want h264", got)
	}
	if got := details["abr_floor_kbps"]; got != float64(4000) {
		t.Errorf("audit abr_floor_kbps = %v, want 4000", got)
	}
}

// TestDeleteStreamProfileBlockedByNonTerminalSessions verifies that every
// non-terminal state (including parked) still blocks deletion with 409 and
// accurate copy, and becomes deletable once terminal.
func TestDeleteStreamProfileBlockedByNonTerminalSessions(t *testing.T) {
	pool := testDB(t)
	ctx := context.Background()
	s := seed(t, pool, 4)
	base, adminTok, _, store, _ := newAuditedAdminServer(t, pool)

	cases := []struct {
		name  string
		state State
		kind  string
	}{
		{"pending", StatePending, KindPlay},
		{"assigned", StateAssigned, KindPlay},
		{"starting", StateStarting, KindPlay},
		{"running", StateRunning, KindPlay},
		{"stopping", StateStopping, KindPlay},
		{"parked-running", StateRunning, KindParked},
	}

	for i, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			rungID := fmt.Sprintf("del-active-%d-h264", i)
			seedUnreferencedRung(t, pool, rungID)

			var sessID string
			if tc.kind == KindParked {
				must(t, pool.QueryRow(ctx, `
					INSERT INTO sessions (user_id, app_id, host_id, gpu_id, state, kind,
					    width, height, fps, bitrate_kbps, h264_profile,
					    profile_id, stream_profile_id, playout0_ms, reserved_encode_slots, parked_until)
					VALUES ($1::uuid, $2::uuid, $3::uuid, $4::uuid, $5, 'parked',
					        1920, 1080, 60, 12000, 'constrained-baseline',
					        '1080p60', $6, 50, 0, now() + interval '5 minutes')
					RETURNING id::text`,
					s.userID, s.appID, s.hostID, s.gpuID, string(tc.state), rungID).Scan(&sessID))
			} else {
				must(t, pool.QueryRow(ctx, `
					INSERT INTO sessions (user_id, app_id, host_id, gpu_id, state,
					    width, height, fps, bitrate_kbps, h264_profile,
					    profile_id, stream_profile_id, playout0_ms, reserved_encode_slots)
					VALUES ($1::uuid, $2::uuid, $3::uuid, $4::uuid, $5,
					        1920, 1080, 60, 12000, 'constrained-baseline',
					        '1080p60', $6, 50, 0)
					RETURNING id::text`,
					s.userID, s.appID, s.hostID, s.gpuID, string(tc.state), rungID).Scan(&sessID))
			}

			_, count, err := store.StreamProfileUsedBy(ctx, rungID)
			if err != nil {
				t.Fatalf("StreamProfileUsedBy: %v", err)
			}
			if count != 1 {
				t.Fatalf("active session count = %d, want 1", count)
			}

			resp := doJSON(t, http.MethodDelete, base+"/v1/admin/stream-profiles/"+rungID, adminTok, nil)
			body, _ := io.ReadAll(resp.Body)
			resp.Body.Close()
			if resp.StatusCode != http.StatusConflict {
				t.Fatalf("DELETE while %s = %d (%s), want 409", tc.name, resp.StatusCode, string(body))
			}
			if strings.Contains(strings.ToLower(string(body)), "never be deleted") {
				t.Errorf("409 message still claims rung can never be deleted: %s", string(body))
			}

			// Transition to terminal: now deletable.
			must(t, exec(t, pool, `UPDATE sessions SET state = 'stopped', ended_at = now() WHERE id = $1::uuid`, sessID))
			_, count, err = store.StreamProfileUsedBy(ctx, rungID)
			if err != nil || count != 0 {
				t.Fatalf("after stop: count=%d err=%v, want 0/nil", count, err)
			}
			resp = doJSON(t, http.MethodDelete, base+"/v1/admin/stream-profiles/"+rungID, adminTok, nil)
			resp.Body.Close()
			if resp.StatusCode != http.StatusNoContent {
				t.Fatalf("DELETE after stop = %d, want 204", resp.StatusCode)
			}
		})
	}
}

// TestLaunchReplansWhenResolvedRungDeleted covers R1: when a launch's resolved
// rung is removed from its chain and deleted before binding, the launch re-reads
// the chain and re-plans once — persisting the surviving rung, dispatching its
// configured ABR floor in session_assign, and scoping later decode failures to
// that rung alone (never the launch profile). Also verifies ErrLaunchProfileEmpty
// when no rung survives and warm-claim check 4 enforcement on re-plan.
func TestLaunchReplansWhenResolvedRungDeleted(t *testing.T) {
	ctx := context.Background()

	t.Run("re-plans to surviving rung with real assign floor and rung-scoped decode fail", func(t *testing.T) {
		pool := testDB(t)
		s := seed(t, pool, 4)
		_, _, coord, store, disp := newAuditedAdminServer(t, pool)

		// Advertise both AV1 and H.264 on host + GPU and on the user's device.
		must(t, exec(t, pool, `UPDATE hosts SET codecs = '["h264","av1"]'::jsonb WHERE id = $1::uuid`, s.hostID))
		must(t, exec(t, pool, `UPDATE gpus SET codecs = '["h264","av1"]'::jsonb WHERE id = $1::uuid`, s.gpuID))
		upsertProbeCodecs(t, pool, s.userID, `{"h264":true,"av1":true}`)

		const (
			chainID   = "lp-r1-replan"
			topRung   = "r1-top-av1"
			floorRung = "r1-floor-h264"
			altRung   = "r1-alt-h264"
		)
		seedCustomRung(t, pool, topRung, profile.CodecAV1, 1920, 1080, 60, 12000, 5500)
		seedCustomRung(t, pool, floorRung, profile.CodecH264, 1920, 1080, 60, 10000, 3700)
		seedCustomRung(t, pool, altRung, profile.CodecH264, 1280, 720, 60, 6000, 2100)
		seedTestLaunchChain(t, pool, chainID, []string{topRung, floorRung, altRung})

		hookFired := false
		beforePersistPlacedStream = func(_ *Session, ps placedStream) {
			if hookFired {
				return
			}
			hookFired = true
			if ps.plan == nil || ps.plan.RungID != topRung {
				t.Errorf("initial plan resolved to %v, want %s", ps.plan, topRung)
				return
			}
			// Admin removes topRung from chain and deletes it before binding.
			if _, err := store.UpdateLaunchProfile(ctx, chainID, LaunchProfileWrite{
				Rungs: []string{floorRung, altRung},
			}); err != nil {
				t.Errorf("remove rung from chain: %v", err)
				return
			}
			if err := store.DeleteStreamProfile(ctx, topRung); err != nil {
				t.Errorf("delete top rung: %v", err)
			}
		}
		t.Cleanup(func() { beforePersistPlacedStream = nil })

		res, err := coord.LaunchByProfile(ctx, s.userID, LaunchParams{
			AppID:     s.appID,
			ProfileID: chainID,
			IsAdmin:   true,
		})
		if err != nil {
			t.Fatalf("LaunchByProfile after rung deletion = %v, want nil", err)
		}
		if !hookFired {
			t.Fatal("beforePersistPlacedStream hook did not fire")
		}
		t.Cleanup(func() {
			_, _ = pool.Exec(context.Background(), `UPDATE sessions SET state = 'stopped', ended_at = now() WHERE id = $1::uuid`, res.Session.ID)
		})

		// Session must persist the surviving rung, never nil.
		got, err := store.Get(ctx, res.Session.ID)
		if err != nil {
			t.Fatalf("reload session: %v", err)
		}
		if got.StreamProfileID == nil || *got.StreamProfileID != floorRung {
			t.Fatalf("persisted stream_profile_id = %v, want %q", got.StreamProfileID, floorRung)
		}
		if got.Codec != wireCodecH264 || got.BitrateKbps != 10000 {
			t.Errorf("persisted stream = %s %dkbps, want h264 10000kbps", got.Codec, got.BitrateKbps)
		}

		// Real session_assign payload must carry the surviving rung's configured ABR floor.
		select {
		case <-disp.sawAssign:
		case <-time.After(3 * time.Second):
			t.Fatal("timed out waiting for session_assign dispatch")
		}
		disp.mu.Lock()
		assign := disp.lastAssign
		disp.mu.Unlock()
		if assign == nil {
			t.Fatal("no session_assign dispatched")
		}
		if assign.Stream.AbrFloorKbps != 3700 {
			t.Errorf("dispatched session_assign.Stream.AbrFloorKbps = %d, want 3700", assign.Stream.AbrFloorKbps)
		}
		if assign.Stream.Width != 1920 || assign.Stream.Height != 1080 || assign.Stream.FPS != 60 || assign.Stream.BitrateKbps != 10000 {
			t.Errorf("dispatched session_assign.Stream = %+v, want 1920x1080@60 10000kbps", assign.Stream)
		}
		if assign.Stream.Codec != "" {
			t.Errorf("dispatched session_assign.Stream.Codec = %q, want empty (h264 wire default)", assign.Stream.Codec)
		}

		// Drive a sustained decode failure on the running session: history must
		// ban ONLY floorRung, NOT the launch profile or sibling altRung.
		if _, err := store.Transition(ctx, res.Session.ID, StateStarting, nil, nil); err != nil {
			t.Fatalf("transition starting: %v", err)
		}
		if _, err := store.Transition(ctx, res.Session.ID, StateRunning, nil, nil); err != nil {
			t.Fatalf("transition running: %v", err)
		}
		seedClientRun(t, coord, res.Session.ID, clientHealthRun{class: ClientHealthDecode, since: time.Now().Add(-time.Minute)})
		coord.EvaluateClientHealth(ctx, res.Session.ID, ClientHealthSample{Class: ClientHealthDecode, DeviceKey: "dev-r1"})

		var chainFailRows int
		must(t, pool.QueryRow(ctx, `
			SELECT COUNT(*) FROM user_device_profile_history
			WHERE user_id = $1::uuid AND device_key = 'dev-r1' AND profile_id = $2`, s.userID, chainID).Scan(&chainFailRows))
		if chainFailRows != 0 {
			t.Fatalf("decode fail leaked onto launch profile %s (%d rows), must stay rung-scoped", chainID, chainFailRows)
		}
		lp := mustGetLaunchProfile(t, store, chainID)
		banned := mustRungFailures(t, store, s.userID, "dev-r1", lp)
		if !banned[floorRung] {
			t.Errorf("resolved rung %s not banned after decode fail: %v", floorRung, banned)
		}
		if banned[altRung] {
			t.Errorf("sibling H.264 rung %s was banned by %s's decode fail: %v", altRung, floorRung, banned)
		}
	})

	t.Run("no rung left fails with ErrLaunchProfileEmpty", func(t *testing.T) {
		pool := testDB(t)
		s := seed(t, pool, 4)
		_, _, coord, _, disp := newAuditedAdminServer(t, pool)

		const (
			chainID  = "lp-r1-empty"
			onlyRung = "r1-only-h264"
		)
		seedCustomRung(t, pool, onlyRung, profile.CodecH264, 1920, 1080, 60, 10000, 3500)
		seedTestLaunchChain(t, pool, chainID, []string{onlyRung})

		beforePersistPlacedStream = func(_ *Session, _ placedStream) {
			_, _ = pool.Exec(ctx, `DELETE FROM launch_profile_rungs WHERE launch_profile_id = $1`, chainID)
			_, _ = pool.Exec(ctx, `DELETE FROM stream_profiles WHERE id = $1`, onlyRung)
		}
		t.Cleanup(func() { beforePersistPlacedStream = nil })

		_, err := coord.LaunchByProfile(ctx, s.userID, LaunchParams{
			AppID:     s.appID,
			ProfileID: chainID,
			IsAdmin:   true,
		})
		if !errors.Is(err, ErrLaunchProfileEmpty) {
			t.Fatalf("LaunchByProfile with no surviving rung = %v, want ErrLaunchProfileEmpty", err)
		}
		disp.mu.Lock()
		assign := disp.lastAssign
		disp.mu.Unlock()
		if assign != nil {
			t.Errorf("expected no session_assign dispatch when no rung remains, got %+v", assign)
		}
	})

	t.Run("warm claim replan enforces check 4", func(t *testing.T) {
		pool := testDB(t)
		s := seed(t, pool, 4)
		store := NewStore(pool)
		disp := newWarmDispatcher(true)
		disp.restream = false
		coord := newTestCoordinator(t, store, disp, testLogger())

		// Make the app a managed-home Steam app so warm Steam claim activates.
		must(t, exec(t, pool, `
			UPDATE apps SET managed_home = true, runtime_spec = '{"image":"quasar-steam:test"}'::jsonb
			WHERE id = $1::uuid`, s.appID))

		const (
			chainID   = "lp-r1-warm"
			smallRung = "r1-warm-720-h264"
			bigRung   = "r1-warm-1080-h264"
		)
		seedCustomRung(t, pool, smallRung, profile.CodecH264, 1280, 720, 60, 6000, 2000)
		seedCustomRung(t, pool, bigRung, profile.CodecH264, 1920, 1080, 60, 12000, 4000)
		seedTestLaunchChain(t, pool, chainID, []string{smallRung, bigRung})

		// Seed a parked running session at 1280x720@60 H.264 using a different rung
		// so deleting smallRung is allowed while the parked session runs.
		var parkedID string
		must(t, pool.QueryRow(ctx, `
			INSERT INTO sessions (user_id, app_id, host_id, gpu_id, state, kind,
			    width, height, fps, bitrate_kbps, h264_profile, codec,
			    profile_id, playout0_ms, reserved_encode_slots, parked_until)
			VALUES ($1::uuid, $2::uuid, $3::uuid, $4::uuid, 'running', 'parked',
			        1280, 720, 60, 6000, 'constrained-baseline', 'h264',
			        $5, 50, 1, now() + interval '10 minutes')
			RETURNING id::text`,
			s.userID, s.appID, s.hostID, s.gpuID, chainID).Scan(&parkedID))
		t.Cleanup(func() {
			_, _ = pool.Exec(context.Background(), `UPDATE sessions SET state = 'stopped', ended_at = now() WHERE id = $1::uuid`, parkedID)
		})

		beforePersistPlacedStream = func(_ *Session, ps placedStream) {
			if ps.plan == nil || ps.plan.RungID != smallRung {
				t.Errorf("initial warm claim plan = %v, want %s", ps.plan, smallRung)
				return
			}
			// Replace chain with bigRung (1080p > parked 720p) and delete smallRung.
			if _, err := store.UpdateLaunchProfile(ctx, chainID, LaunchProfileWrite{
				Rungs: []string{bigRung},
			}); err != nil {
				t.Errorf("update chain: %v", err)
				return
			}
			if err := store.DeleteStreamProfile(ctx, smallRung); err != nil {
				t.Errorf("delete smallRung: %v", err)
			}
		}
		t.Cleanup(func() { beforePersistPlacedStream = nil })

		_, err := coord.LaunchByProfile(ctx, s.userID, LaunchParams{
			AppID:     s.appID,
			ProfileID: chainID,
			IsAdmin:   true,
		})
		var refused *ParkedClaimRefusedError
		if !errors.As(err, &refused) {
			t.Fatalf("warm claim replan err = %v, want *ParkedClaimRefusedError", err)
		}
		if refused.Cause != causeSizeLarger {
			t.Errorf("ParkedClaimRefusedError.Cause = %q, want %q", refused.Cause, causeSizeLarger)
		}
		disp.mu.Lock()
		nAssigns := len(disp.assigns)
		disp.mu.Unlock()
		if nAssigns != 0 {
			t.Errorf("expected 0 session_assign commands on refused warm claim replan, got %d", nAssigns)
		}
	})
}

// TestRecreatedRungDoesNotInheritDecodeFailureOrAcceptStalePlan covers R2:
// deleting a rung and recreating the same ID with different settings must not
// carry over old decode failures and must reject any stale launch plan from the
// deleted generation.
func TestRecreatedRungDoesNotInheritDecodeFailureOrAcceptStalePlan(t *testing.T) {
	ctx := context.Background()

	t.Run("recreated rung does not inherit old decode failures", func(t *testing.T) {
		pool := testDB(t)
		s := seed(t, pool, 4)
		base, adminTok, _, store, _ := newAuditedAdminServer(t, pool)

		const (
			chainID = "lp-r2-hist"
			rungID  = "r2-reuse-av1"
		)
		seedCustomRung(t, pool, rungID, profile.CodecAV1, 3840, 2160, 60, 30000, 9000)
		seedTestLaunchChain(t, pool, chainID, []string{rungID, "1080p60-h264"})

		fr := ClientHealthDecode
		if err := store.RecordProfileOutcome(ctx, s.userID, "dev-r2", rungID, wireCodecAV1, outcomeFail, &fr); err != nil {
			t.Fatalf("record decode fail: %v", err)
		}
		_, rungsBefore, _, err := store.ProfileFailures(ctx, s.userID, "dev-r2")
		if err != nil || !rungsBefore[rungID] {
			t.Fatalf("expected %s banned before delete, got %v err=%v", rungID, rungsBefore, err)
		}

		// Remove from chain and delete via admin HTTP API.
		if _, err := store.UpdateLaunchProfile(ctx, chainID, LaunchProfileWrite{Rungs: []string{"1080p60-h264"}}); err != nil {
			t.Fatalf("unlink rung: %v", err)
		}
		delResp := doJSON(t, http.MethodDelete, base+"/v1/admin/stream-profiles/"+rungID, adminTok, nil)
		delResp.Body.Close()
		if delResp.StatusCode != http.StatusNoContent {
			t.Fatalf("DELETE %s = %d, want 204", rungID, delResp.StatusCode)
		}

		// Recreate the same ID as 1080p AV1 and add back to the chain.
		createResp := doJSON(t, http.MethodPost, base+"/v1/admin/stream-profiles", adminTok, map[string]any{
			"id":                   rungID,
			"display_name":         "1080p60 AV1 replacement",
			"codec":                "av1",
			"width":                1920,
			"height":               1080,
			"fps":                  60,
			"nominal_bitrate_kbps": 8000,
			"abr_floor_kbps":       3500,
		})
		createBody, _ := io.ReadAll(createResp.Body)
		createResp.Body.Close()
		if createResp.StatusCode != http.StatusCreated {
			t.Fatalf("POST recreate %s = %d (%s), want 201", rungID, createResp.StatusCode, string(createBody))
		}
		if _, err := store.UpdateLaunchProfile(ctx, chainID, LaunchProfileWrite{Rungs: []string{rungID, "1080p60-h264"}}); err != nil {
			t.Fatalf("re-add recreated rung: %v", err)
		}

		_, rungsAfter, _, err := store.ProfileFailures(ctx, s.userID, "dev-r2")
		if err != nil {
			t.Fatalf("ProfileFailures after recreate: %v", err)
		}
		if rungsAfter[rungID] {
			t.Fatalf("recreated rung %s inherited old decode failure: %v", rungID, rungsAfter)
		}
		lp := mustGetLaunchProfile(t, store, chainID)
		rf, err := store.RungFailures(ctx, s.userID, "dev-r2", lp)
		if err != nil {
			t.Fatalf("RungFailures after recreate: %v", err)
		}
		if rf[rungID] {
			t.Fatalf("RungFailures banned recreated rung %s: %v", rungID, rf)
		}
	})

	t.Run("stale 4K plan rejected when rung deleted and recreated as 1080p", func(t *testing.T) {
		pool := testDB(t)
		s := seed(t, pool, 4)
		_, _, coord, store, disp := newAuditedAdminServer(t, pool)

		must(t, exec(t, pool, `UPDATE hosts SET codecs = '["h264","av1"]'::jsonb WHERE id = $1::uuid`, s.hostID))
		must(t, exec(t, pool, `UPDATE gpus SET codecs = '["h264","av1"]'::jsonb WHERE id = $1::uuid`, s.gpuID))
		upsertProbeCodecs(t, pool, s.userID, `{"h264":true,"av1":true}`)

		const (
			chainID = "lp-r2-stale"
			rungID  = "r2-stale-av1"
		)
		seedCustomRung(t, pool, rungID, profile.CodecAV1, 3840, 2160, 60, 30000, 9000)
		seedTestLaunchChain(t, pool, chainID, []string{rungID, "1080p60-h264"})

		replaced := false
		beforePersistPlacedStream = func(_ *Session, ps placedStream) {
			if replaced {
				return
			}
			replaced = true
			if ps.plan == nil || ps.plan.RungID != rungID || ps.plan.Update.Width != 3840 {
				t.Errorf("initial plan = %+v, want 3840x2160 %s", ps.plan, rungID)
				return
			}
			if _, err := store.UpdateLaunchProfile(ctx, chainID, LaunchProfileWrite{Rungs: []string{"1080p60-h264"}}); err != nil {
				t.Errorf("unlink rung: %v", err)
				return
			}
			if err := store.DeleteStreamProfile(ctx, rungID); err != nil {
				t.Errorf("delete rung: %v", err)
				return
			}
			replacement := newRungDefaults()
			replacement.ID = rungID
			replacement.DisplayName = "1080p60 AV1 replacement"
			replacement.Codec = profile.CodecAV1
			replacement.Width = 1920
			replacement.Height = 1080
			replacement.FPS = 60
			replacement.NominalBitrateKbps = 8000
			replacement.MinOfferBandwidthKbps = 8000
			replacement.RecommendedOfferBandwidthKbps = 12000
			replacement.ABRFloorKbps = 3500
			replacement.MinDecodeHeight = 1080
			if _, err := store.CreateStreamProfile(ctx, replacement); err != nil {
				t.Errorf("recreate rung: %v", err)
				return
			}
			if _, err := store.UpdateLaunchProfile(ctx, chainID, LaunchProfileWrite{Rungs: []string{rungID, "1080p60-h264"}}); err != nil {
				t.Errorf("relink rung: %v", err)
			}
		}
		t.Cleanup(func() { beforePersistPlacedStream = nil })

		res, err := coord.LaunchByProfile(ctx, s.userID, LaunchParams{
			AppID:     s.appID,
			ProfileID: chainID,
			IsAdmin:   true,
		})
		if err != nil {
			t.Fatalf("LaunchByProfile after delete+recreate = %v, want nil", err)
		}
		t.Cleanup(func() {
			_, _ = pool.Exec(context.Background(), `UPDATE sessions SET state = 'stopped', ended_at = now() WHERE id = $1::uuid`, res.Session.ID)
		})

		got, err := store.Get(ctx, res.Session.ID)
		if err != nil {
			t.Fatalf("reload session: %v", err)
		}
		if got.Width != 1920 || got.Height != 1080 || got.BitrateKbps != 8000 || got.Codec != wireCodecAV1 {
			t.Fatalf("persisted session mixed stale 4K plan with replacement: %dx%d %dkbps %s", got.Width, got.Height, got.BitrateKbps, got.Codec)
		}
		select {
		case <-disp.sawAssign:
		case <-time.After(3 * time.Second):
			t.Fatal("timed out waiting for session_assign dispatch")
		}
		disp.mu.Lock()
		assign := disp.lastAssign
		disp.mu.Unlock()
		if assign == nil || assign.Stream.Width != 1920 || assign.Stream.Height != 1080 || assign.Stream.AbrFloorKbps != 3500 || assign.Stream.Codec != wireCodecAV1 {
			t.Fatalf("dispatched session_assign mismatched replacement rung: %+v", assign)
		}
	})
}

// TestDeleteStreamProfileDoesNotDeadlockWithHostDeletion covers R3: two stopped
// sessions on one host inserted high-UUID-first must lock in ascending id order
// matching crud.deleteHost (ORDER BY id FOR UPDATE) so concurrent host deletion
// never triggers Postgres 40P01 deadlock.
func TestDeleteStreamProfileDoesNotDeadlockWithHostDeletion(t *testing.T) {
	pool := testDB(t)
	ctx := context.Background()
	s := seed(t, pool, 4)
	store := NewStore(pool)

	const (
		rungID = "r3-deadlock-h264"
		highID = "ffffffff-ffff-4fff-8fff-fffffffffff1"
		lowID  = "00000000-0000-4000-8000-000000000001"
	)
	seedUnreferencedRung(t, pool, rungID)

	// Insert high UUID first so heap order is reverse of ORDER BY id.
	for _, sid := range []string{highID, lowID} {
		must(t, exec(t, pool, `
			INSERT INTO sessions (id, user_id, app_id, host_id, gpu_id, state,
			    width, height, fps, bitrate_kbps, h264_profile, codec,
			    profile_id, stream_profile_id, playout0_ms, reserved_encode_slots, ended_at)
			VALUES ($1::uuid, $2::uuid, $3::uuid, $4::uuid, $5::uuid, 'stopped',
			        1920, 1080, 60, 12000, 'constrained-baseline', 'h264',
			        '1080p60', $6, 50, 0, now())`,
			sid, s.userID, s.appID, s.hostID, s.gpuID, rungID))
		t.Cleanup(func() {
			_, _ = pool.Exec(context.Background(), `DELETE FROM sessions WHERE id = $1::uuid`, sid)
		})
	}

	// TxA mirrors crud.deleteHost locking sessions in ORDER BY id FOR UPDATE:
	// acquire lowID first, start deleteStreamProfile, wait until delete blocks,
	// then acquire highID. Heap-order UPDATE in deleteStreamProfile deadlocks here.
	_, txA := dialDedicatedTx(t, pool)

	var lockedLow string
	if err := txA.QueryRow(ctx, `SELECT id::text FROM sessions WHERE id = $1::uuid FOR UPDATE`, lowID).Scan(&lockedLow); err != nil {
		t.Fatalf("txA lock lowID: %v", err)
	}

	delErrCh := make(chan error, 1)
	go func() {
		delErrCh <- store.DeleteStreamProfile(ctx, rungID)
	}()

	waitForLockWait(t, pool, "stream_profile_id = NULL")

	var lockedHigh string
	if err := txA.QueryRow(ctx, `SELECT id::text FROM sessions WHERE id = $1::uuid FOR UPDATE`, highID).Scan(&lockedHigh); err != nil {
		t.Fatalf("txA lock highID failed (deadlock?): %v", err)
	}

	if err := txA.Rollback(ctx); err != nil {
		t.Fatalf("rollback txA: %v", err)
	}

	select {
	case err := <-delErrCh:
		if err != nil {
			t.Fatalf("DeleteStreamProfile failed after txA release: %v", err)
		}
	case <-time.After(5 * time.Second):
		t.Fatal("DeleteStreamProfile timed out")
	}
}

// TestLostDeleteRaceMapsToDocumented4xxAndRollsBack covers R4: chain POST/PATCH
// and rung PATCH that pass initial validation before DELETE commits must map the
// lost race to documented 4xx codes (400 on chain writes, 404 on rung PATCH)
// rather than 500, and a refused chain PATCH must roll back completely.
func TestLostDeleteRaceMapsToDocumented4xxAndRollsBack(t *testing.T) {
	ctx := context.Background()

	type httpRes struct {
		status int
		body   string
	}

	pinDelete := func(t *testing.T, pool *pgxpool.Pool, base, adminTok, userID, appID, hostID, gpuID, rungID string) (func(), chan httpRes) {
		t.Helper()
		var termID string
		must(t, pool.QueryRow(ctx, `
			INSERT INTO sessions (user_id, app_id, host_id, gpu_id, state,
			    width, height, fps, bitrate_kbps, h264_profile, codec,
			    profile_id, stream_profile_id, playout0_ms, reserved_encode_slots, ended_at)
			VALUES ($1::uuid, $2::uuid, $3::uuid, $4::uuid, 'stopped',
			        1920, 1080, 60, 12000, 'constrained-baseline', 'h264',
			        '1080p60', $5, 50, 0, now())
			RETURNING id::text`,
			userID, appID, hostID, gpuID, rungID).Scan(&termID))
		t.Cleanup(func() {
			_, _ = pool.Exec(context.Background(), `DELETE FROM sessions WHERE id = $1::uuid`, termID)
		})

		_, txPin := dialDedicatedTx(t, pool)
		var pinned string
		must(t, txPin.QueryRow(ctx, `SELECT id::text FROM sessions WHERE id = $1::uuid FOR UPDATE`, termID).Scan(&pinned))

		delCh := make(chan httpRes, 1)
		go func() {
			r := doJSON(t, http.MethodDelete, base+"/v1/admin/stream-profiles/"+rungID, adminTok, nil)
			b, _ := io.ReadAll(r.Body)
			r.Body.Close()
			delCh <- httpRes{status: r.StatusCode, body: string(b)}
		}()
		waitForLockWait(t, pool, "stream_profile_id = NULL")
		return func() { must(t, txPin.Rollback(ctx)) }, delCh
	}

	t.Run("POST launch-profile lost delete race returns 400", func(t *testing.T) {
		pool := testDB(t)
		s := seed(t, pool, 4)
		base, adminTok, _, store, _ := newAuditedAdminServer(t, pool)
		const rungID = "r4-post-h264"
		seedUnreferencedRung(t, pool, rungID)

		release, delCh := pinDelete(t, pool, base, adminTok, s.userID, s.appID, s.hostID, s.gpuID, rungID)
		postCh := make(chan httpRes, 1)
		go func() {
			r := doJSON(t, http.MethodPost, base+"/v1/admin/launch-profiles", adminTok, map[string]any{
				"id":           "lp-r4-created",
				"display_name": "Created During Delete",
				"rungs":        []string{rungID, "1080p60-h264"},
			})
			b, _ := io.ReadAll(r.Body)
			r.Body.Close()
			postCh <- httpRes{status: r.StatusCode, body: string(b)}
		}()
		waitForLockWait(t, pool, "INSERT INTO launch_profile_rungs")
		release()

		if delRes := <-delCh; delRes.status != http.StatusNoContent {
			t.Fatalf("DELETE = %d (%s), want 204", delRes.status, delRes.body)
		}
		if postRes := <-postCh; postRes.status != http.StatusBadRequest {
			t.Fatalf("POST /v1/admin/launch-profiles lost race = %d (%s), want 400", postRes.status, postRes.body)
		}
		if _, err := store.GetLaunchProfile(ctx, "lp-r4-created"); !errors.Is(err, ErrLaunchProfileUnknown) {
			t.Errorf("refused POST launch profile survived: err=%v", err)
		}
	})

	t.Run("PATCH launch-profile lost delete race returns 400 and rolls back", func(t *testing.T) {
		pool := testDB(t)
		s := seed(t, pool, 4)
		base, adminTok, _, store, _ := newAuditedAdminServer(t, pool)
		const (
			rungID  = "r4-patch-lp-h264"
			chainID = "lp-r4-existing"
		)
		seedUnreferencedRung(t, pool, rungID)
		seedTestLaunchChain(t, pool, chainID, []string{"1080p60-h264"})

		release, delCh := pinDelete(t, pool, base, adminTok, s.userID, s.appID, s.hostID, s.gpuID, rungID)
		patchCh := make(chan httpRes, 1)
		go func() {
			r := doJSON(t, http.MethodPatch, base+"/v1/admin/launch-profiles/"+chainID, adminTok, map[string]any{
				"display_name": "Should Roll Back",
				"rungs":        []string{rungID, "1080p60-h264"},
			})
			b, _ := io.ReadAll(r.Body)
			r.Body.Close()
			patchCh <- httpRes{status: r.StatusCode, body: string(b)}
		}()
		waitForLockWait(t, pool, "INSERT INTO launch_profile_rungs")
		release()

		if delRes := <-delCh; delRes.status != http.StatusNoContent {
			t.Fatalf("DELETE = %d (%s), want 204", delRes.status, delRes.body)
		}
		if patchRes := <-patchCh; patchRes.status != http.StatusBadRequest {
			t.Fatalf("PATCH /v1/admin/launch-profiles/%s lost race = %d (%s), want 400", chainID, patchRes.status, patchRes.body)
		}
		lp, err := store.GetLaunchProfile(ctx, chainID)
		if err != nil {
			t.Fatalf("get existing chain after refused PATCH: %v", err)
		}
		if lp.DisplayName != "Chain "+chainID {
			t.Errorf("refused PATCH leaked display_name = %q, want %q", lp.DisplayName, "Chain "+chainID)
		}
		if len(lp.Rungs) != 1 || lp.Rungs[0].ID != "1080p60-h264" {
			t.Errorf("refused PATCH corrupted rungs = %+v, want [1080p60-h264]", lp.Rungs)
		}
	})

	t.Run("PATCH stream-profile lost delete race returns 404", func(t *testing.T) {
		pool := testDB(t)
		s := seed(t, pool, 4)
		base, adminTok, _, _, _ := newAuditedAdminServer(t, pool)
		const rungID = "r4-patch-sp-h264"
		seedUnreferencedRung(t, pool, rungID)

		release, delCh := pinDelete(t, pool, base, adminTok, s.userID, s.appID, s.hostID, s.gpuID, rungID)
		patchCh := make(chan httpRes, 1)
		go func() {
			r := doJSON(t, http.MethodPatch, base+"/v1/admin/stream-profiles/"+rungID, adminTok, map[string]any{
				"display_name": "Patched During Delete",
			})
			b, _ := io.ReadAll(r.Body)
			r.Body.Close()
			patchCh <- httpRes{status: r.StatusCode, body: string(b)}
		}()
		waitForLockWait(t, pool, "UPDATE stream_profiles")
		release()

		if delRes := <-delCh; delRes.status != http.StatusNoContent {
			t.Fatalf("DELETE = %d (%s), want 204", delRes.status, delRes.body)
		}
		if patchRes := <-patchCh; patchRes.status != http.StatusNotFound {
			t.Fatalf("PATCH /v1/admin/stream-profiles/%s lost race = %d (%s), want 404", rungID, patchRes.status, patchRes.body)
		}
	})
}

// TestDeleteStreamProfileLockSerializesConcurrentLaunchWriter covers R5:
// pinning a terminal row pauses deleteStreamProfile after its active-session
// check; a concurrent UpdateSessionStream referencing the rung MUST block on
// deleteStreamProfile's FOR UPDATE lock until delete commits, then fail with
// ErrStreamProfileChanged. Removing FOR UPDATE causes UpdateSessionStream to
// slip through before delete finishes and fails this test deterministically.
func TestDeleteStreamProfileLockSerializesConcurrentLaunchWriter(t *testing.T) {
	pool := testDB(t)
	ctx := context.Background()
	s := seed(t, pool, 4)
	store := NewStore(pool)

	const rungID = "r5-lock-h264"
	seedUnreferencedRung(t, pool, rungID)
	rung, err := store.GetStreamProfile(ctx, rungID)
	if err != nil {
		t.Fatalf("get rung: %v", err)
	}

	var termID, liveID string
	must(t, pool.QueryRow(ctx, `
		INSERT INTO sessions (user_id, app_id, host_id, gpu_id, state,
		    width, height, fps, bitrate_kbps, h264_profile, codec,
		    profile_id, stream_profile_id, playout0_ms, reserved_encode_slots, ended_at)
		VALUES ($1::uuid, $2::uuid, $3::uuid, $4::uuid, 'stopped',
		        1920, 1080, 60, 12000, 'constrained-baseline', 'h264',
		        '1080p60', $5, 50, 0, now())
		RETURNING id::text`,
		s.userID, s.appID, s.hostID, s.gpuID, rungID).Scan(&termID))
	must(t, pool.QueryRow(ctx, `
		INSERT INTO sessions (user_id, app_id, host_id, gpu_id, state,
		    width, height, fps, bitrate_kbps, h264_profile, codec,
		    profile_id, playout0_ms, reserved_encode_slots)
		VALUES ($1::uuid, $2::uuid, $3::uuid, $4::uuid, 'assigned',
		        1280, 720, 30, 4000, 'constrained-baseline', 'h264',
		        '1080p60', 50, 0)
		RETURNING id::text`,
		s.userID, s.appID, s.hostID, s.gpuID).Scan(&liveID))
	t.Cleanup(func() {
		_, _ = pool.Exec(context.Background(), `DELETE FROM sessions WHERE id IN ($1::uuid, $2::uuid)`, termID, liveID)
	})

	// Pin the terminal session on a dedicated connection so deleteStreamProfile
	// pauses after scanning sessions while holding its FOR UPDATE lock.
	_, txPin := dialDedicatedTx(t, pool)
	var pinned string
	must(t, txPin.QueryRow(ctx, `SELECT id::text FROM sessions WHERE id = $1::uuid FOR UPDATE`, termID).Scan(&pinned))

	delErrCh := make(chan error, 1)
	go func() {
		delErrCh <- store.DeleteStreamProfile(ctx, rungID)
	}()
	waitForLockWait(t, pool, "stream_profile_id = NULL")

	// Start a concurrent launch writer binding liveID to rungID. With FOR UPDATE
	// held by deleteStreamProfile, this MUST block until txPin releases.
	writeErrCh := make(chan error, 1)
	go func() {
		writeErrCh <- store.UpdateSessionStream(ctx, liveID, SessionStreamUpdate{
			Width:                1920,
			Height:               1080,
			FPS:                  60,
			BitrateKbps:          12000,
			H264Profile:          "constrained-baseline",
			Codec:                wireCodecH264,
			ProfileID:            "1080p60",
			StreamProfileID:      rungID,
			StreamProfileVersion: rung.RowVersion,
			Playout0Ms:           50,
			Transport:            transportWebRTC,
		})
	}()

	// Prove UpdateSessionStream is blocked on the rung lock (not slipping past).
	select {
	case err := <-writeErrCh:
		t.Fatalf("UpdateSessionStream did not block on deleteStreamProfile's FOR UPDATE lock (returned early: %v)", err)
	case <-time.After(200 * time.Millisecond):
	}
	waitForLockWait(t, pool, "FOR KEY SHARE")

	// Release the pin: delete commits first, then UpdateSessionStream unblocks
	// and sees ErrStreamProfileChanged.
	must(t, txPin.Rollback(ctx))

	if err := <-delErrCh; err != nil {
		t.Fatalf("DeleteStreamProfile failed: %v", err)
	}
	writeErr := <-writeErrCh
	if !errors.Is(writeErr, ErrStreamProfileChanged) {
		t.Fatalf("UpdateSessionStream after delete = %v, want ErrStreamProfileChanged", writeErr)
	}

	got, err := store.Get(ctx, liveID)
	if err != nil {
		t.Fatalf("reload live session: %v", err)
	}
	if got.StreamProfileID != nil {
		t.Errorf("live session bound to deleted rung %q", *got.StreamProfileID)
	}
}

// TestDeleteStreamProfileAuditSnapshotIsAtomic covers R7: a concurrent PATCH
// that commits before DELETE acquires its FOR UPDATE lock must be reflected in
// the stream_profile.delete audit snapshot (no stale pre-lock GET).
func TestDeleteStreamProfileAuditSnapshotIsAtomic(t *testing.T) {
	pool := testDB(t)
	ctx := context.Background()
	base, adminTok, _, store, _ := newAuditedAdminServer(t, pool)

	const rungID = "r7-audit-h264"
	seedUnreferencedRung(t, pool, rungID)

	// Lock the rung row on a dedicated connection with an explicit UPDATE tx that
	// changes display_name and abr_floor_kbps before committing, while HTTP
	// DELETE blocks waiting on the rung's FOR UPDATE lock.
	_, txPatch := dialDedicatedTx(t, pool)
	if _, err := txPatch.Exec(ctx, `
		UPDATE stream_profiles SET display_name = 'Updated Under Lock', abr_floor_kbps = 2750
		WHERE id = $1`, rungID); err != nil {
		t.Fatalf("txPatch update: %v", err)
	}

	delCh := make(chan int, 1)
	go func() {
		r := doJSON(t, http.MethodDelete, base+"/v1/admin/stream-profiles/"+rungID, adminTok, nil)
		r.Body.Close()
		delCh <- r.StatusCode
	}()
	waitForLockWait(t, pool, "FROM stream_profiles WHERE id = $1 FOR UPDATE")

	must(t, txPatch.Commit(ctx))
	if status := <-delCh; status != http.StatusNoContent {
		t.Fatalf("DELETE = %d, want 204", status)
	}

	// Verify the rung is gone and the audit row captured the committed post-patch
	// values rather than the pre-lock values.
	if _, err := store.GetStreamProfile(ctx, rungID); !errors.Is(err, ErrProfileUnknown) {
		t.Fatalf("deleted rung still readable: err=%v", err)
	}
	var detailsRaw []byte
	must(t, pool.QueryRow(ctx, `
		SELECT details FROM admin_activity
		WHERE action = 'stream_profile.delete' AND target_id = $1
		ORDER BY created_at DESC LIMIT 1`, rungID).Scan(&detailsRaw))
	var details map[string]any
	if err := json.Unmarshal(detailsRaw, &details); err != nil {
		t.Fatalf("unmarshal audit details: %v", err)
	}
	if details["name"] != "Updated Under Lock" {
		t.Errorf("audit name = %v, want 'Updated Under Lock' (details=%s)", details["name"], string(detailsRaw))
	}
	if details["abr_floor_kbps"] != float64(2750) {
		t.Errorf("audit abr_floor_kbps = %v, want 2750 (details=%s)", details["abr_floor_kbps"], string(detailsRaw))
	}
}

// TestLaunchReplanRespectsAdmittedCapacityCeiling verifies that a mid-launch
// re-plan may keep or lower stream demand, while a rung edited to a larger
// size/fps/bitrate than placement admitted is refused cleanly with
// ErrCapacityExhausted leaving no active session or GPU reservation behind.
func TestLaunchReplanRespectsAdmittedCapacityCeiling(t *testing.T) {
	ctx := context.Background()

	t.Run("smaller or equal re-plan launches", func(t *testing.T) {
		pool := testDB(t)
		s := seed(t, pool, 1)
		_, _, coord, store, disp := newAuditedAdminServer(t, pool)

		const (
			chainID = "lp-cap-fit"
			rungID  = "cap-fit-h264"
		)
		seedCustomRung(t, pool, rungID, profile.CodecH264, 1920, 1080, 60, 10000, 3500)
		seedTestLaunchChain(t, pool, chainID, []string{rungID})

		edited := false
		beforePersistPlacedStream = func(_ *Session, _ placedStream) {
			if edited {
				return
			}
			edited = true
			// Shrink the rung mid-launch (changes xmin so re-plan triggers).
			r, err := store.GetStreamProfile(ctx, rungID)
			if err != nil {
				t.Errorf("get rung: %v", err)
				return
			}
			r.Width = 1280
			r.Height = 720
			r.NominalBitrateKbps = 6000
			r.ABRFloorKbps = 2200
			if _, err := store.UpdateStreamProfile(ctx, r); err != nil {
				t.Errorf("shrink rung: %v", err)
			}
		}
		t.Cleanup(func() { beforePersistPlacedStream = nil })

		res, err := coord.LaunchByProfile(ctx, s.userID, LaunchParams{
			AppID:     s.appID,
			ProfileID: chainID,
			IsAdmin:   true,
		})
		if err != nil {
			t.Fatalf("smaller re-plan failed: %v", err)
		}
		t.Cleanup(func() {
			_, _ = pool.Exec(context.Background(), `UPDATE sessions SET state = 'stopped', ended_at = now() WHERE id = $1::uuid`, res.Session.ID)
		})

		got, err := store.Get(ctx, res.Session.ID)
		if err != nil {
			t.Fatalf("reload session: %v", err)
		}
		if got.Width != 1280 || got.Height != 720 || got.BitrateKbps != 6000 {
			t.Errorf("re-planned smaller stream = %dx%d %dkbps, want 1280x720 6000kbps", got.Width, got.Height, got.BitrateKbps)
		}
		select {
		case <-disp.sawAssign:
		case <-time.After(3 * time.Second):
			t.Fatal("timed out waiting for session_assign dispatch")
		}
		disp.mu.Lock()
		assign := disp.lastAssign
		disp.mu.Unlock()
		if assign == nil || assign.Stream.Width != 1280 || assign.Stream.AbrFloorKbps != 2200 {
			t.Fatalf("dispatched session_assign = %+v, want 1280x720 floor 2200", assign)
		}
	})

	t.Run("bigger re-plan refuses cleanly leaving no active session or reservation behind", func(t *testing.T) {
		pool := testDB(t)
		// Single encode slot on the GPU proves the reservation is genuinely freed.
		s := seed(t, pool, 1)
		_, _, coord, store, disp := newAuditedAdminServer(t, pool)

		const (
			chainID = "lp-cap-grow"
			rungID  = "cap-grow-h264"
		)
		seedCustomRung(t, pool, rungID, profile.CodecH264, 1920, 1080, 60, 8000, 3000)
		seedTestLaunchChain(t, pool, chainID, []string{rungID})

		edited := false
		beforePersistPlacedStream = func(_ *Session, _ placedStream) {
			if edited {
				return
			}
			edited = true
			// Grow the rung to 4K 25 Mbps mid-launch (exceeds admitted 1080p 8 Mbps).
			r, err := store.GetStreamProfile(ctx, rungID)
			if err != nil {
				t.Errorf("get rung: %v", err)
				return
			}
			r.Width = 3840
			r.Height = 2160
			r.NominalBitrateKbps = 25000
			r.ABRFloorKbps = 8000
			if _, err := store.UpdateStreamProfile(ctx, r); err != nil {
				t.Errorf("grow rung: %v", err)
			}
		}
		t.Cleanup(func() { beforePersistPlacedStream = nil })

		_, err := coord.LaunchByProfile(ctx, s.userID, LaunchParams{
			AppID:     s.appID,
			ProfileID: chainID,
			IsAdmin:   true,
		})
		if !errors.Is(err, ErrCapacityExhausted) {
			t.Fatalf("bigger re-plan err = %v, want ErrCapacityExhausted", err)
		}

		disp.mu.Lock()
		assign := disp.lastAssign
		disp.mu.Unlock()
		if assign != nil {
			t.Fatalf("expected no session_assign dispatch on refused bigger re-plan, got %+v", assign)
		}

		var activeCount, reservedSlots int
		must(t, pool.QueryRow(ctx, `
			SELECT COUNT(*), COALESCE(SUM(reserved_encode_slots), 0)
			FROM sessions
			WHERE gpu_id = $1::uuid AND state NOT IN ('stopped', 'failed')`, s.gpuID).Scan(&activeCount, &reservedSlots))
		if activeCount != 0 || reservedSlots != 0 {
			t.Fatalf("leaked reservation after bigger re-plan refusal: active=%d reserved_slots=%d", activeCount, reservedSlots)
		}

		// A fresh launch on the same 1-slot GPU now admits cleanly at the new 4K ceiling.
		beforePersistPlacedStream = nil
		fresh, err := coord.LaunchByProfile(ctx, s.userID, LaunchParams{
			AppID:     s.appID,
			ProfileID: chainID,
			IsAdmin:   true,
		})
		if err != nil {
			t.Fatalf("fresh launch after freed reservation failed: %v", err)
		}
		t.Cleanup(func() {
			_, _ = pool.Exec(context.Background(), `UPDATE sessions SET state = 'stopped', ended_at = now() WHERE id = $1::uuid`, fresh.Session.ID)
		})
		if fresh.Session.Width != 3840 || fresh.Session.BitrateKbps != 25000 {
			t.Errorf("fresh launch stream = %dx%d %dkbps, want 3840x2160 25000kbps", fresh.Session.Width, fresh.Session.Height, fresh.Session.BitrateKbps)
		}
	})
}
