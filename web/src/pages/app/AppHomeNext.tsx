// The logged-in landing page — built against
// design_handoff_v3/screens/home.html (spec §B).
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
// FeaturedRail, LibraryGrid, LibraryTile, the three panels, and the hook that
// owns launching (useLaunch). What is left here is the page's own state, its
// keyboard model, and the wiring.
//
// DATA HONESTY: the featured rail is ranked and labelled SERVER-SIDE by
// GET /v1/me/highlights; this page holds no ranker of its own. See homeData.ts.

import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { useLocation, useNavigate } from "react-router-dom";
import * as libraryApi from "../../api/library";
import { ApiError } from "../../api/client";
import type { App, Session } from "../../api/types";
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
import { LetterIndex } from "./library/LetterIndex";
import { useLibraryExtras } from "./library/libraryExtras";
import { sectioned, tileMeta } from "./library/LetterSections";
import { LibraryToolbar } from "./library/LibraryToolbar";
import { useOrganised } from "./library/useOrganised";
import { useFuzzyFilter } from "./search/useFuzzy";
import type { SessionSummary } from "./sessionSummary";
import { Hero } from "./home/Hero";
import { FeaturedRail } from "./home/FeaturedRail";
import { LibraryGrid } from "./home/LibraryGrid";
import { LibraryTile } from "./home/LibraryTile";
import { WindowedGrid } from "./home/WindowedGrid";
import { groupBySource } from "./home/librarySources";
import { LibraryStates, SessionSummaryCard, StopSessionModal } from "./home/panels";
import { useHomeKeys } from "./home/useHomeKeys";
import { useLaunch } from "./home/useLaunch";
import { FavouritesShelf, JumpBackShelf } from "./home/Shelves";
import { shownSections } from "./home/homeLayout";
import "../../styles/home.css";
import "../../styles/library-new.css";
import { gamePage, sessionPage } from "../lazyPages";

type HomeView = "home" | "library";

/** How long Home, with the library and layout in hand, stays on "Loading…" for the highlights and play history. */
const OPTIONAL_READS_WAIT_MS = 300;

function prefersReducedMotion(): boolean {
  return (
    typeof window !== "undefined" &&
    typeof window.matchMedia === "function" &&
    window.matchMedia("(prefers-reduced-motion: reduce)").matches
  );
}

export function AppHomeNext() {
  const { token, isAdmin } = useAuth();
  const navigate = useNavigate();
  const location = useLocation() as {
    pathname: string;
    state: { sessionSummary?: SessionSummary } | null;
  };
  const summary = location.state?.sessionSummary;
  // Home vs Library is derived from the URL — see the header. `startsWith` so a
  // trailing slash ("/app/library/") resolves the same way.
  const view: HomeView = location.pathname.startsWith("/app/library") ? "library" : "home";
  const { addToast } = useToast();
  const { query: search } = useLibrarySearch();
  const fuzzyFilter = useFuzzyFilter();

  // Catalogue, loading and error come from the layout's one read (see
  // ./libraryCatalog) — the command palette in the shell above renders the same
  // list, and two components fetching /v1/apps is two answers to one question.
  const {
    apps,
    settled,
    error,
    stale,
    reload: loadApps,
    setApps,
    homeLayout,
    highlights,
    highlightsSettled,
    refreshHighlights,
    historySettled,
  } = useLibraryCatalog();
  // No rail or shelf until the layout is known: a guess would flash the built-in one.
  const sections = useMemo(() => (homeLayout ? shownSections(homeLayout) : []), [homeLayout]);
  // Home also waits for the layout: drawn before it, the library is pushed down by the hero
  // and shelves. Library has neither, and a failed catalogue renders neither.
  const unready = !settled || (view === "home" && !homeLayout && !error);
  // What was missing when this visit to Home first drew the library (null until then). It stays
  // out until the next visit: arriving late, it would push down what is already on screen.
  // `sort`: a remembered "Recently played" would reorder the grid, so it waits for a pick.
  const [late, setLate] = useState<{ rail: boolean; shelf: boolean; sort: boolean } | null>(null);
  const optionalSettled = historySettled && (highlightsSettled || !sections.some((s) => s.kind === "highlights"));
  // Over once Home has drawn a library, a partly loaded one beside an error included: that one
  // never goes back to "Loading…" for these reads.
  const [waitOver, setWaitOver] = useState(false);
  const holding = !unready && view === "home" && !error && apps.length > 0 && !optionalSettled && !waitOver;
  useEffect(() => {
    if (!holding) return;
    const timer = setTimeout(() => setWaitOver(true), OPTIONAL_READS_WAIT_MS);
    return () => clearTimeout(timer);
  }, [holding]);
  const loading = unready || holding;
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
    setLate(null);
  }
  const extras = useLibraryExtras();
  const organised = useOrganised(extras, late?.sort ?? false);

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

  // Coming back draws the rail the catalogue kept, then brings its cards up to date.
  // On the first mount this does nothing: the provider has not started its own read yet.
  useEffect(() => {
    void refreshHighlights();
  }, [refreshHighlights]);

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
    () => fuzzyFilter(filterLibraryApps(sortedApps, kindFilter), search),
    [sortedApps, kindFilter, search, fuzzyFilter],
  );
  const { arrange, metaFor } = organised;
  const filteredApps = useMemo(() => arrange(kindApps), [kindApps, arrange]);

  const sourceGroups = useMemo(() => groupBySource(filteredApps), [filteredApps]);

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
    const lib = gridsRef.current?.closest<HTMLElement>(".home-lib");
    if (lib && lib.getBoundingClientRect().top < 0) lib.scrollIntoView({ block: "start" });
  }, [search]);
  // A failed read refuses the launch, which opens the game page: that page says why.
  const fetchProfiles = useCallback(
    async (app: App) => (token ? libraryApi.getProfiles(token, app.id).catch(() => null) : null),
    [token],
  );
  const launch = useLaunch({
    token,
    apps,
    liveSession,
    canDecodeH264: codecCaps.h264,
    fetchProfiles,
    revealDetail: openGamePage,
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
    !loading &&
    featured.length > 0 &&
    (apps.length > featured.length || featured.some((c) => Boolean(c.sessionId))) &&
    !late?.rail;
  if (view === "home" && libraryShown) {
    if (!waitOver) setWaitOver(true);
    if (!error && !late) {
      setLate({ rail: !showRail, shelf: !apps.some((a) => extras?.[a.id]?.play), sort: extras === null });
    }
  }

  /** The hero's promise ("launch anything") is false over an empty/failed
   *  catalogue, so it is not rendered then. */
  const showHero = view === "home" && !error && (loading || apps.length > 0);

  /**
   * Only segments that can match something — computed over the whole sorted
   * catalogue, not the filtered set, so typing in search can't make segments
   * disappear underneath the cursor.
   */
  const kindOptions = useMemo(() => {
    const has = (k: KindFilter) => filterLibraryApps(sortedApps, k).length > 0;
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

  const quickLaunch = launch.quickLaunch;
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
    smoothScroll: !prefersReducedMotion(),
    onLaunch: launchFromKey,
    onResume: resumeFromKey,
    onFavourite: toggleFavourite,
  });

  const renderGrid = useCallback(
    (list: readonly App[], key: string) => (
      <WindowedGrid
        key={key}
        list={list}
        tile={(app) => (
          <LibraryTile
            key={app.id}
            app={app}
            isRunning={liveSession?.app_id === app.id}
            isBlocked={blockedIds.has(app.id)}
            blockedByName={blockedByName}
            isDimmed={dimmedIds.has(app.id)}
            isBusy={busy}
            coverClass={coverClassById.get(app.id) ?? coverClassAt(0)}
            onOpen={() => openGamePage(app)}
            onPlay={() => void quickLaunch(app)}
            meta={metaFor && tileMeta(metaFor, app)}
            onFavourite={() => void toggleFavourite(app)}
          />
        )}
      />
    ),
    [
      liveSession,
      blockedIds,
      dimmedIds,
      blockedByName,
      busy,
      coverClassById,
      quickLaunch,
      metaFor,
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
  // Held until the layout is known: it says where the hero goes.
  const hero = showHero && homeLayout && (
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
          onOpen={openGamePage}
          onPlay={(card, app) => {
            if (card.sessionId) navigate(`/app/session/${card.sessionId}`);
            else void quickLaunch(app);
          }}
        />
      )}
    </Hero>
  );

  const states = (
    <LibraryStates
      loading={loading}
      error={error}
      stale={stale}
      total={apps.length}
      matched={filteredApps.length}
      search={search}
      filtered={kindFilter !== "all"}
      isAdmin={isAdmin}
      onRetry={loadApps}
      onAddApps={() => navigate("/admin/library/apps")}
      onClearFilter={() => setKindFilter("all")}
    />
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
          if (view !== "home" || error || loading) return null;
          return section.kind === "favourites" ? (
            <FavouritesShelf key={section.id} id={section.id} title={section.title} apps={filterLibraryApps(sortedApps, "favourite")} tile={shelfTile} />
          ) : (
            <JumpBackShelf key={section.id} id={section.id} title={section.title} apps={apps} extras={late?.shelf ? null : extras} tile={shelfTile} />
          );
        })}

        {loading && view === "home" ? (
          <div className="home-lib">{states}</div>
        ) : (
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
            renderGrid={sectioned(organised.sort, filteredApps.length, renderGrid)}
            gridsRef={gridsRef}
            headExtra={!error && <LibraryToolbar o={organised} apps={kindApps} />}
            index={!error && <LetterIndex o={organised} apps={filteredApps} />}
          >
            {states}
          </LibraryGrid>
        )}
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
