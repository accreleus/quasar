// Auth provider: owns the session token + user, persists across reloads, and
// re-validates against the server on mount so the role is always server-sourced.

import { useCallback, useEffect, useState, type ReactNode } from "react";
import * as authApi from "../api/auth";
import { claimSetup } from "../api/setup";
import { ApiError } from "../api/client";
import { onUnauthorized } from "../api/unauthorized";
import type { User } from "../api/types";
import { AuthContext, type AuthStatus, type AuthContextValue } from "./context";
import { clearSession, isRemembered, loadSession, saveSession } from "./storage";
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
          if (loadSession()?.token === persisted.token) clearSession();
          setToken(null);
          setUser(null);
        }
        setStatus(err instanceof ApiError && err.status === 401 ? "unauthenticated" : "authenticated");
      });

    return () => {
      cancelled = true;
    };
  }, []);

  // A rejected bearer token ANYWHERE ends the session, not just the one at mount
  // (#154). Flipping status to `unauthenticated` is what makes RequireAuth
  // navigate to /login, which unmounts the route subtree — so the page the
  // expired token had already filled in goes away with it, instead of sitting
  // there behind an error banner. Idempotent: several requests can fail at once.
  //
  // `sessionExpired` distinguishes this from an ordinary sign-out so /login can
  // say why. It is deliberately NOT persisted: it describes this navigation.
  useEffect(
    () =>
      onUnauthorized((rejected) => {
        const stored = loadSession();
        if (!stored) return; // already signed out; nothing to report
        // An old token's 401 (a pairing keeps the one that started it) says
        // nothing about a newer sign-in, which every tab shares.
        if (rejected && rejected !== stored.token) return;
        clearSession();
        setToken(null);
        setUser(null);
        setSessionExpired(true);
        setStatus("unauthenticated");
      }),
    [],
  );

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
    setToken(null);
    setUser(null);
    // Signing out deliberately is not an expiry, so /login says nothing about one.
    setSessionExpired(false);
    setStatus("unauthenticated");
    if (current) {
      // Best-effort revoke; local state is already cleared regardless of outcome.
      try {
        await authApi.logout(current);
      } catch {
        /* ignore — the token is gone locally either way */
      }
    }
  }, [token]);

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
