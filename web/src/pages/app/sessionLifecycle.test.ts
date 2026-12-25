import { describe, expect, it } from "vitest";
import {
  createRevisionGate,
  isHostLost,
  isSessionOver,
  resumeDecision,
  serverLaunch,
  showRecoveryBanner,
  typedSwapStep,
} from "./sessionLifecycle";
import { accessRevokedFailure, gameExitedFailure, launchFailureFromSession } from "./sessionFailure";
import { healthBanner } from "./streamHealth";
import { resolveStall } from "./launchStall";

type S = Parameters<typeof launchFailureFromSession>[0];
const ended = (over: Partial<S>): S => ({
  state: "stopped",
  state_detail: null,
  error_message: null,
  failure_code: null,
  app_log_tail: null,
  revision: 3,
  ...over,
});
const budgets = { start_timeout_s: 90, swap_ready_timeout_s: 120, app_boot_timeout_s: 300, reveal_cap_s: 180 };

describe("revision gate", () => {
  it("applies equal and newer payloads, drops older ones, passes an older server's", () => {
    const gate = createRevisionGate();
    expect([5, 5, 4, 6].map((revision) => gate({ revision }))).toEqual([true, true, false, true]);
    expect(gate({})).toBe(true);
  });
});

describe("end states from the typed fields", () => {
  it("reads end_reason, not state_detail", () => {
    expect(gameExitedFailure(ended({ end_reason: "game_exited" }))?.kind).toBe("game_exited");
    expect(gameExitedFailure(ended({ end_reason: "user_stopped", state_detail: "game exited" }))).toBeNull();
    expect(accessRevokedFailure({ revision: 1, end_reason: "entitlement_revoked" })?.kind).toBe("access_revoked");
    expect(accessRevokedFailure({ revision: 1, end_reason: "user_stopped", stop_reason: "entitlement_revoked" })).toBeNull();
    expect(isHostLost({ revision: 1, state: "failed", state_detail: null, end_reason: "host_lost" })).toBe(true);
    expect(isHostLost({ revision: 1, state: "failed", state_detail: "host_lost", end_reason: "launch_failed" })).toBe(false);
    expect(
      healthBanner({ revision: 1, state: "failed", state_detail: null, end_reason: "stream_unsustainable" })?.kind,
    ).toBe("critical");
  });

  it("names a rejected answer from failure_code", () => {
    expect(launchFailureFromSession(ended({ state: "failed", failure_code: "answer_rejected" }))?.title).toBe(
      "This browser cannot play the stream",
    );
  });

  it("reads the app's own exit as the game closing only after the reveal (#1772)", () => {
    const crash = ended({
      state: "failed",
      end_reason: "app_exited",
      failure_code: null,
      error_message: "app exited with code 139",
    });
    expect(gameExitedFailure(crash)).toBeNull();
    expect(gameExitedFailure(crash, false)).toBeNull();
    const launchVerdict = launchFailureFromSession(crash);
    expect(launchVerdict?.kind).toBe("failed");
    expect(launchVerdict?.title).toBe("The launch failed");
    expect(launchVerdict?.detail).toBe("app exited with code 139");

    expect(gameExitedFailure(crash, true)?.kind).toBe("game_exited");
    expect(
      gameExitedFailure(ended({ state: "failed", end_reason: "app_exited", failure_code: "app_exited_early" }), true),
    ).toBeNull();
  });

  it("still reads an older agent's game exit behind a newer server's `other`", () => {
    expect(gameExitedFailure(ended({ end_reason: "other", state_detail: "game exited" }))?.kind).toBe("game_exited");
  });

  it("shows a swap_failed banner instead of silent game_exited when an in-place swap ended the session", () => {
    const failedSwap = { swap_id: "w1", target_app_id: "a2", outcome: "other" as const, generation: 1 };
    const inProgressSwap = { swap_id: "w2", target_app_id: "a2", outcome: "in_progress" as const, generation: 1 };
    const completedSwap = { swap_id: "w3", target_app_id: "a2", outcome: "completed" as const, generation: 2 };
    const rolledBackSwap = { swap_id: "w4", target_app_id: "a2", outcome: "rolled_back" as const, generation: 1 };

    const fromOther = gameExitedFailure(ended({ end_reason: "game_exited", last_swap: failedSwap }));
    expect(fromOther?.kind).toBe("swap_failed");
    expect(fromOther?.title).toBe("Could not switch game");

    const fromInProgress = gameExitedFailure(ended({ end_reason: "game_exited", last_swap: inProgressSwap }));
    expect(fromInProgress?.kind).toBe("swap_failed");

    // Normal quits after a completed or rolled-back swap remain ordinary game_exited.
    expect(gameExitedFailure(ended({ end_reason: "game_exited", last_swap: completedSwap }))?.kind).toBe("game_exited");
    expect(gameExitedFailure(ended({ end_reason: "game_exited", last_swap: rolledBackSwap }))?.kind).toBe("game_exited");
    // A user stop during a swap is not a game exit or swap_failed verdict.
    expect(gameExitedFailure(ended({ end_reason: "user_stopped", last_swap: failedSwap }))).toBeNull();
  });
});

describe("serverLaunch", () => {
  it("names the phase and picks the phase-appropriate server budget", () => {
    // Booting uses reveal_cap_s, else app_boot_timeout_s, else the 180 s fallback — never start_timeout_s.
    expect(serverLaunch({ revision: 1, launch_phase: "booting", budgets })).toEqual({ phase: "app", stallMs: 180_000 });
    expect(
      serverLaunch({ revision: 1, launch_phase: "booting", budgets: { ...budgets, reveal_cap_s: null } }),
    ).toEqual({ phase: "app", stallMs: 300_000 });
    expect(
      serverLaunch({
        revision: 1,
        launch_phase: "booting",
        budgets: { ...budgets, reveal_cap_s: null, app_boot_timeout_s: null },
      }),
    ).toEqual({ phase: "app", stallMs: 120_000 });
    // Pre-running phases use start_timeout_s.
    expect(serverLaunch({ revision: 1, launch_phase: "preparing", budgets })).toEqual({ phase: "game", stallMs: 90_000 });
    expect(serverLaunch({ revision: 1, launch_phase: "queued", budgets })).toEqual({ phase: "host", stallMs: 90_000 });
    expect(serverLaunch({ revision: 1, launch_phase: "ready", budgets })?.phase).toBeNull();
    expect(serverLaunch({})).toBeNull();
  });

  it("budgets the server's phases but not the client's stream negotiation", () => {
    const base = { hostAssigned: false, sessionRunning: false, iceState: null, transportElapsedMs: 0 };
    expect(resolveStall({ ...base, phase: "host", serverStallMs: 90_000, phaseElapsedMs: 60_000 })).toBeNull();
    expect(resolveStall({ ...base, phase: "host", serverStallMs: 90_000, phaseElapsedMs: 90_000 })).not.toBeNull();
    expect(resolveStall({ ...base, phase: "stream", serverStallMs: 90_000, phaseElapsedMs: 45_000 })).not.toBeNull();
  });
});

describe("typedSwapStep", () => {
  const swap = (outcome: "in_progress" | "completed" | "rolled_back" | "rejected" | "other", ready = false) => ({
    state: "running" as const,
    error_message: null,
    ready_to_reveal: ready,
    last_swap: { swap_id: "w2", target_app_id: "a2", outcome, generation: 2 },
  });

  it("waits for its own swap_id", () => {
    expect(typedSwapStep(swap("completed", true), null).kind).toBe("pending");
    expect(typedSwapStep(swap("rolled_back"), "w3").kind).toBe("pending");
  });

  it("follows the outcome, and holds a committed swap until it may be shown", () => {
    expect(typedSwapStep(swap("in_progress", true), "w2").kind).toBe("pending");
    expect(typedSwapStep(swap("completed"), "w2").kind).toBe("booting");
    expect(typedSwapStep(swap("completed", true), "w2").kind).toBe("done");
    for (const o of ["rolled_back", "rejected", "other"] as const) {
      expect(typedSwapStep(swap(o), "w2").kind).toBe("error");
    }
    expect(typedSwapStep({ ...swap("in_progress"), state: "failed", error_message: "gone" }, "w2")).toEqual({
      kind: "error",
      message: "gone",
    });
  });
});

describe("page decisions", () => {
  it("resume", () => {
    expect(["stopping", "stopped", "failed", "running"].map((s) => resumeDecision(s as S["state"]))).toEqual([
      "ended",
      "ended",
      "leave",
      "attach",
    ]);
  });

  it("an unreachable guess ends the session only once the channel is gone", () => {
    const base = { hostLost: false, recoveryPhase: null, failureKind: "unreachable" };
    expect(isSessionOver({ ...base, channelOpen: true })).toBe(false);
    expect(isSessionOver({ ...base, channelOpen: false })).toBe(true);
    expect(isSessionOver({ ...base, failureKind: "taken_over", channelOpen: true })).toBe(true);
  });

  it("the recovery banner waits out its grace unless failed with no channel", () => {
    const base = { graceDone: false, channelOpen: false, gameExited: false, stopping: false };
    expect(showRecoveryBanner({ ...base, recoveryPhase: "reconnecting" })).toBe(false);
    expect(showRecoveryBanner({ ...base, recoveryPhase: "failed" })).toBe(true);
    expect(showRecoveryBanner({ ...base, recoveryPhase: "failed", stopping: true })).toBe(false);
  });
});
