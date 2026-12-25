// The game page route. gameData is the real module, as a real install has it:
// no extras, no per-game settings, and no request for either.

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { MemoryRouter, Navigate, Route, Routes, useLocation } from "react-router-dom";
import { GamePageRoute } from "./GamePage";
import { AuthContext, type AuthContextValue } from "../../../auth/context";
import { LibraryCatalogProvider } from "../libraryCatalog";
import { ToastProvider } from "../../../components/Toast";
import * as libraryApi from "../../../api/library";
import { ApiError } from "../../../api/client";
import { PartialLoadError } from "../../../api/paginate";
import type { App } from "../../../api/types";

vi.mock("../../../api/library");
vi.mock("../../../api/home");
const gameData = vi.hoisted(() => ({ putGameSettings: vi.fn() }));
vi.mock("./gameData", async (orig) => ({ ...(await orig<typeof import("./gameData")>()), ...gameData }));
const caps = vi.hoisted(() => ({ h264: true, hevc: true, av1: true }));
vi.mock("../../../webrtc/capability", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../../webrtc/capability")>()),
  probeCodecs: () => ({ ...caps }),
}));

const mocked = vi.mocked(libraryApi);

const game = {
  id: "a1",
  name: "Portal 2",
  description: "A puzzle game.",
  kind: "game",
  cover_url: null,
  hero_url: null,
  parent_app_id: null,
  external_source: "",
  external_id: "",
  default_width: 1920,
  default_height: 1080,
  default_fps: 60,
  default_bitrate_kbps: 8000,
  default_profile_id: null,
  profile_policy: "inherit",
  favourite: false,
  enabled: true,
} as unknown as App;

type Reason = { code: string; message: string };
const rung = (id: string, codec: string, height: number, fps: number, kbps: number, position = 1, eligibility = "eligible", reasons: Reason[] = []) => ({
  id,
  display_name: id,
  codec,
  width: Math.round((height * 16) / 9),
  height,
  fps,
  nominal_bitrate_kbps: kbps,
  position,
  eligibility,
  reasons,
});
const launchProfile = (id: string, rungs: ReturnType<typeof rung>[], eligibility = "eligible", reasons: Reason[] = []) => ({
  id,
  display_name: id,
  description: "",
  nominal: { width: rungs[0].width, height: rungs[0].height, fps: rungs[0].fps, bitrate_kbps: rungs[0].nominal_bitrate_kbps },
  eligibility,
  reasons,
  rungs,
});
const response = (recommended: string, ...profiles: ReturnType<typeof launchProfile>[]) => ({
  recommended_id: recommended,
  confidence: "high",
  notes: [],
  profiles,
});

/** The recommendation (1440p60, AV1 then H.264) and one lower profile. */
const profiles = response(
  "p-1440",
  launchProfile("p-1440", [rung("1440-av1", "av1", 1440, 60, 12000, 1), rung("1440-h264", "h264", 1440, 60, 20000, 2)]),
  launchProfile("p-720", [rung("720-h264", "h264", 720, 60, 5000)]),
);

const launched = {
  session: { id: "s9", stream: { width: 2560, height: 1440, fps: 60, codec: "h264", playout0_ms: 50, mic: true } },
  signaling: { url: "wss://signal.test", token: "t" },
};

const auth: AuthContextValue = {
  status: "authenticated",
  user: { id: "u1", email: "a@b.c", username: "u", role: "user" } as never,
  token: "tok",
  isAdmin: false,
  sessionExpired: false,
  login: vi.fn(),
  claim: vi.fn(),
  logout: vi.fn(),
};

function Where() {
  const loc = useLocation();
  return <span data-testid="where">{loc.pathname}</span>;
}

function renderAt(path: string, over: Partial<AuthContextValue> = {}) {
  return render(
    <MemoryRouter initialEntries={[path]}>
      <AuthContext.Provider value={{ ...auth, ...over }}>
        <LibraryCatalogProvider>
          <ToastProvider>
            <Routes>
              <Route path="/app/game/:id" element={<GamePageRoute />} />
              <Route path="/app/library" element={<span>library</span>} />
              <Route path="/app/session/:id" element={<span>session</span>} />
            </Routes>
            <Where />
          </ToastProvider>
        </LibraryCatalogProvider>
      </AuthContext.Provider>
    </MemoryRouter>,
  );
}

const playButton = () => screen.getByRole("button", { name: /^(Play|Resume session)$/ });
const line = () => document.querySelector(".gp-stream-line")?.textContent ?? "";
const recLine = () => document.querySelector(".gp-rec")?.textContent ?? "";
const policy = (over: Record<string, unknown>) =>
  mocked.getProfilePreferences.mockResolvedValue({ ...prefsBase, ...over } as never);
const prefsBase = { default_profile_id: null, global_default_profile_id: null, user_overrides_allowed: true };
/** The radio checked in one of the sheet's columns. */
const checked = (sheet: HTMLElement, column: string) =>
  within(within(sheet).getByRole("radiogroup", { name: column }))
    .getAllByRole("radio")
    .find((r) => r.getAttribute("aria-checked") === "true")?.textContent ?? "";
const riskyRecommendation = () =>
  response(
    "p-1440",
    launchProfile("p-1440", [rung("1440-h264", "h264", 1440, 60, 20000)], "risky", [{ code: "bandwidth_too_low", message: "" }]),
    launchProfile("p-720", [rung("720-h264", "h264", 720, 60, 5000)]),
  );
const sent = (i = 0) => mocked.launchSession.mock.calls[i][1];
/** The usual menu plus a 4K profile this device cannot stream. */
const withIneligible4k = () =>
  response(
    "p-1440",
    ...profiles.profiles,
    launchProfile("p-4k", [rung("4k-h264", "h264", 2160, 60, 40000)], "ineligible", [{ code: "decode_height_too_low", message: "" }]),
  );

/** Render the page and wait until Play is live. */
async function ready(path = "/app/game/a1") {
  renderAt(path);
  await waitFor(() => expect(playButton()).toBeEnabled());
  // The selection seeds one flush after the profiles land.
  await act(async () => {});
}

/** Open Change; unless `checking`, wait for the preferences re-read it starts. */
async function openChange(checking = false) {
  fireEvent.click(screen.getByRole("button", { name: /Change/ }));
  await waitFor(() => expect(screen.getByRole("dialog", { name: "Launch options for Portal 2" })).toBeTruthy());
  const sheet = screen.getByRole("dialog", { name: "Launch options for Portal 2" });
  if (!checking) await waitFor(() => expect(within(sheet).queryByRole("button", { name: "Checking…" })).toBeNull());
  return sheet;
}

/** The next preferences read waits until `settle` is called. */
function deferPrefs() {
  let settle!: (over: Record<string, unknown>) => void;
  mocked.getProfilePreferences.mockReturnValueOnce(
    new Promise((r) => (settle = (over) => r({ ...prefsBase, ...over }))) as never,
  );
  return (over: Record<string, unknown>) => act(async () => settle(over));
}

const fetchSpy = vi.fn();

beforeEach(() => {
  cleanup();
  Object.assign(caps, { h264: true, hevc: true, av1: true });
  vi.resetAllMocks();
  vi.stubGlobal("fetch", fetchSpy);
  mocked.listApps.mockResolvedValue({ items: [game] } as never);
  mocked.getMySessions.mockResolvedValue({ items: [], next_cursor: null } as never);
  mocked.getProfiles.mockResolvedValue(profiles as never);
  policy({});
  mocked.favouriteApp.mockResolvedValue(undefined as never);
  mocked.launchSession.mockResolvedValue(launched as never);
});

afterEach(() => {
  vi.unstubAllGlobals();
});

describe("game page", () => {
  it("shows the game and Play, with a stream line that promises nothing Play does not send", async () => {
    await ready();
    expect(screen.getByRole("heading", { level: 1, name: "Portal 2" })).toBeVisible();
    expect(line()).toBe("Default settings (chosen by the server at launch)");
    // Names no selection under a line that says the server picks.
    expect(recLine()).toBe("The recommendation here is 1440p at 60 fps.");
    expect(screen.getByText("A puzzle game.")).toBeTruthy();
  });

  it("asks nothing of endpoints the control plane does not have", async () => {
    await ready();
    expect(fetchSpy).not.toHaveBeenCalled();
    // Nothing to show under About, history or related titles without them.
    expect(screen.queryByRole("heading", { name: "Your history" })).toBeNull();
    expect(screen.queryByRole("heading", { name: "More like this" })).toBeNull();
  });

  it("hides About when the catalogue has no description", async () => {
    mocked.listApps.mockResolvedValue({ items: [{ ...game, description: "" }] } as never);
    await ready();
    expect(screen.queryByRole("heading", { name: "About" })).toBeNull();
  });

  it("Play sends what Home's one-click Play sends: no profile, no codec", async () => {
    await ready();
    fireEvent.click(playButton());
    await waitFor(() => expect(mocked.launchSession).toHaveBeenCalledTimes(1));
    expect(sent()).toEqual({ app_id: "a1", mic: true });
    await waitFor(() => expect(screen.getByTestId("where").textContent).toBe("/app/session/s9"));
  });

  it("sends one launch for a double click", async () => {
    await ready();
    const play = playButton();
    // One batch, so the second click still sees `launching` false.
    act(() => {
      play.click();
      play.click();
    });
    await waitFor(() => expect(mocked.launchSession).toHaveBeenCalled());
    await act(async () => {});
    expect(mocked.launchSession).toHaveBeenCalledTimes(1);
  });

  it("with overrides off, offers no Change and Play sends no profile, even for a risky recommendation", async () => {
    policy({ user_overrides_allowed: false });
    mocked.launchSession.mockRejectedValue(new ApiError(503, "unavailable", "try later"));
    await ready();
    expect(screen.getByRole("button", { name: /Change/ })).toBeDisabled();
    expect(line()).toBe("Default settings (chosen by the server at launch)");
    expect(recLine()).toBe("An admin has disabled user profile overrides.");
    fireEvent.click(playButton());
    await waitFor(() => expect(mocked.launchSession).toHaveBeenCalledTimes(1));
    expect(sent()).toEqual({ app_id: "a1", mic: true });

    cleanup();
    mocked.launchSession.mockClear();
    mocked.getProfiles.mockResolvedValue(riskyRecommendation() as never);
    await ready();
    expect(screen.getByRole("button", { name: /Change/ })).toBeDisabled();
    fireEvent.click(playButton());
    await waitFor(() => expect(mocked.launchSession).toHaveBeenCalledTimes(1));
    expect(sent()).toEqual({ app_id: "a1", mic: true });
  });

  it("a Change that changes nothing launches what Play launches", async () => {
    await ready();
    const sheet = await openChange();
    fireEvent.click(within(sheet).getByRole("radio", { name: /720p/ }));
    fireEvent.click(within(sheet).getByRole("radio", { name: /1440p/ }));
    fireEvent.click(within(sheet).getByRole("button", { name: "Play now" }));
    await waitFor(() => expect(mocked.launchSession).toHaveBeenCalledTimes(1));
    expect(sent()).toEqual({ app_id: "a1", mic: true });
  });

  it("after a Change whose launch fails, Play still sends what it sent before", async () => {
    mocked.launchSession.mockRejectedValue(new ApiError(503, "unavailable", "try later"));
    await ready();
    const sheet = await openChange();
    fireEvent.click(within(sheet).getByRole("radio", { name: /720p/ }));
    fireEvent.click(within(sheet).getByRole("button", { name: "Play now" }));
    await waitFor(() => expect(mocked.launchSession).toHaveBeenCalledTimes(1));
    expect(sent(0)).toEqual({ app_id: "a1", mic: true, profile_id: "p-720" });
    await waitFor(() => expect(within(sheet).getByRole("button", { name: "Play now" })).toBeEnabled());
    fireEvent.click(within(sheet).getByRole("button", { name: "Cancel" }));
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());

    expect(line()).toBe("Default settings (chosen by the server at launch)");
    fireEvent.click(playButton());
    await waitFor(() => expect(mocked.launchSession).toHaveBeenCalledTimes(2));
    expect(sent(1)).toEqual({ app_id: "a1", mic: true });
  });

  it("after a Change whose launch fails, a risky Play still sends the recommendation (nothing was committed)", async () => {
    mocked.getProfiles.mockResolvedValue(riskyRecommendation() as never);
    mocked.launchSession.mockRejectedValue(new ApiError(503, "unavailable", "try later"));
    await ready();
    const sheet = await openChange();
    fireEvent.click(within(sheet).getByRole("radio", { name: /720p/ }));
    fireEvent.click(within(sheet).getByRole("button", { name: "Play now" }));
    await waitFor(() => expect(mocked.launchSession).toHaveBeenCalledTimes(1));
    expect(sent(0)).toEqual({ app_id: "a1", mic: true, profile_id: "p-720" });
    await waitFor(() => expect(within(sheet).getByRole("button", { name: "Play now" })).toBeEnabled());
    fireEvent.click(within(sheet).getByRole("button", { name: "Cancel" }));
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());

    expect(line()).toBe("1440p · 60 fps · 20 Mbps (codec chosen by the server)");
    fireEvent.click(playButton());
    await waitFor(() => expect(mocked.launchSession).toHaveBeenCalledTimes(2));
    expect(sent(1)).toEqual({ app_id: "a1", mic: true, profile_id: "p-1440" });
  });

  it("a preferred app opens Change on its pin: unchanged sends no profile, a change sends the pick", async () => {
    mocked.listApps.mockResolvedValue({ items: [{ ...game, profile_policy: "prefer", default_profile_id: "p-720" }] } as never);
    mocked.launchSession.mockRejectedValue(new ApiError(503, "unavailable", "try later"));
    await ready();
    let sheet = await openChange();
    expect(checked(sheet, "Resolution")).toMatch(/720p/);
    fireEvent.click(within(sheet).getByRole("button", { name: "Play now" }));
    await waitFor(() => expect(mocked.launchSession).toHaveBeenCalledTimes(1));
    expect(sent(0)).toEqual({ app_id: "a1", mic: true });

    await waitFor(() => expect(within(sheet).getByRole("button", { name: "Play now" })).toBeEnabled());
    fireEvent.click(within(sheet).getByRole("button", { name: "Cancel" }));
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    sheet = await openChange();
    fireEvent.click(within(sheet).getByRole("radio", { name: /1440p/ }));
    fireEvent.click(within(sheet).getByRole("button", { name: "Play now" }));
    await waitFor(() => expect(mocked.launchSession).toHaveBeenCalledTimes(2));
    expect(sent(1)).toEqual({ app_id: "a1", mic: true, profile_id: "p-1440" });
  });

  it("a PyroWave pick sends pyrowave true with no codec, and is not saved as the game's settings", async () => {
    mocked.getProfiles.mockResolvedValue({
      ...profiles,
      profiles: profiles.profiles.map((p) => ({
        ...p,
        pyrowave: { mode: "allow", available: true, reason: null, auto: false, auto_reason: null },
      })),
    } as never);
    await ready();
    const sheet = await openChange();
    fireEvent.click(within(sheet).getByRole("radio", { name: /^Ultra-low latency/ }));
    fireEvent.click(within(sheet).getByRole("button", { name: "Play now" }));
    await waitFor(() => expect(mocked.launchSession).toHaveBeenCalledTimes(1));
    expect(sent(0)).toEqual({ app_id: "a1", mic: true, profile_id: "p-1440", pyrowave: true });
    expect(gameData.putGameSettings).not.toHaveBeenCalled();
  });

  it("a standard codec pick is still remembered as the game's settings", async () => {
    await ready();
    const sheet = await openChange();
    fireEvent.click(within(sheet).getByRole("radio", { name: /H\.264/ }));
    fireEvent.click(within(sheet).getByRole("button", { name: "Play now" }));
    await waitFor(() => expect(mocked.launchSession).toHaveBeenCalledTimes(1));
    expect(gameData.putGameSettings).toHaveBeenCalledWith("tok", "a1", expect.objectContaining({ codec: "h264" }));
  });

  it("opens Change on the account default, which is what Play without a profile starts", async () => {
    policy({ default_profile_id: "p-720" });
    await ready();
    const sheet = await openChange();
    expect(checked(sheet, "Resolution")).toMatch(/720p/);
  });

  it("Play and an unchanged Change send no profile when the account default streams here; a change sends the pick", async () => {
    policy({ default_profile_id: "p-720" });
    mocked.launchSession.mockRejectedValue(new ApiError(503, "unavailable", "try later"));
    await ready();
    expect(line()).toBe("Default settings (chosen by the server at launch)");
    fireEvent.click(playButton());
    await waitFor(() => expect(mocked.launchSession).toHaveBeenCalledTimes(1));
    expect(sent(0)).toEqual({ app_id: "a1", mic: true });

    await waitFor(() => expect(playButton()).toBeEnabled());
    const sheet = await openChange();
    const playNow = () => within(sheet).getByRole("button", { name: "Play now" });
    fireEvent.click(playNow());
    await waitFor(() => expect(mocked.launchSession).toHaveBeenCalledTimes(2));
    expect(sent(1)).toEqual({ app_id: "a1", mic: true });

    await waitFor(() => expect(playNow()).toBeEnabled());
    fireEvent.click(within(sheet).getByRole("radio", { name: /1440p/ }));
    fireEvent.click(playNow());
    await waitFor(() => expect(mocked.launchSession).toHaveBeenCalledTimes(3));
    expect(sent(2)).toEqual({ app_id: "a1", mic: true, profile_id: "p-1440" });
  });

  it("an account default this device cannot stream: Play and an unchanged Change send no profile, and Change opens on the recommendation", async () => {
    mocked.getProfiles.mockResolvedValue(withIneligible4k() as never);
    policy({ default_profile_id: "p-4k" });
    mocked.launchSession.mockRejectedValue(new ApiError(503, "unavailable", "try later"));
    await ready();
    expect(line()).toBe("Default settings (chosen by the server at launch)");
    fireEvent.click(playButton());
    await waitFor(() => expect(mocked.launchSession).toHaveBeenCalledTimes(1));
    expect(sent(0)).toEqual({ app_id: "a1", mic: true });

    await waitFor(() => expect(playButton()).toBeEnabled());
    const sheet = await openChange();
    expect(checked(sheet, "Resolution")).toMatch(/1440p/);
    fireEvent.click(within(sheet).getByRole("button", { name: "Play now" }));
    await waitFor(() => expect(mocked.launchSession).toHaveBeenCalledTimes(2));
    expect(sent(1)).toEqual(sent(0));
  });

  it("a risky account default is sent by id, so the launch is the one the line names", async () => {
    mocked.getProfiles.mockResolvedValue(
      response(
        "p-1440",
        ...profiles.profiles,
        launchProfile("p-1080", [rung("1080-h264", "h264", 1080, 60, 10000)], "risky", [{ code: "bandwidth_too_low", message: "" }]),
      ) as never,
    );
    policy({ default_profile_id: "p-1080" });
    await ready();
    expect(line()).toBe("1080p · 60 fps · 10 Mbps (codec chosen by the server)");
    fireEvent.click(playButton());
    await waitFor(() => expect(mocked.launchSession).toHaveBeenCalled());
    expect(sent()).toEqual({ app_id: "a1", mic: true, profile_id: "p-1080" });
  });

  it("re-reads the preferences when Change opens, and opens on what the server would start now", async () => {
    mocked.launchSession.mockRejectedValue(new ApiError(503, "unavailable", "try later"));
    await ready();
    // Changed in another tab since this page loaded.
    policy({ default_profile_id: "p-720" });
    const sheet = await openChange();
    await waitFor(() => expect(checked(sheet, "Resolution")).toMatch(/720p/));
    expect(mocked.getProfilePreferences).toHaveBeenCalledTimes(2);
    fireEvent.click(within(sheet).getByRole("button", { name: "Play now" }));
    await waitFor(() => expect(mocked.launchSession).toHaveBeenCalledTimes(1));
    expect(sent(0)).toEqual({ app_id: "a1", mic: true });
  });

  it("the sheet's Play waits for the re-read Change starts: a click meanwhile sends nothing", async () => {
    await ready();
    const settle = deferPrefs();
    const sheet = await openChange(true);
    const sheetPlay = within(sheet).getByRole("button", { name: /^(Play now|Checking…)$/ });
    expect(sheetPlay).toBeDisabled();
    fireEvent.click(sheetPlay);
    await act(async () => {});
    expect(mocked.launchSession).not.toHaveBeenCalled();
    await settle({ default_profile_id: "p-720" });
    await waitFor(() => expect(sheetPlay).toBeEnabled());
    expect(sheetPlay).toHaveTextContent("Play now");
    fireEvent.click(sheetPlay);
    await waitFor(() => expect(mocked.launchSession).toHaveBeenCalledTimes(1));
    expect(sent()).toEqual({ app_id: "a1", mic: true });
  });

  it("a late re-read keeps a pick made in the sheet; with nothing picked, the sheet moves to the new seed", async () => {
    mocked.getProfiles.mockResolvedValue(
      response("p-1440", ...profiles.profiles, launchProfile("p-1080", [rung("1080-h264", "h264", 1080, 60, 10000)])) as never,
    );
    mocked.launchSession.mockRejectedValue(new ApiError(503, "unavailable", "try later"));
    await ready();
    let settle = deferPrefs();
    let sheet = await openChange(true);
    fireEvent.click(within(sheet).getByRole("radio", { name: /720p/ }));
    await settle({ default_profile_id: "p-1080" });
    const playNow = () => within(sheet).getByRole("button", { name: "Play now" });
    await waitFor(() => expect(playNow()).toBeEnabled());
    expect(checked(sheet, "Resolution")).toMatch(/720p/);
    fireEvent.click(playNow());
    await waitFor(() => expect(mocked.launchSession).toHaveBeenCalledTimes(1));
    expect(sent(0)).toEqual({ app_id: "a1", mic: true, profile_id: "p-720" });
    // Picking the new seed is Play: the server starts it with no profile sent.
    await waitFor(() => expect(playNow()).toBeEnabled());
    fireEvent.click(within(sheet).getByRole("radio", { name: /1080p/ }));
    fireEvent.click(playNow());
    await waitFor(() => expect(mocked.launchSession).toHaveBeenCalledTimes(2));
    expect(sent(1)).toEqual({ app_id: "a1", mic: true });

    await waitFor(() => expect(playNow()).toBeEnabled());
    fireEvent.click(within(sheet).getByRole("button", { name: "Cancel" }));
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    settle = deferPrefs();
    sheet = await openChange(true);
    expect(checked(sheet, "Resolution")).toMatch(/1080p/);
    await settle({ default_profile_id: "p-720" });
    await waitFor(() => expect(checked(sheet, "Resolution")).toMatch(/720p/));
  });

  it("a late re-read keeps a pick back to the row the sheet opened on", async () => {
    mocked.getProfiles.mockResolvedValue(
      response("p-1440", ...profiles.profiles, launchProfile("p-1080", [rung("1080-h264", "h264", 1080, 60, 10000)])) as never,
    );
    await ready();
    const settle = deferPrefs();
    const sheet = await openChange(true);
    fireEvent.click(within(sheet).getByRole("radio", { name: /720p/ }));
    await settle({ default_profile_id: "p-1080" });
    const playNow = within(sheet).getByRole("button", { name: "Play now" });
    await waitFor(() => expect(playNow).toBeEnabled());
    expect(checked(sheet, "Resolution")).toMatch(/720p/);
    fireEvent.click(within(sheet).getByRole("radio", { name: /1440p/ }));
    await act(async () => {});
    expect(checked(sheet, "Resolution")).toMatch(/1440p/);
    fireEvent.click(playNow);
    await waitFor(() => expect(mocked.launchSession).toHaveBeenCalledTimes(1));
    expect(sent()).toEqual({ app_id: "a1", mic: true, profile_id: "p-1440" });
  });

  it("a re-read that turns overrides off closes the sheet, puts focus on Play, and Play sends no profile", async () => {
    await ready();
    const settle = deferPrefs();
    const sheet = await openChange(true);
    fireEvent.click(within(sheet).getByRole("radio", { name: /720p/ }));
    await settle({ user_overrides_allowed: false });
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    await waitFor(() => expect(document.activeElement).toBe(playButton()));
    expect(screen.getByRole("button", { name: /Change/ })).toBeDisabled();
    expect(recLine()).toBe("An admin has disabled user profile overrides.");
    fireEvent.click(playButton());
    await waitFor(() => expect(mocked.launchSession).toHaveBeenCalledTimes(1));
    expect(sent()).toEqual({ app_id: "a1", mic: true });
  });

  it("when the preferences do not load, says so, sends no profile even for a risky recommendation, and Retry reads them again", async () => {
    mocked.getProfiles.mockResolvedValue(riskyRecommendation() as never);
    mocked.getProfilePreferences.mockRejectedValueOnce(new ApiError(500, "internal", "boom"));
    mocked.launchSession.mockRejectedValue(new ApiError(503, "unavailable", "try later"));
    await ready();
    expect(line()).toBe("Your stream settings didn't load (Play lets the server choose)");
    expect(screen.queryByRole("button", { name: /Change/ })).toBeNull();
    fireEvent.click(playButton());
    await waitFor(() => expect(mocked.launchSession).toHaveBeenCalledTimes(1));
    expect(sent(0)).toEqual({ app_id: "a1", mic: true });

    await waitFor(() => expect(playButton()).toBeEnabled());
    fireEvent.click(screen.getByRole("button", { name: "Retry" }));
    await waitFor(() => expect(screen.getByRole("button", { name: /Change/ })).toBeEnabled());
    expect(mocked.getProfilePreferences).toHaveBeenCalledTimes(2);
    expect(line()).toBe("1440p · 60 fps · 20 Mbps (codec chosen by the server)");
  });

  it("a forced app whose pin cannot stream here says the game is fixed, offers no Change, and sends no profile", async () => {
    mocked.getProfiles.mockResolvedValue(withIneligible4k() as never);
    mocked.listApps.mockResolvedValue({ items: [{ ...game, profile_policy: "force", default_profile_id: "p-4k" }] } as never);
    await ready();
    expect(recLine()).toBe("This game's settings are fixed by an admin.");
    expect(screen.getByRole("button", { name: /Change/ })).toBeDisabled();
    fireEvent.click(playButton());
    await waitFor(() => expect(mocked.launchSession).toHaveBeenCalled());
    expect(sent()).toEqual({ app_id: "a1", mic: true });
  });

  it("a Change with a codec sends the profile and the codec", async () => {
    mocked.launchSession.mockRejectedValue(new ApiError(503, "unavailable", "try later"));
    await ready();
    const sheet = await openChange();
    fireEvent.click(within(sheet).getByRole("radio", { name: /HEVC|H\.264/ }));
    const codec = within(within(sheet).getByRole("radiogroup", { name: "Codec" }))
      .getAllByRole("radio")
      .find((r) => r.getAttribute("aria-checked") === "true")!;
    fireEvent.click(within(sheet).getByRole("button", { name: "Play now" }));
    await waitFor(() => expect(mocked.launchSession).toHaveBeenCalled());
    const wire = codec.textContent?.includes("HEVC") ? "h265" : "h264";
    expect(sent()).toMatchObject({ app_id: "a1", profile_id: expect.any(String), stream: { codec: wire } });
  });

  it("a risky recommendation is sent by id, and the line names it", async () => {
    mocked.getProfiles.mockResolvedValue(riskyRecommendation() as never);
    await ready();
    expect(line()).toBe("1440p · 60 fps · 20 Mbps (codec chosen by the server)");
    fireEvent.click(playButton());
    await waitFor(() => expect(mocked.launchSession).toHaveBeenCalled());
    expect(sent()).toEqual({ app_id: "a1", mic: true, profile_id: "p-1440" });
  });

  it("a forced app launches on its pin: no profile by default or from an unchanged Change, the pin with a codec", async () => {
    mocked.listApps.mockResolvedValue({ items: [{ ...game, profile_policy: "force", default_profile_id: "p-720" }] } as never);
    mocked.launchSession.mockRejectedValue(new ApiError(503, "unavailable", "try later"));
    await ready();
    expect(recLine()).toBe("The recommendation here is 1440p at 60 fps.");
    fireEvent.click(playButton());
    await waitFor(() => expect(mocked.launchSession).toHaveBeenCalledTimes(1));
    expect(sent(0)).toEqual({ app_id: "a1", mic: true });

    await waitFor(() => expect(playButton()).toBeEnabled());
    const sheet = await openChange();
    expect(sheet.textContent).toContain("Fixed by this app, it always launches at its own setting.");
    const playNow = () => within(sheet).getByRole("button", { name: "Play now" });
    fireEvent.click(playNow());
    await waitFor(() => expect(mocked.launchSession).toHaveBeenCalledTimes(2));
    expect(sent(1)).toEqual({ app_id: "a1", mic: true });

    await waitFor(() => expect(playNow()).toBeEnabled());
    fireEvent.click(within(sheet).getByRole("radio", { name: /H\.264/ }));
    fireEvent.click(playNow());
    await waitFor(() => expect(mocked.launchSession).toHaveBeenCalledTimes(3));
    expect(sent(2)).toEqual({ app_id: "a1", mic: true, profile_id: "p-720", stream: { codec: "h264" } });
  });

  it("blocks Play while a game sharing this one's home is running", async () => {
    mocked.listApps.mockResolvedValue({
      items: [game, { ...game, id: "a2", name: "Portal 2 Workshop", parent_app_id: "a1" }],
    } as never);
    mocked.getMySessions.mockResolvedValue({ items: [{ id: "s1", app_id: "a2", state: "running" }], next_cursor: null } as never);
    renderAt("/app/game/a1");
    expect(await screen.findByText(/is already running/)).toBeTruthy();
    await act(async () => {});
    expect(document.querySelector(".gp-launch .note.warn b")?.textContent).toBe("Portal 2");
    expect(screen.getByRole("link", { name: "Go to your session" }).getAttribute("href")).toBe("/app/session/s1");
    expect(playButton()).toBeDisabled();
    fireEvent.keyDown(window, { key: "p" });
    expect(mocked.launchSession).not.toHaveBeenCalled();
  });

  it("resumes the live session instead of launching", async () => {
    mocked.getMySessions.mockResolvedValue({ items: [{ id: "s1", app_id: "a1", state: "running" }], next_cursor: null } as never);
    renderAt("/app/game/a1");
    fireEvent.click(await screen.findByRole("button", { name: "Resume session" }));
    expect(screen.getByTestId("where").textContent).toBe("/app/session/s1");
    expect(mocked.launchSession).not.toHaveBeenCalled();
  });

  it("explains a browser without H.264 and offers no Play (#605)", async () => {
    caps.h264 = false;
    mocked.getProfiles.mockResolvedValue(response("p", launchProfile("p", [rung("p-h264", "h264", 1080, 60, 8000)])) as never);
    renderAt("/app/game/a1");
    expect(await screen.findByText(/Without H\.264 this device cannot play any stream/)).toBeTruthy();
    expect(screen.getByRole("button", { name: "Play" })).toBeDisabled();
  });

  it("says why nothing can stream, and re-checks", async () => {
    const tooTall = { code: "decode_height_too_low", message: "client decode height is below the profile resolution" };
    mocked.getProfiles.mockResolvedValue(
      response("p", launchProfile("p", [rung("p-h264", "h264", 2160, 60, 25000, 1, "ineligible", [tooTall])], "ineligible", [tooTall])) as never,
    );
    renderAt("/app/game/a1");
    expect(await screen.findByText(/Nothing here can stream to this device/)).toBeTruthy();
    expect(document.querySelector(".lib-why")?.textContent).toMatch(/can't decode a picture this large/i);
    expect(screen.getByRole("button", { name: "Play" })).toBeDisabled();
    mocked.getProfiles.mockClear();
    fireEvent.click(screen.getByRole("button", { name: "Check again" }));
    await waitFor(() => expect(mocked.getProfiles).toHaveBeenCalled());
  });

  it("offers Retry when the profiles fail, and Play once they load", async () => {
    mocked.getProfiles.mockRejectedValueOnce(new ApiError(500, "internal", "boom"));
    renderAt("/app/game/a1");
    expect(await screen.findByText("Could not load stream profiles.")).toBeTruthy();
    expect(line()).toBe("Not available");
    expect(screen.getByRole("button", { name: "Play" })).toBeDisabled();
    fireEvent.click(screen.getByRole("button", { name: "Retry" }));
    await waitFor(() => expect(playButton()).toBeEnabled());
  });

  it("P plays (not with a modifier or a held key), Escape closes Change", async () => {
    mocked.launchSession.mockRejectedValue(new ApiError(503, "unavailable", "try later"));
    await ready();
    fireEvent.keyDown(window, { key: "p", ctrlKey: true });
    fireEvent.keyDown(window, { key: "p", repeat: true });
    expect(mocked.launchSession).not.toHaveBeenCalled();
    fireEvent.keyDown(window, { key: "p" });
    await waitFor(() => expect(mocked.launchSession).toHaveBeenCalledTimes(1));
    expect(sent()).toEqual({ app_id: "a1", mic: true });

    await waitFor(() => expect(playButton()).toBeEnabled());
    await openChange();
    fireEvent.keyDown(window, { key: "Escape" });
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
  });

  it("an arrival from search waits on the title, and leaves a control the user moved to alone", async () => {
    let resolve!: (v: unknown) => void;
    mocked.getProfiles.mockReturnValue(new Promise((r) => (resolve = r)) as never);
    render(
      <MemoryRouter initialEntries={["/pick"]}>
        <AuthContext.Provider value={auth}>
          <LibraryCatalogProvider>
            <ToastProvider>
              <Routes>
                {/* A pick pushes the page; Back or Forward onto it (a POP) is not an arrival. */}
                <Route path="/pick" element={<Navigate to="/app/game/a1" state={{ from: "search" }} />} />
                <Route path="/app/game/:id" element={<GamePageRoute />} />
              </Routes>
            </ToastProvider>
          </LibraryCatalogProvider>
        </AuthContext.Provider>
      </MemoryRouter>,
    );
    const title = await screen.findByRole("heading", { level: 1, name: "Portal 2" });
    await waitFor(() => expect(document.activeElement).toBe(title));
    const heart = screen.getByRole("button", { name: "Add Portal 2 to favourites" });
    act(() => heart.focus());
    await act(async () => resolve(profiles));
    await waitFor(() => expect(playButton()).toBeEnabled());
    expect(document.activeElement).toBe(heart);
  });

  it("favourites from the hero", async () => {
    renderAt("/app/game/a1");
    fireEvent.click(await screen.findByRole("button", { name: "Add Portal 2 to favourites" }));
    await waitFor(() => expect(mocked.favouriteApp).toHaveBeenCalledWith("tok", "a1"));
    expect(screen.getByRole("button", { name: "Remove Portal 2 from favourites" })).toBeTruthy();
  });
});

describe("game page deep links", () => {
  it("shows loading, not a missing game, until the catalogue lands", async () => {
    let resolve!: (v: unknown) => void;
    mocked.listApps.mockReturnValue(new Promise((r) => (resolve = r)) as never);
    renderAt("/app/game/a1");
    expect(screen.getByText("Loading…")).toBeTruthy();
    expect(screen.queryByText("This game is not in your library")).toBeNull();
    await act(async () => resolve({ items: [game] }));
    expect(await screen.findByRole("heading", { level: 1, name: "Portal 2" })).toBeTruthy();
  });

  it("says so for a game that is not in the library, once it has loaded", async () => {
    renderAt("/app/game/nope");
    expect(await screen.findByText("This game is not in your library")).toBeTruthy();
    expect(mocked.listApps).toHaveBeenCalled();
  });

  it("shows a catalogue failure with Try again", async () => {
    mocked.listApps.mockRejectedValueOnce(new ApiError(500, "internal", "db down"));
    renderAt("/app/game/a1");
    expect(await screen.findByText("Your library didn't load")).toBeTruthy();
    expect(screen.queryByText("This game is not in your library")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Try again" }));
    expect(await screen.findByRole("heading", { level: 1, name: "Portal 2" })).toBeTruthy();
  });
});

describe("a partly loaded catalogue", () => {
  const partial = () =>
    mocked.listApps.mockRejectedValueOnce(
      new PartialLoadError({ items: [game], next_cursor: null }, new ApiError(500, "internal", "page 2 failed")),
    );

  it("says some of the library is missing when this game is not in what loaded", async () => {
    partial();
    renderAt("/app/game/nope");
    const panel = await screen.findByRole("alert");
    expect(panel).toHaveTextContent("Some of your library didn't load");
    expect(panel).toHaveTextContent("page 2 failed");
    expect(screen.queryByText("This game is not in your library")).toBeNull();
  });

  it("says the refresh failed when the whole library had loaded before", async () => {
    renderAt("/app/game/nope");
    await screen.findByText("This game is not in your library");
    mocked.listApps.mockRejectedValue(new ApiError(500, "internal", "db down"));
    const hidden = vi.spyOn(document, "hidden", "get");
    for (const h of [true, false]) {
      hidden.mockReturnValue(h);
      await act(async () => void document.dispatchEvent(new Event("visibilitychange")));
    }
    hidden.mockRestore();
    expect(await screen.findByRole("alert")).toHaveTextContent("Couldn't refresh your library");
  });

  it("opens a game that did load", async () => {
    partial();
    renderAt("/app/game/a1");
    expect(await screen.findByRole("heading", { level: 1, name: "Portal 2" })).toBeTruthy();
  });
});

describe("a refused launch", () => {
  it("shows the server's own message and leaves Play usable", async () => {
    mocked.launchSession.mockRejectedValue(new ApiError(409, "conflict", "profile overrides are disabled for this launch"));
    await ready();
    fireEvent.click(playButton());
    expect(await screen.findByText(/profile overrides are disabled for this launch/)).toBeTruthy();
    await waitFor(() => expect(playButton()).toBeEnabled());
  });

  it("with no free slot, Play says it is waiting for one (#494)", async () => {
    mocked.launchSession.mockRejectedValue(
      new ApiError(503, "capacity_exhausted", "all capacity is in use; try again shortly", undefined, undefined, 5),
    );
    await ready();
    const play = playButton(); // held: the sheet's own Play takes the same label
    fireEvent.click(play);
    await waitFor(() => expect(play).toHaveTextContent("Waiting for a slot…"));
    expect(play).toBeDisabled();
  });
});

describe("which columns a pinned app freezes", () => {
  const rows = (sheet: HTMLElement, column: string) =>
    within(within(sheet).getByRole("radiogroup", { name: column })).getAllByRole<HTMLButtonElement>("radio");

  it("freezes resolution and frame rate, and leaves the codec live", async () => {
    mocked.listApps.mockResolvedValue({ items: [{ ...game, profile_policy: "force", default_profile_id: "p-1440" }] } as never);
    await ready();
    const sheet = await openChange();
    for (const col of ["Resolution", "Frame rate"]) expect(rows(sheet, col).every((r) => r.disabled)).toBe(true);
    expect(rows(sheet, "Codec").some((r) => !r.disabled)).toBe(true);
  });

  it.each([
    ["the app is not pinned", { profile_policy: "inherit" }, false],
    ["the user is an admin, whom the server exempts", { profile_policy: "force", default_profile_id: "p-720" }, true],
  ])("leaves the rows live when %s", async (_, over, isAdmin) => {
    mocked.listApps.mockResolvedValue({ items: [{ ...game, ...over }] } as never);
    renderAt("/app/game/a1", { isAdmin });
    await waitFor(() => expect(playButton()).toBeEnabled());
    const sheet = await openChange();
    expect(rows(sheet, "Resolution").some((r) => !r.disabled)).toBe(true);
    expect(sheet.textContent).not.toContain("Fixed by this app");
  });

  it("sends the pin, not another profile with the same height and rate", async () => {
    mocked.getProfiles.mockResolvedValue(
      response(
        "p-alt",
        launchProfile("p-alt", [rung("alt", "h264", 1080, 60, 8000)]),
        launchProfile("p-pin", [rung("pin", "h264", 1080, 60, 8000)]),
      ) as never,
    );
    mocked.listApps.mockResolvedValue({ items: [{ ...game, profile_policy: "force", default_profile_id: "p-pin" }] } as never);
    await ready();
    const sheet = await openChange();
    fireEvent.click(within(sheet).getByRole("radio", { name: /H\.264/ }));
    fireEvent.click(within(sheet).getByRole("button", { name: "Play now" }));
    await waitFor(() => expect(mocked.launchSession).toHaveBeenCalled());
    expect(sent()).toMatchObject({ profile_id: "p-pin", stream: { codec: "h264" } });
  });
});

describe("a risky selection says what makes it risky", () => {
  const why = () => document.querySelector(".lib-why")?.textContent ?? "";
  const risky = (codec: string, reason: Reason) =>
    response("p", launchProfile("p", [rung("r", codec, 1080, 60, 8000, 1, "risky", [reason])], "risky", [reason]));

  it("in the user's words, on the page and on the sheet's row", async () => {
    const message = "bandwidth is below the recommended headroom; quality may be unstable";
    mocked.getProfiles.mockResolvedValue(risky("h264", { code: "bandwidth_too_low", message }) as never);
    await ready();
    expect(why()).toMatch(/room to spare|wobble/i);
    expect(why()).toMatch(/use Change/);
    expect(document.body.textContent).not.toContain("recommended headroom");
    const sheet = await openChange();
    expect(sheet.querySelector(".qp-tag.risky")?.getAttribute("title")).toMatch(/room to spare|wobble/i);
    expect(sheet.querySelector(".qr-why")?.textContent).toMatch(/room to spare|wobble/i);
  });

  it("says a chain missing the host's codec starts a step lower (#870)", async () => {
    mocked.getProfiles.mockResolvedValue(
      risky("av1", { code: "host_encoder_not_supported", message: "no host can encode this codec" }) as never,
    );
    await ready();
    expect(why()).toMatch(/starts one step lower/i);
    expect(why()).not.toMatch(/no host that can encode/i);
  });

  it("shows the server's message for a code this build does not know", async () => {
    mocked.getProfiles.mockResolvedValue(
      risky("h264", { code: "thermal_budget_exceeded", message: "the host GPU is thermally throttled" }) as never,
    );
    await ready();
    expect(why()).toContain("The host GPU is thermally throttled.");
    expect(document.body.textContent).not.toContain("thermal_budget_exceeded");
  });
});

describe("the sheet's focus round trip", () => {
  it.each(["Cancel", "Close options", "Escape"])("%s hands focus back to Change", async (how) => {
    await ready();
    const sheet = await openChange();
    expect(document.activeElement).toBe(within(sheet).getByRole("button", { name: "Close options" }));
    expect(document.querySelector(".gp-page")).toHaveAttribute("inert");
    if (how === "Escape") fireEvent.keyDown(window, { key: "Escape" });
    else fireEvent.click(within(sheet).getByRole("button", { name: how }));
    await waitFor(() => expect(document.activeElement).toBe(screen.getByRole("button", { name: /Change/ })));
    expect(document.querySelector(".gp-page")).not.toHaveAttribute("inert");
  });
});

describe("a browser without H.264 (#605)", () => {
  beforeEach(() => {
    caps.h264 = false;
  });

  it("refuses Auto on an H.264-first profile, and an explicit AV1 sends av1", async () => {
    mocked.getProfiles.mockResolvedValue(
      response("p", launchProfile("p", [rung("h", "h264", 1080, 60, 8000, 1), rung("a", "av1", 1080, 60, 6000, 2)])) as never,
    );
    renderAt("/app/game/a1");
    expect(await screen.findByText(/Without H\.264 this device cannot play any stream/)).toBeTruthy();
    expect(playButton()).toBeDisabled();
    const sheet = await openChange();
    fireEvent.click(within(sheet).getByRole("radio", { name: /^AV1/ }));
    fireEvent.click(within(sheet).getByRole("button", { name: "Play now" }));
    await waitFor(() => expect(mocked.launchSession).toHaveBeenCalled());
    expect(sent()).toMatchObject({ profile_id: "p", stream: { codec: "av1" } });
  });
});
