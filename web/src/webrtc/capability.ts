// Login-time connection + decode-capability probe. Three measurements collected
// async after login: codec acceptance (RTCRtpReceiver.getCapabilities — "browser
// will accept", NOT "hardware-decodes"), RTT (one timed HEAD/GET, best-effort),
// bandwidth (timed GET of a fixed asset -> kbps, a rough indication only, no
// optimizer relies on its precision).
//
// device_key (schema.md user_devices): random UUID in localStorage
// (DEVICE_KEY_STORAGE_KEY), app-scoped, NOT a hardware fingerprint. Cleared with
// browser storage; a new UUID on next login is an acceptable new user_devices row.

import { microphoneSupported } from "./micSupport";
import { pointerLockSupported } from "../input/support";

const DEVICE_KEY_STORAGE_KEY = "quasar_device_key";

/**
 * `crypto.randomUUID()` is secure-context-only; calling it over an insecure
 * http://<lan-ip> threw and silently aborted the whole login probe (#79). Build
 * v4 from `crypto.getRandomValues()` instead, using randomUUID as a fast path.
 */
export function randomUuidV4(): string {
  if (typeof crypto.randomUUID === "function") return crypto.randomUUID();
  const b = new Uint8Array(16);
  crypto.getRandomValues(b);
  b[6] = (b[6] & 0x0f) | 0x40; // version 4
  b[8] = (b[8] & 0x3f) | 0x80; // variant 10
  const hex = Array.from(b, (x) => x.toString(16).padStart(2, "0"));
  return `${hex.slice(0, 4).join("")}-${hex.slice(4, 6).join("")}-${hex
    .slice(6, 8)
    .join("")}-${hex.slice(8, 10).join("")}-${hex.slice(10, 16).join("")}`;
}

/** Per-step bounds for {@link probeCapabilities}: a step that hangs (a stalled link, a background
 *  tab that never draws a frame, a GPU adapter that never answers) is reported unknown, so the
 *  record is still posted and stamped instead of re-probed at every launch. */
const PROBE_BOUND_MS = { rtt: 4_000, bandwidth: 8_000, display: 2_000, codecs: 2_000 } as const;

/** `p`'s value, or `fallback` once `ms` has passed. Never rejects. */
export function withTimeout<T>(p: Promise<T>, ms: number, fallback: T): Promise<T> {
  let timer: ReturnType<typeof setTimeout> | undefined;
  return Promise.race([
    p.catch(() => fallback),
    new Promise<T>((resolve) => {
      timer = setTimeout(() => resolve(fallback), ms);
    }),
  ]).finally(() => clearTimeout(timer));
}

/** Cancels a probe's request after `ms`; absent where the browser lacks `AbortSignal.timeout`. */
const abortAfter = (ms: number): AbortSignal | undefined =>
  typeof AbortSignal.timeout === "function" ? AbortSignal.timeout(ms) : undefined;

/** Returns the stable device key, creating and persisting it if absent. */
export function getOrCreateDeviceKey(): string {
  let key = localStorage.getItem(DEVICE_KEY_STORAGE_KEY);
  if (!key) {
    key = randomUuidV4();
    localStorage.setItem(DEVICE_KEY_STORAGE_KEY, key);
  }
  return key;
}

/**
 * Freshness gate for `POST /v1/me/devices`.
 *
 * The probe is re-posted on session rehydration, which is every full page
 * load — enough of them on one token and the endpoint rate-limits (429). The
 * server's staleness horizon is 30 days (probeMaxAgeDays), so a day is ample.
 * Keyed by user id: two accounts sharing a browser each need their own row.
 * Bump the key's version when the probe changes in a way the server must see
 * at once: a stamp under an old key forces one post (#632). The stamp also holds the
 * H.264 verdict it posted: the server refuses H.264 rungs for a device whose record
 * says no, so a changed verdict (plugin installed) is posted at once, not tomorrow (#688).
 * It holds the zone and language too: launches read them from the record (amendment 49).
 * v4 (amendment 54): a record posted before the WebCodecs and WebGPU keys existed makes the
 * planner say `device_no_webcodecs`, so every stamp under v3 forces one post.
 * And the WebGPU verdict: a probe that timed out or got a transient null posts `false`, and the
 * next load's real answer differs from the stamp, so it re-posts instead of settling for a day
 * (quasar-protocol#29 item 26).
 * v5 (#1043): the WebCodecs verdict proves HEVC and AV1 at 4K too, so every v4 stamp posts once.
 */
const DEVICE_POST_STORAGE_KEY = "quasar_device_posted_v5";
const DEVICE_POST_TTL_MS = 24 * 60 * 60 * 1000;

export function deviceProbeIsFresh(userId: string, h264: boolean, webgpu: boolean, now: number = Date.now()): boolean {
  try {
    const raw = localStorage.getItem(DEVICE_POST_STORAGE_KEY);
    if (!raw) return false;
    const { user, at, h264: posted, webgpu: postedGpu, region } = JSON.parse(raw) as {
      user?: string;
      at?: number;
      h264?: boolean;
      webgpu?: boolean;
      region?: string;
    };
    if (user !== userId || typeof at !== "number" || posted !== h264 || postedGpu !== webgpu || region !== regionStamp()) return false;
    return now - at >= 0 && now - at < DEVICE_POST_TTL_MS;
  } catch {
    return false;
  }
}

/** An incomplete probe (a WebCodecs or WebGPU step timed out) is fresh for this long only. */
export const INCOMPLETE_PROBE_RETRY_MS = 5 * 60 * 1000;

/** `retryAfterMs` shortens the stamp's life: the record is posted, but read as stale after that. */
export function markDeviceProbePosted(userId: string, h264: boolean, webgpu: boolean, now: number = Date.now(), retryAfterMs?: number): void {
  const at = retryAfterMs === undefined ? now : now - DEVICE_POST_TTL_MS + retryAfterMs;
  try {
    localStorage.setItem(
      DEVICE_POST_STORAGE_KEY,
      JSON.stringify({ user: userId, at, h264, webgpu, region: regionStamp() }),
    );
  } catch {
    /* Storage full or blocked: the only cost is posting again next load. */
  }
}

/**
 * The browser's IANA zone and preferred language as `ll-RR` (control-api.md §Region and
 * Input settings, "The device record"); a value the browser cannot give is omitted.
 */
export function probeRegion(): { timezone?: string; language?: string } {
  const out: { timezone?: string; language?: string } = {};
  try {
    const zone = Intl.DateTimeFormat().resolvedOptions().timeZone;
    if (zone) out.timezone = zone;
  } catch {
    /* No Intl time zone support: the install default applies. */
  }
  try {
    const locale = new Intl.Locale(navigator.language).maximize();
    const tag = `${locale.language}-${locale.region ?? ""}`;
    if (/^[a-z]{2,3}-[A-Z]{2}$/.test(tag)) out.language = tag;
  } catch {
    /* An unparseable navigator.language: the install default applies. */
  }
  return out;
}

function regionStamp(): string {
  const { timezone = "", language = "" } = probeRegion();
  return `${timezone}|${language}`;
}

/** Codec acceptance map: which of the four codecs the browser will handle. */
export interface CodecCapabilities {
  h264: boolean;
  hevc: boolean;
  av1: boolean;
  vp9: boolean;
}

/** What the capability list claims. "Browser will accept in SDP", NOT "hardware decoded". */
export function probeCodecs(): CodecCapabilities {
  if (!("RTCRtpReceiver" in window) || typeof RTCRtpReceiver.getCapabilities !== "function") {
    return { h264: true, hevc: false, av1: false, vp9: false }; // non-WebRTC browser fallback
  }

  const caps = RTCRtpReceiver.getCapabilities("video");
  if (!caps) {
    return { h264: false, hevc: false, av1: false, vp9: false };
  }

  const mimeTypes = caps.codecs.map((c) => c.mimeType.toLowerCase());
  return {
    h264: mimeTypes.some((m) => m.includes("h264") || m.includes("avc")),
    hevc: mimeTypes.some((m) => m.includes("hevc") || m.includes("h265")),
    av1:  mimeTypes.some((m) => m.includes("av1")),
    vp9:  mimeTypes.some((m) => m.includes("vp9")),
  };
}

let h264Probe: Promise<boolean> | undefined;

// A loopback negotiation takes a few ms; this only bounds a browser that never answers.
const H264_LOOPBACK_TIMEOUT_MS = 1500;

// What a host offers: one H.264-only video line it will send. Fixed text, so the probe needs
// no setCodecPreferences (Firefox 128+) and the browser answers in its real role, as receiver.
const H264_OFFER = [
  "v=0", "o=- 4611731400430051336 0 IN IP4 0.0.0.0", "s=-", "t=0 0", "a=group:BUNDLE video0",
  "m=video 9 UDP/TLS/RTP/SAVPF 96", "c=IN IP4 0.0.0.0", "a=setup:actpass", "a=ice-ufrag:abcd",
  "a=ice-pwd:abcdefghijklmnopqrstuvwx", "a=rtcp-mux", "a=sendonly", "a=mid:video0",
  "a=rtpmap:96 H264/90000",
  "a=fmtp:96 packetization-mode=1;profile-level-id=42e01f;level-asymmetry-allowed=1",
  "a=fingerprint:sha-256 " + Array.from({ length: 32 }, (_, i) => (i + 16).toString(16).toUpperCase().padStart(2, "0")).join(":"),
  "",
].join("\r\n");

/** Does this browser's answer to an H.264-only offer keep the video line? No ICE, no network. */
async function answerKeepsH264(pc: RTCPeerConnection): Promise<boolean> {
  await pc.setRemoteDescription({ type: "offer", sdp: H264_OFFER });
  const sdp = (await pc.createAnswer()).sdp ?? "";
  return /^m=video [1-9]/m.test(sdp) && /^a=rtpmap:\d+ H264\//im.test(sdp);
}

/**
 * Can this browser decode H.264 over WebRTC? #565: a Firefox without its OpenH264 plugin
 * still lists H.264 in `getCapabilities` and then answers an H.264 offer with `m=video 0`.
 * Chrome and Safari tell the truth, so only Firefox pays for the check. Once per page.
 * Any error or timeout keeps the capability list's answer.
 */
export function probeH264Decodable(): Promise<boolean> {
  h264Probe ??= (async () => {
    if (!probeCodecs().h264 || !/Firefox\//.test(navigator.userAgent)) return probeCodecs().h264;
    let pc: RTCPeerConnection | undefined;
    let timer: ReturnType<typeof setTimeout> | undefined;
    try {
      pc = new RTCPeerConnection();
      return await Promise.race([
        answerKeepsH264(pc),
        new Promise<boolean>((resolve) => {
          timer = setTimeout(() => resolve(true), H264_LOOPBACK_TIMEOUT_MS);
        }),
      ]);
    } catch {
      return true;
    } finally {
      clearTimeout(timer);
      pc?.close();
    }
  })();
  return h264Probe;
}

/** Amendment 54's `webtransport` probe key. */
export function probeWebTransport(): { available: boolean; datagrams: boolean } {
  const available = typeof WebTransport === "function";
  return { available, datagrams: available && "datagrams" in WebTransport.prototype };
}

export interface WebCodecsProbe {
  h264: boolean;
  hevc: boolean;
  av1: boolean;
  opus_decode: boolean;
  opus_encode: boolean;
}

/** The decoder strings the WebTransport path configures with (`decodeStage.ts`): what the agent's
 *  descriptions yield for a Main-profile stream, at the top level each can carry. */
const WEBCODECS_PROBES = {
  h264: ["avc1.42e01f", [[1920, 1080]]],
  hevc: ["hvc1.1.6.L153.B0", [[1920, 1080], [3840, 2160]]],
  av1: ["av01.0.13M.08", [[1920, 1080], [3840, 2160]]],
} as const;

/** Amendment 54's `webcodecs` key, in the catalog codec spelling: `true` only when
 *  `isConfigSupported` passes for every size the planner can pick for that codec, so a device
 *  that decodes 1080p but not 4K stays on WebRTC for HEVC and AV1. Any throw or absent API is
 *  `false`. */
export async function probeWebCodecs(): Promise<WebCodecsProbe> {
  const supported = async (check: () => Promise<{ supported?: boolean }> | undefined) => {
    try {
      return (await check())?.supported === true;
    } catch {
      return false;
    }
  };
  const video = async (codec: keyof typeof WEBCODECS_PROBES) => {
    const [string, sizes] = WEBCODECS_PROBES[codec];
    const each = await Promise.all(
      sizes.map(([codedWidth, codedHeight]) =>
        supported(() =>
          typeof VideoDecoder === "function"
            ? VideoDecoder.isConfigSupported({ codec: string, codedWidth, codedHeight })
            : undefined,
        ),
      ),
    );
    return each.every(Boolean);
  };
  const opus = { codec: "opus", sampleRate: 48000, numberOfChannels: 2 };
  const [h264, hevc, av1, opus_decode, opus_encode] = await Promise.all([
    video("h264"),
    video("hevc"),
    video("av1"),
    supported(() => (typeof AudioDecoder === "function" ? AudioDecoder.isConfigSupported(opus) : undefined)),
    supported(() => (typeof AudioEncoder === "function" ? AudioEncoder.isConfigSupported(opus) : undefined)),
  ]);
  return { h264, hevc, av1, opus_decode, opus_encode };
}

let webGpuProbe: Promise<{ available: boolean; features: string[] }> | undefined;

// requestAdapter normally answers in milliseconds; this only bounds a browser that never does.
const WEBGPU_ADAPTER_TIMEOUT_MS = 1500;

/** The features the PyroWave decoder uses when present (`pyroWaveDeviceFeatures`); it needs neither. */
const WEBGPU_REPORTED_FEATURES = ["subgroups", "shader-f16"];

/**
 * Amendment 54/55's `webgpu` key: `available` is true when `navigator.gpu.requestAdapter()`
 * resolves to a hardware adapter, `features` lists which of the decoder's optional features it has.
 * Never throws or hangs: no `navigator.gpu`, a null adapter, a rejection or a timeout all
 * report `{available: false, features: []}`. Once per page, like the H.264 verdict.
 */
export function probeWebGpu(): Promise<{ available: boolean; features: string[] }> {
  webGpuProbe ??= (async () => {
    const none = { available: false, features: [] };
    let timer: ReturnType<typeof setTimeout> | undefined;
    try {
      if (typeof navigator === "undefined" || !navigator.gpu) return none;
      const adapter = await Promise.race([
        navigator.gpu.requestAdapter(),
        new Promise<null>((resolve) => {
          timer = setTimeout(() => resolve(null), WEBGPU_ADAPTER_TIMEOUT_MS);
        }),
      ]);
      // A software rasteriser (SwiftShader) cannot decode PyroWave at a frame's deadline
      // (quasar-protocol#29 item 26). `info.isFallbackAdapter` is current; older Chromium
      // exposes `adapter.isFallbackAdapter`; neither present means a hardware adapter.
      const a = adapter as (typeof adapter & { info?: { isFallbackAdapter?: boolean }; isFallbackAdapter?: boolean }) | null;
      if (!a || (a.info?.isFallbackAdapter ?? a.isFallbackAdapter) === true) return none;
      return { available: true, features: WEBGPU_REPORTED_FEATURES.filter((f) => a.features.has(f)) };
    } catch {
      return none;
    } finally {
      clearTimeout(timer);
    }
  })();
  return webGpuProbe;
}

/**
 * Heuristic: the API doesn't directly expose a max decode resolution. Presence
 * of any sdpFmtpLine is treated as "negotiated at some level" -> assume 4K
 * capable rather than decoding level-id into a real pixel cap.
 */
function probeMaxDecodeHeight(): number {
  if (!("RTCRtpReceiver" in window) || typeof RTCRtpReceiver.getCapabilities !== "function") {
    return 1080; // conservative fallback
  }
  const caps = RTCRtpReceiver.getCapabilities("video");
  if (!caps || caps.codecs.length === 0) return 1080;

  for (const codec of caps.codecs) {
    const fmtp = codec.sdpFmtpLine ?? "";
    if (fmtp) {
      return 2160;
    }
  }
  return 2160;
}

/**
 * A cold fetch measures TCP setup, not RTT (#146: 107ms reported on a 5ms LAN,
 * failing the 1080p60-lan rtt<=10 gate) — so warm the connection first, then
 * min-of-3 timed HEADs over keep-alive.
 */
async function probeRttMs(): Promise<number | null> {
  try {
    await fetch("/health", { method: "HEAD", cache: "no-store", signal: abortAfter(PROBE_BOUND_MS.rtt) }); // warm the connection
    let best = Infinity;
    for (let i = 0; i < 3; i++) {
      const t0 = performance.now();
      const res = await fetch("/health", { method: "HEAD", cache: "no-store", signal: abortAfter(PROBE_BOUND_MS.rtt) });
      const t1 = performance.now();
      if (!res.ok && res.status !== 404) return null;
      best = Math.min(best, t1 - t0);
    }
    return Number.isFinite(best) ? Math.max(1, Math.round(best)) : null;
  } catch {
    return null;
  }
}

// Multi-codec spec §6.1: navigator.mediaCapabilities.decodingInfo adds richer,
// async decode-quality signal for HEVC/AV1 (H.264 needs no refinement). Forward-
// data only — the flat `codecs` map remains the eligibility gate.

/** One navigator.mediaCapabilities.decodingInfo() result for a single codec. */
export interface CodecDecodingDetail {
  supported: boolean;
  smooth: boolean;
  power_efficient: boolean;
}

/** Forward-data decode-quality detail for the non-baseline codecs (additive JSONB field). */
export interface CodecsDetail {
  hevc?: CodecDecodingDetail;
  av1?: CodecDecodingDetail;
}

/**
 * 1080p60 8Mbps WebRTC decode config (the AS10-03 constrained-baseline rung's
 * shape). Never throws: absent API / unsupported config / runtime error all
 * resolve null, same best-effort posture as probeRttMs/probeBandwidthKbps.
 */
async function probeDecodingInfo(contentType: string): Promise<CodecDecodingDetail | null> {
  try {
    if (
      typeof navigator === "undefined" ||
      !("mediaCapabilities" in navigator) ||
      typeof navigator.mediaCapabilities?.decodingInfo !== "function"
    ) {
      return null;
    }
    const info = await navigator.mediaCapabilities.decodingInfo({
      type: "webrtc",
      video: {
        contentType,
        width: 1920,
        height: 1080,
        framerate: 60,
        bitrate: 8_000_000,
      },
    });
    return {
      supported: info.supported,
      smooth: info.smooth,
      power_efficient: info.powerEfficient,
    };
  } catch {
    return null;
  }
}

/** Best-effort: either or both may be absent from the result, never thrown. */
async function probeCodecsDetail(): Promise<CodecsDetail> {
  const [hevc, av1] = await Promise.all([
    probeDecodingInfo("video/H265"),
    probeDecodingInfo("video/AV1"),
  ]);
  const detail: CodecsDetail = {};
  if (hevc) detail.hevc = hevc;
  if (av1) detail.av1 = av1;
  return detail;
}

/**
 * Fetches the app's own largest script asset (cache-busted) and reads
 * transferSize over responseStart->responseEnd (excludes TTFB, body only).
 * #146: timing the ~30-byte /health body read ~2kbps on a fast LAN and
 * floor-tiered every user; the 8/12/25 Mbps tier gates need real asset bytes to
 * measure accurately. Null means unmeasured -> server uses the default tier.
 */
async function probeBandwidthKbps(): Promise<number | null> {
  try {
    // Find this page's largest loaded script — a real, served-by-us payload.
    const scripts = Array.from(document.querySelectorAll<HTMLScriptElement>("script[src]"))
      .map((s) => s.src)
      .filter((src) => src.startsWith(location.origin));
    if (scripts.length === 0) return null;
    // Prefer the main bundle under /assets/ (hashed, biggest); else first script.
    const target = scripts.find((s) => s.includes("/assets/")) ?? scripts[0];
    const url = `${target}${target.includes("?") ? "&" : "?"}probe=${Date.now()}`;

    const res = await fetch(url, { cache: "no-store", signal: abortAfter(PROBE_BOUND_MS.bandwidth) });
    await res.arrayBuffer(); // drain the body so responseEnd is stamped
    if (!res.ok) return null;

    const entries = performance.getEntriesByName(url) as PerformanceResourceTiming[];
    const e = entries[entries.length - 1];
    if (!e || e.responseEnd <= e.responseStart) return null;
    const bytes = e.transferSize > 0 ? e.transferSize : e.encodedBodySize;
    if (bytes < 50_000) return null; // too small to measure throughput meaningfully
    const durationSec = (e.responseEnd - e.responseStart) / 1000;
    return Math.round((bytes * 8) / durationSec / 1000); // kbps
  } catch {
    return null;
  }
}

// Client performance certification fields: best-effort feature detection, any
// may be absent; server sanitizes and stores the blob opaquely.

/** Browser name + version, best-effort from UA-CH with a UA-string fallback. */
export interface BrowserInfo {
  name: string;
  version: string;
}

/** Display geometry. refresh_hz is omitted when not measurable. */
export interface DisplayInfo {
  width: number;
  height: number;
  device_pixel_ratio: number;
  refresh_hz?: number;
}

/** Playout/input feature support, via feature detection. */
export interface ClientFeatures {
  /** RTCRtpReceiver.jitterBufferTarget support (playout knob). */
  jitter_buffer_target: boolean;
  /** RTCRtpReceiver playoutDelayHint support (playout knob). */
  playout_delay_hint: boolean;
  /** False on iPadOS Safari (no Element.requestPointerLock at any version). */
  pointer_lock: boolean;
  /** PointerEvent.getCoalescedEvents support (high-rate input). */
  coalesced_pointer_events: boolean;
  gamepad: boolean;
  /**
   * Mic spec §3.4: getUserMedia present AND secure context. Informational only
   * (not a permission probe, doesn't gate anything) — the launch request's `mic`
   * field + server instance setting decide the mic m-line.
   */
  microphone: boolean;
}

/**
 * Shape only; populated by the AS10-10 playback harness. `h264_profile_decoded`
 * is load-bearing: codec acceptance is not proof of hardware decode (AS10-03).
 */
export interface ProfileCertification {
  /** The H.264 profile that actually decoded, e.g. "constrained-baseline". */
  h264_profile_decoded?: string;
  /** Whether the stream decoded at all on this device. */
  decode_pass?: boolean;
  /** Whether presentation (display) met the profile's pacing bar. */
  present_pass?: boolean;
  /** Mean decode time per frame (ms). */
  decode_ms?: number;
  /** Observed presentation frame rate. */
  present_fps?: number;
  /** Fraction of frames dropped at presentation. */
  dropped_ratio?: number;
  /** When this certification was measured (RFC3339). */
  measured_at?: string;
}

/** Map of stream-profile id → certification result. Empty until AS10-10. */
export type ProfileCertifications = Record<string, ProfileCertification>;

function probeBrowser(): BrowserInfo {
  const uaData = (navigator as Navigator & { userAgentData?: NavigatorUAData }).userAgentData;
  if (uaData && Array.isArray(uaData.brands)) {
    // Skip "Not.A/Brand" GREASE entries.
    const real = uaData.brands.find(
      (b) => b.brand && !/not.?a.?brand/i.test(b.brand),
    );
    if (real) return { name: real.brand, version: real.version };
  }
  const ua = navigator.userAgent || "";
  const m =
    /(Edg|OPR|Chrome|Firefox|Safari)\/([\d.]+)/.exec(ua) ?? null;
  if (m) {
    const name = m[1] === "Edg" ? "Edge" : m[1] === "OPR" ? "Opera" : m[1];
    return { name, version: m[2] };
  }
  return { name: "unknown", version: "" };
}

function probePlatform(): string {
  const uaData = (navigator as Navigator & { userAgentData?: NavigatorUAData }).userAgentData;
  if (uaData && typeof uaData.platform === "string" && uaData.platform) {
    return uaData.platform;
  }
  return navigator.platform || "unknown";
}

function displayGeometry(): DisplayInfo {
  return { width: screen.width, height: screen.height, device_pixel_ratio: window.devicePixelRatio || 1 };
}

async function probeDisplay(): Promise<DisplayInfo> {
  const info = displayGeometry();
  const hz = displayRefreshToReport(await sampleRefreshHz(), probeBrowser().name);
  if (hz != null) info.refresh_hz = hz;
  return info;
}

/** Around 60 Hz, in a browser that holds requestAnimationFrame there. */
const RAF_CAP_HZ = 60;
const RAF_CAP_TOLERANCE_HZ = 5;

/**
 * What the probe may say about the display. Safari, and the iOS browsers that
 * report as Safari (they are WebKit), hold rAF near 60 Hz even on a 120 Hz
 * screen, so a ~60 measured there is the browser's cap, not the display's rate (#632). Reporting it makes the control
 * plane read a ProMotion screen as "slower than this frame rate"; leaving it out
 * says "unknown", which is true. A real 60 Hz Safari screen is unknown too: the
 * two cannot be told apart from here, and the control plane treats a Safari
 * screen with no rate as high-refresh (control-api.md amendment 34).
 */
export function displayRefreshToReport(measuredHz: number | null, browserName: string): number | null {
  if (measuredHz == null) return null;
  if (browserName === "Safari" && Math.abs(measuredHz - RAF_CAP_HZ) <= RAF_CAP_TOLERANCE_HZ) return null;
  return measuredHz;
}

/** Null when rAF is unavailable or the sample is unusable (e.g. throttled bg tab). */
function sampleRefreshHz(): Promise<number | null> {
  return new Promise((resolve) => {
    if (typeof requestAnimationFrame !== "function") {
      resolve(null);
      return;
    }
    const frames: number[] = [];
    const SAMPLES = 10;
    let count = 0;
    const tick = (t: number) => {
      frames.push(t);
      count++;
      if (count <= SAMPLES) {
        requestAnimationFrame(tick);
        return;
      }
      // Need at least a couple of intervals to estimate.
      if (frames.length < 3) {
        resolve(null);
        return;
      }
      const deltas: number[] = [];
      for (let i = 1; i < frames.length; i++) deltas.push(frames[i] - frames[i - 1]);
      deltas.sort((a, b) => a - b);
      const median = deltas[Math.floor(deltas.length / 2)];
      if (!Number.isFinite(median) || median <= 0) {
        resolve(null);
        return;
      }
      const hz = Math.round(1000 / median);
      // Reject implausible values (a throttled background tab reports very low).
      if (hz < 20 || hz > 480) {
        resolve(null);
        return;
      }
      resolve(hz);
    };
    requestAnimationFrame(tick);
  });
}

export function probeFeatures(): ClientFeatures {
  const rtpReceiverProto =
    typeof RTCRtpReceiver !== "undefined" ? RTCRtpReceiver.prototype : undefined;
  const pointerEventProto =
    typeof PointerEvent !== "undefined" ? PointerEvent.prototype : undefined;
  return {
    jitter_buffer_target: !!rtpReceiverProto && "jitterBufferTarget" in rtpReceiverProto,
    playout_delay_hint: !!rtpReceiverProto && "playoutDelayHint" in rtpReceiverProto,
    // Probed on Element.prototype, NOT `"pointerLockElement" in document` — that
    // document property ships independently of the element method the grab
    // gesture actually calls, so it was never a real proxy for this capability.
    pointer_lock: pointerLockSupported(),
    coalesced_pointer_events: !!pointerEventProto && "getCoalescedEvents" in pointerEventProto,
    gamepad: typeof navigator !== "undefined" && typeof navigator.getGamepads === "function",
    microphone: microphoneSupported(),
  };
}

/** Minimal structural type for the UA-CH navigator.userAgentData API. */
interface NavigatorUAData {
  brands?: Array<{ brand: string; version: string }>;
  platform?: string;
}

/** Payload sent to POST /v1/me/devices (control-api.md). */
export interface DeviceCapabilities {
  client_type: "web";
  /** Amendment 125: the media stack that plays the stream. */
  media_engine: "browser";
  codecs: CodecCapabilities;
  /** Additive; absent on browsers without the MediaCapabilities API (spec §6.1). */
  codecs_detail?: CodecsDetail;
  max_decode_height: number;
  browser: BrowserInfo;
  platform: string;
  display: DisplayInfo;
  features: ClientFeatures;
  /** Keyed by stream-profile id. Shape only (AS10-08); populated by AS10-10. */
  profiles: ProfileCertifications;
  /** Best-effort, not a real throughput test. */
  bandwidth_kbps: number | null;
  rtt_ms: number | null;
  /** Amendment 54. */
  webtransport?: { available: boolean; datagrams: boolean };
  webcodecs?: WebCodecsProbe;
  /** Amendment 55: `available` gates PyroWave. */
  webgpu?: { available: boolean; features: string[] };
  /** Amendment 49: the browser's zone and language, read at launch. */
  timezone?: string;
  language?: string;
}

// ── Native client capability report (AS10-12) ────────────────────────────────
//
// The native client (future; see protocol/native-client.md +
// docs/phase9/native-client-architecture.md) reports an *additive superset* of
// DeviceCapabilities to the SAME POST /v1/me/devices endpoint and JSONB column.
// These interfaces document the native shape for implementers; no web code
// sends them. All native-only fields are optional — absent != false.

export interface NativeOsInfo {
  name: string;
  version: string;
  arch: string;
}

export interface NativeDisplayInfo extends DisplayInfo {
  hdr?: boolean;
  vrr?: boolean;
}

/** Forward-data only — NOT an eligibility gate (flat `codecs` map is). */
export interface CodecDecodeInfo {
  hw: boolean;
  profiles: string[];
  levels: string[];
  max_height: number;
}

export interface NativeDecodeMatrix {
  h264?: CodecDecodeInfo;
  /** Placeholder (CodecFuture in profile.go). */
  hevc?: CodecDecodeInfo;
  /** Placeholder (CodecFuture in profile.go). */
  av1?: CodecDecodeInfo;
}

export interface NativeAudioInfo {
  channels: number;
  sample_rate: number;
  codecs: string[];
}

export interface NativeController {
  type: string;
  rumble: boolean;
  haptics: boolean;
  player: number;
}

export interface NativeInputInfo {
  raw_mouse: boolean;
  keyboard: boolean;
  high_rate_input: boolean;
  controllers: NativeController[];
}

/** Reuses the BrowserMetrics vocabulary (web/src/api/types.ts). Forward-data. */
export interface NativeMetrics {
  decode_ms?: number;
  present_fps?: number;
  /** Judder; the #108 pacing metric. */
  present_interval_sd_ms?: number;
  glass_to_glass_ms_p50?: number;
  /** Both p50 AND p95 matter — the spike residual was a p95 tail, not the median. */
  glass_to_glass_ms_p95?: number;
  interactive_ms_p50?: number;
  jitter_buffer_ms?: number;
  render_path?: string;
}

/** Reuses the AS10-11 ClientHealth vocabulary. */
export interface NativeHealth {
  class: string;
  reason?: string;
}

/** Additive superset of DeviceCapabilities — protocol/native-client.md. */
export interface NativeCapabilities extends Omit<DeviceCapabilities, "client_type" | "media_engine"> {
  client_type: "native" | "web";
  /** Amendment 125: an open lower-case name; absent is unknown. */
  media_engine?: string;
  media_engine_version?: string;
  ice_library?: string;
  ice_library_version?: string;
  report_version?: number;
  client_name?: string;
  client_version?: string;
  os?: NativeOsInfo;
  display: NativeDisplayInfo;
  decode?: NativeDecodeMatrix;
  audio?: NativeAudioInfo;
  input?: NativeInputInfo;
  metrics?: NativeMetrics;
  health?: NativeHealth;
}

/** All measurements are best-effort; null values are valid (JSONB column). */
export async function probeCapabilities(): Promise<DeviceCapabilities> {
  const [h264Decodable, rttMs, bandwidthKbps, display, codecsDetail, webcodecs, webgpu] = await Promise.all([
    probeH264Decodable(),
    withTimeout(probeRttMs(), PROBE_BOUND_MS.rtt + 1_000, null),
    withTimeout(probeBandwidthKbps(), PROBE_BOUND_MS.bandwidth + 1_000, null),
    // requestAnimationFrame never fires in a background tab: geometry without a refresh rate then.
    withTimeout(probeDisplay(), PROBE_BOUND_MS.display, displayGeometry()),
    withTimeout(probeCodecsDetail(), PROBE_BOUND_MS.codecs, {} as CodecsDetail),
    withTimeout<WebCodecsProbe | undefined>(probeWebCodecs(), PROBE_BOUND_MS.codecs, undefined),
    withTimeout<{ available: boolean; features: string[] } | undefined>(probeWebGpu(), PROBE_BOUND_MS.codecs, undefined),
  ]);

  return {
    client_type:       "web",
    media_engine:      "browser",
    // Only the device record carries the verdict: the library still reads the plain list
    // (probeCodecs) and so does not block play on it (#565).
    codecs:            { ...probeCodecs(), h264: h264Decodable },
    codecs_detail:     codecsDetail,
    max_decode_height: probeMaxDecodeHeight(),
    browser:           probeBrowser(),
    platform:          probePlatform(),
    display,
    features:          probeFeatures(),
    profiles:          {}, // populated by the AS10-10 playback harness
    bandwidth_kbps:    bandwidthKbps,
    rtt_ms:            rttMs,
    webtransport:      probeWebTransport(),
    webcodecs,
    webgpu,
    ...probeRegion(),
  };
}
