// Quick-switch swap-completion state machine (see SessionSwapTransition.tsx for the screen).
//
// Held from the moment the user picks an app until the server says this swap
// (`last_swap.swap_id`) committed and the new app may be shown (`ready_to_reveal`).
// Never on the POST's answer alone, which only means the swap was accepted.
// A server without those fields: createLegacySwapStep.
//
// #139: the poll only exists from startSwap until the screen clears (phases
// "switching" and "booting"); torn down by itself/unmount/outcome, never a standing timer.
import { useCallback, useEffect, useRef, useState } from "react";
import type { ReactNode } from "react";
import { getSession } from "../../api/library";
import { reportBestEffortFailure } from "../../lib/reportBestEffortFailure";
import { shaderPercent } from "./launchProgress";
import { createLegacySwapStep, LEGACY_BOOT_HOLD_MAX_MS, LEGACY_SWAP_TIMEOUT_MS } from "./legacyLifecycle";
import { createRevisionGate, isTyped, typedSwapStep } from "./sessionLifecycle";

export type SwapTransitionState =
  | { phase: "switching"; appName: string }
  // Committed, the new app is booting: held until it may be shown (control-api.md
  // §Warm Steam, "Quick switch"), with Steam's shader progress when it reports one.
  | { phase: "booting"; appName: string; shaderPercent: number | null }
  | { phase: "error"; appName: string; message: string }
  | { phase: "timeout"; appName: string };

/** Poll cadence while a swap is in flight — the 5s health poll is too coarse
 *  against an operation measured at 7.2s end to end on the reference host. */
const SWAP_POLL_MS = 1_000;

/** How long a terminal transition stays on screen before auto-clearing to
 *  reveal the actual session — long enough to read, short enough not to trap
 *  the user behind an unclosable full-bleed screen. */
const DISMISS_AFTER_MS = 3_500;

export interface UseSwapTransitionArgs {
  authToken: string | null | undefined;
  sessionId: string | undefined;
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
   *  "swapping", so there is nothing to poll for; this is terminal immediately. */
  rejectSwap: (message: string) => void;
}

export function useSwapTransition({
  authToken,
  sessionId,
  onCommitted,
  onToast,
}: UseSwapTransitionArgs): UseSwapTransitionResult {
  const [transition, setTransition] = useState<SwapTransitionState | null>(null);
  const intervalRef = useRef<ReturnType<typeof setInterval> | null>(null);
  // The live swap's token. A tick whose GET outlives its swap (superseded, torn
  // down) compares against its own token, so it cannot act on a later swap.
  const activeRef = useRef<{ swapId: string | null } | null>(null);

  const stopPolling = useCallback(() => {
    if (intervalRef.current != null) {
      clearInterval(intervalRef.current);
      intervalRef.current = null;
    }
    activeRef.current = null;
  }, []);

  // Must not let a late tick setState after unmount, nor leave an interval running.
  useEffect(() => stopPolling, [stopPolling]);

  const startSwap = useCallback(
    (target: { id: string; name: string }) => {
      // Supersede any stray previous poll — the rail disables every tile while
      // one swap is in flight, so this is defensive, not a normal path.
      stopPolling();
      const me: { swapId: string | null } = { swapId: null };
      activeRef.current = me;
      setTransition({ phase: "switching", appName: target.name });

      const startedAt = Date.now();
      // The server's budget replaces this on its first typed read.
      let timeoutMs = LEGACY_SWAP_TIMEOUT_MS;
      let committed = false;
      let holdDeadline = 0;
      const newEnough = createRevisionGate();
      const legacyStep = createLegacySwapStep();
      // Shown when the screen clears, not at the commit: the hold screen covers the toast.
      const nowPlaying = (
        <>
          <b>Now playing {target.name}.</b> Stream quality unchanged.
        </>
      );

      const tick = async () => {
        if (activeRef.current !== me) return;
        if (!authToken || !sessionId) {
          stopPolling();
          return;
        }
        if (committed && Date.now() >= holdDeadline) {
          stopPolling();
          setTransition(null);
          return;
        }
        if (!committed && Date.now() - startedAt >= timeoutMs) {
          stopPolling();
          setTransition({ phase: "timeout", appName: target.name });
          onToast(
            <>
              Switching to <b>{target.name}</b> is taking longer than expected. It may still
              finish. If the host never picked it up, the session will end shortly.
            </>,
          );
          return;
        }
        try {
          const { session } = await getSession(authToken, sessionId);
          if (activeRef.current !== me) return; // cancelled/superseded while this GET was in flight
          if (!newEnough(session)) return;
          const typed = isTyped(session);
          if (typed && session.budgets) timeoutMs = session.budgets.swap_ready_timeout_s * 1_000;
          const step = typed ? typedSwapStep(session, me.swapId) : legacyStep(session, committed);
          // The server's reveal deadline ends a typed hold; this only bounds a silent poll.
          if (committed && typed) holdDeadline = Date.now() + timeoutMs;
          if (step.kind === "booting") {
            if (!committed) {
              committed = true;
              holdDeadline = Date.now() + (typed ? timeoutMs : LEGACY_BOOT_HOLD_MAX_MS);
              onCommitted(session.app_id, target.name);
            }
            const pct = shaderPercent(session);
            setTransition((prev) =>
              prev?.phase === "booting" && prev.shaderPercent === pct
                ? prev
                : { phase: "booting", appName: target.name, shaderPercent: pct },
            );
          } else if (step.kind === "done") {
            if (!committed) onCommitted(session.app_id, target.name);
            stopPolling();
            setTransition(null);
            onToast(nowPlaying);
          } else if (committed) {
            // Ended, superseded or an odd detail: let the stream show.
            stopPolling();
            setTransition(null);
          } else if (step.kind === "error") {
            stopPolling();
            setTransition({ phase: "error", appName: target.name, message: step.message });
            onToast(<>{step.message}</>);
          }
        } catch (err) {
          // Transient poll hiccup — keep trying rather than failing the whole swap.
          reportBestEffortFailure("silent-debug", "session: swap poll", err);
        }
      };

      void tick();
      intervalRef.current = setInterval(() => void tick(), SWAP_POLL_MS);
    },
    [authToken, sessionId, onCommitted, onToast, stopPolling],
  );

  const acceptSwap = useCallback((swapId: string | null) => {
    if (activeRef.current) activeRef.current.swapId = swapId;
  }, []);

  const rejectSwap = useCallback(
    (message: string) => {
      stopPolling();
      setTransition((prev) => ({ phase: "error", appName: prev?.appName ?? "", message }));
      onToast(<>{message}</>);
    },
    [onToast, stopPolling],
  );

  // Auto-dismiss a terminal transition after a readable pause.
  useEffect(() => {
    // The poll ends the other two phases itself.
    if (!transition || transition.phase === "switching" || transition.phase === "booting") return;
    const t = setTimeout(() => setTransition(null), DISMISS_AFTER_MS);
    return () => clearTimeout(t);
  }, [transition]);

  return { transition, startSwap, acceptSwap, rejectSwap };
}
