// Launch-failure verdicts for the connection loader (UX assessment §2.2/§3.2).
//
// Pure mapping from the authoritative session record (`end_reason` / `failure_code`
// from the poll; legacyLifecycle.ts for a server without them) to loader copy — replaces a
// loader that had no terminal state, deliberately not a second client-side
// notion of "failed".
//
// host_lost is deliberately NOT a verdict here — SessionPage renders its own
// "Host went offline" card; two competing terminal screens would be worse.

import type { Session } from "../../api/types";
import { failurePresentation } from "../../components/SessionFailureDetail";
import { FRAME_REFUSED_ADVICE, FRAME_REFUSED_TITLE } from "../../webrtc/recovery";
import { legacyAppNeverPresented, legacyGameExited, legacyVideoRefused } from "./legacyLifecycle";
import { isHostLost, isTyped } from "./sessionLifecycle";

export type LaunchFailureKind =
  /** The control plane says the session failed. */
  | "failed"
  /** The session reached a terminal stopped state before the stream opened. */
  | "ended"
  /** The browser could not (re)establish transport and has stopped trying. */
  | "unreachable"
  /** #526 — another tab/window/device attached to this session and won. */
  | "taken_over"
  /** #516 — the control plane stopped the session: its owner lost access to the app. */
  | "access_revoked"
  /** #726 — the player quit the Steam game; the page returns to the library. */
  | "game_exited"
  /** An in-place game switch failed to start the new game and ended the session. */
  | "swap_failed";

export interface LaunchFailure {
  kind: LaunchFailureKind;
  /** Short headline — what happened. */
  title: string;
  /** One sentence the user can act on. */
  message: string;
  /** Server-authored detail (state_detail / error_message), shown as small
   * print. Never a raw exception string reaching this field — that's the bug
   * this replaces. */
  detail?: string;
  /** First-run-experience §S5: the app container's captured log tail
   * (`Session.app_log_tail`), rendered PREFORMATTED, separate from `detail`.
   * Only ever server text. */
  logTail?: string | null;
}

/** All optional: an older control plane sends none of them. */
type EndInput = Partial<Pick<Session, "stop_reason" | "end_reason" | "revision" | "last_swap">>;

type SessionVerdictInput = Pick<
  Session,
  "state" | "state_detail" | "error_message" | "failure_code" | "app_log_tail"
> &
  EndInput;

// #484 §3.3: boot-watchdog failure (QUASAR_APP_BOOT_TIMEOUT_SECS expiry)
// arrives the same way app_exited_early (§S5) does — structured
// `failure_code: "app_never_presented"` + `app_log_tail`, never a substring of
// `error_message`. Generic fallback copy, used only when the server sends no
// `error_message`, keyed like `failurePresentation()`'s headline map.
const FAILURE_CODE_GENERIC_MESSAGE: Partial<Record<string, string>> = {
  app_never_presented:
    "The app produced no video within the boot time limit. Nothing is running, so it is safe to launch again.",
};

// Codes whose `error_message` is the host's wording, not copy: their line is fixed.
const FAILURE_CODE_MESSAGE: Partial<Record<string, string>> = {
  client_never_connected:
    "No device connected to this session, so the host closed it. Nothing is running, so it is safe to launch again.",
};

/**
 * Terminal verdict for a session that has not opened its input channel yet, or
 * `null` while the launch is still legitimately in flight
 * (pending/assigned/starting/running).
 */
export function launchFailureFromSession(s: SessionVerdictInput): LaunchFailure | null {
  const revoked = accessRevokedFailure(s);
  if (revoked) return revoked;
  if (s.state === "failed") {
    // SessionPage's own host-lost card owns this one.
    if (isHostLost(s)) return null;

    // §S5: a known failure_code gets an operator-language headline
    // (`failurePresentation`, components/SessionFailureDetail.tsx — the ONE
    // map, shared with admin/SessionDetail). Covers app_exited_early and
    // (#484 §3.3) app_never_presented.
    const headline = failurePresentation(s.failure_code);
    if (headline) {
      return {
        kind: "failed",
        title: headline,
        message:
          FAILURE_CODE_MESSAGE[s.failure_code ?? ""] ??
          s.error_message ??
          FAILURE_CODE_GENERIC_MESSAGE[s.failure_code ?? ""] ??
          "The app container exited before the stream could start. Check the log below for what happened.",
        detail: s.state_detail ?? undefined,
        logTail: s.app_log_tail,
      };
    }

    const never = legacyAppNeverPresented(s.error_message);
    if (never) {
      return {
        kind: "failed",
        title: "The game never started",
        message: never.message || FAILURE_CODE_GENERIC_MESSAGE.app_never_presented!,
        detail: s.state_detail ?? undefined,
        logTail: never.logTail ?? s.app_log_tail,
      };
    }

    if (s.failure_code === "answer_rejected" || (!s.failure_code && legacyVideoRefused(s.error_message))) {
      return {
        kind: "failed",
        title: "This browser cannot play the stream",
        message:
          "This browser refused the host's video, most likely because it cannot decode it. Try another browser." +
          (/Firefox\//.test(navigator.userAgent)
            ? " In Firefox, turn on OpenH264 Video Codec under Add-ons and themes, Plugins."
            : ""),
        detail: s.error_message ?? undefined,
      };
    }

    return {
      kind: "failed",
      title: "The launch failed",
      message:
        "The host could not start this session. Nothing is running, so it is safe to launch again.",
      detail: s.error_message ?? s.state_detail ?? undefined,
    };
  }
  const exited = gameExitedFailure(s);
  if (exited) return exited;
  // An idle reap still tearing down can end `failed` (client_never_connected), which has its
  // own verdict; the verdict is sticky, so wait for the terminal state.
  // semantics: control-api.md §Session lifecycle fields (amendment 123)
  if (s.state === "stopping" && s.end_reason === "idle_timeout") return null;
  if (s.state === "stopping" || s.state === "stopped") {
    return {
      kind: "ended",
      title: "The session ended before it started",
      message:
        "This session was stopped before the stream opened. Launch again from your library.",
      detail: s.state_detail ?? undefined,
    };
  }
  return null;
}

/** Browser gave up on transport (bounded ICE recovery exhausted, no
 * replacement signalling token). `detail` MUST be human copy or
 * server-authored text. */
export function unreachableFailure(detail?: string): LaunchFailure {
  return {
    kind: "unreachable",
    title: "Could not reach the stream",
    message:
      "The connection to the host could not be established from this device. Check your network, then launch again.",
    detail,
  };
}

/** The relay refused a frame this browser sent (WS close 1003). `unreachable` in every
 *  way but the copy: the network is not at fault. */
export function refusedFailure(detail?: string): LaunchFailure {
  return {
    kind: "unreachable",
    title: FRAME_REFUSED_TITLE,
    message: FRAME_REFUSED_ADVICE,
    detail,
  };
}

/** #526 — a later attach took this session's signaling (WS close 4410). The
 * session is alive elsewhere, so the copy doesn't invite a relaunch (that's
 * how two tabs used to evict each other in a loop). Reuses the loader's
 * ordinary failure card. */
export function takenOverFailure(): LaunchFailure {
  return {
    kind: "taken_over",
    title: "This session moved to another tab",
    message:
      "You opened this session somewhere else, and that window has the stream now. Close this one, or resume the session from your library to bring it back here.",
  };
}

/** #516 — the verdict for a session stopped because its owner lost access to
 * the app; null for any other end. The copy names no actor: the library sync
 * revokes too, not only an administrator. */
export function accessRevokedFailure(s: EndInput): LaunchFailure | null {
  const reason = isTyped(s) ? s.end_reason : s.stop_reason;
  if (reason !== "entitlement_revoked") return null;
  return {
    kind: "access_revoked",
    title: "Your access to this app was removed",
    message: "This session ended because you no longer have access to the app.",
  };
}

/** #726 — a normal end the player asked for by quitting the game; null for any other
 * end. Not a failure and not a banner: the page navigates to the library.
 * When the session ended while an in-place swap was unresolved (`last_swap.outcome`
 * is `in_progress` or `other` per agent-api.md §session_swap_app), returns a
 * `swap_failed` banner verdict instead of silently returning to the library. */
export function gameExitedFailure(
  s: Pick<Session, "state" | "state_detail"> & Partial<Pick<Session, "failure_code">> & EndInput,
  revealed = false,
): LaunchFailure | null {
  // A newer server with an older agent records `other`; the agent's detail still says why.
  // #1772: after the reveal, the game's own process ending (`app_exited`, a failed row) is
  // the same end for the player; before the reveal (or an exit before any video, carrying
  // failure_code), it keeps its launch-failure card.
  const exited =
    isTyped(s) && s.end_reason !== "other"
      ? (s.end_reason === "game_exited" && (s.state === "stopping" || s.state === "stopped")) ||
        (revealed && s.end_reason === "app_exited" && s.failure_code == null)
      : legacyGameExited(s);
  if (!exited) return null;
  if (s.last_swap && (s.last_swap.outcome === "in_progress" || s.last_swap.outcome === "other")) {
    return {
      kind: "swap_failed",
      title: "Could not switch game",
      message: "The new game could not start, so this session ended. Return to your library to launch it again.",
    };
  }
  return { kind: "game_exited", title: "Game closed", message: "The game was closed." };
}

/** The kinds that have a banner once the loader is gone. */
export function isBannerVerdict(f: LaunchFailure): boolean {
  return f.kind === "access_revoked" || f.kind === "taken_over" || f.kind === "swap_failed";
}

/** What the page can still show after the loader's reveal has begun: a banner
 * verdict, a game exit (the page leaves for the library), or its own "unreachable"
 * guess (the recovery banner covers that one).
 * Anything else is loader copy, and the loader is inert by then.
 * Invariant: once the reveal has begun, the page holds no verdict it cannot show.
 * The write gate (`noteFailure`) keeps one in out; the reveal gate (`revealReady`)
 * keeps the reveal from beginning while one is held. */
export function showsAfterReveal(f: LaunchFailure): boolean {
  return isBannerVerdict(f) || f.kind === "unreachable" || f.kind === "game_exited";
}

/** The loader's reveal gate: the channel is open and the app may be shown, with no held
 * verdict the page could not state afterwards (#484 §3.2). */
export function isRevealReady(channelOpen: boolean, appPresented: boolean, failure: LaunchFailure | null): boolean {
  return channelOpen && appPresented && (!failure || showsAfterReveal(failure));
}

/** The one precedence rule for the page's sticky verdict: the browser's own
 * guess ("unreachable") yields to anything the control plane says about the
 * session's end, a revoked access beats every other verdict, a game exit or
 * failed swap beats the rest (a `stopping` / "tearing down" read before it must
 * not hold the page back), and otherwise the first verdict stands. */
export function settleFailure(prev: LaunchFailure | null, next: LaunchFailure): LaunchFailure {
  const rank = (f: LaunchFailure) =>
    f.kind === "unreachable"
      ? 0
      : f.kind === "access_revoked"
        ? 3
        : f.kind === "game_exited" || f.kind === "swap_failed"
          ? 2
          : 1;
  return prev && rank(prev) >= rank(next) ? prev : next;
}
