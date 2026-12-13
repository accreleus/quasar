// Scenario stream-shaped (#1286): stream-hold plus a timed network-shaping window driven by a
// caller-supplied hook `shape:<level>`. Applies the hook `shape_at_s` after the first frame,
// clears it `shape_for_s` later, writes `shape-applied` / `shape-cleared` timeline steps (ms),
// and records per-window (pre / impaired / post) deltas and medians of the deciding metrics in
// `scenario.json`. Reads only what the product exposes; wraps no browser API.
import { benchRows } from "../benchfold.mjs";
import { cannotRun, errorReason, FIRST_FRAME_LIMIT_S, finite, play, probe, shotCovered, shown, signIn, skipped, verdict, watchApiErrors } from "./stream-common.mjs";
import { check as holdCheck, judge, PARAM_KEYS as HOLD_PARAM_KEYS } from "./stream-hold.mjs";
import { fallbackEvents } from "./transport-fallback.mjs";

export const name = "stream-shaped";
export const SHAPE_LEVEL = /^[a-z0-9-]{1,40}$/;
export const DEFAULT_ONSET_S = 15;
export const PARAM_KEYS = [...HOLD_PARAM_KEYS, "shape", "shape_at_s", "shape_for_s", "verdict", "onset_s"];

const TERMINAL = ["stopped", "failed"];
const FRAME_DRAIN_EVERY_S = 10;
const STATS_POST = /^\/v1\/sessions\/([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})\/stats$/i;
const TRACE_POST = /^\/v1\/sessions\/([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})\/trace\/events$/i;

// Browser stats keys copied from POST /v1/sessions/{id}/stats: the review-checked cadence/visibility
// keys plus the shaped-scenario deciding browser metrics (all defined in docs/session-trace/metrics.json).
export const STATS_KEYS = [
  "present_interval_sd_ms",
  "present_interval_p95_ms",
  "present_beat_fraction",
  "is_hidden",
  "freeze_count",
  "jitter_buffer_ms",
  "playout_target_ms",
  "packets_lost",
  "wt_keyframe_requests",
  "wt_audio_underruns",
  "wt_audio_buffer_ms",
];

// Cumulative counters summarised as deltas across each phase (pre / impaired / post).
export const DELTA_KEYS = ["freeze_count", "packets_lost", "wt_audio_underruns"];
// Per-second count gauges summarised as sums across each phase (pre / impaired / post).
export const SUM_KEYS = ["wt_keyframe_requests"];
// Per-window gauges/summaries summarised by median across each phase (pre / impaired / post).
export const MEDIAN_KEYS = [
  "stage_assembly_mean_ms",
  "stage_jb_target_mean_ms",
  "jitter_buffer_ms",
  "playout_target_ms",
  "g2g_p50_ms",
  "present_beat_fraction",
  "present_interval_p95_ms",
  "wt_audio_buffer_ms",
];

/** Projects the manifest browser keys for `stream-shaped` from a `/stats` POST body. */
export function statsSamples(postData) {
  let body;
  try { body = JSON.parse(postData); } catch { return []; }
  if (!body || typeof body !== "object" || !Array.isArray(body.samples)) return [];
  const out = [];
  for (const s of body.samples) {
    if (!s || typeof s !== "object" || !finite(s.ts_unix_ms) || !s.metrics || typeof s.metrics !== "object" || Array.isArray(s.metrics)) continue;
    const metrics = {};
    for (const k of STATS_KEYS) {
      if (Object.hasOwn(s.metrics, k) && finite(s.metrics[k])) metrics[k] = s.metrics[k];
    }
    if (!Object.keys(metrics).length) continue;
    out.push({ kind: "metric", source: "browser", ts_unix_ms: Math.trunc(s.ts_unix_ms), metrics });
  }
  return out;
}

function dedupStatsRows(entries, sid) {
  const want = sid.toLowerCase();
  const byTs = new Map();
  const out = [];
  for (const { session, row } of entries) {
    if (session !== want) continue;
    const existing = byTs.get(row.ts_unix_ms);
    if (!existing) {
      const copy = { ...row, metrics: { ...row.metrics } };
      byTs.set(row.ts_unix_ms, copy);
      out.push(copy);
    } else {
      for (const [k, v] of Object.entries(row.metrics)) {
        if (!Object.hasOwn(existing.metrics, k)) existing.metrics[k] = v;
      }
    }
  }
  return out;
}

/** The hook required for an entry's `shape` level. */
export function hooks(p) {
  return typeof p?.shape === "string" && SHAPE_LEVEL.test(p.shape) ? [`shape:${p.shape}`] : [];
}

/** Why `p` cannot be run, or null. */
export function check(p) {
  const { shape, shape_at_s, shape_for_s, verdict: mode, onset_s, ...rest } = p;
  if (typeof shape !== "string" || !SHAPE_LEVEL.test(shape)) {
    return `shape must be a level matching ${SHAPE_LEVEL} (e.g. c2), got ${shown(shape)}`;
  }
  if (!finite(shape_at_s) || shape_at_s < 0) {
    return `shape_at_s must be a non-negative finite number of seconds, got ${shown(shape_at_s)}`;
  }
  if (!finite(shape_for_s) || shape_for_s <= 0) {
    return `shape_for_s must be a positive finite number of seconds, got ${shown(shape_for_s)}`;
  }
  if (mode !== undefined && mode !== "keyed") {
    return `verdict must be "keyed" when set, got ${shown(mode)}`;
  }
  if (onset_s !== undefined && (!finite(onset_s) || onset_s <= 0 || onset_s >= shape_for_s)) {
    return `onset_s must be a positive finite number of seconds less than shape_for_s (${shape_for_s}), got ${shown(onset_s)}`;
  }
  const base = holdCheck(rest);
  if (base) return base;
  if (shape_at_s + shape_for_s > rest.hold_s) {
    return `shape_at_s (${shape_at_s}) + shape_for_s (${shape_for_s}) exceeds hold_s (${rest.hold_s})`;
  }
  return null;
}

function median(values) {
  if (!values.length) return null;
  const s = [...values].sort((a, b) => a - b);
  const mid = Math.floor(s.length / 2);
  return s.length % 2 ? s[mid] : (s[mid - 1] + s[mid]) / 2;
}

/**
 * Summarises the deciding cumulative deltas and per-second medians over the shaping phases
 * (`pre`, `impaired`, `impaired_onset`, `impaired_settled`, `post`) on the browser clock.
 * Absent keys or empty phases stay `null`, never 0.
 */
export function summarizeWindows({ statsRows = [], benchWindows = [], firstFrameMs = null, shapeAppliedMs = null, shapeClearedMs = null, holdEndMs = null, onsetS = DEFAULT_ONSET_S }) {
  const points = [];
  for (const row of statsRows) {
    if (row && finite(row.ts_unix_ms) && row.metrics && typeof row.metrics === "object") {
      points.push({ ts: row.ts_unix_ms, metrics: row.metrics });
    }
  }
  for (const w of benchWindows) {
    if (w && typeof w === "object" && finite(w.t_end_ms)) {
      points.push({ ts: w.t_end_ms, metrics: w });
    }
  }
  points.sort((a, b) => a.ts - b.ts);

  const onsetMs = finite(onsetS) && onsetS > 0 ? onsetS * 1000 : DEFAULT_ONSET_S * 1000;
  const onsetEnd =
    finite(shapeAppliedMs) && finite(shapeClearedMs)
      ? Math.min(shapeAppliedMs + onsetMs, shapeClearedMs)
      : null;
  const settledStart =
    finite(onsetEnd) && finite(shapeClearedMs) && onsetEnd < shapeClearedMs ? onsetEnd : null;

  const phases = [
    ["pre", firstFrameMs, shapeAppliedMs, false],
    ["impaired", shapeAppliedMs, shapeClearedMs, false],
    ["impaired_onset", shapeAppliedMs, onsetEnd, false],
    ["impaired_settled", settledStart, shapeClearedMs, false],
    ["post", shapeClearedMs, holdEndMs, true],
  ];

  const out = {};
  for (const [phase, from, to, inclusiveEnd] of phases) {
    if (!finite(from) || !finite(to) || to < from) {
      out[phase] = {
        from_ms: finite(from) ? from : null,
        to_ms: finite(to) ? to : null,
        deltas: Object.fromEntries(DELTA_KEYS.map((k) => [k, null])),
        medians: Object.fromEntries(MEDIAN_KEYS.map((k) => [k, null])),
        sums: Object.fromEntries(SUM_KEYS.map((k) => [k, null])),
        rates: { wt_audio_underruns_per_min: null },
      };
      continue;
    }
    const inPhase = (ts) => ts >= from && (inclusiveEnd ? ts <= to : ts < to);
    const deltas = {};
    for (const k of DELTA_KEYS) {
      let before = null;
      const vals = [];
      for (const pt of points) {
        if (!Object.hasOwn(pt.metrics, k) || !finite(pt.metrics[k])) continue;
        if (pt.ts < from) before = pt.metrics[k];
        else if (inPhase(pt.ts)) vals.push(pt.metrics[k]);
      }
      if (!vals.length) {
        deltas[k] = null;
      } else if (before !== null) {
        const d = vals.at(-1) - before;
        deltas[k] = d >= 0 ? d : null;
      } else if (vals.length >= 2) {
        const d = vals.at(-1) - vals[0];
        deltas[k] = d >= 0 ? d : null;
      } else {
        deltas[k] = null;
      }
    }
    const medians = {};
    for (const k of MEDIAN_KEYS) {
      const vals = [];
      for (const pt of points) {
        if (!inPhase(pt.ts)) continue;
        if (Object.hasOwn(pt.metrics, k) && finite(pt.metrics[k])) vals.push(pt.metrics[k]);
      }
      medians[k] = median(vals);
    }
    const sums = {};
    for (const k of SUM_KEYS) {
      let sum = 0;
      let seen = false;
      for (const pt of points) {
        if (!inPhase(pt.ts)) continue;
        if (Object.hasOwn(pt.metrics, k) && finite(pt.metrics[k])) {
          sum += pt.metrics[k];
          seen = true;
        }
      }
      sums[k] = seen ? sum : null;
    }
    const durMs = to - from;
    const rates = {
      wt_audio_underruns_per_min:
        deltas.wt_audio_underruns !== null && durMs > 0
          ? (deltas.wt_audio_underruns * 60_000) / durMs
          : null,
    };
    out[phase] = { from_ms: from, to_ms: to, deltas, medians, sums, rates };
  }
  return out;
}

/**
 * Seconds from `shape-applied` (on the browser clock) to the first `transport.fallback` trace
 * event posted for `sid` at or after `shapeAppliedMs`, or null when none was posted or either
 * timestamp is missing.
 */
export function fallbackAfterShapeS(events, sid, shapeAppliedMs) {
  if (!sid || !finite(shapeAppliedMs) || !Array.isArray(events)) return null;
  const want = sid.toLowerCase();
  const hit = events
    .filter((e) => e && e.session === want && finite(e.ts_unix_ms) && e.ts_unix_ms >= shapeAppliedMs)
    .sort((a, b) => a.ts_unix_ms - b.ts_unix_ms)[0];
  return hit ? (hit.ts_unix_ms - shapeAppliedMs) / 1000 : null;
}

/**
 * Deciding criteria for `verdict: "keyed"` (#1287, #1694): a keyed run never passes without
 * settled WebTransport audio evidence (zero underruns/min, recorded buffer depth, audio arrival
 * p99) and verified host-half evidence (effective encoder, abr_mode=smooth, keyed pacing mode,
 * ABR writes, and encoder-forced keyframes). Client-only runs and missing wire fields withhold
 * a pass rather than passing silently.
 */
export function judgeKeyed({ windows, params }) {
  if (params?.verdict !== "keyed") return [];
  const settled = windows?.impaired_settled ?? null;
  const underrunsDelta = settled?.deltas?.wt_audio_underruns ?? null;
  const underrunsPerMin = settled?.rates?.wt_audio_underruns_per_min ?? null;
  const bufferMs = settled?.medians?.wt_audio_buffer_ms ?? null;
  const arrivalP99Ms = settled?.medians?.wt_audio_arrival_p99_ms ?? null;
  const hasAudio = underrunsDelta !== null && bufferMs !== null;
  return [
    {
      id: "keyed_audio_evidence",
      pass: hasAudio,
      observed: { wt_audio_underruns: underrunsDelta, wt_audio_buffer_ms: bufferMs },
      expected: "settled wt_audio_underruns and wt_audio_buffer_ms recorded",
    },
    {
      id: "keyed_audio_underruns_settled",
      pass: underrunsPerMin !== null && underrunsPerMin === 0,
      observed: underrunsPerMin,
      expected: "0 / min in impaired_settled",
    },
    {
      id: "keyed_audio_arrival_p99",
      pass: false,
      observed: arrivalP99Ms,
      expected: "wt_audio_arrival_p99_ms recorded and within limit in impaired_settled (#1287)",
    },
    {
      id: "keyed_host_evidence",
      pass: false,
      observed: "client half only",
      expected: "host half verified (effective encoder, abr_mode=smooth, keyed pacing mode, ABR writes, encoder-forced keyframes; #1287)",
    },
  ];
}

export default {
  name,
  hooks,
  check,
  async run(page, ctx) {
    const { params, rec, api, client, now, sleep } = ctx;
    const why = cannotRun(params, client);
    if (why) return skipped(why);

    const cover = params.cover_qr ?? params.app === "Steam";
    const shot = (label) => shotCovered(page, rec, label, cover);
    const tb = () => {
      const offset = ctx.clockOffset?.();
      return now() + (finite(offset) ? offset : 0);
    };

    const pending = watchApiErrors(page, ctx);
    const origin = new URL(ctx.baseUrl).origin;
    const postedStats = [];
    const postedFallbacks = [];
    page.on("request", (q) => {
      let u;
      try { u = new URL(q.url()); } catch { return; }
      if (u.origin !== origin || q.method() !== "POST") return;
      const sm = STATS_POST.exec(u.pathname);
      if (sm) {
        const session = sm[1].toLowerCase();
        for (const row of statsSamples(q.postData?.() ?? "")) postedStats.push({ session, row });
        return;
      }
      const tm = TRACE_POST.exec(u.pathname);
      if (tm) {
        const session = tm[1].toLowerCase();
        for (const ev of fallbackEvents(q.postData?.() ?? "")) postedFallbacks.push({ session, ...ev });
      }
    });

    let result;
    let stage = "sign-in";
    try {
      await signIn(page, ctx);
      rec.step("signed-in");
      stage = "the launch";
      const app = (await api.apps()).find((a) => a.name === params.app);
      if (!app) return skipped(`app "${params.app}" is not in this user's catalog`);

      const { sid, tClick } = await play(page, ctx, app);
      stage = "the hold";

      const frames = [];
      let lastPresent = -Infinity;
      let malformedFrames = false;
      const windows = [];
      let since;
      const pullFrames = async () => {
        const dump = await page.evaluate((c) => window.__qBench?.dump(c) ?? null, since);
        if (Array.isArray(dump?.windows)) {
          if (dump.next) { windows.push(...dump.windows); since = dump.next; } else windows.splice(0, windows.length, ...dump.windows);
        }
        if (dump != null && dump.frames !== undefined && !Array.isArray(dump.frames)) malformedFrames = true;
        for (const f of Array.isArray(dump?.frames) ? dump.frames : []) {
          if (!(f && typeof f === "object" && finite(f.present_ms))) {
            malformedFrames = true;
            continue;
          }
          if (f.present_ms > lastPresent) {
            frames.push(f);
            lastPresent = f.present_ms;
          }
        }
        return dump;
      };

      const hidden = [];
      const videoSamples = [];
      let hiddenFrom = null;
      let revealed = false;
      const look = async () => {
        const p = await probe(page);
        const t = tb();
        if (p.revealed && !revealed) { revealed = true; rec.step("revealed", { since_click_s: (now() - tClick) / 1000 }); }
        videoSamples.push({ t, videoFrames: p.videoFrames });
        if (p.visible !== "visible") hiddenFrom ??= t;
        else if (hiddenFrom !== null) { hidden.push([hiddenFrom, t]); hiddenFrom = null; }
        return p;
      };

      let firstFrameAt = null;
      let firstFrameBrowserMs = null;
      const deadline = tClick + (FIRST_FRAME_LIMIT_S + 90) * 1000;
      while (now() < deadline && firstFrameAt === null) {
        const p = await look();
        if ([p.frames, p.videoFrames].some((n) => finite(n) && n > 0)) {
          firstFrameAt = now();
          firstFrameBrowserMs = tb();
        } else {
          await sleep(250);
        }
      }
      const firstFrameS = firstFrameAt === null ? null : (firstFrameAt - tClick) / 1000;
      rec.step("first-frame", { first_frame_s: firstFrameS });

      const shapeHook = `shape:${params.shape}`;
      const holdUntil = firstFrameAt === null ? now() : firstFrameAt + params.hold_s * 1000;
      const applyAt = firstFrameAt === null ? Infinity : firstFrameAt + params.shape_at_s * 1000;
      const clearAt = firstFrameAt === null ? Infinity : applyAt + params.shape_for_s * 1000;
      let shapeAppliedMs = null;
      let shapeClearedMs = null;
      let applied = false;
      let cleared = false;

      const applyIfDue = async () => {
        if (!applied && firstFrameAt !== null && now() >= applyAt) {
          await ctx.hook(shapeHook, "apply");
          applied = true;
          shapeAppliedMs = tb();
          rec.step("shape-applied", { shape: params.shape, ms: now() - firstFrameAt });
        }
      };
      const clearIfDue = async () => {
        if (applied && !cleared && now() >= clearAt) {
          await ctx.hook(shapeHook, "clear");
          cleared = true;
          shapeClearedMs = tb();
          rec.step("shape-cleared", { shape: params.shape, ms: now() - firstFrameAt });
        }
      };

      await applyIfDue();
      let nextDrain = (firstFrameAt ?? now()) + FRAME_DRAIN_EVERY_S * 1000;
      while (now() < holdUntil) {
        const nextEdge = Math.min(
          holdUntil,
          !applied ? applyAt : Infinity,
          applied && !cleared ? clearAt : Infinity,
          now() + 1000,
        );
        const waitMs = Math.max(0, nextEdge - now());
        if (waitMs > 0) await sleep(waitMs);
        await applyIfDue();
        await clearIfDue();
        const p = await look();
        if (now() >= nextDrain) {
          nextDrain += FRAME_DRAIN_EVERY_S * 1000;
          await pullFrames();
          rec.step("held", { stats: p });
        }
      }
      await clearIfDue();
      const holdEndBrowserMs = firstFrameAt === null ? null : tb();

      if (hiddenFrom !== null) hidden.push([hiddenFrom, tb()]);
      await pullFrames();
      const stats = await page.evaluate(() => window.__qBench?.stats() ?? null);
      const statsRows = dedupStatsRows(postedStats, sid);
      rec.json("bench-windows.json", { windows });
      rec.json("bench-frames.json", { frames });
      rec.jsonl("metrics.jsonl", [...benchRows(windows, 0), ...statsRows]);

      const row = await api.session(sid);
      if (!row || row.id !== sid) throw new Error("the API no longer returns the session this run started");
      if (row.app_id !== undefined && row.app_id !== app.id) throw new Error("the launched session is for another app than the one asked for");
      rec.json("session.json", { session: row });
      const known = [...windows].reverse().find((w) => w?.offset_unknown === false && finite(w.offset_ms));
      const windowSummary = summarizeWindows({
        statsRows,
        benchWindows: windows,
        firstFrameMs: firstFrameBrowserMs,
        shapeAppliedMs,
        shapeClearedMs,
        holdEndMs: holdEndBrowserMs,
        onsetS: params.onset_s ?? DEFAULT_ONSET_S,
      });
      result = {
        criteria: [
          ...judge({ params, session: row, windows, frames, firstFrameS, stats, hidden, videoSamples, malformedFrames, thresholds: ctx.thresholds }),
          ...judgeKeyed({ windows: windowSummary, params }),
        ],
        clock_offset_ms: known ? known.offset_ms : null,
        fallback_after_shape_s: fallbackAfterShapeS(postedFallbacks, sid, shapeAppliedMs),
        windows: windowSummary,
      };
      if (TERMINAL.includes(row.state)) result = { ...result, status: "error", reason: `the session ended during the hold (it was ${row.state} before this run stopped it)` };
      rec.step("hold-done");
      await shot(firstFrameAt === null ? "no-frame" : "end");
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
