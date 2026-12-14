// Scenario stream-shaped (#1286): stream-hold plus a timed network-shaping window driven by a
// caller-supplied hook `shape:<level>`. Applies the hook `shape_at_s` after the first frame,
// clears it `shape_for_s` later, writes `shape-applied` / `shape-cleared` timeline steps (ms),
// and records per-window (pre / impaired / post) deltas and medians of the deciding metrics in
// `scenario.json`. Reads only what the product exposes; wraps no browser API.
import { benchRows } from "../benchfold.mjs";
import { cannotRun, crit, errorReason, FIRST_FRAME_LIMIT_S, finite, play, probe, shotCovered, shown, signIn, skipped, verdict, watchApiErrors } from "./stream-common.mjs";
import { check as holdCheck, judge as holdJudge, PARAM_KEYS as HOLD_PARAM_KEYS } from "./stream-hold.mjs";
import { fallbackEvents } from "./transport-fallback.mjs";

export const name = "stream-shaped";
export const SHAPE_LEVEL = /^[a-z0-9-]{1,40}$/;
export const PARAM_KEYS = [...HOLD_PARAM_KEYS, "shape", "shape_at_s", "shape_for_s", "expect_fallback", "fallback_within_s"];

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
];

// Cumulative counters summarised as deltas across each phase (pre / impaired / post).
export const DELTA_KEYS = ["freeze_count", "packets_lost"];
// Per-window gauges/summaries summarised by median across each phase (pre / impaired / post).
export const MEDIAN_KEYS = [
  "stage_assembly_mean_ms",
  "stage_jb_target_mean_ms",
  "jitter_buffer_ms",
  "playout_target_ms",
  "g2g_p50_ms",
  "present_beat_fraction",
  "present_interval_p95_ms",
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
  const { shape, shape_at_s, shape_for_s, expect_fallback, fallback_within_s, ...rest } = p;
  if (typeof shape !== "string" || !SHAPE_LEVEL.test(shape)) {
    return `shape must be a level matching ${SHAPE_LEVEL} (e.g. c2), got ${shown(shape)}`;
  }
  if (!finite(shape_at_s) || shape_at_s < 0) {
    return `shape_at_s must be a non-negative finite number of seconds, got ${shown(shape_at_s)}`;
  }
  if (!finite(shape_for_s) || shape_for_s <= 0) {
    return `shape_for_s must be a positive finite number of seconds, got ${shown(shape_for_s)}`;
  }
  if (expect_fallback !== undefined && typeof expect_fallback !== "boolean") {
    return `expect_fallback must be a boolean, got ${shown(expect_fallback)}`;
  }
  if (expect_fallback !== undefined && rest.transport !== "webtransport") {
    return "expect_fallback requires transport webtransport";
  }
  if (expect_fallback === true) {
    if (!finite(fallback_within_s) || fallback_within_s <= 0) {
      return `fallback_within_s must be a positive finite number of seconds when expect_fallback is true, got ${shown(fallback_within_s)}`;
    }
  } else if (fallback_within_s !== undefined) {
    return "fallback_within_s requires expect_fallback: true";
  }
  const base = holdCheck(rest);
  if (base) return base;
  if (shape_at_s + shape_for_s > rest.hold_s) {
    return `shape_at_s (${shape_at_s}) + shape_for_s (${shape_for_s}) exceeds hold_s (${rest.hold_s})`;
  }
  if (expect_fallback === true && shape_at_s + fallback_within_s > rest.hold_s) {
    return `shape_at_s (${shape_at_s}) + fallback_within_s (${fallback_within_s}) exceeds hold_s (${rest.hold_s})`;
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
 * Summarises the deciding cumulative deltas and per-second medians over the three shaping phases
 * (`pre`, `impaired`, `post`) on the browser clock. Absent keys or empty phases stay `null`, never 0.
 */
export function summarizeWindows({ statsRows = [], benchWindows = [], firstFrameMs = null, shapeAppliedMs = null, shapeClearedMs = null, holdEndMs = null }) {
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

  const phases = [
    ["pre", firstFrameMs, shapeAppliedMs, false],
    ["impaired", shapeAppliedMs, shapeClearedMs, false],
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
    out[phase] = { from_ms: from, to_ms: to, deltas, medians };
  }
  return out;
}

/**
 * Extracts a hook-reported activation timestamp (Unix ms on the runner clock) from a hook result's
 * direct field or stdout (`applied_at_ms=<ms>`, `activated_at_ms=<ms>`, or JSON line with either
 * key), validated to fall inside `[startMs, endMs]`. Returns null when absent or out of range.
 */
export function parseHookActivatedMs(hookResult, startMs, endMs) {
  if (!hookResult || typeof hookResult !== "object" || !finite(startMs) || !finite(endMs)) return null;
  let ts = null;
  if (finite(hookResult.applied_at_ms)) ts = hookResult.applied_at_ms;
  else if (finite(hookResult.activated_at_ms)) ts = hookResult.activated_at_ms;
  else if (typeof hookResult.stdout === "string") {
    for (const line of hookResult.stdout.split(/\r?\n/)) {
      const trimmed = line.trim();
      if (!trimmed) continue;
      const kv = /^(?:applied_at_ms|activated_at_ms)\s*=\s*(\d{10,16})$/.exec(trimmed);
      if (kv) {
        ts = Number(kv[1]);
        break;
      }
      if (trimmed.startsWith("{") && trimmed.endsWith("}")) {
        try {
          const obj = JSON.parse(trimmed);
          if (finite(obj?.applied_at_ms)) { ts = obj.applied_at_ms; break; }
          if (finite(obj?.activated_at_ms)) { ts = obj.activated_at_ms; break; }
        } catch { /* ignore non-JSON stdout lines */ }
      }
    }
  }
  return finite(ts) && ts >= startMs && ts <= endMs ? ts : null;
}

/**
 * Resolves the first `transport.fallback` trace event for `sid` caused by shaping (#1287):
 * - When the hook reported an activation timestamp (`hookReported: true`), measures from
 *   `shapeAppliedMs` (ignoring earlier events).
 * - Otherwise, bounds the delay between `[hookStartMs, hookEndMs]`:
 *   `minS = (event - hookEndMs) / 1000` and `maxS = (event - hookStartMs) / 1000`.
 *   When `hookEndMs > hookStartMs`, an event on or before `hookEndMs` is not known to follow
 *   activation (`"timing-uncertain"`). When `limitS` is given, an event after `hookEndMs` passes
 *   only when the upper bound `maxS <= limitS`, fails when `minS > limitS`, and otherwise stays
 *   `"timing-uncertain"`.
 */
export function fallbackAfterShape(
  events,
  sid,
  { shapeAppliedMs = null, hookStartMs = null, hookEndMs = null, hookReported = false, limitS = null } = {},
) {
  const none = { afterS: null, minS: null, maxS: null, timingUncertain: false, event: null };
  if (!sid || !Array.isArray(events)) return none;
  const want = sid.toLowerCase();
  const mine = events
    .filter((e) => e && e.session === want && finite(e.ts_unix_ms))
    .sort((a, b) => a.ts_unix_ms - b.ts_unix_ms);
  if (hookReported && finite(shapeAppliedMs)) {
    const hit = mine.find((e) => e.ts_unix_ms >= shapeAppliedMs);
    if (!hit) return none;
    const afterS = (hit.ts_unix_ms - shapeAppliedMs) / 1000;
    return { afterS, minS: afterS, maxS: afterS, timingUncertain: false, event: hit };
  }
  const start = finite(hookStartMs) ? hookStartMs : shapeAppliedMs;
  const end = finite(hookEndMs) ? hookEndMs : shapeAppliedMs;
  if (!finite(start) || !finite(end)) return none;
  const hit = mine.find((e) => e.ts_unix_ms >= start);
  if (!hit) return none;
  const minS = (hit.ts_unix_ms - end) / 1000;
  const maxS = (hit.ts_unix_ms - start) / 1000;
  // Unannotated: only an event strictly after the hook finished is known to follow activation.
  if (hit.ts_unix_ms <= end) {
    return { afterS: "timing-uncertain", minS, maxS, timingUncertain: true, event: hit };
  }
  if (finite(limitS)) {
    if (maxS <= limitS) return { afterS: maxS, minS, maxS, timingUncertain: false, event: hit };
    if (minS > limitS) return { afterS: minS, minS, maxS, timingUncertain: false, event: hit };
    return { afterS: "timing-uncertain", minS, maxS, timingUncertain: true, event: hit };
  }
  return { afterS: minS, minS, maxS, timingUncertain: false, event: hit };
}

/**
 * Criteria for `stream-shaped`. When `params.expect_fallback` is absent, inherits `stream-hold`'s
 * criteria unchanged. When `params.expect_fallback` is boolean (#1287), replaces `transport_as_asked`
 * with explicit shaped-transport expectations: on WebTransport when shaping starts, and either
 * stays on WebTransport (`false`) or falls back within `fallback_within_s` with WebRTC `<video>`
 * advancing afterwards (`true`).
 */
export function judgeShaped({
  params,
  session,
  windows,
  frames,
  firstFrameS,
  stats,
  hidden = [],
  videoSamples = [],
  malformedFrames = false,
  thresholds,
  beforeShape = null,
  fallback = { afterS: null, timingUncertain: false, event: null },
  shapeHookStartMs = null,
  shapeAppliedMs = null,
}) {
  const base = holdJudge({ params, session, windows, frames, firstFrameS, stats, hidden, videoSamples, malformedFrames, thresholds });
  if (params.expect_fallback === undefined) return base;

  let beforeCrit;
  if (!beforeShape) {
    beforeCrit = crit("transport_before_shape", null, null, "not judged: shaping was never applied");
  } else {
    const onWt = beforeShape.row?.transport === "webtransport";
    const noReason = !beforeShape.row?.transport_fallback_reason;
    const noEvent = beforeShape.fallbackEvents === 0;
    const noVideo = !(finite(beforeShape.videoFrames) && beforeShape.videoFrames > 0);
    const ok = onWt && noReason && noEvent && noVideo;
    const issues = [];
    if (!onWt) issues.push(`transport=${beforeShape.row?.transport ?? "unknown"}`);
    if (!noReason) issues.push(`transport_fallback_reason=${beforeShape.row.transport_fallback_reason}`);
    if (!noEvent) issues.push(`${beforeShape.fallbackEvents} transport.fallback event(s) before shape`);
    if (!noVideo) issues.push(`<video> already decoded ${beforeShape.videoFrames} frames`);
    beforeCrit = crit(
      "transport_before_shape",
      ok,
      ok ? "webtransport (0 <video> frames, no fallback)" : issues.join("; "),
      "webtransport when shaping starts (no fallback and 0 <video> frames)",
    );
  }

  const out = [];
  for (const c of base) {
    if (c.id === "transport_as_asked") {
      out.push(beforeCrit);
      if (params.expect_fallback === false) {
        const postStart = finite(shapeHookStartMs) ? shapeHookStartMs : shapeAppliedMs;
        const postVideo = finite(postStart)
          ? videoSamples.filter((v) => finite(v.t) && finite(v.videoFrames) && v.t >= postStart && v.videoFrames > 0)
          : [];
        const stayed = Boolean(
          session &&
          session.transport === "webtransport" &&
          !session.transport_fallback_reason &&
          fallback.event === null &&
          postVideo.length === 0,
        );
        const issues = [];
        if (!session) issues.push("no session row");
        else {
          if (session.transport !== "webtransport") issues.push(`transport=${session.transport}`);
          if (session.transport_fallback_reason) issues.push(`fell back (${session.transport_fallback_reason})`);
        }
        if (fallback.event) issues.push(`transport.fallback trace event (${fallback.event.reason})`);
        if (postVideo.length) issues.push(`<video> decoded ${postVideo.at(-1).videoFrames} frames`);
        out.push(
          crit(
            "stays_on_webtransport",
            session ? stayed : null,
            stayed ? "webtransport (no fallback, 0 <video> frames)" : issues.join("; "),
            "stays on webtransport (no fallback and 0 <video> frames)",
          ),
        );
      } else {
        const limitS = params.fallback_within_s;
        let fbCrit;
        if (!beforeShape) {
          fbCrit = crit("fallback_within_limit", null, null, "not judged: shaping was never applied");
        } else if (fallback.timingUncertain) {
          const detail =
            finite(fallback.minS) && finite(fallback.maxS) && fallback.minS > 0
              ? `fallback delay bounded to ${fallback.minS}..${fallback.maxS} s (timing-uncertain; hook reported no activation timestamp)`
              : "fallback occurred during shape hook apply (timing-uncertain; hook reported no activation timestamp)";
          fbCrit = crit("fallback_within_limit", null, null, `not judged: ${detail}, expected <= ${limitS} s`);
        } else if (finite(fallback.afterS)) {
          const lowerS = finite(fallback.minS) ? fallback.minS : fallback.afterS;
          const upperS = finite(fallback.maxS) ? fallback.maxS : fallback.afterS;
          const range = upperS > lowerS ? `${lowerS}..${upperS} s` : `${fallback.afterS} s`;
          fbCrit = crit(
            "fallback_within_limit",
            lowerS >= 0 && upperS <= limitS,
            `${range} (${fallback.event.reason})`,
            `<= ${limitS} s after shape applied`,
          );
        } else {
          fbCrit = crit(
            "fallback_within_limit",
            false,
            session?.transport_fallback_reason
              ? `session row reported ${session.transport_fallback_reason} with no post-shape transport.fallback trace event`
              : "no transport.fallback after shape",
            `<= ${limitS} s after shape applied`,
          );
        }
        out.push(fbCrit);

        let videoCrit;
        if (!beforeShape) {
          videoCrit = crit("webrtc_video_advancing", null, null, "not judged: shaping was never applied");
        } else if (!fallback.event && !session?.transport_fallback_reason) {
          videoCrit = crit("webrtc_video_advancing", false, "no fallback occurred", "<video> (WebRTC) frames advancing after fallback");
        } else {
          const afterMs = finite(fallback.event?.ts_unix_ms) ? fallback.event.ts_unix_ms : shapeAppliedMs;
          const afterSamples = finite(afterMs)
            ? videoSamples.filter((v) => finite(v.t) && finite(v.videoFrames) && v.t >= afterMs)
            : [];
          const advancing =
            afterSamples.length >= 2 &&
            afterSamples.at(-1).videoFrames > afterSamples[0].videoFrames &&
            afterSamples.at(-1).videoFrames > 0;
          videoCrit = crit(
            "webrtc_video_advancing",
            advancing,
            afterSamples.length < 2
              ? "fewer than 2 <video> samples after fallback"
              : `<video> ${afterSamples[0].videoFrames} -> ${afterSamples.at(-1).videoFrames} frames over ${afterSamples.length} samples`,
            "<video> (WebRTC) frames advancing after fallback",
          );
        }
        out.push(videoCrit);
      }
      continue;
    }
    if (params.expect_fallback === true && (c.id === "frameless_seconds" || c.id === "present_cadence")) {
      out.push(crit(c.id, null, null, "not judged: scenario expects a mid-stream transport fallback"));
      continue;
    }
    out.push(c);
  }
  return out;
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
    const tb = (t = now()) => {
      const offset = ctx.clockOffset?.();
      return t + (finite(offset) ? offset : 0);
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
      let shapeHookStartMs = null;
      let shapeHookEndMs = null;
      let shapeAppliedMs = null;
      let shapeAppliedReported = false;
      let shapeClearedMs = null;
      let beforeShape = null;
      let applied = false;
      let cleared = false;

      const applyIfDue = async () => {
        if (!applied && firstFrameAt !== null && now() >= applyAt) {
          const preRow = await api.session(sid);
          beforeShape = {
            row: preRow ? { transport: preRow.transport, transport_fallback_reason: preRow.transport_fallback_reason } : null,
            videoFrames: (await probe(page)).videoFrames,
            fallbackEvents: postedFallbacks.filter((e) => e.session === sid.toLowerCase()).length,
          };
          const hookStartRunnerMs = now();
          shapeHookStartMs = tb(hookStartRunnerMs);
          const hookResult = await ctx.hook(shapeHook, "apply");
          const hookEndRunnerMs = now();
          shapeHookEndMs = tb(hookEndRunnerMs);
          applied = true;
          const activatedRunnerMs = parseHookActivatedMs(hookResult, hookStartRunnerMs, hookEndRunnerMs);
          shapeAppliedReported = activatedRunnerMs !== null;
          shapeAppliedMs = tb(activatedRunnerMs ?? hookEndRunnerMs);
          rec.step("shape-applied", {
            shape: params.shape,
            ms: (activatedRunnerMs ?? hookEndRunnerMs) - firstFrameAt,
            ...(shapeAppliedReported ? { source: "hook" } : {}),
          });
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
      const fallback = fallbackAfterShape(postedFallbacks, sid, {
        shapeAppliedMs,
        hookStartMs: shapeHookStartMs,
        hookEndMs: shapeHookEndMs,
        hookReported: shapeAppliedReported,
        limitS: params.expect_fallback === true ? params.fallback_within_s : null,
      });
      result = {
        criteria: judgeShaped({
          params,
          session: row,
          windows,
          frames,
          firstFrameS,
          stats,
          hidden,
          videoSamples,
          malformedFrames,
          thresholds: ctx.thresholds,
          beforeShape,
          fallback,
          shapeHookStartMs,
          shapeAppliedMs,
        }),
        clock_offset_ms: known ? known.offset_ms : null,
        fallback_after_shape_s: fallback.afterS,
        windows: summarizeWindows({
          statsRows,
          benchWindows: windows,
          firstFrameMs: firstFrameBrowserMs,
          shapeAppliedMs,
          shapeClearedMs,
          holdEndMs: holdEndBrowserMs,
        }),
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
    return {
      ...result,
      ...verdict({
        ...result,
        required: params.expect_fallback === true ? ["fallback_within_limit"] : [],
      }),
    };
  },
};
