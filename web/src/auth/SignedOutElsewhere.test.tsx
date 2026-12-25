/**
 * Signing out means signed out on every page this browser still holds: one open in
 * another tab, and one kept for Back. The other tab is simulated by writing the
 * store and sending the events a browser would; the real thing is a browser run.
 */

import { act, fireEvent, render, screen } from "@testing-library/react";
import { useEffect } from "react";
import { MemoryRouter, Route, Routes } from "react-router-dom";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { AuthProvider } from "./AuthProvider";
import { useAuth } from "./context";
import { startOver } from "./pageVisibility";
import { RequireAuth } from "./RequireAuth";
import { clearSession, loadSession, saveSession, type PersistedSession } from "./storage";

vi.mock("../api/auth", () => ({ getMe: vi.fn(), login: vi.fn(), logout: vi.fn() }));
vi.mock("./deviceProbe", () => ({ ensureDeviceProbe: vi.fn().mockResolvedValue(undefined) }));
vi.mock("./pageVisibility", async (real) => {
  const page = await real<typeof import("./pageVisibility")>();
  return { ...page, startOver: vi.fn(page.hidePage) };
});

import * as authApi from "../api/auth";

const KEYS = ["quasar.auth.token", "quasar.auth.expires_at", "quasar.auth.user"];
const first: PersistedSession = {
  token: "tok-1",
  expiresAt: new Date(Date.now() + 3_600_000).toISOString(),
  user: { id: "u1", email: "a@b.co", username: "ab", role: "user" },
};
const again = { ...first, token: "tok-2" };
const second = { ...first, token: "tok-3", user: { ...first.user, id: "u2", username: "cd" } };

const streamClosed = vi.fn();

/** A page with a running stream and a form nobody has saved. */
function Page() {
  useEffect(() => streamClosed, []);
  return <input aria-label="note" />;
}

function Login() {
  return <div>{useAuth().sessionExpired ? "sign in — session expired" : "sign in"}</div>;
}

async function openPage(session: PersistedSession | null, remember = true) {
  if (session) saveSession(session, { remember });
  render(
    <AuthProvider>
      <MemoryRouter initialEntries={["/app"]}>
        <Routes>
          <Route path="/login" element={<Login />} />
          <Route element={<RequireAuth />}>
            <Route path="/app" element={<Page />} />
          </Route>
        </Routes>
      </MemoryRouter>
    </AuthProvider>,
  );
  if (!session) return void (await screen.findByText("sign in"));
  fireEvent.change(await screen.findByLabelText("note"), { target: { value: "not saved" } });
}

const event = (key: string | null) => act(() => void window.dispatchEvent(new StorageEvent("storage", { key })));

/** Another tab signs in: one key at a time, each with its event, as saveSession writes them. */
function signInElsewhere(session: PersistedSession, afterEach = () => {}) {
  const values = [session.token, session.expiresAt, JSON.stringify(session.user)];
  KEYS.forEach((key, i) => {
    localStorage.setItem(key, values[i]);
    event(key);
    if (i < KEYS.length - 1) afterEach();
  });
}

function pageEvent(type: "pagehide" | "pageshow", persisted = true) {
  act(() => void window.dispatchEvent(Object.assign(new Event(type), { persisted })));
}

const untouched = () => {
  expect(screen.getByLabelText("note")).toHaveValue("not saved");
  expect(streamClosed).not.toHaveBeenCalled();
  expect(startOver).not.toHaveBeenCalled();
};

beforeEach(() => {
  localStorage.clear();
  sessionStorage.clear();
  document.body.removeAttribute("style");
  streamClosed.mockClear();
  vi.mocked(startOver).mockClear();
  vi.mocked(authApi.getMe).mockImplementation(async () => ({ user: loadSession()?.user ?? first.user }) as never);
});

describe("a page open in another tab", () => {
  it.each([["signed out", KEYS[0]], ["all storage cleared", null]])("ends, stream and form included: %s", async (_n, key) => {
    await openPage(first);

    clearSession();
    event(key);

    // Not an expiry: someone signed out on purpose.
    expect(await screen.findByText("sign in")).toBeInTheDocument();
    expect(screen.queryByLabelText("note")).toBeNull();
    expect(streamClosed).toHaveBeenCalledTimes(1);
  });

  it("starts over for another person, and leaves their sign-in alone", async () => {
    await openPage(first);

    signInElsewhere(second);

    expect(startOver).toHaveBeenCalledTimes(1);
    expect(loadSession()).toEqual(second);
  });

  it("goes on when the same person signs in again", async () => {
    await openPage(first);
    signInElsewhere(again, untouched);
    untouched();
  });

  it("goes on while the same person's sign-in is still being written to an empty store", async () => {
    await openPage(first, false);
    signInElsewhere(again, untouched);
    untouched();
  });

  it("does not bring back a tab's own sign-in after another person took over", async () => {
    await openPage(first, false);

    signInElsewhere(second);
    expect(startOver).toHaveBeenCalledTimes(1);
    KEYS.forEach((key) => localStorage.removeItem(key)); // the other tab signs out; this tab's store is its own

    expect(loadSession()).toBeNull();
  });

  it("ignores other keys", async () => {
    await openPage(first);
    localStorage.setItem("quasar-theme", "light");
    event("quasar-theme");
    untouched();
  });
});

describe("a page kept for Back", () => {
  const hidden = () => document.body.style.opacity === "0";

  it("is hidden before it is kept, and shown again as it was for the same sign-in", async () => {
    await openPage(first);
    pageEvent("pagehide");
    expect(hidden()).toBe(true);
    pageEvent("pageshow");
    expect(hidden()).toBe(false);
    untouched();
  });

  it.each([
    ["nobody", null],
    ["the same person, signed in again", again],
    ["another person", second],
  ])("stays hidden and starts over when it comes back to %s", async (_n, now) => {
    await openPage(first);
    pageEvent("pagehide");
    clearSession(); // a kept page gets no storage events
    if (now) saveSession(now, { remember: true });

    pageEvent("pageshow");

    expect(startOver).toHaveBeenCalledTimes(1);
    expect(hidden()).toBe(true);
  });

  it("starts over when nobody was signed in on it", async () => {
    await openPage(null);
    pageEvent("pagehide");
    pageEvent("pageshow");
    expect(startOver).toHaveBeenCalledTimes(1);
  });

  it("does nothing on an ordinary load or unload", async () => {
    await openPage(first);
    pageEvent("pagehide", false);
    pageEvent("pageshow", false);
    expect(hidden()).toBe(false);
    untouched();
  });
});
