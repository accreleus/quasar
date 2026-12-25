// Every clip, started in the order of the brief. One failing clip does not stop the others.
// usage: node proof-clips/run.ts [name prefix ...]
import fs from "node:fs";
import path from "node:path";
import { clip, log, Reply, refuse, results, sleep, StandIn, stills, streaming, type Api, type Clip, type Options } from "./lib.ts";
import * as f from "./fixtures.ts";

const only = process.argv.slice(2);
const jobs: [string, () => Promise<void>][] = [];
const add = (name: string, job: () => Promise<void>) => { if (!only.length || only.some((p) => name.startsWith(p))) jobs.push([name, job]); };
const button = (c: Clip, name: string | RegExp, exact = true) => c.page.getByRole("button", { name, exact: typeof name === "string" && exact });
const text = (c: Clip, t: string | RegExp) => c.page.getByText(t);
const dialog = (c: Clip) => c.page.getByRole("dialog");

// Override 18: the page never scrolls sideways, and nothing named here is wider than the screen or than itself.
async function fits(c: Clip, ...selectors: string[]) {
  for (const selector of selectors) {
    const bad = await c.page.evaluate((s) => {
      const all = [...document.querySelectorAll<HTMLElement>(s)];
      if (document.documentElement.scrollWidth > innerWidth) return `page scrollWidth ${document.documentElement.scrollWidth}`;
      if (!all.length) return "nothing matches";
      return all.map((n) => ({ r: n.getBoundingClientRect(), over: n.scrollWidth - n.clientWidth }))
        .filter(({ r, over }) => r.left < 0 || r.right > innerWidth + 0.5 || over > 1)
        .map(({ r, over }) => `left ${r.left} right ${r.right} over ${over}`).join("; ");
    }, selector);
    if (bad) throw new Error(`${selector} does not fit ${c.page.viewportSize()!.width}: ${bad}`);
    log("fits", selector, c.page.viewportSize()!.width);
  }
}
const admin = (api: Api = {}): Options => ({ user: f.ADMIN, api: f.adminApi(api) });
const launchState = { signalingUrl: "ws://quasar.test/v1/signal", signalingToken: "t0", appName: f.APPS[0].name, appId: f.APPS[0].id, tier: "1280×720@60" };
const player = (api: Api, over: Partial<Options> = {}): Options => ({ user: f.PLAYER, api: f.playerApi(api), size: { width: 1280, height: 800 }, captionBottom: 64, launchState, ...over });
const sessionPath = `/app/session/${f.SID}`;

// ── 1. #1865 ─────────────────────────────────────────────────────────────────
function heldHost(uncertain: boolean) {
  let stage: "held" | "checking" | "online" = "held";
  const at = f.ago(300);
  const a = () => f.host("a", stage === "online" ? {} : { status: "draining", admission_restrictions: [{ owner_kind: "reconciliation", reason: stage === "held" ? "journal_quarantine" : "journal_reconciliation", created_at: at }] });
  return {
    settle: () => { stage = "online"; },
    api: {
      "GET /hosts": () => ({ items: [a(), f.host("b"), f.host("c")], next_cursor: null }),
      [`GET /hosts/${f.HOSTS.a}`]: () => ({ host: a() }),
      [`GET /admin/hosts/${f.HOSTS.a}/journal-review`]: () => f.quarantined(uncertain),
      [`POST /admin/hosts/${f.HOSTS.a}/journal-review/accept-restored`]: async () => { await sleep(700); stage = "checking"; return { state: "pending", review: null, entries: [] }; },
    } as Api,
  };
}
const openReview = async (c: Clip) => { await c.press(button(c, "Review entries")); await c.see(dialog(c).getByRole("listitem"), "the entries"); };
const expandHost = (c: Clip) => c.press(button(c, "Show capacity and storage for studio-a"));

add("01-1865-review", async () => {
  const h = heldHost(false);
  await clip("01-1865-review", "#1865 Fleet: a restored database and a held host", admin(h.api), async (c) => {
    await c.goto("/admin/fleet/hosts", "studio-a takes no sessions: its agent recorded changes this restored database does not know", button(c, "Show capacity and storage for studio-a"), 3000);
    await expandHost(c); await c.see(text(c, "Agent journal review"), "the hold");
    await c.say("The hold is named, with its own way out: Review entries", 3000); await c.still("held");
    await openReview(c);
    await c.say("The dialog lists what the agent recorded. Accept is off until the box is ticked", 4000); await c.still("dialog");
    await c.press(dialog(c).getByRole("checkbox"));
    await c.say("The administrator confirms the database was restored", 2500);
    await c.press(button(c, "Accept as restored history"));
    await c.see(text(c, /Journal history accepted/), "the toast");
    await c.say("Accepted. The control plane now checks the agent's journal", 1500); await c.still("accepted");
    await c.see(text(c, "Agent journal reconciliation"), "the check");
    await c.say("The hold is now only that check", 2500);
    h.settle();
    await text(c, "Agent journal reconciliation").first().waitFor({ state: "detached", timeout: 15000 });
    await c.say("The check is done: studio-a is online and takes sessions again", 3500); await c.still("online");
  });
});
add("01-1865-uncertain", async () => {
  const h = heldHost(true);
  await clip("01-1865-uncertain", "#1865 Fleet: an entry that is uncertain", admin(h.api), async (c) => {
    await c.goto(`/admin/fleet/hosts/${f.HOSTS.a}`, "The host page of studio-a shows the same hold", button(c, "Review entries"), 3000);
    await openReview(c);
    await c.say("One entry is uncertain, so nothing can be accepted: no box, and Accept stays off", 5000); await c.still("dialog");
    await c.press(button(c, "Close"));
    await c.say("The hold stays until the agent settles that change", 3000);
  });
});
add("01-1865-stills", async () => {
  await stills("01-1865-still", () => admin(heldHost(false).api), async (c) => {
    await c.goto("/admin/fleet/hosts", "", button(c, "Show capacity and storage for studio-a"), 600);
    await expandHost(c); await c.see(button(c, "Review entries"), "the hold"); await button(c, "Review entries").first().scrollIntoViewIfNeeded(); await sleep(400); await c.still("line");
    await fits(c, ".exp-row > td > .note");
    await openReview(c); await sleep(500); await c.still("dialog");
    await dialog(c).getByRole("checkbox").check(); await sleep(300); await c.still("ticked");
    await fits(c, "[role=dialog]");
  });
  await stills("01-1865-still-uncertain", () => admin(heldHost(true).api), async (c) => {
    await c.goto(`/admin/fleet/hosts/${f.HOSTS.a}`, "", button(c, "Review entries"), 600);
    await openReview(c); await sleep(500); await c.still("dialog");
  });
});

// ── 2. #1853, #1879 ──────────────────────────────────────────────────────────
const live = () => ({ session: f.session() });
async function withStandIn(c: Clip, o: { hosts: number; holdOffer?: boolean }, body: (s: StandIn) => Promise<void>) {
  const s = await StandIn.on(c.page, o);
  try { await body(s); } finally { await s.close(); }
}
add("02-1853-cancel", async () => {
  let asks = 0;
  const api = { [`GET /sessions/${f.SID}`]: live, [`POST /sessions/${f.SID}/signaling-token`]: () => { asks++; return refuse(503, "agent_not_connected", "host agent not connected"); } };
  await clip("02-1853-cancel", "#1853 Session page: Cancel while the connection recovers", player(api), (c) => withStandIn(c, { hosts: 1 }, async (s) => {
    await c.goto(sessionPath, "The stream starts (a stand-in picture)", c.page.locator("video"), 0);
    await streaming(c.page); await c.say("Streaming", 2500);
    await s.cut(); await c.say("The network path is cut: the picture freezes", 1500);
    s.send({ type: "transport_failed", pc: "video", reason: "ice_failed" });
    await c.see(button(c, "Cancel"), "Cancel on the banner", 30000);
    await c.say("Recovering. The host does not answer, so the page keeps asking for a new connection", 4500); await c.still("recovering");
    await c.press(button(c, "Cancel"));
    await c.see(text(c, "Connection recovery stopped"), "the stop");
    const before = asks;
    await c.say(`Cancel ends the recovery. Requests for a new connection so far: ${before}`, 7000); await c.still("cancelled");
    await c.say(`7 s later: ${asks - before} further requests. The way out is Back to library`, 3500);
    log("asks before", before, "after", asks);
  }));
});
const REFUSED = "The server refused a message this browser sent";
add("02-1879-launch", async () => {
  const api = { [`GET /sessions/${f.SID}`]: () => ({ session: f.session({ launch_phase: "preparing", ready_to_reveal: false, reveal_reason: null, state: "starting", started_at: null }) }) };
  await clip("02-1879-launch", "#1879 Launch: the server refuses this browser's message", player(api), (c) => withStandIn(c, { hosts: 0, holdOffer: true }, async (s) => {
    await c.goto(sessionPath, "A launch is under way", c.page.locator(".sl-root"), 4000);
    await s.sock!.close({ code: 1003, reason: "valid JSON required" });
    await c.see(text(c, REFUSED), "the refusal");
    await c.say("The signaling socket closes with code 1003 and the server's reason.\nThe launch ends with that reason", 6000); await c.still("refused");
    await c.say(`No second attempt: ${s.sockets} socket opened in all (it used to try 12 times)`, 3500);
  }));
});
add("02-1879-stream", async () => {
  await clip("02-1879-stream", "#1879 Mid-stream: the server refuses this browser's message", player({ [`GET /sessions/${f.SID}`]: live }), (c) => withStandIn(c, { hosts: 1 }, async (s) => {
    await c.goto(sessionPath, "The stream starts (a stand-in picture)", c.page.locator("video"), 0);
    await streaming(c.page); await c.say("Streaming", 3000);
    await s.sock!.close({ code: 1003, reason: "text JSON messages required" });
    await c.see(text(c, "The server closed the connection"), "the banner");
    await c.say("The signaling socket closes with code 1003: the banner gives the server's reason", 6000); await c.still("refused");
    await c.say(`No second attempt: ${s.sockets} socket opened in all`, 3000);
  }));
});

// ── 3. #1862, #1795 ──────────────────────────────────────────────────────────
add("03-1862-player", async () => {
  let s = f.session({ launch_phase: "preparing", ready_to_reveal: false, reveal_reason: null, state: "starting", started_at: null });
  await clip("03-1862-player", "#1862 Launch: nobody connected to this session", player({ [`GET /sessions/${f.SID}`]: () => ({ session: s }) }), (c) => withStandIn(c, { hosts: 0, holdOffer: true }, async () => {
    await c.goto(sessionPath, "A launch whose stream never connects (no offer reaches this browser)", c.page.locator(".sl-root"), 4000);
    s = { ...s, state: "stopping", end_reason: "idle_timeout", launch_phase: null, revision: 2 };
    await c.say("The host closes the unattended session. While it is stopping, no verdict yet", 4500); await c.still("stopping");
    s = { ...s, ...f.NEVER_CONNECTED, revision: 3, ended_at: f.ago(0) };
    await c.see(text(c, "Nobody connected to this session"), "the verdict");
    await c.say("Stopped: the page says that nobody connected, not that the game failed", 6000); await c.still("failed");
  }));
});
add("03-1862-admin", async () => {
  const lost = f.adminSession({ ...f.NEVER_CONNECTED, created_at: f.ago(900), started_at: f.ago(890), ended_at: f.ago(560) });
  const fine = f.adminSession({ id: f.uuid("session two"), app_id: f.APPS[4].id, app_name: f.APPS[4].name, state: "stopped", end_reason: "user_stopped", ended_at: f.ago(3000), created_at: f.ago(7000), started_at: f.ago(6990), launch_phase: null });
  const api = {
    "GET /admin/sessions": ({ url }: { url: URL }) => { const st = url.searchParams.get("state"); return { items: st === "active" ? [] : st === "failed" ? [lost] : [lost, fine], next_cursor: null }; },
    [`GET /admin/sessions/${f.SID}/metrics`]: { items: [], next_cursor: null },
    [`GET /admin/sessions/${f.SID}/trace/events`]: { events: [] },
  };
  await clip("03-1862-admin", "#1862 Admin: the same session in the console", admin(api), async (c) => {
    await c.goto("/admin/sessions", "Admin, Sessions", text(c, f.APPS[0].name), 2500);
    await c.press(c.page.getByRole("tab", { name: "Failed sessions" }));
    await c.say("It is listed under Failed", 3000); await c.still("list");
    await c.press(text(c, f.APPS[0].name));
    await c.say("Its page keeps the reason under Diagnostics", 2500);
    await c.press(c.page.locator("summary", { hasText: "Diagnostics" }));
    await c.see(text(c, "Nobody connected to this session"), "the headline");
    await text(c, "Nobody connected to this session").first().evaluate((n) => n.scrollIntoView({ block: "center", behavior: "smooth" }));
    await c.say("The same headline as the player saw, and the host's own words", 5000); await c.still("detail");
  });
});
add("03-1795-relaunch", async () => {
  const prev = f.uuid("previous session"), next = f.APPS[3], old = f.APPS[4];
  let stopped = false, tries = 0;
  const api: Api = {
    "GET /sessions": { items: [], next_cursor: null },
    [`GET /sessions/${prev}`]: () => ({ session: f.session({ id: prev, app_id: old.id, state: stopped ? "stopped" : "stopping", end_reason: "user_stopped", launch_phase: null, ended_at: stopped ? f.ago(0) : null }) }),
    "POST /sessions": () => { tries++; return stopped ? new Reply(201, { session: f.session({ app_id: next.id }), signaling: f.signaling("t1") }) : refuse(409, "home_in_use", "your previous session is still closing", { session_id: prev }, { "retry-after": "2" }); },
    [`GET /sessions/${f.SID}`]: () => ({ session: f.session({ app_id: next.id }) }),
  };
  await clip("03-1795-relaunch", "#1795 Relaunch while the previous game still closes", player(api, { claimH264: true, captionBottom: 14, launchState: undefined }), (c) => withStandIn(c, { hosts: 1 }, async () => {
    const play = c.page.getByRole("button", { name: "Play", exact: true });
    await c.goto(`/app/game/${next.id}`, `${old.name} was stopped a moment ago and is still saving`, play, 2500);
    await c.press(play);
    await c.see(text(c, "Closing previous game…"), "the wait");
    await c.say("Play waits instead of failing: the button and the notice say why", 6000); await c.still("waiting");
    stopped = true;
    await streaming(c.page);
    await c.say(`The previous game has closed, and the launch went through by itself (request ${tries})`, 4000); await c.still("launched");
  }));
});

// ── 4. #641 ──────────────────────────────────────────────────────────────────
add("04-641-identity", async () => {
  const events: object[] = [];
  const metric = (i: number) => ({ source: "agent", ts_unix_ms: Date.now() - i * 2000, metrics: { fps: 60, bitrate_kbps: 7800 + 150 * Math.sin(i), encode_ms: 4 + (i % 3) * 0.3 } });
  const seen = (i: number) => ({ source: "browser", ts_unix_ms: Date.now() - i * 2000, metrics: { fps: 60 - (i % 7 === 0 ? 1 : 0), rtt_ms: 14 + 2 * Math.sin(i / 3), jitter_buffer_ms: 9, decode_ms: 2.1 } });
  const row = () => f.adminSession({ created_at: f.ago(320), started_at: f.ago(310) });
  const api = {
    "GET /admin/sessions": () => ({ items: [row()], next_cursor: null }),
    [`GET /admin/sessions/${f.SID}/metrics`]: () => ({ items: Array.from({ length: 40 }, (_, i) => [metric(39 - i), seen(39 - i)]).flat(), next_cursor: null }),
    [`GET /admin/sessions/${f.SID}/trace/events`]: () => ({ events }),
  };
  await clip("04-641-identity", "#641 Admin session page: a client fails the identity check", admin(api), async (c) => {
    await c.goto(`/admin/sessions/${f.SID}`, "A running session, nothing wrong yet", text(c, f.APPS[0].name), 3500); await c.still("before");
    events.push({ source: "agent", type: "webrtc.remote_description_failed", ts_unix_ms: Date.now(), payload: { pc: "video", reason: "the peer certificate does not match the answer", kind: "fingerprint_mismatch", benign: false } });
    await c.see(text(c, /failed a security check on studio-a/), "the note");
    await c.say("The host reports that a client's certificate did not match.\nThe page says so, what stopped working and what to do", 6500); await c.still("note");
  });
});

// ── 5. #1872, #1874 ──────────────────────────────────────────────────────────
add("05-1872-counts", async () => {
  let migrates = false;
  const api = { "GET /admin/platform/releases": () => f.releaseView(f.offered(migrates)), "POST /admin/jobs/platform.release_detect/run": () => { migrates = true; return new Reply(202, { run_id: f.uuid("job run") }); } };
  await clip("05-1872-counts", "#1872 Releases: the counts in the Update dialog", admin(api), async (c) => {
    await c.goto("/admin/fleet/releases", "9.2.0 is offered. studio-a and studio-b wait for the control plane; studio-c is offline", button(c, /Update Quasar/), 3500);
    await c.press(button(c, /Update Quasar/)); await c.see(dialog(c), "the dialog");
    await c.say("Hosts that only wait for the control plane count as updated: 2 hosts, 1 skipped", 5500); await c.still("no-migration");
    await c.press(dialog(c).getByRole("button", { name: "Cancel", exact: true }));
    await c.press(button(c, /Check now/)); await sleep(1500);
    await c.press(button(c, /Update Quasar/)); await c.see(dialog(c), "the dialog again");
    await c.say("The same with a release that changes the database: still 2 hosts, 1 skipped", 5500); await c.still("migration");
  });
});
add("05-1872-stills", () => stills("05-1872-still", () => admin({ "GET /admin/platform/releases": () => f.releaseView(f.offered(true)) }), async (c) => {
  await c.goto("/admin/fleet/releases", "", button(c, /Update Quasar/), 800);
  await c.press(button(c, /Update Quasar/)); await c.see(dialog(c), "the dialog"); await sleep(500); await c.still("dialog");
  await dialog(c).getByRole("checkbox").last().check(); await sleep(300); await c.still("ticked");
  await fits(c, "[role=dialog]");
}));
add("05-1874-cancel", async () => {
  let active = false, stopping = false, done = false;
  const cp = f.attempt();
  const now = () => {
    const attempts = [cp, f.hostAttempt("a", done ? { state: "succeeded", finished_at: f.ago(0) } : {})];
    return f.run({ attempts, cancel_requested: stopping, cancel_requested_at: stopping ? f.ago(1) : null, ...(done ? { state: "cancelled", finished_at: f.ago(0), current_target: null, current_host_id: null } : {}) });
  };
  const view = () => {
    if (!active) return f.releaseView(f.offered(false));
    const base = f.releaseView(f.offered(false));
    base.installed.control_plane = { ...base.installed.control_plane, version: "9.2.0", source_commit: f.NEW };
    if (done) base.installed.hosts[0] = { ...base.installed.hosts[0], agent_version: "9.2.0", source_commit: f.NEW };
    base.targets = [f.target("control_plane", false, "up_to_date"), done ? f.target("a", false, "up_to_date") : f.target("a", false, "attempt_in_flight"), done ? f.target("b", true) : f.target("b", false, "run_active"), f.target("c", false, "host_offline")];
    if (!done) base.active_apply = { run: now(), attempts: now().attempts };
    return base;
  };
  const api = {
    "GET /admin/platform/releases": view,
    "POST /admin/platform/apply": () => { active = true; return { run: now() }; },
    [`POST /admin/platform/apply/runs/${f.uuid("run")}/cancel`]: () => { stopping = true; return { run: now() }; },
    "GET /admin/platform/attempts": () => ({ attempts: active ? [...now().attempts].reverse() : [] }),
    "GET /admin/platform/apply/runs": () => ({ runs: done ? [now()] : [] }),
  };
  await clip("05-1874-cancel", "#1874 Releases: Cancel while hosts still wait", admin(api), async (c) => {
    await c.goto("/admin/fleet/releases", "Start the update of the instance", button(c, /Update Quasar/), 2000);
    await c.press(button(c, /Update Quasar/)); await c.press(dialog(c).getByRole("button", { name: "Update", exact: true }));
    await c.see(text(c, "Fleet update"), "the run");
    await c.say("(Time skipped) The control plane is done, studio-a updates, studio-b still waits.\nSo Cancel is available", 5500); await c.still("running");
    await c.press(button(c, "Cancel"));
    await c.see(text(c, "The update will stop before its next target."), "the toast");
    await c.say("Cancel is recorded: studio-a finishes, studio-b will not start", 4500); await c.still("cancelling");
    done = true;
    await c.page.getByText("Fleet update", { exact: true }).waitFor({ state: "detached", timeout: 10000 });
    await c.say("The run has ended. studio-b stays on the old release and can be updated later", 4000); await c.still("ended");
  });
});

// ── 6. #1880 ─────────────────────────────────────────────────────────────────
function heldGpu() {
  const hold = { session_id: f.uuid("stuck session"), since: f.ago(185) }; let held = true;
  return { clear: () => { held = false; }, api: { [`GET /hosts/${f.HOSTS.a}/gpus`]: () => ({ items: [f.gpu({ teardown_holds: held ? [hold] : [] })] }) } as Api };
}
const HELD = /This GPU takes no new session/;
add("06-1880-held-gpu", async () => {
  const g = heldGpu();
  await clip("06-1880-held-gpu", "#1880 Host page: a GPU held by a session that has not finished closing", admin(g.api), async (c) => {
    await c.goto(`/admin/fleet/hosts/${f.HOSTS.a}`, "studio-a is online and idle, yet its GPU takes no session", text(c, HELD), 0);
    await text(c, HELD).first().scrollIntoViewIfNeeded(); await sleep(3000);
    await c.say("The Capacity card names the session, how long it has held the GPU, and what to do", 6000); await c.still("held");
    g.clear();
    await text(c, HELD).first().waitFor({ state: "detached", timeout: 15000 });
    await c.say("The host finished closing it: the note clears by itself", 4000); await c.still("cleared");
  });
});
add("06-1880-stills", () => stills("06-1880-still", () => admin(heldGpu().api), async (c) => {
  await c.goto(`/admin/fleet/hosts/${f.HOSTS.a}`, "", text(c, HELD), 500);
  await text(c, HELD).first().evaluate((n) => n.scrollIntoView({ block: "center" })); await sleep(400); await c.still("capacity");
  await c.page.locator(".host-facts").evaluate((n) => n.scrollIntoView({ block: "center" })); await sleep(400); await c.still("facts");
  await fits(c, ".host-facts");
}));

// ── 7. #1801 ─────────────────────────────────────────────────────────────────
function hardware(start: boolean) {
  let drifted = start;
  return { drift: () => { drifted = true; }, api: { [`GET /admin/hosts/${f.HOSTS.a}/policy`]: () => f.policy(drifted), "GET /admin/config/catalog": { knobs: f.KNOBS }, [`GET /admin/hosts/${f.HOSTS.a}/settings`]: f.hostSettings } as Api };
}
const settingsPath = `/admin/fleet/hosts/${f.HOSTS.a}/settings`;
add("07-1801-drift", async () => {
  const h = hardware(false);
  await clip("07-1801-drift", "#1801 Host settings: the hardware settings resolve to something new", admin(h.api), async (c) => {
    await c.goto(settingsPath, "Encoder and GPU are chosen automatically. Applied: vulkan", text(c, "Restart configuration"), 5000); await c.still("applied");
    h.drift();
    await c.see(text(c, f.DRIFT), "the line");
    await c.say("The host's facts changed, and the automatic choice is now va. The page says what that means:\nthe applied configuration stays until you approve", 7000); await c.still("policy");
    await button(c, "Review this configuration").first().evaluate((n) => n.scrollIntoView({ block: "center", behavior: "smooth" }));
    await c.say("The same line sits by the approval, with the values to approve", 6000); await c.still("approval");
  });
});
add("07-1801-stills", () => stills("07-1801-still", () => admin(hardware(true).api), async (c) => {
  await c.goto(settingsPath, "", text(c, f.DRIFT), 800); await c.still("policy");
  await text(c, "Restart configuration").first().evaluate((n) => n.scrollIntoView({ block: "center" })); await sleep(400); await c.still("approval");
  await c.press(button(c, "Review this configuration"));
  await c.page.locator(".idle-review").evaluate((n) => n.scrollIntoView({ block: "center" })); await sleep(400); await c.still("review");
  await fits(c, ".cset");
}));

// ── 8. #1870 ─────────────────────────────────────────────────────────────────
add("08-1870-restored", async () => {
  let old = true;
  const cp = () => f.attempt({ ...(old ? {} : { state: "failed", reason: "rolled_back" }), created_at: f.ago(5400), started_at: f.ago(5390), finished_at: f.ago(old ? 5300 : 600) });
  const api = {
    "GET /admin/platform/releases": () => f.releaseView(f.offered(false)),
    "GET /admin/platform/attempts": () => ({ attempts: [cp()] }),
    "GET /admin/platform/apply/runs": () => ({ runs: [f.run({ state: old ? "succeeded" : "failed", attempts: [cp()], current_target: null, current_host_id: null, created_at: f.ago(5400), finished_at: f.ago(old ? 5300 : 600) })] }),
  };
  await clip("08-1870-restored", "#1870 Releases: an update that a restore undid", admin(api), async (c) => {
    const history = c.page.locator(".card", { has: c.page.getByText("Apply history", { exact: true }) }).last();
    const show = () => history.evaluate((n) => n.scrollIntoView({ block: "center" }));
    await c.goto("/admin/fleet/releases", "BEFORE, as the old server answered: 9.1.0 is installed again after a restore,\nyet the update to 9.2.0 still reads as succeeded", history, 0);
    await show(); await sleep(5500); await c.still("before");
    old = false;
    await c.goto("/admin/fleet/releases", "AFTER, as the server answers now: the last fleet update reads Rolled back, not Failed", text(c, "Last fleet update"), 5500); await c.still("after-run");
    await show();
    await c.say("The history says it was rolled back, and by what", 6000); await c.still("after-history");
  });
});

add("08-1870-stills", () => stills("08-1870-still", () => {
  const cp = f.attempt({ state: "failed", reason: "rolled_back", created_at: f.ago(5400), started_at: f.ago(5390), finished_at: f.ago(600) });
  return admin({
    "GET /admin/platform/releases": () => f.releaseView(f.offered(false)),
    "GET /admin/platform/attempts": () => ({ attempts: [cp] }),
    "GET /admin/platform/apply/runs": () => ({ runs: [f.run({ state: "failed", attempts: [cp], current_target: null, current_host_id: null, created_at: f.ago(5400), finished_at: f.ago(600) })] }),
  });
}, async (c) => {
  await c.goto("/admin/fleet/releases", "", text(c, "Last fleet update"), 800);
  await text(c, "A restore undid this update.").first().evaluate((n) => n.scrollIntoView({ block: "center" })); await sleep(400); await c.still("run");
  await fits(c, ".attempt-progress", ".table-wrap:has(.attempt-progress)");
}));

// ── 9. #1869 ─────────────────────────────────────────────────────────────────
add("09-1869-audit", async () => {
  await clip("09-1869-audit", "#1869 Audit log: host policy, idle apply and journal actions", admin({ "GET /admin/activity": { items: f.AUDIT, next_cursor: null } }), async (c) => {
    await c.goto("/admin/audit", "Changes to a host's policy are now in the audit log", button(c, "Expand entry"), 4500); await c.still("list");
    await c.press(button(c, "Expand entry").nth(3));
    await c.say("A policy change: which settings, never their values, and the approval it revoked", 5500); await c.still("policy");
    await c.press(button(c, "Expand entry").nth(0));
    await c.say("Accepting restored journal history names the entries that were accepted", 5500); await c.still("journal");
    await c.press(button(c, "Expand all")); await c.say("The approval and the cancel of an idle apply", 4500); await c.still("all");
  });
});

// ── 10. #1528 ────────────────────────────────────────────────────────────────
add("10-1528-reveal", async () => {
  const NOTICE = "Still starting the game", boot = 10;
  let cap: number | null = 0, drawn = false;
  const api = { [`GET /sessions/${f.SID}`]: () => ({ session: f.session({ launch_phase: drawn ? "ready" : "booting", ready_to_reveal: drawn, reveal_reason: drawn ? "app_drawn" : null, revision: drawn ? 2 : 1, budgets: { start_timeout_s: 300, swap_ready_timeout_s: 120, app_boot_timeout_s: boot, reveal_cap_s: cap, assign_timeout_s: null } }) }) };
  await clip("10-1528-reveal", "#1528 Launch: the reveal limit is set to 0 (off)", player(api, { captionTop: true }), (c) => withStandIn(c, { hosts: 2 }, async () => {
    await c.goto(sessionPath, "BEFORE, as the old server answered (limit 0 sent as 0 seconds):\nthe notice is there at once", text(c, NOTICE), 0);
    await sleep(5500); await c.still("before");
    cap = null;
    await c.page.goto("http://quasar.test" + sessionPath);
    const at = Date.now();
    await c.say(`AFTER, as the server answers now (0 means no limit): the game is starting, with no notice.\nBoot time limit in this mock: ${boot} s`, 6500); await c.still("after-quiet");
    if (await text(c, NOTICE).isVisible()) throw new Error("the notice is up before the boot time limit");
    await c.see(text(c, NOTICE), "the notice");
    await c.say(`The notice comes after the boot time limit (${((Date.now() - at) / 1000).toFixed(0)} s after the page opened)`, 4000); await c.still("after-notice");
    drawn = true;
    await streaming(c.page);
    await c.say("The game drew its first frame: the stream is shown", 3000);
  }));
});

fs.mkdirSync(path.join(import.meta.dirname, "out"), { recursive: true });
await Promise.all(jobs.map(([name, job]) => job().catch((e) => results.push({ name, ok: false, note: String(e).slice(0, 200) }))));
fs.rmSync(path.join(import.meta.dirname, "out/raw"), { recursive: true, force: true });
for (const r of results.sort((a, b) => a.name.localeCompare(b.name))) console.log(r.ok ? "ok    " : "FAILED", r.name, r.note);
process.exit(results.some((r) => !r.ok) || !results.length ? 1 : 0);
