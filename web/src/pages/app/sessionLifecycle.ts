// Lifecycle decisions for the session view, with no React and no DOM: any renderer of a
// session reads these. Typed fields: control-api.md §Session lifecycle fields. A server
// without them is legacyLifecycle.ts.
import type { Session } from "../../api/types";
import type { RecoveryPhase } from "../../webrtc/recovery";
import { LEGACY_BOOT_HOLD_MAX_MS, LEGACY_STALL_MS, legacyBooting, legacyHostLost } from "./legacyLifecycle";

/** A response that carries `revision` carries every amendment 108 field. */
export function isTyped(session: Pick<Session, "revision">): boolean {
  return session.revision != null;
}

/** `stopping` is not one: a reconnect there ends on the mint's own `409`. */
export function isTerminalState(state: Session["state"]): boolean {
  return state === "stopped" || state === "failed";
}

/** One gate per held copy of a session: false for a payload older than one already applied. */
export function createRevisionGate(): (session: Pick<Session, "revision">) => boolean {
  let held = 0;
  return ({ revision }) => {
    if (revision == null) return true;
    if (revision < held) return false;
    held = revision;
    return true;
  };
}

export function isHostLost(session: Pick<Session, "state" | "state_detail" | "revision" | "end_reason">): boolean {
  return isTyped(session) ? session.end_reason === "host_lost" : legacyHostLost(session);
}

export function isBooting(session: Pick<Session, "state_detail" | "revision" | "launch_phase">): boolean {
  return isTyped(session) ? session.launch_phase === "booting" : legacyBooting(session);
}

/** What the server says about a launch's progress, in the loader's phase names. */
export interface ServerLaunch {
  /** Null once the server's part is done (`ready`): the transport is what is left. */
  phase: "host" | "game" | "app" | null;
  /** When the loader says a server phase is stuck: the server's own start clock. */
  stallMs: number;
}

const STALL_PHASE: Partial<Record<NonNullable<Session["launch_phase"]>, ServerLaunch["phase"]>> = {
  queued: "host",
  assigned: "host",
  preparing: "game",
  booting: "app",
};

/** Null for a server without the typed fields. */
export function serverLaunch(
  session: Pick<Session, "revision" | "launch_phase" | "budgets">,
): ServerLaunch | null {
  if (!isTyped(session) || !session.budgets) return null;
  const phase = (session.launch_phase && STALL_PHASE[session.launch_phase]) || null;
  const stallMs =
    phase === "app"
      ? (session.budgets.reveal_cap_s ?? session.budgets.app_boot_timeout_s) != null
        ? (session.budgets.reveal_cap_s ?? session.budgets.app_boot_timeout_s)! * 1_000
        : LEGACY_STALL_MS.app
      : session.budgets.start_timeout_s * 1_000;
  return { phase, stallMs };
}

/** How long a committed swap's booting hold may stay up before clearing on its own. */
export function swapBootHoldMs(session: Pick<Session, "revision" | "budgets">): number {
  if (!isTyped(session) || !session.budgets) return LEGACY_BOOT_HOLD_MAX_MS;
  const secs =
    session.budgets.reveal_cap_s ??
    session.budgets.app_boot_timeout_s ??
    session.budgets.swap_ready_timeout_s;
  return secs * 1_000;
}

export type SwapStep =
  | { kind: "pending" }
  /** Committed; the new app may not be shown yet. */
  | { kind: "booting" }
  | { kind: "done" }
  | { kind: "error"; message: string };

/** `swapId` is the one the swap's `202` returned; null until it has. */
export function typedSwapStep(
  session: Pick<Session, "state" | "error_message" | "last_swap" | "ready_to_reveal">,
  swapId: string | null,
): SwapStep {
  if (session.state !== "running") {
    return { kind: "error", message: session.error_message ?? "The session ended unexpectedly during the switch." };
  }
  const swap = session.last_swap;
  if (!swapId || swap?.swap_id !== swapId) return { kind: "pending" };
  switch (swap.outcome) {
    case "in_progress":
      return { kind: "pending" };
    case "completed":
      return { kind: session.ready_to_reveal ? "done" : "booting" };
    case "rolled_back":
      return { kind: "error", message: "The switch failed and the previous app was restored." };
    case "rejected":
      return { kind: "error", message: "The switch could not be started." };
    case "other":
    default:
      return { kind: "error", message: "The switch did not finish." };
  }
}

/** #524: what a resume does with the session it read. `failed` is left to the poller's
 *  verdict, which says more than a bounce could. */
export function resumeDecision(state: Session["state"]): "ended" | "leave" | "attach" {
  if (state === "stopping" || state === "stopped") return "ended";
  return state === "failed" ? "leave" : "attach";
}

/** `unreachable` and a failed recovery also fire when only signaling gave up and media
 *  still flows, so they count once the input channel is gone too. */
export function isSessionOver(s: {
  hostLost: boolean;
  failureKind: string | null;
  recoveryPhase: RecoveryPhase | null;
  channelOpen: boolean;
}): boolean {
  return (
    s.hostLost ||
    (s.failureKind != null && (s.failureKind !== "unreachable" || !s.channelOpen)) ||
    (s.recoveryPhase === "failed" && !s.channelOpen)
  );
}

/** #748: recovery phases that paint the banner. */
export function isRecoveryActive(phase: RecoveryPhase | null): boolean {
  return phase === "degraded" || phase === "reconnecting" || phase === "failed" || phase === "signaling-lost";
}

/** Held for a grace so a session already ending never paints it; `failed` with the channel
 *  gone skips the grace (#812), its "Back to library" being the only way out. */
export function showRecoveryBanner(s: {
  recoveryPhase: RecoveryPhase | null;
  graceDone: boolean;
  channelOpen: boolean;
  gameExited: boolean;
  stopping: boolean;
}): boolean {
  return (
    isRecoveryActive(s.recoveryPhase) &&
    (s.graceDone || (s.recoveryPhase === "failed" && !s.channelOpen)) &&
    !s.gameExited &&
    !s.stopping
  );
}

/** The launch states the loader's phase machine reads, from the poll's sticky facts. */
export function loaderSessionState(hostAssigned: boolean, sessionRunning: boolean): string {
  return sessionRunning ? "running" : hostAssigned ? "assigned" : "pending";
}

/** Leaving a dead launch stops the session, unless it is not this page's to stop: another
 *  tab owns it, the control plane already stopped it, or it keeps running (amendment 42). */
export function loaderExitStops(takeoverRefused: boolean, bannerVerdict: boolean): boolean {
  return !takeoverRefused && !bannerVerdict;
}
