// Auth provider: owns the session token + user, persists across reloads, and
// re-validates against the server on mount so the role is always server-sourced.

import { useCallback, useEffect, useRef, useState, type ReactNode } from "react";
import * as authApi from "../api/auth";
import { claimSetup } from "../api/setup";
import { ApiError } from "../api/client";
import { onUnauthorized } from "../api/unauthorized";
import type { User } from "../api/types";
import { AuthContext, type AuthStatus, type AuthContextValue } from "./context";
import {
  announceSignOut,
  clearSession,
  isRemembered,
  loadSession,
  saveSession,
  saveUser,
  signedOutKey,
  tabSignedInAt,
  USER_KEY,
  type PersistedSession,
} from "./storage";
import { hidePage, showPage, startOver } from "./pageVisibility";
import { getOrCreateDeviceKey } from "../webrtc/capability";
import { ensureDeviceProbe } from "./deviceProbe";
import { reportBestEffortFailure } from "../lib/reportBestEffortFailure";

export function AuthProvider({ children }: { children: ReactNode }) {
  const [status, setStatus] = useState<AuthStatus>("loading");
  const [user, setUser] = useState<User | null>(null);
  const [launchIdempotency, setLaunchIdempotency] = useState(false);
  const [token, setToken] = useState<string | null>(null);
  // True when the session ended because the server rejected the token, as
  // opposed to the user signing out. Read once by /login, then cleared.
  const [sessionExpired, setSessionExpired] = useState(false);

  // The sign-in this page holds. The stored one is shared with other tabs and can
  // change under it; everything below compares the two. A ref, so a listener never
  // judges by an earlier render's values.
  const held = useRef<{ token: string; person: string } | null>(null);
  const lastHeld = useRef<typeof held.current>(null); // stays when `held` ends
  const leaving = useRef(false);

  const hold = useCallback((tok: string, who: User) => {
    held.current = lastHeld.current = { token: tok, person: who.id };
    setToken(tok);
    setUser(who);
  }, []);

  // Ends the sign-in this page holds; the stored one is the caller's business.
  // `unauthenticated` makes RequireAuth navigate, which unmounts the page, a
  // running stream included.
  const endHere = useCallback(() => {
    held.current = null;
    setToken(null);
    setUser(null);
    setStatus("unauthenticated");
  }, []);

  // Leaves this page for the sign-in stored now. `loading` unmounts it, a running
  // stream included, before the browser is done navigating. Only the same person gets
  // this address back: it can hold a session or a device code, and /login would hand
  // it on to whoever signs in next.
  const leave = useCallback((stored: PersistedSession | null) => {
    const person = lastHeld.current?.person;
    held.current = null;
    leaving.current = true;
    setStatus("loading");
    if (!person || stored?.user.id === person) startOver();
    else startOver(stored ? "/app" : "/login");
  }, []);

  // On mount: rehydrate from storage, then confirm the token with GET /v1/me so
  // the role we act on is the server's, not the cached one. A 401 (revoked or
  // expired) clears the session.
  useEffect(() => {
    const persisted = loadSession();
    if (!persisted) {
      setStatus("unauthenticated");
      return;
    }

    let cancelled = false;
    hold(persisted.token, persisted.user); // optimistic; replaced by the /me result below
    // False when this page has moved on, or the stored sign-in has: then nothing is
    // written back, and the page follows.
    const stillCurrent = () => {
      if (cancelled || held.current?.token !== persisted.token) return false;
      const stored = loadSession();
      if (stored?.token === persisted.token) return true;
      leave(stored);
      return false;
    };

    authApi
      .getMe(persisted.token)
      .then(({ user: fresh, launch_idempotency_v1 }) => {
        if (!stillCurrent()) return;
        setUser(fresh);
        setLaunchIdempotency(launch_idempotency_v1 === true);
        saveUser(fresh);
        setStatus("authenticated");

        // SPT-07: re-post the capability probe on rehydration so the session
        // envelope keeps a fresh measurement. Rehydration is every full page
        // load, so it is gated on the freshness window in capability.ts —
        // unthrottled it rate-limited /v1/me/devices (429). Best-effort:
        // failures are silent (same posture as the login path).
        // A changed H.264 verdict (plugin installed) posts at once (#688).
        void ensureDeviceProbe(persisted.token, fresh.id).catch((err) =>
          reportBestEffortFailure("silent-debug", "auth: rehydrate device capability post", err),
        );
      })
      .catch((err: unknown) => {
        if (!stillCurrent()) return;
        // Rejected: signed out. Any other failure says nothing about the token.
        if (err instanceof ApiError && err.status === 401) {
          clearSession();
          endHere();
        } else setStatus("authenticated");
      });

    return () => {
      cancelled = true;
    };
  }, [hold, endHere, leave]);

  // A rejected bearer token ANYWHERE ends the session, not just the one at mount
  // (#154): the page the token had filled in must not sit there behind an error
  // banner. Idempotent: several requests can fail at once.
  //
  // Compared with the token THIS PAGE holds, not the stored one: a page whose own
  // token is refused ends, whoever is signed in now, and leaves their sign-in
  // alone. Another token's 401 (a pairing keeps the one that started it) says
  // nothing about this page.
  //
  // `sessionExpired` distinguishes this from an ordinary sign-out so /login can
  // say why. It is deliberately NOT persisted: it describes this navigation.
  useEffect(
    () =>
      onUnauthorized((rejected) => {
        const mine = held.current;
        if (!mine || (rejected && rejected !== mine.token)) return;
        const stored = loadSession();
        if (stored && stored.token !== mine.token) {
          leave(stored);
          return;
        }
        clearSession();
        endHere();
        setSessionExpired(true);
      }),
    [endHere, leave],
  );

  // Another tab changed the stored sign-in. Compared by PERSON (user id): nobody or
  // someone else ends this page too; the same person with a new token does not, so
  // signing in again leaves a stream running. (Not when they untick "Keep me signed
  // in": that empties the shared store, which cannot be told from a sign-out.)
  // Signing out ends it, whatever is stored since.
  // A page nobody is signed in on picks up a new sign-in, not the one it just held:
  // that is a form waiting for "Sign in again".
  useEffect(() => {
    const onStorage = (e: StorageEvent) => {
      const mine = held.current;
      const signedOut = !!mine && e.key === signedOutKey(mine.person);
      if (leaving.current || !(signedOut || e.key === USER_KEY || e.key === null)) return; // null: clear()
      const stored = loadSession(); // drops this tab's own copy if its person signed out
      if (signedOut) {
        if (stored?.token === mine.token) return; // signed in after that sign-out
      } else if (stored?.user.id === mine?.person || (!mine && stored?.token === lastHeld.current?.token)) return;

      // Its token can be another than the one the other tab revoked.
      if (mine) void authApi.logout(mine.token).catch(() => {});
      leave(stored);
    };
    window.addEventListener("storage", onStorage);
    return () => window.removeEventListener("storage", onStorage);
  }, [leave]);

  // A page the browser kept for Back is hidden before it is kept, and shown again
  // only if the stored token is still the one it holds. Compared by TOKEN: after a
  // sign-out its own is dead, even if the same person signed in again. Two pages
  // always start over: one with nobody signed in, so a typed password does not come
  // back, and one signed in for this tab only, since a page kept for Back can read an
  // old copy of sessionStorage (seen in Chrome 159 coming back from /play). That copy
  // survives the reload: if two people used this tab with "Keep me signed in" unticked
  // and the first never signed out, Back is signed in as the first.
  useEffect(() => {
    const onHide = (e: PageTransitionEvent) => {
      if (e.persisted) hidePage();
    };
    const onShow = (e: PageTransitionEvent) => {
      if (!e.persisted) return;
      const stored = loadSession();
      if (held.current && isRemembered() && stored?.token === held.current.token) showPage();
      else leave(stored);
    };
    window.addEventListener("pagehide", onHide);
    window.addEventListener("pageshow", onShow);
    return () => {
      window.removeEventListener("pagehide", onHide);
      window.removeEventListener("pageshow", onShow);
    };
  }, [leave]);

  // Sign-in and claim answer without the capability: only GET /v1/me carries it
  // (control-api.md §Launch idempotency key). Best-effort; unread means no repeat.
  const readLaunchIdempotency = useCallback(async (tok: string) => {
    try {
      setLaunchIdempotency((await authApi.getMe(tok)).launch_idempotency_v1 === true);
    } catch (err) {
      reportBestEffortFailure("silent-debug", "auth: launch idempotency capability read", err);
    }
  }, []);

  const login = useCallback(async (email: string, password: string, remember = true) => {
    // Send the persistent device_key so the minted token is bound to this device
    // (LP-SEC-01 §B.5) and can later be revoked from the account → Devices area.
    const deviceKey = getOrCreateDeviceKey();
    const res = await authApi.login(email, password, deviceKey);
    // `remember` is the sign-in form's "Keep me signed in on this device".
    saveSession({ token: res.access_token, expiresAt: res.expires_at, user: res.user }, { remember });
    hold(res.access_token, res.user);
    setSessionExpired(false);
    setStatus("authenticated");
    void readLaunchIdempotency(res.access_token);

    // The device capability probe, after the state flip so the redirect to /app is never
    // blocked; best-effort (P4-08). Through ensureDeviceProbe, as on rehydrate: a probe with
    // a timed-out step must be asked again soon, not read as fresh for a day (WebRTC meanwhile).
    // Forced: a sign-in always posts, since the server may have dropped this browser's record.
    void ensureDeviceProbe(res.access_token, res.user.id, { force: true }).catch((err) =>
      reportBestEffortFailure("silent-debug", "auth: device capability post", err),
    );
  }, [hold, readLaunchIdempotency]);

  const claim = useCallback(
    async (setupToken: string, email: string, username: string, password: string) => {
      // Same device_key as login (LP-SEC-01 §B.5) so the founding admin's
      // first token is device-bound; optional on the wire.
      const deviceKey = getOrCreateDeviceKey();
      const res = await claimSetup(setupToken, { email, username, password, device_key: deviceKey });
      // The wizard runs across several steps and a redeploy is a real risk
      // mid-setup: the founding admin's session is always the persistent kind.
      saveSession({ token: res.access_token, expiresAt: res.expires_at, user: res.user }, { remember: true });
      hold(res.access_token, res.user);
      setSessionExpired(false);
      setStatus("authenticated");
      void readLaunchIdempotency(res.access_token);

      // Same best-effort capability probe as login(), fired AFTER the state
      // flip so the wizard's next step is never blocked on it. Failures are
      // silent (P4-08 posture).
      void ensureDeviceProbe(res.access_token, res.user.id, { force: true }).catch((err) =>
        reportBestEffortFailure("silent-debug", "auth: claim device capability post", err),
      );
    },
    [hold, readLaunchIdempotency],
  );

  const logout = useCallback(async ({ hereOnly = false }: { hereOnly?: boolean } = {}) => {
    const mine = held.current;
    // Signing out deliberately is not an expiry, so /login says nothing about one.
    setSessionExpired(false);
    endHere();
    if (hereOnly) return;
    const signedInAt = tabSignedInAt();
    clearSession();
    if (!mine) return;
    announceSignOut(mine.person, signedInAt);
    // Best-effort revoke; local state is already cleared regardless of outcome.
    try {
      await authApi.logout(mine.token);
    } catch {
      /* ignore — the token is gone locally either way */
    }
  }, [endHere]);

  const value: AuthContextValue = {
    status,
    user,
    token,
    isAdmin: user?.role === "admin",
    sessionExpired,
    launchIdempotency,
    login,
    claim,
    logout,
  };

  return <AuthContext.Provider value={value}>{children}</AuthContext.Provider>;
}
