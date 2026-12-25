// Auth provider: owns the session token + user, persists across reloads, and
// re-validates against the server on mount so the role is always server-sourced.

import { useCallback, useEffect, useState, type ReactNode } from "react";
import * as authApi from "../api/auth";
import { claimSetup } from "../api/setup";
import { ApiError } from "../api/client";
import { onUnauthorized } from "../api/unauthorized";
import type { User } from "../api/types";
import { AuthContext, type AuthStatus, type AuthContextValue } from "./context";
import { clearSession, hasStoredToken, isRemembered, isSessionKey, loadSession, saveSession } from "./storage";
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

  // Ends the sign-in this page holds; the stored one is the caller's business.
  // `unauthenticated` makes RequireAuth navigate, which unmounts the page, a
  // running stream included.
  const endHere = useCallback((expired: boolean) => {
    setToken(null);
    setUser(null);
    setSessionExpired(expired);
    setStatus("unauthenticated");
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
    const rememberedStore = isRemembered();
    setToken(persisted.token);
    setUser(persisted.user); // optimistic; replaced by the /me result below

    authApi
      .getMe(persisted.token)
      .then(({ user: fresh, launch_idempotency_v1 }) => {
        if (cancelled) return;
        // Signed out or replaced in another tab meanwhile: do not write it back.
        const stored = loadSession();
        if (stored?.token !== persisted.token) {
          if (stored) startOver();
          else endHere(false);
          return;
        }
        setUser(fresh);
        setLaunchIdempotency(launch_idempotency_v1 === true);
        // Re-write into whichever store the token came from: a rehydrate must
        // not silently promote a session-only token to a persistent one.
        saveSession({ token: persisted.token, expiresAt: persisted.expiresAt, user: fresh }, { remember: rememberedStore });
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
        if (cancelled) return;
        // Token rejected (or any failure validating it): fall back to signed-out.
        if (err instanceof ApiError && err.status === 401) {
          // Not a session stored since this request left.
          const stored = loadSession();
          if (stored && stored.token !== persisted.token) {
            startOver();
            return;
          }
          clearSession();
          setToken(null);
          setUser(null);
        }
        setStatus(err instanceof ApiError && err.status === 401 ? "unauthenticated" : "authenticated");
      });

    return () => {
      cancelled = true;
    };
  }, [endHere]);

  // A rejected bearer token ANYWHERE ends the session, not just the one at mount
  // (#154): the page the token had filled in must not sit there behind an error
  // banner. Idempotent: several requests can fail at once.
  //
  // Compared with the token THIS PAGE holds, not the stored one: a page whose own
  // token is refused ends whoever is signed in now, and leaves their sign-in
  // alone. Another token's 401 (a pairing keeps the one that started it) says
  // nothing about this page.
  //
  // `sessionExpired` distinguishes this from an ordinary sign-out so /login can
  // say why. It is deliberately NOT persisted: it describes this navigation.
  useEffect(
    () =>
      onUnauthorized((rejected) => {
        if (!token || (rejected && rejected !== token)) return;
        const stored = loadSession();
        if (stored && stored.token !== token) {
          startOver();
          return;
        }
        clearSession();
        endHere(true);
      }),
    [token, endHere],
  );

  // Another tab changed the stored sign-in. Compared by PERSON (user id): signed
  // out, or someone else, ends this page too; the same person with a new token
  // does not, so signing in again never ends a stream. The three keys arrive one
  // by one, token first and user last: a token without the rest is a sign-in
  // still being written, and the user's event decides.
  const userId = user?.id;
  useEffect(() => {
    if (!token) return;
    const onStorage = (e: StorageEvent) => {
      if (e.key !== null && !isSessionKey(e.key)) return; // null: localStorage.clear()
      const stored = loadSession();
      if (stored) {
        if (stored.user.id !== userId) startOver();
      } else if (!hasStoredToken()) endHere(false);
    };
    window.addEventListener("storage", onStorage);
    return () => window.removeEventListener("storage", onStorage);
  }, [token, userId, endHere]);

  // A page the browser kept for Back is hidden before it is kept, and shown again
  // only if the stored token is still the one it holds. Compared by TOKEN: after a
  // sign-out its own is dead, even if the same person signed in again. A page with
  // nobody signed in always starts over, so a typed password does not come back.
  useEffect(() => {
    const onHide = (e: PageTransitionEvent) => {
      if (e.persisted) hidePage();
    };
    const onShow = (e: PageTransitionEvent) => {
      if (!e.persisted) return;
      if (token && loadSession()?.token === token) showPage();
      else startOver();
    };
    window.addEventListener("pagehide", onHide);
    window.addEventListener("pageshow", onShow);
    return () => {
      window.removeEventListener("pagehide", onHide);
      window.removeEventListener("pageshow", onShow);
    };
  }, [token]);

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
    setToken(res.access_token);
    setUser(res.user);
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
  }, [readLaunchIdempotency]);

  const claim = useCallback(
    async (setupToken: string, email: string, username: string, password: string) => {
      // Same device_key as login (LP-SEC-01 §B.5) so the founding admin's
      // first token is device-bound; optional on the wire.
      const deviceKey = getOrCreateDeviceKey();
      const res = await claimSetup(setupToken, { email, username, password, device_key: deviceKey });
      // The wizard runs across several steps and a redeploy is a real risk
      // mid-setup: the founding admin's session is always the persistent kind.
      saveSession({ token: res.access_token, expiresAt: res.expires_at, user: res.user }, { remember: true });
      setToken(res.access_token);
      setUser(res.user);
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
    [readLaunchIdempotency],
  );

  const logout = useCallback(async () => {
    const current = token;
    clearSession();
    // Signing out deliberately is not an expiry, so /login says nothing about one.
    endHere(false);
    if (current) {
      // Best-effort revoke; local state is already cleared regardless of outcome.
      try {
        await authApi.logout(current);
      } catch {
        /* ignore — the token is gone locally either way */
      }
    }
  }, [token, endHere]);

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
