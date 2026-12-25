// "Sign in a phone or tablet": the signed-in screen of a reverse QR sign-in
// (control-api.md §Reverse QR sign-in, amendment 103). Shows the QR code, then
// the phone that scanned it, and approves it with the code the phone shows.
//
// A pairing belongs to the bearer token that started it, so every call on it
// uses the copy held here, never the app's current one.

import { useCallback, useEffect, useRef, useState, type FormEvent } from "react";
import { flushSync } from "react-dom";
import { Link } from "react-router-dom";
import {
  approveDevicePairing,
  denyDevicePairing,
  getDevicePairing,
  refreshDevicePairing,
  revokeDevice,
  startDevicePairing,
  type DevicePairing,
  type StartedDevicePairing,
} from "../api/auth";
import { ApiError } from "../api/client";
import { useAuth } from "../auth/context";
import { Button } from "../components/Button";
import { clockTime } from "../lib/format/clockTime";
import { useResource } from "../lib/resource/react";
import { AuthCard } from "./auth/AuthCard";
import { errorText } from "./auth/errorText";
import { QrCode } from "./auth/QrCode";

/** The QR secret lives 60 s; replace it 10 s early. Timed from receipt, so a
 *  wrong clock on this machine cannot shorten or stretch it. */
const ROTATE_MS = 50_000;
/** A pairing lives 600 s, and a second scan can be reported after the token went out. */
const PAIRING_MS = 600_000;
const DEVICES = "/app/account/devices";

const apiCode = (error: unknown) => (error instanceof ApiError ? error.code : null);

export function PairDevicePage() {
  const [round, setRound] = useState(0);
  return (
    <AuthCard>
      <PairStart key={round} onRestart={() => setRound((n) => n + 1)} />
    </AuthCard>
  );
}

type Started = StartedDevicePairing & { token: string };

function PairStart({ onRestart }: { onRestart: () => void }) {
  const { token, logout } = useAuth();
  // Fixed for the screen's life: the pairing belongs to the token that opened it.
  const [startToken] = useState(token);
  const [started, setStarted] = useState<Started | null>(null);
  const [error, setError] = useState<unknown>(null);

  useEffect(() => {
    if (!startToken) return;
    let left = false;
    // Deferred so StrictMode's immediate unmount cancels it: one start per screen.
    const timer = setTimeout(() => {
      startDevicePairing(startToken).then(
        (res) => {
          // Left before the answer: nothing will ever show this code.
          if (left) void denyDevicePairing(startToken, res.pairing.id).catch(() => {});
          else setStarted({ ...res, token: startToken });
        },
        (e: unknown) => {
          if (!left) setError(e);
        },
      );
    });
    return () => {
      left = true;
      clearTimeout(timer);
    };
  }, [startToken]);

  if (started) return <Pairing started={started} onRestart={onRestart} />;

  if (apiCode(error) === "reauthentication_required") {
    return (
      <div className="device-sign-in">
        <p className="auth-status" role="alert">
          Sign in again to continue. Signing in a phone needs a password sign-in from the last 15 minutes.
        </p>
        {/* RequireAuth sends the signed-out page to /login and back here. */}
        <Button variant="primary" className="btn-block" onClick={() => void logout({ hereOnly: true })}>
          Sign in again
        </Button>
      </div>
    );
  }
  if (!error) {
    return (
      <p className="auth-status" role="status">
        Getting a code…
      </p>
    );
  }
  return (
    <div className="device-sign-in">
      <p className="error" role="alert">
        {apiCode(error) === "conflict"
          ? "Phone sign-in needs this server's public address to use https. Ask your administrator to set PUBLIC_BASE_URL to an https address."
          : errorText(error)}
      </p>
      <Button className="btn-block" onClick={onRestart}>
        Try again
      </Button>
      <BackLink />
    </div>
  );
}

function BackLink() {
  return (
    <p className="link-line">
      <Link className="link-quiet" to={DEVICES}>
        Back to devices
      </Link>
    </p>
  );
}

function Pairing({ started, onRestart }: { started: Started; onRestart: () => void }) {
  const { token } = started;
  const { id, interval } = started.pairing;
  const res = useResource<DevicePairing>(
    {
      label: "the pairing",
      fetch: async ({ signal }) => (await getDevicePairing(token, id, signal)).pairing,
      pollMs: interval * 1000,
      initialData: started.pairing,
    },
    [id],
  );
  const pairing = res.data ?? started.pairing;
  const { state } = pairing;
  const { pause } = res;

  const [actionError, setActionError] = useState<unknown>(null);
  const [busy, setBusy] = useState(false);
  const gone = apiCode(actionError) === "not_found" || apiCode(res.error) === "not_found";

  async function act(send: () => Promise<void>) {
    setBusy(true);
    setActionError(null);
    try {
      await res.mutate(send);
    } catch (e) {
      setActionError(e);
    }
    // Success or not, the server's state is the answer (wrong code, contest, expiry).
    await res.refresh({ silent: true });
    setBusy(false);
  }
  const deny = () => void act(() => denyDevicePairing(token, id));
  const approving = useRef(false);
  function approve(code: string) {
    // The user has said yes: leaving from here on must not withdraw it.
    approving.current = true;
    void act(() =>
      approveDevicePairing(token, id, code).catch((e: unknown) => {
        approving.current = false;
        throw e;
      }),
    );
  }

  // Leaving the screen cancels a pairing nobody has approved, once.
  const stateRef = useRef(state);
  stateRef.current = state;
  const sent = useRef(false);
  const cancel = useCallback(() => {
    const open = stateRef.current === "pending" || stateRef.current === "redeemed";
    if (!open || approving.current || sent.current) return false;
    sent.current = true;
    void denyDevicePairing(token, id).catch(() => {});
    return true;
  }, [token, id]);

  // Closing, reloading or leaving the document unmounts nothing; these are the
  // notices, and neither is a tab switch (the user is looking at the phone).
  // pagehide alone is not enough: Firefox can drop a request first made as a
  // closing tab hides, and WebKit can skip pagehide when nothing listens for
  // beforeunload. A page kept for Back must come back saying it was cancelled,
  // hence the synchronous render.
  const [abandoned, setAbandoned] = useState(false);
  useEffect(() => {
    // Returns nothing, so beforeunload asks the user nothing.
    const onLeave = () => {
      if (cancel()) flushSync(() => setAbandoned(true));
    };
    window.addEventListener("pagehide", onLeave);
    window.addEventListener("beforeunload", onLeave);
    return () => {
      window.removeEventListener("pagehide", onLeave);
      window.removeEventListener("beforeunload", onLeave);
    };
  }, [cancel]);

  // Stop polling once nothing more can happen.
  const over = abandoned || gone || state === "denied" || state === "expired" || (state === "issued" && !!pairing.contest);
  useEffect(() => {
    if (over) pause();
  }, [over, pause]);
  useEffect(() => {
    if (state !== "issued") return;
    const timer = setTimeout(pause, PAIRING_MS);
    return () => clearTimeout(timer);
  }, [state, pause]);

  // The same on leaving within the app. Deferred, so that StrictMode's
  // unmount-and-remount does not count as leaving.
  const leaving = useRef<ReturnType<typeof setTimeout>>(undefined);
  useEffect(() => {
    clearTimeout(leaving.current);
    return () => {
      leaving.current = setTimeout(cancel);
    };
  }, [cancel]);

  if (abandoned) {
    return <Ended onRestart={onRestart}>This pairing was cancelled when you left the page.</Ended>;
  }
  if (gone) {
    return (
      <Ended onRestart={onRestart}>
        This pairing is no longer available. It may have expired, or been started in another session.
        Start a new one here.
      </Ended>
    );
  }

  const trouble = actionError ?? res.error;
  const failure =
    trouble != null && !["match_code_mismatch", "conflict"].includes(apiCode(trouble) ?? "") ? (
      <p className="error" role="alert">
        {errorText(trouble)}
      </p>
    ) : null;

  switch (state) {
    case "pending":
      return (
        <div className="device-sign-in">
          <p className="auth-status">On your phone, open Photon, choose “Scan a code” and point it here.</p>
          <Rotating token={token} id={id} first={started.qr.url} />
          <p className="auth-status">The code changes every minute.</p>
          {failure}
          <Button className="btn-block" disabled={busy} onClick={deny}>
            Cancel
          </Button>
        </div>
      );
    case "redeemed":
      return (
        <Redeemed
          pairing={pairing}
          busy={busy}
          mismatch={apiCode(actionError) === "match_code_mismatch"}
          failure={failure}
          onApprove={approve}
          onDeny={deny}
        />
      );
    case "approved":
      return (
        <div className="device-sign-in">
          <p className="auth-status" role="status">
            Approved. Waiting for the phone to finish signing in…
          </p>
          {failure}
          <Button variant="danger" className="btn-block" disabled={busy} onClick={deny}>
            Cancel sign-in
          </Button>
        </div>
      );
    case "issued":
      return <Issued pairing={pairing} />;
    case "expired":
      return <Ended onRestart={onRestart}>This pairing expired. No device was signed in.</Ended>;
    case "denied":
      return <Denied pairing={pairing} onRestart={onRestart} />;
  }
}

/** The QR code, replaced while the pairing is pending. */
function Rotating({ token, id, first }: { token: string; id: string; first: string }) {
  const [url, setUrl] = useState(first);
  const [error, setError] = useState<unknown>(null);

  useEffect(() => {
    let left = false;
    let timer: ReturnType<typeof setTimeout>;
    const next = (ms: number) => {
      timer = setTimeout(() => {
        refreshDevicePairing(token, id).then(
          ({ qr }) => {
            if (left) return;
            setUrl(qr.url);
            setError(null);
            next(ROTATE_MS);
          },
          (e: unknown) => {
            if (left) return;
            setError(e);
            next(((e instanceof ApiError && e.retryAfterSeconds) || 5) * 1000);
          },
        );
      }, ms);
    };
    next(ROTATE_MS);
    return () => {
      left = true;
      clearTimeout(timer);
    };
  }, [token, id]);

  return (
    <>
      <QrCode value={url} />
      {error != null && (
        <p className="error" role="alert">
          Could not get a new code. Retrying…
        </p>
      )}
    </>
  );
}

function Redeemed({
  pairing,
  busy,
  mismatch,
  failure,
  onApprove,
  onDeny,
}: {
  pairing: DevicePairing;
  busy: boolean;
  mismatch: boolean;
  failure: React.ReactNode;
  onApprove: (code: string) => void;
  onDeny: () => void;
}) {
  const [code, setCode] = useState("");
  const [invalid, setInvalid] = useState("");
  const { device, account_username, match_attempts_left: left } = pairing;
  // A rejected code is retyped from the phone, not edited.
  useEffect(() => setCode(""), [left]);

  function onSubmit(e: FormEvent) {
    e.preventDefault();
    if (/^[0-9]{4}$/.test(code)) onApprove(code);
    else setInvalid("Type the 4 digits shown on your phone.");
  }

  const tries = `${left} ${left === 1 ? "try" : "tries"} left.`;
  const error = invalid || (mismatch ? `That code does not match the phone. ${tries}` : left < 3 ? tries : "");

  return (
    <div className="device-sign-in">
      <p className="auth-status">
        <bdi>{device?.stated_device_name}</bdi> wants to sign in to <bdi>{account_username}</bdi>
      </p>
      {device && (
        <>
          <h2>The device says it is (not verified)</h2>
          <dl>
            <dt>Name</dt>
            <dd>
              <bdi>{device.stated_device_name}</bdi>
            </dd>
            <dt>Platform</dt>
            <dd>
              <bdi>{device.stated_platform}</bdi>
            </dd>
            {device.stated_client_version && (
              <>
                <dt>App version</dt>
                <dd>
                  <bdi>{device.stated_client_version}</bdi>
                </dd>
              </>
            )}
          </dl>
          <h2>The request</h2>
          <dl>
            <dt>IP address</dt>
            <dd className="mono">{device.requested_ip}</dd>
            <dt>Time</dt>
            <dd>{clockTime(device.redeemed_at)}</dd>
          </dl>
        </>
      )}
      <form onSubmit={onSubmit} noValidate>
        <div className="field">
          <label htmlFor="match-code">4-digit code shown on your phone</label>
          <input
            id="match-code"
            className="input mono"
            type="text"
            inputMode="numeric"
            autoComplete="off"
            maxLength={4}
            aria-invalid={error ? true : undefined}
            aria-describedby="match-code-error"
            value={code}
            onChange={(e) => {
              setCode(e.target.value.trim());
              setInvalid("");
            }}
          />
          <span className="error" id="match-code-error" role="alert">
            {error}
          </span>
        </div>
        <p className="note warn">
          Approving signs that phone into your account. If the phone in your hand shows no code, deny.
        </p>
        {failure}
        <Button type="submit" variant="primary" className="btn-block" disabled={busy}>
          Approve
        </Button>
        <Button type="button" variant="danger" className="btn-block" disabled={busy} onClick={onDeny}>
          Deny
        </Button>
      </form>
    </div>
  );
}

function Issued({ pairing }: { pairing: DevicePairing }) {
  // Revoking is ordinary device management: the app's current token, not the pairing's.
  const { token } = useAuth();
  const [revoked, setRevoked] = useState(false);
  const [error, setError] = useState<unknown>(null);
  const [busy, setBusy] = useState(false);
  const deviceId = pairing.issued_device_id;

  async function revoke() {
    if (!token || !deviceId) return;
    setBusy(true);
    setError(null);
    try {
      await revokeDevice(token, deviceId);
      setRevoked(true);
    } catch (e) {
      setError(e);
    }
    setBusy(false);
  }

  return (
    <div className="device-sign-in">
      <p className="auth-note" role="status">
        {revoked ? "Access revoked. That device is signed out." : "The phone is signed in."}
      </p>
      {pairing.contest && (
        <p className="note warn" role="alert">
          Another device scanned the code after you signed in the phone whose code you typed; that device got nothing.
          Revoke only if you typed a code from a device that isn't yours.
        </p>
      )}
      {error != null && (
        <p className="error" role="alert">
          {errorText(error)}
        </p>
      )}
      {deviceId && !revoked && (
        <Button variant="danger" className="btn-block" disabled={busy} onClick={() => void revoke()}>
          Revoke access
        </Button>
      )}
      <BackLink />
    </div>
  );
}

const DENIED: Record<string, string> = {
  owner: "Sign-in cancelled. No device was signed in.",
  contested: "A second device scanned the code, so nothing was signed in.",
  match_failed: "The code was wrong three times, so the sign-in was denied.",
};

function Denied({ pairing, onRestart }: { pairing: DevicePairing; onRestart: () => void }) {
  const { contest, denied_reason } = pairing;
  return (
    <Ended onRestart={onRestart}>
      {DENIED[denied_reason ?? ""] ?? "The sign-in was denied. No device was signed in."}
      {denied_reason === "contested" && contest && (
        <>
          {" "}
          It called itself <bdi>{contest.stated_device_name}</bdi> (not verified), from{" "}
          <span className="mono">{contest.requested_ip}</span>.
        </>
      )}
    </Ended>
  );
}

function Ended({ children, onRestart }: { children: React.ReactNode; onRestart: () => void }) {
  return (
    <div className="device-sign-in">
      <p className="auth-status" role="alert">
        {children}
      </p>
      <Button variant="primary" className="btn-block" onClick={onRestart}>
        Start again
      </Button>
      <BackLink />
    </div>
  );
}
