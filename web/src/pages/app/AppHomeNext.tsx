// The logged-in landing page — built against
// design_handoff_v3/screens/home.html (spec §B).
//
// Sole `/app` landing page; the classic library page was retired (see
// libraryDetail.tsx header for what survived).
//
// THE VIEW IS THE ROUTE, NOT STATE: reads `location.pathname` ("/app" vs
// "/app/library") so the view is bookmarkable and back/forward works — no
// in-page view toggle.
//
// THE VIEW SLIDES, IT DOES NOT CUT. `.home-view` is keyed by view so a nav
// click mounts a fresh wrapper and home.css's enter animation runs; direction
// follows nav order (Home→Library = right, reverse = left).
// `prefers-reduced-motion: reduce` drops to an instant swap. The hero is
// Unmounted (not collapsed) across the switch — see Hero.tsx.
//
// Composition, not implementation. The parts live in ./home: Hero,
// FeaturedRail, LibraryGrid, LibraryTile, the three panels, and the two hooks
// that own launching (useLaunch) and the detail band (useDetailBand). What is
// left here is the page's own state, its keyboard model, and the wiring.
//
// DATA HONESTY: the featured rail is ranked and labelled SERVER-SIDE by
// GET /v1/me/highlights; this page holds no ranker of its own. See homeData.ts.

import { Suspense, useCallback, useEffect, useMemo, useRef, useState } from "react";
import type { ReactNode } from "react";
import { flushSync } from "react-dom";
import { useLocation, useNavigate } from "react-router-dom";
import * as libraryApi from "../../api/library";
import { ApiError } from "../../api/client";
import type { App, Highlight, Session } from "../../api/types";
import { useAuth } from "../../auth/context";
import { Button } from "../../components/Button";
import { useToast } from "../../components/Toast";
import { probeCodecs } from "../../webrtc/capability";
import { buildRailCards } from "./homeData";
import {
  LIVE_STATES,
  blockedFamilyIds,
  sharedLibraryIds,
  coverClassAt,
  familyRootApp,
  filterLibraryApps,
  sortLibraryApps,
  type KindFilter,
} from "./libraryGrid";
import { useLibraryCatalog } from "./libraryCatalog";
import { useLibrarySearch } from "./librarySearchContext";
import { useNewDesign } from "../../settings/OverlayPreferencesContext";
import { LetterIndex } from "./library/LetterIndex";
import { sectioned, tileMeta } from "./library/LetterSections";
import { LibraryToolbar } from "./library/LibraryToolbar";
import { useOrganised } from "./library/useOrganised";
import { useFuzzyFilter } from "./search/useFuzzy";
import type { SessionSummary } from "./sessionSummary";
import type { DetailBand as DetailBandType } from "./home/DetailBand";
import { Hero } from "./home/Hero";
import { FeaturedRail } from "./home/FeaturedRail";
import { LibraryGrid } from "./home/LibraryGrid";
import { LibraryTile } from "./home/LibraryTile";
import { WindowedGrid } from "./home/WindowedGrid";
import { groupBySource } from "./home/librarySources";
import { LibraryStates, SessionSummaryCard, StopSessionModal } from "./home/panels";
import { useDetailBand } from "./home/useDetailBand";
import { useHomeKeys } from "./home/useHomeKeys";
import { useLaunch } from "./home/useLaunch";
import { FavouritesShelf, JumpBackShelf } from "./home/Shelves";
import { BUILTIN_HOME, fetchHomeLayout, shownSections } from "./home/homeLayout";
import { useResource } from "../../lib/resource/react";
import type { OpenBandState } from "./game/GamePage";
import "../../styles/home.css";
import "../../styles/library-new.css";
import { detailBand, gamePage, sessionPage } from "../lazyPages";

type HomeView = "home" | "library";

function prefersReducedMotion(): boolean {
  return (
    typeof window !== "undefined" &&
    typeof window.matchMedia === "function" &&
    window.matchMedia("(prefers-reduced-motion: reduce)").matches
  );
}

// Classic layout only: the new design opens the game page instead. Fetched once the home
// page is up (below), so a tile click finds it loaded and renders without suspending.
const DetailBand = detailBand.component("DetailBand") as typeof DetailBandType;

export function AppHomeNext() {
  const { token, isAdmin } = useAuth();
  const navigate = useNavigate();
  const location = useLocation() as {
    pathname: string;
    state: ({ sessionSummary?: SessionSummary } & OpenBandState) | null;
  };
  const summary = location.state?.sessionSummary;
  // Home vs Library is derived from the URL — see the header. `startsWith` so a
  // trailing slash ("/app/library/") resolves the same way.
  const view: HomeView = location.pathname.startsWith("/app/library") ? "library" : "home";
  const { addToast } = useToast();
  const { query: search } = useLibrarySearch();
  // The hooks below run in both designs (hooks cannot branch); only the new
  // design reads their results.
  const newDesign = useNewDesign();
  useEffect(() => {
    if (!newDesign) detailBand.preload();
  }, [newDesign]);
  const organised = useOrganised();
  const fuzzyFilter = useFuzzyFilter();
  const e01 = newDesign ? organised : null;

  // Catalogue, loading and error come from the layout's one read (see
  // ./libraryCatalog) — the command palette in the shell above renders the same
  // list, and two components fetching /v1/apps is two answers to one question.
  const { apps, loading, error, reload: loadApps, setApps } = useLibraryCatalog();
  // Once the library is up, fetch the pages a tile opens while the browser is idle,
  // so the first open renders at once (lazyPages.ts). No idle callback (Safari):
  // hover and focus on a tile still preload.
  const libraryShown = !loading && apps.length > 0;
  useEffect(() => {
    if (!libraryShown) return;
    const id = window.requestIdleCallback?.(() => {
      gamePage.preload();
      sessionPage.preload();
    });
    return () => {
      if (id !== undefined) window.cancelIdleCallback(id);
    };
  }, [libraryShown]);
  const [mySessions, setMySessions] = useState<Session[]>([]);
  // Never fails: a 404 (older server) or any error reads as the built-in layout.
  const homeLayout = useResource({
    label: "home layout",
    initialData: BUILTIN_HOME,
    fetch: ({ token, signal }) => fetchHomeLayout(token, signal),
  });
  const sections = useMemo(() => shownSections(homeLayout.data ?? BUILTIN_HOME), [homeLayout.data]);
  const [highlights, setHighlights] = useState<Highlight[]>([]);
  const [stopTarget, setStopTarget] = useState<Session | null>(null);
  const [stopping, setStopping] = useState(false);
  const [kindFilter, setKindFilter] = useState<KindFilter>("all");

  // ── Home ↔ Library enter direction ────────────────────────────────────────
  // Derived during render, not in an effect: an effect would paint the new view
  // at rest before snapping it to the animation start (a visible flash). React
  // discards the first output, so the keyed wrapper below mounts already
  // carrying its direction. "none" on first load.
  const [prevView, setPrevView] = useState<HomeView>(view);
  const [enterDir, setEnterDir] = useState<"none" | "right" | "left">("none");
  if (prevView !== view) {
    setPrevView(view);
    setEnterDir(view === "library" ? "right" : "left");
  }

  const gridsRef = useRef<HTMLDivElement>(null);
  // The rail's scroll container lives in FeaturedRail but the roving-focus
  // model is the PAGE's — one model spanning both regions is the point — so the
  // page owns the ref and lends it to the rail.
  const railTrackRef = useRef<HTMLDivElement>(null);
  const codecCaps = useMemo(() => probeCodecs(), []);

  // ── The caller's own sessions ────────────────────────────────────────────
  useEffect(() => {
    if (!token) return;
    libraryApi
      .getMySessions(token)
      .then((res) => setMySessions(res.items ?? []))
      .catch(() => {
        /* endpoint unavailable or no sessions — only the live clock's fallback
           source is lost, and the rail itself comes from /v1/me/highlights */
      });
  }, [token]);

  // Independent fetch/state so a rail failure (500, network) never takes the
  // library grid down with it.
  useEffect(() => {
    if (!token) return;
    libraryApi
      .getHighlights(token)
      .then((res) => setHighlights(res.items ?? []))
      .catch(() => setHighlights([]));
  }, [token]);

  const liveSession = useMemo(
    () => mySessions.find((s) => LIVE_STATES.includes(s.state)) ?? null,
    [mySessions],
  );
  const liveApp = useMemo(
    () => (liveSession ? apps.find((a) => a.id === liveSession.app_id) ?? null : null),
    [liveSession, apps],
  );

  // Single-writer lock UX — presentation only; the server's 409 home_in_use is
  // the actual gate (CLAUDE.md invariant #6).
  const blockedIds = useMemo(
    () => blockedFamilyIds(apps, liveSession?.app_id ?? null, liveSession?.shared_home_app_id ?? null),
    [apps, liveSession],
  );
  const dimmedIds = useMemo(
    () => sharedLibraryIds(apps, liveSession?.shared_home_app_id ?? null),
    [apps, liveSession],
  );
  const blockedByName = useMemo(
    () => (liveApp ? familyRootApp(apps, liveApp)?.name ?? liveApp.name : null),
    [apps, liveApp],
  );

  // Cover colour keyed to the NAME order so a favourite toggle cannot recolour
  // the whole grid.
  const appsByName = useMemo(() => [...apps].sort((a, b) => a.name.localeCompare(b.name)), [apps]);
  const coverClassById = useMemo(() => {
    const m = new Map<string, string>();
    appsByName.forEach((a, i) => m.set(a.id, coverClassAt(i)));
    return m;
  }, [appsByName]);

  const sortedApps = useMemo(() => sortLibraryApps(appsByName), [appsByName]);
  // Kind + search, before the genre filter (the toolbar counts each genre over it).
  const kindApps = useMemo(
    () =>
      newDesign
        ? fuzzyFilter(filterLibraryApps(sortedApps, kindFilter, ""), search)
        : filterLibraryApps(sortedApps, kindFilter, search),
    [sortedApps, kindFilter, search, newDesign, fuzzyFilter],
  );
  const arrange = e01?.arrange;
  const metaFor = e01?.metaFor;
  const filteredApps = useMemo(() => (arrange ? arrange(kindApps) : kindApps), [kindApps, arrange]);

  /** The grids currently on screen, in DOM order. Home view is one flat grid;
   *  Library view is one grid per source group. */
  const sourceGroups = useMemo(() => groupBySource(filteredApps), [filteredApps]);
  const visibleLists = useMemo(
    () => (view === "library" ? sourceGroups.map((g) => g.apps) : [filteredApps]),
    [view, sourceGroups, filteredApps],
  );

  const detail = useDetailBand({
    token,
    visibleLists,
    onClearFilter: () => setKindFilter("all"),
    viewKey: `${view}|${kindFilter}|${search}`,
    smoothScroll: !prefersReducedMotion(),
  });
  // New design opens a game's page; the band stays for Classic layout.
  const openGamePage = useCallback(
    (app: App) => navigate(`/app/game/${app.id}`, { state: { from: "home" } }),
    [navigate],
  );
  // A new search replaces the list under a viewport that may be scrolled far
  // down it (a letter jump): bring the library head back so the results show.
  // The grid keeps its A–Z order; the ranked order is the popover's.
  const searched = useRef(search);
  useEffect(() => {
    if (searched.current === search) return;
    searched.current = search;
    const lib = newDesign ? gridsRef.current?.closest<HTMLElement>(".home-lib") : null;
    if (lib && lib.getBoundingClientRect().top < 0) lib.scrollIntoView({ block: "start" });
  }, [search, newDesign]);
  const launch = useLaunch({
    token,
    apps,
    liveSession,
    canDecodeH264: codecCaps.h264,
    fetchProfiles: detail.fetchProfiles,
    revealDetail: newDesign ? openGamePage : detail.reveal,
  });
  const busy = launch.launching || launch.resolvingId !== null;

  // ── Featured rail ─────────────────────────────────────────────────────────
  // `highlights` arrives ranked and labelled; this is a join + copy layer
  // only — no sort, no re-prioritisation (homeData.ts header).
  const appById = useMemo(() => new Map(apps.map((a) => [a.id, a])), [apps]);
  const kindById = useMemo(() => new Map(apps.map((a) => [a.id, a.kind])), [apps]);
  const featured = useMemo(
    () =>
      buildRailCards({
        highlights,
        knownAppIds: new Set(appById.keys()),
        sessions: mySessions,
        kinds: kindById,
      }),
    [highlights, appById, kindById, mySessions],
  );

  /**
   * The rail must earn its space: with a catalogue no larger than the rail
   * itself, every card duplicates a tile already on screen. Exception: a live
   * session's card is the one-press resume control, so it stays even then.
   */
  const showRail =
    featured.length > 0 &&
    (apps.length > featured.length || featured.some((c) => Boolean(c.sessionId)));

  /** The hero's promise ("launch anything") is false over an empty/failed
   *  catalogue, so it is not rendered then. */
  const showHero = view === "home" && !error && (loading || apps.length > 0);

  /**
   * Only segments that can match something — computed over the whole sorted
   * catalogue, not the filtered set, so typing in search can't make segments
   * disappear underneath the cursor.
   */
  const kindOptions = useMemo(() => {
    const has = (k: KindFilter) => filterLibraryApps(sortedApps, k, "").length > 0;
    return (
      [
        { value: "all" as const, label: "All" },
        { value: "favourite" as const, label: "Favourites" },
        { value: "game" as const, label: "Games" },
        { value: "desktop" as const, label: "Desktops" },
        { value: "launcher" as const, label: "Launchers" },
      ] as const
    ).filter((o) => o.value === "all" || has(o.value));
  }, [sortedApps]);

  // One app and one segment each is noise around a single tile.
  const showKindFilter = !error && sortedApps.length > 1 && kindOptions.length > 1;

  // Un-favouriting the last favourite (or a catalogue reload) can retire the
  // segment that is currently selected. Fall back to "All" rather than leaving
  // the page filtered by a control that is no longer on screen.
  useEffect(() => {
    if (!kindOptions.some((o) => o.value === kindFilter)) setKindFilter("all");
  }, [kindOptions, kindFilter]);

  const confirmStopSession = useCallback(async () => {
    if (!token || !stopTarget || stopping) return;
    setStopping(true);
    try {
      await libraryApi.stopSession(token, stopTarget.id);
      setMySessions((prev) => prev.filter((s) => s.id !== stopTarget.id));
      setStopTarget(null);
    } catch (err) {
      addToast({
        variant: "danger",
        title: "Couldn't stop session",
        body: err instanceof ApiError ? err.message : "Try again.",
      });
    } finally {
      setStopping(false);
    }
  }, [token, stopTarget, stopping, addToast]);

  const toggleFavourite = useCallback(
    async (app: App) => {
      if (!token) return;
      const next = !app.favourite;
      setApps((prev) => prev.map((a) => (a.id === app.id ? { ...a, favourite: next } : a)));
      try {
        if (next) await libraryApi.favouriteApp(token, app.id);
        else await libraryApi.unfavouriteApp(token, app.id);
      } catch (err) {
        setApps((prev) => prev.map((a) => (a.id === app.id ? { ...a, favourite: !next } : a)));
        addToast({
          variant: "danger",
          title: "Couldn't update favourite",
          body: err instanceof ApiError ? err.message : "Try again.",
        });
      }
    },
    [token, addToast],
  );

  const { openId, optionsOpen, close: closeDetail, setOptionsOpen, optionsToggleRef } = detail;
  const quickLaunch = launch.quickLaunch;
  // flushSync, not a bare setState: the band's interior is `inert` while the
  // overlay is open, and focusing an inert element is a no-op — the close has
  // to reach the DOM before focus returns to Adjust.
  const closeOptions = useCallback(() => {
    flushSync(() => setOptionsOpen(false));
    optionsToggleRef.current?.focus();
  }, [setOptionsOpen, optionsToggleRef]);
  const launchFromKey = useCallback((app: App) => void quickLaunch(app), [quickLaunch]);
  const resumeFromKey = useCallback(
    (sessionId: string) => navigate(`/app/session/${sessionId}`),
    [navigate],
  );
  useHomeKeys({
    apps,
    featured,
    blockedIds,
    railTrackRef,
    gridsRef,
    optionsOpen,
    bandOpen: openId !== null,
    smoothScroll: !prefersReducedMotion(),
    onCloseOptions: closeOptions,
    onCloseBand: closeDetail,
    onLaunch: launchFromKey,
    onResume: resumeFromKey,
    onFavourite: newDesign ? toggleFavourite : undefined,
  });

  const openApp = openId ? appById.get(openId) ?? null : null;

  // A game-page URL under Classic layout lands here asking for that game's band;
  // if the switch has flipped back meanwhile, the page gets the URL back.
  const wantedId = location.state?.openApp;
  const wanted = wantedId ? appById.get(wantedId) : undefined;
  const { reveal } = detail;
  useEffect(() => {
    if (wantedId && newDesign) navigate(`/app/game/${wantedId}`, { replace: true, state: { from: "home" } });
    else if (wanted) {
      reveal(wanted, false);
      navigate("/app", { replace: true, state: null });
    }
  }, [wantedId, wanted, newDesign, reveal, navigate]);

  const renderDetail = useCallback(
    (app: App): ReactNode =>
      openApp && detail.insertAfterId === app.id ? (
        <Suspense fallback={null}>
          <DetailBand
            // Keyed by app: two apps in one row share this slot, and a carried-over
            // draft would show app A's selection under app B's name.
            key={openApp.id}
            ref={detail.detailRef}
            app={openApp}
            codecCaps={codecCaps}
            launching={launch.launching}
            waitingForSlot={launch.waitingForSlot}
            waitingReason={launch.waitingReason}
            profiles={detail.profilesFor(openApp.id)}
            optionsOpen={optionsOpen}
            optionsToggleRef={optionsToggleRef}
            onToggleOptions={() => setOptionsOpen(!optionsOpen)}
            onCloseOptions={closeOptions}
            onRetryProfiles={() => void detail.fetchProfiles(openApp)}
            onClose={closeDetail}
            onConfirmProfile={(profileId, streamCodec, pyrowave) =>
              void launch.launchApp(openApp, profileId, streamCodec, pyrowave)
            }
            onToggleFavourite={() => void toggleFavourite(openApp)}
            isBlocked={blockedIds.has(openApp.id)}
            blockedByName={blockedByName}
            sharedLibrary={dimmedIds.has(openApp.id)}
            liveSessionId={liveSession?.id ?? null}
            isLive={liveSession?.app_id === openApp.id}
            onResume={() => {
              if (liveSession) navigate(`/app/session/${liveSession.id}`);
            }}
          />
        </Suspense>
      ) : null,
    [
      openApp,
      detail,
      codecCaps,
      launch,
      optionsOpen,
      setOptionsOpen,
      optionsToggleRef,
      closeOptions,
      closeDetail,
      toggleFavourite,
      blockedIds,
      dimmedIds,
      blockedByName,
      liveSession,
      navigate,
    ],
  );

  const renderGrid = useCallback(
    (list: readonly App[], key: string) => (
      <WindowedGrid
        key={key}
        list={list}
        pinIds={[openId, detail.insertAfterId]}
        tile={(app) => (
          <LibraryTile
            key={app.id}
            app={app}
            isRunning={liveSession?.app_id === app.id}
            isBlocked={blockedIds.has(app.id)}
            blockedByName={blockedByName}
            isDimmed={dimmedIds.has(app.id)}
            isOpen={openId === app.id}
            isBusy={busy}
            coverClass={coverClassById.get(app.id) ?? coverClassAt(0)}
            tileRef={detail.setTileRef(app.id)}
            onOpen={() => (newDesign ? openGamePage(app) : detail.open(app, list))}
            onPlay={() => void quickLaunch(app)}
            detail={renderDetail(app)}
            meta={metaFor && tileMeta(metaFor, app)}
            opensPage={newDesign}
            onFavourite={newDesign ? () => void toggleFavourite(app) : undefined}
          />
        )}
      />
    ),
    [
      liveSession,
      blockedIds,
      dimmedIds,
      blockedByName,
      openId,
      busy,
      coverClassById,
      detail,
      quickLaunch,
      renderDetail,
      metaFor,
      newDesign,
      openGamePage,
      toggleFavourite,
    ],
  );

  const shelfTile = {
    busy,
    liveAppId: liveSession?.app_id ?? null,
    blockedIds,
    dimmedIds,
    blockedByName,
    coverClass: (a: App) => coverClassById.get(a.id) ?? coverClassAt(0),
    onOpen: openGamePage,
    onPlay: (a: App) => void quickLaunch(a),
  };

  const firstHighlights = sections.find((s) => s.kind === "highlights");
  const hero = showHero && (
    <Hero key="hero" hasRail={showRail && Boolean(firstHighlights)}>
      {showRail && firstHighlights && (
        <FeaturedRail
          label={firstHighlights.title}
          cards={featured}
          trackRef={railTrackRef}
          appById={appById}
          coverClassById={coverClassById}
          busy={busy}
          blockedIds={blockedIds}
          dimmedIds={dimmedIds}
          onOpen={(app) => (newDesign ? openGamePage(app) : detail.reveal(app, false))}
          onPlay={(card, app) => {
            if (card.sessionId) navigate(`/app/session/${card.sessionId}`);
            else void quickLaunch(app);
          }}
        />
      )}
    </Hero>
  );

  // ── Render ────────────────────────────────────────────────────────────────
  return (
    <div className="home" data-view={view}>
      {summary && (
        <SessionSummaryCard
          summary={summary}
          onDismiss={() => navigate("/app", { replace: true, state: null })}
        />
      )}

      {/* Keyed by view so React mounts a fresh wrapper per nav (lets the
          one-shot CSS animation run). Summary/error/stop-modal stay outside
          it — a modal inside an `overflow: clip` box is asking for trouble. */}
      <div className="home-view" key={view} data-enter={enterDir}>
        {!firstHighlights && hero}
        {sections.map((section) => {
          // The hero is page chrome: it renders once, at the first highlights
          // section (or first of all, rail-less, when there is none).
          if (section.kind === "highlights") return section === firstHighlights && hero;
          if (!newDesign || view !== "home" || error) return null;
          return section.kind === "favourites" ? (
            <FavouritesShelf key={section.id} id={section.id} title={section.title} apps={filterLibraryApps(sortedApps, "favourite", "")} tile={shelfTile} />
          ) : (
            <JumpBackShelf key={section.id} id={section.id} title={section.title} apps={apps} tile={shelfTile} />
          );
        })}

        <LibraryGrid
          view={view}
          count={loading || error ? null : filteredApps.length}
          showFilter={showKindFilter}
          kindFilter={kindFilter}
          kindOptions={kindOptions}
          onKindFilter={setKindFilter}
          actions={
            liveSession && (
              <Button variant="ghost" onClick={() => setStopTarget(liveSession)}>
                Stop session
              </Button>
            )
          }
          groups={view === "library" ? sourceGroups : null}
          apps={filteredApps}
          renderGrid={e01 ? sectioned(e01.sort, filteredApps.length, renderGrid) : renderGrid}
          gridsRef={gridsRef}
          headExtra={e01 && !error && <LibraryToolbar o={e01} apps={kindApps} />}
          index={e01 && !error && <LetterIndex o={e01} apps={filteredApps} />}
        >
          <LibraryStates
            loading={loading}
            error={error}
            total={apps.length}
            matched={filteredApps.length}
            search={search}
            filtered={kindFilter !== "all"}
            isAdmin={isAdmin}
            onRetry={loadApps}
            onAddApps={() => navigate("/admin/library/apps")}
            onClearFilter={() => setKindFilter("all")}
          />
        </LibraryGrid>
      </div>

      {stopTarget && (
        <StopSessionModal
          stopping={stopping}
          onCancel={() => setStopTarget(null)}
          onConfirm={() => void confirmStopSession()}
        />
      )}
    </div>
  );
}
