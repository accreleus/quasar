/**
 * hud.css geometry as text facts (jsdom does not evaluate media queries).
 * The numbers follow design_handoff_v3/screens/session-overlay-v3.html.
 */
import { describe, expect, it } from "vitest";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";

const css = readFileSync(resolve(__dirname, "hud.css"), "utf8");
const tokensCss = readFileSync(resolve(__dirname, "tokens.css"), "utf8");
const primitivesCss = readFileSync(resolve(__dirname, "primitives.css"), "utf8");

/** Body of the first top-level rule for `sel` in `sheet`. */
function rule(sheet: string, sel: string): string {
  const m = new RegExp(`^${sel.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")}\\s*\\{`, "m").exec(sheet);
  expect(m, `missing rule ${sel}`).not.toBeNull();
  const i = m!.index;
  return sheet.slice(i, sheet.indexOf("}", i));
}

/** Bodies of every `@media (max-width: <px>px) { ... }` block, braces matched. */
function mediaBodies(px: number): string[] {
  const out: string[] = [];
  const re = new RegExp(`@media \\(max-width: ${px}px\\)\\s*\\{`, "g");
  for (let m = re.exec(css); m; m = re.exec(css)) {
    let depth = 1;
    let i = m.index + m[0].length;
    const start = i;
    for (; i < css.length && depth > 0; i++) depth += css[i] === "{" ? 1 : css[i] === "}" ? -1 : 0;
    out.push(css.slice(start, i - 1));
  }
  return out;
}

describe("HUD Detailed stats grid narrows with the viewport (#1413)", () => {
  it("drops to two columns at 900px and one at 640px", () => {
    expect(mediaBodies(900).join("\n")).toMatch(/\.diag-grid\s*\{\s*grid-template-columns:\s*1fr 1fr;/);
    expect(mediaBodies(640).join("\n")).toMatch(/\.diag-grid\s*\{\s*grid-template-columns:\s*1fr;/);
  });
});

describe("session warning banner dismiss hit area (#1824)", () => {
  it("pads .banner-dismiss to at least 44x44px in both densities without changing its visual box", () => {
    const btnIcon = rule(primitivesCss, ".btn-icon:not(.btn)");
    expect(btnIcon).toMatch(/width:\s*var\(--control-h\)/);
    expect(btnIcon).toMatch(/height:\s*var\(--control-h\)/);
    const borderMatch = /border:\s*(\d+)px\s+solid\b/.exec(btnIcon);
    expect(borderMatch).not.toBeNull();
    const borderPx = Number(borderMatch![1]);

    const dismiss = rule(css, ".banner-dismiss");
    expect(dismiss).toMatch(/position:\s*relative/);
    expect(dismiss).not.toMatch(/\b(?:width|height)\s*:/);

    const hit = rule(css, ".banner-dismiss::before");
    expect(hit).toMatch(/content:\s*""/);
    expect(hit).toMatch(/position:\s*absolute/);
    const insetMatch = /inset:\s*-(\d+)px(?:\s+-(\d+)px)?\s*;/.exec(hit);
    expect(insetMatch, "expected negative px inset on .banner-dismiss::before").not.toBeNull();
    const insetY = Number(insetMatch![1]);
    const insetX = Number(insetMatch![2] ?? insetMatch![1]);

    const comfortableH = Number(/--control-h:\s*(\d+)px/.exec(rule(tokensCss, ":root"))![1]);
    const denseH = Number(/--control-h:\s*(\d+)px/.exec(rule(tokensCss, '[data-density="dense"]'))![1]);

    for (const controlH of [comfortableH, denseH]) {
      const paddingBox = controlH - 2 * borderPx;
      expect(paddingBox + 2 * insetX).toBeGreaterThanOrEqual(44);
      expect(paddingBox + 2 * insetY).toBeGreaterThanOrEqual(44);
    }

    // Protrusion past the button's border box stays inside .banner's padding
    // (--s3 = 12px) and clear of any sibling control in .ba (--s2 = 8px).
    const s2 = Number(/--s2:\s*(\d+)px/.exec(rule(tokensCss, ":root"))![1]);
    const s3 = Number(/--s3:\s*(\d+)px/.exec(rule(tokensCss, ":root"))![1]);
    expect(insetX - borderPx).toBeLessThan(s2);
    expect(insetY - borderPx).toBeLessThan(s3);
  });
});

describe("the live-microphone dot (#1930)", () => {
  it("pulses a few times and then stays lit, so it does not keep every refresh busy", () => {
    const dot = rule(css, ".mic-hot .dot");
    expect(dot).toMatch(/animation:\s*mic-hot-pulse 2\.2s 3;/);
    expect(dot).toMatch(/background:\s*var\(--danger\)/);
    expect(dot).not.toMatch(/opacity/);
  });
});
