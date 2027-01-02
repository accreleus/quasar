import { afterEach, describe, expect, it, vi } from "vitest";
import { CHUNK_RECORDS, FrameRecorder, frameRecordings, FrameRecordings, RECORD_BYTES, RING_CHUNKS } from "./frameRecorder";
import { FRAMES_STORAGE_KEY, isFrameRecordingEnabled } from "./framesFlag";

const CAPTURE = 1_735_689_600_000_000;
const EPOCH = 1_735_689_600_000;
/** The recorder's start in `arrival` units: its base is 10 s earlier. */
const START = 100_000;
const NONE16 = 0xffff;
const NONE32 = 0xffffffff;

function recorder(transport: "webtransport" | "webrtc" = "webtransport", capacity?: number) {
  /** `mono` starts at 1000, which is EPOCH; `step` is how far the epoch clock has moved from it since. */
  const clock = { mono: 1_000, step: 0, hidden: false };
  const r = new FrameRecorder(transport, { now: () => clock.mono, epoch: () => EPOCH + clock.mono - 1_000 + clock.step, hidden: () => clock.hidden }, capacity);
  /** A whole frame of `seq`, captured `seq` ms after the base, its only datagram arriving at `at`. */
  const frame = (seq: number, at = clock.mono) => r.closed(seq, CAPTURE + seq * 1_000, false, true, at, at, 100, 0, 0);
  return { r, clock, frame };
}

const bytesOf = (chunk: Record<string, unknown>) => Uint8Array.from(atob(chunk.data as string), (c) => c.charCodeAt(0));

function records(r: FrameRecorder) {
  return [...r.chunks()].flatMap((c) => {
    const b = bytesOf(c);
    const v = new DataView(b.buffer);
    return Array.from({ length: b.length / RECORD_BYTES }, (_, i) => {
      const at = i * RECORD_BYTES;
      return {
        seq: v.getUint32(at, true), key: v.getUint32(at + 4, true), arrival: v.getUint32(at + 8, true),
        lastArrival: v.getUint16(at + 12, true), decodeIn: v.getUint16(at + 14, true), decode: v.getUint16(at + 16, true),
        present: v.getUint16(at + 18, true), size: v.getUint32(at + 20, true), lost: b[at + 24], repaired: b[at + 25],
        flags: v.getUint16(at + 26, true),
      };
    });
  });
}

afterEach(() => {
  localStorage.clear();
  vi.restoreAllMocks();
});

describe("the ?frames=1 flag", () => {
  it("is off unless asked for, and the URL beats the sticky flag", () => {
    expect(isFrameRecordingEnabled("", null)).toBe(false);
    expect(isFrameRecordingEnabled("?bench=1", null)).toBe(false);
    expect(isFrameRecordingEnabled("?frames=1", null)).toBe(true);
    expect(isFrameRecordingEnabled("", "1")).toBe(true);
    expect(isFrameRecordingEnabled("?frames=0", "1")).toBe(false);
  });

  it("makes no recordings, so no ring, while it is off", () => {
    expect(frameRecordings()).toBeNull();
    localStorage.setItem(FRAMES_STORAGE_KEY, "1");
    expect(frameRecordings()).not.toBeNull();
  });
});

describe("FrameRecorder on WebTransport", () => {
  // The same bytes are read back by TestDecodeFramesReadsTheBrowsersBytes (internal/session/frames_test.go).
  it("writes the wire's 28 bytes", () => {
    const { r, clock } = recorder();
    clock.hidden = true;
    r.closed(7, CAPTURE, true, true, 1_020, 1_021.2, 41_822, 0, 1);
    clock.mono = 1_021.3;
    r.decodeIn(CAPTURE);
    clock.mono = 1_024.1;
    r.decodeOut(CAPTURE);
    r.presented(CAPTURE);
    r.displayed(1_029.6);
    clock.mono = 1_030;
    const [chunk] = r.chunks();
    expect(Array.from(bytesOf(chunk), (b) => b.toString(16).padStart(2, "0")).join("")).toBe(
      "07000100a0860100688701000c000d001c0060005ea3000000010900",
    );
    expect(chunk).toMatchObject({
      v: 1, transport: "webtransport", base_unix_ms: EPOCH - 10_000, base_capture_us: CAPTURE - 10_000_000,
      chunk: 0, chunks: 1, overwritten: 0, record_bytes: RECORD_BYTES,
    });
  });

  it("leaves what was not measured as all bits set, and never writes that for a measured value", () => {
    const { r, clock } = recorder();
    r.closed(1, CAPTURE, false, false, 1_000, 1_000, 100, 300, 0);
    r.closed(2, CAPTURE + 1_000, false, true, 1_000, 1_000, 100, 0, 0);
    r.presented(CAPTURE + 1_000);
    clock.mono = 9_000;
    r.displayed(9_000);
    const [given, late] = records(r);
    expect(given).toMatchObject({ decodeIn: NONE16, decode: NONE16, present: NONE16, lost: 254, repaired: 0, flags: 2 });
    expect(late.present).toBe(NONE16 - 1);
  });

  it("leaves a decode that ended too late to time unmeasured", () => {
    const { r, clock, frame } = recorder();
    frame(1);
    r.decodeIn(CAPTURE + 1_000);
    clock.mono = 9_000;
    r.decodeOut(CAPTURE + 1_000);
    expect(records(r)[0]).toMatchObject({ decodeIn: 0, decode: NONE16 });
  });

  it("unwraps the frame number across 65535, frames closing out of order included", () => {
    const { r, frame } = recorder();
    for (const seq of [65_534, 0, 65_535, 1]) frame(seq);
    const seqs = records(r).map((x) => x.seq);
    expect(seqs.map((s) => s - seqs[0])).toEqual([0, 2, 1, 3]);
  });

  it("gives the display frame to the last frame drawn before it; the one under it is overdrawn", () => {
    const { r, frame } = recorder();
    frame(1);
    frame(2);
    r.presented(CAPTURE + 1_000);
    r.presented(CAPTURE + 2_000);
    r.displayed(1_010);
    r.displayed(1_020); // nothing new was drawn
    const [under, shown] = records(r);
    expect([under.present, under.flags]).toEqual([NONE16, 4]);
    expect([shown.present, shown.flags]).toEqual([100, 0]);
  });

  it("ignores a decode or a present of a frame it has no record of", () => {
    const { r, frame } = recorder();
    r.decodeIn(CAPTURE);
    frame(1);
    r.decodeOut(CAPTURE + 1_000); // never handed to the decoder here
    r.presented(CAPTURE + 9_000);
    r.displayed(1_010);
    expect(records(r)).toEqual([expect.objectContaining({ decodeIn: NONE16, decode: NONE16, present: NONE16, flags: 0 })]);
  });
});

describe("FrameRecorder on WebRTC", () => {
  it("records what the video element reports, keyed by the RTP timestamp", () => {
    const { r } = recorder("webrtc");
    r.webrtc({ presentedFrames: 3, rtpTimestamp: 90_000, receiveTime: 1_005, processingDuration: 0.0042, expectedDisplayTime: 1_021 });
    expect(records(r)).toEqual([
      { seq: 3, key: 90_000, arrival: START + 50, lastArrival: NONE16, decodeIn: NONE16, decode: 42, present: 160, size: NONE32, lost: 255, repaired: 255, flags: 0 },
    ]);
    const [chunk] = r.chunks();
    expect(chunk).toMatchObject({ transport: "webrtc" });
    expect(chunk).not.toHaveProperty("base_capture_us");
  });

  it("keeps a frame that arrived before the recorder was made in its place", () => {
    const { r } = recorder("webrtc");
    r.webrtc({ presentedFrames: 1, receiveTime: 900, expectedDisplayTime: 1_010 });
    expect(records(r)[0]).toMatchObject({ arrival: START - 1_000, present: 1_100 });
  });

  it("records no frame with no arrival, and leaves out what else the browser does", () => {
    const { r } = recorder("webrtc");
    r.webrtc({ presentedFrames: 1, expectedDisplayTime: 1_010 });
    r.webrtc({ receiveTime: 1_005 });
    r.webrtc({ receiveTime: 1_005, presentationTime: 1_015 });
    expect(records(r).map((x) => [x.seq, x.key, x.decode, x.present])).toEqual([
      [NONE32, NONE32, NONE16, NONE16],
      [NONE32, NONE32, NONE16, 100],
    ]);
  });
});

describe("the ring", () => {
  it("overwrites the oldest first, says how many, and uploads oldest first", () => {
    const { r, frame } = recorder("webtransport", 4);
    for (let seq = 1; seq <= 6; seq++) frame(seq, 1_000 + seq);
    expect(records(r).map((x) => x.arrival)).toEqual([30, 40, 50, 60].map((a) => START + a));
    expect([...r.chunks()].map((c) => c.overwritten)).toEqual([2]);
  });

  it("gives a frame that took a drawn one's slot none of its display", () => {
    const { r, frame } = recorder("webtransport", 2);
    frame(1);
    r.presented(CAPTURE + 1_000);
    frame(2);
    frame(3); // over frame 1
    r.displayed(1_010);
    expect(records(r).map((x) => [x.present, x.flags])).toEqual([[NONE16, 0], [NONE16, 0]]);
  });

  it("counts from the epoch clock as it is at the upload", () => {
    const { r, clock, frame } = recorder();
    frame(1);
    clock.mono = 61_000;
    clock.step = 250;
    expect([...r.chunks()].map((c) => c.base_unix_ms)).toEqual([EPOCH - 10_000 + 250]);
  });

  it("uploads what it held when the upload began, whatever still closes", () => {
    const { r, frame } = recorder("webtransport", CHUNK_RECORDS + 10);
    for (let i = 0; i < CHUNK_RECORDS + 2; i++) frame(i);
    const upload = r.chunks();
    const first = upload.next().value as Record<string, unknown>;
    for (let i = 0; i < 5; i++) frame(CHUNK_RECORDS + 2 + i);
    const second = upload.next().value as Record<string, unknown>;
    expect([first, second].map((c) => bytesOf(c).length / RECORD_BYTES)).toEqual([CHUNK_RECORDS, 2]);
    expect(upload.next().done).toBe(true);
  });

  it("is 2 MiB, and uploads as whole chunks of one view within the cap", () => {
    const { r } = recorder("webrtc");
    for (let i = 0; i < RING_CHUNKS * CHUNK_RECORDS + 5; i++) r.webrtc({ presentedFrames: i, receiveTime: 1_000 });
    const chunks = [...r.chunks()];
    expect(chunks.map((c) => [c.chunk, c.chunks, c.overwritten])).toEqual(Array.from({ length: 8 }, (_, i) => [i, 8, 5]));
    expect(new Set(chunks.map((c) => c.view)).size).toBe(1);
    for (const c of chunks) {
      expect(bytesOf(c)).toHaveLength(CHUNK_RECORDS * RECORD_BYTES);
      expect(JSON.stringify(c).length).toBeLessThan(384 * 1024);
    }
    // The last chunk crosses the ring's end.
    const last = new DataView(bytesOf(chunks[7]).buffer);
    expect(last.getUint32((CHUNK_RECORDS - 1) * RECORD_BYTES, true)).toBe(RING_CHUNKS * CHUNK_RECORDS + 4);
  });
});

describe("FrameRecordings", () => {
  const ok = () => vi.fn(async () => new Response("{}", { status: 202 }));
  const frameOn = (f: FrameRecordings, transport: "webtransport" | "webrtc") =>
    f.recorder(transport).webrtc({ presentedFrames: 1, receiveTime: performance.now() });

  it("keeps one ring per transport for the page view, and sends each once", async () => {
    const post = ok();
    const f = new FrameRecordings(post as unknown as typeof fetch);
    expect(f.recorder("webtransport")).toBe(f.recorder("webtransport"));
    frameOn(f, "webtransport");
    frameOn(f, "webrtc");
    await f.upload("s1", "tok");
    await f.upload("s1", "tok");
    const calls = post.mock.calls as unknown as [string, RequestInit][];
    expect(calls.map(([url]) => url)).toEqual(Array(2).fill("/v1/sessions/s1/trace/frames"));
    expect(calls[0][1]).toMatchObject({ method: "POST", headers: { Authorization: "Bearer tok" } });
    expect(calls.map(([, init]) => JSON.parse(init.body as string).transport)).toEqual(["webtransport", "webrtc"]);
  });

  it("sends nothing when no frame was recorded", async () => {
    const post = ok();
    const f = new FrameRecordings(post as unknown as typeof fetch);
    f.recorder("webrtc");
    await f.upload("s1", "tok");
    expect(post).not.toHaveBeenCalled();
  });

  it("stops at the first refusal", async () => {
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    const post = vi.fn(async () => new Response("{}", { status: 409 }));
    const f = new FrameRecordings(post as unknown as typeof fetch);
    frameOn(f, "webtransport");
    frameOn(f, "webrtc");
    await f.upload("s1", "tok");
    expect(post).toHaveBeenCalledTimes(1);
    expect(warn).toHaveBeenCalledTimes(1);
  });
});
