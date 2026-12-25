// console_launch.go — CM-06 auto-start/stop: a pinned console-mode session on
// one host, owned by console_config.default_user, running
// console_config.default_app. Same schedule -> assign -> start primitives as
// LaunchByProfile, but with no profile/tier resolution and no probe envelope:
// the app's plain defaults, pinned to the host whose display connected.
//
// A console session is always `local_only` and its app must declare
// runtime_spec.direct_display (agent-api.md session_assign).
package session

import (
	"context"
	"errors"
	"fmt"
	"time"

	"github.com/accreleus/quasar/control-plane/internal/console"
	"github.com/accreleus/quasar/control-plane/internal/librarydrive"
)

// stopReasonUserRequested is the stop reason of a user's (or admin's) DELETE.
const stopReasonUserRequested = "user_requested"

// ErrConsoleAppNotDirect: the console's default app does not declare
// runtime_spec.direct_display, so it cannot run as a console session. No
// session is created; the console page's console_default_app readiness check
// is where the operator reads why (control-api.md §Console mode).
var ErrConsoleAppNotDirect = errors.New("console app cannot run direct: its runtime spec does not declare direct_display")

// ErrConsoleHomeSettling: a settling home hold (homeHoldRefusal), not a repair
// case. Auto-start does not wait for it; the agent's cleanup proof re-runs it.
var ErrConsoleHomeSettling = errors.New("managed home still held by the previous session until the agent confirms its cleanup")

// LaunchConsoleSession launches one pinned console session on hostID, owned by
// userID, running appID at the app's defaults. Called by the agentws capacity
// handler's auto-start diff when a display connector goes absent->present.
// Returns the session id; the assign->start handshake runs asynchronously, so
// the caller does not wait for `running`.
func (c *Coordinator) LaunchConsoleSession(ctx context.Context, hostID, userID, appID, videoTopology string, width, height, fps int32) (string, error) {
	app, err := c.store.GetLaunchApp(ctx, appID)
	if err != nil {
		return "", fmt.Errorf("console auto-start: load app: %w", err)
	}
	// Backstop for the agentws auto-start gate: an app that cannot run direct
	// is a readiness failure, never a launch. RuntimeSpec is the effective one
	// (a derived tile's parent's).
	if !console.RuntimeSpecDirect(app.RuntimeSpec) {
		return "", fmt.Errorf("console auto-start: %w", ErrConsoleAppNotDirect)
	}

	if err := checkConsoleTopology(videoTopology); err != nil {
		return "", fmt.Errorf("console auto-start: %w", err)
	}
	if width <= 0 {
		width = app.DefaultWidth
	}
	if height <= 0 {
		height = app.DefaultHeight
	}
	if fps <= 0 {
		fps = app.DefaultFPS
	}

	p := CreateParams{
		UserID:          userID,
		AppID:           app.ID,
		Width:           width,
		Height:          height,
		FPS:             fps,
		BitrateKbps:     app.DefaultBitrateKbps,
		H264Profile:     "constrained-baseline", // T8; irrelevant to a local-only leg
		NeedEncodeSlots: 0,                      // local_only: nothing is encoded
		// The console drives a physical display and a launch failure feeds the
		// handler's crash-loop backoff, so after consoleBackoffMaxRetries a
		// transient VRAM veto would kill it semi-permanently with only an error
		// log. Encode slots still gate this launch; only the advisory veto is off.
		SkipVramVeto: true,
		// No signaling token: nothing is streamed.
		ManagedHome: app.ManagedHome,
		// Inert for a non-catalog image. It cannot re-place the console (already
		// pinned), but it does refuse to auto-start an app whose managed image is
		// not on that host yet.
		AppImage:  app.Image(),
		AppMounts: librarydrive.SpecMounts(app.RuntimeSpec),
		// The console's default_app can be a derived tile, so the single-writer
		// guard must key on the home-owning app here too. No §5 pin resolution: the
		// pin below is not negotiable, so a console tile whose home is on another
		// host fails at resolveHomeSpec with home_not_provisioned rather than being
		// placed elsewhere.
		HomeAppID:        homeAppID(app),
		NoHomeSettleWait: true,
		PinHostID:        hostID, // the display lives here; not scheduler-picked
		// Mic unset: local_only console launches have no WebRTC pipeline
		// (agent-api.md), so capture never applies regardless of the setting.
	}
	// A console auto-start shares the user's Steam library exactly as a launch
	// does: the same single-Steam decision, claim and hold, so the desktop that
	// comes up on the display is the signed-in Steam the user expected
	// (control-api.md §Storage, "A shared Steam library").
	sharedHome, notice, err := c.store.sharedHomeChoice(ctx, app, userID, false)
	if err != nil {
		return "", fmt.Errorf("console auto-start: shared home: %w", err)
	}
	p.SharedHomeAppID = sharedHome
	if app.ManagedHome {
		owner, err := c.store.HomeHostForApp(ctx, userID, homeAppID(app))
		if err != nil {
			return "", fmt.Errorf("console home location: %w", err)
		}
		if (app.IsDerived() && owner == "") || (owner != "" && owner != hostID) {
			return "", ErrHomeNotProvisioned
		}
	}

	sess, err := c.store.ScheduleAndCreate(ctx, p)
	var settling *homeHoldSettlingError
	var inUse *HomeInUseError
	if errors.As(err, &inUse) && (inUse.parkedID != "" || inUse.releasedID != "") {
		// A console launch never claims: it is direct-display, a parked session
		// stream_only. Stop the parked holder; its terminal report re-runs auto-start.
		if inUse.parkedID != "" {
			c.supersedeParkedHolder(ctx, userID, inUse.parkedID, "")
		}
		return "", fmt.Errorf("console auto-start: schedule: %w (a warm-Steam runtime is stopping)", ErrConsoleHomeSettling)
	}
	if errors.As(err, &settling) {
		return "", fmt.Errorf("console auto-start: schedule: %w (session %s)", ErrConsoleHomeSettling, settling.holder)
	}
	if err != nil {
		return "", fmt.Errorf("console auto-start: schedule: %w", err)
	}
	c.log.Info("console auto-start: session scheduled",
		"session_id", sess.ID, "host_id", hostID, "user_id", userID, "app_id", appID)
	// A sharing auto-start that had to open without the library says why in the
	// log: the console has no response to carry a notice.
	if sess.notice != "" {
		notice = sess.notice
	}
	if notice != "" {
		c.log.Info("console auto-start: running without the Steam library",
			"session_id", sess.ID, "app_id", appID, "notice", notice)
	}
	c.afterLaunchAdmitted(ctx, userID, app)

	// Resolve the dispatchable spec: the per-(user, app) home mount for a
	// managed-home app, plus the tile's STEAM_STARTUP_FLAGS for a derived tile.
	//
	// `|| app.IsDerived()` is load-bearing here, not symmetry. The flag injection
	// lives inside resolveHomeSpec, so gating on ManagedHome alone dispatched the
	// parent's raw spec for a tile whose parent is not managed-home — Steam
	// launching the client instead of the game, silently. This path has no §5 pin
	// to refuse it first, so nothing else stands in front. It is also the only
	// caller where RequireHome is the sole thing between a console-configured tile
	// and a silently-provisioned empty Steam home.
	dispatchSpec := app.RuntimeSpec
	if app.ManagedHome || app.IsDerived() {
		if sess.HostID == nil {
			c.failBeforeAgent(sess.ID, sess.AdoptSessionID, sess.HostID, "app scheduled without a host")
			return "", fmt.Errorf("console auto-start: app scheduled without a host")
		}
		dispatchSpec, err = c.resolveHomeSpec(ctx, app, userID, *sess.HostID)
		if err == nil && sess.SharedHomeAppID != nil {
			// The shared mount nests over the own home, so it goes last — the
			// order the launch dispatch and the home binding both expect.
			dispatchSpec, err = c.injectSharedHomeMount(ctx, dispatchSpec, app, userID, *sess.SharedHomeAppID, *sess.HostID)
		}
		if err != nil {
			// failBeforeAgent, not failSession: the schedule may have created the
			// Steam claim on this host for the shared mount, and a claim left
			// behind pins the user's Steam here with no data (as it would for a
			// launch failing the same way).
			c.failBeforeAgent(sess.ID, sess.AdoptSessionID, sess.HostID, fmt.Sprintf("home mount: %v", err))
			return "", fmt.Errorf("console auto-start: home mount: %w", err)
		}
	}

	dispatchSpec, err = c.applyRegionInput(ctx, dispatchSpec, userID, sess.DeviceID)
	if err != nil {
		c.failBeforeAgent(sess.ID, sess.AdoptSessionID, sess.HostID, fmt.Sprintf("region and input values: %v", err))
		return "", fmt.Errorf("console auto-start: region and input values: %w", err)
	}

	expectedHome := expectedHomeDispatch(app)
	go c.dispatchAssignStartWithTopology(sess, dispatchSpec, videoTopology, &expectedHome)

	return sess.ID, nil
}

// checkConsoleTopology fails closed on anything but `local_only`, the only
// console topology: no encode slot, no signaling token.
func checkConsoleTopology(videoTopology string) error {
	if videoTopology == console.ConsoleVideoTopology {
		return nil
	}
	return fmt.Errorf("invalid console video topology %q: a console session is %q", videoTopology, console.ConsoleVideoTopology)
}

// StopConsoleSession is the normal Stop teardown without its ack wait. Its
// capacity-path callers run on the agent's read loop, the loop that would read
// that ack, so the wait could only time out (#477); the agent's terminal
// session_state confirms the stop. Satisfies agentws.Events.
func (c *Coordinator) StopConsoleSession(ctx context.Context, sessionID, reason string) error {
	_, err := c.stop(ctx, sessionID, nil, reason, false)
	return err
}

// ConsoleSessionActive reports whether a recorded auto-started console session is
// still non-terminal, so the auto-start tracker can clear a session that died on
// its own and let the level-triggered always-on relaunch. Unknown or deleted is
// not active. Satisfies agentws.Events.
func (c *Coordinator) ConsoleSessionActive(ctx context.Context, sessionID string) bool {
	hs, err := c.store.GetSessionHostState(ctx, sessionID)
	if err != nil {
		return false
	}
	return hs.State == StatePending || hs.State.HoldsReservation()
}

// ConsoleSessionEnded reads when a session ended (zero while still live; a failed
// read fails closed to now) and whether it was a console session (console.SessionSQL)
// its user stopped, for console self-heal: a relaunch never acts on a display report
// older than the end, and a user's stop holds. A user stopping a streamed session must
// not hold the console back. Satisfies agentws.Events.
func (c *Coordinator) ConsoleSessionEnded(ctx context.Context, sessionID string) (time.Time, bool) {
	var endedAt *time.Time
	var held bool
	err := ErrNotFound
	if isValidUUID(sessionID) {
		err = c.store.pool.QueryRow(ctx, `
			SELECT ended_at, `+console.SessionSQL+` AND stop_reason IS NOT DISTINCT FROM $2
			FROM sessions WHERE id = $1::uuid`, sessionID, stopReasonUserRequested).Scan(&endedAt, &held)
	}
	if err != nil {
		// Fail closed: "ended now" makes self-heal wait for the agent's next
		// report (at most 15 s) rather than relaunch from one that may be stale.
		c.log.Warn("console self-heal: read the ended session failed", "session_id", sessionID, "err", err)
		return time.Now(), false
	}
	if endedAt == nil {
		return time.Time{}, held
	}
	return *endedAt, held
}
