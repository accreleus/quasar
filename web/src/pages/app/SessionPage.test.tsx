// #484 §3.2 — the app-boot loader gate.
//
// SessionPage owns a lot (WebRTC, telemetry, quick-switch, mic, the drawer…):
// this test mocks every side channel down to what's needed to drive the
// loader-reveal state machine through fetch-driven `state_detail` polling,
// and stubs the heavy child components (SessionSwapController and the HUD —
// neither is what's under test here).
// SessionLoader itself is the REAL component: assertions read its actual
// `.sl-root` presence, the same DOM contract the design doc's devbox PASS
// criteria (§3.5) check on a live stack.
//
// Covers the four cases design §3.2 calls out:
//   1. loader stays mounted after channelOpen while detail is "app booting"
//   2. unmounts on "app presented"
//   3. unmounts on the reveal-cap timer (fail-open rule 2)
//   4. unmounts immediately when running arrives with no "app booting" at
//      all (fail-open rule 1 — an older agent, or no app container)

import { act, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { MemoryRouter, Route, Routes, useLocation, useNavigate } from "react-router-dom";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import * as sessionRuntime from "./sessionRuntime";
import { SessionPage, parseTierSize } from "./SessionPage";
import { ApiError } from "../../api/client";
import { FrameRecordings } from "../../frames/frameRecorder";
import { ToastProvider } from "../../components/Toast";
import { ThemeProvider } from "../../settings/ThemeContext";

const getSession = vi.fn();
const stopSession = vi.fn();
const mintSignalingToken = vi.fn();
const mintTransportToken = vi.fn();
const updateSessionDisplay = vi.fn();
const listApps = vi.fn();
vi.mock("../../api/library", () => ({
  getSession: (...a: unknown[]) => getSession(...a),
  listApps: (...a: unknown[]) => listApps(...a),
  stopSession: (...a: unknown[]) => stopSession(...a),
  mintSignalingToken: (...a: unknown[]) => mintSignalingToken(...a),
  mintTransportToken: (...a: unknown[]) => mintTransportToken(...a),
  updateSessionDisplay: (...a: unknown[]) => updateSessionDisplay(...a),
}));

vi.mock("../../auth/context", () => ({
  useAuth: () => ({ token: "t" }),
}));

vi.mock("../../input/capture", () => ({
  setupCapture: () => ({
    cleanup: () => {},
    getMetrics: () => ({
      pointerLocked: false,
      coalescedSupported: true,
      inputMsgPerSec: 0,
      coalescedSamplesPerSec: 0,
      channelBufferedAmount: 0,
      backpressureDetected: false,
      gamepadCount: 0,
      pads: [],
      gamepadSendPerSec: 0,
      mmSentPerSec: 0,
      inputTrace: false,
    }),
    syncKeyboardLock: () => {},
    engage: () => Promise.resolve({ mode: "pointer-lock" }),
    release: () => {},
  }),
  keyboardLockSupported: () => false,
  // A desktop-shaped default: this suite exercises the display/resolution
  // controls, not the capture modality. The touch and no-Pointer-Lock paths
  // have their own coverage in capture.touch.test.ts / capture.test.ts.
  pointerLockSupported: () => true,
  touchLookSupported: () => false,
}));

vi.mock("../../webrtc/mic", () => ({
  MicCapture: class {
    stop() {}
    start() {
      return Promise.resolve({} as MediaStreamTrack);
    }
    onEnded: (() => void) | null = null;
  },
  MicCaptureError: class extends Error {
    detail = { title: "", message: "" };
  },
}));

// Only the measurement loops are stubbed; EMPTY_SNAPSHOT and the rest stay
// real, because the HUD's readouts import them.
vi.mock("../../webrtc/telemetry", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../webrtc/telemetry")>();
  return {
    ...actual,
    SessionTelemetry: class {
      onUpdate() {}
      start() {}
      stop() {}
      setDecodeFailed() {}
    },
  };
});

vi.mock("../../webrtc/traceEvents", () => ({
  TraceEventEmitter: class {
    start() {}
    stop() {}
    emitPlayoutChanged() {}
    emitWebRtcStateChanged() {}
    emitFreezeDetected() {}
    emitTransportFallback(reason: string) {
      emitTransportFallback(reason);
    }
  },
}));
const emitTransportFallback = vi.fn();

let lastWtFrames: unknown;
/** The WebTransport runtime's callbacks, so a test plays its verdict without a QUIC connection. */
let lastWtCallbacks: { onFallback(reason: string, cause: string): void } | null = null;
/** Optional hook invoked synchronously from `runtime.start()`, before observer state re-renders. */
let onWtStart: ((cb: { onFallback(reason: string, cause: string): void }) => void) | null = null;
vi.mock("./webTransportRuntime", async () => {
  const { IDLE_SNAPSHOT } = await import("./sessionRuntime");
  return {
    createWebTransportRuntime: (cfg: { frames?: unknown; callbacks: { onFallback(reason: string, cause: string): void } }) => {
      lastWtFrames = cfg.frames;
      lastWtCallbacks = cfg.callbacks;
      return {
        getSnapshot: () => IDLE_SNAPSHOT,
        subscribe: () => () => {},
        start() {
          onWtStart?.(cfg.callbacks);
        },
        destroy() {},
        engage: () => null,
        release() {},
        syncKeyboardLock() {},
        setMouse() {},
        setVirtualPad() {},
        isCaptured: () => false,
        cancelRecovery() {},
        noteSessionEnded() {},
        hasMicSlot: () => false,
        attachMicTrack: () => Promise.resolve(),
        detachMicTrack: () => Promise.resolve(),
        registerTelemetry: () => () => {},
        summary: () => ({ elapsedMs: 0, fps: [], latency: [] }),
        releaseAudio() {},
        holdAudio() {},
      };
    },
  };
});

/** Captured from the last QuasarSession constructor call so tests can flip
 *  channelOpen by hand — exactly the ondatachannel/onopen path SessionPage
 *  itself drives, without a real RTCPeerConnection. */
let lastOnChannel: ((ch: { readyState: string; onclose: (() => void) | null }) => void) | null = null;
/** The runtime's recovery sink, same capture: a test plays the transport's
 *  verdict (e.g. the 4404 close) without a WebSocket. */
let lastOnRecovery: ((state: Record<string, unknown>) => void) | null = null;
/** The last transport, so a test can hand the runtime an audio track. */
let lastTransport: { onAudioTrack: unknown } | null = null;
vi.mock("../../webrtc/session", () => ({
  QuasarSession: class {
    videoReceiver = null;
    onWebRtcStateChange: unknown;
    onAudioTrack: unknown;
    constructor(
      _url: string,
      _token: string,
      _onTrack: unknown,
      _onStatus: unknown,
      onChannel: (ch: { readyState: string; onclose: (() => void) | null }) => void,
      _initialPlayoutMs?: number,
      onRecoveryState?: (state: Record<string, unknown>) => void,
    ) {
      lastOnChannel = onChannel;
      lastOnRecovery = onRecoveryState ?? null;
      lastTransport = this;
    }
    close() {}
    // As QuasarSession does: abandoning the reconnect terminalises recovery.
    signalingUnrecoverable(message: string) {
      lastOnRecovery?.({ phase: "failed", attempt: 0, maxAttempts: 3, message });
    }
    getStats() {
      return Promise.resolve({});
    }
    hasAbsCaptureTimeExtension() {
      return false;
    }
    hasMicSlot() {
      return false;
    }
    detachMicTrack() {
      return Promise.resolve();
    }
    recoverMediaPath() {}
    mediaPathFlowing() {}
  },
}));

/** The page's callback for the swap screen going up or down, so a test can play the controller. */
let lastScreenChange: ((up: boolean) => void) | undefined;
/** The page's callback for the swap starting, so a test can drive the swap-start hook. */
let lastOnSwapStart: (() => void) | undefined;
let lastCurrentApp: { id?: string; name: string } | undefined;
let lastOnCommitted: ((appId: string, appName: string) => void) | undefined;
vi.mock("./SessionSwapController", () => ({
  SessionSwapController: ({
    children,
    onScreenChange,
    onSwapStart,
    currentApp,
    onCommitted,
  }: {
    children: (p: { quickSwitch: null; swappingTo: null }) => React.ReactNode;
    onScreenChange?: (up: boolean) => void;
    onSwapStart?: () => void;
    currentApp: { id?: string; name: string };
    onCommitted: (appId: string, appName: string) => void;
  }) => {
    lastOnCommitted = onCommitted;
    lastScreenChange = onScreenChange;
    lastOnSwapStart = onSwapStart;
    lastCurrentApp = currentApp;
    return children({ quickSwitch: null, swappingTo: null });
  },
}));
// Captures the HUD's props so the display-PATCH debounce/revert can be driven
// through the real handlers without rendering the HUD (its own rendering is
// covered in hud/Hud.test.tsx). The strip and the drawer were two components
// with two prop sets; they are one now, so `lastStripProps` is the same object
// with the bar's badge input under the name the badge assertions use.
let lastStripProps: Record<string, unknown> | null = null;
let lastDrawerProps: Record<string, unknown> | null = null;
vi.mock("./hud/Hud", async () => {
  const { forwardRef } = await import("react");
  return {
    Hud: forwardRef((p: Record<string, unknown>, _ref: unknown) => {
      lastDrawerProps = p;
      lastStripProps = { ...p, externalSize: p.badgeExternalSize };
      return null;
    }),
  };
});

/** Returns the channel so a test can end it (`ch.onclose?.()`). */
function openChannel() {
  const ch: { readyState: string; onclose: (() => void) | null } = { readyState: "open", onclose: null };
  lastOnChannel?.(ch);
  return ch;
}

function makeSession(overrides: Record<string, unknown> = {}) {
  return {
    id: "s1",
    app_id: "a1",
    state: "starting",
    state_detail: null,
    error_message: null,
    failure_code: null,
    app_log_tail: null,
    started_at: null,
    // Required by the contract and the authoritative source for the display
    // controls' ceiling — deliberately DIFFERENT from the router-state tier
    // (1920×1080) so a test can tell which one the page actually read.
    stream: { width: 2560, height: 1440, fps: 60, bitrate_kbps: 20000 },
    health_state: undefined,
    health_reason: undefined,
    ...overrides,
  };
}

let currentSession: Record<string, unknown> = makeSession();

/** Where handleStop lands. The post-session summary travels in router state,
 *  so this is the only place a test can read what the page actually reported. */
function SummaryProbe() {
  const state = useLocation().state as { sessionSummary?: unknown } | null;
  return <pre data-testid="summary">{JSON.stringify(state?.sessionSummary ?? null)}</pre>;
}

function renderPage(extra: Record<string, unknown> = {}) {
  return render(
    <MemoryRouter
      initialEntries={[
        {
          pathname: "/app/session/s1",
          state: {
            signalingUrl: "wss://host/v1/signal",
            signalingToken: "tok",
            appName: "Portal 2",
            appId: "a1",
            tier: "1920×1080@60",
            ...extra,
          },
        },
      ]}
    >
      <ThemeProvider>
        <ToastProvider>
          <Routes>
            <Route path="/app/session/:id" element={<SessionPage />} />
            <Route path="/app" element={<SummaryProbe />} />
          </Routes>
        </ToastProvider>
      </ThemeProvider>
    </MemoryRouter>,
  );
}

beforeEach(() => {
  // `restoreAllMocks` (afterEach) only restores `vi.spyOn` spies since vitest 3;
  // the module doubles above are plain `vi.fn()`s, so their call history now
  // survives into the next test unless it is cleared here. The PATCH-count
  // assertions below are per-test counts and read as cumulative without this.
  vi.clearAllMocks();
  sessionStorage.clear();
  lastOnChannel = null;
  lastOnRecovery = null;
  lastTransport = null;
  lastWtCallbacks = null;
  lastWtFrames = undefined;
  onWtStart = null;
  mintTransportToken.mockRejectedValue(
    new ApiError(409, "transport_unavailable", "the session's transport is webrtc"),
  );
  lastDrawerProps = null;
  lastStripProps = null;
  lastCurrentApp = undefined;
  listApps.mockResolvedValue({
    items: [
      { id: "a1", name: "Portal 2" },
      { id: "a2", name: "Desktop" },
    ],
  });
  updateSessionDisplay.mockResolvedValue({ session: makeSession({ state: "running" }) });
  currentSession = makeSession();
  getSession.mockImplementation(async () => ({ session: currentSession }));
  stopSession.mockResolvedValue(undefined);
  mintSignalingToken.mockResolvedValue({ signaling: { url: "wss://x", token: "y" } });
  vi.useFakeTimers({ shouldAdvanceTime: true });
});

afterEach(() => {
  vi.useRealTimers();
  vi.restoreAllMocks();
});

describe("SessionPage — display updates (render resolution + interface size)", () => {
  /** Renders, settles the pollers, and returns the drawer's captured props. */
  async function mountAndSettle() {
    currentSession = makeSession({ state: "running", state_detail: "app presented" });
    renderPage();
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1_000);
    });
    return () => lastDrawerProps as Record<string, unknown>;
  }

  type Size = { w: number; h: number };
  const drawer = <T,>(props: Record<string, unknown>, key: string) => props[key] as T;

  it("takes the stream size from the session poll, not the tier string", async () => {
    // Fixture stream is 2560×1440; the router-state tier says 1920×1080. The
    // poll wins — `session.stream` is the contract's truth for a running
    // session, the tier is a launch-time display string.
    const props = await mountAndSettle();
    expect(drawer<Size>(props(), "streamSize")).toEqual({ w: 2560, h: 1440 });
    // Null render size = "match the stream" (the session default), scale 1.
    expect(drawer<Size | null>(props(), "renderSize")).toBeNull();
    expect(drawer<number>(props(), "uiScale")).toBe(1);
  });

  it("seeds the stream size from the tier before the first poll answers", async () => {
    // The poll is authoritative but not instant. Until it answers, the
    // launch-time tier keeps the controls usable rather than hidden.
    getSession.mockImplementation(() => new Promise(() => {})); // never resolves
    currentSession = makeSession({ state: "running", state_detail: "app presented" });
    renderPage();
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1_000);
    });
    expect(drawer<Size>(lastDrawerProps as Record<string, unknown>, "streamSize")).toEqual({
      w: 1920,
      h: 1080,
    });
  });

  it("still yields a stream size when the session carries no tier at all", async () => {
    // A resumed / deep-linked session: no router state tier, so the tier parse
    // gives null and the poll is the ONLY source. This is the case the rows
    // used to hide for.
    expect(parseTierSize(undefined)).toBeNull();
    const props = await mountAndSettle();
    expect(drawer<Size>(props(), "streamSize")).toEqual({ w: 2560, h: 1440 });
  });

  it("keeps the health banner and timer working if a poll body lacks stream", async () => {
    // The whole poll tick sits in a best-effort catch: an absent `stream` must
    // skip only this one read, not take started_at down with it.
    const started = new Date().toISOString();
    const noStream = makeSession({ state: "running", started_at: started });
    delete (noStream as Record<string, unknown>).stream;
    currentSession = noStream;
    renderPage();
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1_000);
    });
    const props = lastDrawerProps as Record<string, unknown>;
    expect(drawer<string | null>(props, "startedAt")).toBe(started);
    // Falls back to the tier seed rather than crashing or blanking.
    expect(drawer<Size>(props, "streamSize")).toEqual({ w: 1920, h: 1080 });
  });

  it("debounces the PATCH — nothing is sent before the window closes", async () => {
    const props = await mountAndSettle();
    act(() => {
      drawer<(v: Size) => void>(props(), "onRenderSizeChange")({ w: 1280, h: 720 });
    });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(200);
    });
    expect(updateSessionDisplay).not.toHaveBeenCalled();
    await act(async () => {
      await vi.advanceTimersByTimeAsync(200);
    });
    expect(updateSessionDisplay).toHaveBeenCalledTimes(1);
  });

  it("sends BOTH dims together (the contract is both-or-neither)", async () => {
    const props = await mountAndSettle();
    act(() => {
      drawer<(v: Size) => void>(props(), "onRenderSizeChange")({ w: 1280, h: 720 });
    });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(400);
    });
    expect(updateSessionDisplay).toHaveBeenCalledWith("t", "s1", {
      render_width: 1280,
      render_height: 720,
    });
  });

  it("coalesces a resolution and a scale change inside the window into one PATCH", async () => {
    const props = await mountAndSettle();
    act(() => {
      drawer<(v: Size) => void>(props(), "onRenderSizeChange")({ w: 1280, h: 720 });
      drawer<(v: number) => void>(props(), "onUiScaleChange")(1.5);
    });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(400);
    });
    expect(updateSessionDisplay).toHaveBeenCalledTimes(1);
    expect(updateSessionDisplay).toHaveBeenCalledWith("t", "s1", {
      render_width: 1280,
      render_height: 720,
      ui_scale: 1.5,
    });
  });

  it("sends ui_scale alone when only the scale moved", async () => {
    const props = await mountAndSettle();
    act(() => {
      drawer<(v: number) => void>(props(), "onUiScaleChange")(2);
    });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(400);
    });
    expect(updateSessionDisplay).toHaveBeenCalledWith("t", "s1", { ui_scale: 2 });
  });

  it("keeps the new value once the server acks it", async () => {
    const props = await mountAndSettle();
    act(() => {
      drawer<(v: Size) => void>(props(), "onRenderSizeChange")({ w: 1280, h: 720 });
    });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(400);
    });
    expect(drawer<Size>(props(), "renderSize")).toEqual({ w: 1280, h: 720 });
    expect(drawer<boolean>(props(), "displayBusy")).toBe(false);
  });

  it("reverts to the last-acked value when the host rejects the change", async () => {
    const props = await mountAndSettle();
    // Ack one change first, so the revert target is a real previous value
    // rather than the initial default.
    act(() => {
      drawer<(v: Size) => void>(props(), "onRenderSizeChange")({ w: 1600, h: 900 });
    });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(400);
    });
    expect(drawer<Size>(props(), "renderSize")).toEqual({ w: 1600, h: 900 });

    updateSessionDisplay.mockRejectedValueOnce(
      new ApiError(409, "display_update_rejected", "host refused"),
    );
    act(() => {
      drawer<(v: Size) => void>(props(), "onRenderSizeChange")({ w: 960, h: 540 });
    });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(400);
    });
    expect(drawer<Size>(props(), "renderSize")).toEqual({ w: 1600, h: 900 });
  });

  it("reverts the scale to 1 when the very first change is rejected", async () => {
    const props = await mountAndSettle();
    updateSessionDisplay.mockRejectedValueOnce(
      new ApiError(400, "validation_failed", "out of range"),
    );
    act(() => {
      drawer<(v: number) => void>(props(), "onUiScaleChange")(3);
    });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(400);
    });
    expect(drawer<number>(props(), "uiScale")).toBe(1);
    expect(drawer<boolean>(props(), "displayBusy")).toBe(false);
    // The render row is untouched by a scale rejection's revert: null is still
    // "match the stream", which is what it was.
    expect(drawer<Size | null>(props(), "renderSize")).toBeNull();
  });

  it("keeps at most one PATCH in flight, and does not lose the deferred change", async () => {
    const props = await mountAndSettle();
    // First request hangs, so the second change lands while it is in flight.
    let release: (v: unknown) => void = () => {};
    updateSessionDisplay.mockImplementationOnce(
      () => new Promise((res) => { release = res; }),
    );
    act(() => {
      drawer<(v: number) => void>(props(), "onUiScaleChange")(1.5);
    });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(400);
    });
    expect(updateSessionDisplay).toHaveBeenCalledTimes(1);

    // Queue a second change while the first is still open — it must NOT go out.
    act(() => {
      drawer<(v: number) => void>(props(), "onUiScaleChange")(2);
    });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1_000);
    });
    expect(updateSessionDisplay).toHaveBeenCalledTimes(1);

    // Settle the first; the deferred one goes out after its own window.
    await act(async () => {
      release({ session: currentSession });
      await vi.advanceTimersByTimeAsync(400);
    });
    expect(updateSessionDisplay).toHaveBeenCalledTimes(2);
    expect(updateSessionDisplay).toHaveBeenLastCalledWith("t", "s1", { ui_scale: 2 });
    expect(drawer<number>(props(), "uiScale")).toBe(2);
  });

  it("resyncs displayed state from the acked value on success", async () => {
    const props = await mountAndSettle();
    act(() => {
      drawer<(v: number) => void>(props(), "onUiScaleChange")(1.75);
      drawer<(v: Size) => void>(props(), "onRenderSizeChange")({ w: 1280, h: 720 });
    });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(400);
    });
    // Displayed state IS acked state — no drift possible.
    expect(drawer<number>(props(), "uiScale")).toBe(1.75);
    expect(drawer<Size>(props(), "renderSize")).toEqual({ w: 1280, h: 720 });
  });
});

// Adaptive external resolution (§D6). The stream lever rides the SAME
// debounce / single-in-flight / ack / revert machinery as the render one —
// these cover the parts that are specific to it: the merged body, the
// launch-vs-external split, and the permanent `external_resize_unsupported`
// rejection.
describe("SessionPage — stream (external) resolution", () => {
  type Size = { w: number; h: number };
  const drawer = <T,>(props: Record<string, unknown>, key: string) => props[key] as T;

  async function mountAndSettle(overrides: Record<string, unknown> = {}) {
    currentSession = makeSession({
      state: "running",
      state_detail: "app presented",
      ...overrides,
    });
    const view = renderPage();
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1_000);
    });
    return {
      view,
      props: () => lastDrawerProps as Record<string, unknown>,
      strip: () => lastStripProps as Record<string, unknown>,
    };
  }

  it("starts at the launch size — externalSize is null until something changes", async () => {
    const { props, strip } = await mountAndSettle();
    expect(drawer<Size>(props(), "streamSize")).toEqual({ w: 2560, h: 1440 });
    expect(drawer<Size | null>(props(), "externalSize")).toBeNull();
    // Badge hidden: the strip's tier already states the launch size.
    expect(drawer<Size | null>(strip(), "externalSize")).toBeNull();
  });

  it("sends BOTH stream dims together in one PATCH", async () => {
    const { props } = await mountAndSettle();
    act(() => {
      drawer<(v: Size) => void>(props(), "onStreamSizeChange")({ w: 1280, h: 720 });
    });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(400);
    });
    expect(updateSessionDisplay).toHaveBeenCalledWith("t", "s1", {
      stream_width: 1280,
      stream_height: 720,
    });
  });

  it("coalesces a stream change and a render change into one merged body", async () => {
    const { props } = await mountAndSettle();
    act(() => {
      drawer<(v: Size) => void>(props(), "onStreamSizeChange")({ w: 1280, h: 720 });
      drawer<(v: Size) => void>(props(), "onRenderSizeChange")({ w: 960, h: 540 });
    });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(400);
    });
    expect(updateSessionDisplay).toHaveBeenCalledTimes(1);
    expect(updateSessionDisplay).toHaveBeenCalledWith("t", "s1", {
      stream_width: 1280,
      stream_height: 720,
      render_width: 960,
      render_height: 540,
    });
  });

  it("shows the badge once the acked external size differs from launch", async () => {
    const { props, strip } = await mountAndSettle();
    act(() => {
      drawer<(v: Size) => void>(props(), "onStreamSizeChange")({ w: 1280, h: 720 });
    });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(400);
    });
    expect(drawer<Size | null>(strip(), "externalSize")).toEqual({ w: 1280, h: 720 });
    expect(drawer<boolean>(strip(), "streamAdapting")).toBe(false);
  });

  it("flags 'Adapting…' while the change is in flight, and clears it after", async () => {
    const { props, strip } = await mountAndSettle();
    let release: (v: unknown) => void = () => {};
    updateSessionDisplay.mockImplementationOnce(() => new Promise((res) => { release = res; }));
    act(() => {
      drawer<(v: Size) => void>(props(), "onStreamSizeChange")({ w: 1280, h: 720 });
    });
    expect(drawer<boolean>(strip(), "streamAdapting")).toBe(true);
    // The DRAWER gets the same flag: its row is the only place the state is
    // readable while the drawer's scrim covers the strip.
    expect(drawer<boolean>(props(), "streamAdapting")).toBe(true);
    await act(async () => {
      await vi.advanceTimersByTimeAsync(400);
    });
    expect(drawer<boolean>(strip(), "streamAdapting")).toBe(true);
    await act(async () => {
      release({ session: currentSession });
      await vi.advanceTimersByTimeAsync(50);
    });
    expect(drawer<boolean>(strip(), "streamAdapting")).toBe(false);
  });

  it("hides the badge again when the user goes back to the launch size", async () => {
    const { props, strip } = await mountAndSettle();
    act(() => {
      drawer<(v: Size) => void>(props(), "onStreamSizeChange")({ w: 1280, h: 720 });
    });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(400);
    });
    expect(drawer<Size | null>(strip(), "externalSize")).not.toBeNull();
    act(() => {
      drawer<(v: Size) => void>(props(), "onStreamSizeChange")({ w: 2560, h: 1440 });
    });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(400);
    });
    expect(drawer<Size | null>(strip(), "externalSize")).toBeNull();
  });

  it("reads the external size and rung list off the session poll", async () => {
    const { props } = await mountAndSettle({
      stream: {
        width: 2560,
        height: 1440,
        fps: 60,
        bitrate_kbps: 20000,
        external_width: 1600,
        external_height: 900,
        rungs: [
          [2560, 1440],
          [1600, 900],
        ],
        external_resize_supported: true,
        external_owner: "auto",
      },
    });
    // width/height stay the LAUNCH size; the external pair is what is encoded.
    expect(drawer<Size>(props(), "streamSize")).toEqual({ w: 2560, h: 1440 });
    expect(drawer<Size>(props(), "externalSize")).toEqual({ w: 1600, h: 900 });
    expect(drawer<[number, number][]>(props(), "streamRungs")).toEqual([
      [2560, 1440],
      [1600, 900],
    ]);
    // T6b: the "Auto · WxH" chip's data — sourced from the same session poll,
    // now that the control plane threads stream.external_owner onto the
    // session resource (quasar-protocol PR #15).
    expect(drawer<string | undefined>(props(), "externalOwner")).toBe("auto");
  });

  it("reports a pinned external size distinctly from an auto one", async () => {
    const { props } = await mountAndSettle({
      stream: {
        width: 2560,
        height: 1440,
        fps: 60,
        bitrate_kbps: 20000,
        external_width: 1600,
        external_height: 900,
        external_resize_supported: true,
        external_owner: "pinned",
      },
    });
    expect(drawer<string | undefined>(props(), "externalOwner")).toBe("pinned");
  });

  it("has no externalOwner when the poll carries none (pre-amendment control plane, or at launch)", async () => {
    const { props } = await mountAndSettle();
    expect(drawer<string | undefined>(props(), "externalOwner")).toBeUndefined();
  });

  it("clears externalOwner on the very next poll once the ladder releases back to launch", async () => {
    currentSession = makeSession({
      state: "running",
      state_detail: "app presented",
      stream: {
        width: 2560,
        height: 1440,
        fps: 60,
        bitrate_kbps: 20000,
        external_width: 1600,
        external_height: 900,
        external_resize_supported: true,
        external_owner: "auto",
      },
    });
    const view = renderPage();
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1_000);
    });
    expect(drawer<string | undefined>(lastDrawerProps as Record<string, unknown>, "externalOwner")).toBe(
      "auto",
    );

    // The next sample reports the session back at its launch size — the
    // control plane's cache clears external_owner in lockstep (it has no
    // meaning at the launch size), and this poll must follow suit rather
    // than holding the stale "auto" value.
    currentSession = { ...currentSession, stream: { width: 2560, height: 1440, fps: 60, bitrate_kbps: 20000 } };
    await act(async () => {
      await vi.advanceTimersByTimeAsync(5_000);
    });
    expect(drawer<string | undefined>(lastDrawerProps as Record<string, unknown>, "externalOwner")).toBeUndefined();
    view.unmount();
  });

  it("falls back to a client-side 16:9 ladder when the poll carries no rungs", async () => {
    // A control plane older than the amendment sends none at all.
    const { props } = await mountAndSettle();
    expect(drawer<[number, number][]>(props(), "streamRungs")).toEqual([
      [2560, 1440],
      [1920, 1080],
      [1600, 900],
      [1280, 720],
    ]);
  });

  it("reverts and explains a 409 external_resize_unsupported", async () => {
    const { props, view } = await mountAndSettle();
    updateSessionDisplay.mockRejectedValueOnce(
      new ApiError(409, "external_resize_unsupported", "encoder cannot resize"),
    );
    act(() => {
      drawer<(v: Size) => void>(props(), "onStreamSizeChange")({ w: 1280, h: 720 });
    });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(400);
    });
    // Back to the launch size (null), and the row latches inert so the user is
    // not invited to try again against a host that will never accept it.
    expect(drawer<Size | null>(props(), "externalSize")).toBeNull();
    expect(drawer<boolean>(props(), "externalResizeSupported")).toBe(false);
    expect(
      view.container.ownerDocument.body.textContent,
    ).toContain("This session's encoder can't change stream resolution live");
  });

  it("reverts to the last ACKED external size, not to launch, on a later rejection", async () => {
    const { props } = await mountAndSettle();
    act(() => {
      drawer<(v: Size) => void>(props(), "onStreamSizeChange")({ w: 1920, h: 1080 });
    });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(400);
    });
    updateSessionDisplay.mockRejectedValueOnce(
      new ApiError(409, "display_update_rejected", "host refused"),
    );
    act(() => {
      drawer<(v: Size) => void>(props(), "onStreamSizeChange")({ w: 1280, h: 720 });
    });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(400);
    });
    expect(drawer<Size | null>(props(), "externalSize")).toEqual({ w: 1920, h: 1080 });
  });

  it("passes the encoder's live-resize capability through to the drawer", async () => {
    const { props } = await mountAndSettle({
      stream: {
        width: 2560,
        height: 1440,
        fps: 60,
        bitrate_kbps: 20000,
        external_resize_supported: false,
      },
    });
    expect(drawer<boolean>(props(), "externalResizeSupported")).toBe(false);
  });
});

describe("parseTierSize", () => {
  it("parses the tier string the launch path builds", () => {
    expect(parseTierSize("1920×1080@60")).toEqual({ w: 1920, h: 1080 });
    expect(parseTierSize("3840×2160@120")).toEqual({ w: 3840, h: 2160 });
  });

  it("returns null for a missing or unparseable tier", () => {
    expect(parseTierSize(undefined)).toBeNull();
    expect(parseTierSize("")).toBeNull();
    expect(parseTierSize("1080p60")).toBeNull();
    // ASCII 'x' is not the separator the producer uses (U+00D7).
    expect(parseTierSize("1920x1080@60")).toBeNull();
  });

  it("tolerates a tier with no fps suffix", () => {
    expect(parseTierSize("1280×720")).toEqual({ w: 1280, h: 720 });
  });
});

describe("SessionPage — #484 app-boot loader gate", () => {
  it("stays mounted after channelOpen while state_detail is 'app booting'", async () => {
    currentSession = makeSession({ state: "running", state_detail: "app booting" });
    renderPage();

    // Let the launch poller's immediate + first-interval tick observe "app booting".
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1_000);
    });
    await waitFor(() => expect(document.querySelector(".sl-root")).not.toBeNull());

    // Transport comes up — this alone must NOT reveal the stream.
    await act(async () => {
      openChannel();
    });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1_000);
    });

    expect(document.querySelector(".sl-root")).not.toBeNull();
    // The loader's stage copy names the app-booting phase, not a stale
    // transport-negotiation stage.
    expect(document.querySelector(".sl-root")?.textContent).toMatch(/starting/i);
  });

  it("unmounts on 'app presented'", async () => {
    currentSession = makeSession({ state: "running", state_detail: "app booting" });
    renderPage();
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1_000);
    });
    await act(async () => {
      openChannel();
    });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1_000);
    });
    expect(document.querySelector(".sl-root")).not.toBeNull();

    // Agent reports the app has presented.
    currentSession = makeSession({ state: "running", state_detail: "app presented" });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1_000);
    });
    // Loader stays in the DOM through its lock->fade sequence before unmounting
    // (LOADER_UNMOUNT_MS).
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1_000);
    });

    await waitFor(() => expect(document.querySelector(".sl-root")).toBeNull());
  });

  it("keeps the session's sound muted until the loader turns see-through", async () => {
    const play = vi.spyOn(HTMLMediaElement.prototype, "play").mockResolvedValue(undefined);
    const audio = () => document.body.querySelector("audio");
    // As intoTheReveal below: the app has presented, so the channel opening starts the reveal.
    currentSession = makeSession({ state: "running", state_detail: "app presented" });
    renderPage();
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1_000);
    });
    await act(async () => {
      (lastTransport?.onAudioTrack as (s: MediaStream) => void)({} as MediaStream);
    });
    // Steam's startup sound plays under the loader; the player must not hear it.
    expect(audio()?.muted).toBe(true);

    await act(async () => {
      openChannel();
    });
    // The reveal has begun, but the loader's lock animation is opaque until LOCK_TO_STREAM_MS
    // (1180 ms). Checked at 300 ms: the suite's clock also moves with real time.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(300);
    });
    expect(document.querySelector(".sl-root")).not.toBeNull();
    expect(audio()?.muted).toBe(true);

    await act(async () => {
      await vi.advanceTimersByTimeAsync(1_000);
    });
    expect(audio()?.muted).toBe(false);
    play.mockRestore();
  });

  it("holds the sound under the quick-switch screen and releases it when the screen clears", async () => {
    const play = vi.spyOn(HTMLMediaElement.prototype, "play").mockResolvedValue(undefined);
    const audio = () => document.body.querySelector("audio");
    currentSession = makeSession({ state: "running", state_detail: "app presented" });
    renderPage();
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1_000);
    });
    await act(async () => {
      (lastTransport?.onAudioTrack as (s: MediaStream) => void)({} as MediaStream);
    });
    await act(async () => {
      openChannel();
    });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1_500);
    });
    expect(audio()?.muted).toBe(false); // revealed, sound on

    await act(async () => lastScreenChange?.(true));
    expect(audio()?.muted).toBe(true);

    await act(async () => lastScreenChange?.(false));
    expect(audio()?.muted).toBe(false);
    play.mockRestore();
  });

  it("unmounts on the reveal-cap timer when 'app presented' never arrives", async () => {
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    currentSession = makeSession({ state: "running", state_detail: "app booting" });
    renderPage();
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1_000);
    });
    await act(async () => {
      openChannel();
    });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1_000);
    });
    expect(document.querySelector(".sl-root")).not.toBeNull();

    // state_detail is stuck on "app booting" forever — advance past the
    // client-side QUASAR_APP_PRESENT_REVEAL_MAX_MS cap (180_000ms), plus the
    // loader's handoff (LOADER_UNMOUNT_MS).
    await act(async () => {
      await vi.advanceTimersByTimeAsync(181_000);
    });
    // ...then the loader's own lock->fade sequence (LOADER_UNMOUNT_MS), which is
    // only armed once the cap has flipped the reveal.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(2_000);
    });

    expect(warn).toHaveBeenCalledWith(expect.stringMatching(/reveal cap/i));
    await waitFor(() => expect(document.querySelector(".sl-root")).toBeNull());
  });

  it("unmounts immediately when running arrives with no 'app booting' (fail-open rule 1)", async () => {
    // An older agent (or a session with no app container): state_detail
    // never becomes the literal "app booting" string at all.
    currentSession = makeSession({ state: "running", state_detail: "pipeline live; offer ready" });
    renderPage();
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1_000);
    });
    await act(async () => {
      openChannel();
    });
    // Only the lock->fade delay should stand between channelOpen and unmount —
    // no extra app-boot wait was ever armed.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1_000);
    });

    await waitFor(() => expect(document.querySelector(".sl-root")).toBeNull());
  });
});

// Bench mode is a measurement instrument that reads back <video> pixels on every
// displayed frame. It must be provably inert for an ordinary session: no RVFC
// decode loop, and no `window.__qBench` for anything to drive.
describe("SessionPage — a session the control plane stopped (#516)", () => {
  /** Streams, then loses the session the way a stop looks from the browser:
   *  signaling closes 4404 and the replacement token is refused. */
  async function streamThenLoseTheSession(ended: Record<string, unknown>) {
    currentSession = makeSession({ state: "running", state_detail: "app presented" });
    renderPage();
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1_000);
    });
    await act(async () => {
      openChannel();
    });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(2_000);
    });
    await waitFor(() => expect(document.querySelector(".sl-root")).toBeNull());

    currentSession = makeSession(ended);
    mintSignalingToken.mockRejectedValue(
      new ApiError(409, "session_not_reconnectable", "session is not reconnectable"),
    );
    await act(async () => {
      lastOnRecovery?.({
        phase: "failed",
        attempt: 0,
        maxAttempts: 3,
        message: "signaling: session not found or already ended",
      });
      await vi.advanceTimersByTimeAsync(100);
    });
    // #748: the recovery banner is held 500 ms; the grace timer starts once the state renders.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(600);
    });
  }

  it("says the access was removed, not that recovery stopped", async () => {
    await streamThenLoseTheSession({ state: "stopped", stop_reason: "entitlement_revoked" });
    const banner = screen.getByText("Your access to this app was removed").closest(".banner");
    expect(banner?.getAttribute("role")).toBe("alert");
    expect(banner?.textContent).toContain("you no longer have access");
    expect(banner?.querySelector("button")?.textContent).toBe("Back to library");
    expect(screen.queryByText("Connection recovery stopped")).toBeNull();
  });

  it("keeps the recovery notice for a stop with no served reason", async () => {
    await streamThenLoseTheSession({ state: "stopped", stop_reason: null });
    expect(screen.getByText("Connection recovery stopped")).not.toBeNull();
    expect(screen.queryByText("Your access to this app was removed")).toBeNull();
  });

  // The loader latches its handoff at the reveal: 1180 ms later it is
  // transparent and inert, and the page removes it at 1400 ms. The page's
  // removal used to be cancelled when the channel closed inside that window,
  // which left the loader mounted for good and `loaderDone` false. Inside the
  // window a session that ends is presented as it is after it: by a banner.
  const refused = () =>
    mintSignalingToken.mockRejectedValue(
      new ApiError(409, "session_not_reconnectable", "session is not reconnectable"),
    );
  const failed = { phase: "failed", attempt: 0, maxAttempts: 3, message: "signaling: session not found or already ended" };
  type Channel = { onclose: (() => void) | null };

  /** In 100 ms steps: one long act() lets every timer fire before React renders
   *  once, which hides exactly the ordering these tests are about. */
  const advance = async (ms: number) => {
    for (let t = 0; t < ms; t += 100) {
      await act(async () => {
        await vi.advanceTimersByTimeAsync(100);
      });
    }
  };
  /** Mounts, opens the channel and stops `intoRevealMs` after the reveal began. */
  async function intoTheReveal(intoRevealMs: number): Promise<Channel> {
    currentSession = makeSession({ state: "running", state_detail: "app presented" });
    renderPage();
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1_000);
    });
    let ch: Channel = { onclose: null };
    await act(async () => {
      ch = openChannel();
    });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(intoRevealMs);
    });
    expect(document.querySelector(".sl-root")?.className).toContain("is-locking");
    return ch;
  }
  /** Past the lock (1180 ms) and the loader's removal (1400 ms). */
  const settleTheReveal = () => advance(3_000);
  const alerts = () => screen.queryAllByRole("alert").map((el) => el.textContent ?? "");
  const expectOnlyTheRevokeBanner = () => {
    expect(document.querySelector(".sl-root")).toBeNull();
    expect(alerts()).toEqual([expect.stringContaining("Your access to this app was removed")]);
    expect(screen.getByText("Your access to this app was removed").closest(".banner")).not.toBeNull();
    expect(screen.queryByText("Connection recovery stopped")).toBeNull();
  };

  it("shows the revoke banner when the reason is read inside the handoff with the channel still open", async () => {
    // The app presented before the channel came up, so the 5 s poll is already
    // ticking: its 5 s tick reads `stopping` and the reason 500 ms into the
    // reveal, before the agent has torn anything down.
    currentSession = makeSession({ state: "running", state_detail: "app presented" });
    renderPage();
    await advance(4_500);
    await act(async () => {
      openChannel();
    });
    expect(document.querySelector(".sl-root")?.className).toContain("is-locking");
    currentSession = makeSession({
      state: "stopping",
      state_detail: "stop requested",
      stop_reason: "entitlement_revoked",
    });
    await advance(600);
    // Read, and the loader is still on its way out: no banner yet.
    expect(document.querySelector(".sl-root")?.textContent).toContain("Your access to this app was removed");
    expect(document.querySelector(".banner")).toBeNull();

    await settleTheReveal();

    expectOnlyTheRevokeBanner();
    expect(lastDrawerProps?.channelOpen).toBe(true);
  });

  it("shows the revoke banner when the channel closes inside the handoff", async () => {
    const ch = await intoTheReveal(300);
    await act(async () => {
      currentSession = makeSession({ state: "stopped", stop_reason: "entitlement_revoked" });
      refused();
      ch.onclose?.();
      lastOnRecovery?.(failed);
      await vi.advanceTimersByTimeAsync(100);
    });
    await settleTheReveal();

    expectOnlyTheRevokeBanner();
  });

  it("never covers a stream that still works: signalling gives up inside the handoff", async () => {
    // A slow app boot with the control plane away: every mint answers 503 until
    // the 120 s budget runs out, which lands 1000 ms into the reveal. Media and
    // input never stopped (the channel stays open).
    currentSession = makeSession({ state: "running", state_detail: "app booting" });
    mintSignalingToken.mockRejectedValue(new ApiError(503, "unavailable", "control plane unavailable"));
    renderPage();
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1_000);
    });
    await act(async () => {
      openChannel();
      lastOnRecovery?.({ ...failed, phase: "signaling-lost", message: "signaling closed (1006)" });
    });
    // Backoff 1+2+4+8+16×6 s: the mint that exhausts the budget runs at ~112 s.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(109_500);
    });
    expect(mintSignalingToken.mock.calls.length).toBeGreaterThan(5);
    currentSession = makeSession({ state: "running", state_detail: "app presented" });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(600);
    });
    // The reveal has begun and the client has not given up yet.
    expect(document.querySelector(".sl-root")?.className).toContain("is-locking");
    expect(screen.queryByText("Connection recovery stopped")).toBeNull();

    await settleTheReveal();

    // The loader went as it always did; the recovery banner states the verdict.
    expect(document.querySelector(".sl-root")).toBeNull();
    expect(screen.getByText("Connection recovery stopped").closest(".banner")?.textContent).toContain(
      "this session can no longer be resumed",
    );
    expect(alerts()).toHaveLength(1);
    expect(lastDrawerProps?.channelOpen).toBe(true);
  });

  it("states a transport failure inside the handoff once, with the recovery banner", async () => {
    const ch = await intoTheReveal(300);
    await act(async () => {
      currentSession = makeSession({ state: "stopped", stop_reason: null });
      refused();
      ch.onclose?.();
      lastOnRecovery?.(failed);
      await vi.advanceTimersByTimeAsync(100);
    });
    await settleTheReveal();

    expect(alerts()).toEqual([expect.stringContaining("Connection recovery stopped")]);
    expect(document.querySelector(".sl-root")).toBeNull();
  });

  it("states a takeover with the banner once the loader is gone, never with nothing (#527)", async () => {
    await intoTheReveal(300);
    await act(async () => {
      lastOnRecovery?.({ ...failed, phase: "superseded", message: "opened in another tab" });
      await vi.advanceTimersByTimeAsync(100);
    });
    await settleTheReveal();
    expect(document.querySelector(".sl-root")).toBeNull();
    expect(alerts()).toEqual([expect.stringContaining("This session moved to another tab")]);
  });
});

describe("SessionPage — a new session id is a new page (#560)", () => {
  // "Go to session" on a refused-launch toast moves the mounted page from one
  // session to another without unmounting it; the first session's verdict and
  // loader latches must not follow.
  function GoToSecond() {
    const navigate = useNavigate();
    return <button onClick={() => navigate("/app/session/s2", { state: { signalingUrl: "wss://host/v1/signal", signalingToken: "tok" } })}>go</button>;
  }

  it("shows the launch loader and holds no earlier verdict after the id changes", async () => {
    currentSession = makeSession({ state: "running", state_detail: "app presented" });
    render(
      <MemoryRouter initialEntries={[{ pathname: "/app/session/s1", state: { signalingUrl: "wss://host/v1/signal", signalingToken: "tok" } }]}>
        <ThemeProvider>
          <ToastProvider>
            <GoToSecond />
            <Routes>
              <Route path="/app/session/:id" element={<SessionPage />} />
            </Routes>
          </ToastProvider>
        </ThemeProvider>
      </MemoryRouter>,
    );
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1_000);
    });
    await act(async () => {
      openChannel();
    });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(3_000);
    });
    await act(async () => {
      lastOnRecovery?.({ phase: "superseded", attempt: 0, maxAttempts: 3, message: "opened in another tab" });
      await vi.advanceTimersByTimeAsync(100);
    });
    expect(document.querySelector(".sl-root")).toBeNull();
    expect(screen.getByText("This session moved to another tab")).not.toBeNull();

    currentSession = makeSession({ id: "s2" });
    await act(async () => {
      fireEvent.click(screen.getByText("go"));
      await vi.advanceTimersByTimeAsync(100);
    });

    expect(document.querySelector(".sl-root")).not.toBeNull();
    expect(screen.queryByText("This session moved to another tab")).toBeNull();
  });
});

describe("SessionPage — the loader's exit (#527)", () => {
  const exitFromLoader = async () => {
    const card = document.querySelector(".sl-root")!;
    await act(async () => {
      fireEvent.click(within(card as HTMLElement).getByRole("button", { name: "Back to library" }));
    });
  };

  it("a takeover card only navigates: the other tab's session is not stopped", async () => {
    currentSession = makeSession({ state: "running", state_detail: "app booting" });
    renderPage();
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1_000);
    });
    await act(async () => {
      lastOnRecovery?.({ phase: "superseded", attempt: 0, maxAttempts: 3, message: "opened in another tab" });
    });
    expect(document.querySelector(".sl-root")?.textContent).toContain("This session moved to another tab");

    await exitFromLoader();

    expect(stopSession).not.toHaveBeenCalled();
    expect(screen.getByTestId("summary")).not.toBeNull();
  });

  it("a revoked-access card only navigates: the control plane already stopped the session (#533)", async () => {
    currentSession = makeSession({ state: "stopped", state_detail: "stop requested", stop_reason: "entitlement_revoked" });
    renderPage();
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1_000);
    });
    expect(document.querySelector(".sl-root")?.textContent).toContain("Your access to this app was removed");

    await exitFromLoader();

    expect(stopSession).not.toHaveBeenCalled();
    expect(screen.getByTestId("summary")).not.toBeNull();
  });

  it("any other failure card still stops the session", async () => {
    currentSession = makeSession({ state: "failed", state_detail: "boom", error_message: "boom" });
    renderPage();
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1_000);
    });

    await exitFromLoader();

    expect(stopSession).toHaveBeenCalledTimes(1);
  });
});

describe("SessionPage — bench mode", () => {
  it("does not arm the bench instrument for an ordinary session", async () => {
    delete (window as unknown as Record<string, unknown>)["__qBench"];
    currentSession = makeSession({ state: "running", state_detail: "app presented" });
    renderPage();
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1_000);
    });
    await act(async () => {
      openChannel();
    });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(2_000);
    });
    // No handle, and nothing scheduled a video-frame callback.
    expect((window as unknown as Record<string, unknown>)["__qBench"]).toBeUndefined();
  });
});

// The post-session summary. Its duration used to be `Date.now() - startedAt`
// where `startedAt` came from `performance.now()`, so the card reported the
// Unix epoch (29799808m 2s on the live capture).
describe("SessionPage — post-session summary", () => {
  it("reports the duration on one clock, with the two clocks far apart", async () => {
    vi.setSystemTime(new Date("2026-08-29T12:00:00Z"));
    // performance.now() is monotonic-since-page-load; Date.now() is ~1.79e12.
    const clock = vi.spyOn(performance, "now").mockReturnValue(1_234);
    currentSession = makeSession({ state: "running", state_detail: "app presented" });
    renderPage();
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1_000);
    });
    await act(async () => {
      openChannel();
    });

    clock.mockReturnValue(1_234 + 42_000);
    await act(async () => {
      await (lastDrawerProps!.onStop as () => Promise<void>)();
    });

    const summary = JSON.parse(screen.getByTestId("summary").textContent ?? "null");
    expect(summary.durationSeconds).toBe(42);
    expect(summary.endReason).toBe("Stopped by user");
  });
});

describe("SessionPage — WebTransport falls back to WebRTC (A11)", () => {
  const wt = { url: "https://agent/wt", token: "w", expires_at: "2026-11-06T12:01:00Z", cert_hashes: [] };

  beforeEach(() => {
    // Amendment 106 keys fallback attach on lifecycle state: while `assigned`/`starting`
    // the attach waits for `running`; the baseline fallback tests exercise an already-running session.
    currentSession = makeSession({ state: "running" });
  });

  it("reports the reason, mints a fresh signaling token and carries on over WebRTC", async () => {
    mintSignalingToken.mockResolvedValue({ signaling: { url: "wss://fresh", token: "fresh", ice_servers: [] } });
    renderPage({ webtransport: wt });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(100);
    });
    expect(lastTransport).toBeNull(); // the launch's signaling token is not used while WebTransport has the session
    expect((lastDrawerProps as Record<string, unknown>).transport).toBe("webtransport");

    await act(async () => {
      lastWtCallbacks!.onFallback("connect_timeout", "connect_timeout: boom");
    });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(100);
    });
    expect(emitTransportFallback).toHaveBeenCalledWith("connect_timeout");
    expect(mintSignalingToken).toHaveBeenCalledWith("t", "s1");
    expect(lastTransport).not.toBeNull(); // QuasarSession was built
    const hud = lastDrawerProps as Record<string, unknown>;
    expect(hud.transport).toBe("webrtc");
    expect(hud.transportFallbackReason).toBe("connect_timeout");
    expect(hud.transportFallbackCause).toBe("connect_timeout: boom");
  });

  it("says the stream is unreachable when no signaling token can be minted", async () => {
    mintSignalingToken.mockRejectedValue(new Error("offline"));
    renderPage({ webtransport: wt });
    await act(async () => {
      lastWtCallbacks!.onFallback("connect_failed", "connect_failed");
    });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(100);
    });
    expect(lastTransport).toBeNull();
    expect((lastDrawerProps as Record<string, unknown>).transportFallbackReason).toBeNull();
  });

  it("keeps the status line on \"Switching to WebRTC…\" until the new signaling is minted, and remembers the fallback", async () => {
    let release!: (v: unknown) => void;
    mintSignalingToken.mockReturnValue(new Promise((r) => (release = r)));
    renderPage({ webtransport: wt });
    await act(async () => {
      lastWtCallbacks!.onFallback("connect_timeout", "connect_timeout: boom");
    });
    expect(screen.getAllByText("Switching to WebRTC…").length).toBeGreaterThan(0);
    expect(sessionStorage.getItem("quasar.wt-fallback.s1")).toBe("connect_timeout");
    // The cause is shown while the mint is still out (#1403).
    expect((lastDrawerProps as Record<string, unknown>).transportFallbackCause).toBe("connect_timeout: boom");
    await act(async () => {
      release({ signaling: { url: "wss://fresh", token: "fresh" } });
    });
    expect(lastTransport).not.toBeNull();
  });

  it("goes straight to WebRTC on a reload after a fallback: no WebTransport, no second report, a fresh token", async () => {
    sessionStorage.setItem("quasar.wt-fallback.s1", "connect_timeout");
    renderPage({ webtransport: wt });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(100);
    });
    expect(lastWtCallbacks).toBeNull();
    expect(emitTransportFallback).not.toHaveBeenCalled();
    expect(mintSignalingToken).toHaveBeenCalledWith("t", "s1");
    expect(lastTransport).not.toBeNull();
    const hud = lastDrawerProps as Record<string, unknown>;
    expect(hud.transport).toBe("webrtc");
    expect(hud.transportFallbackReason).toBe("connect_timeout");
    expect(hud.transportFallbackCause).toBeNull();
  });

  it("shows the original WebTransport fallback cause after reloading the session (#1478)", async () => {
    mintSignalingToken.mockResolvedValue({ signaling: { url: "wss://fresh", token: "fresh", ice_servers: [] } });
    const page = renderPage({ webtransport: wt });
    await act(async () => {
      lastWtCallbacks!.onFallback("internal", "internal: TypeError: reader failed");
    });
    page.unmount();

    renderPage();
    await act(async () => {
      await vi.advanceTimersByTimeAsync(100);
    });
    const hud = lastDrawerProps as Record<string, unknown>;
    expect(hud.transport).toBe("webrtc");
    expect(hud.transportFallbackReason).toBe("internal");
    expect(hud.transportFallbackCause).toBe("internal: TypeError: reader failed");
  });

  it("keeps the WebRTC fallback attach pending while assigned/starting and proceeds at running (amendment 106)", async () => {
    currentSession = makeSession({ state: "assigned" });
    mintSignalingToken.mockResolvedValue({ signaling: { url: "wss://fresh", token: "fresh", ice_servers: [] } });
    renderPage({ webtransport: wt });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(100);
    });
    await act(async () => {
      lastWtCallbacks!.onFallback("connect_timeout", "connect_timeout");
    });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1_100);
    });
    // Still assigned, then starting: no signaling mint or WebRTC attach yet.
    expect(mintSignalingToken).not.toHaveBeenCalled();
    expect(lastTransport).toBeNull();
    expect(screen.getAllByText("Switching to WebRTC…").length).toBeGreaterThan(0);

    currentSession = makeSession({ state: "starting" });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1_100);
    });
    expect(mintSignalingToken).not.toHaveBeenCalled();
    expect(lastTransport).toBeNull();

    // Server moves the session to running: the pending attach proceeds.
    currentSession = makeSession({ state: "running" });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1_100);
    });
    expect(mintSignalingToken).toHaveBeenCalledWith("t", "s1");
    expect(lastTransport).not.toBeNull();
  });

  it.each(["stopping", "stopped", "failed"] as const)(
    "abandons a pending WebRTC fallback attach when the session reaches %s (amendment 106)",
    async (endState) => {
      currentSession = makeSession({ state: "starting" });
      mintSignalingToken.mockResolvedValue({ signaling: { url: "wss://fresh", token: "fresh", ice_servers: [] } });
      renderPage({ webtransport: wt });
      await act(async () => {
        await vi.advanceTimersByTimeAsync(100);
      });
      await act(async () => {
        lastWtCallbacks!.onFallback("connect_timeout", "connect_timeout");
      });
      expect(mintSignalingToken).not.toHaveBeenCalled();

      currentSession = makeSession({ state: endState });
      await act(async () => {
        await vi.advanceTimersByTimeAsync(1_100);
      });
      expect(mintSignalingToken).not.toHaveBeenCalled();
      expect(lastTransport).toBeNull();
      expect(screen.queryByText("Switching to WebRTC…")).toBeNull();
    },
  );

  it("gates an early fallback before the observer reaches the component (amendment 106)", async () => {
    currentSession = makeSession({ state: "starting" });
    mintSignalingToken.mockResolvedValue({ signaling: { url: "wss://fresh", token: "fresh", ice_servers: [] } });
    // Fire onFallback synchronously inside runtime.start(), on the first commit before
    // useSessionStatus's setObserver re-render delivers the observer to SessionPage.
    onWtStart = (cb) => {
      onWtStart = null;
      cb.onFallback("connect_timeout", "connect_timeout: early");
    };
    renderPage({ webtransport: wt });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1_100);
    });
    expect(mintSignalingToken).not.toHaveBeenCalled();
    expect(lastTransport).toBeNull();
    expect(sessionStorage.getItem("quasar.wt-fallback.s1")).toBeNull();

    currentSession = makeSession({ state: "running" });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1_100);
    });
    expect(mintSignalingToken).toHaveBeenCalledWith("t", "s1");
    expect(sessionStorage.getItem("quasar.wt-fallback.s1")).toBe("connect_timeout");
    expect(lastTransport).not.toBeNull();
  });

  it("does not persist the fallback marker before waiting and gates a reload during a declined build (amendment 106)", async () => {
    currentSession = makeSession({ transport: "webtransport", state: "starting" });
    mintSignalingToken.mockResolvedValue({ signaling: { url: "wss://fresh", token: "fresh", ice_servers: [] } });
    const first = renderPage({ webtransport: wt });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(100);
    });
    await act(async () => {
      lastWtCallbacks!.onFallback("connect_timeout", "connect_timeout");
    });
    // Still waiting for running: marker must NOT be persisted yet.
    expect(sessionStorage.getItem("quasar.wt-fallback.s1")).toBeNull();
    expect(mintSignalingToken).not.toHaveBeenCalled();
    first.unmount();

    // Reload during the declined build (no router state, still starting): even if a
    // fallback marker were already stored, resume must stay gated on `running`.
    sessionStorage.setItem("quasar.wt-fallback.s1", "connect_timeout");
    render(
      <MemoryRouter initialEntries={["/app/session/s1"]}>
        <ThemeProvider>
          <ToastProvider>
            <Routes>
              <Route path="/app/session/:id" element={<SessionPage />} />
              <Route path="/app" element={<SummaryProbe />} />
            </Routes>
          </ToastProvider>
        </ThemeProvider>
      </MemoryRouter>,
    );
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1_100);
    });
    expect(mintSignalingToken).not.toHaveBeenCalled();
    expect(lastTransport).toBeNull();

    currentSession = makeSession({ transport: "webtransport", state: "running" });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1_100);
    });
    expect(mintSignalingToken).toHaveBeenCalledWith("t", "s1");
    expect(lastTransport).not.toBeNull();
  });

  it("rechecks state before installing coordinates when the session stops during an in-flight mint (amendment 106)", async () => {
    currentSession = makeSession({ state: "running" });
    let resolveMint!: (v: unknown) => void;
    mintSignalingToken.mockReturnValue(new Promise((r) => (resolveMint = r)));
    renderPage({ webtransport: wt });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(100);
    });
    await act(async () => {
      lastWtCallbacks!.onFallback("connect_timeout", "connect_timeout");
    });
    expect(mintSignalingToken).toHaveBeenCalledTimes(1);

    // Session moves to stopping while mintSignalingToken is still in flight.
    currentSession = makeSession({ state: "stopping" });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1_100);
    });
    await act(async () => {
      resolveMint({ signaling: { url: "wss://fresh", token: "fresh", ice_servers: [] } });
    });
    expect(lastTransport).toBeNull();
    expect(screen.queryByText("Switching to WebRTC…")).toBeNull();
  });
});

describe("SessionPage — quick-switch holds sound at swap start (#768)", () => {
  it("holds the old game's sound the instant onSwapStart runs, before the screen is up", async () => {
    // The runtime is minted in a post-mount effect (once the signal + video exist),
    // so spy before mount and read back the instance the page created.
    const createSpy = vi.spyOn(sessionRuntime, "createSessionRuntime");
    currentSession = makeSession({ state: "running", state_detail: "app presented" });
    renderPage();
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1_000);
    });

    const minted = createSpy.mock.results;
    expect(minted.length).toBeGreaterThanOrEqual(1);
    const rt = minted[minted.length - 1].value as { holdAudio: () => void };
    const holdAudio = vi.spyOn(rt, "holdAudio");

    // Driving the swap-start hook the mocked controller exposes must hold the
    // sound SYNCHRONOUSLY — before the switching screen is up — not one render
    // later via the sound-hold effect. That is the #768 fix.
    expect(lastOnSwapStart).toBeTruthy();
    await act(async () => {
      lastOnSwapStart?.();
    });
    expect(holdAudio).toHaveBeenCalled();
  });
});

describe("SessionPage — the server's app_id is the current app (#1230)", () => {
  // Router state survives a reload, and a swap's own poll can end unseen (timeout),
  // so a launch's appId must not outlive the server's committed one.
  it("seats the committed app when the launch's router state names the old one", async () => {
    currentSession = makeSession({ app_id: "a2", state: "running", state_detail: "swap complete" });
    renderPage();
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1_000);
    });
    expect(lastCurrentApp).toEqual({ id: "a2", name: "Desktop" });
  });

  it("follows a later server app_id change without a commit the page saw", async () => {
    currentSession = makeSession({ state: "running", state_detail: "app presented" });
    renderPage();
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1_000);
    });
    expect(lastCurrentApp).toEqual({ id: "a1", name: "Portal 2" });
    currentSession = makeSession({ app_id: "a2", state: "running", state_detail: "swap complete" });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(6_000);
    });
    expect(lastCurrentApp).toEqual({ id: "a2", name: "Desktop" });
  });

  it("retries a failed name lookup", async () => {
    currentSession = makeSession({ app_id: "a2", state: "running", state_detail: "swap complete" });
    let failing = true;
    const apps = { items: [{ id: "a2", name: "Desktop" }] };
    listApps.mockImplementation(async () => {
      if (failing) throw new Error("offline");
      return apps;
    });
    renderPage();
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1_000);
    });
    expect(lastCurrentApp?.id).toBe("a1");
    failing = false;
    await act(async () => {
      await vi.advanceTimersByTimeAsync(5_000);
    });
    expect(lastCurrentApp).toEqual({ id: "a2", name: "Desktop" });
  });

  it("cancels the app name lookup when the page goes away", async () => {
    currentSession = makeSession({ app_id: "a2", state: "running", state_detail: "swap complete" });
    listApps.mockReset().mockReturnValue(new Promise(() => {}));
    const { unmount } = renderPage();
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1_000);
    });
    const signal = listApps.mock.calls[0][1] as AbortSignal;
    expect(signal.aborted).toBe(false);
    unmount();
    expect(signal.aborted).toBe(true);
  });

  it("keeps a swap commit the page saw while a name lookup was in flight", async () => {
    currentSession = makeSession({ app_id: "a2", state: "running", state_detail: "swap complete" });
    let release: () => void = () => {};
    const gate = new Promise<void>((r) => (release = r));
    listApps.mockImplementation(async () => {
      await gate;
      return { items: [{ id: "a2", name: "Desktop" }] };
    });
    renderPage();
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1_000);
    });
    await act(async () => {
      lastOnCommitted?.("a3", "Other");
      release();
      await vi.advanceTimersByTimeAsync(0);
    });
    expect(lastCurrentApp).toEqual({ id: "a3", name: "Other" });
  });

  it("ignores a poll answer older than one already applied", async () => {
    currentSession = makeSession({ state: "running", state_detail: "app presented", revision: 2 });
    renderPage();
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1_000);
    });
    // A newer revision commits app_id=a2; a later stale revision must not move it back.
    getSession.mockResolvedValueOnce({
      session: makeSession({ app_id: "a2", state: "running", state_detail: "swap complete", revision: 5 }),
    });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(5_000);
    });
    expect(lastCurrentApp).toEqual({ id: "a2", name: "Desktop" });
    getSession.mockResolvedValueOnce({
      session: makeSession({ app_id: "a1", state: "running", state_detail: "app presented", revision: 4 }),
    });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(5_000);
    });
    expect(lastCurrentApp).toEqual({ id: "a2", name: "Desktop" });
  });
});

describe("SessionPage — warning health banner dismiss (#1824)", () => {
  function renderWithNav(initialId = "s1") {
    let nav: ReturnType<typeof useNavigate> | null = null;
    function NavHarness() {
      nav = useNavigate();
      return null;
    }
    const result = render(
      <MemoryRouter
        initialEntries={[
          {
            pathname: `/app/session/${initialId}`,
            state: {
              signalingUrl: "wss://host/v1/signal",
              signalingToken: "tok",
              appName: "Portal 2",
              appId: "a1",
              tier: "1920×1080@60",
            },
          },
        ]}
      >
        <ThemeProvider>
          <ToastProvider>
            <NavHarness />
            <Routes>
              <Route path="/app/session/:id" element={<SessionPage />} />
              <Route path="/app" element={<SummaryProbe />} />
            </Routes>
          </ToastProvider>
        </ThemeProvider>
      </MemoryRouter>,
    );
    return {
      ...result,
      navigateToSession: (id: string) =>
        nav!(`/app/session/${id}`, {
          state: {
            signalingUrl: "wss://host/v1/signal",
            signalingToken: "tok",
            appName: "Portal 2",
            appId: "a1",
            tier: "1920×1080@60",
          },
        }),
    };
  }

  async function mountWithHealth(health_state: string, id = "s1") {
    currentSession = makeSession({
      id,
      state: "running",
      state_detail: "app presented",
      health_state,
    });
    const view = renderWithNav(id);
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1_000);
    });
    return view;
  }

  it("shows a dismiss button on the warning banner; clicking it hides the banner and drops banner-on", async () => {
    await mountWithHealth("network_degrading");

    expect(screen.getByText("Reduced stream quality")).not.toBeNull();
    expect(document.querySelector(".session-root")?.classList.contains("banner-on")).toBe(true);

    const dismiss = screen.getByRole("button", { name: "Dismiss warning" });
    expect(dismiss).not.toBeNull();
    expect(dismiss.classList.contains("banner-dismiss")).toBe(true);
    fireEvent.click(dismiss);

    expect(screen.queryByText("Reduced stream quality")).toBeNull();
    expect(document.querySelector(".banner")).toBeNull();
    expect(document.querySelector(".session-root")?.classList.contains("banner-on")).toBe(false);
  });

  it("keeps the warning dismissed if it clears and returns in the same session", async () => {
    await mountWithHealth("network_degrading");
    fireEvent.click(screen.getByRole("button", { name: "Dismiss warning" }));
    expect(screen.queryByText("Reduced stream quality")).toBeNull();

    currentSession = makeSession({
      id: "s1",
      state: "running",
      state_detail: "app presented",
      health_state: "healthy",
    });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(5_500);
    });
    expect(screen.queryByText("Reduced stream quality")).toBeNull();

    currentSession = makeSession({
      id: "s1",
      state: "running",
      state_detail: "app presented",
      health_state: "network_degrading",
    });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(5_500);
    });
    expect(screen.queryByText("Reduced stream quality")).toBeNull();
    expect(document.querySelector(".session-root")?.classList.contains("banner-on")).toBe(false);
  });

  it("shows the warning banner again in a new session (new id)", async () => {
    const { navigateToSession } = await mountWithHealth("network_degrading", "s1");

    fireEvent.click(screen.getByRole("button", { name: "Dismiss warning" }));
    expect(screen.queryByText("Reduced stream quality")).toBeNull();

    currentSession = makeSession({
      id: "s2",
      state: "running",
      state_detail: "app presented",
      health_state: "network_degrading",
    });
    await act(async () => {
      navigateToSession("s2");
    });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1_000);
    });

    expect(screen.getByText("Reduced stream quality")).not.toBeNull();
    expect(screen.getByRole("button", { name: "Dismiss warning" })).not.toBeNull();
    expect(document.querySelector(".session-root")?.classList.contains("banner-on")).toBe(true);
  });

  it("shows Stop and Retry with no dismiss button on the critical banner", async () => {
    await mountWithHealth("unsustainable");

    const banner = screen
      .getByText("Stream quality is unsustainable on your network")
      .closest(".banner") as HTMLElement | null;
    expect(banner).not.toBeNull();
    expect(within(banner!).getByRole("button", { name: "Stop" })).not.toBeNull();
    expect(within(banner!).getByRole("button", { name: "Retry" })).not.toBeNull();
    expect(within(banner!).queryByRole("button", { name: /dismiss/i })).toBeNull();
    expect(document.querySelector(".session-root")?.classList.contains("banner-on")).toBe(true);
  });

  it("shows the critical banner even after an earlier warning was dismissed", async () => {
    await mountWithHealth("network_degrading");

    fireEvent.click(screen.getByRole("button", { name: "Dismiss warning" }));
    expect(screen.queryByText("Reduced stream quality")).toBeNull();
    expect(document.querySelector(".session-root")?.classList.contains("banner-on")).toBe(false);

    currentSession = makeSession({
      id: "s1",
      state: "running",
      state_detail: "app presented",
      health_state: "unsustainable",
    });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(5_500);
    });

    const banner = screen
      .getByText("Stream quality is unsustainable on your network")
      .closest(".banner") as HTMLElement | null;
    expect(banner).not.toBeNull();
    expect(within(banner!).getByRole("button", { name: "Stop" })).not.toBeNull();
    expect(within(banner!).getByRole("button", { name: "Retry" })).not.toBeNull();
    expect(within(banner!).queryByRole("button", { name: /dismiss/i })).toBeNull();
    expect(document.querySelector(".session-root")?.classList.contains("banner-on")).toBe(true);
  });
});

describe("SessionPage — per-frame records (?frames=1, #1323)", () => {
  afterEach(() => localStorage.removeItem("quasar.frames"));

  async function stream() {
    const upload = vi.spyOn(FrameRecordings.prototype, "upload").mockResolvedValue(undefined);
    currentSession = makeSession({ state: "running", state_detail: "app presented" });
    const page = renderPage();
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1_000);
    });
    await act(async () => {
      openChannel();
    });
    return { upload, page };
  }

  it("gives the page view's one recording to the WebTransport runtime and the WebRTC one after it", async () => {
    localStorage.setItem("quasar.frames", "1");
    const rtc = vi.spyOn(sessionRuntime, "createSessionRuntime");
    currentSession = makeSession({ state: "running" });
    renderPage({ webtransport: { url: "https://agent/wt", token: "w", expires_at: "2026-11-06T12:01:00Z", cert_hashes: [] } });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(100);
    });
    expect(lastWtFrames).toBeInstanceOf(FrameRecordings);
    await act(async () => {
      lastWtCallbacks!.onFallback("connect_timeout", "connect_timeout: boom");
    });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(100);
    });
    expect(rtc.mock.calls.at(-1)?.[0].frames).toBe(lastWtFrames);
  });

  it("uploads nothing while the stream runs, and once it is left", async () => {
    localStorage.setItem("quasar.frames", "1");
    const { upload, page } = await stream();
    expect(upload).not.toHaveBeenCalled();
    page.unmount();
    expect(upload.mock.calls).toEqual([["s1", "t"]]);
  });

  it("uploads when the session ends with the page still open", async () => {
    localStorage.setItem("quasar.frames", "1");
    const { upload } = await stream();
    mintSignalingToken.mockRejectedValue(new ApiError(409, "session_not_reconnectable", "session is not reconnectable"));
    currentSession = makeSession({ state: "stopped", stop_reason: "entitlement_revoked" });
    await act(async () => {
      lastOnRecovery?.({ phase: "failed", attempt: 0, maxAttempts: 3, message: "session ended" });
      await vi.advanceTimersByTimeAsync(100);
    });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(600);
    });
    expect(upload.mock.calls[0]).toEqual(["s1", "t"]);
  });

  it("uploads nothing without the flag", async () => {
    const { upload, page } = await stream();
    page.unmount();
    expect(upload).not.toHaveBeenCalled();
  });
});
