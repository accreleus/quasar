/**
 * The signed-in user's app catalogue (`GET /v1/apps`), loaded once for a whole
 * user area rather than once per consumer.
 *
 * Two things read it: the page that renders the library grid, and the shell's
 * command palette, which searches apps for everyone and routes a non-admin's
 * hit into /app/library?q= (spec §3.2). Mounted by the layout so the palette —
 * which lives above the routed page — can be handed the same list the page is
 * rendering, instead of opening a second read of the same endpoint.
 *
 * `setApps` is here because the favourite toggle is optimistic: it rewrites one
 * row before the PATCH lands. `useResource.setData` also discards any GET
 * already in flight, so a list read that predates the toggle cannot stomp it.
 *
 * The caller's play history (`GET /v1/me/play-history`) loads beside it and is
 * reloaded with it; `useLibraryExtras` joins the two. So does the Home layout:
 * kept here, Back from a game page has it at once.
 */

import { createContext, useContext, useMemo, type ReactNode } from "react";
import * as libraryApi from "../../api/library";
import type { App, AppsResponse, PlayHistoryItem } from "../../api/types";
import type { HomeLayout } from "../../api/home";
import { rethrowPartialData, useResource } from "../../lib/resource/react";
import { fetchHomeLayout } from "./home/homeLayout";

export interface LibraryCatalogValue {
  apps: App[];
  /** True only before the first load settles — a refresh never re-flashes it. */
  loading: boolean;
  /** The first load has finished, with data or an error; `loading` is false before it starts too. */
  settled: boolean;
  error: string | null;
  /** The whole catalogue has loaded before, so beside `error` the apps are all there, only old. */
  stale: boolean;
  reload: () => void;
  setApps: (updater: (apps: App[]) => App[]) => void;
  /** Null while it loads or after it failed (an older control plane has no such route). */
  playHistory: PlayHistoryItem[] | null;
  /** Null until the server has answered; a failed first read is the built-in layout. */
  homeLayout: HomeLayout | null;
}

const LibraryCatalogCtx = createContext<LibraryCatalogValue | null>(null);

export function LibraryCatalogProvider({ children }: { children: ReactNode }) {
  // The label is what a load failure reads as: "could not load library".
  const res = useResource({
    label: "library",
    initialData: [] as App[],
    fetch: async (ctx) => {
      try {
        return (await libraryApi.listApps(ctx.token, ctx.signal)).items;
      } catch (err) {
        rethrowPartialData<AppsResponse, App[]>(err, (r) => r.items);
      }
    },
  });
  const history = useResource<PlayHistoryItem[]>({
    label: "play history",
    fetch: async (ctx) => (await libraryApi.getPlayHistory(ctx.token)).items,
  });
  const playHistory = history.status === "ready" || history.status === "refreshing" ? (history.data ?? null) : null;

  const layout = useResource<HomeLayout>({
    label: "home layout",
    fetch: ({ token, signal, current }) => fetchHomeLayout(token, signal, current),
  });
  const homeLayout = layout.data ?? null;

  const value = useMemo<LibraryCatalogValue>(
    () => ({
      apps: res.data ?? [],
      loading: res.loading,
      settled: res.status !== "idle" && res.status !== "loading",
      error: res.errorMessage,
      stale: res.errorMessage !== null && res.updatedAt !== null,
      reload: () => {
        void res.refresh();
        void history.refresh();
        void layout.refresh();
      },
      setApps: res.setData,
      playHistory,
      homeLayout,
    }),
    [res.data, res.loading, res.status, res.errorMessage, res.updatedAt, res.refresh, res.setData, history.refresh, layout.refresh, playHistory, homeLayout],
  );

  return <LibraryCatalogCtx.Provider value={value}>{children}</LibraryCatalogCtx.Provider>;
}

/** Null outside a provider: the command palette also mounts in areas that have none. */
export function useOptionalLibraryCatalog(): LibraryCatalogValue | null {
  return useContext(LibraryCatalogCtx);
}

export function useLibraryCatalog(): LibraryCatalogValue {
  const value = useContext(LibraryCatalogCtx);
  if (!value) throw new Error("useLibraryCatalog must be used inside <LibraryCatalogProvider>");
  return value;
}
