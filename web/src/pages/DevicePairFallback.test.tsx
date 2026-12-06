/**
 * /app/device-pair, booted through the real main.tsx: what a phone's camera
 * opens must not send, store or show the pairing secret.
 */

import { act, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { takePairFallback } from "../pairFallback";

const SECRET = "s3cretPairingValueThatMustStayInTheFragment0";

afterEach(() => vi.unstubAllGlobals());

describe("the pairing fallback page", () => {
  it("applies to that path only", () => {
    window.history.replaceState(null, "", "/app/device#code=BCDF-GHJK");
    expect(takePairFallback()).toBe(false);
    expect(window.location.hash).toBe("#code=BCDF-GHJK");
  });

  it("drops the fragment and makes no request, signed in or not", async () => {
    const fetch = vi.fn();
    const beacon = vi.fn();
    vi.stubGlobal("fetch", fetch);
    vi.stubGlobal("navigator", { ...navigator, sendBeacon: beacon });
    localStorage.setItem("quasar.auth.token", "tok");
    localStorage.setItem("quasar.auth.expires_at", new Date(Date.now() + 3_600_000).toISOString());
    localStorage.setItem("quasar.auth.user", "{}");
    window.history.replaceState(null, "", `/app/device-pair#pair=${SECRET}`);
    document.body.innerHTML = '<div id="root"></div>';

    const listen = vi.spyOn(window, "addEventListener");

    await act(() => import("../main"));
    // Registered at start, or Firefox drops the pairing screen's cancel (#1727).
    expect(listen.mock.calls.map(([type]) => type)).toContain("pagehide");
    listen.mockRestore();

    expect(await screen.findByText(/Open Photon on this phone/)).toBeInTheDocument();
    const link = screen.getByRole("link", { name: "Get Photon" });
    expect(link).toHaveAttribute("href", "https://github.com/accreleus/photon/releases");
    expect(link).toHaveAttribute("target", "_blank");
    expect(link).toHaveAttribute("rel", "noopener noreferrer");
    expect(window.location.hash).toBe("");
    expect(window.location.pathname).toBe("/app/device-pair");
    expect(fetch).not.toHaveBeenCalled();
    expect(beacon).not.toHaveBeenCalled();
    expect(document.documentElement.outerHTML).not.toContain(SECRET);
    expect(JSON.stringify([window.history.state, { ...localStorage }, { ...sessionStorage }])).not.toContain(SECRET);
    localStorage.clear();
  });
});
