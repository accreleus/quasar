/**
 * /app/device (control-api.md §Device sign-in). A real BrowserRouter and the
 * real API client over a stubbed fetch, so the address bar, history state, the
 * /login round trip and the error envelope are the ones the browser sees.
 */

import { useState, type ReactNode } from "react";
import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { BrowserRouter, Route, Routes, useNavigate } from "react-router-dom";
import { afterEach, describe, expect, it, vi } from "vitest";
import { AuthContext, type AuthContextValue } from "../auth/context";
import { RequireAuth } from "../auth/RequireAuth";
import { ThemeProvider } from "../settings/ThemeContext";
import { codeFromHash, normaliseUserCode } from "./auth/userCode";
import { DevicePage } from "./DevicePage";
import { LoginPage } from "./LoginPage";

const INFO = {
  user_code: "BCDF-GHJK",
  account_username: "ada",
  stated_device_name: "Living-room TV",
  stated_platform: "tvos",
  stated_client_version: null,
  requested_ip: "203.0.113.7",
  requested_at: "2026-11-29T09:14:03Z",
  expires_at: "2026-11-29T09:24:03Z",
};

const ok = () => new Response(JSON.stringify({ device_sign_in: INFO }), { status: 200 });
const noContent = () => new Response(null, { status: 204 });
const fail = (status: number, code: string, headers?: Record<string, string>) =>
  new Response(JSON.stringify({ error: { code, message: `server says ${code}` } }), { status, headers });

function stubFetch(...answers: Array<() => Response>) {
  const fetch = vi.fn(async (_url: string, _init?: RequestInit) => (answers.shift() ?? ok)());
  vi.stubGlobal("fetch", fetch);
  return fetch;
}
const calls = (fetch: ReturnType<typeof stubFetch>) =>
  fetch.mock.calls.map(([url, init]) => [url, JSON.parse(String(init?.body))]);

const loggedOut = vi.fn();

function Auth({ signedIn, children }: { signedIn: boolean; children: ReactNode }) {
  const [status, setStatus] = useState<AuthContextValue["status"]>(signedIn ? "authenticated" : "unauthenticated");
  const value: AuthContextValue = {
    status,
    user: null,
    token: status === "authenticated" ? "tok" : null,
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

function open(url: string, signedIn = true, extra?: ReactNode) {
  window.history.replaceState(null, "", url);
  render(
    <ThemeProvider>
      <Auth signedIn={signedIn}>
        <BrowserRouter>
          {extra}
          <Routes>
            <Route path="/login" element={<LoginPage />} />
            <Route element={<RequireAuth />}>
              <Route path="/app/device" element={<DevicePage />} />
            </Route>
          </Routes>
        </BrowserRouter>
      </Auth>
    </ThemeProvider>,
  );
}

const button = (name: string) => screen.getByRole("button", { name });
const typeCode = (value: string) => {
  fireEvent.change(screen.getByLabelText("Code from your device"), { target: { value } });
  fireEvent.click(button("Continue"));
};
function signIn() {
  fireEvent.change(screen.getByLabelText("Email"), { target: { value: "ada@example.com" } });
  fireEvent.change(screen.getByLabelText("Password"), { target: { value: "password-123" } });
  fireEvent.click(button("Sign in"));
}

afterEach(() => vi.unstubAllGlobals());

describe("user code", () => {
  it("normalises to the contract's hyphenated form", () => {
    for (const input of ["BCDF-GHJK", "bcdfghjk", " bcdf ghjk ", "b-c-d-f-g-h-j-k"]) {
      expect(normaliseUserCode(input)).toBe("BCDF-GHJK");
    }
    for (const input of ["", "BCDF-GHJ", "BCDF-GHJKL", "ABCD-FGHJ", "BCDF-GH12"]) {
      expect(normaliseUserCode(input)).toBeNull();
    }
  });

  it("reads the code from the fragment only", () => {
    expect(codeFromHash("#code=BCDF-GHJK")).toBe("BCDF-GHJK");
    expect(codeFromHash("#other=1")).toBeNull();
    expect(codeFromHash("")).toBeNull();
  });
});

describe("DevicePage", () => {
  it("takes the code from the fragment, clears the address bar and shows the device's claims", async () => {
    const fetch = stubFetch();
    open("/app/device#code=BCDF-GHJK");

    expect(await screen.findByText("Living-room TV")).toBeInTheDocument();
    expect(window.location.hash).toBe("");
    expect(window.location.search).toBe("");
    expect(calls(fetch)).toEqual([["/v1/auth/device/lookup", { user_code: "BCDF-GHJK" }]]);
    expect(screen.getByText("The device says it is (not verified)")).toBeInTheDocument();
    expect(screen.getByText("Living-room TV").tagName).toBe("BDI");
    for (const text of ["tvos", "203.0.113.7", "ada", "BCDF-GHJK"]) {
      expect(screen.getByText(text)).toBeInTheDocument();
    }
  });

  it("does not look the code up again when the tab comes back", async () => {
    const fetch = stubFetch();
    open("/app/device#code=BCDF-GHJK");
    await screen.findByText("Living-room TV");

    const hidden = vi.spyOn(document, "hidden", "get").mockReturnValue(true);
    fireEvent(document, new Event("visibilitychange"));
    hidden.mockReturnValue(false);
    fireEvent(document, new Event("visibilitychange"));

    expect(fetch).toHaveBeenCalledTimes(1);
    hidden.mockRestore();
  });

  it("normalises a typed code and sends nothing for an impossible one", async () => {
    const fetch = stubFetch();
    open("/app/device");

    typeCode("aeio-1234");
    expect(screen.getByRole("alert")).toHaveTextContent("Enter the 8-letter code");
    expect(fetch).not.toHaveBeenCalled();

    typeCode("bcdfghjk");
    expect(await screen.findByText("Living-room TV")).toBeInTheDocument();
    expect(calls(fetch)).toEqual([["/v1/auth/device/lookup", { user_code: "BCDF-GHJK" }]]);
  });

  it("offers the form, with the reason, for a bad code in the link", () => {
    const fetch = stubFetch();
    open("/app/device#code=nonsense");

    expect(screen.getByLabelText("Code from your device")).toHaveValue("nonsense");
    expect(screen.getByRole("alert")).toHaveTextContent("Enter the 8-letter code");
    expect(fetch).not.toHaveBeenCalled();
  });

  it.each([
    ["Approve", "approve", /Device approved\. You can return to your device/],
    ["Deny", "deny", /Sign-in denied/],
  ])("%s calls the endpoint and says what happened", async (label, route, outcome) => {
    const fetch = stubFetch(ok, noContent);
    open("/app/device#code=BCDF-GHJK");
    await screen.findByText("Living-room TV");

    fireEvent.click(button(label));

    expect(await screen.findByText(outcome)).toBeInTheDocument();
    expect(window.history.state.usr).toBeNull();
    expect(calls(fetch)[1]).toEqual([`/v1/auth/device/${route}`, { user_code: "BCDF-GHJK" }]);
    expect(fetch.mock.calls[1][1]?.headers).toMatchObject({ Authorization: "Bearer tok" });
  });

  it("says an unknown or expired code is not waiting, and takes another", async () => {
    const fetch = stubFetch(() => fail(404, "not_found"));
    open("/app/device#code=BCDF-GHJK");

    expect(await screen.findByText(/not waiting for approval/)).toBeInTheDocument();
    expect(window.history.state.usr).toBeNull();
    typeCode("BCDF-GHJK");
    expect(await screen.findByText("Living-room TV")).toBeInTheDocument();
    expect(fetch).toHaveBeenCalledTimes(2);
  });

  it("says the code is no longer waiting when it expires before the decision", async () => {
    stubFetch(ok, () => fail(404, "not_found"));
    open("/app/device#code=BCDF-GHJK");
    await screen.findByText("Living-room TV");

    fireEvent.click(button("Approve"));

    expect(await screen.findByText(/not waiting for approval/)).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Approve" })).not.toBeInTheDocument();
  });

  it.each([
    ["45", "Try again in 45 seconds."],
    ["540", "Try again in 9 minutes."],
  ])("shows when to retry after a rate limit of %s s", async (seconds, text) => {
    stubFetch(() => fail(429, "rate_limited", { "Retry-After": seconds }));
    open("/app/device#code=BCDF-GHJK");

    expect(await screen.findByRole("alert")).toHaveTextContent(text);
  });

  it.each([
    [() => fail(500, "internal"), "server says internal"],
    [
      () => {
        throw new TypeError("offline");
      },
      "Could not reach the server",
    ],
  ])("offers a retry after a failed look-up", async (answer, text) => {
    stubFetch(answer);
    open("/app/device#code=BCDF-GHJK");

    expect(await screen.findByRole("alert")).toHaveTextContent(text);
    fireEvent.click(button("Try again"));
    expect(await screen.findByText("Living-room TV")).toBeInTheDocument();
  });

  it("keeps the card when a decision fails, so it can be retried", async () => {
    stubFetch(ok, () => fail(429, "rate_limited", { "Retry-After": "30" }), noContent);
    open("/app/device#code=BCDF-GHJK");
    await screen.findByText("Living-room TV");

    fireEvent.click(button("Approve"));
    expect(await screen.findByRole("alert")).toHaveTextContent("Try again in 30 seconds.");

    fireEvent.click(button("Approve"));
    expect(await screen.findByText(/Device approved/)).toBeInTheDocument();
  });

  it("sends a signed-out visitor through sign-in and back with the code", async () => {
    const fetch = stubFetch();
    open("/app/device#code=BCDF-GHJK", false);

    expect(window.location.pathname).toBe("/login");
    expect(fetch).not.toHaveBeenCalled();
    signIn();

    expect(await screen.findByText("Living-room TV")).toBeInTheDocument();
    expect(window.location.pathname).toBe("/app/device");
    await waitFor(() => expect(window.location.hash).toBe(""));
    // The sign-in page redirects twice; the code is still looked up once.
    expect(fetch).toHaveBeenCalledTimes(1);
  });

  it.each(["look-up", "approve"])("asks for a fresh sign-in on %s and keeps the code", async (step) => {
    const reauth = () => fail(403, "reauthentication_required");
    const fetch = stubFetch(...(step === "approve" ? [ok, reauth] : [reauth]));
    open("/app/device#code=BCDF-GHJK");
    if (step === "approve") {
      await screen.findByText("Living-room TV");
      fireEvent.click(button("Approve"));
    }

    fireEvent.click(await screen.findByRole("button", { name: "Sign in again" }));
    expect(loggedOut).toHaveBeenLastCalledWith({ hereOnly: true }); // a stream in another tab goes on
    await waitFor(() => expect(window.location.pathname).toBe("/login"));
    signIn();

    expect(await screen.findByText("Living-room TV")).toBeInTheDocument();
    expect(calls(fetch).at(-1)).toEqual(["/v1/auth/device/lookup", { user_code: "BCDF-GHJK" }]);
  });

  it("clears history state synchronously on commit before the outcome is observed in the DOM", async () => {
    stubFetch(ok, noContent);
    open("/app/device#code=BCDF-GHJK");
    await screen.findByText("Living-room TV");

    let usrAtCommit: unknown = "unobserved";
    const observer = new MutationObserver(() => {
      if (document.body.textContent?.includes("Device approved")) {
        usrAtCommit = window.history.state?.usr;
        observer.disconnect();
      }
    });
    observer.observe(document.body, { childList: true, subtree: true, characterData: true });

    try {
      fireEvent.click(button("Approve"));
      expect(await screen.findByText(/Device approved/)).toBeInTheDocument();
    } finally {
      observer.disconnect();
    }
    expect(usrAtCommit).toBeNull();
  });

  it("keeps history clear when a late hash redirect arrives after the code is spent", async () => {
    let redirect: (() => void) | undefined;
    function RedirectTrigger() {
      const nav = useNavigate();
      redirect = () => {
        void nav("/app/device#code=BCDF-GHJK", { replace: true });
      };
      return null;
    }

    stubFetch(ok, noContent);
    open("/app/device#code=BCDF-GHJK", true, <RedirectTrigger />);
    await screen.findByText("Living-room TV");

    fireEvent.click(button("Approve"));
    expect(await screen.findByText(/Device approved/)).toBeInTheDocument();
    expect(window.history.state.usr).toBeNull();

    // A duplicate/late redirect brings the same #code fragment back while the
    // spent outcome view is mounted.
    act(() => {
      redirect?.();
    });

    await waitFor(() => expect(window.location.hash).toBe(""));
    expect(window.history.state.usr).toBeNull();
    expect(screen.getByText(/Device approved/)).toBeInTheDocument();
  });
});
