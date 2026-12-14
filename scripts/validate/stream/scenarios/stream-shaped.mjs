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
/** The one symbolic shape check (a level name, never a command), shared by this scenario, run.mjs and post.mjs. */
export const isShapeLevel = (v) => typeof v === "string" && SHAPE_LEVEL.test(v);
export const PARAM_KEYS = [...HOLD_PARAM_KEYS, "shape", "shape_at_s", "shape_for_s", "expect_fallback", "fallback_within_s"];
export const TRANSITION_TOLERANCE_MS = 2000;
export const COUNTER_EDGE_TOLERANCE_MS = 2000;
// The browser polls /stats every 1 s and posts every 5 s: a sample at or past the hold end is posted within ~6 s.
export const STATS_FLUSH_WAIT_MS = 8000;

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
// Medians only the WebRTC client measures: the WebTransport client posts none of them (web/src/webtransport/telemetry.ts).
export const WEBRTC_ONLY_MEDIAN_KEYS = ["jitter_buffer_ms", "stage_assembly_mean_ms", "stage_jb_target_mean_ms"];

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
  return isShapeLevel(p?.shape) ? [`shape:${p.shape}`] : [];
}

/** Why `p` cannot be run, or null. */
export function check(p) {
  const { shape, shape_at_s, shape_for_s, expect_fallback, fallback_within_s, ...rest } = p;
  if (!isShapeLevel(shape)) {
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

function latestStatsTs(entries, sid) {
  const want = sid.toLowerCase();
  let latest = -Infinity;
  for (const { session, row } of entries) {
    if (session === want && finite(row?.ts_unix_ms) && row.ts_unix_ms > latest) latest = row.ts_unix_ms;
  }
  return latest;
}

/**
 * Checks that shaping apply/clear transitions and post-window duration stayed within
 * `toleranceMs` of the scheduled edges. Returns a failure reason string, or null when valid.
 */
export function checkTransitionTiming({
  plannedApplyAt = null,
  appliedAt = null,
  plannedClearAt = null,
  clearedAt = null,
  holdEndAt = null,
  postMs = 0,
  toleranceMs = TRANSITION_TOLERANCE_MS,
} = {}) {
  if (!finite(appliedAt) || !finite(clearedAt)) {
    return `shaping transitions did not complete (applied=${finite(appliedAt)}, cleared=${finite(clearedAt)})`;
  }
  if (!finite(plannedApplyAt) || Math.abs(appliedAt - plannedApplyAt) > toleranceMs) {
    const drift = finite(plannedApplyAt) ? Math.round(appliedAt - plannedApplyAt) : "unknown";
    return `shaping apply transition outside timing tolerance (drift ${drift} ms, tolerance ${toleranceMs} ms)`;
  }
  if (!finite(plannedClearAt) || Math.abs(clearedAt - plannedClearAt) > toleranceMs) {
    const drift = finite(plannedClearAt) ? Math.round(clearedAt - plannedClearAt) : "unknown";
    return `shaping clear transition outside timing tolerance (drift ${drift} ms, tolerance ${toleranceMs} ms)`;
  }
  if (postMs > 0 && (!finite(holdEndAt) || holdEndAt - clearedAt < postMs - toleranceMs)) {
    const got = finite(holdEndAt) ? Math.round(holdEndAt - clearedAt) : "unknown";
    return `post-shaping window truncated outside timing tolerance (got ${got} ms, want >= ${postMs - toleranceMs} ms)`;
  }
  return null;
}

/**
 * Summarises the deciding cumulative deltas and per-second medians over the three shaping phases
 * (`pre`, `impaired`, `post`) on the browser clock.
 *
 * - Windowed gauges (`MEDIAN_KEYS`) are bucketed by BOTH window bounds (`start >= from && end <= to`),
 *   excluding straddlers so a window ending exactly at `shapeAppliedMs` is clean (`pre`), not `impaired`.
 *   A /stats sample covers the time since the session's previous sample (the client's previous poll), so
 *   its start is that sample's `ts_unix_ms`; the first sample has no measured start and is not windowed.
 * - Cumulative counters (`DELTA_KEYS`) require bounded coverage (`<= counterEdgeToleranceMs`) at both
 *   edges of the phase; sparse edges yield `null` rather than an under- or over-attributed delta.
 * - Absent keys or empty phases stay `null`, never 0.
 */
export function summarizeWindows({
  statsRows = [],
  benchWindows = [],
  firstFrameMs = null,
  shapeAppliedMs = null,
  shapeClearedMs = null,
  holdEndMs = null,
  counterEdgeToleranceMs = COUNTER_EDGE_TOLERANCE_MS,
}) {
  const counterPoints = statsRows
    .filter((row) => row && finite(row.ts_unix_ms) && row.metrics && typeof row.metrics === "object")
    .map((row) => ({ ts: row.ts_unix_ms, metrics: row.metrics }))
    .sort((a, b) => a.ts - b.ts);
  const windowedSamples = [];
  counterPoints.forEach((pt, i) => {
    const start = i > 0 ? counterPoints[i - 1].ts : null;
    if (start !== null && pt.ts > start) windowedSamples.push({ start, end: pt.ts, metrics: pt.metrics });
  });
  for (const w of benchWindows) {
    if (w && typeof w === "object" && finite(w.t_start_ms) && finite(w.t_end_ms) && w.t_end_ms > w.t_start_ms) {
      windowedSamples.push({ start: w.t_start_ms, end: w.t_end_ms, metrics: w });
    }
  }

  const phases = [
    ["pre", firstFrameMs, shapeAppliedMs],
    ["impaired", shapeAppliedMs, shapeClearedMs],
    ["post", shapeClearedMs, holdEndMs],
  ];

  const out = {};
  for (const [phase, from, to] of phases) {
    if (!finite(from) || !finite(to) || to <= from) {
      out[phase] = {
        from_ms: finite(from) ? from : null,
        to_ms: finite(to) ? to : null,
        deltas: Object.fromEntries(DELTA_KEYS.map((k) => [k, null])),
        medians: Object.fromEntries(MEDIAN_KEYS.map((k) => [k, null])),
      };
      continue;
    }
    const deltas = {};
    for (const k of DELTA_KEYS) {
      let before = null;
      let afterStart = null;
      let endPt = null;
      const endLo = Math.max(from, to - counterEdgeToleranceMs);
      for (const pt of counterPoints) {
        if (!Object.hasOwn(pt.metrics, k) || !finite(pt.metrics[k])) continue;
        const val = pt.metrics[k];
        if (pt.ts >= from - counterEdgeToleranceMs && pt.ts <= from) {
          before = { ts: pt.ts, val };
        } else if (afterStart === null && pt.ts > from && pt.ts <= Math.min(to, from + counterEdgeToleranceMs)) {
          afterStart = { ts: pt.ts, val };
        }
        if (pt.ts >= endLo && pt.ts <= to) {
          endPt = { ts: pt.ts, val };
        }
      }
      const startPt = before ?? (from === firstFrameMs ? afterStart : null);
      if (startPt && endPt && endPt.ts > startPt.ts) {
        const d = endPt.val - startPt.val;
        deltas[k] = d >= 0 ? d : null;
      } else {
        deltas[k] = null;
      }
    }
    const medians = {};
    for (const k of MEDIAN_KEYS) {
      const vals = [];
      for (const sample of windowedSamples) {
        if (sample.start < from || sample.end > to) continue;
        if (Object.hasOwn(sample.metrics, k) && finite(sample.metrics[k])) vals.push(sample.metrics[k]);
      }
      medians[k] = median(vals);
    }
    out[phase] = { from_ms: from, to_ms: to, deltas, medians };
  }
  return out;
}

/**
 * The bench windows to post, so bench files each in the phase this scenario judged it in (#1286):
 * only windows wholly inside one phase (`edges` = first frame, apply, clear, hold end), on the browser
 * clock of the marks and /stats rows (host stamps dropped), stamped 1 ms before their end so bench's
 * half-open [impair, clear) split agrees with the scenario's whole-window rule at both edges.
 */
export function postedWindows(windows, edges) {
  return windows
    .filter((w) => w && typeof w === "object" && finite(w.t_start_ms) && finite(w.t_end_ms) && w.t_end_ms - w.t_start_ms >= 1 && inPhase(w.t_start_ms, w.t_end_ms, edges))
    .map((w) => ({ ...w, last_host_time_ms: null, t_end_host_ms: null, t_end_ms: w.t_end_ms - 1 }));
}

/** Is [start, end] wholly inside one judged phase (`edges` = first frame, apply, clear, hold end)? */
const inPhase = (start, end, edges) => [0, 1, 2].some((i) => finite(edges[i]) && finite(edges[i + 1]) && start >= edges[i] && end <= edges[i + 1]);

/**
 * The /stats rows to post, by the same rule as `postedWindows` (#1286): a poll covers the time since
 * the previous poll, so one with no previous poll, or across an edge, is in no judged phase and is
 * not posted; the rest are stamped 1 ms before their end. The collector applies it to the control
 * plane's raw copies too, so both land on the same stamps. Counters for the scenario's own deltas
 * are read from the raw polls, not from these.
 */
export function postedPolls(rows, edges) {
  const polls = rows.filter((r) => r && finite(r.ts_unix_ms)).sort((a, b) => a.ts_unix_ms - b.ts_unix_ms);
  return polls.flatMap((r, i) =>
    i > 0 && r.ts_unix_ms - polls[i - 1].ts_unix_ms >= 1 && inPhase(polls[i - 1].ts_unix_ms, r.ts_unix_ms, edges) ? [{ ...r, ts_unix_ms: r.ts_unix_ms - 1 }] : [],
  );
}

/**
 * Lists any deciding shaped-window metrics missing (`null` / non-finite) across the active phases.
 * A non-empty list invalidates the A/B run (no pass).
 */
export function missingWindowMetrics(summary, { pre = true, impaired = true, post = true, expectMarker = true, transport = "webrtc" } = {}) {
  const active = [
    ...(pre ? ["pre"] : []),
    ...(impaired ? ["impaired"] : []),
    ...(post ? ["post"] : []),
  ];
  const medianKeys = MEDIAN_KEYS.filter(
    (k) => (expectMarker || k !== "g2g_p50_ms") && (transport !== "webtransport" || !WEBRTC_ONLY_MEDIAN_KEYS.includes(k)),
  );
  const missing = [];
  for (const phase of active) {
    const p = summary?.[phase];
    for (const k of DELTA_KEYS) {
      if (!finite(p?.deltas?.[k])) missing.push(`${phase}.deltas.${k}`);
    }
    for (const k of medianKeys) {
      if (!finite(p?.medians?.[k])) missing.push(`${phase}.medians.${k}`);
    }
  }
  return missing;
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
      const postMs = Math.max(0, (params.hold_s - params.shape_at_s - params.shape_for_s) * 1000);
      let holdUntil = firstFrameAt === null ? now() : firstFrameAt + params.hold_s * 1000;
      const plannedApplyAt = firstFrameAt === null ? Infinity : firstFrameAt + params.shape_at_s * 1000;
      let clearAt = Infinity;
      let appliedAt = null;
      let clearedAt = null;
      let shapeHookStartMs = null;
      let shapeHookEndMs = null;
      let shapeAppliedMs = null;
      let shapeAppliedReported = false;
      let shapeClearedMs = null;
      let beforeShape = null;
      let applied = false;
      let cleared = false;
      const marks = [];

      const applyIfDue = async () => {
        if (!applied && firstFrameAt !== null && now() >= plannedApplyAt) {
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
          appliedAt = activatedRunnerMs ?? hookEndRunnerMs;
          shapeAppliedMs = Math.trunc(tb(appliedAt)); // the edge judged here is the mark posted
          clearAt = appliedAt + params.shape_for_s * 1000;
          holdUntil = Math.max(holdUntil, clearAt + postMs);
          marks.push({ ts_unix_ms: shapeAppliedMs, mark: "impair", level: params.shape });
          rec.step("shape-applied", {
            shape: params.shape,
            ms: appliedAt - firstFrameAt,
            ...(shapeAppliedReported ? { source: "hook" } : {}),
          });
        }
      };
      const clearIfDue = async () => {
        if (applied && !cleared && now() >= clearAt) {
          await ctx.hook(shapeHook, "clear");
          cleared = true;
          clearedAt = now();
          shapeClearedMs = Math.trunc(tb(clearedAt));
          holdUntil = Math.max(holdUntil, clearedAt + postMs);
          marks.push({ ts_unix_ms: shapeClearedMs, mark: "clear", level: params.shape });
          rec.step("shape-cleared", { shape: params.shape, ms: clearedAt - firstFrameAt });
        }
      };

      await applyIfDue();
      let nextDrain = (firstFrameAt ?? now()) + FRAME_DRAIN_EVERY_S * 1000;
      while (now() < holdUntil) {
        const nextEdge = Math.min(
          holdUntil,
          !applied ? plannedApplyAt : Infinity,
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
      const holdEndAt = firstFrameAt === null ? null : now();
      const holdEndBrowserMs = firstFrameAt === null ? null : tb();

      if (hiddenFrom !== null) hidden.push([hiddenFrom, tb()]);
      await pullFrames();
      const stats = await page.evaluate(() => window.__qBench?.stats() ?? null);
      // Wait for a /stats sample at or past the hold end: it proves every sample before the boundary
      // was posted (batches post in order). The cutoff below stays at holdEndBrowserMs.
      let flushed = holdEndBrowserMs === null;
      const flushDeadline = now() + STATS_FLUSH_WAIT_MS;
      while (!flushed) {
        flushed = latestStatsTs(postedStats, sid) >= holdEndBrowserMs;
        if (flushed || now() >= flushDeadline) break;
        await sleep(Math.min(250, flushDeadline - now()));
      }
      const statsRows = dedupStatsRows(postedStats, sid).filter(
        (row) => holdEndBrowserMs === null || row.ts_unix_ms <= holdEndBrowserMs,
      );
      rec.json("bench-windows.json", { windows });
      rec.json("bench-frames.json", { frames });
      const edges = [firstFrameBrowserMs, shapeAppliedMs, shapeClearedMs, holdEndBrowserMs];
      rec.jsonl("metrics.jsonl", [...benchRows(postedWindows(windows, edges), 0), ...postedPolls(statsRows, edges)]);
      if (marks.length) rec.jsonl("marks.jsonl", marks);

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
      const windowSummary = summarizeWindows({
        statsRows,
        benchWindows: windows,
        firstFrameMs: firstFrameBrowserMs,
        shapeAppliedMs,
        shapeClearedMs,
        holdEndMs: holdEndBrowserMs,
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
        windows: windowSummary,
        ...(applied ? { shaping: params.shape } : {}),
      };
      if (TERMINAL.includes(row.state)) {
        result = { ...result, status: "error", reason: `the session ended during the hold (it was ${row.state} before this run stopped it)` };
      } else if (firstFrameAt !== null) {
        // Expecting a mid-stream fallback (#1287) judges fallback timing via fallback_within_limit
        // (including bounded slow/unannotated hooks) and switches transports mid-hold, so A/B
        // transition-tolerance and steady-state phase-window coverage checks apply only when no
        // mid-stream fallback is expected.
        const expectFallback = params.expect_fallback === true;
        const timingProblem = expectFallback
          ? null
          : checkTransitionTiming({
              plannedApplyAt,
              appliedAt,
              plannedClearAt: clearAt,
              clearedAt,
              holdEndAt,
              postMs,
            });
        const problem =
          timingProblem ??
          (expectFallback || flushed ? null : `no /stats sample reached the hold end within ${STATS_FLUSH_WAIT_MS} ms (flush timeout): the post window's coverage is unknown`) ??
          (known ? null : "the browser-to-host clock offset was never measured: the host's series cannot be put on the marks' clock");
        const missing =
          problem || expectFallback
            ? []
            : missingWindowMetrics(windowSummary, {
                pre: params.shape_at_s > 0,
                impaired: true,
                post: postMs > 0,
                expectMarker: params.expect_marker !== false,
                transport: params.transport,
              });
        if (problem) {
          result = { ...result, status: "error", reason: problem };
        } else if (missing.length) {
          const shownMissing = missing.slice(0, 6).join(", ");
          const extra = missing.length > 6 ? ` (+${missing.length - 6} more)` : "";
          result = { ...result, status: "error", reason: `missing deciding shaped-window metrics: ${shownMissing}${extra}` };
        }
      }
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
