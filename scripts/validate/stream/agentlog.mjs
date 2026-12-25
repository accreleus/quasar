// The agent log lines a bundle keeps for one session (#1619, docs/testing-e2e-suite.md "The agent's log").
// The control plane holds none of them, so the operator's `log:agent` hook reads them off the host.
// A log line is free text that can name hosts and addresses: none of it is copied. A row holds the line's
// time and token, the fields that token is known to write, and only the agent's own words for bound, cut and usage.
import { runHook } from "./hooks.mjs";

export const LOG_HOOK = "log:agent";
export const QUIC_STATS = "webtransport-client-quic-stats";
const words = (text) => new Set(text.split(" "));
// Each line's own fields (node-agent: webtransport/mod.rs, congestion.rs, pyrowave_branch.rs).
// A field added there is not kept until it is listed here.
const FIELDS = new Map([
  [QUIC_STATS, words("datagrams_handed_incl_audio_and_resends datagrams_sent units_and_nack_answers_skipped_total held_video_dropped held_video_stale late_discardable_dropped video_datagrams_too_large probe_datagrams_too_large starved_probes governed governed_kbps lost_packets congestion_events cwnd_bytes rtt_ms")],
  ["webtransport-cc-bound", words("bound cut usage recv_kbps delivered_kbps gap_ms sent_kbps encoder_kbps fill busy app_limited base_kbps loss_pct reading_kbps delay_kbps loss_kbps held_kbps rtt_ms cwnd_bytes quic_congestion_events silent_ms")],
  ["webtransport-video-stalled", words("queued stalled_ms")],
  ["pyrowave-congestion-step-down", words("estimate_kbps floor_kbps")],
  ["pyrowave-encode-stats", words("frames fps p50_ms p95_ms max_ms")],
]);
const CUTS = "(delay|loss|drain|silence)";
const WORDS = {
  bound: /^(Ceiling|Delay|Loss)$/,
  usage: /^(Normal|Overusing|Underusing)$/,
  cut: new RegExp(`^(none|${CUTS}(\\+${CUTS})*)$`),
};
const NUMBER = /^-?\d+(\.\d+)?([eE][-+]?\d+)?$/;
const READ_MAX = 8 * 1024 * 1024;

/** One line in either QUASAR_LOG_FORMAT (text or json), or null when it carries no token. */
function parse(line) {
  const json = line.indexOf('{"');
  if (json >= 0) {
    try {
      const o = JSON.parse(line.slice(json));
      const spans = Array.isArray(o.spans) ? o.spans : [];
      return { at: o.timestamp, token: o.token, message: o.message, sessions: [o.session_id, o.span?.id, ...spans.map((s) => s?.id)], fields: Object.entries(o) };
    } catch {
      // not a JSON line after all
    }
  }
  const fields = [...line.matchAll(/(?<![\w.])([a-z][a-z0-9_]*)=("(?:[^"\\]|\\.)*"|[^\s{}]+)/g)].map(([, k, v]) => [k, v.replace(/^"|"$/g, "")]);
  const token = fields.find(([k]) => k === "token")?.[1];
  if (!token) return null;
  const span = /session\{id="?([0-9a-fA-F-]{36})/.exec(line)?.[1];
  const at = /\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(\.\d+)?(Z|[+-]\d{2}:\d{2})/.exec(line)?.[0];
  return { at, token, message: line, sessions: [span, ...fields.filter(([k]) => k === "session_id").map(([, v]) => v)], fields };
}

function reading(key, v) {
  if (Object.hasOwn(WORDS, key)) return typeof v === "string" && WORDS[key].test(v) ? v : undefined;
  if (typeof v === "boolean" || v === "true" || v === "false") return String(v) === "true";
  const n = typeof v === "number" || (typeof v === "string" && NUMBER.test(v)) ? Number(v) : NaN;
  return Number.isFinite(n) ? n : undefined;
}

/**
 * The rows of `text` that belong to `sessionId` (lower case), oldest first. `unattributed` counts the wanted
 * lines that name no session: an agent built before #1619 writes them that way, and they are not kept.
 */
export function agentLogRows(text, sessionId) {
  const rows = [];
  let unattributed = 0;
  for (const line of text.replace(/\x1b\[[0-9;]*m/g, "").split("\n")) {
    const l = parse(line);
    const fields = l && FIELDS.get(l.token);
    if (!fields) continue;
    const named = l.sessions.filter((s) => typeof s === "string").map((s) => s.toLowerCase());
    if (!named.length) unattributed += 1;
    const ts = Date.parse(l.at ?? "");
    if (!named.includes(sessionId) || Number.isNaN(ts)) continue;
    const row = { ts_unix_ms: ts, event: l.token };
    for (const [k, v] of l.fields) {
      const value = fields.has(k) ? reading(k, v) : undefined;
      if (value !== undefined) row[k] = value;
    }
    // webtransport-cc-bound says the estimate's move only in its message.
    const move = l.token === "webtransport-cc-bound" && /estimate (\d+) → (\d+) kbps/.exec(String(l.message));
    if (move) Object.assign(row, { from_kbps: Number(move[1]), to_kbps: Number(move[2]) });
    rows.push(row);
  }
  return { rows: rows.sort((a, b) => a.ts_unix_ms - b.ts_unix_ms), unattributed };
}

/**
 * Runs the hook `file` for one session. `env` is the caller's; the hook gets it without the admin bearer and
 * the test user's sign-in. Returns `{ text }`, or `{ failed }` in words that are safe to write into a bundle:
 * the hook's own stderr can name a host, so it goes to the console only.
 */
export async function readAgentLog(file, env, facts, timeoutMs) {
  const { QUASAR_ADMIN_TOKEN: _a, QSES_ADMIN_TOKEN: _q, QUASAR_E2E_EMAIL: _e, QUASAR_E2E_PASSWORD: _p, QUASAR_E2E_CRED_FILE: _c, ...base } = env;
  const r = await runHook(file, "read", { ...base, ...facts, QUASAR_E2E_PHASE: "read" }, timeoutMs, undefined, READ_MAX);
  if (r.timedOut) return { failed: "timed out" };
  if (r.code !== 0) {
    if (r.stderr) console.error(`${LOG_HOOK}: ${r.stderr.slice(0, 2000)}`);
    return { failed: r.signal ? `killed by ${r.signal}` : r.code === null ? "could not be run" : `exit ${r.code}` };
  }
  return r.truncated ? { failed: `printed more than ${READ_MAX / 1024 / 1024} MiB` } : { text: r.stdout };
}
