package session

import (
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/jackc/pgx/v5/pgxpool"

	"github.com/accreleus/quasar/control-plane/internal/audit"
	"github.com/accreleus/quasar/control-plane/internal/auth"
)

func seedUnreferencedRung(t *testing.T, pool *pgxpool.Pool, id string) {
	t.Helper()
	must(t, exec(t, pool, `
		INSERT INTO stream_profiles (
		    id, display_name, width, height, fps, h264_profile,
		    nominal_bitrate_kbps, min_offer_bandwidth_kbps, recommended_offer_bandwidth_kbps,
		    headroom_factor, abr_floor_kbps, max_startup_rtt_ms, min_decode_height,
		    high_refresh_display, hardware_encoder_required, browser_client, playout0_ms,
		    visibility, sort_order, codec)
		VALUES ($1, 'H.264 · Test Rung', 1920, 1080, 60, 'high',
		        12000, 15000, 18000, 1.5, 4000, 0, 1080,
		        'none', false, 'recommended', 50, 'internal', 5, 'h264')`, id))
	t.Cleanup(func() {
		_, _ = pool.Exec(context.Background(), `UPDATE sessions SET stream_profile_id = NULL WHERE stream_profile_id = $1`, id)
		_, _ = pool.Exec(context.Background(), `DELETE FROM launch_profile_rungs WHERE stream_profile_id = $1`, id)
		_, _ = pool.Exec(context.Background(), `DELETE FROM stream_profiles WHERE id = $1`, id)
	})
}

func newAuditedAdminServer(t *testing.T, pool *pgxpool.Pool) (string, string, *Coordinator, *Store) {
	t.Helper()
	authSvc, err := auth.NewService(pool, auth.DefaultParams(), time.Hour)
	if err != nil {
		t.Fatalf("auth service: %v", err)
	}
	store := NewStore(pool)
	coord := newTestCoordinator(t, store, newFakeDispatcher(true), testLogger())
	mux := http.NewServeMux()
	authHandler := auth.NewHandler(authSvc)
	authHandler.Register(mux)
	NewHandler(coord, store, audit.NewStore(pool)).Register(mux, authHandler.RequireAuth, authHandler.RequireAdmin)
	srv := httptest.NewServer(mux)
	t.Cleanup(srv.Close)
	return srv.URL, captureAdminToken(t, pool, authSvc), coord, store
}

// TestDeleteStreamProfileWithTerminalSessions verifies #1936: once a rung leaves
// every launch profile and has no non-terminal sessions, deleting it succeeds
// while preserving terminal session rows, detail/history/telemetry/health/cert
// reads, and recording the detached count + rung snapshot in admin_activity.
func TestDeleteStreamProfileWithTerminalSessions(t *testing.T) {
	pool := testDB(t)
	ctx := context.Background()
	s := seed(t, pool, 4)
	base, adminTok, coord, store := newAuditedAdminServer(t, pool)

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

	// StreamProfileUsedBy must report 0 active sessions for terminal-only history.
	usedBy, sessions, err := store.StreamProfileUsedBy(ctx, rungID)
	if err != nil {
		t.Fatalf("StreamProfileUsedBy: %v", err)
	}
	if len(usedBy) != 0 || sessions != 0 {
		t.Fatalf("used_by=%v sessions=%d, want empty/0 for terminal-only references", usedBy, sessions)
	}

	// DELETE succeeds with 204.
	resp := doJSON(t, http.MethodDelete, base+"/v1/admin/stream-profiles/"+rungID, adminTok, nil)
	rawBody, _ := io.ReadAll(resp.Body)
	resp.Body.Close()
	if resp.StatusCode != http.StatusNoContent {
		t.Fatalf("DELETE terminal-only rung = %d (%s), want 204", resp.StatusCode, string(rawBody))
	}

	// Both terminal session rows survive with stream_profile_id cleared and concrete settings intact.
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
		if !strings.Contains(string(got.CodecDecision), rungID) {
			t.Errorf("session %s codec_decision lost rung id: %s", sid, string(got.CodecDecision))
		}
	}

	// Session detail, admin history, telemetry, health evaluation, and cert reads all stay healthy.
	for _, path := range []string{
		"/v1/sessions/" + stoppedID,
		"/v1/admin/sessions",
		"/v1/admin/sessions/" + stoppedID + "/metrics",
		"/v1/admin/sessions/" + stoppedID + "/trace",
	} {
		r := doJSON(t, http.MethodGet, base+path, adminTok, nil)
		body, _ := io.ReadAll(r.Body)
		r.Body.Close()
		if r.StatusCode != http.StatusOK {
			t.Errorf("GET %s = %d (%s), want 200", path, r.StatusCode, string(body))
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
}

// TestDeleteStreamProfileBlockedByNonTerminalSessions verifies that every
// non-terminal state (including parked) still blocks deletion with 409 and
// accurate copy, and becomes deletable once terminal.
func TestDeleteStreamProfileBlockedByNonTerminalSessions(t *testing.T) {
	pool := testDB(t)
	ctx := context.Background()
	s := seed(t, pool, 4)
	base, adminTok, _, store := newAuditedAdminServer(t, pool)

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

// TestDeleteStreamProfileConcurrentWithLaunch proves that a launch resolving to
// a rung concurrently with DELETE /v1/admin/stream-profiles/{id} always ends in
// either a clean 409 (launch attached first) or a clean launch with no dangling
// stream_profile_id (delete committed first) — never a 500 or dangling id.
func TestDeleteStreamProfileConcurrentWithLaunch(t *testing.T) {
	pool := testDB(t)
	ctx := context.Background()
	s := seed(t, pool, 4)
	base, adminTok, coord, store := newAuditedAdminServer(t, pool)

	// Deterministic ordering 1: delete commits right before persistPlacedStream.
	t.Run("delete commits before persistPlacedStream", func(t *testing.T) {
		const rungID = "race-det-h264"
		seedUnreferencedRung(t, pool, rungID)

		var sessID string
		must(t, pool.QueryRow(ctx, `
			INSERT INTO sessions (user_id, app_id, host_id, gpu_id, state,
			    width, height, fps, bitrate_kbps, h264_profile, codec,
			    profile_id, playout0_ms, reserved_encode_slots)
			VALUES ($1::uuid, $2::uuid, $3::uuid, $4::uuid, 'assigned',
			        1280, 720, 30, 4000, 'constrained-baseline', 'h264',
			        '1080p60', 50, 1)
			RETURNING id::text`,
			s.userID, s.appID, s.hostID, s.gpuID).Scan(&sessID))
		sess, err := store.Get(ctx, sessID)
		if err != nil {
			t.Fatalf("get session: %v", err)
		}

		// Admin deletes the rung before the in-flight launch persists its plan.
		resp := doJSON(t, http.MethodDelete, base+"/v1/admin/stream-profiles/"+rungID, adminTok, nil)
		resp.Body.Close()
		if resp.StatusCode != http.StatusNoContent {
			t.Fatalf("DELETE = %d, want 204", resp.StatusCode)
		}

		decision := json.RawMessage(`{"result_rung":"race-det-h264","result_codec":"h264","override":null,"floor":false,"considered":[]}`)
		plan := StreamPlan{
			ChainID: "1080p60",
			RungID:  rungID,
			Update: SessionStreamUpdate{
				Width:           1920,
				Height:          1080,
				FPS:             60,
				BitrateKbps:     12000,
				H264Profile:     "constrained-baseline",
				Codec:           "h264",
				ProfileID:       "1080p60",
				StreamProfileID: rungID,
				Playout0Ms:      50,
				CodecDecision:   decision,
				Transport:       transportWebRTC,
			},
		}
		coord.persistPlacedStream(ctx, &sess, placedStream{plan: &plan})

		// In-memory session and DB row must BOTH carry the resolved concrete
		// stream parameters and a nil StreamProfileID (no dangling id).
		if sess.StreamProfileID != nil {
			t.Errorf("in-memory sess.StreamProfileID = %q, want nil (dangling id)", *sess.StreamProfileID)
		}
		if sess.Width != 1920 || sess.Height != 1080 || sess.FPS != 60 || sess.BitrateKbps != 12000 {
			t.Errorf("in-memory concrete stream params not applied: %dx%d@%d %dkbps", sess.Width, sess.Height, sess.FPS, sess.BitrateKbps)
		}
		got, err := store.Get(ctx, sessID)
		if err != nil {
			t.Fatalf("reload session: %v", err)
		}
		if got.StreamProfileID != nil {
			t.Errorf("DB stream_profile_id = %q, want nil", *got.StreamProfileID)
		}
		if got.Width != 1920 || got.Height != 1080 || got.FPS != 60 || got.BitrateKbps != 12000 {
			t.Errorf("DB concrete stream params not persisted: %dx%d@%d %dkbps", got.Width, got.Height, got.FPS, got.BitrateKbps)
		}
		must(t, exec(t, pool, `UPDATE sessions SET state = 'stopped', ended_at = now() WHERE id = $1::uuid`, sessID))
	})

	// Parallel race across repeated iterations: concurrent persistPlacedStream vs DELETE.
	t.Run("parallel launch persist vs delete", func(t *testing.T) {
		for i := 0; i < 12; i++ {
			rungID := fmt.Sprintf("race-par-%d-h264", i)
			seedUnreferencedRung(t, pool, rungID)

			var sessID string
			must(t, pool.QueryRow(ctx, `
				INSERT INTO sessions (user_id, app_id, host_id, gpu_id, state,
				    width, height, fps, bitrate_kbps, h264_profile, codec,
				    profile_id, playout0_ms, reserved_encode_slots)
				VALUES ($1::uuid, $2::uuid, $3::uuid, $4::uuid, 'assigned',
				        1280, 720, 30, 4000, 'constrained-baseline', 'h264',
				        '1080p60', 50, 0)
				RETURNING id::text`,
				s.userID, s.appID, s.hostID, s.gpuID).Scan(&sessID))
			sess, err := store.Get(ctx, sessID)
			if err != nil {
				t.Fatalf("iter %d get session: %v", i, err)
			}

			plan := StreamPlan{
				ChainID: "1080p60",
				RungID:  rungID,
				Update: SessionStreamUpdate{
					Width:           1920,
					Height:          1080,
					FPS:             60,
					BitrateKbps:     12000,
					H264Profile:     "constrained-baseline",
					Codec:           "h264",
					ProfileID:       "1080p60",
					StreamProfileID: rungID,
					Playout0Ms:      50,
					Transport:       transportWebRTC,
				},
			}

			start := make(chan struct{})
			var wg sync.WaitGroup
			var delStatus int
			var delBody string

			wg.Add(2)
			go func() {
				defer wg.Done()
				<-start
				coord.persistPlacedStream(ctx, &sess, placedStream{plan: &plan})
			}()
			go func() {
				defer wg.Done()
				<-start
				resp := doJSON(t, http.MethodDelete, base+"/v1/admin/stream-profiles/"+rungID, adminTok, nil)
				b, _ := io.ReadAll(resp.Body)
				resp.Body.Close()
				delStatus = resp.StatusCode
				delBody = string(b)
			}()
			close(start)
			wg.Wait()

			if delStatus != http.StatusNoContent && delStatus != http.StatusConflict {
				t.Fatalf("iter %d DELETE status = %d (%s), want 204 or 409", i, delStatus, delBody)
			}

			got, err := store.Get(ctx, sessID)
			if err != nil {
				t.Fatalf("iter %d reload session: %v", i, err)
			}
			if got.Width != 1920 || got.Height != 1080 || got.FPS != 60 || got.BitrateKbps != 12000 {
				t.Errorf("iter %d concrete stream params lost: %dx%d@%d %dkbps", i, got.Width, got.Height, got.FPS, got.BitrateKbps)
			}
			if delStatus == http.StatusNoContent {
				if got.StreamProfileID != nil || sess.StreamProfileID != nil {
					t.Errorf("iter %d delete succeeded (204) but session has dangling stream_profile_id: db=%v mem=%v", i, got.StreamProfileID, sess.StreamProfileID)
				}
			} else {
				if got.StreamProfileID == nil || *got.StreamProfileID != rungID {
					t.Errorf("iter %d delete returned 409 but session stream_profile_id=%v, want %s", i, got.StreamProfileID, rungID)
				}
			}
			must(t, exec(t, pool, `UPDATE sessions SET state = 'stopped', ended_at = now() WHERE id = $1::uuid`, sessID))
		}
	})
}
