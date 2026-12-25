/**
 * "Sign in a phone or tablet" (control-api.md §Reverse QR sign-in): the screen
 * side, over a stubbed fetch that plays the control plane's states. The QR
 * drawing is stubbed to print the URL it was given.
 */

import { StrictMode, useState, type ReactNode } from "react";
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { BrowserRouter, Route, Routes } from "react-router-dom";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { DevicePairing } from "../api/auth";
import { AuthContext, type AuthContextValue } from "../auth/context";
import { RequireAuth } from "../auth/RequireAuth";
import { ThemeProvider } from "../settings/ThemeContext";
import { LoginPage } from "./LoginPage";
import { PairDevicePage } from "./PairDevicePage";

vi.mock("./auth/QrCode", () => ({ QrCode: ({ value }: { value: string }) => <output data-testid="qr">{value}</output> }));

const URL1 = "https://quasar.example.com/app/device-pair#pair=one";
const qr = (url: string) => ({ url, expires_at: "2026-11-29T09:15:03Z" });
const PENDING: DevicePairing = {
  id: "p1",
  state: "pending",
  account_username: "ada",
  expires_at: "2026-11-29T09:24:03Z",
  interval: 2,
  device: null,
  match_attempts_left: 3,
  contest: null,
  issued_device_id: null,
  denied_reason: null,
};
const PHONE = {
  stated_device_name: "Ada's iPhone",
  stated_platform: "ios",
  stated_client_version: "1.4.0",
  requested_ip: "203.0.113.7",
  redeemed_at: "2026-11-29T09:14:41Z",
};
const CONTEST = {
  stated_device_name: "Other phone",
  stated_platform: "ios",
  requested_ip: "203.0.113.99",
  contested_at: "2026-11-29T09:15:00Z",
};

const json = (status: number, body: unknown, headers?: Record<string, string>) =>
  new Response(JSON.stringify(body), { status, headers });
const fail = (status: number, code: string, extra: object = {}, headers?: Record<string, string>) =>
  json(status, { error: { code, message: `server says ${code}` }, ...extra }, headers);

/** The control plane's side of one pairing. */
function server() {
  const s = {
    pairing: { ...PENDING },
    calls: [] as { method: string; path: string; token: string; body?: unknown; keepalive?: boolean }[],
    refreshes: 0,
    start: null as null | (() => Response),
    read: null as null | (() => Response),
    set(patch: Partial<DevicePairing>) {
      s.pairing = { ...s.pairing, ...patch };
    },
    of: (suffix: string) => s.calls.filter((c) => `${c.method} ${c.path}`.endsWith(suffix)),
  };
  vi.stubGlobal(
    "fetch",
    vi.fn(async (url: string, init: RequestInit = {}) => {
      const path = url.replace("/v1", "");
      const method = init.method ?? "GET";
      const token = String((init.headers as Record<string, string>)?.Authorization).replace("Bearer ", "");
      const body = init.body ? JSON.parse(String(init.body)) : undefined;
      s.calls.push({ method, path, token, body, keepalive: init.keepalive });
      if (path === "/auth/device/pairings") {
        if (s.start) return s.start();
        s.pairing = { ...PENDING };
        return json(201, { pairing: s.pairing, qr: qr(URL1) });
      }
      if (path.endsWith("/refresh")) return json(200, { qr: qr(`${URL1}-${++s.refreshes}`) });
      if (path.endsWith("/deny")) {
        s.set({ state: "denied", denied_reason: "owner" });
        return new Response(null, { status: 204 });
      }
      if (path.endsWith("/approve")) {
        if (body.match_code === "4721") {
          s.set({ state: "approved" });
          return new Response(null, { status: 204 });
        }
        const left = s.pairing.match_attempts_left - 1;
        s.set({ match_attempts_left: left, ...(left === 0 && { state: "denied", denied_reason: "match_failed" }) });
        return fail(409, "match_code_mismatch", { attempts_left: left });
      }
      if (path.startsWith("/me/devices/")) return new Response(null, { status: 204 });
      return s.read ? s.read() : json(200, { pairing: s.pairing });
    }),
  );
  return s;
}

const loggedOut = vi.fn();

function Auth({ children, token = "tok" }: { children: ReactNode; token?: string }) {
  const [status, setStatus] = useState<AuthContextValue["status"]>("authenticated");
  const value: AuthContextValue = {
    status,
    user: null,
    token: status === "authenticated" ? token : null,
    isAdmin: false,
    sessionExpired: false,
    login: async () => setStatus("authenticated"),
    claim: vi.fn(),
    logout: async (opts) => {
      loggedOut(opts);
      setStatus("unauthenticated");
    },
  };
  return <AuthContext.Provider value={value}>{children}</AuthContext.Provider>;
}

const tree = (token?: string) => (
  <StrictMode>
    <ThemeProvider>
      <Auth token={token}>
        <BrowserRouter>
          <Routes>
            <Route path="/login" element={<LoginPage />} />
            <Route element={<RequireAuth />}>
              <Route path="/app/account/devices/pair" element={<PairDevicePage />} />
            </Route>
          </Routes>
        </BrowserRouter>
      </Auth>
    </ThemeProvider>
  </StrictMode>
);

const wait = (ms = 0) => act(() => vi.advanceTimersByTimeAsync(ms));
/** One screen poll. */
const poll = () => wait(2_000);

async function open() {
  window.history.replaceState(null, "", "/app/account/devices/pair");
  const view = render(tree());
  await wait(10);
  return view;
}
async function click(name: string) {
  fireEvent.click(screen.getByRole("button", { name }));
  await wait(10);
}
async function redeem(s: ReturnType<typeof server>) {
  s.set({ state: "redeemed", device: PHONE });
  await poll();
}
async function approve(code: string) {
  fireEvent.change(screen.getByLabelText("4-digit code shown on your phone"), { target: { value: code } });
  await click("Approve");
}
const page = () => document.body.textContent;

beforeEach(() => vi.useFakeTimers());
afterEach(async () => {
  // Unmount here, so a screen's leave-cancel cannot fire into the next test.
  cleanup();
  await vi.runOnlyPendingTimersAsync();
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

describe("PairDevicePage", () => {
  it("starts one pairing and shows its code, which goes nowhere but the QR", async () => {
    const s = server();
    await open();

    expect(s.of("POST /auth/device/pairings")).toHaveLength(1);
    expect(screen.getByTestId("qr")).toHaveTextContent(URL1);
    expect(s.of("/deny")).toHaveLength(0);
    expect(window.location.href).not.toContain("pair=");
    expect(JSON.stringify([window.history.state, { ...localStorage }, { ...sessionStorage }])).not.toContain("pair=");
  });

  it("replaces the code before each one dies, and stops once a phone scans it", async () => {
    const s = server();
    await open();

    await wait(49_000);
    expect(s.of("/refresh")).toHaveLength(0);
    await wait(2_000);
    expect(screen.getByTestId("qr")).toHaveTextContent(`${URL1}-1`);
    await wait(50_000);
    expect(screen.getByTestId("qr")).toHaveTextContent(`${URL1}-2`);

    await redeem(s);
    expect(screen.queryByTestId("qr")).not.toBeInTheDocument();
    await wait(120_000);
    expect(s.of("/refresh")).toHaveLength(2);
  });

  it("shows the phone's claims and approves with the code it shows", async () => {
    const s = server();
    await open();
    await redeem(s);

    expect(page()).toContain("Ada's iPhone wants to sign in to ada");
    expect(screen.getByText("The device says it is (not verified)")).toBeInTheDocument();
    for (const text of ["ios", "1.4.0", "203.0.113.7"]) expect(screen.getByText(text)).toBeInTheDocument();
    expect(screen.getByText("ios").tagName).toBe("BDI");

    await approve("47");
    expect(page()).toContain("Type the 4 digits");
    expect(s.of("/approve")).toHaveLength(0);

    await approve("4721");
    expect(s.of("/approve")[0].body).toEqual({ match_code: "4721" });
    expect(page()).toContain("Waiting for the phone");

    s.set({ state: "issued", issued_device_id: "dev-9" });
    await poll();
    expect(page()).toContain("The phone is signed in.");
    expect(page()).not.toContain("Another device scanned");

    await click("Revoke access");
    expect(s.of("DELETE /me/devices/dev-9")).toHaveLength(1);
    expect(page()).toContain("Access revoked");
  });

  it("uses the starting token for every call on the pairing", async () => {
    const s = server();
    const view = await open();
    view.rerender(tree("another-tabs-token"));
    await wait(51_000);
    await redeem(s);
    await approve("4721");

    expect(new Set(s.calls.map((c) => c.token))).toEqual(new Set(["tok"]));
  });

  it("counts wrong codes down and ends on the third", async () => {
    const s = server();
    await open();
    await redeem(s);

    await approve("0000");
    expect(page()).toContain("That code does not match the phone. 2 tries left.");
    expect(screen.getByLabelText("4-digit code shown on your phone")).toHaveValue("");
    await approve("1111");
    expect(page()).toContain("1 try left.");
    await approve("2222");
    expect(page()).toContain("The code was wrong three times");
    expect(s.of("/approve")).toHaveLength(3);
  });

  it("says why a second scan ended it, stops polling, and starts again", async () => {
    const s = server();
    await open();
    await redeem(s);

    s.set({ state: "denied", denied_reason: "contested", contest: CONTEST });
    await poll();
    expect(page()).toContain("A second device scanned the code, so nothing was signed in.");
    expect(page()).toContain("Other phone (not verified), from 203.0.113.99");

    const reads = s.of("GET /auth/device/pairings/p1").length;
    await wait(20_000);
    expect(s.of("GET /auth/device/pairings/p1")).toHaveLength(reads);

    await click("Start again");
    expect(s.of("POST /auth/device/pairings")).toHaveLength(2);
    expect(screen.getByTestId("qr")).toHaveTextContent(URL1);
  });

  it("warns of a second scan after the token went out and offers Revoke", async () => {
    const s = server();
    await open();
    s.set({ state: "issued", issued_device_id: "dev-9", device: PHONE });
    await poll();
    expect(page()).not.toContain("Another device scanned");

    s.set({ contest: CONTEST });
    await poll();
    expect(page()).toContain("Another device scanned the code after you signed in the phone");
    expect(screen.getByRole("button", { name: "Revoke access" })).toBeInTheDocument();
  });

  it.each([
    ["pending", "Cancel", "Sign-in cancelled"],
    ["redeemed", "Deny", "Sign-in cancelled"],
    ["approved", "Cancel sign-in", "Sign-in cancelled"],
  ])("denies from %s", async (state, button, text) => {
    const s = server();
    await open();
    await redeem(s);
    s.set({ state: state as DevicePairing["state"] });
    await poll();

    await click(button);
    expect(s.of("POST /auth/device/pairings/p1/deny")).toHaveLength(1);
    expect(page()).toContain(text);
  });

  it.each([
    ["expired", () => json(200, { pairing: { ...PENDING, state: "expired" } }), "This pairing expired"],
    ["not found", () => fail(404, "not_found"), "no longer available. It may have expired"],
    ["unreachable", () => fail(500, "internal"), "server says internal"],
  ])("says so when a poll finds it %s", async (_name, read, text) => {
    const s = server();
    await open();
    s.read = read;
    await poll();

    expect(page()).toContain(text);
  });

  it.each([
    [() => fail(409, "conflict"), "needs this server's public address to use https"],
    [() => fail(429, "rate_limited", {}, { "Retry-After": "40" }), "Too many attempts. Try again in 40 seconds."],
    [() => fail(500, "internal"), "server says internal"],
  ])("explains a refused start and can try again", async (answer, text) => {
    const s = server();
    s.start = answer;
    await open();
    expect(page()).toContain(text);

    s.start = null;
    await click("Try again");
    expect(screen.getByTestId("qr")).toHaveTextContent(URL1);
  });

  it("asks for a fresh sign-in and comes back to a new code", async () => {
    const s = server();
    s.start = () => fail(403, "reauthentication_required");
    await open();

    await click("Sign in again");
    expect(loggedOut).toHaveBeenLastCalledWith({ hereOnly: true }); // a stream in another tab goes on
    expect(window.location.pathname).toBe("/login");
    s.start = null;
    fireEvent.change(screen.getByLabelText("Email"), { target: { value: "ada@example.com" } });
    fireEvent.change(screen.getByLabelText("Password"), { target: { value: "password-123" } });
    await click("Sign in");

    expect(window.location.pathname).toBe("/app/account/devices/pair");
    expect(screen.getByTestId("qr")).toHaveTextContent(URL1);
    expect(s.of("POST /auth/device/pairings")).toHaveLength(2);
  });

  const pageEvent = (type: "pagehide" | "pageshow") =>
    act(async () => {
      window.dispatchEvent(Object.assign(new Event(type), { persisted: true }));
    });

  it.each([
    ["pending", 1],
    ["redeemed", 1],
    ["approved", 0],
    ["issued", 0],
  ])("on pagehide of a %s pairing sends %i cancel", async (state, cancels) => {
    const s = server();
    await open();
    s.set({ state: state as DevicePairing["state"], device: PHONE });
    await poll();

    await pageEvent("pagehide");
    await wait(10);

    expect(s.of("/deny")).toHaveLength(cancels);
    for (const call of s.of("/deny")) expect(call).toMatchObject({ token: "tok", keepalive: true });
  });

  it("restored from the back/forward cache, shows the pairing as cancelled", async () => {
    const s = server();
    await open();

    await pageEvent("pagehide");
    // Already in the DOM the browser keeps, before any request answers.
    expect(page()).toContain("cancelled when you left the page");
    expect(screen.queryByTestId("qr")).not.toBeInTheDocument();
    const reads = s.of("GET /auth/device/pairings/p1").length;
    await pageEvent("pageshow");
    await wait(120_000);
    expect(s.of("/refresh")).toHaveLength(0);
    expect(s.of("GET /auth/device/pairings/p1")).toHaveLength(reads);

    await click("Start again");
    expect(screen.getByTestId("qr")).toHaveTextContent(URL1);
  });

  it("cancels on beforeunload without asking the user, and once with the pagehide after it", async () => {
    const s = server();
    await open();
    const leaving = new Event("beforeunload", { cancelable: true });

    await act(async () => {
      window.dispatchEvent(leaving);
    });
    await pageEvent("pagehide");
    await wait(10);

    expect(leaving.defaultPrevented).toBe(false);
    expect(s.of("/deny")).toHaveLength(1);
  });

  it("does not cancel when the tab is only hidden", async () => {
    const s = server();
    await open();
    const hidden = vi.spyOn(document, "hidden", "get").mockReturnValue(true);
    Object.defineProperty(document, "visibilityState", { configurable: true, get: () => "hidden" });
    await act(async () => {
      document.dispatchEvent(new Event("visibilitychange"));
      window.dispatchEvent(new Event("blur"));
    });
    await wait(30_000);

    expect(s.of("/deny")).toHaveLength(0);
    expect(screen.getByTestId("qr")).toBeInTheDocument();
    hidden.mockRestore();
    delete (document as { visibilityState?: string }).visibilityState;
  });

  it.each(["pagehide first", "unmount first"])("cancels once when both fire, %s", async (order) => {
    const s = server();
    const view = await open();

    if (order === "pagehide first") {
      await pageEvent("pagehide");
      view.unmount();
    } else {
      view.unmount();
      await wait(10);
      await pageEvent("pagehide");
    }
    await wait(10);

    expect(s.of("/deny")).toHaveLength(1);
  });

  it("leaves an approval alone when the page goes before the answer", async () => {
    const s = server();
    await open();
    await redeem(s);
    fireEvent.change(screen.getByLabelText("4-digit code shown on your phone"), { target: { value: "4721" } });
    fireEvent.click(screen.getByRole("button", { name: "Approve" }));

    await pageEvent("pagehide");
    await wait(10);

    expect(s.of("/deny")).toHaveLength(0);
  });

  it("still cancels after a wrong code", async () => {
    const s = server();
    await open();
    await redeem(s);
    await approve("0000");

    await pageEvent("pagehide");
    await wait(10);

    expect(s.of("/deny")).toHaveLength(1);
  });

  it.each([
    ["pending", 1],
    ["redeemed", 1],
    ["approved", 0],
  ])("on leaving a %s pairing sends %i cancel", async (state, cancels) => {
    const s = server();
    const view = await open();
    s.set({ state: state as DevicePairing["state"], device: PHONE });
    await poll();

    view.unmount();
    await wait(10);
    expect(s.of("/deny")).toHaveLength(cancels);
  });
});
