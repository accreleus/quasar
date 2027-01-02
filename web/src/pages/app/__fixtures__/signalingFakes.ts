// The browser's half of a WebRTC session, for tests that run the real QuasarSession. Nothing
// here changes by being looked at: media and replies grow with the (fake) clock alone.

export type Frame = Record<string, unknown> & { type: string; pc?: string };

export class InputChannel extends EventTarget {
  label = "input";
  readyState = "open";
  bufferedAmount = 0;
  received = 0;
  onopen: (() => void) | null = null;
  onclose: (() => void) | null = null;
  onmessage: ((e: MessageEvent<string>) => void) | null = null;
  constructor(private readonly pc: Pc) {
    super();
  }
  send(data: string) {
    if ((JSON.parse(data) as { t?: string }).t !== "ping" || !this.pc.replying) return;
    setTimeout(() => this.pc.replying && this.reply(), 20); // a cut takes what is in flight
  }
  reply() {
    this.received++;
    const e = new MessageEvent("message", { data: JSON.stringify({ t: "pong", id: 1, ts: 0 }) });
    this.onmessage?.(e);
    this.dispatchEvent(e);
  }
}

export class Pc {
  static all: Pc[] = [];
  iceConnectionState = "new";
  connectionState = "new";
  ontrack: ((e: unknown) => void) | null = null;
  ondatachannel: ((e: unknown) => void) | null = null;
  onicecandidate: ((e: unknown) => void) | null = null;
  oniceconnectionstatechange: (() => void) | null = null;
  onconnectionstatechange: (() => void) | null = null;
  closed = false;
  remote: string[] = [];
  local: string[] = [];
  candidates: unknown[] = [];
  channel: InputChannel | null = null;
  replying = false;
  /** Some browsers' reports carry no `messagesReceived`. */
  countsReplies = true;
  private bytes = 0;
  private flowingSince: number | null = null;
  gate: Promise<void> | null = null;
  localGate: Promise<void> | null = null;
  statsGate: Promise<void> | null = null;
  refuse = false;
  constructor() {
    Pc.all.push(this);
  }
  async setRemoteDescription(d: { sdp: string }) {
    this.remote.push(d.sdp);
    if (this.gate) await this.gate;
    if (this.refuse) throw new Error("bad sdp");
  }
  async createAnswer() {
    return { type: "answer", sdp: `answer to ${this.remote.at(-1)}` };
  }
  async setLocalDescription(d: { sdp: string }) {
    this.local.push(d.sdp);
    if (this.localGate) await this.localGate;
  }
  async addIceCandidate(c: unknown) {
    this.candidates.push(c);
  }
  getTransceivers() {
    return [];
  }
  getReceivers() {
    return [];
  }
  async getStats() {
    if (this.statsGate) await this.statsGate;
    const report = new Map<string, unknown>([
      ["in", { type: "inbound-rtp", bytesReceived: this.received() }],
    ]);
    if (this.channel) {
      report.set("dc", {
        type: "data-channel",
        ...(this.countsReplies ? { messagesReceived: this.channel.received } : {}),
      });
    }
    return report;
  }
  private received() {
    return this.bytes + (this.flowingSince === null ? 0 : performance.now() - this.flowingSince);
  }
  /** RTP arrives, or stops. */
  rtp(on: boolean) {
    this.bytes = this.received();
    this.flowingSince = on ? performance.now() : null;
  }
  /** RTP and input replies. */
  stream() {
    this.rtp(true);
    this.replying = true;
  }
  /** The path goes silent, before ICE says anything. */
  cut() {
    this.rtp(false);
    this.replying = false;
  }
  /** What the browser reports some seconds into a cut. */
  lose() {
    this.cut();
    this.ice("disconnected");
  }
  close() {
    this.closed = true;
  }
  ice(s: string) {
    this.iceConnectionState = s;
    this.oniceconnectionstatechange?.();
  }
  conn(s: string) {
    this.connectionState = s;
    this.onconnectionstatechange?.();
  }
  /** ICE and DTLS up. */
  up() {
    this.ice("connected");
    this.conn("connected");
  }
  /** The host's input channel arrives, as it does after DTLS on the video connection. */
  openInput() {
    this.channel = new InputChannel(this);
    this.ondatachannel?.({ channel: this.channel });
  }
}

export class Ws {
  static OPEN = 1;
  static CLOSED = 3;
  static all: Ws[] = [];
  /** False: a client stack that can still get frames on a handshake it aborted. A browser
   *  cannot, but the contract has rows for them. */
  static aborts = true;
  readyState = 0;
  sent: Frame[] = [];
  onopen: (() => void) | null = null;
  onclose: ((e: { code: number; reason?: string }) => void) | null = null;
  onerror: (() => void) | null = null;
  onmessage: ((e: MessageEvent<string>) => void) | null = null;
  constructor(readonly url: string) {
    Ws.all.push(this);
  }
  send(data: string) {
    if (this.readyState === Ws.OPEN) this.sent.push(JSON.parse(data) as Frame);
  }
  /** On a socket still connecting the browser then fires `error` and `close`. */
  close() {
    const connecting = this.readyState === 0;
    this.readyState = Ws.CLOSED;
    if (!connecting || !Ws.aborts) return;
    setTimeout(() => {
      this.onerror?.();
      this.onclose?.({ code: 1006 });
    });
  }
  /** The 101. The control plane consumes the token after it (signal/handler.go). */
  open() {
    this.readyState = Ws.OPEN;
    this.onopen?.();
  }
  /** The control plane closes it. */
  end(code: number, reason?: string) {
    this.readyState = Ws.CLOSED;
    this.onclose?.({ code, reason });
  }
  get(frame: Frame) {
    this.onmessage?.({ data: JSON.stringify(frame) } as MessageEvent<string>);
  }
  /** The relay writes the host's error, then closes the socket. */
  takeOver() {
    this.get({ type: "error", code: "taken_over", message: "x" });
    this.end(4410);
  }
  of(type: string) {
    return this.sent.filter((m) => m.type === type);
  }
}

const g = globalThis as unknown as Record<string, unknown>;
const real = { pc: g.RTCPeerConnection, ws: g.WebSocket };
let seq: Record<string, number> = {};

export function installSignalingFakes(): void {
  Pc.all = [];
  Ws.all = [];
  Ws.aborts = true;
  seq = { video: 0, audio: 0 }; // the host numbers each connection's offers on their own
  g.RTCPeerConnection = Pc;
  g.WebSocket = Ws;
}
export function restoreSignalingFakes(): void {
  g.RTCPeerConnection = real.pc;
  g.WebSocket = real.ws;
}

/** The host offers on both connections. */
export async function negotiate(ws: Ws, settle: () => Promise<unknown>): Promise<void> {
  ws.get({ type: "offer", pc: "video", offer_seq: ++seq.video, sdp: `V${seq.video}` });
  ws.get({ type: "offer", pc: "audio", offer_seq: ++seq.audio, sdp: `A${seq.audio}` });
  await settle();
}

/** Open `ws`, negotiate both connections on it and bring them up, with no media yet. A peer the
 *  host has not negotiated with spends its first answer on a new transport, which offers again
 *  (node-agent runner.rs, `Inbound::NewPeer`). Returns video, audio. */
export async function connect(ws: Ws, settle: () => Promise<unknown>): Promise<[Pc, Pc]> {
  const newPeer = Ws.all.some((other) => other !== ws && other.of("answer").length > 0);
  if (ws.readyState !== Ws.OPEN) ws.open();
  await negotiate(ws, settle);
  if (newPeer) await negotiate(ws, settle);
  const [video, audio] = Pc.all.slice(-2);
  video.up();
  audio.up();
  video.openInput();
  return [video, audio];
}
