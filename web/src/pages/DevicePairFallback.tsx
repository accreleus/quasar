// /app/device-pair — where a camera app that is not Photon lands after scanning
// a pairing code (control-api.md §Reverse QR sign-in). Static: no sign-in, no
// API call, and the secret in the fragment is never read (see pairFallback.ts).
//
// TODO(#1727): the contract also asks for a link to where to get Photon; there
// is no public address for it yet.

import { AuthCard } from "./auth/AuthCard";

export function DevicePairFallback() {
  return (
    <AuthCard>
      <div className="device-sign-in">
        <p className="auth-status">This code is for the Photon app.</p>
        <p className="auth-status">
          Open Photon on this phone, choose “Scan a code” and scan the code on the other screen again.
        </p>
      </div>
    </AuthCard>
  );
}
