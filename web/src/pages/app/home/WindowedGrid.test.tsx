// Windowed library grid: only rows near the viewport mount, spacers keep the
// scroll height, and the rows an arrow key needs stay put.

import { afterEach, describe, expect, it, vi } from "vitest";
import { act, render } from "@testing-library/react";
import type { App } from "../../../api/types";
import { moveRovingFocus } from "./rovingFocus";
import { WindowedGrid, rowsAround } from "./WindowedGrid";

const COLS = 4;
const TILE_H = 300;
const GAP = 16;
const PITCH = TILE_H + GAP;

const apps = Array.from({ length: 400 }, (_, i) => ({ id: `a${i}`, name: `App ${i}` }) as unknown as App);

const rowOf = (el: HTMLElement) => Math.floor(Number(el.closest<HTMLElement>("[data-id]")!.dataset.id!.slice(1)) / COLS);

/** `scrolled`: how far the page is scrolled, so the grid's top is above the viewport. */
function fakeLayout(scrolled = 0) {
  vi.spyOn(window, "getComputedStyle").mockReturnValue({
    rowGap: `${GAP}px`,
    gridTemplateColumns: Array(COLS).fill("200px").join(" "),
  } as unknown as CSSStyleDeclaration);
  vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockImplementation(function (this: HTMLElement) {
    const isTile = this.classList.contains("lib-tile");
    const h = isTile ? TILE_H : 0;
    const top = isTile || this.classList.contains("lib-tile-surface") ? rowOf(this) * PITCH - scrolled : -scrolled;
    return { top, bottom: top + h, height: h, left: 0, right: 0, width: 0, x: 0, y: top, toJSON() {} };
  });
  vi.spyOn(HTMLElement.prototype, "offsetTop", "get").mockImplementation(function (this: HTMLElement) {
    return this.classList.contains("lib-tile") ? rowOf(this) * PITCH : 0;
  });
}

const tile = (a: App) => (
  <div key={a.id} className="lib-tile" data-id={a.id}>
    <button className="lib-tile-surface" data-app-id={a.id}>
      {a.id}
    </button>
  </div>
);
const renderedIds = (c: HTMLElement) =>
  Array.from(c.querySelectorAll<HTMLElement>(".lib-tile")).map((t) => t.dataset.id);
const spacerPx = (c: HTMLElement) =>
  Array.from(c.querySelectorAll<HTMLElement>(".lib-gap")).reduce((n, s) => n + parseFloat(s.style.height), 0);

afterEach(() => vi.restoreAllMocks());

describe("rowsAround", () => {
  const m = { cols: COLS, pitch: PITCH, gap: GAP };
  it("covers the viewport ± screens and clamps to the grid", () => {
    expect(rowsAround(m, 0, 100, 2, 800)).toEqual([0, Math.ceil((800 * 3) / PITCH)]);
    // A grid scrolled far above the viewport has an empty range at its end.
    const [s, e] = rowsAround(m, -1e6, 100, 2, 800);
    expect(s).toBe(e);
  });
});

describe("WindowedGrid", () => {
  it("renders every tile when layout cannot be measured", () => {
    const { container } = render(<WindowedGrid list={apps} tile={tile} />);
    expect(renderedIds(container)).toHaveLength(apps.length);
  });

  it("renders every tile of a short list", () => {
    fakeLayout();
    const { container } = render(<WindowedGrid list={apps.slice(0, 20)} tile={tile} />);
    expect(renderedIds(container)).toHaveLength(20);
    expect(container.querySelector(".lib-gap")).toBeNull();
  });

  it("mounts a window of rows and keeps the full scroll height with spacers", () => {
    fakeLayout();
    const { container } = render(<WindowedGrid list={apps} tile={tile} />);
    const ids = renderedIds(container);
    expect(ids.length).toBeLessThan(apps.length / 4);
    expect(ids[0]).toBe("a0");
    const rows = apps.length / COLS;
    const rendered = ids.length / COLS;
    // rendered rows + spacers + the row gaps between them == the whole grid
    const children = container.querySelector(".lib-grid")!.children.length - ids.length;
    expect(spacerPx(container) + rendered * PITCH - GAP + children * GAP).toBeCloseTo(rows * PITCH - GAP, 5);
  });
});

describe("WindowedGrid scrolled into a long library", () => {
  const SCROLLED = 20000;
  const mountedRows = (c: HTMLElement) => [...new Set(renderedIds(c).map((id) => Math.floor(Number(id!.slice(1)) / COLS)))];

  it("keeps the first row and the viewport window, with nothing between", () => {
    fakeLayout(SCROLLED);
    const { container } = render(
      <div className="home-lib">
        <WindowedGrid list={apps} tile={tile} />
      </div>,
    );
    const rows = mountedRows(container);
    expect(rows[0]).toBe(0);
    expect(rows[1]).toBeGreaterThan(40);
    expect(renderedIds(container)).not.toContain("a4");
  });

  it("ArrowUp from the top of the window lands on the row above, not the first row", () => {
    fakeLayout(SCROLLED);
    const { container } = render(
      <div className="home-lib">
        <WindowedGrid list={apps} tile={tile} />
      </div>,
    );
    const top = mountedRows(container)[1];
    const from = container.querySelector<HTMLElement>(`[data-app-id="a${top * COLS + 1}"]`)!;
    act(() => from.focus());
    expect(moveRovingFocus("up", { railTrack: null, grids: container, smooth: false })).toBe(true);
    expect(document.activeElement?.getAttribute("data-app-id")).toBe(`a${(top - 1) * COLS + 1}`);
  });

  it("ArrowDown from the first row lands on the second", () => {
    fakeLayout(SCROLLED);
    const { container } = render(
      <div className="home-lib">
        <WindowedGrid list={apps} tile={tile} />
      </div>,
    );
    act(() => container.querySelector<HTMLElement>('[data-app-id="a1"]')!.focus());
    expect(moveRovingFocus("down", { railTrack: null, grids: container, smooth: false })).toBe(true);
    expect(document.activeElement?.getAttribute("data-app-id")).toBe(`a${COLS + 1}`);
  });
});
