// The sign-out unit in a normal Google Chrome (headed, back/forward cache on, no request interception),
// against a real local server with a mocked API. The same steps on two builds:
//   node proof-clips/signout.ts <dist> without|with
// Without the change every step must show the old behaviour, with it the new one.
import { spawn } from "node:child_process";
import fs from "node:fs";
import http from "node:http";
import path from "node:path";
import { createRequire } from "node:module";
import * as f from "./fixtures.ts";

const { WebSocketServer } = createRequire(path.join(import.meta.dirname, "../web/package.json"))("ws");
const OUT = path.join(import.meta.dirname, "out");
const MIME: Record<string, string> = { ".html": "text/html", ".js": "text/javascript", ".css": "text/css", ".svg": "image/svg+xml", ".png": "image/png", ".woff2": "font/woff2", ".json": "application/json", ".webmanifest": "application/manifest+json" };
const sleep = (ms: number) => new Promise<void>((r) => setTimeout(r, ms));
const t0 = Date.now();
const log = (...a: unknown[]) => console.log(((Date.now() - t0) / 1000).toFixed(1).padStart(6), ...a);
const problems: string[] = [];
const check = (ok: boolean, what: string) => { log(ok ? "  ok  " : " FAIL ", what); if (!ok) problems.push(what); };

const REN = f.PLAYER, KAI = { id: f.uuid("second player"), email: "kai@example.test", username: "kai", role: "user" };

// ── the server ───────────────────────────────────────────────────────────────
/** Stands in for /play: another document on this origin with its headers and the shared sign-in rule. */
const PLAY = `<!doctype html><title>Other page</title><body style="background:#123;color:#fff;font:20px sans-serif;padding:60px">
<h1>Another page of the same site</h1><p id=who></p><script>
const K="quasar.auth.",keys=["expires_at","token","signed_in_at","user"];
const store=()=>localStorage[K+"token"]?localStorage:sessionStorage;
const show=()=>{const u=store()[K+"user"];who.textContent=u?"Signed in as "+JSON.parse(u).username:"Signed out"};show();
async function signOut(){const s=store(),u=JSON.parse(s[K+"user"]),t=s[K+"token"],at=Number(s[K+"signed_in_at"])||0;
 for(const st of [localStorage,sessionStorage])for(const k of keys)st.removeItem(K+k);
 const n=K+"signed_out."+u.id;localStorage[n]=String(Math.max(Date.now(),(Number(localStorage[n])||0)+1,at));show();
 fetch("/v1/auth/logout",{method:"POST",headers:{authorization:"Bearer "+t}}).catch(()=>{})}
async function signIn(email){const r=await(await fetch("/v1/auth/login",{method:"POST",body:JSON.stringify({email,password:"x"})})).json();
 localStorage[K+"expires_at"]=r.expires_at;localStorage[K+"token"]=r.access_token;localStorage[K+"user"]=JSON.stringify(r.user);
 for(const k of keys)sessionStorage.removeItem(K+k);show()}
</script>`;

/** The media end of the session page: a drawn picture over a real local WebRTC connection. */
const HOST = `<!doctype html><title>stand-in host</title><script>
const ws=new WebSocket("ws://"+location.host+"/__host");let pcs=null;
const send=(m)=>ws.send(JSON.stringify(m));
async function start(){
 const c=document.createElement("canvas");c.width=1280;c.height=720;const x=c.getContext("2d");let n=0;
 setInterval(()=>{n++;x.fillStyle="#1b4a63";x.fillRect(0,0,1280,720);x.fillStyle="#fffa";for(let i=0;i<6;i++){x.beginPath();x.arc(((i*230+n*6)%1360)-40,520,26,0,7);x.fill()}
  x.fillStyle="#fff";x.textAlign="center";x.font="600 44px sans-serif";x.fillText("Stand-in stream",640,300);x.font="600 72px monospace";x.fillText((n/30).toFixed(1)+" s",640,400)},1000/30);
 pcs={video:new RTCPeerConnection(),audio:new RTCPeerConnection()};
 pcs.video.createDataChannel("input").onmessage=(e)=>{const m=JSON.parse(e.data);if(m.t==="ping")e.target.send(JSON.stringify({...m,t:"pong"}))};
 for(const t of c.captureStream(30).getTracks())pcs.video.addTrack(t);
 pcs.audio.addTrack(new AudioContext().createMediaStreamDestination().stream.getTracks()[0]);
 for(const pc of ["video","audio"]){const p=pcs[pc];
  p.onicecandidate=(e)=>e.candidate&&send({type:"ice",pc,candidate:{candidate:e.candidate.candidate,sdpMid:e.candidate.sdpMid,sdpMLineIndex:e.candidate.sdpMLineIndex}});
  await p.setLocalDescription(await p.createOffer());send({type:"offer",pc,offer_seq:1,sdp:p.localDescription.sdp})}}
ws.onmessage=async(e)=>{const m=JSON.parse(e.data);if(m.type==="__start")return start();const p=pcs?.[m.pc??"video"];if(!p)return;
 if(m.type==="answer")await p.setRemoteDescription({type:"answer",sdp:m.sdp});if(m.type==="ice")await p.addIceCandidate(m.candidate).catch(()=>{})};
</script>`;

class Site {
  tokens = new Map<string, typeof REN>();
  revokeWorks = true;
  signalOpen = false;
  requests: string[] = [];
  origin = "";
  dist: string;
  private n = 0;
  private client: any = null; private host: any = null;
  private server: http.Server;
  constructor(dist: string) {
    this.dist = dist;
    const send = (r: http.ServerResponse, status: number, body: string | Buffer, type: string, extra: Record<string, string> = {}) => {
      r.writeHead(status, { "content-type": type, "cache-control": "no-cache", "cross-origin-opener-policy": "same-origin", ...extra }); r.end(body);
    };
    const json = (r: http.ServerResponse, status: number, body: unknown) => send(r, status, JSON.stringify(body), "application/json");
    this.server = http.createServer(async (q, r) => {
      const u = new URL(q.url!, "http://x");
      if (u.pathname === "/play") return send(r, 200, PLAY, "text/html", { "cross-origin-embedder-policy": "require-corp", "cross-origin-resource-policy": "same-origin" });
      if (u.pathname === "/__host") return send(r, 200, HOST, "text/html");
      if (!u.pathname.startsWith("/v1/")) {
        let file = path.join(this.dist, u.pathname);
        if (!fs.existsSync(file) || fs.statSync(file).isDirectory()) file = path.join(this.dist, "index.html");
        return send(r, 200, fs.readFileSync(file), MIME[path.extname(file)] ?? "application/octet-stream");
      }
      let raw = ""; for await (const c of q) raw += c;
      const body = raw ? JSON.parse(raw) : null, key = `${q.method} ${u.pathname.slice(3)}`;
      const tok = q.headers.authorization?.slice(7) ?? "", who = this.tokens.get(tok);
      this.requests.push(key);
      if (key === "POST /auth/login") {
        const user = body.email === KAI.email ? KAI : REN, access_token = `tok-${++this.n}`;
        this.tokens.set(access_token, user);
        return json(r, 200, { access_token, token_type: "Bearer", expires_at: new Date(Date.now() + 3600e3).toISOString(), user });
      }
      if (key === "GET /setup/status") return json(r, 200, { admin_exists: true, setup_completed: true });
      if (!who) return json(r, 401, { error: { code: "invalid_token", message: "invalid or expired token" } });
      if (key === "POST /auth/logout") {
        if (!this.revokeWorks) return json(r, 503, { error: { code: "internal", message: "mock: the revoke does not arrive" } });
        this.tokens.delete(tok); r.writeHead(204); return r.end();
      }
      if (key === "GET /me") return json(r, 200, { user: who, launch_idempotency_v1: true });
      if (key === "POST /me/password") return json(r, 401, { error: { code: "invalid_credentials", message: "current password is incorrect" } });
      if (key === `GET /sessions/${f.SID}`) return json(r, 200, { session: f.session({ user_id: REN.id }) });
      const api: any = f.playerApi(), hit = api[key];
      if (hit === undefined) { log("unmocked", key); return json(r, 404, { error: { code: "not_found", message: "mock" } }); }
      return json(r, 200, typeof hit === "function" ? hit({ url: u, body }) : hit);
    });
    const wss = new WebSocketServer({ noServer: true });
    this.server.on("upgrade", (q, s, head) => wss.handleUpgrade(q, s, head, (ws: any) => {
      if (q.url!.startsWith("/__host")) { this.host = ws; ws.on("message", (m: Buffer) => this.client?.send(m.toString())); return; }
      this.client = ws; this.signalOpen = true;
      ws.on("message", (m: Buffer) => this.host?.send(m.toString()));
      ws.on("close", () => { this.signalOpen = false; });
      this.host?.send('{"type":"__start"}');
    }));
  }
  async listen() { await new Promise<void>((r) => this.server.listen(0, "127.0.0.1", r)); this.origin = `http://localhost:${(this.server.address() as any).port}`; }
  close() { this.server.closeAllConnections(); this.server.close(); }
}

// ── Chrome over its own debugging protocol: Playwright turns the back/forward cache off ──
class Chrome {
  private ws!: WebSocket; private id = 0; private wait = new Map<number, (m: any) => void>();
  on = new Map<string, (m: any) => void>();
  private proc!: ReturnType<typeof spawn>;
  async start(dir: string) {
    this.proc = spawn("google-chrome", [`--user-data-dir=${dir}`, "--remote-debugging-port=0", "--remote-allow-origins=*", "--no-first-run", "--no-default-browser-check", "--disable-background-timer-throttling", "--disable-backgrounding-occluded-windows", "--disable-renderer-backgrounding", "--autoplay-policy=no-user-gesture-required", "--disable-features=WebRtcHideLocalIpsWithMdns", "--allow-loopback-in-peer-connection", "about:blank"], { stdio: "ignore" });
    const file = path.join(dir, "DevToolsActivePort");
    for (let i = 0; i < 100 && !fs.existsSync(file); i++) await sleep(100);
    await sleep(200);
    const [port, at] = fs.readFileSync(file, "utf8").split("\n");
    this.ws = new WebSocket(`ws://127.0.0.1:${port}${at}`);
    await new Promise((r, no) => { this.ws.onopen = r; this.ws.onerror = no; });
    this.ws.onmessage = (e) => { const m = JSON.parse(String(e.data)); if (m.id) { this.wait.get(m.id)?.(m); this.wait.delete(m.id); } else this.on.get(m.sessionId)?.(m); };
  }
  send(method: string, params: object = {}, sessionId?: string): Promise<any> {
    const id = ++this.id;
    return new Promise((yes, no) => {
      const timer = setTimeout(() => no(new Error(`${method} took over 15 s`)), 15000);
      this.wait.set(id, (m) => { clearTimeout(timer); if (m.error) no(new Error(`${method}: ${m.error.message}`)); else yes(m.result); });
      this.ws.send(JSON.stringify({ id, method, params, ...(sessionId ? { sessionId } : {}) }));
    });
  }
  async tab(film = true) {
    const { targetId } = await this.send("Target.createTarget", { url: "about:blank", newWindow: true, width: 1280, height: 860 });
    const { sessionId } = await this.send("Target.attachToTarget", { targetId, flatten: true });
    const t = new Tab(this, sessionId);
    await t.begin(film);
    return t;
  }
  stop() { this.ws.close(); this.proc.kill(); }
}
class Tab {
  frames: { at: number; data: string }[] = [];
  private c: Chrome; private s: string;
  constructor(c: Chrome, s: string) { this.c = c; this.s = s; }
  cdp(m: string, p: object = {}) { return this.c.send(m, p, this.s); }
  async begin(film: boolean) {
    this.c.on.set(this.s, (m) => {
      if (m.method === "Page.screencastFrame") { this.frames.push({ at: Date.now(), data: m.params.data }); void this.cdp("Page.screencastFrameAck", { sessionId: m.params.sessionId }).catch(() => {}); }
      if (m.method === "Runtime.exceptionThrown") log("page error:", m.params.exceptionDetails.exception?.description?.slice(0, 200));
    });
    await this.cdp("Page.enable"); await this.cdp("Runtime.enable");
    await this.cdp("Page.addScriptToEvaluateOnNewDocument", { source: `window.__doc=Math.random();addEventListener("pageshow",e=>{window.__kept=e.persisted});` });
    if (film) await this.cdp("Page.startScreencast", { format: "jpeg", quality: 70, maxWidth: 640, maxHeight: 430 });
  }
  async eval(e: string): Promise<any> {
    const r = await this.cdp("Runtime.evaluate", { expression: e, awaitPromise: true, returnByValue: true, userGesture: true });
    if (r.exceptionDetails) throw new Error(`${e.slice(0, 80)}: ${r.exceptionDetails.exception?.description ?? r.exceptionDetails.text}`);
    return r.result.value;
  }
  async until(e: string, ms = 15000): Promise<boolean> {
    const end = Date.now() + ms;
    while (Date.now() < end) { if (await this.eval(`!!(${e})`).catch(() => false)) return true; await sleep(60); }
    return false;
  }
  async need(e: string, what: string, ms = 20000) { if (!(await this.until(e, ms))) throw new Error(`never: ${what} (at ${await this.eval("location.pathname").catch(() => "?")})`); }
  goto(url: string) { return this.cdp("Page.navigate", { url }); }
  async type(selector: string, text: string) { await this.eval(`document.querySelector(${JSON.stringify(selector)}).focus()`); await this.cdp("Input.insertText", { text }); }
}
const LIBRARY = `location.pathname.startsWith("/app") && document.body.innerHTML.includes("Asteroid Run") && getComputedStyle(document.body).opacity==="1"`;
const LOGIN = `location.pathname==="/login" && document.querySelector("#login-email") && getComputedStyle(document.body).opacity==="1"`;
const PLAYING = `(()=>{const v=document.querySelector("video");return v&&v.videoWidth>0&&v.currentTime>0&&!document.querySelector(".sl-root")})()`;

// ── the film: the tabs side by side, with captions ───────────────────────────
class Film {
  tabs: Tab[] = []; from = 0; caps: { at: number; text: string }[] = [];
  name: string;
  constructor(name: string) { this.name = name; }
  start(...tabs: Tab[]) { this.tabs = tabs; this.from = Date.now(); }
  async say(text: string, ms = 2200) { this.caps.push({ at: Date.now(), text }); log("caption:", text); await sleep(ms); }
  async save() {
    const dir = `${OUT}/raw/${this.name}`, end = Date.now(), secs = (end - this.from) / 1000;
    fs.mkdirSync(dir, { recursive: true });
    const args: string[] = [];
    this.tabs.forEach((t, i) => {
      const shown = t.frames.filter((x) => x.at <= end), before = shown.filter((x) => x.at <= this.from).slice(-1);
      const list = [...before.map((x) => ({ ...x, at: this.from })), ...shown.filter((x) => x.at > this.from)];
      let txt = "";
      list.forEach((x, k) => { fs.writeFileSync(`${dir}/${i}-${k}.jpg`, Buffer.from(x.data, "base64")); txt += `file '${i}-${k}.jpg'\nduration ${Math.max(0.001, ((list[k + 1]?.at ?? end) - x.at) / 1000)}\n`; });
      if (!list.length) throw new Error(`no frames from tab ${i}`);
      fs.writeFileSync(`${dir}/${i}.txt`, `${txt}file '${i}-${list.length - 1}.jpg'\n`);
      args.push("-f", "concat", "-i", `${dir}/${i}.txt`);
    });
    const n = this.tabs.length, font = "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf";
    const caps = this.caps.map((c, k) => { fs.writeFileSync(`${dir}/cap${k}`, c.text); const a = Math.max(0, (c.at - this.from) / 1000), b = ((this.caps[k + 1]?.at ?? end + 1e4) - this.from) / 1000; return `drawtext=fontfile=${font}:textfile=${dir}/cap${k}:fontsize=17:fontcolor=white:line_spacing=5:x=14:y=10:enable='between(t,${a.toFixed(2)},${(b - 0.001).toFixed(2)})'`; });
    const fit = this.tabs.map((_, i) => `[${i}:v]scale=640:430:force_original_aspect_ratio=decrease,pad=640:430:(ow-iw)/2:(oh-ih)/2:color=0x222222,setsar=1,fps=20,tpad=stop_mode=clone:stop_duration=5[t${i}]`);
    const graph = `${fit.join(";")};${this.tabs.map((_, i) => `[t${i}]`).join("")}${n > 1 ? `hstack=${n}` : "null"},pad=1920:496:0:66:color=0x000000,${caps.join(",")}[o]`;
    await new Promise<void>((yes, no) => spawn("ffmpeg", ["-v", "error", "-y", ...args, "-filter_complex", graph, "-map", "[o]", "-t", String(secs), "-c:v", "libx264", "-pix_fmt", "yuv420p", "-crf", "23", `${OUT}/raw/${this.name}.mp4`], { stdio: "inherit" }).on("exit", (c) => c ? no(new Error(`ffmpeg ${c}`)) : yes()));
  }
}

/** How much of the signed-in page's own drawing each later frame still shows, 0 to 1. */
async function likeness(judge: Tab, ref: string, frames: string[]): Promise<number[]> {
  await judge.eval(`(async()=>{const px=async b=>{const i=new Image;i.src="data:image/jpeg;base64,"+b;await i.decode();const c=new OffscreenCanvas(320,215),x=c.getContext("2d");x.drawImage(i,0,0,320,215);return x.getImageData(0,0,320,215).data};
   const r=await px(${JSON.stringify(ref)}),n={};for(let i=0;i<r.length;i+=4){const k=(r[i]>>3)+","+(r[i+1]>>3)+","+(r[i+2]>>3);n[k]=(n[k]||0)+1}
   const bg=Object.entries(n).sort((a,b)=>b[1]-a[1])[0][0].split(",").map(v=>v*8+4),own=[];for(let i=0;i<r.length;i+=4)if(Math.max(...[0,1,2].map(k=>Math.abs(r[i+k]-bg[k])))>40)own.push(i);
   window.__like=async b=>{const p=await px(b);let same=0;for(const i of own)if([0,1,2].every(k=>Math.abs(p[i+k]-r[i+k])<28))same++;return same/own.length}})()`);
  const out: number[] = [];
  for (const x of frames) out.push(await judge.eval(`__like(${JSON.stringify(x)})`));
  return out;
}

// ── the steps ────────────────────────────────────────────────────────────────
async function signIn(site: Site, t: Tab, remember: boolean) {
  await t.goto(`${site.origin}/login`);
  await t.need(LOGIN, "the sign-in form");
  await t.type("#login-email", REN.email); await t.type("#login-password", "a mocked password");
  if (!remember) await t.eval(`document.querySelector("#login-remember").click()`);
  await t.eval(`document.querySelector("form button[type=submit]").click()`);
  await t.need(LIBRARY, "the library"); await sleep(700);
}
async function forget(site: Site, t: Tab) { await t.goto(`${site.origin}/play`); await t.need(`typeof signOut==="function"`, "the other page"); await t.eval("localStorage.clear();sessionStorage.clear()"); site.revokeWorks = true; }

async function run(dist: string, fixed: boolean) {
  const label = fixed ? "WITH the change" : "WITHOUT the change", tag = fixed ? "2-with" : "1-without";
  log(`=== ${label}`);
  const site = new Site(dist); await site.listen();
  const chrome = new Chrome(); await chrome.start(fs.mkdtempSync("/tmp/chrome-"));
  log((await chrome.send("Browser.getVersion")).product);
  const step = async (name: string, body: (film: Film) => Promise<void>) => {
    log(`--- ${name}`); const film = new Film(`${name}-${tag}`);
    try { await body(film); } catch (e) { check(false, `${label}: ${name}: ${String((e as Error).message)}`); }
    await film.save().catch((e) => check(false, `${name} film: ${String(e.message)}`));
  };
  const judge = await chrome.tab(false);
  const a = await chrome.tab();

  // Control: nothing signed out, so Back must show the very page that was kept. Proves the cache is on.
  await step("0-back-control", async (film) => {
    film.start(a);
    await signIn(site, a, true); const doc = await a.eval("window.__doc");
    await film.say(`${label}\nSigned in as ren. The page goes to another page of the site, then Back. Nobody signs out.`, 1500);
    await a.goto(`${site.origin}/play`); await a.need(`typeof signOut==="function"`, "the other page"); await sleep(900);
    await a.eval("history.back()"); await a.need(LIBRARY, "the library again", 8000);
    check(await a.eval(`window.__kept===true&&window.__doc===${doc}`), `${label}: Back, still signed in: Chrome shows the kept page itself, not a reload`);
    await film.say(`${label}\nThe same page comes back at once (kept by the browser, not loaded again).`, 1800);
  });

  for (const remember of [true, false]) {
    await step(remember ? "1-back-signed-out" : "2-back-tab-only", async (film) => {
      const kind = remember ? "" : ' ("Keep me signed in" unticked)';
      await forget(site, a); film.start(a); film.caps = [{ at: film.from, text: `${label}\nSigning in as ren${kind}` }];
      await signIn(site, a, remember); const doc = await a.eval("window.__doc"), ref = a.frames.at(-1)!.data;
      await film.say(`${label}\nSigned in as ren${kind}. This is the library.`);
      await a.goto(`${site.origin}/play`); await a.need(`typeof signOut==="function"`, "the other page"); await sleep(600);
      site.revokeWorks = false;
      await a.eval("signOut()");
      await film.say(`${label}\nSigned out there. The request that revokes the sign-in does not reach the server.`);
      await a.eval("window.__left=1");
      const from = Date.now();
      await film.say(`${label}\nBack.`, 0);
      await a.eval("history.back()");
      if (fixed) {
        check(await a.until(LOGIN, 8000), `${label}: Back after signing out${kind}: the sign-in page`);
        await sleep(1500);
        check(await a.eval(`!document.body.innerHTML.includes("Asteroid Run")`), `${label}: nothing of the library is in the page`);
      } else {
        const old = await a.until(LIBRARY, 8000); await sleep(1500);
        check(old && await a.eval(LIBRARY), `${label}: Back after signing out${kind}: the signed-in library shows and stays (the bug)`);
        if (old) log("      kept page:", await a.eval(`window.__kept===true&&window.__doc===${doc}`));
      }
      const since = a.frames.filter((x) => x.at >= from), now = Date.now(), like = await likeness(judge, ref, since.map((x) => x.data));
      // How long the signed-in page was on screen: each such frame lasts until the next one.
      const shown = since.reduce((ms, x, i) => ms + (like[i] > 0.5 ? (since[i + 1]?.at ?? now) - x.at : 0), 0);
      log(`      frames since Back (ms after it: likeness to the signed-in page): ${since.map((x, i) => `${x.at - from}: ${like[i].toFixed(2)}`).join(", ")}`);
      check(fixed ? shown < 200 : shown > 1000, `${label}: the signed-in page was on screen for ${shown} ms after Back`);
      await film.say(`${label}\n${fixed ? `The sign-in page. The library was on screen for ${shown} ms.` : "The library is on screen again although nobody is signed in."}`, 2500);
    });
  }

  if (fixed) for (let i = 1; i <= 5; i++) {
    await forget(site, a); await signIn(site, a, true); const ref = a.frames.at(-1)!.data;
    await a.goto(`${site.origin}/play`); await a.need(`typeof signOut==="function"`, "the other page"); await sleep(400);
    await a.eval("signOut()"); await sleep(300); const from = Date.now();
    await a.eval("history.back()"); await a.need(LOGIN, "the sign-in page"); await sleep(400);
    const since = a.frames.filter((x) => x.at >= from), like = await likeness(judge, ref, since.map((x) => x.data));
    log(`      again ${i}: ${since.map((x, k) => `${x.at - from}: ${like[k].toFixed(2)}`).join(", ")}`);
  }

  // Other tabs: one streams, one has an unsaved form, the third signs out.
  const b = await chrome.tab(), c = await chrome.tab(), host = await chrome.tab(false);
  const launch = { signalingUrl: `${site.origin.replace("http", "ws")}/v1/signal`, signalingToken: "t0", appName: f.APPS[0].name, appId: f.APPS[0].id, tier: "1280×720@60" };
  await b.cdp("Page.addScriptToEvaluateOnNewDocument", { source: `if(location.pathname.startsWith("/app/session/")&&!history.state?.usr)history.replaceState({usr:${JSON.stringify(launch)},key:"default",idx:0},"")` });
  const ready = async (film: Film) => {
    await forget(site, a); await signIn(site, a, true);
    await host.goto(`${site.origin}/__host`); await host.need("ws.readyState===1", "the stand-in host");
    await b.goto(`${site.origin}/app/session/${f.SID}`); await b.need(PLAYING, "the stream", 30000);
    await c.goto(`${site.origin}/app/account/security`); await c.need(`document.querySelector("input[autocomplete=current-password]")`, "the password form");
    await a.goto(`${site.origin}/play`); await a.need(`typeof signOut==="function"`, "the other page"); await sleep(700);
    film.start(a, b, c);
  };
  const plays = async () => { const x = await b.eval(`document.querySelector("video")?.currentTime??-1`).catch(() => -1); await sleep(1500); const y = await b.eval(`document.querySelector("video")?.currentTime??-1`).catch(() => -1); return x >= 0 && y > x + 0.5 && site.signalOpen; };
  const FORM = `document.querySelector("input[autocomplete=current-password]")?.value==="half typed"`;

  await step("3-other-tabs-sign-out", async (film) => {
    await ready(film);
    await film.say(`${label}\nThree tabs, one sign-in: another page, a stream, a form`, 1000);
    await c.type("input[autocomplete=current-password]", "half typed");
    check(await c.eval(FORM) && await plays(), `${label}: the stream runs and the form is filled in`);
    site.revokeWorks = false; await a.eval("signOut()");
    await film.say(`${label}\nThe first tab signs out. The request that revokes the sign-in does not reach the server.`, 0);
    if (fixed) {
      check(await b.until(LOGIN, 6000), `${label}: the streaming tab goes to the sign-in page`);
      check(!site.signalOpen && await b.eval(`!document.querySelector("video")`), `${label}: its stream has ended`);
      check(await c.until(LOGIN, 6000) && !(await c.eval(FORM)), `${label}: the form tab goes to the sign-in page, its text is gone`);
    } else {
      await sleep(4000);
      check(await plays(), `${label}: the stream runs on after the sign-out (the bug)`);
      check(await c.eval(FORM), `${label}: the form stays open after the sign-out (the bug)`);
    }
    await film.say(`${label}\n${fixed ? "The stream has ended and both other tabs show the sign-in page." : "The stream runs on and the form stays open."}`, 2800);
  });

  if (fixed) {
    await step("4-same-person-again", async (film) => {
      await ready(film); await film.say(`${label}\nThe first tab signs in again as the same person, without signing out`, 1200);
      await a.eval(`signIn(${JSON.stringify(REN.email)})`); await sleep(3000);
      check(await plays(), `${label}: the same person signs in again: the stream runs on`);
      await film.say(`${label}\nThe stream is left alone.`, 2200);
    });
    await step("5-someone-else", async (film) => {
      await ready(film); await film.say(`${label}\nSomeone else (kai) signs in in the first tab`, 1200);
      await a.eval(`signIn(${JSON.stringify(KAI.email)})`);
      check(await b.until(`location.pathname==="/app"&&${LIBRARY}`, 8000), `${label}: someone else signs in: the streaming tab goes to their own library, not the old address`);
      check(!site.signalOpen, `${label}: ren's stream has ended`);
      await film.say(`${label}\nThe stream has ended; the other tabs belong to kai now.`, 2500);
    });
  }

  await step("6-wrong-password", async (film) => {
    await forget(site, a); await signIn(site, a, true);
    await a.goto(`${site.origin}/app/account/security`); await a.need(`document.querySelector("input[autocomplete=current-password]")`, "the password form"); await sleep(500);
    film.start(a); await film.say(`${label}\nChanging the password, with a wrong current password`, 1000);
    const form = `document.querySelector("input[autocomplete=current-password]").closest("form")`;
    await a.eval(`${form}.scrollIntoView({block:"center"})`);
    await a.type("input[autocomplete=current-password]", "wrong one");
    await a.eval(`window.__n=${form}.querySelectorAll("input[autocomplete=new-password]");__n[0].focus()`); await a.cdp("Input.insertText", { text: "a long new password" });
    await a.eval("__n[1].focus()"); await a.cdp("Input.insertText", { text: "a long new password" }); await sleep(800);
    await a.eval(`${form}.requestSubmit()`);
    if (fixed) check(await a.until(`${form}.innerText.includes("Current password is incorrect.")`, 5000) && (await sleep(1200), await a.eval(`location.pathname.startsWith("/app")&&!!localStorage["quasar.auth.token"]`)), `${label}: the form shows the error and the person stays signed in (#1919)`);
    else check(await a.until(LOGIN, 6000), `${label}: the wrong password leads to the sign-in page (#1919, the bug)`);
    await film.say(`${label}\n${fixed ? "The form says so, and ren stays signed in." : "ren is signed out, without a message about the password."}`, 2500);
  });
  chrome.stop(); site.close();
}

fs.mkdirSync(`${OUT}/raw`, { recursive: true });
/** The server is updated from 0.6.8 to this version while a 0.6.8 tab is still open. */
async function upgrade(old: string, fresh: string) {
  const NOTE = `Object.keys(localStorage).some(k=>k.startsWith("quasar.auth.signed_out."))`, label = "Update from 0.6.8 with a tab open";
  const site = new Site(old); await site.listen();
  const chrome = new Chrome(); await chrome.start(fs.mkdtempSync("/tmp/chrome-"));
  const a = await chrome.tab(), b = await chrome.tab();
  const step = async (name: string, body: (film: Film) => Promise<void>) => {
    log(`--- ${name}`); const film = new Film(`${name}-2-with`);
    try { await body(film); } catch (e) { check(false, `${label}: ${name}: ${String((e as Error).message)}`); }
    await film.save().catch((e) => check(false, `${name} film: ${String(e.message)}`));
  };
  const menuSignOut = (t: Tab) => t.eval(`document.querySelector(".user-btn").click();[...document.querySelectorAll(".usermenu button,.usermenu a")].find(n=>n.textContent.trim()==="Sign out").click()`);
  const oldThenNew = async (remember: boolean) => {
    site.dist = old; await forget(site, a); await signIn(site, a, remember);
    check(await a.eval(`!localStorage["quasar.auth.signed_in_at"]&&!sessionStorage["quasar.auth.signed_in_at"]`), `${label}: tab 1 is the 0.6.8 page (it writes no sign-in time)`);
    site.dist = fresh;
  };
  await step("7-update-old-tab-signs-out", async (film) => {
    await oldThenNew(true); await b.goto(`${site.origin}/app`); await b.need(LIBRARY, "the library in the updated tab");
    film.start(a, b); await film.say(`${label}\nLeft: still the 0.6.8 page. Right: opened after the update. One sign-in.`);
    await menuSignOut(a);
    check(await b.until(LOGIN, 6000), `${label}: the 0.6.8 page signs out: the updated tab follows`);
    await film.say(`${label}\nThe old tab signs out, the updated one follows.`);
  });
  await step("8-update-new-tab-signs-out", async (film) => {
    await oldThenNew(true); await b.goto(`${site.origin}/app`); await b.need(LIBRARY, "the library in the updated tab");
    film.start(a, b); await film.say(`${label}\nLeft: still the 0.6.8 page. Right: opened after the update. One sign-in.`);
    await menuSignOut(b); check(await b.until(LOGIN, 6000) && await b.eval(NOTE), `${label}: the updated tab signs out and leaves its note`);
    await sleep(1500); log("      the 0.6.8 page now shows:", await a.eval("location.pathname"));
    await film.say(`${label}\nThe updated tab signs out. The old page cannot hear of it...`);
    await a.cdp("Page.reload"); check(await a.until(LOGIN, 8000), `${label}: the 0.6.8 page is signed out as soon as it loads again`);
    await film.say(`${label}\n...and is signed out as soon as it loads again.`);
  });
  await step("9-update-tab-only", async (film) => {
    await oldThenNew(false); film.start(a);
    await film.say(`${label}\nSigned in on 0.6.8 with "Keep me signed in" unticked`);
    await a.cdp("Page.reload"); check(await a.until(LIBRARY, 8000), `${label}: a tab-only sign-in from 0.6.8 survives the update and a reload`);
    await film.say(`${label}\nLoaded again after the update: still signed in`);
    await menuSignOut(a); check(await a.until(LOGIN, 6000), `${label}: it signs out`);
    await signIn(site, a, false); await a.cdp("Page.reload"); await sleep(600);
    check(await a.until(LIBRARY, 8000), `${label}: signing in again for this tab only holds over a reload, although a sign-out note exists`);
    await film.say(`${label}\nSigned out, signed in again the same way, loaded again: still signed in`);
  });
  chrome.stop(); site.close();
}

const [dist, which, fresh] = process.argv.slice(2);
if (which === "upgrade") await upgrade(dist, fresh); else await run(dist, which === "with");
log(problems.length ? `\n${problems.length} FAILED:\n${problems.join("\n")}` : "\nall as expected");
process.exit(problems.length ? 1 : 0);
