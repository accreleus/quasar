/**
 * Signing out means signed out on every page this browser still holds: one open in
 * another tab, and one kept for Back. The other tab is simulated by writing the
 * store and sending the events a browser would; the real thing is a browser run.
 */

import { act, fireEvent, render, screen } from "@testing-library/react";
import { useEffect } from "react";
import { MemoryRouter, Route, Routes } from "react-router-dom";
import { afterAll, beforeEach, describe, expect, it, vi } from "vitest";
import { AuthProvider } from "./AuthProvider";
import { useAuth } from "./context";
import { startOver } from "./pageVisibility";
import { RequireAuth } from "./RequireAuth";
import { announceSignOut, clearSession, loadSession, saveSession, type PersistedSession } from "./storage";

vi.mock("../api/auth", () => ({ getMe: vi.fn(), login: vi.fn(), logout: vi.fn().mockResolvedValue(undefined) }));
vi.mock("./deviceProbe", () => ({ ensureDeviceProbe: vi.fn().mockResolvedValue(undefined) }));
vi.mock("./pageVisibility", async (real) => {
  const page = await real<typeof import("./pageVisibility")>();
  return { ...page, startOver: vi.fn() };
});

import * as authApi from "../api/auth";

const KEYS = ["quasar.auth.expires_at", "quasar.auth.token", "quasar.auth.user"]; // as saveSession writes them
const signedOut = (person: string) => `quasar.auth.signed_out.${person}`;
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

/** The two ways out a signed-in page offers. */
function Leave() {
  const { logout } = useAuth();
  return (
    <>
      <button onClick={() => void logout()}>sign out</button>
      <button onClick={() => void logout({ hereOnly: true })}>sign in again</button>
    </>
  );
}

async function openPage(session: PersistedSession | null, remember = true) {
  if (session) saveSession(session, { remember });
  render(
    <AuthProvider>
      <Leave />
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

/** Another tab signs out: the shared store is emptied, then every tab is told who left. */
function signOutElsewhere(person = first.user.id) {
  KEYS.forEach((key) => localStorage.removeItem(key));
  KEYS.forEach((key) => event(key));
  announceSignOut(person);
  event(signedOut(person));
}

/** Another tab signs in: one key at a time, each with its event. */
function signInElsewhere(session: PersistedSession, afterEach = () => {}) {
  const values = [session.expiresAt, session.token, JSON.stringify(session.user)];
  KEYS.forEach((key, i) => {
    localStorage.setItem(key, values[i]);
    event(key);
    if (i < KEYS.length - 1) afterEach();
  });
}

function pageEvent(type: "pagehide" | "pageshow", persisted = true) {
  act(() => void window.dispatchEvent(Object.assign(new Event(type), { persisted })));
}

const ended = () => {
  expect(screen.queryByLabelText("note")).toBeNull();
  expect(streamClosed).toHaveBeenCalledTimes(1);
};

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
  vi.mocked(authApi.logout).mockClear();
  vi.mocked(authApi.getMe).mockImplementation(async () => ({ user: loadSession()?.user ?? first.user }) as never);
});

describe("a page open in another tab", () => {
  it.each([
    ["signed out", signOutElsewhere],
    ["signed out by a page that only empties the store", () => { clearSession(); event(KEYS[2]); }],
    ["all storage cleared", () => { localStorage.clear(); event(null); }],
  ])("ends, stream and form included: %s", async (_name, signOut) => {
    await openPage(first);

    signOut();

    ended();
    // Not at this page's address: /login would pass it to whoever signs in next.
    expect(startOver).toHaveBeenCalledTimes(1);
    expect(startOver).toHaveBeenCalledWith("/login");
    expect(authApi.logout).toHaveBeenCalledWith("tok-1");
  });

  it("starts over for another person, not at this page's address, and leaves their sign-in alone", async () => {
    await openPage(first);

    signInElsewhere(second);

    ended();
    expect(startOver).toHaveBeenCalledTimes(1);
    expect(startOver).toHaveBeenCalledWith("/app");
    expect(loadSession()).toEqual(second);
  });

  it("goes on when the same person signs in again", async () => {
    await openPage(first);
    signInElsewhere(again, untouched);
    untouched();
  });

  it("ends when the same person signs out after signing in again there", async () => {
    await openPage(first);
    signInElsewhere(again);

    signOutElsewhere();

    ended();
    // The other tab revoked its own token; this page's was the older one.
    expect(authApi.logout).toHaveBeenCalledWith("tok-1");
  });

  it("ends on the sign-out though the same person's next sign-in is already stored", async () => {
    await openPage(first);
    announceSignOut("u1");
    saveSession(again, { remember: true });

    event(signedOut("u1"));

    ended();
    expect(startOver).toHaveBeenCalledWith();
    expect(loadSession()).toEqual(again);
  });

  it("picks up a sign-in when nobody was signed in on it", async () => {
    await openPage(null);
    signInElsewhere(first);
    expect(startOver).toHaveBeenCalledTimes(1);
    expect(startOver).toHaveBeenCalledWith();
  });

  it("leaves a form waiting for \"Sign in again\" alone, until someone signs in", async () => {
    await openPage(first);
    fireEvent.click(screen.getByText("sign in again"));
    event(KEYS[2]); // another tab stored the same sign-in's fresh user
    expect(startOver).not.toHaveBeenCalled();

    signInElsewhere(second);
    expect(startOver).toHaveBeenCalledTimes(1);
    expect(startOver).toHaveBeenCalledWith("/app");
  });

  it("ignores other keys", async () => {
    await openPage(first);
    localStorage.setItem("quasar-theme", "light");
    event("quasar-theme");
    untouched();
  });

  describe("signed in for that tab only", () => {
    it("ends when the same person signs out, and forgets its own sign-in", async () => {
      await openPage(first, false);

      signOutElsewhere();

      ended();
      expect(loadSession()).toBeNull();
      expect(authApi.logout).toHaveBeenCalledWith("tok-1");
    });

    it("goes on when another person signs out", async () => {
      await openPage(first, false);
      signOutElsewhere(second.user.id);
      untouched();
      expect(loadSession()).toEqual(first);
    });

    it("goes on when the same person signs in elsewhere", async () => {
      await openPage(first, false);
      signInElsewhere(again, untouched);
      untouched();
    });

    it("does not bring its own sign-in back after another person took over", async () => {
      await openPage(first, false);

      signInElsewhere(second);
      expect(startOver).toHaveBeenCalledTimes(1);
      KEYS.forEach((key) => localStorage.removeItem(key)); // the other tab signs out

      expect(loadSession()).toBeNull();
    });
  });
});

describe("the tab the person acts in", () => {
  const setItem = vi.spyOn(Storage.prototype, "setItem");
  const told = () => setItem.mock.calls.map(([key]) => key).filter((key) => key.startsWith("quasar.auth.signed_out"));
  beforeEach(() => void setItem.mockClear());
  afterAll(() => setItem.mockRestore());

  it("tells the others who signed out, and leaves nothing stored", async () => {
    await openPage(first, false);
    fireEvent.click(screen.getByText("sign out"));

    expect(await screen.findByText("sign in")).toBeInTheDocument();
    expect(told()).toEqual([signedOut("u1")]);
    expect(loadSession()).toBeNull();
    expect(sessionStorage.length).toBe(0);
    expect(authApi.logout).toHaveBeenCalledWith("tok-1");
  });

  it("notes a sign-out no earlier than the sign-in it ends, though the clock was set back", async () => {
    await openPage(first, false);
    const later = String(Date.now() + 60_000);
    sessionStorage.setItem("quasar.auth.signed_in_at", later);
    fireEvent.click(screen.getByText("sign out"));
    expect(localStorage.getItem(signedOut("u1"))).toBe(later);
  });

  it("signing in again there ends nothing elsewhere", async () => {
    await openPage(first);
    fireEvent.click(screen.getByText("sign in again"));

    expect(await screen.findByText("sign in")).toBeInTheDocument();
    expect(told()).toEqual([]);
    expect(loadSession()).toEqual(first);
    expect(authApi.logout).not.toHaveBeenCalled();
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
  ])("stays hidden and starts over when it comes back to %s", async (_name, now) => {
    await openPage(first);
    pageEvent("pagehide");
    clearSession(); // a kept page gets no storage events
    if (now) saveSession(now, { remember: true });

    pageEvent("pageshow");

    expect(startOver).toHaveBeenCalledTimes(1);
    expect(hidden()).toBe(true);
  });

  it("starts over when it was signed in for this tab only, though the tab's store still says so", async () => {
    await openPage(first, false);
    pageEvent("pagehide");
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
