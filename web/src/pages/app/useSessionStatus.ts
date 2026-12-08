// Session polling — health/host-lost/launch-progress (AS10-06, #484 §3.2/§3.3).
// Extracted verbatim out of SessionPage as a behaviour-preserving move: same
// poll cadences, fail-open rules, and setState ordering.
//
// `externalSize`/`externalResizeSupported` are also written from OUTSIDE this
// hook, by useDisplayPatch.ts on ack/revert (same PATCH endpoint the poll
// below reads) — their setters are returned raw for that hook to call
// directly.
import { shaderPercent as shaderPercentOf } from "./launchProgress";
import { useCallback, useEffect, useRef, useState, type Dispatch, type SetStateAction } from "react";
import { getSession } from "../../api/library";
import type { Session } from "../../api/types";
import { reportBestEffortFailure } from "../../lib/reportBestEffortFailure";
import { healthBanner, type HealthBanner } from "./streamHealth";
import { accessRevokedFailure, gameExitedFailure, launchFailureFromSession, settleFailure, showsAfterReveal, type LaunchFailure } from "./sessionFailure";
import { createRevisionGate, isHostLost, serverLaunch, type ServerLaunch } from "./sessionLifecycle";
import { LEGACY_REVEAL_MAX_MS, legacyLaunch } from "./legacyLifecycle";
import { watchSessionEvents } from "./sessionEvents";

export interface SessionStatus {
  /** Set to true when a host-offline reap is detected (state=failed, state_detail=host_lost). */
  hostLost: boolean;
  /** AS10-06: the latest computed stream-health banner (null = healthy / none). */
  health: HealthBanner | null;
  /** Task 13: session.started_at, for the drawer header's elapsed timer. */
  startedAt: string | null;
  /** The session's pinned stream WxH, from the 5s poll. Null until the first poll answers. */
  polledStreamSize: { w: number; h: number } | null;
  /** The server's `app_id` from the health poll; null until it answers. Never from an
   *  answer older than one already applied. */
  polledAppId: string | null;
  /** Adaptive external resolution (§D5/§D6): what is ENCODED right now; null = still at launch size. */
  externalSize: { w: number; h: number } | null;
  /** Raw setter — also called by useDisplayPatch on ack/revert (see module header). */
  setExternalSize: Dispatch<SetStateAction<{ w: number; h: number } | null>>;
  /** The server's ordered rung list; null until the first poll answers. */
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
  // Sticky once set; derived only from the control plane's session record
  // (launch poll below), never a client-side guess.
  const [launchFailure, setLaunchFailure] = useState<LaunchFailure | null>(null);
  const [appPresented, setAppPresented] = useState(false);
  const [launch, setLaunch] = useState<ServerLaunch | null>(null);
  // The server's reveal deadline replaces the client's cap once it is known to have one.
  const [serverReveals, setServerReveals] = useState(false);
  // One gate for every read this hook applies (lifetime: one session id).
  const [newEnough] = useState(createRevisionGate);
  // The event stream feeds the same appliers as the polls below, which skip
  // their ticks while it is live (sessionEvents.ts).
  const streamLive = useRef(false);
  const appliers = useRef<{ health?: (s: Session) => void; launch?: (s: Session) => void }>({});
  // Steam's shader progress while the app boots (amendment 39): a display hint,
  // never a state input. Null whenever the read does not carry a known step.
  const [shaderPercent, setShaderPercent] = useState<number | null>(null);
  const [hostLost, setHostLost] = useState(false);
  const [health, setHealth] = useState<HealthBanner | null>(null);
  // Not carried in router state (a fresh launch's started_at is still null
  // there); populated from the 5s health poll below once the server reports it.
  const [startedAt, setStartedAt] = useState<string | null>(null);
  // Null until first poll answers; the router-state tier string covers that
  // gap so display controls are usable immediately after launch.
  const [polledStreamSize, setPolledStreamSize] = useState<{ w: number; h: number } | null>(null);
  const [polledAppId, setPolledAppId] = useState<string | null>(null);
  // Adaptive external resolution (§D5/§D6), all three off the same 5s poll:
  // streamRungs is null until first poll answers (client 16:9 fallback covers
  // a pre-amendment control plane in the meantime).
  const [externalSize, setExternalSize] = useState<{ w: number; h: number } | null>(null);
  // Amendment 84 (#996): what the control plane knows about the render size and
  // UI scale. Presence-based like externalSize — the fields are absent while it
  // does not know them, so absence must not be read as "the launch size".
  const [polledRenderSize, setPolledRenderSize] = useState<{ w: number; h: number } | null>(null);
  const [polledUiScale, setPolledUiScale] = useState<number | null>(null);
  const [streamRungs, setStreamRungs] = useState<[number, number][] | null>(null);
  const [externalResizeSupported, setExternalResizeSupported] = useState<boolean | undefined>(
    undefined,
  );
  // ABR resolution ladder (T6b), off the same poll as externalSize but set
  // UNCONDITIONALLY (not sticky): there's no acked ownership to preserve
  // between polls, the ladder can flip it at any time.
  const [externalOwner, setExternalOwner] = useState<"auto" | "pinned" | undefined>(undefined);
  // #482: both STICKY — once accepted/running stays true, since the launch
  // poll below stops once running. hostAssigned reads host_id (the field the
  // UI wrongly ignored per the #482 report), falling back to lifecycle state.
  const [hostAssigned, setHostAssigned] = useState(false);
  const [sessionRunning, setSessionRunning] = useState(false);

  // Called from both pollers; sticky and safe only because this hook's
  // lifetime is one session's (remounts per session id) — a shared/cached
  // store would need to reset these on session-id change.
  const notePlacement = useCallback((session: Session) => {
    const placed =
      session.host_id != null ||
      session.state === "starting" ||
      session.state === "running";
    if (placed) setHostAssigned(true);
    if (session.state === "running") setSessionRunning(true);
  }, []);

  // The one writer of the sticky verdict. The control plane's word about the
  // session's end outranks the page's own "unreachable" guess (settleFailure).
  // Once the loader's reveal has begun it is inert, so a verdict only the loader
  // could show (failed, ended) is dropped rather than held with no notice.
  const noteFailure = useCallback(
    (next: LaunchFailure) => {
      if (revealStartedRef.current && !showsAfterReveal(next)) return;
      setLaunchFailure((prev) => settleFailure(prev, next));
    },
    [revealStartedRef],
  );

  // When the WebRTC session drops unexpectedly, poll once to find out why — if
  // the server says failed/host_lost we show a clear "host went offline" message.
  const pollEndReason = useCallback(async () => {
    if (!authToken || !sessionId || stopping) return;
    try {
      const { session } = await getSession(authToken, sessionId);
      if (!newEnough(session)) return;
      if (isHostLost(session)) setHostLost(true);
      const verdict = launchFailureFromSession(session);
      if (verdict) noteFailure(verdict);
    } catch (err) {
      // best-effort; the status bar message is already informative
      reportBestEffortFailure("silent-debug", "session: host-lost poll", err);
    }
  }, [authToken, sessionId, stopping, noteFailure, newEnough]);

  // AS10-06: 5s poll for computed stream health. Server computes, client only
  // displays and lets the user choose.
  useEffect(() => {
    const slots = appliers.current;
    if (!authToken || !sessionId) return;
    let cancelled = false;
    // The interval does not wait for a slow answer: an answer older than one already
    // applied must not move the app back (a pre-swap read landing after the commit).
    let issued = 0;
    let applied = 0;
    const poll = async () => {
      if (streamLive.current) return;
      const seq = ++issued;
      try {
        const { session } = await getSession(authToken, sessionId);
        if (cancelled || !newEnough(session)) return;
        apply(session, seq);
      } catch (err) {
        // best-effort; banner just won't update this tick
        reportBestEffortFailure("silent-debug", "session: health poll", err);
      }
    };
    const apply = (session: Session, seq: number) => {
      if (seq > applied) {
        applied = seq;
        setPolledAppId(session.app_id);
      }
      if (isHostLost(session)) {
        setHostLost(true);
        return;
      }
      const revoked = accessRevokedFailure(session);
      if (revoked) noteFailure(revoked);
      const exited = gameExitedFailure(session);
      if (exited) noteFailure(exited);
      notePlacement(session as Session);
      // #484 §3.2: suppress the non-critical banners while the app hasn't
      // presented — healthBanner() itself decides which kinds that covers.
      setHealth(healthBanner(session as Session, appPresented));
      setStartedAt(session.started_at);
      // Stream WxH ceiling for `PATCH /v1/sessions/{id}/display` validation.
      // Read from `session.stream` (contract: "always the truth"), not the
      // router-state tier string (absent on a resumed/deep-linked session).
      //
      // Guarded and LAST in the tick: an unexpectedly absent block must not
      // silently take the health banner and elapsed timer down with it.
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
      // Set only on presence (not sticky-reset): absence means either "back
      // at launch" or "control plane forgot after restart" (§D5) — keep the
      // last-acked value rather than flapping the control under the user.
      if (s?.external_width && s.external_height) {
        setExternalSize({ w: s.external_width, h: s.external_height });
      }
      // Amendment 84 (#996): the live render size and UI scale, which a second
      // tab (or a takeover) reads instead of assuming the launch size. Same
      // presence rule as externalSize: absent means the control plane does not
      // know, so the last known value stands rather than flapping the control
      // back to its default.
      if (s?.render_width && s.render_height) setPolledRenderSize({ w: s.render_width, h: s.render_height });
      if (s?.ui_scale != null) setPolledUiScale(s.ui_scale);
      // Unconditional: absent = "no known owner", so the drawer must stop
      // rendering the "Auto ·" chip immediately.
      setExternalOwner(s?.external_owner);
    };
    slots.health = (session) => apply(session, ++issued);
    void poll();
    const t = setInterval(() => void poll(), 5000);
    return () => {
      cancelled = true;
      clearInterval(t);
      slots.health = undefined;
    };
  }, [authToken, sessionId, appPresented, noteFailure, notePlacement, newEnough]);

  // Polls quickly during launch. Gated on `appPresented`, not the channel opening:
  // transport is up 30-50s before a cold app draws anything (#484 §3.2).
  useEffect(() => {
    const slots = appliers.current;
    if (!authToken || !sessionId || appPresented) return;
    let cancelled = false;
    const poll = async () => {
      if (streamLive.current) return;
      try {
        const { session } = await getSession(authToken, sessionId);
        if (cancelled || !newEnough(session)) return;
        apply(session);
      } catch (err) {
        reportBestEffortFailure("silent-debug", "session: launch progress", err);
      }
    };
    const apply = (session: Session) => {
      // The control plane owns "this launch is over". Ask it, don't guess.
      const verdict = launchFailureFromSession(session);
      if (verdict) {
        noteFailure(verdict);
        return;
      }
      notePlacement(session);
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
    };
    slots.launch = apply;
    void poll();
    const timer = setInterval(() => void poll(), 1_000);
    return () => {
      cancelled = true;
      clearInterval(timer);
      slots.launch = undefined;
    };
  }, [authToken, sessionId, appPresented, noteFailure, notePlacement, newEnough]);

  // The event stream: same appliers, same revision gate. Polling resumes on its own
  // whenever the stream is not live.
  useEffect(() => {
    if (!authToken || !sessionId) return;
    let cancelled = false;
    const take = (session: Session) => {
      if (cancelled || !newEnough(session)) return;
      appliers.current.health?.(session);
      appliers.current.launch?.(session);
    };
    const stop = watchSessionEvents(authToken, sessionId, {
      onSession: take,
      onLive: (live) => {
        streamLive.current = live;
      },
      onTerminal: () => {
        // The row may already be gone: a 404 here is expected, not a failure.
        getSession(authToken, sessionId).then(({ session }) => take(session), () => undefined);
      },
    });
    return () => {
      cancelled = true;
      stop();
    };
  }, [authToken, sessionId, newEnough]);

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
