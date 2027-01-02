// Persistence of the session token + cached user across reloads. The token is
// the opaque bearer from control-api.md, persisted so a refresh keeps the user
// signed in until it expires or is revoked.
//
// Which store holds it is the user's choice, made on the sign-in form: "Keep me
// signed in on this device" checked writes localStorage (survives closing the
// browser, today's behaviour), unchecked writes sessionStorage (dies with the
// tab). Exactly one store ever holds a session — every write clears the other,
// so there is no stale copy for a later load to resurrect, and clearSession()
// empties both.
//
// The cached user is a UX convenience only (instant rehydrate). It is NEVER the
// source of truth for authorization — the server re-validates the token and
// returns the authoritative role on every load via GET /v1/me. A tampered cached
// `role: "admin"` buys nothing: admin API calls still 401/403 server-side.

import type { User } from "../api/types";

const TOKEN_KEY = "quasar.auth.token";
const EXPIRES_KEY = "quasar.auth.expires_at";
/** Written and removed last, so its storage event means the whole change is there. */
export const USER_KEY = "quasar.auth.user";
/** Holds when this person last signed out in this browser (ms since 1970). It stays,
 *  so it also ends a tab-only sign-in that was not there to hear of it: another tab's
 *  page kept for Back, or the old copy of sessionStorage a restored page can read. */
export const signedOutKey = (userId: string) => `quasar.auth.signed_out.${userId}`;
/** When a tab-only sign-in was made, to compare with that. */
const SIGNED_IN_AT_KEY = "quasar.auth.signed_in_at";

export interface PersistedSession {
  token: string;
  expiresAt: string;
  user: User;
}

export interface SaveOptions {
  /** true → localStorage (persists across browser restarts); false → sessionStorage. */
  remember: boolean;
}

/** A stored time; missing or unreadable is 0. */
const timeIn = (store: Storage, key: string) => Number(store.getItem(key)) || 0;

/** When this tab's own (tab-only) sign-in was made; 0 when it has none. */
export const tabSignedInAt = () => timeIn(sessionStorage, SIGNED_IN_AT_KEY);

/** The store currently holding a token, or null when neither does. */
function activeStore(): Storage | null {
  if (localStorage.getItem(TOKEN_KEY)) return localStorage;
  if (sessionStorage.getItem(TOKEN_KEY)) return sessionStorage;
  return null;
}

/** True when the stored session is the persistent kind — i.e. "keep me signed
 *  in" was chosen. False when there is no session at all. */
export function isRemembered(): boolean {
  return activeStore() === localStorage;
}

export function loadSession(): PersistedSession | null {
  const store = activeStore();
  if (!store) return null;
  // Another tab signed in with "keep me signed in": this tab's own copy is over,
  // or it would come back when that sign-in ends.
  if (store === localStorage) removeKeys(sessionStorage);

  const token = store.getItem(TOKEN_KEY);
  const expiresAt = store.getItem(EXPIRES_KEY);
  const userRaw = store.getItem(USER_KEY);
  if (!token || !expiresAt || !userRaw) return null;

  // Drop an obviously-expired token without a network round-trip.
  if (Date.parse(expiresAt) <= Date.now()) {
    clearSession();
    return null;
  }

  let user: User;
  try {
    user = JSON.parse(userRaw) as User;
  } catch {
    clearSession();
    return null;
  }
  // The same person has signed out since.
  const signedOutAt = timeIn(localStorage, signedOutKey(user.id));
  if (store === sessionStorage && signedOutAt && signedOutAt >= tabSignedInAt()) {
    removeKeys(sessionStorage);
    return null;
  }
  return { token, expiresAt, user };
}

export function saveSession(session: PersistedSession, { remember }: SaveOptions): void {
  const target = remember ? localStorage : sessionStorage;
  const other = remember ? sessionStorage : localStorage;

  if (!remember) {
    // Always after this person's last sign-out, also when the clock was set back since.
    const signedOutAt = timeIn(localStorage, signedOutKey(session.user.id));
    target.setItem(SIGNED_IN_AT_KEY, String(Math.max(Date.now(), signedOutAt + 1)));
  }
  // Expiry before token: a reader never sees a new token with the old expiry.
  target.setItem(EXPIRES_KEY, session.expiresAt);
  target.setItem(TOKEN_KEY, session.token);
  target.setItem(USER_KEY, JSON.stringify(session.user));

  removeKeys(other);
}

/** Updates the cached user in whichever store holds the sign-in. */
export function saveUser(user: User): void {
  activeStore()?.setItem(USER_KEY, JSON.stringify(user));
}

export function clearSession(): void {
  removeKeys(localStorage);
  removeKeys(sessionStorage);
}

/** Tells every other tab, also one whose sign-in is its own (sessionStorage), that
 *  this person signed out. `signedInAt`: tabSignedInAt() from before the store was cleared. */
export function announceSignOut(userId: string, signedInAt = 0): void {
  try {
    // Never before the last sign-out or the sign-in it ends: the clock can be set back.
    const key = signedOutKey(userId);
    localStorage.setItem(key, String(Math.max(Date.now(), timeIn(localStorage, key) + 1, signedInAt)));
  } catch {
    /* storage full: the revoke must still go out */
  }
}

function removeKeys(store: Storage): void {
  store.removeItem(TOKEN_KEY);
  store.removeItem(EXPIRES_KEY);
  store.removeItem(SIGNED_IN_AT_KEY);
  store.removeItem(USER_KEY);
}
