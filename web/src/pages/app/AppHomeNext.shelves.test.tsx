// Home's tiles, shelves and keys: a tile opens the game's page, the heart and
// `F` toggle the favourite, and the shelves follow the server's layout.

import type { ReactNode } from "react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { renderToStaticMarkup } from "react-dom/server";
import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { MemoryRouter, useLocation } from "react-router-dom";
import { AppHomeNext } from "./AppHomeNext";
import { AuthContext, type AuthContextValue } from "../../auth/context";
import { LibraryCatalogProvider } from "./libraryCatalog";
import { LibrarySearchContext } from "./librarySearchContext";
import { ToastProvider } from "../../components/Toast";
import * as libraryApi from "../../api/library";
import * as homeApi from "../../api/home";
import { ApiError } from "../../api/client";
import type { App } from "../../api/types";

vi.mock("../../api/library");
vi.mock("../../api/home");
vi.mock("../../webrtc/capability", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../webrtc/capability")>()),
  probeCodecs: () => ({ h264: true, hevc: true, av1: true }),
}));
vi.mock("./library/libraryExtras", async (orig) => ({
  ...(await orig<typeof import("./library/libraryExtras")>()),
  useLibraryExtras: () => ({
    a1: { genres: [], added_at: null, play: { last_played_at: "2026-01-01T00:00:00Z", total_seconds: 7200 } },
    a3: { genres: [], added_at: null, play: { last_played_at: "2026-03-01T00:00:00Z", total_seconds: 1800 } },
  }),
}));

const mocked = vi.mocked(libraryApi);

function app(id: string, name: string, over: Partial<App> = {}): App {
  return {
    id,
    name,
    description: "",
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
    ...over,
  } as unknown as App;
}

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

function Probe() {
  const loc = useLocation();
  return (
    <span data-testid="path">{loc.pathname}</span>
  );
}

function home(page: ReactNode = <AppHomeNext />, path = "/app") {
  return (
    <MemoryRouter initialEntries={[path]}>
      <AuthContext.Provider value={auth}>
        <LibrarySearchContext.Provider value={{ query: "", setQuery: vi.fn() }}>
          <LibraryCatalogProvider>
            <ToastProvider>
              {page}
              <Probe />
            </ToastProvider>
          </LibraryCatalogProvider>
        </LibrarySearchContext.Provider>
      </AuthContext.Provider>
    </MemoryRouter>
  );
}
const renderHome = () => render(home());

const grid = () => document.querySelector(".lib-grid:not([class*='shelf'])") as HTMLElement;

beforeEach(() => {
  cleanup();
  vi.resetAllMocks();
  mocked.listApps.mockResolvedValue({
    items: [app("a1", "Portal 2"), app("a2", "Hades", { favourite: true }), app("a3", "Celeste")],
  } as never);
  mocked.getMySessions.mockResolvedValue({ items: [], next_cursor: null } as never);
  mocked.getHighlights.mockResolvedValue({ items: [] } as never);
  mocked.getProfiles.mockResolvedValue({ profiles: [], recommended_id: "", confidence: "low" } as never);
  mocked.favouriteApp.mockResolvedValue(undefined as never);
  mocked.unfavouriteApp.mockResolvedValue(undefined as never);
  // An older server: the built-in layout.
  vi.mocked(homeApi).getHomeLayout.mockRejectedValue(new ApiError(404, "not_found", "not found"));
});

async function waitForGrid() {
  await waitFor(() => expect(grid().querySelectorAll(".lib-tile").length).toBe(3));
}

describe("Home", () => {
  it("opens the game's page from a grid tile", async () => {
    renderHome();
    await waitForGrid();
    const surface = within(grid()).getByRole("button", { name: "Portal 2" });
    fireEvent.click(surface);
    expect(screen.getByTestId("path").textContent).toBe("/app/game/a1");
  });

  it("gives every tile a resting heart and a title, and toggles on the heart and on F", async () => {
    renderHome();
    await waitForGrid();
    expect(grid().querySelectorAll(".lib-tile.tile-titled")).toHaveLength(3);
    fireEvent.click(within(grid()).getByRole("button", { name: "Add Portal 2 to favourites" }));
    await waitFor(() => expect(mocked.favouriteApp).toHaveBeenCalledWith("tok", "a1"));

    const celeste = within(grid()).getByRole("button", { name: "Celeste" });
    act(() => celeste.focus());
    fireEvent.keyDown(celeste, { key: "f" });
    await waitFor(() => expect(mocked.favouriteApp).toHaveBeenCalledWith("tok", "a3"));
  });

  it("shows Favourites and Jump back in shelves, most recent first", async () => {
    renderHome();
    await waitForGrid();
    const fav = screen.getByRole("region", { name: "Favourites" });
    expect(within(fav).getAllByRole("button", { name: /Hades/ })).not.toHaveLength(0);
    const jump = screen.getByRole("region", { name: "Jump back in" });
    const names = Array.from(jump.querySelectorAll(".lib-tile-surface")).map((b) => b.getAttribute("aria-label"));
    expect(names).toEqual(["Celeste", "Portal 2"]);
    expect(jump.textContent).toContain("30 min played");
    fireEvent.click(within(jump).getByRole("button", { name: "Celeste" }));
    expect(screen.getByTestId("path").textContent).toBe("/app/game/a3");
  });

  it("renders the server's layout: its order and titles, skipping unknown and disabled sections", async () => {
    vi.mocked(homeApi).getHomeLayout.mockResolvedValue({
      source: "admin",
      sections: [
        { id: "picks", kind: "favourites", title: "Your picks", enabled: true, params: {} },
        { id: "cw", kind: "continue_watching", title: "Continue watching", enabled: true, params: {} },
        { id: "again", kind: "jump_back_in", title: "Play again", enabled: true, params: {} },
        { id: "fav2", kind: "favourites", title: "Favourites", enabled: false, params: {} },
      ],
    });
    renderHome();
    await waitForGrid();
    await waitFor(() => expect(screen.getByRole("region", { name: "Your picks" })).toBeTruthy());
    const titles = Array.from(document.querySelectorAll("[class^='shelf-'] h2")).map((h) => h.textContent);
    expect(titles).toEqual(["Your picks", "Play again"]);
    expect(screen.queryByText("Continue watching")).toBeNull();
    expect(screen.queryByRole("region", { name: "Favourites" })).toBeNull();
  });

  it("shows no hero, rail, shelf or library until the layout is known, and keeps it when Home is opened again (#1703)", async () => {
    mocked.getHighlights.mockResolvedValue({
      items: [{ app_id: "a1", reason: "recently_added", session_id: null, session_started_at: null, play_seconds: 0, last_played_at: null }],
    } as never);
    let answer!: (v: Awaited<ReturnType<typeof homeApi.getHomeLayout>>) => void;
    vi.mocked(homeApi).getHomeLayout.mockReturnValue(new Promise((r) => (answer = r)));
    const { rerender } = renderHome();
    await act(async () => {});
    const regions = () => Array.from(document.querySelectorAll("[class^='shelf-'] h2")).map((h) => h.textContent);
    expect(regions()).toEqual([]);
    expect(document.querySelector(".home-hero")).toBeNull();
    // Drawn now, the library would be pushed down by what the layout puts above it (#1846).
    expect(document.querySelector(".lib-tile")).toBeNull();
    expect(screen.queryByRole("heading", { name: "Your library" })).toBeNull();
    expect(screen.getByText("Loading…")).toBeInTheDocument();

    await act(async () =>
      answer({ source: "user", sections: [{ id: "picks", kind: "favourites", title: "Your picks", enabled: true, params: {} }] }),
    );
    expect(regions()).toEqual(["Your picks"]);
    await waitForGrid();
    expect(document.querySelector(".home-rail")).toBeNull();

    rerender(home(null));
    expect(document.querySelector(".home")).toBeNull();
    rerender(home());
    expect(regions()).toEqual(["Your picks"]);
    expect(homeApi.getHomeLayout).toHaveBeenCalledTimes(1);
  });

  it("Library does not wait for the layout, and a failed library read shows at once (#1846)", async () => {
    vi.mocked(homeApi).getHomeLayout.mockReturnValue(new Promise(() => {}));
    const { unmount } = render(home(undefined, "/app/library"));
    await waitFor(() => expect(document.querySelectorAll(".lib-tile")).toHaveLength(3));
    unmount();
    mocked.listApps.mockRejectedValue(new ApiError(503, "unavailable", "restarting"));
    renderHome();
    expect(await screen.findByRole("button", { name: "Try again" })).toBeInTheDocument();
  });

  // A static render runs no effects, so it is the first paint: the read has not started.
  it.each(["/app", "/app/library"])("%s says Loading, not empty, before the library read starts (#1845)", (path) => {
    const html = renderToStaticMarkup(home(undefined, path));
    expect(html).toContain("Loading…");
    expect(html).not.toContain("Your library is empty");
  });

  it("puts the hero where the layout puts Highlights, and never above it first (#1703)", async () => {
    let answer!: (v: homeApi.HomeLayout) => void;
    vi.mocked(homeApi).getHomeLayout.mockReturnValue(new Promise((r) => (answer = r)));
    renderHome();
    await act(async () => {});
    expect(document.querySelector(".home-hero")).toBeNull();
    await act(async () =>
      answer({
        source: "user",
        sections: [
          { id: "picks", kind: "favourites", title: "Your picks", enabled: true, params: {} },
          { id: "hl", kind: "highlights", title: "Highlights", enabled: true, params: {} },
        ],
      }),
    );
    const hero = document.querySelector(".home-hero") as HTMLElement;
    const shelf = screen.getByRole("region", { name: "Your picks" });
    expect(shelf.compareDocumentPosition(hero) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
  });

  it("Try again re-reads the layout with the library, and a failed refocus read keeps it (#1703)", async () => {
    const layout = vi.mocked(homeApi).getHomeLayout;
    const down = new ApiError(503, "unavailable", "restarting");
    mocked.listApps.mockRejectedValueOnce(down);
    layout.mockRejectedValueOnce(down);
    renderHome();
    const retry = await screen.findByRole("button", { name: "Try again" });
    layout.mockResolvedValue({
      source: "user",
      sections: [{ id: "picks", kind: "favourites", title: "Your picks", enabled: true, params: {} }],
    });
    fireEvent.click(retry);
    await waitForGrid();
    expect(await screen.findByRole("region", { name: "Your picks" })).toBeTruthy();

    layout.mockRejectedValue(down);
    const hidden = vi.spyOn(document, "hidden", "get").mockReturnValue(true);
    fireEvent(document, new Event("visibilitychange"));
    hidden.mockReturnValue(false);
    await act(async () => void fireEvent(document, new Event("visibilitychange")));
    hidden.mockRestore();
    expect(layout).toHaveBeenCalledTimes(3);
    expect(screen.getByRole("region", { name: "Your picks" })).toBeTruthy();
    expect(screen.queryByRole("region", { name: "Jump back in" })).toBeNull();
  });

  it("leaves Ctrl/Cmd/Alt+F and a held F to the browser", async () => {
    renderHome();
    await waitForGrid();
    const celeste = within(grid()).getByRole("button", { name: "Celeste" });
    expect(celeste.getAttribute("aria-keyshortcuts")).toBe("F");
    act(() => celeste.focus());
    for (const mod of [{ ctrlKey: true }, { metaKey: true }, { altKey: true }, { repeat: true }]) {
      expect(fireEvent.keyDown(celeste, { key: "f", ...mod })).toBe(true); // not default-prevented
    }
    expect(fireEvent.keyDown(celeste, { key: "p", ctrlKey: true })).toBe(true);
    expect(mocked.favouriteApp).not.toHaveBeenCalled();
    expect(mocked.getProfiles).not.toHaveBeenCalled();
  });

  it("ignores F on a shelf tile, which shows no heart", async () => {
    renderHome();
    await waitForGrid();
    const shelfTile = within(screen.getByRole("region", { name: "Favourites" })).getByRole("button", { name: "Hades" });
    act(() => shelfTile.focus());
    fireEvent.keyDown(shelfTile, { key: "f" });
    expect(mocked.unfavouriteApp).not.toHaveBeenCalled();
  });

  it("keeps focus in the grid when F drops a tile from the Favourites filter", async () => {
    mocked.listApps.mockResolvedValue({
      items: [app("a1", "Portal 2", { favourite: true }), app("a2", "Hades", { favourite: true }), app("a3", "Celeste")],
    } as never);
    renderHome();
    await waitForGrid();
    fireEvent.click(screen.getByRole("tab", { name: "Favourites" }));
    await waitFor(() => expect(grid().querySelectorAll(".lib-tile")).toHaveLength(2));
    const hades = within(grid()).getByRole("button", { name: "Hades" });
    act(() => hades.focus());
    fireEvent.keyDown(hades, { key: "f" });
    await waitFor(() => expect(mocked.unfavouriteApp).toHaveBeenCalledWith("tok", "a2"));
    await waitFor(() => expect(document.activeElement?.getAttribute("aria-label")).toBe("Portal 2"));
  });

  it("moves focus to the first tile of the whole grid when F drops the last favourite", async () => {
    renderHome();
    await waitForGrid();
    fireEvent.click(screen.getByRole("tab", { name: "Favourites" }));
    await waitFor(() => expect(grid().querySelectorAll(".lib-tile")).toHaveLength(1));
    const hades = within(grid()).getByRole("button", { name: "Hades" });
    act(() => hades.focus());
    fireEvent.keyDown(hades, { key: "f" });
    await waitFor(() => expect(mocked.unfavouriteApp).toHaveBeenCalledWith("tok", "a2"));
    await waitForGrid();
    await waitFor(() => expect(document.activeElement).toBe(grid().querySelector(".lib-tile-surface")));
  });

  it("P on a tile resumes its live session, and launches another tile one-click", async () => {
    mocked.getMySessions.mockResolvedValue({ items: [{ id: "s1", app_id: "a1", state: "running" }], next_cursor: null } as never);
    mocked.getProfiles.mockResolvedValue({
      recommended_id: "p",
      confidence: "high",
      notes: [],
      profiles: [
        {
          id: "p",
          display_name: "p",
          description: "",
          nominal: { width: 1920, height: 1080, fps: 60, bitrate_kbps: 8000 },
          eligibility: "eligible",
          reasons: [],
          rungs: [{ id: "r", display_name: "r", codec: "h264", width: 1920, height: 1080, fps: 60, nominal_bitrate_kbps: 8000, position: 1, eligibility: "eligible", reasons: [] }],
        },
      ],
    } as never);
    mocked.launchSession.mockRejectedValue(new Error("not here"));
    renderHome();
    await waitForGrid();
    await act(async () => {});
    const celeste = within(grid()).getByRole("button", { name: "Celeste" });
    act(() => celeste.focus());
    fireEvent.keyDown(celeste, { key: "p" });
    await waitFor(() => expect(mocked.launchSession).toHaveBeenCalledTimes(1));
    expect(mocked.launchSession.mock.calls[0][1]).toEqual({ app_id: "a3", mic: true });

    const portal = within(grid()).getByRole("button", { name: "Portal 2" });
    act(() => portal.focus());
    fireEvent.keyDown(portal, { key: "p" });
    await waitFor(() => expect(screen.getByTestId("path").textContent).toBe("/app/session/s1"));
    expect(mocked.launchSession).toHaveBeenCalledTimes(1);
  });

  it("opens the game's page where one-click Play cannot launch", async () => {
    renderHome();
    await waitForGrid();
    fireEvent.click(within(grid()).getByRole("button", { name: "Play Portal 2" }));
    await waitFor(() => expect(screen.getByTestId("path").textContent).toBe("/app/game/a1"));
    expect(mocked.launchSession).not.toHaveBeenCalled();
  });
});
