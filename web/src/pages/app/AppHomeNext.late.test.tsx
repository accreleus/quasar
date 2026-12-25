// Home when an optional read is late: nothing already on screen moves, and Home does not wait.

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
  it("apps, layout, then late highlights, then late history: nothing on screen changes until the next visit", async () => {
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
    await history.answer(HISTORY);
    expect(page()).toBe(drawn);

    fireEvent.click(screen.getByRole("link", { name: "to library" }));
    fireEvent.click(screen.getByRole("link", { name: "to home" }));
    expect(rail()).not.toBeNull();
    expect(jumpBack()).not.toBeNull();
    expect(gridTiles()).toEqual(["Portal 2", "Celeste", "Hades"]);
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
