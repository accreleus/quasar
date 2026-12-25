// node --test scripts/validate/stream/   (make verify runs it)
import assert from "node:assert/strict";
import { execFileSync, spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { scrub, validateBundle } from "./bundle.mjs";

const HERE = path.dirname(fileURLToPath(import.meta.url));
const ROOT = path.resolve(HERE, "../../..");
const SC = "01-stream-hold";
const DX = path.join(ROOT, "scripts/dx");
const TMP = fs.mkdtempSync(path.join(os.tmpdir(), "e2e-bundle-"));
process.on("exit", () => fs.rmSync(TMP, { recursive: true, force: true }));
// No bench server and no operator config: the DX scripts must not reach a real service.
const ENV = { ...process.env, BENCH_URL: "", BENCH_KEY: "", XDG_CONFIG_HOME: TMP };

// The valid bundle: the committed fixture plus the DX suite's own bench run directory, so
// "a scenario directory is a bench_submit.py run directory" is true by construction.
function bundle() {
  const dir = fs.mkdtempSync(path.join(TMP, "b-"));
  fs.cpSync(path.join(HERE, "fixtures/bundle"), dir, { recursive: true });
  for (const f of ["metrics.jsonl", "trace.json", "session.json", "summary.json"]) {
    fs.copyFileSync(path.join(DX, "tests/fixtures/bench-run", f), path.join(dir, SC, f));
  }
  return dir;
}
const edit = (dir, rel, fn) => {
  const file = path.join(dir, rel);
  fs.writeFileSync(file, JSON.stringify(fn(JSON.parse(fs.readFileSync(file, "utf8")))));
};
const append = (dir, rel, row) => fs.appendFileSync(path.join(dir, rel), JSON.stringify(row) + "\n");

test("the fixture bundle is valid", () => {
  assert.deepEqual(validateBundle(bundle()), []);
});

const WEB = { source: "web-dist", sha256: "a".repeat(64), files: 12 };
const withWeb = (d, web = WEB, served = { served_by: "runner", source: "web-dist" }) => {
  edit(d, "builds.json", (b) => ({ ...b, components: { ...b.components, web }, unknown: Object.fromEntries(Object.entries(b.unknown).filter(([k]) => k !== "web")) }));
  if (served !== null) edit(d, "manifest.json", (m) => ({ ...m, web_build: served }));
};

test("a web build the runner served from WEB_DIST is a valid bundle", () => {
  const d = bundle();
  withWeb(d);
  assert.deepEqual(validateBundle(d), []);
});

const REPORTED = { commit: "0123456789abcdef0123456789abcdef01234567", built_at: "2026-11-21T01:02:03.000Z" };
const withComponent = (d, name, value) => edit(d, "builds.json", (b) => ({ ...b, components: { ...b.components, [name]: value }, unknown: Object.fromEntries(Object.entries(b.unknown).filter(([k]) => k !== name)) }));

test("a web build the page reported (commit and time) and a negotiated encoder are valid, with no reason needed", () => {
  const d = bundle();
  withComponent(d, "web", REPORTED);
  withComponent(d, "encoder", { factory: "vulkanh264enc", codec: "h264", profile: "main", level: "4.2" });
  assert.deepEqual(validateBundle(d), []);
});

test("a null component still needs its reason, the encoder included", () => {
  const d = bundle();
  edit(d, "builds.json", (b) => ({ ...b, components: { ...b.components, encoder: null } }));
  assert.match(validateBundle(d).join("\n"), /encoder is null with no reason in unknown/);
});

test("a rejected-shape web build or encoder", () => {
  for (const [name, value, re] of [
    ["web", { ...REPORTED, commit: "main" }, /web must be exactly commit/],
    ["web", { ...REPORTED, built_at: "yesterday" }, /web must be exactly commit/],
    ["web", { ...REPORTED, url: "x" }, /web must be exactly commit/],
    ["web", { ...REPORTED, built_at: "2026-11-21" }, /web must be exactly commit/],
    ["web", { ...REPORTED, built_at: "2026-11-21T01:02:03" }, /web must be exactly commit/],
    ["web", { ...REPORTED, built_at: "2026-11-21T11:02:03+10:00" }, /web must be exactly commit/],
    ["web", { ...REPORTED, commit: 1234567 }, /web must be exactly commit/],
    ["web", [REPORTED], /web must be exactly commit/],
    ["web", "0123456", /web must be exactly commit/],
    ["encoder", { factory: "a b" }, /encoder must be factory/],
    ["encoder", { factory: "vulkanh264enc", caps: "video/x-h264" }, /encoder must be factory/],
    ["encoder", {}, /encoder must be factory/],
    ["encoder", "vulkanh264enc", /encoder must be factory/],
  ]) {
    const d = bundle();
    withComponent(d, name, value);
    assert.match(validateBundle(d).join("\n"), re, JSON.stringify(value));
  }
});

test("a scenario directory is a bench_submit.py run directory", () => {
  const out = execFileSync("python3", [path.join(DX, "bench_submit.py"), "--dir", path.join(bundle(), SC), "--suite", "e2e-smoke", "--scenario", "stream-hold", "--dry-run"], { env: ENV, encoding: "utf8" });
  assert.match(out, /dry run, no service contacted/);
  assert.match(out, /RESULT status=ok target=bench-submit dry_run=1 samples=[1-9]/);
});

test("bench-mode windows folded by bench_app_samples.py are valid samples", () => {
  const dir = bundle();
  fs.cpSync(path.join(DX, "tests/fixtures/appfold"), path.join(dir, SC), { recursive: true });
  edit(dir, `${SC}/bench-windows.json`, (b) => ({ ...b, windows: [...b.windows, b.windows.at(-1)] }));
  execFileSync("python3", [path.join(DX, "bench_app_samples.py"), "--dir", path.join(dir, SC), "--t0-ms", "1800000000000"], { env: ENV, stdio: "ignore" });
  const metrics = fs.readFileSync(path.join(dir, SC, "metrics.jsonl"), "utf8");
  assert.match(metrics, /"bench_n":/);
  assert.match(metrics, /"ts_nudged":\s*1/);
  assert.deepEqual(validateBundle(dir), []);
});

test("a file that is not an object is a problem line, not a pass and not a crash", () => {
  const dir = bundle();
  for (const f of ["manifest.json", "client.json", "builds.json", "network.json"]) fs.writeFileSync(path.join(dir, f), "null");
  fs.appendFileSync(path.join(dir, SC, "timeline.jsonl"), "null\n");
  assert.equal(validateBundle(dir).filter((e) => /not an object/.test(e)).length, 4);
  const d2 = bundle();
  fs.appendFileSync(path.join(d2, SC, "timeline.jsonl"), "null\n");
  assert.deepEqual(validateBundle(d2), [`${SC}/timeline.jsonl:4: not an object`]);
});

// One broken bundle per rule; each must fail on its own rule and on nothing else.
const RULES = [
  ["a format it does not know", (d) => edit(d, "manifest.json", (m) => ({ ...m, format: 2 })), /format must be 1/],
  ["no manifest", (d) => fs.rmSync(path.join(d, "manifest.json")), /manifest.json: missing/],
  ["a manifest with no plan", (d) => edit(d, "manifest.json", ({ plan, ...m }) => m), /manifest.json: no plan/],
  ["not_recorded that is not a list", (d) => edit(d, "manifest.json", (m) => ({ ...m, not_recorded: "audio_latency_ms" })), /not_recorded must be a list/],
  ["criteria that is not a list", (d) => edit(d, `${SC}/scenario.json`, (s) => ({ ...s, criteria: 5 })), /no criteria/],
  ["a scenario.json that is not an object", (d) => fs.writeFileSync(path.join(d, SC, "scenario.json"), "null"), /scenario.json: not an object/],
  ["a timeline row with no event", (d) => append(d, `${SC}/timeline.jsonl`, { ts_unix_ms: 1, clock: "client" }), /needs ts_unix_ms, clock \(client or host\) and ev/],
  ["a sample row that is not an object", (d) => fs.appendFileSync(path.join(d, SC, "metrics.jsonl"), "null\n"), /metrics.jsonl:\d+: not an object/],
  ["a link", (d) => fs.symlinkSync("/nonexistent/x.json", path.join(d, SC, "x.json")), /x.json: is not a regular file/],
  // Opening a named pipe waits for ever: it must be refused before anything is read.
  ["a named pipe where a file is read", (d) => { fs.rmSync(path.join(d, SC, "metrics.jsonl")); execFileSync("mkfifo", [path.join(d, SC, "metrics.jsonl")]); }, /metrics.jsonl: is not a regular file/],
  // One case per byte-order mark: the file is refused, whatever it holds.
  ...[["UTF-16LE", [0xff, 0xfe], "utf16le"], ["UTF-16BE", [0xfe, 0xff], "utf16le"], ["UTF-32LE", [0xff, 0xfe, 0, 0], "utf16le"], ["UTF-32BE", [0, 0, 0xfe, 0xff], "utf16le"]].map(([name, bom, enc]) => [
    `a ${name} log`, (d) => fs.writeFileSync(path.join(d, SC, "agent.log"), Buffer.concat([Buffer.from(bom), Buffer.from("Authorization: Bearer abcdefgh12345678\n", enc)])), /agent.log: is UTF-16 or UTF-32/,
  ]),
  ["a token in a file with no extension", (d) => fs.writeFileSync(path.join(d, SC, "agent-stdout"), "Authorization: Bearer abcdefgh12345678\n"), /agent-stdout: holds a bearer token/],
  ["a credential in angle brackets", (d) => fs.writeFileSync(path.join(d, SC, "x.log"), "password=<hunterzzz>\n"), /x.log: holds a credential/],
  ["a credential that starts like a marker", (d) => fs.writeFileSync(path.join(d, SC, "x.log"), "password=<credential>hunter2secret\n"), /x.log: holds a credential/],
  ["a token= in free text", (d) => fs.writeFileSync(path.join(d, SC, "x.log"), "MY_TOKEN=abcdef123456\n"), /x.log: holds a credential/],
  ["a glued camelCase accessToken= in a log", (d) => fs.writeFileSync(path.join(d, SC, "x.log"), "GET /v1/x?accessToken=abcdef123456\n"), /x.log: holds a credential/],
  ["a glued lowercase authtoken= in a log", (d) => fs.writeFileSync(path.join(d, SC, "x.log"), "authtoken=abcdef123456\n"), /x.log: holds a credential/],
  ["a glued refreshToken: in a log", (d) => fs.writeFileSync(path.join(d, SC, "x.log"), "refreshToken: secret-value-99\n"), /x.log: holds a credential/],
  ["a glued clientSecret= in a log", (d) => fs.writeFileSync(path.join(d, SC, "x.log"), "clientSecret=abcdef123456\n"), /x.log: holds a credential/],
  ["a glued userPassword= in a log", (d) => fs.writeFileSync(path.join(d, SC, "x.log"), "userPassword=hunter2\n"), /x.log: holds a credential/],
  ["a glued myApiKey= in a log", (d) => fs.writeFileSync(path.join(d, SC, "x.log"), "myApiKey=abcdef123456\n"), /x.log: holds a credential/],
  ["a glued googleApikey: in a log", (d) => fs.writeFileSync(path.join(d, SC, "x.log"), "googleApikey: secret-value-99\n"), /x.log: holds a credential/],
  ["a password that only starts like 'none'", (d) => fs.writeFileSync(path.join(d, SC, "x.log"), "password: none-of-your-business1\n"), /x.log: holds a credential/],
  ["a password with an exempt word followed by a dotted suffix", (d) => fs.writeFileSync(path.join(d, SC, "x.log"), "password: none.part123\n"), /x.log: holds a credential/],
  ["a password that only starts like 'null'", (d) => fs.writeFileSync(path.join(d, SC, "x.log"), "password: nullify\n"), /x.log: holds a credential/],
  ["an authorization header in a log", (d) => fs.writeFileSync(path.join(d, SC, "x.log"), "request failed, authorization=credential-value-1234\n"), /x.log: holds a credential/],
  ["an authorization assignment with the prose word as its value", (d) => fs.writeFileSync(path.join(d, SC, "x.log"), "AUTHORIZATION=required\n"), /x.log: holds a credential/],
  ["an authorization header with a credential starting with the prose word", (d) => fs.writeFileSync(path.join(d, SC, "x.log"), "authorization: required.part123\n"), /x.log: holds a credential/],
  ["an authorization header with the prose word followed by a value", (d) => fs.writeFileSync(path.join(d, SC, "x.log"), "authorization: required opaque123\n"), /x.log: holds a credential/],
  ["a password in a log", (d) => fs.writeFileSync(path.join(d, SC, "x.log"), "login password=hunter2\n"), /x.log: holds a credential/],
  ["no timeline for a scenario that ran", (d) => fs.rmSync(path.join(d, SC, "timeline.jsonl")), /timeline.jsonl: missing/],
  ["a client of no known kind", (d) => edit(d, "client.json", (c) => ({ ...c, kind: "tv" })), /kind must be web or native/],
  ["no word on shaping", (d) => edit(d, "network.json", ({ shaping, ...n }) => n), /network.json: no shaping/],
  ["a not_recorded entry with no reason", (d) => edit(d, "manifest.json", (m) => ({ ...m, not_recorded: [{ fact: "x" }] })), /needs fact and why/],
  ["builds with no components", (d) => edit(d, "builds.json", () => ({ unknown: {} })), /builds.json: no components/],
  ["a scenario with no sessions", (d) => edit(d, `${SC}/scenario.json`, ({ sessions, ...s }) => s), /scenario.json: no sessions/],
  ["a sample row with no metrics", (d) => append(d, `${SC}/metrics.jsonl`, { kind: "metric", source: "agent", ts_unix_ms: 1 }), /needs ts_unix_ms and metrics/],
  ["a criterion id with a character that does not print", (d) => edit(d, `${SC}/scenario.json`, (s) => ({ ...s, criteria: [...s.criteria, { id: "a\u200db", pass: true, observed: 1, expected: 1 }] })), /criterion id .* must be an identifier/],
  ["a criterion id that is not ASCII", (d) => edit(d, `${SC}/scenario.json`, (s) => ({ ...s, criteria: [...s.criteria, { id: "e\u0301", pass: true, observed: 1, expected: 1 }] })), /criterion id .* must be an identifier/],
  ["a criterion id with a space", (d) => edit(d, `${SC}/scenario.json`, (s) => ({ ...s, criteria: [...s.criteria, { id: "ab ", pass: true, observed: 1, expected: 1 }] })), /criterion id .* must be an identifier/],
  ["a status outside the four", (d) => edit(d, `${SC}/scenario.json`, (s) => ({ ...s, status: "ok" })), /status must be one of/],
  ["a pass status with a failed criterion", (d) => edit(d, `${SC}/scenario.json`, (s) => ({ ...s, criteria: [...s.criteria, { id: "x", pass: false, observed: 1, expected: "0" }] })), /a pass status with a criterion that failed/],
  ["a pass status with no criterion that passed", (d) => edit(d, `${SC}/scenario.json`, (s) => ({ ...s, criteria: [] })), /a pass status with no criterion that passed/],
  ["a pass status where every criterion was not judged", (d) => edit(d, `${SC}/scenario.json`, (s) => ({ ...s, criteria: [{ id: "a", pass: null, observed: null, expected: "1" }] })), /a pass status with no criterion that passed/],
  ["a criterion id used twice", (d) => edit(d, `${SC}/scenario.json`, (s) => ({ ...s, criteria: [...s.criteria, { id: "first_frame_s", pass: true, observed: 1, expected: "<= 20" }] })), /criterion id first_frame_s is not unique/],
  ["a criterion id that is a number", (d) => edit(d, `${SC}/scenario.json`, (s) => ({ ...s, criteria: [{ id: 7, pass: true, observed: 1, expected: "1" }] })), /criterion id 7 must be an identifier/],
  ["a criterion id that is empty", (d) => edit(d, `${SC}/scenario.json`, (s) => ({ ...s, criteria: [{ id: "", pass: true, observed: 1, expected: "1" }] })), /criterion id "" must be an identifier/],
  ["a criterion id that is an object", (d) => edit(d, `${SC}/scenario.json`, (s) => ({ ...s, criteria: [{ id: { n: 7 }, pass: true, observed: 1, expected: "1" }] })), /must be an identifier/],
  ["a scenario listed twice", (d) => edit(d, "manifest.json", (m) => ({ ...m, scenarios: [SC, SC] })), /scenario 01-stream-hold is listed twice/],
  ["scenarios that is not a list", (d) => edit(d, "manifest.json", (m) => ({ ...m, scenarios: SC })), /scenarios must be a list of directory names/],
  ["a scenario name that is a path", (d) => edit(d, "manifest.json", (m) => ({ ...m, scenarios: ["../x"] })), /scenarios must be a list of directory names/],
  ["an error with no reason", (d) => edit(d, `${SC}/scenario.json`, (s) => ({ ...s, status: "error" })), /error needs a reason/],
  ["no clock offset", (d) => edit(d, `${SC}/scenario.json`, ({ clock_offset_ms, ...s }) => s), /no clock_offset_ms/],
  ["a criterion with no expected value", (d) => edit(d, `${SC}/scenario.json`, (s) => ({ ...s, criteria: [{ id: "x", pass: true, observed: 1 }] })), /criterion x needs id, pass/],
  ["a skip with no reason", (d) => edit(d, `${SC}/scenario.json`, (s) => ({ ...s, status: "skipped" })), /skipped needs a reason/],
  ["a web-dist build that carries a path", (d) => withWeb(d, { ...WEB, dir: "build-a" }), /web \(web-dist\) must be exactly source, sha256/],
  ["a web-dist build with a short digest", (d) => withWeb(d, { ...WEB, sha256: "abc" }), /web \(web-dist\) must be exactly source, sha256/],
  ["a web-dist build with no files", (d) => withWeb(d, { ...WEB, files: 0 }), /web \(web-dist\) must be exactly source, sha256/],
  ["a web-dist build the manifest does not say the runner served", (d) => withWeb(d, WEB, null), /manifest has no web_build/],
  ["a web_build in the manifest with no web-dist build", (d) => edit(d, "manifest.json", (m) => ({ ...m, web_build: { served_by: "runner", source: "web-dist" } })), /web_build is set and builds.json has no web-dist/],
  ["a web_build that names a path", (d) => withWeb(d, WEB, { served_by: "runner", source: "web-dist", dir: "/x" }), /web_build must be/],
  ["a build that is null with no reason", (d) => edit(d, "builds.json", (b) => ({ ...b, unknown: { gpu_driver: b.unknown.gpu_driver } })), /web is null with no reason/],
  ["a key that is not in the metric manifest", (d) => append(d, `${SC}/metrics.jsonl`, { kind: "metric", source: "browser", ts_unix_ms: 1, metrics: { smoothness: 1 } }), /browser key smoothness is not in the metric manifest/],
  ["an agent key that is not in the metric manifest", (d) => append(d, `${SC}/metrics.jsonl`, { kind: "metric", source: "agent", ts_unix_ms: 1, metrics: { g2g_p50_ms: 1 } }), /agent key g2g_p50_ms is not in the metric manifest/],
  ["a sample of a fact declared not recorded", (d) => { edit(d, "manifest.json", (m) => ({ ...m, not_recorded: [{ fact: "battery_pct", why: "test" }] })); append(d, `${SC}/metrics.jsonl`, { kind: "metric", source: "harness", ts_unix_ms: 1, metrics: { battery_pct: 3 } }); }, /battery_pct has a value, and the manifest says it was not recorded/],
  ["a source quasar-bench would refuse", (d) => append(d, `${SC}/metrics.jsonl`, { kind: "metric", source: "client", ts_unix_ms: 1, metrics: {} }), /source must be one of/],
  ["a timestamp with no clock", (d) => append(d, `${SC}/timeline.jsonl`, { ts_unix_ms: 1, ev: "x" }), /needs ts_unix_ms, clock/],
  ["a 0 where the fact was not measured", (d) => edit(d, `${SC}/scenario.json`, (s) => ({ ...s, status: "fail", criteria: [{ id: "audio_latency_ms", pass: null, observed: 0, expected: "<= 80" }] })), /was not judged, so observed must be null/],
  ["a value for a fact declared not recorded", (d) => edit(d, `${SC}/scenario.json`, (s) => ({ ...s, criteria: [{ id: "audio_latency_ms", pass: true, observed: 0, expected: "<= 80" }] })), /the manifest says was not recorded/],
  ["an address", (d) => edit(d, "network.json", (n) => ({ ...n, host: "10.20.30.40" })), /network.json: holds an address/],
  ["a JWT", (d) => fs.writeFileSync(path.join(d, "note.txt"), "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.abc"), /note.txt: holds a JWT/],
  ["a credential", (d) => edit(d, "client.json", (c) => ({ ...c, password: "hunter2" })), /client.json: holds a credential/],
  ["a cookie under a JSON key", (d) => edit(d, "client.json", (c) => ({ ...c, "Set-Cookie": "sid=abc12345" })), /client.json: holds a credential/],
  ["a camelCase token under a JSON key", (d) => edit(d, "client.json", (c) => ({ ...c, nested: { sigToken: "abcdefgh" } })), /client.json: holds a credential/],
  ["an authorization header under a JSON key", (d) => edit(d, "network.json", (n) => ({ ...n, headers: [{ Authorization: "opaque-value" }] })), /network.json: holds a credential/],
  ["a credential-named key holding an object", (d) => edit(d, "client.json", (c) => ({ ...c, authorization: { value: "credential-in-object" } })), /client.json: holds a credential/],
  ["a credential-named key holding an array", (d) => edit(d, "client.json", (c) => ({ ...c, nested: [{ accessToken: ["credential-in-array"] }] })), /client.json: holds a credential/],
  ["a credential-named key holding a number", (d) => edit(d, "client.json", (c) => ({ ...c, accessToken: 12345678 })), /client.json: holds a credential/],
  ["a credential-named key holding true", (d) => edit(d, "client.json", (c) => ({ ...c, secret: true })), /client.json: holds a credential/],
  ["sessions that is an object", (d) => edit(d, `${SC}/scenario.json`, (s) => ({ ...s, sessions: { zero: "x" } })), /scenario.json: sessions must be a list of strings/],
  ["sessions that is a string", (d) => edit(d, `${SC}/scenario.json`, (s) => ({ ...s, sessions: "abc" })), /scenario.json: sessions must be a list of strings/],
  ["sessions that is null", (d) => edit(d, `${SC}/scenario.json`, (s) => ({ ...s, sessions: null })), /scenario.json: sessions must be a list of strings/],
  ["sessions that holds a number", (d) => edit(d, `${SC}/scenario.json`, (s) => ({ ...s, sessions: ["abc", 7] })), /scenario.json: sessions must be a list of strings/],
  ["a token", (d) => fs.writeFileSync(path.join(d, SC, "console.log"), "Authorization: Bearer abcdefgh12345678\n"), /console.log: holds a bearer token/],
];
for (const [name, breakIt, expected] of RULES) {
  test(`invalid: ${name}`, () => {
    const dir = bundle();
    breakIt(dir);
    const errors = validateBundle(dir);
    assert.equal(errors.length, 1, errors.join("\n"));
    assert.match(errors[0], expected);
  });
}

test("an empty sessions list is valid: nothing to collect for the scenario", () => {
  const dir = bundle();
  edit(dir, `${SC}/scenario.json`, (s) => ({ ...s, sessions: [] }));
  assert.deepEqual(validateBundle(dir), []);
});

test("a browser version, a documentation address and a container's home are not leaks", () => {
  const dir = bundle();
  edit(dir, "network.json", (n) => ({ ...n, note: "Chrome/157.0.7339.81 via 192.0.2.5, logs in /home/quasar/.local/share/Steam", sig_token: null, authorization: "none", Cookie: "[redacted]", password: false, secret: "", api_key: {}, access_token: [] }));
  fs.writeFileSync(path.join(dir, "README.md"), "Use Bearer authentication. Secret: none of the builds recorded it. password=[REDACTED]\nThe password: none. The token: n/a; fine. token=<credential> and password: <credential>.\n");
  // A picture is not read for text, whatever bytes it holds after its header.
  fs.writeFileSync(path.join(dir, SC, "shot.png"), Buffer.concat([Buffer.from([0x89, 0x50, 0x4e, 0x47, 0, 0, 0, 0]), Buffer.from("Bearer abcdefgh12345678")]));
  assert.deepEqual(validateBundle(dir), []);
});

test("#1343: a redaction marker is exempt only alone; punctuation and then a value still counts", () => {
  for (const s of ["password=<credential>-hunter2secret", "token=<token>.abcd1234", "secret: <credential>/s3cr3t", "password=<credential>&hunter2secret", "token=<token>&hunter2secret=="]) {
    const dir = bundle();
    fs.writeFileSync(path.join(dir, SC, "x.log"), `${s}\n`);
    assert.match(validateBundle(dir).join("\n"), /x.log: holds a credential/, s);
    assert.equal(scrub(s).includes("hunter2secret") || scrub(s).includes("abcd1234") || scrub(s).includes("s3cr3t"), false, s);
  }
  const dir = bundle();
  fs.writeFileSync(path.join(dir, SC, "x.log"), "`token=<credential>` (password=<credential>): ?token=<credential>&codec=h264 {\"m\":\"secret=<credential>\\nnext\"}\n| token=<token>|\n");
  assert.deepEqual(validateBundle(dir), []);
  // What the recorder writes for an API error that quotes a URL: a JSON body as a string inside a JSON row.
  const body = JSON.stringify({ message: 'Get "https://<stack>/x?token=<credential>": EOF' });
  fs.writeFileSync(path.join(dir, SC, "x.log"), `${JSON.stringify({ body })}\n${JSON.stringify({ body: JSON.stringify({ body }) })}\n`);
  assert.deepEqual(validateBundle(dir), []);
});

test("authorization requirements and none-words with sentence punctuation are prose", () => {
  const dir = bundle();
  fs.writeFileSync(path.join(dir, "README.md"), "authorization: required\nAuthorization: required.\npassword: none.\nsecret: n/a.\naccessToken=none\nauthtoken=<credential>\nmyApiKey=none\nmonkey=1\nmonkey=abcd1234\nhotkey: ctrl+alt+del\nprimaryKey=abcdef12\n");
  assert.deepEqual(validateBundle(dir), []);
});

test("glued credential names are scrubbed cleanly and the pattern stays linear on 100k-char adversarial inputs", () => {
  const counts = {};
  const scrubbed = scrub("url?accessToken=abcdef123456 authtoken=zyxwvu987654 myApiKey=keyval123456", counts);
  assert.ok(!scrubbed.includes("abcdef123456") && !scrubbed.includes("zyxwvu987654") && !scrubbed.includes("keyval123456"), scrubbed);
  assert.equal(counts.credentials, 3);
  const dir = bundle();
  fs.writeFileSync(path.join(dir, SC, "x.log"), `${scrubbed}\n`);
  assert.deepEqual(validateBundle(dir), []);

  // Adversarial 100k-char strings: linear regex finishes in milliseconds, never quadratic backtracking.
  const adversarial = [
    "a".repeat(100_000),
    `${"access".repeat(16_667)}Token=abc`,
    `${"google".repeat(16_667)}ApiKey=abc`,
    `token${" ".repeat(100_000)}`,
    `authorization:${" ".repeat(100_000)}`,
  ];
  const t0 = performance.now();
  for (const s of adversarial) {
    assert.equal(scrub(s), s);
  }
  const elapsedMs = performance.now() - t0;
  assert.ok(elapsedMs < 500, `credential pattern took ${elapsedMs.toFixed(1)} ms on 100k-char inputs`);
});

test("the command: 0 valid, 1 not valid, 2 usage, and a RESULT line", () => {
  const run = (...args) => spawnSync(process.execPath, [path.join(HERE, "bundle.mjs"), ...args], { encoding: "utf8" });
  const ok = run(bundle());
  assert.equal(ok.status, 0);
  assert.match(ok.stdout, /RESULT status=ok target=e2e-bundle errors=0\n$/);
  const bad = bundle();
  edit(bad, "manifest.json", (m) => ({ ...m, format: 2 }));
  const no = run(bad);
  assert.equal(no.status, 1);
  assert.match(no.stderr, /manifest.json: format must be 1/);
  assert.match(no.stdout, /RESULT status=failed target=e2e-bundle errors=1\n$/);
  assert.equal(run().status, 2);
  assert.equal(run(path.join(bad, "manifest.json")).status, 2);
});
