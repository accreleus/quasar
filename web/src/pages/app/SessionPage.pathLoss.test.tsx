// Amendment 111 on the real page: SessionPage, its runtime, QuasarSession and RecoveryEpisode.
// Only the browser's objects, the API and the chrome around the video are doubles.

import { act, fireEvent, render, screen, within } from "@testing-library/react";
import { Link, MemoryRouter, Route, Routes } from "react-router-dom";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { ApiError } from "../../api/client";
import { ToastProvider } from "../../components/Toast";
import { ThemeProvider } from "../../settings/ThemeContext";
import { connect, installSignalingFakes, Pc, restoreSignalingFakes, Ws } from "./__fixtures__/signalingFakes";
import { SessionPage } from "./SessionPage";

const getSession = vi.fn();
const mintSignalingToken = vi.fn();
vi.mock("../../api/library", () => ({
  getSession: (...a: unknown[]) => getSession(...a),
  listApps: () => Promise.resolve({ items: [] }),
  stopSession: vi.fn(),
  mintSignalingToken: (...a: unknown[]) => mintSignalingToken(...a),
  updateSessionDisplay: vi.fn(),
}));
vi.mock("../../auth/context", () => ({ useAuth: () => ({ token: "t" }) }));
vi.mock("../../webrtc/telemetry", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../webrtc/telemetry")>()),
  SessionTelemetry: class {
    onUpdate() {}
    start() {}
    stop() {}
    setDecodeFailed() {}
  },
}));
vi.mock("../../webrtc/traceEvents", () => ({
  TraceEventEmitter: class {
    start() {}
    stop() {}
    emitPlayoutChanged() {}
    emitWebRtcStateChanged() {}
    emitFreezeDetected() {}
  },
}));
vi.mock("./hud/Hud", async () => {
  const { forwardRef } = await import("react");
  return { Hud: forwardRef(() => null) };
});

const session = (over: Record<string, unknown> = {}) => ({
  id: "s1",
  app_id: "a1",
  state: "running",
  state_detail: "app presented",
  error_message: null,
  failure_code: null,
  app_log_tail: null,
  started_at: null,
  stream: { width: 1920, height: 1080, fps: 60, bitrate_kbps: 20000 },
  ...over,
});
const advance = (ms = 0) => act(async () => void (await vi.advanceTimersByTimeAsync(ms)));

const LAUNCH = { signalingUrl: "wss://cp.test/v1/signal", signalingToken: "tok", appName: "Portal 2", appId: "a1", tier: "1920×1080@60" };

/** With no `state`, a page that was reloaded: it mints its own first token. */
const mount = (state?: typeof LAUNCH) =>
  render(
    <MemoryRouter initialEntries={[{ pathname: "/app/session/s1", state }]}>
      <ThemeProvider>
        <ToastProvider>
          <Link to="/app">leave</Link>
          <Routes>
            <Route path="/app/session/:id" element={<SessionPage />} />
            <Route path="/app" element={<div data-testid="library" />} />
          </Routes>
        </ToastProvider>
      </ThemeProvider>
    </MemoryRouter>,
  );

/** Streaming on the launch connections, with the loader gone; or, with no `offer`, waiting. */
async function streaming(offer = true) {
  const view = mount(LAUNCH);
  await advance(1_000);
  const ws = Ws.all[0];
  if (offer) await connect(ws, advance);
  else ws.open();
  await advance(); // render the reveal first: its timers start only then
  await advance(3_000);
  return { ws, unmount: view.unmount };
}

beforeEach(() => {
  mintSignalingToken.mockReset();
  vi.useFakeTimers({ shouldAdvanceTime: true });
  installSignalingFakes();
  getSession.mockImplementation(async () => ({ session: session() }));
  mintSignalingToken.mockResolvedValue({ signaling: { url: "wss://cp.test/v1/signal", token: "t2" } });
});
afterEach(() => {
  vi.useRealTimers();
  restoreSignalingFakes();
});

describe("SessionPage — leaving during a rebuild", () => {
  const leaving = {
    unmount: (unmount: () => void) => unmount(),
    navigation: () => fireEvent.click(screen.getByText("leave")),
  };
  const cases = (["unmount", "navigation"] as const).flatMap((how) => [
    { how, when: "the mint is pending", mint: () => new Promise(() => {}), sockets: 1 },
    { how, when: "the handshake is under way", mint: null, sockets: 2 },
  ]);

  it.each(cases)("$how while $when says bye once, then closes everything", async ({ how, mint, sockets }) => {
    if (mint) mintSignalingToken.mockImplementation(mint);
    const { ws, unmount } = await streaming();
    ws.get({ type: "transport_failed", pc: "video", reason: "ice_failed" });
    await advance(100);
    expect(Ws.all).toHaveLength(sockets);
    leaving[how](unmount);
    await advance(100);
    expect(ws.of("bye")).toHaveLength(1);
    expect(Ws.all.every((s) => s.readyState === Ws.CLOSED)).toBe(true);
    expect(Pc.all.every((pc) => pc.closed)).toBe(true);
  });
});

describe("SessionPage — a session that ended after the reveal without a reason of its own", () => {
  const leavable = () => {
    expect(screen.getByText("Connection recovery stopped").closest(".banner")?.textContent).toContain("The session has ended.");
    expect(screen.getByText("Back to library")).not.toBeNull();
    expect(screen.queryByText("Could not reach the stream")).toBeNull();
  };

  it("C14b: bye and then the socket's close leave a way out", async () => {
    const { ws } = await streaming();
    getSession.mockImplementation(async () => ({ session: session({ state: "stopped" }) }));
    await act(async () => ws.get({ type: "bye" }));
    await act(async () => ws.end(4404));
    await advance(1_000);
    leavable();
    expect(mintSignalingToken).not.toHaveBeenCalled();
  });

  it("C14b: so does a mint refused during a rebuild", async () => {
    const { ws } = await streaming();
    getSession.mockImplementation(async () => ({ session: session({ state: "stopped" }) }));
    mintSignalingToken.mockRejectedValue(new ApiError(409, "conflict", "session is not reconnectable"));
    ws.get({ type: "transport_failed", pc: "video", reason: "ice_failed" });
    await advance(1_000);
    leavable();
  });

  it.each(["stopped", "failed"])("so does a %s read while the rebuild's mints fail, and the mints stop", async (state) => {
    const { ws } = await streaming();
    mintSignalingToken.mockRejectedValue(new ApiError(503, "agent_not_connected", "the host agent is reconnecting; retry shortly"));
    ws.get({ type: "transport_failed", pc: "video", reason: "ice_failed" });
    await advance(1_500);
    getSession.mockImplementation(async () => ({ session: session({ state }) }));
    await advance(6_000);
    leavable();
    const mints = mintSignalingToken.mock.calls.length;
    await advance(120_000);
    expect(mintSignalingToken).toHaveBeenCalledTimes(mints);
    leavable();
  });
});

describe("SessionPage — a rebuild whose new track never shows a frame (#1861)", () => {
  it("holds the old picture, and the recovery limit still ends in a verdict over it", async () => {
    const { ws } = await streaming();
    const video = document.querySelector<HTMLVideoElement>("video.session-video")!;
    const held = document.querySelector<HTMLCanvasElement>("canvas.session-held-picture")!;
    expect(held.hidden).toBe(true);
    video.play = async () => {};
    Object.defineProperties(video, { readyState: { value: 4 }, videoWidth: { value: 1920 }, videoHeight: { value: 1080 } });
    held.getContext = (() => ({ drawImage() {} })) as never;

    ws.get({ type: "transport_failed", pc: "video", reason: "ice_failed" });
    await advance(100);
    const [replacement] = await connect(Ws.all.at(-1)!, advance);
    await act(async () => replacement.ontrack!({ track: { kind: "video" }, streams: [{}] }));
    expect(held.hidden).toBe(false);

    await advance(125_000);
    expect(held.hidden).toBe(false);
    expect(screen.getAllByText("Back to library").length).toBeGreaterThan(0);
  });
});

describe("SessionPage — while a rebuild fails to attach", () => {
  const PATH_LOST = { type: "transport_failed", pc: "video", reason: "ice_failed" };
  const cancelled = () => {
    expect(screen.getByText("Connection recovery stopped").closest(".banner")?.textContent).toContain("Recovery cancelled");
    expect(screen.getByRole("button", { name: "Back to library" })).not.toBeNull();
  };

  it("does not say that the stream is running", async () => {
    const { ws } = await streaming();
    ws.get({ type: "transport_failed", pc: "video", reason: "ice_failed" });
    await advance(100);
    for (let t = 0; t < 10; t++) {
      if (Ws.all.at(-1)!.readyState === 0) await act(async () => (Ws.all.at(-1)!.open(), Ws.all.at(-1)!.end(4500)));
      await advance(500);
    }
    const banner = screen.getByText("Recovering connection").closest(".banner");
    expect(banner?.textContent).toContain("Connection lost. Reconnecting…");
    expect(screen.queryByText(/Your stream is still running/)).toBeNull();

    // Re-seated, no media yet (#1853).
    const [mints, sockets] = [mintSignalingToken.mock.calls.length, Ws.all.length];
    fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
    await advance(60_000);
    expect(mintSignalingToken).toHaveBeenCalledTimes(mints);
    expect(Ws.all).toHaveLength(sockets);
    cancelled();
  });

  it("still offers Cancel on the recovery's own attempts", async () => {
    await streaming();
    await act(async () => Pc.all.at(-2)!.ice("disconnected"));
    await advance(6_000);
    expect(screen.getByRole("button", { name: "Cancel" })).not.toBeNull();
  });

  it("Cancel stops the recovery: no mint follows, and the banner says so (#1853)", async () => {
    await streaming();
    await act(async () => Pc.all.at(-2)!.ice("disconnected"));
    await advance(6_000);
    fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
    await advance(60_000);
    expect(mintSignalingToken).not.toHaveBeenCalled();
    expect(Ws.all).toHaveLength(1);
    cancelled();
  });

  it("Cancel is offered while a rebuild's mints fail, and stops them (#1853)", async () => {
    const { ws } = await streaming();
    mintSignalingToken.mockRejectedValue(new ApiError(503, "agent_not_connected", "the host agent is reconnecting; retry shortly"));
    await act(async () => ws.get(PATH_LOST)); // rendered before the clock moves, as in a browser
    await advance(5_000);
    expect(screen.getByText("Recovering connection").closest(".banner")?.textContent).toContain("Connection lost. Reconnecting…");
    const mints = mintSignalingToken.mock.calls.length;
    fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
    await advance(60_000);
    expect(mintSignalingToken).toHaveBeenCalledTimes(mints);
    expect(Ws.all).toHaveLength(1);
    cancelled();
  });

  it("keeps the banner and its Cancel once the rebuild is re-seated (#1853)", async () => {
    const { ws } = await streaming();
    await act(async () => ws.get(PATH_LOST));
    await advance(100);
    expect(Ws.all).toHaveLength(2); // its handshake is under way
    expect(screen.queryByText("Recovering connection")).toBeNull();
    await advance(1_000);
    expect(screen.getByText("Recovering connection").closest(".banner")?.textContent).toContain("Connection lost. Reconnecting…");
    fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
    await advance(60_000);
    expect(mintSignalingToken).toHaveBeenCalledTimes(1);
    expect(Ws.all).toHaveLength(2);
    expect(Ws.all[1].readyState).toBe(Ws.CLOSED);
    cancelled();
  });

  it("shows no banner for a rebuild that has video at once (#1853)", async () => {
    const { ws } = await streaming();
    await act(async () => ws.get(PATH_LOST));
    await connect(Ws.all[1], advance);
    await act(async () => void document.querySelector("video")!.dispatchEvent(new Event("loadeddata")));
    for (let t = 0; t < 20; t++) {
      expect(document.querySelector(".banner")).toBeNull();
      await advance(100);
    }
    expect(Ws.all).toHaveLength(2);
  });

  it("says stopped only once it has stopped (#1853)", async () => {
    const { ws } = await streaming();
    mintSignalingToken.mockRejectedValue(new ApiError(503, "agent_not_connected", "the host agent is reconnecting; retry shortly"));
    await act(async () => ws.get(PATH_LOST)); // rendered before the clock moves, as in a browser
    await advance(5_000);
    expect(screen.queryByText("Connection recovery stopped")).toBeNull();
    expect(screen.getByText("Recovering connection").closest(".banner")?.textContent).toContain("Connection lost. Reconnecting…");
    await advance(115_000);
    expect(screen.queryByText("Recovering connection")).toBeNull();
    expect(screen.getByText("Connection recovery stopped").closest(".banner")?.textContent).toContain("Reconnect failed");
  });
});

describe("SessionPage — a launch that has had no offer", () => {
  /** The page before the host's first offer, its socket lost and the host's agent away. */
  async function launching() {
    getSession.mockImplementation(async () => ({ session: session({ state: "starting", state_detail: null }) }));
    const page = await streaming(false);
    mintSignalingToken.mockRejectedValue(new ApiError(503, "agent_not_connected", "the host agent is reconnecting; retry shortly"));
    await act(async () => page.ws.end(1006));
    return page;
  }

  it("offers no Cancel under the loader (#1853)", async () => {
    await launching();
    await advance(6_000);
    expect(document.querySelector(".sl-root")).not.toBeNull();
    expect(screen.getByText("Recovering connection")).not.toBeNull();
    expect(screen.queryByRole("button", { name: "Cancel" })).toBeNull();
  });

  it("keeps attaching past the recovery limit while the session is starting", async () => {
    await launching();
    await advance(200_000);
    expect(screen.queryByText(/Reconnect failed/)).toBeNull();
    const mints = mintSignalingToken.mock.calls.length;
    await advance(17_000);
    expect(mintSignalingToken.mock.calls.length).toBeGreaterThan(mints);
  });

  it.each([
    ["failed", "The game image could not be started."],
    ["stopped", "The session ended before it started"],
  ])("ends as soon as the session read says %s, with no word from the mint", async (state, shown) => {
    await launching();
    await advance(150_000);
    getSession.mockImplementation(async () => ({
      session: session({ state, state_detail: null, error_message: state === "failed" ? shown : null }),
    }));
    await advance(2_000);
    const mints = mintSignalingToken.mock.calls.length;
    await advance(60_000);
    expect(mintSignalingToken).toHaveBeenCalledTimes(mints);
    expect(screen.getAllByText(shown, { exact: false }).length).toBeGreaterThan(0);
    expect(screen.queryByText("Could not reach the stream")).toBeNull();
  });

  it.each(["assigned", "running", "stopping"])("a %s read stops nothing", async (state) => {
    await launching();
    getSession.mockImplementation(async () => ({ session: session({ state, state_detail: null }) }));
    await advance(2_000);
    const mints = mintSignalingToken.mock.calls.length;
    await advance(35_000);
    expect(mintSignalingToken.mock.calls.length).toBeGreaterThan(mints);
  });

  it("a reload whose own first mint answers after the read said stopped attaches nothing", async () => {
    let grant!: (v: unknown) => void;
    mintSignalingToken.mockReturnValueOnce(new Promise((r) => (grant = r)));
    mount();
    await advance(500);
    expect(mintSignalingToken).toHaveBeenCalledTimes(1);
    getSession.mockImplementation(async () => ({ session: session({ state: "stopped", state_detail: null }) }));
    await advance(6_000);
    await act(async () => grant({ signaling: { url: "wss://cp.test/v1/signal", token: "late" } }));
    // At once, not at the next 5 s read.
    expect(Ws.all.map((s) => s.readyState)).toEqual([Ws.CLOSED]);
    await advance(60_000);
    expect(mintSignalingToken).toHaveBeenCalledTimes(1);
    expect(Ws.all).toHaveLength(1);
  });
});

describe("SessionPage — a frame the relay refused (#1879)", () => {
  it("during a launch, the loader says so and offers the library", async () => {
    getSession.mockImplementation(async () => ({ session: session({ state: "starting", state_detail: null }) }));
    const { ws } = await streaming(false);
    await act(async () => ws.end(1003, "unsupported SDP attribute"));
    await advance(60_000);
    const loader = within(screen.getByRole("alert", { name: "Session could not start" }));
    expect(loader.getByRole("heading", { name: "The server refused a message this browser sent" })).not.toBeNull();
    expect(loader.getByText("Another attempt would end the same way. Try another browser.")).not.toBeNull();
    expect(loader.getByText("1003: unsupported SDP attribute").className).toBe("sl-fail-detail");
    expect(loader.getByRole("button", { name: "Back to library" })).not.toBeNull();
    expect(screen.queryByText(/Check your network/)).toBeNull();
    expect(Ws.all).toHaveLength(1);
    expect(mintSignalingToken).not.toHaveBeenCalled();
  });

  it("after the reveal, the recovery banner says so and offers the library", async () => {
    const { ws } = await streaming();
    await act(async () => ws.end(1003, "unsupported SDP attribute"));
    await advance(60_000);
    const banner = screen.getByText("The server closed the connection").closest(".banner");
    expect(screen.queryByText("Connection recovery stopped")).toBeNull();
    expect(banner?.textContent).toContain("The server refused a message this browser sent. Another attempt would end the same way.");
    expect(banner?.textContent).toContain("(1003: unsupported SDP attribute)");
    fireEvent.click(screen.getByRole("button", { name: "Back to library" }));
    await advance();
    expect(screen.getByTestId("library")).not.toBeNull();
    expect(Ws.all).toHaveLength(1);
    expect(mintSignalingToken).not.toHaveBeenCalled();
  });
});
