// The input matrix (#1283): every control of each pad family, as Chrome reports it on each OS,
// through the capture engine, read back as the host's Xbox 360 control.

import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { setupCapture } from "./capture";
import { NEUTRAL_MOUSE } from "./mouseScale";

type Control = [string, string | null];
interface Family { os: Record<string, { id: string; buttons: number }>; controls: Control[] }
interface Gp { buttons: number[]; axes: number[] }

const data: {
  host: string[];
  host_axes: string[];
  sticks: [string, number, number][];
  families: Record<string, Family>;
} = JSON.parse(readFileSync(resolve(__dirname, "../../../testdata/gamepad/chrome-pads.json"), "utf8"));

// What the Nintendo layout switch does to the four face buttons.
const SWAPPED: Record<string, string> = { BTN_A: "BTN_B", BTN_B: "BTN_A", BTN_X: "BTN_Y", BTN_Y: "BTN_X" };

const decode = (m: Gp) => [
  ...m.buttons.flatMap((v, i) => (v >= 0.5 && data.host[i] ? [data.host[i]] : [])),
  ...m.axes.flatMap((v, i) => (Math.abs(v) >= 0.5 ? [`${data.host_axes[i]}${v < 0 ? "-" : "+"}`] : [])),
];

let poll: (() => void) | null;
let pads: unknown[];

beforeEach(() => {
  vi.useFakeTimers();
  delete (Element.prototype as unknown as Record<string, unknown>).requestPointerLock;
  Object.defineProperty(document, "pointerLockElement", { value: null, configurable: true });
  poll = null;
  vi.stubGlobal("requestAnimationFrame", (cb: () => void) => {
    poll = cb;
    return 1;
  });
  vi.stubGlobal("cancelAnimationFrame", () => {});
  pads = [];
  Object.defineProperty(navigator, "getGamepads", { value: () => pads, configurable: true });
});

afterEach(() => {
  document.body.innerHTML = "";
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

/** One line per control the client sends wrongly, or leaves held after its release. */
async function mismatches(name: string, family: Family, os: string, nintendo = false): Promise<string[]> {
  const spec = family.os[os];
  const video = document.createElement("video");
  document.body.append(video);
  const sent: Gp[] = [];
  const harness = setupCapture({
    videoEl: video,
    sendInput: (m) => { if (m.t === "gp") sent.push(m as unknown as Gp); },
    onCaptureChange: () => {},
    mouse: { ...NEUTRAL_MOUSE, nintendo },
  });
  await harness.engage();
  const show = (button = -1, axis = -1, value = 0) => {
    pads = [{
      index: 0, id: spec.id, mapping: "standard",
      buttons: Array.from({ length: spec.buttons }, (_, i) => ({ value: i === button ? 1 : 0 })),
      axes: [0, 1, 2, 3].map((i) => (i === axis ? value : 0)),
    }];
    const before = sent.length;
    poll!();
    return sent.length > before ? decode(sent[sent.length - 1]) : null;
  };
  show();
  const steps = [
    ...family.controls.slice(0, spec.buttons).map(([label, host], i) => ({ label, host, press: () => show(i) })),
    ...data.sticks.map(([label, axis, value]) => ({
      label, host: `${data.host_axes[axis]}${value < 0 ? "-" : "+"}`, press: () => show(-1, axis, value),
    })),
  ];
  const bad: string[] = [];
  for (const { label, host, press } of steps) {
    const want = host === null ? "" : (nintendo && SWAPPED[host]) || host;
    const got = press();
    const after = show();
    if (got?.join() !== want) bad.push(`${name}/${os} ${label}: expected ${want || "nothing"}, sent ${got?.join() || "nothing"}`);
    if (after?.length !== 0) bad.push(`${name}/${os} ${label}: still held after its release`);
  }
  harness.cleanup();
  return bad;
}

const rows = Object.entries(data.families).flatMap(([name, family]) =>
  Object.keys(family.os).map((os): [string, string, Family] => [name, os, family]),
);

describe("gamepad input matrix", () => {
  it("covers four families on three operating systems", () => {
    expect(Object.keys(data.families)).toEqual(["xbox", "playstation", "nintendo", "generic"]);
    expect(rows).toHaveLength(12);
  });

  it.each(rows)("%s on %s: every control reaches its host control", async (name, os, family) => {
    expect(await mismatches(name, family, os)).toEqual([]);
  });

  it.each(rows)("%s on %s with the Nintendo layout: the face pairs swap, nothing else", async (name, os, family) => {
    expect(await mismatches(name, family, os, true)).toEqual([]);
  });

  it("a swapped pair of buttons fails by family and button name", async () => {
    const ps = data.families.playstation;
    const [cross, circle, ...rest] = ps.controls;
    expect(await mismatches("playstation", { ...ps, controls: [circle, cross, ...rest] }, "win")).toEqual([
      "playstation/win Circle: expected BTN_B, sent BTN_A",
      "playstation/win Cross: expected BTN_A, sent BTN_B",
    ]);
  });
});
