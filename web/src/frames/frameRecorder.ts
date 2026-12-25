// Per-frame client records (`?frames=1`): one 28-byte record per video frame in a ring allocated
// once, uploaded when the stream has ended. The layout, the limits and the meaning of every field
// are control-api.md's, POST /v1/sessions/{id}/trace/frames; the control plane's reader is
// internal/session/frames_handler.go. While the stream runs this only writes numbers: no
// allocation, no serialization, no request.

import { randomUuidV4 } from "../webrtc/capability";
import { isFrameRecordingEnabled } from "./framesFlag";

export type FrameTransport = "webtransport" | "webrtc";

export const RECORD_BYTES = 28;
/** 256 KiB of whole records: the most one chunk may carry. */
export const CHUNK_RECORDS = 9362;
/** Half of what one session may hold and the server takes back to back (16 chunks): a WebTransport
 *  recording and the WebRTC one after a fallback. 2 MiB: 10 minutes at 120 fps, 20 at 60. */
export const RING_CHUNKS = 8;

const NONE16 = 0xffff;
const NONE32 = 0xffffffff;
const NONE8 = 0xff;
const KEYFRAME = 1;
const INCOMPLETE = 2;
const OVERDRAWN = 4;
const HIDDEN = 8;
/** How far back a decode or present looks for its frame. */
const LOOKBACK = 64;
/** Both bases sit this far before the recording: a frame can have arrived, or been captured, before
 *  the first one it is told of. */
const MARGIN_MS = 10_000;

/** A measured value never reads as "not measured": it stops one below it. */
const u32 = (v: number) => Math.min(NONE32 - 1, Math.max(0, Math.round(v)));
const u16 = (v: number) => Math.min(NONE16 - 1, Math.max(0, Math.round(v)));
const u8 = (v: number) => Math.min(NONE8 - 1, v);

/** The fields read off requestVideoFrameCallback's metadata; a browser may leave any of them out. */
export type FrameMetadata = Partial<
  Pick<
    VideoFrameCallbackMetadata,
    "presentedFrames" | "expectedDisplayTime" | "presentationTime" | "receiveTime" | "rtpTimestamp" | "processingDuration"
  >
>;

export interface RecorderClock {
  /** `performance.now()`. */
  now(): number;
  /** The clock the session's host offset is measured against (`Date.now()`). */
  epoch(): number;
  hidden(): boolean;
}

const pageClock: RecorderClock = {
  now: () => performance.now(),
  epoch: () => Date.now(),
  hidden: () => typeof document !== "undefined" && document.visibilityState === "hidden",
};

export class FrameRecorder {
  private readonly ring: DataView;
  /** Records ever written; the ring holds the last `capacity` of them. */
  private written = 0;
  private readonly startMs: number;
  private baseCaptureUs: number | null = null;
  private lastSeq: number | null = null;
  /** The drawn frame no display frame has shown yet. */
  private drawn: number | null = null;

  constructor(
    readonly transport: FrameTransport,
    private readonly clock: RecorderClock = pageClock,
    private readonly capacity = RING_CHUNKS * CHUNK_RECORDS,
  ) {
    this.ring = new DataView(new ArrayBuffer(capacity * RECORD_BYTES));
    this.startMs = clock.now() - MARGIN_MS;
  }

  /** `MediaSink.frameClosed`: a WebTransport frame is whole, or given up. */
  readonly closed = (
    wireSeq: number, captureUs: number, keyframe: boolean, complete: boolean,
    firstMs: number, lastMs: number, bytes: number, lost: number, repaired: number,
  ): void => {
    // Unwrapped from the latest, either way: frames can close out of order.
    const last = this.lastSeq ?? wireSeq + 0x10000;
    const seq = last + (((wireSeq - last + 0x8000) & 0xffff) - 0x8000);
    this.lastSeq = Math.max(last, seq);
    this.baseCaptureUs ??= captureUs - MARGIN_MS * 1000;
    const at = this.record(seq, this.captureKey(captureUs), firstMs);
    this.ring.setUint16(at + 12, u16((lastMs - firstMs) * 10), true);
    this.ring.setUint32(at + 20, u32(bytes), true);
    this.ring.setUint8(at + 24, u8(lost));
    this.ring.setUint8(at + 25, u8(repaired));
    this.flag(at, (keyframe ? KEYFRAME : 0) | (complete ? 0 : INCOMPLETE));
  };

  decodeIn(captureUs: number): void {
    const at = this.find(captureUs);
    if (at !== null) this.ring.setUint16(at + 14, this.sinceArrival(at, this.clock.now()), true);
  }

  decodeOut(captureUs: number): void {
    const at = this.find(captureUs);
    if (at === null) return;
    const from = this.ring.getUint16(at + 14, true);
    const to = this.sinceArrival(at, this.clock.now());
    // Not handed on, or an end so late that the length is unknown.
    if (from >= NONE16 - 1 || to >= NONE16 - 1) return;
    this.ring.setUint16(at + 16, u16(to - from), true);
  }

  /** The frame was drawn; the next `displayed` shows it, unless a later one is drawn over it first. */
  presented(captureUs: number): void {
    if (this.drawn !== null) this.flag(this.drawn, OVERDRAWN);
    this.drawn = this.find(captureUs);
  }

  displayed(displayMs: number): void {
    if (this.drawn !== null) this.ring.setUint16(this.drawn + 18, this.sinceArrival(this.drawn, displayMs), true);
    this.drawn = null;
  }

  /** One WebRTC frame, from the video element. A browser that reports no `receiveTime` records nothing. */
  readonly webrtc = (m: FrameMetadata): void => {
    if (typeof m.receiveTime !== "number") return;
    const at = this.record(m.presentedFrames ?? NONE32, m.rtpTimestamp ?? NONE32, m.receiveTime);
    if (typeof m.processingDuration === "number") this.ring.setUint16(at + 16, u16(m.processingDuration * 10_000), true);
    const shownMs = m.expectedDisplayTime ?? m.presentationTime;
    if (typeof shownMs === "number") this.ring.setUint16(at + 18, this.sinceArrival(at, shownMs), true);
  };

  /** The request bodies, oldest record first; each is built when it is asked for. A frame that still
   *  closes meanwhile is left out. */
  *chunks(): Generator<Record<string, unknown>> {
    const written = this.written;
    const held = Math.min(written, this.capacity);
    const oldest = written - held;
    // From the epoch clock as it is now: the session's host offset was last measured against that.
    const baseUnixMs = this.clock.epoch() - (this.clock.now() - this.startMs);
    const chunks = Math.ceil(held / CHUNK_RECORDS);
    const view = randomUuidV4();
    for (let chunk = 0; chunk < chunks; chunk++) {
      const from = oldest + chunk * CHUNK_RECORDS;
      const count = Math.min(CHUNK_RECORDS, written - from);
      const start = from % this.capacity;
      const first = Math.min(count, this.capacity - start);
      const out = new Uint8Array(count * RECORD_BYTES);
      out.set(new Uint8Array(this.ring.buffer, start * RECORD_BYTES, first * RECORD_BYTES));
      out.set(new Uint8Array(this.ring.buffer, 0, (count - first) * RECORD_BYTES), first * RECORD_BYTES);
      yield {
        client: "browser",
        view,
        v: 1,
        transport: this.transport,
        base_unix_ms: baseUnixMs,
        ...(this.baseCaptureUs === null ? {} : { base_capture_us: this.baseCaptureUs }),
        chunk,
        chunks,
        overwritten: oldest,
        record_bytes: RECORD_BYTES,
        data: base64(out),
      };
    }
  }

  /** Starts the next record, over the oldest once the ring is full; returns where it is. */
  private record(seq: number, key: number, arrivalMs: number): number {
    const at = (this.written++ % this.capacity) * RECORD_BYTES;
    if (this.drawn === at) this.drawn = null;
    this.ring.setUint32(at, seq, true);
    this.ring.setUint32(at + 4, key, true);
    this.ring.setUint32(at + 8, u32((arrivalMs - this.startMs) * 10), true);
    for (let i = 12; i < 24; i += 4) this.ring.setUint32(at + i, NONE32, true);
    this.ring.setUint16(at + 24, NONE16, true);
    this.ring.setUint16(at + 26, this.clock.hidden() ? HIDDEN : 0, true);
    return at;
  }

  private flag(at: number, bits: number): void {
    this.ring.setUint16(at + 26, this.ring.getUint16(at + 26, true) | bits, true);
  }

  private sinceArrival(at: number, ms: number): number {
    return u16((ms - this.startMs) * 10 - this.ring.getUint32(at + 8, true));
  }

  private captureKey(captureUs: number): number {
    const key = Math.round((captureUs - (this.baseCaptureUs ?? captureUs)) / 100);
    return key < 0 ? NONE32 : u32(key);
  }

  /** The record of the frame captured then, among the latest; null when it has none. */
  private find(captureUs: number): number | null {
    const key = this.captureKey(captureUs);
    if (key === NONE32) return null;
    for (let i = this.written - 1; i >= Math.max(0, this.written - LOOKBACK, this.written - this.capacity); i--) {
      const at = (i % this.capacity) * RECORD_BYTES;
      if (this.ring.getUint32(at + 4, true) === key) return at;
    }
    return null;
  }
}

function base64(bytes: Uint8Array): string {
  let bin = "";
  // In slices: a call takes a bounded number of arguments.
  for (let i = 0; i < bytes.length; i += 0x8000) bin += String.fromCharCode(...bytes.subarray(i, i + 0x8000));
  return btoa(bin);
}

/** A page view's recordings: one ring per transport, kept across the runtimes it builds, so that a
 *  re-seat or a fallback mid-session uploads nothing. */
export class FrameRecordings {
  private recorders: FrameRecorder[] = [];

  constructor(private readonly post: typeof fetch = (...a) => fetch(...a)) {}

  recorder(transport: FrameTransport): FrameRecorder {
    let r = this.recorders.find((x) => x.transport === transport);
    if (!r) this.recorders.push((r = new FrameRecorder(transport)));
    return r;
  }

  /** The stream is over: sends what was recorded, once. Best effort; the first refusal ends it. */
  async upload(sessionId: string, token: string): Promise<void> {
    const recorders = this.recorders;
    this.recorders = [];
    try {
      for (const r of recorders) {
        for (const body of r.chunks()) {
          const res = await this.post(`/v1/sessions/${sessionId}/trace/frames`, {
            method: "POST",
            headers: { "Content-Type": "application/json", Authorization: `Bearer ${token}` },
            body: JSON.stringify(body),
          });
          if (!res.ok) throw new Error(`HTTP ${res.status}`);
        }
      }
    } catch (err) {
      console.warn("frames: records not uploaded:", err);
    }
  }
}

/** Null, and nothing allocated, unless the page asked to record. */
export const frameRecordings = (): FrameRecordings | null => (isFrameRecordingEnabled() ? new FrameRecordings() : null);
