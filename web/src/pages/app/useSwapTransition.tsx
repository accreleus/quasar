// Quick-switch swap-completion state machine (see SessionSwapTransition.tsx for the screen).
//
// Held from the moment the user picks an app until the server says this swap
// (`last_swap.swap_id`) committed and the new app may be shown (`ready_to_reveal`).
// Never on the POST's answer alone, which only means the swap was accepted.
// A server without those fields: createLegacySwapStep.
//
// Feeds off the shared revision-gated SessionObserver (B4) — no second poll loop
// when SessionPage passes its observer. Falls back to a swap-scoped observer only
// when rendered standalone (isolated unit tests).
import { useCallback, useEffect, useRef, useState } from "react";
import type { ReactNode } from "react";
import type { Session } from "../../api/types";
import { shaderPercent } from "./launchProgress";
import { createLegacySwapStep, LEGACY_BOOT_HOLD_MAX_MS, LEGACY_SWAP_TIMEOUT_MS } from "./legacyLifecycle";
import { createRevisionGate, isTyped, swapBootHoldMs, typedSwapStep } from "./sessionLifecycle";
import { createSessionObserver, type SessionObserver } from "./sessionObserver";

export type SwapTransitionState =
  | { phase: "switching"; appName: string }
  // Committed, the new app is booting: held until it may be shown (control-api.md
  // §Warm Steam, "Quick switch"), with Steam's shader progress when it reports one.
  | { phase: "booting"; appName: string; shaderPercent: number | null }
  | { phase: "error"; appName: string; message: string }
  | { phase: "timeout"; appName: string };

/** How long a terminal transition stays on screen before auto-clearing to
 *  reveal the actual session — long enough to read, short enough not to trap
 *  the user behind an unclosable full-bleed screen. */
const DISMISS_AFTER_MS = 3_500;

export interface UseSwapTransitionArgs {
  authToken: string | null | undefined;
  sessionId: string | undefined;
  /** Shared session observer owned by useSessionStatus (B4). Optional so
   *  standalone hook/component tests need not construct one. */
  observer?: SessionObserver | null;
  /** Fired exactly once, only once the server has confirmed the swap — never
   *  optimistically. `appId` is the session's freshly-committed `app_id`. */
  onCommitted: (appId: string, appName: string) => void;
  /** Informational toast sink (SessionPage's existing sessionAlerts host). */
  onToast: (node: ReactNode) => void;
}

export interface UseSwapTransitionResult {
  /** null when no swap is in flight and none just finished — nothing to show. */
  transition: SwapTransitionState | null;
  /** Call the instant the user picks a target app, before the request is even
   *  sent — this is what "held from the moment the user picks" means. */
  startSwap: (target: { id: string; name: string }) => void;
  /** The `swap_id` the swap request's answer carried; null from a server without one. */
  acceptSwap: (swapId: string | null) => void;
  /** Call when the swap REQUEST itself was rejected (ownership/entitlement/
   *  host-mismatch, or a network failure) — the server never entered
   *  "swapping", so there is nothing to observe; this is terminal immediately. */
  rejectSwap: (message: string) => void;
}

interface ActiveSwap {
  swapId: string | null;
  lastSession: Session | null;
  apply: (session: Session) => void;
  cleanup: () => void;
}

export function useSwapTransition({
  authToken,
  sessionId,
  observer = null,
  onCommitted,
  onToast,
}: UseSwapTransitionArgs): UseSwapTransitionResult {
  const [transition, setTransition] = useState<SwapTransitionState | null>(null);
  const activeRef = useRef<ActiveSwap | null>(null);
  const observerRef = useRef<SessionObserver | null>(observer);
  observerRef.current = observer;

  const stopSwap = useCallback(() => {
    const prev = activeRef.current;
    activeRef.current = null;
    prev?.cleanup();
  }, []);

  // Tear down any active swap listener and deadline timer on unmount.
  useEffect(() => stopSwap, [stopSwap]);

  const startSwap = useCallback(
    (target: { id: string; name: string }) => {
      stopSwap();
      setTransition({ phase: "switching", appName: target.name });

      if (!authToken || !sessionId) return;

      const startedAt = Date.now();
      let switchTimeoutMs = LEGACY_SWAP_TIMEOUT_MS;
      let committed = false;
      let bootStartedAt = 0;
      let bootTimeoutMs = LEGACY_BOOT_HOLD_MAX_MS;
      let deadlineTimer: ReturnType<typeof setTimeout> | null = null;

      const newEnough = createRevisionGate();
      const legacyStep = createLegacySwapStep();
      const nowPlaying = (
        <>
          <b>Now playing {target.name}.</b> Stream quality unchanged.
        </>
      );

      const clearDeadline = () => {
        if (deadlineTimer !== null) {
          clearTimeout(deadlineTimer);
          deadlineTimer = null;
        }
      };

      const finish = () => {
        if (activeRef.current !== me) return;
        stopSwap();
      };

      const armDeadline = () => {
        clearDeadline();
        if (activeRef.current !== me) return;
        const anchor = committed ? bootStartedAt : startedAt;
        const budget = committed ? bootTimeoutMs : switchTimeoutMs;
        const remaining = Math.max(0, anchor + budget - Date.now());
        deadlineTimer = setTimeout(() => {
          if (activeRef.current !== me) return;
          finish();
          if (committed) {
            setTransition(null);
          } else {
            setTransition({ phase: "timeout", appName: target.name });
            onToast(
              <>
                Switching to <b>{target.name}</b> is taking longer than expected. It may still
                finish. If the host never picked it up, the session will end shortly.
              </>,
            );
          }
        }, remaining);
      };

      const apply = (session: Session) => {
        if (activeRef.current !== me) return;
        if (!newEnough(session)) return;
        me.lastSession = session;

        const typed = isTyped(session);
        if (typed && session.budgets) {
          const nextSwitchMs = session.budgets.swap_ready_timeout_s * 1_000;
          if (!committed && nextSwitchMs !== switchTimeoutMs) {
            switchTimeoutMs = nextSwitchMs;
            armDeadline();
          }
        }

        const step = typed ? typedSwapStep(session, me.swapId) : legacyStep(session, committed);

        if (step.kind === "booting") {
          const nextBootMs = swapBootHoldMs(session);
          if (!committed) {
            committed = true;
            bootStartedAt = Date.now();
            bootTimeoutMs = nextBootMs;
            armDeadline();
            onCommitted(session.app_id, target.name);
          } else if (nextBootMs !== bootTimeoutMs) {
            // Update budget if the agent's snapshot arrived after commit, still
            // anchored to bootStartedAt so the hold always terminates (A6).
            bootTimeoutMs = nextBootMs;
            armDeadline();
          }
          const pct = shaderPercent(session);
          setTransition((prev) =>
            prev?.phase === "booting" && prev.shaderPercent === pct
              ? prev
              : { phase: "booting", appName: target.name, shaderPercent: pct },
          );
        } else if (step.kind === "done") {
          if (!committed) onCommitted(session.app_id, target.name);
          finish();
          setTransition(null);
          onToast(nowPlaying);
        } else if (committed) {
          // Ended, superseded or an odd detail: let the stream show.
          finish();
          setTransition(null);
        } else if (step.kind === "error") {
          finish();
          setTransition({ phase: "error", appName: target.name, message: step.message });
          onToast(<>{step.message}</>);
        }
      };

      const shared = observerRef.current;
      const obs = shared ?? createSessionObserver(authToken, sessionId);
      const owned = shared == null;
      const unsubscribe = obs.subscribe(apply);
      obs.setFast("swap", true);

      const me: ActiveSwap = {
        swapId: null,
        lastSession: null,
        apply,
        cleanup: () => {
          clearDeadline();
          unsubscribe();
          if (owned) {
            obs.stop();
          } else {
            obs.setFast("swap", false);
          }
        },
      };
      activeRef.current = me;
      armDeadline();
    },
    [authToken, sessionId, onCommitted, onToast, stopSwap],
  );

  const acceptSwap = useCallback((swapId: string | null) => {
    const active = activeRef.current;
    if (!active) return;
    active.swapId = swapId;
    if (active.lastSession) {
      active.apply(active.lastSession);
    }
  }, []);

  const rejectSwap = useCallback(
    (message: string) => {
      stopSwap();
      setTransition((prev) => ({ phase: "error", appName: prev?.appName ?? "", message }));
      onToast(<>{message}</>);
    },
    [onToast, stopSwap],
  );

  // Auto-dismiss a terminal transition after a readable pause.
  useEffect(() => {
    if (!transition || transition.phase === "switching" || transition.phase === "booting") return;
    const t = setTimeout(() => setTransition(null), DISMISS_AFTER_MS);
    return () => clearTimeout(t);
  }, [transition]);

  return { transition, startSwap, acceptSwap, rejectSwap };
}
