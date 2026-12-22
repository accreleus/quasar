/**
 * SessionLoader.css contract — guards the handoff aperture (#1819).
 *
 * Scaling a 10px disc up to scale(230) causes WebKit to rasterise the layer at
 * its 10px layout size and stretch the bitmap, producing a visibly blocky edge
 * on large screens. The aperture therefore fills the viewport and animates a
 * registered CSS length custom property (`--sl-ap`) driving a radial-gradient.
 */
import { describe, expect, it } from "vitest";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";

const rawCss = readFileSync(resolve(__dirname, "SessionLoader.css"), "utf8");
const css = rawCss.replace(/\/\*[\s\S]*?\*\//g, "");

/** Extract the full `{ … }` body starting at the opening brace `open`. */
function braceBlock(sheet: string, open: number): string {
  let depth = 0;
  for (let i = open; i < sheet.length; i++) {
    if (sheet[i] === "{") depth++;
    else if (sheet[i] === "}" && --depth === 0) return sheet.slice(open + 1, i);
  }
  throw new Error("SessionLoader.css: unterminated block");
}

function rule(sel: string): string {
  const m = new RegExp(`^${sel.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")}\\s*\\{`, "m").exec(css);
  expect(m, `missing rule ${sel}`).not.toBeNull();
  if (!m) throw new Error(`missing rule ${sel}`);
  const open = css.indexOf("{", m.index);
  return braceBlock(css, open);
}

describe("SessionLoader.css aperture (#1819)", () => {
  it("registers --sl-ap as a non-inherited length property via @property", () => {
    const block = rule("@property --sl-ap");
    expect(block).toMatch(/syntax:\s*["']<length>["']/);
    expect(block).toMatch(/inherits:\s*false/);
    expect(block).toMatch(/initial-value:\s*0px/);
  });

  it("renders .sl-aperture as a viewport-sized radial-gradient without box-shadows or scale", () => {
    const ap = rule(".sl-aperture");
    expect(ap).toMatch(/position:\s*fixed/);
    expect(ap).toMatch(/inset:\s*0/);
    expect(ap).toMatch(/z-index:\s*20/);
    expect(ap).toMatch(/pointer-events:\s*none/);
    expect(ap).toMatch(/radial-gradient\([\s\S]*var\(--sl-ap\)/);
    expect(ap).not.toMatch(/box-shadow\s*:/);
    expect(ap).not.toMatch(/scale\(/);
  });

  it("never scales the sl-aperture @keyframes beyond 2x", () => {
    const keyframes = [...css.matchAll(/@keyframes\s+(sl-aperture)\s*\{/g)];
    expect(keyframes.length).toBeGreaterThan(0);

    const oversized: string[] = [];
    for (const m of keyframes) {
      const name = m[1];
      const open = (m.index ?? 0) + m[0].length - 1;
      const body = braceBlock(css, open);
      for (const sm of body.matchAll(/\bscale(?:[XY]|3d)?\(\s*([^)]+)\)/gi)) {
        const nums = [...sm[1].matchAll(/-?(?:\d+\.?\d*|\.\d+)/g)].map((n) => Number(n[0]));
        for (const n of nums) {
          if (Math.abs(n) > 2) {
            oversized.push(`@keyframes ${name}: ${sm[0]}`);
          }
        }
      }
    }

    expect(oversized).toEqual([]);
  });

  it("animates --sl-ap in @keyframes sl-aperture", () => {
    const m = /@keyframes\s+sl-aperture\s*\{/.exec(css);
    expect(m, "missing @keyframes sl-aperture").not.toBeNull();
    if (!m) throw new Error("missing @keyframes sl-aperture");
    const body = braceBlock(css, m.index + m[0].length - 1);
    expect(body).toMatch(/--sl-ap:\s*0px/);
    expect(body).toMatch(/--sl-ap:\s*10px/);
    expect(body).toMatch(/--sl-ap:\s*900px/);
    expect(body).toMatch(/--sl-ap:\s*1150px/);
    expect(body).not.toMatch(/transform\s*:/);
  });
});
