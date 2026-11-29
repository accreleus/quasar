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

    await act(() => import("../main"));

    expect(await screen.findByText(/Open Photon on this phone/)).toBeInTheDocument();
    expect(window.location.hash).toBe("");
    expect(window.location.pathname).toBe("/app/device-pair");
    expect(fetch).not.toHaveBeenCalled();
    expect(beacon).not.toHaveBeenCalled();
    expect(document.documentElement.outerHTML).not.toContain(SECRET);
    expect(JSON.stringify([window.history.state, { ...localStorage }, { ...sessionStorage }])).not.toContain(SECRET);
    localStorage.clear();
  });
});
