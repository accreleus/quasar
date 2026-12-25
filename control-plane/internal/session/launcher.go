// launcher.go — the assign→start launch handshake and stuck-start watchdog.
package session

import (
	"context"
	"errors"
	"fmt"
	"time"

	"github.com/accreleus/quasar/control-plane/internal/agentws"
	"github.com/accreleus/quasar/control-plane/internal/librarydrive"
	"github.com/accreleus/quasar/control-plane/internal/profile"
	"github.com/accreleus/quasar/control-plane/internal/tier"
	"github.com/accreleus/quasar/control-plane/internal/wtendpoint"
)

// LaunchByProfile resolves the selected launch profile (or the legacy tier) to
// concrete stream parameters, gates eligibility, persists the launch profile id,
// schedules+creates, then resolves post-placement which rung the session gets.
//
// Errors: ErrNotFound (404), ErrProfileUnknown (400), ErrProfileIneligible
// (409), ErrRungCodecNotAvailable (400), ErrCodecUnsupportedByHost (409), plus
// the scheduler's admission errors.
func (c *Coordinator) LaunchByProfile(ctx context.Context, userID string, lp LaunchParams) (LaunchResult, error) {
	// A repeat is answered before the launch is judged: none of the checks or
	// side effects below may run for it. scheduleAttempt reads again under the
	// user lock, which is what decides a race.
	if err := idempotentReplay(ctx, c.store.pool, userID, lp.IdempotencyKey, lp.RequestHash); err != nil {
		return LaunchResult{}, err
	}
	app, err := c.store.GetLaunchApp(ctx, lp.AppID)
	if err != nil {
		return LaunchResult{}, err
	}

	// Entitlement pre-check (§6.3). NOT the authorization boundary — that is the
	// same predicate with FOR SHARE inside scheduleAttempt — and must never
	// replace it. It exists for error ORDERING: two gates below return 409 before
	// ScheduleAndCreate, so the 409/403/400 split would otherwise be an oracle for
	// an app's launch-profile allow-list. After GetLaunchApp, so an unknown or
	// disabled app is still 404. No role arm, here or in the transaction (§6.5).
	entitled, err := c.store.IsEntitled(ctx, userID, app.ID)
	if err != nil {
		return LaunchResult{}, err
	}
	if !entitled {
		return LaunchResult{}, ErrNotEntitled
	}

	// The app's launchable-launch-profile allow-list; empty is unrestricted.
	// Resolved once for both branches: the explicit path enforces it, the implicit
	// path filters through it.
	restriction, err := c.store.AppProfileRestrictionFor(ctx, app)
	if err != nil {
		return LaunchResult{}, err
	}

	// The override-policy hatch: an explicit `stream` block means the operator is
	// forcing concrete values, so user_overrides_allowed / `force` does not apply.
	//
	// Carve-out: a `force` app pins one launch profile, so naming that same
	// profile_id overrides nothing — resolveLaunchProfile lands on the chain the
	// implicit path would. A different profile_id is a real override and 409s.
	if lp.ProfileID != "" && !lp.Override.any() {
		isForcedNoOp := app.ProfilePolicy == "force" && app.DefaultProfileID != nil && lp.ProfileID == *app.DefaultProfileID
		if !isForcedNoOp {
			allowed, err := c.store.ProfileOverrideAllowed(ctx, app, lp.IsAdmin)
			if err != nil {
				return LaunchResult{}, err
			}
			if !allowed {
				return LaunchResult{}, ErrProfileOverrideDisabled
			}
		}
	}
	// Allow-list enforcement; the client-side menu filter is only a convenience.
	// It must stay OUTSIDE the `!Override.any()` guard: `stream` on POST
	// /v1/sessions has no role gate, so nesting it there let any caller launch a
	// removed chain by adding one field, and an override also short-circuits
	// resolveLaunchProfile so the disallowed chain got persisted and dispatched.
	// The override hatch beats eligibility; it never beats operator configuration
	// of which chains an app offers. Runs after the override-policy block, fixing
	// the precedence of the two 409s. Admin's bypass is a server-verified
	// users.role read, never a client assertion.
	if lp.ProfileID != "" && !lp.IsAdmin && !restriction.Permits(lp.ProfileID) {
		c.log.Info("UI-P5: launch profile refused by the app's allow-list",
			"user_id", userID, "app_id", app.ID, "profile_id", lp.ProfileID,
			"had_stream_override", lp.Override.any())
		return LaunchResult{}, ErrProfileNotLaunchableForApp
	}
	if lp.ProfileID == "" && !lp.Override.any() {
		// No in-code-catalog fallback: a control plane that cannot read
		// launch_profiles cannot serve the request, and launching at settings
		// guessed from a compiled-in table is worse than a 500.
		catalog, err := c.store.ListLaunchProfiles(ctx, true)
		if err != nil {
			return LaunchResult{}, fmt.Errorf("load launch profiles: %w", err)
		}
		// Narrow BEFORE evaluating, or the implicit path resolves profiles the
		// explicit path is rejected for and the allow-list binds only clients that
		// bother to name a profile.
		in := c.probeEvalInput(ctx, userID, lp.DeviceID, lp.AppID)
		lp.evalIn = &in
		ev := profile.EvaluateLaunchProfiles(restriction.Filter(catalog), in)
		resolved, err := c.store.ResolveDefaultProfile(ctx, userID, app, ev.RecommendedID, restriction, usableDefaults(ev.Profiles, lp))
		if err != nil {
			return LaunchResult{}, err
		}
		lp.ProfileID = resolved
	}

	// A parked session has no viewer, so no signaling token.
	var tok signalingToken
	if !lp.parked {
		if tok, err = newSignalingToken(time.Now()); err != nil {
			return LaunchResult{}, err
		}
	}

	ov := lp.Override
	var (
		width, height, fps, bitrateKbps, playout0Ms int32
		h264                                        string
		profileID, source                           string
		// The resolved chain, empty on the legacy/tier path. Its rungs are walked
		// post-placement, once the host is known.
		launchProfile profile.LaunchProfile
	)

	if lp.ProfileID != "" {
		// Launch-profile path: resolve + gate, then base on the TOP rung, beaten
		// field-by-field by an explicit override. The top rung is the
		// highest-demand one, so admission below is evaluated against the worst
		// case; falling through post-placement only lowers demand.
		resolved, err := c.resolveLaunchProfile(ctx, userID, lp)
		if err != nil {
			return LaunchResult{}, err
		}
		launchProfile = resolved
		top, ok := resolved.TopRung()
		if !ok {
			return LaunchResult{}, ErrLaunchProfileEmpty
		}
		profileID, source = resolved.ID, "profile:"+resolved.ID
		width = pick(ov.Width, top.Width)
		height = pick(ov.Height, top.Height)
		fps = pick(ov.FPS, top.FPS)
		bitrateKbps = pick(ov.BitrateKbps, top.NominalBitrateKbps)
		// H.264 floor: Chrome's WebRTC receiver cannot decode `high` (T8, verified
		// on VA and NVENC), so the rung's preference is negotiated down for the
		// browser transport. An explicit override wins.
		//
		// The lift needs both the launching client declaring itself native and the
		// launching device's own probe decoding it: the declaration is a claim, the
		// probe is a measurement. It sets no StreamOverride field, so the envelope
		// and cert-cap blocks below still run.
		h264 = pickProfile(ov.H264Profile)
		if !ov.any() && lp.isNativeClient() {
			scope, err := c.store.ResolveDeviceScope(ctx, userID, lp.DeviceID, scopeSiteH264Lift)
			if err != nil {
				// A probe read failure must never block a launch; keep the floor.
				c.log.Warn("SPT Path-B: probe load failed, keeping H.264 floor", "user_id", userID, "err", err)
			} else if nativeHighEligible(scope.Probe, top.H264Profile) {
				h264 = top.H264Profile
				c.log.Info("SPT Path-B: native high-eligible, lifting H.264 profile",
					"user_id", userID, "profile_id", resolved.ID,
					"target_h264", top.H264Profile)
			}
		}
		playout0Ms = top.Playout0Ms
	} else {
		// Legacy path. Precedence: explicit override > tier > app default, with app
		// defaults as a CEILING (a 720p app never launches 1080p).
		//
		// apps.default_width/height/fps/bitrate_kbps are load-bearing here, not
		// dead columns: any app reaches this path via a stream override with no
		// profile_id, and it is in the frozen contract.
		selected := c.selectTier(ctx, userID, lp.DeviceID)
		width = capAndPick(ov.Width, selected.Width, app.DefaultWidth)
		height = capAndPick(ov.Height, selected.Height, app.DefaultHeight)
		fps = capAndPick(ov.FPS, selected.FPS, app.DefaultFPS)
		bitrateKbps = capAndPick(ov.BitrateKbps, selected.BitrateKbps, app.DefaultBitrateKbps)
		h264 = pickProfile(ov.H264Profile) // P1-11: per-launch override, else the floor
		playout0Ms = selected.Playout0Ms
		source = "tier:" + selected.Name
	}

	// SPT-07 probe envelope, default path only (no admin, no explicit override).
	// It only ever lowers: a safe_ceiling and an RTT-class playout0 bump derived
	// from the device probe. Computed once and applied BEFORE insert, so admission
	// never sees an inflated number, then re-applied post-placement to the
	// resolved rung's bitrate.
	env := ProbeEnvelope{}
	if !lp.IsAdmin && !ov.any() {
		scope, err := c.store.ResolveDeviceScope(ctx, userID, lp.DeviceID, scopeSiteEnvelope)
		if err != nil {
			// A probe read failure must never block a launch; proceed with defaults.
			c.log.Warn("SPT-07: probe load failed, launching without envelope", "user_id", userID, "err", err)
		} else {
			dp := scope.Probe
			env = buildProbeEnvelope(dp)
			if env.SafeCeilingKbps > 0 {
				newBitrate := applyEnvelopeToBitrate(bitrateKbps, env)
				if newBitrate < bitrateKbps {
					c.log.Info("SPT-07: probe envelope safe_ceiling applied",
						"user_id", userID,
						"probe_bw_kbps", dp.BandwidthKbps,
						"safe_ceiling_kbps", env.SafeCeilingKbps,
						"resolved_kbps", bitrateKbps,
						"clamped_kbps", newBitrate)
					bitrateKbps = newBitrate
				}
			}
			if env.Playout0BumpMs > 0 {
				c.log.Info("SPT-07: probe envelope playout0 bump applied",
					"user_id", userID,
					"probe_rtt_ms", dp.RTTMs,
					"bump_ms", env.Playout0BumpMs,
					"original_playout0_ms", playout0Ms,
					"adjusted_playout0_ms", playout0Ms+env.Playout0BumpMs)
				playout0Ms = applyEnvelopeToPlayout0(playout0Ms, env)
			}
		}
	}

	// The GRANTED mic state is request AND instance gate, resolved once and
	// persisted; never the raw request. A request against a disabled gate is not
	// an error, it resolves to false.
	micGranted := c.resolveMicGrant(ctx, lp)

	p := CreateParams{
		UserID: userID,
		// Persisted so post-placement and in-session reads resolve against the same
		// client the launch was gated on.
		DeviceID:    lp.DeviceID,
		AppID:       app.ID,
		Width:       width,
		Height:      height,
		FPS:         fps,
		BitrateKbps: bitrateKbps,
		H264Profile: h264,
		Mic:         micGranted,
		ProfileID:   profileID,
		Playout0Ms:  playout0Ms,
		// Encode slots are the only reserved dimension (#383); app.DefaultVramMB is
		// deprecated. For a derived tile this must be the PARENT's number (resolved
		// by GetLaunchApp): a tile's own resource columns are whatever the
		// background reconciler's INSERT left them at, and reading them here admits
		// a session onto a GPU with no free encode slot — the cb97bfb shape.
		NeedEncodeSlots: app.DefaultEncodeSlots,
		TokenHash:       tok.Hash,
		TokenExpires:    tok.ExpiresAt,
		// The PARENT's managed_home for a tile (a tile's own is false by CHECK), so
		// the single-writer guard fires. See CreateParams.ManagedHome.
		ManagedHome: app.ManagedHome,
		HomeAppID:   homeAppID(app),
		// The effective runtime app's image; engages the placement filter only when
		// it is an installed catalog entry.
		AppImage:  app.Image(),
		AppMounts: librarydrive.SpecMounts(app.RuntimeSpec),
		// A PyroWave slot is taken under the scheduler's locks (§The PyroWave ceiling).
		PyroWaveCandidate: pyrowaveCandidate(launchProfile, lp),
		IdempotencyKey:    lp.IdempotencyKey,
		IdempotencyHash:   lp.RequestHash,
	}
	if app.IsDerived() && app.ExternalSource == "steam" {
		p.CompatGameID = app.ExternalID
	}
	if p.RequireCodec, err = codecConstraint(launchProfile, ov); err != nil {
		return LaunchResult{}, err
	}
	if p.RequireCodec == "" {
		p.CodecPreference = c.launchCodecPreference(ctx, userID, lp.DeviceID, launchProfile)
	}

	// §5: a derived tile is placed with a HARD host pin, not an affinity. Locality
	// is only a sort preference, and a tile provisions nothing (RequireHome
	// refuses), so a host with no home for (user, parent) has nothing to mount.
	// The pin works identically under both policies.
	//
	// Stricter than locality: a tile cannot fall back to a free host and 409s
	// where a normal app would run. A session that refuses to start is one click
	// from recovery; one that silently creates a second empty Steam library is a
	// support ticket.
	if app.IsDerived() {
		homeHost, err := c.store.HomeHostForApp(ctx, userID, homeAppID(app))
		if err != nil {
			return LaunchResult{}, err
		}
		if homeHost == "" {
			// Refused before placement: nothing is reserved, and no user_homes row
			// is created on the way past.
			return LaunchResult{}, ErrHomeNotProvisioned
		}
		p.PinHostID = homeHost
	}

	// Warm Steam (control-api.md §Warm Steam). A parked session goes only to
	// its home's host, and only when that connection advertised parked
	// sessions. A family launch with a parked session tries to claim it.
	var claimStream placedStream
	var parked parkedRef
	if lp.parked {
		owner, err := c.store.HomeHostForApp(ctx, userID, homeAppID(app))
		if err != nil {
			return LaunchResult{}, err
		}
		if owner == "" || !c.hostParks(owner) {
			return LaunchResult{}, errParkRefused
		}
		// Every park is WebRTC-only (#1161): where no adoption crosses transports (amendment 106),
		// a launch that would plan WebTransport supersedes it and cold-starts Steam behind a 503,
		// so park nothing for that user (#1163).
		pin, withhold := c.launchWouldPlanWebTransport(ctx, p, owner, launchProfile, lp, ov, env, source)
		if withhold {
			return LaunchResult{}, errParkRefused
		}
		p.PinGPUIndex = pin // on a mixed-GPU host, only a GPU a WebRTC launch plans on (#1224)
		// A heartbeat never waits on a settling hold: it simply parks nothing.
		p.Kind, p.PinHostID, p.NoHomeSettleWait = KindParked, owner, true
	} else if parked, err = c.store.liveParked(ctx, userID); err != nil {
		c.log.Warn("warm steam: parked session read failed, launching without a claim", "user_id", userID, "err", err)
	} else if parked.ID != "" && parked.AppID == homeAppID(app) && parked.HostID != "" {
		claimStream, err = c.claimCandidate(ctx, &p, parked, launchProfile, lp, ov, env, source)
		if errors.Is(err, ErrCodecUnsupportedByHost) {
			// The parked GPU cannot encode the launch's codec: a failed check 4.
			cause := c.store.codecGatedCause(ctx, p, parked, c.hostParks(parked.HostID), c.hostRestreams(parked.HostID))
			c.supersedeParkedHolder(ctx, userID, parked.ID, cause)
			return LaunchResult{}, &ParkedClaimRefusedError{HolderID: parked.ID}
		}
		if err != nil {
			return LaunchResult{}, err
		}
	}
	if afterParkedRead != nil {
		afterParkedRead()
	}
	notice := ""
	if p.SharedHomeAppID, notice, err = c.store.sharedHomeChoice(ctx, app, userID, lp.parked); err != nil {
		return LaunchResult{}, err
	}

	sess, err := c.store.ScheduleAndCreate(ctx, p)
	// A claim passes the holds (candidacy.teardownHold), so they did not refuse it.
	if p.claim == nil && errors.Is(err, ErrCapacityExhausted) {
		c.logTeardownHolds(ctx, p.PinHostID)
	}
	var refused *ParkedClaimRefusedError
	var inUse *HomeInUseError
	switch {
	case !lp.parked && errors.As(err, &inUse) && (inUse.parkedID != "" || inUse.releasedID != ""):
		// The caller's own warm-Steam runtime still holds this home: retryable
		// like a refused claim, never a 409 the client does not retry.
		holder := inUse.releasedID
		if inUse.parkedID != "" {
			holder = inUse.parkedID
			c.supersedeParkedHolder(ctx, userID, inUse.parkedID, "")
		}
		err = &ParkedClaimRefusedError{HolderID: holder}
	case p.claim != nil && errors.As(err, &refused) && refused.Warming:
		// Left to finish warming; the client's retry claims it once running.
	case p.claim != nil && errors.Is(err, errClaimLost):
		// A racing launch claimed it: nothing to stop.
	case p.claim != nil && errors.Is(err, ErrCapacityExhausted):
		// The parked session stops and the client's retry launches cold. This
		// includes a claim that ran out of placement retries under contention,
		// which is rare enough not to tell apart.
		if !errors.As(err, &refused) {
			refused = &ParkedClaimRefusedError{HolderID: p.claim.id, Cause: causeNoRoom}
			err = refused
		}
		c.supersedeParkedHolder(ctx, userID, p.claim.id, refused.Cause)
	case !lp.parked && errors.Is(err, ErrCapacityExhausted):
		c.evictParkedFor(ctx, p)
	}
	if err != nil {
		if !lp.parked { // a refused heartbeat is logged by the heartbeat, at Debug
			c.logVramVetoRejection(userID, app.ID, err)
			c.logHostNotReadyRejection(userID, app.ID, err)
			c.logNoHostRejection(userID, app.ID, err)
		}
		return LaunchResult{}, err
	}
	if lp.IdempotencyKey != "" {
		// The key is bound from here: a client that has gone must find its launch
		// live on the repeat, not failed by this request's cancelled reads.
		var cancel context.CancelFunc
		ctx, cancel = context.WithTimeout(context.WithoutCancel(ctx), keyedLaunchFinishTimeout)
		defer cancel()
	}
	if p.claim != nil {
		sess.AdoptSessionID = p.claim.id
		// The claim ended the parked row by SQL, with no afterTerminal to drop its entries.
		c.forgetAppLaunchState(p.claim.id)
		if len(sess.restream) > 0 {
			c.log.Info("warm steam: claim adopted", "session_id", sess.ID, "adopts", p.claim.id, "restream", sess.restream)
		}
	}
	if sess.notice == "" {
		sess.notice = notice
	}
	if !lp.parked {
		c.afterLaunchAdmitted(ctx, userID, app)
	}
	c.log.Info("session assigned", "session_id", sess.ID, "host_id", deref(sess.HostID), "gpu_index", derefI32(sess.GPUIndex),
		"reserved_encode_slots", sess.ReservedSlots,
		"stream_source", source, "playout0_ms", playout0Ms,
		"codec_preference", p.CodecPreference)
	c.health.logGPUUtilization(ctx, deref(sess.HostID), deref(sess.GPUID))

	// Post-placement: rung resolution, cert cap, re-resolve, one write. Placement
	// picks the GPU, not the rung, so the rung resolves here, where the GPU is
	// known. A claim resolved it on the parked session's GPU before placement.
	placed := claimStream
	if p.claim != nil {
		// Planned as holding a PyroWave slot the INSERT found taken: plan it again as busy.
		// That can move the transport, a check-4 field, after the claim logged its restream;
		// the agent moves the runtime to whichever is placed (amendment 106 (d)).
		if ps := claimStream.plan; ps != nil && ps.Update.KeepPyroWaveSlot && !sess.PyroWaveSlot {
			again, err := c.planPostPlacement(ctx, &sess, launchProfile, lp, ov, env, source)
			if err != nil {
				c.log.Warn("pyrowave: re-planning a claim without a slot failed, planning it busy on WebRTC",
					"session_id", sess.ID, "err", err)
			}
			claimStream = claimWithoutSlot(claimStream, again, err)
			placed = claimStream
			if claimStream.plan != nil {
				c.log.Info("warm steam: claim re-planned without a PyroWave slot",
					"session_id", sess.ID, "transport", claimStream.plan.Update.Transport)
			}
		}
		c.persistPlacedStream(ctx, &sess, claimStream)
	} else if placed, err = c.applyPostPlacement(ctx, &sess, launchProfile, lp, ov, env, source); err != nil {
		// The codec constraint pre-empts both codec refusals; this stays the
		// backstop. Fail the session, releasing its reservation, rather than
		// dispatching a doomed assignment.
		c.failBeforeAgent(sess.ID, sess.AdoptSessionID, sess.HostID, fmt.Sprintf("rung resolution failed: %v", err))
		return LaunchResult{}, err
	}

	// A WebTransport session gets its first transport token now: the transport is only known
	// after placement, and the assign below carries the token's hash.
	transport, err := c.mintLaunchTransport(ctx, &sess, placed)
	if err != nil {
		c.failBeforeAgent(sess.ID, sess.AdoptSessionID, sess.HostID, fmt.Sprintf("transport token: %v", err))
		return LaunchResult{}, err
	}

	// Resolve the dispatchable spec; for a managed-home app this injects the
	// per-(user, app) home mount. Failure fails the session, because dispatching a
	// managed-home app without its home loses saves silently.
	dispatchSpec := app.RuntimeSpec
	// resolveHomeSpec must be entered when EITHER condition holds, on this caller
	// and the console one alike: a derived tile whose parent is not managed-home
	// would otherwise dispatch without its STEAM_STARTUP_FLAGS. Unreachable today
	// only because §5's pin refuses such a tile first.
	if app.ManagedHome || app.IsDerived() {
		if sess.HostID == nil {
			c.failBeforeAgent(sess.ID, sess.AdoptSessionID, sess.HostID, "app scheduled without a host")
			return LaunchResult{}, fmt.Errorf("app scheduled without a host")
		}
		dispatchSpec, err = c.resolveHomeSpec(ctx, app, userID, *sess.HostID)
		if err == nil && lp.parked {
			dispatchSpec, err = injectSteamFlags(dispatchSpec, parkedSteamFlags)
		}
		if err == nil && sess.SharedHomeAppID != nil {
			dispatchSpec, err = c.injectSharedHomeMount(ctx, dispatchSpec, app, userID, *sess.SharedHomeAppID, *sess.HostID)
		}
		if err != nil {
			c.failBeforeAgent(sess.ID, sess.AdoptSessionID, sess.HostID, fmt.Sprintf("home mount: %v", err))
			return LaunchResult{}, fmt.Errorf("home mount: %w", err)
		}
	}

	// The Region and Input values are read here, before the 201, so a PATCH
	// that commits after it waits for the next launch (control-api.md §Region and Input settings).
	dispatchSpec, err = c.applyRegionInput(ctx, dispatchSpec, userID, sess.DeviceID)
	if err != nil {
		c.failBeforeAgent(sess.ID, sess.AdoptSessionID, sess.HostID, fmt.Sprintf("region and input values: %v", err))
		return LaunchResult{}, fmt.Errorf("region and input values: %w", err)
	}

	// Async, so the HTTP response returns immediately with the assigned session.
	expectedHome := expectedHomeDispatch(app)
	go c.prepareAndDispatch(sess, dispatchSpec, app.Image(), &expectedHome)

	return LaunchResult{Session: sess, SignalingToken: tok.Plaintext, TokenExpiresAt: tok.ExpiresAt, Notice: sess.notice, NoticeCode: sess.noticeCode, Transport: transport}, nil
}

// keyedLaunchFinishTimeout bounds a keyed launch once it no longer follows its request.
const keyedLaunchFinishTimeout = 30 * time.Second

// mintLaunchTransport mints the first transport token when the plan chose WebTransport, sets it
// on sess for the assign dispatch and returns the options for the 201. Nil for a WebRTC session,
// including one whose plan write failed: sess then still holds the inserted webrtc values.
func (c *Coordinator) mintLaunchTransport(ctx context.Context, sess *Session, ps placedStream) (*TransportOptions, error) {
	if sess.Transport != transportWebTransport || ps.plan == nil || ps.plan.Endpoint == nil {
		return nil, nil
	}
	grant, err := c.store.MintTransportToken(ctx, sess.ID, deref(sess.DeviceID))
	if err != nil {
		return nil, err
	}
	sess.wt = &grant
	return &TransportOptions{
		URL: ps.plan.Endpoint.URL, Token: grant.Plaintext, ExpiresAt: grant.ExpiresAt, CertHashes: ps.plan.Endpoint.CertHashes,
	}, nil
}

func (c *Coordinator) prepareAndDispatch(sess Session, runtimeSpec []byte, imageRef string, expected *homeDispatchExpectation) {
	if c.lazyImages == nil && imageRef != "" {
		// Placement admits a lazy template before any host built it. Without a
		// preparer nothing would build it, so fail closed rather than assign an
		// unbuilt local tag.
		var lazyTemplate bool
		err := c.store.pool.QueryRow(c.ctx, `SELECT EXISTS(SELECT 1 FROM installed_images
			WHERE lazy AND registry_ref = '' AND local_tag = $1)`, imageRef).Scan(&lazyTemplate)
		if err != nil || lazyTemplate {
			c.failBeforeAgent(sess.ID, sess.AdoptSessionID, sess.HostID, "image preparation unavailable for lazy template")
			return
		}
	}
	// A claim adopts a runtime its parked session already built the image for.
	if c.lazyImages != nil && sess.HostID != nil && sess.AdoptSessionID == "" {
		// A template build may take minutes. It is owned by the coordinator's
		// lifecycle, not the HTTP request which has already returned 201.
		ctx, cancel := context.WithCancel(c.ctx)
		finished := make(chan struct{})
		go func() {
			ticker := time.NewTicker(500 * time.Millisecond)
			defer ticker.Stop()
			for {
				select {
				case <-finished:
					return
				case <-ctx.Done():
					return
				case <-ticker.C:
					current, err := c.store.Get(ctx, sess.ID)
					if err == nil && current.State != StateAssigned {
						cancel()
						return
					}
				}
			}
		}()
		err := c.lazyImages.PrepareLazyImage(ctx, *sess.HostID, imageRef)
		close(finished)
		cancel()
		if err != nil {
			// A stop or reconnect reap that ended the wait already owns the
			// session's outcome; only a still-assigned launch fails here.
			if current, getErr := c.store.Get(c.ctx, sess.ID); getErr == nil && current.State == StateAssigned {
				c.failBeforeAgent(sess.ID, sess.AdoptSessionID, sess.HostID, fmt.Sprintf("image preparation failed: %v", err))
			} else if getErr == nil {
				c.endUnsentStopOnHost(sess.ID, sess.HostID)
			}
			return
		}
	}
	// An operator may have stopped the session while preparation was pending.
	current, err := c.store.Get(c.ctx, sess.ID)
	if err != nil {
		return
	}
	if current.State != StateAssigned {
		// A no-op unless the row is a never-started `stopping` one (EndUnstartedStop).
		c.endUnsentStopOnHost(sess.ID, sess.HostID)
		return
	}
	c.dispatchAssignStartWithTopology(sess, runtimeSpec, "stream_only", expected)
}

// placedStream is the post-placement decision for one GPU before it is
// written: a rung plan, or on the legacy/tier path only a codec.
type placedStream struct {
	plan  *StreamPlan
	codec string // legacy path: the codec override, "" for unchanged
}

// applyTo is placedStream's effect on a session in memory.
func (ps placedStream) applyTo(sess *Session) {
	if ps.plan != nil {
		ps.plan.applyTo(sess)
	} else if ps.codec != "" {
		sess.Codec = ps.codec
	}
}

// applyPostPlacement resolves which rung a placed session starts at and writes
// it back in ONE update, mutating sess in place so the dispatched assignment and
// the persisted row agree.
func (c *Coordinator) applyPostPlacement(
	ctx context.Context,
	sess *Session,
	launchProfile profile.LaunchProfile,
	lp LaunchParams,
	ov StreamOverride,
	env ProbeEnvelope,
	source string,
) (placedStream, error) {
	ps, err := c.planPostPlacement(ctx, sess, launchProfile, lp, ov, env, source)
	if err != nil {
		return placedStream{}, err
	}
	c.persistPlacedStream(ctx, sess, ps)
	return ps, nil
}

// planPostPlacement is applyPostPlacement's decision with no write: the rung
// for sess's host and GPU. A claim runs it on the parked session's GPU before
// placement.
//
// Gather, plan, apply: reads first (gatherStreamInputs), a pure decision
// (planStream, stream_plan.go), then log, write once, apply. Hoisting the reads
// is load-bearing — when the cert cap fires the decision walks a second chain,
// and re-reading would let one launch's two walks see different probe rows.
//
// On the legacy/tier path there are no rungs; only a codec override can change
// anything, handled with the host clamp alone.
func (c *Coordinator) planPostPlacement(
	ctx context.Context,
	sess *Session,
	launchProfile profile.LaunchProfile,
	lp LaunchParams,
	ov StreamOverride,
	env ProbeEnvelope,
	source string,
) (placedStream, error) {
	if launchProfile.ID == "" {
		codec, err := c.legacyCodecOverride(ctx, sess, ov.codecOverride(), source)
		return placedStream{codec: codec}, err
	}

	in := c.gatherStreamInputs(ctx, sess, launchProfile, lp, ov, env, source)
	plan, err := planStream(in)
	c.logStreamPlan(in, plan)
	if err != nil {
		// Wrap ErrRungCodecNotAvailable with profile context so the handler can
		// report it back with the profile name in the message.
		if errors.Is(err, ErrRungCodecNotAvailable) {
			return placedStream{}, fmt.Errorf("%w (launch profile %q)", err, launchProfile.ID)
		}
		return placedStream{}, err
	}
	return placedStream{plan: &plan}, nil
}

// persistPlacedStream writes a placed stream and applies it to sess. A failed
// write is non-fatal: the session keeps the values it was inserted with, and
// sess must NOT be mutated, or the dispatched spec and the persisted row diverge.
func (c *Coordinator) persistPlacedStream(ctx context.Context, sess *Session, ps placedStream) {
	if ps.plan != nil {
		if err := c.store.UpdateSessionStream(ctx, sess.ID, ps.plan.Update); err != nil {
			c.log.Warn("post-placement stream update failed, dispatching the pre-schedule values",
				"session_id", sess.ID, "launch_profile", ps.plan.ChainID, "rung", ps.plan.RungID, "err", err)
			return
		}
	} else if ps.codec != "" && ps.codec != sess.Codec {
		if err := c.store.UpdateSessionCodec(ctx, sess.ID, ps.codec); err != nil {
			// Keep the persisted h264 floor, so sessions.codec and the dispatched
			// stream spec stay consistent.
			c.log.Warn("codec persist failed, keeping h264 floor",
				"session_id", sess.ID, "resolved_codec", ps.codec, "err", err)
			return
		}
	}
	ps.applyTo(sess)
}

// afterParkedRead runs between the launch's parked-session read and its
// scheduling transaction. Test-only; nil in production.
var afterParkedRead func()

// claimCandidate resolves the launch's stream on the parked session's GPU and
// sets p up to claim it (claim check 4 compares the result in the scheduling
// transaction).
func (c *Coordinator) claimCandidate(ctx context.Context, p *CreateParams, k parkedRef,
	launchProfile profile.LaunchProfile, lp LaunchParams, ov StreamOverride, env ProbeEnvelope, source string,
) (placedStream, error) {
	// Logged under the parked id the stream is matched against.
	prov := Session{
		ID: k.ID, UserID: p.UserID, AppID: p.AppID, HostID: &k.HostID, GPUIndex: &k.GPUIndex,
		Width: p.Width, Height: p.Height, FPS: p.FPS, BitrateKbps: p.BitrateKbps,
		H264Profile: p.H264Profile, Codec: wireCodecH264, Playout0Ms: p.Playout0Ms,
		// A claim plans like any launch: as holding the slot its INSERT will try to take.
		PyroWaveSlot: p.PyroWaveCandidate,
	}
	if lp.DeviceID != "" {
		prov.DeviceID = &lp.DeviceID
	}
	ps, err := c.planPostPlacement(ctx, &prov, launchProfile, lp, ov, env, source)
	if err != nil {
		return placedStream{}, err
	}
	ps.applyTo(&prov)
	p.Width, p.Height, p.FPS, p.BitrateKbps = prov.Width, prov.Height, prov.FPS, prov.BitrateKbps
	p.Codec, p.Playout0Ms = prov.Codec, prov.Playout0Ms
	p.claim = &parkedClaim{id: k.ID, hostParks: c.hostParks(k.HostID), restream: c.hostRestreams(k.HostID),
		restreamTransport: c.hostRestreamsTransport(k.HostID), transport: transportOrWebRTC(prov.Transport)}
	return ps, nil
}

// supersedeParkedHolder stops the caller's parked session that a launch inside
// its family could not adopt or must not wait behind. No suppression: the
// launch is inside the family. cause is the failed claim check, "" when the
// launch did not try to claim it.
func (c *Coordinator) supersedeParkedHolder(ctx context.Context, userID, parkedID, cause string) {
	stopped, err := c.stopParked(ctx, StopReasonParkedSuperseded, parkedFilter{UserID: userID, ID: parkedID})
	if err != nil {
		c.log.Warn("warm steam: stopping an unclaimable parked session failed", "session_id", parkedID, "err", err)
		return
	}
	if stopped > 0 && cause != "" {
		c.log.Info("warm steam: claim superseded", "session_id", parkedID, "cause", cause)
	}
}

// launchCodecPreference reads the device scope for an Auto launch's codec
// preference (codecPreference). A failed scope read is an empty preference,
// never a refusal; a failed history read resolves without history, as
// gatherStreamInputs does. No chain (the legacy tier path) is no preference.
func (c *Coordinator) launchCodecPreference(ctx context.Context, userID, deviceID string, chain profile.LaunchProfile) []string {
	if len(chain.Rungs) == 0 {
		return nil
	}
	scope, err := c.store.ResolveDeviceScope(ctx, userID, deviceID, scopeSitePreference)
	if err != nil {
		c.log.Warn("codec preference: device scope load failed, placing without one", "user_id", userID, "err", err)
		return nil
	}
	failed, err := c.store.RungFailures(ctx, userID, scope.DeviceKey, chain)
	if err != nil {
		c.log.Warn("codec preference: decode-failure history load failed, ranking without it",
			"user_id", userID, "profile_id", chain.ID, "err", err)
		failed = nil
	}
	return codecPreference(chain.Rungs, scope.Probe, failed)
}

// gatherStreamInputs performs every read the post-placement decision needs and
// nothing else. It never fails: each read degrades to the zero value meaning "do
// not clamp on this", because an already-admitted launch must not be refused
// over an unreadable diagnostic input.
//
// The lower chain and its failure history load unconditionally whenever a cap
// could run, which is what lets planStream stay pure: lowerProfileRung is a
// compiled-in ladder, so the hop target costs two point-reads here instead of
// I/O mid-decision.
func (c *Coordinator) gatherStreamInputs(
	ctx context.Context,
	sess *Session,
	chain profile.LaunchProfile,
	lp LaunchParams,
	ov StreamOverride,
	env ProbeEnvelope,
	source string,
) StreamInputs {
	in := StreamInputs{
		SessionID:   sess.ID,
		HostID:      sess.HostID,
		GPUIndex:    sess.GPUIndex,
		H264Profile: sess.H264Profile,
		Codec:       sess.Codec,
		Params:      lp,
		Override:    ov,
		Envelope:    env,
		Source:      source,
		Chain:       chain,
		CertMaxAge:  CertStaleness,
		Now:         time.Now(),
		Transport:   TransportInputs{Requested: lp.Transport},

		HoldsPyroWaveSlot: sess.PyroWaveSlot,
	}
	// Only a profile that can want WebTransport pays for the endpoint read.
	if sess.HostID != nil && (chain.Transport == transportWebTransport || chain.Transport == transportOptIn) {
		if host, err := wtendpoint.Load(ctx, c.store.pool, *sess.HostID); err != nil {
			c.log.Warn("transport: host endpoint load failed, planning WebRTC",
				"host_id", *sess.HostID, "err", err)
		} else {
			in.Transport.Endpoint = wtendpoint.Resolve(host, in.Now).Endpoint
		}
	}

	// Placed-host encoder capability. A missing host is an h264-only host; an
	// unreported encoder capability skips clamp 5 (unknown → allow).
	if sess.HostID != nil {
		hc, err := c.store.HostCodecs(ctx, *sess.HostID)
		if err != nil {
			c.log.Warn("rung: host codec set load failed, logging it as h264-only",
				"host_id", *sess.HostID, "err", err)
			in.HostCodecs = []string{wireCodecH264}
		} else {
			in.HostCodecs = hc
		}
		// Clamp 1's set. A failed read floors at h264, never the host union: the
		// union is what dispatched AV1 to a GPU that cannot encode it (#303).
		in.GPUCodecs = []string{wireCodecH264}
		if sess.GPUIndex != nil {
			if gc, err := c.store.GPUCodecs(ctx, *sess.HostID, *sess.GPUIndex); err != nil {
				c.log.Warn("rung: GPU codec set load failed, assuming h264-only",
					"host_id", *sess.HostID, "gpu_index", *sess.GPUIndex, "err", err)
			} else {
				in.GPUCodecs = gc
			}
		}
		known, hw, encName, err := c.store.HostHardwareEncoder(ctx, *sess.HostID)
		if err != nil {
			c.log.Warn("rung: host encoder capability load failed, skipping the hardware-encoder clamp",
				"host_id", *sess.HostID, "err", err)
		} else {
			in.HostEncoder = hostEncoderCaps{Known: known, HardwareEncoder: hw, Name: encName}
		}
		// The per-codec throughput hint for clamp 6, written onto the same
		// HostEncoder struct clamp 5 reads. A read error leaves it nil, which is
		// "unknown" and clamps nothing — unlike the codec set there is no floor to
		// degrade to, and none is wanted (Store.HostCodecPixelRates).
		if rates, err := c.store.HostCodecPixelRates(ctx, *sess.HostID); err != nil {
			c.log.Warn("rung: host codec throughput load failed, skipping the encoder-throughput clamp",
				"host_id", *sess.HostID, "err", err)
		} else {
			in.HostEncoder.PixelRates = rates
		}
	}

	// The launching device's decode probe and its clamp-4 history (§4.4), from the
	// one scope so both describe the same client. An unresolved scope is non-fatal:
	// HEVC and AV1 stay hard-gated off, the decode-height clamp and clamp 4 are
	// skipped, and no coarse per-user history stands in.
	scope, scopeErr := c.store.ResolveDeviceScope(ctx, sess.UserID, deref(sess.DeviceID), scopeSiteRung)
	if scopeErr != nil {
		c.log.Warn("rung: device scope load failed, resolving without decode capabilities or history",
			"user_id", sess.UserID, "err", scopeErr)
	} else {
		in.Probe = scope.Probe
		if fr, err := c.store.RungFailures(ctx, sess.UserID, scope.DeviceKey, chain); err != nil {
			c.log.Warn("rung: decode-failure history load failed, resolving without it",
				"user_id", sess.UserID, "profile_id", chain.ID, "err", err)
		} else {
			in.FailedRungs = fr
		}
	}

	if !in.capEligible() {
		return in
	}

	// The cap's hop target, and the certs both chains could be judged against.
	rungIDs := rungIDsOf(chain)
	in.LowerChainID = lowerProfileRung(chain.ID)
	if in.LowerChainID != "" {
		lower, err := c.store.GetLaunchProfile(ctx, in.LowerChainID)
		if err != nil {
			// Recorded, not warned: this read happens on every cap-eligible launch
			// but only matters when a cap hops, and logStreamPlan warns on those.
			in.LowerChainErr = err
		} else {
			in.LowerChain = lower
			rungIDs = append(rungIDs, rungIDsOf(lower)...)
			// The failure set is keyed by rung id across every chain, so the read
			// above already covers the cap target.
			in.LowerFailed = in.FailedRungs
		}
	}

	// The placed GPU's current driver identity, which pickCert refuses a measurement
	// from another driver against. A read error leaves it empty, i.e. unknown, which
	// caps against every row exactly as before the identity existed.
	if identity, err := c.store.GPUDriverIdentity(ctx, *sess.HostID, int(*sess.GPUIndex)); err != nil {
		c.log.Warn("rung: GPU driver identity load failed, matching certs without it",
			"host_id", *sess.HostID, "gpu_index", *sess.GPUIndex, "err", err)
	} else {
		in.GPUDriverIdentity = identity
	}

	certs, err := c.store.CertsForRungs(ctx, *sess.HostID, int(*sess.GPUIndex), rungIDs, CertStaleness)
	if err != nil {
		c.log.Warn("SPT-06: cert lookup error, proceeding uncapped",
			"host_id", *sess.HostID, "profile_id", chain.ID, "err", err)
	} else {
		in.Certs = certs
	}
	return in
}

// rungIDsOf lists a chain's rung ids, for the batch cert read.
func rungIDsOf(chain profile.LaunchProfile) []string {
	out := make([]string, 0, len(chain.Rungs))
	for _, r := range chain.Rungs {
		out = append(out, r.ID)
	}
	return out
}

// logStreamPlan emits the launch-path diagnostics: one "rung resolved" line per
// walk, the cert-cap line, the envelope clamp. Reconstructed from the plan
// rather than passed a logger, so planStream stays pure and tests assert on
// values rather than log output.
func (c *Coordinator) logStreamPlan(in StreamInputs, plan StreamPlan) {
	for _, w := range plan.Walks {
		// failed_rungs comes from the WALK, not from in: the cap target resolves
		// against its own failure set, and pairing one walk's verdicts with the
		// other's history makes the line contradict itself.
		c.log.Info("rung resolved",
			"session_source", in.Source,
			"launch_profile", w.ChainID,
			"override", w.Decision.Override,
			"considered", formatRungVerdicts(w.Decision.Considered),
			"host_codecs", in.HostCodecs,
			"gpu_codecs", in.GPUCodecs,
			"host_hw_encoder_known", in.HostEncoder.Known,
			"host_hw_encoder", in.HostEncoder.HardwareEncoder,
			// Raw map, so a clamp-6 rejection can be read against the number that
			// caused it without a second query.
			"host_codec_pixel_rates", in.HostEncoder.PixelRates,
			"device_hevc", in.Probe != nil && in.Probe.HEVC,
			"device_av1", in.Probe != nil && in.Probe.AV1,
			"device_max_decode_height", probeDecodeHeight(in.Probe),
			"failed_rungs", keys(w.Failed),
			"floor_fired", w.Decision.Floor,
			"result_rung", w.Decision.ResultRung,
			"result_codec", w.Decision.Result,
			"err", w.Err)
	}

	switch plan.CapOutcome {
	case capApplied:
		// encoder/driver_identity say which measurements were eligible at all —
		// without them a cap that fired (or did not) cannot be explained after a
		// driver change.
		c.log.Info("SPT-06: cert cap applied",
			"session_id", in.SessionID, "original_profile", in.Chain.ID,
			"original_rung", plan.Walks[0].Decision.ResultRung,
			"capped_profile", plan.ChainID, "capped_rung", plan.RungID,
			"encoder", in.HostEncoder.Name, "driver_identity", in.GPUDriverIdentity)
	case capLowerUnreadable:
		c.log.Warn("SPT-06: cert cap target launch profile unreadable, proceeding uncapped",
			"session_id", in.SessionID, "profile_id", in.Chain.ID,
			"capped_profile_id", plan.CapTarget, "err", in.LowerChainErr)
	case capLowerEmpty:
		c.log.Warn("SPT-06: cert cap target launch profile has no rungs, proceeding uncapped",
			"session_id", in.SessionID, "capped_profile_id", plan.CapTarget)
	case capLowerFailed:
		c.log.Warn("SPT-06: cert cap target holds only failed rungs of the requested codec, proceeding uncapped",
			"session_id", in.SessionID, "capped_profile_id", plan.CapTarget, "codec", in.Override.codecOverride())
	case capUnresolvable:
		c.log.Warn("SPT-06: cert cap target chain did not resolve, proceeding uncapped",
			"session_id", in.SessionID, "capped_profile_id", plan.CapTarget,
			"err", plan.Walks[len(plan.Walks)-1].Err)
	}

	if plan.RungBitrateKbps > 0 && plan.Update.BitrateKbps < plan.RungBitrateKbps {
		c.log.Info("SPT-07: probe envelope re-applied to the resolved rung",
			"session_id", in.SessionID, "rung", plan.RungID,
			"rung_kbps", plan.RungBitrateKbps, "clamped_kbps", plan.Update.BitrateKbps)
	}
}

// legacyCodecOverride handles the profile-less path, where there are no rungs.
// Without an override the codec stays at the inserted h264 floor; with one, the
// host-encoder clamp still applies — that is never overridable.
func (c *Coordinator) legacyCodecOverride(ctx context.Context, sess *Session, override, source string) (string, error) {
	if override == "" || override == sess.Codec {
		return "", nil
	}
	gpuCodecs := []string{wireCodecH264}
	if sess.HostID != nil && sess.GPUIndex != nil {
		if gc, err := c.store.GPUCodecs(ctx, *sess.HostID, *sess.GPUIndex); err != nil {
			c.log.Warn("codec: GPU codec set load failed, assuming h264-only",
				"host_id", *sess.HostID, "gpu_index", *sess.GPUIndex, "err", err)
		} else {
			gpuCodecs = gc
		}
	}
	if !codecSet(gpuCodecs)[override] {
		return "", ErrCodecUnsupportedByHost
	}
	c.log.Info("codec resolved", "session_source", source, "override", override, "result", override)
	return override, nil
}

// logVramVetoRejection makes a veto visible (#383 §4.4): one line per refused
// GPU with every number behind the decision, since a veto is otherwise
// indistinguishable from slot exhaustion (same retryable 503).
//
// Spec deviation: §4.4 also wants a session_trace_event, but
// session_trace_events.session_id is NOT NULL REFERENCES sessions(id) and an
// admission rejection persists no session row. The log carries the same payload.
// A nil or non-veto error is a no-op.
func (c *Coordinator) logVramVetoRejection(userID, appID string, err error) {
	var veto *VramVetoRejection
	if !errors.As(err, &veto) {
		return
	}
	for _, g := range veto.Candidates {
		attrs := []any{
			"user_id", userID,
			"app_id", appID,
			"gpu_id", g.GPUID,
			"host_id", g.HostID,
			"gpu_index", g.GPUIndex,
			"vram_mb_total", g.VramMBTotal,
			"min_free_mb", veto.Veto.MinFreeMB,
			"inflight_estimate_mb", veto.Veto.InflightMB,
			"inflight_sessions", g.InflightN,
			"debit_mb", g.DebitMB,
			"staleness_secs", veto.Veto.StalenessSecs,
		}
		if g.VramMBFree != nil {
			attrs = append(attrs, "vram_mb_free", *g.VramMBFree)
		} else {
			attrs = append(attrs, "vram_mb_free", "unknown")
		}
		if g.SampledAt != nil {
			attrs = append(attrs, "vram_sampled_at", g.SampledAt.UTC().Format(time.RFC3339Nano))
		} else {
			attrs = append(attrs, "vram_sampled_at", "never")
		}
		if g.SampleAgeMs != nil {
			attrs = append(attrs, "sample_age_ms", *g.SampleAgeMs)
		}
		c.log.Warn("admission: live free-VRAM veto refused a GPU with free encode slots", attrs...)
	}
}

// logHostNotReadyRejection makes a readiness refusal diagnosable: the response
// names nothing, so this is the only place the excluded GPUs and
// the scope that excluded them appear. A nil or non-readiness error is a no-op.
func (c *Coordinator) logHostNotReadyRejection(userID, appID string, err error) {
	var rej *HostNotReadyRejection
	if !errors.As(err, &rej) {
		return
	}
	for _, g := range rej.Candidates {
		c.log.Warn("admission: the readiness gate excluded a GPU that would otherwise have been picked",
			"user_id", userID,
			"app_id", appID,
			"gpu_id", g.GPUID,
			"host_id", g.HostID,
			"gpu_index", g.GPUIndex,
			"readiness_block_host", g.BlockHost,
			"readiness_block_homes", g.BlockHomes,
			"readiness_blocked_gpu", g.GPUBlocked)
	}
}

// logNoHostRejection makes a no_host_available refusal diagnosable: the
// response names no host, so this is the only place the fleet counts behind
// it appear. A nil or non-NoHostRejection error is a no-op.
func (c *Coordinator) logNoHostRejection(userID, appID string, err error) {
	var rej *NoHostRejection
	if !errors.As(err, &rej) {
		return
	}
	c.log.Info("launch refused: no host available",
		"user_id", userID,
		"app_id", appID,
		"online_hosts", rej.OnlineHosts,
		"hosts_capacity_not_ok", rej.HostsCapacityNotOK,
		"gpus_unreported", rej.GPUsUnreported,
		"hosts_recently_registered", rej.HostsRecentlyRegistered,
		"hosts_image_failed", rej.HostsImageFailed)
}

// dispatchAssignStart performs the two-step agent handshake: assign, then start.
// Either step failing (reject, timeout, agent not connected) fails the session
// and releases its reservation. starting→running then arrives via AgentState.
// It resolves the Region and Input values now: for a session no user launch
// is waiting on (a parked one, a certification cell).
func (c *Coordinator) dispatchAssignStart(sess Session, runtimeSpec []byte, expected *homeDispatchExpectation) {
	runtimeSpec, err := c.applyRegionInput(c.ctx, runtimeSpec, sess.UserID, sess.DeviceID)
	if err != nil {
		c.failBeforeAgent(sess.ID, sess.AdoptSessionID, sess.HostID, fmt.Sprintf("region and input values: %v", err))
		return
	}
	c.dispatchAssignStartWithTopology(sess, runtimeSpec, "stream_only", expected)
}

// dispatchAssignStartWithTopology sends runtimeSpec as given: the caller has
// already applied the Region and Input values.
func (c *Coordinator) dispatchAssignStartWithTopology(sess Session, runtimeSpec []byte, videoTopology string, expected *homeDispatchExpectation) {
	if sess.HostID == nil || sess.GPUIndex == nil {
		c.failBeforeAgent(sess.ID, sess.AdoptSessionID, sess.HostID, "session missing host/gpu placement")
		return
	}
	hostID := *sess.HostID
	// The resolved RUNG's ABR floor, for the agent's in-session governor. It must
	// read the rung, not the launch profile: a chain has no single floor, and one
	// that fell through to a lower rung has a lower floor. No rung resolved ⇒ 0,
	// and the agent keeps its env/ratio fallback.
	var abrFloorKbps int32
	if sess.StreamProfileID != nil {
		if floor, err := c.store.RungABRFloor(c.ctx, *sess.StreamProfileID); err == nil {
			abrFloorKbps = floor
		}
	}

	// Omit the default h264 so the wire stays byte-identical to the
	// pre-multi-codec shape for H.264 sessions; absent ⇒ h264 (agent-api.md).
	streamCodec := sess.Codec
	if streamCodec == wireCodecH264 {
		streamCodec = ""
	}
	assign := agentws.SessionAssignCmd{
		Type:      "session_assign",
		ID:        newCmdID(),
		SessionID: sess.ID,
		GPUIndex:  *sess.GPUIndex,
		App:       runtimeSpec,
		Stream: agentws.StreamSpec{
			Width: sess.Width, Height: sess.Height, FPS: sess.FPS,
			BitrateKbps: sess.BitrateKbps, H264Profile: sess.H264Profile,
			AbrFloorKbps: abrFloorKbps,
			Codec:        streamCodec,
			// Already the GRANTED state (resolved in LaunchByProfile); `omitempty`
			// keeps the wire byte-identical for every non-mic session.
			Mic: sess.Mic,
		},
		Resources:      agentws.ResourceSpec{VRAMMB: sess.ReservedVram, EncodeSlots: sess.ReservedSlots},
		VideoTopology:  videoTopology,
		Kind:           sess.Kind,
		AdoptSessionID: sess.AdoptSessionID,
	}
	if sess.mapsGETool {
		// fitCompatTools fills it under lock; no advisory read here whose failure could drop the tool.
		// An adoption too: the agent may decline it and build fresh from this assign (#1908).
		assign.CompatTools = &agentws.CompatToolsSpec{Required: true}
	} else {
		assign.CompatTools = c.compatToolsFor(sess.AppID, hostID)
	}
	if sess.wt != nil {
		exp := sess.wt.ExpiresAt
		assign.Transport, assign.WTTokenHash, assign.WTTokenExpiresAt = transportWebTransport, sess.wt.Hash, &exp
		assign.PyroWave = sess.PyroWave.grant()
	}
	crossTransport := adoptCrossesTransport(sess, assign.Transport)
	if !c.sendHomeBoundAssign(hostID, sess.ID, runtimeSpec, assign, expected, crossTransport) {
		return
	}

	// A stop can take the row between the assign ack and here. The agent drops a
	// pending-only assignment when that stop arrives, so a start now would be
	// refused ("no assignment") for a session its user already stopped (#1451).
	// Nothing will ever start that assignment, so this abandonment ends the row
	// itself where the agent cannot report it (endUnsentStop, #940): no-op for an
	// agent with the home-cleanup ledger, which reports `stopped` from it.
	if c.stopInGrace(sess.ID) {
		c.log.Info("session start withheld: a stop took the session after the assign",
			"session_id", sess.ID)
		c.endUnsentStopOnHost(sess.ID, &hostID)
		return
	}

	if !c.sendSessionStart(sess, hostID, crossTransport) {
		return
	}
	c.log.Info("session start dispatched", "session_id", sess.ID)
	// `running` arrives via the agent's session_state callback. Arm the
	// stuck-start watchdog: the agent acked start, so it must reach running
	// within the window or be reaped.
	go c.watchStartToRunning(sess.ID, hostID)
}

// adoptCrossesTransport reports whether this adoption moves the runtime between
// assigned transports in either direction (amendment 106).
func adoptCrossesTransport(sess Session, wireTransport string) bool {
	return sess.AdoptSessionID != "" &&
		transportOrWebRTC(wireTransport) != transportOrWebRTC(sess.AdoptTransport)
}

// sendSessionStart dispatches session_start and checks the ack. For an adoption
// across transports, the exact dispatch connection must advertise
// adopt_restream_transport_v1 (amendment 106).
func (c *Coordinator) sendSessionStart(sess Session, hostID string, crossTransport bool) bool {
	start := agentws.SessionStartCmd{Type: "session_start", ID: newCmdID(), SessionID: sess.ID}
	var res agentws.AckResult
	var err error
	provider, epochAware := c.dispatcher.(interface {
		CurrentHomeCommandEpoch(string) (agentws.HomeCommandEpoch, bool)
	})
	// Drive support is read on the epoch that enqueues the start, which may not be the one
	// that took the assign (control-api.md §Library drives, "At launch"): sendAppCommand
	// decides it as the frame is queued. No connection at this moment is no reason for the
	// unordered path below: a new one may be back by the send, and a root declared. Only an
	// epoch without an ordered queue (test doubles) is checked here first and may take it.
	ordered := epochAware
	if epochAware {
		if epoch, ok := provider.CurrentHomeCommandEpoch(hostID); ok {
			_, ordered = epoch.(orderedEpoch)
		}
	}
	var gated bool
	var rootsErr error
	if !ordered {
		gated, rootsErr = c.store.hostRoots(c.ctx, hostID)
	}
	if ordered || crossTransport || gated {
		if epochAware {
			var sent bool
			for attempt := 0; attempt < 3; attempt++ {
				epoch, ok := provider.CurrentHomeCommandEpoch(hostID)
				if !ok {
					c.failStart(sess, hostID, "start dispatch failed: agent not connected")
					return false
				}
				if gated && !dispatcherDrives(c.dispatcher, hostID, epoch) {
					c.failStartUnsupported(sess, hostID, rootsErr)
					return false
				}
				if crossTransport && !dispatcherRestreamsTransport(c.dispatcher, hostID, epoch) {
					c.failStart(sess, hostID,
						"start dispatch failed: the agent connection cannot adopt across transports")
					return false
				}
				actx, cancel := context.WithTimeout(context.Background(), startAckTimeout)
				var queued bool
				res, queued, err = c.store.sendAppCommand(actx, epoch, hostID, start.ID, func([]string, bool) any { return start })
				cancel()
				if errors.Is(err, errDriveCommandWithheld) {
					c.failStartUnsupported(sess, hostID, nil)
					return false
				}
				if errors.Is(err, errReservedRootsUnread) {
					c.log.Error("reserved roots read failed", "session_id", sess.ID, "err", err)
					if drivesEpoch(epoch) {
						c.failStart(sess, hostID, hostStateUnreadText)
					} else {
						c.failStartUnsupported(sess, hostID, err)
					}
					return false
				}
				if err != nil && !queued {
					// Epoch vanished before enqueue; re-read the replacement epoch's capability.
					continue
				}
				sent = true
				break
			}
			if !sent {
				c.failStart(sess, hostID, "start dispatch failed: connection changed")
				return false
			}
		} else {
			if gated && !dispatcherDrives(c.dispatcher, hostID, nil) {
				c.failStartUnsupported(sess, hostID, rootsErr)
				return false
			}
			if crossTransport && !dispatcherRestreamsTransport(c.dispatcher, hostID, nil) {
				c.failStart(sess, hostID,
					"start dispatch failed: the agent connection cannot adopt across transports")
				return false
			}
			actx, cancel := context.WithTimeout(context.Background(), startAckTimeout)
			res, err = c.dispatcher.SendWithAck(actx, hostID, start.ID, start)
			cancel()
		}
	} else {
		actx, cancel := context.WithTimeout(context.Background(), startAckTimeout)
		res, err = c.dispatcher.SendWithAck(actx, hostID, start.ID, start)
		cancel()
	}
	if err != nil {
		c.failStart(sess, hostID, fmt.Sprintf("start dispatch failed: %v", err))
		return false
	}
	if !res.OK {
		if c.stopInGrace(sess.ID) {
			// The stop dropped the pending assignment and the agent refused the
			// start for an id it no longer has: nothing will ever start it.
			c.log.Info("session start refused during a stop; ending the launch",
				"session_id", sess.ID, "err", res.Error)
			c.endUnsentStopOnHost(sess.ID, &hostID)
			return false
		}
		c.failStart(sess, hostID, fmt.Sprintf("agent rejected start: %s", res.Error))
		return false
	}
	return true
}

func (c *Coordinator) failStart(sess Session, hostID, reason string) {
	c.failStartCoded(sess, hostID, reason, "")
}

func (c *Coordinator) failStartUnsupported(sess Session, hostID string, rootsErr error) {
	set, err := c.store.driveSet(c.ctx, sess.ID)
	if err != nil {
		set = []agentws.LibraryDriveBind{{}} // an unreadable set is still a set
	}
	c.failStartCoded(sess, hostID, driveWithheldText(set, rootsErr), driveWithheldCode(set))
}

func (c *Coordinator) failStartCoded(sess Session, hostID, reason, code string) {
	stopAdopter := sess.AdoptSessionID != "" && !c.stopInGrace(sess.ID)
	// Record the failure before a fast stop report can end the row cleanly.
	c.failCommandCoded(sess.ID, reason, code)
	if stopAdopter {
		// A missing start ack can leave a fresh build running under the new id.
		cmd := agentws.SessionStopCmd{Type: "session_stop", ID: newCmdID(), SessionID: sess.ID, Reason: "error"}
		if err := c.dispatcher.Send(hostID, cmd); err != nil {
			c.log.Warn("adopting session stop dispatch failed", "session_id", sess.ID, "err", err)
		}
	}
}

// sendHomeBoundAssign uses the exact authenticated command epoch for both the
// cleanup/transport-capability decisions and socket queue handoff. An epoch replaced
// before enqueue causes a fresh decision; an enqueued frame remains uncertain.
func (c *Coordinator) sendHomeBoundAssign(hostID, sessionID string, app []byte, assign agentws.SessionAssignCmd, expected *homeDispatchExpectation, crossTransport bool) bool {
	provider, epochAware := c.dispatcher.(interface {
		CurrentHomeCommandEpoch(string) (agentws.HomeCommandEpoch, bool)
	})
	for attempt := 0; attempt < 3; attempt++ {
		var epoch agentws.HomeCommandEpoch
		if epochAware {
			var ok bool
			epoch, ok = provider.CurrentHomeCommandEpoch(hostID)
			if !ok {
				c.failBeforeAgent(sessionID, assign.AdoptSessionID, &hostID, "assign dispatch failed: agent not connected")
				return false
			}
		}
		wire, ok := wireAssign(assign, c.epochParks(hostID, epoch), c.warmOn())
		if !ok {
			c.failBeforeAgent(sessionID, assign.AdoptSessionID, &hostID,
				"assign dispatch failed: the agent connection cannot take a parked session or an adoption")
			return false
		}
		// The claim or park read the capability on an earlier connection; this epoch may
		// belong to an agent without adopt_restream_transport_v1 (amendment 106).
		if crossTransport && !dispatcherRestreamsTransport(c.dispatcher, hostID, epoch) {
			c.failBeforeAgent(sessionID, assign.AdoptSessionID, &hostID,
				"assign dispatch failed: the agent connection cannot adopt across transports")
			return false
		}
		wire, err := c.fitCompatTools(wire, epoch, hostID)
		if err != nil {
			c.failBeforeAgent(sessionID, assign.AdoptSessionID, &hostID, "compat_tool_missing: "+err.Error())
			return false
		}
		set, err := c.store.driveSet(c.ctx, sessionID)
		if err != nil {
			c.log.Error("scheduled library drives unreadable", "session_id", sessionID, "err", err)
			c.failBeforeAgentCoded(sessionID, assign.AdoptSessionID, &hostID, driveUnreadableText, failureDriveUnavailable)
			return false
		}
		if !drivesEpoch(epoch) {
			gated, rootsErr := c.store.hostRoots(c.ctx, hostID)
			if len(set) > 0 || gated {
				// Before the bind: nothing is held for a command that is not sent.
				c.failBeforeAgentCoded(sessionID, assign.AdoptSessionID, &hostID, driveWithheldText(set, rootsErr), driveWithheldCode(set))
				return false
			}
		}
		capable := epoch != nil && epoch.SupportsHomeCleanup()
		hold, err := c.store.bindManagedHomeDispatchWithHold(c.ctx, sessionID, app, capable, expected)
		if errors.Is(err, errSessionNotAssigned) {
			// Whoever took the row owns its outcome and nothing reached the agent; a
			// failure here would audit a session.failed for a clean stop.
			c.log.Debug("dispatch abandoned: a stop owns the row", "session_id", sessionID, "err", err)
			c.endUnsentStop(sessionID, epoch)
			return false
		}
		if err != nil {
			c.log.Error("managed home dispatch binding failed", "session_id", sessionID, "err", err)
			c.failBeforeAgent(sessionID, assign.AdoptSessionID, &hostID, "managed home dispatch binding failed")
			return false
		}
		c.startAssignClock(sessionID)
		if epoch == nil {
			return c.commandOK(hostID, wire.ID, wire, assignAckTimeout, sessionID, "assign")
		}
		ctx, cancel := context.WithTimeout(context.Background(), assignAckTimeout)
		res, queued, sendErr := c.store.sendAppCommand(ctx, epoch, hostID, wire.ID, func(roots []string, drives bool) any {
			w := wire
			if drives {
				w.ReservedRoots, w.LibraryDrives = roots, set
			}
			return w
		})
		cancel()
		if sendErr != nil && !queued {
			if clearErr := c.store.ClearNewHomeHold(c.ctx, hold); clearErr != nil {
				c.log.Error("unstarted home hold release failed", "err", clearErr)
			}
			if errors.Is(sendErr, errReservedRootsUnread) {
				c.log.Error("reserved roots read failed", "session_id", sessionID, "err", sendErr)
				c.failBeforeAgent(sessionID, assign.AdoptSessionID, &hostID, hostStateUnreadText)
				return false
			}
			if errors.Is(sendErr, errDriveCommandWithheld) {
				// A root was declared on this host after the check above.
				c.failBeforeAgentCoded(sessionID, assign.AdoptSessionID, &hostID, driveWithheldText(set, nil), driveWithheldCode(set))
				return false
			}
			// The chosen epoch vanished before enqueue. Re-read its capability
			// and bind a new decision; do not send under the stale one.
			continue
		}
		if sendErr == nil && !res.OK {
			if clearErr := c.store.ClearNewHomeHold(c.ctx, hold); clearErr != nil {
				c.log.Error("rejected home hold release failed", "err", clearErr)
			}
			// A rejected assign caused no home side effect, so nothing was adopted.
			c.failBeforeAgent(sessionID, assign.AdoptSessionID, &hostID, fmt.Sprintf("agent rejected assign: %s", res.Error))
			return false
		}
		if sendErr != nil {
			// Queued with no ack. No start follows, so nothing was adopted.
			c.failBeforeAgent(sessionID, assign.AdoptSessionID, &hostID, fmt.Sprintf("assign dispatch failed: %v", sendErr))
			return false
		}
		return true
	}
	c.failBeforeAgent(sessionID, assign.AdoptSessionID, &hostID, "assign dispatch failed: connection changed")
	return false
}

// endUnsentStop ends a stopped launch no session command reached, when the
// agent has no home-cleanup ledger (#940): it acks a stop for an id it never got
// and reports nothing, so the row would keep its slot and home until the
// connection drops. An agent with the ledger reports `stopped` itself. Only an
// abandoned dispatch may call this: with an assign out, a start may follow it.
func (c *Coordinator) endUnsentStop(sessionID string, epoch agentws.HomeCommandEpoch) {
	if epoch == nil || epoch.SupportsHomeCleanup() {
		return
	}
	sess, err := c.store.EndUnstartedStop(c.ctx, sessionID)
	if errors.Is(err, ErrNotFound) {
		return
	}
	if err != nil {
		c.log.Error("end unsent stop failed", "session_id", sessionID, "err", err)
		return
	}
	c.afterTerminal(sess, "control_plane")
}

func (c *Coordinator) endUnsentStopOnHost(sessionID string, hostID *string) {
	provider, ok := c.dispatcher.(interface {
		CurrentHomeCommandEpoch(string) (agentws.HomeCommandEpoch, bool)
	})
	if !ok || hostID == nil {
		return
	}
	if epoch, connected := provider.CurrentHomeCommandEpoch(*hostID); connected {
		c.endUnsentStop(sessionID, epoch)
	}
}

// watchStartToRunning is the stuck-start watchdog (P2-06). A session still
// pre-running when startToRunningTimeout elapses means the agent accepted the
// work and wedged. Failing it releases its reservation in the same transaction
// (schema.md invariant #2), and the stop tells the agent to tear down what it
// did bring up so no container is orphaned. A session that reached running or a
// terminal state is left untouched, and gets no stop.
//
// The wait selects on c.ctx so shutdown cancels it without reaping.
func (c *Coordinator) watchStartToRunning(sessionID, hostID string) {
	timer := time.NewTimer(c.startToRunningTimeout)
	defer timer.Stop()
	select {
	case <-c.ctx.Done():
		return // coordinator shutting down; the watchdog's reap is moot
	case <-timer.C:
	}

	// The state check runs under the row lock: a running report racing the timer must win.
	if !c.failSessionIf(sessionID, stillStartingOn(hostID), fmt.Sprintf(
		"start timed out: agent acked start but never reported running within %s", c.startToRunningTimeout), nil, EndReasonStartTimedOut) {
		return
	}

	// Best-effort teardown so the agent does not leak a half-built session; the
	// host-disconnect reaper is the backstop if the agent is already gone.
	cmd := agentws.SessionStopCmd{Type: "session_stop", ID: newCmdID(), SessionID: sessionID, Reason: "start_timed_out"}
	ctx, cancel := context.WithTimeout(c.ctx, stopAckTimeout)
	defer cancel()
	if _, err := c.dispatcher.SendWithAck(ctx, hostID, cmd.ID, cmd); err != nil {
		c.log.Warn("stuck-start stop dispatch failed", "session_id", sessionID, "err", err)
	}
}

// selectTier intersects the launching device's probe against the tier ladder,
// falling back to Default() on any error or missing probe. A probe read failure
// must never be fatal to a launch, so errors are logged, not propagated.
func (c *Coordinator) selectTier(ctx context.Context, userID, deviceID string) tier.Tier {
	scope, err := c.store.ResolveDeviceScope(ctx, userID, deviceID, scopeSiteTier)
	if err != nil {
		c.log.Warn("AS-02: probe load failed, using default tier", "user_id", userID, "err", err)
		return tier.Default()
	}
	dp := scope.Probe
	if dp == nil {
		return tier.Default()
	}
	p := tier.Probe{
		BandwidthKbps:   dp.BandwidthKbps,
		RTTMs:           dp.RTTMs,
		MaxDecodeHeight: dp.MaxDecodeHeight,
	}
	selected := tier.Select(p)
	c.log.Info("AS-02: tier selected", "user_id", userID,
		"tier", selected.Name,
		"probe_bw", dp.BandwidthKbps,
		"probe_rtt", dp.RTTMs)
	return selected
}

// resolveMicGrant is the request AND the instance-wide gate, read fresh at
// launch, never cached. An ungranted request is never an error and never blocks
// a launch; every failure path is fail-CLOSED:
//   - request false ⇒ short-circuit, no settings read at all.
//   - c.micSettings nil (WithMicSettings never wired) ⇒ false.
//   - settings read errors ⇒ false. A transient DB blip must not fail an
//     otherwise-valid launch over a policy nicety, nor fail open.
func (c *Coordinator) resolveMicGrant(ctx context.Context, lp LaunchParams) bool {
	if !lp.Mic {
		return false
	}
	if c.micSettings == nil {
		return false
	}
	enabled, err := c.micSettings.MicCaptureEnabled(ctx)
	if err != nil {
		c.log.Warn("microphone capture: instance-setting read failed, not granting", "err", err)
		return false
	}
	return enabled
}
