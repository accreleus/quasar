package agentws

import (
	"encoding/json"
	"time"

	"github.com/accreleus/quasar/control-plane/internal/preparation"
)

// SignalingEnvelope is the agent-api.md relay wrapper: both directions use this
// shape on the agent WebSocket. The inner Msg is verbatim Phase 0
// offer/answer/ice/bye/error (signaling.md) — the relay is transparent.
type SignalingEnvelope struct {
	Type      string `json:"type"` // "signaling"
	SessionID string `json:"session_id"`
	// Amendment 111. To the node: the client socket an answer came from. From the node: the one
	// socket the frame is for. A pointer so "" (invalid, R2) differs from absent.
	AttachmentID *string         `json:"attachment_id,omitempty"`
	Msg          json.RawMessage `json:"msg"`
}

// decodeSignalingEnvelope decodes an agent's signaling frame. An envelope that names one of its
// fields twice or in another case is errAmbiguousMember; with none left, encoding/json's
// case-insensitive match is the exact one.
func decodeSignalingEnvelope(raw []byte) (SignalingEnvelope, error) {
	var env SignalingEnvelope
	if _, err := exactMembers(raw, "type", "session_id", "attachment_id", "msg"); err != nil {
		return env, err
	}
	err := json.Unmarshal(raw, &env)
	return env, err
}

// This file defines the P1-6 session-lifecycle messages on the agent WebSocket:
// the downstream commands the control plane sends, and the upstream callbacks the
// agent reports. Shapes are exactly agent-api.md (P1-A) — a frozen interface.

// --- downstream commands (control plane → agent) -----------------------------

// SessionAssignCmd tells the agent to prepare a placed+reserved session.
type SessionAssignCmd struct {
	Type      string          `json:"type"` // "session_assign"
	ID        string          `json:"id"`
	SessionID string          `json:"session_id"`
	GPUIndex  int32           `json:"gpu_index"`
	App       json.RawMessage `json:"app"`    // mirrors apps.runtime_spec verbatim
	Stream    StreamSpec      `json:"stream"` // mirrors the sessions launch-param columns
	Resources ResourceSpec    `json:"resources"`
	// VideoTopology is the explicit output plan for this session. Older agents
	// default an omitted value to stream_only.
	VideoTopology string `json:"video_topology,omitempty"`
	// Amendment 39 (#759): sent only on a connection that advertised
	// parked_sessions_v1, which always gets Kind.
	Kind           string `json:"kind,omitempty"`
	AdoptSessionID string `json:"adopt_session_id,omitempty"`
	// Amendment 54: sent only for a WebTransport session ("webtransport"), with the first
	// transport token's hash and expiry. Omitted ⇒ webrtc.
	Transport        string     `json:"transport,omitempty"`
	WTTokenHash      string     `json:"wt_token_hash,omitempty"`
	WTTokenExpiresAt *time.Time `json:"wt_token_expires_at,omitempty"`
	// Amendment 56: sent only on a connection that advertised compat_tools_v1.
	CompatTools *CompatToolsSpec `json:"compat_tools,omitempty"`
	// Amendment 55: the grant to send this WebTransport session's client PyroWave; present
	// only when the stream plan allowed it.
	PyroWave *PyroWaveGrant `json:"pyrowave,omitempty"`
	// Amendment 116: the session's scheduled set and the host's reserved roots, only on a
	// connection that supports drives. Never sent empty.
	LibraryDrives []LibraryDriveBind `json:"library_drives,omitempty"`
	ReservedRoots []string           `json:"reserved_roots,omitempty"`
}

// LibraryDriveBind is one session_assign.library_drives entry (agent-api.md), and the
// descriptor stored in sessions.library_drives.
type LibraryDriveBind struct {
	ID            string `json:"id"`
	HostPath      string `json:"host_path"`
	Folder        string `json:"folder"`
	ContainerPath string `json:"container_path"`
	Created       bool   `json:"created"`
}

// PyroWaveGrant is session_assign.pyrowave (agent-api.md, amendment 55).
type PyroWaveGrant struct {
	Wanted     bool  `json:"wanted"`
	TargetKbps int32 `json:"target_kbps"`
	FloorKbps  int32 `json:"floor_kbps"`
	MaxRTTMs   int32 `json:"max_rtt_ms"`
}

// CompatToolsSpec is the tools to mount and the effective compatibility-tool mapping for a
// Steam-family session (agent-api.md §session_assign). Mount marshals as [], never null.
type CompatToolsSpec struct {
	Mount   []string          `json:"mount"`
	Entries []CompatToolEntry `json:"entries"`
	// Required never goes on the wire: the launched game's own mapping names a GE tool, so a
	// dispatch that cannot read the mapping fails the launch instead of omitting the block.
	Required bool `json:"-"`
}

type CompatToolEntry struct {
	AppID  string `json:"appid"`
	Name   string `json:"name"`
	Forced bool   `json:"forced"`
}

// SessionTransportTokenCmd delivers the hash of a transport token minted after the assign
// (agent-api.md `session_transport_token`). The control plane hands the token to the client only
// after ack{ok:true}.
type SessionTransportTokenCmd struct {
	Type             string    `json:"type"` // "session_transport_token"
	ID               string    `json:"id"`
	SessionID        string    `json:"session_id"`
	WTTokenHash      string    `json:"wt_token_hash"`
	WTTokenExpiresAt time.Time `json:"wt_token_expires_at"`
}

// StreamSpec is the per-session pipeline parameterization (P1-5 StreamParams).
type StreamSpec struct {
	Width       int32  `json:"width"`
	Height      int32  `json:"height"`
	FPS         int32  `json:"fps"`
	BitrateKbps int32  `json:"bitrate_kbps"`
	H264Profile string `json:"h264_profile"`
	// Profile ABR floor (kbit/s) so the governor never starves below the
	// profile's minimum. Omitted (0) ⇒ the agent's env/ratio-derived floor
	// (QUASAR_ABR_FLOOR_KBPS, else ceiling × ratio).
	AbrFloorKbps int32 `json:"abr_floor_kbps,omitempty"`
	// The one codec to encode ("h264"|"h265"|"av1"), resolved server-side at
	// launch. Omitted ⇒ h264, keeping the wire byte-identical for old agents.
	// H264Profile applies only to h264.
	Codec string `json:"codec,omitempty"`
	// Granted mic-capture state: true only when the client requested it AND the
	// instance setting mic_capture_enabled is on; the agent then adds a recvonly
	// Opus transceiver before the first offer (agent-api.md). Omitted (false) ⇒
	// today's single-m-line audio offer, byte-identical.
	Mic bool `json:"mic,omitempty"`
}

// ResourceSpec is the reserved budget the agent must not exceed.
type ResourceSpec struct {
	VRAMMB      int32 `json:"vram_mb"`
	EncodeSlots int32 `json:"encode_slots"`
}

// SessionStartCmd tells the agent to bring the pipeline up.
type SessionStartCmd struct {
	Type      string `json:"type"` // "session_start"
	ID        string `json:"id"`
	SessionID string `json:"session_id"`
}

// SessionStopCmd tells the agent to tear the session down.
type SessionStopCmd struct {
	Type      string `json:"type"` // "session_stop"
	ID        string `json:"id"`
	SessionID string `json:"session_id"`
	Reason    string `json:"reason"` // user_requested|idle_timeout|host_draining|admin|error|entitlement_revoked|parked_*
}

// SessionSwapAppCmd swaps a running session's source app behind its interpipe
// boundary. App mirrors SessionAssignCmd.App; validation happened upstream. A
// rejected swap (ack ok:false) never fails the session — it stays running the
// previous app (agent-api.md).
type SessionSwapAppCmd struct {
	Type      string          `json:"type"` // "session_swap_app"
	ID        string          `json:"id"`
	SessionID string          `json:"session_id"`
	App       json.RawMessage `json:"app"`
	// Amendment 39: switch games inside the running Steam. Only to a
	// parked_sessions_v1 connection.
	InPlace bool `json:"in_place,omitempty"`
	// SwapID is minted at acceptance; the agent stamps it on the swap's resolution
	// and on its session_lifecycle snapshots (#1760).
	SwapID string `json:"swap_id,omitempty"`
	// Amendment 116: as on session_assign. A swap carries no library_drives.
	ReservedRoots []string `json:"reserved_roots,omitempty"`
}

// SessionDisplayUpdateCmd changes a running session's app-facing compositor
// presentation (agent-api.md `session_display_update`): render resolution and/or
// UI scale. Ephemeral, agent-held state — never written to `sessions`; the only
// authoritative readback is `session_metrics`. An ack{ok:false} or timeout is a
// no-op that never fails the session.
//
// Pairs are both-or-neither; nil is omitted so the agent reads "unchanged", not
// "set to zero". stream_width/stream_height are the exception that DOES move the
// encoded size (live scale-stage retarget), pre-validated against the rung
// ladder (internal/profile.IsRung); `sessions` width/height remain the launch
// size.
type SessionDisplayUpdateCmd struct {
	Type         string   `json:"type"` // "session_display_update"
	ID           string   `json:"id"`
	SessionID    string   `json:"session_id"`
	RenderWidth  *int32   `json:"render_width,omitempty"`
	RenderHeight *int32   `json:"render_height,omitempty"`
	StreamWidth  *int32   `json:"stream_width,omitempty"`
	StreamHeight *int32   `json:"stream_height,omitempty"`
	UIScale      *float64 `json:"ui_scale,omitempty"`
}

// SessionCaptureCmd arms one bounded, on-demand observation of a running
// session (agent-api.md `session_capture`). Observability only — no media-path
// insertion, no session-state change. The ack means armed, not done: the result
// arrives as a `session_trace_event` with `event: "diag.<kind>"`, joined by
// CaptureID, which the control plane mints before dispatch. Single-flight per
// session: a concurrent capture is nacked `busy`, never queued.
//
// Budget and Params are values, not pointers: every capture must be bounded,
// and an absent budget would read as "unbounded". The control plane clamps;
// the agent clamps again to its own ceilings.
type SessionCaptureCmd struct {
	Type      string        `json:"type"` // "session_capture"
	ID        string        `json:"id"`
	SessionID string        `json:"session_id"`
	CaptureID string        `json:"capture_id"`
	Kind      string        `json:"kind"` // pipeline_dot|encoder_props|burst_stats
	Budget    CaptureBudget `json:"budget"`
	// Params is read only by burst_stats; omitted entirely for the other kinds
	// so an agent never has to decide whether a zero means "none" or "default".
	Params *CaptureParams `json:"params,omitempty"`
}

// CaptureBudget bounds a capture in BOTH dimensions — bytes and wall clock.
// MaxBytes is the COMPRESSED payload cap: over it the agent truncates the
// uncompressed text at a line boundary, recompresses, and reports
// `truncated: true` with `original_bytes`.
type CaptureBudget struct {
	MaxBytes int32 `json:"max_bytes"`
	MaxMs    int32 `json:"max_ms"`
}

// CaptureParams is the burst_stats window plan: Windows samples of WindowMs
// each. Both are clamped by the control plane and again by the agent, and their
// product is additionally clamped to the budget's MaxMs.
type CaptureParams struct {
	Windows  int32 `json:"windows"`
	WindowMs int32 `json:"window_ms"`
}

// ConfigUpdateCmd pushes the host's full resolved runtime-knob block to the agent
// (agent-api.md `config_update`). Fire-and-forget; no ack. Sent once after
// `registered` and again on every admin change. Settings is the resolved knob map
// (hostcfg.Resolve); the agent overlays it and applies live knobs on the next
// session. Older agents ignore unknown message types.
type ConfigUpdateCmd struct {
	SourcePolicies     *preparation.Policies `json:"source_policies,omitempty"`
	Type               string                `json:"type"` // "config_update"
	Settings           map[string]any        `json:"settings"`
	SettingsDeliveryID string                `json:"settings_delivery_id,omitempty"`
	// Resolved console-mode config (CM-01, agent-api.md
	// `config_update.console_config`). Typed `any` rather than importing
	// internal/console — only the JSON shape is load-bearing.
	ConsoleConfig any `json:"console_config,omitempty"`
}

// RestartCmd asks the agent to exit so its container restart policy restarts it
// with fresh config (agent-api.md `restart`). Used when a restart-class knob
// (encoder/render-node/CUDA device) changes.
type RestartCmd struct {
	Type string `json:"type"` // "restart"
	ID   string `json:"id"`
}

// --- upstream callbacks (agent → control plane) ------------------------------

// AckMsg confirms receipt/acceptance of a command (by id). ok:false means the
// agent rejected/failed the command and carries an error.
type AckMsg struct {
	Type  string  `json:"type"` // "ack"
	ID    string  `json:"id"`
	OK    bool    `json:"ok"`
	Error *string `json:"error"`
}

// SessionStateMsg is the agent's authoritative lifecycle-progress callback.
type SessionStateMsg struct {
	Type      string `json:"type"` // "session_state"
	SessionID string `json:"session_id"`
	// Set only by the authenticated WebSocket handler for the current reporting
	// connection. Incoming JSON cannot assert cleanup capability.
	HomeCleanupQualified bool    `json:"-"`
	State                string  `json:"state"` // starting|running|stopping|stopped|failed
	Detail               string  `json:"detail"`
	Error                *string `json:"error"`
	// ReasonCode (agent-api.md `session_state.reason_code`) classifies a
	// terminal failure for the UI. Never load-bearing for the state machine —
	// the transition is driven by State alone.
	ReasonCode *string `json:"reason_code"`
	// App container log tail, oldest first; nil unless the failure warrants it.
	// The only copy: app containers run `--rm`, so the daemon has already
	// discarded the logs by the time anyone looks (#463).
	AppLogTail *string `json:"app_log_tail"`
	// RawMessage isolates optional seed evidence from lifecycle decoding. A
	// malformed seed field cannot drop an otherwise valid session_state.
	HomeSeed json.RawMessage `json:"home_seed"`
	// Amendment 39. The handler clears both unless the reporting connection
	// advertised parked_sessions_v1. LaunchProgress is untrusted display input.
	RuntimeHeld    bool            `json:"runtime_held"`
	LaunchProgress json.RawMessage `json:"launch_progress"`
	// #1760: why a stopping or terminal session ended, and the swap a swap
	// resolution belongs to. Both absent from an older agent.
	EndReason *string `json:"end_reason"`
	SwapID    *string `json:"swap_id"`
	// Set by the handler from the reporting connection's session_lifecycle_v1.
	LifecycleV1 bool `json:"-"`
	// Amendments 116 and 143: {id, reason, path} beside reason_code library_drive_unavailable. Raw, so a
	// malformed value cannot drop the report.
	LibraryDrive json.RawMessage `json:"library_drive"`
}

// MediaClientMsg reports a WebTransport client attaching to a session or leaving it
// (agent-api.md §media_client, amendment 121).
type MediaClientMsg struct {
	Type      string `json:"type,omitempty"` // "media_client"
	SessionID string `json:"session_id"`
	Transport string `json:"transport"`
	State     string `json:"state"`
	// TokenHash must never reach a client. Empty on a detached that reports a clientless session.
	TokenHash string `json:"token_hash,omitempty"`
}

// SessionLifecycleMsg is the agent's full lifecycle snapshot of one session
// (#1760), stamped with the last swap_id it received (nil before any swap).
type SessionLifecycleMsg struct {
	Type         string  `json:"type,omitempty"` // "session_lifecycle"
	SessionID    string  `json:"session_id"`
	SwapID       *string `json:"swap_id"`
	Revealed     bool    `json:"revealed"`
	RevealReason *string `json:"reveal_reason"`
	NeedsUser    *struct {
		Reason string `json:"reason"`
	} `json:"needs_user"`
	AppLaunchState  *string `json:"app_launch_state"`
	AppBootTimeoutS *int    `json:"app_boot_timeout_s"`
	RevealCapS      *int    `json:"reveal_cap_s"`
}
