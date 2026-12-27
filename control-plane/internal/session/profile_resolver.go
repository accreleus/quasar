// profile_resolver.go — launch-profile resolution and the eligibility gate.
package session

import (
	"context"

	"github.com/accreleus/quasar/control-plane/internal/profile"
)

// resolveLaunchProfile looks up the selected launch profile with its rungs and
// applies the eligibility gate:
//   - unknown id → ErrProfileUnknown.
//   - admin, or an explicit stream override → all gating bypassed.
//   - non-user-facing (debug/internal) → ErrProfileIneligible.
//   - an explicit codec no rung carries → ErrRungCodecNotAvailable (400), before
//     any read.
//   - hard eligibility failure → ErrProfileIneligible. An unmeasured probe field
//     allows (an unmeasured network never blocks a launch), but a probe-less
//     device is refused a chain whose every H.264 rung has an active decode
//     fail, because without a probe the launch dispatches only H.264.
//
// Error order (R9): the gate runs before placement, so a history fault (409)
// wins over a host fault (503 no_host_available / capacity_exhausted) when both
// apply. A host capability read that fails gates without host codecs, so the
// host side is then left to placement's 503.
//
// Hard failure means EVERY rung is ineligible, or a chain-level presentation
// failure younger than PresentationRetryAfter is on record. A chain whose top
// rung is ineligible but whose floor is fine is `risky` and allowed — the
// eligible-if-any inversion, so a 4K chain does not vanish for a client that
// cannot decode 4K.
func (c *Coordinator) resolveLaunchProfile(ctx context.Context, userID string, lp LaunchParams) (profile.LaunchProfile, error) {
	p, err := c.store.GetLaunchProfile(ctx, lp.ProfileID)
	if err != nil {
		return profile.LaunchProfile{}, ErrProfileUnknown
	}
	p = c.resolveChainTransport(ctx, p)
	if lp.IsAdmin || lp.Override.any() {
		return p, nil // operator override — skip the eligibility gate
	}
	if p.Visibility != profile.VisibilityUser {
		return profile.LaunchProfile{}, ErrProfileIneligible
	}
	// An explicit codec is judged on the rung clamp 0 will dispatch: the first rung
	// of that codec, so neither another codec's history nor a later rung of the
	// same codec decides it. No such rung is a 400 before any read or 409. Host
	// encode support is left to placement, whose answer for an explicit codec is
	// 503 no_host_available (codecConstraint), not 409.
	judged := p
	codec := lp.Override.codecOverride()
	if codec != "" {
		if _, err := codecConstraint(p, lp.Override); err != nil {
			return profile.LaunchProfile{}, err
		}
		judged.Rungs = rungsWithCodec(p.Rungs, codec)[:1]
	}
	var in profile.EvalInput
	if lp.evalIn != nil {
		in = *lp.evalIn // a copy: clearing HostCaps.Codecs below must not reach the caller's
	} else {
		in = c.probeEvalInput(ctx, userID, lp.DeviceID, lp.AppID)
	}
	if codec != "" {
		in.HostCaps.Codecs = nil
	}
	pe := profile.EvaluateLaunchProfile(judged, in)
	if pe.Eligibility == profile.EligibilityIneligible {
		c.log.Info("AS10-03: launch profile rejected as ineligible", "user_id", userID, "profile", p.ID)
		return profile.LaunchProfile{}, ErrProfileIneligible
	}
	return p, nil
}

// resolveChainTransport expands a chain's "default" transport against
// instance_settings.default_transport. A failed read plans WebRTC.
func (c *Coordinator) resolveChainTransport(ctx context.Context, p profile.LaunchProfile) profile.LaunchProfile {
	if p.Transport == transportDefault {
		def, err := c.store.DefaultTransport(ctx)
		if err != nil {
			c.log.Warn("transport: instance default load failed, planning WebRTC", "err", err)
			def = transportWebRTC
		}
		p.Transport, p.TransportInherited = def, true
	}
	return p
}

// probeEvalInput builds the eligibility input from the launching device's probe,
// its performance history and the app's host capability, the same three inputs
// GET /v1/me/profiles uses, so the menu and the gate agree. Any read failure
// degrades that input to empty (unknown allows), never to a rejection.
func (c *Coordinator) probeEvalInput(ctx context.Context, userID, deviceID, appID string) profile.EvalInput {
	in := profile.EvalInput{}
	if hc, err := c.store.profileHostCaps(ctx, userID, appID); err != nil {
		c.log.Warn("AS10-03: host capability load failed, gating without it", "user_id", userID, "err", err)
	} else {
		in.HostCaps = hc
	}

	scope, err := c.store.ResolveDeviceScope(ctx, userID, deviceID, scopeSiteEligibility)
	if err != nil {
		c.log.Warn("AS10-03: device scope load failed, gating without probe or history", "user_id", userID, "err", err)
		return in
	}
	if chains, rungs, retryDue, err := c.store.ProfileFailures(ctx, userID, scope.DeviceKey); err != nil {
		c.log.Warn("AS10-03: profile failure history load failed, gating without it", "user_id", userID, "err", err)
	} else {
		in.HistoricalFailures, in.HistoricalRungFailures, in.HistoricalRetryDue = chains, rungs, retryDue
	}
	in.Probe = eligibilityProbe(scope.Probe)
	return in
}

// eligibilityProbe projects a device probe onto eligibility's input; nil stays
// nil (absent or stale: unknown allows). The launch gate and GET /v1/me/profiles
// share it, so the menu and the launch judge codecs the same way. Without the
// codec set here, a device that decodes only H.264 and has failed its H.264 rung
// would pass the gate on HEVC rungs it cannot use and stream the failed rung.
func eligibilityProbe(dp *DeviceProbe) *profile.Probe {
	if dp == nil {
		return nil
	}
	return &profile.Probe{
		BandwidthKbps:    dp.BandwidthKbps,
		RTTMs:            dp.RTTMs,
		MaxDecodeHeight:  dp.MaxDecodeHeight,
		DisplayRefreshHz: dp.DisplayRefreshHz,
		BrowserName:      dp.BrowserName,
		// h264 is refused only by an explicit false; hevc/av1 need a true. Feeds
		// eligibility's codec_not_supported gate only; never touches HostCaps or
		// launch clamps.
		Codecs: map[profile.Codec]bool{
			profile.CodecH264: !dp.H264Refused,
			profile.CodecHEVC: dp.HEVC,
			profile.CodecAV1:  dp.AV1,
		},
	}
}

// rungsWithCodec returns the rungs whose codec is the wire codec given.
func rungsWithCodec(rungs []profile.Profile, wire string) []profile.Profile {
	var out []profile.Profile
	for _, r := range rungs {
		if w, ok := catalogToWire(r.Codec); ok && w == wire {
			out = append(out, r)
		}
	}
	return out
}
