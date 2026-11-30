// Device sign-in user_code (control-api.md §The two codes). Client-side check is
// for the form only; the server normalises and validates again.

/** `bcdf ghjk` → `BCDF-GHJK`, or null when it cannot be a code. */
export function normaliseUserCode(input: string): string | null {
  const s = input.toUpperCase().replace(/[\s-]/g, "");
  return /^[BCDFGHJKLMNPQRSTVWXZ]{8}$/.test(s) ? `${s.slice(0, 4)}-${s.slice(4)}` : null;
}

/** The `code` of a `#code=XXXX-XXXX` fragment, raw. */
export function codeFromHash(hash: string): string | null {
  return new URLSearchParams(hash.replace(/^#/, "")).get("code");
}
