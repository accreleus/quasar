// The device sign-in pages' line for a failed call (control-api.md §Rate limits).
import { ApiError } from "../../api/client";

export function errorText(error: unknown): string {
  if (!(error instanceof ApiError)) return "Could not reach the server. Check your connection and try again.";
  if (error.status !== 429) return error.message;
  const s = error.retryAfterSeconds;
  const when = s === undefined ? "later" : s < 90 ? `in ${s} seconds` : `in ${Math.ceil(s / 60)} minutes`;
  return `Too many attempts. Try again ${when}.`;
}
