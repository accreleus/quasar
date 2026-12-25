package hostcfg

import (
	"context"
	"encoding/json"
	"errors"
	"io"
	"log/slog"
	"net/http"
	"reflect"
	"sort"

	"github.com/accreleus/quasar/control-plane/internal/auth"
	"github.com/accreleus/quasar/control-plane/internal/httpx"
)

// Dispatcher is the subset of the agent registry the handler needs: enqueue a
// command (config_update / restart) to a host's agent. agentws.Registry.Send
// satisfies it. Kept as a local interface so hostcfg does not import agentws
// (which imports hostcfg — that would cycle).
type Dispatcher interface {
	Send(hostID string, v any) error
}

// LiveSessionCounter reports how many active sessions a host currently runs,
// used by the restart guard. session.Store satisfies it.
type LiveSessionCounter interface {
	LiveSessions(hostID string) int
}

// configUpdateCmd mirrors agentws.ConfigUpdateCmd on the wire (agent-api.md
// `config_update`). Defined locally to avoid an import cycle; only the JSON
// shape is load-bearing since Dispatcher.Send marshals it.
type configUpdateCmd struct {
	Type               string         `json:"type"` // "config_update"
	Settings           map[string]any `json:"settings"`
	SettingsDeliveryID string         `json:"settings_delivery_id,omitempty"`
}

// restartCmd mirrors agentws.RestartCmd on the wire (agent-api.md `restart`).
type restartCmd struct {
	Type string `json:"type"` // "restart"
	ID   string `json:"id"`
}

// Handler serves the admin host-settings endpoints (catalog/get/patch).
type Handler struct {
	store      *Store
	dispatcher Dispatcher
	counter    LiveSessionCounter
	audit      interface {
		Record(context.Context, string, string, string, string, map[string]any) error
	}
}

// NewHandler builds the admin config handler. dispatcher pushes config_update /
// restart to agents; counter backs the restart guard.
func NewHandler(store *Store, d Dispatcher, c LiveSessionCounter, auditors ...interface {
	Record(context.Context, string, string, string, string, map[string]any) error
}) *Handler {
	h := &Handler{store: store, dispatcher: d, counter: c}
	if len(auditors) > 0 {
		h.audit = auditors[0]
	}
	return h
}

// Register wires the admin config routes onto mux (mirrors storage.Handler).
func (h *Handler) Register(mux httpx.Router, requireAuth func(http.Handler) http.Handler, requireAdmin func(http.Handler) http.Handler) {
	admin := func(next http.Handler) http.Handler { return requireAuth(requireAdmin(next)) }
	mux.Handle("GET /v1/admin/config/catalog", admin(http.HandlerFunc(h.handleCatalog)))
	mux.Handle("GET /v1/admin/hosts/{id}/settings", admin(http.HandlerFunc(h.handleGet)))
	mux.Handle("PATCH /v1/admin/hosts/{id}/settings", admin(http.HandlerFunc(h.handlePatch)))
	mux.Handle("POST /v1/admin/hosts/{id}/restart", admin(http.HandlerFunc(h.handleRestart)))
	mux.Handle("GET /v1/admin/hosts/{id}/policy", admin(http.HandlerFunc(h.handleGetPolicy)))
	mux.Handle("PATCH /v1/admin/hosts/{id}/policy", admin(http.HandlerFunc(h.handlePatchPolicy)))
	mux.Handle("POST /v1/admin/hosts/{id}/idle-apply", admin(http.HandlerFunc(h.handleIdleApply)))
	mux.Handle("GET /v1/admin/hosts/{id}/idle-apply/{attempt_id}", admin(http.HandlerFunc(h.handleGetIdleApply)))
	mux.Handle("POST /v1/admin/hosts/{id}/idle-apply/{attempt_id}/cancel", admin(http.HandlerFunc(h.handleCancelIdleApply)))
	mux.Handle("POST /v1/admin/hosts/{id}/idle-apply/{attempt_id}/release-recovery", admin(http.HandlerFunc(h.handleReleaseRecoveryHold)))
	mux.Handle("POST /v1/admin/hosts/{id}/policy/retry", admin(http.HandlerFunc(h.handleRetryPolicy)))
	mux.Handle("GET /v1/admin/hosts/{id}/journal-review", admin(http.HandlerFunc(h.handleGetJournalReview)))
	mux.Handle("POST /v1/admin/hosts/{id}/journal-review/accept-restored", admin(http.HandlerFunc(h.handleAcceptRestoredJournal)))
}

func (h *Handler) handleGetPolicy(w http.ResponseWriter, r *http.Request) {
	view, err := h.store.GetPolicy(r.Context(), r.PathValue("id"))
	if errors.Is(err, ErrHostNotFound) {
		httpx.WriteError(w, http.StatusNotFound, httpx.CodeNotFound, "host not found")
		return
	}
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, httpx.CodeInternal, "could not load host policy")
		return
	}
	httpx.WriteJSON(w, http.StatusOK, h.policyViewForConnection(r.Context(), r.PathValue("id"), view))
}

func (h *Handler) policyViewForConnection(ctx context.Context, hostID string, view PolicyView) PolicyView {
	connected, hasConnection := h.dispatcher.(interface{ IsConnected(string) bool })
	typed, hasCapability := h.dispatcher.(interface{ SupportsTypedSettings(string) bool })
	identity, hasIdentity := h.dispatcher.(interface {
		PolicyIdentity(string) (string, string, bool)
	})
	if hasIdentity {
		_, connection, current := identity.PolicyIdentity(hostID)
		if current {
			baseline, baselineErr := h.store.DeploymentSettingsForConnection(ctx, hostID, connection)
			if baselineErr == nil && baseline != nil {
				for key, choice := range view.Choices {
					if choice.Source != "deployment" {
						continue
					}
					if value, ok := baseline[key]; ok {
						view.Resolved[key] = map[string]any{"value": value, "source": "deployment", "observed_at": nil, "evidence_id": connection}
					}
				}
			}
			for key, group := range view.Groups {
				group.Fresh = group.Status == "applied" && group.EvidenceConnection != nil && *group.EvidenceConnection == connection
				view.Groups[key] = group
			}
			hardware := view.Groups["hardware"]
			sameConnection := hardware.EvidenceConnection != nil && *hardware.EvidenceConnection == connection
			if (hardware.Fresh || hardware.Reoffered && sameConnection) && baselineErr == nil && baseline != nil {
				if effective, err := h.store.GetEffective(ctx, hostID); err == nil {
					resolved, verified := verifiedHardwareValues(hardware, view.Choices, baseline, effective)
					if verified {
						for _, key := range []string{"encoder", "render_node"} {
							if view.Choices[key].Source != "automatic" {
								continue
							}
							view.Resolved[key] = map[string]any{"value": resolved[key], "source": "automatic", "observed_at": hardware.ObservedAt, "evidence_id": connection}
						}
					}
				}
			}
		}
	}
	if hasConnection && hasCapability && connected.IsConnected(hostID) && !typed.SupportsTypedSettings(hostID) {
		for key, group := range view.Groups {
			if group.Status == "pending" {
				group.Status = "upgrade_required"
				reason := "This agent cannot verify RH05 policy; upgrade the agent to apply this choice."
				group.Remedy = &reason
				view.Groups[key] = group
			}
		}
	}
	return view
}

func (h *Handler) handlePatchPolicy(w http.ResponseWriter, r *http.Request) {
	var req struct {
		ExpectedRevision string                  `json:"expected_revision"`
		Changes          map[string]PolicyChoice `json:"changes"`
	}
	dec := json.NewDecoder(http.MaxBytesReader(w, r.Body, 1<<20))
	dec.DisallowUnknownFields()
	if err := dec.Decode(&req); err != nil {
		httpx.WriteError(w, http.StatusBadRequest, httpx.CodeValidationFailed, "invalid policy edit")
		return
	}
	if _, err := dec.Token(); !errors.Is(err, io.EOF) {
		httpx.WriteError(w, http.StatusBadRequest, httpx.CodeValidationFailed, "invalid policy edit")
		return
	}
	if !canonicalAttemptID.MatchString(r.PathValue("id")) {
		httpx.WriteError(w, http.StatusBadRequest, httpx.CodeValidationFailed, "invalid host ID")
		return
	}
	view, err := h.store.SavePolicy(r.Context(), r.PathValue("id"), req.ExpectedRevision, req.Changes, adminUserID(r))
	if errors.Is(err, ErrHostNotFound) {
		httpx.WriteError(w, http.StatusNotFound, httpx.CodeNotFound, "host not found")
		return
	}
	if errors.Is(err, ErrStaleRevision) {
		current, loadErr := h.store.GetPolicy(r.Context(), r.PathValue("id"))
		if loadErr != nil {
			httpx.WriteError(w, http.StatusInternalServerError, httpx.CodeInternal, "could not load current policy")
			return
		}
		changed, changeErr := h.store.ChangedPolicyKeysSince(r.Context(), r.PathValue("id"), req.ExpectedRevision)
		if changeErr != nil {
			httpx.WriteError(w, http.StatusInternalServerError, httpx.CodeInternal, "could not load changed policy keys")
			return
		}
		httpx.WriteJSON(w, http.StatusConflict, map[string]any{"error": map[string]any{"code": "stale_revision", "message": "policy changed since this view"}, "current": h.policyViewForConnection(r.Context(), r.PathValue("id"), current), "changed_keys": changed})
		return
	}
	if errors.Is(err, ErrUpgradeRequired) {
		httpx.WriteError(w, http.StatusConflict, "upgrade_required", "The agent has not confirmed typed ownership of this setting group.")
		return
	}
	var invalid *PolicyValidationError
	if errors.As(err, &invalid) {
		code := invalid.Code
		if code == "home_conflict" {
			code = httpx.CodeValidationFailed
		}
		httpx.WriteError(w, http.StatusBadRequest, code, err.Error())
		return
	}
	if err != nil {
		slog.Error("save host policy failed", "host_id", r.PathValue("id"), "err", err)
		httpx.WriteError(w, http.StatusInternalServerError, httpx.CodeInternal, "could not save host policy")
		return
	}
	h.nudgeNextSessionOffers(r.PathValue("id"))
	httpx.WriteJSON(w, http.StatusOK, h.policyViewForConnection(r.Context(), r.PathValue("id"), view))
}

// nudgeNextSessionOffers asks the host's agent connection to run its offer
// pass now. Offers are issued only there, so every grant is recorded on the
// connection that answers it (#498); the durable obligation carries the intent.
func (h *Handler) nudgeNextSessionOffers(hostID string) {
	if target, ok := h.dispatcher.(interface{ NudgePolicyOffers(string) }); ok {
		target.NudgePolicyOffers(hostID)
	}
}

// handleRetryPolicy re-arms one next-session group whose transient retry
// budget is exhausted (control-api.md typed host policy, Retry). Every
// non-200 response writes nothing.
func (h *Handler) handleRetryPolicy(w http.ResponseWriter, r *http.Request) {
	hostID := r.PathValue("id")
	var req struct {
		Group string `json:"group"`
	}
	dec := json.NewDecoder(http.MaxBytesReader(w, r.Body, 1<<20))
	dec.DisallowUnknownFields()
	if err := dec.Decode(&req); err != nil || req.Group == "" {
		httpx.WriteError(w, http.StatusBadRequest, httpx.CodeValidationFailed, "invalid retry request: body must be {\"group\":\"<group>\"}")
		return
	}
	if _, err := dec.Token(); !errors.Is(err, io.EOF) {
		httpx.WriteError(w, http.StatusBadRequest, httpx.CodeValidationFailed, "invalid retry request: body must be {\"group\":\"<group>\"}")
		return
	}
	if !IsPolicyGroup(req.Group) {
		httpx.WriteError(w, http.StatusBadRequest, httpx.CodeValidationFailed, "group is not a catalog policy group")
		return
	}
	err := h.store.RetryPolicyGroup(r.Context(), hostID, req.Group)
	switch {
	case errors.Is(err, ErrHostNotFound):
		httpx.WriteError(w, http.StatusNotFound, httpx.CodeNotFound, "host not found")
		return
	case errors.Is(err, ErrPolicyApprovalRequired):
		httpx.WriteError(w, http.StatusConflict, httpx.CodeConflict, "A restart-scope group is never re-armed by Retry; it proceeds only through a fresh idle approval.")
		return
	case errors.Is(err, ErrPolicyNotRetryable):
		httpx.WriteError(w, http.StatusConflict, httpx.CodeConflict, "This group is not waiting for Retry. Only a group whose retry budget is exhausted can be retried; change the setting to replace a rejected value.")
		return
	case err != nil:
		httpx.WriteError(w, http.StatusInternalServerError, httpx.CodeInternal, "could not retry host policy group")
		return
	}
	view, err := h.store.GetPolicy(r.Context(), hostID)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, httpx.CodeInternal, "could not load host policy")
		return
	}
	if h.audit != nil {
		if err := h.audit.Record(r.Context(), actorID(r), "host.policy.retry", "host", hostID, map[string]any{"group": req.Group}); err != nil {
			slog.Warn("record admin activity failed", "action", "host.policy.retry", "err", err)
		}
	}
	h.nudgeNextSessionOffers(hostID)
	httpx.WriteJSON(w, http.StatusOK, h.policyViewForConnection(r.Context(), hostID, view))
}

func (h *Handler) handleCatalog(w http.ResponseWriter, _ *http.Request) {
	httpx.WriteJSON(w, http.StatusOK, map[string]any{"knobs": Catalog()})
}

func (h *Handler) handleGet(w http.ResponseWriter, r *http.Request) {
	hostID := r.PathValue("id")
	overrides, err := h.store.Get(r.Context(), hostID)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, httpx.CodeInternal, "could not load host settings")
		return
	}
	// host-observability: the agent's reported env←overrides overlay, null when
	// never reported (control-api.md GET /v1/admin/hosts/{id}/settings).
	effective, err := h.store.GetEffective(r.Context(), hostID)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, httpx.CodeInternal, "could not load host effective settings")
		return
	}
	pendingRestart, err := h.store.GetPendingRestart(r.Context(), hostID)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, httpx.CodeInternal, "could not load host pending_restart")
		return
	}
	// wizard-v2 §S5: last-reported wire codec set, GET-only (an agent
	// observation, not an override — control-api.md). nil marshals to null, the
	// contract's "never reported"; never flatten it to ["h264"].
	codecs, err := h.store.GetCodecs(r.Context(), hostID)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, httpx.CodeInternal, "could not load host codecs")
		return
	}
	httpx.WriteJSON(w, http.StatusOK, map[string]any{
		"resolved":        Resolve(overrides),
		"overrides":       overrides,
		"effective":       effective,
		"codecs":          codecs,
		"pending_restart": pendingRestart,
	})
}

type patchReq struct {
	Overrides      map[string]any `json:"overrides"`
	RestartConfirm bool           `json:"restart_confirm"`
}

// decision is the pure outcome of a PATCH, computed without HTTP/DB so it can be
// unit-tested directly via decide().
type decision struct {
	// merged is the new full override map to persist.
	merged map[string]any
	// needsRestart is true when a restart-class knob changed.
	needsRestart bool
	// blocked is true when a restart-class change needs confirmation but the host
	// has live sessions and restart_confirm was not set: caller returns 409.
	blocked      bool
	liveSessions int
}

// decide computes the merge + restart-guard outcome for a PATCH. It is pure
// given old overrides, the request, and a live-session count; callers Validate
// req.Overrides first. A null value in req.Overrides clears that key.
func decide(old map[string]any, req patchReq, liveSessions int) decision {
	merged := map[string]any{}
	for k, v := range old {
		merged[k] = v
	}
	for k, v := range req.Overrides {
		if v == nil {
			delete(merged, k)
		} else {
			merged[k] = v
		}
	}
	needsRestart := RestartChange(old, merged)
	d := decision{merged: merged, needsRestart: needsRestart}
	if needsRestart && liveSessionRestartBlocked(liveSessions, req.RestartConfirm) {
		d.blocked = true
		d.liveSessions = liveSessions
	}
	return d
}

// liveSessionRestartBlocked is the restart-class live-session guard shared by
// PATCH .../settings (via decide) and POST .../restart (handleRestart):
// a restart-class action is refused with 409 restart_required unless the
// caller confirms, when the host holds one or more live sessions.
func liveSessionRestartBlocked(liveSessions int, confirm bool) bool {
	return liveSessions > 0 && !confirm
}

func (h *Handler) handlePatch(w http.ResponseWriter, r *http.Request) {
	hostID := r.PathValue("id")
	var req patchReq
	if err := json.NewDecoder(http.MaxBytesReader(w, r.Body, 1<<20)).Decode(&req); err != nil {
		httpx.WriteError(w, http.StatusBadRequest, httpx.CodeValidationFailed, "invalid body")
		return
	}
	if err := ValidatePatch(req.Overrides); err != nil {
		httpx.WriteError(w, http.StatusBadRequest, httpx.CodeValidationFailed, err.Error())
		return
	}
	// storage-root-constrained: home_root must be the agent's mounted root or
	// a subpath (see ValidateHomeRootUnder). The mount is the deployment
	// baseline's QUASAR_HOME_ROOT, not the effective root: an override or a
	// root reconfigured since enrollment must not narrow it (#418). A null
	// (clear) never reaches the string case below.
	if v, ok := req.Overrides["home_root"]; ok {
		if s, ok := v.(string); ok {
			policyCtx, err := h.store.PolicyEditContext(r.Context(), hostID)
			if err != nil && !errors.Is(err, ErrHostNotFound) {
				httpx.WriteError(w, http.StatusInternalServerError, httpx.CodeInternal, "could not load host storage root")
				return
			}
			if err := ValidateHomeRootUnder(s, policyCtx.MountedHomeRoot); err != nil {
				httpx.WriteError(w, http.StatusBadRequest, httpx.CodeValidationFailed, err.Error())
				return
			}
		}
	}

	old, err := h.store.Get(r.Context(), hostID)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, httpx.CodeInternal, "could not load host settings")
		return
	}

	d := decide(old, req, h.counter.LiveSessions(hostID))
	policyTarget, typedTarget := h.dispatcher.(interface {
		PolicyIdentity(string) (string, string, bool)
	})
	connectionID, typed := "", false
	if typedTarget {
		_, connectionID, typed = policyTarget.PolicyIdentity(hostID)
	}
	provisional := []string{}
	mapReady := false
	if delivery, ok := h.dispatcher.(interface {
		PolicyLegacyDelivery(string) (string, []string, bool, bool)
	}); ok {
		if conn, groups, ready, v2 := delivery.PolicyLegacyDelivery(hostID); v2 && conn == connectionID {
			provisional, mapReady = groups, ready
		}
	}
	owned, err := h.store.PolicyOwnedGroups(r.Context(), hostID, provisional)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, httpx.CodeInternal, "could not load setting ownership")
		return
	}
	legacyRestart := false
	for key := range req.Overrides {
		knob := byKey()[key]
		group, _ := policyGroup(key)
		if knob.Class == ClassRestart && !owned[group] && !reflect.DeepEqual(old[key], d.merged[key]) {
			legacyRestart = true
		}
	}
	if legacyRestart {
		blocked, err := h.policyRestartConflict(r.Context(), hostID)
		if err != nil {
			httpx.WriteError(w, http.StatusInternalServerError, httpx.CodeInternal, "could not check policy attempts")
			return
		}
		if blocked {
			httpx.WriteError(w, http.StatusConflict, "attempt_conflict", "A host policy attempt or journal reconciliation is still in progress.")
			return
		}
	}
	if d.blocked && legacyRestart {
		writeConflictBody(w, d.liveSessions)
		return
	}

	resolved := Resolve(d.merged) // display view for the API response; also the cross-knob validation input
	if err := ValidateResolved(resolved); err != nil {
		httpx.WriteError(w, http.StatusBadRequest, httpx.CodeValidationFailed, err.Error())
		return
	}

	if _, err := h.store.SaveLegacyPatch(r.Context(), hostID, req.Overrides, adminUserID(r)); err != nil {
		var invalid *PolicyValidationError
		if errors.As(err, &invalid) {
			code := invalid.Code
			if code == "home_conflict" {
				code = httpx.CodeValidationFailed
			}
			httpx.WriteError(w, http.StatusBadRequest, code, err.Error())
		} else if errors.Is(err, ErrPolicyAttemptConflict) {
			httpx.WriteError(w, http.StatusConflict, "attempt_conflict", "A host policy attempt or journal reconciliation is still in progress.")
		} else {
			httpx.WriteError(w, http.StatusInternalServerError, httpx.CodeInternal, "could not save host settings")
		}
		return
	}
	d.merged, err = h.store.Get(r.Context(), hostID)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, httpx.CodeInternal, "could not load saved host settings")
		return
	}
	resolved = Resolve(d.merged)

	// #194: send the sparse overrides, not the resolved map, so the agent
	// overlays them on its env baseline — a cleared override reverts to env,
	// not the catalog default.
	if typed {
		h.nudgeNextSessionOffers(hostID)
		if mapReady {
			id := newPolicyAttemptID()
			if settings, ok, err := h.store.PrepareLegacyDelivery(r.Context(), hostID, connectionID, id, provisional); err == nil && ok {
				_ = h.dispatcher.Send(hostID, configUpdateCmd{Type: "config_update", Settings: settings, SettingsDeliveryID: id})
			}
		}
	} else {
		if settings, err := h.store.LegacyOwnedOverrides(r.Context(), hostID, nil); err == nil {
			_ = h.dispatcher.Send(hostID, configUpdateCmd{Type: "config_update", Settings: settings})
		}
	}
	// Send before marking pending_restart: if the agent dropped since the
	// online-check, Send fails and pending_restart must not stick true with no
	// restart in flight. The overrides above stay persisted either way.
	if legacyRestart && (!typed || mapReady) {
		if err := h.dispatcher.Send(hostID, restartCmd{Type: "restart", ID: "settings-change"}); err != nil {
			slog.Warn("restart dispatch failed; not marking pending_restart", "host_id", hostID, "err", err)
			httpx.WriteError(w, http.StatusConflict, httpx.CodeConflict, "settings saved but the host agent is unreachable; restart not sent")
			return
		}
		if err := h.store.SetPendingRestart(r.Context(), hostID, true); err != nil {
			httpx.WriteError(w, http.StatusInternalServerError, httpx.CodeInternal, "could not save host state")
			return
		}
	}
	if h.audit != nil {
		keys := make([]string, 0, len(req.Overrides))
		for key := range req.Overrides {
			keys = append(keys, key)
		}
		sort.Strings(keys)
		if err := h.audit.Record(r.Context(), actorID(r), "host.settings.update", "host", hostID, map[string]any{"keys": keys, "restart_triggered": legacyRestart && (!typed || mapReady)}); err != nil {
			slog.Warn("record admin activity failed", "action", "host.settings.update", "err", err)
		}
	}

	// host-observability: same shape as GET otherwise (openapi.yaml HostSettings)
	// — reflects the agent's last-reported effective settings, not this PATCH
	// (that only updates once the agent re-reports after applying config_update).
	effective, err := h.store.GetEffective(r.Context(), hostID)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, httpx.CodeInternal, "could not load host effective settings")
		return
	}

	httpx.WriteJSON(w, http.StatusOK, map[string]any{
		"resolved":          resolved,
		"overrides":         d.merged,
		"effective":         effective,
		"restart_triggered": legacyRestart && (!typed || mapReady),
	})
}

// restartReq is the optional POST /v1/admin/hosts/{id}/restart body
// (openapi.yaml HostRestartRequest). confirm mirrors patchReq.RestartConfirm.
type restartReq struct {
	Confirm bool `json:"confirm"`
}

// handleRestart sends the restart command without changing any override — the
// standalone lever for applying an already-persisted restart-class change
// (control-api.md POST /v1/admin/hosts/{id}/restart). Shares the PATCH
// live-session guard (liveSessionRestartBlocked).
func (h *Handler) handleRestart(w http.ResponseWriter, r *http.Request) {
	hostID := r.PathValue("id")

	var req restartReq
	if r.Body != nil {
		// The request body is optional (openapi.yaml requestBody required: false) —
		// an empty body is not an error, only a malformed one.
		if err := json.NewDecoder(http.MaxBytesReader(w, r.Body, 1<<20)).Decode(&req); err != nil && !errors.Is(err, io.EOF) {
			httpx.WriteError(w, http.StatusBadRequest, httpx.CodeValidationFailed, "invalid body")
			return
		}
	}

	status, found, err := h.store.HostStatus(r.Context(), hostID)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, httpx.CodeInternal, "could not load host")
		return
	}
	if !found {
		httpx.WriteError(w, http.StatusNotFound, httpx.CodeNotFound, "host not found")
		return
	}
	if status == "offline" {
		httpx.WriteError(w, http.StatusConflict, httpx.CodeConflict, "host is offline; agent not connected")
		return
	}
	blocked, err := h.policyRestartConflict(r.Context(), hostID)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, httpx.CodeInternal, "could not check policy attempts")
		return
	}
	if blocked {
		httpx.WriteError(w, http.StatusConflict, "attempt_conflict", "A host policy attempt or journal reconciliation is still in progress.")
		return
	}

	liveSessions := h.counter.LiveSessions(hostID)
	if liveSessionRestartBlocked(liveSessions, req.Confirm) {
		writeConflictBody(w, liveSessions)
		return
	}

	// Send before marking pending_restart — same rule as handlePatch.
	if err := h.dispatcher.Send(hostID, restartCmd{Type: "restart", ID: "admin-restart"}); err != nil {
		slog.Warn("restart dispatch failed; not marking pending_restart", "host_id", hostID, "err", err)
		httpx.WriteError(w, http.StatusConflict, httpx.CodeConflict, "host agent is unreachable; restart not sent")
		return
	}
	if err := h.store.SetPendingRestart(r.Context(), hostID, true); err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, httpx.CodeInternal, "could not save host state")
		return
	}
	if h.audit != nil {
		if err := h.audit.Record(r.Context(), actorID(r), "host.restart", "host", hostID, map[string]any{"confirmed": req.Confirm, "live_sessions": liveSessions}); err != nil {
			slog.Warn("record admin activity failed", "action", "host.restart", "err", err)
		}
	}

	httpx.WriteJSON(w, http.StatusOK, map[string]any{"restart_triggered": true})
}

func (h *Handler) policyRestartConflict(ctx context.Context, hostID string) (bool, error) {
	blocked, err := h.store.PolicyRestartConflict(ctx, hostID)
	if err != nil || blocked {
		return blocked, err
	}
	if target, ok := h.dispatcher.(interface{ PolicyRestartConflict(string) bool }); ok {
		return target.PolicyRestartConflict(hostID), nil
	}
	return false, nil
}

// writeConflictBody writes HTTP 409 with the restart_required error shape
// defined in control-api.md: live_sessions is nested inside the error object.
func writeConflictBody(w http.ResponseWriter, liveSessions int) {
	httpx.WriteJSON(w, http.StatusConflict, map[string]any{
		"error": map[string]any{
			"code":          "restart_required",
			"message":       "restart-class change needs confirmation",
			"live_sessions": liveSessions,
		},
	})
}

// adminUserID returns the authenticated admin's user id for the updated_by audit
// column, or nil if unavailable (column is nullable — never block on it).
func adminUserID(r *http.Request) *string {
	if u, ok := auth.UserFromContext(r.Context()); ok && u.ID != "" {
		id := u.ID
		return &id
	}
	return nil
}

func actorID(r *http.Request) string {
	if id := adminUserID(r); id != nil {
		return *id
	}
	return ""
}
