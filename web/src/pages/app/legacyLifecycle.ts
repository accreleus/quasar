// Everything that infers a session's lifecycle from detail text and client clocks,
// for a server (or agent) older than amendment 108. Delete this file, and its
// callers' legacy branches, when the supported server floor passes it.
import type { Session } from "../../api/types";
import type { SwapStep } from "./sessionLifecycle";

/** The loader's phases that only a server-side string can name. */
export type LegacyServerPhase = "host" | "game" | "app";

/** Stall budgets for the phases the server now times (`budgets`). */
export const LEGACY_STALL_MS: Record<LegacyServerPhase, number> = {
  host: 30_000,
  game: 120_000,
  app: 120_000,
};

/** #484 §3.2: how long the loader waits for "app presented" before revealing anyway. */
export const LEGACY_REVEAL_MAX_MS = 180_000;

/** Above the agent's longest swap: 99 s in place, 115 s for a container swap that
 *  rolls back (node-agent/src/session/runner.rs bounds), plus dispatch and a poll. */
export const LEGACY_SWAP_TIMEOUT_MS = 110_000;

/** Most the quick-switch screen waits for "app presented" after the commit. Fail-open. */
export const LEGACY_BOOT_HOLD_MAX_MS = 180_000;

/** The agent's and control plane's status strings, as they reach the loader. */
export function legacyStatusPhase(statusMsg: string): LegacyServerPhase | null {
  // "app booting" first: it wins over a stale transport status in the same string.
  if (statusMsg.includes("app booting")) return "app";
  if (statusMsg.includes("scheduling host")) return "host";
  if (
    statusMsg.includes("preparing resources") ||
    statusMsg.includes("image") ||
    statusMsg.includes("container started") ||
    statusMsg.includes("first frame")
  ) {
    return "game";
  }
  return null;
}

/** `detail` undefined keeps the last one: the loader is leaving by then. */
export type LegacyLaunch = { detail?: string | null; presented: boolean } | null;

/** The loader's substage and reveal from `state` + `state_detail`; null leaves both as they are. */
export function legacyLaunch(session: Pick<Session, "state" | "state_detail">): LegacyLaunch {
  const { state, state_detail } = session;
  if (state === "assigned") return { detail: "scheduling host", presented: false };
  if (state === "starting") return { detail: state_detail ?? "building pipeline", presented: false };
  if (state !== "running") return null;
  if (state_detail === "app booting") return { detail: "app booting", presented: false };
  if (state_detail === "app presented") return { presented: true };
  // An agent that never sends "app booting": nothing to wait for.
  return { detail: null, presented: true };
}

export function legacyBooting(session: Pick<Session, "state_detail">): boolean {
  return session.state_detail === "app booting";
}

export function legacyHostLost(session: Pick<Session, "state" | "state_detail">): boolean {
  return session.state === "failed" && session.state_detail === "host_lost";
}

export function legacyUnsustainable(session: Pick<Session, "state" | "state_detail">): boolean {
  return session.state === "failed" && (session.state_detail?.startsWith("unsustainable") ?? false);
}

/** node-agent `GAME_EXITED_DETAIL`. `stopping` too: the agent says why before the container
 *  stop finishes, and that is the row the first poll after the stream drops usually reads. */
export function legacyGameExited(session: Pick<Session, "state" | "state_detail">): boolean {
  return (session.state === "stopped" || session.state === "stopping") && session.state_detail === "game exited";
}

// An agent without `failure_code` for these words them in `error_message`.
const APP_NEVER_PRESENTED_MARKER = "(app_never_presented)";
// #565: node-agent `remote_description_failure_reason`.
const VIDEO_REFUSED_MARKER = "cannot decode the negotiated codec";
const APP_LOG_TAIL_DELIMITER = "--- app log tail ---\n";

export function legacyVideoRefused(errorMessage: string | null): boolean {
  return errorMessage?.includes(VIDEO_REFUSED_MARKER) ?? false;
}

export function legacyAppNeverPresented(
  errorMessage: string | null,
): { message: string; logTail: string | null } | null {
  if (!errorMessage?.includes(APP_NEVER_PRESENTED_MARKER)) return null;
  const idx = errorMessage.indexOf(APP_LOG_TAIL_DELIMITER);
  const head = idx === -1 ? errorMessage : errorMessage.slice(0, idx);
  const logTail = idx === -1 ? null : errorMessage.slice(idx + APP_LOG_TAIL_DELIMITER.length) || null;
  return { message: head.replace(APP_NEVER_PRESENTED_MARKER, "").trim(), logTail };
}

// Quick switch, from `state_detail`. Mirrors control-plane's swapDetail* constants
// (control-plane/internal/session/swapper.go, coordinator.go):
//   "swapping"      in progress
//   "swap complete" agent's new app presented a frame; app_id now committed
//   "swap rejected" agent ack'd false / unreachable — no-op, previous app kept
//   "app booting" / "app presented"
//                   an in-place swap reports "swap complete" and "app booting" in
//                   one tick, so the poll almost never sees the first. The control
//                   plane does not record either while a swap is pending, so
//                   seeing one after "swapping" proves the commit. Needs `armed`.
//   "rolled back"   SUBSTRING match on the agent's own detail string
//                   "swap failed; rolled back: <reason>" (node-agent/src/agent.rs)
//
// Any other detail while state stays "running" is pending (matches the control
// plane's "unrecognised detail = ordinary progress" default). state leaving
// "running" is always terminal failure regardless of detail text.
export type SwapOutcome =
  | { kind: "pending" }
  | { kind: "success" }
  | { kind: "error"; message: string };

const ROLLED_BACK_MARKER = "rolled back:";

/** `armed`: this swap's poll has already seen "swapping" (see useSwapTransition). */
export function swapOutcome(
  session: Pick<Session, "state" | "state_detail" | "error_message">,
  armed = false,
): SwapOutcome {
  if (session.state !== "running") {
    return {
      kind: "error",
      message: session.error_message ?? "The session ended unexpectedly during the switch.",
    };
  }

  const detail = session.state_detail ?? "";

  if (detail === "swap complete") return { kind: "success" };
  if (armed && (detail === "app booting" || detail === "app presented")) return { kind: "success" };

  if (detail.includes("rolled back")) {
    // Surface just the reason; fall back to raw detail if the marker is absent.
    const idx = detail.indexOf(ROLLED_BACK_MARKER);
    const reason = idx >= 0 ? detail.slice(idx + ROLLED_BACK_MARKER.length).trim() : detail;
    return {
      kind: "error",
      message: reason || "The switch failed and the previous app was restored.",
    };
  }

  if (detail === "swap rejected") {
    return { kind: "error", message: "The switch could not be started." };
  }

  return { kind: "pending" };
}

/**
 * One per swap. `armed`: the control plane writes "swapping" only after its checks, so a
 * poll before that still reads the previous swap's terminal detail; nothing terminal counts
 * until "swapping" has been seen. After the commit an `error` step only ends the hold.
 */
export function createLegacySwapStep(): (
  session: Pick<Session, "state" | "state_detail" | "error_message">,
  committed: boolean,
) => SwapStep {
  let armed = false;
  return (session, committed) => {
    const running = session.state === "running";
    if (committed) {
      if (running && session.state_detail === "app booting") return { kind: "booting" };
      if (running && session.state_detail === "app presented") return { kind: "done" };
      return { kind: "error", message: "" };
    }
    if (running && session.state_detail === "swapping") armed = true;
    const outcome = swapOutcome(session, armed);
    if (outcome.kind === "pending" || !armed) return { kind: "pending" };
    if (outcome.kind === "error") return outcome;
    return { kind: session.state_detail === "app booting" ? "booting" : "done" };
  };
}
