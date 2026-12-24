// Session status — single revision-gated observer feeding launch progress,
// stream health, display readback, host-lost detection, and swap transitions (B4).
//
// `externalSize`/`externalResizeSupported` are also written from OUTSIDE this
// hook, by useDisplayPatch.ts on ack/revert (same PATCH endpoint the observer
// reads) — their setters are returned raw for that hook to call directly.
import { shaderPercent as shaderPercentOf } from "./launchProgress";
import { useCallback, useEffect, useRef, useState, type Dispatch, type SetStateAction } from "react";
import type { Session } from "../../api/types";
import { healthBanner, type HealthBanner } from "./streamHealth";
import { accessRevokedFailure, gameExitedFailure, launchFailureFromSession, settleFailure, showsAfterReveal, type LaunchFailure } from "./sessionFailure";
import { isHostLost, serverLaunch, type ServerLaunch } from "./sessionLifecycle";
import { LEGACY_REVEAL_MAX_MS, legacyLaunch } from "./legacyLifecycle";
import { createSessionObserver, type SessionObserver } from "./sessionObserver";

export interface SessionStatus {
  /** Shared revision-gated session observer (SSE first, one adaptive fallback poll). */
  observer: SessionObserver | null;
  /** Set to true when a host-offline reap is detected (state=failed, state_detail=host_lost). */
  hostLost: boolean;
  /** AS10-06: the latest computed stream-health banner (null = healthy / none). */
  health: HealthBanner | null;
  /** Task 13: session.started_at, for the drawer header's elapsed timer. */
  startedAt: string | null;
  /** The session's pinned stream WxH, from the observer. Null until the first read answers. */
  polledStreamSize: { w: number; h: number } | null;
  /** The server's `app_id`; null until it answers. Never from an answer older than one already applied. */
  polledAppId: string | null;
  /** Adaptive external resolution (§D5/§D6): what is ENCODED right now; null = still at launch size. */
  externalSize: { w: number; h: number } | null;
  /** Raw setter — also called by useDisplayPatch on ack/revert (see module header). */
  setExternalSize: Dispatch<SetStateAction<{ w: number; h: number } | null>>;
  /** The server's ordered rung list; null until the first read answers. */
  streamRungs: [number, number][] | null;
  /** undefined (= supported) unless told otherwise. */
  externalResizeSupported: boolean | undefined;
  /** Raw setter — also called by useDisplayPatch on a 409 external_resize_unsupported. */
  setExternalResizeSupported: Dispatch<SetStateAction<boolean | undefined>>;
  /** ABR resolution ladder (T6b): who owns the external size right now. */
  externalOwner: "auto" | "pinned" | undefined;
  /** Amendment 84 (#996): the session's live render size, as the control plane
   *  caches it. Null until it knows one; a render size EQUAL to the pinned stream
   *  size is the session default ("match the stream"). */
  polledRenderSize: { w: number; h: number } | null;
  /** Amendment 84: the session's live UI scale, null until the control plane
   *  knows it. 1 is the session default. */
  polledUiScale: number | null;
  /** UX assessment §2.2: the loader's substage copy while a launch is still in progress.
   *  Null once a typed read has landed: `serverLaunch` says it instead. */
  launchDetail: string | null;
  /** The typed launch phase and stall budget; null for a server without them. */
  serverLaunch: ServerLaunch | null;
  /** Steam's shader progress (0-100) while the app boots; null when the read carries none. */
  shaderPercent: number | null;
  /** UX assessment §2.2: the loader's terminal verdict. Sticky once set. */
  launchFailure: LaunchFailure | null;
  /** The only way the sticky verdict is written — also called by SessionPage's WebRTC callbacks. */
  noteFailure: (next: LaunchFailure) => void;
  /** #484 §3.2: may the stream be shown (`ready_to_reveal`)? Sticky. */
  appPresented: boolean;
  /** #482: has a host accepted this session (`host_id` set, or state past `assigned`)? Sticky. */
  hostAssigned: boolean;
  /** #482: has the control plane reported `state === "running"`? Sticky. */
  sessionRunning: boolean;
  /** Poll once to find out why the WebRTC session dropped (host lost, access
   * revoked) — called by SessionPage on a disconnect signature or a refused
   * reconnect. */
  pollEndReason: () => Promise<void>;
}

export function useSessionStatus(
  authToken: string | null | undefined,
  sessionId: string | undefined,
  stopping: boolean,
  /** True once the loader's reveal has begun: from then on it is inert, and only the loader can show a launch verdict. */
  revealStartedRef: { readonly current: boolean },
): SessionStatus {
  const [launchDetail, setLaunchDetail] = useState<string | null>("scheduling host");
  const [launchFailure, setLaunchFailure] = useState<LaunchFailure | null>(null);
  const [appPresented, setAppPresented] = useState(false);
  const [launch, setLaunch] = useState<ServerLaunch | null>(null);
  const [serverReveals, setServerReveals] = useState(false);
  const [shaderPercent, setShaderPercent] = useState<number | null>(null);
  const [hostLost, setHostLost] = useState(false);
  const [health, setHealth] = useState<HealthBanner | null>(null);
  const [startedAt, setStartedAt] = useState<string | null>(null);
  const [polledStreamSize, setPolledStreamSize] = useState<{ w: number; h: number } | null>(null);
  const [polledAppId, setPolledAppId] = useState<string | null>(null);
  const [externalSize, setExternalSize] = useState<{ w: number; h: number } | null>(null);
  const [polledRenderSize, setPolledRenderSize] = useState<{ w: number; h: number } | null>(null);
  const [polledUiScale, setPolledUiScale] = useState<number | null>(null);
  const [streamRungs, setStreamRungs] = useState<[number, number][] | null>(null);
  const [externalResizeSupported, setExternalResizeSupported] = useState<boolean | undefined>(
    undefined,
  );
  const [externalOwner, setExternalOwner] = useState<"auto" | "pinned" | undefined>(undefined);
  const [hostAssigned, setHostAssigned] = useState(false);
  const [sessionRunning, setSessionRunning] = useState(false);
  const [observer, setObserver] = useState<SessionObserver | null>(null);
  const observerRef = useRef<SessionObserver | null>(null);
  const appPresentedRef = useRef(appPresented);
  appPresentedRef.current = appPresented;
  const revealStartedLatest = useRef(revealStartedRef);
  revealStartedLatest.current = revealStartedRef;

  const notePlacement = useCallback((session: Session) => {
    const placed =
      session.host_id != null ||
      session.state === "starting" ||
      session.state === "running";
    if (placed) setHostAssigned(true);
    if (session.state === "running") setSessionRunning(true);
  }, []);

  const noteFailure = useCallback((next: LaunchFailure) => {
    if (revealStartedLatest.current.current && !showsAfterReveal(next)) return;
    setLaunchFailure((prev) => settleFailure(prev, next));
  }, []);

  // One observer per (authToken, sessionId): SSE first, one adaptive fallback poll.
  useEffect(() => {
    if (!authToken || !sessionId) {
      observerRef.current = null;
      setObserver(null);
      return;
    }
    const obs = createSessionObserver(authToken, sessionId);
    obs.setFast("launch", !appPresentedRef.current);
    observerRef.current = obs;
    setObserver(obs);

    const unsubscribe = obs.subscribe((session) => {
      // 1. Health, stream metadata, host-lost, and post-reveal end verdicts.
      setPolledAppId(session.app_id);
      if (isHostLost(session)) {
        setHostLost(true);
        return;
      }
      const revoked = accessRevokedFailure(session);
      if (revoked) noteFailure(revoked);
      const exited = gameExitedFailure(session, revealStartedLatest.current.current);
      if (exited) noteFailure(exited);
      notePlacement(session);
      setHealth(healthBanner(session, appPresentedRef.current));
      setStartedAt(session.started_at);

      const s = session.stream as
        | {
            width?: number;
            height?: number;
            external_width?: number;
            external_height?: number;
            rungs?: [number, number][];
            external_resize_supported?: boolean;
            external_owner?: "auto" | "pinned";
            render_width?: number;
            render_height?: number;
            ui_scale?: number;
          }
        | undefined;
      if (s?.width && s.height) setPolledStreamSize({ w: s.width, h: s.height });
      if (s?.rungs) setStreamRungs(s.rungs);
      if (s?.external_resize_supported != null) {
        setExternalResizeSupported(s.external_resize_supported);
      }
      if (s?.external_width && s.external_height) {
        setExternalSize({ w: s.external_width, h: s.external_height });
      }
      if (s?.render_width && s.render_height) {
        setPolledRenderSize({ w: s.render_width, h: s.render_height });
      }
      if (s?.ui_scale != null) setPolledUiScale(s.ui_scale);
      setExternalOwner(s?.external_owner);

      // 2. Pre-reveal failure verdicts and launch progress.
      if (!revealStartedLatest.current.current) {
        const verdict = launchFailureFromSession(session);
        if (verdict) {
          noteFailure(verdict);
          return;
        }
      }
      if (appPresentedRef.current) return;
      setShaderPercent(shaderPercentOf(session));
      const typed = serverLaunch(session);
      setLaunch((prev) =>
        prev?.phase === typed?.phase && prev?.stallMs === typed?.stallMs ? prev : typed,
      );
      if (typed) {
        setServerReveals(true);
        setLaunchDetail(null);
        if (session.ready_to_reveal) setAppPresented(true);
        return;
      }
      const legacy = legacyLaunch(session);
      if (!legacy) return;
      if (legacy.detail !== undefined) setLaunchDetail(legacy.detail);
      if (legacy.presented) setAppPresented(true);
    });

    return () => {
      unsubscribe();
      obs.stop();
      if (observerRef.current === obs) {
        observerRef.current = null;
      }
      setObserver((prev) => (prev === obs ? null : prev));
    };
  }, [authToken, sessionId, noteFailure, notePlacement]);

  // Drop fallback polling from 1 s to 5 s once the app has presented (and
  // re-evaluate healthBanner suppression on the latest snapshot).
  useEffect(() => {
    const obs = observerRef.current;
    if (!obs) return;
    obs.setFast("launch", !appPresented);
    const latest = obs.latest();
    if (latest) {
      setHealth(healthBanner(latest, appPresented));
    }
  }, [appPresented]);

  // When the WebRTC session drops unexpectedly, trigger one read through the
  // shared observer to find out why (host lost, access revoked, etc.).
  const pollEndReason = useCallback(async () => {
    if (!authToken || !sessionId || stopping) return;
    const session = await observerRef.current?.pollNow();
    if (!session) return;
    if (isHostLost(session)) setHostLost(true);
    const verdict = launchFailureFromSession(session);
    if (verdict) noteFailure(verdict);
  }, [authToken, sessionId, stopping, noteFailure]);

  // Old-server path: bounds how long the loader waits for the reveal, armed from mount
  // until the app presents or a typed read shows the server holds that clock.
  useEffect(() => {
    if (appPresented || serverReveals) return;
    const t = setTimeout(() => {
      console.warn(
        `session: app-present reveal cap (${LEGACY_REVEAL_MAX_MS}ms) reached — revealing the stream anyway`,
      );
      setAppPresented(true);
    }, LEGACY_REVEAL_MAX_MS);
    return () => clearTimeout(t);
  }, [appPresented, serverReveals]);

  return {
    observer,
    hostLost,
    health,
    startedAt,
    polledStreamSize,
    polledAppId,
    externalSize,
    setExternalSize,
    streamRungs,
    externalResizeSupported,
    setExternalResizeSupported,
    externalOwner,
    polledRenderSize,
    polledUiScale,
    launchDetail,
    serverLaunch: launch,
    shaderPercent,
    launchFailure,
    noteFailure,
    appPresented,
    hostAssigned,
    sessionRunning,
    pollEndReason,
  };
}
