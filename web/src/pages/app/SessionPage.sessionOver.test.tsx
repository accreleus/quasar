// #524 — a session that is over for this page releases the microphone and input
// capture; one that may still be streaming keeps both.
// #529 — and draws no HUD, summon button or swap overlay; one that may still be
// streaming keeps them.
//
// Real MicCapture and real input capture (jsdom has no Pointer Lock, so capture
// runs in fallback mode); the transport, telemetry and HUD are doubles.

import { Fragment, StrictMode } from "react";
import { act, fireEvent, render, screen } from "@testing-library/react";
import { MemoryRouter, Route, Routes } from "react-router-dom";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { SessionPage } from "./SessionPage";
import { ApiError } from "../../api/client";
import { ToastProvider } from "../../components/Toast";
import { ThemeProvider } from "../../settings/ThemeContext";
import { RecoveryController } from "../../webrtc/recovery";

// A test that needs the page to stay put after a game exit (#812) turns navigation off.
let blockNavigate = false;
vi.mock("react-router-dom", async (importOriginal) => {
  const actual = await importOriginal<typeof import("react-router-dom")>();
  return {
    ...actual,
    useNavigate: () => {
      const navigate = actual.useNavigate();
      return blockNavigate ? () => {} : navigate;
    },
  };
});

const getSession = vi.fn();
vi.mock("../../api/library", () => ({
  getSession: (...a: unknown[]) => getSession(...a),
  listApps: () => Promise.resolve({ items: [] }),
  stopSession: (...a: unknown[]) => stopSession(...a),
  mintSignalingToken: (...a: unknown[]) => mintSignalingToken(...a),
  updateSessionDisplay: vi.fn(),
}));
const mintSignalingToken = vi.fn();
const stopSession = vi.fn();

vi.mock("../../auth/context", () => ({ useAuth: () => ({ token: "t" }) }));

vi.mock("../../webrtc/telemetry", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../webrtc/telemetry")>();
  return {
    ...actual,
    SessionTelemetry: class {
      onUpdate(l: (snap: Record<string, unknown>) => void) {
        telemetryListener = l;
      }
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
  },
}));

let telemetryListener: ((snap: Record<string, unknown>) => void) | null = null;
type Channel = { readyState: string; onclose: (() => void) | null; send: () => void; bufferedAmount: number };
let lastOnChannel: ((ch: Channel) => void) | null = null;
let lastOnRecovery: ((state: Record<string, unknown>) => void) | null = null;
let lastTransport: {
  onHostBye?: (() => void) | null;
  onTakeoverRefused?: ((refusal: string) => void) | null;
} | null = null;
const attachMicTrack = vi.fn((_track: unknown) => Promise.resolve());
const detachMicTrack = vi.fn(() => Promise.resolve());
let constructed = 0;
vi.mock("../../webrtc/session", () => ({
  QuasarSession: class {
    videoReceiver = null;
    onHostBye: (() => void) | null = null;
    constructor(
      _url: string,
      _token: string,
      _onTrack: unknown,
      _onStatus: unknown,
      onChannel: (ch: Channel) => void,
      _initialPlayoutMs?: number,
      onRecoveryState?: (state: Record<string, unknown>) => void,
    ) {
      constructed++;
      lastTransport = this;
      lastOnChannel = onChannel;
      lastOnRecovery = onRecoveryState ?? null;
    }
    close() {}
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
      return true;
    }
    attachMicTrack = attachMicTrack;
    detachMicTrack = detachMicTrack;
    recoverMediaPath() {}
    mediaPathFlowing() {}
  },
}));

vi.mock("./SessionSwapController", () => ({
  SessionSwapController: ({
    children,
    sessionOver,
    onToast,
  }: {
    children: (p: { quickSwitch: null; swappingTo: null }) => React.ReactNode;
    sessionOver?: boolean;
    onToast: (n: React.ReactNode) => void;
  }) => {
    swapToast = onToast;
    return sessionOver ? null : children({ quickSwitch: null, swappingTo: null });
  },
}));

let swapToast: ((n: React.ReactNode) => void) | null = null;
let hud: Record<string, unknown> = {};
let slowHudOnOpen = false;
let afterHudCommit: (() => void) | null = null;
const hudOpen = vi.fn();
vi.mock("./hud/Hud", async () => {
  const { forwardRef, useImperativeHandle, useLayoutEffect } = await import("react");
  return {
    Hud: forwardRef((p: Record<string, unknown>, ref: React.Ref<unknown>) => {
      hud = p;
      if (slowHudOnOpen && p.channelOpen) {
        slowHudOnOpen = false;
        const end = performance.now() + 20;
        while (performance.now() < end) { /* make concurrent work yield after commit */ }
      }
      useLayoutEffect(() => {
        const run = afterHudCommit;
        afterHudCommit = null;
        run?.();
      });
      useImperativeHandle(ref, () => ({ open: hudOpen, close() {}, stageClick() {} }));
      // The real HUD's End session button is wired to onStop, which stops the server session.
      return (
        <div data-testid="hud">
          <button type="button" onClick={p.onStop as () => void}>
            End session
          </button>
        </div>
      );
    }),
  };
});

function makeSession(overrides: Record<string, unknown> = {}) {
  return {
    id: "s1",
    app_id: "a1",
    state: "running",
    state_detail: "app presented",
    error_message: null,
    failure_code: null,
    app_log_tail: null,
    started_at: null,
    stream: { width: 1920, height: 1080, fps: 60, bitrate_kbps: 20000 },
    ...overrides,
  };
}
let currentSession = makeSession();

function renderPage(strict = false) {
  const Mode = strict ? StrictMode : Fragment;
  return render(
    <Mode><MemoryRouter
      initialEntries={[
        {
          pathname: "/app/session/s1",
          state: {
            signalingUrl: "wss://host/v1/signal",
            signalingToken: "tok",
            appName: "Portal 2",
            appId: "a1",
            tier: "1920×1080@60",
            micGranted: true,
          },
        },
      ]}
    >
      <ThemeProvider>
        <ToastProvider>
          <Routes>
            <Route path="/app/session/:id" element={<SessionPage />} />
            <Route path="/app" element={<div data-testid="library" />} />
          </Routes>
        </ToastProvider>
      </ThemeProvider>
    </MemoryRouter></Mode>,
  );
}

const track = { kind: "audio", stopped: false, stop() { this.stopped = true; }, addEventListener() {} };
const stream = { getAudioTracks: () => [track], getTracks: () => [track] } as unknown as MediaStream;
let grantMic: (s: MediaStream) => void;
const getUserMedia = vi.fn();

const advance = (ms: number) =>
  act(async () => {
    await vi.advanceTimersByTimeAsync(ms);
  });
const micIndicator = () => screen.queryByRole("status", { name: "Microphone is on" });

/** Key events the page leaves to the browser are not preventDefault()ed. */
function keyReachesBrowser(code: string): boolean {
  const e = new KeyboardEvent("keydown", { code, key: code, cancelable: true, bubbles: true });
  document.dispatchEvent(e);
  document.dispatchEvent(new KeyboardEvent("keyup", { code, key: code, cancelable: true, bubbles: true }));
  return !e.defaultPrevented;
}

/** Streaming, mic on, input captured. `appPresented` false leaves the launch poll running. */
async function streamingWithMicAndCapture(detail = "app presented", settleMs = 3_000): Promise<Channel> {
  currentSession = makeSession({ state_detail: detail });
  renderPage();
  await advance(1_000);
  const ch: Channel = { readyState: "open", onclose: null, send() {}, bufferedAmount: 0 };
  await act(async () => lastOnChannel?.(ch));
  await advance(settleMs);
  getUserMedia.mockResolvedValue(stream);
  await act(async () => (hud.onToggleMic as () => void)());
  await act(async () => (hud.onGrab as () => void)());
  expect(micIndicator()).not.toBeNull();
  expect(keyReachesBrowser("Tab")).toBe(false);
  return ch;
}

const releasedAfterVerdict = () => {
  expect(track.stopped).toBe(true);
  expect(micIndicator()).toBeNull();
  expect(keyReachesBrowser("Tab")).toBe(true);
  expect(keyReachesBrowser("Enter")).toBe(true);
};
const stillLive = () => {
  expect(track.stopped).toBe(false);
  expect(micIndicator()).not.toBeNull();
  expect(keyReachesBrowser("Tab")).toBe(false);
};
const refused = () =>
  mintSignalingToken.mockRejectedValue(
    new ApiError(409, "session_not_reconnectable", "session is not reconnectable"),
  );
const failed = { phase: "failed", attempt: 0, maxAttempts: 3, message: "signaling: session not found or already ended" };

beforeEach(() => {
  // These tests capture by hand (onGrab); #647's auto-capture at the reveal is off here and
  // covered in SessionPage.immersive.test.tsx.
  localStorage.setItem("quasar.display.preferences", JSON.stringify({ scalingMode: "contain", launchImmersive: false }));
  vi.clearAllMocks();
  lastOnChannel = null;
  lastOnRecovery = null;
  lastTransport = null;
  telemetryListener = null;
  constructed = 0;
  hud = {};
  blockNavigate = false;
  track.stopped = false;
  getUserMedia.mockImplementation(() => new Promise<MediaStream>((r) => (grantMic = r)));
  vi.stubGlobal("navigator", { ...navigator, mediaDevices: { getUserMedia } });
  Object.defineProperty(window, "isSecureContext", { value: true, configurable: true });
  currentSession = makeSession();
  getSession.mockImplementation(async () => ({ session: currentSession }));
  mintSignalingToken.mockResolvedValue({ signaling: { url: "wss://x", token: "y" } });
  vi.useFakeTimers({ shouldAdvanceTime: true });
});

afterEach(() => {
  delete (Element.prototype as unknown as { requestPointerLock?: unknown }).requestPointerLock;
  delete (document as unknown as { exitPointerLock?: unknown }).exitPointerLock;
  Object.defineProperty(document, "pointerLockElement", { value: null, configurable: true });
  vi.useRealTimers();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

describe("SessionPage — a session that is over for this page releases the mic and input (#524)", () => {
  it("access revoked: the banner's keys and the mic are released while the channel is still open", async () => {
    await streamingWithMicAndCapture();
    currentSession = makeSession({ state: "stopped", stop_reason: "entitlement_revoked" });
    await advance(5_500);
    expect(screen.getByText("Your access to this app was removed")).not.toBeNull();
    releasedAfterVerdict();
    expect(detachMicTrack).toHaveBeenCalled();
  });

  it("game exited: the page goes back to the library, no recovery banner (#726)", async () => {
    await streamingWithMicAndCapture();
    expect(screen.queryByTestId("library")).toBeNull();
    currentSession = makeSession({ state: "stopped", state_detail: "game exited" });
    await advance(5_500);
    expect(screen.getByTestId("library")).not.toBeNull();
    expect(screen.queryByText("Connection recovery stopped")).toBeNull();
  });

  it("game exited, found through the dropped connection's poll instead of the health tick", async () => {
    await streamingWithMicAndCapture();
    currentSession = makeSession({ state: "stopped", state_detail: "game exited" });
    await act(async () => lastOnRecovery?.(failed));
    await advance(100);
    expect(screen.getByTestId("library")).not.toBeNull();
    expect(screen.queryByText("Connection recovery stopped")).toBeNull();
  });

  // The agent says why on `stopping`, before the container stop finishes, and that is the
  // row a poll sees while the stream is dropping.
  it("game exited, read while the agent is still stopping: the health tick goes to the library", async () => {
    await streamingWithMicAndCapture();
    currentSession = makeSession({ state: "stopping", state_detail: "game exited" });
    await advance(5_500);
    expect(screen.getByTestId("library")).not.toBeNull();
  });

  it("game exited, read while the agent is still stopping: the dropped connection's poll goes to the library", async () => {
    await streamingWithMicAndCapture();
    currentSession = makeSession({ state: "stopping", state_detail: "game exited" });
    await act(async () => lastOnRecovery?.(failed));
    await advance(100);
    expect(screen.getByTestId("library")).not.toBeNull();
    expect(screen.queryByText("Connection recovery stopped")).toBeNull();
  });

  // #753: the agent says `bye` right after the `stopping` row, long before the stream stalls.
  it("game exited, the host's bye: the library at once, before the health tick and with no banner", async () => {
    await streamingWithMicAndCapture();
    currentSession = makeSession({ state: "stopping", state_detail: "game exited" });
    const polls = getSession.mock.calls.length;
    await act(async () => lastTransport?.onHostBye?.());
    await advance(50);
    expect(getSession.mock.calls.length).toBe(polls + 1);
    expect(screen.getByTestId("library")).not.toBeNull();
    expect(screen.queryByText("Recovering connection")).toBeNull();
  });

  // #748: the stall fires first, the end-reason read lands a few ms later; the banner must
  // never paint in between.
  it("game exit: a stall just before the end read paints no banner", async () => {
    await streamingWithMicAndCapture();
    await act(async () => lastOnRecovery?.({ ...failed, phase: "reconnecting", message: "Reconnecting (1/3)…" }));
    await advance(30);
    expect(screen.queryByText("Recovering connection")).toBeNull();
    currentSession = makeSession({ state: "stopping", state_detail: "game exited" });
    await act(async () => lastTransport?.onHostBye?.());
    await advance(50);
    expect(screen.getByTestId("library")).not.toBeNull();
    expect(screen.queryByText("Recovering connection")).toBeNull();
  });

  it("a real stall still shows the banner, after the grace", async () => {
    await streamingWithMicAndCapture();
    await act(async () => lastOnRecovery?.({ ...failed, phase: "reconnecting", message: "Reconnecting (1/3)…" }));
    await advance(100);
    expect(screen.queryByText("Recovering connection")).toBeNull();
    await advance(600);
    expect(screen.getByText("Recovering connection")).not.toBeNull();
  });

  it("game exited before the reveal: an earlier stopping read does not hold the loader's card", async () => {
    currentSession = makeSession({ state_detail: "app booting" });
    renderPage();
    await advance(1_000);
    currentSession = makeSession({ state: "stopping", state_detail: "tearing down" });
    await advance(1_500);
    expect(screen.getByText("The session ended before it started")).not.toBeNull();
    expect(screen.queryByTestId("library")).toBeNull();
    currentSession = makeSession({ state: "stopped", state_detail: "game exited" });
    await advance(1_500);
    expect(screen.getByTestId("library")).not.toBeNull();
    expect(screen.queryByText("The session ended before it started")).toBeNull();
  });

  it("app_exited crash before the reveal: shows the launch-failure card with the error message and stays off the library (#1772)", async () => {
    currentSession = makeSession({
      revision: 1,
      state: "running",
      launch_phase: "ready",
      ready_to_reveal: true,
    });
    renderPage();
    await advance(1_000);
    currentSession = makeSession({
      revision: 2,
      state: "failed",
      end_reason: "app_exited",
      failure_code: null,
      error_message: "app exited with code 139",
    });
    await advance(5_500);
    expect(screen.getByText("The launch failed")).not.toBeNull();
    expect(screen.getByText("app exited with code 139")).not.toBeNull();
    expect(screen.queryByTestId("library")).toBeNull();
  });

  it("app_exited after the reveal: returns to the library as game closed (#1772)", async () => {
    await streamingWithMicAndCapture();
    currentSession = makeSession({
      revision: 2,
      state: "failed",
      end_reason: "app_exited",
      failure_code: null,
      error_message: "app exited with code 139",
    });
    await advance(5_500);
    expect(screen.getByTestId("library")).not.toBeNull();
    expect(screen.queryByText("The launch failed")).toBeNull();
    expect(screen.queryByText("Connection recovery stopped")).toBeNull();
  });

  it("host lost", async () => {
    await streamingWithMicAndCapture();
    currentSession = makeSession({ state: "failed", state_detail: "host_lost" });
    await advance(5_500);
    expect(screen.getByText("Host went offline")).not.toBeNull();
    expect(track.stopped).toBe(true);
    expect(keyReachesBrowser("Tab")).toBe(true);
  });

  it("taken over by another tab", async () => {
    await streamingWithMicAndCapture();
    await act(async () => lastOnRecovery?.({ ...failed, phase: "superseded", message: "opened in another tab" }));
    releasedAfterVerdict();
  });

  it("the control plane reports a failed launch", async () => {
    await streamingWithMicAndCapture("app booting");
    currentSession = makeSession({ state: "failed", state_detail: "boom", error_message: "boom" });
    await advance(1_500);
    releasedAfterVerdict();
  });

  it("recovery failed and the input channel closed: the media path is dead", async () => {
    const ch = await streamingWithMicAndCapture();
    refused();
    await act(async () => {
      ch.onclose?.();
      lastOnRecovery?.(failed);
    });
    await advance(100);
    expect(track.stopped).toBe(true);
    expect(micIndicator()).toBeNull();
  });

  it("a mic permission prompt open when the verdict lands cannot turn the mic on afterwards", async () => {
    currentSession = makeSession();
    renderPage();
    await advance(1_000);
    await act(async () => lastOnChannel?.({ readyState: "open", onclose: null, send() {}, bufferedAmount: 0 }));
    await act(async () => (hud.onToggleMic as () => void)());
    expect(getUserMedia).toHaveBeenCalledTimes(1);

    currentSession = makeSession({ state: "stopped", stop_reason: "entitlement_revoked" });
    await advance(5_500);
    await act(async () => grantMic(stream));

    expect(track.stopped).toBe(true);
    expect(micIndicator()).toBeNull();
    expect(attachMicTrack).not.toHaveBeenCalled();
    expect(screen.queryByText("Microphone failed")).toBeNull();
  });
});

describe("SessionPage — an ordinary stop is not a game exit (#726)", () => {
  it("any other stop keeps the recovery banner and stays on the page (#726)", async () => {
    await streamingWithMicAndCapture();
    currentSession = makeSession({ state: "stopped", state_detail: "peer disconnected: WebRTC data channel closed" });
    await advance(5_500);
    refused();
    await act(async () => lastOnRecovery?.(failed));
    await advance(600);
    expect(screen.getByText("Connection recovery stopped")).not.toBeNull();
    expect(screen.queryByTestId("library")).toBeNull();
  });

  // #812: with the input channel gone the page has no Exit, so "Back to library" must not wait
  // out the 500 ms grace the other recovery banners get.
  it("recovery failed and the input channel closed: Back to library shows with no gap (#812)", async () => {
    const ch = await streamingWithMicAndCapture();
    refused();
    await act(async () => {
      ch.onclose?.();
      lastOnRecovery?.(failed);
    });
    await advance(50);
    expect(screen.queryByTestId("hud")).toBeNull();
    expect(screen.getByText("Connection recovery stopped")).not.toBeNull();
    expect(screen.getByRole("button", { name: "Back to library" })).not.toBeNull();
  });

  // The runtime re-seats on `failed`: with the channel open the picture still plays and Exit is on screen.
  it("recovery failed with the input channel still open keeps the grace (#812)", async () => {
    await streamingWithMicAndCapture();
    refused();
    await act(async () => lastOnRecovery?.(failed));
    await advance(100);
    expect(screen.queryByText("Connection recovery stopped")).toBeNull();
    await advance(600);
    expect(screen.getByText("Connection recovery stopped")).not.toBeNull();
  });

  // The trade-off: with the channel gone the banner paints before the end-reason read lands, then goes.
  it("recovery failed, channel closed, game exit read still in flight: the banner shows, then the library (#812)", async () => {
    const ch = await streamingWithMicAndCapture();
    refused();
    let land!: () => void;
    getSession.mockImplementation(
      () => new Promise((r) => { land = () => r({ session: makeSession({ state: "stopping", state_detail: "game exited" }) }); }),
    );
    await act(async () => {
      ch.onclose?.();
      lastOnRecovery?.(failed);
    });
    await advance(50);
    expect(screen.getByText("Connection recovery stopped")).not.toBeNull();
    await act(async () => land());
    await advance(50);
    expect(screen.getByTestId("library")).not.toBeNull();
    expect(screen.queryByText("Connection recovery stopped")).toBeNull();
  });

  // The two terms of the banner condition: both are only visible once the grace has run out.
  it("a game exit keeps the recovery banner off even after the grace (#812)", async () => {
    blockNavigate = true;
    await streamingWithMicAndCapture();
    await act(async () => lastOnRecovery?.({ ...failed, phase: "reconnecting", message: "Reconnecting (1/3)…" }));
    await advance(600);
    expect(screen.getByText("Recovering connection")).not.toBeNull();
    currentSession = makeSession({ state: "stopping", state_detail: "game exited" });
    await act(async () => lastTransport?.onHostBye?.());
    await advance(50);
    expect(screen.queryByText("Recovering connection")).toBeNull();
  });

  it("an explicit stop keeps the recovery banner off even after the grace (#812)", async () => {
    stopSession.mockReturnValue(new Promise(() => {}));
    await streamingWithMicAndCapture();
    await act(async () => lastOnRecovery?.({ ...failed, phase: "reconnecting", message: "Reconnecting (1/3)…" }));
    await advance(600);
    expect(screen.getByText("Recovering connection")).not.toBeNull();
    await act(async () => (hud.onStop as () => void)());
    await advance(50);
    expect(screen.queryByText("Recovering connection")).toBeNull();
  });

  it("a bye from a session that still reads running leaves the page as it is (#753)", async () => {
    await streamingWithMicAndCapture();
    await act(async () => lastTransport?.onHostBye?.());
    await advance(50);
    expect(screen.queryByTestId("library")).toBeNull();
    stillLive();
  });
});

describe("SessionPage — a session that may still be streaming keeps the mic and input (#524)", () => {
  it("signalling gave up (unreachable, recovery failed) with the input channel open", async () => {
    const ch = await streamingWithMicAndCapture();
    refused();
    await act(async () => lastOnRecovery?.(failed));
    await advance(600);
    expect(screen.getByText("Connection recovery stopped")).not.toBeNull();
    stillLive();

    // The channel closing is what says the media path went too.
    await act(async () => ch.onclose?.());
    await advance(100);
    expect(track.stopped).toBe(true);
    expect(micIndicator()).toBeNull();
  });

  it("recovery in flight (degraded, signaling-lost)", async () => {
    await streamingWithMicAndCapture();
    // Without a latched pcConnected the runtime would re-seat, which resets the mic by design.
    mintSignalingToken.mockReturnValue(new Promise(() => {}));
    await act(async () => lastOnRecovery?.({ ...failed, phase: "degraded", message: "Network path interrupted" }));
    stillLive();
    await act(async () => lastOnRecovery?.({ ...failed, phase: "signaling-lost", message: "signaling closed (1006)" }));
    stillLive();
  });
});

describe("SessionPage — work still in flight when the verdict lands cannot undo it (#524)", () => {
  const openChannel = () =>
    act(async () => lastOnChannel?.({ readyState: "open", onclose: null, send() {}, bufferedAmount: 0 }));
  const revoke = () => {
    currentSession = makeSession({ state: "stopped", stop_reason: "entitlement_revoked" });
    return advance(5_500);
  };

  it("a takeover during a replacement-token mint discards the mint: no new transport", async () => {
    let resolveMint: (v: unknown) => void = () => {};
    mintSignalingToken.mockReturnValue(new Promise((r) => (resolveMint = r)));
    renderPage();
    await advance(1_000);
    // Before media connects, signalling loss re-seats through a mint.
    await act(async () => lastOnRecovery?.({ ...failed, phase: "signaling-lost", message: "signaling closed (1006)" }));
    expect(mintSignalingToken).toHaveBeenCalledTimes(1);
    await act(async () => lastOnRecovery?.({ ...failed, phase: "superseded", message: "opened in another tab" }));
    await act(async () => resolveMint({ signaling: { url: "wss://x", token: "y" } }));
    await advance(100);
    expect(constructed).toBe(1);
  });

  it("a takeover during the mint's backoff ends the retries", async () => {
    mintSignalingToken.mockRejectedValue(new ApiError(503, "unavailable", "control plane unavailable"));
    renderPage();
    await advance(1_000);
    await act(async () => lastOnRecovery?.({ ...failed, phase: "signaling-lost", message: "signaling closed (1006)" }));
    await advance(100);
    expect(mintSignalingToken).toHaveBeenCalledTimes(1);
    await act(async () => lastOnRecovery?.({ ...failed, phase: "superseded", message: "opened in another tab" }));
    await advance(30_000);
    expect(mintSignalingToken).toHaveBeenCalledTimes(1);
    expect(constructed).toBe(1);
  });

  it("a Pointer Lock grant that lands after the release is handed back", async () => {
    let grant: () => void = () => {};
    Object.defineProperty(Element.prototype, "requestPointerLock", {
      value: () => new Promise<void>((r) => (grant = r)),
      configurable: true,
      writable: true,
    });
    const exitPointerLock = vi.fn(() => {
      Object.defineProperty(document, "pointerLockElement", { value: null, configurable: true });
      document.dispatchEvent(new Event("pointerlockchange"));
    });
    Object.defineProperty(document, "exitPointerLock", { value: exitPointerLock, configurable: true });

    currentSession = makeSession();
    renderPage();
    await advance(1_000);
    await openChannel();
    await advance(3_000);
    await act(async () => (hud.onGrab as () => void)());
    await revoke();
    expect(screen.getByText("Your access to this app was removed")).not.toBeNull();

    await act(async () => {
      Object.defineProperty(document, "pointerLockElement", {
        value: document.querySelector("video"),
        configurable: true,
      });
      document.dispatchEvent(new Event("pointerlockchange"));
      grant();
    });

    expect(exitPointerLock).toHaveBeenCalled();
    expect(keyReachesBrowser("Tab")).toBe(true);
    expect(keyReachesBrowser("Enter")).toBe(true);
  });

  it("a sender attach that resolves after the verdict leaves the mic off and detaches the track", async () => {
    let resolveAttach: () => void = () => {};
    attachMicTrack.mockImplementationOnce(() => new Promise<void>((r) => (resolveAttach = r)));
    getUserMedia.mockResolvedValue(stream);
    currentSession = makeSession();
    renderPage();
    await advance(1_000);
    await openChannel();
    await advance(3_000);
    await act(async () => (hud.onToggleMic as () => void)());
    expect(attachMicTrack).toHaveBeenCalledTimes(1);

    await revoke();
    expect(track.stopped).toBe(true);
    detachMicTrack.mockClear();
    await act(async () => resolveAttach());

    expect(micIndicator()).toBeNull();
    expect(detachMicTrack).toHaveBeenCalled();
  });
});

describe("SessionPage — a session that is over for this page draws no HUD (#529)", () => {
  const summonChord = () =>
    document.dispatchEvent(
      new KeyboardEvent("keydown", { code: "KeyQ", key: "Q", ctrlKey: true, altKey: true, shiftKey: true, bubbles: true }),
    );
  const openChannel = () =>
    act(async () => lastOnChannel?.({ readyState: "open", onclose: null, send() {}, bufferedAmount: 0 }));
  const gone = () => {
    expect(screen.queryByTestId("hud")).toBeNull();
    expect(screen.queryByRole("button", { name: "Session menu" })).toBeNull();
    hudOpen.mockClear();
    summonChord();
    expect(hudOpen).not.toHaveBeenCalled();
  };
  const present = () => {
    expect(screen.queryByTestId("hud")).not.toBeNull();
    expect(screen.queryByRole("button", { name: "Session menu" })).not.toBeNull();
    hudOpen.mockClear();
    summonChord();
    expect(hudOpen).toHaveBeenCalled();
  };

  it("streaming: the HUD, the summon button and the chord are there", async () => {
    currentSession = makeSession();
    renderPage();
    await advance(1_000);
    await openChannel();
    await advance(3_000);
    present();
  });

  it("access revoked mid-stream: only the banner's button is left", async () => {
    currentSession = makeSession();
    renderPage();
    await advance(1_000);
    await openChannel();
    await advance(3_000);
    present();
    currentSession = makeSession({ state: "stopped", stop_reason: "entitlement_revoked" });
    await advance(5_500);
    expect(screen.getByText("Your access to this app was removed")).not.toBeNull();
    gone();
    expect(screen.getAllByRole("button").map((b) => b.textContent)).toEqual(["Back to library"]);
  });

  const TAKEN = "This session moved to another tab";
  const onlyWayBack = async () => {
    expect(screen.getAllByRole("button").map((b) => b.textContent)).toEqual(["Back to library"]);
    fireEvent.click(screen.getByRole("button", { name: "Back to library" }));
    await advance(100);
    // The other tab owns the session: nothing here may stop it.
    expect(stopSession).not.toHaveBeenCalled();
  };

  it("taken over by another tab, after the loader is gone: the notice and the way back, no HUD", async () => {
    currentSession = makeSession();
    renderPage();
    await advance(1_000);
    await openChannel();
    await advance(3_000);
    present();
    await act(async () => lastOnRecovery?.({ ...failed, phase: "superseded", message: "opened in another tab" }));
    await advance(100);
    expect(screen.getByText(TAKEN)).not.toBeNull();
    gone();
    await onlyWayBack();
  });

  it("taken over after signalling gave up with the channel open: the HUD goes, the notice replaces the recovery banner", async () => {
    currentSession = makeSession();
    renderPage();
    await advance(1_000);
    await openChannel();
    await advance(3_000);
    refused();
    const rc = new RecoveryController({ onRetry: () => {}, onState: (st) => lastOnRecovery?.(st as never) });
    await act(async () => rc.terminal("signaling: session not found or already ended"));
    await advance(600);
    expect(screen.getByText("Connection recovery stopped")).not.toBeNull();
    present();

    await act(async () => rc.superseded("opened in another tab"));
    await advance(100);
    expect(screen.getByText(TAKEN)).not.toBeNull();
    expect(screen.queryByText("Connection recovery stopped")).toBeNull();
    gone();
    await onlyWayBack();
  });

  it("signalling gave up with the input channel open: still streaming, so the HUD stays", async () => {
    currentSession = makeSession();
    renderPage();
    await advance(1_000);
    await openChannel();
    await advance(3_000);
    refused();
    await act(async () => lastOnRecovery?.(failed));
    await advance(600);
    expect(screen.getByText("Connection recovery stopped")).not.toBeNull();
    present();
  });
});

// #527 — a takeover that lands after the page already gave up on the transport.
describe("SessionPage — a late takeover (#527)", () => {
  const TAKEN = "This session moved to another tab";
  const banners = () => document.querySelectorAll(".banner");
  /** The real controller feeding the page, so `failed` -> `superseded` is the real sequence. */
  const controller = () => new RecoveryController({ onRetry: () => {}, onState: (st) => lastOnRecovery?.(st as never) });

  it("after signalling gave up with the channel open: mic and input are released and the takeover is the verdict", async () => {
    await streamingWithMicAndCapture();
    refused();
    const rc = controller();
    await act(async () => rc.terminal("signaling: session not found or already ended"));
    await advance(600);
    expect(screen.getByText("Connection recovery stopped")).not.toBeNull();
    stillLive();

    await act(async () => rc.superseded("opened in another tab"));
    await act(async () => rc.superseded("opened in another tab"));
    await advance(100);

    expect(screen.getByText(TAKEN)).not.toBeNull();
    expect(screen.queryByText("Connection recovery stopped")).toBeNull();
    expect(banners().length).toBe(1);
    releasedAfterVerdict();
  });

  it("after a server verdict: the server's verdict stands", async () => {
    await streamingWithMicAndCapture();
    currentSession = makeSession({ state: "stopped", stop_reason: "entitlement_revoked" });
    await advance(5_500);
    await act(async () => controller().superseded("opened in another tab"));

    expect(screen.getByText("Your access to this app was removed")).not.toBeNull();
    expect(screen.queryByText(TAKEN)).toBeNull();
    expect(banners().length).toBe(1);
  });

  it("a plain mid-stream takeover, loader already gone, shows the notice and a way back", async () => {
    await streamingWithMicAndCapture();
    await act(async () => lastOnRecovery?.({ ...failed, phase: "superseded", message: "opened in another tab" }));
    await advance(100);

    expect(screen.getByText(TAKEN)).not.toBeNull();
    expect(banners().length).toBe(1);
    fireEvent.click(screen.getByRole("button", { name: "Back to library" }));
    await advance(100);
    expect(screen.queryByText(TAKEN)).toBeNull();
  });

  it("never leaves a terminal state with no notice: failed, then superseded", async () => {
    await streamingWithMicAndCapture();
    refused();
    const rc = controller();
    await act(async () => rc.terminal("Peer connection failed (DTLS)"));
    await advance(600);
    expect(banners().length).toBe(1);
    await act(async () => rc.superseded("opened in another tab"));
    await advance(100);
    expect(banners().length).toBe(1);
  });
});

// #529 — a held verdict (takeover, access removed) is the only banner and the only
// action: a Stop from the decoder or health banner would end a session another tab
// owns. Without a verdict (recovery merely failed) the session is still the user's.
describe("SessionPage — a held verdict is the only banner (#529)", () => {
  const TAKEN = "This session moved to another tab";
  const DECODER = "This stream isn’t supported on your device";
  const HEALTH = "Stream quality is unsustainable on your network";
  const stream = async () => {
    currentSession = makeSession();
    renderPage();
    await advance(1_000);
    const ch: Channel = { readyState: "open", onclose: null, send() {}, bufferedAmount: 0 };
    await act(async () => lastOnChannel?.(ch));
    await advance(3_000);
    return ch;
  };
  const decoderLatches = async () => {
    await act(async () => telemetryListener?.({ clientHealth: "client_unsupported", framesDecodedTotal: 0, bytesReceivedTotal: 0 }));
    await advance(100);
    expect(screen.getByText(DECODER)).not.toBeNull();
  };
  const takeover = async () => {
    await act(async () => lastOnRecovery?.({ ...failed, phase: "superseded", message: "opened in another tab" }));
    await advance(100);
  };
  const onlyTheVerdict = async () => {
    expect(screen.getByText(TAKEN)).not.toBeNull();
    expect(screen.queryByText(DECODER)).toBeNull();
    expect(screen.queryByText(HEALTH)).toBeNull();
    expect(document.querySelectorAll(".banner").length).toBe(1);
    expect(screen.getAllByRole("button").map((b) => b.textContent)).toEqual(["Back to library"]);
    expect(stopSession).not.toHaveBeenCalled();
  };

  it("decoder banner latched, then a takeover: only the takeover banner", async () => {
    await stream();
    await decoderLatches();
    await takeover();
    await onlyTheVerdict();
  });

  it("decoder and health notices up, then a takeover: only the takeover banner", async () => {
    await stream();
    await decoderLatches();
    currentSession = makeSession({ health_state: "unsustainable" });
    await advance(5_500);
    expect(screen.getByText(HEALTH)).not.toBeNull();
    await takeover();
    await onlyTheVerdict();
  });

  it("no verdict, recovery failed with the channel gone: the decoder banner keeps its Stop", async () => {
    const ch = await stream();
    await decoderLatches();
    refused();
    await act(async () => {
      ch.onclose?.();
      lastOnRecovery?.(failed);
    });
    await advance(600);
    expect(screen.getByText("Connection recovery stopped")).not.toBeNull();
    expect(screen.getByText(DECODER)).not.toBeNull();
    expect(screen.getAllByRole("button", { name: "Stop" }).length).toBeGreaterThan(0);
  });

  it("a swap finishing under a held verdict raises no toast next to the notice", async () => {
    await stream();
    await act(async () => swapToast?.("Now playing Elsewhere."));
    expect(screen.queryByText(/Now playing/)).not.toBeNull();
    await takeover();
    expect(screen.queryByText(/Now playing/)).toBeNull();
    await act(async () => swapToast?.("Now playing Again."));
    expect(screen.queryByText(/Now playing/)).toBeNull();
  });
});

// #449 — an app that exits before its first frame closes the session; the page sees
// the transport die and a 409 on the replacement mint, which is not a network fault.
describe("SessionPage — an app that exits early is not a network problem (#449)", () => {
  const APP_EXIT = "The app exited before producing any video";
  const NETWORK = "Could not reach the stream";
  const exited = () =>
    makeSession({
      state: "failed",
      state_detail: "app booting",
      failure_code: "app_exited_early",
      error_message: "the app exited with code 1 before producing any video.",
      app_log_tail: "Vulkan loader failed",
    });
  const bootingPage = async () => {
    currentSession = makeSession({ state: "running", state_detail: "app booting" });
    renderPage();
    await advance(1_000);
  };
  const mintRefused = async () => {
    refused();
    await act(async () => lastOnRecovery?.(failed));
    await advance(100);
  };

  it("the refused mint lands first, then the session reads failed: no network card in between", async () => {
    await bootingPage();
    await mintRefused();
    expect(screen.queryByText(NETWORK)).toBeNull();

    currentSession = exited();
    await advance(1_500);

    expect(screen.getByText(APP_EXIT)).not.toBeNull();
    expect(screen.getByText(/exited with code 1/)).not.toBeNull();
    expect(screen.queryByText(NETWORK)).toBeNull();
  });

  it("the refused mint lands first and the reason poll it triggers already reads failed", async () => {
    await bootingPage();
    currentSession = exited();
    // No launch-poll tick falls inside this window: only pollEndReason can deliver the verdict.
    await mintRefused();

    expect(screen.getByText(APP_EXIT)).not.toBeNull();
    expect(screen.queryByText(NETWORK)).toBeNull();
  });

  it("the poll reads failed first, then the mint is refused: the verdict stands", async () => {
    await bootingPage();
    currentSession = exited();
    await advance(1_500);
    expect(screen.getByText(APP_EXIT)).not.toBeNull();

    await mintRefused();

    expect(screen.getByText(APP_EXIT)).not.toBeNull();
    expect(screen.queryByText(NETWORK)).toBeNull();
  });

  it("a session that still reads running when the mint says it ended waits for the reason", async () => {
    await bootingPage();
    await mintRefused();
    await advance(3_000);
    expect(screen.queryByText(NETWORK)).toBeNull();

    currentSession = makeSession({ state: "stopped" });
    await advance(1_500);
    expect(screen.queryByText(NETWORK)).toBeNull();
    expect(screen.getByText("The session ended before it started")).not.toBeNull();
  });

  it("any other refusal of the mint is still a network problem", async () => {
    await bootingPage();
    mintSignalingToken.mockRejectedValue(new ApiError(403, "forbidden", "not yours"));
    await act(async () => lastOnRecovery?.(failed));
    await advance(100);
    expect(screen.getByText(NETWORK)).not.toBeNull();
  });
});

// #449 — a launch verdict is loader copy. Latched after the loader is gone it would
// end the page's input with no banner to say why or to leave by.
describe("SessionPage — a launch verdict is held only until the loader's reveal begins (#449)", () => {
  const TAKEN = "This session moved to another tab";
  const ENDED = "The session ended before it started";
  const banners = () => document.querySelectorAll(".banner");
  const suspect = async () => {
    mintSignalingToken.mockReturnValue(new Promise(() => {}));
    await act(async () => lastOnRecovery?.({ ...failed, phase: "degraded", message: "Network path interrupted" }));
    await advance(100);
  };

  it("the session reads stopping while ICE degrades, then recovery returns: nothing is held and the controls stay", async () => {
    await streamingWithMicAndCapture();
    currentSession = makeSession({ state: "stopping", state_detail: "stop requested" });
    await suspect();
    await act(async () => lastOnRecovery?.({ ...failed, phase: "connected", message: "Connected" }));
    await advance(100);

    expect(screen.queryByText(ENDED)).toBeNull();
    expect(banners().length).toBe(0);
    expect(screen.getByTestId("hud")).not.toBeNull();
    stillLive();
  });

  it("the session reads failed mid-stream, then another tab takes it: the takeover is shown with a way back", async () => {
    await streamingWithMicAndCapture();
    currentSession = makeSession({ state: "failed", state_detail: "boom", failure_code: "app_exited_early", error_message: "boom" });
    await suspect();
    await act(async () => lastOnRecovery?.({ ...failed, phase: "superseded", message: "opened in another tab" }));
    await advance(100);

    expect(screen.getByText(TAKEN)).not.toBeNull();
    expect(banners().length).toBe(1);
    expect(screen.getByRole("button", { name: "Back to library" })).not.toBeNull();
  });

  // Whenever the page has let go of the session after the loader, something on it says why and offers a way out.
  const over: [string, () => Promise<void>][] = [
    ["access revoked", async () => {
      currentSession = makeSession({ state: "stopped", stop_reason: "entitlement_revoked" });
      await advance(5_500);
    }],
    ["taken over", async () => {
      await act(async () => lastOnRecovery?.({ ...failed, phase: "superseded", message: "opened in another tab" }));
    }],
    ["recovery failed, input channel closed", async () => {
      refused();
      await act(async () => lastOnRecovery?.(failed));
    }],
    ["stopped mid-stream, then recovery failed, input channel closed", async () => {
      currentSession = makeSession({ state: "stopped", state_detail: "stop requested" });
      refused();
      await act(async () => lastOnRecovery?.(failed));
    }],
    ["failed mid-stream, then recovery failed, input channel closed", async () => {
      currentSession = makeSession({ state: "failed", failure_code: "app_exited_early", error_message: "boom" });
      refused();
      await act(async () => lastOnRecovery?.(failed));
    }],
  ];
  it.each(over)("%s: input is released and a banner offers an action", async (name, reach) => {
    const ch = await streamingWithMicAndCapture();
    if (name.includes("channel closed")) await act(async () => ch.onclose?.());
    await reach();
    await advance(600);

    expect(keyReachesBrowser("Tab")).toBe(true);
    expect(document.querySelectorAll(".banner button").length).toBeGreaterThan(0);
  });
});

// The loader is inert from about 1,180 ms into its 1,400 ms reveal, so a verdict
// that lands inside the handoff has nothing to show it either.
describe("SessionPage — the loader's handoff holds no launch verdict (#449)", () => {
  const TAKEN = "This session moved to another tab";
  const ENDED = "The session ended before it started";
  const banners = () => document.querySelectorAll(".banner");
  const inHandoff = async () => {
    const ch = await streamingWithMicAndCapture("app presented", 220);
    expect(document.querySelector(".sl-root")).not.toBeNull();
    return ch;
  };
  const suspect = async () => {
    mintSignalingToken.mockReturnValue(new Promise(() => {}));
    await act(async () => lastOnRecovery?.({ ...failed, phase: "degraded", message: "Network path interrupted" }));
    await advance(100);
  };

  it("the session reads stopping inside the handoff, then recovery returns: nothing is held and the controls stay", async () => {
    await inHandoff();
    currentSession = makeSession({ state: "stopping", state_detail: "stop requested" });
    await suspect();
    await act(async () => lastOnRecovery?.({ ...failed, phase: "connected", message: "Connected" }));
    await advance(2_000);

    expect(document.querySelector(".sl-root")).toBeNull();
    expect(screen.queryByText(ENDED)).toBeNull();
    expect(banners().length).toBe(0);
    expect(screen.getByTestId("hud")).not.toBeNull();
    stillLive();
  });

  it("the session reads failed inside the handoff, then another tab takes it: the takeover is shown with a way back", async () => {
    await inHandoff();
    currentSession = makeSession({ state: "failed", state_detail: "boom", failure_code: "app_exited_early", error_message: "boom" });
    await suspect();
    await act(async () => lastOnRecovery?.({ ...failed, phase: "superseded", message: "opened in another tab" }));
    await advance(2_000);

    expect(screen.getByText(TAKEN)).not.toBeNull();
    expect(banners().length).toBe(1);
    expect(screen.getByRole("button", { name: "Back to library" })).not.toBeNull();
  });
});


describe("SessionPage — a verdict landing between the reveal's commit and its effects (#449)", () => {
  it("a stopping read that resolves before the reveal effect holds nothing, and the controls stay", async () => {
    vi.useRealTimers();
    await act(async () => { renderPage(); });
    expect(lastOnChannel).not.toBeNull();
    let deliver: ((s: {session: ReturnType<typeof makeSession>}) => void) | undefined;
    getSession.mockImplementationOnce(() => new Promise((resolve) => { deliver = resolve; }));
    await act(async () => lastOnRecovery?.({ ...failed, phase: "degraded", message: "Network path interrupted" }));
    expect(deliver).toBeTypeOf("function");
    let landedBeforeEffect = false;
    const observer = new MutationObserver(() => {
      const root = document.querySelector(".sl-root");
      if (!document.querySelector(".session-hint") && root && !root.classList.contains("is-locking") && deliver) {
        landedBeforeEffect = true;
                const fn = deliver;
        deliver = undefined;
        fn({ session: makeSession({ state: "stopping", state_detail: "stop requested" }) });
      }
    });
    observer.observe(document.body, { childList: true, subtree: true, attributes: true });
    vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", false);
    slowHudOnOpen = true;
    const ch: Channel = { readyState: "open", onclose: null, send() {}, bufferedAmount: 0 };
    lastOnChannel?.(ch);
    await new Promise((r) => setTimeout(r, 150));
    observer.disconnect();
    expect(landedBeforeEffect).toBe(true);
    await act(async () => lastOnRecovery?.({ ...failed, phase: "connected", message: "Connected" }));
    await new Promise((r) => setTimeout(r, 1_500));
    expect(document.querySelector(".sl-root")).toBeNull();
    expect(document.querySelectorAll(".banner").length).toBe(0);
    expect(screen.getByTestId("hud")).not.toBeNull();
  });
});


describe("SessionPage — the channel closing inside the reveal (#449)", () => {
  it("ignores an ordinary verdict read after the retract", async () => {
    const ch = await streamingWithMicAndCapture("app presented", 1_220);
    await act(async () => ch.onclose?.());
    currentSession = makeSession({ state: "stopping", state_detail: "stop requested" });
    mintSignalingToken.mockReturnValue(new Promise(() => {}));
    await act(async () => lastOnRecovery?.({ ...failed, phase: "degraded", message: "Network path interrupted" }));
    await advance(100);
    await act(async () => lastOnRecovery?.({ ...failed, phase: "connected", message: "Connected" }));
    const reopened: Channel = { readyState: "open", onclose: null, send() {}, bufferedAmount: 0 };
    await act(async () => lastOnChannel?.(reopened));
    await advance(2_000);
    expect(document.querySelector(".sl-root")).toBeNull();
    expect(document.querySelectorAll(".banner").length).toBe(0);
    expect(screen.getByTestId("hud")).not.toBeNull();
  });
});

// A late stopping read landing right as the reveal commits cannot hold an unshowable verdict.
describe("SessionPage — an overlapping launch poll cannot hold a verdict the reveal has made unshowable (#449)", () => {
  it("the reveal commits, then a stopping read lands before the poll's cleanup", async () => {
    vi.useRealTimers();
    currentSession = makeSession({ state_detail: "app booting" });
    await act(async () => { renderPage(true); });
    const ch: Channel = { readyState: "open", onclose: null, send() {}, bufferedAmount: 0 };
    await act(async () => lastOnChannel?.(ch));
    const pending: Array<(s: { session: ReturnType<typeof makeSession> }) => void> = [];
    getSession.mockImplementation(() => new Promise((resolve) => pending.push(resolve)));
    await new Promise((r) => setTimeout(r, 1_150));
    expect(pending.length).toBe(1);
    let committed = false;
    afterHudCommit = () => {
      committed = true;
      // Trigger a concurrent end-reason read (e.g. channel blip) while the reveal commits.
      ch.onclose?.();
    };
    vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", false);
    slowHudOnOpen = true;
    pending[0]({ session: makeSession({ state_detail: "app presented" }) });
    await new Promise((r) => setTimeout(r, 150));
    expect(committed).toBe(true);
    if (pending.length > 1) {
      pending[1]({ session: makeSession({ state: "stopping", state_detail: "stop requested" }) });
    }
    await new Promise((r) => setTimeout(r, 1_500));

    expect(document.querySelector(".sl-root")).toBeNull();
    expect(document.querySelectorAll(".banner").length).toBe(0);
    expect(screen.getByTestId("hud")).not.toBeNull();
  });
});

// The other half of the same invariant: the reveal does not begin while a verdict
// the page could not show afterwards is held.
describe("SessionPage — the reveal waits for a verdict only the loader can show (#449)", () => {
  const TAKEN = "This session moved to another tab";
  const banners = () => document.querySelectorAll(".banner");
  /** Channel open, one poll answers `newer`, and the returned fn delivers a late `app presented`. */
  async function heldThenLatePresented(newer: Record<string, unknown>) {
    currentSession = makeSession({ state_detail: "app booting" });
    renderPage();
    await advance(1_000);
    await act(async () => lastOnChannel?.({ readyState: "open", onclose: null, send() {}, bufferedAmount: 0 }));
    const pending: Array<(s: { session: ReturnType<typeof makeSession> }) => void> = [];
    getSession.mockImplementation(() => new Promise((resolve) => pending.push(resolve)));
    await advance(1_100);
    expect(pending.length).toBe(1);
    await act(async () => pending[0]({ session: makeSession(newer) }));
    await advance(1_100);
    expect(pending.length).toBe(2);
    return () => act(async () => pending[1]({ session: makeSession({ state_detail: "app presented" }) }));
  }

  it.each(["stopping", "stopped"])("ended is held on a %s read, then a late app-presented: the loader's card stays, with its button", async (state) => {
    const late = await heldThenLatePresented({ state, state_detail: "stop requested" });
    expect(screen.getByText("The session ended before it started")).not.toBeNull();
    await late();
    await advance(3_000);

    expect(document.querySelector(".sl-root")).not.toBeNull();
    expect(screen.getByText("The session ended before it started")).not.toBeNull();
    expect(screen.getByRole("button", { name: "Back to library" })).not.toBeNull();
  });

  it("failed is held, then a late app-presented: the loader's card stays, with its button", async () => {
    const late = await heldThenLatePresented({
      state: "failed",
      state_detail: "app booting",
      failure_code: "app_exited_early",
      error_message: "the app exited with code 1 before producing any video.",
    });
    await late();
    await advance(3_000);

    expect(document.querySelector(".sl-root")).not.toBeNull();
    expect(screen.getByText("The app exited before producing any video")).not.toBeNull();
    expect(screen.getByRole("button", { name: "Back to library" })).not.toBeNull();
  });

  it("a revoked access held before the reveal does not block it: the loader goes and the banner shows", async () => {
    const late = await heldThenLatePresented({ state: "stopped", stop_reason: "entitlement_revoked" });
    await late();
    await advance(3_000);

    expect(document.querySelector(".sl-root")).toBeNull();
    expect(screen.getByText("Your access to this app was removed")).not.toBeNull();
    expect(banners().length).toBe(1);
  });

  it("a takeover held before the reveal does not block it: the loader goes and the banner shows", async () => {
    const late = await heldThenLatePresented({ state: "running", state_detail: "app booting" });
    await act(async () => lastOnRecovery?.({ ...failed, phase: "superseded", message: "opened in another tab" }));
    await late();
    await advance(3_000);

    expect(document.querySelector(".sl-root")).toBeNull();
    expect(screen.getByText(TAKEN)).not.toBeNull();
    expect(banners().length).toBe(1);
  });
});

describe("SessionPage — a verdict that lands inside the reveal is on screen when the loader goes inert (#533)", () => {
  const LOCK_MS = 1_180;
  const banners = () => document.querySelectorAll(".banner");

  it.each([
    ["a takeover", { kind: "recovery" }, "This session moved to another tab"],
    ["a revoked access", { kind: "session" }, "Your access to this app was removed"],
  ])("%s: the banner replaces the loader's card at the lock, before the loader is removed", async (_name, how, title) => {
    currentSession = makeSession();
    renderPage();
    await advance(1_000);
    await act(async () => lastOnChannel?.({ readyState: "open", onclose: null, send() {}, bufferedAmount: 0 }));
    await advance(300);
    expect(document.querySelector(".sl-root")?.className).toContain("is-locking");
    if (how.kind === "recovery") {
      await act(async () => lastOnRecovery?.({ ...failed, phase: "superseded", message: "opened in another tab" }));
    } else {
      currentSession = makeSession({ state: "stopped", stop_reason: "entitlement_revoked" });
      refused();
      await act(async () => lastOnRecovery?.(failed));
    }
    await advance(LOCK_MS - 300 - 100);
    // Still locking: the loader carries the verdict, the page adds nothing.
    expect(banners().length).toBe(0);

    await advance(200);
    // Inert but not yet removed (1400 ms): the notice is the page's own banner.
    expect(document.querySelector(".sl-root")).not.toBeNull();
    expect(banners().length).toBe(1);
    expect(screen.getAllByRole("alert").map((el) => el.textContent)).toEqual([expect.stringContaining(title)]);
    expect(screen.queryByTestId("hud")).toBeNull();

    await advance(2_000);
    expect(document.querySelector(".sl-root")).toBeNull();
    expect(banners().length).toBe(1);
    expect(screen.getAllByRole("alert")).toHaveLength(1);
    expect(screen.queryByTestId("hud")).toBeNull();
  });
});

describe("SessionPage — the loader's card is the notice until the lock, the banner after (#533)", () => {
  const rootClass = () => document.querySelector(".sl-root")?.className;
  const exposedAlerts = () => screen.queryAllByRole("alert").map((el) => el.textContent ?? "");
  const TAKEN = "This session moved to another tab";

  async function reveal() {
    currentSession = makeSession();
    renderPage();
    await advance(1_000);
    await act(async () => lastOnChannel?.({ readyState: "open", onclose: null, send() {}, bufferedAmount: 0 }));
  }

  it("a normal reveal: no verdict classes at any step, one banner-free handoff", async () => {
    await reveal();
    await advance(500);
    expect(rootClass()).toBe("sl-root is-locking");
    await advance(700);
    expect(rootClass()).toBe("sl-root is-streaming");
    expect(document.querySelectorAll(".banner")).toHaveLength(0);
    await advance(300);
    expect(document.querySelector(".sl-root")).toBeNull();
  });

  it.each([300, 700])("a takeover held %i ms into the reveal: one readable alert at every step: card, then banner", async (held) => {
    await reveal();
    await advance(held);
    await act(async () => lastOnRecovery?.({ ...failed, phase: "superseded", message: "opened in another tab" }));
    await advance(100);
    // Locking: the loader's card is the notice (not hidden by the lock), no banner yet.
    expect(rootClass()).toBe("sl-root is-locking is-failed is-over");
    expect(exposedAlerts()).toEqual([expect.stringContaining(TAKEN)]);
    expect(document.querySelectorAll(".banner")).toHaveLength(0);
    expect(screen.queryByTestId("hud")).toBeNull();

    await advance(1_200 - held - 100);
    // Locked: the loader is inert and fading, the banner has the notice.
    expect(rootClass()).toBe("sl-root is-streaming is-failed is-over");
    expect(exposedAlerts()).toEqual([expect.stringContaining(TAKEN)]);
    expect(document.querySelectorAll(".banner")).toHaveLength(1);
    expect(screen.queryByTestId("hud")).toBeNull();

    await advance(1_000);
    expect(document.querySelector(".sl-root")).toBeNull();
    expect(exposedAlerts()).toEqual([expect.stringContaining(TAKEN)]);
    expect(screen.queryByTestId("hud")).toBeNull();
  });
});

// Amendment 42: the host refused this page's takeover; the session runs on.
describe("SessionPage — a refused takeover", () => {
  it("shows the host's reason on the launch screen and leaves without stopping the session", async () => {
    currentSession = makeSession({ state_detail: "app presented" });
    renderPage();
    await advance(1_000);
    await act(async () => lastTransport?.onTakeoverRefused?.("takeover_rate_limited"));
    expect(screen.getByText("Too many takeovers just now")).not.toBeNull();
    await act(async () => fireEvent.click(screen.getByRole("button", { name: /back to library/i })));
    await advance(50);
    expect(screen.getByTestId("library")).not.toBeNull();
    expect(stopSession).not.toHaveBeenCalled();
  });
});
