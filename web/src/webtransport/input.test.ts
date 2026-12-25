// Input and liveness over WebTransport (#1032): the input.md JSON on the contract's two
// paths, and the control stream's ping/pong. Fake browser boundary, real capture.

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { dataChannelSender, type InputMsg } from "../input/inputSender";
import { createWebTransportRuntime } from "../pages/app/webTransportRuntime";
import type { TelemetrySnapshot } from "../webrtc/telemetry";
import { CHANNEL_INPUT } from "./framing";
import { webTransportInputSender, type InputWire } from "./inputSender";
import type { Presenter } from "./presenter";
import type { MediaSink } from "./transport";
import { avcC, COORDS, FakeAgent, FakeDecoder, flush, helloAck } from "./testSupport";
import { workerTicker } from "./pingTicker";
import { WebTransportMedia } from "./webTransportMedia";

afterEach(() => {
  vi.useRealTimers();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
  Object.defineProperty(document, "pointerLockElement", { value: null, configurable: true });
});

const text = (b: Uint8Array) => new TextDecoder().decode(b);

/** A wire that records which path each message took; `room.open = false` refuses datagrams. */
function recordingWire(datagramRoom = true) {
  const room = { open: datagramRoom };
  const log: { path: "reliable" | "datagram"; json: string }[] = [];
  const wire: InputWire = {
    reliable: (e) => log.push({ path: "reliable", json: JSON.stringify(e) }),
    datagram: (b) => {
      if (!room.open) return false;
      expect(b[0]).toBe(CHANNEL_INPUT);
      log.push({ path: "datagram", json: text(b.subarray(1)) });
      return true;
    },
  };
  return { log, room, sender: webTransportInputSender(wire) };
}

describe("the WebTransport input sender", () => {
  it("sends presses and releases reliably and continuous input as datagrams", () => {
    const { log, sender } = recordingWire();
    const msgs: InputMsg[] = [
      { t: "mm", dx: 4, dy: -2 },
      { t: "ma", x: 0.5, y: 0.25 },
      { t: "ms", dx: 0, dy: 120 },
      { t: "k", code: 30, pressed: true },
      { t: "k", code: 30, pressed: false },
      { t: "mb", button: 272, pressed: true },
    ];
    msgs.forEach((m) => sender.send(m));
    // The reliable `ma` before the click is the position repeat.
    expect(log.map((l) => l.path)).toEqual(["datagram", "datagram", "datagram", "reliable", "reliable", "reliable", "reliable"]);
  });

  it("repeats the latest absolute position reliably, in order, before a click", () => {
    const { log, sender } = recordingWire();
    const at = (x: number, y: number): InputMsg => ({ t: "ma", x, y });
    sender.send(at(0.1, 0.1));
    sender.send(at(0.4, 0.6));
    sender.send({ t: "mb", button: 272, pressed: true });
    sender.send({ t: "mb", button: 272, pressed: false }); // already repeated: no second copy
    sender.send({ t: "k", code: 30, pressed: true }); // a key is not a click
    sender.send(at(0.5, 0.5));
    sender.send({ t: "mb", button: 273, pressed: true });
    expect(log.map((l) => `${l.path}:${l.json}`)).toEqual([
      'datagram:{"t":"ma","x":0.1,"y":0.1}',
      'datagram:{"t":"ma","x":0.4,"y":0.6}',
      'reliable:{"t":"ma","x":0.4,"y":0.6}',
      'reliable:{"t":"mb","button":272,"pressed":true}',
      'reliable:{"t":"mb","button":272,"pressed":false}',
      'reliable:{"t":"k","code":30,"pressed":true}',
      'datagram:{"t":"ma","x":0.5,"y":0.5}',
      'reliable:{"t":"ma","x":0.5,"y":0.5}',
      'reliable:{"t":"mb","button":273,"pressed":true}',
    ]);
  });

  it("sends a click with no pointer position first when none was sent by datagram", () => {
    const { log, sender } = recordingWire();
    sender.send({ t: "mm", dx: 1, dy: 1 });
    sender.send({ t: "mb", button: 272, pressed: true });
    expect(log.map((l) => l.json)).toEqual(['{"t":"mm","dx":1,"dy":1}', '{"t":"mb","button":272,"pressed":true}']);
  });

  it("carries the same JSON the DataChannel carries, byte for byte", () => {
    const sent: string[] = [];
    const channel = dataChannelSender({ readyState: "open", send: (s: string) => sent.push(s) } as unknown as RTCDataChannel);
    const { log, sender } = recordingWire();
    const msgs: InputMsg[] = [
      { t: "mm", dx: 4, dy: -2, seq: 17, tc: 123456.7 },
      { t: "ms", dx: 0, dy: -120 },
      { t: "k", code: 1, pressed: true },
    ];
    for (const m of msgs) {
      channel.send(m);
      sender.send(m);
    }
    expect(log.map((l) => l.json)).toEqual(sent);
  });

  it("sends a gamepad state reliably when any button value changes and as a datagram only when a stick does", () => {
    const { log, sender } = recordingWire();
    const pad = (buttons: number[], axes: number[]): InputMsg => ({ t: "gp", i: 0, buttons, axes });
    sender.send(pad([0, 0, 0], [0, 0])); // first state of a pad
    sender.send(pad([0, 0, 0], [0.4, 0])); // stick
    sender.send(pad([0, 1, 0], [0.4, 0])); // press
    sender.send(pad([0, 1, 0], [0.9, 0.1])); // stick, button still held
    sender.send(pad([0, 0, 0], [0.9, 0.1])); // release
    expect(log.map((l) => l.path)).toEqual(["reliable", "datagram", "reliable", "datagram", "reliable"]);
    sender.dispose();
  });

  it("sends an analog trigger moving from 0.2 to 0.3 reliably, below any press threshold", () => {
    const { log, sender } = recordingWire();
    const trigger = (value: number): InputMsg => ({ t: "gp", i: 0, buttons: [0, 0, 0, 0, 0, 0, value, 0], axes: [0, 0, 0, 0] });
    sender.send(trigger(0.2));
    sender.send(trigger(0.3));
    sender.send({ ...trigger(0.3), axes: [0.5, 0, 0, 0] }); // only the stick moved
    expect(log.map((l) => l.path)).toEqual(["reliable", "reliable", "datagram"]);
    sender.dispose();
  });

  describe("a state last sent as a datagram is sent again reliably", () => {
    beforeEach(() => vi.useFakeTimers());

    it("repeats a pad's latest full state 100 ms after its last datagram gp", () => {
      const { log, sender } = recordingWire();
      const pad = (axes: number[]): InputMsg => ({ t: "gp", i: 2, buttons: [0, 0], axes });
      sender.send(pad([0, 0]));
      sender.send(pad([0.8, 0]));
      vi.advanceTimersByTime(60);
      sender.send(pad([0, 0])); // the stick returns to rest: the state a lost datagram would strand
      vi.advanceTimersByTime(99);
      expect(log.map((l) => l.path)).toEqual(["reliable", "datagram", "datagram"]);
      vi.advanceTimersByTime(1);
      expect(log.slice(3)).toEqual([{ path: "reliable", json: JSON.stringify(pad([0, 0])) }]);
      vi.advanceTimersByTime(1000);
      expect(log).toHaveLength(4);
      sender.dispose();
    });

    it("repeats the latest absolute position, and not a relative move or a scroll", () => {
      const { log, sender } = recordingWire();
      sender.send({ t: "mm", dx: 1, dy: 1 });
      sender.send({ t: "ma", x: 0.1, y: 0.1 });
      sender.send({ t: "ma", x: 0.7, y: 0.2 });
      sender.send({ t: "ms", dx: 0, dy: 120 });
      vi.advanceTimersByTime(100);
      expect(log.map((l) => `${l.path}:${l.json}`).slice(4)).toEqual(['reliable:{"t":"ma","x":0.7,"y":0.2}']);
      vi.advanceTimersByTime(1000);
      expect(log).toHaveLength(5);
      sender.dispose();
    });

    it("repeats a reliable gp that replaced a settling datagram, and nothing else", () => {
      const { log, sender } = recordingWire();
      sender.send({ t: "gp", i: 0, buttons: [0], axes: [0] });
      sender.send({ t: "gp", i: 0, buttons: [0], axes: [0.5] });
      sender.send({ t: "gp", i: 0, buttons: [1], axes: [0.5] }); // a press: full state, reliable
      sender.send({ t: "ma", x: 0.3, y: 0.3 });
      sender.send({ t: "mb", button: 272, pressed: true }); // repeats the position at once
      const sent = log.length;
      vi.advanceTimersByTime(99);
      expect(log).toHaveLength(sent);
      vi.advanceTimersByTime(1);
      expect(log.slice(sent)).toEqual([{ path: "reliable", json: JSON.stringify({ t: "gp", i: 0, buttons: [1], axes: [0.5] }) }]);
      vi.advanceTimersByTime(1000);
      expect(log).toHaveLength(sent + 1);
      sender.dispose();
    });

    it("repeats an all-rest gp after a controller unplugs so a late stick datagram cannot strand it", () => {
      const { log, sender } = recordingWire();
      const pad = (buttons: number[], axes: number[]): InputMsg => ({ t: "gp", i: 0, buttons, axes });
      sender.send(pad([1, 0], [0, 0])); // button held, reliable
      sender.send(pad([1, 0], [0.8, -0.6])); // stick datagram in flight
      sender.send(pad([0, 0], [0, 0])); // controller unplugs: all-rest, reliable
      vi.advanceTimersByTime(100);
      expect(log.map((l) => `${l.path}:${l.json}`)).toEqual([
        'reliable:{"t":"gp","i":0,"buttons":[1,0],"axes":[0,0]}',
        'datagram:{"t":"gp","i":0,"buttons":[1,0],"axes":[0.8,-0.6]}',
        'reliable:{"t":"gp","i":0,"buttons":[0,0],"axes":[0,0]}',
        'reliable:{"t":"gp","i":0,"buttons":[0,0],"axes":[0,0]}',
      ]);
      vi.advanceTimersByTime(1000);
      expect(log).toHaveLength(4);
      sender.dispose();
    });

    describe("a reliable state that replaced a datagram still in flight", () => {
      const at = (x: number): InputMsg => ({ t: "ma", x, y: 0.5 });
      const pad = (button: number, axis: number): InputMsg => ({ t: "gp", i: 0, buttons: [button], axes: [axis] });
      const lines = (log: { path: string; json: string }[]) => log.map((l) => `${l.path}:${l.json}`);
      const reliable = (msg: InputMsg) => `reliable:${JSON.stringify(msg)}`;

      /** A datagram `ma` at 0.1, then one at 0.2 that the wire refuses. */
      function replacedPosition() {
        const w = recordingWire();
        w.sender.send(at(0.1));
        w.room.open = false;
        w.sender.send(at(0.2));
        w.room.open = true;
        expect(w.log.map((l) => l.path)).toEqual(["datagram", "reliable"]);
        return w;
      }

      /** A stick datagram, then a press that replaces it. */
      function replacedPad() {
        const w = recordingWire();
        w.sender.send(pad(0, 0));
        w.sender.send(pad(0, 0.5));
        w.sender.send(pad(1, 0.5));
        expect(w.log.map((l) => l.path)).toEqual(["reliable", "datagram", "reliable"]);
        return w;
      }

      it("repeats the position once, 100 ms later", () => {
        const { log, sender } = replacedPosition();
        vi.advanceTimersByTime(99);
        expect(log).toHaveLength(2);
        vi.advanceTimersByTime(1);
        expect(lines(log).slice(2)).toEqual([reliable(at(0.2))]);
        vi.advanceTimersByTime(1000);
        expect(log).toHaveLength(3);
        sender.dispose();
      });

      it("repeats only the newer position when another datagram follows", () => {
        const { log, sender } = replacedPosition();
        vi.advanceTimersByTime(60);
        sender.send(at(0.3));
        vi.advanceTimersByTime(99);
        expect(log).toHaveLength(3);
        vi.advanceTimersByTime(1000);
        expect(lines(log).slice(3)).toEqual([reliable(at(0.3))]);
        sender.dispose();
      });

      it("repeats the position before a click, and not again under the held button", () => {
        const { log, sender } = replacedPosition();
        const click = { t: "mb", button: 272, pressed: true };
        sender.send(click);
        vi.advanceTimersByTime(1000);
        expect(lines(log).slice(2)).toEqual([reliable(at(0.2)), reliable(click)]);
        sender.dispose();
      });

      it("does not undo a relative move with the older position", () => {
        const { log, sender } = replacedPosition();
        const move = { t: "mm", dx: 5, dy: 0 };
        sender.send(move);
        vi.advanceTimersByTime(1000);
        expect(lines(log).slice(2)).toEqual([`datagram:${JSON.stringify(move)}`]);
        sender.dispose();
      });

      it.each([
        { t: "mm", dx: 5, dy: 0 },
        { t: "mb", button: 272, pressed: true },
      ])("still repeats a reliable position when $t came between it and the datagram", (between) => {
        const { log, room, sender } = recordingWire();
        sender.send(at(0.1));
        sender.send(between);
        room.open = false;
        sender.send(at(0.2));
        const sent = log.length;
        vi.advanceTimersByTime(1000);
        expect(lines(log).slice(sent)).toEqual([reliable(at(0.2))]);
        sender.dispose();
      });

      it("repeats only the newer stick state when another datagram gp follows", () => {
        const { log, sender } = replacedPad();
        vi.advanceTimersByTime(60);
        sender.send(pad(1, 0.9));
        vi.advanceTimersByTime(99);
        expect(log).toHaveLength(4);
        vi.advanceTimersByTime(1000);
        expect(lines(log).slice(4)).toEqual([reliable(pad(1, 0.9))]);
        sender.dispose();
      });

      it("repeats only the newer state when another reliable gp follows", () => {
        const { log, sender } = replacedPad();
        vi.advanceTimersByTime(60);
        sender.send(pad(0, 0.5));
        vi.advanceTimersByTime(99);
        expect(log).toHaveLength(4);
        vi.advanceTimersByTime(1000);
        expect(lines(log).slice(4)).toEqual([reliable(pad(0, 0.5))]);
        sender.dispose();
      });

      it("repeats neither a gp nor a position when no datagram was in flight", () => {
        const { log, sender } = recordingWire(false);
        sender.send(pad(0, 0));
        sender.send(pad(1, 0));
        sender.send(at(0.2));
        vi.advanceTimersByTime(1000);
        expect(log).toHaveLength(3);
        sender.dispose();
      });

      it.each([
        ["gp", replacedPad],
        ["ma", replacedPosition],
      ])("cancels the repeat of a %s when disposed", (_, replaced) => {
        const { log, sender } = replaced();
        const sent = log.length;
        sender.dispose();
        vi.advanceTimersByTime(1000);
        expect(log).toHaveLength(sent);
      });
    });

    it("forgets what was waiting when disposed", () => {
      const { log, sender } = recordingWire();
      sender.send({ t: "ma", x: 0.3, y: 0.3 });
      sender.dispose();
      vi.advanceTimersByTime(1000);
      expect(log.map((l) => l.path)).toEqual(["datagram"]);
    });
  });

  it("sends nothing once disposed", () => {
    const { log, sender } = recordingWire();
    sender.dispose();
    sender.send({ t: "k", c: "KeyA", d: 1 } as InputMsg);
    sender.send({ t: "mm", dx: 1, dy: 1 });
    expect(log).toHaveLength(0);
  });

  it("falls back to the control stream when the datagram does not fit", () => {
    const { log, sender } = recordingWire(false);
    sender.send({ t: "mm", dx: 1, dy: 1 });
    expect(log.map((l) => l.path)).toEqual(["reliable"]);
    const big = recordingWire();
    big.sender.send({ t: "gp", i: 0, buttons: [], axes: [] });
    big.sender.send({ t: "gp", i: 0, buttons: [], axes: new Array(400).fill(0.123456789) });
    expect(big.log.map((l) => l.path)).toEqual(["reliable", "reliable"]);
  });
});

describe("WebTransportMedia input and ping", () => {
  const NO_SINK: MediaSink = { config: () => {}, unit: () => {}, pyrowave: () => {}, end: () => {} };
  function connected(sink: MediaSink = NO_SINK, now?: () => number) {
    const agent = new FakeAgent();
    agent.replies = [[helloAck(0, avcC())]];
    const t = new WebTransportMedia({
      sessionId: "s1",
      coords: COORDS,
      mintToken: async () => COORDS,
      createWebTransport: agent.create,
      sleep: async () => {},
      now,
    });
    return { agent, t, up: t.connect(sink) };
  }

  it("writes input on the control stream as {type:input,event} and on the datagram channel as 0x03 + JSON", async () => {
    const { agent, t, up } = connected();
    await up;
    const key = { t: "k", code: 30, pressed: false };
    t.input.reliable(key);
    expect(t.input.datagram(Uint8Array.from([CHANNEL_INPUT, 0x7b, 0x7d]))).toBe(true);
    await flush();
    expect(agent.sent("input")).toEqual([{ type: "input", event: key }]);
    expect(agent.datagramsSent.map((d) => Array.from(d))).toEqual([[3, 0x7b, 0x7d]]);
    t.close();
  });

  it("refuses a datagram over the 1148-byte floor and any input before the connection is up", async () => {
    const { t, up } = connected();
    expect(t.input.datagram(new Uint8Array(10))).toBe(false);
    await up;
    expect(t.input.datagram(new Uint8Array(1148))).toBe(true);
    expect(t.input.datagram(new Uint8Array(1149))).toBe(false);
    t.close();
  });

  it("combines three blocked relative moves into one datagram when the writer drains", async () => {
    const { agent, t, up } = connected();
    await up;
    const sender = webTransportInputSender(t.input);
    const scroll = { t: "ms", dx: 0, dy: 120 };
    const move = { t: "mm", dx: 1, dy: 2, seq: 17, tc: 10 };
    const datagrams = () => agent.datagramsSent.map((d) => JSON.parse(text(d.subarray(1))));
    try {
      agent.hold = "datagram-write";
      sender.send(scroll); // fills the writer's single slot
      sender.send(move);
      sender.send(Object.assign(move, { dx: 3, dy: -4, seq: 18, tc: 20 }));
      sender.send({ t: "mm", dx: -5, dy: 6, seq: 19 });
      Object.assign(move, { dx: 100, dy: 100 }); // capture reuses its relative-motion object
      await flush();
      expect(datagrams()).toEqual([scroll]);
      expect(agent.sent("input")).toEqual([]);

      agent.hold = null;
      agent.release();
      await flush();
      expect(datagrams()).toEqual([scroll, { t: "mm", dx: -1, dy: 4, seq: 19, tc: 20 }]);
      expect(agent.sent("input")).toEqual([]);
    } finally {
      sender.dispose();
      agent.hold = null;
      agent.release();
      await t.close();
    }
  });

  it.each([
    { t: "mb", button: 272, pressed: true },
    { t: "k", code: 30, pressed: true },
    { t: "ms", dx: 0, dy: 120 },
    { t: "gp", i: 0, buttons: [], axes: [1, 0] },
    { t: "ma", x: 0.3, y: 0.4 },
  ])("sends blocked relative motion on the control stream before $t", async (event) => {
    const { agent, t, up } = connected();
    await up;
    const sender = webTransportInputSender(t.input);
    const scroll = { t: "ms", dx: 0, dy: -120 };
    const rest = { t: "gp", i: 0, buttons: [], axes: [0, 0] };
    const move = { t: "mm", dx: 1, dy: 2 };
    try {
      sender.send(rest); // the next gamepad event only changes a stick
      agent.hold = "datagram-write";
      sender.send(scroll);
      sender.send(move);
      sender.send(event);
      await flush();
      expect(agent.sent("input").map((m) => m.event)).toEqual([rest, move, event]);

      agent.hold = null;
      agent.release();
      await flush();
      expect(agent.datagramsSent.map((d) => JSON.parse(text(d.subarray(1))))).toEqual([scroll]);
    } finally {
      sender.dispose();
      agent.hold = null;
      agent.release();
      await t.close();
    }
  });

  it("sends only the newest pending ma when the datagram writer drains", async () => {
    const { agent, t, up } = connected();
    await up;
    const sender = webTransportInputSender(t.input);
    const scroll = { t: "ms", dx: 0, dy: 120 };
    const key = { t: "k", code: 30, pressed: false };
    const move = { t: "ma", x: 0.1, y: 0.2 };
    const latest = { t: "ma", x: 0.3, y: 0.4 };
    const datagrams = () => agent.datagramsSent.map((d) => JSON.parse(text(d.subarray(1))));
    try {
      agent.hold = "datagram-write";
      sender.send(scroll); // fills the writer's single slot
      sender.send(move);
      sender.send(Object.assign(move, latest));
      Object.assign(move, { x: 0.5, y: 0.6 });
      sender.send(scroll); // retains its datagram path even when full
      sender.send(key);
      await flush();
      expect(datagrams()).toEqual([scroll]);
      expect(agent.sent("input").map((m) => m.event)).toEqual([key]);

      agent.hold = null;
      agent.release();
      await flush();
      expect(datagrams()).toEqual([scroll, scroll, latest]);
    } finally {
      sender.dispose();
      agent.hold = null;
      agent.release();
      await t.close();
    }
  });

  it("sends the latest blocked absolute position before a click without replaying it as a datagram", async () => {
    const { agent, t, up } = connected();
    await up;
    const sender = webTransportInputSender(t.input);
    const before = { t: "ma", x: 0.1, y: 0.2 };
    const latest = { t: "ma", x: 0.3, y: 0.4 };
    const click = { t: "mb", button: 272, pressed: true };
    try {
      agent.hold = "datagram-write";
      sender.send(before);
      sender.send(latest);
      sender.send(click);
      await flush();
      expect(agent.sent("input").map((m) => m.event)).toEqual([latest, click]);

      agent.hold = null;
      agent.release();
      await flush();
      expect(agent.datagramsSent.map((d) => JSON.parse(text(d.subarray(1))))).toEqual([before]);
    } finally {
      sender.dispose();
      agent.hold = null;
      agent.release();
      await t.close();
    }
  });

  it("pings once a second and reports each pong's round trip", async () => {
    vi.useFakeTimers({ toFake: ["setInterval", "clearInterval"] });
    let clock = 1000;
    const rtts: number[] = [];
    const walls: (number | undefined)[] = [];
    const frames: unknown[] = [];
    const { agent, t, up } = connected({ ...NO_SINK, rtt: (ms, tw, f) => (walls.push(tw), frames.push(f), rtts.push(ms)) }, () => clock);
    await up;
    await flush();
    expect(agent.sent("ping")).toEqual([{ type: "ping", id: 1, tc: 1000 }]);

    clock = 1042;
    agent.last.control({ type: "pong", id: 1, tc: 1000, ts: 5, tw: 1762400000000 });
    await flush();
    expect(rtts).toEqual([42]);
    // The agent's wall clock rides along: it is what maps capture_us to this machine's clock (#1035).
    expect(walls).toEqual([1762400000000]);
    // An older agent's pong has no `frames` (amendment 122).
    expect(frames).toEqual([null]);

    clock = 2000;
    vi.advanceTimersByTime(1000);
    await flush();
    expect(agent.sent("ping").map((p) => [p.id, p.tc])).toEqual([[1, 1000], [2, 2000]]);
    agent.last.control({ type: "pong", id: 2, tc: 2000, ts: 6, tw: 1762400001000, frames: { captured: 60, encoded: 59 } });
    await flush();
    expect(frames).toEqual([null, { captured: 60, encoded: 59 }]);
    t.close();
    vi.advanceTimersByTime(5000);
    await flush();
    expect(agent.sent("ping")).toHaveLength(2);
  });

  it("answers the agent's ping with its fields echoed and its own clock", async () => {
    const { agent, t, up } = connected(NO_SINK, () => 777);
    await up;
    agent.last.control({ type: "ping", id: 4, ts: 998880.0, tw: 1762400003001.2 });
    await vi.waitFor(() => expect(agent.sent("pong")).toEqual([{ type: "pong", id: 4, ts: 998880.0, tw: 1762400003001.2, tc: 777 }]));
    t.close();
  });
});

describe("the ping clock", () => {
  it("is driven by a Worker, and a tick pings from the main thread", async () => {
    const made: FakeWorker[] = [];
    class FakeWorker {
      onmessage: (() => void) | null = null;
      posted: unknown[] = [];
      terminated = false;
      constructor(
        readonly url: URL,
        readonly options: WorkerOptions,
      ) {
        made.push(this);
      }
      postMessage(v: unknown) {
        this.posted.push(v);
      }
      terminate() {
        this.terminated = true;
      }
    }
    vi.stubGlobal("Worker", FakeWorker);
    const agent = new FakeAgent();
    agent.replies = [[helloAck(0, avcC())]];
    let clock = 0;
    const t = new WebTransportMedia({
      sessionId: "s1",
      coords: COORDS,
      mintToken: async () => COORDS,
      createWebTransport: agent.create,
      sleep: async () => {},
      now: () => clock,
    });
    await t.connect({ config: () => {}, unit: () => {}, pyrowave: () => {}, end: () => {} });
    await flush();
    // One for the ping, one for receiver feedback (feedback.ts).
    expect(made).toHaveLength(2);
    expect(made[0].url.pathname).toMatch(/pingWorker/);
    expect(made[0].options).toEqual({ type: "module" });
    expect(made.map((w) => w.posted)).toEqual([[1000], [50]]);
    expect(agent.sent("ping")).toHaveLength(1); // the first, at connect

    // The page's own timers are throttled; the Worker's message is what pings.
    clock = 1000;
    made[0].onmessage?.();
    clock = 2000;
    made[0].onmessage?.();
    await flush();
    expect(agent.sent("ping").map((p) => p.tc)).toEqual([0, 1000, 2000]);

    t.close();
    expect(made.map((w) => w.terminated)).toEqual([true, true]);
  });

  it("falls back to a page timer when the Worker's script fails to load, and stops it with the ticker", () => {
    vi.useFakeTimers();
    const made: { onerror: (() => void) | null; terminated: boolean }[] = [];
    vi.stubGlobal(
      "Worker",
      class {
        onerror: (() => void) | null = null;
        onmessage = null;
        terminated = false;
        constructor() {
          made.push(this);
        }
        postMessage() {}
        terminate() {
          this.terminated = true;
        }
      },
    );
    const ticks: number[] = [];
    const stop = workerTicker(1000, () => ticks.push(1));
    vi.advanceTimersByTime(3000);
    expect(ticks).toHaveLength(0); // the Worker is loading
    made[0].onerror?.(); // 404, wrong MIME type or policy
    expect(made[0].terminated).toBe(true);
    vi.advanceTimersByTime(2500);
    expect(ticks).toHaveLength(2);
    stop();
    vi.advanceTimersByTime(5000);
    expect(ticks).toHaveLength(2);

    // A failure after the ticker was stopped starts nothing.
    made.length = 0;
    const stopped = workerTicker(1000, () => ticks.push(1));
    stopped();
    made[0].onerror?.();
    vi.advanceTimersByTime(5000);
    expect(ticks).toHaveLength(2);
  });

  it("falls back to a page timer when the page may not start a Worker", () => {
    vi.useFakeTimers();
    vi.stubGlobal("Worker", class {
      constructor() {
        throw new DOMException("blocked", "SecurityError");
      }
    });
    const ticks: number[] = [];
    const stop = workerTicker(1000, () => ticks.push(1));
    vi.advanceTimersByTime(2500);
    stop();
    vi.advanceTimersByTime(5000);
    expect(ticks).toHaveLength(2);
  });
});

describe("input through the WebTransport runtime", () => {
  beforeEach(() => {
    vi.stubGlobal("requestAnimationFrame", vi.fn(() => 1));
    vi.stubGlobal("cancelAnimationFrame", vi.fn());
    vi.stubGlobal(
      "PointerEvent",
      class extends Event {
        movementX: number;
        movementY: number;
        constructor(type: string, init: EventInit & { movementX?: number; movementY?: number } = {}) {
          super(type, init);
          this.movementX = init.movementX ?? 0;
          this.movementY = init.movementY ?? 0;
        }
        getCoalescedEvents() {
          return [];
        }
      },
    );
  });

  function setup() {
    const agent = new FakeAgent();
    agent.replies = [[helloAck(0, avcC())]];
    const canvas = document.createElement("canvas");
    const presenter: Presenter = { present: () => true, destroy: () => {} };
    const callbacks = { onDisconnectSuspected: vi.fn(), onSessionTakenOver: vi.fn(), onTransportFailed: vi.fn(), onFallback: vi.fn() };
    const rt = createWebTransportRuntime({
      sessionId: "s1",
      authToken: "auth",
      coords: COORDS,
      canvas,
      callbacks,
      deps: {
        createTransport: (o) => new WebTransportMedia({ ...o, createWebTransport: agent.create, sleep: async () => {} }),
        createPresenter: async () => presenter,
        decoder: {
          createDecoder: (init) => new FakeDecoder(init) as unknown as VideoDecoder,
          isConfigSupported: async (c) => ({ supported: true, config: c }),
        },
      },
    });
    return { agent, canvas, rt };
  }

  /** Pointer Lock granted to `el`, as the browser would. */
  function lock(el: Element) {
    Object.defineProperty(document, "pointerLockElement", { value: el, configurable: true });
    document.dispatchEvent(new Event("pointerlockchange"));
  }

  it("sends a locked mouse move as a datagram, a key as control, and lifts the held key before the bye", async () => {
    const { agent, canvas, rt } = setup();
    rt.start();
    await vi.waitFor(() => expect(rt.getSnapshot().channelOpen).toBe(true));
    expect(canvas.dataset.streamW).toBe("1920");

    lock(canvas);
    expect(rt.getSnapshot()).toMatchObject({ inputCaptured: true, pointerLocked: true });
    expect(rt.isCaptured()).toBe(true);

    document.dispatchEvent(new PointerEvent("pointermove", { bubbles: true, movementX: 3, movementY: -5 }));
    document.dispatchEvent(new KeyboardEvent("keydown", { bubbles: true, code: "KeyA" }));
    await flush();
    expect(agent.datagramsSent.map((d) => [d[0], text(d.subarray(1))])).toEqual([[3, '{"t":"mm","dx":3,"dy":-5}']]);
    expect(agent.sent("input").map((m) => m.event)).toEqual([{ t: "k", code: 30, pressed: true }]);

    rt.destroy();
    await flush();
    // The held key is released through the transport, and the bye follows it.
    const order = agent.received.filter((m) => m.type === "input" || m.type === "bye").map((m) => m.type === "bye" ? "bye" : JSON.stringify(m.event));
    expect(order).toEqual([JSON.stringify({ t: "k", code: 30, pressed: true }), JSON.stringify({ t: "k", code: 30, pressed: false }), "bye"]);
  });

  it("shows the round trip in the overlay's telemetry", async () => {
    const { agent, rt } = setup();
    const snaps: TelemetrySnapshot[] = [];
    rt.registerTelemetry((s) => snaps.push(s));
    rt.start();
    await vi.waitFor(() => expect(agent.sent("ping")).toHaveLength(1));
    const { tc } = agent.sent("ping")[0];
    agent.last.control({ type: "pong", id: 1, tc, ts: 1, tw: 2 });
    await vi.waitFor(() => expect(snaps.at(-1)?.rttMs).toEqual(expect.any(Number)), { timeout: 3000 });
    expect(snaps.at(-1)!.rttMs).toBeGreaterThanOrEqual(0);
    rt.destroy();
  });

  it.each(["write", "datagram-write"] as const)("latches capture backpressure from a stalled %s", async (stage) => {
    const { agent, canvas, rt } = setup();
    const snaps: TelemetrySnapshot[] = [];
    rt.registerTelemetry((s) => snaps.push(s));
    rt.start();
    try {
      await vi.waitFor(() => expect(agent.sent("ping")).toHaveLength(1));
      lock(canvas);
      agent.hold = stage;
      if (stage === "write") {
        document.dispatchEvent(new KeyboardEvent("keydown", { bubbles: true, code: "KeyA" }));
      } else {
        document.dispatchEvent(new PointerEvent("pointermove", { bubbles: true, movementX: 3, movementY: -5 }));
      }
      await flush();
      expect(agent.reached).toBe(stage);
      document.dispatchEvent(new KeyboardEvent("keydown", { bubbles: true, code: "KeyB" }));
      agent.hold = null;
      agent.release();
      await vi.waitFor(() => expect(snaps.some((s) => s.inputMetrics?.backpressureDetected)).toBe(true), { timeout: 3000 });
      await vi.waitFor(() => expect(snaps.at(-1)?.inputMetrics?.backpressureDetected).toBe(false), { timeout: 3000 });
    } finally {
      agent.hold = null;
      agent.release();
      rt.destroy();
    }
  });
});
