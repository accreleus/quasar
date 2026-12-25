package agentws

import (
	"bytes"
	"encoding/json"
	"errors"
	"io"
	"log/slog"
	"strings"

	"github.com/accreleus/quasar/control-plane/internal/console"
	"github.com/accreleus/quasar/control-plane/internal/preparation"
)

// errAmbiguousMember marks a frame that carries one of the members it is routed on twice, or
// under a name that differs only in case.
var errAmbiguousMember = errors.New("duplicate or case-variant member")

// exactMembers returns the top-level members of a JSON object whose name is exactly one of
// names. A second member of that name, or one that differs only in case, is errAmbiguousMember:
// encoding/json matches names case-insensitively and keeps the last match, so it can read a
// frame differently from the client the frame is relayed to. JSON null has no members.
//
// This is stricter than the contract's "ignore unknown fields": a case variant of a routed name
// is an unknown member there, and here it drops the whole frame.
func exactMembers(raw []byte, names ...string) (map[string]json.RawMessage, error) {
	dec := json.NewDecoder(bytes.NewReader(raw))
	tok, err := dec.Token()
	if err != nil {
		return nil, err
	}
	found := make(map[string]json.RawMessage, len(names))
	if tok != nil {
		if tok != json.Delim('{') {
			return nil, errors.New("not a JSON object")
		}
		for dec.More() {
			keyTok, err := dec.Token()
			if err != nil {
				return nil, err
			}
			key, _ := keyTok.(string)
			var val json.RawMessage
			if err := dec.Decode(&val); err != nil {
				return nil, err
			}
			for _, name := range names {
				if !strings.EqualFold(key, name) {
					continue
				}
				if _, dup := found[name]; dup || key != name {
					return nil, errAmbiguousMember
				}
				found[name] = val
			}
		}
		if _, err := dec.Token(); err != nil {
			return nil, err
		}
	}
	if _, err := dec.Token(); err != io.EOF {
		return nil, errors.New("data after the JSON value")
	}
	return found, nil
}

// ExactStrings reads the named top-level members of a JSON object as strings, matching each name
// exactly: a struct decode also matches a name in another letter case, which the decoder the
// frame is relayed to never reads. A missing or null member reads "", and a repeated one keeps
// its last value. It reports false, with a nil map, when raw is not an object or a named member
// is not a string.
func ExactStrings(raw []byte, names ...string) (map[string]string, bool) {
	var members map[string]json.RawMessage
	if json.Unmarshal(raw, &members) != nil {
		return nil, false
	}
	vals := make(map[string]string, len(names))
	for _, name := range names {
		var s string
		if v, ok := members[name]; ok && json.Unmarshal(v, &s) != nil {
			return nil, false
		}
		vals[name] = s
	}
	return vals, true
}

// peekType reads a frame's `type` by its exact member name (exactMembers).
func peekType(raw []byte) (string, error) {
	m, err := exactMembers(raw, "type")
	if err != nil {
		return "", err
	}
	var t string
	if v, ok := m["type"]; ok {
		if err := json.Unmarshal(v, &t); err != nil {
			return "", err
		}
	}
	return t, nil
}

// RegisterMsg is the first message the agent sends after every connect.
type RegisterMsg struct {
	SourcePolicyVersions  map[string]int `json:"source_policy_versions,omitempty"`
	TerminalHomeCleanupV1 bool           `json:"terminal_home_cleanup_v1,omitempty"`
	ParkedSessionsV1      bool           `json:"parked_sessions_v1,omitempty"`
	AdoptRestreamV1       bool           `json:"adopt_restream_v1,omitempty"` // amendment 59
	// AdoptRestreamTransportV1: an adoption also moves the runtime to the play session's
	// transport (amendment 106). Read only beside AdoptRestreamV1.
	AdoptRestreamTransportV1 bool `json:"adopt_restream_transport_v1,omitempty"`
	CompatToolsV1            bool `json:"compat_tools_v1,omitempty"`
	LibraryDrivesV1          bool `json:"library_drives_v1,omitempty"`    // amendment 116
	SessionLifecycleV1       bool `json:"session_lifecycle_v1,omitempty"` // #1760
	MediaClientV1            bool `json:"media_client_v1,omitempty"`      // amendment 121
	// IdleReapStoppingV1: read only beside SessionLifecycleV1 (amendment 123).
	IdleReapStoppingV1   bool            `json:"idle_reap_stopping_v1,omitempty"`
	ConfigPolicyVersions map[string]int  `json:"config_policy_versions,omitempty"`
	ConfigPolicyGroups   []string        `json:"config_policy_groups"`
	Type                 string          `json:"type"`
	NodeName             string          `json:"node_name"`
	AgentVersion         string          `json:"agent_version"`
	Auth                 json.RawMessage `json:"auth"`
	// Images (image-management P2) is a wholesale snapshot of the agent's managed
	// images. Keep-if-absent: nil ⇒ key absent, stored host_images rows untouched;
	// an explicit [] is a real "I have none" and flips ready rows to absent.
	Images                []RegisterImage `json:"images"`
	ImageCleanupV1        bool            `json:"image_cleanup_v1"`
	ImageVersionsComplete bool            `json:"image_versions_complete"`
	// Decode cleanup inventory after registration authentication. Malformed
	// optional inventory must not reject an otherwise healthy host reconnect.
	ImageVersions json.RawMessage `json:"image_versions"`

	// Platform-release identity (amendment 1, agent-api.md §register): four
	// OPTIONAL flat fields describing the build the agent IS. Pointers, so
	// absent is distinguishable from a zero value — `updater_present: false`
	// ("I looked, there is none") is a real answer and not the same fact as the
	// key being missing ("nobody has said").
	//
	// Unlike Images, these are replaced WHOLESALE on every register (absent =>
	// NULL): they describe the binary connected right now, so a downgrade to a
	// pre-amendment agent must read as identity-unknown rather than keep a
	// commit nothing is running. Validated by identityFromRegister; a malformed
	// value is dropped, never a registration failure.
	SourceCommit   *string `json:"source_commit"`
	BuiltAt        *string `json:"built_at"`
	InstallMode    *string `json:"install_mode"`
	UpdaterPresent *bool   `json:"updater_present"`

	// Owned-install identity (amendment 14): read only beside install_mode
	// "owned", replaced wholesale like the four above.
	RecoveryActorVersion      *string `json:"recovery_actor_version"`
	RecoveryActorSourceCommit *string `json:"recovery_actor_source_commit"`
	SeedVersion               *string `json:"seed_version"`

	// Engine facts (amendment 17, RH-07 #396): any install mode, replaced wholesale.
	// Raw, so a value of the wrong JSON type is treated as absent, as the contract says,
	// rather than failing the whole message decode.
	Engine        json.RawMessage `json:"engine"`
	EngineVersion json.RawMessage `json:"engine_version"`
	EngineMode    json.RawMessage `json:"engine_mode"`
}

// AuthEnrollment is the auth field on first contact.
type AuthEnrollment struct {
	EnrollmentToken string `json:"enrollment_token"`
}

// AuthReconnect is the auth field on subsequent connects.
type AuthReconnect struct {
	NodeSecret string `json:"node_secret"`
}

// RegisteredMsg is the control-plane reply to register.
type RegisteredMsg struct {
	Type                  string    `json:"type"`
	HostID                string    `json:"host_id"`
	NodeSecret            string    `json:"node_secret,omitempty"`
	HeartbeatIntervalMs   int       `json:"heartbeat_interval_ms"`
	BootIncarnation       string    `json:"boot_incarnation,omitempty"`
	ConnectionIncarnation string    `json:"connection_incarnation,omitempty"`
	ConfigPolicyGroups    *[]string `json:"config_policy_groups,omitempty"`
	// Echo of register.session_lifecycle_v1: the control plane reads the agent's
	// session_lifecycle snapshots.
	SessionLifecycleV1 bool `json:"session_lifecycle_v1,omitempty"`
	// Echo of register.idle_reap_stopping_v1: the store keeps the never-connected
	// reap's `failed` on a stopping row (session.keepsNeverConnectedFailure).
	IdleReapStoppingV1 bool `json:"idle_reap_stopping_v1,omitempty"`
	// Echo of register.media_client_v1 (amendment 121).
	MediaClientV1 bool `json:"media_client_v1,omitempty"`
}

type ConfigPolicyStateMsg struct {
	Type                       string          `json:"type"`
	AttemptID                  string          `json:"attempt_id"`
	HostID                     string          `json:"host_id"`
	Group                      string          `json:"group"`
	Revision                   string          `json:"revision"`
	ContentSHA256              string          `json:"content_sha256"`
	Scope                      string          `json:"scope"`
	GrantBootIncarnation       string          `json:"grant_boot_incarnation"`
	GrantConnectionIncarnation string          `json:"grant_connection_incarnation"`
	JournalSequence            string          `json:"journal_sequence"`
	Phase                      string          `json:"phase"`
	Error                      json.RawMessage `json:"error"`
	ActiveScope                *string         `json:"active_scope"`
	Evidence                   *struct {
		Revision         string         `json:"revision"`
		ContentSHA256    string         `json:"content_sha256"`
		ResolvedSettings map[string]any `json:"resolved_settings"`
		AgentProcessID   string         `json:"agent_process_id"`
		ObservedAt       string         `json:"observed_at"`
	} `json:"evidence"`
}

// grantIdentity drops what policyGrantMatches never reads, so an outstanding
// attempt retains none of a report's agent-sized error, scope or evidence.
func (m ConfigPolicyStateMsg) grantIdentity() ConfigPolicyStateMsg {
	m.Error, m.ActiveScope, m.Evidence = nil, nil, nil
	return m
}

type ConfigPolicyInventoryRequest struct {
	Type                  string  `json:"type"`
	InventoryID           string  `json:"inventory_id"`
	BootIncarnation       string  `json:"boot_incarnation"`
	ConnectionIncarnation string  `json:"connection_incarnation"`
	Cursor                *string `json:"cursor"`
}

type ConfigPolicyInventoryPage struct {
	Type              string            `json:"type"`
	InventoryID       string            `json:"inventory_id"`
	SnapshotID        string            `json:"snapshot_id"`
	Cursor            *string           `json:"cursor"`
	NextCursor        *string           `json:"next_cursor"`
	RevisionHighWater map[string]string `json:"revision_high_water"`
	ActiveSnapshots   map[string]struct {
		Kind   string `json:"kind"`
		Digest string `json:"digest"`
	} `json:"active_snapshots"`
	Entries []ConfigPolicyStateMsg `json:"entries"`
}

// CapacityMsg is a full capacity report from the agent.
type CapacityMsg struct {
	DeploymentSettings             json.RawMessage      `json:"deployment_settings"`
	ConfigPolicyAcceptedGroups     *[]string            `json:"config_policy_accepted_groups"`
	ConfigPolicyLegacyMapAppliedID *string              `json:"config_policy_legacy_map_applied_id"`
	SourcePreparation              *preparation.Reports `json:"source_preparation,omitempty"`
	Type                           string               `json:"type"`
	Host                           HostCapacity         `json:"host"`
	GPUs                           []GPUCapacity        `json:"gpus"`
	// GPUDetection is additive and fail-closed. Older agents omit it; a non-empty
	// GPU list is then treated as ok, while an empty list is unavailable.
	GPUDetection string `json:"gpu_detection,omitempty"`
	// GPUDetectionReason is a bounded, sanitized diagnostic for operators.
	GPUDetectionReason string `json:"gpu_detection_reason,omitempty"`
	// ConsoleCapabilities (CM-01, agent-api.md `capacity.console_capabilities`):
	// what the host can do in console mode. Absent ⇒ empty arrays reported and the
	// admin UI offers only "auto".
	ConsoleCapabilities *console.Capabilities `json:"console_capabilities,omitempty"`
	// EffectiveSettings (agent-api.md `capacity.effective_settings`): the agent's
	// resolved env←overrides overlay, stringified. Keep-if-absent: nil never
	// clobbers the last stored value (see upsertCapacity).
	EffectiveSettings map[string]string `json:"effective_settings"`
	// Codecs (agent-api.md §3.1.2): wire codecs ("h264"|"h265"|"av1") the host's
	// active encoder path can produce. Keep-if-absent (see upsertHostCodecs); a
	// host that never reports reads back as h264-only (Store.HostCodecs).
	Codecs []string `json:"codecs"`
	// CodecThroughput (#506, agent-api.md `capacity.codec_throughput`): per-codec
	// encode-throughput hints, keyed like Codecs. Keep-if-absent; an explicit `{}`
	// is a real overwrite to "no hints known". Held as raw JSON, never decoded —
	// re-encoding would drop keys a newer agent sends (the Readiness rule). The
	// launch path reads it via session.Store.HostCodecPixelRates.
	CodecThroughput json.RawMessage `json:"codec_throughput"`
	// Readiness (agent-api.md `capacity.readiness`): agent-owned host readiness
	// checks, held as raw JSON. Never decode-and-re-encode for storage — that
	// drops every key a newer agent sends, and pass-through is the contract.
	// Keep-if-absent; explicit [] is a real "no checks". Shape-checked by
	// ValidReadiness. Admission never parses it: storing it derives the
	// scheduling columns (readinessgate.Recompute), and those are what the
	// candidate query reads.
	Readiness json.RawMessage `json:"readiness"`
	// Transports and WebTransport (agent-api.md capacity.transports, amendment 54): replaced
	// wholesale on every report. Absent means the agent serves no WebTransport now.
	// WebTransport stays raw: a malformed block must cost the endpoint, never the whole report
	// (see webTransportReport).
	Transports   []string        `json:"transports"`
	WebTransport json.RawMessage `json:"webtransport"`
	// CompatTools (amendment 56): the tools in the agent's install record and its free space,
	// kept if absent. Read only from a connection that advertised compat_tools_v1.
	CompatTools json.RawMessage `json:"compat_tools"`
}

// ReadinessCheck is a validation view of one readiness check, never the storage
// representation — the raw bytes are what gets persisted, so unknown per-check
// keys survive.
type ReadinessCheck struct {
	ID string `json:"id"`
	// "pass" | "fail" | "skip", not allow-listed: the vocabulary is agent-owned
	// and a future status must not be dropped by an older control plane.
	Status      string `json:"status"`
	Summary     string `json:"summary"`
	Remediation string `json:"remediation"`
}

// ValidReadiness shape-checks a raw `capacity.readiness` payload. Permissive on
// purpose: it rejects only what could not render (not an array, or a check with
// no `id`); unknown statuses and extra keys are stored verbatim.
//
// Explicit JSON `null` is rejected: it unmarshals to a nil slice with no error,
// and would be written as SQL NULL while `readiness_reported_at` advances —
// destroying a good stored check set. `[]` remains a valid real report, hence
// the nil check rather than a length check.
func ValidReadiness(raw json.RawMessage) ([]ReadinessCheck, bool) {
	if len(raw) == 0 {
		return nil, false
	}
	var checks []ReadinessCheck
	if err := json.Unmarshal(raw, &checks); err != nil {
		return nil, false
	}
	if checks == nil {
		return nil, false // JSON `null` — see above
	}
	for _, c := range checks {
		if c.ID == "" {
			return nil, false
		}
	}
	return checks, true
}

// HostCapacity is the host-level capacity in a capacity report.
type HostCapacity struct {
	CPUCores int `json:"cpu_cores"`
	MemMB    int `json:"mem_mb"`
	// Storage (agent-api.md `capacity.host.storage`): the agent's storage roots.
	// Keep-if-absent (see upsertCapacity); explicit [] is a real "no roots".
	Storage []StorageVolume `json:"storage"`
	// CPUModel (agent-api.md `capacity.host.cpu_model`): the CPU marketing name.
	// Keep-if-absent like Storage.
	CPUModel *string `json:"cpu_model"`
}

// StorageVolume is one agent-reported storage root in a capacity report.
type StorageVolume struct {
	Label       string `json:"label"`
	Path        string `json:"path"`
	TotalMB     int    `json:"total_mb"`
	AvailableMB int    `json:"available_mb"`
}

// GPUCapacity is one GPU's capacity in a capacity report.
type GPUCapacity struct {
	Index            int    `json:"index"`
	Vendor           string `json:"vendor"`
	Model            string `json:"model"`
	VRAMMBTotal      int    `json:"vram_mb_total"`
	EncodeSlotsTotal int    `json:"encode_slots_total"`
	// RenderNode (agent-api.md `capacity.gpus[].render_node`): stable by-path
	// render-node device path. No keep-if-absent handling — the gpus set is
	// wholesale-replaced per report.
	RenderNode *string `json:"render_node"`
	DevicePath *string `json:"device_path"`
	// DriverIdentity (#144, agent-api.md `capacity.gpus[].driver_identity`): opaque
	// fingerprint of this GPU's driver/encode stack. Stamped onto each certification
	// row, which is refused at launch when it names a different one. Absent means
	// unknown and matching then fails open. Wholesale-replaced with the gpus set.
	DriverIdentity *string `json:"driver_identity"`
	// Codecs (amendment 12, #296, agent-api.md `capacity.gpus[].codecs`): the wire
	// codec set this GPU has been shown to encode. Absent ⇒ nil ⇒ stored NULL,
	// read as inheriting the host's `codecs` (session.gpuCodecSetSQL). Like
	// RenderNode/DriverIdentity it is wholesale-replaced with the gpus set, no
	// keep-if-absent rule.
	Codecs []string `json:"codecs"`
	// VulkanEncodeExcluded (amendment 112, #1793, agent-api.md
	// `capacity.gpus[].vulkan_encode_excluded`): true when the agent excludes
	// Vulkan video encode on this GPU for the driver loaded now. Absent means
	// false. Rides in `host_hardware_evidence.gpus` with no column or migration.
	VulkanEncodeExcluded bool `json:"vulkan_encode_excluded,omitempty"`
}

// HeartbeatMsg is sent periodically by the agent.
type HeartbeatMsg struct {
	Type            string   `json:"type"`
	RunningSessions []string `json:"running_sessions"`
	TsUnixMs        int64    `json:"ts_unix_ms"`
	// GPUVram (#383, agent-api.md `heartbeat.gpu_vram`): live per-GPU memory
	// sample. Keep-if-absent; the admission veto abstains once the stored sample
	// goes stale. Never a fabricated zero: unknown is nil, all the way down.
	GPUVram []GPUVramSample `json:"gpu_vram"`
}

// GPUVramSample is one GPU's live memory state in a heartbeat. Index matches
// gpus.index (the agent's detection-order enumeration). UsedMB/FreeMB are
// pointers so an unavailable read is transported as absent/null, never as 0 —
// admission would read a 0 as "this GPU is full" and veto a healthy host.
type GPUVramSample struct {
	Index  int    `json:"index"`
	UsedMB *int32 `json:"used_mb"`
	FreeMB *int32 `json:"free_mb"`
}

// SessionMetricsMsg is the agent's per-session telemetry sample (agent-api.md
// § session_metrics). Fire-and-forget: no ack, no session-state authority; the
// coordinator validates host ownership and writes a source='agent' row. Fields
// are pointers so an absent key stores as absent, never zero. Trusted host-side
// reporter, so no browser-path key-filtering applies.
type SessionMetricsMsg struct {
	Type      string `json:"type"` // "session_metrics"
	SessionID string `json:"session_id"`
	TsUnixMs  int64  `json:"ts_unix_ms"`
	// AppLaunchState is never stored; the session read keeps the last one (amendment 108).
	AppLaunchState           *string  `json:"app_launch_state,omitempty"`
	WindowMs                 *int64   `json:"window_ms"`
	FPS                      *float64 `json:"fps"`
	BitrateKbps              *float64 `json:"bitrate_kbps"`
	EncodeMs                 *float64 `json:"encode_ms"`
	EncodeMsP50              *float64 `json:"encode_ms_p50"`
	EncodeMsP95              *float64 `json:"encode_ms_p95"`
	EncodeMsMax              *float64 `json:"encode_ms_max"`
	SourceFPS                *float64 `json:"source_fps"`
	CompositorFPS            *float64 `json:"compositor_fps"`
	CompositorPTSDeltaP50Ms  *float64 `json:"compositor_pts_delta_p50_ms"`
	CompositorPTSDeltaP95Ms  *float64 `json:"compositor_pts_delta_p95_ms"`
	InterpipeQueueLevelMax   *int64   `json:"interpipe_queue_level_max"`
	InterpipeQueueDwellP50Ms *float64 `json:"interpipe_queue_dwell_p50_ms"`
	InterpipeQueueDwellP95Ms *float64 `json:"interpipe_queue_dwell_p95_ms"`
	InterpipeQueueDrops      *int64   `json:"interpipe_queue_drops"`
	RTPFPS                   *float64 `json:"rtp_fps"`
	RTPBitrateKbps           *float64 `json:"rtp_bitrate_kbps"`
	FramesEncoded            *int64   `json:"frames_encoded"`
	FramesDropped            *int64   `json:"frames_dropped"`
	// Host-stage latency probe (QUASAR_LATENCY_PROBE / hostcfg `latency_probe`).
	// Present only while the probe is on and the window sampled that stage —
	// absent means "not measured", never zero. Observability only: nothing may
	// key scheduling, classification or ABR on these.
	ProbeCaptureToEncInP50Ms          *float64 `json:"probe_capture_to_enc_in_p50_ms"`
	ProbeCaptureToEncInP95Ms          *float64 `json:"probe_capture_to_enc_in_p95_ms"`
	ProbeEncOutToSendP50Ms            *float64 `json:"probe_enc_out_to_send_p50_ms"`
	ProbeEncOutToSendP95Ms            *float64 `json:"probe_enc_out_to_send_p95_ms"`
	ProbePayToSendP50Ms               *float64 `json:"probe_pay_to_send_p50_ms"`
	ProbePayToSendP95Ms               *float64 `json:"probe_pay_to_send_p95_ms"`
	ProbePTSToEmitP50Ms               *float64 `json:"probe_pts_to_emit_p50_ms"`
	ProbePTSToEmitP95Ms               *float64 `json:"probe_pts_to_emit_p95_ms"`
	ProbeCompositorFrameIntervalP95Ms *float64 `json:"probe_compositor_frame_interval_p95_ms"`
	ProbeSendDesyncs                  *float64 `json:"probe_send_desyncs"`
	ProbePTSUnmatched                 *float64 `json:"probe_pts_unmatched"`
	// ABR governor CBR setpoint (kbit/s); absent ⇒ static CBR.
	AbrSetpointKbps *float64 `json:"abr_setpoint_kbps"`
	// Governor's current floor (kbit/s), sent only when the ladder has moved it
	// off the launch floor. Absent ⇒ the launch floor, never "unknown".
	AbrFloorKbps *float64 `json:"abr_floor_kbps"`
	// Raw rtpgccbwe GCC estimate (kbit/s) before EWMA/deadband/step — distinct
	// from AbrSetpointKbps (governor output).
	GccEstimateKbps *float64 `json:"gcc_estimate_kbps"`
	// Governor's UNCLAMPED link rate (kbit/s), the per-report loop's rate before
	// the floor clamps it into the setpoint (amendment 79). WebTransport in smooth
	// only; absent ⇒ not measured.
	AbrLinkRateKbps *float64 `json:"abr_link_rate_kbps"`
	// FEC repair payload for the window, as a percent of the video payload sent
	// and as a rate (amendment 85). Present only while FEC is negotiated.
	WTFecOverheadPct *float64 `json:"wt_fec_overhead_pct"`
	WTFecKbps        *float64 `json:"wt_fec_kbps"`
	// Cumulative keyframes the encoder produced off its GOP schedule (amendment 113).
	// Absent on PyroWave and on encoders that cannot tell forced from scheduled apart.
	EncoderForcedKeyframes *int64 `json:"encoder_forced_keyframes,omitempty"`
	// "protective" | "off"; empty from old agents, for which the diagnostic
	// bundle falls back to the setpoint-presence heuristic.
	AbrMode string `json:"abr_mode"`
	// Host-side bottleneck label ("healthy" | "network_congested" |
	// "encoder_saturated" | "unknown"); empty from old agents. Signal-only.
	// "client_presentation_limited" is never one of these — that is classified
	// control-plane-side (classifier.go).
	AdaptationState string `json:"adaptation_state"`
	// Post-session home-dir bytes used (local driver only), emitted once just
	// before session_state{stopped}; updates user_homes.bytes_used. Absent for
	// volume-driver sessions, not zero.
	BytesUsed *int64 `json:"bytes_used,omitempty"`
	// Compositor's app-facing wl_output logical mode + preferred_scale, present
	// only when non-default (agent-api.md § session_display_update). The only
	// authoritative readback of live render resolution / UI scale — neither
	// lives in session_state, the Session resource, or the sessions table.
	RenderWidth  *int32   `json:"render_width,omitempty"`
	RenderHeight *int32   `json:"render_height,omitempty"`
	UIScale      *float64 `json:"ui_scale,omitempty"`
	// Current external (encoded) size, present only when it differs from the
	// launch size — absent means "back at launch size", not "unknown". The
	// authoritative readback; the control plane's cache is only optimistic
	// between command ack and the next sample.
	StreamWidth  *int32 `json:"stream_width,omitempty"`
	StreamHeight *int32 `json:"stream_height,omitempty"`
	// Whether the active encoder can be retargeted to a new encoded size live.
	// nil (older agent) is treated as unknown-and-therefore-permitted — the
	// agent nacks the command instead.
	ExternalResizeSupported *bool `json:"external_resize_supported,omitempty"`
	// Live ladder state: encoder-facing speed-bias step and engaged resolution
	// rung (0 = launch/native). Absent from pre-amendment agents.
	LadderSpeedBias *int32 `json:"ladder_speed_bias,omitempty"`
	LadderResRung   *int32 `json:"ladder_res_rung,omitempty"`
	// Encoded frame rate the fps rung asks for, present only below the launch
	// rate — absent means "at the launch rate", never "unknown".
	LadderFps     *int32 `json:"ladder_fps,omitempty"`
	ExternalOwner string `json:"external_owner,omitempty"` // "auto" | "pinned"
	// #445: the physical display mode a local console session runs at, present
	// once the agent knows it and moved when the app picks another. Absent on a
	// streamed session.
	ConsoleMode *console.ModeSelection `json:"console_mode,omitempty"`
}

// SessionTraceEventMsg is an agent-emitted trace event (agent-api.md
// § session_trace_event). Fire-and-forget; host ownership is validated via
// AgentTraceEventAllowed. A malformed or unowned event is dropped, never fatal
// to the WS.
type SessionTraceEventMsg struct {
	Type      string          `json:"type"`
	SessionID string          `json:"session_id"`
	TsUnixMs  int64           `json:"ts_unix_ms"` // agent wall-clock, ms
	Event     string          `json:"event"`      // trace-format.md §3.2 type
	Payload   json.RawMessage `json:"payload"`    // per-type object; {} when absent
}

// ErrorMsg is sent to the agent on auth failure before closing.
type ErrorMsg struct {
	Type    string `json:"type"`
	Code    string `json:"code"`
	Message string `json:"message"`
}

const (
	// diagEventPrefix marks an on-demand capture result (agent-api.md
	// §session_trace_event, diag.*). The prefix is the whole classification —
	// it selects both the ingest path here and the prune exemption in the trace
	// store, so the two cannot drift apart.
	diagEventPrefix = "diag."

	// Wire cap on a capture result — a diag.* row is prune-exempt, so it must
	// be bounded. Set well above the 256 KiB capture budget: the budget bounds
	// compressed bytes, which travel base64-encoded (~350 KiB) in JSON, so a
	// cap at the budget would reject a legal maximum-size capture.
	maxDiagPayloadBytes = 1 << 20
)

// diagPayloadHead is the only part of a capture payload the control plane
// reads; the rest is stored verbatim for the reader, so new capture kinds need
// no field here.
type diagPayloadHead struct {
	CaptureID string `json:"capture_id"`
}

// validDiagEvent gates a diag.* event: it must carry a capture_id (a row
// nothing can address is never pruned and never read) and fit the wire cap
// (prune-exempt must not mean unbounded). Rejects drop and log, never fatal to
// the connection.
func validDiagEvent(m SessionTraceEventMsg, log *slog.Logger, hostID string) bool {
	if len(m.Payload) > maxDiagPayloadBytes {
		log.Warn("dropping diag capture event: payload over the wire cap",
			"host_id", hostID, "session_id", m.SessionID, "event", m.Event,
			"bytes", len(m.Payload), "cap", maxDiagPayloadBytes)
		return false
	}
	var head diagPayloadHead
	if err := json.Unmarshal(m.Payload, &head); err != nil || head.CaptureID == "" {
		log.Warn("dropping diag capture event: no capture_id in payload",
			"host_id", hostID, "session_id", m.SessionID, "event", m.Event, "err", err)
		return false
	}
	return true
}
