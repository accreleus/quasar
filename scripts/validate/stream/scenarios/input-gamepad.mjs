// Scenario input-gamepad (#1283): a synthetic pad of each family in the page, every button, trigger, stick direction and
// d-pad direction one at a time, through the web client's own capture. What the client SENT is judged; what the host's
// pad received is `pass: null` until the reference app logs it. The pad is page-made, so Chrome's own mapping is not tested.
import fs from "node:fs";
import { check as holdCheck } from "./stream-hold.mjs";
import { cannotRun, crit, errorReason, finite, firstFrameCriterion, noteBenchMode, openCdp, play, shotCovered, signIn, skipped, takeLock, verdict, waitFirstFrame, watchApiErrors } from "./stream-common.mjs";

export const name = "input-gamepad";
export const DATA = JSON.parse(fs.readFileSync(new URL("../../../../testdata/gamepad/chrome-pads.json", import.meta.url), "utf8"));
const STEP_MS = 60; // the least a pad change stays: several capture polls
const SEND_WAIT_MS = 1000; // how long its `gp` is waited for, so a late one is not read as the next step's

/** In the page: navigator.getGamepads answers with one synthetic pad, and every `gp` sent on a DataChannel is kept. */
export function installPad() {
  const r = { pad: null, sent: [] };
  window.__e2ePad = r;
  Object.defineProperty(window.navigator, "getGamepads", { configurable: true, value: () => [r.pad] });
  const proto = window.RTCDataChannel.prototype;
  const send = proto.send;
  proto.send = function (d) {
    if (typeof d === "string" && d.includes('"t":"gp"')) r.sent.push(d);
    return send.call(this, d);
  };
  r.connect = (spec) => {
    r.pad = spec === null ? null : { index: 0, id: spec.id, mapping: "standard", connected: true, timestamp: 0, axes: [0, 0, 0, 0], buttons: Array.from({ length: spec.buttons }, () => ({ value: 0, pressed: false, touched: false })) };
  };
  r.set = ({ kind, index, value }) => {
    if (kind === "axes") r.pad.axes[index] = value;
    else r.pad.buttons[index] = { value, pressed: value > 0, touched: value > 0 };
  };
}

const hostAxis = (axis, value) => `${DATA.host_axes[axis]}${value < 0 ? "-" : "+"}`;

/** The controls of one family on one OS, in order: what to move on the pad, and the host control it must reach (null: the host's pad has none). */
export function steps(family, os) {
  const f = DATA.families[family];
  return [
    ...f.controls.slice(0, f.os[os].buttons).map(([label, want], index) => ({ label, kind: "buttons", index, value: 1, want })),
    ...DATA.sticks.map(([label, index, value]) => ({ label, kind: "axes", index, value, want: hostAxis(index, value) })),
  ];
}

/** The host controls the last `gp` of `sent` holds down, or null when there is none or it cannot be read (the page is untrusted). */
export function held(sent) {
  let m;
  try { m = JSON.parse(sent.at(-1)); } catch { return null; }
  if (!Array.isArray(m?.buttons) || !Array.isArray(m.axes)) return null;
  return [
    ...m.buttons.flatMap((v, i) => (finite(v) && v >= 0.5 && DATA.host[i] ? [DATA.host[i]] : [])),
    ...m.axes.flatMap((v, i) => (finite(v) && Math.abs(v) >= 0.5 && DATA.host_axes[i] ? [hostAxis(i, v)] : [])),
  ];
}

export const osKey = (os) => (/^win/i.test(os) ? "win" : /^mac/i.test(os) ? "mac" : /^linux/i.test(os) ? "linux" : null);

/** Why `p` cannot be run, or null (stream-hold's parameters, minus expect_marker). The test user's Nintendo layout setting must be off. */
export function check(p) {
  if ("expect_marker" in p) return 'params has a key input-gamepad does not define: "expect_marker"';
  return holdCheck(p);
}

/**
 * `seen`: `locked`, `sequenceRan`, `transport` (as asked), `rows` ({ family, label, want, got }: `got` is the host controls of the
 * press's last `gp`, null when none was sent), `end` (the host controls the last `gp` of the run holds, null when none was seen).
 */
export function judge({ firstFrameS, seen }) {
  const unsent = "not judged: no first frame, so no pad was connected";
  const noLog = "not judged: the reference app logs no gamepad input. Needs one line per button, trigger, stick and hat change on the session's Xbox 360 pad (evdev control name, value, host time), readable per session by the host half. gamepad-sent.json holds the expected control of every step";
  const nothingSeen = "not judged: no gp message was seen on a DataChannel, and the WebTransport input stream is not visible to the runner";
  const blind = seen.transport === "webtransport" && seen.rows.every((r) => r.got === null);
  const unjudged = !seen.sequenceRan ? unsent : blind ? nothingSeen : null;
  const bad = seen.rows.filter((r) => r.got === null || r.got.join() !== (r.want ?? ""));
  const named = bad.slice(0, 12).map((r) => `${r.family} ${r.label}: expected ${r.want ?? "nothing"}, sent ${r.got?.join() || "nothing"}`);
  const wire = "each press sends exactly its host control (W3C index, control-side of protocol/input.md); buttons the host pad has none for send none. The test user's Nintendo layout is off";
  return [
    firstFrameCriterion(firstFrameS),
    seen.sequenceRan ? crit("pointer_lock_taken", seen.locked, seen.locked ? "the stream surface holds the pointer lock" : "no pointer lock, so the client captured no input", "the stream surface holds the pointer lock: the client sends pad state only while it captures input") : crit("pointer_lock_taken", null, null, unsent),
    unjudged ? crit("wire_matches", null, null, unjudged) : crit("wire_matches", bad.length === 0, bad.length ? `${bad.length} of ${seen.rows.length} wrong: ${named.join("; ")}` : `${seen.rows.length} of ${seen.rows.length} controls as expected`, wire),
    crit("host_controls_match", null, null, noLog),
    unjudged || seen.end === null
      ? crit("nothing_held_at_end", null, null, unjudged ?? nothingSeen)
      : crit("nothing_held_at_end", seen.end.length === 0, seen.end.length ? `still down: ${seen.end.join(", ")}` : "nothing down", "the last gp message the client sent holds nothing (the host's own pad state is not seen here)"),
    crit("input_to_photon_ms", null, null, "not measured for a gamepad: bench mode presses and times a keyboard key only (__qBench.pressKey). The keyboard figure is input-kbm's"),
  ];
}

export default {
  name,
  check,
  async run(page, ctx) {
    const { params, rec, api, client, sleep, now } = ctx;
    const why = cannotRun(params, client);
    if (why) return skipped(why);
    const os = osKey(client.os?.name ?? "");
    if (!os) return skipped("no pad identities for this client's operating system (win, mac and linux only)");
    const cover = params.cover_qr ?? params.app === "Steam";
    const shot = (label) => shotCovered(page, rec, label, cover);
    const pending = watchApiErrors(page, ctx);

    let result;
    let stage = "sign-in";
    try {
      await signIn(page, ctx);
      rec.step("signed-in");
      stage = "the launch";
      const app = (await api.apps()).find((a) => a.name === params.app);
      if (!app) return skipped(`app "${params.app}" is not in this user's catalog`);
      const { sid, tClick } = await play(page, ctx, app);
      stage = "the input";
      const firstFrameAt = await waitFirstFrame(page, ctx, tClick);
      const firstFrameS = firstFrameAt === null ? null : (firstFrameAt - tClick) / 1000;
      rec.step("first-frame", { first_frame_s: firstFrameS });
      await noteBenchMode(page, ctx);
      await shot(firstFrameAt === null ? "no-frame" : "first-frame");

      const seen = { locked: false, sequenceRan: false, transport: params.transport, rows: [], end: null };
      if (firstFrameAt !== null) {
        const lock = await takeLock(page, await openCdp(page), ctx);
        seen.locked = lock.held;
        rec.step("pointer-lock", { held: lock.held, clicks: lock.clicks, hud: lock.hud });
        await page.evaluate(installPad);
        seen.sequenceRan = true;
        const count = () => page.evaluate(() => window.__e2ePad.sent.length);
        const since = (n) => page.evaluate((from) => window.__e2ePad.sent.slice(from), n);
        // Every pad change, plugging and unplugging too, makes the client send: wait for that before the next one.
        // A client that has sent none at all (no pointer lock, WebTransport) is not waited for a second time.
        let silent = false;
        const change = async (fn, arg) => {
          const from = await count();
          await page.evaluate(fn, arg);
          const until = now() + SEND_WAIT_MS;
          do await sleep(STEP_MS);
          while (!silent && (await count()) === from && now() < until);
          silent = (await count()) === 0;
          return since(from);
        };
        const set = (step, value) => change((s) => window.__e2ePad.set(s), { kind: step.kind, index: step.index, value });
        for (const family of Object.keys(DATA.families)) {
          await change((s) => window.__e2ePad.connect(s), DATA.families[family].os[os]);
          for (const step of steps(family, os)) {
            const down = await set(step, step.value);
            await set(step, 0);
            seen.rows.push({ family, label: step.label, want: step.want, got: held(down) });
          }
          // Unplugged before the next one: the client rests its number and hands it on.
          await change(() => window.__e2ePad.connect(null));
        }
        seen.end = held(await since(0));
        rec.json("gamepad-sent.json", { os, steps: seen.rows, held_at_end: seen.end });
        rec.step("sequence-sent", { steps: seen.rows.length });

        const holdUntil = now() + params.hold_s * 1000;
        while (now() < holdUntil) await sleep(Math.min(1000, holdUntil - now()));
        await shot("end");
      }
      const row = await api.session(sid);
      if (!row || row.id !== sid) throw new Error("the API no longer returns the session this run started");
      rec.json("session.json", { session: row });
      result = { criteria: judge({ firstFrameS, seen }), clock_offset_ms: null };
      if (["stopped", "failed"].includes(row.state)) result = { ...result, status: "error", reason: `the session ended during the run (it was ${row.state} before this run stopped it)` };
    } catch (err) {
      const message = errorReason(err);
      if (rec.holding) rec.pageStep("error", { message });
      else rec.step("error", { message });
      result = { status: "error", reason: rec.holding ? `${stage} did not complete (the page's own words are not written before its sign-in is read)` : message, criteria: [], clock_offset_ms: null };
    } finally {
      await Promise.allSettled(pending);
    }
    return { ...result, ...verdict(result) };
  },
};
