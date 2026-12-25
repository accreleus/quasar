/**
 * "Keep me signed in on this device" is a real choice, not a decoration:
 * checked persists the token in localStorage (it survives the browser being
 * closed), unchecked in sessionStorage (it dies with the tab). Whichever store
 * holds the token is the one loadSession() reads, and clearing empties both —
 * a sign-out must never leave a copy behind in the store that was not used.
 */

import { beforeEach, describe, expect, it, vi } from "vitest";
import { announceSignOut, clearSession, isRemembered, loadSession, saveSession, saveUser, type PersistedSession } from "./storage";

const TOKEN_KEY = "quasar.auth.token";
const EXPIRES_KEY = "quasar.auth.expires_at";
const USER_KEY = "quasar.auth.user";

const session: PersistedSession = {
  token: "tok-1",
  expiresAt: new Date(Date.now() + 3_600_000).toISOString(),
  user: { id: "u1", email: "a@b.co", username: "ab", role: "user" },
};

beforeEach(() => {
  localStorage.clear();
  sessionStorage.clear();
});

describe("saveSession", () => {
  it("writes to sessionStorage and clears localStorage when not remembering", () => {
    localStorage.setItem(TOKEN_KEY, "stale");
    saveSession(session, { remember: false });

    expect(sessionStorage.getItem(TOKEN_KEY)).toBe("tok-1");
    expect(sessionStorage.getItem(EXPIRES_KEY)).toBe(session.expiresAt);
    expect(JSON.parse(sessionStorage.getItem(USER_KEY) ?? "null")).toEqual(session.user);
    expect(localStorage.getItem(TOKEN_KEY)).toBeNull();
  });

  it("writes to localStorage and clears sessionStorage when remembering", () => {
    sessionStorage.setItem(TOKEN_KEY, "stale");
    saveSession(session, { remember: true });

    expect(localStorage.getItem(TOKEN_KEY)).toBe("tok-1");
    expect(sessionStorage.getItem(TOKEN_KEY)).toBeNull();
  });

  // Other tabs react to the user key, and must find the rest already there.
  it("writes the expiry first and the user last", () => {
    const setItem = vi.spyOn(Storage.prototype, "setItem");
    saveSession(session, { remember: true });
    expect(setItem.mock.calls.map(([key]) => key)).toEqual([EXPIRES_KEY, TOKEN_KEY, USER_KEY]);
    setItem.mockRestore();
  });
});

describe("saveUser", () => {
  it.each([true, false])("keeps the sign-in where it is (remember: %s)", (remember) => {
    saveSession(session, { remember });
    saveUser({ ...session.user, username: "new" });
    expect(loadSession()?.user.username).toBe("new");
    expect(isRemembered()).toBe(remember);
  });

  it("stores nobody when nobody is signed in", () => {
    saveUser(session.user);
    expect(localStorage.length + sessionStorage.length).toBe(0);
  });
});

describe("a tab-only sign-in and a sign-out in another tab", () => {
  it("is over when that person signed out after it, also when the old copy comes back", () => {
    saveSession(session, { remember: false });
    const copy = Object.entries({ ...sessionStorage });
    announceSignOut("u1");
    expect(loadSession()).toBeNull();

    copy.forEach(([key, value]) => sessionStorage.setItem(key, value));
    announceSignOut("u2"); // the next person's sign-out does not hide the first one's
    expect(loadSession()).toBeNull();
  });

  it("is over after a sign-out made with the clock set back", () => {
    vi.useFakeTimers();
    announceSignOut("u1");
    vi.setSystemTime(Date.now() - 60_000);
    saveSession(session, { remember: false });
    announceSignOut("u1");
    expect(loadSession()).toBeNull();
    vi.useRealTimers();
  });

  it.each([1000, -60_000])("goes on when it was made after that sign-out, the clock %i ms on", (ms) => {
    vi.useFakeTimers();
    announceSignOut("u1");
    vi.setSystemTime(Date.now() + ms);
    saveSession(session, { remember: false });
    announceSignOut("u2"); // someone else's sign-out changes nothing
    expect(loadSession()).toEqual(session);
    vi.useRealTimers();
  });
});

describe("loadSession", () => {
  it("reads whichever store holds the token", () => {
    saveSession(session, { remember: false });
    expect(loadSession()).toEqual(session);
    expect(isRemembered()).toBe(false);

    clearSession();
    saveSession(session, { remember: true });
    expect(loadSession()).toEqual(session);
    expect(isRemembered()).toBe(true);
  });

  it("returns null with nothing stored", () => {
    expect(loadSession()).toBeNull();
    expect(isRemembered()).toBe(false);
  });

  it("drops an expired token from either store", () => {
    const expired = { ...session, expiresAt: new Date(Date.now() - 1000).toISOString() };
    saveSession(expired, { remember: false });
    expect(loadSession()).toBeNull();
    expect(sessionStorage.getItem(TOKEN_KEY)).toBeNull();
  });

  it("drops an unparseable cached user", () => {
    saveSession(session, { remember: true });
    localStorage.setItem(USER_KEY, "{not json");
    expect(loadSession()).toBeNull();
    expect(localStorage.getItem(TOKEN_KEY)).toBeNull();
  });
});

describe("clearSession", () => {
  it("empties both stores", () => {
    saveSession(session, { remember: true });
    sessionStorage.setItem(TOKEN_KEY, "other");
    clearSession();

    expect(localStorage.getItem(TOKEN_KEY)).toBeNull();
    expect(sessionStorage.getItem(TOKEN_KEY)).toBeNull();
  });
});
