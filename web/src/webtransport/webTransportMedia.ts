// MediaTransport over WebTransport: protocol/transport-webtransport.md, wt_proto 1,
// video, input, ping/pong, NACK, receiver feedback, audio and the microphone, with PyroWave
// (codec-pyrowave.md) for a client that offers it.

import {
  base64Bytes,
  CHANNEL_AUDIO,
  CHANNEL_AUDIO_RED,
  CHANNEL_FEC,
  CHANNEL_VIDEO,
  ControlDecoder,
  ControlProtocolError,
  encodeControl,
  parseAudioDatagram,
  parseFecDatagram,
  parseVideoDatagram,
  serialAfter,
  type FecRepair,
  type VideoFragment,
} from "./framing";
import { blockLayout } from "../pyrowave/bitstream";
import { PyroWaveReceiver } from "../pyrowave/receiver";
import type { WebTransportCoords } from "../api/types";
import { FEEDBACK_MS, FeedbackRecorder, MAX_REORDER_MS } from "./feedback";
import type { InputWire } from "./inputSender";
import { workerTicker, type Ticker } from "./pingTicker";
import { FrameAssembler, type Reassembled } from "./reassembly";
import {
  TransportError,
  type AudioConfig,
  type AudioStreams,
  type KeyframeReason,
  type MediaSink,
  type MediaTransport,
  type VideoConfig,
} from "./transport";

const WT_PROTO = 1;
/** A PyroWave deadline timer later than this means the page was stalled (#1635). */
const STALL_MS = 3;
/** `session_not_ready`: retry the same token after this long (§Hello). */
const NOT_READY_RETRY_MS = 250;
/** How long connect keeps retrying an agent that says it is not ready. */
export const CONNECT_DEADLINE_MS = 60_000;
/** How long connect waits for the WebTransport handshake. A host that completed it is reachable,
 *  so attempts after that (not ready, or an answer Chrome dropped) are not bounded by this: they
 *  run to {@link CONNECT_DEADLINE_MS}. Well under the loader's give-up time, so the page can fall
 *  back to WebRTC (control-api.md §Transport fallback) while the launch is still waiting. */
export const HANDSHAKE_DEADLINE_MS = 10_000;
/** One attempt's wait for its answer; the agent closes a connection with no `hello` at 5 s. */
const ANSWER_TIMEOUT_MS = 10_000;
/** How long a connection that failed without an answer gets to report its close code. */
const CLOSE_CODE_WAIT_MS = 1_000;
/** How long close() lets the `bye` leave before it closes the session regardless. */
export const BYE_FLUSH_MS = 100;
/** PWV1's 14-bit size fields: no PyroWave picture is larger on a side. */
const MAX_PYROWAVE_SIDE = 16_384;
/** The agent forces at most one IDR per 150 ms (quasar-protocol#29, item 8); asking faster is noise. */
export const KEYFRAME_SPACING_MS = 150;
/** How often loss-recovery deadlines are checked when no datagram arrives. */
export const RECOVERY_TICK_MS = 50;
/** The control plane is asked for a fresh token at most this often. */
export const REMINT_MIN_INTERVAL_MS = 10_000;
/** How long a fragment of a configuration not acknowledged yet is held (the decode stage's hold). */
export const FRAGMENT_HOLD_MS = 1_000;
/** Fragments held at once for configurations not acknowledged yet: a few PyroWave frames. */
export const MAX_HELD_FRAGMENTS = 4_096;
/** A token held this long (TTL 60 s, control-api.md) is replaced after a failed attempt. Measured
 *  on this page's monotonic clock from its arrival, never against the server's `expires_at`. */
export const TOKEN_REFRESH_AGE_MS = 45_000;

/** The client pings once a second (§Ping and pong). */
export const PING_MS = 1_000;
/** Minimum elapsed time between two `second` lateness reports: allows normal Worker timer jitter
 *  while coalescing back-to-back queued ticks after a main-thread stall (#1446). */
export const SECOND_MIN_GAP_MS = PING_MS - 50;
/** A datagram carries at least this much on any path (§Channels, "Datagram size"). */
const MAX_INPUT_DATAGRAM = 1148;

/** WebTransport close codes during connect (§Bye and error), as the refusal they stand for. */
const CLOSE_REFUSALS: Record<number, string> = {
  4400: "internal",
  4401: "auth_failed",
  4404: "session_ended",
  4410: "taken_over",
};

/** How one attempt ended. `retry`: the agent is not ready, or the connection failed with no
 *  code, which is how the agent's refusal can arrive (its teardown races the `error`
 *  message, and Chrome may fail the connection before the page reads it). */
type Answer = { kind: "ack" } | { kind: "retry" } | { kind: "refused"; code: string; detail?: string };

export interface WebTransportMediaOptions {
  sessionId: string;
  coords: WebTransportCoords;
  /** `POST /v1/sessions/{id}/transport-token`. */
  mintToken(): Promise<WebTransportCoords>;
  /** `hello.pyrowave`: this client's WebGPU device is up and its PyroWave decoder is built. */
  pyrowave?: boolean;
  /** Test seam; the browser's WebTransport otherwise. */
  createWebTransport?: (url: string, options: WebTransportOptions) => WebTransport;
  sleep?: (ms: number) => Promise<void>;
  /** Monotonic milliseconds. */
  now?: () => number;
  /** The ping's clock; a Worker's by default, so a hidden tab keeps pinging. */
  ticker?: Ticker;
}

/** `hello_ack.video` into a {@link VideoConfig}; throws on a shape it cannot use. */
export function videoConfigFrom(ack: Record<string, unknown>): VideoConfig {
  const v = ack.video as Record<string, unknown> | null | undefined;
  const configId = ack.config_id;
  if (
    !v ||
    typeof configId !== "number" ||
    typeof v.codec !== "string" ||
    typeof v.description_b64 !== "string" ||
    typeof v.width !== "number" ||
    typeof v.height !== "number"
  ) {
    throw new TransportError("internal", "hello_ack without a usable video configuration");
  }
  // The PyroWave receiver and decoder size their arrays from these.
  const side = (n: number) => Number.isInteger(n) && n >= 1 && n <= MAX_PYROWAVE_SIDE;
  if (v.codec === "pyrowave" && !(side(v.width) && side(v.height))) {
    throw new TransportError("internal", "hello_ack with a PyroWave picture size out of range");
  }
  const cs = v.color_space as Record<string, unknown> | undefined;
  return {
    configId,
    codec: v.codec,
    description: base64Bytes(v.description_b64),
    width: v.width,
    height: v.height,
    fps: typeof v.fps === "number" ? v.fps : 0,
    colorSpace: cs
      ? {
          primaries: cs.primaries as VideoColorPrimaries,
          transfer: cs.transfer as VideoTransferCharacteristics,
          matrix: cs.matrix as VideoMatrixCoefficients,
          fullRange: cs.full_range === true,
        }
      : undefined,
    ...(typeof ack.codec_switch_reason === "string" ? { switchReason: ack.codec_switch_reason } : {}),
    fec: typeof ack.fec === "string" ? ack.fec : null,
  };
}

const audioConfigFrom = (a: unknown): AudioConfig | null => {
  const o = a as Record<string, unknown> | null | undefined;
  if (!o || o.codec !== "opus" || typeof o.channels !== "number" || typeof o.sample_rate !== "number") return null;
  return { channels: o.channels, sampleRate: o.sample_rate, ptimeMs: typeof o.ptime_ms === "number" ? o.ptime_ms : 10 };
};

/** `hello_ack.audio` and `.mic`; null for a stream the host does not carry or one this client cannot use. */
export const audioStreamsFrom = (ack: Record<string, unknown>): AudioStreams => ({
  audio: audioConfigFrom(ack.audio),
  mic: audioConfigFrom(ack.mic),
});

/** Routes one connection's video fragments: PyroWave frames to their receiver, the rest to the
 *  access-unit assembler. Also the order of configurations for both. */
interface Router {
  datagram(f: VideoFragment): void;
  /** A repair datagram (§FEC), for the frame it protects. */
  repair(r: FecRepair): void;
  config(c: VideoConfig): void;
  /** `nack_miss`: the agent no longer holds those fragments. */
  miss(frameSeq: number, frags: [number, number][]): void;
  /** The assembler's release and lateness pass, with no datagram to drive it. */
  tick(): void;
  stop(): void;
}

const refused = (code: string, detail?: string): Answer => ({ kind: "refused", code, detail });
const closeDetail = (code: number, reason?: string) => `close ${code}${reason ? ` ${reason}` : ""}`;
const after = <T>(ms: number, value: T) => new Promise<T>((r) => setTimeout(() => r(value), ms));

/** `WebTransport.datagrams` in both shapes: the current spec's `writable`, and Safari's older
 *  `createWritable()` (#1403). Either direction missing means this browser cannot carry media. */
interface Datagrams {
  readable?: ReadableStream<Uint8Array>;
  writable?: WritableStream<Uint8Array>;
  createWritable?: () => WritableStream<Uint8Array>;
}

/** `message` with the sink's `decoded`, when it has one (§Feedback). */
function withDecoded<T extends object>(message: T, sink: MediaSink | null): T | (T & { decoded: number }) {
  const decoded = sink?.decoded?.() ?? null;
  return decoded === null ? message : { ...message, decoded };
}

/** The cause a browser with no datagram API at all reports (#1412). */
const NO_DATAGRAMS = "datagrams: this browser's WebTransport has no datagram API";

export class WebTransportMedia implements MediaTransport {
  private wt: WebTransport | null = null;
  private writer: WritableStreamDefaultWriter<Uint8Array> | null = null;
  private datagramWriter: WritableStreamDefaultWriter<Uint8Array> | null = null;
  private stopTickers: (() => void)[] = [];
  private pingId = 0;
  /** The sink of the current connect, for what is reported outside a read loop. */
  private sink: MediaSink | null = null;
  private lostSoFar: () => number = () => 0;
  private closed = false;
  /** Closes the attempt in flight; null once one has connected or ended. */
  private abortAttempt: (() => void) | null = null;
  /** The connected attempt's guard: off, its loops reach the sink no more. */
  private live: { on: boolean } | null = null;
  private connected = false;
  private coords: WebTransportCoords;
  /** When the current token arrived, on the monotonic clock. */
  private tokenAt: number;
  private lastMint = -Infinity;
  private lastKeyAt = -Infinity;
  private keyTimer: ReturnType<typeof setTimeout> | null = null;
  /** §Loss recovery's tick: releases and late frames wait for no datagram. */
  private recoveryTimer: ReturnType<typeof setInterval> | null = null;
  /** Fires when a NACK held for FEC falls due with no datagram to carry it. */
  private holdTimer: ReturnType<typeof setTimeout> | null = null;
  private pendingKey: KeyframeReason | null = null;
  private router: Router | null = null;
  private readonly sleep: (ms: number) => Promise<void>;
  private readonly now: () => number;

  /** Both paths are no-ops until connected. */
  readonly input: InputWire = {
    datagramState: () => this.live?.on ? this.datagramWriter : null,
    controlDesiredSize: () => this.live?.on ? this.writer?.desiredSize ?? null : null,
    reliable: (event) => this.send({ type: "input", event }),
    datagram: (bytes) => {
      const cap = Math.min(this.wt?.datagrams.maxDatagramSize ?? MAX_INPUT_DATAGRAM, MAX_INPUT_DATAGRAM);
      if (!this.datagramWriter || bytes.length > cap) return false;
      void this.datagramWriter.write(bytes).catch(() => {});
      return true;
    },
  };

  constructor(private readonly opts: WebTransportMediaOptions) {
    this.coords = opts.coords;
    this.sleep = opts.sleep ?? ((ms) => after(ms, undefined));
    this.now = opts.now ?? (() => performance.now());
    this.tokenAt = this.now();
  }

  async connect(sink: MediaSink): Promise<void> {
    this.sink = sink;
    const deadline = this.now() + CONNECT_DEADLINE_MS;
    let reminted = false;
    for (;;) {
      if (this.closed) throw new TransportError("closed");
      if (this.now() >= deadline) throw new TransportError("connect_timeout");
      const answer = await this.attempt(sink);
      if (answer.kind === "ack") return;
      if (answer.kind === "retry") {
        await this.sleep(NOT_READY_RETRY_MS);
        if (this.now() - this.tokenAt >= TOKEN_REFRESH_AGE_MS) await this.remint();
        continue;
      }
      // §Hello: on auth_failed mint a fresh token once; then give up.
      if (answer.code === "auth_failed" && !reminted && (await this.remint())) {
        reminted = true;
        continue;
      }
      throw new TransportError(answer.code, answer.detail);
    }
  }

  /** At most one request per {@link KEYFRAME_SPACING_MS}; one asked inside it is sent at its end. */
  requestKeyframe(reason: KeyframeReason): void {
    if (this.closed || !this.connected) return;
    const wait = this.lastKeyAt + KEYFRAME_SPACING_MS - this.now();
    if (wait <= 0) {
      this.lastKeyAt = this.now();
      this.send(withDecoded({ type: "keyframe_request", reason }, this.sink));
      this.sink?.keyframeRequested?.(reason);
      return;
    }
    this.pendingKey = reason;
    this.keyTimer ??= setTimeout(() => {
      this.keyTimer = null;
      const r = this.pendingKey;
      this.pendingKey = null;
      if (r) this.requestKeyframe(r);
    }, wait);
  }

  sendMic(datagram: Uint8Array): boolean {
    return this.input.datagram(datagram);
  }

  codecFallback(reason: string): void {
    if (this.closed || !this.connected) return;
    this.send({ type: "codec_fallback", reason });
  }

  /** Settles when `close()` has closed the session. */
  private closing: Promise<void> = Promise.resolve();

  private stopRecovery(): void {
    if (this.recoveryTimer !== null) clearInterval(this.recoveryTimer);
    this.recoveryTimer = null;
    if (this.holdTimer !== null) clearTimeout(this.holdTimer);
    this.holdTimer = null;
  }

  close(): Promise<void> {
    if (this.closed) return this.closing;
    this.closed = true;
    if (this.keyTimer !== null) clearTimeout(this.keyTimer);
    // Not left to `wt.closed`, which a connection that never finishes closing does not resolve.
    this.stopRecovery();
    this.router?.stop();
    this.stopPings();
    // An attempt still connecting is closed here; it sees `closed` at its next await.
    this.abortAttempt?.();
    if (this.live) this.live.on = false;
    if (this.connected) this.send({ type: "bye", reason: "client_closed" });
    // The bye is queued on the stream ahead of the close. A control stream that was reset, or one
    // that stays blocked, must not keep the session open (control-api.md §Transport fallback).
    const flushed = this.writer?.ready.catch(() => {});
    this.closing = Promise.race([flushed, after(BYE_FLUSH_MS, undefined)]).then(() => this.wt?.close({ closeCode: 0, reason: "" }));
    return this.closing;
  }

  /** A fresh token, at most once per {@link REMINT_MIN_INTERVAL_MS}; false when it is too soon. */
  private async remint(): Promise<boolean> {
    if (this.now() - this.lastMint < REMINT_MIN_INTERVAL_MS) return false;
    this.lastMint = this.now();
    try {
      this.coords = await this.opts.mintToken();
    } catch (err) {
      // A refused mint (the session is over, or no longer on WebTransport) ends the connect.
      throw new TransportError("auth_failed", err instanceof Error ? err.message : undefined);
    }
    this.tokenAt = this.now();
    return true;
  }

  /** Stops the ping and feedback tickers. */
  private stopPings(): void {
    for (const stop of this.stopTickers.splice(0)) stop();
  }

  private send(message: object): void {
    void this.writer?.write(encodeControl(message)).catch(() => {});
  }

  /** One connection and its `hello`. Every way out but `ack` closes the connection, and the
   *  attempt's own guard stops its loops from reaching `sink` afterwards. */
  private async attempt(sink: MediaSink): Promise<Answer> {
    const live = { on: true };
    const hashes = this.coords.cert_hashes.map((h) => ({
      algorithm: h.algorithm,
      value: base64Bytes(h.value),
    }));
    const options: WebTransportOptions = hashes.length ? { serverCertificateHashes: hashes } : {};
    let wt: WebTransport;
    try {
      wt = this.opts.createWebTransport
        ? this.opts.createWebTransport(this.coords.url, options)
        : new WebTransport(this.coords.url, options);
    } catch {
      return refused("connect_failed");
    }
    // A failed connection may reject `closed` without a close code.
    const closeInfo = wt.closed.catch(() => null);
    const waitForClose = () => Promise.race([closeInfo, after(CLOSE_CODE_WAIT_MS, null)]);
    const abandon = (answer: Answer, sent?: WebTransportCloseInfo): Answer => {
      live.on = false;
      // Our own close (a malformed hello_ack and the like) says why, in the close reason.
      if (answer.kind === "refused" && sent?.closeCode && !answer.detail) answer.detail = closeDetail(sent.closeCode, sent.reason);
      try {
        wt.close(sent);
      } catch {
        /* already closed */
      }
      if (this.abortAttempt === abort) this.abortAttempt = null;
      return answer;
    };
    const abort = () => void abandon(refused("closed"));
    this.abortAttempt = abort;
    /** The answer a connection that ended without a message gave, read off its close code. */
    const fromClose = async (): Promise<Answer> => {
      const info = await waitForClose();
      const code = info?.closeCode ?? null;
      return abandon(code === null || code === 0 ? { kind: "retry" } : refused(CLOSE_REFUSALS[code] ?? "internal", closeDetail(code, info?.reason)));
    };

    try {
      // A blocked UDP port can leave the handshake pending for the browser's own, longer, timeout.
      let timer: ReturnType<typeof setTimeout> | undefined;
      const ready = await Promise.race([
        wt.ready.then(() => true),
        new Promise<boolean>((r) => void (timer = setTimeout(() => r(false), HANDSHAKE_DEADLINE_MS))),
      ]).finally(() => clearTimeout(timer));
      if (!ready) return abandon(refused(this.closed ? "closed" : "connect_timeout"));
    } catch {
      // The handshake or the certificate failed (another try meets the same), or close() ended it.
      return abandon(refused(this.closed ? "closed" : "connect_failed"));
    }
    if (this.closed) return abandon(refused("closed"));

    // Some iOS builds ship WebTransport with no datagram API at all (WebKit bug 322201). Media
    // needs both directions, so no connection can be made here: say that at connect, before the
    // reader is built. A bare TypeError from the reader was neither a fallback reason nor a cause
    // the accept check could see (#1412).
    const dg = (wt as { datagrams?: Datagrams }).datagrams;
    if (!dg?.readable || !(dg.writable ?? dg.createWritable)) {
      return abandon(refused("connect_failed", NO_DATAGRAMS), { closeCode: 4400, reason: NO_DATAGRAMS });
    }

    let writer: WritableStreamDefaultWriter<Uint8Array>;
    let reader: ReadableStreamDefaultReader<Uint8Array>;
    try {
      const stream = await wt.createBidirectionalStream();
      writer = stream.writable.getWriter();
      reader = stream.readable.getReader();
      await writer.write(
        encodeControl({
          type: "hello",
          wt_proto: WT_PROTO,
          token: this.coords.token,
          session_id: this.opts.sessionId,
          client: "browser",
          // The schemes this client decodes (§FEC); the agent names one in hello_ack, or null.
          fec: ["xor"],
          // §Audio redundancy: this client takes channel 0x06, the repeat of the previous packet.
          audio_red: true,
          ...(this.opts.pyrowave ? { pyrowave: true } : {}),
        }),
      );
    } catch {
      return fromClose();
    }
    if (this.closed) return abandon(refused("closed"));

    const control = new ControlDecoder();
    const queue: Record<string, unknown>[] = [];
    const next = async (): Promise<Record<string, unknown> | null> => {
      while (queue.length === 0) {
        const { value, done } = await reader.read();
        if (done) return null;
        queue.push(...control.push(value));
      }
      return queue.shift() as Record<string, unknown>;
    };

    // Datagrams can overtake the hello_ack; the decode stage holds units by config_id, the
    // router PyroWave fragments.
    const feedback = new FeedbackRecorder(this.now());
    /** `hello_ack.retransmit_window_ms`, and the path's round trip from the pongs; until both are
     *  known, no gap is held. The round trip is smoothed as the assembler's own is: one ping spike
     *  is not the path, and its cap must not fall to 0 for a second (#1436). */
    let retransmitWindowMs = 0;
    let pathRttMs: number | null = null;
    const router = this.makeRouter(sink, live, feedback, () => retransmitWindowMs, () => pathRttMs);
    /** Set once this attempt's datagram reader has failed: `datagrams: <name>: <message>`. */
    const datagramReader = { death: null as string | null };
    void this.readDatagrams(wt, sink, router, live, feedback, datagramReader).catch((err: unknown) => {
      // No more video would arrive on this connection: end it, as a malformed control stream does.
      if (live.on) wt.close({ closeCode: 4400, reason: err instanceof Error ? err.message.slice(0, 100) : "" });
    });
    let first: Record<string, unknown> | null;
    try {
      first = await Promise.race([next(), after(ANSWER_TIMEOUT_MS, null)]);
    } catch (err) {
      if (err instanceof ControlProtocolError) return abandon(refused("internal"), { closeCode: 4400, reason: err.message });
      return fromClose();
    }
    if (this.closed) return abandon(refused("closed"));
    if (first === null) return fromClose();
    if (first.type === "error") {
      const code = typeof first.code === "string" ? first.code : "internal";
      return abandon(code === "session_not_ready" ? { kind: "retry" } : refused(code, typeof first.message === "string" ? first.message : undefined));
    }
    if (first.type !== "hello_ack") return abandon(refused("internal"), { closeCode: 4400, reason: "expected hello_ack" });
    if (first.wt_proto !== WT_PROTO) {
      void writer.write(encodeControl({ type: "bye", reason: "client_closed" })).catch(() => {});
      return abandon(refused("unsupported_version"));
    }
    let config: VideoConfig;
    try {
      config = videoConfigFrom(first);
      if (typeof first.retransmit_window_ms === "number") retransmitWindowMs = first.retransmit_window_ms;
    } catch {
      return abandon(refused("internal"), { closeCode: 4400, reason: "malformed hello_ack" });
    }

    if (this.closed) return abandon(refused("closed"));
    // Accepted, but no video can arrive on this connection: never call it connected (#1403).
    if (datagramReader.death) {
      // The browser can deliver a terminal close after the ack and the datagram read error
      // (#1478). This branch owns teardown while it waits for that close code.
      live.on = false;
      const info = await waitForClose();
      if (this.closed) return abandon(refused("closed"));
      const code = info?.closeCode ?? null;
      if (code !== null && code !== 0 && CLOSE_REFUSALS[code]) {
        return abandon(refused(CLOSE_REFUSALS[code], closeDetail(code, info?.reason)));
      }
      return abandon(refused("internal", datagramReader.death), { closeCode: 4400, reason: datagramReader.death.slice(0, 100) });
    }
    this.abortAttempt = null;
    this.wt = wt;
    this.writer = writer;
    this.connected = true;
    this.live = live;
    this.router = router;
    // Safari ships the newer spec shape: `datagrams.createWritable()` and no `writable` (#1403).
    // `writable` first, so Chrome's path is the one it always took.
    this.datagramWriter = (dg.writable ?? dg.createWritable!()).getWriter();
    sink.streams?.(audioStreamsFrom(first));
    router.config(config);
    const ping = () => this.send({ type: "ping", id: ++this.pingId, tc: this.now() });
    ping();
    const ticker = this.opts.ticker ?? workerTicker;
    // On the Worker clock too: the agent reads feedback that stops while it sends media as
    // congestion, so a hidden tab must keep reporting.
    const report = () => {
      const message = live.on ? feedback.take(this.now()) : null;
      if (message) this.send(withDecoded(message, sink));
    };
    let lastSecondAt: number | null = null;
    const second = () => {
      if (!live.on) return;
      const now = this.now();
      // A stalled main thread delivers queued Worker ticks milliseconds apart, which would sample
      // the same rolling lateness window repeatedly: report each elapsed second at most once (#1446).
      if (lastSecondAt !== null && now - lastSecondAt < SECOND_MIN_GAP_MS) return;
      lastSecondAt = now;
      ping();
      sink.second?.(feedback.lateness(now));
    };
    this.stopTickers.push(ticker(PING_MS, second), ticker(FEEDBACK_MS, report));
    void (async () => {
      try {
        for (let m = await next(); m && live.on; m = await next()) {
          // Unknown types are ignored (§Channels). bye is followed by the close.
          if (m.type === "hello_ack") router.config(videoConfigFrom(m));
          else if (m.type === "nack_miss" && typeof m.frame_seq === "number" && Array.isArray(m.frags)) {
            router.miss(m.frame_seq, m.frags as [number, number][]);
          } else if (m.type === "pong" && typeof m.tc === "number") {
            const rtt = Math.max(0, this.now() - m.tc);
            // A longer sample at most doubles the estimate and a shorter one is averaged in at 1/8,
            // as the assembler's round trip is: a spike from one ping does not shrink the window.
            // Floored at 1 ms so a 0 ms first pong cannot trap 2 * pathRttMs at 0 on later growth.
            const sample = Math.max(1, rtt);
            pathRttMs = pathRttMs === null ? sample : sample > pathRttMs ? Math.min(sample, 2 * pathRttMs) : (7 * pathRttMs + sample) / 8;
            sink.rtt?.(rtt, typeof m.tw === "number" ? m.tw : undefined);
          }
          else if (m.type === "ping") {
            this.send({ type: "pong", id: m.id, ts: m.ts, tw: m.tw, tc: this.now() });
          }
        }
      } catch (err) {
        // A malformed stream, or a re-sent hello_ack this page cannot use: the connection is over.
        wt.close({ closeCode: 4400, reason: err instanceof Error ? err.message.slice(0, 100) : "" });
      }
    })();
    // Release and lateness must not wait for the next datagram: a still picture may send none.
    this.recoveryTimer = setInterval(() => {
      if (live.on && !this.closed) router.tick();
    }, RECOVERY_TICK_MS);
    void wt.closed.then(
      (info) => {
        this.stopRecovery();
        this.stopPings();
        sink.end({ code: info.closeCode ?? null, reason: info.reason ?? "" });
      },
      (err: unknown) => {
        this.stopRecovery();
        this.stopPings();
        sink.end({ code: null, reason: err instanceof Error ? err.message : "" });
      },
    );
    return { kind: "ack" };
  }

  private async readDatagrams(
    wt: WebTransport,
    sink: MediaSink,
    router: Router,
    live: { on: boolean },
    feedback: FeedbackRecorder,
    died: { death: string | null },
  ): Promise<void> {
    let reader: ReadableStreamDefaultReader<Uint8Array>;
    try {
      reader = wt.datagrams.readable.getReader();
    } catch (err) {
      // No reader, so no media: record it for the accept check, as a failed read does (#1412).
      died.death = `datagrams: ${err instanceof Error ? `${err.name}: ${err.message}` : String(err)}`;
      throw new Error(died.death);
    }
    for (;;) {
      let read: ReadableStreamReadResult<Uint8Array>;
      try {
        read = await reader.read();
      } catch (err) {
        died.death = `datagrams: ${err instanceof Error ? `${err.name}: ${err.message}` : String(err)}`;
        // E.g. Safari fails this reader when the agent closes a not-ready session, ahead of that
        // close and its error message (#1403): the session's own answer or close decides, not this.
        if (await Promise.race([wt.closed.then(() => true, () => true), after(CLOSE_CODE_WAIT_MS, false)])) {
          router.stop();
          return;
        }
        throw new Error(died.death);
      }
      const { value, done } = read;
      if (done || !live.on) {
        router.stop();
        return;
      }
      feedback.record(value as Uint8Array, this.now());
      const channel = (value as Uint8Array)[0];
      // §Audio redundancy: a `0x06` copy is the packet it repeats, so it takes the same path —
      // audioOut drops it by `packet_seq` if that packet was already taken.
      if (channel === CHANNEL_AUDIO || channel === CHANNEL_AUDIO_RED) {
        const packet = parseAudioDatagram(value as Uint8Array);
        if (packet) sink.audio?.(packet);
        continue;
      }
      if (channel === CHANNEL_FEC) {
        const repair = parseFecDatagram(value as Uint8Array);
        if (repair) router.repair(repair);
        continue;
      }
      if (channel === CHANNEL_VIDEO) sink.videoDatagram?.();
      const frag = parseVideoDatagram(value as Uint8Array);
      if (!frag) continue; // another channel, or malformed: dropped (§Channels)
      router.datagram(frag);
    }
  }

  private makeRouter(
    sink: MediaSink,
    live: { on: boolean },
    feedback: FeedbackRecorder,
    retransmitWindowMs: () => number,
    pathRttMs: () => number | null,
  ): Router {
    const assembler = new FrameAssembler(this.now, (now) => feedback.reorderMs(now), pathRttMs);
    const configs = new Map<number, VideoConfig>();
    let latest: number | null = null;
    // A held first NACK reaches the agent one frame interval (until a later datagram shows the gap),
    // the hold and a round trip after the fragment was sent: all inside the retransmit window.
    feedback.capMs = () => {
      const fps = (latest !== null && configs.get(latest)?.fps) || 60;
      return Math.min(MAX_REORDER_MS, retransmitWindowMs() - (pathRttMs() ?? Infinity) - 1000 / fps);
    };
    let pyro: PyroWaveReceiver | null = null;
    /** What the PyroWave receivers already replaced counted lost. */
    let pyroLost = 0;
    /** Pending-cap drops the PyroWave receivers already replaced counted (#1635). */
    let pyroPendingDrops = 0;
    let reported = 0;
    let reportedPendingDrops = 0;
    /** Amendment 85: the fragments FEC has rebuilt so far, as last reported. */
    let reportedRepaired = 0;
    const reportRepaired = () => {
      const n = assembler.repaired;
      if (n !== reportedRepaired) sink.repaired?.((reportedRepaired = n));
    };
    // PyroWave loss is never NACKed, so it is reported as its frames close.
    const reportLost = () => {
      const n = this.lostSoFar();
      if (n !== reported) sink.lost?.((reported = n));
    };
    const reportPendingDrops = () => {
      const n = pyroPendingDrops + (pyro?.pendingDrops ?? 0);
      if (n !== reportedPendingDrops) sink.pyrowavePendingDrops?.((reportedPendingDrops = n));
    };
    let held: { f: VideoFragment; at: number }[] = [];
    let timer: ReturnType<typeof setTimeout> | null = null;
    let armedAt: number | null = null;
    const stop = () => {
      if (timer !== null) clearTimeout(timer);
      timer = null;
      armedAt = null;
    };
    // One timer, at the PyroWave receiver's next frame deadline; re-armed only when that moves,
    // not per datagram (a 1080p frame is ~380 of them).
    const arm = (deferBy?: number) => {
      const at = pyro?.nextDeadline() ?? null;
      if (at === armedAt) return;
      stop();
      if (at === null || !live.on) return;
      armedAt = at;
      timer = setTimeout(() => {
        timer = null;
        armedAt = null;
        // Reads queued behind a stall have not run yet: closing now would count datagrams the
        // page is about to read as lost. Wait once more, four frames: a timer due in the future
        // runs after reads already posted, and the lab needed four frames for the backlog to drain
        // (#1635; one frame left 20-45 % of the loss). Only a stalled frame pays it.
        const frame = pyro?.frameMs ?? 0;
        if (deferBy === undefined && this.now() - at > STALL_MS) return arm(4 * frame);
        const closed = live.on ? pyro?.due(this.now()) : null;
        if (closed) sink.pyrowave(closed);
        reportLost();
        arm();
      }, deferBy ?? Math.max(0, at - this.now()));
    };
    // codec-pyrowave.md §Loss: a PyroWave frame never reaches the assembler, so it is never
    // NACKed or declared late; its losses are concealed by the decoder.
    const datagram = (f: VideoFragment) => {
      const c = configs.get(f.configId);
      if (c?.codec === "pyrowave") {
        const r =
          pyro?.configId === c.configId
            ? pyro
            : ((pyroLost += pyro?.lost ?? 0),
              (pyroPendingDrops += pyro?.pendingDrops ?? 0),
              (pyro = new PyroWaveReceiver(c.configId, blockLayout(c.width, c.height).totalBlocks, 1000 / (c.fps || 60))));
        // No `due` here: the timer closes frames and defers after a stall, so a tail read late lands.
        const done = r.push(f, this.now());
        if (done) sink.pyrowave(done);
        reportLost();
        reportPendingDrops();
        arm();
        return;
      }
      // A PyroWave fragment must never reach the assembler, so a client that offered PyroWave
      // holds the fragments of a configuration it has no hello_ack for yet.
      if (!c && this.opts.pyrowave && (latest === null || serialAfter(f.configId, latest, 8))) {
        const at = this.now();
        held = held.filter((h) => at - h.at < FRAGMENT_HOLD_MS);
        if (held.length < MAX_HELD_FRAGMENTS) held.push({ f, at });
        return;
      }
      this.recovered(assembler.push(f), sink);
      // A held repair a video fragment completes is rebuilt here, not on a repair datagram.
      reportRepaired();
    };
    const config = (c: VideoConfig) => {
      configs.delete(c.configId);
      configs.set(c.configId, c);
      if (configs.size > 16) configs.delete(configs.keys().next().value as number);
      latest = c.configId;
      sink.config(c);
      const replay = held.filter((h) => h.f.configId === c.configId);
      held = held.filter((h) => serialAfter(h.f.configId, c.configId, 8));
      for (const h of replay) datagram(h.f);
    };
    const miss = (frameSeq: number, frags: [number, number][]) => this.recovered(assembler.miss(frameSeq, frags), sink);
    const tick = () => this.recovered(assembler.tick(), sink);
    // PyroWave frames never reach the assembler, so a repair for one finds no frame and is dropped.
    const repair = (r: FecRepair) => {
      this.recovered(assembler.repair(r), sink);
      reportRepaired();
    };
    this.lostSoFar = () => assembler.lost + pyroLost + (pyro?.lost ?? 0);
    return { datagram, repair, config, miss, tick, stop };
  }

  /** §Loss recovery: NACKs out, a keyframe asked for a late frame, whole units to the sink. */
  private recovered({ units, nacks, needKeyframe, wakeMs }: Reassembled, sink: MediaSink): void {
    if (wakeMs !== undefined && this.holdTimer === null) {
      this.holdTimer = setTimeout(() => {
        this.holdTimer = null;
        if (this.live?.on && !this.closed) this.router?.tick();
      }, wakeMs);
    }
    for (const n of nacks) this.send({ type: "nack", frame_seq: n.frameSeq, frags: n.frags });
    if (nacks.length) sink.lost?.(this.lostSoFar());
    if (needKeyframe) this.requestKeyframe("late");
    for (const u of units) sink.unit(u);
  }
}
