// Package httpx holds small HTTP helpers shared across control-plane handlers:
// uniform JSON responses and the error envelope defined by protocol/control-api.md.
package httpx

import (
	"encoding/json"
	"log/slog"
	"net/http"
)

// Error codes. These are the only codes a client may see in an error envelope;
// semantics (remedy, retryability, which endpoint emits which) live in
// protocol/control-api.md §Errors. Add a code there before adding it here.
const (
	CodeValidationFailed       = "validation_failed"        // 400
	CodeUnauthorized           = "unauthorized"             // 401
	CodeInvalidCredentials     = "invalid_credentials"      // 401 (login)
	CodeForbidden              = "forbidden"                // 403
	CodeNotFound               = "not_found"                // 404
	CodeConflict               = "conflict"                 // 409
	CodeHostNotRemovable       = "host_not_removable"       // 409, amendment 14
	CodeRateLimited            = "rate_limited"             // 429
	CodeNoHostAvailable        = "no_host_available"        // 503, retryable
	CodeCapacityExhausted      = "capacity_exhausted"       // 503, retryable
	CodeHostNotReady           = "host_not_ready"           // 503, retryable, no Retry-After
	CodeSessionQuota           = "session_quota_exceeded"   // 409
	CodeSessionNotSwappable    = "session_not_swappable"    // 409
	CodeSwapExceedsReservation = "swap_exceeds_reservation" // 409
	CodeSessionNotRunning      = "session_not_running"      // 409
	CodeDisplayUpdateRejected  = "display_update_rejected"  // 409
	// Refused before dispatch, unlike display_update_rejected (the agent nacking a
	// command it was sent): the host encoder cannot change the encoded size live.
	CodeExternalResizeUnsupported = "external_resize_unsupported" // 409
	CodeHomeInUse                 = "home_in_use"                 // 409
	CodeHomeConflict              = "home_conflict"               // 409
	CodeClaimNotReleasable        = "claim_not_releasable"        // 409, amendment 15
	// home_not_provisioned and parent_app_disabled are the only two refusals whose
	// remedy lies outside the caller's reach; never fold either into `conflict`.
	CodeHomeNotProvisioned   = "home_not_provisioned"           // 409
	CodeParentAppDisabled    = "parent_app_disabled"            // 409
	CodeProfileIneligible    = "profile_ineligible"             // 409
	CodeProfileNotLaunchable = "profile_not_launchable_for_app" // 409
	CodeIdempotencyKeyReused = "idempotency_key_reused"         // 409, control-api.md §Launch idempotency key
	CodeRegistrationClosed   = "registration_closed"            // 403
	CodeInvalidInvite        = "invalid_invite"                 // 400, non-enumerating
	CodeClientTooOld         = "client_too_old"                 // 426
	CodeMediaEngineTooOld    = "media_engine_too_old"           // 426, amendment 125
	CodeAlreadyInstalled     = "already_installed"              // 409
	CodeDigestUnresolved     = "digest_unresolved"              // 409
	CodeNotInstalled         = "not_installed"                  // 404
	CodeContextUnresolved    = "context_unresolved"             // 409
	CodeProviderEnabled      = "provider_enabled"               // 409
	// Refusal, never an auto-enable: library discovery walks every user's home, so
	// the switch is fail-closed by design (settings.Store.LibraryDiscoveryEnabled).
	CodeLibraryDiscoveryDisabled = "library_discovery_disabled" // 409
	CodeInternal                 = "internal"                   // 500
	CodeCapacityUnavailable      = "capacity_unavailable"       // 409, deprecated: never emit
	CodeCaptureBusy              = "capture_busy"               // 409
	CodeCaptureKindUnsupported   = "capture_kind_unsupported"   // 422
	CodeCaptureUnsupported       = "capture_unsupported"        // 501
	CodeAgentNotConnected        = "agent_not_connected"        // 503
	CodeSessionNotReconnectable  = "session_not_reconnectable"  // 409
	CodeTransportUnavailable     = "transport_unavailable"      // 409
	CodeJobDisabled              = "job_disabled"               // 409
	CodeJobAlreadyRunning        = "job_already_running"        // 409
	CodeJobUnmanaged             = "job_unmanaged"              // 409
	// schedule_locked: an env var is authoritative over the edited field; see
	// internal/jobs.EffectiveInterval.
	CodeScheduleLocked = "schedule_locked" // 409
	// Guards a managed runtime preset (managed_image_id, migration 0058) against an
	// `image` value the adoption pipeline could not have produced (#498).
	CodeManagedPresetImageInvalid = "managed_preset_image_invalid" // 422
	// invalid_state: an unrecognized ?state= filter value, never widened to the
	// default. semantics: control-api.md §UI v3 console
	CodeInvalidState = "invalid_state" // 400
	// Device sign-in (amendment 102); slow_down carries a top-level `interval`.
	CodeAuthorizationPending     = "authorization_pending"     // 400
	CodeSlowDown                 = "slow_down"                 // 400
	CodeAccessDenied             = "access_denied"             // 400
	CodeExpiredToken             = "expired_token"             // 400
	CodeReauthenticationRequired = "reauthentication_required" // 403
	CodeMatchCodeMismatch        = "match_code_mismatch"       // 409, amendment 103; carries attempts_left
)

// HostIsOwnMachineMessage is the 409 host_not_removable text for a host that is, or
// may be, the agent on the control plane's own machine (Forget host and Remove host
// share it, #1395). It is true on that machine's own host and when the control plane
// cannot tell: the machine's identity is written by the recovery actor's recipe when
// it creates the control plane, never typed by an operator, so the remedy is to
// apply the next platform update from Fleet ▸ Releases (an install already on the
// latest release has none to apply until one ships, #1521), which re-creates the
// control plane with a recipe naming its machine, not a variable to set.
const HostIsOwnMachineMessage = "this host is, or may be, the agent on the control plane's own machine, so it is not removed from here: take that machine apart with the uninstall command on it. " +
	"If it is another machine's host, the control plane's configuration does not name its machine (it was created by an older recovery actor or edited by hand): apply the next platform update from Admin › Fleet › Releases › Apply so its recovery actor re-creates the control plane with a recipe that names its machine, then retry"

// errorEnvelope is the wire shape: { "error": { "code", "message" } }.
type errorEnvelope struct {
	Error errorBody `json:"error"`
}

type errorBody struct {
	Code string `json:"code"`
	// Reason is a machine-readable cause under Code, omitted when there is none.
	// semantics: control-api.md §Admission control (amendment 40)
	Reason  string `json:"reason,omitempty"`
	Message string `json:"message"`
}

// ReasonHomeHostUnavailable is the `reason` on a 503 no_host_available whose
// cause is that the caller's home is on a host that is offline or gone. Only an
// admin clears it, so a client does not auto-retry it.
const ReasonHomeHostUnavailable = "home_host_unavailable"

// ReasonLibraryDrivesUnsupported is the `reason` on a 503 no_host_available when placement
// skipped a host for its library-drive roots. semantics: control-api.md §Library drives
const ReasonLibraryDrivesUnsupported = "library_drives_unsupported"

// ReasonCompatToolMissing is the `reason` on a 503 no_host_available when the only thing
// missing is the GE compatibility tool the launched game's mapping names.
const ReasonCompatToolMissing = "compat_tool_missing"

// ReasonTeardownPending is the `reason` on a 409 home_conflict whose holder is a
// session that ended before its host finished ending it. It clears by itself.
// semantics: control-api.md §Session lifecycle fields (amendment 124)
const ReasonTeardownPending = "teardown_pending"

// ReasonSteamRestarting is the `reason` on a 503 capacity_exhausted while the
// caller's parked Steam is stopping or its released runtime holds the home.
// semantics: control-api.md §Warm Steam "Claim" (amendment 59)
const ReasonSteamRestarting = "steam_restarting"

// WriteJSON serializes v as JSON with the given status code.
func WriteJSON(w http.ResponseWriter, status int, v any) {
	w.Header().Set("Content-Type", "application/json")
	w.WriteHeader(status)
	if v == nil {
		return
	}
	if err := json.NewEncoder(w).Encode(v); err != nil {
		// The header/status are already written; nothing left but to log.
		slog.Error("write json response", "err", err)
	}
}

// WriteError emits the uniform error envelope with the given status and code.
func WriteError(w http.ResponseWriter, status int, code, message string) {
	WriteErrorReason(w, status, code, "", message)
}

// WriteErrorReason is WriteError with a machine-readable reason under code.
func WriteErrorReason(w http.ResponseWriter, status int, code, reason, message string) {
	WriteJSON(w, status, errorEnvelope{Error: errorBody{Code: code, Reason: reason, Message: message}})
}
