import type { TraceEvent } from "../../../api/types";
import { clockTime } from "../../../lib/format/clockTime";

/** The agent's event for a failed DTLS fingerprint check; other kinds of it are not one.
 *  semantics: docs/session-trace/trace-format.md §3.2 */
export const FINGERPRINT_EVENT_TYPE = "webrtc.remote_description_failed";
const FINGERPRINT_KIND = "fingerprint_mismatch";

/** Says that a client on this session failed the host's security check. Nothing when none did. */
export function FingerprintNote({ events, hostName }: { events: TraceEvent[]; hostName?: string | null }) {
  const failed = events.filter((e) => e.payload?.kind === FINGERPRINT_KIND);
  if (failed.length === 0) return null;

  const pcs = new Set(failed.map((e) => e.payload.pc));
  const connections =
    pcs.size > 1 ? "video and sound connections" : pcs.has("audio") ? "sound connection" : "video connection";
  const last = Math.max(...failed.map((e) => e.ts_unix_ms));

  return (
    <p className="note warn">
      <b>A client on this session failed a security check on {hostName ?? "its host"}.</b>{" "}
      The host could not match the certificate the client used for its {connections} to the one it
      named when it connected. The client was sent the stream, but nothing it sent on a failed
      connection was accepted, so its controls or microphone did not work. Browsers normally pass.
      Ask the user to close the client, update it and connect again. If it happens in an ordinary
      browser, something between the user and Quasar may be changing the connection. Last seen
      at {clockTime(new Date(last).toISOString())}.
    </p>
  );
}
