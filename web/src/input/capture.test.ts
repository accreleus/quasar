// AS10-13 — unit tests for CaptureMetrics counters and rate-window accounting.
//
// jsdom environment notes:
// - PointerEvent is not available in jsdom; it is stubbed globally in beforeEach.
// - navigator.getGamepads: absent in jsdom; defined per-test via Object.defineProperty.
// - RTCDataChannel: absent in jsdom; built as a plain mock object.
// - requestAnimationFrame: stubbed to a no-op in beforeEach (prevents gamepad
//   rAF loop from firing automatically; tests invoke it manually).
// - performance.now(): fake timers must include 'performance' so that
//   vi.advanceTimersByTime also advances performance.now() — the rate-window
//   denominator. Use vi.useFakeTimers({ toFake: ['performance'] }) in each
//   test that checks rate values.
//
// High-rate (500/1000 Hz) validation:
//   Real 500/1000 Hz mouse input cannot be reproduced in jsdom (no real vsync,
//   no hardware). Tests below validate the rate-accounting logic deterministically
//   by dispatching N synthetic events then advancing fake time by T seconds and
//   asserting rate ≈ N/T. A true end-to-end harness would require Playwright +
//   CDP synthetic-device injection — that is documented in the PR as a
//   real-browser harness concern outside unit-test scope.

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { setupCapture, isStandardMapping, keyboardLockSupported, pointerLockSupported, rawMouseSupported } from "./capture";
import { EVDEV, MB_MAP } from "./evdev";
import { PADS, type PadEntry } from "./gamepadRemap";

// ── Helpers ───────────────────────────────────────────────────────────────────

function makeChannel(bufferedAmount = 0): RTCDataChannel {
  return { bufferedAmount, readyState: "open" } as unknown as RTCDataChannel;
}

function makeVideo(): HTMLVideoElement {
  return {} as HTMLVideoElement;
}

/** Dispatch a synthetic pointermove on document with optional coalesced list. */
function dispatchPointerMove(
  movementX: number,
  movementY: number,
  coalesced?: Array<{ movementX: number; movementY: number }>,
) {
  const e = new PointerEvent("pointermove", { bubbles: true, movementX, movementY });
  if (coalesced) {
    (e as unknown as { getCoalescedEvents: () => unknown[] }).getCoalescedEvents =
      () => coalesced.map((d) => ({ movementX: d.movementX, movementY: d.movementY }));
  }
  document.dispatchEvent(e);
}

/** Simulate pointer lock by setting pointerLockElement and firing the change event. */
function lockPointer(video: HTMLVideoElement) {
  Object.defineProperty(document, "pointerLockElement", { value: video, configurable: true });
  document.dispatchEvent(new Event("pointerlockchange"));
}

function unlockPointer() {
  Object.defineProperty(document, "pointerLockElement", { value: null, configurable: true });
  document.dispatchEvent(new Event("pointerlockchange"));
}

/** Dispatch a synthetic keydown on document. */
function dispatchKeyDown(
  code: string,
  mods: { ctrlKey?: boolean; altKey?: boolean; shiftKey?: boolean } = {},
) {
  document.dispatchEvent(
    new KeyboardEvent("keydown", { bubbles: true, code, ...mods }),
  );
}

/** Dispatch a synthetic keyup on document. */
function dispatchKeyUp(code: string) {
  document.dispatchEvent(new KeyboardEvent("keyup", { bubbles: true, code }));
}

// ── Global stubs ─────────────────────────────────────────────────────────────

beforeEach(() => {
  // jsdom does not define PointerEvent. Provide a minimal stub with
  // movementX/movementY support so the capture listener can read them.
  if (typeof PointerEvent === "undefined") {
    class FakePointerEvent extends Event {
      movementX: number;
      movementY: number;
      constructor(
        type: string,
        init: EventInit & { movementX?: number; movementY?: number } = {},
      ) {
        super(type, init);
        this.movementX = init.movementX ?? 0;
        this.movementY = init.movementY ?? 0;
      }
      getCoalescedEvents() { return []; }
    }
    vi.stubGlobal("PointerEvent", FakePointerEvent);
  }

  // Prevent the gamepad rAF loop from auto-firing; tests invoke rafCb manually.
  vi.stubGlobal("requestAnimationFrame", vi.fn(() => 1));
  vi.stubGlobal("cancelAnimationFrame", vi.fn());
});

afterEach(() => {
  // `restoreAllMocks` only restores `vi.spyOn` spies since vitest 3; clear call
  // history too, or a plain `vi.fn()`'s counters survive into the next test.
  vi.clearAllMocks();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
  vi.useRealTimers();
  delete (navigator as unknown as { getGamepads?: unknown }).getGamepads;
  delete (navigator as unknown as { keyboard?: unknown }).keyboard;
  try {
    Object.defineProperty(document, "pointerLockElement", { value: null, configurable: true });
  } catch { /* ignore */ }
});

// ── Tests ─────────────────────────────────────────────────────────────────────

describe("keyboardLockSupported — secure-context feature detection (quasar#376)", () => {
  it("returns false when navigator.keyboard is absent (insecure context / non-Chromium)", () => {
    delete (navigator as unknown as { keyboard?: unknown }).keyboard;
    expect(keyboardLockSupported()).toBe(false);
  });

  it("returns false when navigator.keyboard exists but lacks lock/unlock", () => {
    Object.defineProperty(navigator, "keyboard", {
      value: {},
      configurable: true,
    });
    expect(keyboardLockSupported()).toBe(false);
  });

  it("returns true when navigator.keyboard.lock/unlock are both present (secure context, Chromium)", () => {
    Object.defineProperty(navigator, "keyboard", {
      value: { lock: vi.fn(), unlock: vi.fn() },
      configurable: true,
    });
    expect(keyboardLockSupported()).toBe(true);
  });
});

describe("Keyboard Lock refusal is surfaced, once (bypassed-cert follow-up)", () => {
  it("fires onKeyboardLockRefused on the FIRST lock() rejection only, and resets for retry", async () => {
    const video = makeVideo();
    const lock = vi.fn(() => Promise.reject(new DOMException("denied", "SecurityError")));
    const unlock = vi.fn();
    Object.defineProperty(navigator, "keyboard", {
      value: { lock, unlock },
      configurable: true,
    });
    const onRefused = vi.fn();
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    const { cleanup, syncKeyboardLock } = setupCapture({
      videoEl: video,
      sendInput: vi.fn(),
      onCaptureChange: vi.fn(),
      channel: makeChannel(),
      isFullscreen: () => true,
      onKeyboardLockRefused: onRefused,
    });

    lockPointer(video); // captured + fullscreen → wants Keyboard Lock
    await Promise.resolve();
    await Promise.resolve();
    expect(lock).toHaveBeenCalledTimes(1);
    expect(onRefused).toHaveBeenCalledTimes(1);
    expect(warn).toHaveBeenCalled();

    // The refusal reset keyboardLocked, so a later sync retries — but the
    // callback stays one-shot (it drives a toast; a retry loop must not spam).
    syncKeyboardLock();
    await Promise.resolve();
    await Promise.resolve();
    expect(lock).toHaveBeenCalledTimes(2);
    expect(onRefused).toHaveBeenCalledTimes(1);
    cleanup();
  });

  it("does not fire when lock() resolves", async () => {
    const video = makeVideo();
    Object.defineProperty(navigator, "keyboard", {
      value: { lock: vi.fn(() => Promise.resolve()), unlock: vi.fn() },
      configurable: true,
    });
    const onRefused = vi.fn();
    const { cleanup } = setupCapture({
      videoEl: video,
      sendInput: vi.fn(),
      onCaptureChange: vi.fn(),
      channel: makeChannel(),
      isFullscreen: () => true,
      onKeyboardLockRefused: onRefused,
    });
    lockPointer(video);
    await Promise.resolve();
    await Promise.resolve();
    expect(onRefused).not.toHaveBeenCalled();
    cleanup();
  });
});

describe("CaptureMetrics — pointer lock state", () => {
  it("reports pointerLocked=false before lock is acquired", () => {
    const { cleanup, getMetrics } = setupCapture({
      videoEl: makeVideo(),
      sendInput: vi.fn(),
      onCaptureChange: vi.fn(),
      channel: makeChannel(),
    });
    expect(getMetrics().pointerLocked).toBe(false);
    cleanup();
  });

  it("reports pointerLocked=true after pointerlockchange with matching element", () => {
    const video = makeVideo();
    const onLock = vi.fn();
    const { cleanup, getMetrics } = setupCapture({
      videoEl: video,
      sendInput: vi.fn(),
      onCaptureChange: onLock,
      channel: makeChannel(),
    });

    lockPointer(video);
    expect(getMetrics().pointerLocked).toBe(true);
    // Pointer Lock DRIVES capture where the API exists — both flip together.
    expect(onLock).toHaveBeenCalledWith({ captured: true, pointerLocked: true });

    unlockPointer();
    expect(getMetrics().pointerLocked).toBe(false);
    expect(onLock).toHaveBeenLastCalledWith({ captured: false, pointerLocked: false });

    cleanup();
  });
});

describe("CaptureMetrics — coalesced pointer event support detection", () => {
  it("reports coalescedSupported=true when getCoalescedEvents exists on PointerEvent", () => {
    // The FakePointerEvent stubbed in beforeEach includes getCoalescedEvents.
    const { cleanup, getMetrics } = setupCapture({
      videoEl: makeVideo(),
      sendInput: vi.fn(),
      onCaptureChange: vi.fn(),
      channel: makeChannel(),
    });
    expect(getMetrics().coalescedSupported).toBe(true);
    cleanup();
  });

  it("reports coalescedSupported=false when getCoalescedEvents is absent", () => {
    class NoCoalesceEvent extends Event {
      movementX = 0;
      movementY = 0;
      constructor(type: string, init: EventInit & { movementX?: number; movementY?: number } = {}) {
        super(type, init);
        this.movementX = init.movementX ?? 0;
        this.movementY = init.movementY ?? 0;
      }
      // no getCoalescedEvents
    }
    vi.stubGlobal("PointerEvent", NoCoalesceEvent);

    const { cleanup, getMetrics } = setupCapture({
      videoEl: makeVideo(),
      sendInput: vi.fn(),
      onCaptureChange: vi.fn(),
      channel: makeChannel(),
    });
    expect(getMetrics().coalescedSupported).toBe(false);
    cleanup();
  });
});

describe("CaptureMetrics — message send rate", () => {
  it("counts input messages sent while pointer is locked", () => {
    // toFake: ['performance'] makes performance.now() advance with fake timers.
    vi.useFakeTimers({ toFake: ["performance"] });

    const video = makeVideo();
    const send = vi.fn();
    const { cleanup, getMetrics } = setupCapture({
      videoEl: video, sendInput: send, onCaptureChange: vi.fn(), channel: makeChannel(),
    });

    lockPointer(video);
    for (let i = 0; i < 5; i++) dispatchPointerMove(1, 0);
    vi.advanceTimersByTime(1000);

    const m = getMetrics();
    expect(m.inputMsgPerSec).toBeCloseTo(5, 0);
    expect(send).toHaveBeenCalledTimes(5);

    cleanup();
    unlockPointer();
  });

  it("does not count events when pointer is not locked", () => {
    const send = vi.fn();
    const { cleanup, getMetrics } = setupCapture({
      videoEl: makeVideo(), sendInput: send, onCaptureChange: vi.fn(), channel: makeChannel(),
    });

    dispatchPointerMove(5, 5);

    const m = getMetrics();
    expect(m.inputMsgPerSec).toBe(0);
    expect(send).not.toHaveBeenCalled();

    cleanup();
  });

  it("resets rate window after getMetrics() is called", () => {
    vi.useFakeTimers({ toFake: ["performance"] });

    const video = makeVideo();
    const { cleanup, getMetrics } = setupCapture({
      videoEl: video, sendInput: vi.fn(), onCaptureChange: vi.fn(), channel: makeChannel(),
    });

    lockPointer(video);

    for (let i = 0; i < 3; i++) dispatchPointerMove(1, 0);
    vi.advanceTimersByTime(1000);
    expect(getMetrics().inputMsgPerSec).toBeCloseTo(3, 0);

    // No events in next window.
    vi.advanceTimersByTime(1000);
    expect(getMetrics().inputMsgPerSec).toBe(0);

    cleanup();
    unlockPointer();
  });

  it("second getMetrics() reflects only the second window, not accumulated totals", () => {
    // Guards the window-advance contract: each call resets counters so the next
    // call returns only events that occurred after the previous call.
    vi.useFakeTimers({ toFake: ["performance"] });

    const video = makeVideo();
    const { cleanup, getMetrics } = setupCapture({
      videoEl: video, sendInput: vi.fn(), onCaptureChange: vi.fn(), channel: makeChannel(),
    });

    lockPointer(video);

    // First window: 10 events over 1 s → ~10/s.
    for (let i = 0; i < 10; i++) dispatchPointerMove(1, 0);
    vi.advanceTimersByTime(1000);
    const first = getMetrics();
    expect(first.inputMsgPerSec).toBeCloseTo(10, 0);

    // Second window: 3 events over 1 s → ~3/s (not 13/s).
    for (let i = 0; i < 3; i++) dispatchPointerMove(1, 0);
    vi.advanceTimersByTime(1000);
    const second = getMetrics();
    expect(second.inputMsgPerSec).toBeCloseTo(3, 0);

    cleanup();
    unlockPointer();
  });
});

describe("CaptureMetrics — coalesced sample counting", () => {
  it("counts coalesced sub-events separately from plain sends", () => {
    vi.useFakeTimers({ toFake: ["performance"] });

    const video = makeVideo();
    const send = vi.fn();
    const { cleanup, getMetrics } = setupCapture({
      videoEl: video, sendInput: send, onCaptureChange: vi.fn(), channel: makeChannel(),
    });

    lockPointer(video);

    // 1 pointer-move carrying 3 coalesced sub-events.
    dispatchPointerMove(1, 0, [
      { movementX: 1, movementY: 0 },
      { movementX: 2, movementY: 0 },
      { movementX: 3, movementY: 0 },
    ]);

    vi.advanceTimersByTime(1000);
    const m = getMetrics();

    expect(send).toHaveBeenCalledTimes(3);
    expect(m.coalescedSamplesPerSec).toBeCloseTo(3, 0);

    cleanup();
    unlockPointer();
  });

  it("does not count coalesced samples for plain events (getCoalescedEvents returns [])", () => {
    vi.useFakeTimers({ toFake: ["performance"] });

    const video = makeVideo();
    const { cleanup, getMetrics } = setupCapture({
      videoEl: video, sendInput: vi.fn(), onCaptureChange: vi.fn(), channel: makeChannel(),
    });

    lockPointer(video);
    // FakePointerEvent.getCoalescedEvents returns [] → falls through to summary event.
    dispatchPointerMove(1, 0);

    vi.advanceTimersByTime(1000);
    // coalescedCount stays 0 because the coalesced list was empty.
    expect(getMetrics().coalescedSamplesPerSec).toBe(0);

    cleanup();
    unlockPointer();
  });
});

describe("CaptureMetrics — gamepad count via mocked navigator.getGamepads", () => {
  it("reports connected gamepad count", () => {
    Object.defineProperty(navigator, "getGamepads", {
      value: () => [
        { index: 0, buttons: [], axes: [] },
        null,
        { index: 2, buttons: [], axes: [] },
      ],
      configurable: true,
    });

    const { cleanup, getMetrics } = setupCapture({
      videoEl: makeVideo(), sendInput: vi.fn(), onCaptureChange: vi.fn(), channel: makeChannel(),
    });
    expect(getMetrics().gamepadCount).toBe(2);
    cleanup();
  });

  it("reports 0 when no gamepads connected", () => {
    Object.defineProperty(navigator, "getGamepads", {
      value: () => [], configurable: true,
    });

    const { cleanup, getMetrics } = setupCapture({
      videoEl: makeVideo(), sendInput: vi.fn(), onCaptureChange: vi.fn(), channel: makeChannel(),
    });
    expect(getMetrics().gamepadCount).toBe(0);
    cleanup();
  });

  it("reports 0 when navigator.getGamepads is absent", () => {
    delete (navigator as unknown as { getGamepads?: unknown }).getGamepads;

    const { cleanup, getMetrics } = setupCapture({
      videoEl: makeVideo(), sendInput: vi.fn(), onCaptureChange: vi.fn(), channel: makeChannel(),
    });
    expect(getMetrics().gamepadCount).toBe(0);
    cleanup();
  });
});

describe("CaptureMetrics — pads identity list (sparse getGamepads array)", () => {
  it("lists each connected pad's index/id, skipping nulls interleaved with live pads", () => {
    // Sparse: index 1 is null while 0 and 2 hold live pads — the array shape
    // navigator.getGamepads() actually returns after a pad disconnects and a
    // later one connects into a different slot.
    Object.defineProperty(navigator, "getGamepads", {
      value: () => [
        { index: 0, id: "Xbox Wireless Controller (STANDARD GAMEPAD Vendor: 045e Product: 0b13)", mapping: "standard", buttons: [], axes: [] },
        null,
        { index: 2, id: "DualSense Wireless Controller (STANDARD GAMEPAD Vendor: 054c Product: 0ce6)", mapping: "", buttons: [], axes: [] },
      ],
      configurable: true,
    });

    const { cleanup, getMetrics } = setupCapture({
      videoEl: makeVideo(), sendInput: vi.fn(), onCaptureChange: vi.fn(), channel: makeChannel(),
    });
    const m = getMetrics();
    expect(m.pads).toEqual([
      { index: 0, id: "Xbox Wireless Controller (STANDARD GAMEPAD Vendor: 045e Product: 0b13)", mapping: "standard" },
      { index: 2, id: "DualSense Wireless Controller (STANDARD GAMEPAD Vendor: 054c Product: 0ce6)", mapping: "" },
    ]);
    cleanup();
  });

  it("gamepadCount and pads.length always agree — zero pads", () => {
    Object.defineProperty(navigator, "getGamepads", {
      value: () => [null, null], configurable: true,
    });

    const { cleanup, getMetrics } = setupCapture({
      videoEl: makeVideo(), sendInput: vi.fn(), onCaptureChange: vi.fn(), channel: makeChannel(),
    });
    const m = getMetrics();
    expect(m.gamepadCount).toBe(0);
    expect(m.pads).toEqual([]);
    cleanup();
  });

  it("gamepadCount and pads.length always agree — one pad", () => {
    Object.defineProperty(navigator, "getGamepads", {
      value: () => [{ index: 0, id: "Generic USB Gamepad", mapping: "", buttons: [], axes: [] }],
      configurable: true,
    });

    const { cleanup, getMetrics } = setupCapture({
      videoEl: makeVideo(), sendInput: vi.fn(), onCaptureChange: vi.fn(), channel: makeChannel(),
    });
    const m = getMetrics();
    expect(m.gamepadCount).toBe(1);
    expect(m.pads).toHaveLength(1);
    expect(m.pads[0]).toEqual({ index: 0, id: "Generic USB Gamepad", mapping: "" });
    cleanup();
  });

  it("gamepadCount and pads.length always agree — multiple pads across a sparse array", () => {
    Object.defineProperty(navigator, "getGamepads", {
      value: () => [
        { index: 0, id: "Pad A", buttons: [], axes: [] },
        null,
        { index: 2, id: "Pad B", buttons: [], axes: [] },
        { index: 3, id: "Pad C", buttons: [], axes: [] },
      ],
      configurable: true,
    });

    const { cleanup, getMetrics } = setupCapture({
      videoEl: makeVideo(), sendInput: vi.fn(), onCaptureChange: vi.fn(), channel: makeChannel(),
    });
    const m = getMetrics();
    expect(m.gamepadCount).toBe(m.pads.length);
    expect(m.gamepadCount).toBe(3);
    expect(m.pads.map((p) => p.index)).toEqual([0, 2, 3]);
    cleanup();
  });

  it("reports an empty pads list when navigator.getGamepads is absent", () => {
    delete (navigator as unknown as { getGamepads?: unknown }).getGamepads;

    const { cleanup, getMetrics } = setupCapture({
      videoEl: makeVideo(), sendInput: vi.fn(), onCaptureChange: vi.fn(), channel: makeChannel(),
    });
    const m = getMetrics();
    expect(m.gamepadCount).toBe(0);
    expect(m.pads).toEqual([]);
    cleanup();
  });
});

describe("CaptureMetrics — gamepad send rate", () => {
  it("counts a gamepad state-change send via manual rAF invocation", () => {
    vi.useFakeTimers({ toFake: ["performance"] });

    // Capture the rAF callback so we can drive pollGamepads manually.
    // Use an object wrapper to avoid TS control-flow narrowing of `let` to `never`.
    const rafHolder: { cb: ((t: number) => void) | null } = { cb: null };
    vi.stubGlobal("requestAnimationFrame", vi.fn((cb: (t: number) => void) => {
      rafHolder.cb = cb;
      return 1;
    }));

    Object.defineProperty(navigator, "getGamepads", {
      value: () => [{ index: 0, buttons: [{ value: 1 }], axes: [0.5] }],
      configurable: true,
    });

    const video = makeVideo();
    const send = vi.fn();
    const { cleanup, getMetrics } = setupCapture({
      videoEl: video, sendInput: send, onCaptureChange: vi.fn(), channel: makeChannel(),
    });

    // Gamepad forwarding is gated on capture — lock the pointer first.
    lockPointer(video);

    // Advance 1 s so the window denominator is 1.
    vi.advanceTimersByTime(1000);

    // First rAF tick: no prev state → sends once.
    if (rafHolder.cb) rafHolder.cb(0);
    // Second tick: state unchanged → no send.
    if (rafHolder.cb) rafHolder.cb(16);

    const m = getMetrics();
    // Exactly one send in 1 s → rate should be ≈ 1.0/s (within 0.1).
    expect(m.gamepadSendPerSec).toBeCloseTo(1.0, 1);
    expect(send).toHaveBeenCalledTimes(1);
    expect(send).toHaveBeenCalledWith(expect.objectContaining({ t: "gp", i: 0 }));
    // The no-send second tick (state unchanged) must not inflate the count.
    expect(send).not.toHaveBeenCalledTimes(2);

    cleanup();
    unlockPointer();
  });
});

describe("CaptureMetrics — bufferedAmount and backpressure", () => {
  it("reports channelBufferedAmount from the channel at snapshot time", () => {
    const ch = makeChannel(8192);
    const { cleanup, getMetrics } = setupCapture({
      videoEl: makeVideo(), sendInput: vi.fn(), onCaptureChange: vi.fn(), channel: ch,
    });
    expect(getMetrics().channelBufferedAmount).toBe(8192);
    cleanup();
  });

  it("latches backpressureDetected when bufferedAmount exceeds 16 KiB on a send", () => {
    vi.useFakeTimers({ toFake: ["performance"] });

    const video = makeVideo();
    const ch = makeChannel(32 * 1024); // > 16 KiB
    const { cleanup, getMetrics } = setupCapture({
      videoEl: video, sendInput: vi.fn(), onCaptureChange: vi.fn(), channel: ch,
    });

    lockPointer(video);
    dispatchPointerMove(1, 0);
    vi.advanceTimersByTime(1000);

    expect(getMetrics().backpressureDetected).toBe(true);
    cleanup();
    unlockPointer();
  });

  it("reports backpressureDetected=false when bufferedAmount is below threshold", () => {
    vi.useFakeTimers({ toFake: ["performance"] });

    const video = makeVideo();
    const ch = makeChannel(0);
    const { cleanup, getMetrics } = setupCapture({
      videoEl: video, sendInput: vi.fn(), onCaptureChange: vi.fn(), channel: ch,
    });

    lockPointer(video);
    dispatchPointerMove(1, 0);
    vi.advanceTimersByTime(1000);

    expect(getMetrics().backpressureDetected).toBe(false);
    cleanup();
    unlockPointer();
  });

  it("resets backpressureDetected after a clean window follows a high-pressure window", () => {
    vi.useFakeTimers({ toFake: ["performance"] });

    const video = makeVideo();
    const ch = { bufferedAmount: 32 * 1024, readyState: "open" } as unknown as RTCDataChannel;
    const { cleanup, getMetrics } = setupCapture({
      videoEl: video, sendInput: vi.fn(), onCaptureChange: vi.fn(), channel: ch,
    });

    lockPointer(video);
    dispatchPointerMove(1, 0);
    vi.advanceTimersByTime(1000);
    expect(getMetrics().backpressureDetected).toBe(true); // window 1: high

    // Drop backpressure and send another event in window 2.
    (ch as unknown as { bufferedAmount: number }).bufferedAmount = 0;
    dispatchPointerMove(1, 0);
    vi.advanceTimersByTime(1000);
    expect(getMetrics().backpressureDetected).toBe(false); // window 2: clean

    cleanup();
    unlockPointer();
  });

  it("reports backpressureDetected=false and channelBufferedAmount=0 when channel is absent", () => {
    vi.useFakeTimers({ toFake: ["performance"] });

    const video = makeVideo();
    const { cleanup, getMetrics } = setupCapture({
      videoEl: video, sendInput: vi.fn(), onCaptureChange: vi.fn(),
      // channel intentionally omitted
    });

    lockPointer(video);
    dispatchPointerMove(1, 0);
    vi.advanceTimersByTime(1000);

    const m = getMetrics();
    expect(m.backpressureDetected).toBe(false);
    expect(m.channelBufferedAmount).toBe(0);

    cleanup();
    unlockPointer();
  });
});

describe("input release — Ctrl+Alt+Shift+Z combo", () => {
  it("exits pointer lock and does NOT forward the completing 'Z' keydown", () => {
    const exitPointerLock = vi.fn();
    (document as unknown as { exitPointerLock: () => void }).exitPointerLock =
      exitPointerLock;

    const video = makeVideo();
    const send = vi.fn();
    const { cleanup } = setupCapture({
      videoEl: video, sendInput: send, onCaptureChange: vi.fn(), channel: makeChannel(),
    });

    lockPointer(video);
    dispatchKeyDown("KeyZ", { ctrlKey: true, altKey: true, shiftKey: true });

    expect(exitPointerLock).toHaveBeenCalledTimes(1);
    // KeyZ evdev code is 44 — it must never reach the host.
    expect(send).not.toHaveBeenCalledWith(
      expect.objectContaining({ t: "k", code: 44 }),
    );

    cleanup();
    unlockPointer();
    delete (document as unknown as { exitPointerLock?: () => void }).exitPointerLock;
  });

  it("integration: modifiers held + combo release + pointerlockchange flushes key-ups for the held modifiers, never forwards Z", () => {
    const exitPointerLock = vi.fn(() => {
      // Mimic the real browser: exitPointerLock() eventually fires
      // pointerlockchange with pointerLockElement cleared. The test drives
      // that transition explicitly below (jsdom doesn't do it for us).
    });
    (document as unknown as { exitPointerLock: () => void }).exitPointerLock =
      exitPointerLock;

    const video = makeVideo();
    const send = vi.fn();
    const { cleanup } = setupCapture({
      videoEl: video, sendInput: send, onCaptureChange: vi.fn(), channel: makeChannel(),
    });

    lockPointer(video);

    // Hold Ctrl, Alt, Shift down first (as a real combo press would), then the
    // completing Z.
    dispatchKeyDown("ControlLeft", { ctrlKey: true });
    dispatchKeyDown("AltLeft", { ctrlKey: true, altKey: true });
    dispatchKeyDown("ShiftLeft", { ctrlKey: true, altKey: true, shiftKey: true });
    dispatchKeyDown("KeyZ", { ctrlKey: true, altKey: true, shiftKey: true });

    expect(exitPointerLock).toHaveBeenCalledTimes(1);
    // Z (evdev 44) must never be forwarded, pressed or released.
    expect(send).not.toHaveBeenCalledWith(
      expect.objectContaining({ t: "k", code: 44 }),
    );

    send.mockClear();
    // Drive the actual unlock transition (evdev: ControlLeft=29, AltLeft=56, ShiftLeft=42).
    unlockPointer();

    expect(send).toHaveBeenCalledWith({ t: "k", code: 29, pressed: false });
    expect(send).toHaveBeenCalledWith({ t: "k", code: 56, pressed: false });
    expect(send).toHaveBeenCalledWith({ t: "k", code: 42, pressed: false });
    // Still never Z.
    expect(send).not.toHaveBeenCalledWith(
      expect.objectContaining({ t: "k", code: 44 }),
    );

    cleanup();
    delete (document as unknown as { exitPointerLock?: () => void }).exitPointerLock;
  });

  it("forwards a plain 'Z' (no modifiers) normally", () => {
    const video = makeVideo();
    const send = vi.fn();
    const { cleanup } = setupCapture({
      videoEl: video, sendInput: send, onCaptureChange: vi.fn(), channel: makeChannel(),
    });

    lockPointer(video);
    dispatchKeyDown("KeyZ");
    expect(send).toHaveBeenCalledWith({ t: "k", code: 44, pressed: true });

    cleanup();
    unlockPointer();
  });
});

describe("input release — Ctrl+Alt+Shift+Q overlay summon combo", () => {
  it("exits pointer lock, calls onSummonOverlay once, and does NOT forward the completing 'Q' keydown", () => {
    const exitPointerLock = vi.fn();
    (document as unknown as { exitPointerLock: () => void }).exitPointerLock =
      exitPointerLock;

    const video = makeVideo();
    const send = vi.fn();
    const onSummonOverlay = vi.fn();
    const { cleanup } = setupCapture({
      videoEl: video,
      sendInput: send,
      onCaptureChange: vi.fn(),
      channel: makeChannel(),
      onSummonOverlay,
    });

    lockPointer(video);
    dispatchKeyDown("KeyQ", { ctrlKey: true, altKey: true, shiftKey: true });

    expect(onSummonOverlay).toHaveBeenCalledTimes(1);
    expect(exitPointerLock).toHaveBeenCalledTimes(1);
    // KeyQ evdev code is 16 — it must never reach the host.
    expect(send).not.toHaveBeenCalledWith(
      expect.objectContaining({ t: "k", code: 16 }),
    );

    cleanup();
    unlockPointer();
    delete (document as unknown as { exitPointerLock?: () => void }).exitPointerLock;
  });

  it("still exits pointer lock when onSummonOverlay is not provided", () => {
    const exitPointerLock = vi.fn();
    (document as unknown as { exitPointerLock: () => void }).exitPointerLock =
      exitPointerLock;

    const video = makeVideo();
    const send = vi.fn();
    const { cleanup } = setupCapture({
      videoEl: video, sendInput: send, onCaptureChange: vi.fn(), channel: makeChannel(),
    });

    lockPointer(video);
    expect(() =>
      dispatchKeyDown("KeyQ", { ctrlKey: true, altKey: true, shiftKey: true }),
    ).not.toThrow();

    expect(exitPointerLock).toHaveBeenCalledTimes(1);
    expect(send).not.toHaveBeenCalledWith(
      expect.objectContaining({ t: "k", code: 16 }),
    );

    cleanup();
    unlockPointer();
    delete (document as unknown as { exitPointerLock?: () => void }).exitPointerLock;
  });

  it("forwards a plain 'Q' (no modifiers) normally", () => {
    const video = makeVideo();
    const send = vi.fn();
    const { cleanup } = setupCapture({
      videoEl: video, sendInput: send, onCaptureChange: vi.fn(), channel: makeChannel(),
    });

    lockPointer(video);
    dispatchKeyDown("KeyQ");
    expect(send).toHaveBeenCalledWith({ t: "k", code: 16, pressed: true });

    cleanup();
    unlockPointer();
  });
});

describe("input release — held-key flush on unlock", () => {
  it("sends key-up for every held key when pointer lock is released", () => {
    const video = makeVideo();
    const send = vi.fn();
    const { cleanup } = setupCapture({
      videoEl: video, sendInput: send, onCaptureChange: vi.fn(), channel: makeChannel(),
    });

    lockPointer(video);
    // KeyA=30, KeyB=48 held down (no key-up dispatched).
    dispatchKeyDown("KeyA");
    dispatchKeyDown("KeyB");
    expect(send).toHaveBeenCalledWith({ t: "k", code: 30, pressed: true });
    expect(send).toHaveBeenCalledWith({ t: "k", code: 48, pressed: true });

    send.mockClear();
    unlockPointer();

    // Each held key is released on the unlock transition.
    expect(send).toHaveBeenCalledWith({ t: "k", code: 30, pressed: false });
    expect(send).toHaveBeenCalledWith({ t: "k", code: 48, pressed: false });

    cleanup();
  });

  it("does not double-release a key that was already released before unlock", () => {
    const video = makeVideo();
    const send = vi.fn();
    const { cleanup } = setupCapture({
      videoEl: video, sendInput: send, onCaptureChange: vi.fn(), channel: makeChannel(),
    });

    lockPointer(video);
    dispatchKeyDown("KeyA");
    dispatchKeyUp("KeyA"); // removes 30 from the held set
    send.mockClear();

    unlockPointer();
    // Nothing left held → no key-up flushed for 30.
    expect(send).not.toHaveBeenCalledWith(
      expect.objectContaining({ t: "k", code: 30, pressed: false }),
    );

    cleanup();
  });
});

describe("gamepad — capture gating and reset on unlock", () => {
  function withRaf() {
    const rafHolder: { cb: ((t: number) => void) | null } = { cb: null };
    vi.stubGlobal("requestAnimationFrame", vi.fn((cb: (t: number) => void) => {
      rafHolder.cb = cb;
      return 1;
    }));
    return rafHolder;
  }

  it("does NOT forward gamepad state while pointer is unlocked", () => {
    const rafHolder = withRaf();
    Object.defineProperty(navigator, "getGamepads", {
      value: () => [{ index: 0, buttons: [{ value: 1 }], axes: [0.5] }],
      configurable: true,
    });

    const send = vi.fn();
    const { cleanup } = setupCapture({
      videoEl: makeVideo(), sendInput: send, onCaptureChange: vi.fn(), channel: makeChannel(),
    });

    // Not locked → poll must not forward the pad.
    if (rafHolder.cb) rafHolder.cb(0);
    expect(send).not.toHaveBeenCalledWith(
      expect.objectContaining({ t: "gp" }),
    );

    cleanup();
  });

  it("forwards gamepad state once captured, sends a neutral state on release, and resets so re-capture resends full state", () => {
    const rafHolder = withRaf();
    Object.defineProperty(navigator, "getGamepads", {
      value: () => [{ index: 0, buttons: [{ value: 1 }], axes: [0.5] }],
      configurable: true,
    });

    const video = makeVideo();
    const send = vi.fn();
    const { cleanup } = setupCapture({
      videoEl: video, sendInput: send, onCaptureChange: vi.fn(), channel: makeChannel(),
    });

    lockPointer(video);
    // First poll while captured → full state forwarded.
    if (rafHolder.cb) rafHolder.cb(0);
    expect(send).toHaveBeenCalledWith({ t: "gp", i: 0, buttons: [1], axes: [0.5] });

    send.mockClear();
    unlockPointer();
    // Neutral state sent for the pad that had been forwarded (same arity, zeroed).
    expect(send).toHaveBeenCalledWith({ t: "gp", i: 0, buttons: [0], axes: [0] });

    // Re-capture: gpPrev was cleared, so the next poll resends the full state.
    send.mockClear();
    lockPointer(video);
    if (rafHolder.cb) rafHolder.cb(1);
    expect(send).toHaveBeenCalledWith({ t: "gp", i: 0, buttons: [1], axes: [0.5] });

    cleanup();
    unlockPointer();
  });

  // quasar#348: an 8BitDo pad over Bluetooth reports mapping "" — buttons in
  // HID order and the d-pad as a hat on an axis. It is still forwarded, but
  // never silently: the page is told once per pad.
  it("reports a non-standard pad once, still forwarding it", () => {
    const rafHolder = withRaf();
    const standard = {
      index: 0, id: "Xbox Wireless Controller (STANDARD GAMEPAD Vendor: 045e Product: 0b13)",
      mapping: "standard", buttons: [{ value: 1 }], axes: [0, 0, 0, 0],
    };
    // Raw HID order, hat axis at index 9 (≈3.29 = centred on Chromium).
    const hid = {
      index: 1, id: "8BitDo Pro 2 (Vendor: 2dc8 Product: 6006)", mapping: "",
      buttons: [{ value: 0 }, { value: 0 }, { value: 0 }, { value: 0 }, { value: 1 }],
      axes: [0, 0, 0, 0, 0, 0, 0, 0, 0, 3.286],
    };
    const pads = [standard, hid];
    Object.defineProperty(navigator, "getGamepads", { value: () => pads, configurable: true });

    const video = makeVideo();
    const send = vi.fn();
    const onNonStandardGamepad = vi.fn();
    const { cleanup, getMetrics } = setupCapture({
      videoEl: video, sendInput: send, onCaptureChange: vi.fn(), channel: makeChannel(),
      onNonStandardGamepad,
    });

    // Not captured yet: nothing is forwarded, so nothing to warn about.
    if (rafHolder.cb) rafHolder.cb(0);
    expect(onNonStandardGamepad).not.toHaveBeenCalled();

    lockPointer(video);
    if (rafHolder.cb) rafHolder.cb(1);
    expect(onNonStandardGamepad).toHaveBeenCalledTimes(1);
    expect(onNonStandardGamepad).toHaveBeenCalledWith({
      index: 1, id: "8BitDo Pro 2 (Vendor: 2dc8 Product: 6006)", mapping: "",
    });
    expect(send).toHaveBeenCalledWith(expect.objectContaining({ t: "gp", i: 1 }));
    expect(send).toHaveBeenCalledWith(expect.objectContaining({ t: "gp", i: 0 }));

    // More input, and a release/re-capture cycle: still one notice for this pad.
    hid.buttons[0] = { value: 1 };
    if (rafHolder.cb) rafHolder.cb(2);
    unlockPointer();
    lockPointer(video);
    if (rafHolder.cb) rafHolder.cb(3);
    expect(onNonStandardGamepad).toHaveBeenCalledTimes(1);

    expect(getMetrics().pads.map((p) => p.mapping)).toEqual(["standard", ""]);

    cleanup();
    unlockPointer();
  });
});

describe("CaptureMetrics — high-rate send-rate accounting (fake-timer validation)", () => {
  // NOTE: These tests validate rate-window accounting logic only.
  // True 500/1000 Hz end-to-end testing requires a real browser with a synthetic
  // high-rate HID device injected via Playwright/CDP. That is documented in the PR
  // as a real-browser harness concern beyond jsdom unit-test scope.

  it("correctly accounts for 500 events dispatched over 1 s (simulates 500 Hz)", () => {
    vi.useFakeTimers({ toFake: ["performance"] });

    const video = makeVideo();
    const { cleanup, getMetrics } = setupCapture({
      videoEl: video, sendInput: vi.fn(), onCaptureChange: vi.fn(), channel: makeChannel(),
    });

    lockPointer(video);
    for (let i = 0; i < 500; i++) dispatchPointerMove(1, 0);
    vi.advanceTimersByTime(1000);

    // 500 sends / 1.0 s ≈ 500/s. toBeCloseTo(-1) = within factor of 10.
    expect(getMetrics().inputMsgPerSec).toBeCloseTo(500, -1);

    cleanup();
    unlockPointer();
  });

  it("correctly accounts for 1000 coalesced samples over 1 s (simulates 1000 Hz)", () => {
    vi.useFakeTimers({ toFake: ["performance"] });

    const video = makeVideo();
    const { cleanup, getMetrics } = setupCapture({
      videoEl: video, sendInput: vi.fn(), onCaptureChange: vi.fn(), channel: makeChannel(),
    });

    lockPointer(video);
    // 10 pointer-move events × 100 coalesced sub-events = 1000 sends.
    for (let i = 0; i < 10; i++) {
      dispatchPointerMove(1, 0, Array.from({ length: 100 }, () => ({ movementX: 1, movementY: 0 })));
    }
    vi.advanceTimersByTime(1000);

    const m = getMetrics();
    expect(m.coalescedSamplesPerSec).toBeCloseTo(1000, -1);
    expect(m.inputMsgPerSec).toBeCloseTo(1000, -1);

    cleanup();
    unlockPointer();
  });
});

// ─────────────────────────────────────────────────────────────────────────────
// Capture without Pointer Lock (iPadOS Safari).
//
// The regression these guard: one boolean (`pointerLocked`) gated FOUR
// modalities, and on a browser with no Pointer Lock it could never become true,
// so a connected controller was polled every frame and never forwarded a byte.
// Every test below asserts on what reaches sendInput — the DataChannel send —
// not on any UI state.
//
// jsdom has no Pointer Lock at all (`"requestPointerLock" in Element.prototype`
// is false), which is exactly the iPad shape, so these need no un-stubbing;
// the lock-capable cases define the method explicitly.
// ─────────────────────────────────────────────────────────────────────────────

/** Install / remove Element.prototype.requestPointerLock for one test. */
function setPointerLockApi(impl: (() => unknown) | null) {
  if (impl) {
    Object.defineProperty(Element.prototype, "requestPointerLock", {
      value: impl,
      configurable: true,
      writable: true,
    });
  } else {
    delete (Element.prototype as unknown as { requestPointerLock?: unknown })
      .requestPointerLock;
  }
}

afterEach(() => setPointerLockApi(null));

describe("pointerLockSupported — probes the ELEMENT method, not the document property", () => {
  it("is false when Element.prototype.requestPointerLock is absent (WebKit/iPadOS)", () => {
    setPointerLockApi(null);
    // The document property and the element method ship independently, so the
    // old `"pointerLockElement" in document` probe could answer true with no
    // lockable element anywhere — the capability report said pointer_lock:true
    // for a client that has none. Presence of the property must not change the
    // answer here.
    Object.defineProperty(document, "pointerLockElement", {
      value: null,
      configurable: true,
    });
    expect("pointerLockElement" in document).toBe(true);
    expect(pointerLockSupported()).toBe(false);
  });

  it("is true when the element method exists", () => {
    setPointerLockApi(() => undefined);
    expect(pointerLockSupported()).toBe(true);
  });
});

describe("engage() without Pointer Lock — the send gate opens anyway", () => {
  function withRaf() {
    const holder: { cb: ((t: number) => void) | null } = { cb: null };
    vi.stubGlobal("requestAnimationFrame", vi.fn((cb: (t: number) => void) => {
      holder.cb = cb;
      return 1;
    }));
    return holder;
  }

  function mountVideo(): HTMLVideoElement {
    const el = document.createElement("video");
    document.body.appendChild(el);
    return el;
  }

  it("reports mode 'fallback' and captured=true with pointerLocked=false", async () => {
    setPointerLockApi(null);
    const onCapture = vi.fn();
    const { cleanup, engage, getMetrics } = setupCapture({
      videoEl: makeVideo(),
      sendInput: vi.fn(),
      onCaptureChange: onCapture,
      channel: makeChannel(),
    });

    const result = await engage();
    expect(result.mode).toBe("fallback");
    expect(onCapture).toHaveBeenLastCalledWith({ captured: true, pointerLocked: false });
    const m = getMetrics();
    expect(m.captured).toBe(true);
    expect(m.pointerLocked).toBe(false);
    expect(m.pointerLockSupported).toBe(false);

    cleanup();
  });

  it("FORWARDS a gamepad state change — the defect: the pad was polled, never sent", async () => {
    setPointerLockApi(null);
    const rafHolder = withRaf();
    Object.defineProperty(navigator, "getGamepads", {
      value: () => [{ index: 0, buttons: [{ value: 1 }], axes: [0.5] }],
      configurable: true,
    });

    const send = vi.fn();
    const { cleanup, engage } = setupCapture({
      videoEl: makeVideo(),
      sendInput: send,
      onCaptureChange: vi.fn(),
      channel: makeChannel(),
    });

    // Before capture: polled, not sent (unchanged behaviour).
    if (rafHolder.cb) rafHolder.cb(0);
    expect(send).not.toHaveBeenCalled();

    await engage();
    if (rafHolder.cb) rafHolder.cb(1);
    expect(send).toHaveBeenCalledWith({ t: "gp", i: 0, buttons: [1], axes: [0.5] });

    cleanup();
  });

  it("FORWARDS hardware keyboard key-down and key-up", async () => {
    setPointerLockApi(null);
    const send = vi.fn();
    const { cleanup, engage } = setupCapture({
      videoEl: makeVideo(),
      sendInput: send,
      onCaptureChange: vi.fn(),
      channel: makeChannel(),
    });

    dispatchKeyDown("KeyW");
    expect(send).not.toHaveBeenCalled();

    await engage();
    dispatchKeyDown("KeyW");
    expect(send).toHaveBeenCalledWith({ t: "k", code: EVDEV.KeyW, pressed: true });
    dispatchKeyUp("KeyW");
    expect(send).toHaveBeenCalledWith({ t: "k", code: EVDEV.KeyW, pressed: false });

    cleanup();
  });

  it("does NOT forward relative mouse motion — no lock, no mouse look", async () => {
    setPointerLockApi(null);
    const send = vi.fn();
    const { cleanup, engage } = setupCapture({
      videoEl: makeVideo(),
      sendInput: send,
      onCaptureChange: vi.fn(),
      channel: makeChannel(),
    });

    await engage();
    dispatchPointerMove(25, -14);
    expect(send).not.toHaveBeenCalledWith(expect.objectContaining({ t: "mm" }));

    cleanup();
  });

  it("forwards a real mouse button aimed at the video, but not a touch-synthesized tap", async () => {
    setPointerLockApi(null);
    const video = mountVideo();
    const send = vi.fn();
    const { cleanup, engage } = setupCapture({
      videoEl: video,
      sendInput: send,
      onCaptureChange: vi.fn(),
      channel: makeChannel(),
    });
    await engage();

    // A tap: pointerdown(pointerType:"touch") then a synthesized mousedown. This
    // is also what a tap on the session-menu button produces, so forwarding it
    // would fire a shot into the game every time the user reached for the menu.
    document.dispatchEvent(new PointerEvent("pointerdown", { bubbles: true, pointerType: "touch" }));
    video.dispatchEvent(new MouseEvent("mousedown", { bubbles: true, button: 0 }));
    expect(send).not.toHaveBeenCalledWith(expect.objectContaining({ t: "mb" }));

    // A trackpad/mouse click on the picture: forwarded.
    document.dispatchEvent(new PointerEvent("pointerdown", { bubbles: true, pointerType: "mouse" }));
    video.dispatchEvent(new MouseEvent("mousedown", { bubbles: true, button: 0 }));
    expect(send).toHaveBeenCalledWith({ t: "mb", button: MB_MAP[0], pressed: true });

    // The same real click aimed at session chrome (not the video) is not the game's.
    send.mockClear();
    const chrome = document.createElement("button");
    document.body.appendChild(chrome);
    chrome.dispatchEvent(new MouseEvent("mousedown", { bubbles: true, button: 0 }));
    expect(send).not.toHaveBeenCalledWith(expect.objectContaining({ t: "mb" }));

    cleanup();
    chrome.remove();
    video.remove();
  });

  it("a button pressed on the picture is released over the HUD (#1464)", async () => {
    setPointerLockApi(null);
    const video = mountVideo();
    const hud = document.createElement("div");
    document.body.appendChild(hud);
    const send = vi.fn();
    const { cleanup, engage } = setupCapture({
      videoEl: video,
      sendInput: send,
      onCaptureChange: vi.fn(),
      channel: makeChannel(),
    });
    await engage();

    // Press in the stream: the host gets the press.
    document.dispatchEvent(new PointerEvent("pointerdown", { bubbles: true, pointerType: "mouse" }));
    video.dispatchEvent(new MouseEvent("mousedown", { bubbles: true, button: 0 }));
    expect(send).toHaveBeenCalledWith({ t: "mb", button: MB_MAP[0], pressed: true });

    // Release over the HUD overlay: the page sees the mouseup only on the HUD
    // element, so `aimedAtGame` rejects it — and the host used to keep the button
    // down until capture ended. A press this capture sent must lift anyway.
    send.mockClear();
    hud.dispatchEvent(new MouseEvent("mouseup", { bubbles: true, button: 0 }));
    expect(send.mock.calls).toEqual([[{ t: "mb", button: MB_MAP[0], pressed: false }]]);

    // A HUD-only click (no press on the picture) still sends nothing, press or
    // release: chrome clicks stay chrome's.
    hud.dispatchEvent(new MouseEvent("mousedown", { bubbles: true, button: 0 }));
    hud.dispatchEvent(new MouseEvent("mouseup", { bubbles: true, button: 0 }));
    expect(send.mock.calls).toHaveLength(1);

    cleanup();
    hud.remove();
    video.remove();
  });

  it("a held button is released when capture ends, exactly once (#1406)", async () => {
    setPointerLockApi(null);
    const video = mountVideo();
    const send = vi.fn();
    const { cleanup, engage, release } = setupCapture({
      videoEl: video,
      sendInput: send,
      onCaptureChange: vi.fn(),
      channel: makeChannel(),
    });
    await engage();

    document.dispatchEvent(new PointerEvent("pointerdown", { bubbles: true, pointerType: "mouse" }));
    video.dispatchEvent(new MouseEvent("mousedown", { bubbles: true, button: 2 }));
    send.mockClear();

    // Esc / alt-tab / the page being hidden all end capture here.
    release();
    const buttonUps = send.mock.calls.filter(([m]) => m.t === "mb" && m.pressed === false);
    expect(buttonUps).toEqual([[{ t: "mb", button: MB_MAP[2], pressed: false }]]);

    // The finger or mouse coming up afterwards is not a second release.
    document.dispatchEvent(new MouseEvent("mouseup", { bubbles: true, button: 2 }));
    expect(send.mock.calls.filter(([m]) => m.t === "mb")).toHaveLength(1);

    cleanup();
    video.remove();
  });

  it("Escape releases capture and flushes held keys + gamepads — the no-lock way out", async () => {
    setPointerLockApi(null);
    const rafHolder = withRaf();
    Object.defineProperty(navigator, "getGamepads", {
      value: () => [{ index: 0, buttons: [{ value: 1 }], axes: [0.5] }],
      configurable: true,
    });

    const send = vi.fn();
    const onCapture = vi.fn();
    const { cleanup, engage, getMetrics } = setupCapture({
      videoEl: makeVideo(),
      sendInput: send,
      onCaptureChange: onCapture,
      channel: makeChannel(),
    });

    await engage();
    dispatchKeyDown("ShiftLeft");
    if (rafHolder.cb) rafHolder.cb(0);
    send.mockClear();

    dispatchKeyDown("Escape");

    // Escape itself is never forwarded — it is our release gesture here.
    expect(send).not.toHaveBeenCalledWith({ t: "k", code: EVDEV.Escape, pressed: true });
    // Held modifier released, pad neutralized.
    expect(send).toHaveBeenCalledWith({ t: "k", code: EVDEV.ShiftLeft, pressed: false });
    expect(send).toHaveBeenCalledWith({ t: "gp", i: 0, buttons: [0], axes: [0] });
    expect(getMetrics().captured).toBe(false);
    expect(onCapture).toHaveBeenLastCalledWith({ captured: false, pointerLocked: false });

    // Released: nothing forwards any more.
    send.mockClear();
    dispatchKeyDown("KeyW");
    if (rafHolder.cb) rafHolder.cb(1);
    expect(send).not.toHaveBeenCalled();

    cleanup();
  });

  it("release() is idempotent and re-engaging works", async () => {
    setPointerLockApi(null);
    const { cleanup, engage, release, getMetrics } = setupCapture({
      videoEl: makeVideo(),
      sendInput: vi.fn(),
      onCaptureChange: vi.fn(),
      channel: makeChannel(),
    });

    release();
    expect(getMetrics().captured).toBe(false);
    await engage();
    expect(getMetrics().captured).toBe(true);
    release();
    release();
    expect(getMetrics().captured).toBe(false);
    await engage();
    expect(getMetrics().captured).toBe(true);

    cleanup();
  });

  it("the Ctrl+Alt+Shift+Q summon combo still releases and opens the overlay", async () => {
    setPointerLockApi(null);
    const send = vi.fn();
    const onSummonOverlay = vi.fn();
    const { cleanup, engage, getMetrics } = setupCapture({
      videoEl: makeVideo(),
      sendInput: send,
      onCaptureChange: vi.fn(),
      channel: makeChannel(),
      onSummonOverlay,
    });

    await engage();
    send.mockClear();
    dispatchKeyDown("KeyQ", { ctrlKey: true, altKey: true, shiftKey: true });
    expect(onSummonOverlay).toHaveBeenCalledTimes(1);
    expect(getMetrics().captured).toBe(false);
    expect(send).not.toHaveBeenCalledWith(
      expect.objectContaining({ code: EVDEV.KeyQ, pressed: true }),
    );

    cleanup();
  });
});

describe("a hidden page, and the return (#1414)", () => {
  const setHidden = (hidden: boolean) => {
    Object.defineProperty(document, "hidden", { value: hidden, configurable: true });
    document.dispatchEvent(new Event("visibilitychange"));
  };
  afterEach(() => delete (document as unknown as { hidden?: boolean }).hidden);

  it("a fallback capture is taken back when the page comes back, with no tap", async () => {
    setPointerLockApi(null);
    const send = vi.fn();
    const { cleanup, engage, getMetrics } = setupCapture({
      videoEl: makeVideo(),
      sendInput: send,
      onCaptureChange: vi.fn(),
      channel: makeChannel(),
    });
    await engage();

    setHidden(true);
    expect(getMetrics().captured).toBe(false);
    setHidden(false);
    expect(getMetrics().captured).toBe(true);
    dispatchKeyDown("KeyW");
    expect(send).toHaveBeenCalledWith({ t: "k", code: EVDEV.KeyW, pressed: true });

    cleanup();
  });

  // M1 (seat A r1): the return must not undo a release the page did not cause.
  it("a release the app makes while the page is hidden is respected on return (#1414)", async () => {
    setPointerLockApi(null);
    const send = vi.fn();
    const { cleanup, engage, release, getMetrics } = setupCapture({
      videoEl: makeVideo(),
      sendInput: send,
      onCaptureChange: vi.fn(),
      channel: makeChannel(),
    });
    await engage();

    setHidden(true);
    // SessionPage's sessionOver effect releases exactly like this, and it can
    // flip while the page is hidden (a phone whose session ended elsewhere).
    release();
    setHidden(false);
    expect(getMetrics().captured).toBe(false);
    // Nothing is forwarded into the ended session either.
    dispatchKeyDown("KeyW");
    expect(send).not.toHaveBeenCalled();

    cleanup();
  });

  // S1: pagehide follows visibilitychange(hidden) on the way to the back/forward
  // cache. The second report must not drop the flag the first one set (#1465).
  it("takes input back after hidden -> pagehide -> visible (#1465)", async () => {
    setPointerLockApi(null);
    const send = vi.fn();
    const { cleanup, engage, getMetrics } = setupCapture({
      videoEl: makeVideo(),
      sendInput: send,
      onCaptureChange: vi.fn(),
      channel: makeChannel(),
    });
    await engage();

    setHidden(true);
    window.dispatchEvent(new Event("pagehide"));
    setHidden(false);
    expect(getMetrics().captured).toBe(true);
    dispatchKeyDown("KeyW");
    expect(send).toHaveBeenCalledWith({ t: "k", code: EVDEV.KeyW, pressed: true });

    cleanup();
  });

  // #1465: a hide report after everything was released says nothing about the
  // capture that is gone, so it can neither arm nor disarm the return.
  it("a later hide report does not re-arm a release the app made (#1465)", async () => {
    setPointerLockApi(null);
    const { cleanup, engage, release, getMetrics } = setupCapture({
      videoEl: makeVideo(),
      sendInput: vi.fn(),
      onCaptureChange: vi.fn(),
      channel: makeChannel(),
    });
    await engage();

    setHidden(true);
    release();
    window.dispatchEvent(new Event("pagehide"));
    setHidden(false);
    expect(getMetrics().captured).toBe(false);

    cleanup();
  });

  it("a Pointer Lock session stays released: coming back is not a user gesture", async () => {
    const video = document.createElement("video");
    const requestPointerLock = vi.fn(() => undefined);
    const exitPointerLock = vi.fn();
    setPointerLockApi(requestPointerLock);
    Object.defineProperty(document, "exitPointerLock", { value: exitPointerLock, configurable: true });
    const { cleanup, engage, getMetrics } = setupCapture({
      videoEl: video,
      sendInput: vi.fn(),
      onCaptureChange: vi.fn(),
      channel: makeChannel(),
    });
    expect((await engage()).mode).toBe("pointer-lock");
    lockPointer(video);
    expect(getMetrics().captured).toBe(true);

    setHidden(true);
    // The lock release leaves `captured` set until pointerlockchange, which a
    // hidden page may never get — endCapture ends it on the spot.
    expect(exitPointerLock).toHaveBeenCalledTimes(1);
    expect(getMetrics().captured).toBe(false);
    setHidden(false);
    expect(getMetrics().captured).toBe(false);
    // The browser would refuse a new lock without a gesture, so none is made.
    expect(requestPointerLock).toHaveBeenCalledTimes(1);

    cleanup();
    delete (document as unknown as { exitPointerLock?: unknown }).exitPointerLock;
  });

  it("a capture the user released before hiding is not taken back", async () => {
    setPointerLockApi(null);
    const { cleanup, engage, release, getMetrics } = setupCapture({
      videoEl: makeVideo(),
      sendInput: vi.fn(),
      onCaptureChange: vi.fn(),
      channel: makeChannel(),
    });
    await engage();
    release();
    setHidden(true);
    setHidden(false);
    expect(getMetrics().captured).toBe(false);

    cleanup();
  });
});

describe("gamepad — Nintendo layout (control-api.md §Region and Input settings)", () => {
  const NIN = { match: false, sensitivity: 1, raw: false, flip: false, nintendo: true };
  const OFF = { ...NIN, nintendo: false };
  // Button i carries the value i + 1 (12 buttons, standard layout) so every swap is visible.
  const standardPad = (over: object = {}) => ({
    index: 0, mapping: "standard", axes: [0.25, -0.5],
    buttons: Array.from({ length: 12 }, (_, i) => ({ value: i + 1 })), ...over,
  });
  const SENT = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];
  const SWAPPED = [2, 1, 4, 3, 5, 6, 7, 8, 9, 10, 11, 12];

  function open(pad: object, mouse?: typeof NIN) {
    let poll: ((t: number) => void) | null = null;
    vi.stubGlobal("requestAnimationFrame", vi.fn((cb: (t: number) => void) => ((poll = cb), 1)));
    Object.defineProperty(navigator, "getGamepads", { value: () => [pad], configurable: true });
    const video = makeVideo();
    const send = vi.fn();
    const cap = setupCapture({ videoEl: video, sendInput: send, onCaptureChange: vi.fn(), channel: makeChannel(), mouse });
    lockPointer(video);
    return { cap, send, poll: (t = 0) => poll?.(t) };
  }
  afterEach(() => {
    vi.unstubAllGlobals();
    unlockPointer();
  });

  it("off, and the default: the buttons go out in the pad's own order", () => {
    for (const mouse of [OFF, undefined]) {
      const { cap, send, poll } = open(standardPad(), mouse);
      poll();
      expect(send).toHaveBeenCalledWith({ t: "gp", i: 0, buttons: SENT, axes: [0.25, -0.5] });
      cap.cleanup();
    }
  });

  it("on: A swaps with B and X with Y, nothing else moves", () => {
    const { cap, send, poll } = open(standardPad(), NIN);
    poll();
    expect(send).toHaveBeenCalledWith({ t: "gp", i: 0, buttons: SWAPPED, axes: [0.25, -0.5] });
    cap.cleanup();
  });

  it("on: a pad that is not the standard layout is forwarded as it is", () => {
    const { cap, send, poll } = open(standardPad({ mapping: "" }), NIN);
    poll();
    expect(send).toHaveBeenCalledWith(expect.objectContaining({ t: "gp", buttons: SENT }));
    cap.cleanup();
  });

  it("on: a pad with fewer than four buttons is left alone", () => {
    const { cap, send, poll } = open(standardPad({ buttons: [{ value: 1 }, { value: 1 }] }), NIN);
    poll();
    expect(send).toHaveBeenCalledWith(expect.objectContaining({ t: "gp", buttons: [1, 1] }));
    cap.cleanup();
  });

  describe("a pad the remap table knows (gamepadRemap.ts)", () => {
    // Synthetic capture: raw b1 is the bottom button, b0 the right one, b4 left, b3 top; hat on axis 5 of 6.
    const ID = "8BitDo Pro 2 (Vendor: 2dc8 Product: 6006)";
    const ENTRY: PadEntry = {
      vid: "2dc8", pid: "6006", platform: "win", browser: "chrome", source: "synthetic test capture",
      buttons: 13, axes: 6, hatAxis: 5,
      map: "a:b1,b:b0,x:b4,y:b3,leftshoulder:b6,dpup:h0.1,dpright:h0.2,dpdown:h0.4,dpleft:h0.8,leftx:a0,lefty:a1,rightx:a3,righty:a4",
    };
    const rawPad = (pressed: number[], over: object = {}) => ({
      index: 0, id: ID, mapping: "",
      buttons: Array.from({ length: 13 }, (_, i) => ({ value: pressed.includes(i) ? 1 : 0 })),
      axes: [0, 0, 0, 0, 0, 3.286], ...over,
    });
    const WIN_CHROME_UA = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0.0.0 Safari/537.36";
    const setEnv = (platform: string, userAgent = WIN_CHROME_UA) => {
      Object.defineProperty(navigator, "platform", { value: platform, configurable: true });
      Object.defineProperty(navigator, "userAgent", { value: userAgent, configurable: true });
    };
    const sentButtons = (send: ReturnType<typeof vi.fn>) => send.mock.calls.at(-1)![0].buttons as number[];
    const down = (b: number[]) => b.flatMap((v, i) => (v ? [i] : []));
    const openWith = (pad: object, mouse?: typeof NIN, onNonStandardGamepad = vi.fn()) => {
      let poll: ((t: number) => void) | null = null;
      vi.stubGlobal("requestAnimationFrame", vi.fn((cb: (t: number) => void) => ((poll = cb), 1)));
      Object.defineProperty(navigator, "getGamepads", { value: () => [pad], configurable: true });
      const video = makeVideo();
      const send = vi.fn();
      const cap = setupCapture({ videoEl: video, sendInput: send, onCaptureChange: vi.fn(), channel: makeChannel(), mouse, onNonStandardGamepad });
      lockPointer(video);
      return { cap, send, poll: () => poll!(0), onNonStandardGamepad };
    };

    beforeEach(() => {
      PADS.push(ENTRY);
      setEnv("Win32");
    });
    afterEach(() => {
      PADS.splice(PADS.indexOf(ENTRY), 1);
      delete (navigator as unknown as { platform?: string }).platform;
      delete (navigator as unknown as { userAgent?: string }).userAgent;
    });

    it("is forwarded in the standard layout, with no notice", () => {
      const { cap, send, poll, onNonStandardGamepad } = openWith(rawPad([1, 6]));
      poll();
      expect(send).toHaveBeenCalledWith({ t: "gp", i: 0, buttons: expect.any(Array), axes: [0, 0, 0, 0] });
      expect(down(sentButtons(send))).toEqual([0, 4]); // raw b1 → A, raw b6 → LB
      expect(onNonStandardGamepad).not.toHaveBeenCalled();
      expect(cap.getMetrics().pads).toEqual([{ index: 0, id: ID, mapping: "", remapped: true }]);
      expect(isStandardMapping(cap.getMetrics().pads[0])).toBe(true);
      cap.cleanup();
    });

    // #348's report: this raw order (A 0, B 1, X 3, Y 4, LB 6, RB 7, LT 8, RT 9, Select 10), hat on axes.
    // The report gives no product id or counts, so this proves the mechanism and is NOT an entry to ship.
    // [physical control, raw button, W3C index it must reach]
    const REPORTED = [
      ["A", 0, 0], ["B", 1, 1], ["X", 3, 2], ["Y", 4, 3], ["LB", 6, 4],
      ["RB", 7, 5], ["LT", 8, 6], ["RT", 9, 7], ["Select", 10, 8],
    ] as const;
    const REPORTED_DPAD = [["up", 7, -1, 12], ["down", 7, 1, 13], ["left", 6, -1, 14], ["right", 6, 1, 15]] as const;
    const reportedPad = () => ({
      index: 0, id: "Reported pad (Vendor: 2dc8 Product: ffff)", mapping: "",
      buttons: Array.from({ length: 15 }, () => ({ value: 0 })), axes: Array<number>(8).fill(0),
    });

    it("#348's reported raw layout with no entry: scrambled exactly as reported, and the user is told", () => {
      setEnv("Linux x86_64");
      const pad = reportedPad();
      const { cap, send, poll, onNonStandardGamepad } = openWith(pad);
      const press = (raw: number) => {
        pad.buttons = pad.buttons.map((_, i) => ({ value: i === raw ? 1 : 0 }));
        poll();
        return down(sentButtons(send));
      };
      expect(press(4)).toEqual([4]); // Y arrives as LB
      expect(press(6)).toEqual([6]); // LB arrives as LT
      expect(press(8)).toEqual([8]); // LT arrives as Back
      press(-1);
      pad.axes[7] = -1; // d-pad up presses no button
      poll();
      expect(down(sentButtons(send))).toEqual([]);
      expect(onNonStandardGamepad).toHaveBeenCalledTimes(1);
      cap.cleanup();
    });

    it("#348's reported raw layout with an entry: every reported control reaches its W3C index", () => {
      setEnv("Linux x86_64");
      const entry: PadEntry = {
        vid: "2dc8", pid: "ffff", platform: "linux", browser: "chrome", source: "synthetic, from the report in #348",
        buttons: 15, axes: 8, dpadAxes: { x: 6, y: 7 },
        map: "a:b0,b:b1,x:b3,y:b4,leftshoulder:b6,rightshoulder:b7,lefttrigger:b8,righttrigger:b9,back:b10,leftx:a0,lefty:a1",
      };
      PADS.push(entry);
      try {
        const pad = reportedPad();
        const { cap, send, poll, onNonStandardGamepad } = openWith(pad);
        for (const [name, raw, w3c] of REPORTED) {
          pad.buttons = pad.buttons.map((_, i) => ({ value: i === raw ? 1 : 0 }));
          poll();
          expect(down(sentButtons(send)), name).toEqual([w3c]);
        }
        pad.buttons = pad.buttons.map(() => ({ value: 0 }));
        for (const [name, axis, value, w3c] of REPORTED_DPAD) {
          pad.axes = pad.axes.map((_, i) => (i === axis ? value : 0));
          poll();
          expect(down(sentButtons(send)), name).toEqual([w3c]);
        }
        expect(onNonStandardGamepad).not.toHaveBeenCalled();
        cap.cleanup();
      } finally {
        PADS.splice(PADS.indexOf(entry), 1);
      }
    });

    it("the Nintendo swap applies after the remap", () => {
      const { cap, send, poll } = openWith(rawPad([1, 4]), NIN);
      poll();
      expect(down(sentButtons(send))).toEqual([1, 3]); // bottom → B, left → Y
      cap.cleanup();
    });

    it("another platform is not remapped: raw out, notice fires, pane marks it", () => {
      for (const platform of ["Linux x86_64", "MacIntel"]) {
        setEnv(platform);
        const { cap, send, poll, onNonStandardGamepad } = openWith(rawPad([1]));
        poll();
        expect(down(sentButtons(send))).toEqual([1]); // untouched
        expect(onNonStandardGamepad).toHaveBeenCalledTimes(1);
        expect(isStandardMapping(cap.getMetrics().pads[0])).toBe(false);
        cap.cleanup();
        unlockPointer();
      }
    });

    it("another browser family is not remapped", () => {
      setEnv("Win32", "Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:130.0) Gecko/20100101 Firefox/130.0");
      const { cap, send, poll, onNonStandardGamepad } = openWith(rawPad([1]));
      poll();
      expect(down(sentButtons(send))).toEqual([1]);
      expect(onNonStandardGamepad).toHaveBeenCalledTimes(1);
      cap.cleanup();
    });

    it("different array lengths than the capture: not remapped, notice still fires", () => {
      const { cap, send, poll, onNonStandardGamepad } = openWith(rawPad([1], { axes: [0, 0, 0, 0] }));
      poll();
      expect(down(sentButtons(send))).toEqual([1]); // raw, untouched
      expect(onNonStandardGamepad).toHaveBeenCalledTimes(1);
      expect(isStandardMapping(cap.getMetrics().pads[0])).toBe(false);
      cap.cleanup();
    });

    it("a pad the browser maps as standard is never remapped, even when id and counts match an entry", () => {
      const { cap, send, poll, onNonStandardGamepad } = openWith(rawPad([1, 6], { mapping: "standard" }));
      poll();
      expect(sentButtons(send)).toEqual(Array.from({ length: 13 }, (_, i) => ([1, 6].includes(i) ? 1 : 0))); // raw, 13 long
      expect(onNonStandardGamepad).not.toHaveBeenCalled();
      expect(cap.getMetrics().pads).toEqual([{ index: 0, id: ID, mapping: "standard" }]);
      cap.cleanup();
    });

    it("a pad whose array lengths change between frames is resent even if every value matches", () => {
      const pad = rawPad([]);
      const { cap, send, poll } = openWith(pad);
      poll();
      pad.axes = pad.axes.slice(0, 5);
      poll();
      expect(send).toHaveBeenCalledTimes(2);
      cap.cleanup();
    });

    it("a hat reading on the wrong axis does not press the d-pad", () => {
      const { cap, send, poll } = openWith(rawPad([], { axes: [0.05, 0, 0, 0, -1, 3.286] }));
      poll();
      expect(down(sentButtons(send))).toEqual([]);
      cap.cleanup();
    });
  });

  it("setMouse changes the layout of a running capture and the changed state goes out", () => {
    const { cap, send, poll } = open(standardPad(), OFF);
    poll();
    send.mockClear();
    poll(1);
    expect(send).not.toHaveBeenCalled(); // unchanged state, nothing sent
    cap.setMouse(NIN);
    poll(2);
    expect(send).toHaveBeenCalledWith({ t: "gp", i: 0, buttons: SWAPPED, axes: [0.25, -0.5] });
    send.mockClear();
    cap.setMouse(OFF);
    poll(3);
    expect(send).toHaveBeenCalledWith({ t: "gp", i: 0, buttons: SENT, axes: [0.25, -0.5] });
    cap.cleanup();
  });
});

describe("engage() with Raw mouse input (control-api.md §Region and Input settings)", () => {
  const RAW = { match: false, sensitivity: 1, raw: true, flip: false, nintendo: false };
  const open = (mouse = RAW) =>
    setupCapture({
      videoEl: document.createElement("video"),
      sendInput: vi.fn(),
      onCaptureChange: vi.fn(),
      channel: makeChannel(),
      mouse,
    });
  const notSupported = () => new DOMException("not supported", "NotSupportedError");

  it("on: asks for unadjustedMovement and reports a plain pointer-lock", async () => {
    const lock = vi.fn((_o?: unknown) => Promise.resolve());
    setPointerLockApi(lock);
    const { cleanup, engage } = open();
    expect(await engage()).toEqual({ mode: "pointer-lock" });
    expect(lock).toHaveBeenCalledTimes(1);
    expect(lock).toHaveBeenCalledWith({ unadjustedMovement: true });
    cleanup();
  });

  it("off: the request carries no options at all, as before", async () => {
    const lock = vi.fn((_o?: unknown) => Promise.resolve());
    setPointerLockApi(lock);
    const { cleanup, engage } = open({ ...RAW, raw: false, flip: false, nintendo: false });
    expect(await engage()).toEqual({ mode: "pointer-lock" });
    expect(lock.mock.calls).toEqual([[]]);
    cleanup();
  });

  it("NotSupportedError: one plain request, a lock, and rawUnavailable", async () => {
    const lock = vi.fn((o?: unknown) => (o ? Promise.reject(notSupported()) : Promise.resolve()));
    setPointerLockApi(lock);
    const { cleanup, engage } = open();
    expect(await engage()).toEqual({ mode: "pointer-lock", rawUnavailable: true });
    expect(lock.mock.calls).toEqual([[{ unadjustedMovement: true }], []]);
    cleanup();
  });

  it("NotSupportedError, then a refused plain lock: failed, and no third request", async () => {
    const lock = vi.fn((o?: unknown) => Promise.reject(o ? notSupported() : new Error("locked out")));
    setPointerLockApi(lock);
    const { cleanup, engage, getMetrics } = open();
    const result = await engage();
    expect(result.mode).toBe("failed");
    expect(lock).toHaveBeenCalledTimes(2);
    expect(getMetrics().captured).toBe(false);
    cleanup();
  });

  it("any other refusal of the raw request is a real failure, not retried", async () => {
    const lock = vi.fn(() => Promise.reject(new Error("locked out")));
    setPointerLockApi(lock);
    const { cleanup, engage } = open();
    expect((await engage()).mode).toBe("failed");
    expect(lock).toHaveBeenCalledTimes(1);
    cleanup();
  });

  it("a requestPointerLock that returns no promise ignored the option: rawUnavailable", async () => {
    const lock = vi.fn(() => undefined);
    setPointerLockApi(lock);
    const { cleanup, engage } = open();
    expect(await engage()).toEqual({ mode: "pointer-lock", rawUnavailable: true });
    expect(lock).toHaveBeenCalledTimes(1);
    cleanup();
  });

  it("a second engage while one is pending asks the browser for nothing and shares its result", async () => {
    let refuse: (e: unknown) => void = () => {};
    const lock = vi.fn((o?: unknown) => (o ? new Promise<void>((_, rej) => (refuse = rej)) : Promise.resolve()));
    setPointerLockApi(lock);
    const { cleanup, engage } = open();
    const first = engage();
    const second = engage(); // a double tap before the raw request has settled
    expect(lock.mock.calls).toEqual([[{ unadjustedMovement: true }]]);
    refuse(notSupported());
    expect(await first).toEqual({ mode: "pointer-lock", rawUnavailable: true });
    expect(await second).toEqual({ mode: "pointer-lock", rawUnavailable: true });
    expect(lock.mock.calls).toEqual([[{ unadjustedMovement: true }], []]);
    cleanup();
  });

  it("raw on: a release between two engages lifts the guard, and raw off never had one", async () => {
    const lock = vi.fn((_o?: unknown) => new Promise<void>(() => {}));
    setPointerLockApi(lock);
    const raw = open();
    void raw.engage();
    raw.release();
    void raw.engage();
    expect(lock).toHaveBeenCalledTimes(2);
    raw.cleanup();
    lock.mockClear();
    const plain = open({ ...RAW, raw: false });
    void plain.engage();
    void plain.engage();
    expect(lock).toHaveBeenCalledTimes(2);
    plain.cleanup();
  });

  it("an engage after the pending one has settled starts a new request", async () => {
    const lock = vi.fn((_o?: unknown) => Promise.reject(new Error("locked out")));
    setPointerLockApi(lock);
    const { cleanup, engage } = open();
    expect((await engage()).mode).toBe("failed");
    expect((await engage()).mode).toBe("failed");
    expect(lock).toHaveBeenCalledTimes(2);
    cleanup();
  });

  it("setMouse turns it on for the next engage", async () => {
    const lock = vi.fn((_o?: unknown) => Promise.resolve());
    setPointerLockApi(lock);
    const { cleanup, engage, release, setMouse } = open({ ...RAW, raw: false, flip: false, nintendo: false });
    setMouse(RAW);
    await engage();
    expect(lock).toHaveBeenCalledWith({ unadjustedMovement: true });
    release();
    cleanup();
  });
});

describe("rawMouseSupported", () => {
  const ua = (v: string) => vi.spyOn(navigator, "userAgent", "get").mockReturnValue(v);
  afterEach(() => vi.restoreAllMocks());
  it("needs Pointer Lock and a Chromium browser", () => {
    setPointerLockApi(() => undefined);
    ua("Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/141.0.0.0 Safari/537.36 Edg/141.0.0.0");
    expect(rawMouseSupported()).toBe(true);
    ua("Mozilla/5.0 (X11; Linux x86_64; rv:140.0) Gecko/20100101 Firefox/140.0");
    expect(rawMouseSupported()).toBe(false);
    ua("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Safari/605.1.15");
    expect(rawMouseSupported()).toBe(false);
    ua("Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/141.0.0.0 Safari/537.36");
    setPointerLockApi(null);
    expect(rawMouseSupported()).toBe(false);
  });
});

describe("engage() WITH Pointer Lock — desktop path is unchanged", () => {
  it("requests the lock on the video element and reports mode 'pointer-lock'", async () => {
    const requestPointerLock = vi.fn(() => undefined);
    setPointerLockApi(requestPointerLock);
    const video = document.createElement("video");
    const { cleanup, engage } = setupCapture({
      videoEl: video,
      sendInput: vi.fn(),
      onCaptureChange: vi.fn(),
      channel: makeChannel(),
    });

    const result = await engage();
    expect(requestPointerLock).toHaveBeenCalledTimes(1);
    expect(result.mode).toBe("pointer-lock");
    cleanup();
  });

  it("awaits a Promise-returning requestPointerLock (Chrome ≥113)", async () => {
    setPointerLockApi(() => Promise.resolve());
    const { cleanup, engage } = setupCapture({
      videoEl: document.createElement("video"),
      sendInput: vi.fn(),
      onCaptureChange: vi.fn(),
      channel: makeChannel(),
    });
    expect((await engage()).mode).toBe("pointer-lock");
    cleanup();
  });

  it("a REJECTED lock reports 'failed' and engages nothing — no silent degrade", async () => {
    setPointerLockApi(() => Promise.reject(new Error("locked out")));
    const send = vi.fn();
    const { cleanup, engage, getMetrics } = setupCapture({
      videoEl: document.createElement("video"),
      sendInput: send,
      onCaptureChange: vi.fn(),
      channel: makeChannel(),
    });

    const result = await engage();
    expect(result.mode).toBe("failed");
    expect(result.error).toBeInstanceOf(Error);
    expect(getMetrics().captured).toBe(false);
    dispatchKeyDown("KeyW");
    expect(send).not.toHaveBeenCalled();
    cleanup();
  });

  it("a SYNCHRONOUSLY THROWING lock reports 'failed' rather than escaping the caller", async () => {
    setPointerLockApi(() => {
      throw new TypeError("requestPointerLock is not a function");
    });
    const { cleanup, engage, getMetrics } = setupCapture({
      videoEl: document.createElement("video"),
      sendInput: vi.fn(),
      onCaptureChange: vi.fn(),
      channel: makeChannel(),
    });
    const result = await engage();
    expect(result.mode).toBe("failed");
    expect(getMetrics().captured).toBe(false);
    cleanup();
  });

  it("release() goes through exitPointerLock so browser and module state cannot diverge", async () => {
    const video = document.createElement("video");
    setPointerLockApi(() => undefined);
    const exitPointerLock = vi.fn();
    Object.defineProperty(document, "exitPointerLock", {
      value: exitPointerLock,
      configurable: true,
    });
    const { cleanup, release } = setupCapture({
      videoEl: video,
      sendInput: vi.fn(),
      onCaptureChange: vi.fn(),
      channel: makeChannel(),
    });

    lockPointer(video);
    release();
    expect(exitPointerLock).toHaveBeenCalledTimes(1);
    unlockPointer();
    cleanup();
  });

  it("Escape is NOT intercepted while pointer-locked — the browser (or Keyboard Lock) owns it", () => {
    const video = document.createElement("video");
    setPointerLockApi(() => undefined);
    const send = vi.fn();
    const { cleanup } = setupCapture({
      videoEl: video,
      sendInput: send,
      onCaptureChange: vi.fn(),
      channel: makeChannel(),
    });

    lockPointer(video);
    dispatchKeyDown("Escape");
    // Forwarded to the host as a normal key, exactly as before this change.
    expect(send).toHaveBeenCalledWith({ t: "k", code: EVDEV.Escape, pressed: true });

    cleanup();
    unlockPointer();
  });

  it("a pointerlockchange for ANOTHER element cannot drop a fallback-mode capture", async () => {
    setPointerLockApi(null);
    const video = document.createElement("video");
    const { cleanup, engage, getMetrics } = setupCapture({
      videoEl: video,
      sendInput: vi.fn(),
      onCaptureChange: vi.fn(),
      channel: makeChannel(),
    });

    await engage();
    Object.defineProperty(document, "pointerLockElement", {
      value: document.createElement("div"),
      configurable: true,
    });
    document.dispatchEvent(new Event("pointerlockchange"));
    expect(getMetrics().captured).toBe(true);

    cleanup();
  });
});

describe("Pointer Lock grants follow the latest intent, not the request that made them (#524)", () => {
  type Pending = { grant: () => void; reject: (e: unknown) => void };

  function setup() {
    const pending: Pending[] = [];
    setPointerLockApi(
      () =>
        new Promise<void>((grant, reject) => {
          pending.push({ grant, reject });
        }),
    );
    const exitPointerLock = vi.fn(() => unlockPointer());
    Object.defineProperty(document, "exitPointerLock", { value: exitPointerLock, configurable: true });
    const video = document.createElement("video");
    const onCaptureChange = vi.fn();
    const cap = setupCapture({ videoEl: video, sendInput: () => {}, onCaptureChange, channel: makeChannel() });
    const tabReachesBrowser = () => {
      const down = new KeyboardEvent("keydown", { code: "Tab", cancelable: true });
      document.dispatchEvent(down);
      return !down.defaultPrevented;
    };
    return { pending, exitPointerLock, video, onCaptureChange, tabReachesBrowser, ...cap };
  }

  afterEach(() => {
    delete (document as unknown as { exitPointerLock?: unknown }).exitPointerLock;
    unlockPointer();
  });

  it("hands back a grant that lands after release()", async () => {
    const t = setup();
    const engaging = t.engage();
    t.release();
    lockPointer(t.video);
    t.pending[0]!.grant();
    await engaging;

    expect(t.exitPointerLock).toHaveBeenCalledTimes(1);
    expect(t.onCaptureChange).not.toHaveBeenCalledWith({ captured: true, pointerLocked: true });
    expect(t.tabReachesBrowser()).toBe(true);
    t.cleanup();
  });

  it("request A, release, request B, A rejects, release: B's grant is handed back", async () => {
    const t = setup();
    const a = t.engage();
    t.release();
    const b = t.engage();
    t.pending[0]!.reject(new Error("superseded"));
    await expect(a).resolves.toMatchObject({ mode: "failed" });
    t.release();
    lockPointer(t.video);
    t.pending[1]!.grant();
    await b;

    expect(t.exitPointerLock).toHaveBeenCalledTimes(1);
    expect(t.tabReachesBrowser()).toBe(true);
    expect(t.getMetrics().captured).toBe(false);
    t.cleanup();
  });

  it("two pending grants, then release: both are handed back", async () => {
    const t = setup();
    const a = t.engage();
    const b = t.engage();
    t.release();
    lockPointer(t.video);
    t.pending[0]!.grant();
    unlockPointer();
    lockPointer(t.video);
    t.pending[1]!.grant();
    await Promise.all([a, b]);

    expect(t.exitPointerLock).toHaveBeenCalledTimes(2);
    expect(t.tabReachesBrowser()).toBe(true);
    t.cleanup();
  });

  it("release, engage again, then the old grant lands: capture is wanted, so it captures", async () => {
    const t = setup();
    const a = t.engage();
    t.release();
    const b = t.engage();
    lockPointer(t.video);
    t.pending[0]!.grant();
    await a;

    expect(t.exitPointerLock).not.toHaveBeenCalled();
    expect(t.onCaptureChange).toHaveBeenLastCalledWith({ captured: true, pointerLocked: true });
    expect(t.tabReachesBrowser()).toBe(false);
    t.pending[1]!.grant();
    await b;
    t.cleanup();
  });

  it("another element taking Pointer Lock changes nothing", () => {
    const t = setup();
    Object.defineProperty(document, "pointerLockElement", {
      value: document.createElement("canvas"),
      configurable: true,
    });
    document.dispatchEvent(new Event("pointerlockchange"));
    expect(t.exitPointerLock).not.toHaveBeenCalled();
    expect(t.getMetrics().captured).toBe(false);
    t.cleanup();
  });
});

describe("a Pointer Lock grant that lands after cleanup() (#527)", () => {
  type Pending = { grant: () => void; reject: (e: unknown) => void };

  function setup() {
    const pending: Pending[] = [];
    setPointerLockApi(
      () =>
        new Promise<void>((grant, reject) => {
          pending.push({ grant, reject });
        }),
    );
    const exitPointerLock = vi.fn(() => unlockPointer());
    Object.defineProperty(document, "exitPointerLock", { value: exitPointerLock, configurable: true });
    const video = document.createElement("video");
    const capture = () => {
      const onCaptureChange = vi.fn();
      const cap = setupCapture({ videoEl: video, sendInput: () => {}, onCaptureChange, channel: makeChannel() });
      return { onCaptureChange, ...cap };
    };
    return { pending, exitPointerLock, video, capture };
  }

  afterEach(() => {
    delete (document as unknown as { exitPointerLock?: unknown }).exitPointerLock;
    unlockPointer();
    vi.restoreAllMocks();
  });

  it("hands the grant straight back and captures nothing", async () => {
    const t = setup();
    const added = vi.spyOn(document, "addEventListener");
    const removed = vi.spyOn(document, "removeEventListener");
    const a = t.capture();
    const engaging = a.engage();
    a.cleanup();
    lockPointer(t.video);
    t.pending[0]!.grant();
    await engaging;

    expect(t.exitPointerLock).toHaveBeenCalledTimes(1);
    expect(a.onCaptureChange).not.toHaveBeenCalledWith({ captured: true, pointerLocked: true });
    expect(a.getMetrics().captured).toBe(false);
    // Nothing is left behind: every listener the capture added came off.
    expect(added.mock.calls.map(([type]) => type).sort()).toEqual(
      removed.mock.calls.map(([type]) => type).sort(),
    );
  });

  it("leaves nothing to undo when the request is rejected", async () => {
    const t = setup();
    const a = t.capture();
    const engaging = a.engage();
    a.cleanup();
    t.pending[0]!.reject(new Error("refused"));

    await expect(engaging).resolves.toMatchObject({ mode: "failed" });
    expect(t.exitPointerLock).not.toHaveBeenCalled();
  });

  it("keeps the lock a replacement capture obtained after its own engage", async () => {
    const t = setup();
    const a = t.capture();
    const first = a.engage();
    a.cleanup();
    const b = t.capture(); // transport replacement: a new capture on the same element
    const second = b.engage();
    lockPointer(t.video);
    t.pending[0]!.grant();
    t.pending[1]!.grant();
    await Promise.all([first, second]);

    expect(t.exitPointerLock).not.toHaveBeenCalled();
    expect(b.getMetrics().captured).toBe(true);
    b.cleanup();
  });

  it("hands the grant back once the replacement capture is gone too", async () => {
    const t = setup();
    const a = t.capture();
    const engaging = a.engage();
    a.cleanup();
    t.capture().cleanup();
    lockPointer(t.video);
    t.pending[0]!.grant();
    await engaging;

    expect(t.exitPointerLock).toHaveBeenCalledTimes(1);
  });

  it("cleanup of the older capture after the newer one is set up does not hand off", async () => {
    const t = setup();
    const a = t.capture();
    const first = a.engage();
    const b = t.capture();
    const second = b.engage();
    a.cleanup();
    lockPointer(t.video);
    t.pending[0]!.grant();
    t.pending[1]!.grant();
    await Promise.all([first, second]);

    expect(t.exitPointerLock).not.toHaveBeenCalled();
    expect(b.getMetrics().captured).toBe(true);
    b.cleanup();
  });

  it("an older capture's cleanup does not take the lock a newer capture holds", async () => {
    const t = setup();
    const a = t.capture();
    const b = t.capture();
    const engaging = b.engage();
    lockPointer(t.video);
    t.pending[0]!.grant();
    await engaging;
    expect(b.getMetrics().captured).toBe(true);

    a.cleanup();

    expect(t.exitPointerLock).not.toHaveBeenCalled();
    expect(b.getMetrics().captured).toBe(true);
    b.cleanup();
    expect(t.exitPointerLock).toHaveBeenCalledTimes(1);
  });

  it("release() exits a lock it inherited from an older capture", async () => {
    const t = setup();
    const a = t.capture();
    const engaging = a.engage();
    lockPointer(t.video);
    t.pending[0]!.grant();
    await engaging;
    const b = t.capture(); // never engaged: mode "none"
    a.cleanup();
    expect(t.exitPointerLock).not.toHaveBeenCalled();

    b.release();

    expect(t.exitPointerLock).toHaveBeenCalledTimes(1);
    b.cleanup();
  });
});

describe("Firefox send-Esc combo, Ctrl+Alt+Shift+E (#647)", () => {
  const FIREFOX = "Mozilla/5.0 (X11; Linux x86_64; rv:142.0) Gecko/20100101 Firefox/142.0";
  const CHROME = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/141.0.0.0 Safari/537.36";

  function captured(ua: string) {
    vi.spyOn(navigator, "userAgent", "get").mockReturnValue(ua);
    const video = makeVideo();
    const send = vi.fn();
    const cap = setupCapture({ videoEl: video, sendInput: send, onCaptureChange: vi.fn(), channel: makeChannel() });
    lockPointer(video);
    return { send, video, cleanup: () => { cap.cleanup(); unlockPointer(); } };
  }

  it("on Firefox: lifts the held modifiers, holds Esc until the E comes up, never forwards E", () => {
    const { send, cleanup } = captured(FIREFOX);
    dispatchKeyDown("ControlLeft", { ctrlKey: true });
    dispatchKeyDown("AltLeft", { ctrlKey: true, altKey: true });
    dispatchKeyDown("ShiftLeft", { ctrlKey: true, altKey: true, shiftKey: true });
    send.mockClear();
    dispatchKeyDown("KeyE", { ctrlKey: true, altKey: true, shiftKey: true });
    // evdev: ControlLeft=29, AltLeft=56, ShiftLeft=42, Escape=1, KeyE=18.
    expect(send.mock.calls.map((c) => c[0])).toEqual([
      { t: "k", code: 29, pressed: false },
      { t: "k", code: 56, pressed: false },
      { t: "k", code: 42, pressed: false },
      { t: "k", code: 1, pressed: true },
    ]);
    send.mockClear();
    dispatchKeyUp("KeyE");
    expect(send.mock.calls.map((c) => c[0])).toEqual([{ t: "k", code: 1, pressed: false }]);
    expect(send).not.toHaveBeenCalledWith(expect.objectContaining({ code: 18 }));
    cleanup();
  });

  it("on Chrome: the chord is ordinary keys (Esc already reaches the game there)", () => {
    const { send, cleanup } = captured(CHROME);
    dispatchKeyDown("KeyE", { ctrlKey: true, altKey: true, shiftKey: true });
    expect(send).toHaveBeenCalledWith({ t: "k", code: 18, pressed: true });
    expect(send).not.toHaveBeenCalledWith(expect.objectContaining({ code: 1 }));
    cleanup();
  });

  it("a plain E on Firefox is just an E", () => {
    const { send, cleanup } = captured(FIREFOX);
    dispatchKeyDown("KeyE");
    dispatchKeyUp("KeyE");
    expect(send.mock.calls.map((c) => c[0])).toEqual([
      { t: "k", code: 18, pressed: true },
      { t: "k", code: 18, pressed: false },
    ]);
    cleanup();
  });
});

describe("a page hide and the lock's own change release once (#1406)", () => {
  it("visibilitychange then pointerlockchange sends one key-up and one button-up", async () => {
    const video = document.createElement("video");
    document.body.appendChild(video);
    const requestPointerLock = vi.fn(() => undefined);
    const exitPointerLock = vi.fn();
    setPointerLockApi(requestPointerLock);
    Object.defineProperty(document, "exitPointerLock", { value: exitPointerLock, configurable: true });
    const send = vi.fn();
    const { cleanup, engage } = setupCapture({
      videoEl: video,
      sendInput: send,
      onCaptureChange: vi.fn(),
      channel: makeChannel(),
    });
    expect((await engage()).mode).toBe("pointer-lock");
    lockPointer(video);

    dispatchKeyDown("KeyW");
    video.dispatchEvent(new MouseEvent("mousedown", { bubbles: true, button: 0 }));
    send.mockClear();

    // The hide releases through exitPointerLock; its pointerlockchange arrives
    // afterwards and must not release everything a second time.
    Object.defineProperty(document, "hidden", { value: true, configurable: true });
    document.dispatchEvent(new Event("visibilitychange"));
    expect(exitPointerLock).toHaveBeenCalledTimes(1);
    unlockPointer();

    expect(send.mock.calls.filter(([m]) => m.t === "k" && m.pressed === false)).toHaveLength(1);
    expect(send.mock.calls.filter(([m]) => m.t === "mb" && m.pressed === false)).toHaveLength(1);

    cleanup();
    delete (document as unknown as { hidden?: boolean }).hidden;
    delete (document as unknown as { exitPointerLock?: unknown }).exitPointerLock;
    video.remove();
  });
});
