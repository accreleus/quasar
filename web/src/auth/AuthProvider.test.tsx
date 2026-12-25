/**
 * Rehydration must not change where the session lives. The provider re-writes
 * the session after GET /v1/me confirms the token (so the cached user is the
 * server's), and the store it writes to is the store it read from — otherwise
 * a user who unchecked "Keep me signed in on this device" would find their
 * token promoted to localStorage by the next page load, which is the exact
 * opposite of what they asked for.
 */

import { describe, expect, it, vi, beforeEach } from "vitest";
import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { AuthProvider } from "./AuthProvider";
import { useAuth } from "./context";
import { saveSession, type PersistedSession } from "./storage";

vi.mock("../api/auth", () => ({
  getMe: vi.fn(),
  login: vi.fn(),
  logout: vi.fn(),
  postDevice: vi.fn().mockResolvedValue({ device: { id: "d1", first_seen_at: "", last_seen_at: "" } }),
}));
vi.mock("../webrtc/capability", () => ({
  getOrCreateDeviceKey: () => "dev-key",
  probeCapabilities: vi.fn().mockResolvedValue({ codecs: { h264: true }, webcodecs: {}, webgpu: {} }),
  INCOMPLETE_PROBE_RETRY_MS: 300_000,
  probeH264Decodable: vi.fn().mockResolvedValue(true),
  probeWebGpu: vi.fn().mockResolvedValue({ available: false, features: [] }),
  deviceProbeIsFresh: vi.fn(() => false),
  markDeviceProbePosted: vi.fn(),
}));

vi.mock("../api/setup", () => ({ claimSetup: vi.fn() }));

import * as authApi from "../api/auth";
import { claimSetup } from "../api/setup";
import { deviceProbeIsFresh, markDeviceProbePosted, probeCapabilities, probeH264Decodable } from "../webrtc/capability";

const TOKEN_KEY = "quasar.auth.token";

const stored: PersistedSession = {
  token: "tok-1",
  expiresAt: new Date(Date.now() + 3_600_000).toISOString(),
  user: { id: "u1", email: "a@b.co", username: "ab", role: "user" },
};

function Probe() {
  const { status, user } = useAuth();
  return <div>{status === "authenticated" ? `hi ${user?.username}` : status}</div>;
}

beforeEach(() => {
  localStorage.clear();
  sessionStorage.clear();
  vi.mocked(authApi.postDevice).mockClear();
  vi.mocked(deviceProbeIsFresh).mockReturnValue(false);
  vi.mocked(authApi.getMe).mockResolvedValue({
    user: { ...stored.user, username: "ab-fresh" },
  } as never);
});

describe("AuthProvider rehydration", () => {
  it("keeps a session-only token out of localStorage", async () => {
    saveSession(stored, { remember: false });

    render(
      <AuthProvider>
        <Probe />
      </AuthProvider>,
    );

    await waitFor(() => expect(screen.getByText("hi ab-fresh")).toBeInTheDocument());
    expect(sessionStorage.getItem(TOKEN_KEY)).toBe("tok-1");
    expect(localStorage.getItem(TOKEN_KEY)).toBeNull();
  });

  it("leaves a remembered token in localStorage", async () => {
    saveSession(stored, { remember: true });

    render(
      <AuthProvider>
        <Probe />
      </AuthProvider>,
    );

    await waitFor(() => expect(screen.getByText("hi ab-fresh")).toBeInTheDocument());
    expect(localStorage.getItem(TOKEN_KEY)).toBe("tok-1");
    expect(sessionStorage.getItem(TOKEN_KEY)).toBeNull();
  });
});

/**
 * Rehydration runs on every full page load, so an ungated capability re-post
 * is a POST /v1/me/devices per navigation — enough of them on one token and
 * the endpoint answers 429.
 */
describe("AuthProvider device capability re-post", () => {
  it("posts on rehydration when the stored probe is stale", async () => {
    saveSession(stored, { remember: true });

    render(
      <AuthProvider>
        <Probe />
      </AuthProvider>,
    );

    await waitFor(() => expect(authApi.postDevice).toHaveBeenCalledTimes(1));
    expect(markDeviceProbePosted).toHaveBeenCalledWith("u1", true, false, expect.any(Number), undefined);
  });

  it("skips the post while the stored probe is still fresh", async () => {
    vi.mocked(deviceProbeIsFresh).mockReturnValue(true);
    saveSession(stored, { remember: true });

    render(
      <AuthProvider>
        <Probe />
      </AuthProvider>,
    );

    await waitFor(() => expect(screen.getByText("hi ab-fresh")).toBeInTheDocument());
    expect(authApi.postDevice).not.toHaveBeenCalled();
  });

  // #688: the real stamp logic, the probes mocked.
  describe("when the H.264 verdict changes", () => {
    let actual: typeof import("../webrtc/capability");
    beforeEach(async () => {
      actual = await vi.importActual<typeof import("../webrtc/capability")>("../webrtc/capability");
      vi.mocked(deviceProbeIsFresh).mockImplementation(actual.deviceProbeIsFresh);
      vi.mocked(markDeviceProbePosted).mockImplementation(actual.markDeviceProbePosted);
      saveSession(stored, { remember: true });
    });

    it("posts once when the last-posted verdict was false and the probe now says true", async () => {
      actual.markDeviceProbePosted("u1", false, false);
      vi.mocked(probeH264Decodable).mockResolvedValue(true);
      render(<AuthProvider><Probe /></AuthProvider>);
      await waitFor(() => expect(authApi.postDevice).toHaveBeenCalledTimes(1));
    });

    it("does not post again when the verdict is the one last posted", async () => {
      actual.markDeviceProbePosted("u1", true, false);
      vi.mocked(probeH264Decodable).mockResolvedValue(true);
      render(<AuthProvider><Probe /></AuthProvider>);
      await waitFor(() => expect(screen.getByText("hi ab-fresh")).toBeInTheDocument());
      await waitFor(() => expect(probeH264Decodable).toHaveBeenCalled());
      expect(authApi.postDevice).not.toHaveBeenCalled();
    });

    it("stamps the verdict the posted record carries, so the next load does not post again", async () => {
      vi.mocked(probeH264Decodable).mockResolvedValue(false);
      vi.mocked(probeCapabilities).mockResolvedValueOnce({ codecs: { h264: false }, webcodecs: {}, webgpu: {} } as never);
      render(<AuthProvider><Probe /></AuthProvider>);
      await waitFor(() => expect(authApi.postDevice).toHaveBeenCalledTimes(1));
      await waitFor(() => expect(actual.deviceProbeIsFresh("u1", false, false)).toBe(true));
    });
  });
});

/** Sign-in and the setup claim stamp the probe as rehydration does (deviceProbe.ts). */
describe("AuthProvider device probe at sign-in", () => {
  const signedIn = { access_token: "tok-2", expires_at: stored.expiresAt, user: stored.user };

  function SignIn({ how }: { how: "login" | "claim" }) {
    const { login, claim } = useAuth();
    return (
      <button onClick={() => void (how === "login" ? login("a@b.co", "pw") : claim("setup-token", "a@b.co", "ab", "pw"))}>
        go
      </button>
    );
  }

  it.each(["login", "claim"] as const)("%s: a probe with a timed-out step is stamped to be asked again soon", async (how) => {
    vi.mocked(authApi.login).mockResolvedValue(signedIn as never);
    vi.mocked(claimSetup).mockResolvedValue(signedIn as never);
    vi.mocked(markDeviceProbePosted).mockClear();
    // The WebCodecs step timed out: its key is absent.
    vi.mocked(probeCapabilities).mockResolvedValueOnce({ codecs: { h264: true }, webgpu: {} } as never);
    render(<AuthProvider><SignIn how={how} /></AuthProvider>);
    fireEvent.click(screen.getByRole("button", { name: "go" }));
    await waitFor(() => expect(markDeviceProbePosted).toHaveBeenCalledWith("u1", true, false, expect.any(Number), 300_000));
  });

  // A revoked device signs in to a fresh device row with no capabilities (control-api.md
  // §DELETE /v1/me/devices/{id}); this browser's stamp still says its last post is current.
  it.each(["login", "claim"] as const)("%s: posts even when the local stamp is fresh", async (how) => {
    vi.mocked(authApi.login).mockResolvedValue(signedIn as never);
    vi.mocked(claimSetup).mockResolvedValue(signedIn as never);
    vi.mocked(deviceProbeIsFresh).mockReturnValue(true);
    render(<AuthProvider><SignIn how={how} /></AuthProvider>);
    fireEvent.click(screen.getByRole("button", { name: "go" }));
    await waitFor(() => expect(authApi.postDevice).toHaveBeenCalledTimes(1));
    expect(vi.mocked(authApi.postDevice).mock.calls[0][0]).toBe("tok-2");
  });
});

/** `launch_idempotency_v1` rides only on GET /v1/me (control-api.md §Launch idempotency key). */
describe("AuthProvider launch idempotency capability", () => {
  const signedIn = { access_token: "tok-2", expires_at: stored.expiresAt, user: stored.user };

  function Capability() {
    const { launchIdempotency, login, claim } = useAuth();
    return (
      <>
        <div>{launchIdempotency ? "may repeat" : "may not repeat"}</div>
        <button onClick={() => void login("a@b.co", "pw")}>login</button>
        <button onClick={() => void claim("setup-token", "a@b.co", "ab", "pw")}>claim</button>
      </>
    );
  }

  it("passes it on from the /me of a restored session", async () => {
    vi.mocked(authApi.getMe).mockResolvedValue({ user: stored.user, launch_idempotency_v1: true } as never);
    saveSession(stored, { remember: true });
    render(<AuthProvider><Capability /></AuthProvider>);
    await waitFor(() => expect(screen.getByText("may repeat")).toBeInTheDocument());
  });

  it("stays off when /me does not advertise it", async () => {
    saveSession(stored, { remember: true });
    render(<AuthProvider><Capability /></AuthProvider>);
    await waitFor(() => expect(authApi.postDevice).toHaveBeenCalled());
    expect(screen.getByText("may not repeat")).toBeInTheDocument();
  });

  it.each(["login", "claim"] as const)("reads /me after %s", async (how) => {
    vi.mocked(authApi.login).mockResolvedValue(signedIn as never);
    vi.mocked(claimSetup).mockResolvedValue(signedIn as never);
    vi.mocked(authApi.getMe).mockResolvedValue({ user: stored.user, launch_idempotency_v1: true } as never);
    render(<AuthProvider><Capability /></AuthProvider>);
    expect(screen.getByText("may not repeat")).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: how }));
    await waitFor(() => expect(screen.getByText("may repeat")).toBeInTheDocument());
    expect(authApi.getMe).toHaveBeenCalledWith("tok-2");
  });
});
