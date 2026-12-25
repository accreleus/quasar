// A PyroWave session through the WebTransport runtime, against the fake agent: the hello offers
// PyroWave, its hello_ack configures the PyroWave stage, datagrams that beat it are held, each
// frame decodes with its coverage and is drawn by the presenter, no keyframe is asked for, and a
// decoder that cannot go on falls back once to the standard codec.

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { blockLayout, parsePwv1 } from "./bitstream";
import { PyroWaveError } from "./bitstream";
import type { Presenter } from "../webtransport/presenter";
import { FrameRecordings } from "../frames/frameRecorder";
import { WebTransportMedia } from "../webtransport/webTransportMedia";
import { createWebTransportRuntime, type WebTransportRuntimeDeps } from "../pages/app/webTransportRuntime";
import { avcC, b64, COORDS, FakeAgent, FakeChunk, FakeDecoder, helloAck, packPyroWave, packetize, pyroWaveDatagrams, bytes } from "../webtransport/testSupport";

beforeEach(() => {
  // jsdom's rAF timestamp has a different time origin than performance.now(), which real browsers share (HTML spec), so Playout would wait out the skew (#1790).
  vi.stubGlobal("requestAnimationFrame", (cb: FrameRequestCallback) => setTimeout(() => cb(performance.now()), 16));
  vi.stubGlobal("cancelAnimationFrame", (id: ReturnType<typeof setTimeout>) => clearTimeout(id));
});
afterEach(() => {
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

const raw = new Uint8Array(readFileSync(resolve(__dirname, "../../../testdata/pyrowave/detail_320x192_xhi.pwv1")));
const { frames } = parsePwv1(raw);
const N = blockLayout(320, 192).totalBlocks;

const pyroAck = (configId: number, reason = "launch") => ({
  type: "hello_ack",
  wt_proto: 1,
  config_id: configId,
  video: {
    codec: "pyrowave",
    description_b64: b64(raw.subarray(0, 24)),
    width: 320,
    height: 192,
    fps: 60,
    color_space: { primaries: "bt709", transfer: "bt709", matrix: "bt709", full_range: false },
  },
  audio: null,
  mic: null,
  fec: null,
  codec_switch_reason: reason,
});

function setup(opts: { offer?: boolean; warm?: boolean; keyRequired?: boolean; frames?: FrameRecordings; deps?: Partial<WebTransportRuntimeDeps> } = {}) {
  vi.stubGlobal("EncodedVideoChunk", FakeChunk);
  const agent = new FakeAgent();
  agent.replies = [[pyroAck(0)]];
  const decodes: { packets: Uint8Array[]; covered: Uint8Array }[] = [];
  const textures: unknown[] = [];
  let decodeError: PyroWaveError | null = null;
  const texture = { width: 320, height: 192 } as GPUTexture;
  const fakeModule = {
    PyroWaveDecoder: {
      create: vi.fn(async () => ({
        texture,
        decode: (packets: Uint8Array[], covered: Uint8Array) => {
          if (decodeError) throw decodeError;
          decodes.push({ packets, covered });
          return { received: 0, zero: 0, lost: 0 };
        },
        destroy: () => {},
      })),
    },
  };
  const presenter: Presenter = {
    present: () => true,
    // The stage gates decodes on the device queue (#1416): an instantly completed submission.
    device: { queue: { onSubmittedWorkDone: () => Promise.resolve() } } as unknown as GPUDevice,
    presentTexture: (t) => (textures.push(t), true),
    destroy: () => {},
  };
  const h264: FakeDecoder[] = [];
  // The receivers' frame deadlines read this clock: a loaded test host cannot cut a frame short.
  const clock = { now: 1_000 };
  const rt = createWebTransportRuntime({
    sessionId: "s1",
    authToken: "auth",
    coords: COORDS,
    canvas: document.createElement("canvas"),
    pyrowave: opts.offer ?? true,
    frames: opts.frames,
    callbacks: { onDisconnectSuspected: vi.fn(), onSessionTakenOver: vi.fn(), onTransportFailed: vi.fn(), onFallback: vi.fn() },
    deps: {
      createTransport: (o) =>
        new WebTransportMedia({ ...o, createWebTransport: agent.create, sleep: async () => {}, now: () => clock.now }),
      createPresenter: async () => presenter,
      warmPyroWave: async () => opts.warm ?? true,
      loadPyroWave: async () => fakeModule as never,
      decoder: {
        createDecoder: (init) => {
          const d = new FakeDecoder(init);
          if (opts.keyRequired) d.keyRequired = true;
          h264.push(d);
          return d as unknown as VideoDecoder;
        },
        isConfigSupported: async (c) => ({ supported: true, config: c }),
      },
      ...opts.deps,
    },
  });
  const fail = (e: PyroWaveError) => (decodeError = e);
  return { agent, rt, decodes, textures, h264, fail, clock, texture, presenter };
}

const datagrams = (configId: number, frameSeq: number) => pyroWaveDatagrams({ configId, frameSeq }, packPyroWave(frames[0], N));

describe("PyroWave loss over the transport (#1298)", () => {
  it("reports the datagrams missing from incomplete frames as lost, cumulative across configurations", async () => {
    const agent = new FakeAgent();
    agent.replies = [[pyroAck(0)]];
    const clock = { now: 1_000 };
    const lost = vi.fn();
    const t = new WebTransportMedia({
      sessionId: "s1",
      coords: COORDS,
      mintToken: async () => COORDS,
      pyrowave: true,
      createWebTransport: agent.create,
      sleep: async () => {},
      now: () => clock.now,
      ticker: () => () => {},
    });
    await t.connect({ config: () => {}, unit: () => {}, pyrowave: () => {}, end: () => {}, lost });
    agent.last.datagrams(datagrams(0, 1));
    agent.last.datagrams(datagrams(0, 2).slice(2));
    await new Promise((r) => setTimeout(r, 20));
    expect(lost, "a whole frame, and one still inside its deadline").not.toHaveBeenCalled();
    clock.now += 17;
    await vi.waitFor(() => expect(lost).toHaveBeenLastCalledWith(2));
    agent.last.control(pyroAck(1, "reconnect"));
    agent.last.datagrams(datagrams(1, 3).slice(1));
    await new Promise((r) => setTimeout(r, 20));
    clock.now += 17;
    await vi.waitFor(() => expect(lost).toHaveBeenLastCalledWith(3));
    expect(agent.sent("nack")).toEqual([]);
    await t.close();
  });

  it("reports PyroWave pending-cap frame drops cumulative across configurations (#1635)", async () => {
    const agent = new FakeAgent();
    agent.replies = [[pyroAck(0)]];
    const clock = { now: 1_000 };
    const pyrowavePendingDrops = vi.fn();
    const t = new WebTransportMedia({
      sessionId: "s1",
      coords: COORDS,
      mintToken: async () => COORDS,
      pyrowave: true,
      createWebTransport: agent.create,
      sleep: async () => {},
      now: () => clock.now,
      ticker: () => () => {},
    });
    await t.connect({ config: () => {}, unit: () => {}, pyrowave: () => {}, end: () => {}, pyrowavePendingDrops });
    // Five incomplete frames on config 0 evict the oldest once.
    for (const seq of [1, 2, 3, 4, 5]) agent.last.datagrams(datagrams(0, seq).slice(1));
    await vi.waitFor(() => expect(pyrowavePendingDrops).toHaveBeenLastCalledWith(1));
    // Switching to config 1 starts a fresh receiver whose evictions add to the connection total.
    agent.last.control(pyroAck(1, "reconnect"));
    for (const seq of [6, 7, 8, 9, 10]) agent.last.datagrams(datagrams(1, seq).slice(1));
    await vi.waitFor(() => expect(pyrowavePendingDrops).toHaveBeenLastCalledWith(2));
    await t.close();
  });
});

describe("a PyroWave session in the WebTransport runtime", () => {
  it("offers PyroWave, decodes each frame with its coverage and draws it; a lost datagram is concealed, not NACKed", async () => {
    const { agent, rt, decodes, textures, clock } = setup();
    rt.start();
    await vi.waitFor(() => expect(rt.getSnapshot().channelOpen).toBe(true));
    expect(agent.sent("hello")[0]).toMatchObject({ pyrowave: true });
    const d = datagrams(0, 1);
    agent.last.datagrams([...d].reverse());
    await vi.waitFor(() => expect(textures).toHaveLength(1));
    expect(decodes[0].covered.every((c) => c === 1)).toBe(true);
    expect(rt.getSnapshot().firstFrame).toBe(true);
    // A frame short a datagram is drawn at its deadline, its missing range left to concealment.
    agent.last.datagrams(datagrams(0, 2).slice(1));
    await new Promise((r) => setTimeout(r, 40));
    expect(textures).toHaveLength(1);
    clock.now += 17;
    await vi.waitFor(() => expect(textures).toHaveLength(2));
    expect(decodes[1].covered.some((c) => c === 0)).toBe(true);
    // codec-pyrowave.md §Loss: PyroWave loss is concealed, never NACKed or answered with a keyframe.
    expect(agent.sent("keyframe_request")).toEqual([]);
    expect(agent.sent("nack")).toEqual([]);
    rt.destroy();
  });

  it("carries a pong's host frame counters into the telemetry snapshot (amendment 122)", async () => {
    vi.useFakeTimers();
    const { agent, rt, clock } = setup({
      deps: { telemetry: { fetch: (async () => new Response("{}")) as unknown as typeof fetch } },
    });
    const snaps: { hostFrames?: unknown }[] = [];
    rt.registerTelemetry((s) => snaps.push(s));
    rt.start();
    await vi.advanceTimersByTimeAsync(20);
    expect(rt.getSnapshot().channelOpen).toBe(true);

    agent.last.control({ type: "pong", id: 1, tc: clock.now, ts: 5, tw: 1762400000000, frames: { captured: 120, encoded: 118 } });
    await vi.advanceTimersByTimeAsync(1_100);
    expect(snaps.at(-1)?.hostFrames).toEqual({ captured: 120, encoded: 118 });

    // An older agent's pong: the counters are not kept from the one before.
    agent.last.control({ type: "pong", id: 2, tc: clock.now, ts: 6, tw: 1762400001000 });
    await vi.advanceTimersByTimeAsync(1_100);
    expect(snaps.at(-1)?.hostFrames).toBeUndefined();
    rt.destroy();
  });

  it("holds datagrams that beat their hello_ack, then decodes them", async () => {
    const { agent, rt, textures } = setup();
    rt.start();
    await vi.waitFor(() => expect(rt.getSnapshot().channelOpen).toBe(true));
    agent.last.datagrams(datagrams(1, 5));
    await new Promise((r) => setTimeout(r, 30));
    expect(textures).toHaveLength(0);
    agent.last.control(pyroAck(1, "reconnect"));
    await vi.waitFor(() => expect(textures).toHaveLength(1));
    rt.destroy();
  });

  it("a decoder that cannot go on sends codec_fallback once, and the standard codec takes over", async () => {
    const { agent, rt, textures, h264, fail } = setup();
    rt.start();
    await vi.waitFor(() => expect(rt.getSnapshot().channelOpen).toBe(true));
    agent.last.datagrams(datagrams(0, 1));
    await vi.waitFor(() => expect(textures).toHaveLength(1));
    fail(new PyroWaveError("device_lost", "lost"));
    agent.last.datagrams(datagrams(0, 2));
    agent.last.datagrams(datagrams(0, 3));
    await vi.waitFor(() => expect(agent.sent("codec_fallback")).toEqual([{ type: "codec_fallback", reason: "decode_error" }]));
    agent.last.control({ ...helloAck(1, avcC()), codec_switch_reason: "client_decode_error" });
    await vi.waitFor(() => expect(h264[0]?.configs).toHaveLength(1));
    expect(agent.sent("codec_fallback")).toHaveLength(1);
    rt.destroy();
  });

  it("a browser whose decoder cannot run does not offer PyroWave", async () => {
    const { agent, rt } = setup({ warm: false });
    agent.replies = [[helloAck(0, avcC())]];
    rt.start();
    await vi.waitFor(() => expect(rt.getSnapshot().channelOpen).toBe(true));
    expect(agent.sent("hello")[0].pyrowave).toBeUndefined();
    rt.destroy();
  });

  it("in bench mode hands the instrument each presented frame's texture after it is drawn (#1344)", async () => {
    const read: { device: unknown; texture: unknown; drawn: number }[] = [];
    let drawn = 0;
    class FakeBench {
      start() {}
      stop() {}
      handle() {
        return { enabled: true };
      }
      onTexture(device: unknown, texture: unknown) {
        read.push({ device, texture, drawn });
      }
    }
    const { agent, rt, textures, texture, presenter } = setup({
      deps: {
        isBenchModeEnabled: () => true,
        loadBench: async () => ({ BenchController: FakeBench as never }),
        createTracer: () => ({ start() {}, stop() {}, emitBenchWindow() {} }),
      },
    });
    const draw = presenter.presentTexture!;
    presenter.presentTexture = (t) => (drawn++, draw(t));
    rt.start();
    await vi.waitFor(() => expect((window as unknown as Record<string, unknown>).__qBench).toEqual({ enabled: true }));
    agent.last.datagrams(datagrams(0, 1));
    agent.last.datagrams(datagrams(0, 2));
    await vi.waitFor(() => expect(textures).toHaveLength(2));
    expect(read).toEqual([
      { device: presenter.device, texture, drawn: 1 },
      { device: presenter.device, texture, drawn: 2 },
    ]);
    rt.destroy();
    delete (window as unknown as Record<string, unknown>).__qBench;
  });

  it("without bench mode loads no instrument and reads nothing back", async () => {
    const loadBench = vi.fn();
    const { agent, rt, textures } = setup({ deps: { isBenchModeEnabled: () => false, loadBench } });
    rt.start();
    await vi.waitFor(() => expect(rt.getSnapshot().channelOpen).toBe(true));
    agent.last.datagrams(datagrams(0, 1));
    await vi.waitFor(() => expect(textures).toHaveLength(1));
    expect(loadBench).not.toHaveBeenCalled();
    rt.destroy();
  });

  it("clears the standard decoder's keyframe wait when PyroWave takes over mid-session (#1436)", async () => {
    vi.useFakeTimers();
    // The fake decoder now rejects a delta with no keyframe since configure(), as Chrome does: a
    // stale unit of the old configuration reaching it after leave() would end the connection.
    const { agent, rt, textures } = setup({ keyRequired: true });
    agent.replies = [[helloAck(0, avcC())]];
    rt.start();
    await vi.advanceTimersByTimeAsync(20);
    expect(rt.getSnapshot().channelOpen).toBe(true);
    // A picture on the standard codec, then a new configuration whose keyframe never comes: the
    // decode stage waits for it while its deltas keep arriving.
    agent.last.datagrams(packetize({ configId: 0, frameSeq: 0, keyframe: true, data: bytes(10, 0) }));
    await vi.advanceTimersByTimeAsync(1_000);
    agent.last.control(helloAck(1, avcC(0x28), 1280, 720));
    await vi.advanceTimersByTimeAsync(10);
    for (let i = 0; i < 2; i++) {
      agent.last.datagrams(packetize({ configId: 1, frameSeq: 1 + i, keyframe: false, data: bytes(10, 1 + i) }));
      await vi.advanceTimersByTimeAsync(1_000);
    }
    // The session switches to PyroWave mid-session, and its frames show: the stale keyframe wait
    // must not outlast its bound (5 s plus four round trips) and end the connection as lost.
    agent.last.control(pyroAck(2, "switch"));
    await vi.advanceTimersByTimeAsync(10);
    // A stale delta of the old configuration trails the PyroWave ack. With the stage still holding
    // the old decoder and needKey off, it reaches decode() as a delta with no keyframe and ends the
    // connection as a lost stream (#1436) unless leave() has made the stage inert until the next
    // config(). (A connection ended by the wait is no longer open, so the loop stops there and the
    // assertion below names the failure.)
    agent.last.datagrams(packetize({ configId: 1, frameSeq: 3, keyframe: false, data: bytes(10, 3) }));
    for (let i = 0; i < 6 && rt.getSnapshot().channelOpen; i++) {
      agent.last.datagrams(datagrams(2, 2 + i));
      await vi.advanceTimersByTimeAsync(1_000);
    }
    expect(textures.length).toBeGreaterThan(0);
    expect(rt.getSnapshot().channelOpen).toBe(true);
    expect(agent.sent("hello")).toHaveLength(1);
    expect(agent.sent("codec_fallback")).toEqual([]);
    rt.destroy();
  });

  it("surfaces PyroWave pending-cap and in-flight decode drops separately on snapshot, canvas dataset, and bench.window (#1635)", async () => {
    vi.useFakeTimers();
    const gates: (() => void)[] = [];
    const emittedWindows: Record<string, unknown>[] = [];
    const statsPosts: Record<string, unknown>[] = [];
    const snaps: { framesDropped: number; pyrowavePendingDrops?: number; pyrowaveDecodeDrops?: number }[] = [];
    const canvas = document.createElement("canvas");
    const { BenchController } = await import("../bench/benchController");
    const agent = new FakeAgent();
    agent.replies = [[pyroAck(0)]];
    const texture = { width: 320, height: 192 } as GPUTexture;
    const fakeModule = {
      PyroWaveDecoder: {
        create: vi.fn(async () => ({
          texture,
          decode: () => ({ received: 0, zero: 0, lost: 0 }),
          destroy: () => {},
        })),
      },
    };
    const presenter: Presenter = {
      present: () => true,
      device: {
        queue: {
          onSubmittedWorkDone: () => new Promise<void>((res) => gates.push(res)),
          submit: () => {},
        },
        pushErrorScope: () => {},
        popErrorScope: async () => null,
        createBuffer: () => ({ size: 0, mapAsync: async () => {}, getMappedRange: () => new ArrayBuffer(0), unmap: () => {}, destroy: () => {} }),
        createCommandEncoder: () => ({ copyTextureToBuffer: () => {}, finish: () => ({}) }),
      } as unknown as GPUDevice,
      presentTexture: () => true,
      destroy: () => {},
    };
    const clock = { now: 1_000 };
    const rt = createWebTransportRuntime({
      sessionId: "s1",
      authToken: "auth",
      coords: COORDS,
      canvas,
      pyrowave: true,
      callbacks: { onDisconnectSuspected: vi.fn(), onSessionTakenOver: vi.fn(), onTransportFailed: vi.fn(), onFallback: vi.fn() },
      deps: {
        createTransport: (o) =>
          new WebTransportMedia({ ...o, createWebTransport: agent.create, sleep: async () => {}, now: () => clock.now, ticker: () => () => {} }),
        createPresenter: async () => presenter,
        warmPyroWave: async () => true,
        loadPyroWave: async () => fakeModule as never,
        isBenchModeEnabled: () => true,
        loadBench: async () => ({ BenchController }),
        createTracer: () => ({
          start() {},
          stop() {},
          emitBenchWindow: (payload) => emittedWindows.push(payload),
        }),
        telemetry: {
          nowMs: () => clock.now,
          nowEpochMs: () => 1_700_000_000_000 + clock.now,
          fetch: (async (url: string, init: RequestInit) => {
            if (url.endsWith("/stats")) statsPosts.push(JSON.parse(init.body as string));
            return new Response("{}");
          }) as unknown as typeof fetch,
        },
      },
    });
    rt.registerTelemetry((s) => snaps.push(s));
    rt.start();
    await vi.advanceTimersByTimeAsync(20);
    expect(rt.getSnapshot().channelOpen).toBe(true);

    // 1) Trigger 2 receiver pending-cap drops: 5 incomplete frames (seqs 1..5) fill the 4-frame
    //    cap and evict seq 1 (drop #1); seq 6's first datagram arrives while seqs 2..5 are still
    //    pending and evicts seq 2 (drop #2), then seq 6 completes and clears seqs 3..5.
    for (const seq of [1, 2, 3, 4, 5]) agent.last.datagrams(datagrams(0, seq).slice(1));
    await vi.advanceTimersByTimeAsync(5);

    // 2) Trigger 1 in-flight decode-gate drop (4 complete frames while GPU work gates stay open:
    //    seqs 6 and 7 occupy the 2 slots, seq 8 sits pending, seq 9 replaces seq 8 -> 1 drop).
    for (const seq of [6, 7, 8, 9]) agent.last.datagrams(datagrams(0, seq));
    await vi.advanceTimersByTimeAsync(5);

    // Advance one 1 s telemetry tick so snapshot, canvas.dataset, and the first bench.window populate.
    clock.now += 1_000;
    await vi.advanceTimersByTimeAsync(1_000);

    expect(snaps.at(-1)).toMatchObject({
      framesDropped: 0,
      pyrowavePendingDrops: 2,
      pyrowaveDecodeDrops: 1,
    });
    expect(canvas.dataset.pyrowavePendingDrops).toBe("2");
    expect(canvas.dataset.pyrowaveDecodeDrops).toBe("1");
    expect(emittedWindows.at(-1)).toMatchObject({
      pyrowave_pending_drops: 2,
      pyrowave_decode_drops: 1,
    });

    // Teardown flushes a final bench.window (per-window delta: 0 new drops) and the stats batch.
    rt.destroy();
    await Promise.resolve();
    expect(emittedWindows.at(-1)).toMatchObject({
      pyrowave_pending_drops: 0,
      pyrowave_decode_drops: 0,
    });
    const postedSamples = statsPosts.flatMap((b) => (b.samples as { metrics: Record<string, number> }[]));
    expect(postedSamples.length).toBeGreaterThan(0);
    for (const s of postedSamples) {
      expect(s.metrics).not.toHaveProperty("frames_dropped");
    }
    delete (window as unknown as Record<string, unknown>).__qBench;
  });
});

describe("per-frame records in the WebTransport runtime (#1323)", () => {
  /** What the runtime told the recorder, in order, by capture time. */
  function spied() {
    const frames = new FrameRecordings();
    const r = frames.recorder("webtransport");
    const told: string[] = [];
    const { closed } = r;
    // Own properties, over the recorder's: the runtime reads them when it is built and connects.
    Object.assign(r, {
      closed: (...a: Parameters<typeof closed>) => {
        told.push("closed");
        closed(...a);
      },
    });
    for (const k of ["decodeIn", "decodeOut", "presented", "displayed"] as const) {
      const real = r[k].bind(r);
      Object.assign(r, {
        [k]: (v: number) => {
          told.push(k);
          real(v);
        },
      });
    }
    return { frames, told };
  }

  it("follows a standard-codec frame from arrival to the display frame", async () => {
    const { frames, told } = spied();
    const { agent, rt } = setup({ offer: false, frames });
    agent.replies = [[helloAck(0, avcC())]];
    rt.start();
    await vi.waitFor(() => expect(rt.getSnapshot().channelOpen).toBe(true));
    agent.last.datagrams(packetize({ configId: 0, frameSeq: 0, keyframe: true, data: bytes(10, 0) }));
    await vi.waitFor(() => expect(told).toEqual(["closed", "decodeIn", "decodeOut", "presented", "displayed"]));
    rt.destroy();
  });

  it("follows a PyroWave frame; its decode length is not known", async () => {
    const { frames, told } = spied();
    const { agent, rt } = setup({ frames });
    rt.start();
    await vi.waitFor(() => expect(rt.getSnapshot().channelOpen).toBe(true));
    agent.last.datagrams(datagrams(0, 1));
    await vi.waitFor(() => expect(told).toEqual(["closed", "decodeIn", "presented", "displayed"]));
    rt.destroy();
  });
});
