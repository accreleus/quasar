// /app/device — approve a device sign-in (control-api.md §Device sign-in,
// amendment 102). The sign-in page's card; the server enforces everything.
//
// The code arrives in the URL fragment (or is typed) and then lives only in
// history state: out of the address bar, and carried through /login and back by
// RequireAuth, which is what a forced re-sign-in relies on.

import { useEffect, useState, type FormEvent } from "react";
import { useLocation, useNavigate } from "react-router-dom";
import { approveDeviceSignIn, denyDeviceSignIn, lookupDeviceSignIn, type DeviceSignIn } from "../api/auth";
import { ApiError } from "../api/client";
import { useAuth } from "../auth/context";
import { Button } from "../components/Button";
import { clockTime } from "../lib/format/clockTime";
import { useResource } from "../lib/resource/react";
import { AuthCard } from "./auth/AuthCard";
import { codeFromHash, normaliseUserCode } from "./auth/userCode";

export function DevicePage() {
  const location = useLocation();
  const navigate = useNavigate();
  const { hash, pathname, search, state } = location;
  const code = hash ? (codeFromHash(hash) ?? "") : ((state as { code?: string } | null)?.code ?? "");

  const open = (next: string) => navigate({ pathname, search }, { replace: true, state: { code: next } });

  // Per navigation, not per hash value: a repeated redirect can bring the same
  // fragment back before a render sees it gone.
  useEffect(() => {
    if (hash) navigate({ pathname, search }, { replace: true, state: { code } });
  }, [location.key, hash, code, pathname, search, navigate]);

  const valid = normaliseUserCode(code);
  return (
    <AuthCard>
      {valid ? (
        // Keyed by the code, not the navigation: /login redirects twice on the way
        // back, and a second look-up of a wrong code is charged to the budget.
        <DeviceRequest key={valid} code={valid} onCode={open} />
      ) : (
        <CodeForm key={code} initial={code} onCode={open} />
      )}
    </AuthCard>
  );
}

const BAD_CODE = "Enter the 8-letter code shown on your device.";

function CodeForm({ initial = "", onCode }: { initial?: string; onCode: (code: string) => void }) {
  const [value, setValue] = useState(initial);
  const [error, setError] = useState(initial ? BAD_CODE : "");

  function onSubmit(e: FormEvent) {
    e.preventDefault();
    const code = normaliseUserCode(value);
    if (code) onCode(code);
    else setError(BAD_CODE);
  }

  return (
    <form onSubmit={onSubmit} noValidate>
      <div className="field">
        <label htmlFor="device-code">Code from your device</label>
        <input
          id="device-code"
          className="input mono"
          type="text"
          autoComplete="off"
          autoCapitalize="characters"
          spellCheck={false}
          maxLength={32}
          placeholder="XXXX-XXXX"
          aria-invalid={error ? true : undefined}
          aria-describedby="device-code-error"
          value={value}
          onChange={(e) => {
            setValue(e.target.value);
            setError("");
          }}
        />
        <span className="error" id="device-code-error" role="alert">
          {error}
        </span>
      </div>
      <button className="btn btn-primary btn-block" type="submit">
        Continue
      </button>
    </form>
  );
}

function errorText(error: unknown): string {
  if (!(error instanceof ApiError)) return "Could not reach the server. Check your connection and try again.";
  if (error.status !== 429) return error.message;
  const s = error.retryAfterSeconds;
  const when = s === undefined ? "later" : s < 90 ? `in ${s} seconds` : `in ${Math.ceil(s / 60)} minutes`;
  return `Too many attempts. Try again ${when}.`;
}

function DeviceRequest({ code, onCode }: { code: string; onCode: (code: string) => void }) {
  const { logout } = useAuth();
  const request = useResource<DeviceSignIn>(
    {
      label: "the sign-in request",
      fetch: async ({ token, signal }) => (await lookupDeviceSignIn(token, code, signal)).device_sign_in,
    },
    [code],
  );
  // A wrong code is charged to a small failure budget, so returning to the tab
  // must not look it up again; pause() is what stops the visibility refresh.
  const { pause } = request;
  useEffect(() => pause(), [pause]);

  const [outcome, setOutcome] = useState<"approved" | "denied" | null>(null);
  const [actionError, setActionError] = useState<unknown>(null);
  const [busy, setBusy] = useState(false);

  async function decide(next: "approved" | "denied") {
    setBusy(true);
    setActionError(null);
    const send = next === "approved" ? approveDeviceSignIn : denyDeviceSignIn;
    try {
      await request.mutate(({ token }) => send(token, code));
      setOutcome(next);
    } catch (e) {
      setActionError(e);
    } finally {
      setBusy(false);
    }
  }

  const error = actionError ?? request.error;
  const apiCode = error instanceof ApiError ? error.code : null;

  // A decided or dead code does not stay in history. Not navigate(): the router
  // would drop the code too and swap this outcome for the entry form.
  const spent = outcome !== null || apiCode === "not_found";
  useEffect(() => {
    if (spent) window.history.replaceState({ ...window.history.state, usr: null }, "");
  }, [spent]);

  if (outcome === "approved") {
    return (
      <p className="auth-note" role="status">
        Device approved. You can return to your device; it signs in by itself.
      </p>
    );
  }
  if (outcome === "denied") {
    return (
      <p className="auth-status" role="status">
        Sign-in denied. The device was not signed in.
      </p>
    );
  }

  if (apiCode === "reauthentication_required") {
    return (
      <div className="device-sign-in">
        <p className="auth-status" role="alert">
          Sign in again to continue. Approving a device needs a password sign-in from the last 15 minutes.
        </p>
        {/* RequireAuth sends the signed-out page to /login and back, code included. */}
        <Button variant="primary" className="btn-block" onClick={() => void logout()}>
          Sign in again
        </Button>
      </div>
    );
  }
  if (apiCode === "not_found") {
    return (
      <div className="device-sign-in">
        <p className="error" role="alert">
          That code is not waiting for approval. It may be mistyped, expired or already used. Start again on your
          device for a new code.
        </p>
        <CodeForm
          onCode={(next) => {
            if (next !== code) return onCode(next);
            setActionError(null);
            void request.refresh();
          }}
        />
      </div>
    );
  }

  const info = request.data;
  if (!info) {
    if (!error) {
      return (
        <p className="auth-status" role="status">
          Checking the code…
        </p>
      );
    }
    return (
      <div className="device-sign-in">
        <p className="error" role="alert">
          {errorText(error)}
        </p>
        <Button className="btn-block" onClick={() => void request.refresh()}>
          Try again
        </Button>
      </div>
    );
  }

  return (
    <div className="device-sign-in">
      <p className="auth-status">Check that your device shows this code</p>
      <p className="device-code mono">{info.user_code}</p>

      <h2>The device says it is (not verified)</h2>
      <dl>
        <dt>Name</dt>
        <dd>
          <bdi>{info.stated_device_name}</bdi>
        </dd>
        <dt>Platform</dt>
        <dd>
          <bdi>{info.stated_platform}</bdi>
        </dd>
        {info.stated_client_version && (
          <>
            <dt>App version</dt>
            <dd>
              <bdi>{info.stated_client_version}</bdi>
            </dd>
          </>
        )}
      </dl>

      <h2>The request</h2>
      <dl>
        <dt>IP address</dt>
        <dd className="mono">{info.requested_ip}</dd>
        <dt>Time</dt>
        <dd>{clockTime(info.requested_at)}</dd>
        <dt>Signs in as</dt>
        <dd>
          <bdi>{info.account_username}</bdi>
        </dd>
      </dl>

      <p className="note warn">
        Approving signs that device into your account. If you did not just start this sign-in on a device in front of
        you, deny it.
      </p>

      {actionError != null && (
        <p className="error" role="alert">
          {errorText(actionError)}
        </p>
      )}
      <Button variant="primary" className="btn-block" disabled={busy} onClick={() => void decide("approved")}>
        Approve
      </Button>
      <Button variant="danger" className="btn-block" disabled={busy} onClick={() => void decide("denied")}>
        Deny
      </Button>
    </div>
  );
}
