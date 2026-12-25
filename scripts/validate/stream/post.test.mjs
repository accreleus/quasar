// node --test scripts/validate/stream/post.test.mjs   (make verify runs it)
//
// Offline: the spawn that runs bench_submit.py is injected and only records argv. One test
// drives the real bench_submit.py with --dry-run, which contacts no service.
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { main, postBundle as post } from "./post.mjs";
import { OLD_SHAPED_RUNNER } from "./bundle.mjs";

const HERE = path.dirname(fileURLToPath(import.meta.url));
const ROOT = path.resolve(HERE, "../../..");
const SC = "01-stream-hold";
const DX = path.join(ROOT, "scripts/dx");
const HOST = "gpu-test";
const TMP = fs.mkdtempSync(path.join(os.tmpdir(), "e2e-post-test-"));
process.on("exit", () => fs.rmSync(TMP, { recursive: true, force: true }));
// Keep the real scripts offline and independent of the operator's configuration.
const absent = path.join(TMP, "absent");
const ENV = {
  ...process.env,
  BENCH_URL: "",
  BENCH_KEY: "",
  XDG_CONFIG_HOME: TMP,
  LEAK_SCAN_OPERATOR_PATTERNS: "tree:standin[.]example[.]invalid",
  LEAK_SCAN_PATTERNS_FILE: absent,
  LEAK_SCAN_BENCH_URL_FILE: absent,
};
const postBundle = (dir, opts) => post(dir, { env: ENV, ...opts });

// The committed fixture, with the DX suite's own bench run directory in the scenario, so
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
// The fixture as a stream-shaped run (#1286): c2 from 25 s for 60 s, with `marks` written as given.
const SHAPED = { transport: "webrtc", codec: "h264", profile: "1080p60", hold_s: 115, shape: "c2", shape_at_s: 25, shape_for_s: 60 };
const markRows = (rows) => rows.map(([ts_unix_ms, mark, level = "c2"]) => JSON.stringify({ ts_unix_ms, mark, level })).join("\n") + "\n";
function shapedBundle(marks = [[1786940025000, "impair"], [1786940085000, "clear"]]) {
  const dir = bundle();
  edit(dir, `${SC}/scenario.json`, (sc) => ({ ...sc, scenario: "stream-shaped", params: SHAPED }));
  edit(dir, "manifest.json", (m) => ({ ...m, plan: { ...m.plan, scenarios: [{ id: SC, scenario: "stream-shaped", params: SHAPED }] } }));
  edit(dir, "network.json", (n) => ({ ...n, shaping: "c2" }));
  if (marks) fs.writeFileSync(path.join(dir, SC, "marks.jsonl"), typeof marks === "string" ? marks : markRows(marks));
  return dir;
}

/** A spawn that records every argv and answers `status`; nothing is run. */
function recorder(status = 0) {
  const calls = [];
  const spawn = (cmd, args) => {
    calls.push({ cmd, args });
    return { status, stdout: "", stderr: "" };
  };
  return { calls, spawn, submitted: () => calls.filter((c) => c.cmd === "python3") };
}
const after = (args, flag) => args[args.indexOf(flag) + 1];
const valuesOf = (args, flag) => args.flatMap((a, i) => (args[i - 1] === flag ? [a] : []));

/** main() with its output captured: the RESULT line is what a wrapper reads. */
function cli(args, opts) {
  const lines = [];
  const { log, error } = console;
  console.log = (...a) => lines.push(a.join(" "));
  console.error = () => {};
  try {
    return { code: main(args, { env: ENV, ...opts }), out: lines.join("\n") };
  } finally {
    console.log = log;
    console.error = error;
  }
}

/** postBundle() with what it said on stderr: a refusal's reason is read from there. */
function postCapturingStderr(dir, opts) {
  const lines = [];
  const { error } = console;
  console.error = (...a) => lines.push(a.join(" "));
  try {
    return { out: postBundle(dir, opts), said: lines.join("\n") };
  } finally {
    console.error = error;
  }
}

test("a shaped run posts the review's abr_follows_mode, and FAIL when it is false (#1286)", () => {
  const posted = (impaired) => {
    const dir = shapedBundle();
    edit(dir, `${SC}/scenario.json`, (sc) => ({
      ...sc,
      params: { ...SHAPED, abr_down: true },
      criteria: [...sc.criteria, { id: "abr_follows_mode", pass: null, observed: null, expected: "host half" }],
      windows: { pre: { from_ms: 1786940000000, to_ms: 1786940025000 }, impaired: { from_ms: 1786940025000, to_ms: 1786940085000 } },
    }));
    const row = (ts_unix_ms, abr_setpoint_kbps) => JSON.stringify({ kind: "metric", source: "agent", ts_unix_ms, metrics: { abr_mode: "smooth", abr_setpoint_kbps } });
    fs.writeFileSync(path.join(dir, SC, "metrics.jsonl"), `${row(1786940010000, 8000)}\n${row(1786940050000, impaired)}\n`);
    const rec = recorder();
    assert.equal(postBundle(dir, { host: HOST, spawn: rec.spawn }).posted, 1);
    const [{ args }] = rec.submitted();
    return [after(args, "--verdict"), after(args, "--notes").split("\n").find((l) => l.startsWith("abr_follows_mode"))];
  };
  assert.deepEqual(posted(8000), ["FAIL", "abr_follows_mode fail ?"]);
  assert.deepEqual(posted(4000), ["PASS", "abr_follows_mode pass ?"]);
});

test("a pass scenario is one run with the bundle's build, tags and artifacts", () => {
  const dir = bundle();
  const rec = recorder();
  const out = postBundle(dir, { host: HOST, spawn: rec.spawn });
  assert.equal(out.exit, 0);
  assert.equal(out.status, "ok");
  assert.deepEqual([out.posted, out.skipped, out.failed, out.leftOut], [1, 0, 0, 0]);

  const [call] = rec.submitted();
  const a = call.args;
  assert.equal(call.cmd, "python3");
  assert.equal(a[0], path.join(DX, "bench_submit.py"));
  assert.equal(after(a, "--suite"), "e2e");
  assert.equal(after(a, "--scenario"), "stream-hold/transport=webrtc/codec=h264/profile=1080p60");
  assert.equal(after(a, "--host"), "gpu-test@mac-test-client");
  assert.equal(after(a, "--repo"), "accreleus/quasar");
  assert.equal(after(a, "--commit"), "9e3c207f");
  assert.equal(after(a, "--verdict"), "PASS");
  assert.equal(after(a, "--ext-id-salt"), "fixture-0001");
  const tags = valuesOf(a, "--tag");
  for (const t of ["clock=raw", "git_protocol=unknown", "transport=webrtc", "codec=h264", "profile=1080p60", "hold_s=240", "suite_run=fixture-0001", "client=mac-test-client", "git_quasar=9e3c207f"]) {
    assert.ok(tags.includes(t), `${t} is missing from ${tags.join(" ")}`);
  }
  const artifacts = valuesOf(a, "--artifact");
  assert.ok(artifacts.some((p) => p.endsWith(path.join(SC, "scenario.json"))));
  assert.ok(artifacts.some((p) => p.endsWith(path.join(SC, "timeline.jsonl"))));
});

test("the shots and the bundle archive ride on the first run only", () => {
  const dir = bundle();
  const SC2 = "02-stream-hold";
  fs.cpSync(path.join(dir, SC), path.join(dir, SC2), { recursive: true });
  edit(dir, `${SC2}/scenario.json`, (s) => ({ ...s, id: SC2, scenario: "stream-hold-b" }));
  edit(dir, "manifest.json", (m) => ({ ...m, scenarios: [SC, SC2] }));
  fs.mkdirSync(path.join(dir, SC, "shots"));
  fs.writeFileSync(path.join(dir, SC, "shots/first-frame.png"), "");

  const rec = recorder();
  const out = postBundle(dir, { host: HOST, spawn: rec.spawn });
  assert.equal(out.posted, 2);
  const calls = rec.submitted();
  assert.equal(calls.length, 2);
  const archives = calls.map((c) => valuesOf(c.args, "--artifact").filter((p) => p.endsWith(".tar.gz")));
  assert.equal(archives[0].length, 1);
  assert.equal(archives[1].length, 0);
  assert.ok(valuesOf(calls[0].args, "--artifact").some((p) => p.endsWith("shots/first-frame.png")));
});

test("the same scenario with other params is another bench scenario (the server pairs by suite, scenario and host)", () => {
  const dir = bundle();
  const SC2 = "02-stream-hold";
  fs.cpSync(path.join(dir, SC), path.join(dir, SC2), { recursive: true });
  edit(dir, `${SC2}/scenario.json`, (s) => ({ ...s, id: SC2, params: { ...s.params, transport: "webtransport", codec: "pyrowave" } }));
  edit(dir, "manifest.json", (m) => ({ ...m, scenarios: [SC, SC2] }));
  const rec = recorder();
  assert.equal(postBundle(dir, { host: HOST, spawn: rec.spawn }).posted, 2);
  assert.deepEqual(rec.submitted().map((c) => after(c.args, "--scenario")), [
    "stream-hold/transport=webrtc/codec=h264/profile=1080p60",
    "stream-hold/transport=webtransport/codec=pyrowave/profile=1080p60",
  ]);
});

test("every param that changes what is measured is in the name, in a fixed order; `hold_s` is only a tag", () => {
  const dir = bundle();
  // The fallback plan's two cases differ only in `when`: the bench must not compare them.
  edit(dir, `${SC}/scenario.json`, (s) => ({
    ...s,
    scenario: "transport-fallback",
    params: { when: "connect", hold_s: 60, codec: "h264", profile: "1080p60", transport: "webtransport", app: "Steam", bench: true, cover_qr: true, expect_marker: false },
  }));
  const rec = recorder();
  assert.equal(postBundle(dir, { host: HOST, spawn: rec.spawn }).posted, 1);
  const a = rec.submitted()[0].args;
  assert.equal(after(a, "--scenario"), "transport-fallback/transport=webtransport/codec=h264/profile=1080p60/app=steam/when=connect");
  const tags = valuesOf(a, "--tag");
  for (const t of ["hold_s=60", "transport=webtransport", "codec=h264", "profile=1080p60", "app=steam"]) assert.ok(tags.includes(t), t);
  for (const t of ["bench=", "cover_qr=", "expect_marker=", "when="]) assert.ok(!tags.some((x) => x.startsWith(t)), t);
});

test("the app in the name is a slug: lower case, runs of other characters one `-`, trimmed, 40 at most", () => {
  const dir = bundle();
  for (const [app, slug] of [
    ["Quasar Benchapp", "quasar-benchapp"],
    ["  KDE   Desktop!!", "kde-desktop"],
    ["--Steam--", "steam"],
    ["x".repeat(60), "x".repeat(40)],
    ["y".repeat(39) + "  z", "y".repeat(39)],
  ]) {
    edit(dir, `${SC}/scenario.json`, (s) => ({ ...s, params: { ...s.params, app } }));
    const rec = recorder();
    assert.equal(postBundle(dir, { host: HOST, spawn: rec.spawn }).posted, 1, app);
    const a = rec.submitted()[0].args;
    assert.equal(after(a, "--scenario"), `stream-hold/transport=webrtc/codec=h264/profile=1080p60/app=${slug}`, app);
    assert.ok(valuesOf(a, "--tag").includes(`app=${slug}`), app);
  }
});

test("an app that produces an empty slug refuses the scenario", () => {
  const dir = bundle();
  edit(dir, `${SC}/scenario.json`, (s) => ({ ...s, params: { ...s.params, app: "!!!" } }));
  const rec = recorder();
  const { out, said } = postCapturingStderr(dir, { host: HOST, spawn: rec.spawn });
  assert.deepEqual([out.exit, out.posted, out.failed], [1, 0, 1]);
  assert.equal(rec.calls.length, 0);
  assert.match(said, /param app produces an empty slug/);
});

test("a scenario name holding a dot cannot collide with another scenario's params", () => {
  const dir = bundle();
  const SC2 = "02-stream-hold";
  fs.cpSync(path.join(dir, SC), path.join(dir, SC2), { recursive: true });
  // The old dotted form gave this pair one name: `stream-hold.webrtc.h264.1080p60`.
  edit(dir, `${SC}/scenario.json`, (s) => ({ ...s, scenario: "stream-hold.webrtc", params: { hold_s: 240 } }));
  edit(dir, `${SC2}/scenario.json`, (s) => ({ ...s, id: SC2, scenario: "stream-hold", params: { transport: "webrtc", hold_s: 240 } }));
  edit(dir, "manifest.json", (m) => ({ ...m, scenarios: [SC, SC2] }));
  const rec = recorder();
  assert.equal(postBundle(dir, { host: HOST, spawn: rec.spawn }).posted, 2);
  const names = rec.submitted().map((c) => after(c.args, "--scenario"));
  assert.deepEqual(names, ["stream-hold.webrtc", "stream-hold/transport=webrtc"]);
});

test("a numeric or boolean param is used; an over-long name is refused, never truncated", () => {
  const dir = bundle();
  edit(dir, `${SC}/scenario.json`, (s) => ({ ...s, params: { ...s.params, retries: 3, strict: true } }));
  const rec = recorder();
  const out = postBundle(dir, { host: HOST, spawn: rec.spawn });
  assert.equal(out.leftOut, 0);
  assert.equal(after(rec.submitted()[0].args, "--scenario"), "stream-hold/transport=webrtc/codec=h264/profile=1080p60/retries=3/strict=true");

  const long = bundle();
  const many = {};
  for (let i = 0; i < 4; i += 1) many[`p${i}`] = "x".repeat(60);
  edit(long, `${SC}/scenario.json`, (s) => ({ ...s, params: many }));
  const rec2 = recorder();
  const out2 = postBundle(long, { host: HOST, spawn: rec2.spawn });
  assert.deepEqual([out2.status, out2.exit, out2.posted, out2.failed], ["failed", 1, 0, 1]);
  assert.equal(rec2.calls.length, 0); // the archive is not made for a scenario that is refused
});

// Two cases that differ in a param the name cannot hold would share one name, and the bench
// compares the newest run per name: the scenario is refused instead, and the key is named.
test("a param that cannot be in the name refuses the scenario, nothing is posted for it", () => {
  const cases = [
    ["skipped", null, /param skipped is not an identifier/],
    ["transport", "webrtc ; rm -rf /", /param transport is not an identifier/],
    ["codec", "x".repeat(300), /param codec is not an identifier/],
    ["when", { mid: true }, /param when is not an identifier/],
    ["when", ["mid"], /param when is not an identifier/],
    ["app", 7, /param app is not an app name/],
  ];
  for (const [k, v, why] of cases) {
    const dir = bundle();
    edit(dir, `${SC}/scenario.json`, (s) => ({ ...s, params: { ...s.params, [k]: v } }));
    const rec = recorder();
    const lines = [];
    const { error } = console;
    console.error = (...a) => lines.push(a.join(" "));
    let out;
    try {
      out = postBundle(dir, { host: HOST, spawn: rec.spawn });
    } finally {
      console.error = error;
    }
    assert.deepEqual([out.status, out.exit, out.posted, out.failed], ["failed", 1, 0, 1], `${k}=${JSON.stringify(v)}`);
    assert.equal(rec.calls.length, 0, `${k}: nothing is run`);
    assert.match(lines.join("\n"), why, `${k}: the reason names the key`);
  }
  // A `params` that is not an object is the same refusal: nothing says which case it was.
  for (const params of [null, [], "transport=webrtc", 7]) {
    const dir = bundle();
    edit(dir, `${SC}/scenario.json`, (s) => ({ ...s, params }));
    const rec = recorder();
    const out = postBundle(dir, { host: HOST, spawn: rec.spawn });
    assert.deepEqual([out.status, out.posted, out.failed], ["failed", 0, 1], JSON.stringify(params));
    assert.equal(rec.calls.length, 0);
  }
});

test("A1: a scenario whose name is not a name posts nothing; the directory name is never a stand-in", () => {
  for (const scenario of ["stream hold", undefined, 7]) {
    const dir = bundle();
    edit(dir, `${SC}/scenario.json`, (s) => ({ ...s, scenario }));
    const rec = recorder();
    const out = postBundle(dir, { host: HOST, spawn: rec.spawn });
    assert.deepEqual([out.status, out.posted, out.failed], ["failed", 0, 1], String(scenario));
    assert.equal(rec.submitted().length, 0);
  }
});

test("A2: session.json's id must be one of the scenario's sessions, and its fields plain names", () => {
  const cases = [
    (s) => ({ ...s, id: "not-a-uuid\nFORGED" }),
    (s) => ({ ...s, id: "99999999-2222-3333-4444-555555555555" }),
    (s) => ({ session: s }),
    (s) => ({ ...s, codec: "h264 x" }),
    (s) => ({ ...s, profile: "a;b" }),
    (s) => ({ ...s, host_id: "x".repeat(300) }),
    // What bench_submit.py copies into conditions.negotiated is never free text either.
    (s) => ({ ...s, encoder: "vulkan ; rm -rf /" }),
    (s) => ({ ...s, encoder: "x".repeat(65) }),
    (s) => ({ ...s, encoder: 7 }),
    (s) => ({ ...s, profile_id: "a b" }),
    (s) => ({ ...s, profile_id: ["1080p60"] }),
  ];
  for (const [i, fn] of cases.entries()) {
    const dir = bundle();
    edit(dir, `${SC}/session.json`, fn);
    const rec = recorder();
    const out = postBundle(dir, { host: HOST, spawn: rec.spawn });
    assert.deepEqual([out.status, out.posted, out.failed], ["failed", 0, 1], `case ${i}`);
    assert.equal(rec.submitted().length, 0, `case ${i}`);
  }
  // The id is compared without case, as the collector does, but it is posted as written and
  // that is another external id: an upper-case id would fork a second run, so it is refused.
  const dir = bundle();
  edit(dir, `${SC}/session.json`, (s) => ({ ...s, id: "aaaa1111-2222-3333-4444-bbbbccccdddd".toUpperCase() }));
  edit(dir, `${SC}/scenario.json`, (s) => ({ ...s, sessions: ["aaaa1111-2222-3333-4444-bbbbccccdddd"] }));
  const rec = recorder();
  const out = postBundle(dir, { host: HOST, spawn: rec.spawn });
  assert.deepEqual([out.status, out.posted, out.failed], ["failed", 0, 1]);
  assert.equal(rec.submitted().length, 0);
  // The collector's lower-case form of that id is one of the scenario's sessions, and posts.
  const lower = bundle();
  edit(lower, `${SC}/session.json`, (s) => ({ ...s, id: "aaaa1111-2222-3333-4444-bbbbccccdddd" }));
  edit(lower, `${SC}/scenario.json`, (s) => ({ ...s, sessions: ["AAAA1111-2222-3333-4444-BBBBCCCCDDDD"] }));
  assert.equal(postBundle(lower, { host: HOST, spawn: recorder().spawn }).posted, 1);
  // A plain factory name and a launch profile's id are what a session.json may hold.
  const ok = bundle();
  edit(ok, `${SC}/session.json`, (s) => ({ ...s, encoder: "vulkanh264enc:0+1", profile_id: "11111111-2222-3333-4444-555555555555" }));
  assert.equal(postBundle(ok, { host: HOST, spawn: recorder().spawn }).posted, 1);
  const nulls = bundle();
  edit(nulls, `${SC}/session.json`, (s) => ({ ...s, encoder: null, profile_id: null }));
  assert.equal(postBundle(nulls, { host: HOST, spawn: recorder().spawn }).posted, 1);
});

test("A3: the archive holds the bundle's files, also through a link and an option-like name; without it nothing is posted", (t) => {
  if (spawnSync("tar", ["--version"]).status !== 0) return t.skip("no tar on PATH");
  const real = bundle();
  const odd = path.join(path.dirname(real), "--exclude=*");
  fs.renameSync(real, odd);
  const link = `${real}-link`;
  fs.symlinkSync(odd, link);
  for (const dir of [odd, link]) {
    const listed = [];
    const spawn = (cmd, args, o) => {
      if (cmd !== "tar") return { status: 0, stdout: "", stderr: "" };
      const r = spawnSync(cmd, args, o);
      listed.push(spawnSync("tar", ["-tzf", args[1]], { encoding: "utf8" }).stdout);
      return r;
    };
    assert.equal(postBundle(dir, { host: HOST, spawn }).posted, 1, dir);
    assert.match(listed[0], /manifest\.json/, dir);
  }
  // tar fails: the first run is not posted without its archive.
  const rec = recorder();
  const out = postBundle(odd, { host: HOST, spawn: (cmd, args) => (cmd === "tar" ? { status: 2, stdout: "", stderr: "" } : rec.spawn(cmd, args)) });
  assert.deepEqual([out.status, out.reason, out.posted], ["failed", "no-archive", 0]);
  assert.equal(rec.submitted().length, 0);
});

test("a skipped scenario posts nothing and is counted", () => {
  const dir = bundle();
  edit(dir, `${SC}/scenario.json`, (s) => ({ ...s, status: "skipped", reason: "the client has no WebTransport" }));
  const rec = recorder();
  const out = postBundle(dir, { host: HOST, spawn: rec.spawn });
  assert.equal(out.exit, 0);
  assert.deepEqual([out.posted, out.skipped, out.failed], [0, 1, 0]);
  assert.equal(rec.calls.length, 0);
});

test("a UI journey launched no session: it is counted as skipped and nothing is posted", () => {
  const dir = bundle();
  edit(dir, `${SC}/scenario.json`, (s) => ({ ...s, scenario: "ui-journey" }));
  const rec = recorder();
  const out = postBundle(dir, { host: HOST, spawn: rec.spawn });
  assert.deepEqual([out.exit, out.posted, out.skipped, out.failed], [0, 0, 1, 0]);
  assert.equal(rec.calls.length, 0);
});

test("a failed scenario posts FAIL and is not withheld", () => {
  const dir = bundle();
  edit(dir, `${SC}/scenario.json`, (s) => ({ ...s, status: "fail", criteria: [{ id: "first_frame_s", pass: false, observed: 41, expected: "<= 20" }] }));
  const rec = recorder();
  const out = postBundle(dir, { host: HOST, spawn: rec.spawn });
  assert.equal(out.exit, 0);
  assert.equal(out.posted, 1);
  const a = rec.submitted()[0].args;
  assert.equal(after(a, "--verdict"), "FAIL");
  assert.ok(!valuesOf(a, "--tag").includes("status=error"));
});

test("an error scenario posts FAIL and carries status=error", () => {
  const dir = bundle();
  edit(dir, `${SC}/scenario.json`, (s) => ({ ...s, status: "error", reason: "the session ended during the hold" }));
  const rec = recorder();
  postBundle(dir, { host: HOST, spawn: rec.spawn });
  const a = rec.submitted()[0].args;
  assert.equal(after(a, "--verdict"), "FAIL");
  assert.ok(valuesOf(a, "--tag").includes("status=error"));
});

test("no node agent commit refuses the whole post, before anything runs", () => {
  const dir = bundle();
  edit(dir, "builds.json", (b) => ({
    ...b,
    components: { ...b.components, node_agent: null },
    unknown: { ...b.unknown, node_agent: "the host row has no source commit" },
  }));
  const rec = recorder();
  const out = postBundle(dir, { host: HOST, spawn: rec.spawn });
  assert.equal(out.exit, 1);
  assert.equal(out.reason, "no-commit");
  assert.equal(rec.calls.length, 0);
});

test("an invalid bundle is refused before anything is posted", () => {
  const dir = bundle();
  edit(dir, "manifest.json", (m) => ({ ...m, format: 2 }));
  const rec = recorder();
  const out = postBundle(dir, { host: HOST, spawn: rec.spawn });
  assert.equal(out.exit, 1);
  assert.equal(out.reason, "invalid-bundle");
  assert.equal(out.problems.length, 1);
  assert.equal(rec.calls.length, 0);
});

// A tag this file derives from a param that is not in the name (`hold_s`) is a value in a shape or
// nothing, and a shape is not an argv injection: a hostile value reaches no call at all.
test("a tag value in no shape is left out and counted, and reaches no call", () => {
  const dir = bundle();
  edit(dir, `${SC}/scenario.json`, (s) => ({
    ...s,
    params: { ...s.params, hold_s: "240 ; rm -rf /" },
  }));
  const rec = recorder();
  const out = postBundle(dir, { host: HOST, spawn: rec.spawn });
  assert.equal(out.exit, 0);
  assert.equal(out.leftOut, 1);
  const tags = valuesOf(rec.submitted()[0].args, "--tag");
  assert.ok(!tags.some((t) => t.startsWith("hold_s=")));
  assert.ok(!rec.submitted()[0].args.join(" ").includes("rm -rf"));
  assert.ok(tags.includes("profile=1080p60"));
});

test("the notes carry criterion ids and numbers only", () => {
  const dir = bundle();
  edit(dir, `${SC}/scenario.json`, (s) => ({
    ...s,
    criteria: [
      { id: "first_frame_s", pass: true, observed: "4.2\nEVIL", expected: "<= 20\nEVIL" },
      { id: "freeze_count", pass: true, observed: 0, expected: "0" },
      { id: "audio_latency_ms", pass: null, observed: null, expected: "<= 80\nEVIL" },
    ],
  }));
  const rec = recorder();
  postBundle(dir, { host: HOST, spawn: rec.spawn });
  const a = rec.submitted()[0].args;
  assert.equal(after(a, "--notes"), "first_frame_s pass ?\nfreeze_count pass 0\naudio_latency_ms not-judged null");
  assert.ok(!a.join(" ").includes("EVIL"));
});

test("a missing client label leaves the host as the role and is counted", () => {
  const dir = bundle();
  edit(dir, "client.json", ({ label, ...c }) => c);
  const rec = recorder();
  const out = postBundle(dir, { host: HOST, spawn: rec.spawn });
  assert.equal(out.leftOut, 1);
  const a = rec.submitted()[0].args;
  assert.equal(after(a, "--host"), HOST);
  assert.ok(!valuesOf(a, "--tag").some((t) => t.startsWith("client=")));
});

// bench_submit.py opens more than session.json in a scenario directory. The ones this suite never
// writes would reach the run unchecked (a verdict's validity and its free-text reason, a caps trace
// as tags, soak steps as events, a report as an artifact), so their presence is a refusal.
// (`marks.jsonl` IS written by stream-shaped and validated strictly in the test below.)
test("a file in a scenario directory that this suite does not write refuses the scenario, named", () => {
  for (const [file, body] of [
    ["caps-negotiated.json", JSON.stringify({ events: [{ payload: { codec: "h264", profile: "main" } }] })],
    ["verdict.json", JSON.stringify({ verdict: "likely_network_congestion", evidence: ["free text"] })],
    ["steps.jsonl", '{"t_start_ms": 1, "level": "moderate"}\n'],
    ["REPORT.md", "# a hand-written report\n"],
  ]) {
    const dir = bundle();
    fs.writeFileSync(path.join(dir, SC, file), body);
    const rec = recorder();
    const { out, said } = postCapturingStderr(dir, { host: HOST, spawn: rec.spawn });
    assert.deepEqual([out.status, out.exit, out.posted, out.failed], ["failed", 1, 0, 1], file);
    assert.equal(rec.calls.length, 0, `${file}: nothing is run`);
    assert.match(said, new RegExp(`${file.replace(/\./g, "\\.")} is not a file this suite writes`), file);
  }
});

test("marks.jsonl is accepted only in stream-shaped's strict sanitized shape and reaches bench_submit.py as impaired phase edges (#1286)", (t) => {
  for (const [why, body] of [
    ["empty", "\n"],
    ["not json", "not-json\n"],
    ["missing level", '{"ts_unix_ms": 1, "mark": "impair"}\n'],
    ["extra field", '{"ts_unix_ms": 1, "mark": "impair", "level": "c2", "cmd": "tc qdisc"}\n'],
    ["bad mark", '{"ts_unix_ms": 1, "mark": "toggle", "level": "c2"}\n'],
    ["bad level", '{"ts_unix_ms": 1, "mark": "impair", "level": "C2 ; rm -rf /"}\n'],
    ["non-numeric ts", '{"ts_unix_ms": "1", "mark": "impair", "level": "c2"}\n'],
    // #1286: exactly one impair then one later clear, both of the scenario's own shape.
    ["a lone impair", markRows([[1, "impair"]])],
    ["clear before impair", markRows([[2, "clear"], [1, "impair"]])],
    ["clear at the impair's time", markRows([[1, "impair"], [1, "clear"]])],
    ["two impair/clear pairs", markRows([[1, "impair"], [2, "clear"], [3, "impair"], [4, "clear"]])],
    ["another level than params.shape", markRows([[1, "impair", "c3"], [2, "clear", "c3"]])],
    ["no marks.jsonl on a stream-shaped run", null],
    ["two fractional marks in one millisecond", markRows([[1786940025000.2, "impair"], [1786940025000.7, "clear"]])],
    ["a fractional mark", markRows([[1786940025000.5, "impair"], [1786940085000, "clear"]])],
  ]) {
    const dir = shapedBundle(body);
    const rec = recorder();
    const out = postBundle(dir, { host: HOST, spawn: rec.spawn });
    assert.deepEqual([out.status, out.posted, out.failed], ["failed", 0, 1], why);
    assert.equal(rec.calls.length, 0, why);
  }
  // A valid pair on any other scenario is refused: bench_submit.py would open an impaired window on a stream-hold run.
  for (const marks of [markRows([[1, "impair"]]), markRows([[1, "impair"], [2, "clear"]])]) {
    const dir = bundle();
    fs.writeFileSync(path.join(dir, SC, "marks.jsonl"), marks);
    const rec = recorder();
    const { out, said } = postCapturingStderr(dir, { host: HOST, spawn: rec.spawn });
    assert.deepEqual([out.status, out.posted, out.failed, rec.calls.length], ["failed", 0, 1, 0]);
    assert.match(said, /marks\.jsonl is written by stream-shaped only/);
  }

  // Valid marks.jsonl on a stream-shaped run, on the same clock as metrics.jsonl, passes postBundle and gives
  // bench_submit.py netem.impair/netem.clear events, conditions.netem.level, and impaired phase windows.
  const dir = shapedBundle(null);
  const metricRows = fs
    .readFileSync(path.join(dir, SC, "metrics.jsonl"), "utf8")
    .trim()
    .split("\n")
    .map((l) => JSON.parse(l));
  const tsList = metricRows.map((r) => r.ts_unix_ms).sort((a, b) => a - b);
  const lo = tsList[0];
  const hi = tsList.at(-1);
  const impairTs = Math.trunc(lo + (hi - lo) * 0.25);
  const clearTs = Math.trunc(lo + (hi - lo) * 0.75);
  fs.writeFileSync(
    path.join(dir, SC, "marks.jsonl"),
    [
      JSON.stringify({ ts_unix_ms: impairTs, mark: "impair", level: "c2" }),
      JSON.stringify({ ts_unix_ms: clearTs, mark: "clear", level: "c2" }),
    ].join("\n") + "\n",
  );
  const posted = recorder();
  assert.equal(postBundle(dir, { host: HOST, spawn: posted.spawn }).posted, 1);
  assert.match(after(posted.submitted()[0].args, "--scenario"), /^stream-shaped\/.*\/shape=c2/);

  if (spawnSync("python3", ["--version"], { encoding: "utf8" }).error) {
    t.skip("python3 is not installed; cannot inspect bench_submit.py payload");
    return;
  }
  const dry = spawnSync(process.execPath, [path.join(HERE, "post.mjs"), dir, "--host", HOST, "--dry-run"], {
    env: ENV,
    encoding: "utf8",
  });
  assert.equal(dry.status, 0, dry.stderr);
  assert.match(dry.stdout, /"netem": \{"level": "c2"\}/);

  // Inspect the exact payload bench_submit.py builds for this scenario directory.
  const py = `
import importlib.util, json, sys, types
spec = importlib.util.spec_from_file_location("bench_submit", sys.argv[1])
mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)
args = types.SimpleNamespace(
    suite="e2e", scenario="stream-shaped/transport=webrtc/codec=h264/profile=1080p60/shape=c2",
    host="gpu-test", repo="accreleus/quasar", commit="9e3c207f",
    tags={}, ext_id_salt="", conditions=None, verdict="PASS",
    settle_secs=0.0, warmup_secs=20.0, extra_artifacts=[]
)
payload = mod.build_payload(sys.argv[2], sys.argv[3], args)
print(json.dumps({
    "events": payload["events"],
    "netem": payload["conditions"].get("netem"),
    "phases": sorted((payload["summary"].get("phases") or {}).keys()),
    "artifacts": [a.split("/")[-1] for a in payload["artifacts"]],
}))
`;
  const r = spawnSync("python3", ["-c", py, path.join(DX, "bench_submit.py"), path.join(dir, SC), ROOT], {
    env: ENV,
    encoding: "utf8",
  });
  assert.equal(r.status, 0, r.stderr);
  const built = JSON.parse(r.stdout);
  assert.deepEqual(built.netem, { level: "c2" });
  const impairEv = built.events.find((e) => e.type === "netem.impair");
  const clearEv = built.events.find((e) => e.type === "netem.clear");
  assert.deepEqual(impairEv, { ts_unix_ms: impairTs, type: "netem.impair", payload: { level: "c2" } });
  assert.deepEqual(clearEv, { ts_unix_ms: clearTs, type: "netem.clear", payload: { level: "c2" } });
  assert.ok(built.phases.includes("impaired_secs"), `expected impaired phase rollup, got ${JSON.stringify(built.phases)}`);
  assert.ok(!built.events.some((e) => e.type === "harness.mark" && ["warmup", "observe"].includes(e.payload?.phase)));
  assert.ok(built.artifacts.includes("marks.jsonl"));
});

test("a stream-shaped run in error is not posted: bench cannot mark it invalid and would fold it into window=impaired (#1286)", () => {
  const dir = shapedBundle();
  edit(dir, `${SC}/scenario.json`, (s) => ({ ...s, status: "error", reason: "shaping clear transition outside timing tolerance" }));
  const rec = recorder();
  const { out, said } = postCapturingStderr(dir, { host: HOST, spawn: rec.spawn });
  assert.deepEqual([out.status, out.exit, out.posted, out.skipped, out.failed], ["ok", 0, 0, 1, 0]);
  assert.equal(rec.submitted().length, 0, "bench_submit.py is never run for it");
  assert.match(said, /a stream-shaped run in error is not posted/);
  // The same run passing is posted.
  edit(dir, `${SC}/scenario.json`, (s) => ({ ...s, status: "pass" }));
  assert.equal(postBundle(dir, { host: HOST, spawn: recorder().spawn }).posted, 1);
});

test("a stream-shaped run with no measured clock_offset_ms is refused, whichever runner wrote it (#1286)", () => {
  const dir = shapedBundle();
  edit(dir, `${SC}/scenario.json`, (s) => ({ ...s, clock_offset_ms: null }));
  const rec = recorder();
  const { out, said } = postCapturingStderr(dir, { host: HOST, spawn: rec.spawn });
  assert.deepEqual([out.status, out.posted, out.failed, rec.calls.length], ["failed", 0, 1, 0]);
  assert.match(said, /no measured clock_offset_ms/);
});

test("a folder named like a Markdown file is refused too: bench_submit.py would try to upload it", () => {
  const dir = bundle();
  fs.mkdirSync(path.join(dir, SC, "NOTES.md"));
  fs.writeFileSync(path.join(dir, SC, "NOTES.md", "a.txt"), "x\n");
  const rec = recorder();
  const { out, said } = postCapturingStderr(dir, { host: HOST, spawn: rec.spawn });
  // Whichever refuses it first (the bundle validator or the poster), nothing is posted.
  assert.equal(out.posted, 0);
  assert.equal(rec.submitted().length, 0);
  assert.ok(out.reason === "invalid-bundle" || /NOTES\.md is not a file this suite writes/.test(said), said);
});

// The other files it opens are this suite's, and each field that reaches a tag or `conditions` is in
// the shape that field has: conditions.json's `negotiated` agrees with what session.json was checked
// for, and a member nobody writes is a refusal rather than an unchecked value.
test("the other files bench_submit.py reads are checked where they reach the run", () => {
  const good = bundle();
  fs.writeFileSync(
    path.join(good, SC, "conditions.json"),
    JSON.stringify({
      effective: { encoder_family: "vulkan", ladder_resolution: "off", host_path: "[omitted]" },
      negotiated: { width: 1920, height: 1080, fps: 60, codec: "h264", encoder: "vulkanh264enc:0", profile_id: "observe" },
    }),
  );
  fs.writeFileSync(path.join(good, SC, "trace.json"), JSON.stringify({ events: [{ ts_unix_ms: 1786940001000, type: "caps.negotiated", payload: { codec: "h264" } }] }));
  fs.writeFileSync(path.join(good, SC, "summary.json"), JSON.stringify({ overall: "PASS" }));
  assert.equal(postBundle(good, { host: HOST, spawn: recorder().spawn }).posted, 1);

  const cases = [
    ["conditions.json", []],
    ["conditions.json", { effective: { "encoder family": "vulkan" } }],
    ["conditions.json", { effective: { encoder_family: 7 } }],
    ["conditions.json", { effective: [] }],
    ["conditions.json", { negotiated: 7 }],
    ["conditions.json", { negotiated: { width: "1920" } }],
    ["conditions.json", { negotiated: { fps: null } }],
    ["conditions.json", { negotiated: { codec: "h264 ; rm -rf /" } }],
    ["conditions.json", { negotiated: { encoder: "a b" } }],
    ["conditions.json", { negotiated: { profile_id: ["observe"] } }],
    ["conditions.json", { negotiated: { bitrate_kbps: 5000 } }],
    // bench_submit.py posts every member of this file: only the collector's own may be there, in the collector's shapes.
    ["conditions.json", { effective: { abr_mode: "free text with spaces / and a path" } }],
    ["conditions.json", { effective: {}, verdict: "likely_network_congestion free text" }],
    ["conditions.json", { effective: {}, git: { quasar: "hello world" } }],
    ["conditions.json", { effective: {}, netem: { note: "anything at all" } }],
    ["conditions.json", { effective: {}, foo: "bar baz" }],
    ["conditions.json", { unknown: { effective: "some other sentence" } }],
    ["conditions.json", { unknown: { effective: "the host has not reported its effective settings", more: "x" } }],
    ["trace.json", []],
    ["trace.json", { events: "caps" }],
    ["trace.json", { events: [{ ts_unix_ms: 1, type: "caps.negotiated", payload: "text" }] }],
    ["trace.json", { events: [{ ts_unix_ms: 1, type: "caps.negotiated", payload: ["text"] }] }],
    ["summary.json", []],
    ["summary.json", "PASS"],
  ];
  for (const [file, doc] of cases) {
    const dir = bundle();
    fs.writeFileSync(path.join(dir, SC, file), JSON.stringify(doc));
    const rec = recorder();
    const out = postBundle(dir, { host: HOST, spawn: rec.spawn });
    assert.deepEqual([out.status, out.posted, out.failed], ["failed", 0, 1], `${file} ${JSON.stringify(doc)}`);
    assert.equal(rec.calls.length, 0, `${file} ${JSON.stringify(doc)}`);
  }
});

test("conditions.json refuses effective and unknown together", () => {
  const dir = bundle();
  const file = path.join(dir, SC, "conditions.json");
  const unknown = { effective: "the host has not reported its effective settings" };
  fs.writeFileSync(file, JSON.stringify({ unknown }));
  assert.equal(postBundle(dir, { host: HOST, spawn: recorder().spawn }).posted, 1);
  fs.writeFileSync(file, JSON.stringify({ effective: { encoder_family: "vulkan" }, unknown }));
  const rec = recorder();
  const { out, said } = postCapturingStderr(dir, { host: HOST, spawn: rec.spawn });
  assert.deepEqual([out.exit, out.posted, out.failed], [1, 0, 1]);
  assert.equal(rec.calls.length, 0);
  assert.match(said, /conditions\.json holds both effective and unknown/);
});

test("conditions.json refuses an unknown negotiated member", () => {
  const dir = bundle();
  fs.writeFileSync(path.join(dir, SC, "conditions.json"), JSON.stringify({ negotiated: { codec: "h264", made_up: "x" } }));
  const rec = recorder();
  const { out, said } = postCapturingStderr(dir, { host: HOST, spawn: rec.spawn });
  assert.deepEqual([out.exit, out.posted, out.failed], [1, 0, 1]);
  assert.equal(rec.calls.length, 0);
  assert.match(said, /negotiated holds made_up this suite does not write/);
});

test("a failed run bundle leak scan blocks archiving and posting", () => {
  const dir = bundle();
  for (const result of [{ status: 1 }, { status: 2 }, { error: new Error("bash missing") }]) {
    const rec = recorder();
    const scanned = [];
    const { code, out } = cli([dir, "--host", HOST], {
      spawn: rec.spawn,
      scan: (cmd, args) => { scanned.push([cmd, ...args]); return result; },
    });
    assert.equal(code, 1);
    assert.deepEqual(scanned, [["bash", path.resolve(HERE, "../../dev/leak-scan.sh"), "--dir", fs.realpathSync(dir)]]);
    assert.deepEqual(rec.calls, []);
    assert.match(out, /RESULT status=failed target=e2e-post posted=0 skipped=0 reason=leak-scan-failed/);
  }
});

test("the real directory scan refuses a home path after a NUL in a run bundle", () => {
  const dir = bundle();
  fs.writeFileSync(path.join(dir, SC, "console.log"), `opened\0 ${"/Users/"}alice/foo\n`);
  const rec = recorder();
  const env = { ...ENV, LEAK_SCAN_OPERATOR_PATTERNS: "", LEAK_SCAN_REQUIRE_OPERATOR_PATTERNS: "0" };
  const { out, said } = postCapturingStderr(dir, { host: HOST, spawn: rec.spawn, env });
  assert.deepEqual([out.exit, out.posted, out.reason], [1, 0, "leak-scan-failed"]);
  assert.equal(rec.calls.length, 0);
  assert.match(said, /console\.log:1:/);
});

test("posting requires operator leak patterns by default", () => {
  const dir = bundle();
  const rec = recorder();
  const env = { ...ENV, LEAK_SCAN_OPERATOR_PATTERNS: "" };
  delete env.LEAK_SCAN_REQUIRE_OPERATOR_PATTERNS;
  const { out, said } = postCapturingStderr(dir, { host: HOST, spawn: rec.spawn, env });
  assert.deepEqual([out.exit, out.posted, out.reason], [1, 0, "leak-scan-failed"]);
  assert.deepEqual(rec.calls, []);
  assert.match(said, /operator patterns are required/);
  const optOut = { ...env, LEAK_SCAN_REQUIRE_OPERATOR_PATTERNS: "0" };
  assert.equal(postBundle(dir, { host: HOST, spawn: rec.spawn, env: optOut }).posted, 1);
});

// The rest of session.json that reaches a tag or conditions.negotiated is a number, and
// bench_submit.py casts it: a string is a crash and a size that is not two numbers is no size.
test("session.json's launch and rates are finite numbers, or the scenario is refused", () => {
  for (const [key, value] of [
    ["launch", "1920x1080"],
    ["launch", [1920]],
    ["launch", [1920, 1080, 1]],
    ["launch", [1920, "1080"]],
    ["launch", { width: 1920, height: 1080 }],
    ["fps", "120"],
    ["bitrate_kbps", "11500"],
    ["started_at_ms", "1786940000000"],
  ]) {
    const dir = bundle();
    edit(dir, `${SC}/session.json`, (s) => ({ ...s, [key]: value }));
    const rec = recorder();
    const out = postBundle(dir, { host: HOST, spawn: rec.spawn });
    assert.deepEqual([out.status, out.posted, out.failed], ["failed", 0, 1], `${key}=${JSON.stringify(value)}`);
    assert.equal(rec.calls.length, 0);
  }
});

// bench_submit.py's parser would read a name that begins with `-` as an option of its own, and a
// scenario is not posted on a guess: it is refused here, in plain words, before the script runs.
test("a scenario name beginning with '-' is refused before bench_submit.py is run", () => {
  const dir = bundle();
  edit(dir, `${SC}/scenario.json`, (s) => ({ ...s, scenario: "-transport" }));
  const rec = recorder();
  const { out, said } = postCapturingStderr(dir, { host: HOST, spawn: rec.spawn });
  assert.deepEqual([out.status, out.exit, out.posted, out.failed], ["failed", 1, 0, 1]);
  assert.equal(rec.calls.length, 0);
  assert.match(said, /its scenario name begins with '-'/);
});

test("a post that fails is counted and the verb exits 1", () => {
  const rec = recorder(1);
  const out = postBundle(bundle(), { host: HOST, spawn: (cmd, args) => (cmd === "tar" ? { status: 0 } : rec.spawn(cmd, args)) });
  assert.equal(out.exit, 1);
  assert.equal(out.status, "failed");
  assert.deepEqual([out.posted, out.failed], [0, 1]);
});

// bench_submit.py exit 3 is a run the service HAS, whose tags disagree with what the host did:
// it is evidence, not a lost post, so it is counted as posted, the archive does not ride on a
// later run, and the verb says so without failing.
test("bench_submit.py exit 3 counts as posted and warns (warn=N, exit 0)", () => {
  const dir = bundle();
  const SC2 = "02-stream-hold";
  fs.cpSync(path.join(dir, SC), path.join(dir, SC2), { recursive: true });
  edit(dir, `${SC2}/scenario.json`, (s) => ({ ...s, id: SC2, scenario: "stream-hold-b" }));
  edit(dir, "manifest.json", (m) => ({ ...m, scenarios: [SC, SC2] }));
  const calls = [];
  let posts = 0;
  const spawn = (cmd, args) => {
    calls.push({ cmd, args });
    if (cmd === "tar") return { status: 0, stdout: "", stderr: "" };
    posts += 1;
    return { status: posts === 1 ? 3 : 0, stdout: "", stderr: "" };
  };
  const { code, out } = cli([dir, "--host", HOST], { spawn });
  assert.equal(code, 0);
  assert.match(out, /RESULT status=ok target=e2e-post posted=2 skipped=0 warn=1/);
  const archives = calls
    .filter((c) => c.cmd === "python3")
    .map((c) => valuesOf(c.args, "--artifact").filter((p) => p.endsWith(".tar.gz")));
  assert.deepEqual(archives.map((a) => a.length), [1, 0]);
});

// The real script, twice, on the fixture: --dry-run contacts nothing, prints each run's plan
// and its external id, and posting twice must converge onto the same run.
test("the fixture plans through the real bench_submit.py, with the same external id twice", (t) => {
  if (spawnSync("python3", ["--version"], { encoding: "utf8" }).error) {
    t.skip("python3 is not installed; the real bench_submit.py cannot be driven");
    return;
  }
  const dir = bundle();
  const run = () => spawnSync(process.execPath, [path.join(HERE, "post.mjs"), dir, "--host", HOST, "--dry-run"], { env: ENV, encoding: "utf8" });
  const one = run();
  assert.equal(one.status, 0, one.stderr);
  assert.match(one.stdout, /RESULT status=ok target=e2e-post posted=1 skipped=0 dry_run=1/);
  assert.match(one.stdout, /dry run, no service contacted/);
  const id = (out) => out.stdout.match(/ext_id\s+([0-9a-f]{16})/)?.[1];
  assert.ok(id(one));
  const two = run();
  assert.equal(two.status, 0, two.stderr);
  assert.equal(id(two), id(one));
});

// The guide's warning: a plan needs the key too. `bench_submit.py` builds its client before it
// reads --dry-run, so an address with no key is refused before anything is contacted.
test("DRY_RUN=1 with a bench address and no key fails", (t) => {
  if (spawnSync("python3", ["--version"], { encoding: "utf8" }).error) {
    t.skip("python3 is not installed; the real bench_submit.py cannot be driven");
    return;
  }
  const dir = bundle();
  // A loopback port: nothing listens, and nothing is asked, because the key is refused first.
  const r = spawnSync(process.execPath, [path.join(HERE, "post.mjs"), dir, "--host", HOST, "--dry-run"], {
    env: { ...ENV, BENCH_URL: "http://127.0.0.1:1" },
    encoding: "utf8",
  });
  assert.equal(r.status, 1, r.stderr);
  assert.match(r.stdout, /RESULT status=failed target=e2e-post posted=0 skipped=0 failed=1 dry_run=1/);
  assert.match(r.stderr, /no API key/);
});

test("a stream-shaped run from a runner without shaped_rows 2 is refused with what to do; the current runner's is posted", () => {
  const dir = shapedBundle();
  edit(dir, "manifest.json", ({ shaped_rows, ...m }) => m); // what the runner before 556c62bfc wrote
  const rec = recorder();
  const { out, said } = postCapturingStderr(dir, { host: HOST, spawn: rec.spawn });
  assert.deepEqual([out.status, out.posted, out.failed, rec.calls.length], ["failed", 0, 1, 0], "its raw /stats polls would be posted beside the collector's in-phase copies");
  assert.ok(said.includes(`${SC}: ${OLD_SHAPED_RUNNER}; nothing posted for it`), said);
  assert.match(said, /re-run the scenario with the current runner/);
  // An unshaped run from the same older runner is unaffected: it has no marks and nothing was moved.
  const plain = bundle();
  edit(plain, "manifest.json", ({ shaped_rows, ...m }) => m);
  assert.equal(postBundle(plain, { host: HOST, spawn: recorder().spawn }).posted, 1);
  // The current runner's shaped run is posted.
  assert.equal(postBundle(shapedBundle(), { host: HOST, spawn: recorder().spawn }).posted, 1);
});
