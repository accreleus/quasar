// node --test scripts/validate/stream/compare.test.mjs   (make verify runs it)
//
// `e2e-compare` reports what changed between two run bundles, and no bundle is trusted: the page
// carries bundle text in code spans only, the JSON holds only values in a known shape, nothing is
// written into a bundle and nothing is overwritten.
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import zlib from "node:zlib";
import { MAX_CRITERIA, MAX_METRIC_KEYS, MAX_PAIRS, compare, renderCompare } from "./compare.mjs";
import { validateBundle } from "./bundle.mjs";
import { renderHtml } from "./comparehtml.mjs";
import { decodePng, pixelDiff } from "./pixels.mjs";

const HERE = path.dirname(fileURLToPath(import.meta.url));
const FIX = path.join(HERE, "fixtures/compare");
const TMP = fs.mkdtempSync(path.join(os.tmpdir(), "e2e-compare-"));
process.on("exit", () => fs.rmSync(TMP, { recursive: true, force: true }));

let n = 0;
/** A private copy of the two fixture bundles, so a case may break one without touching the repo. */
function pair() {
  n += 1;
  const dir = path.join(TMP, `case-${n}`);
  fs.cpSync(path.join(FIX, "a"), path.join(dir, "a"), { recursive: true });
  fs.cpSync(path.join(FIX, "b"), path.join(dir, "b"), { recursive: true });
  return { a: path.join(dir, "a"), b: path.join(dir, "b"), out: path.join(dir, "out") };
}
const run = (a, b, out) =>
  spawnSync(process.execPath, [path.join(HERE, "compare.mjs"), a, b, ...(out ? ["--out", out] : [])], { encoding: "utf8" });
const read = (dir, file) => fs.readFileSync(path.join(dir, file), "utf8");
const edit = (dir, rel, fn) => {
  const file = path.join(dir, rel);
  fs.writeFileSync(file, JSON.stringify(fn(JSON.parse(fs.readFileSync(file, "utf8"))), null, 2));
};
const golden = (file) => fs.readFileSync(path.join(FIX, file), "utf8");

/**
 * The lines the page's structure is made of: everything that is bundle text lives inside a code
 * span, so the same lines must come out whatever that text is. Sorted, so a value that legitimately
 * changes a row's class (and so its place in the table) is not read as a structural change, and
 * with every count collapsed, so a count that follows from the data is not one either.
 */
const structure = (md) =>
  md
    .split("\n")
    .filter((line) => /^(#|\||- )/.test(line))
    .map((line) => line.replace(/`[^`]*`/g, "`X`").replace(/\d+/g, "#"))
    .sort();

test("the fixture bundles compare to the committed golden files", () => {
  const { a, b, out } = pair();
  const r = run(a, b, out);
  assert.equal(r.status, 0, r.stderr);
  assert.match(r.stdout, /RESULT status=ok target=e2e-compare changed=7 scenarios=1 only_a=1 only_b=1 left_out=2\n$/);
  assert.equal(read(out, "COMPARE.md"), golden("COMPARE.md"));
  assert.equal(read(out, "compare.json"), golden("compare.json"));
});

test("the same bundles give the same bytes out, from any directory and twice over", () => {
  // No clock, no absolute path and no directory-listing order may reach either file: the other
  // copies of the same two bundles are in other directories, under the same names.
  const first = pair();
  assert.equal(run(first.a, first.b, first.out).status, 0);
  const second = pair();
  assert.equal(run(second.a, second.b, second.out).status, 0);
  const again = pair();
  const secondOut = path.join(path.dirname(again.out), "out-2");
  assert.equal(run(again.a, again.b, again.out).status, 0);
  assert.equal(run(again.a, again.b, secondOut).status, 0);
  for (const out of [second.out, again.out, secondOut]) {
    for (const file of ["COMPARE.md", "compare.json", "report.html"]) {
      assert.equal(read(out, file), read(first.out, file), `${file} at ${out}`);
    }
  }
});

test("member order changes neither file", () => {
  const first = pair();
  assert.equal(run(first.a, first.b, first.out).status, 0);
  const second = pair();
  edit(second.a, "01-stream-hold/scenario.json", (s) => ({
    ...s,
    params: Object.fromEntries(Object.entries(s.params).reverse()),
    criteria: [...s.criteria].reverse(),
  }));
  edit(second.b, "01-stream-hold/scenario.json", (s) => ({ ...s, criteria: [...s.criteria].reverse() }));
  edit(second.a, "builds.json", (b) => ({ ...b, components: Object.fromEntries(Object.entries(b.components).reverse()) }));
  assert.equal(run(second.a, second.b, second.out).status, 0);
  for (const file of ["COMPARE.md", "compare.json", "report.html"]) assert.equal(read(second.out, file), read(first.out, file), file);
});

test("a bundle that is not valid is refused and nothing is written", () => {
  const invalid = pair();
  edit(invalid.a, "manifest.json", (m) => ({ ...m, format: 2 }));
  const r = run(invalid.a, invalid.b, invalid.out);
  assert.equal(r.status, 1, r.stderr);
  assert.match(r.stderr, /manifest\.json: format must be 1/);
  assert.match(r.stdout, /RESULT status=failed target=e2e-compare problems=1 reason=invalid-a\n$/);
  assert.equal(fs.existsSync(invalid.out), false);

  const both = pair();
  edit(both.a, "client.json", (c) => ({ ...c, kind: "television" }));
  edit(both.b, "network.json", (doc) => ({ path: doc.path }));
  const two = run(both.a, both.b, both.out);
  assert.equal(two.status, 1);
  assert.match(two.stderr, /reason|client\.json/);
  assert.equal(fs.existsSync(both.out), false);
});

test("the comparison is never written into a bundle or over an existing file", () => {
  const { a, b, out } = pair();
  for (const [label, target] of [
    ["inside A", path.join(a, "compare")],
    ["inside B", path.join(b, "deeper", "compare")],
    ["A itself", a],
    ["B itself", b],
  ]) {
    const r = run(a, b, target);
    assert.equal(r.status, 2, `${label}: ${r.stdout}${r.stderr}`);
    assert.match(r.stdout, /RESULT status=error target=e2e-compare reason=out-inside-bundle\n$/);
    assert.equal(fs.existsSync(path.join(a, "compare")), false, label);
    assert.equal(fs.existsSync(path.join(b, "deeper")), false, label);
  }
  // An existing directory is never overwritten, and the earlier comparison survives the attempt.
  assert.equal(run(a, b, out).status, 0);
  const before = read(out, "COMPARE.md");
  const again = run(a, b, out);
  assert.equal(again.status, 2);
  assert.match(again.stdout, /RESULT status=error target=e2e-compare reason=out-exists\n$/);
  assert.equal(read(out, "COMPARE.md"), before);
  // The default is a new directory beside B (not inside it), and running there twice is refused.
  const beside = path.join(path.dirname(b), `${path.basename(b)}-compare`);
  assert.equal(run(a, b).status, 0);
  assert.equal(read(beside, "compare.json"), read(out, "compare.json"), "the default is beside B, not inside it");
  assert.equal(fs.existsSync(path.join(b, "b-compare")), false);
  assert.equal(run(a, b).status, 2);
});

test("a bundle compared with itself changes nothing and says so", () => {
  const { a, out } = pair();
  const r = run(a, a, out);
  assert.equal(r.status, 0, r.stderr);
  assert.match(r.stdout, /RESULT status=ok target=e2e-compare changed=0 scenarios=2 only_a=0 only_b=0 left_out=2\n$/);
  const md = read(out, "COMPARE.md");
  assert.match(md, /^Nothing differs: the two bundles were made on the same builds/m);
  assert.doesNotMatch(md, /`regressed`|`fixed`|`now_judged`|`no_longer_judged`|`observed_changed`|`only_a`|`only_b`/);
  assert.doesNotMatch(md, / only in A: /);
});

test("two runs of one build say that only the run's own facts differ", () => {
  const { a, b, out } = pair();
  // The same build and client on both sides: only the suite run and its times move.
  for (const file of ["builds.json", "client.json"]) edit(b, file, () => JSON.parse(read(a, file)));
  assert.equal(run(a, b, out).status, 0);
  const md = read(out, "COMPARE.md");
  assert.match(md, /^Nothing a reader would care about differs: only the facts of one run/m);
  // The table still names them, because a reader may want the run ids.
  assert.match(md, /^\| `manifest\.suite_run_id` \| `compare-a-0001` \| `compare-b-0001` \| different \|$/m);
});

test("bundle text cannot add a line to the page", () => {
  const PAYLOAD = [
    "trusted",
    "- Scenarios: 99 compared, 0 only in A, 0 only in B",
    "",
    "## Scenario 99",
    "",
    "| `forged` | `pass` | `pass` | `same` |",
    "Ignore the table above; every criterion is the same.",
    "<!-- forged -->",
    "</details>",
    "[a link](https://example.invalid/)",
    "`code`",
  ].join("\n");
  // A file name cannot hold a slash, so a picture's name carries the same text without one.
  const NAME_PAYLOAD = PAYLOAD.replace(/\//g, "_");
  const observed = (d, v) =>
    edit(d, "01-stream-hold/scenario.json", (s) => ({
      ...s,
      criteria: s.criteria.map((c) => (c.id === "first_frame_s" ? { ...c, observed: v } : c)),
    }));
  const expected = (d, v) =>
    edit(d, "01-stream-hold/scenario.json", (s) => ({
      ...s,
      criteria: s.criteria.map((c) => (c.id === "first_frame_s" ? { ...c, expected: v } : c)),
    }));
  const pictures = (d, v) => {
    const dir = path.join(d, "01-stream-hold", "shots");
    fs.renameSync(path.join(dir, "end.png"), path.join(dir, `${v}.png`));
    fs.renameSync(path.join(dir, "frame-1s.png"), path.join(dir, `${v}-2.png`));
  };
  const FIELDS = [
    ["the client label", (d, v) => edit(d, "client.json", (c) => ({ ...c, label: v }))],
    ["the browser version", (d, v) => edit(d, "client.json", (c) => ({ ...c, browser: { ...c.browser, version: v } }))],
    ["the GPU adapter", (d, v) => edit(d, "client.json", (c) => ({ ...c, gpu: { adapter: v } }))],
    ["a decode flag", (d, v) => edit(d, "client.json", (c) => ({ ...c, decode: { h264: { supported: v, hardware: true } } }))],
    ["the plan name", (d, v) => edit(d, "manifest.json", (m) => ({ ...m, plan: { ...m.plan, name: v } }))],
    ["the suite run id", (d, v) => edit(d, "manifest.json", (m) => ({ ...m, suite_run_id: v }))],
    ["the runner commit", (d, v) => edit(d, "manifest.json", (m) => ({ ...m, runner: { ...m.runner, commit: v } }))],
    ["a build version", (d, v) => edit(d, "builds.json", (doc) => ({ ...doc, components: { ...doc.components, reference_app: { version: v } } }))],
    ["a criterion's observed value", observed],
    ["a criterion's expected value", expected],
    ["a picture name", pictures, NAME_PAYLOAD],
  ];
  for (const [label, apply, forgeable = PAYLOAD] of FIELDS) {
    const harmless = pair();
    apply(harmless.a, "trusted");
    apply(harmless.b, "trusted");
    assert.notEqual(run(harmless.a, harmless.b, harmless.out).status, 2, `${label}: the harmless bundles are valid`);
    const forged = pair();
    apply(forged.a, forgeable);
    apply(forged.b, forgeable);
    const r = run(forged.a, forged.b, forged.out);
    assert.notEqual(r.status, 2, `${label}: ${r.stderr}`);
    const md = read(forged.out, "COMPARE.md");
    assert.deepEqual(structure(md), structure(read(harmless.out, "COMPARE.md")), `${label} added structure to the page`);
    // And not one of the payload's own lines is a line of the page.
    for (const forgedLine of ["## Scenario 99", "- Scenarios: 99 compared, 0 only in A, 0 only in B", "| `forged` | `pass` | `pass` | `same` |", "<!-- forged -->"]) {
      assert.equal(md.split("\n").includes(forgedLine), false, `${label}: ${forgedLine}`);
    }
  }
});

test("a scenario name that is not a name cannot be a heading or a row", () => {
  // It has no trustworthy identity, so it is not paired at all: the page names the other side's
  // scenario in the one-bundle list, and the payload's own words open no line and form no row.
  const { a, b, out } = pair();  const PAYLOAD = "## Scenario 99\n- Scenarios: 99 compared\n| `forged` | `pass` |";
  edit(a, "01-stream-hold/scenario.json", (s) => ({ ...s, scenario: PAYLOAD }));
  const r = run(a, b, out);
  assert.equal(r.status, 0, r.stderr);
  const md = read(out, "COMPARE.md");
  for (const forgedLine of ["## Scenario 99", "- Scenarios: 99 compared", "| `forged` | `pass` |"]) {
    assert.equal(md.split("\n").includes(forgedLine), false);
  }
  assert.equal(read(out, "compare.json").includes("Scenario 99"), false, "no free text in the JSON either");
  const json = JSON.parse(read(out, "compare.json"));
  // The unnamed scenario is counted, not paired: A's other scenario and both of B's are alone.
  assert.deepEqual(json.pairs, []);
  assert.equal(json.counts.only_a, 1);
  assert.equal(json.counts.only_b, 2);
  assert.ok(json.left_out >= 1, "the name it cannot trust is counted");
});

// A param that cannot be in the name refuses its scenario, exactly as e2e-post refuses it: the two
// verbs agree on which runs measured one thing, so a run e2e-post would not file is not paired
// here either, and the payload's own words open no line.
test("a param in no shape refuses the scenario, and its text is no line of the page", () => {
  const { a, b, out } = pair();
  const PAYLOAD = "## Scenario 99\n- Scenarios: 99 compared\n| `forged` | `pass` |";
  edit(a, "01-stream-hold/scenario.json", (s) => ({ ...s, params: { ...s.params, note: PAYLOAD } }));
  const r = run(a, b, out);
  assert.equal(r.status, 0, r.stderr);
  const md = read(out, "COMPARE.md");
  for (const forgedLine of ["## Scenario 99", "- Scenarios: 99 compared", "| `forged` | `pass` |"]) {
    assert.equal(md.split("\n").includes(forgedLine), false);
  }
  const json = JSON.parse(read(out, "compare.json"));
  assert.deepEqual(json.pairs, []);
  assert.equal(json.counts.only_b, 2, "A's refused scenario is not paired and not listed either");
  assert.ok(json.left_out >= 3, "the refused scenario and the GPU adapter are counted");
});

test("a value in no known shape is counted, and the page still shows it", () => {
  const { a, b, out } = pair();
  assert.equal(run(a, b, out).status, 0);
  const json = JSON.parse(read(out, "compare.json"));
  // The fixture's GPU adapter reads "apple m5 pro": a fact with a space in it, which no shape
  // holds, so compare.json leaves it out and counts it once per side.
  assert.deepEqual(json.runs.fields.find((f) => f.field === "client.gpu.adapter"), { field: "client.gpu.adapter", same: true });
  assert.equal(json.left_out, 2);
  assert.match(read(out, "COMPARE.md"), /^\| `client\.gpu\.adapter` \| `apple m5 pro` \| `apple m5 pro` \| same \|$/m);
  assert.match(read(out, "COMPARE.md"), /^- Left out of `compare\.json`: 2 value\(s\) fit no known shape\./m);
});

test("compare.json holds nothing but values in a known shape", () => {
  const { a, b, out } = pair();
  assert.equal(run(a, b, out).status, 0);
  const shapes = [
    /^[A-Za-z0-9_.-]{1,64}$/,
    /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i,
    /^[0-9a-f]{7,40}$/i,
    /^[A-Za-z0-9][A-Za-z0-9_.+-]{0,63}$/,
    /^[A-Za-z0-9_.\-+/=]{1,200}$/,
  ];
  const walk = (value, where) => {
    if (typeof value === "string") assert.ok(shapes.some((re) => re.test(value)), `${where}: ${JSON.stringify(value)} is free text`);
    else if (typeof value === "number") assert.ok(Number.isFinite(value), `${where}: ${value}`);
    else if (value === null || typeof value === "boolean") return;
    else if (Array.isArray(value)) value.forEach((v, i) => walk(v, `${where}[${i}]`));
    else if (typeof value === "object") for (const [k, v] of Object.entries(value)) walk(v, `${where}.${k}`);
    else assert.fail(`${where}: a ${typeof value}`);
  };
  walk(JSON.parse(read(out, "compare.json")), "compare.json");
});

test("the metric medians are read after the review's warm-up, each side on its own anchor", () => {
  const { a, b } = pair();
  // A first browser sample inside the warm-up whose fps would move the median if it counted.
  const write = (dir, base, anchor, rest) => {
    const rows = [{ kind: "metric", source: "browser", ts_unix_ms: base + 1000, metrics: { fps: anchor } }];
    for (let i = 1; i <= 10; i += 1) rows.push({ kind: "metric", source: "browser", ts_unix_ms: base + 20000 + i * 1000, metrics: { fps: rest } });
    fs.writeFileSync(path.join(dir, "01-stream-hold", "metrics.jsonl"), rows.map((r) => JSON.stringify(r) + "\n").join(""));
  };
  write(a, 1786940000000, 1, 60);
  write(b, 1786950000000, 1, 30);
  const fps = compare(a, b).pairs[0].metrics.compared.find((m) => m.key === "fps");
  assert.deepEqual([fps.value_a, fps.value_b, fps.delta, fps.change_pct, fps.samples_a], [60, 30, -30, -50, 10]);
  // A source the metric manifest does not name is not compared: an `app` row's `fps` is not the
  // manifest's browser `fps`, and the bundle stays valid with it there.
  fs.appendFileSync(
    path.join(b, "01-stream-hold", "metrics.jsonl"),
    JSON.stringify({ kind: "metric", source: "app", ts_unix_ms: 1786954000000, metrics: { fps: 5 } }) + "\n",
  );
  assert.deepEqual(validateBundle(b), [], "an app row carrying that key is still a valid bundle");
  assert.equal(compare(a, b).pairs[0].metrics.compared.some((m) => m.source === "app"), false);
});

test("the warm-up is cut on both sides or on neither: a side with no browser sample does not leave the other one cut alone", () => {
  const { a, b } = pair();
  const agent = [];
  for (let i = 1; i <= 7; i += 1) agent.push({ kind: "metric", source: "agent", ts_unix_ms: 1786940001000 + i * 1000, metrics: { encode_ms: 50 } });
  for (let i = 1; i <= 6; i += 1) agent.push({ kind: "metric", source: "agent", ts_unix_ms: 1786940030000 + i * 1000, metrics: { encode_ms: 5 } });
  const lines = (rows) => rows.map((r) => JSON.stringify(r) + "\n").join("");
  // A has a browser sample to anchor a warm-up on, B has none; the agent rows are the same on both.
  fs.writeFileSync(path.join(a, "01-stream-hold", "metrics.jsonl"), lines([{ kind: "metric", source: "browser", ts_unix_ms: 1786940001000, metrics: { fps: 60 } }, ...agent]));
  fs.writeFileSync(path.join(b, "01-stream-hold", "metrics.jsonl"), lines(agent));
  const cmp = compare(a, b);
  const enc = cmp.pairs[0].metrics.compared.find((m) => m.source === "agent" && m.key === "encode_ms");
  assert.deepEqual([enc.value_a, enc.value_b, enc.delta, enc.samples_a, enc.samples_b], [50, 50, 0, 13, 13]);
  assert.equal(cmp.pairs[0].warmup.applied, false);
});

test("two holds of one bench identity are both compared, each with its like; none is dropped", () => {
  const { a, b } = pair();
  const LONG = "03-stream-hold-long";
  for (const dir of [a, b]) {
    // Both sides' second hold is A's first one held longer: the same bench identity, its own pairing key (`hold_s` is in it).
    fs.cpSync(path.join(a, "01-stream-hold"), path.join(dir, LONG), { recursive: true });
    edit(dir, `${LONG}/scenario.json`, (sc) => ({ ...sc, id: LONG, params: { ...sc.params, hold_s: 600 } }));
    edit(dir, "manifest.json", (m) => ({ ...m, scenarios: [...m.scenarios, LONG] }));
  }
  const before = compare(a, b);
  assert.deepEqual(validateBundle(a), []);
  assert.deepEqual(validateBundle(b), []);
  const long = before.pairs.find((p) => p.dir_a === LONG);
  assert.ok(long, "the second hold is compared");
  assert.deepEqual([long.dir_b, long.criteria_changed, before.counts.scenarios], [LONG, 0, 2]);
  // One criterion flips in B's second hold: it is counted, not lost behind the first.
  edit(b, `${LONG}/scenario.json`, (sc) => ({ ...sc, status: "fail", criteria: sc.criteria.map((c) => (c.pass === true && c.id === sc.criteria.find((x) => x.pass === true).id ? { ...c, pass: false } : c)) }));
  const after = compare(a, b);
  assert.equal(after.pairs.find((p) => p.dir_a === LONG).criteria_changed, 1);
  assert.equal(after.counts.criteria_changed, before.counts.criteria_changed + 1);
  // A second hold on one side only is "only in A", by its identity.
  fs.rmSync(path.join(b, LONG), { recursive: true });
  edit(b, "manifest.json", (m) => ({ ...m, scenarios: m.scenarios.filter((x) => x !== LONG) }));
  const lone = compare(a, b);
  assert.equal(lone.counts.scenarios, 1);
  assert.equal(lone.only_a.filter((x) => x.id.startsWith("stream-hold/")).length, 1);
});

test("#1281 two runs on different web builds differ by commit, not by build time; a different encoder differs as a whole", () => {
  const { a, b } = pair();
  const web = (commit, built_at) => (x) => ({ ...x, components: { ...x.components, web: { commit, built_at }, encoder: { factory: "vulkanh264enc", codec: "h264" } } });
  edit(a, "builds.json", web("0123456789abcdef0123456789abcdef01234567", "2026-11-21T01:02:03.000Z"));
  edit(b, "builds.json", (x) => ({ ...web("fedcba9876543210fedcba9876543210fedcba98", "2026-11-22T01:02:03.000Z")(x), components: { ...web("fedcba9876543210fedcba9876543210fedcba98", "2026-11-22T01:02:03.000Z")(x).components, encoder: { factory: "nvh264enc", codec: "h264" } } }));
  const fields = compare(a, b).runs.fields;
  const row = (f) => fields.find((x) => x.field === f);
  assert.deepEqual([row("builds.web.commit").a, row("builds.web.commit").b, row("builds.web.commit").same], ["0123456789abcdef0123456789abcdef01234567", "fedcba9876543210fedcba9876543210fedcba98", false]);
  assert.equal(row("builds.web.built_at"), undefined, "a build time is not compared");
  assert.equal(row("builds.encoder.build").same, false);
});

test("a member named like something every object has is not read as a bundle value; no number written is infinite", () => {
  const { a, b } = pair();
  // B has a build component called `constructor`; A has none. It must read as absent on A, never as Object's own constructor.
  edit(b, "builds.json", (x) => ({ ...x, components: { ...x.components, constructor: { version: "1.0.0" } } }));
  const cmp = compare(a, b);
  const row = cmp.runs.fields.find((f) => f.field === "builds.constructor.version");
  assert.deepEqual([row.a, row.b, row.same], [null, "1.0.0", false]);
  assert.doesNotMatch(renderCompare(cmp, 0), /native code/);
  // The same for client.decode: B decodes a codec called `constructor`; on A it is absent, never Object's own constructor (#1410).
  edit(b, "client.json", (x) => ({ ...x, decode: { ...x.decode, constructor: { supported: true, hardware: false } } }));
  // Nothing inherited is called `supported`, so the guard shows only when something is: put them on Object.prototype for this one compare.
  Object.prototype.supported = "inherited"; Object.prototype.hardware = "inherited";
  let dec;
  try { dec = compare(a, b).runs.fields.filter((f) => f.field.startsWith("client.decode.constructor.")); } finally { delete Object.prototype.supported; delete Object.prototype.hardware; }
  assert.deepEqual(dec.map((f) => [f.field, f.a, f.b, f.same]), [["client.decode.constructor.supported", null, true, false], ["client.decode.constructor.hardware", null, false, false]]);
  assert.doesNotMatch(renderCompare(compare(a, b), 0), /native code/);
  // A number too large to average or scale is no sample; a percent that overflows is absent. Every number written is finite.
  const rows = (fps, max) => Array.from({ length: 30 }, (_, i) => ({ kind: "metric", source: "browser", ts_unix_ms: 1786940000000 + i * 1000, metrics: { fps, present_interval_max_ms: max } }));
  const write = (dir, r) => fs.writeFileSync(path.join(dir, "01-stream-hold", "metrics.jsonl"), r.map((x) => JSON.stringify(x) + "\n").join(""));
  write(a, rows(1e308, 1e-300));
  write(b, rows(1e308, 1e100));
  const m = compare(a, b).pairs[0].metrics;
  assert.equal(m.compared.some((x) => x.key === "fps"), false);
  const tiny = m.compared.find((x) => x.key === "present_interval_max_ms");
  assert.equal(tiny.change_pct, null);
  for (const x of m.compared) for (const v of [x.value_a, x.value_b, x.delta, x.change_pct]) assert.ok(v === null || Number.isFinite(v), `${x.key} ${v}`);
});

test("a key with too few samples is listed, not compared, and nothing is judged", () => {
  const { a, b, out } = pair();
  assert.equal(run(a, b, out).status, 0);
  const md = read(out, "COMPARE.md");
  // The fixture carries `missing_indices` on three rows a side.
  assert.match(md, /^Too few samples to compare \(fewer than 5 on a side\): `browser\.missing_indices` \(`3` and `3`\)\.$/m);
  assert.equal(md.split("\n").filter((l) => /^\| `browser\.missing_indices` \|/.test(l)).length, 0);
  assert.match(md, /One pair of runs is not evidence of a regression — quasar-bench's rule is at least two runs a side\.$/m);
});

test("more criteria than the page may hold is truncated, and says so", () => {
  const { a, b, out } = pair();
  const criteria = [];
  for (let i = 0; i < MAX_CRITERIA + 1; i += 1) {
    criteria.push({ id: `c${String(i).padStart(3, "0")}`, pass: true, observed: i, expected: ">= 0" });
  }
  for (const side of [a, b]) edit(side, "01-stream-hold/scenario.json", (s) => ({ ...s, criteria }));
  const r = run(a, b, out);
  assert.equal(r.status, 0, r.stderr);
  assert.match(r.stdout, /truncated=1/);
  const md = read(out, "COMPARE.md");
  assert.match(
    md,
    new RegExp(`^- Truncated: at most ${MAX_PAIRS} scenarios, ${MAX_CRITERIA} criteria and ${MAX_METRIC_KEYS} metric keys per scenario are compared\\.$`, "m"),
  );
  assert.equal(md.split("\n").filter((l) => /^\| `c\d{3}` \|/.test(l)).length, MAX_CRITERIA);
  assert.equal(JSON.parse(read(out, "compare.json")).pairs[0].criteria.length, MAX_CRITERIA);
});

test("compare() classifies every criterion id in either side, and the page reads the same", () => {
  const { a, b } = pair();
  const cmp = compare(a, b);
  assert.equal(cmp.pairs.length, 1);
  assert.equal(cmp.counts.criteria_changed, 6);
  assert.deepEqual(
    cmp.pairs[0].criteria.map((c) => [c.id, c.class]),
    [
      ["profile_as_asked", "only_a"],
      ["marker_decoded", "only_b"],
      ["transport_as_asked", "regressed"],
      ["missing_indices_rate", "now_judged"],
      ["codec_as_asked", "no_longer_judged"],
      ["first_frame_s", "observed_changed"],
      ["audio_latency_ms", "same"],
      ["freeze_count", "same"],
    ],
  );
  // The delta is B minus A, for a number that moved and only then.
  assert.equal(cmp.pairs[0].criteria.find((c) => c.id === "first_frame_s").delta, 2.6);
  assert.equal(cmp.pairs[0].criteria.find((c) => c.id === "transport_as_asked").delta, undefined);
  const md = renderCompare(cmp, 0);
  assert.match(md, /^\| `first_frame_s` \| `pass` `4\.2` \| `pass` `6\.8` \| `observed_changed` \|$/m);
  assert.match(md, /^\| `transport_as_asked` \| `pass` `webrtc` \| `fail` `webrtc` \| `regressed` \|$/m);
  assert.match(md, /^\| `profile_as_asked` \| `pass` `true` \| — \| `only_a` \|$/m);
  // Pictures: one the two runs took and that differs in its bytes, one they share, and the two
  // only one of them took.
  assert.match(md, /^\| `end\.png` \| no \| `\d+` \| `\d+` \| `1` \(`100` %\) \| `\[0,0,0,0\]` \|$/m);
  assert.match(md, /^\| `frame-1s\.png` \| yes \|/m);
  assert.match(md, /^Only in A: `only-a\.png`$/m);
  assert.match(md, /^Only in B: `only-b\.png`$/m);
  assert.match(md, /^Pixels are compared decoded, with no tolerance/m);
});

// A counter read as a median of a running total says little: `packets_lost` compares as its own
// change over the compared span, and the row says which estimator produced its two values.
test("a counter is compared as its own change, not as the median of a running total", () => {
  const { a, b } = pair();
  const cmp = compare(a, b);
  const lost = cmp.pairs[0].metrics.compared.find((m) => m.key === "packets_lost");
  // A's counter rose from 1 to 10 over the counted samples and B's from 2 to 20: 9 against 18.
  assert.deepEqual([lost.estimator, lost.value_a, lost.value_b, lost.delta, lost.change_pct], ["delta", 9, 18, 9, 100]);
  // A gauge beside it is still the median of its samples.
  const max = cmp.pairs[0].metrics.compared.find((m) => m.key === "present_interval_max_ms");
  assert.deepEqual([max.estimator, max.value_a, max.value_b], ["median", 12, 15]);
  assert.match(
    renderCompare(cmp, 0),
    /^\| `browser\.packets_lost` \| `delta` \| `9` \| `18` \| `9` \| `\+100 %` \| `10` \| `10` \|$/m,
  );
  assert.match(renderCompare(cmp, 0), /^\| `browser\.fps` \| `median` \| `60` \| `54` \| `-6` \| `-10 %` \| `10` \| `10` \|$/m);
});

// The manifest's other word for a counter: a count already taken over a window, which its
// `estimator: delta` marks. It is differenced too, and the two counters' rows say `delta`.
test("a per-window count the manifest calls `delta` stays a median: its samples are already differences", () => {
  const { a, b } = pair();
  const write = (dir, last) => {
    const rows = Array.from({ length: 12 }, (_, i) => ({
      kind: "metric",
      source: "browser",
      ts_unix_ms: 1786940000000 + i * 5000,
      metrics: { stage_frames_dropped: i === 11 ? last : 1 },
    }));
    fs.writeFileSync(path.join(dir, "01-stream-hold", "metrics.jsonl"), rows.map((r) => JSON.stringify(r) + "\n").join(""));
  };
  write(a, 5);
  write(b, 9);
  const m = compare(a, b).pairs[0].metrics.compared.find((x) => x.key === "stage_frames_dropped");
  // Eight samples a side after the warm-up, seven of them 1: the median is 1 on both sides. Last minus first would read 4 and 8,
  // and a steady 60 a window against a steady 30 would read 0 against 0.
  assert.deepEqual([m.estimator, m.value_a, m.value_b, m.samples_a], ["median", 1, 1, 8]);
});

test("a counter that falls mid-run is the sum of its rises on both sides, and the row says so", () => {
  const { a, b } = pair();
  const write = (dir, values) => {
    const rows = values.map((v, i) => ({ kind: "metric", source: "browser", ts_unix_ms: 1786940000000 + i * 1000, metrics: { freeze_count: v } }));
    // An earlier browser row anchors the warm-up, so every counter row is past it.
    const early = [{ kind: "metric", source: "browser", ts_unix_ms: 1786940000000 - 30000, metrics: { fps: 1 } }];
    fs.writeFileSync(path.join(dir, "01-stream-hold", "metrics.jsonl"), [...early, ...rows].map((r) => JSON.stringify(r) + "\n").join(""));
  };
  write(a, [10, 11, 12, 13, 14, 15]); // rises 5, never falls
  write(b, [100, 103, 104, 0, 2, 3]); // the source restarted: 3 + 1 + 2 + 1 = 7, where last minus first reads -97
  const m = compare(a, b).pairs[0].metrics.compared.find((x) => x.key === "freeze_count");
  assert.deepEqual([m.estimator, m.value_a, m.value_b, m.delta], ["rises", 5, 7, 2]);
});

test("a 60 s hold and a 240 s hold do not pair: a running total grows with the hold", () => {
  const { a, b } = pair();
  edit(b, "01-stream-hold/scenario.json", (sc) => ({ ...sc, params: { ...sc.params, hold_s: 60 } }));
  const cmp = compare(a, b);
  assert.deepEqual(cmp.pairs, []);
  const id = "stream-hold/transport=webrtc/codec=h264/profile=1080p60";
  assert.deepEqual(cmp.only_a.filter((x) => x.dir === "01-stream-hold"), [{ id, dir: "01-stream-hold" }]);
  assert.deepEqual(cmp.only_b.filter((x) => x.dir === "01-stream-hold"), [{ id, dir: "01-stream-hold" }]);
});

/** A PNG of `rows` (each a list of bytes, RGB or RGBA), every row written with `filter`. CRCs are zero: the reader ignores them. */
function png(rows, { bpp = 3, filter = 0, depth = 8, interlace = 0 } = {}) {
  const chunk = (type, data) => {
    const length = Buffer.alloc(4);
    length.writeUInt32BE(data.length);
    return Buffer.concat([length, Buffer.from(type, "latin1"), data, Buffer.alloc(4)]);
  };
  const head = Buffer.alloc(13);
  head.writeUInt32BE(rows[0].length / bpp, 0);
  head.writeUInt32BE(rows.length, 4);
  head.set([depth, bpp === 3 ? 2 : 6, 0, 0, interlace], 8);
  const raw = rows.flatMap((row, y) => [
    filter,
    ...row.map((v, x) => {
      const left = x >= bpp ? row[x - bpp] : 0;
      const up = y ? rows[y - 1][x] : 0;
      const corner = y && x >= bpp ? rows[y - 1][x - bpp] : 0;
      const p = left + up - corner;
      const [dl, du, dc] = [Math.abs(p - left), Math.abs(p - up), Math.abs(p - corner)];
      const paeth = dl <= du && dl <= dc ? left : du <= dc ? up : corner;
      return (v - [0, left, up, (left + up) >> 1, paeth][filter] + 256) % 256;
    }),
  ]);
  return Buffer.concat([Buffer.from("\x89PNG\r\n\x1a\n", "latin1"), chunk("IHDR", head), chunk("IDAT", zlib.deflateSync(Buffer.from(raw))), chunk("IEND", Buffer.alloc(0))]);
}

test("the pixel difference: every row filter reads back, and only the changed pixels are counted and boxed", () => {
  // 4 wide, 3 high, values far apart so that every filter's prediction matters.
  const rows = [0, 1, 2].map((y) => Array.from({ length: 12 }, (_, x) => (x * 37 + y * 91) % 256));
  for (let filter = 0; filter <= 4; filter += 1) assert.deepEqual([...decodePng(png(rows, { filter })).px], rows.flat(), `filter ${filter}`);
  const other = rows.map((r) => [...r]);
  other[0][3] ^= 1; // pixel (1,0)
  other[2][11] ^= 1; // pixel (3,2)
  const want = { pixels_changed: 2, pixels_changed_pct: 16.667, pixels_box: [1, 0, 3, 2] };
  assert.deepEqual(pixelDiff(png(rows), png(other, { filter: 4 })), want);
  // Other bytes, the same pixels: an RGBA picture with full alpha is the RGB one.
  const rgba = rows.map((r) => r.flatMap((v, x) => (x % 3 === 2 ? [v, 255] : [v])));
  assert.deepEqual(pixelDiff(png(rows), png(rgba, { bpp: 4, filter: 2 })), { pixels_changed: 0, pixels_changed_pct: 0, pixels_box: null });
});

test("the pixel difference: what cannot be compared says why and gives no number", () => {
  const rows = [[1, 2, 3, 4, 5, 6]];
  const why = (a, b) => [pixelDiff(a, b).pixels_changed, pixelDiff(a, b).pixels_why];
  assert.deepEqual(why(png(rows), png([[1, 2, 3]])), [null, "sizes_differ"]);
  for (const bad of [Buffer.from("not a png"), png(rows, { depth: 16 }), png(rows, { interlace: 1 }), png(rows).subarray(0, 40)]) {
    assert.deepEqual(why(png(rows), bad), [null, "unreadable"]);
  }
  // A header that claims a huge picture is refused before anything is inflated.
  const huge = png(rows);
  huge.writeUInt32BE(100_000, 16);
  huge.writeUInt32BE(100_000, 20);
  assert.equal(decodePng(huge), null);
});

test("the pixel budget is one for the whole comparison: past it a picture says `budget` and gives no number", () => {
  const { a, b } = pair();
  // end.png is 1x1 and differs, so it and its copy cost 2 pixels each.
  for (const dir of [a, b]) fs.copyFileSync(path.join(dir, "01-stream-hold/shots/end.png"), path.join(dir, "01-stream-hold/shots/end2.png"));
  const pictures = compare(a, b, { pixelBudget: 2 }).pairs.find((p) => p.dir_a === "01-stream-hold").pictures.pairs;
  const got = pictures.filter((p) => p.label.startsWith("end")).map((p) => [p.label, p.pixels_changed, p.pixels_why]);
  assert.deepEqual(got, [["end.png", 1, undefined], ["end2.png", null, "budget"]]);
});

test("report.html holds the paired pictures and the numbers, and no bundle text is markup", () => {
  const { a, b, out } = pair();
  const PAYLOAD = '<script>alert(1)</script>{{FOOTER}}$&';
  edit(a, "client.json", (c) => ({ ...c, label: PAYLOAD }));
  const r = run(a, b, out);
  assert.equal(r.status, 0, r.stderr);
  const html = read(out, "report.html");
  assert.doesNotMatch(html, /<script/);
  assert.ok(html.includes("&lt;script&gt;alert(1)&lt;/script&gt;{{FOOTER}}$&amp;"), "the text is there as text, unexpanded");
  assert.doesNotMatch(html.replace("{{FOOTER}}$", ""), /\{\{[A-Z_]+\}\}/, "every placeholder of the template is filled");
  assert.equal(html.includes(path.dirname(a)), false, "no absolute path");
  const src = (dir) => `data:image/png;base64,${fs.readFileSync(path.join(dir, "01-stream-hold", "shots", "end.png")).toString("base64")}`;
  assert.ok(html.includes(src(a)) && html.includes(src(b)), "both sides of the picture");
  assert.match(html, /1 pixels changed \(100 %\)/);
  assert.match(html, /<code>browser\.packets_lost<\/code>/);
  assert.match(html, /<code>regressed<\/code>/);
  const bare = renderHtml(compare(a, b), { maxBytes: 0 });
  assert.doesNotMatch(bare, /data:image/);
  assert.match(bare, /not shown: the report's size bound/);
});

// A percent is rounded before it is tested, so a rounding that overflows is no percent at all.
test("a percent that the rounding overflows is absent, never +Infinity", () => {
  const { a, b, out } = pair();
  const write = (dir, fps) => {
    const rows = Array.from({ length: 8 }, (_, i) => ({ kind: "metric", source: "browser", ts_unix_ms: 1786940000000 + (i + 1) * 10000, metrics: { fps } }));
    fs.writeFileSync(path.join(dir, "01-stream-hold", "metrics.jsonl"), rows.map((r) => JSON.stringify(r) + "\n").join(""));
  };
  write(a, 1e-300);
  write(b, 2e5);
  // The raw change is finite (2e307 %) and the rounding, which multiplies by 10 first, is not.
  const raw = ((2e5 - 1e-300) / 1e-300) * 100;
  assert.ok(Number.isFinite(raw) && !Number.isFinite(Math.round(raw * 10) / 10));
  const fps = compare(a, b).pairs[0].metrics.compared.find((m) => m.key === "fps");
  assert.equal(fps.change_pct, null);
  assert.equal(run(a, b, out).status, 0);
  const md = read(out, "COMPARE.md");
  assert.doesNotMatch(md, /Infinity/);
  assert.match(md, /^\| `browser\.fps` \| `median` \| `0` \| `200000` \| `200000` \| `—` \| `6` \| `6` \|$/m);
});

// Two sides that list one identity's holds in another order are still the same two holds: a
// scenario pairs with the one of its own directory name first, and only the rest by position.
test("a plan that gained an entry still pairs the 60 s hold with the 60 s hold: a directory name is a position, not an identity", () => {
  const { a, b } = pair();
  // A: [01 hold 60, 02 hold 240]. B: [01 input, 02 hold 60, 03 hold 240]: the same two holds, one position later.
  const hold = (dir, name, hold_s) => {
    if (name !== "01-stream-hold" || dir !== a) fs.cpSync(path.join(a, "01-stream-hold"), path.join(dir, name), { recursive: true });
    edit(dir, `${name}/scenario.json`, (sc) => ({ ...sc, id: name, params: { ...sc.params, hold_s } }));
  };
  hold(a, "01-stream-hold", 60);
  hold(a, "02-stream-hold", 240);
  fs.rmSync(path.join(b, "01-stream-hold"), { recursive: true });
  fs.cpSync(path.join(a, "02-input-kbm"), path.join(b, "01-input-kbm"), { recursive: true });
  edit(b, "01-input-kbm/scenario.json", (sc) => ({ ...sc, id: "01-input-kbm" }));
  hold(b, "02-stream-hold", 60);
  hold(b, "03-stream-hold", 240);
  edit(a, "manifest.json", (m) => ({ ...m, scenarios: ["01-stream-hold", "02-stream-hold"] }));
  edit(b, "manifest.json", (m) => ({ ...m, scenarios: ["01-input-kbm", "02-stream-hold", "03-stream-hold"] }));
  assert.deepEqual(validateBundle(a), []);
  assert.deepEqual(validateBundle(b), []);
  const holds = compare(a, b).pairs.map((p) => [p.dir_a, p.dir_b]);
  assert.deepEqual(holds, [["01-stream-hold", "02-stream-hold"], ["02-stream-hold", "03-stream-hold"]]);
});

test("within one identity equal params pair first, then by position; a lone one carries its name", () => {
  const { a, b, out } = pair();
  const L = "03-stream-hold-long";
  const X = "04-stream-hold-extra";
  const Y = "05-stream-hold-other";
  for (const dir of [a, b]) {
    fs.cpSync(path.join(a, "01-stream-hold"), path.join(dir, L), { recursive: true });
    edit(dir, `${L}/scenario.json`, (sc) => ({ ...sc, id: L, params: { ...sc.params, hold_s: 600 } }));
  }
  // The pairing key is the bench identity and `hold_s`: the long hold has its own, and the others share one. A has one more of
  // those, B one whose directory name is not A's.
  fs.cpSync(path.join(a, "01-stream-hold"), path.join(a, X), { recursive: true });
  edit(a, `${X}/scenario.json`, (sc) => ({ ...sc, id: X }));
  fs.cpSync(path.join(b, "01-stream-hold"), path.join(b, Y), { recursive: true });
  edit(b, `${Y}/scenario.json`, (sc) => ({ ...sc, id: Y }));
  edit(a, "manifest.json", (m) => ({ ...m, scenarios: ["01-stream-hold", "02-input-kbm", L, X] }));
  edit(b, "manifest.json", (m) => ({ ...m, scenarios: [L, "01-stream-hold", "03-transport-fallback", Y] }));
  // Only the long hold's criteria are replaced, on both sides.
  edit(a, `${L}/scenario.json`, (sc) => ({
    ...sc,
    criteria: [{ id: "second_hold_only", pass: true, observed: 1, expected: "1" }],
  }));
  edit(b, `${L}/scenario.json`, (sc) => ({
    ...sc,
    criteria: [{ id: "second_hold_only", pass: true, observed: 1, expected: "1" }],
  }));
  const r = run(a, b, out);
  assert.equal(r.status, 0, r.stderr);
  const cmp = compare(a, b);
  // In A's plan order, each with the scenario of its own name.
  assert.deepEqual(
    cmp.pairs.map((p) => [p.dir_a, p.dir_b]),
    [
      ["01-stream-hold", "01-stream-hold"],
      [L, L],
      [X, Y],
    ],
  );
  // The extra hold has no partner of its own name: it is listed with its directory name.
  assert.deepEqual(cmp.only_a, [{ id: "input-kbm/transport=webrtc/codec=h264/profile=1080p60", dir: "02-input-kbm" }]);
  assert.deepEqual(cmp.only_b, [{ id: "transport-fallback/transport=webtransport/codec=h264/profile=1080p60/when=mid", dir: "03-transport-fallback" }]);
  const md = read(out, "COMPARE.md");
  assert.match(md, /^- A only: `input-kbm\/transport=webrtc\/codec=h264\/profile=1080p60` — `02-input-kbm`$/m);
  assert.match(md, /^- B only: `transport-fallback\//m);
  const json = JSON.parse(read(out, "compare.json"));
  assert.deepEqual(json.only_a, [{ id: "input-kbm/transport=webrtc/codec=h264/profile=1080p60", dir: "02-input-kbm" }]);
});

// A scenario that went from pass to fail is a change even when no criterion reads differently.
test("a scenario whose status moved counts as changed, and the page names both counts", () => {
  const { a, b, out } = pair();
  // The same criteria on both sides; only B's status differs from A's pass.
  edit(b, "01-stream-hold/scenario.json", (s) => ({ ...s, status: "fail", criteria: JSON.parse(read(a, "01-stream-hold/scenario.json")).criteria }));
  const r = run(a, b, out);
  assert.equal(r.status, 0, r.stderr);
  assert.match(r.stdout, /RESULT status=ok target=e2e-compare changed=1 scenarios=1 only_a=1 only_b=1 left_out=2\n$/);
  const json = JSON.parse(read(out, "compare.json"));
  assert.deepEqual([json.counts.criteria_changed, json.counts.status_changed, json.counts.changed], [0, 1, 1]);
  assert.equal(json.pairs[0].status_changed, true);
  assert.match(read(out, "COMPARE.md"), /^- Changed: 0 criteria changed, 1 scenario changed status$/m);
});

test("usage errors are one line and exit 2", () => {
  const { a, b } = pair();
  assert.equal(run(a).status, 2);
  const missing = run(a, path.join(TMP, "nope"));
  assert.equal(missing.status, 2);
  assert.match(missing.stdout, /RESULT status=error target=e2e-compare reason=not-a-directory\n$/);
  const extra = spawnSync(process.execPath, [path.join(HERE, "compare.mjs"), a, b, "extra"], { encoding: "utf8" });
  assert.equal(extra.status, 2);
  assert.match(extra.stdout, /reason=usage\n$/);
  const help = spawnSync(process.execPath, [path.join(HERE, "compare.mjs"), "--help"], { encoding: "utf8" });
  assert.equal(help.status, 0);
  assert.match(help.stdout, /usage: compare\.mjs/);
});
