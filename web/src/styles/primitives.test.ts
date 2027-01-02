/**
 * primitives.css contract (v3).
 *
 * The shared primitives are styled by class name, not by component: the React
 * tree emits `.btn` / `.chip` / `.qtable` and this sheet decides what they look
 * like. That makes the geometry a text fact about one file, which is what these
 * assertions pin — the numbers all come from
 * design_handoff_v3/screens/assets/console-v3.css (see
 * docs/superpowers/specs/2026-08-28-ui-v3/handoff-v3-spec.md section F).
 */
import { describe, expect, it } from "vitest";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";

const css = readFileSync(resolve(__dirname, "primitives.css"), "utf8");

/**
 * The body of the first top-level rule for `sel`. Anchored to the start of a
 * line: an unanchored search matches `[data-theme="light"] .card {` and
 * `.u2 .bar {` too, so a light-theme or scoped rule could otherwise satisfy an
 * assertion about the dark default.
 */
const rule = (sel: string): string => {
  const m = new RegExp(`^${sel.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")}\\s*\\{`, "m").exec(css);
  expect(m, `missing rule ${sel}`).not.toBeNull();
  const i = m!.index;
  return css.slice(i, css.indexOf("}", i));
};

describe("v3 primitives", () => {
  it("buttons use control height and 4px radius", () => {
    expect(rule(".btn")).toMatch(/height:\s*var\(--control-h\)/);
    expect(rule(".btn")).toMatch(/border-radius:\s*var\(--r-control\)/);
    expect(rule(".btn-primary")).toMatch(/background:\s*var\(--action\)/);
    expect(rule(".btn-sm")).toMatch(/height:\s*28px/);
  });

  // A `<td class="cell-actions">` that stays `display: flex` leaves the table
  // box model, and the row's border-bottom and hover draw a seam down the
  // column (HostRow, JobsTab both put the class on the cell).
  it("keeps an actions cell inside the table box model", () => {
    expect(rule(".cell-actions")).toMatch(/display:\s*flex/);
    const cell = rule("td.cell-actions");
    expect(cell).toMatch(/display:\s*table-cell/);
    expect(cell).toMatch(/text-align:\s*right/);
    expect(cell).toMatch(/white-space:\s*nowrap/);
  });

  it("chips are 21px mono uppercase", () => {
    const c = rule(".chip");
    expect(c).toMatch(/height:\s*21px/);
    expect(c).toMatch(/font-family:\s*var\(--font-mono\)/);
    expect(c).toMatch(/text-transform:\s*uppercase/);
  });

  it("tables, tabs, switches, segmented match the contract", () => {
    expect(rule(".qtable thead th")).toMatch(/height:\s*34px/);
    expect(rule(".qtable tbody td")).toMatch(/height:\s*var\(--row-h\)/);
    expect(rule(".tab")).toMatch(/height:\s*36px/);
    expect(rule(".switch")).toMatch(/width:\s*34px/);
    expect(rule(".switch")).toMatch(/height:\s*19px/);
    expect(rule(".segmented")).toMatch(/border-radius:\s*var\(--r-panel\)/);
  });

  it("capacity encodings read teal, not violet", () => {
    expect(rule(".bar")).toMatch(/--accent:\s*var\(--teal\)/);
    expect(rule(".gauge")).toMatch(/--accent:\s*var\(--teal\)/);
  });

  it("note has the 2px accent left rule and warn variant", () => {
    expect(rule(".note")).toMatch(/border-left:\s*2px solid var\(--accent\)/);
    expect(css).toMatch(/\.note\.warn\s*\{[^}]*border-left-color:\s*var\(--warning\)/);
  });

  // The depth pass is what gives a card an edge against the canvas; --shadow-md
  // stays the lighter global value for everything else.
  it("card carries the depth-pass shadow stack", () => {
    const c = rule(".card");
    expect(c).toMatch(/inset 0 1px 0 var\(--glass-highlight\)/);
    // Token values are pinned in colour-tokens.test.ts.
    expect(c).toMatch(/0 2px 4px var\(--card-shadow-near\)/);
    expect(c).toMatch(/0 18px 44px -28px var\(--card-shadow-far\)/);
    expect(c).not.toMatch(/var\(--shadow-md\)/);
  });

  it("table head sits on the raised surface step without nested backdrop-filter", () => {
    const th = rule(".qtable thead th");
    expect(th).toMatch(/background:\s*var\(--surf-raised\)/);
    expect(th).not.toMatch(/backdrop-filter:/);
    expect(th).toMatch(/box-shadow:\s*inset 0 -1px 0 var\(--line-edge\)/);
  });

  // One owner per class. The shell chrome moved to shell.css when the v3
  // shell landed; a rule creeping back here would out-order (or be
  // out-ordered by) its twin depending on the import order in main.tsx.
  // `.icon-btn`, `.menu`, `.pal*`, `.scrim*` and `.search` stay: pages use them.
  it("no longer owns the shell chrome", () => {
    for (const sel of [".cmdk", ".user-btn", ".user-pop", ".up-item", ".mk", ".u-ava"]) {
      expect(css, `${sel} belongs to shell.css`).not.toMatch(
        new RegExp(`(^|,\\s*)\\${sel}[\\s,{:.]`, "m"),
      );
    }
    expect(css).toMatch(/^\.menu\s*\{/m);
    expect(css).toMatch(/^\.pal\s*\{/m);
  });

  it("offers the top-docked scrim the command palette needs", () => {
    const s = rule(".scrim-top");
    expect(s).toMatch(/place-items:\s*start center/);
    expect(s).toMatch(/padding-top:\s*12vh/);
  });

  it("ships the light appearance", () => {
    expect(css).toMatch(/\[data-theme="light"\]\s*\.card\s*\{/);
  });

  // Bare `1.35fr 1fr` / `1fr` means `minmax(auto, …)`: a child with a long
  // line or unbroken token widens its track past the grid and scrolls the
  // console horizontally (#1821).
  it("constrains .split tracks and children so wide content cannot blow out the grid (#1821)", () => {
    expect(rule(".split")).toMatch(/grid-template-columns:\s*minmax\(0,\s*1\.35fr\)\s+minmax\(0,\s*1fr\)/);
    expect(rule(".split > *")).toMatch(/min-width:\s*0/);
    expect(css).toMatch(/@media \(max-width: 1240px\)\s*\{\s*\.split\s*\{\s*grid-template-columns:\s*minmax\(0,\s*1fr\)/);
  });

  // The v3 ramp is authored in oklch end to end; a hex is a v1 survivor.
  it("is oklch-only — no hex colours", () => {
    expect(css).not.toMatch(/#[0-9a-f]{3,8}\b/i);
  });
});

/**
 * The global a11y focus floor in styles.css lists a bare `input:focus-visible`
 * and gives it a 2px accent outline. That is right for a lone control and wrong
 * for a composite field: `.search` and `.pal-in` wrap an icon plus a bare
 * <input> and take the focus treatment on the WRAPPER, so the floor draws a
 * second, smaller ring around the input alone — a box inside a box, inset from
 * the field by the padding, the icon and the gap (#87: a 288px ring in a 340px
 * search field).
 *
 * Each wrapper opts its own input out, with a selector that out-specifies the
 * floor (0,2,1 against 0,1,1) so the outcome does not depend on the sheet order
 * in main.tsx.
 */
const globalCss = readFileSync(resolve(__dirname, "../styles.css"), "utf8");

describe("composite fields keep the focus ring on the wrapper", () => {
  // The tripwire. If the floor is ever scoped so it stops matching a bare
  // input, these opt-outs are dead weight and should be removed with it.
  it("styles.css still rings every bare input", () => {
    expect(globalCss).toMatch(/^input:focus-visible,$/m);
  });

  it.each([".search", ".pal-in"])("%s opts its input out of the floor", (wrap) => {
    expect(rule(`${wrap} input:focus-visible`)).toMatch(/outline:\s*none/);
    // The opt-out only removes a duplicate: the wrapper must still announce
    // focus, or suppressing the ring would leave the field with no indicator.
    expect(css, `${wrap} must still show focus`).toMatch(
      new RegExp(`^\\${wrap}:focus-within\\s*\\{`, "m"),
    );
  });
});

describe(".cset", () => {
  it("stacks on a track an unbroken digest cannot widen (override 18)", () => {
    expect(css).toMatch(/@media \(max-width: 1200px\) \{\s*\.cset \{[^}]*grid-template-columns:\s*minmax\(0, 1fr\)/);
  });
});
