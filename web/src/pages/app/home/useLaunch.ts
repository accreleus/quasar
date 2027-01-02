// Launching a session from the home page: the POST, #494's capacity retry, and
// the one-click eligibility gate every entry point funnels through.
//
// Lifted out of AppHomeNext.tsx verbatim when the v3 home split the page into
// components — the page composes, this owns the launch.

import { useCallback, useContext, useEffect, useMemo, useRef, useState } from "react";
import { useLocation, useNavigate } from "react-router-dom";
import * as libraryApi from "../../../api/library";
import { ApiError } from "../../../api/client";
import type { App, ProfilesResponse, Session } from "../../../api/types";
import { AuthContext } from "../../../auth/context";
import { ensureDeviceProbeForLaunch } from "../../../auth/deviceProbe";
import { useToast } from "../../../components/Toast";
import { randomUuidV4 } from "../../../webrtc/capability";
import { playoutOverride } from "../../../webrtc/playoutOverride";
import { pyrowavePreference, rememberUrlSwitches, transportPreference } from "../../../webtransport/transportSwitch";
import {
  CLOSING_RETRY_DELAY_MS,
  MAX_CLOSING_RETRY_WAIT_MS,
  MAX_NO_HOST_RETRY_WAIT_MS,
  NO_HOST_RETRY_DELAY_MS,
  closingGaveUpCopy,
  closingToastCopy,
  decideCapacityRetry,
  isCapacityRetryable,
  STEAM_RESTARTING,
  waitingToastCopy,
} from "../capacityRetry";
import { isRecommendationEligible } from "../launchOptions";
import { presentLaunchError } from "../libraryGrid";
import { useReportLaunching } from "../SteamWarmHeartbeat";
import { enterLaunchFullscreen, leaveLaunchFullscreen } from "../../../input/launchFullscreen";

/** #494's retry-wait timeout, abortable and observable. `timeoutRef` is cleared
 *  on settle so an unmount cleanup can `clearTimeout` it directly; the abort
 *  listener also rejects so the awaiting caller unwinds instead of staying
 *  suspended forever. */
function abortableSleep(
  ms: number,
  signal: AbortSignal,
  timeoutRef: { current: ReturnType<typeof setTimeout> | null },
): Promise<void> {
  return new Promise<void>((resolve, reject) => {
    if (signal.aborted) {
      reject(new DOMException("Aborted", "AbortError"));
      return;
    }
    const id = setTimeout(() => {
      timeoutRef.current = null;
      resolve();
    }, ms);
    timeoutRef.current = id;
    signal.addEventListener(
      "abort",
      () => {
        clearTimeout(id);
        timeoutRef.current = null;
        reject(new DOMException("Aborted", "AbortError"));
      },
      { once: true },
    );
  });
}

/** Repeats of one launch whose POST got no answer, and the pause before each. */
const MAX_LOST_ANSWER_REPEATS = 3;
const LOST_ANSWER_REPEAT_DELAY_MS = 1000;

/** Which bounce a waiting launch is retrying: "slot" (capacity_exhausted),
 *  "host" (no_host_available) or "closing" (home_in_use while the player's own
 *  previous session is still `stopping`, #754). */
export type WaitingReason = "slot" | "host" | "closing";

export interface UseLaunchOptions {
  token: string | null;
  apps: readonly App[];
  /** The caller's live session, if any — resume beats launch (see quickLaunch). */
  liveSession: Session | null;
  /** Whether this browser can decode h264 at all. Without it one-click opens
   *  the game's options instead: the server's recommendation assumes H.264 always decodes. */
  canDecodeH264: boolean;
  /** Evaluates launch profiles for `app`; null when the read failed. */
  fetchProfiles: (app: App) => Promise<ProfilesResponse | null>;
  /** Where a gated launch ends up: the game page, or its options sheet. */
  revealDetail: (app: App) => void;
}

export interface UseLaunch {
  launching: boolean;
  /** #494: retrying a `capacity_exhausted` or `no_host_available` bounce
   *  rather than failing. */
  waitingForSlot: boolean;
  /** Which bounce is being retried, so callers can render copy that doesn't
   *  claim a slot is being freed when it's really a host coming online (#288).
   *  `null` when not waiting. */
  waitingReason: WaitingReason | null;
  /** The app whose profiles the one-click path is evaluating right now. */
  resolvingId: string | null;
  launchApp: (
    app: App,
    profileId?: string,
    streamCodec?: "h264" | "h265" | "av1",
    /** The user picked Ultra-low latency (PyroWave). */
    pyrowave?: boolean,
  ) => Promise<void>;
  quickLaunch: (app: App) => Promise<void>;
}

export function useLaunch({
  token,
  apps,
  liveSession,
  canDecodeH264,
  fetchProfiles,
  revealDetail,
}: UseLaunchOptions): UseLaunch {
  const navigate = useNavigate();
  const { search } = useLocation();
  const { addToast, removeToast } = useToast();
  const auth = useContext(AuthContext);
  const userId = auth?.user?.id;
  const mayRepeat = auth?.launchIdempotency === true;
  useEffect(() => rememberUrlSwitches(search), [search]);
  const [launching, setLaunching] = useState(false);
  const [waitingForSlot, setWaitingForSlot] = useState(false);
  const [waitingReason, setWaitingReason] = useState<WaitingReason | null>(null);
  const [resolvingId, setResolvingId] = useState<string | null>(null);
  // A launch holds the library heartbeat (SteamWarmHeartbeat.tsx).
  useReportLaunching(launching);

  // #494's retry loop schedules a setTimeout outliving a single render; this
  // stops it touching state after navigation. Reset to true on every effect run
  // (not just initial) because React 18 StrictMode's phantom
  // mount→cleanup→remount would otherwise leave it false for the component's
  // whole real lifetime, hanging the retry loop on "Waiting for a slot…"
  // forever.
  const mountedRef = useRef(true);
  // The in-flight retry timeout and launch AbortController — at most one of
  // each, owned by whichever launchApp call is active (`launching` gates
  // concurrency). Unmount cleanup clears/aborts both: an un-aborted
  // POST /v1/sessions can still land server-side with nobody left waiting.
  const retryTimeoutRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const launchAbortRef = useRef<AbortController | null>(null);
  // `launching` mirrored synchronously: two clicks in one turn both read the state as false.
  const inFlightRef = useRef(false);
  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      // A launch abandoned mid-flight (success clears both refs before navigating).
      if (launchAbortRef.current || retryTimeoutRef.current !== null) leaveLaunchFullscreen();
      if (retryTimeoutRef.current !== null) {
        clearTimeout(retryTimeoutRef.current);
        retryTimeoutRef.current = null;
      }
      launchAbortRef.current?.abort();
    };
  }, []);

  const launchApp = useCallback(
    async (app: App, profileId?: string, streamCodec?: "h264" | "h265" | "av1", pyrowave?: boolean) => {
      if (!token || launching || inFlightRef.current) return;
      // #647: before the first await, while the click still counts.
      enterLaunchFullscreen();
      inFlightRef.current = true;
      setLaunching(true);
      setWaitingForSlot(false); // clear any stale copy from a previous attempt
      setWaitingReason(null);
      const req: libraryApi.LaunchRequest = { app_id: app.id, mic: true };
      if (profileId) req.profile_id = profileId;
      if (streamCodec) req.stream = { codec: streamCodec };
      const transport = transportPreference();
      if (transport) req.transport = transport;
      // An explicit standard-codec pick beats the remembered `?codec=pyrowave` dev switch.
      if (pyrowave || (!streamCodec && pyrowavePreference())) req.pyrowave = true;

      // #494: abort an in-flight POST /v1/sessions (or a pending retry wait) if
      // the page navigates away mid-launch. One controller per launchApp call;
      // unmount aborts whichever is current.
      const controller = new AbortController();
      launchAbortRef.current = controller;
      // One key for this click and every POST of it below. Only a server that
      // advertises launch_idempotency_v1 honours it; an older one ignores the header
      // (control-api.md §Launch idempotency key).
      const idempotencyKey = randomUuidV4();
      let lostAnswers = 0;

      // capacity_exhausted ("full right now") and no_host_available (a host
      // mid-(re)connect) are both transient 503s that clear on their own, so
      // the first bounce of either retries quietly instead of erroring.
      // `firstBounceAt` anchors the retry budget to the whole wait, not each
      // attempt. `waitingToastId`/`waitingToastReason` cover quickLaunch paths
      // (tile, rail) with no game page open, and let the toast be replaced
      // if the reason changes mid-wait.
      let firstBounceAt: number | null = null;
      let firstClosingAt: number | null = null;
      let lastClosingName = "your previous game";
      let waitingToastId: string | null = null;
      let waitingToastReason: WaitingReason | null = null;
      const dismissWaitingToast = () => {
        if (waitingToastId !== null) {
          removeToast(waitingToastId);
          waitingToastId = null;
          waitingToastReason = null;
        }
      };
      // The plan reads the stored probe; a stale one must not downgrade a capable browser.
      if (token && userId) await ensureDeviceProbeForLaunch(token, userId);
      for (;;) {
        try {
          const res = await libraryApi.launchSession(token, req, controller.signal, idempotencyKey);
          dismissWaitingToast();
          launchAbortRef.current = null;
          // An earlier request with this key made the session: join it as a reload does.
          if (!("signaling" in res)) {
            navigate(`/app/session/${res.session.id}`);
            return;
          }
          const { session, signaling, notice, transport_options } = res;
          // steam_library_not_shared: the desktop opened without the user's library.
          if (notice) addToast({ variant: "info", title: notice.message });
          navigate(`/app/session/${session.id}`, {
            state: {
              signalingUrl: signaling.url,
              signalingToken: signaling.token,
              // #509: the deployment's STUN/TURN servers travel with the coords
              // they were minted alongside. Absent means none configured.
              iceServers: signaling.ice_servers ?? [],
              appName: app.name,
              appId: app.id,
              playout0Ms: session.stream.playout0_ms,
              tier: `${session.stream.width}×${session.stream.height}@${session.stream.fps}`,
              resolvedCodec: session.stream.codec,
              micGranted: session.stream.mic === true,
              playoutOverride: playoutOverride(),
              // Present only when the stream plan chose WebTransport.
              webtransport: transport_options?.webtransport,
              pyrowave: session.pyrowave?.wanted === true,
            },
          });
          return;
        } catch (err) {
          // No answer at all (network): the launch may have happened. With the capability
          // the same key cannot launch twice, so ask again; without it, fail as before.
          const noAnswer = !(err instanceof ApiError) && !controller.signal.aborted;
          if (mayRepeat && noAnswer && lostAnswers < MAX_LOST_ANSWER_REPEATS) {
            lostAnswers += 1;
            await abortableSleep(LOST_ANSWER_REPEAT_DELAY_MS, controller.signal, retryTimeoutRef).catch(() => {});
            if (!mountedRef.current) {
              dismissWaitingToast();
              return;
            }
            continue;
          }
          // #754: home_in_use naming a `stopping` session ends by itself (Steam's
          // cloud upload). The server never names a terminal holder, so one read
          // here means it finished since the 409: retry. Once waiting, a failed
          // lookup keeps waiting; any other answer is the ordinary refusal.
          let closingName: string | null = null;
          if (err instanceof ApiError && err.code === "home_in_use" && err.sessionId) {
            const prev = await libraryApi
              .getSession(token, err.sessionId)
              .then((r) => r.session)
              .catch(() => null);
            if (!mountedRef.current) return;
            const finished = prev?.state === "stopped" || prev?.state === "failed";
            if (prev?.state === "stopping" || finished || (prev === null && firstClosingAt !== null)) {
              if (prev) {
                closingName = apps.find((a) => a.id === prev.app_id)?.name ?? "your previous game";
              }
              closingName ??= lastClosingName;
              lastClosingName = closingName;
            }
          }
          if (
            closingName !== null ||
            (err instanceof ApiError && isCapacityRetryable(err))
          ) {
            const reason: WaitingReason =
              closingName !== null
                ? "closing"
                : (err as ApiError).code === "no_host_available"
                  ? "host"
                  : "slot";
            const now = Date.now();
            // One anchor for the whole wait, even across a code flip: a
            // no_host_available bounce that turns into capacity_exhausted (or
            // vice versa) must not reset the elapsed clock. The closing wait keeps
            // its own so a stop that lands does not spend a following host wait.
            let decision;
            if (reason === "closing") {
              if (firstClosingAt === null) firstClosingAt = now;
              decision = decideCapacityRetry(
                { elapsedMs: now - firstClosingAt },
                MAX_CLOSING_RETRY_WAIT_MS,
                CLOSING_RETRY_DELAY_MS,
              );
            } else {
              if (firstBounceAt === null) firstBounceAt = now;
              decision = decideCapacityRetry(
                {
                  elapsedMs: now - firstBounceAt,
                  retryAfterSeconds: (err as ApiError).retryAfterSeconds,
                },
                reason === "host" ? MAX_NO_HOST_RETRY_WAIT_MS : undefined,
                reason === "host" ? NO_HOST_RETRY_DELAY_MS : undefined,
              );
            }
            if (decision.kind === "retry") {
              if (!mountedRef.current) return;
              if (err instanceof ApiError && err.reason === STEAM_RESTARTING) {
                // Not a wait for capacity: the parked Steam is restarting, so the launch just
                // takes a few seconds longer. Stay in the ordinary "Launching…" state (#1163).
                dismissWaitingToast();
                setWaitingForSlot(false);
                setWaitingReason(null);
              } else {
                setWaitingForSlot(true);
                setWaitingReason(reason);
                // Replace a showing toast if the reason changed since it was
                // raised — otherwise a no_host_available→capacity_exhausted (or
                // reverse) flip leaves stale copy up for the rest of the wait.
                if (waitingToastId !== null && waitingToastReason !== reason) {
                  removeToast(waitingToastId);
                  waitingToastId = null;
                }
                if (waitingToastId === null) {
                  waitingToastId = addToast({
                    variant: "info",
                    ...(closingName !== null
                      ? closingToastCopy(closingName, app.name)
                      : waitingToastCopy(reason as "slot" | "host", app.name, streamCodec)),
                  });
                  waitingToastReason = reason;
                }
              }
              try {
                await abortableSleep(decision.delayMs, controller.signal, retryTimeoutRef);
              } catch {
                // Aborted — the page was navigated away from mid-wait.
                // mountedRef is already false by the time this settles (the
                // abort only ever comes from the unmount cleanup), so the check
                // right below returns before touching state.
              }
              if (!mountedRef.current) {
                dismissWaitingToast();
                return;
              }
              continue; // one more attempt, still inside the loop
            }
            // Gave up after the reason's own budget — fall through to the ordinary
            // error presentation below, exactly as any other launch failure.
          }
          dismissWaitingToast();
          launchAbortRef.current = null;
          if (!mountedRef.current) return;
          leaveLaunchFullscreen();
          if (closingName !== null) {
            // The previous session never finished stopping inside the budget.
            addToast({ variant: "danger", ...closingGaveUpCopy(closingName) });
          } else if (err instanceof ApiError) {
            const presented = presentLaunchError(apps, app, err.code, err.message, err.sessionId, err.reason);
            addToast({
              variant: presented.variant,
              title: presented.title,
              body: presented.body,
              duration: presented.sessionId || presented.openApp ? 10000 : undefined,
              action: presented.sessionId
                ? {
                    label: "Go to session",
                    onClick: () => navigate(`/app/session/${presented.sessionId}`),
                  }
                : presented.openApp
                  ? {
                      label: `Open ${presented.openApp.name}`,
                      onClick: () => navigate(`/app/game/${presented.openApp!.id}`),
                    }
                  : undefined,
            });
          } else {
            addToast({ variant: "danger", title: "Launch failed", body: "Launch failed." });
          }
          inFlightRef.current = false;
          setLaunching(false);
          setWaitingForSlot(false);
          setWaitingReason(null);
          return;
        }
      }
    },
    [token, userId, mayRepeat, launching, navigate, addToast, removeToast, apps],
  );

  // ── One-click launch, gated on the eligibility warning (#385 item 2) ──────
  // Every one-click entry point (tile, rail, `P` shortcut) funnels through
  // here — a shortcut that skips the warning is a hole, not a convenience.
  const quickLaunch = useCallback(
    async (app: App) => {
      // Resume before launch: the live app's own tile would 409 `home_in_use`
      // on launch, so play on it returns to that session instead (like the rail
      // card already does). Lives at this funnel because every one-click route
      // passes through it. Only the live app itself — sibling tiles sharing its
      // home are `blockedFamilyIds` and must never resume into a different
      // app's session.
      if (liveSession && liveSession.app_id === app.id) {
        enterLaunchFullscreen();
        navigate(`/app/session/${liveSession.id}`);
        return;
      }
      if (!token || launching || resolvingId) return;
      if (!canDecodeH264) {
        revealDetail(app);
        return;
      }
      // #647: the profile fetch below is an await; spend the click first.
      enterLaunchFullscreen();
      setResolvingId(app.id);
      const data = await fetchProfiles(app);
      // Left the page during the check: the click's full screen is not this launch's any more.
      if (!mountedRef.current) {
        leaveLaunchFullscreen();
        return;
      }
      setResolvingId(null);
      if (!data || !isRecommendationEligible(data)) {
        leaveLaunchFullscreen();
        revealDetail(app);
        return;
      }
      await launchApp(app);
    },
    [
      token,
      launching,
      resolvingId,
      canDecodeH264,
      revealDetail,
      fetchProfiles,
      launchApp,
      liveSession,
      navigate,
    ],
  );

  // Memoised: the page hands this object to `useCallback` dependency lists, and
  // a fresh object every render would make every one of them inert.
  return useMemo(
    () => ({ launching, waitingForSlot, waitingReason, resolvingId, launchApp, quickLaunch }),
    [launching, waitingForSlot, waitingReason, resolvingId, launchApp, quickLaunch],
  );
}
