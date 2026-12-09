// SessionSwapController — the ENTIRE quick-switch wiring in one place.
//
// Exists because an earlier shape threaded useSwapTransition's
// transition/startSwap/rejectSwap by hand into the strip and the drawer
// separately — on live hardware the transition screen never appeared and the
// strip updated identity as if the swap had already committed, because the
// click reached a different, stale copy of the wiring than the one rendered.
// Isolated component tests couldn't catch it (each supplies its own wiring).
//
// So the wiring is ONE component, imported once — guarded by
// swapWiring.test.tsx, which renders THIS component and drives a real click.
import { useEffect, type ReactNode } from "react";
import { GamesPane } from "./hud/panes/GamesPane";
import type { SessionObserver } from "./sessionObserver";
import { SessionSwapTransition } from "./SessionSwapTransition";
import { useSwapTransition } from "./useSwapTransition";

export interface SessionSwapControllerProps {
  sessionId: string | undefined;
  authToken: string | null | undefined;
  /** Shared revision-gated session observer from useSessionStatus (B4). */
  observer?: SessionObserver | null;
  /** The session's current app — only its `id` gates whether a rail renders
   *  at all (mirrors the old SessionPage ternary: no session/app id yet, no
   *  rail to offer). */
  currentApp: { id?: string; name: string };
  /** Fired exactly once, only once the server confirms the swap — never
   *  optimistically. See useSwapTransition.ts. */
  onCommitted: (appId: string, appName: string) => void;
  onToast: (node: ReactNode) => void;
  /** Extra side effect to run the instant a swap starts — SessionPage uses
   *  this to collapse the HUD shelf. Kept separate from the transition state
   *  machine itself, which knows nothing about the HUD. */
  onSwapStart?: () => void;
  /** The session is over for the page: draw neither the children (no way to
   *  start a swap) nor the overlay (it must not cover the banner). The hook
   *  keeps running, so a swap in flight survives a verdict that clears. */
  sessionOver?: boolean;
  /** Tells the page whether the switching screen is up — any phase that renders
   *  it opaque over the stream (`switching`, `booting`, `error`, `timeout`) — so
   *  it can hold the session's sound under it. False on every other exit. */
  onScreenChange?: (up: boolean) => void;
  /** Render prop: caller gets only the two derived values its children need
   *  (the Games pane, the bar's swappingTo). The transition screen is rendered here,
   *  so no second call site can render it with a stale `transition` value. */
  children: (args: { quickSwitch: ReactNode | null; swappingTo: string | null }) => ReactNode;
}

export function SessionSwapController({
  sessionId,
  authToken,
  observer = null,
  currentApp,
  onCommitted,
  onToast,
  onSwapStart,
  sessionOver = false,
  onScreenChange,
  children,
}: SessionSwapControllerProps) {
  const { transition, startSwap, acceptSwap, rejectSwap } = useSwapTransition({
    authToken,
    sessionId,
    observer,
    onCommitted,
    onToast,
  });

  // The switching screen is "up" across every phase that renders it opaque over
  // the stream: switching/booting (the live swap) AND error/timeout (the
  // 3.5s terminal screen that auto-clears). Sound must be held under all of them
  // — a terminal screen still covers the stream, so releasing the old game's
  // sound the instant it appears would leak audio behind an opaque overlay.
  // Auto-capture after a failed or timed-out swap now waits for that screen to
  // clear (about 3.5 s) instead of engaging under it; nothing releases capture.
  const screenUp =
    transition?.phase === "switching" ||
    transition?.phase === "booting" ||
    transition?.phase === "error" ||
    transition?.phase === "timeout";
  useEffect(() => {
    onScreenChange?.(screenUp);
    return () => onScreenChange?.(false);
  }, [screenUp, onScreenChange]);

  const quickSwitch =
    sessionId && currentApp.id ? (
      <GamesPane
        sessionId={sessionId}
        currentAppId={currentApp.id}
        swapPending={transition?.phase === "switching" || transition?.phase === "booting"}
        onSwapStart={(target) => {
          onSwapStart?.();
          startSwap(target);
        }}
        onSwapAccepted={acceptSwap}
        onSwapRejected={rejectSwap}
      />
    ) : null;

  const swappingTo =
    transition?.phase === "switching" || transition?.phase === "booting" ? transition.appName : null;

  return (
    <>
      {!sessionOver && children({ quickSwitch, swappingTo })}
      {/* z-index 60, above the HUD (20); onSwapStart above collapses the
          shelf. Held until the poll observes the server's own outcome, never
          on the request alone — see useSwapTransition.ts. */}
      <SessionSwapTransition transition={sessionOver ? null : transition} />
    </>
  );
}
