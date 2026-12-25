// Home when an optional read is late: it waits 300 ms at most, then nothing already on screen moves.

import type { ReactNode } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { Link, MemoryRouter } from "react-router-dom";
import { AppHomeNext } from "./AppHomeNext";
import { AuthContext, type AuthContextValue } from "../../auth/context";
import { LibraryCatalogProvider } from "./libraryCatalog";
import { LibrarySearchContext } from "./librarySearchContext";
import { ToastProvider } from "../../components/Toast";
import * as libraryApi from "../../api/library";
import { REQUEST_TIMEOUT_MS } from "../../api/client";
import { PartialLoadError } from "../../api/paginate";
import { BUILTIN_HOME } from "./home/homeLayout";

vi.mock("../../api/library");
vi.mock("../../webrtc/capability", () => ({
  probeCodecs: () => ({ h264: true, hevc: true, av1: true }),
}));

const mocked = vi.mocked(libraryApi);

const app = (id: string, name: string, favourite = false) => ({
  id,
  name,
  description: "",
  kind: "game",
  cover_url: null,
  hero_url: null,
  parent_app_id: null,
  external_source: "",
  external_id: "",
  favourite,
  enabled: true,
});
const APPS = { items: [app("a1", "Portal 2"), app("a2", "Hades", true), app("a3", "Celeste")] };
const HIGHLIGHTS = {
  items: [{ app_id: "a1", reason: "most_played", session_id: null, session_started_at: null, play_seconds: 7200, last_played_at: null }],
};
const HISTORY = { items: [{ app_id: "a1", last_played_at: "2026-01-01T00:00:00Z", total_seconds: 7200, sessions: 1 }] };

const auth = { status: "authenticated", token: "tok", isAdmin: false } as unknown as AuthContextValue;

function home(page: ReactNode = <AppHomeNext />) {
  return (
    <MemoryRouter initialEntries={["/app"]}>
      <AuthContext.Provider value={auth}>
        <LibrarySearchContext.Provider value={{ query: "", setQuery: vi.fn() }}>
          <LibraryCatalogProvider>
            <ToastProvider>
              {page}
              <Link to="/app/library">to library</Link>
              <Link to="/app">to home</Link>
            </ToastProvider>
          </LibraryCatalogProvider>
        </LibrarySearchContext.Provider>
      </AuthContext.Provider>
    </MemoryRouter>
  );
}

/** A read the test answers when it wants to. */
function deferred() {
  let resolve!: (v: unknown) => void;
  const promise = new Promise<unknown>((r) => (resolve = r)) as Promise<never>;
  // Waits a macrotask, so "nothing changed" is not asserted before the answer has been applied.
  const answer = (v: unknown) =>
    act(async () => {
      resolve(v);
      await new Promise((r) => setTimeout(r, 0));
    });
  return { promise, answer };
}

const page = () => document.querySelector(".home-view")!.innerHTML;
const rail = () => document.querySelector(".home-rail");
const jumpBack = () => screen.queryByRole("region", { name: "Jump back in" });
const gridTiles = () =>
  Array.from(document.querySelectorAll(".home-lib .lib-tile-surface")).map((b) => b.getAttribute("aria-label"));
/** The grids alone: the head above them may gain its menus. */
const grids = () => document.querySelector(".home-lib > div:last-child")!.innerHTML;
/** Runs `fn`, then lets every answer it set off be applied. */
const settle = (fn: () => void) =>
  act(async () => {
    fn();
    await new Promise((r) => setTimeout(r, 0));
  });
/** Hide and show the tab: every read runs again, silently. */
async function reshowTab() {
  const hidden = vi.spyOn(document, "hidden", "get");
  for (const h of [true, false]) {
    hidden.mockReturnValue(h);
    await settle(() => void document.dispatchEvent(new Event("visibilitychange")));
  }
  hidden.mockRestore();
}
const jsonResponse = (body: unknown) => ({ ok: true, status: 200, text: async () => JSON.stringify(body) });

beforeEach(() => {
  cleanup();
  vi.resetAllMocks();
  localStorage.clear();
  mocked.getMySessions.mockResolvedValue({ items: [], next_cursor: null } as never);
  // The only read that is not in the mocked module is the Home layout.
  vi.stubGlobal("fetch", async () => jsonResponse(BUILTIN_HOME));
});
afterEach(() => {
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

describe("Home with late optional reads (#1860)", () => {
  it("apps, layout, then late highlights, then late history: nothing on screen moves until the next visit", async () => {
    localStorage.setItem("quasar.library.sort", "recent");
    const highlights = deferred();
    const history = deferred();
    mocked.listApps.mockResolvedValue(APPS as never);
    mocked.getHighlights.mockReturnValue(highlights.promise);
    mocked.getPlayHistory.mockReturnValue(history.promise);
    render(home());
    await waitFor(() => expect(gridTiles()).toEqual(["Celeste", "Hades", "Portal 2"]));
    expect(screen.getByRole("region", { name: "Favourites" })).toBeInTheDocument();
    const drawn = page();

    await highlights.answer(HIGHLIGHTS);
    expect(page()).toBe(drawn);
    const drawnGrids = grids();
    expect(screen.queryByRole("button", { name: /^Sort/ })).toBeNull();
    await history.answer(HISTORY);
    expect(jumpBack()).toBeNull();
    expect(grids()).toBe(drawnGrids);
    // The menu arrives in the head row and names the order on screen, not the remembered one.
    expect(screen.getByRole("button", { name: "Sort: A–Z" })).toBeInTheDocument();

    fireEvent.click(screen.getByRole("link", { name: "to library" }));
    fireEvent.click(screen.getByRole("link", { name: "to home" }));
    expect(rail()).not.toBeNull();
    expect(jumpBack()).not.toBeNull();
    expect(gridTiles()).toEqual(["Portal 2", "Celeste", "Hades"]);
  });

  it("applies a sort picked after late history", async () => {
    const history = deferred();
    mocked.listApps.mockResolvedValue(APPS as never);
    mocked.getHighlights.mockResolvedValue({ items: [] } as never);
    mocked.getPlayHistory.mockReturnValue(history.promise);
    render(home());
    await waitFor(() => expect(gridTiles()).toEqual(["Celeste", "Hades", "Portal 2"]));
    await history.answer(HISTORY);
    fireEvent.click(screen.getByRole("button", { name: "Sort: A–Z" }));
    fireEvent.click(screen.getByRole("option", { name: "Recently played" }));
    expect(gridTiles()).toEqual(["Portal 2", "Celeste", "Hades"]);
  });

  it("a tab return adds no Jump back in to a drawn Home that had none", async () => {
    mocked.listApps.mockResolvedValue(APPS as never);
    mocked.getHighlights.mockResolvedValue({ items: [] } as never);
    mocked.getPlayHistory.mockResolvedValue({ items: [] } as never);
    render(home());
    await waitFor(() => expect(gridTiles()).toHaveLength(3));
    const drawn = page();
    mocked.getPlayHistory.mockResolvedValue(HISTORY as never);
    await reshowTab();
    expect(mocked.getPlayHistory).toHaveBeenCalledTimes(2);
    expect(page()).toBe(drawn);
    fireEvent.click(screen.getByRole("link", { name: "to library" }));
    fireEvent.click(screen.getByRole("link", { name: "to home" }));
    expect(jumpBack()).not.toBeNull();
  });

  it("a failed history read on tab return keeps the shelf and the sort", async () => {
    localStorage.setItem("quasar.library.sort", "recent");
    mocked.listApps.mockResolvedValue(APPS as never);
    mocked.getHighlights.mockResolvedValue({ items: [] } as never);
    mocked.getPlayHistory.mockResolvedValue(HISTORY as never);
    render(home());
    await waitFor(() => expect(gridTiles()).toEqual(["Portal 2", "Celeste", "Hades"]));
    const drawn = page();
    mocked.getPlayHistory.mockRejectedValue(new Error("boom"));
    await reshowTab();
    expect(mocked.getPlayHistory).toHaveBeenCalledTimes(2);
    expect(jumpBack()).not.toBeNull();
    expect(page()).toBe(drawn);
  });

  it("Try again never puts a partly loaded library back on Loading", async () => {
    mocked.listApps.mockRejectedValue(new PartialLoadError({ items: APPS.items.slice(0, 2) }, new Error("page 2 failed")));
    mocked.getHighlights.mockRejectedValue(new Error("boom"));
    mocked.getPlayHistory.mockRejectedValue(new Error("boom"));
    render(home());
    const retry = await screen.findByRole("button", { name: "Try again" });
    expect(gridTiles()).toHaveLength(2);

    mocked.listApps.mockResolvedValue(APPS as never);
    mocked.getHighlights.mockReturnValue(deferred().promise);
    mocked.getPlayHistory.mockReturnValue(deferred().promise);
    await settle(() => fireEvent.click(retry));
    expect(screen.queryByText("Loading…")).toBeNull();
    expect(gridTiles()).toHaveLength(3);
  });

  it("draws the rail, the shelf and the remembered sort at once when the reads are on time", async () => {
    localStorage.setItem("quasar.library.sort", "recent");
    const apps = deferred();
    mocked.listApps.mockReturnValue(apps.promise);
    mocked.getHighlights.mockResolvedValue(HIGHLIGHTS as never);
    mocked.getPlayHistory.mockResolvedValue(HISTORY as never);
    render(home());
    await act(async () => void (await new Promise((r) => setTimeout(r, 0))));
    expect(gridTiles()).toEqual([]);
    await apps.answer(APPS);
    expect(rail()).not.toBeNull();
    expect(jumpBack()).not.toBeNull();
    expect(gridTiles()).toEqual(["Portal 2", "Celeste", "Hades"]);
  });

  it("coming back to Home draws the kept rail at once, and a rail that is new then waits for the next visit", async () => {
    mocked.listApps.mockResolvedValue(APPS as never);
    mocked.getPlayHistory.mockResolvedValue(HISTORY as never);
    mocked.getHighlights.mockResolvedValue({ items: [] } as never);
    const { rerender } = render(home());
    await waitFor(() => expect(gridTiles()).toHaveLength(3));

    rerender(home(null));
    const refresh = deferred();
    mocked.getHighlights.mockReturnValue(refresh.promise);
    rerender(home());
    const drawn = page();
    await refresh.answer(HIGHLIGHTS);
    expect(page()).toBe(drawn);
    expect(rail()).toBeNull();

    rerender(home(null));
    mocked.getHighlights.mockReturnValue(deferred().promise);
    rerender(home());
    expect(rail()).not.toBeNull();
  });

  describe("the wait, once the library and the layout are in", () => {
    const tick = (ms: number) => act(async () => void (await vi.advanceTimersByTimeAsync(ms)));
    const after = (ms: number, v: unknown) => () => new Promise<never>((r) => setTimeout(() => r(v as never), ms));
    const never = () => new Promise<never>(() => {});

    beforeEach(() => {
      vi.useFakeTimers();
      mocked.listApps.mockResolvedValue(APPS as never);
    });

    /** Still on "Loading…", with nothing drawn that a rail or a shelf could move. */
    const expectLoading = () => {
      expect(screen.getByText("Loading…")).toBeInTheDocument();
      expect(gridTiles()).toEqual([]);
      expect(rail()).toBeNull();
      expect(screen.queryByRole("region", { name: "Favourites" })).toBeNull();
    };

    it("draws once, with the rail and the shelf, when both land at 200 ms", async () => {
      mocked.getHighlights.mockImplementation(after(200, HIGHLIGHTS));
      mocked.getPlayHistory.mockImplementation(after(200, HISTORY));
      render(home());
      await tick(0);
      expectLoading();
      await tick(199);
      expectLoading();
      await tick(1);
      expect(gridTiles()).toHaveLength(3);
      expect(rail()).not.toBeNull();
      expect(jumpBack()).not.toBeNull();
      const drawn = page();
      await tick(1000);
      expect(page()).toBe(drawn);
    });

    it.each(["highlights", "history"])("draws at 300 ms with only the %s when they land at 299 ms and the other never does", async (lands) => {
      const highlightsLand = lands === "highlights";
      mocked.getHighlights.mockImplementation(highlightsLand ? after(299, HIGHLIGHTS) : never);
      mocked.getPlayHistory.mockImplementation(highlightsLand ? never : after(299, HISTORY));
      render(home());
      await tick(0);
      await tick(299);
      expectLoading();
      await tick(1);
      expect(gridTiles()).toHaveLength(3);
      expect(rail() !== null).toBe(highlightsLand);
      expect(jumpBack() !== null).toBe(!highlightsLand);
    });

    it("does not wait when both are already in", async () => {
      mocked.getHighlights.mockResolvedValue(HIGHLIGHTS as never);
      mocked.getPlayHistory.mockResolvedValue(HISTORY as never);
      render(home());
      await tick(0);
      expect(gridTiles()).toHaveLength(3);
      expect(rail()).not.toBeNull();
      expect(jumpBack()).not.toBeNull();
    });

    it("does not wait for highlights when the layout does not show them", async () => {
      const sections = BUILTIN_HOME.sections.map((s) => ({ ...s, enabled: s.kind !== "highlights" }));
      vi.stubGlobal("fetch", async () => jsonResponse({ source: "user", sections }));
      mocked.getHighlights.mockImplementation(never);
      mocked.getPlayHistory.mockResolvedValue(HISTORY as never);
      render(home());
      await tick(0);
      expect(gridTiles()).toHaveLength(3);
      expect(jumpBack()).not.toBeNull();
    });

    it.each(["highlights", "history"])("does not wait for %s that failed", async (fails) => {
      const highlightsFail = fails === "highlights";
      if (highlightsFail) mocked.getHighlights.mockRejectedValue(new Error("boom"));
      else mocked.getHighlights.mockResolvedValue(HIGHLIGHTS as never);
      if (highlightsFail) mocked.getPlayHistory.mockResolvedValue(HISTORY as never);
      else mocked.getPlayHistory.mockRejectedValue(new Error("boom"));
      render(home());
      await tick(0);
      expect(gridTiles()).toHaveLength(3);
      expect(rail() !== null).toBe(!highlightsFail);
      expect(jumpBack() !== null).toBe(highlightsFail);
    });
  });

  it("draws the built-in layout when the layout read never answers", async () => {
    vi.useFakeTimers();
    vi.stubGlobal(
      "fetch",
      (_url: string, init?: RequestInit) =>
        new Promise((_, reject) => init?.signal?.addEventListener("abort", () => reject(init.signal?.reason))),
    );
    mocked.listApps.mockResolvedValue(APPS as never);
    mocked.getPlayHistory.mockResolvedValue(HISTORY as never);
    mocked.getHighlights.mockResolvedValue(HIGHLIGHTS as never);
    render(home());
    await act(async () => void (await vi.advanceTimersByTimeAsync(REQUEST_TIMEOUT_MS - 1)));
    expect(screen.getByText("Loading…")).toBeInTheDocument();
    expect(gridTiles()).toEqual([]);
    await act(async () => void (await vi.advanceTimersByTimeAsync(1)));
    expect(gridTiles()).toHaveLength(3);
    expect(rail()).not.toBeNull();
    expect(jumpBack()).not.toBeNull();
  });
});
