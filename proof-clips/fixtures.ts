// Mock data in the wire shapes of web/src/api (generated from protocol/openapi.yaml), so that
// `tsc -p proof-clips` catches a shape the real server would not send. Every name is invented.
import type * as T from "../web/src/api/types";
import type { AdminActivityItem, HostPolicyView, JournalReview } from "../web/src/api/admin";
import type { components } from "../web/src/api/schema";
import type { Api } from "./lib.ts";

type Job = components["schemas"]["Job"];
export const ago = (s: number) => new Date(Date.now() - s * 1000).toISOString();
export const hex = (seed: string, n: number) => { let s = "", h = 7; for (const c of seed) h = (h * 31 + c.charCodeAt(0)) % 65521; for (let i = 0; s.length < n; i++) { h = (h * 31 + seed.charCodeAt(i % seed.length) + i) % 65521; s += h.toString(16).padStart(4, "0"); } return s.slice(0, n); };
export const uuid = (seed: string) => { const h = hex(seed, 32); return `${h.slice(0, 8)}-${h.slice(8, 12)}-4${h.slice(13, 16)}-8${h.slice(17, 20)}-${h.slice(20)}`; };
const digest = (seed: string) => `sha256:${hex(seed, 64)}`;

export const ADMIN = { id: uuid("admin"), email: "mika@example.test", username: "mika", role: "admin" };
export const PLAYER = { id: uuid("player"), email: "ren@example.test", username: "ren", role: "user" };
export const HOSTS = { a: uuid("studio-a"), b: uuid("studio-b"), c: uuid("studio-c") };
export const OLD = hex("old commit", 40), NEW = hex("new commit", 40);
export const GPU_NODE = "/dev/dri/by-path/pci-0000:2a:00.0-render";

export function host(name: keyof typeof HOSTS, over: Partial<T.Host> = {}): T.Host {
  return {
    id: HOSTS[name], node_name: `studio-${name}`, status: "online", admission_restrictions: [], agent_version: "9.1.0",
    cpu_cores: 16, mem_mb: 65536, cpu_model: "Example CPU 16-Core", last_registered_at: ago(86400 * 9), last_heartbeat_at: ago(3),
    storage: [{ label: "agent-data", path: "/var/lib/quasar", total_mb: 1_900_000, available_mb: 1_240_000 }],
    capacity_detection: "ok", capacity_reason: null, readiness: [], readiness_reported_at: ago(20),
    readiness_gate: { state: "active", blocking: [] }, readiness_overrides: [], source_commit: OLD, built_at: ago(86400 * 12),
    install_mode: "owned", updater_present: true, recovery_actor_version: "9.1.0", recovery_actor_source_commit: OLD, seed_version: "9.1.0",
    engine: "docker", engine_version: "29.1", engine_mode: "rootful",
    capacity: { slots_total: 4, slots_used: 0, vram_mb_total: 24576, vram_mb_used: 1024, active_sessions: 0, gpu_count: 1 },
    agent_connected_since: ago(86400 * 2), agent_restart_count: 0, agent_last_restart_at: null, ...over,
  };
}

export function gpu(over: Partial<T.GPUAvailability> = {}): T.GPUAvailability {
  return {
    gpu_id: uuid("gpu"), gpu_index: 0, vendor: "AMD", model: "Example GPU 24 GB", vram_mb_total: 24576, vram_mb_reserved: 0, vram_mb_used: 1024,
    vram_mb_free: 23552, vram_sampled_at: ago(3), slots_total: 4, slots_reserved: 0, active_sessions: 0, render_node: GPU_NODE,
    codecs: ["h264", "h265", "av1"], teardown_holds: [], ...over,
  };
}

const identity: T.PlatformIdentity = {
  version: "9.1.0", source_commit: OLD, built_at: ago(86400 * 12), schema_version: 210, install_mode: "owned", recovery_actor_version: "9.1.0",
  recovery_actor_source_commit: OLD, seed_version: "9.1.0", database_mode: "owned", machine_role: "control_only", machine_node_name: "studio-control",
};

export function release(over: Partial<T.PlatformRelease> = {}): T.PlatformRelease {
  return {
    id: uuid("release 9.2"), channel: "stable", version: "9.2.0", source_commit: NEW, built_at: ago(86400), schema_version: 210, prerelease: false,
    notes: "### Fixed\n\n- A sample line of release notes.\n", compare_url: null, manifest: null, migrates: false, new_commit_count: null, discovered_at: ago(7200), ...over,
  };
}
const oldRelease = () => release({ id: uuid("release 9.1"), version: "9.1.0", source_commit: OLD, built_at: ago(86400 * 12), notes: "### Fixed\n\n- An earlier sample line.\n" });

export function target(kind: "control_plane" | keyof typeof HOSTS, eligible: boolean, reason: T.PlatformReleaseTarget["reason"] = null): T.PlatformReleaseTarget {
  const cp = kind === "control_plane";
  return { kind: cp ? "control_plane" : "host", host_id: cp ? null : HOSTS[kind], node_name: cp ? null : `studio-${kind}`, eligible, reason, preflight: { state: "ok", checked_at: ago(60), checks: [] } };
}

/** Up to date unless `over` says otherwise. */
export function releaseView(over: Partial<T.PlatformReleaseView> = {}): T.PlatformReleaseView {
  return {
    channel: "stable", source_repo: "example/quasar", edge_branch: "develop", checked_at: ago(600), last_error: null,
    installed: {
      control_plane: identity,
      hosts: (["a", "b", "c"] as const).map((n) => ({ host_id: HOSTS[n], node_name: `studio-${n}`, status: n === "c" ? "offline" : "online", agent_version: "9.1.0", source_commit: OLD, built_at: ago(86400 * 12), install_mode: "owned", updater_present: true, identity_known: true, below_floor: false })),
    },
    available: [oldRelease()], held_back: null,
    targets: [target("control_plane", false, "up_to_date"), target("a", false, "up_to_date"), target("b", false, "up_to_date"), target("c", false, "host_offline")],
    faults: [], active_apply: null, release_webhook: null, ...over,
  };
}
/** 9.2.0 is offered and nothing has moved: every online host waits for the control plane. */
export const offered = (migrates: boolean): Partial<T.PlatformReleaseView> => {
  const waits = migrates ? "release_above_control_plane" as const : "control_plane_not_first" as const;
  return { available: [release({ migrates, schema_version: migrates ? 211 : 210 }), oldRelease()], targets: [target("control_plane", true), target("a", false, waits), target("b", false, waits), target("c", false, "host_offline")] };
};

export function attempt(over: Partial<T.PlatformApplyAttempt> = {}): T.PlatformApplyAttempt {
  return {
    id: uuid("cp attempt"), run_id: uuid("run"), kind: "apply", target: "control_plane", host_id: null, node_name: null, release_id: uuid("release 9.2"),
    requested_digests: [{ name: "control-plane", image: "registry.example.test/quasar-control", digest: digest("cp new") }],
    previous_digests: [{ name: "control-plane", digest: digest("cp old") }], state: "succeeded", reason: null, sessions_remaining: null, force: false,
    output: "", pre_update_dump: null, requested_by: ADMIN.id, created_at: ago(240), started_at: ago(238), finished_at: ago(180), ...over,
  };
}
export const hostAttempt = (n: keyof typeof HOSTS, over: Partial<T.PlatformApplyAttempt> = {}) => attempt({
  id: uuid(`attempt ${n}`), target: "host", host_id: HOSTS[n], node_name: `studio-${n}`,
  requested_digests: [{ name: "node-agent", image: "registry.example.test/quasar-node-agent", digest: digest("agent new") }],
  previous_digests: [{ name: "node-agent", digest: digest("agent old") }], created_at: ago(60), started_at: ago(58), finished_at: null, state: "pulling", ...over,
});
export function run(over: Partial<T.PlatformApplyRun> = {}): T.PlatformApplyRun {
  return {
    id: uuid("run"), release_id: uuid("release 9.2"), state: "running", retry_of: null, force: false, unattended: false, requested_by: ADMIN.id, cancel_requested: false,
    cancel_requested_at: null, current_target: "host", current_host_id: HOSTS.a, error: null, skipped: [], attempts: [], created_at: ago(240), started_at: ago(239), finished_at: null, ...over,
  };
}

export const APPS = ["Asteroid Run", "Blue Harbour", "Cloud Desktop", "Drift Valley", "Ember Keep", "Frost Line", "Glass Garden", "Hollow Peak"].map((name, i): T.App => ({
  id: uuid(`app ${name}`), name, description: "A sample entry in the mocked library.", cover_url: null, hero_url: null, kind: name === "Cloud Desktop" ? "desktop" : "game",
  parent_app_id: null, external_source: "", external_id: "", favourite: i === 1, default_width: 1280, default_height: 720, default_fps: 60, default_bitrate_kbps: 8000,
  default_profile_id: "lp-1", profile_policy: "prefer", enabled: true,
} as T.App));

export const SID = uuid("session one");
export function session(over: Partial<T.Session> = {}): T.Session {
  return {
    id: SID, user_id: PLAYER.id, app_id: APPS[0].id, host_id: HOSTS.a, state: "running", state_detail: null, error_message: null, failure_code: null, app_log_tail: null,
    stop_reason: null, home_seed: null, kind: "play", launch_progress: null, profile_id: "lp-1", stream_profile_id: null,
    stream: { width: 1280, height: 720, fps: 60, bitrate_kbps: 8000, h264_profile: "constrained-baseline", codec: "h264", playout0_ms: 0, mic: false, rungs: [[1280, 720]] },
    codec_decision: null, negotiated_codec: null, shared_home_app_id: null, transport: "webrtc", transport_reason: null, transport_fallback_reason: null, pyrowave: null,
    revision: 1, generation: 1, last_swap: null, launch_phase: "ready", ready_to_reveal: true, reveal_reason: "app_drawn", needs_user: null, end_reason: null,
    reconnectable: { signaling: true, transport: true }, attachment: { attached: null, this_device: null },
    budgets: { start_timeout_s: 300, swap_ready_timeout_s: 120, app_boot_timeout_s: 180, reveal_cap_s: 60, assign_timeout_s: null },
    created_at: ago(8), started_at: ago(5), ended_at: null, ...over,
  };
}
/** What the reap of an unattended session leaves (node agent's text, control plane's code). */
export const NEVER_CONNECTED: Partial<T.Session> = {
  state: "failed", failure_code: "client_never_connected", error_message: "idle: transport never established", end_reason: "idle_timeout", launch_phase: null,
  ready_to_reveal: false, reveal_reason: null, reconnectable: { signaling: false, transport: false },
};
export const adminSession = (over: Partial<T.AdminSession> = {}): T.AdminSession => ({ ...session(), username: PLAYER.username, app_name: APPS[0].name, host_name: "studio-a", ...over });

export const signaling = (token: string) => ({ url: "ws://quasar.test/v1/signal", token, expires_at: ago(-60), ice_servers: [] });

const day: Job["schedule"] = { kind: "interval", interval_secs: 604800, window_start: "02:00", window_end: null, window_days: [1], timezone: "UTC", locked: false, locked_by: null } as Job["schedule"];
const detectJob: Job = { id: "platform.release_detect", name: "Release check", description: "Looks for new releases.", plane: "control", scope: "instance", managed: true, enabled: true, schedule: day, running: false, next_run_at: ago(-86400 * 2), last_run: null, consecutive_failures: 0, targets: [], history_limit: 20 } as Job;
const settings: T.SettingsResponse = { settings: { steam_preparation_enabled: false, steam_preparation_revision: "1", registration_mode: "invite_only", storage_provider: "auto", mic_capture_enabled: true, library_discovery_interval_minutes: 60, library_discovery_appdetails_enabled: true, library_discovery_enabled: true, release_channel: "stable", release_edge_branch: "develop", release_check: "weekly", platform_auto_apply: false, updated_by: null, updated_at: ago(86400) } } as T.SettingsResponse;
const compat: T.HostCompatTools = { supported: true, free_bytes: 1.2e12, reported_at: ago(30), tools: [] };
const webtransport: T.HostWebTransport = { reported: null, override: null, endpoint: null, usable: false, reason: null };

/** Everything the admin shell and its pages read, with three idle hosts. */
export function adminApi(over: Api = {}): Api {
  const hosts = () => [host("a"), host("b"), host("c", { status: "offline", last_heartbeat_at: ago(7200), agent_connected_since: null })];
  const api: Api = {
    "GET /setup/status": { admin_exists: true, setup_completed: true },
    "GET /me": { user: ADMIN, launch_idempotency_v1: true },
    "GET /me/ui-preferences": {},
    "PUT /me/ui-preferences": {},
    "GET /me/devices": { devices: [] },
    "POST /me/devices": {},
    "GET /hosts": () => ({ items: hosts(), next_cursor: null }),
    "GET /admin/sessions": { items: [], next_cursor: null },
    "GET /admin/apps": { items: [], next_cursor: null },
    "GET /admin/users": { items: [], next_cursor: null },
    "GET /users": { items: [], next_cursor: null },
    "GET /apps": { items: [], next_cursor: null },
    "GET /admin/secrets": { secrets: [], master_key_configured: true, key_versions: [1] } satisfies T.SecretsResponse,
    "GET /admin/settings": settings,
    "GET /admin/jobs": { items: [detectJob], next_cursor: null },
    "GET /admin/platform/identity": { identity },
    "GET /admin/platform/releases": () => releaseView(),
    "GET /admin/platform/attempts": { attempts: [] },
    "GET /admin/platform/apply/runs": { runs: [] },
  };
  for (const [n, id] of Object.entries(HOSTS) as [keyof typeof HOSTS, string][]) {
    api[`GET /hosts/${id}`] = () => ({ host: host(n) });
    api[`GET /hosts/${id}/gpus`] = () => ({ items: [gpu({ gpu_id: uuid(`gpu ${n}`) })] });
    api[`GET /admin/hosts/${id}/compat-tools`] = compat;
    api[`GET /admin/hosts/${id}/webtransport`] = webtransport;
  }
  return { ...api, ...over };
}

export function playerApi(over: Api = {}): Api {
  const profiles: T.ProfilesResponse = { recommended_id: "lp-1", confidence: "high", notes: [], profiles: [{ id: "lp-1", display_name: "720p 60", description: "Sample profile", nominal: { width: 1280, height: 720, fps: 60, bitrate_kbps: 8000 }, eligibility: "eligible", reasons: [], rungs: [] }] };
  return {
    "GET /setup/status": { admin_exists: true, setup_completed: true },
    "GET /me": { user: PLAYER, launch_idempotency_v1: true },
    "GET /me/ui-preferences": {},
    "PUT /me/ui-preferences": {},
    "GET /me/devices": { devices: [] },
    "POST /me/devices": {},
    "PUT /me/steam-warm": {},
    "GET /apps": { items: APPS, next_cursor: null },
    "GET /sessions": { items: [], next_cursor: null },
    "GET /me/highlights": { items: [] },
    "GET /me/play-history": { items: [] },
    "GET /me/home": { source: "builtin", sections: [] },
    "GET /me/profiles": profiles,
    "GET /me/profile-preferences": { default_profile_id: null, global_default_profile_id: "lp-1", user_overrides_allowed: true, steam_dialogs: "show" },
    "GET /me/region-input": { region: {}, input: {}, defaults: { region: {}, input: {} } },
    "GET /me/storage": { items: [] },
    [`POST /sessions/${SID}/stats`]: {},
    [`DELETE /sessions/${SID}`]: () => ({ session: session({ state: "stopping", end_reason: "user_stopped" }) }),
    ...over,
  };
}

export const entry = (seed: string, phase: string, revision: string, sequence: string): JournalReview["entries"][number] => ({ attempt_id: uuid(seed), group: "hardware", revision, content_sha256: hex(`content ${seed}`, 64), phase, journal_sequence: sequence, reported_at: ago(90) });
export const quarantined = (uncertain: boolean): JournalReview => ({
  state: "quarantined", review: uncertain ? null : hex("review", 64),
  entries: [entry("restart one", "applied", "3", "6"), entry("restart two", uncertain ? "uncertain" : "recovered", "4", "9")],
});

// control-plane/internal/hostcfg/policy.go: the drifted hardware group's remedy, verbatim.
export const DRIFT = "The host's hardware settings now resolve to different values from those applied. The applied configuration stays until you approve.";
export function policy(drifted: boolean): HostPolicyView {
  const from = (value: unknown) => ({ value, source: "automatic" as const, observed_at: ago(4) });
  return {
    revision: "4",
    choices: { encoder: { source: "automatic" }, render_node: { source: "automatic" }, cuda_device: { source: "deployment" } },
    resolved: { encoder: from("vulkan"), render_node: from(GPU_NODE), cuda_device: { value: 0, source: "deployment", observed_at: ago(4) } },
    groups: {
      hardware: {
        desired_revision: "4", applied_revision: "4", desired_digest: hex(drifted ? "desired" : "applied", 64), applied_digest: hex("applied", 64), scope: "restart",
        status: drifted ? "pending" : "applied", saved: true, fresh: !drifted, observed_at: ago(4), remedy: drifted ? DRIFT : null, next_retry_at: null, attempt_id: null,
        approval_preview: drifted ? {
          available: true, revision: "4", content_sha256: hex("desired", 64), resolved: { encoder: "va", render_node: GPU_NODE, cuda_device: 0 }, prerequisites_sha256: hex("facts", 64),
          prerequisites: [{ kind: "accessible_device", id: hex("device", 64) }, { kind: "driver_identity", id: "example-driver 26.1" }, { kind: "host_probe_result", id: hex("probe", 64) }],
          approval_boot_incarnation: uuid("boot"), approval_review_id: uuid("review"), remedy: null, warnings: [],
        } : null,
      },
    },
    image_preparation: { status: "ready", observed_at: ago(4), remedy: null }, readiness: { status: "ready", observed_at: ago(4), remedy: null },
  };
}
export const KNOBS: T.ConfigKnob[] = [
  { key: "encoder", type: "enum", default: "openh264", enum: ["openh264", "va", "nvenc", "vulkan"], nullable: false, class: "restart", env_var: "QUASAR_ENCODER" },
  { key: "render_node", type: "string", default: "software", nullable: false, class: "restart", env_var: "QUASAR_RENDER_NODE" },
  { key: "cuda_device", type: "int", default: 0, min: 0, nullable: false, class: "restart", env_var: "QUASAR_CUDA_DEVICE" },
];
export const hostSettings: T.HostSettingsResponse = {
  resolved: { encoder: "openh264", render_node: "software", cuda_device: 0 }, overrides: {}, pending_restart: false,
  effective: { encoder: "vulkan", render_node: GPU_NODE, cuda_device: "0" }, codecs: ["h264", "h265", "av1"],
};

const audit = (id: number, secs: number, action: string, details: Record<string, unknown>): AdminActivityItem => ({ id, actor_user_id: ADMIN.id, action, target_type: "host", target_id: HOSTS.a, details, created_at: ago(secs), actor_username: ADMIN.username, severity: "info", names: { [HOSTS.a]: "studio-a" } });
export const AUDIT = [
  audit(806, 40, "host.journal.accept_restored", { acknowledge: "database_restored", review: hex("review", 64), attempt_ids: [uuid("restart one"), uuid("restart two")] }),
  audit(805, 900, "host.idle_apply.cancel", { group: "hardware", attempt_id: uuid("idle two"), phase: "revoked_unstarted" }),
  audit(804, 1200, "host.idle_apply.approve", { group: "hardware", attempt_id: uuid("idle two"), revision: "4", content_sha256: hex("content two", 64) }),
  audit(803, 1500, "host.policy.update", { groups: ["hardware"], keys: ["encoder", "render_node"], revision: "4", revoked_attempt_id: uuid("idle one") }),
  audit(802, 2100, "host.idle_apply.approve", { group: "hardware", attempt_id: uuid("idle one"), revision: "3", content_sha256: hex("content", 64) }),
];
