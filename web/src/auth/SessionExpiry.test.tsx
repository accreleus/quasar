/**
 * An expired token must not leave a signed-in page on screen (#154).
 *
 * The reported symptom was a red banner over a still-populated library, with a
 * "Try again" that could only fail again: the SPA handled a 401 in exactly one
 * place, AuthProvider's mount-time GET /v1/me, so every 401 after that was an
 * ordinary load error. This is the end-to-end shape of the fix — a 401 from any
 * request drives the provider to `unauthenticated`, which makes RequireAuth
 * navigate, which UNMOUNTS the subtree the stale data was in.
 */

import { beforeEach, describe, expect, it, vi } from "vitest";
import { act, render, screen, waitFor } from "@testing-library/react";
import { MemoryRouter, Route, Routes } from "react-router-dom";
import { AuthProvider } from "./AuthProvider";
import { RequireAuth } from "./RequireAuth";
import { useAuth } from "./context";
import { clearSession, saveSession, loadSession, type PersistedSession } from "./storage";
import { startOver } from "./pageVisibility";
import { notifyUnauthorized } from "../api/unauthorized";
import { apiFetch, ApiError } from "../api/client";

vi.mock("../api/auth", () => ({
  getMe: vi.fn(),
  login: vi.fn(),
  logout: vi.fn().mockResolvedValue(undefined),
  postDevice: vi.fn().mockResolvedValue({ device: { id: "d1", first_seen_at: "", last_seen_at: "" } }),
}));
vi.mock("./pageVisibility", () => ({ hidePage: vi.fn(), showPage: vi.fn(), startOver: vi.fn() }));
vi.mock("../webrtc/capability", () => ({
  getOrCreateDeviceKey: () => "dev-key",
  probeCapabilities: vi.fn().mockResolvedValue({ codecs: { h264: true } }),
  probeH264Decodable: vi.fn().mockResolvedValue(true),
  probeWebGpu: vi.fn().mockResolvedValue({ available: false, features: [] }),
  deviceProbeIsFresh: vi.fn(() => true),
  markDeviceProbePosted: vi.fn(),
}));

import * as authApi from "../api/auth";

const stored: PersistedSession = {
  token: "tok-1",
  expiresAt: new Date(Date.now() + 3_600_000).toISOString(),
  user: { id: "u1", email: "a@b.co", username: "ab", role: "user" },
};

/** Stands in for a page that has already loaded the user's data. */
function Library() {
  return <div>Cyberpunk 2077</div>;
}

function LoginStub() {
  const { sessionExpired } = useAuth();
  return <div>{sessionExpired ? "sign in — session expired" : "sign in"}</div>;
}

function renderApp() {
  return render(
    <AuthProvider>
      <MemoryRouter initialEntries={["/app"]}>
        <Routes>
          <Route path="/login" element={<LoginStub />} />
          <Route element={<RequireAuth />}>
            <Route path="/app" element={<Library />} />
          </Route>
        </Routes>
      </MemoryRouter>
    </AuthProvider>,
  );
}

beforeEach(() => {
  localStorage.clear();
  sessionStorage.clear();
  vi.mocked(startOver).mockClear();
  vi.mocked(authApi.getMe).mockResolvedValue({ user: stored.user } as never);
});

describe("a token rejected mid-session", () => {
  it("navigates to /login and takes the page's contents with it", async () => {
    saveSession(stored, { remember: true });
    renderApp();
    // Signed in, with data on screen.
    expect(await screen.findByText("Cyberpunk 2077")).toBeInTheDocument();

    // The token expires; the next request 401s.
    notifyUnauthorized();

    await waitFor(() => expect(screen.getByText(/sign in/)).toBeInTheDocument());
    // The security requirement: nothing the expired token fetched is still shown.
    expect(screen.queryByText("Cyberpunk 2077")).toBeNull();
  });

  it("clears the stored session, so a reload cannot resurrect it", async () => {
    saveSession(stored, { remember: true });
    renderApp();
    await screen.findByText("Cyberpunk 2077");

    notifyUnauthorized();

    await waitFor(() => expect(loadSession()).toBeNull());
    expect(localStorage.getItem("quasar.auth.token")).toBeNull();
    expect(sessionStorage.getItem("quasar.auth.token")).toBeNull();
  });

  it("tells /login why the user is back there", async () => {
    saveSession(stored, { remember: true });
    renderApp();
    await screen.findByText("Cyberpunk 2077");

    notifyUnauthorized();

    expect(await screen.findByText("sign in — session expired")).toBeInTheDocument();
  });

  it("is idempotent — several requests can fail at once", async () => {
    saveSession(stored, { remember: true });
    renderApp();
    await screen.findByText("Cyberpunk 2077");

    notifyUnauthorized();
    notifyUnauthorized();
    notifyUnauthorized();

    await waitFor(() => expect(screen.getByText(/sign in/)).toBeInTheDocument());
    expect(loadSession()).toBeNull();
  });

  // What is compared is the token this page holds, whoever is stored now.
  it.each([
    ["nobody is signed in any more", null],
    ["the same person signed in again", { ...stored, token: "tok-2" }],
    ["another person signed in", { ...stored, token: "tok-2", user: { ...stored.user, id: "u2" } }],
  ])("ends the page whose own token is refused when %s", async (_name, now) => {
    saveSession(stored, { remember: true });
    renderApp();
    await screen.findByText("Cyberpunk 2077");
    vi.stubGlobal("fetch", vi.fn(async () => new Response(null, { status: 401 })));

    if (now) saveSession(now, { remember: true });
    else clearSession();
    await act(async () => {
      await expect(apiFetch("/apps", { token: "tok-1" })).rejects.toMatchObject({ status: 401 });
    });

    // The sign-in stored now is left alone.
    expect(loadSession()).toEqual(now);
    expect(startOver).toHaveBeenCalledTimes(now ? 1 : 0);
    expect(screen.queryByText("Cyberpunk 2077")).toBeNull();
    vi.unstubAllGlobals();
  });

  it("ends a page whose token ran out, though the store drops it unasked", async () => {
    saveSession(stored, { remember: true });
    renderApp();
    await screen.findByText("Cyberpunk 2077");

    localStorage.setItem("quasar.auth.expires_at", new Date(Date.now() - 1000).toISOString());
    act(() => notifyUnauthorized("tok-1"));

    expect(await screen.findByText("sign in — session expired")).toBeInTheDocument();
  });

  // A pairing screen calls with the token that started it (#1727), which can
  // outlive this page's.
  it("ignores a refused token that is not the page's own", async () => {
    saveSession(stored, { remember: true });
    renderApp();
    await screen.findByText("Cyberpunk 2077");

    act(() => notifyUnauthorized("tok-0"));

    expect(loadSession()?.token).toBe("tok-1");
    expect(screen.getByText("Cyberpunk 2077")).toBeInTheDocument();
    expect(startOver).not.toHaveBeenCalled();
  });

  it("keeps a session stored while the start-up /me was still out", async () => {
    let reject: (err: unknown) => void = () => {};
    vi.mocked(authApi.getMe).mockReturnValue(new Promise((_, r) => (reject = r)) as never);
    saveSession(stored, { remember: true });
    renderApp();

    saveSession({ ...stored, token: "tok-2" }, { remember: true });
    await act(async () => reject(new ApiError(401, "unauthorized", "unauthorized")));

    expect(loadSession()?.token).toBe("tok-2");
    expect(startOver).toHaveBeenCalledTimes(1);
  });

  it("does not write back a session signed out while the start-up /me was still out", async () => {
    let answer: (me: unknown) => void = () => {};
    vi.mocked(authApi.getMe).mockReturnValue(new Promise((r) => (answer = r)) as never);
    saveSession(stored, { remember: true });
    renderApp();

    clearSession();
    await act(async () => answer({ user: stored.user }));

    expect(loadSession()).toBeNull();
    expect(startOver).toHaveBeenCalledWith("/login");
  });

  it("does not come back signed in when the start-up /me fails after a sign-out", async () => {
    let reject: (err: unknown) => void = () => {};
    vi.mocked(authApi.getMe).mockReturnValue(new Promise((_, r) => (reject = r)) as never);
    saveSession(stored, { remember: true });
    renderApp();

    clearSession();
    await act(async () => reject(new ApiError(502, "internal", "bad gateway")));

    expect(screen.queryByText("Cyberpunk 2077")).toBeNull();
    expect(startOver).toHaveBeenCalledWith("/login");
  });

  it("stays signed in when the start-up /me fails for another reason", async () => {
    vi.mocked(authApi.getMe).mockRejectedValue(new ApiError(502, "internal", "bad gateway"));
    saveSession(stored, { remember: true });
    renderApp();
    expect(await screen.findByText("Cyberpunk 2077")).toBeInTheDocument();
  });

  it("says nothing about an expiry when there was no session to lose", async () => {
    // Never signed in: a stray 401 must not invent an "expired" message.
    renderApp();
    expect(await screen.findByText("sign in")).toBeInTheDocument();

    notifyUnauthorized();

    await waitFor(() => expect(screen.getByText("sign in")).toBeInTheDocument());
    expect(screen.queryByText("sign in — session expired")).toBeNull();
  });
});
