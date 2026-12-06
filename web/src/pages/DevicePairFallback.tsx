// /app/device-pair — where a camera app that is not Photon lands after scanning
// a pairing code (control-api.md §Reverse QR sign-in). Static: no sign-in, no
// API call, and the secret in the fragment is never read (see pairFallback.ts).

import { AuthCard } from "./auth/AuthCard";

export function DevicePairFallback() {
  return (
    <AuthCard>
      <div className="device-sign-in">
        <p className="auth-status">This code is for the Photon app.</p>
        <p className="auth-status">
          Open Photon on this phone, choose “Scan a code” and scan the code on the other screen again.
        </p>
        <p className="link-line">
          Don’t have Photon? It’s available for Mac and Linux (alpha).{" "}
          <a className="link-quiet" href="https://github.com/accreleus/photon/releases" target="_blank" rel="noopener noreferrer">
            Get Photon
          </a>
        </p>
      </div>
    </AuthCard>
  );
}
