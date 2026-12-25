// report.html: the comparison of COMPARE.md with the paired pictures side by side (#1284). One file, no script and no
// external asset, in the page shell the UI A/B report uses. Every value from a bundle goes through `bundleText` and then
// HTML escaping.
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { bundleText } from "./review.mjs";

const TEMPLATE = path.join(path.dirname(fileURLToPath(import.meta.url)), "../../dx/uiaudit/report-template.html");
// The pictures are the bulk of the page: past this many bytes of PNG, one is named and not embedded.
export const MAX_EMBED_BYTES = 100 * 1024 * 1024;

const esc = (s) => String(s).replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#x27;" })[c]);
const data = (v) => (v === undefined ? "—" : `<code>${esc(bundleText(v))}</code>`);
const table = (head, rows) =>
  `<table class="summary"><thead><tr>${head.map((h) => `<th>${h}</th>`).join("")}</tr></thead><tbody>\n${rows.map((r) => `<tr>${r.map((c) => `<td>${c}</td>`).join("")}</tr>`).join("\n")}\n</tbody></table>`;
const verdict = (c) => (c ? `${c.pass === null ? "not judged" : c.pass ? "pass" : "fail"} ${c.observed === undefined ? "" : data(c.observed)}` : "—");
const pixels = (p) =>
  p.pixels_changed === null
    ? `pixels not compared: ${esc(p.pixels_why)}`
    : `${p.pixels_changed} pixels changed (${p.pixels_changed_pct} %)${p.pixels_box ? `, within left ${p.pixels_box[0]}, top ${p.pixels_box[1]}, right ${p.pixels_box[2]}, bottom ${p.pixels_box[3]}` : ""}`;

/** `cmp` is `compare()`'s own result: the pictures are read from its `dirs`, which are written nowhere. */
export function renderHtml(cmp, { maxBytes = MAX_EMBED_BYTES } = {}) {
  let room = maxBytes;
  const image = (dir, scenario, label) => {
    const file = path.join(dir, scenario, "shots", label);
    const size = fs.statSync(file).size;
    if (size > room) return "<p>not shown: the report's size bound for pictures is used up</p>";
    room -= size;
    return `<img src="data:image/png;base64,${fs.readFileSync(file).toString("base64")}" alt="${esc(label)}">`;
  };

  const body = [
    "<h2>What differed about the runs</h2>",
    table(["field", "A", "B", ""], cmp.runs.fields.map((f) => [data(f.field), data(f.a), data(f.b), f.same ? "same" : "<b>different</b>"])),
  ];
  cmp.pairs.forEach((pair, i) => {
    body.push(`<section class="finding"><h2>Scenario ${i + 1}: ${data(pair.id)}</h2>`);
    body.push(`<p>A ${data(pair.dir_a)} ${data(pair.status_a)}, B ${data(pair.dir_b)} ${data(pair.status_b)}</p>`);
    body.push(table(["criterion", "A", "B", "class"], pair.criteria.map((c) => [data(c.id), verdict(c.a), verdict(c.b), data(c.class)])));
    body.push(table(["source.key", "estimator", "A", "B", "B − A", "change %"], pair.metrics.compared.map((m) => [data(`${m.source}.${m.key}`), data(m.estimator), data(m.value_a), data(m.value_b), data(m.delta), m.change_pct === null ? "—" : data(m.change_pct)])));
    if (pair.metrics.too_few.length) body.push(`<p class="small">Too few samples to compare: ${pair.metrics.too_few.map((m) => data(`${m.source}.${m.key}`)).join(", ")}</p>`);
    for (const p of pair.pictures.pairs) {
      body.push(`<h3>${data(p.label)}</h3><p>${pixels(p)}</p>`);
      body.push(`<div class="ab-pair"><figure><figcaption>A</figcaption>${image(cmp.dirs.a, pair.dir_a, p.label)}</figure><figure><figcaption>B</figcaption>${image(cmp.dirs.b, pair.dir_b, p.label)}</figure></div>`);
    }
    for (const [side, labels] of [["A", pair.pictures.only_a], ["B", pair.pictures.only_b]]) {
      if (labels.length) body.push(`<p>Only in ${side}: ${labels.map(data).join(", ")}</p>`);
    }
    body.push("</section>");
  });
  const lone = [...cmp.only_a.map((s) => ["A", s]), ...cmp.only_b.map((s) => ["B", s])];
  if (lone.length) body.push("<h2>Scenarios only in one bundle</h2>", table(["side", "scenario", "directory"], lone.map(([side, s]) => [side, data(s.id), data(s.dir)])));

  const stat = (n, label) => `<div class="stat"><div class="n">${n}</div><div class="l">${label}</div></div>`;
  const { counts } = cmp;
  const parts = {
    TITLE: "e2e-compare",
    HEADING: "Run bundle comparison",
    SUBTITLE: `A ${data(cmp.a.bundle)} (suite run ${data(cmp.a.suite_run_id)}), B ${data(cmp.b.bundle)} (suite run ${data(cmp.b.suite_run_id)}). Text in code boxes is copied from a bundle.`,
    STAT_CARDS: [stat(counts.scenarios, "compared"), stat(counts.criteria_changed, "criteria changed"), stat(counts.status_changed, "status changed"), stat(counts.only_a + counts.only_b, "only in one")].join(""),
    BODY: body.join("\n"),
    FOOTER: `e2e-compare${cmp.truncated ? " (truncated: see COMPARE.md)" : ""}. No judgement and no threshold.`,
  };
  // One pass with a function: a placeholder or a `$&` in bundle text is never expanded.
  return fs.readFileSync(TEMPLATE, "utf8").replace(/\{\{(\w+)\}\}/g, (whole, key) => parts[key] ?? whole);
}
