// Scenario stream-shaped (#1286): stream-hold plus a timed network-shaping window driven by a
// caller-supplied hook `shape:<level>`. Applies the hook `shape_at_s` after the first frame,
// clears it `shape_for_s` later, writes `shape-applied` / `shape-cleared` timeline steps (ms),
// and records per-window (pre / impaired / post) deltas and medians of the deciding metrics in
// `scenario.json`. Reads only what the product exposes; wraps no browser API.
import { benchRows } from "../benchfold.mjs";
import { cannotRun, errorReason, FIRST_FRAME_LIMIT_S, finite, play, probe, shotCovered, shown, signIn, skipped, verdict, watchApiErrors } from "./stream-common.mjs";
import { check as holdCheck, hitchCount, instrumentShare, INSTRUMENT_MIN_SHARE, judge, observeWindows, PARAM_KEYS as HOLD_PARAM_KEYS } from "./stream-hold.mjs";
import { fallbackEvents } from "./transport-fallback.mjs";

export const name = "stream-shaped";
export const SHAPE_LEVEL = /^[a-z0-9-]{1,40}$/;
/** The one symbolic shape check (a level name, never a command), shared by this scenario, run.mjs and post.mjs. */
export const isShapeLevel = (v) => typeof v === "string" && SHAPE_LEVEL.test(v);
export const DEFAULT_ONSET_S = 15;
export const PARAM_KEYS = [...HOLD_PARAM_KEYS, "shape", "shape_at_s", "shape_for_s", "verdict", "onset_s", "recover_within_s", "freeze_max_s", "abr_down"];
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
  "wt_audio_underruns",
  "wt_audio_buffer_ms",
  "wt_audio_arrival_p99_ms",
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
  "wt_audio_arrival_p99_ms",
];
// Medians only the WebRTC client measures: the WebTransport client posts none of them (web/src/webtransport/telemetry.ts).
export const WEBRTC_ONLY_MEDIAN_KEYS = ["jitter_buffer_ms", "stage_assembly_mean_ms", "stage_jb_target_mean_ms"];
// WebTransport audio-only keys: absent on WebRTC and silent apps, and enforced by judgeKeyed for verdict: "keyed".
const OPTIONAL_AUDIO_DELTA_KEYS = ["wt_audio_underruns"];
const OPTIONAL_AUDIO_MEDIAN_KEYS = ["wt_audio_buffer_ms", "wt_audio_arrival_p99_ms"];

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
  const { shape, shape_at_s, shape_for_s, verdict: mode, onset_s, recover_within_s, freeze_max_s, abr_down, ...rest } = p;
  if (!isShapeLevel(shape)) {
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
  if (recover_within_s !== undefined && (!finite(recover_within_s) || recover_within_s < 0)) {
    return `recover_within_s must be a non-negative finite number of seconds, got ${shown(recover_within_s)}`;
  }
  if (freeze_max_s !== undefined && (!finite(freeze_max_s) || freeze_max_s < 0)) {
    return `freeze_max_s must be a non-negative finite number of seconds, got ${shown(freeze_max_s)}`;
  }
  if (abr_down !== undefined && abr_down !== true) {
    return `abr_down must be true when set, got ${shown(abr_down)}`;
  }
  if (mode === "keyed" && [recover_within_s, freeze_max_s, abr_down].some((v) => v !== undefined)) {
    return "recover_within_s, freeze_max_s and abr_down are not judged for verdict \"keyed\"";
  }
  if ((recover_within_s === undefined) !== (freeze_max_s === undefined)) {
    return "recover_within_s and freeze_max_s go together: either one takes the shaped and later seconds out of the hold's own criteria";
  }
  const base = holdCheck(rest);
  if (base) return base;
  if (recover_within_s !== undefined && recover_within_s >= rest.hold_s - shape_at_s - shape_for_s) {
    return `recover_within_s (${recover_within_s}) must be shorter than the post window (hold_s - shape_at_s - shape_for_s)`;
  }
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
 * Summarises the deciding cumulative deltas, per-second medians, sums and rates over the shaping
 * phases (`pre`, `impaired`, `impaired_onset`, `impaired_settled`, `post`) on the browser clock.
 *
 * - Windowed gauges (`MEDIAN_KEYS`) and per-second sums (`SUM_KEYS`) are bucketed by BOTH window
 *   bounds (`start >= from && end <= to`), excluding straddlers so a window ending exactly at
 *   `shapeAppliedMs` is clean (`pre`), not `impaired`. A /stats sample covers the time since the
 *   session's previous sample (the client's previous poll), so its start is that sample's
 *   `ts_unix_ms`; the first sample has no measured start and is not windowed.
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
  onsetS = DEFAULT_ONSET_S,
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

  const onsetMs = finite(onsetS) && onsetS > 0 ? onsetS * 1000 : DEFAULT_ONSET_S * 1000;
  const onsetEnd =
    finite(shapeAppliedMs) && finite(shapeClearedMs)
      ? Math.min(shapeAppliedMs + onsetMs, shapeClearedMs)
      : null;
  const settledStart =
    finite(onsetEnd) && finite(shapeClearedMs) && onsetEnd < shapeClearedMs ? onsetEnd : null;

  const phases = [
    ["pre", firstFrameMs, shapeAppliedMs],
    ["impaired", shapeAppliedMs, shapeClearedMs],
    ["impaired_onset", shapeAppliedMs, onsetEnd],
    ["impaired_settled", settledStart, shapeClearedMs],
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
        sums: Object.fromEntries(SUM_KEYS.map((k) => [k, null])),
        rates: { wt_audio_underruns_per_min: null },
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
    const sums = {};
    for (const k of SUM_KEYS) {
      let sum = 0;
      let seen = false;
      for (const sample of windowedSamples) {
        if (sample.start < from || sample.end > to) continue;
        if (Object.hasOwn(sample.metrics, k) && finite(sample.metrics[k])) {
          sum += sample.metrics[k];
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
 * Settled audio arrival p99 margin over the clean baseline (`pre`) for `verdict: "keyed"` (#1694):
 * `docs/releases/0.6.8-test-plan.md` ("every B run audio late p99 <= clean + 40 ms").
 */
export const KEYED_AUDIO_ARRIVAL_DELTA_MS = 40;

/**
 * Deciding criteria for `verdict: "keyed"` (#1287, #1694): a keyed run never passes without
 * settled WebTransport audio evidence (zero underruns/min, recorded buffer depth, audio arrival
 * p99 <= clean + 40 ms) and verified host-half evidence (effective encoder, abr_mode=smooth,
 * keyed pacing mode, ABR writes, and encoder-forced keyframes). Client-only runs withhold
 * `keyed_host_evidence` because host settings, trace events, and agent metrics are admin-only
 * and verified after `e2e-collect` by `review.mjs`.
 */
export function judgeKeyed({ windows, params }) {
  if (params?.verdict !== "keyed") return [];
  const pre = windows?.pre ?? null;
  const settled = windows?.impaired_settled ?? null;
  const underrunsDelta = settled?.deltas?.wt_audio_underruns ?? null;
  const underrunsPerMin = settled?.rates?.wt_audio_underruns_per_min ?? null;
  const bufferMs = settled?.medians?.wt_audio_buffer_ms ?? null;
  const preArrivalP99Ms = pre?.medians?.wt_audio_arrival_p99_ms ?? null;
  const arrivalP99Ms = settled?.medians?.wt_audio_arrival_p99_ms ?? null;
  const arrivalLimitMs = finite(preArrivalP99Ms) ? preArrivalP99Ms + KEYED_AUDIO_ARRIVAL_DELTA_MS : null;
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
      pass: finite(arrivalP99Ms) && finite(arrivalLimitMs) && arrivalP99Ms <= arrivalLimitMs,
      observed: arrivalP99Ms,
      expected:
        arrivalLimitMs !== null
          ? `<= ${arrivalLimitMs} ms (pre ${preArrivalP99Ms} + ${KEYED_AUDIO_ARRIVAL_DELTA_MS} ms) in impaired_settled`
          : `wt_audio_arrival_p99_ms <= pre + ${KEYED_AUDIO_ARRIVAL_DELTA_MS} ms in impaired_settled`,
    },
    {
      id: "keyed_host_evidence",
      pass: false,
      observed: "client half only",
      expected: "host half verified (effective encoder, abr_mode=smooth, keyed pacing mode, ABR writes, encoder-forced keyframes; #1287)",
    },
  ];
}

/** The longest stretch of [from, to] with no frame presented, in seconds; the span's own ends are edges. */
function longestGapS(frames, from, to) {
  let longest = 0;
  let last = from;
  for (const t of frames.map((f) => f.present_ms).filter((p) => p > from && p < to).sort((x, y) => x - y)) {
    longest = Math.max(longest, t - last);
    last = t;
  }
  return Math.max(longest, to - last) / 1000;
}

/**
 * Why [from, to] was not observed all the way through, or null. The last window may end early: the one
 * open at the hold end is not in the dump.
 */
function spanProblem(windows, hidden, from, to) {
  if (hidden.some(([x, y]) => x < to && y > from)) return "not judged: the page was hidden during the span";
  const over = windows.filter((w) => w.t_end_ms > from && w.t_start_ms < to);
  const broken = !over.length || over[0].t_start_ms > from || over.at(-1).t_end_ms < to - COUNTER_EDGE_TOLERANCE_MS || over.some((w, i) => i > 0 && w.t_start_ms - over[i - 1].t_end_ms > 1);
  return broken ? "not judged: a bench window is missing from the span" : null;
}

/**
 * `judge`, but where the plan limits recovery or freezes, its two whole-hold cadence criteria read only
 * the windows before the apply: the plan's own criteria judge the rest (#1286).
 */
export function judgeHold(args, shapeAppliedMs) {
  const hold = judge(args);
  if ((args.params.recover_within_s === undefined && args.params.freeze_max_s === undefined) || !finite(shapeAppliedMs)) return hold;
  const before = judge({ ...args, windows: args.windows.filter((w) => !(w?.t_end_ms > shapeAppliedMs)) });
  return hold.map((c) => {
    if (c.id !== "frameless_seconds" && c.id !== "present_cadence") return c;
    const b = before.find((x) => x.id === c.id);
    return { ...b, expected: `${b.expected} (before the shape was applied)` };
  });
}

/**
 * The three criteria of a shaped run that is not `keyed` (#1286): recovered after the clear, ABR moved
 * the way its mode says, no freeze over the limit. The limits are the plan's (the thresholds file has
 * none for them); without one the criterion is `pass: null` and says so. `abr_follows_mode` needs the
 * host half, so here it is always null and `review.mjs` judges it after `e2e-collect`.
 */
export function judgeShaped({ params, windows = [], frames = [], videoSamples = [], hidden = [], malformedFrames = false, firstFrameMs = null, shapeAppliedMs = null, shapeClearedMs = null, holdEndMs = null, thresholds: T }) {
  if (params?.verdict !== undefined) return [];
  const numbers = !malformedFrames && windows.every((w) => [w?.t_start_ms, w?.t_end_ms, w?.n, w?.no_image].every(finite)) && frames.every((f) => finite(f?.present_ms));
  const obs = numbers ? observeWindows(windows, T.warmup_exclude_s, hidden) : [];
  const shaped = [firstFrameMs, shapeAppliedMs, shapeClearedMs, holdEndMs].every(finite);
  const unjudged = (from) => {
    if (!shaped) return "not judged: the shape was not applied and cleared during a hold with a first frame";
    if (!numbers) return "not judged: the bench evidence has a value that is not a number";
    return spanProblem(windows, hidden, from, holdEndMs);
  };

  // Recovery: from `recover_within_s` after the clear to the hold end, the product's own hitch rule, and no second too slow
  // for that rule to read or at half the pre-apply frame rate or worse (a steady 10 fps has no hitch to count).
  const limit = params.recover_within_s;
  const from = shaped ? shapeClearedMs + (limit ?? 0) * 1000 : null;
  let observed = null;
  let why = unjudged(from);
  if (why === null) {
    // no_image frames arrived, so they count towards the rate.
    const fps = (w) => ((w.n + w.no_image) * 1000) / (w.t_end_ms - w.t_start_ms);
    const before = median(obs.filter((w) => w.t_end_ms <= shapeAppliedMs).map(fps));
    const span = obs.filter((w) => w.t_start_ms >= from && w.t_end_ms <= holdEndMs);
    const share = instrumentShare(frames, videoSamples, from, holdEndMs);
    const cad = hitchCount(frames, from, holdEndMs, hidden, T);
    if (share?.malformed) why = "not judged: the bench evidence has a value that is not a number";
    else if (before === null) why = "not judged: no second after the warm-up and before the apply to compare the frame rate with";
    else if (!span.length) why = "not judged: no whole bench window in the span";
    else {
      const slow = span.filter((w) => fps(w) < T.present_min_samples || fps(w) * (2 - T.doubled_band) <= before).length;
      observed = { slow_seconds: slow, hitch_seconds: cad.judged ? cad.hitches : null, fps_before_apply: before };
      if (share?.decoded && share.seen / share.decoded < INSTRUMENT_MIN_SHARE) why = "not judged: the bench callback saw too few of the decoded frames to judge the cadence (issue #1304)";
      else if (!cad.judged && slow === 0) why = `not judged: no second had ${T.present_min_samples} present intervals`;
    }
  }
  const rule = `no second under ${T.present_min_samples} fps or at 1/${2 - T.doubled_band} of the pre-apply rate or less, and < ${T.hitch_min_samples} seconds with present-interval sd >= ${T.hitch_sd_ms} ms`;
  const recovered = {
    id: "recovers_after_clear",
    pass: why !== null || limit === undefined ? null : observed.slow_seconds === 0 && observed.hitch_seconds < T.hitch_min_samples,
    observed,
    expected: why ?? (limit === undefined ? `not judged: the plan has no recover_within_s (observed is the whole post window)` : `${rule}, from ${limit} s after the clear to the hold end`),
  };

  // Freeze: the longest gap between presented frames, from the end of the warm-up to the hold end.
  const max = params.freeze_max_s;
  const start = shaped ? firstFrameMs + T.warmup_exclude_s * 1000 : null;
  let gapWhy = unjudged(start);
  if (gapWhy === null) {
    if (start >= holdEndMs) gapWhy = "not judged: the hold ended inside the warm-up";
    else if (frames.length < windows.reduce((n, w) => n + w.n, 0)) gapWhy = "not judged: the frame list holds fewer frames than the windows count";
  }
  const longest = gapWhy === null ? longestGapS(frames, start, holdEndMs) : null;
  // A frame with no image is not in the list: it can only make a gap look longer, so a pass still holds.
  if (longest > max && windows.some((w) => w.no_image > 0 && w.t_end_ms > start && w.t_start_ms < holdEndMs)) gapWhy = "not judged: some frames had no image, so a gap in the frame list may not be a freeze";
  const freeze = {
    id: "longest_freeze",
    pass: gapWhy !== null || max === undefined ? null : longest <= max,
    observed: longest,
    expected: gapWhy ?? (max === undefined ? "not judged: the plan has no freeze_max_s (observed is in seconds)" : `<= ${max} s between presented frames, after the ${T.warmup_exclude_s} s warm-up`),
  };

  return [
    recovered,
    freeze,
    { id: "abr_follows_mode", pass: null, observed: null, expected: "not judged: the ABR mode and setpoint are in the host half (e2e-collect, then e2e-review)" },
  ];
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
  const deltaKeys = DELTA_KEYS.filter((k) => !OPTIONAL_AUDIO_DELTA_KEYS.includes(k));
  const medianKeys = MEDIAN_KEYS.filter(
    (k) => !OPTIONAL_AUDIO_MEDIAN_KEYS.includes(k) && (expectMarker || k !== "g2g_p50_ms") && (transport !== "webtransport" || !WEBRTC_ONLY_MEDIAN_KEYS.includes(k)),
  );
  const missing = [];
  for (const phase of active) {
    const p = summary?.[phase];
    for (const k of deltaKeys) {
      if (!finite(p?.deltas?.[k])) missing.push(`${phase}.deltas.${k}`);
    }
    for (const k of medianKeys) {
      if (!finite(p?.medians?.[k])) missing.push(`${phase}.medians.${k}`);
    }
  }
  return missing;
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
      const postMs = Math.max(0, (params.hold_s - params.shape_at_s - params.shape_for_s) * 1000);
      let holdUntil = firstFrameAt === null ? now() : firstFrameAt + params.hold_s * 1000;
      const plannedApplyAt = firstFrameAt === null ? Infinity : firstFrameAt + params.shape_at_s * 1000;
      let clearAt = Infinity;
      let appliedAt = null;
      let clearedAt = null;
      let shapeAppliedMs = null;
      let shapeClearedMs = null;
      let applied = false;
      let cleared = false;
      const marks = [];

      const applyIfDue = async () => {
        if (!applied && firstFrameAt !== null && now() >= plannedApplyAt) {
          await ctx.hook(shapeHook, "apply");
          applied = true;
          appliedAt = now();
          shapeAppliedMs = Math.trunc(tb()); // the edge judged here is the mark posted
          clearAt = appliedAt + params.shape_for_s * 1000;
          holdUntil = Math.max(holdUntil, clearAt + postMs);
          marks.push({ ts_unix_ms: shapeAppliedMs, mark: "impair", level: params.shape });
          rec.step("shape-applied", { shape: params.shape, ms: appliedAt - firstFrameAt });
        }
      };
      const clearIfDue = async () => {
        if (applied && !cleared && now() >= clearAt) {
          await ctx.hook(shapeHook, "clear");
          cleared = true;
          clearedAt = now();
          shapeClearedMs = Math.trunc(tb());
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
          ...judgeHold({ params, session: row, windows, frames, firstFrameS, stats, hidden, videoSamples, malformedFrames, thresholds: ctx.thresholds }, shapeAppliedMs),
          ...judgeKeyed({ windows: windowSummary, params }),
          ...judgeShaped({ params, windows, frames, videoSamples, hidden, malformedFrames, firstFrameMs: firstFrameBrowserMs, shapeAppliedMs, shapeClearedMs, holdEndMs: holdEndBrowserMs, thresholds: ctx.thresholds }),
        ],
        clock_offset_ms: known ? known.offset_ms : null,
        fallback_after_shape_s: fallbackAfterShapeS(postedFallbacks, sid, shapeAppliedMs),
        windows: windowSummary,
      };
      if (TERMINAL.includes(row.state)) {
        result = { ...result, status: "error", reason: `the session ended during the hold (it was ${row.state} before this run stopped it)` };
      } else if (firstFrameAt !== null) {
        const timingProblem = checkTransitionTiming({
          plannedApplyAt,
          appliedAt,
          plannedClearAt: clearAt,
          clearedAt,
          holdEndAt,
          postMs,
        });
        const problem =
          timingProblem ??
          (flushed ? null : `no /stats sample reached the hold end within ${STATS_FLUSH_WAIT_MS} ms (flush timeout): the post window's coverage is unknown`) ??
          (known ? null : "the browser-to-host clock offset was never measured: the host's series cannot be put on the marks' clock");
        const missing = problem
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
    return { ...result, ...verdict(result) };
  },
};
