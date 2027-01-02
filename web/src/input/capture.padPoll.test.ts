// When gamepads are read, and that reading them never asks for animation frames (#1930).

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { setupCapture } from "./capture";

let sent: Record<string, unknown>[];
let pads: unknown[];
const animationFrame = vi.fn(() => 1);
const getGamepads = vi.fn(() => pads);
let harness: ReturnType<typeof setupCapture>;

const POLL_MS = 8;
const pad = (value = 1, axis = 0) => ({ index: 0, id: "pad", mapping: "standard", buttons: [{ value }], axes: [axis] });
const gp = (button: number, axis = 0) => ({ t: "gp", i: 0, buttons: [button], axes: [axis] });
const wait = (ms: number) => vi.advanceTimersByTime(ms);
const connect = () => window.dispatchEvent(new Event("gamepadconnected"));
const setHidden = (hidden: boolean) => {
  Object.defineProperty(document, "hidden", { value: hidden, configurable: true });
  document.dispatchEvent(new Event("visibilitychange"));
};

beforeEach(async () => {
  vi.useFakeTimers();
  animationFrame.mockClear();
  vi.stubGlobal("requestAnimationFrame", animationFrame);
  delete (Element.prototype as unknown as Record<string, unknown>).requestPointerLock;
  pads = [];
  Object.defineProperty(navigator, "getGamepads", { value: getGamepads, configurable: true });
  sent = [];
  harness = setupCapture({ videoEl: document.createElement("video"), sendInput: (m) => sent.push({ ...m }), onCaptureChange: () => {} });
  await harness.engage();
});

afterEach(() => {
  harness.cleanup();
  delete (document as unknown as { hidden?: boolean }).hidden;
  delete (navigator as unknown as { getGamepads?: unknown }).getGamepads;
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

describe("the gamepad poll", () => {
  it("never asks for an animation frame, with a pad or without", () => {
    wait(1000);
    pads = [pad()];
    connect();
    wait(1000);
    expect(sent).toEqual([gp(1)]);
    expect(animationFrame).not.toHaveBeenCalled();
  });

  it("stops when there is no pad, and starts on the browser's connect event", () => {
    wait(POLL_MS);
    getGamepads.mockClear();
    wait(1000);
    expect(getGamepads).not.toHaveBeenCalled();
    pads = [pad()]; // shown to the page only once a button is pressed, with the event
    connect();
    wait(POLL_MS);
    expect(sent).toEqual([gp(1)]);
  });

  it("finds a pad that came without the event at the next metrics read", () => {
    wait(1000);
    pads = [pad()];
    harness.getMetrics();
    wait(POLL_MS);
    expect(sent).toEqual([gp(1)]);
  });

  it("finds a pad that connected while input was released", async () => {
    harness.release();
    pads = [pad()];
    connect();
    wait(1000);
    expect(sent).toEqual([]);
    expect(vi.getTimerCount()).toBe(0);
    await harness.engage();
    wait(POLL_MS);
    expect(sent).toEqual([gp(1)]);
  });

  it("sends a change within one period, and nothing while nothing changes", () => {
    pads = [pad(0)];
    wait(10_000);
    expect(sent).toEqual([gp(0)]);
    pads = [pad(0, 0.5)];
    wait(POLL_MS);
    expect(sent).toEqual([gp(0), gp(0, 0.5)]);
  });

  it("rests an unplugged pad before it stops, and takes it back when it returns", () => {
    pads = [pad()];
    wait(POLL_MS);
    pads = [null];
    wait(POLL_MS);
    expect(sent).toEqual([gp(1), gp(0)]);
    expect(vi.getTimerCount()).toBe(0);
    pads = [pad()];
    connect();
    wait(POLL_MS);
    expect(sent.at(-1)).toEqual(gp(1));
  });

  it("keeps a held button through a window blur", () => {
    pads = [pad()];
    wait(POLL_MS);
    window.dispatchEvent(new Event("blur"));
    wait(1000);
    expect(sent).toEqual([gp(1)]);
    pads = [pad(0)];
    wait(POLL_MS);
    expect(sent.at(-1)).toEqual(gp(0));
  });

  it("releases a held button on hide, sends nothing while hidden, and the full state on return", () => {
    pads = [pad()];
    wait(POLL_MS);
    setHidden(true);
    expect(sent).toEqual([gp(1), gp(0)]);
    pads = [pad(1, 0.5)];
    wait(5000);
    expect(sent).toHaveLength(2);
    setHidden(false);
    wait(POLL_MS);
    expect(sent.slice(2)).toEqual([gp(1, 0.5)]);
  });

  // A timer runs on in a hidden page, where animation frames stop.
  it("sends nothing when input is taken while the page is hidden, until it is shown", async () => {
    harness.release();
    setHidden(true);
    pads = [pad()];
    await harness.engage();
    wait(5000);
    expect(sent).toEqual([]);
    setHidden(false);
    wait(POLL_MS);
    expect(sent).toEqual([gp(1)]);
  });

  it("leaves no timer and no listener behind", () => {
    pads = [pad()];
    wait(POLL_MS);
    const removed = vi.spyOn(window, "removeEventListener");
    harness.cleanup();
    expect(vi.getTimerCount()).toBe(0);
    expect(removed).toHaveBeenCalledWith("gamepadconnected", expect.any(Function));
    removed.mockRestore();
  });
});
