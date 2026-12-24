/**
 * ActionsMenu — compact kebab-button row-actions popover.
 * Mirrors the topbar `.usermenu`/`.user-pop` outside-click/Escape pattern
 * (AppShell.tsx) at table-row scale. No dedicated mockup covers a per-row
 * actions menu (admin-hosts.html uses full-width inline buttons on cards);
 * built from styleguide tokens/components as an extrapolation for the
 * table-with-expandable-rows redesign (host-observability round 2).
 *
 * The popover is `position: fixed`, anchored from the trigger button's
 * `getBoundingClientRect()` rather than `.row-menu`'s own box (like `.menu`,
 * primitives.css) — it renders inside `.table-wrap { overflow: auto }`
 * (HostsTab/StorageTab), which clips anything `absolute` past the table's
 * edge (#101) — and portaled into `document.body` so an ancestor `.card`'s
 * `backdrop-filter` cannot trap it in WebKit's fixed-position containing
 * block and stacking context (#1817). It defaults below the button and flips
 * above when a post-mount measurement of its own height would overflow the
 * viewport, and closes on any ancestor scroll (capture phase, since scroll
 * doesn't bubble) or a window resize, since a stale fixed position no longer
 * points at the button.
 */
import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import type { KeyboardEvent as ReactKeyboardEvent, ReactNode } from "react";
import { createPortal } from "react-dom";

import { IconMore } from "./icons";

export interface ActionsMenuItem {
  key: string;
  label: ReactNode;
  onClick: () => void;
  disabled?: boolean;
  variant?: "default" | "danger";
  /** Native tooltip — mainly for a disabled item's reason (e.g. "In use."). */
  title?: string;
}

/** A rule between two groups of items (the mock's `'-'` entry, §A.4): it
 *  separates the navigation items from the ones that change the host. */
export interface ActionsMenuSeparator {
  key: string;
  separator: true;
}

export type ActionsMenuEntry = ActionsMenuItem | ActionsMenuSeparator;

function isSeparator(entry: ActionsMenuEntry): entry is ActionsMenuSeparator {
  return "separator" in entry;
}

interface ActionsMenuProps {
  items: ActionsMenuEntry[];
  label?: string;
}

/** Gap between the button and the popover, in either direction. */
const GAP = 6;

const CLICK_FOCUSABLE =
  'a[href], button:not([disabled]), input:not([disabled]), select:not([disabled]), textarea:not([disabled]), summary, [tabindex]:not([disabled]), [contenteditable]:not([contenteditable="false"])';

function isFocusableTarget(target: Node | null): boolean {
  if (!target) return false;
  const el = target instanceof Element ? target : target.parentElement;
  if (!el) return false;
  if (el.closest(CLICK_FOCUSABLE)) return true;
  const label = el.closest("label");
  return Boolean(label?.control && !(label.control as HTMLInputElement).disabled);
}

export function ActionsMenu({ items, label = "Actions" }: ActionsMenuProps) {
  const [open, setOpen] = useState(false);
  const [placement, setPlacement] = useState<"below" | "above">("below");
  const [right, setRight] = useState(0);
  const [offset, setOffset] = useState(0);
  const ref = useRef<HTMLDivElement>(null);
  const btnRef = useRef<HTMLButtonElement>(null);
  const popRef = useRef<HTMLDivElement>(null);

  const enabledItems = useCallback(
    () => [
      ...(popRef.current?.querySelectorAll<HTMLButtonElement>(
        '[role="menuitem"]:not([disabled])',
      ) ?? []),
    ],
    [],
  );

  // Every focus move passes preventScroll so it never trips the capture-phase
  // scroll-close listener below.
  const closeAndFocusTrigger = useCallback(() => {
    setOpen(false);
    btnRef.current?.focus({ preventScroll: true });
  }, []);

  useEffect(() => {
    if (!open) return;
    enabledItems()[0]?.focus({ preventScroll: true });
  }, [open, enabledItems]);

  useEffect(() => {
    if (!open) return;
    function onPointerDown(e: PointerEvent) {
      const target = e.target as Node | null;
      if (target && (ref.current?.contains(target) || popRef.current?.contains(target))) return;
      setOpen(false);
      // Keep focus on the clicked control when the user clicked straight into
      // another focusable element; otherwise return it to the trigger.
      if (!isFocusableTarget(target)) {
        btnRef.current?.focus({ preventScroll: true });
      }
    }
    function onKeyDown(e: KeyboardEvent) {
      if (e.key === "Escape") {
        closeAndFocusTrigger();
      }
    }
    document.addEventListener("pointerdown", onPointerDown);
    document.addEventListener("keydown", onKeyDown);
    return () => {
      document.removeEventListener("pointerdown", onPointerDown);
      document.removeEventListener("keydown", onKeyDown);
    };
  }, [open, closeAndFocusTrigger]);

  // A fixed-position popover stops tracking the button the moment its
  // scroll container moves, so any scroll (capture: scroll doesn't bubble)
  // or resize closes it rather than leaving it floating over the wrong row.
  useEffect(() => {
    if (!open) return;
    function close() {
      setOpen(false);
    }
    document.addEventListener("scroll", close, true);
    window.addEventListener("resize", close);
    return () => {
      document.removeEventListener("scroll", close, true);
      window.removeEventListener("resize", close);
    };
  }, [open]);

  // Anchor from the button's own rect, not `.row-menu`'s, so the popover
  // reads correctly regardless of what clips its offset parent. Runs before
  // paint so the flip (measured against the popover's real height) never
  // flashes at the wrong spot.
  useLayoutEffect(() => {
    if (!open) return;
    const btn = btnRef.current;
    if (!btn) return;
    const rect = btn.getBoundingClientRect();
    const popHeight = popRef.current?.getBoundingClientRect().height ?? 0;
    const fitsBelow = rect.bottom + GAP + popHeight <= window.innerHeight;
    setRight(window.innerWidth - rect.right);
    if (fitsBelow) {
      setPlacement("below");
      setOffset(rect.bottom + GAP);
    } else {
      setPlacement("above");
      setOffset(window.innerHeight - rect.top + GAP);
    }
  }, [open]);

  const onMenuKeyDown = useCallback(
    (e: ReactKeyboardEvent<HTMLDivElement>) => {
      if (e.key === "Tab") {
        e.preventDefault();
        closeAndFocusTrigger();
        return;
      }
      const list = enabledItems();
      if (!list.length) return;
      const here = list.indexOf(document.activeElement as HTMLButtonElement);
      let next: number | null = null;
      if (e.key === "ArrowDown") next = here < 0 ? 0 : (here + 1) % list.length;
      else if (e.key === "ArrowUp") next = here <= 0 ? list.length - 1 : here - 1;
      else if (e.key === "Home") next = 0;
      else if (e.key === "End") next = list.length - 1;
      if (next === null) return;
      e.preventDefault();
      list[next]?.focus({ preventScroll: true });
    },
    [closeAndFocusTrigger, enabledItems],
  );

  return (
    <div className="row-menu" ref={ref}>
      <button
        type="button"
        ref={btnRef}
        className="row-menu-btn"
        aria-haspopup="true"
        aria-expanded={open}
        aria-label={label}
        onClick={(e) => {
          e.stopPropagation();
          setOpen((v) => !v);
        }}
      >
        <IconMore className="" />
      </button>
      {open &&
        createPortal(
          <div
            className="row-menu-pop"
            role="menu"
            aria-label={label}
            ref={popRef}
            style={placement === "below" ? { top: offset, right } : { bottom: offset, right }}
            onClick={(e) => e.stopPropagation()}
            onKeyDown={onMenuKeyDown}
          >
            {items.map((item) =>
              isSeparator(item) ? (
                <hr key={item.key} />
              ) : (
                <button
                  key={item.key}
                  type="button"
                  role="menuitem"
                  className={`row-menu-item${item.variant === "danger" ? " danger" : ""}`}
                  disabled={item.disabled}
                  title={item.title}
                  onClick={(e) => {
                    e.stopPropagation();
                    closeAndFocusTrigger();
                    item.onClick();
                  }}
                >
                  {item.label}
                </button>
              ),
            )}
          </div>,
          document.body,
        )}
    </div>
  );
}
