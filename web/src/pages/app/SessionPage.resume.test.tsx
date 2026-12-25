// #524 — arriving at /app/session/{id} WITHOUT router state.
//
// Router state is written once, by the in-page launch flow. The home rail's
// live-card Resume, a bookmark, and a plain reload all carry none, and the page
// used to answer every one of them with a silent `navigate("/app")`. The
// building block for the right answer already existed:
// `POST /v1/sessions/{id}/signaling-token` mints a fresh single-use envelope
// for a session the caller may still attach to.
//
// What this file pins:
//   1. a session that is still alive is RESUMED — one GET, one mint, and the
//      runtime is handed the minted coordinates,
//   2. a session that is gone/terminal, or a mint the server refuses, bounces
//      WITH the server's own message,
//   3. the mint happens AT MOST ONCE. It is single-use, so a StrictMode double
//      effect that minted twice would burn the token the first mint is about
//      to connect with.

import { act, render, screen, waitFor } from "@testing-library/react";
import { MemoryRouter, Route, Routes, useLocation } from "react-router-dom";
import { StrictMode } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { SessionPage } from "./SessionPage";
import { ApiError } from "../../api/client";
import { ToastProvider } from "../../components/Toast";
import { ThemeProvider } from "../../settings/ThemeContext";

const getSession = vi.fn();
const stopSession = vi.fn();
const mintSignalingToken = vi.fn();
const mintTransportToken = vi.fn();
const updateSessionDisplay = vi.fn();
vi.mock("../../api/library", () => ({
  getSession: (...a: unknown[]) => getSession(...a),
  listApps: () => Promise.resolve({ items: [] }),
  stopSession: (...a: unknown[]) => stopSession(...a),
  mintSignalingToken: (...a: unknown[]) => mintSignalingToken(...a),
  mintTransportToken: (...a: unknown[]) => mintTransportToken(...a),
  updateSessionDisplay: (...a: unknown[]) => updateSessionDisplay(...a),
}));

/** The WebTransport runtimes the page built, so a resume's transport is observable. */
const wtRuntimes: Array<{ coords: unknown; pyrowave?: boolean }> = [];
vi.mock("./webTransportRuntime", async () => {
  const { IDLE_SNAPSHOT } = await import("./sessionRuntime");
  return {
    createWebTransportRuntime: (cfg: { coords: unknown; pyrowave?: boolean }) => {
      wtRuntimes.push({ coords: cfg.coords, pyrowave: cfg.pyrowave });
      return {
        getSnapshot: () => IDLE_SNAPSHOT,
        subscribe: () => () => {},
        start() {},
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

vi.mock("../../auth/context", () => ({ useAuth: () => ({ token: "t" }) }));

vi.mock("../../input/capture", () => ({
  setupCapture: () => ({
    cleanup: () => {},
    getMetrics: () => ({ pointerLocked: false, pads: [] }),
    syncKeyboardLock: () => {},
    engage: () => Promise.resolve({ mode: "pointer-lock" }),
    release: () => {},
  }),
  keyboardLockSupported: () => false,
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

/** Every `transport.fallback` reason this page reported, in order. */
const fallbackTraces: string[] = [];
vi.mock("../../webrtc/traceEvents", () => ({
  TraceEventEmitter: class {
    start() {}
    stop() {}
    emitPlayoutChanged() {}
    emitWebRtcStateChanged() {}
    emitFreezeDetected() {}
    emitTransportFallback(reason: string) {
      fallbackTraces.push(reason);
    }
  },
}));

/**
 * Every transport the runtime actually constructed. `requestOfferOnOpen` is the
 * 8th constructor argument and is recorded on purpose: a mock that dropped it
 * could not see the difference between a resume that asks the host to re-offer
 * and one that sits on a silent socket forever.
 */
const transports: Array<{ url: string; token: string; requestOfferOnOpen: boolean }> = [];
vi.mock("../../webrtc/session", () => ({
  QuasarSession: class {
    videoReceiver = null;
    onWebRtcStateChange: unknown;
    onAudioTrack: unknown;
    constructor(
      url: string,
      token: string,
      _onTrack: unknown,
      _onStatus: unknown,
      _onChannel: unknown,
      _initialPlayoutMs?: number,
      _onRecoveryState?: unknown,
      requestOfferOnOpen = false,
    ) {
      transports.push({ url, token, requestOfferOnOpen });
    }
    close() {}
    getStats() {
      return Promise.resolve({});
    }
    hasAbsCaptureTimeExtension() {
      return false;
    }
    hasMicSlot() {
      return false;
    }
    recoverMediaPath() {}
    mediaPathFlowing() {}
  },
}));

vi.mock("./SessionSwapController", () => ({
  SessionSwapController: ({
    children,
  }: {
    children: (p: { quickSwitch: null; swappingTo: null }) => React.ReactNode;
  }) => children({ quickSwitch: null, swappingTo: null }),
}));

function makeSession(overrides: Record<string, unknown> = {}) {
  return {
    id: "s1",
    app_id: "a1",
    state: "running",
    state_detail: "app presented",
    error_message: null,
    failure_code: null,
    app_log_tail: null,
    started_at: new Date().toISOString(),
    stream: { width: 1920, height: 1080, fps: 60, bitrate_kbps: 8000 },
    ...overrides,
  };
}

/** A path probe, so the bounce is asserted on the router rather than on a
 *  mocked navigate that would prove nothing about the real one. */
function PathProbe() {
  return <span data-testid="path">{useLocation().pathname}</span>;
}

/** Render at /app/session/s1 with NO router state — the #524 arrival. */
function renderResumed(strict = false) {
  const tree = (
    <MemoryRouter initialEntries={["/app/session/s1"]}>
      <ThemeProvider>
        <ToastProvider>
          <Routes>
            <Route
              path="/app/session/:id"
              element={
                <>
                  <SessionPage />
                  <PathProbe />
                </>
              }
            />
            <Route path="/app" element={<PathProbe />} />
          </Routes>
        </ToastProvider>
      </ThemeProvider>
    </MemoryRouter>
  );
  return render(strict ? <StrictMode>{tree}</StrictMode> : tree);
}

const settle = () => act(async () => void (await Promise.resolve()));

/** The coordinates `POST /v1/sessions/{id}/transport-token` mints for a WebTransport session. */
const WT = { url: "https://agent/wt", token: "wt-token", expires_at: "2026-11-16T12:01:00Z", cert_hashes: [] };

beforeEach(() => {
  transports.length = 0;
  wtRuntimes.length = 0;
  fallbackTraces.length = 0;
  sessionStorage.clear();
  getSession.mockResolvedValue({ session: makeSession() });
  mintTransportToken.mockResolvedValue({ transport_options: { webtransport: WT } });
  mintSignalingToken.mockResolvedValue({
    signaling: { url: "wss://host/v1/signal", token: "fresh-token" },
  });
  stopSession.mockResolvedValue(undefined);
  updateSessionDisplay.mockResolvedValue({ session: makeSession() });
});

afterEach(() => {
  vi.useRealTimers();
  vi.clearAllMocks();
});

describe("resuming a session with no router state (#524)", () => {
  it("mints fresh coordinates and connects instead of bouncing", async () => {
    renderResumed();
    await waitFor(() => expect(mintSignalingToken).toHaveBeenCalledWith("t", "s1"));
    await waitFor(() => expect(transports).toHaveLength(1));
    expect(transports[0]).toMatchObject({ url: "wss://host/v1/signal", token: "fresh-token" });
    // The old behaviour, gone: the page stays on the session route.
    expect(screen.getByTestId("path").textContent).toBe("/app/session/s1");
  });

  it("ASKS THE HOST TO RE-OFFER — a resume that only listens hangs forever", async () => {
    // The host made its one offer to the peer that is now gone. Without
    // `requestOfferOnOpen` (which `replacement: true` is the only route to)
    // the fresh socket opens, nothing arrives, and the loader spins until the
    // user gives up — the headline #524 case, passing every other assertion
    // in this file.
    renderResumed();
    await waitFor(() => expect(transports).toHaveLength(1));
    expect(transports[0].requestOfferOnOpen).toBe(true);
  });

  it("shows the launch loader while the mint is in flight", async () => {
    mintSignalingToken.mockImplementation(() => new Promise(() => {}));
    renderResumed();
    await settle();
    expect(document.querySelector(".sl-root")).toBeTruthy();
    expect(screen.getByTestId("path").textContent).toBe("/app/session/s1");
  });

  it("mints AT MOST ONCE — the token is single-use", async () => {
    renderResumed(true); // StrictMode: every effect body runs twice
    await waitFor(() => expect(mintSignalingToken).toHaveBeenCalled());
    await settle();
    expect(mintSignalingToken).toHaveBeenCalledTimes(1);
  });

  it("bounces WITH a message when the server refuses to reconnect", async () => {
    mintSignalingToken.mockRejectedValue(
      new ApiError(409, "conflict", "session is not reconnectable"),
    );
    renderResumed();

    await waitFor(() => expect(screen.getByTestId("path").textContent).toBe("/app"));
    // The server's own words — the point of the issue is that the old bounce
    // said nothing at all.
    expect(await screen.findByText(/session is not reconnectable/)).toBeInTheDocument();
  });

  it("bounces WITH a message when the session is already terminal", async () => {
    getSession.mockResolvedValue({ session: makeSession({ state: "stopped" }) });
    renderResumed();

    await waitFor(() => expect(screen.getByTestId("path").textContent).toBe("/app"));
    expect(await screen.findByText(/already ended/i)).toBeInTheDocument();
    // No point burning a single-use token on a dead session.
    expect(mintSignalingToken).not.toHaveBeenCalled();
  });

  // #516: the generic copy tells the user to relaunch an app they can no
  // longer open.
  it("says the access was removed when a revoke ended the session", async () => {
    getSession.mockResolvedValue({
      session: makeSession({ state: "stopped", stop_reason: "entitlement_revoked" }),
    });
    renderResumed();

    await waitFor(() => expect(screen.getByTestId("path").textContent).toBe("/app"));
    expect(await screen.findByText("Your access to this app was removed")).toBeInTheDocument();
    expect(screen.queryByText(/Launch it again/i)).not.toBeInTheDocument();
    expect(screen.queryByText(/Can't resume that session/)).not.toBeInTheDocument();
    expect(mintSignalingToken).not.toHaveBeenCalled();
  });

  it("asks why when the mint is refused, and says the access was removed", async () => {
    // The revoke lands between the read and the mint.
    let revoked = false;
    getSession.mockImplementation(async () => ({
      session: revoked
        ? makeSession({ state: "stopping", stop_reason: "entitlement_revoked" })
        : makeSession(),
    }));
    mintSignalingToken.mockImplementation(async () => {
      revoked = true;
      throw new ApiError(409, "session_not_reconnectable", "session is not reconnectable");
    });
    renderResumed();

    await waitFor(() => expect(screen.getByTestId("path").textContent).toBe("/app"));
    expect(await screen.findByText("Your access to this app was removed")).toBeInTheDocument();
    expect(screen.queryByText(/session is not reconnectable/)).not.toBeInTheDocument();
  });

  it("bounces WITH a message when the session is not there (or not yours)", async () => {
    getSession.mockRejectedValue(new ApiError(404, "not_found", "session not found"));
    renderResumed();

    await waitFor(() => expect(screen.getByTestId("path").textContent).toBe("/app"));
    expect(await screen.findByText(/no longer exists/i)).toBeInTheDocument();
    expect(mintSignalingToken).not.toHaveBeenCalled();
  });

  it("still waits out a session that has not finished starting", async () => {
    // pending/assigned/starting are NOT dead — the loader already renders
    // launch progress, so a deep link waits exactly as the launching tab does.
    getSession.mockResolvedValue({ session: makeSession({ state: "starting" }) });
    renderResumed();
    await waitFor(() => expect(mintSignalingToken).toHaveBeenCalled());
    expect(screen.getByTestId("path").textContent).toBe("/app/session/s1");
  });

  it("leaves a FAILED session to the loader's own failure verdict", async () => {
    // The poller renders the failure code's headline, the operator message and
    // the app log tail. A bounce here would race it and win with a generic
    // toast — on a page the user is no longer looking at.
    getSession.mockResolvedValue({
      session: makeSession({ state: "failed", failure_code: "app_exited_early" }),
    });
    renderResumed();
    await settle();
    await settle();
    expect(mintSignalingToken).not.toHaveBeenCalled();
    expect(screen.getByTestId("path").textContent).toBe("/app/session/s1");
    expect(screen.queryByText(/Can't resume that session/)).not.toBeInTheDocument();
  });

  it("says nothing once the user has already left", async () => {
    // Back during the GET/mint used to fire a toast AND a navigate("/app")
    // from an unmounted page — yanking the user off wherever they went.
    let reject: (e: unknown) => void = () => {};
    getSession.mockImplementation(() => new Promise((_, rej) => (reject = rej)));
    const { unmount } = renderResumed();
    await settle();
    unmount();
    reject(new ApiError(404, "not_found", "session not found"));
    await settle();
    expect(screen.queryByText(/no longer exists/i)).not.toBeInTheDocument();
  });
});

// #1415 — a reloaded session whose stream plan chose WebTransport came back over
// WebRTC with nothing said about it, which also dropped a PyroWave session to its
// standard codec for the rest of its life. The resume asks the session's own
// transport token route first; only when that is refused does it fall back, and
// then it says so.
describe("resuming a WebTransport session (#1415)", () => {
  it("resumes over WebTransport from the transport token, not WebRTC", async () => {
    getSession.mockResolvedValue({ session: makeSession({ transport: "webtransport" }) });
    renderResumed();

    await waitFor(() => expect(wtRuntimes).toHaveLength(1));
    expect(mintTransportToken).toHaveBeenCalledWith("t", "s1");
    expect(mintSignalingToken).not.toHaveBeenCalled();
    expect(wtRuntimes[0].coords).toEqual(WT);
    expect(transports).toHaveLength(0);
    expect(screen.getByTestId("path").textContent).toBe("/app/session/s1");
    expect(screen.queryByText(/over WebRTC/i)).not.toBeInTheDocument();
  });

  it("carries the session's PyroWave want across the resume", async () => {
    getSession.mockResolvedValue({
      session: makeSession({
        transport: "webtransport",
        pyrowave: { allowed: true, reason: null, wanted: true, active: true, used: true, target_kbps: 200_000, switch_reason: null },
      }),
    });
    renderResumed();

    await waitFor(() => expect(wtRuntimes).toHaveLength(1));
    expect(wtRuntimes[0].pyrowave).toBe(true);
  });

  it("a 409 transport_unavailable is a fallback like any other: recorded, said, and carried on over WebRTC", async () => {
    // control-api.md §transport-token: only this refusal means the session is no longer on
    // WebTransport. It must be recorded the way the runtime records a fallback (#1469 M1): the
    // `transport.fallback` trace, the reason a reload keeps, and the row the stats overlay shows.
    getSession.mockResolvedValue({ session: makeSession({ transport: "webtransport" }) });
    mintTransportToken.mockRejectedValue(
      new ApiError(409, "transport_unavailable", "the session's transport is webrtc"),
    );
    renderResumed();

    await waitFor(() => expect(transports).toHaveLength(1));
    expect(wtRuntimes).toHaveLength(0);
    expect(mintSignalingToken).toHaveBeenCalledWith("t", "s1");
    expect(transports[0].requestOfferOnOpen).toBe(true);
    // It says so the way every other fallback does, on the launch screen's own notice.
    expect(screen.getAllByText("Switching to WebRTC…").length).toBeGreaterThan(0);
    // `stream_lost` is §Transport fallback's reason for "a fresh transport token did not restore
    // it"; the API's own code travels in the cause instead, where the overlay's row shows it.
    expect(fallbackTraces).toEqual(["stream_lost"]);
    expect(sessionStorage.getItem("quasar.wt-fallback.s1")).toBe("stream_lost");
    expect(mintTransportToken).toHaveBeenCalledTimes(1); // not retryable: the answer is final
  });

  it("retries the contract's retryable 503 and stays on WebTransport when the agent comes back", async () => {
    // `503 agent_not_connected` is retryable "exactly as for the signaling token" (a host agent
    // reconnecting, or one that did not ack within 5 s). Treating it as a fallback would move a
    // WebTransport — or PyroWave — session onto WebRTC for good over a five-second delay.
    getSession.mockResolvedValue({
      session: makeSession({
        transport: "webtransport",
        pyrowave: { allowed: true, reason: null, wanted: true, active: true, used: true, target_kbps: 200_000, switch_reason: null },
      }),
    });
    mintTransportToken
      .mockRejectedValueOnce(new ApiError(503, "agent_not_connected", "the host agent did not acknowledge the token; retry shortly"))
      .mockResolvedValueOnce({ transport_options: { webtransport: WT } });
    renderResumed();

    await waitFor(() => expect(wtRuntimes).toHaveLength(1), { timeout: 5_000 });
    expect(mintTransportToken).toHaveBeenCalledTimes(2);
    expect(mintSignalingToken).not.toHaveBeenCalled();
    expect(transports).toHaveLength(0);
    expect(wtRuntimes[0]).toMatchObject({ coords: WT, pyrowave: true });
    expect(fallbackTraces).toEqual([]);
    expect(sessionStorage.getItem("quasar.wt-fallback.s1")).toBeNull();
    expect(screen.queryByText(/carries on over WebRTC/i)).not.toBeInTheDocument();
  });

  it("does not switch transports on the first 503: nothing is said or recorded while it retries", async () => {
    getSession.mockResolvedValue({ session: makeSession({ transport: "webtransport" }) });
    mintTransportToken.mockRejectedValue(new ApiError(503, "agent_not_connected", "retry shortly"));
    renderResumed();

    await waitFor(() => expect(mintTransportToken).toHaveBeenCalled());
    await new Promise((r) => setTimeout(r, 1_200)); // two retries into the budget
    expect(mintTransportToken.mock.calls.length).toBeGreaterThan(1);
    expect(mintSignalingToken).not.toHaveBeenCalled();
    expect(fallbackTraces).toEqual([]);
    expect(screen.queryByText(/carries on over WebRTC/i)).not.toBeInTheDocument();
  });

  it("gives up on WebRTC at a ~15 s wall-clock deadline, whatever each attempt also waited", async () => {
    // #1490: each attempt can also wait the server's 5 s agent-ack timeout, so the five
    // backoff delays alone ("about 15 s") kept the loader for ~45 s against a silent
    // agent. The budget is a deadline that this wait spends like a delay does.
    vi.useFakeTimers();
    getSession.mockResolvedValue({ session: makeSession({ transport: "webtransport" }) });
    // Every attempt refuses after the server's own 5 s agent-ack wait.
    mintTransportToken.mockImplementation(async () => {
      await new Promise((r) => setTimeout(r, 5_000));
      throw new ApiError(503, "agent_not_connected", "retry shortly");
    });
    renderResumed();

    // A tick for the GET, then the first mint.
    await settle();
    await settle();
    expect(mintTransportToken).toHaveBeenCalled();

    // Still inside the deadline: nothing said, recorded or switched.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(14_000);
    });
    expect(mintSignalingToken).not.toHaveBeenCalled();
    expect(fallbackTraces).toEqual([]);

    // By ~15 s of wall clock the budget is spent and the fallback happens — one
    // in-flight attempt may land past the deadline by its own 5 s ack wait (~20 s
    // worst case). The old code's five delays plus six 5 s acks was ~45 s, and the
    // replacement mint's 120 s budget was longer still, so this fails on both.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(3_000);
    });
    expect(mintTransportToken.mock.calls.length).toBeLessThanOrEqual(4);
    expect(mintSignalingToken).toHaveBeenCalledWith("t", "s1");
    expect(transports).toHaveLength(1);
    expect(fallbackTraces).toEqual(["stream_lost"]);
  }, 20_000);

  it("a spent budget re-reads the session: one that ended meanwhile says so, not a switch", async () => {
    // #1490: a spent 503 budget can mean the session ended while the agent was away, and
    // the last refusal does not say which. Claiming a fallback would then promise a WebRTC
    // connect whose own mint gets the same 503 — the "cannot reach the server" answer.
    vi.useFakeTimers();
    let ended = false;
    getSession.mockImplementation(async () => ({
      session: makeSession({
        transport: "webtransport",
        state: ended ? "stopped" : "running",
      }),
    }));
    mintTransportToken.mockRejectedValue(new ApiError(503, "agent_not_connected", "retry shortly"));
    // The WebRTC mint that the old fallback would try gets the same 503, which is what
    // made the page's "unreachable" verdict stand in for "already ended".
    mintSignalingToken.mockRejectedValue(new ApiError(503, "agent_not_connected", "retry shortly"));
    renderResumed();

    // A tick for the GET then the first mint; fake timers make `waitFor` unusable here.
    await settle();
    await settle();
    expect(mintTransportToken).toHaveBeenCalled();
    ended = true;
    await act(async () => {
      await vi.advanceTimersByTimeAsync(125_000);
    });

    expect(screen.getByTestId("path").textContent).toBe("/app");
    expect(screen.queryByText(/already ended/i)).toBeInTheDocument();
    expect(screen.queryByText(/Could not reach the stream/i)).not.toBeInTheDocument();
    expect(mintSignalingToken).not.toHaveBeenCalled();
    expect(fallbackTraces).toEqual([]);
    expect(sessionStorage.getItem("quasar.wt-fallback.s1")).toBeNull();
  }, 20_000);

  it("503 then 409: the agent comes back and answers that the transport really is gone", async () => {
    // Exactly one retry is spent on the 503, then the contract's final answer arrives.
    getSession.mockResolvedValue({ session: makeSession({ transport: "webtransport" }) });
    mintTransportToken
      .mockRejectedValueOnce(new ApiError(503, "agent_not_connected", "retry shortly"))
      .mockRejectedValueOnce(new ApiError(409, "transport_unavailable", "the session's transport is webrtc"));
    renderResumed();

    await waitFor(() => expect(transports).toHaveLength(1));
    expect(mintTransportToken).toHaveBeenCalledTimes(2);
    expect(mintSignalingToken).toHaveBeenCalledWith("t", "s1");
    expect(fallbackTraces).toEqual(["stream_lost"]);
    expect(wtRuntimes).toHaveLength(0);
  }, 10_000);

  it("503 then 404: a session that disappeared takes can't-resume, never a claimed switch", async () => {
    getSession.mockResolvedValue({ session: makeSession({ transport: "webtransport" }) });
    mintTransportToken
      .mockRejectedValueOnce(new ApiError(503, "agent_not_connected", "retry shortly"))
      .mockRejectedValueOnce(new ApiError(404, "not_found", "session not found"));
    renderResumed();

    await waitFor(() => expect(screen.getByTestId("path").textContent).toBe("/app"), { timeout: 5_000 });
    expect(await screen.findByText(/no longer exists/i)).toBeInTheDocument();
    expect(screen.queryByText(/Could not reach the server/i)).not.toBeInTheDocument();
    expect(mintSignalingToken).not.toHaveBeenCalled();
    expect(transports).toHaveLength(0);
    expect(fallbackTraces).toEqual([]);
    expect(sessionStorage.getItem("quasar.wt-fallback.s1")).toBeNull();
  }, 10_000);

  it("unmounting during the retry says and records nothing", async () => {
    vi.useFakeTimers();
    getSession.mockResolvedValue({ session: makeSession({ transport: "webtransport" }) });
    mintTransportToken.mockRejectedValue(new ApiError(503, "agent_not_connected", "retry shortly"));
    const { unmount } = renderResumed();

    await settle();
    await settle();
    expect(mintTransportToken).toHaveBeenCalled();
    unmount();
    await act(async () => {
      await vi.advanceTimersByTimeAsync(125_000);
    });
    expect(mintSignalingToken).not.toHaveBeenCalled();
    expect(transports).toHaveLength(0);
    expect(fallbackTraces).toEqual([]);
  }, 20_000);

  it("a 201 with no WebTransport coordinates is a synthetic 409: fallback, not a hang", async () => {
    // #1490: a broken server (or a plan with no WebTransport) must answer like
    // `transport_unavailable`, not leave the loader spinning on an empty object.
    getSession.mockResolvedValue({ session: makeSession({ transport: "webtransport" }) });
    mintTransportToken.mockResolvedValue({ transport_options: {} });
    renderResumed();

    await waitFor(() => expect(transports).toHaveLength(1));
    expect(mintTransportToken).toHaveBeenCalledTimes(1);
    expect(wtRuntimes).toHaveLength(0);
    expect(mintSignalingToken).toHaveBeenCalledWith("t", "s1");
    expect(fallbackTraces).toEqual(["stream_lost"]);
  }, 10_000);

  it("a 404 takes the page's own can't-resume path, and claims no transport switch", async () => {
    getSession.mockResolvedValue({ session: makeSession({ transport: "webtransport" }) });
    mintTransportToken.mockRejectedValue(new ApiError(404, "not_found", "session not found"));
    renderResumed();

    await waitFor(() => expect(screen.getByTestId("path").textContent).toBe("/app"));
    expect(await screen.findByText(/no longer exists/i)).toBeInTheDocument();
    expect(screen.queryByText(/carries on over WebRTC/i)).not.toBeInTheDocument();
    expect(fallbackTraces).toEqual([]);
    expect(sessionStorage.getItem("quasar.wt-fallback.s1")).toBeNull();
    expect(transports).toHaveLength(0);
  });

  it("a session that stopped meanwhile takes the can't-resume path, not a transport switch", async () => {
    getSession.mockResolvedValue({ session: makeSession({ transport: "webtransport" }) });
    mintTransportToken.mockRejectedValue(
      new ApiError(409, "session_not_reconnectable", "session is not reconnectable"),
    );
    renderResumed();

    await waitFor(() => expect(screen.getByTestId("path").textContent).toBe("/app"));
    expect(await screen.findByText(/session is not reconnectable/i)).toBeInTheDocument();
    expect(screen.queryByText(/carries on over WebRTC/i)).not.toBeInTheDocument();
    expect(fallbackTraces).toEqual([]);
  });

  it("a network failure says the server could not be reached, and never claims a switch", async () => {
    // The WebRTC path needs a mint too, so with the server unreachable it cannot succeed either:
    // switching transports would be a story about a connection that was never made. The page's
    // ordinary "could not reach the server" bounce is the honest answer, and it is what the
    // signaling-token resume already does for the same failure.
    getSession.mockResolvedValue({ session: makeSession({ transport: "webtransport" }) });
    mintTransportToken.mockRejectedValue(new TypeError("Failed to fetch"));
    renderResumed();

    await waitFor(() => expect(screen.getByTestId("path").textContent).toBe("/app"));
    expect(await screen.findByText(/Could not reach the server/i)).toBeInTheDocument();
    expect(screen.queryByText(/carries on over WebRTC/i)).not.toBeInTheDocument();
    expect(fallbackTraces).toEqual([]);
    expect(mintSignalingToken).not.toHaveBeenCalled();
    expect(transports).toHaveLength(0);
  });

  it("goes straight to WebRTC on a reload after a remembered fallback, asking for no transport token", async () => {
    sessionStorage.setItem("quasar.wt-fallback.s1", "connect_timeout");
    getSession.mockResolvedValue({ session: makeSession({ transport: "webtransport" }) });
    renderResumed();

    await waitFor(() => expect(transports).toHaveLength(1));
    expect(mintTransportToken).not.toHaveBeenCalled();
    expect(wtRuntimes).toHaveLength(0);
  });
});
