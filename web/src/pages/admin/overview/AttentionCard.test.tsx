/**
 * AttentionCard long-message wrapping contract (#1821).
 *
 * A host failing several readiness checks produces a long `.alert-detail`
 * string (often carrying unbroken paths or digests). The row must wrap inside
 * the card rather than holding one line and widening the `.split` track.
 */
import { describe, expect, it } from "vitest";
import { render } from "@testing-library/react";
import { MemoryRouter } from "react-router-dom";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import type { Alert } from "../../../lib/fleet/deriveAlerts";
import { AttentionCard } from "./AttentionCard";

const adminCss = readFileSync(resolve(__dirname, "../../../styles/admin.css"), "utf8");
const primitivesCss = readFileSync(resolve(__dirname, "../../../styles/primitives.css"), "utf8");

function cssRule(css: string, sel: string): string {
  const m = new RegExp(`^${sel.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")}\\s*\\{`, "m").exec(css);
  expect(m, `missing rule ${sel}`).not.toBeNull();
  const i = m!.index;
  return css.slice(i, css.indexOf("}", i));
}

const UNBROKEN_120 = "a".repeat(120);
const LONG_READINESS_BODY = [
  "Vulkan device probe failed on /dev/dri/renderD128: VK_ERROR_INITIALIZATION_FAILED while opening video encode queue",
  "H.264 and HEVC hardware encoder pipeline timed out after 15 seconds waiting for surface allocation",
  `Image digest check failed for ${UNBROKEN_120}`,
].join(" · ");

describe("AttentionCard wrapping (#1821)", () => {
  it("renders a long multi-check readiness message with a 120-character unbroken token inside .alert-body > .alert-detail", () => {
    const alerts: Alert[] = [
      {
        id: "host:h1:readiness",
        severity: "critical",
        title: "quasar-node-1 failed 3 readiness checks",
        body: LONG_READINESS_BODY,
        since: null,
        age: "6m",
        cta: "Open host",
        to: "/admin/fleet/hosts/h1",
      },
    ];

    const { container } = render(
      <MemoryRouter>
        <AttentionCard alerts={alerts} loading={false} error={null} />
      </MemoryRouter>,
    );

    const detail = container.querySelector(".alert-row .alert-body .alert-detail");
    expect(detail).not.toBeNull();
    expect(detail?.textContent).toBe(LONG_READINESS_BODY);
    expect(detail?.textContent).toContain(UNBROKEN_120);
  });

  it("wraps .alert-detail and breaks long unbroken tokens instead of keeping one nowrap line", () => {
    const body = cssRule(adminCss, ".alert-body");
    expect(body).toMatch(/min-width:\s*0/);
    expect(body).toMatch(/flex:\s*1/);

    const detail = cssRule(adminCss, ".alert-detail");
    expect(detail).not.toMatch(/white-space:\s*nowrap/);
    expect(detail).not.toMatch(/text-overflow:\s*ellipsis/);
    expect(detail).toMatch(/overflow-wrap:\s*anywhere/);

    const title = cssRule(adminCss, ".alert-title");
    expect(title).toMatch(/overflow-wrap:\s*anywhere/);

    const split = cssRule(primitivesCss, ".split");
    expect(split).toMatch(/minmax\(0,\s*1\.35fr\)\s+minmax\(0,\s*1fr\)/);
    expect(cssRule(primitivesCss, ".split > *")).toMatch(/min-width:\s*0/);
  });
});
