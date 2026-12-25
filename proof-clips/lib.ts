// Records the built SPA with every /v1 call mocked: one webm per clip, a contact sheet read back
// from that webm, and named stills. The caption bar and pointer dot sit outside the app's root.
import { AsyncLocalStorage } from "node:async_hooks";
import fs from "node:fs";
import path from "node:path";
import { chromium, type Browser, type BrowserContext, type Locator, type Page, type WebSocketRoute } from "../web/node_modules/playwright/index.mjs";

export const ORIGIN = "http://quasar.test";
const DIST = path.join(import.meta.dirname, "../web/dist");
const OUT = path.join(import.meta.dirname, "out");
const MIME: Record<string, string> = { ".html": "text/html", ".js": "text/javascript", ".css": "text/css", ".svg": "image/svg+xml", ".png": "image/png", ".woff2": "font/woff2", ".json": "application/json", ".webmanifest": "application/manifest+json" };
const FLAGS = ["--disable-features=WebRtcHideLocalIpsWithMdns", "--allow-loopback-in-peer-connection", "--autoplay-policy=no-user-gesture-required"];
const HIDE_AIDS = "#__cap,#__dot{visibility:hidden!important}";
export const sleep = (ms: number) => new Promise<void>((r) => setTimeout(r, ms));

export class Reply {
  status: number; json: unknown; headers: Record<string, string>;
  constructor(status: number, json: unknown = null, headers: Record<string, string> = {}) { this.status = status; this.json = json; this.headers = headers; }
}
export const refuse = (status: number, code: string, message: string, extra: object = {}, headers = {}) =>
  new Reply(status, { error: { code, message, ...extra } }, headers);

// "METHOD /path" -> the body, a Reply, or a function of the request giving either.
export type Api = Record<string, unknown | ((req: { url: URL; body: any }) => unknown)>;

export interface Options {
  user: { id: string; email: string; username: string; role: string };
  api: Api;
  size?: { width: number; height: number };
  theme?: "dark" | "light";
  /** This Chromium has no H.264 decoder; the launch pages refuse to launch without one. */
  claimH264?: boolean;
  /** Router state for /app/session/:id, as a launch leaves it. */
  launchState?: object;
  captionBottom?: number;
  /** Where the page itself has something to show at the bottom. */
  captionTop?: boolean;
}

const t0 = Date.now();
const recording = new AsyncLocalStorage<string>();
export const log = (...a: unknown[]) => console.log(((Date.now() - t0) / 1000).toFixed(1).padStart(6), `[${recording.getStore() ?? "-"}]`, ...a);
// shortcut: three recordings at a time suits the runner's 4 cores; raise it on a larger runner.
let slots = 3;
const waiting: (() => void)[] = [];
async function inSlot(name: string, work: () => Promise<void>) {
  if (slots > 0) slots--; else await new Promise<void>((go) => waiting.push(go));
  try { await recording.run(name, work); } finally { const next = waiting.shift(); if (next) next(); else slots++; }
}

async function open(browser: Browser, o: Options, record: boolean): Promise<{ ctx: BrowserContext; page: Page }> {
  const size = o.size ?? { width: 1440, height: 900 };
  const say = AsyncLocalStorage.bind(log); // Playwright's callbacks run outside this clip's context
  const ctx = await browser.newContext({ viewport: size, ...(record ? { recordVideo: { dir: `${OUT}/raw`, size } } : {}) });
  await ctx.addInitScript(({ user, theme, claimH264, launchState, edge }) => {
    if (location.pathname.startsWith("/__")) return;
    localStorage.setItem("quasar.auth.token", "tok");
    localStorage.setItem("quasar.auth.expires_at", new Date(Date.now() + 3600e3).toISOString());
    localStorage.setItem("quasar.auth.user", JSON.stringify(user));
    localStorage.setItem("quasar-theme", theme);
    if (launchState && location.pathname.startsWith("/app/session/")) history.replaceState({ usr: launchState, key: "default", idx: 0 }, "");
    if (claimH264) {
      const real = RTCRtpReceiver.getCapabilities.bind(RTCRtpReceiver);
      RTCRtpReceiver.getCapabilities = (kind) => {
        const caps = real(kind);
        return kind === "video" && caps ? { ...caps, codecs: [{ mimeType: "video/H264", clockRate: 90000, sdpFmtpLine: "packetization-mode=1;profile-level-id=42e01f" }, ...caps.codecs] } : caps;
      };
    }
    // Headless Chrome stalls on the real pointer lock and fullscreen: grant both without doing them.
    let locked: Element | null = null;
    const changed = () => setTimeout(() => document.dispatchEvent(new Event("pointerlockchange")));
    Object.defineProperty(document, "pointerLockElement", { configurable: true, get: () => locked });
    Element.prototype.requestPointerLock = function () { locked = this; changed(); return Promise.resolve(); } as any;
    Document.prototype.exitPointerLock = () => { locked = null; changed(); };
    Element.prototype.requestFullscreen = () => Promise.resolve();
    const el = (id: string, css: string) => {
      let n = document.getElementById(id);
      if (!n) { n = document.createElement("div"); n.id = id; n.style.cssText = css; document.documentElement.appendChild(n); }
      return n;
    };
    (window as any).__say = (t: string) => { el("__cap", `position:fixed;left:50%;${edge};transform:translateX(-50%);z-index:2147483647;pointer-events:none;background:#000e;color:#fff;border:2px solid #fc0;border-radius:8px;padding:8px 16px;font:600 16px/1.35 sans-serif;white-space:pre;text-align:center`).textContent = t; };
    addEventListener("mousemove", (e) => { const d = el("__dot", "position:fixed;z-index:2147483647;pointer-events:none;width:18px;height:18px;margin:-9px;border-radius:50%;background:#fc0a;border:2px solid #000"); d.style.left = e.clientX + "px"; d.style.top = e.clientY + "px"; }, true);
    addEventListener("DOMContentLoaded", () => { const t = sessionStorage.getItem("__cap"); if (t) (window as any).__say(t); });
  }, { user: o.user, theme: o.theme ?? "dark", claimH264: !!o.claimH264, launchState: o.launchState ?? null, edge: o.captionTop ? "top:14px" : `bottom:${o.captionBottom ?? 14}px` });
  const page = await ctx.newPage();
  page.on("pageerror", (e) => say("pageerror:", String(e).slice(0, 300)));
  await page.route("**/*", async (route) => {
    const u = new URL(route.request().url()), m = route.request().method();
    if (u.origin !== ORIGIN) return route.abort();
    if (u.pathname.startsWith("/v1/")) {
      const key = `${m} ${u.pathname.slice(3)}`;
      if (!(key in o.api)) { say("unmocked", key); return route.fulfill({ status: 404, json: { error: { code: "not_found", message: "mock" } } }); }
      const h = o.api[key];
      let body: any = null;
      try { body = route.request().postDataJSON(); } catch { /* no JSON body */ }
      const r = typeof h === "function" ? await h({ url: u, body }) : h;
      if (m !== "GET") say(key, JSON.stringify(body)?.slice(0, 200) ?? "", "->", r instanceof Reply ? r.status : 200);
      if (r instanceof Reply) return route.fulfill({ status: r.status, headers: { "content-type": "application/json", ...r.headers }, body: r.json === null ? "" : JSON.stringify(r.json) });
      return route.fulfill({ json: r });
    }
    let f = path.join(DIST, u.pathname);
    if (!fs.existsSync(f) || fs.statSync(f).isDirectory()) f = path.join(DIST, "index.html");
    return route.fulfill({ body: fs.readFileSync(f), contentType: MIME[path.extname(f)] ?? "application/octet-stream" });
  });
  return { ctx, page };
}

export class Clip {
  page: Page; name: string; title: string; shots = 0;
  constructor(page: Page, name: string, title: string) { this.page = page; this.name = name; this.title = title; }
  /** The caption: the clip's title line, then `t`. Holds for `ms` so it can be read. */
  async say(t: string, ms = 2500) {
    const x = `${this.title} · mocked API, no real host\n${t}`;
    log("caption:", t.replace(/\n/g, " | "));
    await this.page.evaluate((c) => { sessionStorage.setItem("__cap", c); (window as any).__say(c); }, x).catch(() => {});
    await sleep(ms);
  }
  async goto(p: string, caption: string, ready: Locator, ms = 2500) {
    await this.page.goto(ORIGIN + p);
    await this.say(caption, 0);
    await ready.first().waitFor({ timeout: 20000 });
    await sleep(ms);
  }
  async press(loc: Locator) {
    await loc.first().waitFor({ timeout: 15000 });
    await loc.first().scrollIntoViewIfNeeded();
    const b = (await loc.first().boundingBox())!;
    await this.page.mouse.move(b.x + b.width / 2, b.y + b.height / 2, { steps: 20 });
    await sleep(450);
    await loc.first().click({ timeout: 8000 });
  }
  async see(loc: Locator, what: string, ms = 20000) {
    await loc.first().waitFor({ timeout: ms });
    log("seen:", what);
  }
  /** A still without the recording aids. */
  async still(label: string) {
    await this.page.screenshot({ path: `${OUT}/${this.name}-${++this.shots}-${label}.png`, style: HIDE_AIDS });
  }
}

export const results: { name: string; ok: boolean; note: string }[] = [];

async function guarded(name: string, work: () => Promise<void>, onFail: () => Promise<unknown>) {
  let timer: ReturnType<typeof setTimeout> | undefined;
  try {
    await Promise.race([work(), new Promise((_, no) => { timer = setTimeout(() => no(new Error("clip took over 100 s")), 100_000); })]);
    results.push({ name, ok: true, note: "" });
  } catch (e) {
    const note = String((e as Error)?.message ?? e).slice(0, 600);
    log("FAILED:", note);
    results.push({ name, ok: false, note: note.split("\n")[0] });
    await Promise.race([onFail().catch(() => {}), sleep(5000)]);
  } finally { clearTimeout(timer); }
}

export const clip = (name: string, title: string, o: Options, body: (c: Clip) => Promise<void>) => inSlot(name, async () => {
  const browser = await chromium.launch({ args: FLAGS });
  try {
    const { ctx, page } = await open(browser, o, true);
    const c = new Clip(page, name, title);
    await guarded(name, async () => { await body(c); await sleep(1200); }, () => page.screenshot({ path: `${OUT}/${name}-FAILED.png` }));
    const video = page.video()!;
    await Promise.race([ctx.close(), sleep(15000)]);
    await video.saveAs(`${OUT}/${name}.webm`);
    await sheet(browser, name).catch((e) => log("no contact sheet:", String(e).slice(0, 300)));
  } catch (e) {
    results.push({ name, ok: false, note: `not saved: ${String(e).slice(0, 200)}` });
  } finally { await browser.close().catch(() => {}); }
});

const STILL_SETS = [
  { tag: "1440", size: { width: 1440, height: 900 }, theme: "dark" },
  { tag: "1440-light", size: { width: 1440, height: 900 }, theme: "light" },
  { tag: "390", size: { width: 390, height: 844 }, theme: "dark" },
] as const;

/** Design-review stills: the same steps at each size and theme, with no caption. */
export async function stills(name: string, makeOptions: () => Options, body: (c: Clip) => Promise<void>) {
  await Promise.all(STILL_SETS.map((s) => inSlot(`${name}-${s.tag}`, async () => {
    const full = `${name}-${s.tag}`;
    const browser = await chromium.launch({ args: FLAGS });
    try {
      const { page } = await open(browser, { ...makeOptions(), size: s.size, theme: s.theme }, false);
      const c = new Clip(page, full, "");
      await guarded(full, () => body(c), () => page.screenshot({ path: `${OUT}/${full}-FAILED.png` }));
    } catch (e) { results.push({ name: full, ok: false, note: String(e).slice(0, 200) }); } finally { await browser.close().catch(() => {}); }
  })));
}

/** Nine evenly spaced frames of the saved webm, so the sheet shows the file itself. */
async function sheet(browser: Browser, name: string) {
  const page = await browser.newPage();
  await page.route("**/*", (r) => r.fulfill({ contentType: "text/html", body: "<!doctype html>" }));
  await page.goto(`${ORIGIN}/__sheet`);
  const png = await page.evaluate(async ({ b64, n }) => {
    const v = document.createElement("video");
    v.muted = true;
    v.src = URL.createObjectURL(new Blob([Uint8Array.from(atob(b64), (c) => c.charCodeAt(0))], { type: "video/webm" }));
    const on = (e: string) => new Promise((yes, no) => { v.addEventListener(e, yes, { once: true }); v.addEventListener("error", () => no(new Error(v.error?.message)), { once: true }); setTimeout(() => no(new Error(`no ${e}`)), 15000); });
    await on("loadeddata");
    if (!Number.isFinite(v.duration)) { const d = on("durationchange"); v.currentTime = 1e7; await d; }
    const W = 640, H = Math.round((W * v.videoHeight) / v.videoWidth), rows = Math.ceil(n / 3);
    const c = document.createElement("canvas"); c.width = 3 * W; c.height = rows * H;
    const x = c.getContext("2d")!;
    for (let i = 0; i < n; i++) {
      const t = ((i + 0.6) / n) * v.duration, done = on("seeked");
      v.currentTime = t; await done;
      const px = (i % 3) * W, py = Math.floor(i / 3) * H;
      x.drawImage(v, px, py, W, H);
      x.strokeStyle = "#fc0"; x.strokeRect(px + 0.5, py + 0.5, W - 1, H - 1);
      x.fillStyle = "#000c"; x.fillRect(px, py, 58, 22); x.fillStyle = "#fff"; x.font = "14px sans-serif"; x.fillText(`${t.toFixed(1)} s`, px + 6, py + 16);
    }
    return { url: c.toDataURL("image/png"), secs: v.duration };
  }, { b64: fs.readFileSync(`${OUT}/${name}.webm`).toString("base64"), n: 9 });
  fs.writeFileSync(`${OUT}/${name}-sheet.png`, Buffer.from(png.url.split(",")[1], "base64"));
  log("saved", `${name}.webm`, `${png.secs.toFixed(1)} s`);
  await page.close();
}

/**
 * The media end of a session page: each "host" is a second headless browser that sends a drawn
 * picture over a real local WebRTC connection. Killing it cuts the path with no goodbye packet.
 */
export class StandIn {
  sock: WebSocketRoute | null = null;
  sockets = 0;
  private host: { page: Page; browser: Browser; kill: () => Promise<void> } | null = null;
  private spare: Promise<NonNullable<StandIn["host"]>>[] = [];
  private n = 0;
  private holdOffer: boolean;
  private constructor(holdOffer: boolean) { this.holdOffer = holdOffer; }

  static async on(page: Page, o: { hosts: number; holdOffer?: boolean }): Promise<StandIn> {
    const s = new StandIn(!!o.holdOffer), say = AsyncLocalStorage.bind(log);
    s.spare = Array.from({ length: o.hosts }, () => s.newHost());
    await Promise.all(s.spare);
    await page.routeWebSocket(/\/v1\/signal/, (ws) => {
      s.sock = ws;
      say("signaling socket", ++s.sockets, "opens");
      ws.onMessage((m) => { const f = JSON.parse(String(m)); if (ws === s.sock) s.host?.page.evaluate((x) => (window as any).fromClient(x), f).catch(() => {}); });
      ws.onClose((c) => say("signaling socket closed by the client", c ?? ""));
      if (!s.holdOffer) void s.offer();
    });
    return s;
  }

  private async newHost() {
    const server = await chromium.launchServer({ args: FLAGS });
    const browser = await chromium.connect(server.wsEndpoint());
    const page = await browser.newPage();
    await page.exposeFunction("toClient", (m: unknown) => this.sock?.send(JSON.stringify(m)));
    await page.evaluate(() => {
      const w = window as any;
      w.start = async (n: number) => {
        const c = document.createElement("canvas"); c.width = 1280; c.height = 720;
        const x = c.getContext("2d")!; let f = 0; const hue = n % 2 ? 215 : 150;
        setInterval(() => {
          f++;
          const g = x.createLinearGradient(0, 0, 1280, 720); g.addColorStop(0, `hsl(${hue} 45% 22%)`); g.addColorStop(1, `hsl(${hue + 40} 50% 38%)`);
          x.fillStyle = g; x.fillRect(0, 0, 1280, 720);
          x.fillStyle = "#fffa"; for (let i = 0; i < 6; i++) { x.beginPath(); x.arc(((i * 230 + f * 6) % 1360) - 40, 520 + 40 * Math.sin((f + i * 20) / 12), 26, 0, 7); x.fill(); }
          x.fillStyle = "#fff"; x.textAlign = "center"; x.font = "600 44px sans-serif"; x.fillText("Stand-in picture", 640, 300);
          x.font = "600 72px monospace"; x.fillText(`${(f / 30).toFixed(1)} s`, 640, 400);
        }, 1000 / 30);
        const video = new RTCPeerConnection(), audio = new RTCPeerConnection();
        w.pcs = { video, audio };
        video.createDataChannel("input").onmessage = (e) => { const m = JSON.parse(e.data); if (m.t === "ping") (e.target as RTCDataChannel).send(JSON.stringify({ ...m, t: "pong" })); };
        for (const t of c.captureStream(30).getTracks()) video.addTrack(t);
        audio.addTrack(new AudioContext().createMediaStreamDestination().stream.getTracks()[0]);
        for (const pc of ["video", "audio"]) {
          const p: RTCPeerConnection = w.pcs[pc];
          p.onicecandidate = (e) => e.candidate && w.toClient({ type: "ice", pc, candidate: { candidate: e.candidate.candidate, sdpMid: e.candidate.sdpMid, sdpMLineIndex: e.candidate.sdpMLineIndex } });
          await p.setLocalDescription(await p.createOffer());
          w.toClient({ type: "offer", pc, offer_seq: 1, sdp: p.localDescription!.sdp });
        }
      };
      w.fromClient = async (m: any) => {
        const p: RTCPeerConnection | undefined = w.pcs?.[m.pc ?? "video"];
        if (!p) return;
        if (m.type === "answer") await p.setRemoteDescription({ type: "answer", sdp: m.sdp });
        if (m.type === "ice") await p.addIceCandidate(m.candidate).catch(() => {});
      };
    });
    return { page, browser, kill: () => server.kill() };
  }

  async offer() {
    this.host = (await this.spare.shift()) ?? null;
    if (!this.host) return log("no stand-in host left: this socket gets no offer");
    log("stand-in host offers, connection", ++this.n);
    await this.host.page.evaluate((k) => (window as any).start(k), this.n);
  }
  async cut() { await this.host?.kill(); this.host = null; }
  send(m: object) { this.sock?.send(JSON.stringify(m)); }
  async close() { await this.cut().catch(() => {}); for (const h of this.spare) await (await h).kill().catch(() => {}); }
}

/** The stream is on screen and the loader is gone. */
export async function streaming(page: Page, ms = 25000) {
  await page.waitForFunction(() => { const v = document.querySelector("video"); return !!v && v.videoWidth > 0 && v.currentTime > 0 && !document.querySelector(".sl-root"); }, undefined, { timeout: ms });
  await page.getByRole("button", { name: "Click to play" }).click({ timeout: 2000 }).catch(() => {});
}
