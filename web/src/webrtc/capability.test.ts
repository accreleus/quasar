// AS10-08 — unit tests for the client certification builder and feature
// detection. jsdom provides navigator/document/RTCRtpReceiver shims; we mock the
// pieces feature detection reads. Network probes (rtt/bandwidth) are mocked to
// no-ops so probeCapabilities stays pure.

import { afterEach, describe, expect, it, vi } from "vitest";
import {
  deviceProbeIsFresh,
  displayRefreshToReport,
  markDeviceProbePosted,
  probeCapabilities,
  probeRegion,
  probeWebTransport,
  probeWebCodecs,
  probeFeatures,
  type DeviceCapabilities,
  type NativeCapabilities,
} from "./capability";

afterEach(() => {
  // `restoreAllMocks` only restores `vi.spyOn` spies since vitest 3; clear call
  // history too, or a plain `vi.fn()`'s counters survive into the next test.
  vi.clearAllMocks();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
  // A per-test userAgent override must not reach the next test (#632).
  delete (navigator as unknown as { userAgent?: unknown }).userAgent;
  // Remove any navigator props defined per-test (jsdom lacks getGamepads).
  delete (navigator as unknown as { getGamepads?: unknown }).getGamepads;
  // Multi-codec spec §6.1: jsdom lacks mediaCapabilities; remove the per-test stub
  // so a test that doesn't define it never sees a prior test's leftover mock.
  delete (navigator as unknown as { mediaCapabilities?: unknown }).mediaCapabilities;
});

describe("probeFeatures", () => {
  it("detects supported playout/input features as true", () => {
    // jsdom may not define RTCRtpReceiver/PointerEvent — stub them with the
    // detected members present.
    vi.stubGlobal("RTCRtpReceiver", function () {} as unknown);
    (globalThis as unknown as { RTCRtpReceiver: { prototype: object } }).RTCRtpReceiver.prototype = {
      jitterBufferTarget: null,
      playoutDelayHint: null,
    };
    vi.stubGlobal("PointerEvent", function () {} as unknown);
    (globalThis as unknown as { PointerEvent: { prototype: object } }).PointerEvent.prototype = {
      getCoalescedEvents() {},
    };
    // jsdom's navigator has no getGamepads — define it so detection sees it.
    Object.defineProperty(navigator, "getGamepads", {
      value: () => [],
      configurable: true,
    });

    const f = probeFeatures();
    expect(f.jitter_buffer_target).toBe(true);
    expect(f.playout_delay_hint).toBe(true);
    expect(f.coalesced_pointer_events).toBe(true);
    expect(f.gamepad).toBe(true);
    // jsdom's document always has pointerLockElement defined.
    expect(typeof f.pointer_lock).toBe("boolean");
  });

  it("reports false for unsupported features (empty prototypes)", () => {
    vi.stubGlobal("RTCRtpReceiver", function () {} as unknown);
    (globalThis as unknown as { RTCRtpReceiver: { prototype: object } }).RTCRtpReceiver.prototype = {};
    vi.stubGlobal("PointerEvent", function () {} as unknown);
    (globalThis as unknown as { PointerEvent: { prototype: object } }).PointerEvent.prototype = {};

    const f = probeFeatures();
    expect(f.jitter_buffer_target).toBe(false);
    expect(f.playout_delay_hint).toBe(false);
    expect(f.coalesced_pointer_events).toBe(false);
  });
});

// #632 — Safari holds requestAnimationFrame near 60 Hz on every screen, so a ~60
// there is its cap, not the display's rate.
describe("displayRefreshToReport", () => {
  it("leaves out a ~60 measured in Safari (the rAF cap, rate unknown)", () => {
    for (const hz of [55, 59, 60, 61, 65]) expect(displayRefreshToReport(hz, "Safari")).toBeNull();
  });

  it("still reports a Safari rate that is not near the cap", () => {
    expect(displayRefreshToReport(120, "Safari")).toBe(120);
    expect(displayRefreshToReport(48, "Safari")).toBe(48);
    expect(displayRefreshToReport(66, "Safari")).toBe(66);
  });

  it("reports a real 60 Hz in every other browser: Chrome and Firefox read the display", () => {
    for (const name of ["Chrome", "Edge", "Firefox", "Opera"]) {
      expect(displayRefreshToReport(60, name)).toBe(60);
    }
    expect(displayRefreshToReport(120, "Firefox")).toBe(120);
  });

  it("keeps an unusable sample unknown", () => {
    expect(displayRefreshToReport(null, "Safari")).toBeNull();
    expect(displayRefreshToReport(null, "Chrome")).toBeNull();
  });
});

describe("probeCapabilities", () => {
  // Stub the network probes (fetch) and rAF so the builder runs deterministically.
  function stubEnv(opts: { uaData?: unknown } = {}) {
    // fetch: HEAD warmups + bandwidth GET — return a tiny ok response.
    vi.stubGlobal(
      "fetch",
      vi.fn(async () => ({
        ok: true,
        async arrayBuffer() {
          return new ArrayBuffer(0);
        },
      })) as unknown as typeof fetch,
    );
    // requestAnimationFrame: drive enough ticks to estimate ~60Hz.
    let t = 0;
    vi.stubGlobal(
      "requestAnimationFrame",
      ((cb: FrameRequestCallback) => {
        t += 16.67;
        setTimeout(() => cb(t), 0);
        return 1;
      }) as unknown as typeof requestAnimationFrame,
    );
    if ("uaData" in opts) {
      Object.defineProperty(navigator, "userAgentData", {
        value: opts.uaData,
        configurable: true,
      });
    }
  }

  it("builds the extended certification record with the AS10-08 fields", async () => {
    stubEnv({
      uaData: {
        brands: [
          { brand: "Not.A/Brand", version: "99" },
          { brand: "Chromium", version: "126" },
          { brand: "Google Chrome", version: "126" },
        ],
        platform: "macOS",
      },
    });

    const caps: DeviceCapabilities = await probeCapabilities();

    expect(caps.client_type).toBe("web");
    expect(caps.media_engine).toBe("browser");
    expect(caps.codecs).toBeDefined();
    expect(typeof caps.max_decode_height).toBe("number");
    // browser: a real brand chosen (not the GREASE "Not.A/Brand").
    expect(caps.browser.name).not.toMatch(/not.?a.?brand/i);
    expect(caps.browser.version).toBe("126");
    expect(caps.platform).toBe("macOS");
    // display geometry present.
    expect(typeof caps.display.width).toBe("number");
    expect(typeof caps.display.height).toBe("number");
    expect(typeof caps.display.device_pixel_ratio).toBe("number");
    // features object present with boolean members.
    expect(typeof caps.features.gamepad).toBe("boolean");
    // profiles is the empty shape (AS10-08 — AS10-10 fills it).
    expect(caps.profiles).toEqual({});
  });

  // AS10-12: the native report is an additive superset of the web probe. A web
  // DeviceCapabilities must be a valid (minimal) native-family report — this both
  // type-checks the superset relationship and asserts it at runtime (the
  // "web subset is a valid report" invariant, the byte-identical-store gate's
  // client-side mirror).
  it("a web DeviceCapabilities is a valid (minimal) NativeCapabilities", async () => {
    stubEnv({ uaData: { brands: [{ brand: "Chromium", version: "126" }], platform: "macOS" } });
    const web: DeviceCapabilities = await probeCapabilities();

    // Assignable to the native superset with native-only fields added. If the type
    // relationship regressed, this would not compile (tsc -b in CI catches it).
    const native: NativeCapabilities = {
      ...web,
      report_version: 1,
      client_name: "quasar-native-macos",
      client_version: "0.1.0",
      os: { name: "macOS", version: "15.5", arch: "arm64" },
      display: { ...web.display, hdr: true, vrr: true },
      decode: { h264: { hw: true, profiles: ["high"], levels: ["5.1"], max_height: 2160 } },
      audio: { channels: 2, sample_rate: 48000, codecs: ["opus"] },
      input: { raw_mouse: true, keyboard: true, high_rate_input: true, controllers: [] },
      metrics: { glass_to_glass_ms_p50: 45, glass_to_glass_ms_p95: 104, render_path: "webrtcbin+videotoolbox" },
      health: { class: "smooth" },
    };

    // The flat codecs map (the eligibility surface) is carried through unchanged.
    expect(native.codecs).toEqual(web.codecs);
    expect(native.report_version).toBe(1);
    expect(native.metrics?.glass_to_glass_ms_p95).toBe(104);
  });

  // The rAF stub above ticks at ~60 Hz. Same page, two browsers: Chrome's number
  // is the display's, Safari's is its cap and must not reach the control plane.
  it("reports the measured ~60 Hz in Chrome and omits refresh_hz in Safari (#632)", async () => {
    stubEnv({ uaData: undefined });
    Object.defineProperty(navigator, "userAgent", {
      value: "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 Chrome/120.0.0.0 Safari/537.36",
      configurable: true,
    });
    const chrome = await probeCapabilities();
    expect(chrome.display.refresh_hz).toBe(60);

    Object.defineProperty(navigator, "userAgent", {
      value: "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Safari/605.1.15",
      configurable: true,
    });
    const safari = await probeCapabilities();
    expect(safari.browser.name).toBe("Safari");
    expect(safari.display).not.toHaveProperty("refresh_hz");
  });

  // iOS browsers are WebKit and their UA carries Safari/: Chrome on iOS
  // (CriOS) shares Safari's rAF cap, so it must be treated as Safari (#632).
  it("omits refresh_hz for Chrome on iOS, which is WebKit and reports as Safari (#632)", async () => {
    stubEnv({ uaData: undefined });
    Object.defineProperty(navigator, "userAgent", {
      value: "Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) CriOS/130.0.6723.37 Mobile/15E148 Safari/604.1",
      configurable: true,
    });
    const caps = await probeCapabilities();
    expect(caps.browser.name).toBe("Safari");
    expect(caps.display).not.toHaveProperty("refresh_hz");
  });

  it("falls back to UA-string sniffing when UA-CH is absent", async () => {
    stubEnv({ uaData: undefined });
    Object.defineProperty(navigator, "userAgent", {
      value: "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 Chrome/120.0.0.0 Safari/537.36",
      configurable: true,
    });

    const caps = await probeCapabilities();
    expect(caps.browser.name).toBe("Chrome");
    expect(caps.browser.version).toBe("120.0.0.0");
  });

  // Multi-codec spec §6.1: MediaCapabilities decode-quality refinement.
  describe("codecs_detail (MediaCapabilities decodingInfo)", () => {
    it("attaches hevc/av1 decode detail when the API is present", async () => {
      stubEnv();
      Object.defineProperty(navigator, "mediaCapabilities", {
        value: {
          decodingInfo: vi.fn(async (config: { video?: { contentType: string } }) => {
            const isHevc = config.video?.contentType === "video/H265";
            return {
              supported: true,
              smooth: isHevc,
              powerEfficient: !isHevc,
            };
          }),
        },
        configurable: true,
      });

      const caps = await probeCapabilities();
      expect(caps.codecs_detail?.hevc).toEqual({ supported: true, smooth: true, power_efficient: false });
      expect(caps.codecs_detail?.av1).toEqual({ supported: true, smooth: false, power_efficient: true });
    });

    it("is best-effort: absent API yields an empty codecs_detail, never a thrown error", async () => {
      stubEnv();
      // No mediaCapabilities defined at all (the afterEach hook already deletes it,
      // but stubEnv() doesn't touch navigator.userAgentData here, so be explicit).
      const caps = await probeCapabilities();
      expect(caps.codecs_detail).toEqual({});
    });

    it("is best-effort: a throwing decodingInfo yields an empty codecs_detail", async () => {
      stubEnv();
      Object.defineProperty(navigator, "mediaCapabilities", {
        value: { decodingInfo: vi.fn(async () => { throw new Error("boom"); }) },
        configurable: true,
      });

      const caps = await probeCapabilities();
      expect(caps.codecs_detail).toEqual({});
    });
  });
});

describe("probeRegion", () => {
  it("reports the zone and the language as ll-RR", () => {
    vi.spyOn(navigator, "language", "get").mockReturnValue("de");
    const { timezone, language } = probeRegion();
    expect(timezone).toBe(Intl.DateTimeFormat().resolvedOptions().timeZone);
    expect(language).toBe("de-DE");
  });

  it("omits a language it cannot put as ll-RR", () => {
    vi.spyOn(navigator, "language", "get").mockReturnValue("not a tag!");
    expect(probeRegion().language).toBeUndefined();
  });
});

describe("probeWebCodecs (#1043)", () => {
  type Config = { codec: string; codedWidth?: number; codedHeight?: number };
  const stub = (video: (c: Config) => unknown, audio: unknown = { supported: true }) => {
    const seen: Config[] = [];
    const decoder = (isConfigSupported: unknown) => Object.assign(function Decoder() {}, { isConfigSupported });
    vi.stubGlobal("VideoDecoder", decoder((c: Config) => (seen.push(c), video(c))));
    vi.stubGlobal("AudioDecoder", decoder(async () => audio));
    vi.stubGlobal("AudioEncoder", decoder(async () => audio));
    return seen;
  };
  const all = { h264: true, hevc: true, av1: true, opus_decode: true, opus_encode: true };

  it("reports every codec the browser proves, with the strings and sizes the client uses", async () => {
    const seen = stub(async () => ({ supported: true }));
    expect(await probeWebCodecs()).toEqual(all);
    expect(seen.map((c) => `${c.codec} ${c.codedWidth}x${c.codedHeight}`).sort()).toEqual([
      "av01.0.13M.08 1920x1080",
      "av01.0.13M.08 3840x2160",
      "avc1.42e01f 1920x1080",
      "hvc1.1.6.L153.B0 1920x1080",
      "hvc1.1.6.L153.B0 3840x2160",
    ]);
  });

  it("reports a codec the browser refuses as false, and leaves the others", async () => {
    stub(async (c) => ({ supported: !c.codec.startsWith("hvc1") }));
    expect(await probeWebCodecs()).toEqual({ ...all, hevc: false });
  });

  it("needs every size: a device that decodes AV1 at 1080p but not 4K stays false", async () => {
    stub(async (c) => ({ supported: !(c.codec.startsWith("av01") && c.codedHeight === 2160) }));
    expect(await probeWebCodecs()).toEqual({ ...all, av1: false });
  });

  it("reads a rejected or thrown probe as false, never an error", async () => {
    stub((c) => {
      if (c.codec.startsWith("hvc1")) return Promise.reject(new Error("NotSupportedError"));
      if (c.codec.startsWith("av01")) throw new TypeError("bad config");
      return Promise.resolve({ supported: true });
    });
    expect(await probeWebCodecs()).toEqual({ ...all, hevc: false, av1: false });
  });

  it("reports nothing where WebCodecs does not exist", async () => {
    vi.stubGlobal("VideoDecoder", undefined);
    vi.stubGlobal("AudioDecoder", undefined);
    vi.stubGlobal("AudioEncoder", undefined);
    expect(await probeWebCodecs()).toEqual({ h264: false, hevc: false, av1: false, opus_decode: false, opus_encode: false });
  });

  it("does not take a missing 'supported' for true", async () => {
    stub(async () => ({}), {});
    expect(await probeWebCodecs()).toEqual({ h264: false, hevc: false, av1: false, opus_decode: false, opus_encode: false });
  });
});

describe("device capability post freshness", () => {
  const DAY = 24 * 60 * 60 * 1000;

  it("is stale with nothing recorded", () => {
    localStorage.clear();
    expect(deviceProbeIsFresh("u1", true, false)).toBe(false);
  });

  it("stays fresh for a day and goes stale after it", () => {
    localStorage.clear();
    markDeviceProbePosted("u1", true, false, 1_000_000);
    expect(deviceProbeIsFresh("u1", true, false, 1_000_000)).toBe(true);
    expect(deviceProbeIsFresh("u1", true, false, 1_000_000 + DAY - 1)).toBe(true);
    expect(deviceProbeIsFresh("u1", true, false, 1_000_000 + DAY)).toBe(false);
  });

  it("is stale once the H.264 verdict differs from the posted one, and for a stamp without one (#688)", () => {
    localStorage.clear();
    markDeviceProbePosted("u1", false, false, 1_000_000);
    expect(deviceProbeIsFresh("u1", false, false, 1_000_000)).toBe(true);
    expect(deviceProbeIsFresh("u1", true, false, 1_000_000)).toBe(false);
    localStorage.setItem("quasar_device_posted_v2", JSON.stringify({ user: "u1", at: 1_000_000 }));
    expect(deviceProbeIsFresh("u1", true, false, 1_000_000)).toBe(false);
  });

  it("ignores a stamp under the previous key, so a browser posts once for the new webcodecs keys (#1043)", () => {
    localStorage.clear();
    markDeviceProbePosted("u1", true, false, 1_000_000);
    const [key] = Object.keys(localStorage);
    const stamp = localStorage.getItem(key)!;
    localStorage.clear();
    localStorage.setItem("quasar_device_posted_v4", stamp);
    expect(deviceProbeIsFresh("u1", true, false, 1_000_000)).toBe(false);
  });

  it("is per user, so a second account on the browser still posts", () => {
    localStorage.clear();
    markDeviceProbePosted("u1", true, false, 1_000_000);
    expect(deviceProbeIsFresh("u2", true, false, 1_000_000)).toBe(false);
  });

  it("treats unreadable storage as stale rather than throwing", () => {
    localStorage.setItem("quasar_device_posted_v2", "not json");
    expect(deviceProbeIsFresh("u1", true, false)).toBe(false);
  });

  it("is stale once the browser's zone or language differs from the posted one (amendment 49)", () => {
    localStorage.clear();
    markDeviceProbePosted("u1", true, false, 1_000_000);
    expect(deviceProbeIsFresh("u1", true, false, 1_000_000)).toBe(true);
    const real = Intl.DateTimeFormat;
    vi.spyOn(Intl, "DateTimeFormat").mockImplementation(
      () => ({ resolvedOptions: () => ({ ...real().resolvedOptions(), timeZone: "Pacific/Chatham" }) }) as Intl.DateTimeFormat,
    );
    expect(deviceProbeIsFresh("u1", true, false, 1_000_000)).toBe(false);
  });

  it("ignores a stamp posted before the WebCodecs and WebGPU keys, so those devices post again (A11)", () => {
    localStorage.clear();
    // Exactly what v3 stored for this browser: only the key differs from a current stamp.
    markDeviceProbePosted("u1", true, false, 1_000_000);
    const [[key, stamp]] = Object.entries(localStorage);
    localStorage.clear();
    localStorage.setItem(key.replace("_v5", "_v3"), stamp);
    expect(deviceProbeIsFresh("u1", true, false, 1_000_000)).toBe(false);
  });

  it("ignores a stamp from before the Safari refresh change, so that probe is posted again (#632)", () => {
    localStorage.clear();
    localStorage.setItem("quasar_device_posted", JSON.stringify({ user: "u1", at: 1_000_000 }));
    expect(deviceProbeIsFresh("u1", true, false, 1_000_000)).toBe(false);
  });
});

describe("probeWebCodecs (amendment 54)", () => {
  it("proves each codec with isConfigSupported and reports false for what the browser lacks", async () => {
    const ctor = (isConfigSupported: unknown) => Object.assign(function () {}, { isConfigSupported });
    vi.stubGlobal("VideoDecoder", ctor(async ({ codec }: { codec: string }) => ({ supported: !codec.startsWith("av01") })));
    vi.stubGlobal("AudioDecoder", ctor(async () => ({ supported: true })));
    // no AudioEncoder in this browser
    expect(await probeWebCodecs()).toEqual({ h264: true, hevc: true, av1: false, opus_decode: true, opus_encode: false });
  });

  it("reports false for every key in a browser with no WebCodecs, and a throwing check", async () => {
    vi.stubGlobal("VideoDecoder", Object.assign(function () {}, { isConfigSupported: () => Promise.reject(new Error("x")) }));
    expect(await probeWebCodecs()).toEqual({ h264: false, hevc: false, av1: false, opus_decode: false, opus_encode: false });
  });
});

describe("probeCapabilities on a link or browser where a step hangs", () => {
  afterEach(() => vi.useRealTimers());

  it("resolves within the bounds, with the hung steps unknown", async () => {
    vi.useFakeTimers();
    vi.stubGlobal("fetch", () => new Promise(() => {}));
    vi.stubGlobal("requestAnimationFrame", () => 0); // a background tab never draws a frame
    vi.stubGlobal("navigator", { ...navigator, gpu: { requestAdapter: () => new Promise(() => {}) } });
    vi.stubGlobal("VideoDecoder", Object.assign(function () {}, { isConfigSupported: () => new Promise(() => {}) }));
    const done = vi.fn();
    const result = probeCapabilities().then((c) => (done(), c));
    await vi.advanceTimersByTimeAsync(9_500);
    expect(done).toHaveBeenCalled();
    const caps = await result;
    expect(caps.rtt_ms).toBeNull();
    expect(caps.bandwidth_kbps).toBeNull();
    expect(caps.webcodecs).toBeUndefined();
    // probeWebGpu bounds requestAdapter itself (1.5 s): a hang reads as not available (#1189).
    expect(caps.webgpu).toEqual({ available: false, features: [] });
    expect(caps.display.refresh_hz).toBeUndefined();
    expect(caps.display.width).toBe(screen.width);
  });
});

describe("probeWebTransport (#1412)", () => {
  it("reports datagrams false for a browser whose WebTransport has no datagram API", () => {
    // Some iOS builds ship WebTransport without `datagrams` (WebKit bug 322201): the plan must
    // put that browser on WebRTC from the start rather than onto a transport it cannot use.
    vi.stubGlobal("WebTransport", function WebTransport() {} as unknown);
    expect(probeWebTransport()).toEqual({ available: true, datagrams: false });
  });

  it("reports datagrams true where the datagram API is there", () => {
    const ctor = function WebTransport() {} as unknown as { prototype: object };
    ctor.prototype = { datagrams: null };
    vi.stubGlobal("WebTransport", ctor);
    expect(probeWebTransport()).toEqual({ available: true, datagrams: true });
  });

  it("reports unavailable, and no datagrams, in a browser with no WebTransport at all", () => {
    vi.stubGlobal("WebTransport", undefined);
    expect(probeWebTransport()).toEqual({ available: false, datagrams: false });
  });
});
