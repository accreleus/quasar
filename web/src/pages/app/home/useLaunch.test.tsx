import { act, renderHook, screen, waitFor } from "@testing-library/react";
import type { ReactNode } from "react";
import { MemoryRouter } from "react-router-dom";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import * as libraryApi from "../../../api/library";
import { ApiError } from "../../../api/client";
import type { App, ProfilesResponse } from "../../../api/types";
import { AuthContext, type AuthContextValue } from "../../../auth/context";
import { ToastProvider } from "../../../components/Toast";
import { useLaunch } from "./useLaunch";

vi.mock("../../../api/library");

const navigate = vi.fn();
vi.mock("react-router-dom", async (importOriginal) => ({
  ...(await importOriginal<typeof import("react-router-dom")>()),
  useNavigate: () => navigate,
}));

const app = { id: "app-1", name: "Portal" } as App;

function wrapper({ children }: { children: ReactNode }) {
  return (
    <MemoryRouter>
      <ToastProvider>{children}</ToastProvider>
    </MemoryRouter>
  );
}

function renderLaunch() {
  return renderHook(
    () =>
      useLaunch({
        token: "tok",
        apps: [app],
        liveSession: null,
        canDecodeH264: true,
        fetchProfiles: async () => null,
        revealDetail: () => {},
      }),
    { wrapper },
  );
}

describe("useLaunch PyroWave request", () => {
  const launched = {
    session: { id: "new-1", stream: { width: 1920, height: 1080, fps: 60, codec: "h264" } },
    signaling: { url: "ws://x", token: "t" },
  } as never;
  const body = () => vi.mocked(libraryApi.launchSession).mock.calls[0][1];
  beforeEach(() => {
    sessionStorage.clear();
    vi.mocked(libraryApi.launchSession).mockResolvedValue(launched);
  });
  afterEach(() => {
    sessionStorage.clear();
    vi.resetAllMocks();
  });

  it("asks for pyrowave and sends no codec when the pick says so", async () => {
    const { result } = renderLaunch();
    await act(async () => {
      await result.current.launchApp(app, "1080p60", undefined, true);
    });
    expect(body()).toEqual({ app_id: "app-1", mic: true, profile_id: "1080p60", pyrowave: true });
  });

  it("does not ask for it on an ordinary launch", async () => {
    const { result } = renderLaunch();
    await act(async () => {
      await result.current.launchApp(app, "1080p60", "h264");
    });
    expect(body()).not.toHaveProperty("pyrowave");
  });

  it("lets an explicit standard codec win over the remembered ?codec=pyrowave switch", async () => {
    sessionStorage.setItem("quasar.switch.codec", "pyrowave");
    const { result } = renderLaunch();
    await act(async () => {
      await result.current.launchApp(app, "1080p60", "av1");
    });
    expect(body()).toEqual({ app_id: "app-1", mic: true, profile_id: "1080p60", stream: { codec: "av1" } });
  });

  it("still applies the remembered ?codec=pyrowave switch to an Auto launch", async () => {
    sessionStorage.setItem("quasar.switch.codec", "pyrowave");
    const { result } = renderLaunch();
    await act(async () => {
      await result.current.launchApp(app, "1080p60");
    });
    expect(body()).toMatchObject({ pyrowave: true });
  });
});

describe("useLaunch waiting toast", () => {
  afterEach(() => vi.resetAllMocks());

  it("waits for a GPU that can encode the hand-picked codec (#304)", async () => {
    vi.mocked(libraryApi.launchSession).mockRejectedValue(
      new ApiError(503, "capacity_exhausted", "no free GPU can encode av1; try again shortly", undefined, undefined, 5),
    );
    const { result, unmount } = renderLaunch();

    act(() => {
      void result.current.launchApp(app, "1080p60", "av1");
    });

    expect(await screen.findByText("Waiting for a GPU that can encode AV1…")).toBeTruthy();
    await waitFor(() => expect(result.current.waitingReason).toBe("slot"));
    unmount(); // aborts the pending retry wait
  });

  it("keeps the slot copy when the launch carried no codec", async () => {
    vi.mocked(libraryApi.launchSession).mockRejectedValue(
      new ApiError(503, "capacity_exhausted", "all capacity is in use; try again shortly", undefined, undefined, 5),
    );
    const { result, unmount } = renderLaunch();

    act(() => {
      void result.current.launchApp(app, "1080p60");
    });

    expect(await screen.findByText("Waiting for a slot to free up…")).toBeTruthy();
    unmount();
  });
});

describe("useLaunch while the parked Steam restarts (#1163)", () => {
  afterEach(() => vi.resetAllMocks());

  it("retries quietly in the ordinary launching state, with no toast, until accepted", async () => {
    const launched = {
      session: { id: "new-1", stream: { width: 1920, height: 1080, fps: 60, codec: "h264" } },
      signaling: { url: "ws://x", token: "t" },
    } as never;
    vi.mocked(libraryApi.launchSession)
      .mockRejectedValueOnce(
        new ApiError(503, "capacity_exhausted", "restarting", undefined, undefined, 0, "steam_restarting"),
      )
      .mockResolvedValueOnce(launched);
    const { result } = renderLaunch();

    act(() => {
      void result.current.launchApp(app, "1080p60");
    });

    await waitFor(() => expect(libraryApi.launchSession).toHaveBeenCalledTimes(1));
    await waitFor(() => expect(result.current.launching).toBe(true));
    expect(result.current.waitingForSlot).toBe(false);
    expect(result.current.waitingReason).toBeNull();
    expect(screen.queryByText(/Waiting for a slot/)).toBeNull();
    expect(screen.queryByRole("status")).toBeNull();

    await waitFor(() => expect(navigate).toHaveBeenCalledWith("/app/session/new-1", expect.anything()), {
      timeout: 3000,
    });
    expect(libraryApi.launchSession).toHaveBeenCalledTimes(2);
    expect(screen.queryByText(/Waiting for a slot/)).toBeNull();
  });
});

describe("useLaunch idempotency key (#1866)", () => {
  const launched = {
    session: { id: "new-1", stream: { width: 1920, height: 1080, fps: 60, codec: "h264" } },
    signaling: { url: "ws://x", token: "t" },
  } as never;
  const key = (call: number) => vi.mocked(libraryApi.launchSession).mock.calls[call][3];
  afterEach(() => vi.resetAllMocks());

  it("sends the same key on its own retry of one launch", async () => {
    vi.mocked(libraryApi.launchSession)
      .mockRejectedValueOnce(
        new ApiError(503, "capacity_exhausted", "restarting", undefined, undefined, 0, "steam_restarting"),
      )
      .mockResolvedValueOnce(launched);
    const { result } = renderLaunch();

    act(() => {
      void result.current.launchApp(app, "1080p60");
    });

    await waitFor(() => expect(libraryApi.launchSession).toHaveBeenCalledTimes(2), { timeout: 3000 });
    expect(key(0)).toMatch(/^[A-Za-z0-9_-]{16,64}$/);
    expect(key(1)).toBe(key(0));
  });

  it("sends a fresh key for each launch the user asks for", async () => {
    vi.mocked(libraryApi.launchSession).mockRejectedValue(new ApiError(409, "conflict", "no"));
    const { result } = renderLaunch();

    await act(async () => {
      await result.current.launchApp(app, "1080p60");
    });
    await act(async () => {
      await result.current.launchApp(app, "1080p60");
    });

    expect(libraryApi.launchSession).toHaveBeenCalledTimes(2);
    expect(key(1)).not.toBe(key(0));
  });

  // GET /v1/me advertised launch_idempotency_v1.
  function renderLaunchWithCapability() {
    const auth: AuthContextValue = {
      status: "authenticated",
      user: null,
      token: "tok",
      isAdmin: false,
      sessionExpired: false,
      launchIdempotency: true,
      login: vi.fn(),
      claim: vi.fn(),
      logout: vi.fn(),
    };
    return renderHook(
      () =>
        useLaunch({
          token: "tok",
          apps: [app],
          liveSession: null,
          canDecodeH264: true,
          fetchProfiles: async () => null,
          revealDetail: () => {},
        }),
      {
        wrapper: ({ children }: { children: ReactNode }) => (
          <AuthContext.Provider value={auth}>{wrapper({ children })}</AuthContext.Provider>
        ),
      },
    );
  }

  it("repeats a POST that got no answer, with the same key, when the server advertises the capability", async () => {
    vi.mocked(libraryApi.launchSession)
      .mockRejectedValueOnce(new TypeError("Failed to fetch"))
      .mockResolvedValueOnce({ session: { id: "made-earlier" } } as never);
    const { result } = renderLaunchWithCapability();

    act(() => {
      void result.current.launchApp(app, "1080p60");
    });

    await waitFor(() => expect(navigate).toHaveBeenCalledWith("/app/session/made-earlier"), { timeout: 3000 });
    expect(libraryApi.launchSession).toHaveBeenCalledTimes(2);
    expect(key(1)).toBe(key(0));
  });

  it("does not repeat a POST that got no answer without the capability", async () => {
    vi.mocked(libraryApi.launchSession).mockRejectedValue(new TypeError("Failed to fetch"));
    const { result } = renderLaunch();

    await act(async () => {
      await result.current.launchApp(app, "1080p60");
    });

    expect(libraryApi.launchSession).toHaveBeenCalledTimes(1);
    expect(screen.getByText("Launch failed")).toBeTruthy();
  });

  it("joins the session a repeat names, which carries no signaling", async () => {
    vi.mocked(libraryApi.launchSession).mockResolvedValue({ session: { id: "made-earlier" } } as never);
    const { result } = renderLaunch();

    await act(async () => {
      await result.current.launchApp(app, "1080p60");
    });

    expect(navigate).toHaveBeenCalledWith("/app/session/made-earlier");
  });
});

describe("useLaunch when the home is on an offline host (#602)", () => {
  afterEach(() => vi.resetAllMocks());

  it("shows its own toast on the first refusal and does not retry", async () => {
    vi.mocked(libraryApi.launchSession).mockRejectedValue(
      new ApiError(503, "no_host_available", "raw", undefined, undefined, undefined, "home_host_unavailable"),
    );
    const { result } = renderLaunch();

    await act(async () => {
      await result.current.launchApp(app, "1080p60");
    });

    expect(screen.getByText("Your saves are on an offline host")).toBeTruthy();
    expect(libraryApi.launchSession).toHaveBeenCalledTimes(1);
    expect(result.current.waitingForSlot).toBe(false);
  });
});

describe("useLaunch while the previous session is stopping (#754)", () => {
  const previous = { id: "prev-1", app_id: "app-0" };
  const homeInUse = () => new ApiError(409, "home_in_use", "still shutting down", undefined, "prev-1");
  const launched = {
    session: { id: "new-1", stream: { width: 1920, height: 1080, fps: 60, codec: "h264" } },
    signaling: { url: "ws://x", token: "t" },
  } as never;
  const prior = (state: string) =>
    ({ session: { ...previous, state } }) as never;

  function renderWithPrevious() {
    return renderHook(
      () =>
        useLaunch({
          token: "tok",
          apps: [app, { id: "app-0", name: "Steam" } as App],
          liveSession: null,
          canDecodeH264: true,
          fetchProfiles: async () => null,
          revealDetail: () => {},
        }),
      { wrapper },
    );
  }

  afterEach(() => {
    vi.useRealTimers();
    vi.resetAllMocks();
    navigate.mockReset();
  });

  it("waits behind a closing step, then launches", async () => {
    vi.useFakeTimers();
    vi.mocked(libraryApi.launchSession).mockRejectedValueOnce(homeInUse()).mockResolvedValue(launched);
    vi.mocked(libraryApi.getSession).mockResolvedValue(prior("stopping"));
    const { result } = renderWithPrevious();

    await act(async () => {
      void result.current.launchApp(app);
      await vi.advanceTimersByTimeAsync(0);
    });
    expect(result.current.waitingReason).toBe("closing");
    expect(screen.getByText("Closing Steam…")).toBeTruthy();
    expect(libraryApi.launchSession).toHaveBeenCalledTimes(1);

    await act(async () => {
      await vi.advanceTimersByTimeAsync(1_000);
    });
    expect(libraryApi.launchSession).toHaveBeenCalledTimes(2);
    expect(navigate).toHaveBeenCalledWith("/app/session/new-1", expect.anything());
  });

  it("ends in an explained failure when the stop never finishes, at the 45 s budget", async () => {
    vi.useFakeTimers();
    vi.mocked(libraryApi.launchSession).mockRejectedValue(homeInUse());
    vi.mocked(libraryApi.getSession).mockResolvedValue(prior("stopping"));
    const { result } = renderWithPrevious();

    await act(async () => {
      void result.current.launchApp(app);
      await vi.advanceTimersByTimeAsync(44_500);
    });
    expect(result.current.waitingReason).toBe("closing");
    expect(screen.queryByText("Steam is taking too long to close")).toBeNull();

    await act(async () => {
      await vi.advanceTimersByTimeAsync(1_000);
    });
    expect(screen.getByText("Steam is taking too long to close")).toBeTruthy();
    expect(result.current.launching).toBe(false);
    expect(result.current.waitingReason).toBeNull();
    expect(navigate).not.toHaveBeenCalled();
  });

  it("retries when the holder finished between the 409 and the lookup", async () => {
    vi.useFakeTimers();
    vi.mocked(libraryApi.launchSession).mockRejectedValueOnce(homeInUse()).mockResolvedValue(launched);
    vi.mocked(libraryApi.getSession).mockResolvedValue(prior("stopped"));
    const { result } = renderWithPrevious();

    await act(async () => {
      void result.current.launchApp(app);
      await vi.advanceTimersByTimeAsync(1_000);
    });
    expect(libraryApi.launchSession).toHaveBeenCalledTimes(2);
    expect(navigate).toHaveBeenCalledWith("/app/session/new-1", expect.anything());
    expect(screen.queryByText("Portal is already running")).toBeNull();
  });

  it("keeps waiting through a failed lookup once the wait has started", async () => {
    vi.useFakeTimers();
    vi.mocked(libraryApi.launchSession)
      .mockRejectedValueOnce(homeInUse())
      .mockRejectedValueOnce(homeInUse())
      .mockResolvedValue(launched);
    vi.mocked(libraryApi.getSession)
      .mockResolvedValueOnce(prior("stopping"))
      .mockRejectedValueOnce(new ApiError(500, "internal", "boom"));
    const { result } = renderWithPrevious();

    await act(async () => {
      void result.current.launchApp(app);
      await vi.advanceTimersByTimeAsync(2_000);
    });
    expect(libraryApi.launchSession).toHaveBeenCalledTimes(3);
    expect(navigate).toHaveBeenCalledWith("/app/session/new-1", expect.anything());
    expect(screen.queryByText("Portal is already running")).toBeNull();
  });

  it("refuses when the very first lookup fails", async () => {
    vi.mocked(libraryApi.launchSession).mockRejectedValue(homeInUse());
    vi.mocked(libraryApi.getSession).mockRejectedValue(new ApiError(500, "internal", "boom"));
    const { result } = renderWithPrevious();

    await act(async () => {
      await result.current.launchApp(app);
    });
    expect(libraryApi.launchSession).toHaveBeenCalledTimes(1);
    expect(screen.getByText("Portal is already running")).toBeTruthy();
  });

  it("stops quietly when the page goes away mid-wait", async () => {
    vi.useFakeTimers();
    vi.mocked(libraryApi.launchSession).mockRejectedValue(homeInUse());
    vi.mocked(libraryApi.getSession).mockResolvedValue(prior("stopping"));
    const { result, unmount } = renderWithPrevious();

    await act(async () => {
      void result.current.launchApp(app);
      await vi.advanceTimersByTimeAsync(0);
    });
    expect(screen.getByText("Closing Steam…")).toBeTruthy();
    unmount();
    await vi.advanceTimersByTimeAsync(60_000);

    expect(libraryApi.launchSession).toHaveBeenCalledTimes(1);
    expect(screen.queryByText("Steam is taking too long to close")).toBeNull();
    expect(navigate).not.toHaveBeenCalled();
  });

  it("refuses a genuinely running session as before", async () => {
    vi.mocked(libraryApi.launchSession).mockRejectedValue(homeInUse());
    vi.mocked(libraryApi.getSession).mockResolvedValue(prior("running"));
    const { result } = renderWithPrevious();

    await act(async () => {
      await result.current.launchApp(app);
    });
    expect(libraryApi.launchSession).toHaveBeenCalledTimes(1);
    expect(result.current.waitingReason).toBeNull();
    expect(screen.getByText("Portal is already running")).toBeTruthy();
  });

  it("sends one launch for two clicks in the same turn", async () => {
    vi.useFakeTimers();
    vi.mocked(libraryApi.launchSession).mockRejectedValue(homeInUse());
    vi.mocked(libraryApi.getSession).mockResolvedValue(prior("stopping"));
    const { result, unmount } = renderWithPrevious();

    await act(async () => {
      void result.current.launchApp(app);
      void result.current.launchApp(app);
      await vi.advanceTimersByTimeAsync(0);
    });
    expect(libraryApi.launchSession).toHaveBeenCalledTimes(1);
    unmount();
  });
});

describe("useLaunch full screen on Play (#647)", () => {
  const PREFS = "quasar.display.preferences";
  let order: string[];
  let fsEl: Element | null;

  beforeEach(() => {
    order = [];
    fsEl = null;
    localStorage.removeItem(PREFS);
    Object.defineProperty(document, "fullscreenElement", { configurable: true, get: () => fsEl });
    document.documentElement.requestFullscreen = vi.fn(() => {
      order.push("fullscreen");
      return Promise.resolve();
    });
    document.exitFullscreen = vi.fn(() => Promise.resolve());
    Object.defineProperty(navigator, "keyboard", {
      configurable: true,
      value: { lock: vi.fn(() => (order.push("keyboard-lock"), Promise.resolve())), unlock: vi.fn() },
    });
  });
  afterEach(() => {
    // One test here switches to fake timers; a neighbour must not inherit them (#1411).
    vi.useRealTimers();
    vi.resetAllMocks();
    localStorage.removeItem(PREFS);
  });

  it("asks for full screen in the click, before the launch request", () => {
    vi.mocked(libraryApi.launchSession).mockImplementation(() => {
      order.push("launch-request");
      return new Promise(() => {});
    });
    const { result } = renderLaunch();
    act(() => {
      void result.current.launchApp(app);
    });
    expect(order).toEqual(["fullscreen", "launch-request"]);
  });

  it("quick launch spends the click before awaiting the profiles", () => {
    let profilesCalledAfter: string[] = [];
    const { result } = renderHook(
      () =>
        useLaunch({
          token: "tok",
          apps: [app],
          liveSession: null,
          canDecodeH264: true,
          fetchProfiles: () => {
            profilesCalledAfter = [...order];
            return new Promise(() => {});
          },
          revealDetail: () => {},
        }),
      { wrapper },
    );
    act(() => {
      void result.current.quickLaunch(app);
    });
    expect(profilesCalledAfter).toEqual(["fullscreen"]);
  });

  it("leaves full screen when the launch fails", async () => {
    vi.mocked(libraryApi.launchSession).mockImplementation(async () => {
      fsEl = document.documentElement;
      throw new ApiError(500, "internal", "boom");
    });
    const { result } = renderLaunch();
    await act(async () => {
      await result.current.launchApp(app);
    });
    expect(document.exitFullscreen).toHaveBeenCalled();
  });

  it("never takes Keyboard Lock at the click: capture owns it (#647 review)", () => {
    vi.mocked(libraryApi.launchSession).mockImplementation(() => new Promise(() => {}));
    const { result } = renderLaunch();
    act(() => {
      void result.current.launchApp(app);
    });
    expect(order).not.toContain("keyboard-lock");
  });

  it("leaves full screen when the page unmounts mid-launch", async () => {
    vi.mocked(libraryApi.launchSession).mockImplementation(() => new Promise(() => {}));
    document.documentElement.requestFullscreen = vi.fn(() => {
      fsEl = document.documentElement;
      return Promise.resolve();
    });
    const { result, unmount } = renderLaunch();
    act(() => {
      void result.current.launchApp(app);
    });
    unmount();
    await act(async () => {});
    expect(document.exitFullscreen).toHaveBeenCalled();
  });

  it("leaves full screen when the page unmounts during the profile check", async () => {
    // An eligible answer: without the guard, the unmounted page would go on to launch.
    const eligible = { recommended_id: "p", profiles: [{ id: "p", eligibility: "eligible" }] } as unknown as ProfilesResponse;
    let answer!: (v: ProfilesResponse) => void;
    document.documentElement.requestFullscreen = vi.fn(() => {
      fsEl = document.documentElement;
      return Promise.resolve();
    });
    const { result, unmount } = renderHook(
      () =>
        useLaunch({
          token: "tok",
          apps: [app],
          liveSession: null,
          canDecodeH264: true,
          fetchProfiles: () => new Promise((r) => (answer = r)),
          revealDetail: () => {},
        }),
      { wrapper },
    );
    act(() => {
      void result.current.quickLaunch(app);
    });
    unmount();
    await act(async () => answer(eligible));
    expect(document.exitFullscreen).toHaveBeenCalledTimes(1);
    expect(libraryApi.launchSession).not.toHaveBeenCalled();
  });

  it("setting off: no full screen", () => {
    localStorage.setItem(PREFS, JSON.stringify({ scalingMode: "contain", launchImmersive: false }));
    vi.mocked(libraryApi.launchSession).mockImplementation(() => new Promise(() => {}));
    const { result } = renderLaunch();
    act(() => {
      void result.current.launchApp(app);
    });
    expect(document.documentElement.requestFullscreen).not.toHaveBeenCalled();
    expect(order).toEqual([]);
  });

  /** A launch that lands: the response the page navigates with. */
  const landed = {
    session: { id: "new-1", stream: { width: 1920, height: 1080, fps: 60, codec: "h264" } },
    signaling: { url: "ws://x", token: "t" },
  } as never;

  /** The click's own grant, not a pre-set flag: the browser sets fullscreenElement
   *  when the request settles. */
  function grantAtTheClick() {
    document.documentElement.requestFullscreen = vi.fn(() => {
      fsEl = document.documentElement;
      return Promise.resolve();
    });
  }

  it("a launch that lands hands the full screen to the session page", async () => {
    // The route change unmounts the home page. What Play spent belongs to the session
    // page from then on, so the unmount must leave it: leaving it here takes the
    // player out of full screen the moment the picture arrives, and the reveal then
    // offers "Click to play" instead of capturing (#647).
    grantAtTheClick();
    vi.mocked(libraryApi.launchSession).mockResolvedValue(landed);
    const { result, unmount } = renderLaunch();
    await act(async () => {
      await result.current.launchApp(app, "1080p60");
    });
    expect(navigate).toHaveBeenCalledWith("/app/session/new-1", expect.anything());

    unmount();
    await act(async () => {});
    expect(document.exitFullscreen).not.toHaveBeenCalled();
  });

  it("a launch that lands after a capacity retry hands it over the same way", async () => {
    // The retry wait's own timer (#494) must be clear before the route change too: the
    // unmount treats a live one as an abandoned launch and leaves the full screen.
    grantAtTheClick();
    vi.useFakeTimers();
    vi.mocked(libraryApi.launchSession)
      .mockRejectedValueOnce(new ApiError(503, "capacity_exhausted", "full right now", undefined, undefined, 1))
      .mockResolvedValueOnce(landed);
    const { result, unmount } = renderLaunch();
    await act(async () => {
      void result.current.launchApp(app, "1080p60");
      await vi.advanceTimersByTimeAsync(0);
    });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(2_000);
    });
    expect(libraryApi.launchSession).toHaveBeenCalledTimes(2);
    expect(navigate).toHaveBeenCalledWith("/app/session/new-1", expect.anything());

    unmount();
    await act(async () => {});
    expect(document.exitFullscreen).not.toHaveBeenCalled();
  });
});

describe("useLaunch carries the URL switches from the library to a game page (#1216)", () => {
  const launched = {
    session: { id: "new-1", stream: { width: 1920, height: 1080, fps: 60, codec: "h264" } },
    signaling: { url: "ws://x", token: "t" },
  } as never;

  // The switches are read from window.location at launch and remembered from the router's
  // location, so a page at `url` sets both, as the browser router does.
  function atUrl(url: string) {
    window.history.replaceState({}, "", url);
    const { result, unmount } = renderHook(
      () =>
        useLaunch({
          token: "tok",
          apps: [app],
          liveSession: null,
          canDecodeH264: true,
          fetchProfiles: async () => null,
          revealDetail: () => {},
        }),
      {
        wrapper: ({ children }: { children: ReactNode }) => (
          <MemoryRouter initialEntries={[url]}>
            <ToastProvider>{children}</ToastProvider>
          </MemoryRouter>
        ),
      },
    );
    return { result, unmount };
  }

  async function launchedRequest(url: string) {
    const page = atUrl(url);
    await act(async () => {
      await page.result.current.launchApp(app, "1080p60");
    });
    page.unmount();
    return vi.mocked(libraryApi.launchSession).mock.lastCall?.[1];
  }

  beforeEach(() => {
    sessionStorage.clear();
    vi.mocked(libraryApi.launchSession).mockResolvedValue(launched);
  });
  afterEach(() => {
    vi.resetAllMocks();
    window.history.replaceState({}, "", "/");
  });

  it("starts on real timers, not the full-screen describe's fake ones (#1411)", () => {
    expect(vi.isFakeTimers()).toBe(false);
  });

  it("keeps ?codec=pyrowave set on the library page for a launch from the game page", async () => {
    atUrl("/app?codec=pyrowave").unmount();
    expect(await launchedRequest("/app/game/app-1")).toMatchObject({ pyrowave: true });
  });

  it("keeps ?transport= set on the library page for a launch from the game page", async () => {
    atUrl("/app?transport=webtransport").unmount();
    expect(await launchedRequest("/app/game/app-1")).toMatchObject({ transport: "webtransport" });
  });

  it("lets an explicit value in the game page URL replace the remembered one", async () => {
    atUrl("/app?codec=pyrowave&transport=webtransport").unmount();
    const req = await launchedRequest("/app/game/app-1?codec=h264&transport=webrtc");
    expect(req).toMatchObject({ transport: "webrtc" });
    expect(req).not.toHaveProperty("pyrowave");
  });

  it("sends neither switch from a fresh tab", async () => {
    const req = await launchedRequest("/app/game/app-1");
    expect(req).not.toHaveProperty("pyrowave");
    expect(req).not.toHaveProperty("transport");
  });
});
