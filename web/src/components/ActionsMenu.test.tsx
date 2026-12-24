/**
 * #101: the popover used to be `position: absolute` inside `.row-menu`,
 * which a scrolling `.table-wrap` ancestor clips past the row. These assert
 * the fixed-position replacement: anchored off the trigger button's real
 * rect, flipped above when there's no room below, and torn down on scroll
 * (any ancestor, not just window) and resize.
 */
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeAll, describe, expect, it, vi } from "vitest";

import { ActionsMenu, type ActionsMenuEntry } from "./ActionsMenu";

beforeAll(() => {
  // .row-menu-pop's `position: fixed` lives in the stylesheet, not inline —
  // load it so getComputedStyle sees it, the same as UserMenu.test.tsx does
  // for `.user-pop`.
  const style = document.createElement("style");
  style.textContent = readFileSync(resolve(__dirname, "../styles/primitives.css"), "utf8");
  document.head.appendChild(style);
});

const items: ActionsMenuEntry[] = [
  { key: "one", label: "First", onClick: vi.fn() },
  { key: "two", label: "Second", onClick: vi.fn() },
];

/** jsdom's layout is always zero; stub the button's rect so positioning has
 *  something real to compute from. */
function stubRect(el: HTMLElement, rect: Partial<DOMRect>) {
  el.getBoundingClientRect = () =>
    ({ top: 0, left: 0, right: 0, bottom: 0, width: 0, height: 0, x: 0, y: 0, ...rect }) as DOMRect;
}

function openMenu(buttonRect: Partial<DOMRect>) {
  render(<ActionsMenu items={items} />);
  const trigger = screen.getByRole("button", { name: "Actions" });
  stubRect(trigger, buttonRect);
  fireEvent.click(trigger);
  return { trigger, pop: screen.getByRole("menu") };
}

afterEach(() => {
  vi.unstubAllGlobals();
});

describe("ActionsMenu positioning", () => {
  it("opens fixed, anchored below and right-aligned to the button's rect", () => {
    vi.stubGlobal("innerWidth", 1000);
    vi.stubGlobal("innerHeight", 800);
    const { pop } = openMenu({ top: 100, bottom: 128, right: 300 });

    expect(getComputedStyle(pop).position).toBe("fixed");
    expect(pop.style.top).toBe("134px"); // bottom (128) + GAP (6)
    expect(pop.style.right).toBe("700px"); // innerWidth (1000) - rect.right (300)
    expect(pop.style.bottom).toBe("");
  });

  it("flips above the button when there is no room below it", () => {
    vi.stubGlobal("innerWidth", 1000);
    vi.stubGlobal("innerHeight", 400);
    const { pop } = openMenu({ top: 380, bottom: 408, right: 300 });

    expect(getComputedStyle(pop).position).toBe("fixed");
    expect(pop.style.bottom).toBe("26px"); // innerHeight (400) - rect.top (380) + GAP (6)
    expect(pop.style.top).toBe("");
  });

  it("closes on a scroll anywhere in the document (capture, not just window)", () => {
    const { pop } = openMenu({ top: 100, bottom: 128, right: 300 });
    expect(pop).toBeInTheDocument();

    const scrollable = document.createElement("div");
    document.body.appendChild(scrollable);
    fireEvent.scroll(scrollable);

    expect(screen.queryByRole("menu")).not.toBeInTheDocument();
  });

  it("closes on window resize", () => {
    openMenu({ top: 100, bottom: 128, right: 300 });
    fireEvent(window, new Event("resize"));
    expect(screen.queryByRole("menu")).not.toBeInTheDocument();
  });

  it("still closes on outside click", () => {
    const { trigger } = openMenu({ top: 100, bottom: 128, right: 300 });
    void trigger;
    fireEvent.pointerDown(document.body);
    expect(screen.queryByRole("menu")).not.toBeInTheDocument();
  });

  it("still closes on Escape and returns focus to the trigger", () => {
    const { trigger } = openMenu({ top: 100, bottom: 128, right: 300 });
    fireEvent.keyDown(document, { key: "Escape" });
    expect(screen.queryByRole("menu")).not.toBeInTheDocument();
    expect(document.activeElement).toBe(trigger);
  });

  it("renders the popover into document.body, outside any ancestor .card (#1817)", () => {
    const { container } = render(
      <div className="card">
        <ActionsMenu items={items} />
      </div>,
    );
    const card = container.querySelector(".card") as HTMLElement;
    const trigger = screen.getByRole("button", { name: "Actions" });
    stubRect(trigger, { top: 100, bottom: 128, right: 300 });
    fireEvent.click(trigger);

    const pop = screen.getByRole("menu");
    expect(pop.parentElement).toBe(document.body);
    expect(card.contains(pop)).toBe(false);
  });

  it("does not dismiss on pointerdown inside the portaled popover before click fires", () => {
    const onClick = vi.fn();
    render(
      <div className="card">
        <ActionsMenu items={[{ key: "go", label: "Go", onClick }]} />
      </div>,
    );
    const trigger = screen.getByRole("button", { name: "Actions" });
    stubRect(trigger, { top: 0, bottom: 20, right: 100 });
    fireEvent.click(trigger);

    const item = screen.getByRole("menuitem", { name: "Go" });
    fireEvent.pointerDown(item);
    expect(screen.getByRole("menu")).toBeInTheDocument();
    fireEvent.click(item);
    expect(onClick).toHaveBeenCalledTimes(1);
    expect(screen.queryByRole("menu")).not.toBeInTheDocument();
  });

  it("still renders every item and fires its onClick", () => {
    const onClick = vi.fn();
    render(
      <ActionsMenu
        items={[{ key: "go", label: "Go", onClick }]}
      />,
    );
    const trigger = screen.getByRole("button", { name: "Actions" });
    stubRect(trigger, { top: 0, bottom: 20, right: 100 });
    fireEvent.click(trigger);
    fireEvent.click(screen.getByRole("menuitem", { name: "Go" }));
    expect(onClick).toHaveBeenCalledTimes(1);
    expect(screen.queryByRole("menu")).not.toBeInTheDocument();
  });
});

describe("ActionsMenu keyboard and focus", () => {
  it("focuses the first enabled menu item on open (skipping disabled items and separators)", () => {
    const menuEntries: ActionsMenuEntry[] = [
      { key: "disabled", label: "Disabled first", onClick: vi.fn(), disabled: true },
      { key: "sep", separator: true },
      { key: "first", label: "First enabled", onClick: vi.fn() },
      { key: "second", label: "Second enabled", onClick: vi.fn() },
    ];
    render(<ActionsMenu items={menuEntries} />);
    const trigger = screen.getByRole("button", { name: "Actions" });
    stubRect(trigger, { top: 100, bottom: 128, right: 300 });

    fireEvent.click(trigger);

    expect(screen.getByRole("menuitem", { name: "First enabled" })).toHaveFocus();
  });

  it("moves focus with ArrowDown, ArrowUp, Home and End, skipping disabled items and wrapping", () => {
    const menuEntries: ActionsMenuEntry[] = [
      { key: "one", label: "One", onClick: vi.fn() },
      { key: "mid-disabled", label: "Disabled", onClick: vi.fn(), disabled: true },
      { key: "sep", separator: true },
      { key: "two", label: "Two", onClick: vi.fn() },
      { key: "three", label: "Three", onClick: vi.fn() },
    ];
    render(<ActionsMenu items={menuEntries} />);
    const trigger = screen.getByRole("button", { name: "Actions" });
    stubRect(trigger, { top: 100, bottom: 128, right: 300 });
    fireEvent.click(trigger);

    const pop = screen.getByRole("menu");
    const one = screen.getByRole("menuitem", { name: "One" });
    const two = screen.getByRole("menuitem", { name: "Two" });
    const three = screen.getByRole("menuitem", { name: "Three" });

    expect(one).toHaveFocus();
    fireEvent.keyDown(pop, { key: "ArrowDown" });
    expect(two).toHaveFocus();
    fireEvent.keyDown(pop, { key: "ArrowDown" });
    expect(three).toHaveFocus();
    fireEvent.keyDown(pop, { key: "ArrowDown" });
    expect(one).toHaveFocus();
    fireEvent.keyDown(pop, { key: "ArrowUp" });
    expect(three).toHaveFocus();
    fireEvent.keyDown(pop, { key: "Home" });
    expect(one).toHaveFocus();
    fireEvent.keyDown(pop, { key: "End" });
    expect(three).toHaveFocus();
  });

  it("closes on Escape and returns focus to the trigger", () => {
    const { trigger } = openMenu({ top: 100, bottom: 128, right: 300 });
    expect(screen.getByRole("menuitem", { name: "First" })).toHaveFocus();

    fireEvent.keyDown(document, { key: "Escape" });

    expect(screen.queryByRole("menu")).not.toBeInTheDocument();
    expect(trigger).toHaveFocus();
  });

  it("closes on Tab and Shift-Tab and returns focus to the trigger", () => {
    const { trigger, pop } = openMenu({ top: 100, bottom: 128, right: 300 });
    const tab = new KeyboardEvent("keydown", { key: "Tab", bubbles: true, cancelable: true });
    fireEvent(pop, tab);
    expect(tab.defaultPrevented).toBe(true);
    expect(screen.queryByRole("menu")).not.toBeInTheDocument();
    expect(trigger).toHaveFocus();

    fireEvent.click(trigger);
    const shiftTab = new KeyboardEvent("keydown", {
      key: "Tab",
      shiftKey: true,
      bubbles: true,
      cancelable: true,
    });
    fireEvent(screen.getByRole("menu"), shiftTab);
    expect(shiftTab.defaultPrevented).toBe(true);
    expect(screen.queryByRole("menu")).not.toBeInTheDocument();
    expect(trigger).toHaveFocus();
  });

  it("runs the item action, closes the menu and returns focus to the trigger on selection", () => {
    const onClick = vi.fn();
    render(<ActionsMenu items={[{ key: "run", label: "Run now", onClick }]} />);
    const trigger = screen.getByRole("button", { name: "Actions" });
    stubRect(trigger, { top: 100, bottom: 128, right: 300 });
    fireEvent.click(trigger);

    fireEvent.click(screen.getByRole("menuitem", { name: "Run now" }));

    expect(onClick).toHaveBeenCalledTimes(1);
    expect(screen.queryByRole("menu")).not.toBeInTheDocument();
    expect(trigger).toHaveFocus();
  });

  it("returns focus to the trigger on an outside click over non-focusable space, without stealing focus from another control", () => {
    render(
      <div>
        <div data-testid="blank">Empty</div>
        <button type="button">
          <span>Other control</span>
        </button>
        <ActionsMenu items={items} />
      </div>,
    );
    const trigger = screen.getByRole("button", { name: "Actions" });
    const other = screen.getByRole("button", { name: "Other control" });
    stubRect(trigger, { top: 100, bottom: 128, right: 300 });

    // Non-focusable outside click returns focus to trigger.
    fireEvent.click(trigger);
    fireEvent.pointerDown(screen.getByTestId("blank"));
    expect(screen.queryByRole("menu")).not.toBeInTheDocument();
    expect(trigger).toHaveFocus();

    // Outside click on another focusable control (or its child) does not steal focus back.
    fireEvent.click(trigger);
    other.focus();
    fireEvent.pointerDown(screen.getByText("Other control"));
    expect(screen.queryByRole("menu")).not.toBeInTheDocument();
    expect(other).toHaveFocus();
  });

  it("passes preventScroll: true on every focus move so it never triggers scroll-close", () => {
    const focusSpy = vi.spyOn(HTMLElement.prototype, "focus");
    try {
      const { pop } = openMenu({ top: 100, bottom: 128, right: 300 });
      fireEvent.keyDown(pop, { key: "ArrowDown" });
      fireEvent.keyDown(pop, { key: "Tab" });

      expect(focusSpy).toHaveBeenCalledTimes(3);
      for (const call of focusSpy.mock.calls) {
        expect(call[0]).toEqual({ preventScroll: true });
      }
    } finally {
      focusSpy.mockRestore();
    }
  });
});
